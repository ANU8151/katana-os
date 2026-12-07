use std::collections::VecDeque;

use chrono::{DateTime, Utc};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

const MAX_LOG_ENTRIES: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

impl LogLevel {
    fn color(self) -> Color {
        match self {
            Self::Error => Color::Red,
            Self::Warn => Color::Yellow,
            Self::Info => Color::White,
            Self::Debug => Color::DarkGray,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Error => "ERR ",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DBG ",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp: DateTime<Utc>,
    pub service: String,
    pub level: LogLevel,
    pub message: String,
}

/// Scrollable log panel with ring buffer of log entries.
pub struct LogPanel {
    entries: VecDeque<LogEntry>,
    pub scroll_offset: usize,
}

impl LogPanel {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(MAX_LOG_ENTRIES),
            scroll_offset: 0,
        }
    }

    pub fn push(&mut self, entry: LogEntry) {
        if self.entries.len() >= MAX_LOG_ENTRIES {
            self.entries.pop_front();
            self.scroll_offset = self.scroll_offset.saturating_sub(1);
        }
        self.entries.push_back(entry);
    }

    pub fn push_state_change(&mut self, name: &str, old_state: &str, new_state: &str) {
        let level = if new_state == "running" {
            LogLevel::Info
        } else if new_state.starts_with("restarting") {
            LogLevel::Warn
        } else if new_state.starts_with("failed") || new_state == "stopped" {
            LogLevel::Error
        } else {
            LogLevel::Debug
        };

        self.push(LogEntry {
            timestamp: Utc::now(),
            service: name.to_string(),
            level,
            message: format!("{old_state} → {new_state}"),
        });
    }

    pub fn scroll_up(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_add(1);
    }

    pub fn scroll_down(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_sub(1);
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, search_query: &str, is_searching: bool) {
        let block = Block::default()
            .title(" NODE LOGS ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray));

        let inner = block.inner(area);
        frame.render_widget(block, area);

        let filtered: Vec<&LogEntry> = self
            .entries
            .iter()
            .filter(|entry| entry_matches(entry, search_query))
            .collect();
        let prompt_lines = usize::from(is_searching);
        let visible_lines = (inner.height as usize).saturating_sub(prompt_lines);
        let total = filtered.len();
        let scroll_offset = self.scroll_offset.min(total.saturating_sub(visible_lines));
        let end = total.saturating_sub(scroll_offset);
        let start = end.saturating_sub(visible_lines);

        let lines: Vec<Line<'_>> = filtered
            .iter()
            .skip(start)
            .take(end - start)
            .map(|entry| {
                let ts = entry.timestamp.format("%H:%M:%S").to_string();
                let level_style = Style::default().fg(entry.level.color());
                let dim = Style::default().fg(Color::DarkGray);

                Line::from(vec![
                    Span::styled(ts, dim),
                    Span::raw(" "),
                    Span::styled(entry.level.label(), level_style),
                    Span::raw(" "),
                    Span::styled(
                        format!("[{:>12}]", entry.service),
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::raw(" "),
                    Span::styled(&entry.message, level_style),
                ])
            })
            .collect();

        frame.render_widget(Paragraph::new(lines), log_area(inner, is_searching));
        if is_searching {
            let prompt = Line::from(vec![
                Span::styled("/ ", Style::default().fg(Color::Cyan)),
                Span::raw(search_query),
                Span::styled(
                    format!("  ({total} matches)"),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            frame.render_widget(Paragraph::new(prompt), prompt_area(inner));
        }
    }
}

fn entry_matches(entry: &LogEntry, query: &str) -> bool {
    let lowercase_query = query.to_ascii_lowercase();
    lowercase_query.is_empty()
        || entry
            .service
            .to_ascii_lowercase()
            .contains(&lowercase_query)
        || entry
            .message
            .to_ascii_lowercase()
            .contains(&lowercase_query)
        || entry
            .level
            .label()
            .to_ascii_lowercase()
            .contains(&lowercase_query)
}

fn log_area(area: Rect, is_searching: bool) -> Rect {
    Rect {
        height: area.height.saturating_sub(u16::from(is_searching)),
        ..area
    }
}

fn prompt_area(area: Rect) -> Rect {
    Rect {
        y: area.y + area.height.saturating_sub(1),
        height: area.height.min(1),
        ..area
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(service: &str, level: LogLevel, message: &str) -> LogEntry {
        LogEntry {
            timestamp: Utc::now(),
            service: service.into(),
            level,
            message: message.into(),
        }
    }

    #[test]
    fn search_matches_service_message_and_level_case_insensitively() {
        let item = entry("kernel", LogLevel::Warn, "KVM disabled by BIOS");
        assert!(entry_matches(&item, "kvm"));
        assert!(entry_matches(&item, "KERNEL"));
        assert!(entry_matches(&item, "warn"));
        assert!(!entry_matches(&item, "dhcp"));
    }

    #[test]
    fn scroll_offset_is_clamped_when_filtered_results_shrink() {
        let total = 1usize;
        let visible_lines = 10usize;
        let scroll_offset = 900usize.min(total.saturating_sub(visible_lines));
        let end = total.saturating_sub(scroll_offset);
        let start = end.saturating_sub(visible_lines);

        assert_eq!(scroll_offset, 0);
        assert_eq!(start, 0);
        assert_eq!(end, 1);
    }
}
