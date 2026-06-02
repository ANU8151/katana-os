use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

pub fn render(frame: &mut Frame, area: Rect) {
    let key = Style::default()
        .fg(Color::Black)
        .bg(Color::DarkGray)
        .add_modifier(Modifier::BOLD);
    let desc = Style::default().fg(Color::DarkGray);

    let line = Line::from(vec![
        Span::styled(" 1 ", key),
        Span::styled(" Logs  ", desc),
        Span::styled(" 2 ", key),
        Span::styled(" Network  ", desc),
        Span::styled(" 3 ", key),
        Span::styled(" Storage  ", desc),
        Span::styled(" 4 ", key),
        Span::styled(" Services  ", desc),
        Span::styled(" 5 ", key),
        Span::styled(" Connections  ", desc),
        Span::styled(" 6 ", key),
        Span::styled(" Insights  ", desc),
        Span::styled(" ↑↓ ", key),
        Span::styled(" Scroll  ", desc),
        Span::styled(" / ", key),
        Span::styled(" Search  ", desc),
        Span::styled(" Esc ", key),
        Span::styled(" Clear  ", desc),
        Span::styled(" q ", key),
        Span::styled(" Quit", desc),
    ]);

    frame.render_widget(Paragraph::new(line), area);
}
