/// Workload QoS tier — shared across crates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WorkloadTier {
    Guaranteed,
    Burstable,
    BestEffort,
}
