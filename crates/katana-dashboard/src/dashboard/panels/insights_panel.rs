use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, Paragraph};
use ratatui::Frame;

use crate::insights::{Insight, Severity};
use crate::metrics::MetricsSnapshot;

pub fn render(
    frame: &mut Frame,
    area: Rect,
    metrics: &MetricsSnapshot,
    insights: &[Insight],
    history_len: usize,
) {
    let [alerts, cores] =
        Layout::vertical([Constraint::Percentage(55), Constraint::Fill(1)]).areas(area);
    render_alerts(frame, alerts, insights, history_len);
    render_cpu_bars(frame, cores, metrics);
}

fn render_alerts(frame: &mut Frame, area: Rect, insights: &[Insight], history_len: usize) {
    let lines: Vec<Line<'_>> = insights
        .iter()
        .map(|insight| {
            let (label, color) = match insight.severity {
                Severity::Healthy => ("OK", Color::Green),
                Severity::Critical => ("CRITICAL", Color::Red),
                Severity::Warning => ("WARN", Color::Yellow),
            };
            Line::from(vec![
                Span::styled(
                    format!("{label:<8} "),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(&insight.message, Style::default().fg(Color::White)),
            ])
        })
        .collect();

    let title = format!(" INSIGHTS ({} snapshots retained) ", history_len);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        ),
        area,
    );
}

fn render_cpu_bars(frame: &mut Frame, area: Rect, metrics: &MetricsSnapshot) {
    let block = Block::default()
        .title(" CPU CORES ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let constraints = vec![Constraint::Length(1); metrics.cpu.per_core_usage_pct.len()];
    let rows = Layout::vertical(constraints).split(inner);
    for (index, pct) in metrics.cpu.per_core_usage_pct.iter().enumerate() {
        let color = if *pct >= 90.0 {
            Color::Red
        } else if *pct >= 70.0 {
            Color::Yellow
        } else {
            Color::Green
        };
        let gauge = Gauge::default()
            .gauge_style(Style::default().fg(color))
            .ratio((*pct as f64 / 100.0).clamp(0.0, 1.0))
            .label(format!("cpu{index:<2} {pct:>5.1}%"));
        if let Some(row) = rows.get(index) {
            frame.render_widget(gauge, *row);
        }
    }
}
