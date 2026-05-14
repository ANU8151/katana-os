use std::io;
use std::time::Duration;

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
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
    Frame, Terminal,
};

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};

struct TenantRow {
    name: String,
    network: String,
    vm_count: u32,
    health: String,
}

struct App {
    endpoint: String,
    machine_status: String,
    tenants: Vec<TenantRow>,
    selected: usize,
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
    run_terminal(&mut app)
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

    let tenants = tenant_resp
        .tenants
        .into_iter()
        .map(|tenant| TenantRow {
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

    Ok(App {
        endpoint,
        machine_status: format!(
            "v{} | kernel {} | slot {} | confirmed {} | attempts {}",
            version.version, version.kernel_version, boot.slot, boot.confirmed, boot.attempt_count
        ),
        tenants,
        selected: 0,
    })
}

fn run_terminal(app: &mut App) -> Result<()> {
    let _session = TerminalSession::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    loop {
        terminal.draw(|frame| render(frame, app))?;

        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(key) = event::read()? {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Char('j') | KeyCode::Down => app.select_next(),
                    KeyCode::Char('k') | KeyCode::Up => app.select_previous(),
                    _ => {}
                }
            }
        }
    }

    Ok(())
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
                    Span::raw(tenant.health.as_str()),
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
                .title("Tenants  NAME                    NETWORK             VMS     HEALTH")
                .borders(Borders::ALL),
        )
        .highlight_style(Style::default().bg(Color::Blue).fg(Color::White));
    frame.render_stateful_widget(tenants, areas[1], &mut state);

    let footer = Paragraph::new("q/Esc quit | j/k move")
        .style(Style::default().fg(Color::DarkGray))
        .block(Block::default().borders(Borders::ALL));
    frame.render_widget(footer, areas[2]);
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
