//! STATE disk encryption key management.
//!
//! Key storage priority (first available wins):
//!   1. Kernel cmdline `katana.state.key=<hex64>` (operator-injected, e.g. from network KMS)
//!   2. EFI NVRAM variable KatanaStateKey (persists across reboots without disk storage)
//!   3. Keyfile at /run/katana-efi/state.key (if EFI partition is mounted)
//!   4. Auto-generate + warn (ephemeral encryption — survives reboot only if EFI available)

use std::os::unix::fs::PermissionsExt;

use tracing::{info, warn};

/// EFI variable path for the Katana STATE encryption key.
/// GUID: 8be4df61-93ca-11d2-aa0d-00e098032b8c (EFI global variable GUID)
const EFI_VAR_PATH: &str =
    "/sys/firmware/efi/efivars/KatanaStateKey-8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// Key file path on tmpfs (used by cryptsetup --key-file).
const KEY_TMPFS_PATH: &str = "/run/katana/state.key";

/// EFI variable attribute flags:
/// EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_BOOTSERVICE_ACCESS | EFI_VARIABLE_RUNTIME_ACCESS
const EFI_ATTR_BYTES: [u8; 4] = [7, 0, 0, 0];

/// Return `false` if `katana.state.encrypt=0` is in the kernel cmdline (default: enabled).
pub fn is_encryption_enabled() -> bool {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    !cmdline
        .split_whitespace()
        .any(|t| t == "katana.state.encrypt=0")
}

/// Parse `katana.state.key=<64 hex chars>` from the kernel cmdline.
///
/// The hex string must be exactly 64 characters (32 bytes).
#[allow(dead_code)]
pub fn read_cmdline_key() -> Option<Vec<u8>> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok()?;
    let hex = cmdline
        .split_whitespace()
        .find_map(|t| t.strip_prefix("katana.state.key=").map(str::to_string))?;
    if hex.len() != 64 {
        warn!(
            len = hex.len(),
            "cmdline state key: expected 64 hex chars, ignoring"
        );
        return None;
    }
    let mut key = Vec::with_capacity(32);
    for pair in hex.as_bytes().chunks_exact(2) {
        let pair = match std::str::from_utf8(pair) {
            Ok(pair) => pair,
            Err(e) => {
                warn!(error = %e, "cmdline state key: invalid UTF-8, ignoring");
                return None;
            }
        };
        match u8::from_str_radix(pair, 16) {
            Ok(byte) => key.push(byte),
            Err(e) => {
                warn!(error = %e, "cmdline state key: invalid hexadecimal, ignoring");
                return None;
            }
        }
    }
    Some(key)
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
    data.get(4..36).map(<[u8]>::to_vec)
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

/// Write the raw 32-byte key to a tmpfs file at `/run/katana/state.key` (mode 0600).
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
///   1. Kernel cmdline `katana.state.key=<hex64>`
///   2. EFI NVRAM variable
///   3. Auto-generate (random) and attempt to persist in EFI NVRAM
///
/// Returns an error if `/dev/urandom` is unavailable when key generation is
/// required.  A predictable encryption key would defeat at-rest protection, so
/// we hard-fail rather than silently falling back to a deterministic fill.
pub fn load_or_generate_key() -> std::io::Result<Vec<u8>> {
    // 1. Kernel cmdline.
    if let Some(key) = read_cmdline_key() {
        info!("STATE encryption key: loaded from kernel cmdline");
        return Ok(key);
    }

    // 2. EFI NVRAM.
    if let Some(key) = read_efi_key() {
        info!("STATE encryption key: loaded from EFI NVRAM");
        return Ok(key);
    }

    // 3. Generate a new random key — hard-fail if /dev/urandom is unavailable.
    let mut key = vec![0u8; 32];
    fill_random(&mut key)?;
    info!("STATE encryption key: generated new random key (ephemeral unless EFI available)");

    // Attempt to persist in EFI NVRAM for future reboots.
    if write_efi_key(&key) {
        info!("STATE encryption key persisted in EFI NVRAM — survives reboot");
    } else {
        warn!(
            "STATE encryption key NOT persisted (no EFI NVRAM available) — \
             rebooting without the key will make the STATE disk unreadable. \
             Use katana.state.key=<hex> on the kernel cmdline to supply the key."
        );
    }

    Ok(key)
}

/// Fill `buf` with random bytes from `/dev/urandom`.
///
/// Returns an error rather than falling back to a deterministic fill — a
/// predictable key would silently defeat at-rest encryption.
fn fill_random(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}
