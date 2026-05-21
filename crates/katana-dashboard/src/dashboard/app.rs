use std::collections::HashMap;

use super::panels::log_panel::{LogEntry, LogLevel, LogPanel};
use crate::service_status::{read_all, ServiceStatus};

/// Which tab is currently rendered in the dynamic bottom section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveTab {
    #[default]
    Logs,
    Network,
    Storage,
    Services,
    Connections,
}

impl ActiveTab {
    pub fn from_char(c: char) -> Option<Self> {
        match c {
            '1' => Some(Self::Logs),
            '2' => Some(Self::Network),
            '3' => Some(Self::Storage),
            '4' => Some(Self::Services),
            '5' => Some(Self::Connections),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Logs => "NODE LOGS",
            Self::Network => "NETWORK",
            Self::Storage => "STORAGE",
            Self::Services => "SERVICES",
            Self::Connections => "CONNECTIONS",
        }
    }

    pub fn key(self) -> char {
        match self {
            Self::Logs => '1',
            Self::Network => '2',
            Self::Storage => '3',
            Self::Services => '4',
            Self::Connections => '5',
        }
    }
}

/// Central application state, owns all per-tab data.
pub struct App {
    pub active_tab: ActiveTab,
    pub log_panel: LogPanel,
    pub services: Vec<ServiceStatus>,
    prev_states: HashMap<String, String>,
    /// Scroll offset for tabs other than Logs (which manages its own offset).
    pub scroll_offset: usize,
    pub quit_requested: bool,
}

impl App {
    pub fn new(initial_services: Vec<ServiceStatus>) -> Self {
        let prev_states = initial_services
            .iter()
            .map(|s| (s.name.clone(), s.state.clone()))
            .collect();

        let mut log_panel = LogPanel::new();
        log_panel.push(LogEntry {
            timestamp: chrono::Utc::now(),
            service: "dashboard".into(),
            level: LogLevel::Info,
            message: "katana-dashboard started".into(),
        });

        Self {
            active_tab: ActiveTab::Logs,
            log_panel,
            services: initial_services,
            prev_states,
            scroll_offset: 0,
            quit_requested: false,
        }
    }

    /// Drain pending kmsg entries from the channel into the log panel.
    pub fn drain_kmsg(&mut self, rx: &mut tokio::sync::mpsc::Receiver<LogEntry>) {
        while let Ok(entry) = rx.try_recv() {
            self.log_panel.push(entry);
        }
    }

    /// Refresh services from disk and emit state-change log entries.
    pub fn refresh_services(&mut self) {
        let new_services = read_all();
        for svc in &new_services {
            let prev = self
                .prev_states
                .entry(svc.name.clone())
                .or_insert_with(|| svc.state.clone());
            if *prev != svc.state {
                self.log_panel
                    .push_state_change(&svc.name, prev, &svc.state);
                *prev = svc.state.clone();
            }
        }
        self.services = new_services;
    }

    pub fn switch_tab(&mut self, tab: ActiveTab) {
        self.active_tab = tab;
        self.scroll_offset = 0;
    }

    pub fn scroll_up(&mut self) {
        match self.active_tab {
            ActiveTab::Logs => self.log_panel.scroll_up(),
            _ => self.scroll_offset = self.scroll_offset.saturating_add(1),
        }
    }

    pub fn scroll_down(&mut self) {
        match self.active_tab {
            ActiveTab::Logs => self.log_panel.scroll_down(),
            _ => self.scroll_offset = self.scroll_offset.saturating_sub(1),
        }
    }
}
