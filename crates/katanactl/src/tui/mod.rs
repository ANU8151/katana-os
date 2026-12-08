use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use katana_proto::{gateway, machine, network, storage, tenant, workload};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Gauge, Paragraph, Row, Table, TableState, Tabs, Wrap},
    Frame, Terminal,
};
use tokio::sync::{watch, Notify};
use tonic::{Response, Status};

use crate::client::KatanaClient;
use crate::commands::workload::{format_workload_age, format_workload_cid, workload_state_label};
use crate::error::Result;

const TABS: [&str; 5] = [
    "[1] Overview",
    "[2] Workloads",
    "[3] Node Logs",
    "[4] Network & Gateway",
    "[5] Storage",
];
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Clone, Default)]
struct Snapshot {
    version: Option<machine::VersionResponse>,
    boot: Option<machine::BootStatusResponse>,
    telemetry: Option<machine::StatsEvent>,
    disks: Vec<machine::DiskUsageEntry>,
    workloads: Vec<workload::WorkloadInfo>,
    tenants: Vec<tenant::TenantStatus>,
    logs: Vec<machine::LogEvent>,
    interfaces: Vec<network::NetworkInterface>,
    counters: Vec<machine::InterfaceStats>,
    gateway: Option<gateway::GatewayStatusResponse>,
    flight: Vec<network::FlightRecorderEvent>,
    volumes: Vec<storage::VolumeInfo>,
    nas: Vec<storage::NasInfo>,
    errors: Vec<String>,
}

struct App {
    endpoint: String,
    data: Snapshot,
    tab: usize,
    selection: [TableState; TABS.len()],
}

impl App {
    fn new(endpoint: String) -> Self {
        Self {
            endpoint,
            data: Snapshot::default(),
            tab: 0,
            selection: std::array::from_fn(|_| TableState::default()),
        }
    }

    fn row_count(&self) -> usize {
        match self.tab {
            0 => self.data.tenants.len(),
            1 => self.data.workloads.len(),
            2 => self.data.logs.len(),
            3 => self.data.interfaces.len(),
            _ => self.data.volumes.len(),
        }
    }

    fn select(&mut self, delta: isize) {
        let count = self.row_count();
        let state = &mut self.selection[self.tab];
        if count == 0 {
            state.select(None);
            return;
        }
        let current = state.selected().unwrap_or(0).min(count - 1);
        state.select(Some(
            (current as isize + delta).rem_euclid(count as isize) as usize
        ));
    }
}

struct TerminalSession;

impl TerminalSession {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let session = Self;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(session)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

pub async fn run(client: &mut KatanaClient, endpoint: String) -> Result<()> {
    let mut app = App::new(endpoint);
    let _session = TerminalSession::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let (updates, mut incoming) = watch::channel(Snapshot::default());
    let refresh = std::sync::Arc::new(Notify::new());
    let worker_client = client.clone();
    let worker_refresh = refresh.clone();
    let worker = tokio::spawn(async move {
        let mut client = worker_client;
        let mut data = Snapshot::default();
        loop {
            data.refresh(&mut client).await;
            if updates.send(data.clone()).is_err() {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                _ = worker_refresh.notified() => {}
            }
        }
    });

    let result = (|| -> Result<()> {
        loop {
            if incoming.has_changed().unwrap_or(false) {
                app.data = incoming.borrow_and_update().clone();
                app.select(0);
            }
            terminal.draw(|frame| render(frame, &mut app))?;
            if !event::poll(Duration::from_millis(150))? {
                continue;
            }
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Char(n @ '1'..='5') => app.tab = (n as u8 - b'1') as usize,
                KeyCode::Tab => app.tab = (app.tab + 1) % TABS.len(),
                KeyCode::BackTab => app.tab = (app.tab + TABS.len() - 1) % TABS.len(),
                KeyCode::Char('j') | KeyCode::Down => app.select(1),
                KeyCode::Char('k') | KeyCode::Up => app.select(-1),
                KeyCode::Char('r') => refresh.notify_one(),
                _ => {}
            }
            app.select(0);
        }
        Ok(())
    })();
    worker.abort();
    result
}

