use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use anyhow::{ensure, Context};
use katana_common::disk_layout::{EFI_MIB, STATE_MIB};
use katana_platform::machine_config::{
    PendingInstall, INSTALL_IN_PROGRESS_PATH, INSTALL_PENDING_PATH,
};
use tokio::sync::{oneshot, watch};
use tracing::{info, warn};

use crate::sequencer::{Phase, Sequencer};

pub async fn run(
    sequencer: &Sequencer,
    mut shutdown: watch::Receiver<bool>,
    reboot: oneshot::Sender<()>,
) {
    if Path::new("/run/katana/install-error").exists() {
        sequencer.transition(Phase::InstallFailed);
        return;
    }
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    let mut last_error = None;
    let pending = loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = interval.tick() => {}
        }
        match reconcile(sequencer) {
            Ok(Some(pending)) => break pending,
            Ok(None) => last_error = None,
            Err(err) => {
                let message = err.to_string();
                if last_error.as_ref() != Some(&message) {
                    warn!("could not acknowledge pending install: {err:#}");
                    last_error = Some(message);
                }
            }
        }
    };
    let no_reboot = pending.apply_mode == "NO_REBOOT";
    let result = tokio::task::spawn_blocking(move || install(pending))
        .await
        .context("join install worker")
        .and_then(|result| result);
    if let Err(error) = result {
        crate::runfs::write_secure("install-error", format!("{error:#}"));
        sequencer.transition(Phase::InstallFailed);
        tracing::error!("declarative installation failed: {error:#}");
        return;
    }
    if no_reboot {
        sequencer.transition(Phase::Installed);
        info!("declarative installation complete, stage Installed");
    } else {
        sequencer.transition(Phase::Rebooting);
        info!("declarative installation complete, rebooting from disk");
        let _ = reboot.send(());
    }
}

fn reconcile(sequencer: &Sequencer) -> anyhow::Result<Option<PendingInstall>> {
    let data = match fs::read(INSTALL_PENDING_PATH) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return match fs::read(INSTALL_IN_PROGRESS_PATH) {
                Ok(data) => {
                    sequencer.transition(Phase::Installing);
                    Ok(Some(serde_json::from_slice(&data).with_context(|| {
                        format!("parse {INSTALL_IN_PROGRESS_PATH}")
                    })?))
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err).with_context(|| format!("read {INSTALL_IN_PROGRESS_PATH}")),
            };
        }
        Err(err) => return Err(err).with_context(|| format!("read {INSTALL_PENDING_PATH}")),
    };
    if *sequencer.subscribe().borrow() != Phase::Installing {
        sequencer.transition(Phase::Installing);
    }
    let pending: PendingInstall =
        serde_json::from_slice(&data).with_context(|| format!("parse {INSTALL_PENDING_PATH}"))?;
    let target = &pending.config.machine.install.disk;
    let disk = pending
        .config
        .inspect_install_disk()
        .with_context(|| format!("inspect install target {target} in {INSTALL_PENDING_PATH}"))?;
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
    fs::rename(INSTALL_PENDING_PATH, INSTALL_IN_PROGRESS_PATH)
        .with_context(|| format!("rename {INSTALL_PENDING_PATH} to {INSTALL_IN_PROGRESS_PATH}"))?;
    sync_install_markers()?;
    info!("install handoff complete at {INSTALL_IN_PROGRESS_PATH}");
    Ok(Some(pending))
}

fn install(pending: PendingInstall) -> anyhow::Result<()> {
    let target = &pending.config.machine.install.disk;
    let _guard = crate::reaper::ORPHAN_REAP_LOCK.lock().map_err(|_| {
        anyhow::anyhow!("cannot reserve installer subprocess exit statuses for {target}")
    })?;
    ensure!(
        matches!(pending.apply_mode.as_str(), "AUTO" | "REBOOT" | "NO_REBOOT"),
        "unsupported provisioning mode in {INSTALL_IN_PROGRESS_PATH} for {target}"
    );
    pending.config.validate().with_context(|| {
        format!("validate install target {target} in {INSTALL_IN_PROGRESS_PATH}")
    })?;
    let diskseq_path = Path::new("/sys/block")
        .join(pending.config.disk_name()?)
        .join("diskseq");
    let read_diskseq = || {
        fs::read_to_string(&diskseq_path).with_context(|| {
            format!(
                "read install disk identity for {target} at {}",
                diskseq_path.display()
            )
        })
    };
    let diskseq = read_diskseq()?;
    let provisioning_yaml = serde_yaml::to_string(&pending.config).with_context(|| {
        format!("serialize {INSTALL_IN_PROGRESS_PATH} configuration for {target}")
    })?;
    katana_installer::run_declarative_install(
        target,
        pending.config.to_machine_config(),
        &provisioning_yaml,
        pending.config.machine.install.wipe,
        || {
            pending.config.validate().with_context(|| {
                format!("recheck {INSTALL_IN_PROGRESS_PATH} install target {target}")
            })?;
            ensure!(
                read_diskseq()? == diskseq,
                "install target {target} changed during payload verification according to {}",
                diskseq_path.display()
            );
            Ok(())
        },
    )
    .with_context(|| format!("install {target} from {INSTALL_IN_PROGRESS_PATH}"))?;
    for path in ["/run/katana/maintenance", "/run/katana/bootstrap-token"] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("remove {path} after installing {target}"))
            }
        }
    }
    fs::remove_file(INSTALL_IN_PROGRESS_PATH)
        .with_context(|| format!("remove {INSTALL_IN_PROGRESS_PATH} after installing {target}"))?;
    sync_install_markers()
}

fn sync_install_markers() -> anyhow::Result<()> {
    fs::File::open("/run/katana")
        .context("open /run/katana to sync installer markers")?
        .sync_all()
        .context("sync installer markers in /run/katana")
}
