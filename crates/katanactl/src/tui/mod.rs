use std::io;
use std::time::{Duration, Instant};

use crossterm::{
    event::{self, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, List, ListItem, ListState, Paragraph, Row, Table},
    Frame, Terminal,
};

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};

struct TenantRow {
    name: String,
    network: String,
    vm_count: u32,
    health: String,
    volumes: Vec<TenantVolumeRow>,
}

struct TenantVolumeRow {
    name: String,
    backing_path: String,
    loop_device: String,
    device_path: String,
    attached_to: String,
}

struct FlightRecorderRow {
    time: String,
    pid: u32,
    protocol: String,
    destination: String,
    event: String,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum View {
    Tenants,
    FlightRecorder,
}

struct App {
    endpoint: String,
    machine_status: String,
    tenants: Vec<TenantRow>,
    flight_events: Vec<FlightRecorderRow>,
    flight_error: Option<String>,
    selected: usize,
    view: View,
    last_storage_refresh: Instant,
}

struct TerminalSession;

impl TerminalSession {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(Self)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

pub async fn run(client: &mut KatanaClient, endpoint: String) -> Result<()> {
    let mut app = load_app(client, endpoint).await?;
    run_terminal(client, &mut app).await
}

async fn load_app(client: &mut KatanaClient, endpoint: String) -> Result<App> {
    let version = client
        .machine
        .get_version(katana_proto::machine::VersionRequest {})
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    let boot = client
        .machine
        .get_boot_status(katana_proto::machine::BootStatusRequest {})
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    let tenant_resp = client
        .tenant
        .list_tenants(katana_proto::tenant::ListTenantsRequest {})
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    let volume_resp = client
        .storage
        .list_volumes(katana_proto::storage::ListVolumesRequest {
            tenant_id: String::new(),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    let tenants = tenant_resp
        .tenants
        .into_iter()
        .map(|tenant| TenantRow {
            volumes: volume_rows_for_tenant(&tenant.name, &volume_resp.volumes),
            name: tenant.name,
            network: tenant.network_cidr,
            vm_count: tenant.vm_count,
            health: match tenant.health {
                0 => "Healthy",
                1 => "Degraded",
                2 => "Failed",
                _ => "Unknown",
            }
            .to_string(),
        })
        .collect();

    let (flight_events, flight_error) = load_flight_recorder(client).await;

    Ok(App {
        endpoint,
        machine_status: format!(
            "v{} | kernel {} | slot {} | confirmed {} | attempts {}",
            version.version, version.kernel_version, boot.slot, boot.confirmed, boot.attempt_count
        ),
        tenants,
        flight_events,
        flight_error,
        selected: 0,
        view: View::Tenants,
        last_storage_refresh: Instant::now(),
    })
}

async fn run_terminal(client: &mut KatanaClient, app: &mut App) -> Result<()> {
    let _session = TerminalSession::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    loop {
        if app.last_storage_refresh.elapsed() >= Duration::from_secs(2) {
            refresh_storage(client, app).await;
        }

        terminal.draw(|frame| render(frame, app))?;

        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(key) = event::read()? {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Char('t') => app.view = View::Tenants,
                    KeyCode::Char('f') => {
                        let (events, error) = load_flight_recorder(client).await;
                        app.flight_events = events;
                        app.flight_error = error;
                        app.view = View::FlightRecorder;
                    }
                    KeyCode::Char('j') | KeyCode::Down => app.select_next(),
                    KeyCode::Char('k') | KeyCode::Up => app.select_previous(),
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

async fn load_flight_recorder(
    client: &mut KatanaClient,
) -> (Vec<FlightRecorderRow>, Option<String>) {
    let response = match client
        .network
        .get_flight_recorder_snapshot(katana_proto::network::GetFlightRecorderSnapshotRequest {})
        .await
    {
        Ok(response) => response.into_inner(),
        Err(error) => return (Vec::new(), Some(error.to_string())),
    };

    let events = response
        .events
        .into_iter()
        .rev()
        .map(|event| FlightRecorderRow {
            time: format_timestamp(event.timestamp_ns),
            pid: event.pid,
            protocol: protocol_label(event.protocol).to_string(),
            destination: format!("{}:{}", event.destination_ip, event.destination_port),
            event: event_type_label(event.event_type).to_string(),
        })
        .collect();

    (events, None)
}

async fn refresh_storage(client: &mut KatanaClient, app: &mut App) {
    let Ok(response) = client
        .storage
        .list_volumes(katana_proto::storage::ListVolumesRequest {
            tenant_id: String::new(),
        })
        .await
    else {
        app.last_storage_refresh = Instant::now();
        return;
    };

    let volumes = response.into_inner().volumes;
    for tenant in &mut app.tenants {
        tenant.volumes = volume_rows_for_tenant(&tenant.name, &volumes);
    }
    app.last_storage_refresh = Instant::now();
}

fn volume_rows_for_tenant(
    tenant_name: &str,
    volumes: &[katana_proto::storage::VolumeInfo],
) -> Vec<TenantVolumeRow> {
    volumes
        .iter()
        .filter(|volume| volume.tenant_id == tenant_name && !volume.attached_to.is_empty())
        .map(|volume| TenantVolumeRow {
            name: volume.name.clone(),
            backing_path: volume.backing_path.clone(),
            loop_device: empty_dash(&volume.loop_device),
            device_path: empty_dash(&volume.device_path),
            attached_to: volume.attached_to.join(", "),
        })
        .collect()
}

fn render(frame: &mut Frame<'_>, app: &mut App) {
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(frame.area());

    let header = Paragraph::new(vec![
        Line::from(vec![
            Span::styled("Endpoint: ", Style::default().fg(Color::Cyan)),
            Span::raw(app.endpoint.as_str()),
        ]),
        Line::from(vec![
            Span::styled("Machine:  ", Style::default().fg(Color::Cyan)),
            Span::raw(app.machine_status.as_str()),
        ]),
    ])
    .block(Block::default().title("Katana").borders(Borders::ALL));
    frame.render_widget(header, areas[0]);

    match app.view {
        View::Tenants => render_tenants(frame, areas[1], app),
        View::FlightRecorder => render_flight_recorder(frame, areas[1], app),
    }

    let footer = Paragraph::new("q/Esc quit | t tenants | f flight recorder/refresh | j/k move")
        .style(Style::default().fg(Color::DarkGray))
        .block(Block::default().borders(Borders::ALL));
    frame.render_widget(footer, areas[2]);
}

fn render_tenants(frame: &mut Frame<'_>, area: ratatui::layout::Rect, app: &mut App) {
    let tenant_areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(8)])
        .split(area);

    let items: Vec<ListItem> = if app.tenants.is_empty() {
        vec![ListItem::new("No tenants found")]
    } else {
        app.tenants
            .iter()
            .map(|tenant| {
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{:<24}", tenant.name),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!("{:<20}", tenant.network)),
                    Span::raw(format!("{:<8}", tenant.vm_count)),
                    Span::raw(format!("{:<12}", tenant.health)),
                    Span::raw(format!("{} volume(s)", tenant.volumes.len())),
                ]))
            })
            .collect()
    };

    let mut state = ListState::default();
    if !app.tenants.is_empty() {
        state.select(Some(app.selected));
    }

    let tenants = List::new(items)
        .block(
            Block::default()
                .title("Tenants  NAME                    NETWORK             VMS     HEALTH      STORAGE")
                .borders(Borders::ALL),
        )
        .highlight_style(Style::default().bg(Color::Blue).fg(Color::White));
    frame.render_stateful_widget(tenants, tenant_areas[0], &mut state);

    render_selected_tenant_storage(frame, tenant_areas[1], app);
}

fn render_selected_tenant_storage(frame: &mut Frame<'_>, area: ratatui::layout::Rect, app: &App) {
    let Some(tenant) = app.tenants.get(app.selected) else {
        let empty = Paragraph::new("No tenant selected")
            .style(Style::default().fg(Color::DarkGray))
            .block(
                Block::default()
                    .title("Attached Storage")
                    .borders(Borders::ALL),
            );
        frame.render_widget(empty, area);
        return;
    };

    let rows = if tenant.volumes.is_empty() {
        vec![Row::new(vec![Cell::from(
            "No attached image-backed volumes",
        )])]
    } else {
        tenant
            .volumes
            .iter()
            .map(|volume| {
                Row::new(vec![
                    Cell::from(volume.name.clone()),
                    Cell::from(volume.backing_path.clone()),
                    Cell::from(volume.loop_device.clone()),
                    Cell::from(volume.device_path.clone()),
                    Cell::from(volume.attached_to.clone()),
                ])
            })
            .collect()
    };

    let table = Table::new(
        rows,
        [
            Constraint::Length(16),
            Constraint::Min(28),
            Constraint::Length(12),
            Constraint::Length(24),
            Constraint::Length(20),
        ],
    )
    .header(
        Row::new(["Volume", "Sparse Image", "Loop", "Device", "Workloads"]).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::default()
            .title(format!("Attached Storage: {}", tenant.name))
            .borders(Borders::ALL),
    );
    frame.render_widget(table, area);
}

fn render_flight_recorder(frame: &mut Frame<'_>, area: ratatui::layout::Rect, app: &App) {
    if let Some(error) = &app.flight_error {
        let message = Paragraph::new(error.as_str())
            .style(Style::default().fg(Color::Yellow))
            .block(
                Block::default()
                    .title("Flight Recorder")
                    .borders(Borders::ALL),
            );
        frame.render_widget(message, area);
        return;
    }

    let rows = if app.flight_events.is_empty() {
        vec![Row::new(vec![Cell::from("No flight recorder events")])]
    } else {
        app.flight_events
            .iter()
            .map(|event| {
                Row::new(vec![
                    Cell::from(event.time.clone()),
                    Cell::from(event.pid.to_string()),
                    Cell::from(event.protocol.clone()),
                    Cell::from(event.destination.clone()),
                    Cell::from(event.event.clone()),
                ])
            })
            .collect()
    };

    let table = Table::new(
        rows,
        [
            Constraint::Length(14),
            Constraint::Length(8),
            Constraint::Length(7),
            Constraint::Length(24),
            Constraint::Min(12),
        ],
    )
    .header(
        Row::new(["Time", "PID", "Proto", "Destination", "Event"]).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::default()
            .title("Flight Recorder")
            .borders(Borders::ALL),
    );
    frame.render_widget(table, area);
}

fn format_timestamp(timestamp_ns: u64) -> String {
    let secs = timestamp_ns / 1_000_000_000;
    let millis = timestamp_ns % 1_000_000_000 / 1_000_000;
    format!("{secs}.{millis:03}s")
}

fn protocol_label(protocol: i32) -> &'static str {
    match katana_proto::network::FlightRecorderProtocol::try_from(protocol) {
        Ok(katana_proto::network::FlightRecorderProtocol::Tcp) => "TCP",
        Ok(katana_proto::network::FlightRecorderProtocol::Udp) => "UDP",
        _ => "-",
    }
}

fn event_type_label(event_type: i32) -> &'static str {
    match katana_proto::network::FlightRecorderEventType::try_from(event_type) {
        Ok(katana_proto::network::FlightRecorderEventType::Connect) => "connect",
        Ok(katana_proto::network::FlightRecorderEventType::UdpSendto) => "udp_sendto",
        Ok(katana_proto::network::FlightRecorderEventType::DnsQuery) => "dns_query",
        _ => "unknown",
    }
}

fn empty_dash(value: &str) -> String {
    if value.is_empty() {
        "-".to_string()
    } else {
        value.to_string()
    }
}

impl App {
    fn select_next(&mut self) {
        if self.tenants.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.tenants.len();
    }

    fn select_previous(&mut self) {
        if self.tenants.is_empty() {
            return;
        }
        self.selected = self
            .selected
            .checked_sub(1)
            .unwrap_or_else(|| self.tenants.len() - 1);
    }
}