async fn collect<T>(
    response: std::result::Result<Response<tonic::Streaming<T>>, Status>,
) -> std::result::Result<Vec<T>, Status> {
    let mut stream = response?.into_inner();
    let mut items = Vec::new();
    while let Some(item) = stream.message().await? {
        items.push(item);
    }
    Ok(items)
}

async fn within<T>(
    call: impl std::future::Future<Output = std::result::Result<T, Status>>,
) -> std::result::Result<T, Status> {
    tokio::time::timeout(Duration::from_secs(3), call)
        .await
        .map_err(|_| Status::deadline_exceeded("request timed out"))?
}

impl Snapshot {
    async fn refresh(&mut self, client: &mut KatanaClient) {
        let mut boot = client.machine.clone();
        let mut stats = client.machine.clone();
        let mut disk = client.machine.clone();
        let mut logs = client.machine.clone();
        let mut counters = client.machine.clone();
        let mut nas = client.storage.clone();
        let mut flight = client.network.clone();
        let (
            version,
            boot,
            stats,
            disk,
            tenants,
            workloads,
            logs,
            interfaces,
            counters,
            gateway,
            flight,
            volumes,
            nas,
        ) = tokio::join!(
            within(client.machine.get_version(machine::VersionRequest {})),
            within(boot.get_boot_status(machine::BootStatusRequest {})),
            within(async {
                let mut stream = stats
                    .stats(machine::StatsRequest { interval_ms: 500 })
                    .await?
                    .into_inner();
                stream.message().await?;
                stream
                    .message()
                    .await?
                    .ok_or_else(|| Status::unavailable("node stats stream closed"))
            }),
            within(async {
                collect(
                    disk.disk_usage(machine::DiskUsageRequest {
                        paths: vec!["/var/lib/katana-data".into(), "/var/lib/katana".into()],
                    })
                    .await,
                )
                .await
            }),
            within(client.tenant.list_tenants(tenant::ListTenantsRequest {})),
            within(
                client
                    .workload
                    .list_workloads(workload::ListWorkloadsRequest::default())
            ),
            within(async {
                collect(
                    logs.logs(machine::LogsRequest {
                        service: String::new(),
                        tail: 100,
                        follow: false,
                    })
                    .await,
                )
                .await
            }),
            within(
                client
                    .network
                    .list_interfaces(network::ListInterfacesRequest {})
            ),
            within(counters.network_stats(machine::NetworkStatsRequest {})),
            within(
                client
                    .gateway
                    .get_gateway_status(gateway::GatewayStatusRequest {})
            ),
            within(
                flight.get_flight_recorder_snapshot(network::GetFlightRecorderSnapshotRequest {})
            ),
            within(
                client
                    .storage
                    .list_volumes(storage::ListVolumesRequest::default())
            ),
            within(nas.list_nas(storage::ListNasRequest::default())),
        );

        self.errors.clear();
        macro_rules! update {
            ($result:expr, $field:ident, $label:literal) => {
                match $result {
                    Ok(value) => self.$field = value,
                    Err(error) => self.errors.push(format!("{}: {}", $label, error.message())),
                }
            };
        }
        update!(version.map(|r| Some(r.into_inner())), version, "Version");
        update!(boot.map(|r| Some(r.into_inner())), boot, "Boot");
        update!(stats.map(Some), telemetry, "Telemetry");
        update!(disk, disks, "Disk");
        update!(tenants.map(|r| r.into_inner().tenants), tenants, "Tenants");
        update!(
            workloads.map(|r| r.into_inner().workloads),
            workloads,
            "Workloads"
        );
        update!(
            logs.map(|mut entries| {
                entries.reverse();
                entries
            }),
            logs,
            "Node logs"
        );
        update!(
            interfaces.map(|r| r.into_inner().interfaces),
            interfaces,
            "Interfaces"
        );
        update!(
            counters.map(|r| r.into_inner().interfaces),
            counters,
            "Network counters"
        );
        update!(gateway.map(|r| Some(r.into_inner())), gateway, "Gateway");
        update!(
            flight.map(|r| r.into_inner().events.into_iter().rev().collect()),
            flight,
            "Flight recorder"
        );
        update!(volumes.map(|r| r.into_inner().volumes), volumes, "Volumes");
        update!(nas.map(|r| r.into_inner().mounts), nas, "NAS");
        self.workloads.sort_by(|a, b| {
            (&a.tenant, &a.name, &a.workload_id).cmp(&(&b.tenant, &b.name, &b.workload_id))
        });
        self.tenants.sort_by(|a, b| a.name.cmp(&b.name));
        self.interfaces.sort_by(|a, b| a.name.cmp(&b.name));
        self.volumes
            .sort_by(|a, b| (&a.tenant_id, &a.name).cmp(&(&b.tenant_id, &b.name)));
    }
}

