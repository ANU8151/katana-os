#![allow(unsafe_code)]

use aya::programs::tc::SchedClassifierLink;
use aya::programs::tc::TcAttachType;
use aya::programs::SchedClassifier;
use aya::programs::{tc, Xdp, XdpFlags};
use aya::{Ebpf, EbpfLoader as AyaLoader};
use std::collections::HashMap;
use std::path::Path;
use tracing::info;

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
    ebpf: Ebpf,
    tenant_links: HashMap<u32, (SchedClassifierLink, SchedClassifierLink)>,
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

        std::fs::create_dir_all(&cfg.bpf_map_dir)?;
        let mut ebpf = AyaLoader::new()
            .map_pin_path(&cfg.bpf_map_dir)
            .load(EBPF_BYTES)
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

        for name in ["tenant_ingress", "tenant_egress"] {
            classifier(&mut ebpf, name)?
                .load()
                .map_err(|error| GatewayError::EbpfLoad(format!("{name}: {error}")))?;
        }

        // ── Extract maps ─────────────────────────────────────────────
        let maps = GatewayMaps::from_bpf(&mut ebpf)?;

        Ok((
            Self {
                ebpf,
                tenant_links: HashMap::new(),
            },
            maps,
        ))
    }

    /// Attach policy at the host end of workload veths. These hooks cover
    /// routed, host-originated, and same-bridge traffic.
    pub async fn reconcile_interfaces(&mut self, maps: &GatewayMaps) -> Result<()> {
        let interfaces = tenant_interfaces(Path::new("/sys/class/net"))?;
        self.tenant_links.retain(|index, _| {
            interfaces
                .iter()
                .any(|entry| entry.workload && entry.index == *index)
        });

        let mut result = Ok(());
        for interface in interfaces.iter().filter(|entry| entry.workload) {
            if self.tenant_links.contains_key(&interface.index) {
                continue;
            }
            match self.attach_workload(&interface.name) {
                Ok(links) => {
                    self.tenant_links.insert(interface.index, links);
                }
                Err(error) => {
                    result = Err(error);
                }
            }
        }

        maps.sync_interfaces(
            interfaces.iter().map(|entry| (entry.index, entry.vni)),
            interfaces
                .iter()
                .filter(|entry| !entry.workload)
                .map(|entry| (entry.vni, entry.index)),
        )
        .await?;
        result
    }

    fn attach_workload(
        &mut self,
        iface: &str,
    ) -> Result<(SchedClassifierLink, SchedClassifierLink)> {
        let _ = tc::qdisc_add_clsact(iface);
        let ingress = attach(
            &mut self.ebpf,
            "tenant_ingress",
            iface,
            TcAttachType::Egress,
        )?;
        let egress = attach(
            &mut self.ebpf,
            "tenant_egress",
            iface,
            TcAttachType::Ingress,
        )?;
        Ok((ingress, egress))
    }

    /// Check if eBPF bytecode is available (non-empty).
    pub fn is_available() -> bool {
        !EBPF_BYTES.is_empty()
    }
}

fn classifier<'a>(bpf: &'a mut Ebpf, name: &str) -> Result<&'a mut SchedClassifier> {
    bpf.program_mut(name)
        .ok_or_else(|| GatewayError::EbpfLoad(format!("{name} program not found")))?
        .try_into()
        .map_err(|error| GatewayError::EbpfLoad(format!("{name}: {error}")))
}

fn attach(
    bpf: &mut Ebpf,
    name: &str,
    iface: &str,
    hook: TcAttachType,
) -> Result<SchedClassifierLink> {
    let program = classifier(bpf, name)?;
    program
        .attach(iface, hook)
        .and_then(|id| program.take_link(id))
        .map_err(|error| GatewayError::ProgramAttach(format!("{name} on {iface}: {error}")))
}

#[derive(Debug, PartialEq, Eq)]
struct TenantInterface {
    name: String,
    vni: u32,
    index: u32,
    workload: bool,
}

fn tenant_interfaces(root: &Path) -> Result<Vec<TenantInterface>> {
    let mut interfaces = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let vni = if name.starts_with("ktw") {
            std::fs::read_link(path.join("master"))
                .ok()
                .and_then(|master| {
                    master
                        .file_name()
                        .and_then(|name| bridge_vni(name.to_str()?))
                })
        } else if path.join("bridge").is_dir() {
            bridge_vni(&name)
        } else {
            None
        };
        if let (Some(vni), Ok(index)) = (vni, std::fs::read_to_string(path.join("ifindex"))) {
            if let Ok(index) = index.trim().parse() {
                interfaces.push(TenantInterface {
                    workload: name.starts_with("ktw"),
                    name,
                    vni,
                    index,
                });
            }
        }
    }
    Ok(interfaces)
}

fn bridge_vni(name: &str) -> Option<u32> {
    let vni = u32::from_str_radix(name.strip_prefix("ktb")?, 16).ok()?;
    (vni > 0 && vni < (1 << 24)).then_some(vni)
}
