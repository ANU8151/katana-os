use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::system_info::{MachineStage, SystemInfoData};

fn format_uptime(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;

    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

pub fn render(frame: &mut Frame, area: Rect, info: &SystemInfoData) {
    let uptime = format_uptime(info.uptime_secs);
    let freq = if info.cpu_freq_mhz > 0 {
        format!("{}x{}MHz", info.cpu_count, info.cpu_freq_mhz)
    } else {
        format!("{}x CPU", info.cpu_count)
    };

    let ram_total = format!("{:.1} GiB RAM", info.total_ram_gib);
    let procs = format!("PROCS {}", info.process_count);
    let cpu_pct = format!("CPU {:.1}%", info.cpu_usage_pct);
    let ram_pct = if info.total_ram_gib > 0.0 {
        format!(
            "RAM {:.1}%",
            (info.used_ram_gib / info.total_ram_gib) * 100.0
        )
    } else {
        "RAM 0.0%".into()
    };

    let bar_style = Style::default().bg(Color::DarkGray).fg(Color::White);
    let accent = Style::default().bg(Color::DarkGray).fg(Color::Cyan);

    let (stage_label, stage_color) = match info.stage {
        MachineStage::Booting => ("BOOTING", Color::Yellow),
        MachineStage::Maintenance => ("MAINTENANCE", Color::Cyan),
        MachineStage::Installing => ("INSTALLING", Color::Magenta),
        MachineStage::Installed => ("INSTALLED", Color::Green),
        MachineStage::InstallFailed => ("INSTALL FAILED", Color::Red),
        MachineStage::Running => ("RUNNING", Color::Green),
        MachineStage::Rebooting => ("REBOOTING", Color::Red),
    };
    let stage_style = Style::default()
        .bg(Color::DarkGray)
        .fg(stage_color)
        .add_modifier(Modifier::BOLD);

    let mut spans = vec![
        Span::styled(format!(" {}", info.boot.title()), accent),
        Span::styled("  STAGE: ", bar_style),
        Span::styled(stage_label, stage_style),
        Span::styled(format!("  up {uptime}"), bar_style),
    ];
    let hardware = [
        Span::styled(format!("  {freq}"), bar_style),
        Span::styled(format!("  {ram_total}"), bar_style),
        Span::styled(format!("  {procs}"), bar_style),
    ];
    let usage = [
        Span::styled(format!("  {cpu_pct}"), bar_style),
        Span::styled(format!("  {ram_pct}"), bar_style),
    ];
    let mut used = spans.iter().map(Span::width).sum::<usize>();
    let full_width = used
        + hardware
            .iter()
            .chain(&usage)
            .map(Span::width)
            .sum::<usize>();
    if full_width <= usize::from(area.width) {
        spans.extend(hardware);
        spans.extend(usage);
    } else {
        // The gauges also carry utilization info. On narrow consoles, keep
        // the boot identity and stage visible first.
        for span in usage.into_iter().chain(hardware) {
            if used + span.width() <= usize::from(area.width) {
                used += span.width();
                spans.push(span);
            }
        }
    }

    let widget = Paragraph::new(Line::from(spans)).style(bar_style);
    frame.render_widget(widget, area);
}
