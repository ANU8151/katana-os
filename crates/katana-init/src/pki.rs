use std::process::Command;

use thiserror::Error;

const KATANA_PKI: &str = "/usr/local/bin/katana-pki";
const FIRST_BOOT_MARKER: &str = "/run/katana/first-boot";

#[derive(Debug, Error)]
pub enum PkiError {
    #[error("failed to execute {program}: {source}")]
    Exec {
        program: &'static str,
        source: std::io::Error,
    },
    #[error("{program} exited with status {status}")]
    Failed {
        program: &'static str,
        status: std::process::ExitStatus,
    },
}

/// Run the standalone PKI bootstrap oneshot.
///
/// Returns `true` if the oneshot reports first-boot PKI by writing the
/// `/run/katana/first-boot` marker.
pub fn bootstrap() -> Result<bool, PkiError> {
    let _ = std::fs::remove_file(FIRST_BOOT_MARKER);

    let status = Command::new(KATANA_PKI)
        .status()
        .map_err(|source| PkiError::Exec {
            program: KATANA_PKI,
            source,
        })?;

    if !status.success() {
        return Err(PkiError::Failed {
            program: KATANA_PKI,
            status,
        });
    }

    Ok(std::path::Path::new(FIRST_BOOT_MARKER).exists())
}
