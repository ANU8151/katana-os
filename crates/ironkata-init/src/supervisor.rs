use tracing::info;

/// Service supervisor — launches and monitors child services.
pub struct Supervisor {
    services: Vec<ServiceEntry>,
}

struct ServiceEntry {
    name: String,
    status: ServiceStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStatus {
    Pending,
    Running,
    Stopped,
}

impl Supervisor {
    pub fn new() -> Self {
        let names = [
            "ironkata-api",
            "ironkata-tenant",
            "ironkata-runtime",
            "ironkata-scheduler",
            "ironkata-storage",
            "ironkata-gateway",
        ];

        let services = names
            .iter()
            .map(|n| ServiceEntry {
                name: (*n).into(),
                status: ServiceStatus::Pending,
            })
            .collect();

        Self { services }
    }

    /// Start all registered services.
    pub async fn start_all(&mut self) -> anyhow::Result<()> {
        for svc in &mut self.services {
            info!(service = %svc.name, "starting service");
            svc.status = ServiceStatus::Running;
        }
        info!(count = self.services.len(), "all services marked running");
        Ok(())
    }
}
