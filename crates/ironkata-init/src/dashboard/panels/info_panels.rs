use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use crate::dashboard::system_info::{MachineStage, SystemInfoData};
use crate::services::ServiceState;

fn key_span(label: &str) -> Span<'static> {
    Span::styled(
        format!(" {label:<14}"),
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    )
}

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

fn val_dim(s: &str) -> Span<'static> {
    Span::styled(s.to_string(), Style::default().fg(Color::DarkGray))
}

fn bool_span(val: bool) -> Span<'static> {
    if val {
        Span::styled("Yes", Style::default().fg(Color::Green))
    } else {
        Span::styled("No", Style::default().fg(Color::Red))
    }
}

/// Render the left info panel: UUID, hostname, cluster, stage, ready, secureboot.
pub fn render_left(
    frame: &mut Frame,
    area: Rect,
    info: &SystemInfoData,
    services: &[(String, ServiceState)],
) {
    let uuid_display = if info.uuid.len() > 8 {
        &info.uuid[..8]
    } else if info.uuid.is_empty() {
        "n/a"
    } else {
        &info.uuid
    };

    let all_running = services
        .iter()
        .all(|(_, s)| matches!(s, ServiceState::Running { .. }));

    let stage_span = match info.stage {
        MachineStage::Running => val_green("Running"),
        MachineStage::Booting => val_yellow("Booting"),
        MachineStage::Maintenance => val_yellow("Maintenance"),
        MachineStage::Rebooting => val_red("Rebooting"),
    };

    let lines = vec![
        Line::from(vec![key_span("UUID"), val_yellow(uuid_display)]),
        Line::from(vec![key_span("HOSTNAME"), val_cyan(&info.hostname)]),
        Line::from(vec![key_span("CLUSTER"), val_dim("standalone")]),
        Line::from(vec![key_span("SIDEROLINK"), val_dim("n/a")]),
        Line::from(vec![key_span("STAGE"), stage_span]),
        Line::from(vec![key_span("READY"), bool_span(all_running)]),
        Line::from(vec![key_span("SECUREBOOT"), bool_span(info.secure_boot)]),
    ];

    let block = Block::default()
        .title(" NODE ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));

    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);
}

/// Render the middle panel: service types and statuses.
pub fn render_middle(
    frame: &mut Frame,
    area: Rect,
    services: &[(String, ServiceState)],
) {
    let mut lines: Vec<Line<'static>> = Vec::new();

    for (name, state) in services {
        let state_span: Span<'static> = match state {
            ServiceState::Running { .. } => val_green("Running"),
            ServiceState::Pending => val_yellow("Pending"),
            ServiceState::Restarting { attempt, .. } => Span::styled(
                format!("Restarting({attempt})"),
                Style::default().fg(Color::Yellow),
            ),
            ServiceState::Stopped { .. } => val_red("Stopped"),
            ServiceState::Failed { .. } => val_red("Failed"),
        };

        lines.push(Line::from(vec![key_span(name), state_span]));
    }

    while lines.len() < 7 {
        lines.push(Line::from(""));
    }

    let block = Block::default()
        .title(" SERVICES ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));

    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);
}

/// Render the right panel: network info.
pub fn render_right(frame: &mut Frame, area: Rect, info: &SystemInfoData) {
    let connectivity_span = if info.connectivity {
        val_green("OK")
    } else {
        val_red("Unreachable")
    };

    let lines = vec![
        Line::from(vec![key_span("HOST"), val_cyan(&info.hostname)]),
        Line::from(vec![key_span("IP"), val_cyan(&info.ip_address)]),
        Line::from(vec![key_span("GW"), val_cyan(&info.gateway)]),
        Line::from(vec![key_span("CONNECTIVITY"), connectivity_span]),
        Line::from(vec![key_span("DNS"), val_dim("n/a")]),
        Line::from(vec![key_span("NTP"), val_dim("n/a")]),
        Line::from(vec![
            key_span("VERSION"),
            val_yellow(env!("CARGO_PKG_VERSION")),
        ]),
    ];

    let block = Block::default()
        .title(" NETWORK ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));

    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);
}
