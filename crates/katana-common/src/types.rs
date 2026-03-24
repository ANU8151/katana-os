/// Workload QoS tier — shared across crates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkloadTier {
    Guaranteed,
    Burstable,
    BestEffort,
}
