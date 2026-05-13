#![allow(unsafe_code)]

use aya::programs::tc::TcAttachType;
use aya::programs::{tc, Xdp, XdpFlags};
use aya::Ebpf;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

use crate::config::{GatewayConfig, XdpMode};
use crate::error::{GatewayError, Result};
use crate::maps::GatewayMaps;

/// Compiled eBPF bytecode (embedded by build.rs).
/// Must use include_bytes_aligned! — object crate requires 8-byte ELF alignment.
static EBPF_BYTES: &[u8] =
    aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/katana-gateway-ebpf"));

/// eBPF program loader and lifecycle manager.
pub struct EbpfLoader {
    /// Holds the loaded eBPF object. Programs remain attached as long as
    /// this object is alive; dropping it detaches all programs.
    _ebpf: Ebpf,
}

impl EbpfLoader {
    /// Load and attach eBPF programs to the given network interface.
    pub fn load(cfg: &GatewayConfig) -> Result<(Self, GatewayMaps)> {
        if EBPF_BYTES.is_empty() {
            return Err(GatewayError::EbpfLoad(
                "eBPF programs not compiled (empty bytecode). \
                 Build with: cargo +nightly build -p katana-gateway-ebpf \
                 --target bpfel-unknown-none -Z build-std=core --release"
                    .into(),
            ));
        }

        let iface = &cfg.uplink_interface;

        let mut ebpf = Ebpf::load(EBPF_BYTES)
            .map_err(|e| GatewayError::EbpfLoad(format!("Ebpf::load: {e}")))?;

        // ── Attach XDP program ───────────────────────────────────────
        let xdp_flags = match cfg.xdp_mode {
            XdpMode::SkbMode => XdpFlags::SKB_MODE,
            XdpMode::DriverMode => XdpFlags::DRV_MODE,
            XdpMode::HwMode => XdpFlags::HW_MODE,
        };

        let xdp_program: &mut Xdp = ebpf
            .program_mut("xdp_ingress")
            .ok_or_else(|| GatewayError::EbpfLoad("xdp_ingress program not found".into()))?
            .try_into()
            .map_err(|e| GatewayError::EbpfLoad(format!("xdp cast: {e}")))?;

        xdp_program
            .load()
            .map_err(|e| GatewayError::EbpfLoad(format!("xdp load: {e}")))?;

        xdp_program
            .attach(iface, xdp_flags)
            .map_err(|e| GatewayError::ProgramAttach(format!("xdp attach to {iface}: {e}")))?;

        info!(iface, mode = ?cfg.xdp_mode, "XDP program attached");

        // ── Attach TC egress program ─────────────────────────────────
        // Add clsact qdisc (idempotent — ignores "already exists" errors).
        let _ = tc::qdisc_add_clsact(iface);

        let tc_egress_program: &mut aya::programs::SchedClassifier = ebpf
            .program_mut("tc_egress")
            .ok_or_else(|| GatewayError::EbpfLoad("tc_egress program not found".into()))?
            .try_into()
            .map_err(|e| GatewayError::EbpfLoad(format!("tc cast: {e}")))?;

        tc_egress_program
            .load()
            .map_err(|e| GatewayError::EbpfLoad(format!("tc egress load: {e}")))?;

        tc_egress_program
            .attach(iface, TcAttachType::Egress)
            .map_err(|e| {
                GatewayError::ProgramAttach(format!("tc egress attach to {iface}: {e}"))
            })?;

        info!(iface, "TC egress program attached");

        let tc_ingress_program: &mut aya::programs::SchedClassifier = ebpf
            .program_mut("tc_ingress")
            .ok_or_else(|| GatewayError::EbpfLoad("tc_ingress program not found".into()))?
            .try_into()
            .map_err(|e| GatewayError::EbpfLoad(format!("tc ingress cast: {e}")))?;

        tc_ingress_program
            .load()
            .map_err(|e| GatewayError::EbpfLoad(format!("tc ingress load: {e}")))?;

        tc_ingress_program
            .attach(iface, TcAttachType::Ingress)
            .map_err(|e| {
                GatewayError::ProgramAttach(format!("tc ingress attach to {iface}: {e}"))
            })?;

        info!(iface, "TC ingress program attached");

        // ── Pin the tenant VNI map for sharing with katana-tenant ──
        pin_map(
            &mut ebpf,
            "TENANT_VNI_MAP",
            &cfg.bpf_map_dir.join("tenant_vni_map"),
        )?;
        pin_map(
            &mut ebpf,
            "TENANT_IFINDEX_MAP",
            &cfg.bpf_map_dir.join("tenant_ifindex_map"),
        )?;
        pin_map(
            &mut ebpf,
            "TENANT_VNI_IFINDEX_MAP",
            &cfg.bpf_map_dir.join("tenant_vni_ifindex_map"),
        )?;

        // ── Extract maps ─────────────────────────────────────────────
        let maps = GatewayMaps::from_bpf(&mut ebpf)?;

        Ok((Self { _ebpf: ebpf }, maps))
    }

    /// Check if eBPF bytecode is available (non-empty).
    pub fn is_available() -> bool {
        !EBPF_BYTES.is_empty()
    }

    /// Create readiness placeholders for userspace-only fallback mode.
    ///
    /// katana-init health-checks these paths before starting katana-api. When
    /// the kernel rejects eBPF program loading, no real maps can be pinned, so
    /// we create empty marker files to explicitly signal degraded startup.
    pub fn create_userspace_fallback_map_markers(cfg: &GatewayConfig) -> Result<()> {
        for path in pinned_map_paths(cfg) {
            if path.exists() {
                continue;
            }

            create_fallback_marker(&path)?;
        }

        Ok(())
    }
}

fn create_fallback_marker(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    match std::fs::File::create(path) {
        Ok(_) => {
            write_fallback_sidecar(path);
            info!(path = ?path, "created userspace fallback BPF map file marker");
            Ok(())
        }
        Err(file_err) => {
            warn!(
                path = ?path,
                error = %file_err,
                "failed to create fallback BPF map file marker; trying directory marker"
            );
            std::fs::create_dir(path)?;
            write_fallback_sidecar(path);
            info!(path = ?path, "created userspace fallback BPF map directory marker");
            Ok(())
        }
    }
}

fn write_fallback_sidecar(path: &Path) {
    let sidecar = fallback_sidecar_path(path);
    if let Err(e) = std::fs::write(&sidecar, b"userspace-fallback\n") {
        warn!(
            path = ?sidecar,
            error = %e,
            "failed to write userspace fallback sidecar marker"
        );
    }
}

fn fallback_sidecar_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("map");
    path.with_file_name(format!(".{name}.userspace-fallback"))
}

fn pin_map(ebpf: &mut Ebpf, map_name: &str, pin_path: &Path) -> Result<()> {
    let map = ebpf
        .map_mut(map_name)
        .ok_or_else(|| GatewayError::MapNotFound(map_name.into()))?;
    if let Some(parent) = pin_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Err(e) = map.pin(pin_path) {
        tracing::warn!(
            map = map_name,
            path = ?pin_path,
            error = %e,
            "failed to pin BPF map (may already exist)"
        );
    } else {
        info!(map = map_name, path = ?pin_path, "BPF map pinned");
    }
    Ok(())
}

fn pinned_map_paths(cfg: &GatewayConfig) -> [PathBuf; 3] {
    [
        cfg.bpf_map_dir.join("tenant_vni_map"),
        cfg.bpf_map_dir.join("tenant_ifindex_map"),
        cfg.bpf_map_dir.join("tenant_vni_ifindex_map"),
    ]
}