fn render(frame: &mut Frame<'_>, app: &mut App) {
    let areas = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(2),
    ])
    .split(frame.area());
    let version = app
        .data
        .version
        .as_ref()
        .map(|v| format!("v{}  Linux {}", v.version, v.kernel_version))
        .unwrap_or_default();
    let boot = app
        .data
        .boot
        .as_ref()
        .map(|b| format!("  Slot {}  Attempts {}", b.slot, b.attempt_count))
        .unwrap_or_default();
    let uptime = app
        .data
        .telemetry
        .as_ref()
        .map(|s| format!("  Uptime {}m", s.uptime_secs / 60))
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(format!("{}  {version}{boot}{uptime}", app.endpoint)).block(panel("Katana")),
        areas[0],
    );
    frame.render_widget(
        Tabs::new(TABS)
            .select(app.tab)
            .divider(" ")
            .highlight_style(
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        areas[1],
    );

    let data = &app.data;
    let selected = &mut app.selection[app.tab];
    match app.tab {
        0 => overview(frame, areas[2], data, selected),
        1 => workloads(frame, areas[2], data, selected),
        2 => node_logs(frame, areas[2], data, selected),
        3 => network(frame, areas[2], data, selected),
        _ => storage(frame, areas[2], data, selected),
    }

    let status = if data.errors.is_empty() {
        String::new()
    } else {
        data.errors.join(" | ")
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(status, Style::default().fg(Color::Yellow)),
            Line::styled(
                "1–5 / Tab switch   j/k move   r refresh   q / Esc quit",
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        areas[3],
    );
}

fn overview(frame: &mut Frame<'_>, area: Rect, data: &Snapshot, selected: &mut TableState) {
    let areas = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Percentage(40),
        Constraint::Min(4),
    ])
    .split(area);
    let meters = Layout::horizontal([Constraint::Fill(1); 3]).split(areas[0]);
    let stats = data.telemetry.as_ref();
    gauge(
        frame,
        meters[0],
        "CPU",
        stats.map(|s| {
            (
                s.cpu_usage_pct as f64 / 100.0,
                format!("{:.1}%", s.cpu_usage_pct),
            )
        }),
    );
    gauge(
        frame,
        meters[1],
        "RAM",
        stats.filter(|s| s.ram_total_gib > 0.0).map(|s| {
            (
                s.ram_used_gib / s.ram_total_gib,
                format!("{:.1}/{:.1} GiB", s.ram_used_gib, s.ram_total_gib),
            )
        }),
    );
    let disk = data.disks.first();
    gauge(
        frame,
        meters[2],
        "Disk",
        disk.map(|d| {
            (
                d.use_pct as f64 / 100.0,
                format!(
                    "{:.1}/{:.1} GiB",
                    d.used_bytes as f64 / GIB,
                    d.total_bytes as f64 / GIB
                ),
            )
        }),
    );

    let links = data
        .interfaces
        .iter()
        .filter(|interface| interface.name != "lo")
        .map(|interface| format!("{} {}", interface.name, interface.addresses.join(",")))
        .collect::<Vec<_>>()
        .join(" · ");
    frame.render_widget(
        Paragraph::new(format!("{}  |  {links}", gateway_status(data)))
            .block(panel("Network & Gateway")),
        areas[1],
    );

    let rows = data.tenants.iter().map(|tenant| {
        let health = match tenant.health {
            0 => "Healthy",
            1 => "Degraded",
            2 => "Failed",
            _ => "Unknown",
        };
        vec![
            tenant.name.clone(),
            tenant.network_cidr.clone(),
            tenant.vm_count.to_string(),
            health.into(),
        ]
    });
    table(
        frame,
        areas[2],
        "Tenants",
        ["NAME", "NETWORK", "VMS", "HEALTH"],
        [25, 30, 15, 30],
        rows,
        Some(selected),
    );

    let tenant = selected
        .selected()
        .and_then(|index| data.tenants.get(index));
    let rows = data
        .workloads
        .iter()
        .filter(|workload| {
            tenant.is_none_or(|tenant| {
                workload.tenant == tenant.name || workload.tenant == tenant.tenant_id
            })
        })
        .map(|w| {
            vec![
                w.name.clone(),
                w.tenant.clone(),
                workload_state_label(w.state).into(),
                available(&w.ip),
            ]
        });
    table(
        frame,
        areas[3],
        "Workloads",
        ["NAME", "TENANT", "STATE", "IP"],
        [30, 25, 20, 25],
        rows,
        None,
    );
}

