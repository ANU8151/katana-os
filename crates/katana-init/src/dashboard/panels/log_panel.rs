use std::collections::VecDeque;

use chrono::{DateTime, Utc};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use crate::services::ServiceEvent;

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
            // Adjust scroll so it doesn't point past the buffer.
            self.scroll_offset = self.scroll_offset.saturating_sub(1);
        }
        self.entries.push_back(entry);
    }

    /// Convert a ServiceEvent into a log entry and push it.
    pub fn push_event(&mut self, event: &ServiceEvent) {
        let level = match &event.new_state {
            crate::services::ServiceState::Running { .. } => LogLevel::Info,
            crate::services::ServiceState::Restarting { .. } => LogLevel::Warn,
            crate::services::ServiceState::Failed { .. } => LogLevel::Error,
            crate::services::ServiceState::Stopped { .. } => LogLevel::Warn,
            crate::services::ServiceState::Pending => LogLevel::Debug,
        };

        let message = format!("{} → {}", event.old_state, event.new_state);

        self.push(LogEntry {
            timestamp: event.timestamp,
            service: event.name.clone(),
            level,
            message,
        });
    }

    /// Push a raw kmsg-style line (from /dev/kmsg background reader).
    #[allow(dead_code)]
    pub fn push_kmsg(&mut self, line: &str) {
        let (level, message) = if let Some(rest) = line.strip_prefix("<3>") {
            (LogLevel::Error, rest)
        } else if let Some(rest) = line.strip_prefix("<4>") {
            (LogLevel::Warn, rest)
        } else if let Some(rest) = line.strip_prefix("<6>") {
            (LogLevel::Info, rest)
        } else if let Some(rest) = line.strip_prefix("<7>") {
            (LogLevel::Debug, rest)
        } else {
            (LogLevel::Info, line)
        };

        self.push(LogEntry {
            timestamp: Utc::now(),
            service: "kernel".into(),
            level,
            message: message.trim().to_string(),
        });
    }

    pub fn scroll_up(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_add(1);
    }

    pub fn scroll_down(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_sub(1);
    }

    pub fn render(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .title(" NODE LOGS ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray));

        // Inner area height determines how many lines we can show.
        let inner = block.inner(area);
        let visible_lines = inner.height as usize;

        let total = self.entries.len();
        // scroll_offset is measured from the bottom (0 = show newest).
        let end = total.saturating_sub(self.scroll_offset);
        let start = end.saturating_sub(visible_lines);

        let lines: Vec<Line<'_>> = self
            .entries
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

        let widget = Paragraph::new(lines).block(block);
        frame.render_widget(widget, area);
    }
}
