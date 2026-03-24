//! STATE disk encryption key management.
//!
//! Key storage priority (first available wins):
//!   1. Kernel cmdline `ironkata.state.key=<hex64>` (operator-injected, e.g. from network KMS)
//!   2. EFI NVRAM variable IronKataStateKey (persists across reboots without disk storage)
//!   3. Keyfile at /run/ironkata-efi/state.key (if EFI partition is mounted)
//!   4. Auto-generate + warn (ephemeral encryption — survives reboot only if EFI available)

use std::os::unix::fs::PermissionsExt;

use tracing::{info, warn};

/// EFI variable path for the IronKata STATE encryption key.
/// GUID: 8be4df61-93ca-11d2-aa0d-00e098032b8c (EFI global variable GUID)
const EFI_VAR_PATH: &str =
    "/sys/firmware/efi/efivars/IronKataStateKey-8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// Key file path on tmpfs (used by cryptsetup --key-file).
const KEY_TMPFS_PATH: &str = "/run/ironkata/state.key";

/// EFI variable attribute flags:
/// EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_BOOTSERVICE_ACCESS | EFI_VARIABLE_RUNTIME_ACCESS
const EFI_ATTR_BYTES: [u8; 4] = [7, 0, 0, 0];

/// Return `false` if `ironkata.state.encrypt=0` is in the kernel cmdline (default: enabled).
pub fn is_encryption_enabled() -> bool {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    !cmdline
        .split_whitespace()
        .any(|t| t == "ironkata.state.encrypt=0")
}

/// Parse `ironkata.state.key=<64 hex chars>` from the kernel cmdline.
///
/// The hex string must be exactly 64 characters (32 bytes).
#[allow(dead_code)]
pub fn read_cmdline_key() -> Option<Vec<u8>> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok()?;
    let hex = cmdline
        .split_whitespace()
        .find_map(|t| t.strip_prefix("ironkata.state.key=").map(str::to_string))?;
    if hex.len() != 64 {
        warn!(
            len = hex.len(),
            "cmdline state key: expected 64 hex chars, ignoring"
        );
        return None;
    }
    (0..32)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

/// Read the STATE key from the EFI NVRAM variable.
///
/// The first 4 bytes are EFI attribute flags; the next 32 bytes are the key.
#[allow(dead_code)]
pub fn read_efi_key() -> Option<Vec<u8>> {
    let data = std::fs::read(EFI_VAR_PATH).ok()?;
    if data.len() < 36 {
        warn!(
            len = data.len(),
            "EFI state key variable too short (expected ≥36 bytes)"
        );
        return None;
    }
    // First 4 bytes = EFI attribute flags; next 32 = key.
    Some(data[4..36].to_vec())
}

/// Write the STATE key to the EFI NVRAM variable.
///
/// Prepends 4-byte EFI attribute flags. Returns `true` on success.
#[allow(dead_code)]
pub fn write_efi_key(key: &[u8]) -> bool {
    if key.len() != 32 {
        warn!(len = key.len(), "write_efi_key: key must be 32 bytes");
        return false;
    }

    // EFI efivars are immutable by default — remove the immutable flag first.
    let _ = std::process::Command::new("chattr")
        .args(["-i", EFI_VAR_PATH])
        .output();

    let mut payload = Vec::with_capacity(36);
    payload.extend_from_slice(&EFI_ATTR_BYTES);
    payload.extend_from_slice(key);

    match std::fs::write(EFI_VAR_PATH, &payload) {
        Ok(()) => {
            info!(path = EFI_VAR_PATH, "STATE key written to EFI variable");
            true
        }
        Err(e) => {
            warn!(path = EFI_VAR_PATH, error = %e, "failed to write STATE key to EFI variable");
            false
        }
    }
}

/// Write the raw 32-byte key to a tmpfs file at `/run/ironkata/state.key` (mode 0600).
///
/// cryptsetup reads the key from this file via `--key-file`.
pub fn write_key_to_tmpfs(key: &[u8]) {
    let path = std::path::Path::new(KEY_TMPFS_PATH);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(path, key) {
        Ok(()) => {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            info!(
                path = KEY_TMPFS_PATH,
                "STATE encryption key written to tmpfs"
            );
        }
        Err(e) => warn!(path = KEY_TMPFS_PATH, error = %e, "failed to write STATE key to tmpfs"),
    }
}

/// Load or generate the 32-byte STATE disk encryption key.
///
/// Priority:
///   1. Kernel cmdline `ironkata.state.key=<hex64>`
///   2. EFI NVRAM variable
///   3. Auto-generate (random) and attempt to persist in EFI NVRAM
pub fn load_or_generate_key() -> Vec<u8> {
    // 1. Kernel cmdline.
    if let Some(key) = read_cmdline_key() {
        info!("STATE encryption key: loaded from kernel cmdline");
        return key;
    }

    // 2. EFI NVRAM.
    if let Some(key) = read_efi_key() {
        info!("STATE encryption key: loaded from EFI NVRAM");
        return key;
    }

    // 3. Generate a new random key.
    let mut key = vec![0u8; 32];
    fill_random(&mut key);
    info!("STATE encryption key: generated new random key (ephemeral unless EFI available)");

    // Attempt to persist in EFI NVRAM for future reboots.
    if write_efi_key(&key) {
        info!("STATE encryption key persisted in EFI NVRAM — survives reboot");
    } else {
        warn!(
            "STATE encryption key NOT persisted (no EFI NVRAM available) — \
             rebooting without the key will make the STATE disk unreadable. \
             Use ironkata.state.key=<hex> on the kernel cmdline to supply the key."
        );
    }

    key
}

/// Fill `buf` with random bytes from `/dev/urandom`.
fn fill_random(buf: &mut [u8]) {
    use std::io::Read;
    match std::fs::File::open("/dev/urandom") {
        Ok(mut f) => {
            if f.read_exact(buf).is_err() {
                warn!("failed to read /dev/urandom — falling back to deterministic fill");
                pseudo_random_fill(buf);
            }
        }
        Err(e) => {
            warn!(error = %e, "/dev/urandom not available — falling back to deterministic fill");
            pseudo_random_fill(buf);
        }
    }
}

/// Pseudo-random fill using time + PID as entropy (last-resort fallback).
fn pseudo_random_fill(buf: &mut [u8]) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0xdeadbeef);
    seed ^= std::process::id() as u64;
    for (i, b) in buf.iter_mut().enumerate() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = ((seed >> (i % 8 * 8)) ^ seed >> 32) as u8;
    }
}