fn workloads(frame: &mut Frame<'_>, area: Rect, data: &Snapshot, selected: &mut TableState) {
    let areas = Layout::vertical([Constraint::Min(4), Constraint::Length(5)]).split(area);
    let rows = data.workloads.iter().map(|w| {
        let (vcpus, ram) = w.resources.as_ref().map_or(("-".into(), "-".into()), |r| {
            (r.vcpus.to_string(), format!("{} MiB", r.memory_mb_max))
        });
        vec![
            w.name.clone(),
            w.tenant.clone(),
            workload_state_label(w.state).into(),
            vcpus,
            ram,
            available(&w.ip),
            available(&w.ports.join(", ")),
            w.workload_id.clone(),
        ]
    });
    table(
        frame,
        areas[0],
        "Workloads",
        [
            "NAME", "TENANT", "STATE", "VCPUS", "RAM", "IP", "PORTS", "ID",
        ],
        [12, 12, 10, 6, 10, 14, 14, 22],
        rows,
        Some(selected),
    );
    if let Some(w) = selected
        .selected()
        .and_then(|index| data.workloads.get(index))
    {
        frame.render_widget(
            Paragraph::new(format!(
                "{}  {}\nID {}   IP {}   Ports {}\nVSOCK CID {}   Age {}",
                w.name,
                w.image,
                w.workload_id,
                available(&w.ip),
                available(&w.ports.join(", ")),
                format_workload_cid(w.vsock_cid),
                format_workload_age(
                    w,
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                ),
            ))
            .wrap(Wrap { trim: true })
            .block(panel("Selected Workload")),
            areas[1],
        );
    }
}

fn node_logs(frame: &mut Frame<'_>, area: Rect, data: &Snapshot, selected: &mut TableState) {
    let areas = Layout::vertical([Constraint::Min(4), Constraint::Length(5)]).split(area);
    let rows = data.logs.iter().map(|log| {
        let timestamp = chrono::DateTime::from_timestamp_nanos(log.timestamp_ns as i64)
            .format("%H:%M:%S%.3f")
            .to_string();
        let level = match machine::LogLevel::try_from(log.level) {
            Ok(machine::LogLevel::Debug) => "DEBUG",
            Ok(machine::LogLevel::Warn) => "WARN",
            Ok(machine::LogLevel::Error) => "ERROR",
            _ => "INFO",
        };
        vec![
            timestamp,
            log.service.clone(),
            level.into(),
            log.message.clone(),
        ]
    });
    table(
        frame,
        areas[0],
        "Node Logs (UTC)",
        ["TIME", "SERVICE", "LEVEL", "MESSAGE"],
        [14, 18, 7, 61],
        rows,
        Some(selected),
    );
    if let Some(log) = selected.selected().and_then(|index| data.logs.get(index)) {
        frame.render_widget(
            Paragraph::new(log.message.as_str())
                .wrap(Wrap { trim: true })
                .block(panel(&log.service)),
            areas[1],
        );
    }
}

