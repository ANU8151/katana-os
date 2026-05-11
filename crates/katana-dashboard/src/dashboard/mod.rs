pub mod app;
pub mod layout;
pub mod panels;

use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;

use app::{ActiveTab, App};
use crate::connections::ConnWatch;
use crate::service_status::read_all;
use crate::system_info::SystemInfo;
use layout::DashboardLayout;
use panels::log_panel::LogEntry;
use panels::network_panel::NetworkData;
use panels::storage_panel::StorageData;

/// Run the TUI dashboard until 'q' is pressed or no TTY is available.
///
/// Returns `Ok(true)` if the user pressed 'q' (requesting graceful shutdown).
pub async fn run(
    sys_info: SystemInfo,
    mut kmsg_rx: mpsc::Receiver<LogEntry>,
    conn_rx: ConnWatch,
) -> anyhow::Result<bool> {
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

    let mut app = App::new(read_all());
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        // ── Pre-compute per-frame data ─────────────────────────────────────────
        app.drain_kmsg(&mut kmsg_rx);
        let info = sys_info.read_blocking();

        // Only read tab-specific data for the visible tab.
        let net_data: Option<NetworkData> =
            (app.active_tab == ActiveTab::Network).then(NetworkData::read);
        let storage_data: Option<StorageData> =
            (app.active_tab == ActiveTab::Storage).then(StorageData::read);

        // Borrow connection snapshot — watch::Ref is a shared read lock, zero-copy.
        let conn_snapshot = conn_rx.borrow();

        // Snapshot values that the draw closure needs by value/reference.
        // active_tab and scroll are Copy; services and log_panel are referenced.
        let active_tab = app.active_tab;
        let scroll = app.scroll_offset;
        let services = &app.services;
        let log_panel = &app.log_panel;

        // ── Render (single draw pass) ──────────────────────────────────────────
        terminal.draw(|frame| {
            let layout = DashboardLayout::compute(frame.area());

            // Fixed top section — always visible regardless of active tab
            panels::top_bar::render(frame, layout.top_bar, &info);
            panels::info_panels::render_left(frame, layout.info_left, &info, services);
            panels::info_panels::render_middle(frame, layout.info_middle, &info, services);
            panels::info_panels::render_right(frame, layout.info_right, &info);
            panels::resource_bar::render_cpu(frame, layout.cpu_gauge, &info);
            panels::resource_bar::render_ram(frame, layout.ram_gauge, &info);

            // Tab selector bar
            panels::tab_bar::render(frame, layout.tab_bar, active_tab);

            // Dynamic tab content
            match active_tab {
                ActiveTab::Logs => log_panel.render(frame, layout.tab_content),
                ActiveTab::Network => {
                    if let Some(ref nd) = net_data {
                        panels::network_panel::render(frame, layout.tab_content, nd);
                    }
                }
                ActiveTab::Storage => {
                    if let Some(ref sd) = storage_data {
                        panels::storage_panel::render(frame, layout.tab_content, sd);
                    }
                }
                ActiveTab::Services => {
                    panels::services_panel::render(
                        frame,
                        layout.tab_content,
                        services,
                        scroll,
                    );
                }
                ActiveTab::Connections => {
                    panels::connections_panel::render(
                        frame,
                        layout.tab_content,
                        &conn_snapshot,
                    );
                }
            }

            // Footer keybinds
            panels::footer::render(frame, layout.footer);
        })?;

        // Release the borrow before awaiting so it doesn't cross an await point.
        drop(conn_snapshot);

        // ── Event loop ─────────────────────────────────────────────────────────
        tokio::select! {
            _ = tick.tick() => {
                app.refresh_services();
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
                                    app.quit_requested = true;
                                    break;
                                }
                                KeyCode::Char(c @ '1'..='5') => {
                                    if let Some(tab) = ActiveTab::from_char(c) {
                                        app.switch_tab(tab);
                                    }
                                }
                                KeyCode::Up => app.scroll_up(),
                                KeyCode::Down => app.scroll_down(),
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

    Ok(app.quit_requested)
}
