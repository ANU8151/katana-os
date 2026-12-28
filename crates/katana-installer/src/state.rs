//! Shared STATE activation for PID 1 and the signed installer. No key ever
//! goes through argv, the ESP, a named temporary file or an EFI write.
use anyhow::{ensure, Context, Result};
use katana_crypto::tpm;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use zeroize::Zeroizing;

const MAPPER: &str = "/dev/mapper/katana-state";
const EFI_KEY: &str =
    "/sys/firmware/efi/efivars/KatanaStateKey-8be4df61-93ca-11d2-aa0d-00e098032b8c";

pub struct StateAccess {
    key: Option<Zeroizing<Vec<u8>>>,
}

pub struct StateDevice {
    pub path: String,
    close: bool,
}

impl StateDevice {
    /// The mount now owns the mapping until STATE teardown.
    pub fn keep_mounted(mut self) {
        self.close = false;
    }
}

impl Drop for StateDevice {
    fn drop(&mut self) {
        if self.close
            && !Command::new("cryptsetup")
                .args(["close", "katana-state"])
                .status()
                .is_ok_and(|s| s.success())
        {
            tracing::error!("could not close STATE mapper");
        }
    }
}

impl StateAccess {
    /// Installer preflight runs before clearing signatures or partitioning.
    pub(super) fn for_install() -> Result<Self> {
        Self::authorize(false)
    }

    fn authorize(existing: bool) -> Result<Self> {
        let cmdline = fs::read_to_string("/proc/cmdline")?;
        let flag = |arg| cmdline.split_whitespace().any(|token| token == arg);
        if flag("katana.state.encrypt=0") {
            ensure!(
                flag("katana.dev=1") && Path::new("/usr/share/katana/dev-state").is_file(),
                "unencrypted STATE requires an explicit development image and boot"
            );
            return Ok(Self { key: None });
        }
        Self::production(
            existing,
            &cmdline,
            Path::new(EFI_KEY),
            tpm::validated_state_handle,
            tpm::StateHandle::unseal,
        )
    }

    fn production<T>(
        existing: bool,
        cmdline: &str,
        efi: &Path,
        validate: impl FnOnce() -> Result<T>,
        unseal: impl FnOnce(T) -> Result<Zeroizing<Vec<u8>>>,
    ) -> Result<Self> {
        let handle = validate()?;
        let key = if cmdline
            .split_whitespace()
            .any(|t| t == "katana.state.recovery=1")
        {
            ensure!(
                existing,
                "STATE recovery requires an existing encrypted volume"
            );
            recovery_key(cmdline, efi)?
        } else {
            unseal(handle)?
        };
        Ok(Self { key: Some(key) })
    }

    pub fn mount_existing_or_blank(device: &str) -> Result<StateDevice> {
        Self::prepare_boot(device, Self::authorize, Self::open)
    }

    fn prepare_boot<T>(
        device: &str,
        authorize: impl FnOnce(bool) -> Result<Self>,
        activate: impl FnOnce(&Self, &str, bool) -> Result<T>,
    ) -> Result<T> {
        let mut file = File::open(device).context("probe STATE")?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let existing = &header == b"LUKS\xba\xbe\x00\x02";
        let access = authorize(existing)?;
        if existing || (access.key.is_none() && has_ext4_magic(&file)?) {
            return activate(&access, device, false);
        }
        // A failed signature/tool probe is never evidence that formatting is safe.
        ensure!(
            header == [0; 8] && entirely_zero(&mut file)?,
            "unknown or plaintext STATE; refusing automatic format"
        );
        activate(&access, device, true)
    }

    pub(super) fn open(&self, device: &str, fresh: bool) -> Result<StateDevice> {
        let mapping = match &self.key {
            None => StateDevice {
                path: device.into(),
                close: false,
            },
            Some(key) => {
                ensure!(
                    !Path::new(MAPPER).try_exists()?,
                    "STATE mapper already exists"
                );
                if fresh {
                    cryptsetup(
                        &[
                            "luksFormat",
                            "--type",
                            "luks2",
                            "--batch-mode",
                            "--label",
                            "KATANA_STATE",
                            device,
                        ],
                        key,
                    )?;
                }
                cryptsetup(&["open", "--type", "luks2", device, "katana-state"], key)?;
                StateDevice {
                    path: MAPPER.into(),
                    close: true,
                }
            }
        };
        if fresh {
            super::run_mkfs_with_retry(
                "mkfs.ext4",
                &["-L", "KATANA_STATE", "-F", &mapping.path],
                None,
                device,
                &mapping.path,
            )?;
        }
        Ok(mapping)
    }

    pub(super) fn mounted_device<'a>(&self, raw: &'a str) -> &'a str {
        if self.key.is_some() {
            MAPPER
        } else {
            raw
        }
    }
}

fn has_ext4_magic(file: &File) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;
    let mut magic = [0; 2];
    file.read_exact_at(&mut magic, 1080)?;
    Ok(magic == [0x53, 0xef])
}

fn entirely_zero(reader: &mut impl Read) -> std::io::Result<bool> {
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            return Ok(true);
        }
        if buffer[..n].iter().any(|b| *b != 0) {
            return Ok(false);
        }
    }
}

fn cryptsetup(args: &[&str], key: &[u8]) -> Result<()> {
    let mut child = Command::new("cryptsetup")
        .args(["--key-file", "-"])
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .context("start STATE cryptsetup")?;
    let sent = child
        .stdin
        .take()
        .context("cryptsetup stdin")?
        .write_all(key);
    let status = child.wait()?;
    sent?;
    ensure!(status.success(), "STATE cryptsetup failed: {status}");
    Ok(())
}

/// Explicit operator recovery can unlock a legacy LUKS2 keyslot only.
fn recovery_key(cmdline: &str, efi: &Path) -> Result<Zeroizing<Vec<u8>>> {
    if let Some(hex) = cmdline
        .split_whitespace()
        .find_map(|t| t.strip_prefix("katana.state.key="))
    {
        ensure!(
            hex.len() == 64 && hex.is_ascii(),
            "invalid STATE recovery key"
        );
        let mut key = Zeroizing::new(Vec::with_capacity(32));
        for i in (0..64).step_by(2) {
            key.push(u8::from_str_radix(&hex[i..i + 2], 16)?);
        }
        return Ok(key);
    }
    let variable = Zeroizing::new(fs::read(efi).context("read STATE EFI recovery variable")?);
    ensure!(variable.len() == 36, "invalid STATE EFI recovery key");
    Ok(Zeroizing::new(variable[4..].to_vec()))
}

#[cfg(test)]
mod tests;
