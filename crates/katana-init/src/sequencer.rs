use std::collections::HashMap;
use std::time::Instant;

use tokio::sync::watch;
use tracing::{info, warn};

/// Ordered boot phases. The ordinal determines phase ordering for wait_for().
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Phase {
    Initialize,
    Install,
    Bootstrap,
    Upgrade,
    Boot,
    Maintenance,
    Installing,
    InstallFailed,
    Installed,
    Running,
    Fatal,
    Rebooting,
    Shutdown,
}

#[allow(dead_code)]
impl Phase {
    /// Total ordering for phase comparison. Higher = later in boot.
    pub fn ordinal(&self) -> u8 {
        match self {
            Phase::Initialize => 0,
            Phase::Install => 1,
            Phase::Bootstrap => 2,
            Phase::Upgrade => 3,
            Phase::Boot => 4,
            Phase::Maintenance => 4, // parallel to Boot
            Phase::Installing | Phase::InstallFailed | Phase::Installed => 5,
            Phase::Running => 6,
            Phase::Fatal => 7,
            Phase::Shutdown | Phase::Rebooting => 8,
        }
    }

    /// Returns true if self is at or past `other` in the boot sequence.
    pub fn is_at_least(&self, other: &Phase) -> bool {
        self.ordinal() >= other.ordinal()
    }
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Phase::Initialize => "Initialize",
            Phase::Install => "Install",
            Phase::Bootstrap => "Bootstrap",
            Phase::Upgrade => "Upgrade",
            Phase::Boot => "Boot",
            Phase::Maintenance => "Maintenance",
            Phase::Installing => "Installing",
            Phase::InstallFailed => "InstallFailed",
            Phase::Installed => "Installed",
            Phase::Running => "Running",
            Phase::Fatal => "Fatal",
            Phase::Rebooting => "Rebooting",
            Phase::Shutdown => "Shutdown",
        };
        write!(f, "{s}")
    }
}

#[allow(dead_code)]
pub struct Sequencer {
    tx: watch::Sender<Phase>,
    rx: watch::Receiver<Phase>,
    phase_times: std::sync::Mutex<HashMap<String, Instant>>,
}

#[allow(dead_code)]
impl Sequencer {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(Phase::Initialize);
        Self {
            tx,
            rx,
            phase_times: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Transition to the given phase. Writes to /run/katana/boot-phase and
    /// notifies all subscribers.
    pub fn transition(&self, phase: Phase) {
        info!(phase = %phase, "entering boot phase");
        let phase_str = phase.to_string();

        // Record timestamp
        match self.phase_times.lock() {
            Ok(mut times) => {
                times.insert(phase_str.clone(), Instant::now());
            }
            Err(_) => {
                warn!("sequencer phase timestamp lock poisoned; continuing without timestamp")
            }
        }

        // Write to file so other processes can read it
        if let Err(error) = std::fs::create_dir_all("/run/katana") {
            warn!("create boot phase directory /run/katana: {error}");
        } else if let Err(error) = std::fs::write("/run/katana/boot-phase", &phase_str) {
            warn!("write {phase_str} to /run/katana/boot-phase: {error}");
        }

        let _ = self.tx.send(phase);
    }

    /// Subscribe to phase transitions. The returned receiver holds the current
    /// phase and will be notified on each transition.
    pub fn subscribe(&self) -> watch::Receiver<Phase> {
        self.rx.clone()
    }

    /// Returns a future that resolves when the boot phase reaches `target`
    /// or any later phase.
    ///
    /// ```
    /// # use std::sync::Arc;
    /// # use katana_init::sequencer::{Sequencer, Phase};
    /// # async fn example() {
    /// let seq = Arc::new(Sequencer::new());
    /// seq.wait_for(Phase::Running).await;
    /// # }
    /// ```
    pub async fn wait_for(&self, target: Phase) {
        let mut rx = self.rx.clone();
        // If already at or past target, return immediately.
        if rx.borrow().is_at_least(&target) {
            return;
        }
        loop {
            if rx.changed().await.is_err() {
                // Channel closed (shutdown) — stop waiting
                return;
            }
            if rx.borrow().is_at_least(&target) {
                return;
            }
        }
    }

    /// Returns how long ago the given phase was entered, or None if it hasn't
    /// been entered yet.
    pub fn elapsed_since(&self, phase: &Phase) -> Option<std::time::Duration> {
        self.phase_times
            .lock()
            .ok()
            .and_then(|times| times.get(&phase.to_string()).map(|t| t.elapsed()))
    }

    /// Current phase string (for display).
    pub fn current_phase_str(&self) -> String {
        self.rx.borrow().to_string()
    }
}

impl Default for Sequencer {
    fn default() -> Self {
        Self::new()
    }
}
