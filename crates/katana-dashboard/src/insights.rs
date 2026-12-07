//! Plain-English anomaly detection over recent metrics snapshots.

use std::collections::VecDeque;

use crate::metrics::MetricsSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Healthy,
    Warning,
    Critical,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insight {
    pub severity: Severity,
    pub message: String,
}

pub fn evaluate(current: &MetricsSnapshot, history: &VecDeque<MetricsSnapshot>) -> Vec<Insight> {
    let mut insights = Vec::new();

    if current.memory.used_pct() >= 90.0 {
        insights.push(critical(format!(
            "RAM usage exceeds 90% ({:.1}% used)",
            current.memory.used_pct()
        )));
    }

    if cpu_is_unbalanced(&current.cpu.per_core_usage_pct) {
        insights.push(warning("CPU workload is highly unbalanced"));
    }

    for interface in current.interfaces.iter().filter(|iface| iface.monitored) {
        if interface.operstate != "up" {
            insights.push(critical(format!(
                "Network {} is DOWN ({})",
                interface.name,
                display_state(&interface.operstate)
            )));
        } else if interface_flapped(&interface.name, history) {
            insights.push(warning(format!("Network {} is flapping", interface.name)));
        }
    }

    if current.pki_degraded {
        insights.push(critical(
            "PKI is running in degraded loopback mode; remote API certificates need refresh",
        ));
    }

    if insights.is_empty() {
        insights.push(Insight {
            severity: Severity::Healthy,
            message: "No active anomalies detected".into(),
        });
    }

    insights
}

fn cpu_is_unbalanced(per_core: &[f32]) -> bool {
    let Some(min) = per_core.iter().copied().reduce(f32::min) else {
        return false;
    };
    let Some(max) = per_core.iter().copied().reduce(f32::max) else {
        return false;
    };
    max >= 85.0 && max - min >= 60.0
}

fn interface_flapped(name: &str, history: &VecDeque<MetricsSnapshot>) -> bool {
    let mut previous = None;
    let mut transitions = 0;

    for snapshot in history.iter().rev().take(60).rev() {
        let state = snapshot
            .interfaces
            .iter()
            .find(|iface| iface.name == name)
            .map(|iface| iface.operstate.as_str());
        if let (Some(old), Some(new)) = (previous, state) {
            if old != new {
                transitions += 1;
            }
        }
        previous = state;
    }

    transitions >= 3
}

fn display_state(state: &str) -> &str {
    if state.is_empty() {
        "unknown"
    } else {
        state
    }
}

fn warning(message: impl Into<String>) -> Insight {
    Insight {
        severity: Severity::Warning,
        message: message.into(),
    }
}

fn critical(message: impl Into<String>) -> Insight {
    Insight {
        severity: Severity::Critical,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::{CpuMetrics, MemoryMetrics, NetworkInterfaceMetrics};

    #[test]
    fn reports_memory_cpu_network_and_pki_anomalies() {
        let snapshot = MetricsSnapshot {
            cpu: CpuMetrics {
                total_usage_pct: 50.0,
                per_core_usage_pct: vec![95.0, 10.0],
            },
            memory: MemoryMetrics {
                total_kib: 100,
                available_kib: 5,
                used_kib: 95,
            },
            interfaces: vec![NetworkInterfaceMetrics {
                name: "eth0".into(),
                monitored: true,
                operstate: "down".into(),
                ..Default::default()
            }],
            pki_degraded: true,
            ..Default::default()
        };

        let insights = evaluate(&snapshot, &VecDeque::new());
        assert!(insights.iter().any(|i| i.message.contains("RAM usage")));
        assert!(insights.iter().any(|i| i.message.contains("unbalanced")));
        assert!(insights.iter().any(|i| i.message.contains("eth0 is DOWN")));
        assert!(insights.iter().any(|i| i.message.contains("PKI")));
    }

    #[test]
    fn reports_flapping_interface_from_recent_history() {
        let mut history = VecDeque::new();
        for state in ["up", "down", "up", "down", "up"] {
            history.push_back(MetricsSnapshot {
                interfaces: vec![NetworkInterfaceMetrics {
                    name: "eth0".into(),
                    monitored: true,
                    operstate: state.into(),
                    ..Default::default()
                }],
                ..Default::default()
            });
        }

        assert!(interface_flapped("eth0", &history));
    }

    #[test]
    fn ignores_unmanaged_kernel_tunnel_templates() {
        let snapshot = MetricsSnapshot {
            interfaces: [
                "dummy0", "erspan0", "gre0", "gretap0", "ip6gre0", "sit0", "tunl0",
            ]
            .into_iter()
            .map(|name| NetworkInterfaceMetrics {
                name: name.into(),
                operstate: "down".into(),
                monitored: false,
                ..Default::default()
            })
            .collect(),
            ..Default::default()
        };

        assert_eq!(
            evaluate(&snapshot, &VecDeque::new()),
            vec![Insight {
                severity: Severity::Healthy,
                message: "No active anomalies detected".into(),
            }]
        );
    }
}