fn network(frame: &mut Frame<'_>, area: Rect, data: &Snapshot, selected: &mut TableState) {
    let areas = Layout::vertical([
        Constraint::Length(3),
        Constraint::Percentage(50),
        Constraint::Min(4),
    ])
    .split(area);
    frame.render_widget(
        Paragraph::new(gateway_status(data)).block(panel("Gateway")),
        areas[0],
    );
    let rows = data.interfaces.iter().map(|link| {
        let stats = data.counters.iter().find(|stats| stats.name == link.name);
        let bytes = |value| format!("{:.1} MiB", value as f64 / (1024.0 * 1024.0));
        let state = match network::InterfaceState::try_from(link.state) {
            Ok(network::InterfaceState::Up) => "Up",
            Ok(network::InterfaceState::Down) => "Down",
            _ => "-",
        };
        vec![
            link.name.clone(),
            state.into(),
            available(&link.addresses.join(", ")),
            stats.map_or("-".into(), |s| bytes(s.rx_bytes)),
            stats.map_or("-".into(), |s| bytes(s.tx_bytes)),
        ]
    });
    table(
        frame,
        areas[1],
        "Interfaces",
        ["NAME", "STATE", "ADDRESSES", "RX", "TX"],
        [16, 10, 46, 14, 14],
        rows,
        Some(selected),
    );
    let rows = data.flight.iter().map(|event| {
        let protocol = match network::FlightRecorderProtocol::try_from(event.protocol) {
            Ok(network::FlightRecorderProtocol::Tcp) => "TCP",
            Ok(network::FlightRecorderProtocol::Udp) => "UDP",
            _ => "-",
        };
        let kind = match network::FlightRecorderEventType::try_from(event.event_type) {
            Ok(network::FlightRecorderEventType::Connect) => "Connect",
            Ok(network::FlightRecorderEventType::UdpSendto) => "UDP Send",
            Ok(network::FlightRecorderEventType::DnsQuery) => "DNS Query",
            _ => "-",
        };
        vec![
            event.pid.to_string(),
            protocol.into(),
            format!("{}:{}", event.destination_ip, event.destination_port),
            kind.into(),
        ]
    });
    table(
        frame,
        areas[2],
        "Flight Recorder",
        ["PID", "PROTO", "DESTINATION", "EVENT"],
        [16, 14, 45, 25],
        rows,
        None,
    );
}

fn storage(frame: &mut Frame<'_>, area: Rect, data: &Snapshot, selected: &mut TableState) {
    let areas = Layout::vertical([
        Constraint::Percentage(30),
        Constraint::Min(4),
        Constraint::Length(4),
    ])
    .split(area);
    let nas = data.nas.iter().map(|mount| {
        vec![
            mount.name.clone(),
            mount.tenant_id.clone(),
            format!("{}:{}", mount.server, mount.share),
            mount.state.clone(),
            available(&mount.mount_point),
        ]
    });
    table(
        frame,
        areas[0],
        "NAS Endpoints",
        ["NAS", "TENANT", "ENDPOINT", "STATE", "MOUNT"],
        [15, 15, 30, 15, 25],
        nas,
        None,
    );
    let volumes = data.volumes.iter().map(|v| {
        vec![
            v.name.clone(),
            v.tenant_id.clone(),
            available(&v.backend),
            available(&v.device_path),
            available(&v.attached_to.join(", ")),
        ]
    });
    table(
        frame,
        areas[1],
        "Volumes",
        ["VOLUME", "TENANT", "BACKEND", "DEVICE", "ATTACHED TO"],
        [20, 15, 10, 25, 30],
        volumes,
        Some(selected),
    );
    if let Some(v) = selected
        .selected()
        .and_then(|index| data.volumes.get(index))
    {
        let endpoint = data
            .nas
            .iter()
            .find(|mount| mount.nas_id == v.nas_id)
            .map(|mount| format!("{}:{}", mount.server, mount.share))
            .unwrap_or_default();
        frame.render_widget(
            Paragraph::new(format!(
                "{} {}\nLoop {}  Device {}",
                available(&v.backing_path),
                endpoint,
                available(&v.loop_device),
                available(&v.device_path)
            ))
            .wrap(Wrap { trim: true })
            .block(panel("Selected Volume")),
            areas[2],
        );
    }
}

