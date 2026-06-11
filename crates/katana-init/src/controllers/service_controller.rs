//! ServiceController decision layer.
//!
//! The current PID1 still owns process handles in `ServiceReconciler`, but the
//! restart/backoff policy is centralized here so the next step can move process
//! supervision behind a real typed reconcile queue without changing service
//! semantics.

use std::time::Duration;

use crate::services::RestartPolicy;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExitDecision {
    Restart { delay: Duration },
    Stop,
}

#[derive(Debug, Default)]
pub(super) struct ServiceController;

impl ServiceController {
    pub(super) fn exit_decision(
        restart_policy: RestartPolicy,
        exit_code: Option<i32>,
        stop_requested: bool,
        next_attempt: u32,
    ) -> ExitDecision {
        let should_restart = match restart_policy {
            RestartPolicy::Always => !stop_requested,
            RestartPolicy::OnFailure => exit_code != Some(0) && !stop_requested,
            RestartPolicy::Never => false,
        };

        if should_restart {
            ExitDecision::Restart {
                delay: restart_backoff(next_attempt),
            }
        } else {
            ExitDecision::Stop
        }
    }
}

pub(super) fn restart_backoff(attempt: u32) -> Duration {
    let secs = 1u64.checked_shl(attempt.min(4)).unwrap_or(30).min(30);
    Duration::from_secs(secs)
}
