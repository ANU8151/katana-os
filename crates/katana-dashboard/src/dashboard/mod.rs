pub mod layout;
pub mod panels;

use std::collections::HashMap;
use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use crate::service_status::{read_all, ServiceStatus};
use crate::system_info::SystemInfo;
use layout::DashboardLayout;
use panels::log_panel::{LogEntry, LogLevel, LogPanel};
use panels::tenant_panel::TenantPanel;

/// Which bottom panel is currently focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePanel {
    Tenants,
    Logs,
}

/// Run the TUI dashboard until 'q' is pressed or no TTY is available.
///
/// Returns `Ok(true)` if the user pressed 'q' (requesting graceful shutdown).
pub async fn run(sys_info: SystemInfo) -> anyhow::Result<bool> {
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = io::stdout().execute(LeaveAlternateScreen);
        let _ = disable_raw_mode();
        original_hook(info);
    }));

    enable_raw_mode()?;
    io::stdout().execute(EnterAlternateScreen)?;

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut log_panel = LogPanel::new();
    let mut tenant_panel = TenantPanel::new();
    let mut active_panel = ActivePanel::Tenants;
    let mut services: Vec<ServiceStatus> = read_all();
    // Track previous states to detect changes and emit log entries.
    let mut prev_states: HashMap<String, String> = services
        .iter()
        .map(|s| (s.name.clone(), s.state.clone()))
        .collect();
    #[allow(unused_assignments)]
    let mut quit_requested = false;

    log_panel.push(LogEntry {
        timestamp: chrono::Utc::now(),
        service: "dashboard".into(),
        level: LogLevel::Info,
        message: "katana-dashboard started".into(),
    });

    let mut tick_interval = tokio::time::interval(Duration::from_secs(2));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let info_data = sys_info.read_blocking();

        terminal.draw(|frame| {
            let layout = DashboardLayout::compute(frame.area());

            panels::top_bar::render(frame, layout.top_bar, &info_data);
            panels::info_panels::render_left(frame, layout.left_panel, &info_data, &services);
            panels::info_panels::render_middle(frame, layout.middle_panel, &services);
            panels::info_panels::render_right(frame, layout.right_panel, &info_data);
            panels::resource_bar::render_cpu(frame, layout.cpu_gauge, &info_data);
            panels::resource_bar::render_ram(frame, layout.ram_gauge, &info_data);
            tenant_panel.render(frame, layout.tenant_panel);
            log_panel.render(frame, layout.log_panel);
            panels::footer::render(frame, layout.footer, &active_panel);
        })?;

        tokio::select! {
            _ = tick_interval.tick() => {
                // Refresh service status from the file written by katana-init.
                let new_services = read_all();
                for svc in &new_services {
                    let prev = prev_states
                        .entry(svc.name.clone())
                        .or_insert_with(|| svc.state.clone());
                    if *prev != svc.state {
                        log_panel.push_state_change(&svc.name, prev, &svc.state);
                        *prev = svc.state.clone();
                    }
                }
                services = new_services;
            }

            input = tokio::task::spawn_blocking(|| {
                event::poll(Duration::from_millis(50))
                    .ok()
                    .and_then(|ready| if ready { event::read().ok() } else { None })
            }) => {
                if let Ok(Some(evt)) = input {
                    match evt {
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            match key.code {
                                KeyCode::Char('q') | KeyCode::Char('Q') => {
                                    quit_requested = true;
                                    break;
                                }
                                KeyCode::Tab => {
                                    active_panel = match active_panel {
                                        ActivePanel::Tenants => ActivePanel::Logs,
                                        ActivePanel::Logs => ActivePanel::Tenants,
                                    };
                                }
                                KeyCode::Up => match active_panel {
                                    ActivePanel::Logs => log_panel.scroll_up(),
                                    ActivePanel::Tenants => tenant_panel.previous(),
                                },
                                KeyCode::Down => match active_panel {
                                    ActivePanel::Logs => log_panel.scroll_down(),
                                    ActivePanel::Tenants => tenant_panel.next(),
                                },
                                _ => {}
                            }
                        }
                        Event::Resize(_, _) => {}
                        _ => {}
                    }
                }
            }
        }
    }

    io::stdout().execute(LeaveAlternateScreen)?;
    disable_raw_mode()?;

    Ok(quit_requested)
}
