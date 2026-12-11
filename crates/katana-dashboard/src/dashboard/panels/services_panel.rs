use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};
use ratatui::Frame;

use crate::service_status::{ServiceStatus, StateKind};

/// Static list of katana-init internal controllers.
/// These are long-running tokio tasks inside PID 1; they don't appear as
/// separate processes.  We show them as "controller" entries alongside the
/// managed service processes from service-status.json.
const CONTROLLERS: &[(&str, &str)] = &[
    ("NetworkLinkController", "AF_NETLINK RTMGRP_LINK watcher"),
    ("DhcpController", "Reacts to link UP/DOWN → dhcp_acquire()"),
    (
        "ConnectivityController",
        "UDP probe to DHCP DNS/gateway every 30 s",
    ),
    ("ServiceReconciler", "Dependency-driven service lifecycle"),
    (
        "PowerController",
        "evdev KEY_POWER watcher → ACPI power-off (OS thread)",
    ),
];

pub fn render(frame: &mut Frame, area: Rect, services: &[ServiceStatus], scroll: usize) {
    let svc_height = (services.len() as u16 + 3).min(area.height / 2).max(5);
    let chunks =
        Layout::vertical([Constraint::Length(svc_height), Constraint::Fill(1)]).split(area);

    render_processes(frame, chunks[0], services, scroll);
    render_controllers(frame, chunks[1]);
}

fn render_processes(frame: &mut Frame, area: Rect, services: &[ServiceStatus], scroll: usize) {
    let visible = area.height.saturating_sub(3) as usize; // subtract header + borders
    let total = services.len();
    let start = scroll.min(total.saturating_sub(visible));

    let header = Row::new(["SERVICE", "PID", "STATE", "RESTARTS"]).style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row<'_>> = services
        .iter()
        .skip(start)
        .take(visible)
        .map(|svc| {
            let (state_str, state_color) = match svc.kind() {
                StateKind::Disabled => ("disabled".to_string(), Color::DarkGray),
                StateKind::Running => (svc.state.clone(), Color::Green),
                StateKind::Pending => ("pending".to_string(), Color::Yellow),
                StateKind::Restarting => (svc.state.clone(), Color::Yellow),
                StateKind::Stopped => ("stopped".to_string(), Color::Red),
                StateKind::Failed => (svc.state.clone(), Color::Red),
            };
            let pid = if svc.pid == 0 {
                "-".to_string()
            } else {
                svc.pid.to_string()
            };

            Row::new(vec![
                Cell::from(svc.name.clone()).style(Style::default().fg(Color::Cyan)),
                Cell::from(pid).style(Style::default().fg(Color::DarkGray)),
                Cell::from(state_str).style(Style::default().fg(state_color)),
                Cell::from(svc.restart_count.to_string())
                    .style(Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Min(20),
        Constraint::Length(7),
        Constraint::Min(16),
        Constraint::Length(8),
    ];

    let title = if total > visible {
        format!(" MANAGED SERVICES ({total} total, ↑↓ scroll) ")
    } else {
        " MANAGED SERVICES ".to_string()
    };

    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(table, area);
}

fn render_controllers(frame: &mut Frame, area: Rect) {
    let lines: Vec<Line<'static>> = CONTROLLERS
        .iter()
        .map(|(name, desc)| {
            Line::from(vec![
                Span::styled("● ", Style::default().fg(Color::Green)),
                Span::styled(
                    format!("{name:<28}", name = *name),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(*desc, Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();

    let widget = Paragraph::new(lines).block(
        Block::default()
            .title(" KATANA-INIT CONTROLLERS (tokio tasks in PID 1) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(widget, area);
}
