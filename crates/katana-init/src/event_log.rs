use std::collections::VecDeque;
use std::time::SystemTime;

/// The type of event that occurred for a service.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum EventKind {
    Started,
    Stopped { exit_code: Option<i32> },
    Crashed { exit_code: Option<i32> },
    Restarted { attempt: u32 },
    HealthOk,
    HealthFail,
}

/// A timestamped event in a service's history.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ServiceHistoryEvent {
    pub timestamp: SystemTime,
    pub kind: EventKind,
}

impl ServiceHistoryEvent {
    pub fn new(kind: EventKind) -> Self {
        Self {
            timestamp: SystemTime::now(),
            kind,
        }
    }
}

/// Fixed-capacity ring buffer of service history events (capacity = 64).
pub struct EventRingBuffer {
    entries: VecDeque<ServiceHistoryEvent>,
    cap: usize,
}

impl EventRingBuffer {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            cap: 64,
        }
    }

    /// Push a new event, evicting the oldest if at capacity.
    pub fn push(&mut self, e: ServiceHistoryEvent) {
        if self.entries.len() == self.cap {
            self.entries.pop_front();
        }
        self.entries.push_back(e);
    }

    /// Iterate events oldest-to-newest.
    #[allow(dead_code)]
    pub fn iter(&self) -> impl Iterator<Item = &ServiceHistoryEvent> {
        self.entries.iter()
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl Default for EventRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}
