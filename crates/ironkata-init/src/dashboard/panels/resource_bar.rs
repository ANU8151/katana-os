use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::widgets::{Block, Borders, Gauge};
use ratatui::Frame;

use crate::dashboard::system_info::SystemInfoData;

fn gauge_color(pct: f64) -> Color {
    if pct > 90.0 {
        Color::Red
    } else if pct > 70.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

pub fn render_cpu(frame: &mut Frame, area: Rect, info: &SystemInfoData) {
    let pct = info.cpu_usage_pct as f64;
    let color = gauge_color(pct);
    let label = format!("CPU {:.1}%", pct);

    let gauge = Gauge::default()
        .block(
            Block::default()
                .title(" CPU ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .gauge_style(Style::default().fg(color))
        .ratio((pct / 100.0).clamp(0.0, 1.0))
        .label(label);

    frame.render_widget(gauge, area);
}

pub fn render_ram(frame: &mut Frame, area: Rect, info: &SystemInfoData) {
    let pct = if info.total_ram_gib > 0.0 {
        (info.used_ram_gib / info.total_ram_gib) * 100.0
    } else {
        0.0
    };
    let color = gauge_color(pct);
    let label = format!(
        "RAM {:.1}% ({:.1}/{:.1} GiB)",
        pct, info.used_ram_gib, info.total_ram_gib
    );

    let gauge = Gauge::default()
        .block(
            Block::default()
                .title(" RAM ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .gauge_style(Style::default().fg(color))
        .ratio((pct / 100.0).clamp(0.0, 1.0))
        .label(label);

    frame.render_widget(gauge, area);
}
