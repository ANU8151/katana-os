use std::process::Command;

use thiserror::Error;
use tracing::{error, info, warn};

const KATANA_PKI: &str = "/usr/local/bin/katana-pki";
const FIRST_BOOT_MARKER: &str = "/run/katana/first-boot";
const PKI_DIR_MARKER: &str = "/run/katana/pki-dir";

#[derive(Debug, Error)]
pub enum PkiError {
    #[error("failed to execute {program}: {source}")]
    Exec {
        program: &'static str,
        source: std::io::Error,
    },
    #[error("{program} exited with status {status}; stderr: {stderr}")]
    Failed {
        program: &'static str,
        status: std::process::ExitStatus,
        stderr: String,
    },
}

fn relay_child_output(line: &str) {
    if line.contains(" ERROR ")
        || line.contains("[pki] fatal")
        || line.contains("[pki] bootstrap failed")
    {
        error!(program = KATANA_PKI, "{line}");
    } else if line.contains(" WARN ") {
        warn!(program = KATANA_PKI, "{line}");
    } else {
        info!(program = KATANA_PKI, "{line}");
    }
}

/// Run the standalone PKI bootstrap oneshot.
///
/// Returns `true` if the oneshot reports first-boot PKI by writing the
/// `/run/katana/first-boot` marker.
pub fn bootstrap() -> Result<bool, PkiError> {
    let _ = std::fs::remove_file(FIRST_BOOT_MARKER);
    let output = Command::new(KATANA_PKI)
        .output()
        .map_err(|source| PkiError::Exec {
            program: KATANA_PKI,
            source,
        })?;
    handle_output(output)
}

/// Refresh leaf certificates after a late network address assignment.
///
/// Keep the first-boot marker intact: it controls maintenance mode for the
/// current boot and a SAN refresh must not change that decision.
pub async fn refresh() -> Result<(), PkiError> {
    let output = tokio::process::Command::new(KATANA_PKI)
        .output()
        .await
        .map_err(|source| PkiError::Exec {
            program: KATANA_PKI,
            source,
        })?;
    handle_output(output).map(|_| ())
}

fn handle_output(output: std::process::Output) -> Result<bool, PkiError> {
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    for line in stdout.lines() {
        relay_child_output(line);
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    for line in stderr.lines() {
        relay_child_output(line);
    }

    if !output.status.success() {
        return Err(PkiError::Failed {
            program: KATANA_PKI,
            status: output.status,
            stderr: if stderr.is_empty() {
                "<no stderr captured>".to_string()
            } else {
                stderr
            },
        });
    }

    if let Ok(pki_dir) = std::fs::read_to_string(PKI_DIR_MARKER) {
        let pki_dir = pki_dir.trim();
        if !pki_dir.is_empty() {
            std::env::set_var("KATANA_PKI_DIR", pki_dir);
        }
    }

    Ok(std::path::Path::new(FIRST_BOOT_MARKER).exists())
}
