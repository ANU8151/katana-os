use chrono::Utc;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::dashboard::ActivePanel;

pub fn render(frame: &mut Frame, area: Rect, active_panel: &ActivePanel) {
    let clock = Utc::now().format("%H:%M:%S").to_string();
    let panel_name = match active_panel {
        ActivePanel::Tenants => "TENANTS",
        ActivePanel::Logs => "LOGS",
    };

    let key_style = Style::default()
        .fg(Color::Black)
        .bg(Color::DarkGray)
        .add_modifier(Modifier::BOLD);
    let desc_style = Style::default().fg(Color::DarkGray);
    let clock_style = Style::default().fg(Color::Cyan);

    let line = Line::from(vec![
        Span::styled(" q ", key_style),
        Span::styled(" quit  ", desc_style),
        Span::styled(" Tab ", key_style),
        Span::styled(" switch panel  ", desc_style),
        Span::styled(" ↑↓ ", key_style),
        Span::styled(" scroll  ", desc_style),
        Span::styled(
            format!(" {panel_name} "),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw("  "),
        Span::styled(clock, clock_style),
    ]);

    let widget = Paragraph::new(line);
    frame.render_widget(widget, area);
}
