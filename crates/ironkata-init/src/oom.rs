/// PSI-based OOM controller.
///
/// Monitors `/proc/pressure/memory` every 500 ms. When memory pressure exceeds
/// thresholds, scores cgroups under `/sys/fs/cgroup/ironkata/` and kills the
/// worst offender via `cgroup.kill`.
///
/// Thresholds (matches Talos behaviour):
///   - `some avg10 > 80` OR `full avg10 > 40`
use std::time::Duration;

use tracing::{info, warn};

const CHECK_INTERVAL: Duration = Duration::from_millis(500);
const SOME_AVG10_THRESHOLD: f64 = 80.0;
const FULL_AVG10_THRESHOLD: f64 = 40.0;
const CGROUP_ROOT: &str = "/sys/fs/cgroup/ironkata";

/// Parse a PSI line like:
///   `some avg10=12.34 avg60=5.67 avg300=2.34 total=123456`
fn parse_psi_value(line: &str, key: &str) -> Option<f64> {
    line.split_whitespace()
        .find(|t| t.starts_with(key))?
        .split('=')
        .nth(1)?
        .parse()
        .ok()
}

/// Read memory pressure from `/proc/pressure/memory`.
/// Returns `(some_avg10, full_avg10)` or `None` if the file is unavailable.
fn read_memory_pressure() -> Option<(f64, f64)> {
    let content = std::fs::read_to_string("/proc/pressure/memory").ok()?;
    let mut some_avg10 = None;
    let mut full_avg10 = None;
    for line in content.lines() {
        if line.starts_with("some ") {
            some_avg10 = parse_psi_value(line, "avg10=");
        } else if line.starts_with("full ") {
            full_avg10 = parse_psi_value(line, "avg10=");
        }
    }
    Some((some_avg10?, full_avg10?))
}

/// Score a cgroup by reading its `memory.current` value.
/// Higher score = higher kill priority.
fn cgroup_memory_bytes(path: &std::path::Path) -> u64 {
    std::fs::read_to_string(path.join("memory.current"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Evaluate a CEL expression to score a cgroup.
/// Context variables: `memory_used_bytes` (uint), `cgroup_name` (string).
/// Returns the score (higher = kill first). Falls back to memory_used_bytes on error.
fn score_cgroup_cel(expr: &str, name: &str, mem: u64) -> u64 {
    use cel_interpreter::{Context, Program, Value};
    let Ok(program) = Program::compile(expr) else {
        return mem;
    };
    let mut ctx = Context::default();
    ctx.add_variable("memory_used_bytes", Value::UInt(mem)).ok();
    ctx.add_variable(
        "cgroup_name",
        Value::String(std::sync::Arc::new(name.to_string())),
    )
    .ok();
    match program.execute(&ctx) {
        Ok(Value::UInt(v)) => v,
        Ok(Value::Int(v)) => v.max(0) as u64,
        _ => mem,
    }
}

/// Kill the highest-scored cgroup under CGROUP_ROOT.
fn kill_worst_cgroup() {
    let root = std::path::Path::new(CGROUP_ROOT);
    if !root.exists() {
        return;
    }

    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) => {
            warn!(error = %e, "OOM: cannot read cgroup root");
            return;
        }
    };

    // Load optional CEL scoring expression from MachineConfig.
    let cel_expr = ironkata_common::machine_config::parse_machine_config(
        &std::fs::read_to_string("/etc/ironkata/config.yaml").unwrap_or_default(),
    )
    .ok()
    .and_then(|c| c.machine.oom_score_expression);

    let mut best: Option<(u64, std::path::PathBuf)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let kill_file = path.join("cgroup.kill");
        if !kill_file.exists() {
            continue;
        }
        let mem = cgroup_memory_bytes(&path);
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let score = if let Some(ref expr) = cel_expr {
            score_cgroup_cel(expr, &name, mem)
        } else {
            mem
        };
        match &best {
            None => best = Some((score, path)),
            Some((best_score, _)) if score > *best_score => best = Some((score, path)),
            _ => {}
        }
    }

    if let Some((mem, path)) = best {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        info!(
            cgroup = %name,
            memory_bytes = mem,
            "OOM controller: killing cgroup"
        );
        if let Err(e) = std::fs::write(path.join("cgroup.kill"), "1") {
            warn!(cgroup = %name, error = %e, "OOM: failed to write cgroup.kill");
        }
    }
}

/// Spawn the OOM monitor as a background tokio task.
/// Returns immediately; the monitor runs for the process lifetime.
pub fn spawn() {
    // If PSI is not available on this kernel, skip silently.
    if !std::path::Path::new("/proc/pressure/memory").exists() {
        info!("OOM controller: /proc/pressure/memory not available — skipping");
        return;
    }

    tokio::spawn(async move {
        info!("OOM controller started (PSI threshold: some_avg10>{SOME_AVG10_THRESHOLD}, full_avg10>{FULL_AVG10_THRESHOLD})");
        let mut interval = tokio::time::interval(CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;

            let (some_avg10, full_avg10) = match read_memory_pressure() {
                Some(v) => v,
                None => continue,
            };

            if some_avg10 > SOME_AVG10_THRESHOLD || full_avg10 > FULL_AVG10_THRESHOLD {
                warn!(
                    some_avg10,
                    full_avg10,
                    "OOM controller: memory pressure threshold exceeded — killing worst cgroup"
                );
                // Run synchronous cgroup scanning on blocking thread pool.
                tokio::task::spawn_blocking(kill_worst_cgroup).await.ok();
            }
        }
    });
}
