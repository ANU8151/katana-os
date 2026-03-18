use tokio::sync::watch;
use tracing::info;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Initialize,
    Bootstrap,
    Boot,
    Running,
    Maintenance,
    Install,
    Shutdown,
    #[allow(dead_code)]
    Upgrade,
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Phase::Initialize => "Initialize",
            Phase::Bootstrap => "Bootstrap",
            Phase::Boot => "Boot",
            Phase::Running => "Running",
            Phase::Maintenance => "Maintenance",
            Phase::Install => "Install",
            Phase::Shutdown => "Shutdown",
            Phase::Upgrade => "Upgrade",
        };
        write!(f, "{s}")
    }
}

pub struct Sequencer {
    tx: watch::Sender<Phase>,
}

impl Sequencer {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(Phase::Initialize);
        Self { tx }
    }

    pub fn transition(&self, phase: Phase) {
        info!(phase = %phase, "entering boot phase");
        // Write phase to file so the API can read it
        let phase_str = phase.to_string();
        let _ = std::fs::create_dir_all("/run/ironkata");
        let _ = std::fs::write("/run/ironkata/boot-phase", &phase_str);
        let _ = self.tx.send(phase);
    }
}

impl Default for Sequencer {
    fn default() -> Self {
        Self::new()
    }
}
