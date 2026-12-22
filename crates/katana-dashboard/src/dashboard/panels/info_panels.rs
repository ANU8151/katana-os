//! Talos-style borderless 3-column top panel.
//!
//! Three equal-width borderless `Paragraph` widgets — no `Block`, no borders.
//! Keys are White+Bold and padded to a fixed column-specific width so values
//! align perfectly within each column.
//!
//! ```text
//!  UUID        xxxxxxxx-xxxx…   TYPE              controlplane   HOST          katana-node
//!  CLUSTER     standalone       KATANA-TRUSTD     √ Healthy      IP            10.0.0.5
//!  STAGE       Running          KATANA-API        √ Healthy      GW            10.0.0.1
//!  READY       √ True           KATANA-DASHBOARD  √ Healthy      CONNECTIVITY  √ OK
//!  SECUREBOOT  x False          CONTAINERD        √ Healthy      DNS           8.8.8.8
//!                              KATA-RUNTIME      √ Healthy      NTP           pool.ntp.org
//! ```

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::service_status::{ServiceStatus, StateKind};
use crate::system_info::{MachineStage, SystemInfoData, VirtState};

fn node_ready(connected: bool, services: &[ServiceStatus]) -> bool {
    connected
        && services.iter().any(|s| s.kind() == StateKind::Running)
        && services
            .iter()
            .all(|s| matches!(s.kind(), StateKind::Running | StateKind::Disabled))
}

// ── Key spans — fixed-width per column ───────────────────────────────────────
//
// Format: " {label:<N} " — 1-space left margin + N-char padded label + 1-space gap.
// This ensures the value span that follows starts at the same column on every row.
//
// Col 1: longest key = "SECUREBOOT" (10) → pad to 10.  Total = 12 chars.
// Col 2: longest key = "KATANA-DASHBOARD" (16) → pad to 16.  Total = 18 chars.
// Col 3: longest key = "CONNECTIVITY" (12) → pad to 12.  Total = 14 chars.

fn key1(label: &str) -> Span<'static> {
    Span::styled(
        format!(" {label:<10} "),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )
}

fn key2(label: &str) -> Span<'static> {
    Span::styled(
        format!(" {label:<16} "),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )
}

fn key3(label: &str) -> Span<'static> {
    Span::styled(
        format!(" {label:<12} "),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )
}

// ── Value spans ───────────────────────────────────────────────────────────────

fn val_green(s: &str) -> Span<'static> {
    Span::styled(s.to_string(), Style::default().fg(Color::Green))
}
fn val_red(s: &str) -> Span<'static> {
    Span::styled(s.to_string(), Style::default().fg(Color::Red))
}
fn val_cyan(s: &str) -> Span<'static> {
    Span::styled(s.to_string(), Style::default().fg(Color::Cyan))
}
fn val_yellow(s: &str) -> Span<'static> {
    Span::styled(s.to_string(), Style::default().fg(Color::Yellow))
}
fn val_magenta(s: &str) -> Span<'static> {
    Span::styled(s.to_string(), Style::default().fg(Color::Magenta))
}
fn val_dim(s: &str) -> Span<'static> {
    Span::styled(s.to_string(), Style::default().fg(Color::DarkGray))
}

fn binary_health(ok: bool) -> Span<'static> {
    if ok {
        val_green("\u{221a} Healthy")
    } else {
        val_red("x Unhealthy")
    }
}

/// `√ True` (green) or `x False` (red).
fn bool_check(val: bool) -> Span<'static> {
    if val {
        val_green("\u{221a} True")
    } else {
        val_red("x False")
    }
}

/// Colour-coded health span for a managed service.
///
/// Looks up the service by name (case-insensitive) in the live status slice.
/// Running → `√ Healthy` (green).  Any other state → `x Unhealthy` (red/yellow).
/// Not found in the list at all (early boot) → dim `x Unhealthy`.
fn svc_health(services: &[ServiceStatus], name: &str) -> Span<'static> {
    match services.iter().find(|s| s.name.eq_ignore_ascii_case(name)) {
        Some(svc) => match svc.kind() {
            StateKind::Disabled => val_dim("Disabled"),
            StateKind::Running => val_green("\u{221a} Healthy"),
            StateKind::Pending | StateKind::Restarting => val_yellow("x Unhealthy"),
            StateKind::Stopped | StateKind::Failed => val_red("x Unhealthy"),
        },
        None => val_dim("x Unhealthy"),
    }
}

// ── Column 1: NODE ────────────────────────────────────────────────────────────

