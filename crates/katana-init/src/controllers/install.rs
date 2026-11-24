use std::fs;
use std::io;
use std::time::Duration;

use katana_common::disk_layout::{EFI_MIB, STATE_MIB};
use katana_platform::machine_config::{
    PendingInstall, INSTALL_IN_PROGRESS_PATH, INSTALL_PENDING_PATH,
};
use tracing::{info, warn};

use crate::sequencer::{Phase, Sequencer};

pub async fn run(sequencer: &Sequencer) {
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    let mut last_error = None;
    loop {
        interval.tick().await;
        match reconcile(sequencer) {
            Ok(true) => return,
            Ok(false) => last_error = None,
            Err(err) => {
                let message = err.to_string();
                if last_error.as_ref() != Some(&message) {
                    warn!(error = %err, "could not acknowledge pending install");
                    last_error = Some(message);
                }
            }
        }
    }
}

fn reconcile(sequencer: &Sequencer) -> anyhow::Result<bool> {
    let data = match fs::read(INSTALL_PENDING_PATH) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let in_progress = std::path::Path::new(INSTALL_IN_PROGRESS_PATH).try_exists()?;
            if in_progress {
                sequencer.transition(Phase::Installing);
            }
            return Ok(in_progress);
        }
        Err(err) => return Err(err.into()),
    };
    if *sequencer.subscribe().borrow() != Phase::Installing {
        sequencer.transition(Phase::Installing);
    }
    let pending: PendingInstall = serde_json::from_slice(&data)?;
    let disk = pending.config.inspect_install_disk()?;
    let target = &pending.config.machine.install.disk;
    let model = disk.model.as_deref().unwrap_or("unknown");
    let sectors = disk.sectors;
    info!("inspected install target {target} model={model:?} sectors={sectors}");
    info!(
        wipe = pending.config.machine.install.wipe,
        apply_mode = %pending.apply_mode,
        esp_mib = EFI_MIB,
        state_mib = STATE_MIB,
        "planned GPT layout: ESP, System A (root and verity), System B (root and verity), META, STATE, EPHEMERAL"
    );
    fs::rename(INSTALL_PENDING_PATH, INSTALL_IN_PROGRESS_PATH)?;
    fs::File::open("/run/katana")?.sync_all()?;
    info!("install handoff complete at {INSTALL_IN_PROGRESS_PATH}");
    Ok(true)
}
