//! Shared access to the maps pinned by the gateway daemon.
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};

use aya::maps::{HashMap, Map, MapData, MapError, MapType, PerCpuArray};
use nix::libc;

use crate::error::{GatewayError, Result};
use crate::maps::{stats, GatewayStats, TenantVniEntry};
use crate::policy::TenantRules;

pub const MAP_DIR: &str = "/sys/fs/bpf/katana";

type RulesMap = HashMap<MapData, [u32; 2], TenantRules>;

// SAFETY: all fields are fixed-width integers or arrays with explicit padding.
unsafe impl aya::Pod for TenantRules {}

#[derive(Clone)]
pub struct PinnedMaps {
    dir: PathBuf,
}

pub struct MapSnapshot {
    pub name: String,
    pub map_type: u32,
    pub capacity: u32,
    pub entries: Vec<(Vec<u8>, Vec<u8>)>,
}

impl PinnedMaps {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn put_tenant(&self, vni: u32, entry: TenantVniEntry) -> Result<()> {
        let mut map = self.tenants()?;
        map.insert(vni, entry, 0).map_err(map_error)
    }

    pub fn remove_tenant(&self, vni: u32) -> Result<()> {
        let mut map = match self.tenants() {
            Ok(map) => map,
            Err(GatewayError::MapNotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        remove_key(&mut map, &vni)
    }

    fn tenants(&self) -> Result<HashMap<MapData, u32, TenantVniEntry>> {
        HashMap::try_from(Map::HashMap(self.open("tenant_vni_map")?)).map_err(map_error)
    }

    pub fn stats(&self) -> Result<GatewayStats> {
        let map = PerCpuArray::<MapData, u64>::try_from(Map::PerCpuArray(self.open("stats_map")?))
            .map_err(map_error)?;
        stats(&map)
    }

    pub fn active_rules(&self) -> Result<u32> {
        self.rules()?.iter().try_fold(0, |count, entry| {
            let (_, rules) = entry.map_err(map_error)?;
            Ok(count + rules.count)
        })
    }

    pub(crate) fn rules(&self) -> Result<RulesMap> {
        RulesMap::try_from(Map::HashMap(self.open("rules_map")?)).map_err(map_error)
    }

    pub fn inspect(&self, name: &str, limit: u32) -> Result<MapSnapshot> {
        let name = map_name(name)?;
        let map = self.open(&name)?;
        let info = map.info().map_err(map_error)?;
        let map_type = info.map_type().map_err(map_error)?;
        if map_type == MapType::PerCpuArray && name == "stats_map" {
            let map =
                PerCpuArray::<MapData, u64>::try_from(Map::PerCpuArray(map)).map_err(map_error)?;
            let entries = (0..if limit == 0 {
                map.len()
            } else {
                limit.min(map.len())
            })
                .map(|key| {
                    let values = map.get(&key, 0).map_err(map_error)?;
                    let value = values
                        .iter()
                        .flat_map(|value| value.to_ne_bytes())
                        .collect();
                    Ok((key.to_ne_bytes().to_vec(), value))
                })
                .collect::<Result<_>>()?;
            return Ok(MapSnapshot {
                name: name.to_ascii_uppercase(),
                map_type: map_type as u32,
                capacity: map.len(),
                entries,
            });
        }
        if !matches!(map_type, MapType::Array | MapType::Hash) {
            return Err(GatewayError::MapError(format!(
                "unsupported map type for {name}"
            )));
        }
        // Limit the response to the gRPC message budget even for large values.
        let entry_size = info.key_size() + info.value_size() + 16;
        let limit = if limit == 0 { 1000 } else { limit }
            .min(info.max_entries())
            .min(3_000_000 / entry_size);

        let mut entries = Vec::new();
        let mut key = vec![0; info.key_size() as usize];
        let mut next = key.clone();
        let mut value = vec![0; info.value_size() as usize];
        let mut first = true;
        let fd = map.fd().as_fd().as_raw_fd() as u32;
        // Hash iteration can restart if the current key is removed concurrently.
        // Bound the number of syscalls and omit duplicate keys in that case.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..limit {
            let previous = if first { 0 } else { key.as_ptr() as u64 };
            if !map_element(BPF_MAP_GET_NEXT_KEY, fd, previous, next.as_mut_ptr() as u64)? {
                break;
            }
            std::mem::swap(&mut key, &mut next);
            first = false;
            if map_element(
                BPF_MAP_LOOKUP_ELEM,
                fd,
                key.as_ptr() as u64,
                value.as_mut_ptr() as u64,
            )? && seen.insert(key.clone())
            {
                entries.push((key.clone(), value.clone()));
            }
        }

        Ok(MapSnapshot {
            name: name.to_ascii_uppercase(),
            map_type: map_type as u32,
            capacity: info.max_entries(),
            entries,
        })
    }

    fn open(&self, name: &str) -> Result<MapData> {
        open_map(&self.dir.join(name))
    }
}

pub(crate) fn open_map(path: &Path) -> Result<MapData> {
    MapData::from_pin(path).map_err(|error| match &error {
        MapError::SyscallError(error) if error.io_error.kind() == io::ErrorKind::NotFound => {
            GatewayError::MapNotFound(path.display().to_string())
        }
        _ => map_error(error),
    })
}

pub(crate) fn map_error(error: MapError) -> GatewayError {
    GatewayError::MapError(error.to_string())
}

fn map_name(name: &str) -> Result<String> {
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        "conn_track" => Ok("conn_track_map".into()),
        "tenant_vni_map"
        | "tenant_ifindex_map"
        | "tenant_vni_ifindex_map"
        | "rules_map"
        | "stats_map"
        | "conn_track_map"
        | "rate_limit_map"
        | "dnat_map"
        | "blocklist_map" => Ok(name),
        _ => Err(GatewayError::MapNotFound(name)),
    }
}

const BPF_MAP_LOOKUP_ELEM: u32 = 1;
const BPF_MAP_GET_NEXT_KEY: u32 = 4;

fn map_element(command: u32, fd: u32, key: u64, value: u64) -> Result<bool> {
    #[repr(C)]
    struct Attr {
        fd: u32,
        pad: u32,
        key: u64,
        value: u64,
        flags: u64,
    }
    let attr = Attr {
        fd,
        pad: 0,
        key,
        value,
        flags: 0,
    };
    // The caller keeps the map FD and the buffers sized from BPF_OBJ_GET_INFO
    // alive. The kernel reads the key and writes the next key or lookup value.
    let ret = unsafe { libc::syscall(libc::SYS_bpf, command, &attr, size_of::<Attr>()) };
    if ret >= 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::NotFound {
        Ok(false)
    } else {
        Err(error.into())
    }
}

pub(crate) fn remove_key<K: aya::Pod, V: aya::Pod>(
    map: &mut HashMap<MapData, K, V>,
    key: &K,
) -> Result<()> {
    match map.remove(key) {
        Ok(()) | Err(MapError::KeyNotFound) => Ok(()),
        Err(MapError::SyscallError(error)) if error.io_error.kind() == io::ErrorKind::NotFound => {
            Ok(())
        }
        Err(error) => Err(map_error(error)),
    }
}
