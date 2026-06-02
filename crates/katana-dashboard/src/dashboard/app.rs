use std::collections::{HashMap, VecDeque};

use super::panels::log_panel::{LogEntry, LogLevel, LogPanel};
use crate::insights::{self, Insight};
use crate::metrics::{MetricsSnapshot, HISTORY_CAPACITY};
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
    Insights,
}

impl ActiveTab {
    pub fn from_char(c: char) -> Option<Self> {
        match c {
            '1' => Some(Self::Logs),
            '2' => Some(Self::Network),
            '3' => Some(Self::Storage),
            '4' => Some(Self::Services),
            '5' => Some(Self::Connections),
            '6' => Some(Self::Insights),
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
            Self::Insights => "INSIGHTS",
        }
    }

    pub fn key(self) -> char {
        match self {
            Self::Logs => '1',
            Self::Network => '2',
            Self::Storage => '3',
            Self::Services => '4',
            Self::Connections => '5',
            Self::Insights => '6',
        }
    }
}

/// Central application state, owns all per-tab data.
pub struct App {
    pub active_tab: ActiveTab,
    pub log_panel: LogPanel,
    pub services: Vec<ServiceStatus>,
    pub metrics: MetricsSnapshot,
    pub metrics_history: VecDeque<MetricsSnapshot>,
    pub insights: Vec<Insight>,
    prev_states: HashMap<String, String>,
    /// Scroll offset for tabs other than Logs (which manages its own offset).
    pub scroll_offset: usize,
    pub search_query: String,
    pub is_searching: bool,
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
            metrics: MetricsSnapshot::default(),
            metrics_history: VecDeque::with_capacity(HISTORY_CAPACITY),
            insights: Vec::new(),
            prev_states,
            scroll_offset: 0,
            search_query: String::new(),
            is_searching: false,
            quit_requested: false,
        }
    }

    pub fn update_metrics(&mut self, snapshot: MetricsSnapshot) {
        if self.metrics_history.len() >= HISTORY_CAPACITY {
            self.metrics_history.pop_front();
        }
        self.metrics_history.push_back(snapshot.clone());
        self.insights = insights::evaluate(&snapshot, &self.metrics_history);
        self.metrics = snapshot;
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
        if tab != ActiveTab::Logs {
            self.clear_search();
        }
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

    pub fn start_search(&mut self) {
        if self.active_tab == ActiveTab::Logs {
            self.is_searching = true;
            self.log_panel.scroll_offset = 0;
        }
    }

    pub fn clear_search(&mut self) {
        self.is_searching = false;
        self.search_query.clear();
        self.log_panel.scroll_offset = 0;
    }

    pub fn push_search_char(&mut self, c: char) {
        self.search_query.push(c);
        self.log_panel.scroll_offset = 0;
    }

    pub fn pop_search_char(&mut self) {
        self.search_query.pop();
        self.log_panel.scroll_offset = 0;
    }
}