pub fn render_left(
    frame: &mut Frame,
    area: Rect,
    info: &SystemInfoData,
    services: &[ServiceStatus],
) {
    // Full DMI UUID is 36 chars (xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx).
    // Truncate to first 13 chars (8+dash+4) followed by ellipsis to fit the column.
    let uuid_display = if info.uuid.is_empty() {
        "n/a".to_string()
    } else if info.uuid.len() > 20 {
        format!("{}…", &info.uuid[..13])
    } else {
        info.uuid.clone()
    };

    let all_ready = node_ready(info.connectivity, services);

    let stage_span = match info.stage {
        MachineStage::Running => val_green("Running"),
        MachineStage::Booting => val_yellow("Booting"),
        MachineStage::Maintenance => val_cyan("Maintenance"),
        MachineStage::Installing => val_magenta("Installing"),
        MachineStage::Installed => val_green("Installed"),
        MachineStage::InstallFailed => val_red("Install Failed"),
        MachineStage::Rebooting => val_red("Rebooting"),
    };

    let virt_span = match info.virt_state {
        VirtState::HardwareAccelerated => val_green("HW Accel"),
        VirtState::NestedCompatibility => val_yellow("Nested Compat"),
        VirtState::RuncFallback => val_red("runc Fallback"),
        VirtState::Unknown => val_dim("Probing..."),
    };

    let lines = vec![
        Line::from(vec![key1("UUID"), val_yellow(&uuid_display)]),
        Line::from(vec![key1("CLUSTER"), val_dim("standalone")]),
        Line::from(vec![key1("STAGE"), stage_span]),
        Line::from(vec![key1("SLOT"), val_cyan(&info.boot.slot_status())]),
        Line::from(vec![key1("READY"), bool_check(all_ready)]),
        Line::from(vec![key1("SECUREBOOT"), bool_check(info.secure_boot)]),
        Line::from(vec![key1("VIRT"), virt_span]),
    ];

    frame.render_widget(Paragraph::new(lines), area);
}

// ── Column 2: SERVICES ────────────────────────────────────────────────────────

pub fn render_middle(
    frame: &mut Frame,
    area: Rect,
    info: &SystemInfoData,
    services: &[ServiceStatus],
) {
    // katana-dashboard is always healthy — if this code executes, the process is alive.
    let lines = vec![
        Line::from(vec![key2("TYPE"), val_dim("controlplane")]),
        Line::from(vec![
            key2("KATANA-TRUSTD"),
            svc_health(services, "katana-trustd"),
        ]),
        Line::from(vec![key2("KATANA-API"), svc_health(services, "katana-api")]),
        Line::from(vec![
            key2("KATANA-DASHBOARD"),
            val_green("\u{221a} Healthy"),
        ]),
        Line::from(vec![
            key2("CONTAINERD"),
            binary_health(info.containerd_healthy),
        ]),
        Line::from(vec![
            key2("KATA-RUNTIME"),
            binary_health(info.kata_runtime_healthy),
        ]),
    ];

    frame.render_widget(Paragraph::new(lines), area);
}

// ── Column 3: NETWORK ─────────────────────────────────────────────────────────

pub fn render_right(frame: &mut Frame, area: Rect, info: &SystemInfoData) {
    let connectivity_span = if info.connectivity {
        val_green("\u{221a} OK")
    } else {
        val_red("x Unreachable")
    };

    // DNS and NTP show "n/a" when not populated — no hardcoded public fallback here.
    let dns_span = if info.dns_servers.is_empty() || info.dns_servers == "n/a" {
        val_dim("n/a")
    } else {
        val_cyan(&info.dns_servers)
    };

    let ntp_span = if info.ntp_server.is_empty() || info.ntp_server == "n/a" {
        val_dim("n/a")
    } else {
        val_cyan(&info.ntp_server)
    };

    let lines = vec![
        Line::from(vec![key3("HOST"), val_cyan(&info.hostname)]),
        Line::from(vec![key3("IP"), val_cyan(&info.ip_address)]),
        Line::from(vec![key3("GW"), val_cyan(&info.gateway)]),
        Line::from(vec![key3("CONNECTIVITY"), connectivity_span]),
        Line::from(vec![key3("DNS"), dns_span]),
        Line::from(vec![key3("NTP"), ntp_span]),
    ];

    frame.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_requires_connectivity_and_accepts_disabled_services() {
        let status = |name: &str, state: &str| ServiceStatus {
            name: name.into(),
            state: state.into(),
            pid: u32::from(state == "running"),
            restart_count: 0,
        };
        let api = status("katana-api", "running");
        let disabled = status("ntpd", "disabled");
        assert!(!node_ready(true, &[]));
        assert!(!node_ready(true, std::slice::from_ref(&disabled)));
        assert!(!node_ready(false, std::slice::from_ref(&api)));
        assert!(!node_ready(true, &[api.clone(), status("ntpd", "pending")]));
        assert!(node_ready(true, &[api, disabled]));
    }
}
