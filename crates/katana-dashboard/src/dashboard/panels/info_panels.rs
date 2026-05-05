use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use crate::service_status::{ServiceStatus, StateKind};
use crate::system_info::{MachineStage, SystemInfoData};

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

pub fn render_left(
    frame: &mut Frame,
    area: Rect,
    info: &SystemInfoData,
    services: &[ServiceStatus],
) {
    let uuid_short: String = if info.uuid.is_empty() {
        "n/a".into()
    } else if info.uuid.len() > 20 {
        // DMI UUID is 36 chars (xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx).
        // Show first 13 chars (8+dash+4) to fit the panel column.
        format!("{}…", &info.uuid[..13])
    } else {
        info.uuid.clone()
    };
    let uuid_display = uuid_short.as_str();

    let all_running = services.iter().all(|s| s.kind() == StateKind::Running);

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

pub fn render_middle(frame: &mut Frame, area: Rect, services: &[ServiceStatus]) {
    let mut lines: Vec<Line<'static>> = Vec::new();

    for svc in services {
        let state_span: Span<'static> = match svc.kind() {
            StateKind::Running => val_green("Running"),
            StateKind::Pending => val_yellow("Pending"),
            StateKind::Restarting => Span::styled(
                format!("Restarting({})", svc.restart_count),
                Style::default().fg(Color::Yellow),
            ),
            StateKind::Stopped => val_red("Stopped"),
            StateKind::Failed => val_red("Failed"),
        };

        lines.push(Line::from(vec![key_span(&svc.name), state_span]));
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
        Line::from(vec![
            key_span("DNS"),
            if info.dns_servers.is_empty() || info.dns_servers == "n/a" {
                val_dim("n/a")
            } else {
                val_cyan(&info.dns_servers)
            },
        ]),
        Line::from(vec![
            key_span("NTP"),
            if info.ntp_server.is_empty() || info.ntp_server == "n/a" {
                val_dim("n/a")
            } else {
                val_cyan(&info.ntp_server)
            },
        ]),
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
