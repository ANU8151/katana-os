#![allow(unsafe_code)]

use nix::libc;
use tracing::{info, warn};

use crate::error::{TenantError, TenantResult};

/// eBPF BPF map entry for tenant VNI isolation.
///
/// The BPF map key is the VNI (u32) and the value is a tenant metadata struct
/// containing the tenant UUID and policy flags. This module manages the map
/// entries that the gateway eBPF program reads for packet filtering.
#[derive(Debug, Clone)]
pub struct BpfTenantEntry {
    pub vni: u32,
    pub tenant_id_bytes: [u8; 16],
    pub flags: u32,
}

/// BPF map path convention for the tenant isolation map.
const TENANT_MAP_PATH: &str = "/sys/fs/bpf/ironkata/tenant_vni_map";

/// Insert a tenant VNI entry into the BPF map.
///
/// Uses the raw bpf(BPF_MAP_UPDATE_ELEM) syscall.
pub fn insert_bpf_entry(entry: &BpfTenantEntry) -> TenantResult<()> {
    let map_fd = open_bpf_map()?;

    let key = entry.vni.to_ne_bytes();
    let mut value = [0u8; 20]; // 16 bytes tenant_id + 4 bytes flags
    value[..16].copy_from_slice(&entry.tenant_id_bytes);
    value[16..20].copy_from_slice(&entry.flags.to_ne_bytes());

    bpf_map_update(map_fd, &key, &value)?;

    info!(vni = entry.vni, "BPF tenant entry inserted");
    Ok(())
}

/// Remove a tenant VNI entry from the BPF map.
pub fn remove_bpf_entry(vni: u32) -> TenantResult<()> {
    let map_fd = match open_bpf_map() {
        Ok(fd) => fd,
        Err(e) => {
            warn!(vni, error = %e, "BPF map not available, skipping removal");
            return Ok(());
        }
    };

    let key = vni.to_ne_bytes();
    match bpf_map_delete(map_fd, &key) {
        Ok(()) => {
            info!(vni, "BPF tenant entry removed");
        }
        Err(e) => {
            warn!(vni, error = %e, "BPF entry removal failed (best-effort)");
        }
    }

    // SAFETY: map_fd is a valid file descriptor obtained from bpf(BPF_OBJ_GET).
    unsafe { libc::close(map_fd) };

    Ok(())
}

/// Open the pinned BPF map by path.
fn open_bpf_map() -> TenantResult<i32> {
    use std::ffi::CString;
    use std::path::Path;

    if !Path::new(TENANT_MAP_PATH).exists() {
        return Err(TenantError::Isolation {
            message: format!("BPF map not found at {TENANT_MAP_PATH}"),
        });
    }

    let path = CString::new(TENANT_MAP_PATH).map_err(|_| TenantError::Isolation {
        message: "invalid BPF map path".into(),
    })?;

    // bpf(BPF_OBJ_GET, { pathname })
    #[repr(C)]
    struct BpfObjGetAttr {
        pathname: u64,
        bpf_fd: u32,
        file_flags: u32,
    }

    let attr = BpfObjGetAttr {
        pathname: path.as_ptr() as u64,
        bpf_fd: 0,
        file_flags: 0,
    };

    // SAFETY: bpf(BPF_OBJ_GET) opens a pinned BPF map. The pathname points to
    // a valid CString and the attr struct is correctly laid out.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            7i32, // BPF_OBJ_GET
            &attr as *const _ as *const libc::c_void,
            std::mem::size_of::<BpfObjGetAttr>() as u32,
        )
    };

    if fd < 0 {
        return Err(TenantError::Isolation {
            message: format!("bpf OBJ_GET: {}", std::io::Error::last_os_error()),
        });
    }

    Ok(fd as i32)
}

/// Update an element in a BPF map.
fn bpf_map_update(map_fd: i32, key: &[u8], value: &[u8]) -> TenantResult<()> {
    #[repr(C)]
    struct BpfMapUpdateAttr {
        map_fd: u32,
        key: u64,
        value: u64,
        flags: u64,
    }

    let attr = BpfMapUpdateAttr {
        map_fd: map_fd as u32,
        key: key.as_ptr() as u64,
        value: value.as_ptr() as u64,
        flags: 0, // BPF_ANY
    };

    // SAFETY: bpf(BPF_MAP_UPDATE_ELEM) updates a map element. The key and value
    // pointers are valid slices and map_fd is a valid BPF map file descriptor.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            2i32, // BPF_MAP_UPDATE_ELEM
            &attr as *const _ as *const libc::c_void,
            std::mem::size_of::<BpfMapUpdateAttr>() as u32,
        )
    };

    // SAFETY: map_fd is a valid file descriptor obtained from bpf(BPF_OBJ_GET).
    unsafe { libc::close(map_fd) };

    if ret < 0 {
        return Err(TenantError::Isolation {
            message: format!("bpf MAP_UPDATE_ELEM: {}", std::io::Error::last_os_error()),
        });
    }

    Ok(())
}

/// Delete an element from a BPF map.
fn bpf_map_delete(map_fd: i32, key: &[u8]) -> TenantResult<()> {
    #[repr(C)]
    struct BpfMapDeleteAttr {
        map_fd: u32,
        key: u64,
    }

    let attr = BpfMapDeleteAttr {
        map_fd: map_fd as u32,
        key: key.as_ptr() as u64,
    };

    // SAFETY: bpf(BPF_MAP_DELETE_ELEM) removes a map element. The key pointer
    // is valid and map_fd is a valid BPF map file descriptor.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            3i32, // BPF_MAP_DELETE_ELEM
            &attr as *const _ as *const libc::c_void,
            std::mem::size_of::<BpfMapDeleteAttr>() as u32,
        )
    };

    if ret < 0 {
        return Err(TenantError::Isolation {
            message: format!("bpf MAP_DELETE_ELEM: {}", std::io::Error::last_os_error()),
        });
    }

    Ok(())
}