fn gateway_status(data: &Snapshot) -> String {
    let published: usize = data
        .workloads
        .iter()
        .filter(|w| w.state == workload::WorkloadState::Running as i32)
        .map(|w| w.ports.len())
        .sum();
    data.gateway.as_ref().map_or_else(
        || format!("Gateway unavailable  ·  {published} published ports"),
        |status| {
            format!(
                "eBPF {}  ·  {} rules  ·  {published} published ports",
                if status.ebpf_loaded {
                    "loaded"
                } else {
                    "inactive"
                },
                status.active_rules
            )
        },
    )
}

fn gauge(frame: &mut Frame<'_>, area: Rect, title: &str, value: Option<(f64, String)>) {
    let (fraction, label) = value.unwrap_or((0.0, "Unavailable".into()));
    let color = if fraction >= 0.9 {
        Color::Red
    } else if fraction >= 0.7 {
        Color::Yellow
    } else {
        Color::Green
    };
    frame.render_widget(
        Gauge::default()
            .block(panel(title))
            .ratio(fraction.clamp(0.0, 1.0))
            .label(label)
            .gauge_style(Style::default().fg(color)),
        area,
    );
}

fn table<const N: usize>(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    headers: [&str; N],
    widths: [u16; N],
    rows: impl Iterator<Item = Vec<String>>,
    selected: Option<&mut TableState>,
) {
    let table = Table::new(rows.map(Row::new), widths.map(Constraint::Percentage))
        .header(
            Row::new(headers).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        )
        .block(panel(title))
        .row_highlight_style(Style::default().bg(Color::Blue).fg(Color::White));
    if let Some(state) = selected {
        frame.render_stateful_widget(table, area, state);
    } else {
        frame.render_widget(table, area);
    }
}

fn panel(title: &str) -> Block<'_> {
    Block::bordered()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
}

fn available(value: &str) -> String {
    if value.is_empty() {
        "-".into()
    } else {
        value.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_live_dashboard_and_all_tabs_with_selection() {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        let mut app = App::new("node-1".into());
        app.data.telemetry = Some(machine::StatsEvent {
            cpu_usage_pct: 38.0,
            ram_used_gib: 2.0,
            ram_total_gib: 8.0,
            ..Default::default()
        });
        app.data.disks.push(machine::DiskUsageEntry {
            total_bytes: 32 << 30,
            used_bytes: 8 << 30,
            use_pct: 25.0,
            ..Default::default()
        });
        app.data.tenants.push(tenant::TenantStatus {
            name: "demo".into(),
            vm_count: 1,
            network_cidr: "10.42.0.0/24".into(),
            ..Default::default()
        });
        app.data.workloads.push(workload::WorkloadInfo {
            name: "app".into(),
            tenant: "demo".into(),
            workload_id: "workload-1".into(),
            state: workload::WorkloadState::Running as i32,
            ip: "10.42.0.2".into(),
            ports: vec!["8080:80".into()],
            vsock_cid: Some(42),
            age_seconds: Some(15),
            ..Default::default()
        });
        app.data.logs.push(machine::LogEvent {
            service: "containerd".into(),
            message: "ready to serve".into(),
            ..Default::default()
        });
        app.data.interfaces.push(network::NetworkInterface {
            name: "ktb42".into(),
            addresses: vec!["10.42.0.1/24".into()],
            ..Default::default()
        });
        app.data.gateway = Some(gateway::GatewayStatusResponse {
            active_rules: 7,
            ..Default::default()
        });
        app.data.volumes.push(storage::VolumeInfo {
            name: "data".into(),
            ..Default::default()
        });
        for (tab, expected) in [
            (
                0,
                vec!["38.0%", "2.0/8.0 GiB", "8.0/32.0 GiB", "VMS", "demo", "app"],
            ),
            (
                1,
                vec![
                    "workload-1",
                    "10.42.0.2",
                    "8080:80",
                    "Running",
                    "VSOCK CID 42",
                    "Age 15s",
                ],
            ),
            (2, vec!["containerd", "ready to serve"]),
            (3, vec!["7 rules", "1 published ports", "ktb42"]),
            (4, vec!["Volumes", "data"]),
        ] {
            app.tab = tab;
            app.select(0);
            terminal.draw(|frame| render(frame, &mut app)).unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            for value in expected {
                assert!(text.contains(value), "tab {tab} did not render {value}");
            }
            assert_eq!(app.selection[tab].selected(), Some(0));
        }
    }
}
