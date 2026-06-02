use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::dashboard::app::ActiveTab;

const TABS: &[ActiveTab] = &[
    ActiveTab::Logs,
    ActiveTab::Network,
    ActiveTab::Storage,
    ActiveTab::Services,
    ActiveTab::Connections,
    ActiveTab::Insights,
];

pub fn render(frame: &mut Frame, area: Rect, active: ActiveTab) {
    let active_style = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let key_style = Style::default()
        .fg(Color::Black)
        .bg(Color::DarkGray)
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(Color::DarkGray);

    let mut spans: Vec<Span<'static>> = vec![Span::raw(" ")];

    for &tab in TABS {
        let key = format!("[{}]", tab.key());
        let label = format!(" {} ", tab.label());
        if tab == active {
            spans.push(Span::styled(key, active_style));
            spans.push(Span::styled(label, active_style));
        } else {
            spans.push(Span::styled(key, key_style));
            spans.push(Span::styled(label, label_style));
        }
        spans.push(Span::raw("  "));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
