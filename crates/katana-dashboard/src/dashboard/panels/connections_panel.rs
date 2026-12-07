use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};
use ratatui::Frame;

use crate::connections::{ConnEntry, ConnState};

pub fn render(frame: &mut Frame, area: Rect, conns: &[ConnEntry]) {
    // Split: connection table on top, summary bar at bottom (1 row).
    let [table_area, summary_area] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(area);

    render_table(frame, table_area, conns);
    render_summary(frame, summary_area, conns);
}

fn render_table(frame: &mut Frame, area: Rect, conns: &[ConnEntry]) {
    let header = Row::new(["PROTO", "LOCAL ADDRESS", "REMOTE ADDRESS", "STATE"]).style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row<'_>> = conns
        .iter()
        .map(|c| {
            let state_color = match c.state {
                ConnState::Established => Color::Green,
                ConnState::Listen => Color::Cyan,
                ConnState::TimeWait | ConnState::CloseWait | ConnState::Closing => Color::Yellow,
                ConnState::SynSent | ConnState::SynRecv => Color::Blue,
                _ => Color::DarkGray,
            };
            let proto_color = match c.proto {
                "TCP" => Color::Cyan,
                "UDP" => Color::Yellow,
                _ => Color::White,
            };
            Row::new(vec![
                Cell::from(c.proto).style(Style::default().fg(proto_color)),
                Cell::from(c.local_addr.clone()).style(Style::default().fg(Color::White)),
                Cell::from(c.remote_addr.clone()).style(Style::default().fg(Color::DarkGray)),
                Cell::from(c.state.as_str()).style(
                    Style::default()
                        .fg(state_color)
                        .add_modifier(Modifier::BOLD),
                ),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(5),
        Constraint::Min(22),
        Constraint::Min(22),
        Constraint::Min(13),
    ];

    let title = format!(" LIVE CONNECTIONS ({}) ", conns.len());
    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );

    frame.render_widget(table, area);
}

fn render_summary(frame: &mut Frame, area: Rect, conns: &[ConnEntry]) {
    let established = conns
        .iter()
        .filter(|c| c.state == ConnState::Established)
        .count();
    let listen = conns
        .iter()
        .filter(|c| c.state == ConnState::Listen)
        .count();
    let tcp = conns.iter().filter(|c| c.proto == "TCP").count();
    let udp = conns.iter().filter(|c| c.proto == "UDP").count();
    let time_wait = conns
        .iter()
        .filter(|c| {
            matches!(
                c.state,
                ConnState::TimeWait | ConnState::CloseWait | ConnState::Closing
            )
        })
        .count();

    let dim = Style::default().fg(Color::DarkGray);
    let val = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);
    let green = Style::default()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD);
    let cyan = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let yellow = Style::default().fg(Color::Yellow);

    let line = Line::from(vec![
        Span::styled("  ESTABLISHED ", dim),
        Span::styled(established.to_string(), green),
        Span::styled("  LISTEN ", dim),
        Span::styled(listen.to_string(), cyan),
        Span::styled("  TCP ", dim),
        Span::styled(tcp.to_string(), val),
        Span::styled("  UDP ", dim),
        Span::styled(udp.to_string(), val),
        Span::styled("  CLOSING ", dim),
        Span::styled(time_wait.to_string(), yellow),
    ]);

    frame.render_widget(Paragraph::new(line), area);
}
