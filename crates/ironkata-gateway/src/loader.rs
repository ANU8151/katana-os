#![allow(unsafe_code)]

use aya::programs::tc::TcAttachType;
use aya::programs::{tc, Xdp, XdpFlags};
use aya::Ebpf;
use tracing::info;

use crate::config::{GatewayConfig, XdpMode};
use crate::error::{GatewayError, Result};
use crate::maps::GatewayMaps;

/// Compiled eBPF bytecode (embedded by build.rs).
/// Empty when eBPF programs have not been compiled for bpfel-unknown-none.
static EBPF_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ironkata-gateway-ebpf"));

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
                 Build with: cargo +nightly build -p ironkata-gateway-ebpf \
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
            .map_err(|e| {
                GatewayError::ProgramAttach(format!("xdp attach to {iface}: {e}"))
            })?;

        info!(iface, mode = ?cfg.xdp_mode, "XDP program attached");

        // ── Attach TC egress program ─────────────────────────────────
        // Add clsact qdisc (idempotent — ignores "already exists" errors).
        let _ = tc::qdisc_add_clsact(iface);

        let tc_program: &mut aya::programs::SchedClassifier = ebpf
            .program_mut("tc_egress")
            .ok_or_else(|| GatewayError::EbpfLoad("tc_egress program not found".into()))?
            .try_into()
            .map_err(|e| GatewayError::EbpfLoad(format!("tc cast: {e}")))?;

        tc_program
            .load()
            .map_err(|e| GatewayError::EbpfLoad(format!("tc load: {e}")))?;

        tc_program
            .attach(iface, TcAttachType::Egress)
            .map_err(|e| {
                GatewayError::ProgramAttach(format!("tc attach to {iface}: {e}"))
            })?;

        info!(iface, "TC egress program attached");

        // ── Pin the tenant VNI map for sharing with ironkata-tenant ──
        if let Some(map) = ebpf.map_mut("TENANT_VNI_MAP") {
            let pin_path = cfg.bpf_map_dir.join("tenant_vni_map");
            if let Some(parent) = pin_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = map.pin(&pin_path) {
                tracing::warn!(
                    path = ?pin_path,
                    error = %e,
                    "failed to pin tenant_vni_map (may already exist)"
                );
            } else {
                info!(path = ?pin_path, "tenant_vni_map pinned");
            }
        }

        // ── Extract maps ─────────────────────────────────────────────
        let maps = GatewayMaps::from_bpf(&mut ebpf)?;

        Ok((Self { _ebpf: ebpf }, maps))
    }

    /// Check if eBPF bytecode is available (non-empty).
    pub fn is_available() -> bool {
        !EBPF_BYTES.is_empty()
    }
}
