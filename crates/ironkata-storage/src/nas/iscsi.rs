#![deny(unsafe_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tracing::info;
use uuid::Uuid;

use crate::error::{Result, StorageError};

use super::record::IscsiConfig;
use super::secret::NasCredentials;

/// Discover iSCSI targets on a portal.
///
/// Runs: `iscsiadm -m discovery -t sendtargets -p <portal>`
pub async fn iscsi_discover(portal: &str) -> Result<Vec<String>> {
    let output = Command::new("iscsiadm")
        .args(["-m", "discovery", "-t", "sendtargets", "-p", portal])
        .output()
        .map_err(|e| StorageError::IscsiFailed(format!("iscsiadm discovery spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::IscsiFailed(format!(
            "iscsiadm discovery {portal}: {stderr}"
        )));
    }

    // Parse output: one line per target, format "<portal> <iqn>"
    let stdout = String::from_utf8_lossy(&output.stdout);
    let targets: Vec<String> = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1).map(|s| s.to_string()))
        .collect();

    info!(portal, count = targets.len(), "iSCSI targets discovered");
    Ok(targets)
}

/// Login to an iSCSI target.
///
/// If CHAP credentials are provided, password is passed via stdin pipe —
/// never in command-line arguments.
///
/// Returns the block device path after waiting for it to appear.
pub async fn iscsi_login(cfg: &IscsiConfig, creds: Option<&NasCredentials>) -> Result<PathBuf> {
    // Configure CHAP auth if credentials provided.
    if let Some(creds) = creds {
        // Set CHAP auth mode.
        run_iscsiadm(&[
            "-m",
            "node",
            "-T",
            &cfg.iqn,
            "-p",
            &cfg.portal,
            "--op=update",
            "-n",
            "node.session.auth.authmethod",
            "-v",
            "CHAP",
        ])?;

        // Set CHAP username.
        run_iscsiadm(&[
            "-m",
            "node",
            "-T",
            &cfg.iqn,
            "-p",
            &cfg.portal,
            "--op=update",
            "-n",
            "node.session.auth.username",
            "-v",
            &creds.username,
        ])?;

        // Write CHAP password via stdin pipe — never in args.
        let mut child = Command::new("iscsiadm")
            .args([
                "-m",
                "node",
                "-T",
                &cfg.iqn,
                "-p",
                &cfg.portal,
                "--op=update",
                "-n",
                "node.session.auth.password",
                "-v",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| StorageError::IscsiFailed(format!("iscsiadm spawn: {e}")))?;

        if let Some(ref mut stdin) = child.stdin {
            stdin
                .write_all(creds.password.as_bytes())
                .map_err(|e| StorageError::IscsiFailed(format!("write CHAP password: {e}")))?;
        }
        // Close stdin to signal EOF.
        drop(child.stdin.take());

        let status = child
            .wait()
            .map_err(|e| StorageError::IscsiFailed(format!("wait iscsiadm: {e}")))?;

        if !status.success() {
            return Err(StorageError::IscsiFailed(
                "failed to set CHAP password".to_string(),
            ));
        }
    }

    // Login to the target.
    run_iscsiadm(&["-m", "node", "-T", &cfg.iqn, "-p", &cfg.portal, "--login"])?;

    info!(
        iqn = %cfg.iqn,
        portal = %cfg.portal,
        "iSCSI target logged in"
    );

    // Wait up to 10s for the block device to appear.
    let device = wait_for_iscsi_device(&cfg.iqn, cfg.lun, 10)?;
    Ok(device)
}

/// Logout from an iSCSI target.
pub async fn iscsi_logout(cfg: &IscsiConfig) -> Result<()> {
    run_iscsiadm(&["-m", "node", "-T", &cfg.iqn, "-p", &cfg.portal, "--logout"])?;

    info!(
        iqn = %cfg.iqn,
        portal = %cfg.portal,
        "iSCSI target logged out"
    );

    Ok(())
}

/// Find the block device for an iSCSI target + LUN.
///
/// Scans `/dev/disk/by-path/` for a symlink matching the IQN and LUN,
/// then resolves it to the actual `/dev/sdX` path.
pub fn find_iscsi_device(iqn: &str, lun: u32) -> Option<PathBuf> {
    let by_path = Path::new("/dev/disk/by-path");
    if !by_path.exists() {
        return None;
    }

    let entries = std::fs::read_dir(by_path).ok()?;
    let lun_suffix = format!("-lun-{lun}");

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // Match pattern: "ip-<portal>-iscsi-<iqn>-lun-<N>"
        if name_str.contains(iqn) && name_str.ends_with(&lun_suffix) {
            // Resolve symlink to actual device.
            if let Ok(target) = std::fs::canonicalize(entry.path()) {
                return Some(target);
            }
        }
    }

    None
}

/// Wait for an iSCSI block device to appear (up to `timeout_secs` seconds).
fn wait_for_iscsi_device(iqn: &str, lun: u32, timeout_secs: u64) -> Result<PathBuf> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);

    while std::time::Instant::now() < deadline {
        if let Some(device) = find_iscsi_device(iqn, lun) {
            info!(
                device = %device.display(),
                iqn,
                lun,
                "iSCSI block device detected"
            );
            return Ok(device);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }

    Err(StorageError::IscsiFailed(format!(
        "block device for {iqn} LUN {lun} did not appear within {timeout_secs}s"
    )))
}

/// Generate an iSCSI initiator name for this node.
///
/// Format: `iqn.2024-01.io.ironkata:node-<uuid>`
///
/// Written to `/etc/iscsi/initiatorname.iscsi` at first boot.
pub fn generate_initiator_name() -> String {
    format!("iqn.2024-01.io.ironkata:node-{}", Uuid::new_v4())
}

/// Ensure the initiator name is set. If the file doesn't exist, generate
/// a new one and persist it.
pub fn ensure_initiator_name() -> Result<String> {
    let path = Path::new("/etc/iscsi/initiatorname.iscsi");

    if path.exists() {
        let content = std::fs::read_to_string(path)?;
        for line in content.lines() {
            let line = line.trim();
            if line.starts_with("InitiatorName=") {
                return Ok(line.trim_start_matches("InitiatorName=").to_string());
            }
        }
    }

    // Generate and persist.
    let name = generate_initiator_name();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, format!("InitiatorName={name}\n"));

    info!(initiator = %name, "iSCSI initiator name generated");
    Ok(name)
}

/// Attach an iSCSI block device to a VM.
///
/// iSCSI block devices are attached to Dragonball as virtio-blk — this
/// function simply returns the block device path. The caller passes it to
/// the VM as a block device.
pub async fn attach_iscsi_to_vm(block_device: &Path) -> Result<PathBuf> {
    // Verify device exists.
    if !block_device.exists() {
        return Err(StorageError::IscsiFailed(format!(
            "block device {} does not exist",
            block_device.display()
        )));
    }

    Ok(block_device.to_path_buf())
}

/// Run an iscsiadm command and check exit status.
fn run_iscsiadm(args: &[&str]) -> Result<()> {
    let output = Command::new("iscsiadm")
        .args(args)
        .output()
        .map_err(|e| StorageError::IscsiFailed(format!("iscsiadm spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::IscsiFailed(format!(
            "iscsiadm {}: {stderr}",
            args.join(" ")
        )));
    }

    Ok(())
}
