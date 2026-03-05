pub mod layout;
pub mod panels;
pub mod system_info;

use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::broadcast;

use crate::services::{ServiceEvent, ServiceState};
use layout::DashboardLayout;
use panels::log_panel::LogPanel;
use panels::tenant_panel::TenantPanel;
use system_info::SystemInfo;

/// Which bottom panel is currently focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePanel {
    Tenants,
    Logs,
}

/// Run the TUI dashboard until 'q' is pressed or a shutdown signal arrives.
///
/// Returns `true` if the user pressed 'q' (requesting graceful shutdown).
pub async fn run(
    mut events_rx: broadcast::Receiver<ServiceEvent>,
    sys_info: SystemInfo,
    service_snapshot: Vec<(String, ServiceState)>,
) -> anyhow::Result<bool> {
    // Install a panic hook that restores the terminal before printing the panic.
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
    let mut services = service_snapshot;
    let mut quit_requested = false;

    let mut tick_interval = tokio::time::interval(Duration::from_secs(2));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Push an initial log entry so the panel isn't empty.
    log_panel.push(panels::log_panel::LogEntry {
        timestamp: chrono::Utc::now(),
        service: "init".into(),
        level: panels::log_panel::LogLevel::Info,
        message: "dashboard started".into(),
    });

    loop {
        // ── Draw ─────────────────────────────────────────────────────────
        let info_data = sys_info.read_blocking();

        terminal.draw(|frame| {
            let layout = DashboardLayout::compute(frame.area());

            panels::top_bar::render(frame, layout.top_bar, &info_data);

            panels::info_panels::render_left(
                frame,
                layout.left_panel,
                &info_data,
                &services,
            );
            panels::info_panels::render_middle(frame, layout.middle_panel, &services);
            panels::info_panels::render_right(frame, layout.right_panel, &info_data);

            panels::resource_bar::render_cpu(frame, layout.cpu_gauge, &info_data);
            panels::resource_bar::render_ram(frame, layout.ram_gauge, &info_data);

            tenant_panel.render(frame, layout.tenant_panel);
            log_panel.render(frame, layout.log_panel);

            panels::footer::render(frame, layout.footer, &active_panel);
        })?;

        // ── Event handling ───────────────────────────────────────────────
        tokio::select! {
            // Tick: refresh (SystemInfo refreshes itself; we just redraw).
            _ = tick_interval.tick() => {}

            // Crossterm input events (polled with short timeout to stay non-blocking).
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
                        Event::Resize(_, _) => {
                            // Layout recalculates automatically on next draw().
                        }
                        _ => {}
                    }
                }
            }

            // Service events from the supervisor.
            event = events_rx.recv() => {
                match event {
                    Ok(svc_event) => {
                        // Update local service state snapshot.
                        for (name, state) in &mut services {
                            if *name == svc_event.name {
                                *state = svc_event.new_state.clone();
                            }
                        }
                        log_panel.push_event(&svc_event);
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        log_panel.push(panels::log_panel::LogEntry {
                            timestamp: chrono::Utc::now(),
                            service: "dashboard".into(),
                            level: panels::log_panel::LogLevel::Warn,
                            message: format!("skipped {n} events (lagged)"),
                        });
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        break;
                    }
                }
            }
        }
    }

    // ── Cleanup ──────────────────────────────────────────────────────────
    io::stdout().execute(LeaveAlternateScreen)?;
    disable_raw_mode()?;

    Ok(quit_requested)
}
