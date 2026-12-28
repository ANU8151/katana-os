use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use tracing::{info, warn};
use zeroize::{Zeroize, Zeroizing};

/// Handle to TPM2-sealed key material.
pub struct SealedKey {
    blob: Vec<u8>,
    handle: Option<u32>,
    software_fallback: bool,
    policy_file: Option<PathBuf>,
}

/// Production lifecycle contract for TPM-bound FDE/secrets material.
///
/// This is intentionally represented as JSON so storage, secrets, support
/// bundles, and release checks can share one stable policy surface without
/// exposing sealed key bytes.
pub fn fde_lifecycle_policy() -> serde_json::Value {
    let ak_registry = fde_registry();
    let seal_policy = fde_policy_file().ok().flatten();
    let pcr_bound = seal_policy.is_some();
    let rotation_generation = std::env::var("KATANA_TPM_KEY_ROTATION_GENERATION")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    serde_json::json!({
        "schema_version": "katana.io/tpm-fde-lifecycle/v1alpha1",
        "backend": "tpm2",
        "ak_registry": ak_registry,
        "seal_policy_file": seal_policy,
        "seal_handle": fde_handle().ok().flatten().map(|handle| format!("0x{handle:08x}")),
        "pcr_bound": pcr_bound,
        "rotation": {
            "generation": rotation_generation,
            "required_for_generation_mismatch": true,
        },
        "recovery": {
            "operator_recovery_required": true,
            "plaintext_fallback_allowed": std::env::var("KATANA_TPM_INSECURE_SOFTWARE_SEAL").as_deref() == Ok("1"),
        },
    })
}

// STATE must be unlocked before /var/lib/katana is accessible. The verified
// rootfs can carry the public enrollment records. Workload object files use
// their own policy and never inherit the STATE handle.
const EARLY_FDE: &str = "/usr/share/katana/fde";

fn fde_registry() -> PathBuf {
    std::env::var_os("KATANA_TPM_AK_REGISTRY")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let early = Path::new(EARLY_FDE).join("ak-registry.json");
            if early.exists() {
                early
            } else {
                "/var/lib/katana/tpm/ak-registry.json".into()
            }
        })
}

/// Guard legacy object cleanup even when STATE policy validation is incomplete.
pub fn is_state_handle(handle: u32) -> anyhow::Result<bool> {
    Ok(fde_handle()? == Some(handle))
}

fn fde_handle() -> anyhow::Result<Option<u32>> {
    if std::env::var_os("KATANA_TPM_SEAL_HANDLE").is_some() {
        return configured_handle();
    }
    match std::fs::read_to_string(Path::new(EARLY_FDE).join("handle")) {
        Ok(s) => Ok(Some(u32::from_str_radix(
            s.trim().trim_start_matches("0x"),
            16,
        )?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn fde_policy_file() -> anyhow::Result<Option<PathBuf>> {
    if std::env::var_os("KATANA_TPM_SEAL_POLICY_FILE").is_some() {
        return configured_policy_file();
    }
    let path = Path::new(EARLY_FDE).join("policy.bin");
    Ok(path.is_file().then_some(path))
}

#[derive(PartialEq, Eq)]
pub struct StateEnrollment {
    handle: u32,
    policy: [u8; 32],
    ak: String,
}

pub fn validate_fde_lifecycle_policy() -> anyhow::Result<StateEnrollment> {
    if !is_tpm_available() {
        anyhow::bail!("TPM/FDE lifecycle requires /dev/tpm0 or /dev/tpmrm0");
    }
    read_enrollment(
        fde_handle()?,
        fde_policy_file()?.as_deref(),
        &fde_registry(),
        std::env::var("KATANA_TPM_INSECURE_SOFTWARE_SEAL").as_deref() == Ok("1"),
    )
}

/// Read only the target's signed early-boot files. The installer's environment
/// and mounted STATE must never supply missing fields for the next boot.
pub fn image_state_enrollment(root: &Path) -> anyhow::Result<StateEnrollment> {
    let dir = root.join(EARLY_FDE.trim_start_matches('/'));
    let raw = std::fs::read_to_string(dir.join("handle"))?;
    read_enrollment(
        Some(u32::from_str_radix(
            raw.trim().trim_start_matches("0x"),
            16,
        )?),
        Some(&dir.join("policy.bin")),
        &dir.join("ak-registry.json"),
        false,
    )
}

fn read_enrollment(
    handle: Option<u32>,
    policy: Option<&Path>,
    registry: &Path,
    software: bool,
) -> anyhow::Result<StateEnrollment> {
    let handle =
        handle.ok_or_else(|| anyhow::anyhow!("TPM/FDE requires KATANA_TPM_SEAL_HANDLE"))?;
    anyhow::ensure!(
        (0x81000000..=0x81ffffff).contains(&handle),
        "STATE requires a persistent TPM2 handle"
    );
    let policy = policy.ok_or_else(|| {
        anyhow::anyhow!("TPM/FDE requires KATANA_TPM_SEAL_POLICY_FILE for PCR binding")
    })?;
    anyhow::ensure!(
        policy.is_file() && std::fs::metadata(policy)?.len() == 32,
        "expected a binary SHA-256 PCR policy"
    );
    let enrollment: serde_json::Value = serde_json::from_slice(
        &std::fs::read(registry)
            .map_err(|e| anyhow::anyhow!("read AK registry {}: {e}", registry.display()))?,
    )?;
    anyhow::ensure!(
        enrollment["ak_public_sha256"]
            .as_str()
            .and_then(|v| v.strip_prefix("sha256:"))
            .is_some_and(|v| v.len() == 64 && v.bytes().all(|c| c.is_ascii_hexdigit())),
        "invalid TPM AK enrollment registry"
    );
    anyhow::ensure!(
        !software,
        "TPM/FDE lifecycle forbids insecure software seal fallback in production"
    );
    Ok(StateEnrollment {
        handle,
        policy: std::fs::read(policy)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid STATE policy size"))?,
        ak: enrollment["ak_public_sha256"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase(),
    })
}

/// A dedicated, pre-enrolled STATE object. Never evict or overwrite a
/// persistent handle on first boot, on a probe error, or on failed unseal.
pub struct StateHandle(String);

pub fn validated_state_handle() -> anyhow::Result<StateHandle> {
    let enrollment = validate_fde_lifecycle_policy()?;
    let handle = format!("0x{:08x}", enrollment.handle);
    let tmp = tempfile::tempdir_in("/run")?;
    let public = tmp.path().join("state.pub");
    tpm_output(
        "tpm2_readpublic",
        Command::new("/usr/local/bin/tpm2_readpublic")
            .args(["-Q", "-c", &handle, "-f", "tss", "-o"])
            .arg(&public)
            .output()?,
    )?;
    verify_state_public(&std::fs::read(public)?, &enrollment.policy)?;
    Ok(StateHandle(handle))
}

impl StateHandle {
    pub fn unseal(self) -> anyhow::Result<Zeroizing<Vec<u8>>> {
        let output = Command::new("/usr/local/bin/tpm2_unseal")
            .args(["-c", &self.0, "-p", "pcr:sha256:7"])
            .output()?;
        let key = Zeroizing::new(tpm_output("tpm2_unseal", output)?);
        anyhow::ensure!(key.len() == 32, "STATE handle must contain a 32-byte key");
        Ok(key)
    }
}

// tpm2_readpublic -f tss emits a big-endian TPM2B_PUBLIC. Require a
// policy-only SHA-256 keyed-hash object, with no user password bypass.
fn verify_state_public(public: &[u8], policy: &[u8]) -> anyhow::Result<()> {
    use std::io::Read;
    let mut data = public;
    fn read<const N: usize>(data: &mut &[u8]) -> std::io::Result<[u8; N]> {
        let mut bytes = [0; N];
        data.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    let size = read::<2>(&mut data)?;
    anyhow::ensure!(
        usize::from(u16::from_be_bytes(size)) == data.len(),
        "invalid STATE public size"
    );
    let kind = u16::from_be_bytes(read(&mut data)?);
    let hash = u16::from_be_bytes(read(&mut data)?);
    let attrs = u32::from_be_bytes(read(&mut data)?);
    let len = u16::from_be_bytes(read(&mut data)?);
    anyhow::ensure!(
        kind == 0x0008
            && hash == 0x000b
            && attrs & 0x52 == 0x12
            && len == 32
            && policy.len() == 32
            && data.starts_with(policy),
        "STATE handle is not bound to the configured PCR policy"
    );
    Ok(())
}

impl SealedKey {
    /// Seal raw key material using the canonical TPM2 path.
    ///
    /// Production calls must set `KATANA_TPM_SEAL_HANDLE` to a persistent TPM2
    /// handle, for example `0x81010020`. A plaintext software fallback exists
    /// only for explicit debug/dev use via `KATANA_TPM_INSECURE_SOFTWARE_SEAL=1`.
    pub fn seal(key_material: &mut [u8]) -> anyhow::Result<Self> {
        if let Some(handle) = configured_handle()? {
            seal_to_handle(key_material, handle)?;
            key_material.zeroize();
            info!(
                handle = format_args!("0x{handle:08x}"),
                "key material sealed to TPM2"
            );
            return Ok(Self {
                blob: Vec::new(),
                handle: Some(handle),
                software_fallback: false,
                policy_file: configured_policy_file()?,
            });
        }

        if std::env::var("KATANA_TPM_INSECURE_SOFTWARE_SEAL").as_deref() == Ok("1") {
            warn!(
                "INSECURE DEBUG ONLY: TPM2 software seal fallback enabled; \
                 key material is not hardware-bound"
            );
            let blob = key_material.to_vec();
            key_material.zeroize();
            return Ok(Self {
                blob,
                handle: None,
                software_fallback: true,
                policy_file: None,
            });
        }

        anyhow::bail!(
            "TPM sealing requires KATANA_TPM_SEAL_HANDLE; set \
             KATANA_TPM_INSECURE_SOFTWARE_SEAL=1 only for debug/dev images"
        )
    }

    pub fn unseal(&self) -> anyhow::Result<Vec<u8>> {
        if let Some(handle) = self.handle {
            return unseal_from_handle(handle);
        }
        if self.software_fallback {
            return Ok(self.blob.clone());
        }
        anyhow::bail!("sealed key has neither TPM handle nor debug fallback blob")
    }

    pub fn blob(&self) -> &[u8] {
        &self.blob
    }

    pub fn handle(&self) -> Option<u32> {
        self.handle
    }

    pub fn is_tpm_bound(&self) -> bool {
        self.handle.is_some() && !self.software_fallback
    }

    pub fn metadata(&self) -> serde_json::Value {
        serde_json::json!({
            "schema_version": "katana.io/sealed-key/v1alpha1",
            "backend": if self.is_tpm_bound() { "tpm2" } else { "software-fallback" },
            "tpm_bound": self.is_tpm_bound(),
            "handle": self.handle.map(|handle| format!("0x{handle:08x}")),
            "policy_file": self.policy_file.as_ref().map(|path| path.display().to_string()),
            "software_fallback": self.software_fallback,
        })
    }
}

impl Drop for SealedKey {
    fn drop(&mut self) {
        self.blob.zeroize();
    }
}

pub fn is_tpm_available() -> bool {
    Path::new("/dev/tpm0").exists() || Path::new("/dev/tpmrm0").exists()
}

pub fn seal_to_handle(key_material: &[u8], handle: u32) -> anyhow::Result<()> {
    if !is_tpm_available() {
        anyhow::bail!("no TPM2 device found");
    }
    let tmp = tempfile_dir("katana-crypto-tpm-seal")?;
    let key_file = tmp.join("key.bin");
    let primary_ctx = tmp.join("primary.ctx");
    let pub_file = tmp.join("seal.pub");
    let priv_file = tmp.join("seal.priv");
    let ctx_file = tmp.join("seal.ctx");
    std::fs::write(&key_file, key_material)?;

    run_tpm2(CommandSpec::new("tpm2_createprimary").args([
        "-C",
        "o",
        "-c",
        path_str(&primary_ctx)?,
    ]))?;
    let mut create = CommandSpec::new("tpm2_create").args([
        "-C",
        path_str(&primary_ctx)?,
        "-i",
        path_str(&key_file)?,
        "-u",
        path_str(&pub_file)?,
        "-r",
        path_str(&priv_file)?,
    ]);
    if let Some(policy_file) = configured_policy_file()? {
        create = create.args(["-L", path_str(&policy_file)?]);
    }
    run_tpm2(create)?;
    run_tpm2(CommandSpec::new("tpm2_load").args([
        "-C",
        path_str(&primary_ctx)?,
        "-u",
        path_str(&pub_file)?,
        "-r",
        path_str(&priv_file)?,
        "-c",
        path_str(&ctx_file)?,
    ]))?;
    let handle_hex = format!("0x{handle:08x}");
    run_tpm2(CommandSpec::new("tpm2_evictcontrol").args([
        "-C",
        "o",
        "-c",
        path_str(&ctx_file)?,
        &handle_hex,
    ]))?;
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

const TPM_RESOURCE_MANAGER: &str = "/dev/tpmrm0";
const SECRET_ENVELOPE: &[u8] = b"KATANA-TPM2\0\x01";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretSealingBackend {
    Hardware,
    Software,
    Disabled,
}

impl SecretSealingBackend {
    pub fn detect() -> Self {
        let hardware = resource_manager_present();
        let tooling = [
            "tpm2_createprimary",
            "tpm2_create",
            "tpm2_load",
            "tpm2_unseal",
        ]
        .iter()
        .all(|program| {
            std::env::var_os("PATH").is_some_and(|path| {
                std::env::split_paths(&path).any(|dir| dir.join(program).is_file())
            })
        });
        Self::select(hardware, tooling, Self::software_enabled())
    }

    fn select(hardware: bool, tooling: bool, allow_software: bool) -> Self {
        match (hardware, tooling, allow_software) {
            (true, true, _) => Self::Hardware,
            (false, _, true) => Self::Software,
            _ => Self::Disabled,
        }
    }

    pub fn software_enabled() -> bool {
        std::env::var("KATANA_TPM_INSECURE_SOFTWARE_SEAL").as_deref() == Ok("1")
    }

    pub fn log(self) {
        match self {
            Self::Hardware => info!(device = TPM_RESOURCE_MANAGER, "TPM2 secret sealing active"),
            Self::Software => warn!("insecure software secret sealing active"),
            Self::Disabled => info!(
                device = TPM_RESOURCE_MANAGER,
                "secret sealing unavailable (TPM2 device or tooling missing)"
            ),
        }
    }
}

pub fn resource_manager_present() -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(TPM_RESOURCE_MANAGER)
            .is_ok_and(|metadata| metadata.file_type().is_char_device())
    }
    #[cfg(not(unix))]
    false
}

/// Seal an AES key to the node TPM and encrypt the secret with that key.
/// The TPM only receives a fixed-size key, independent of the secret size.
pub fn seal_to_object_files(
    data: &[u8],
    public_path: &Path,
    private_path: &Path,
) -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let primary = tmp.path().join("primary.ctx");
    let public = tmp.path().join("seal.pub");
    let private = tmp.path().join("seal.priv");
    create_object_primary(&primary)?;

    let rng = SystemRandom::new();
    let mut key = Zeroizing::new([0u8; 32]);
    let mut nonce = [0u8; aead::NONCE_LEN];
    rng.fill(key.as_mut())
        .map_err(|_| anyhow::anyhow!("generate secret encryption key"))?;
    rng.fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("generate secret encryption nonce"))?;
    let mut ciphertext = Zeroizing::new(data.to_vec());
    secret_cipher(key.as_ref())?
        .seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(SECRET_ENVELOPE),
            &mut *ciphertext,
        )
        .map_err(|_| anyhow::anyhow!("encrypt secret"))?;

    let mut create = object_tpm_command("tpm2_create");
    create
        .arg("-Q")
        .arg("-C")
        .arg(&primary)
        .args(["-i", "-"])
        .arg("-u")
        .arg(&public)
        .arg("-r")
        .arg(&private)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(policy) = configured_policy_file()? {
        create.arg("-L").arg(policy);
    }
    let mut child = create.spawn()?;
    let input = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("TPM input pipe unavailable"))
        .and_then(|mut stdin| stdin.write_all(key.as_ref()).map_err(Into::into));
    let output = child.wait_with_output()?;
    tpm_output("tpm2_create", output)?;
    input?;

    let wrapped = std::fs::read(private)?;
    let mut envelope = SECRET_ENVELOPE.to_vec();
    envelope.extend_from_slice(&u16::try_from(wrapped.len())?.to_be_bytes());
    envelope.extend_from_slice(&wrapped);
    envelope.extend_from_slice(&nonce);
    envelope.extend_from_slice(&ciphertext);

    write_private_file(public_path, &std::fs::read(public)?)?;
    write_private_file(private_path, &envelope)?;
    Ok(())
}

pub fn unseal_from_object_files(
    public_path: &Path,
    private_path: &Path,
    pcrs: &[u32],
) -> anyhow::Result<Vec<u8>> {
    let tmp = tempfile::tempdir()?;
    let primary = tmp.path().join("primary.ctx");
    let context = tmp.path().join("seal.ctx");
    let private = tmp.path().join("seal.priv");
    let record = std::fs::read(private_path)?;
    let envelope = parse_secret_envelope(&record)?;
    let input = if let Some(envelope) = &envelope {
        write_private_file(&private, envelope.wrapped)?;
        &private
    } else {
        private_path
    };

    create_object_primary(&primary)?;
    tpm_output(
        "tpm2_load",
        object_tpm_command("tpm2_load")
            .arg("-Q")
            .arg("-C")
            .arg(&primary)
            .arg("-u")
            .arg(public_path)
            .arg("-r")
            .arg(input)
            .arg("-c")
            .arg(&context)
            .output()?,
    )?;
    let mut unseal = object_tpm_command("tpm2_unseal");
    unseal.arg("-c").arg(&context);
    if configured_policy_file()?.is_some() {
        let selection = pcrs
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        unseal.arg("-p").arg(format!("pcr:sha256:{selection}"));
    }
    let key = tpm_output("tpm2_unseal", unseal.output()?)?;
    let Some(envelope) = envelope else {
        // Older sealed records stored plaintext in the TPM object.
        return Ok(key);
    };
    let key = Zeroizing::new(key);
    decrypt_secret(key.as_ref(), envelope.nonce, envelope.ciphertext)
}

struct SecretEnvelope<'a> {
    wrapped: &'a [u8],
    nonce: [u8; aead::NONCE_LEN],
    ciphertext: &'a [u8],
}

fn parse_secret_envelope(record: &[u8]) -> anyhow::Result<Option<SecretEnvelope<'_>>> {
    let Some(body) = record.strip_prefix(SECRET_ENVELOPE) else {
        return Ok(None);
    };
    let (len, body) = body
        .split_first_chunk::<2>()
        .ok_or_else(|| anyhow::anyhow!("truncated secret envelope"))?;
    let (wrapped, body) = body
        .split_at_checked(usize::from(u16::from_be_bytes(*len)))
        .ok_or_else(|| anyhow::anyhow!("truncated TPM object"))?;
    let (nonce, ciphertext) = body
        .split_first_chunk::<{ aead::NONCE_LEN }>()
        .ok_or_else(|| anyhow::anyhow!("truncated secret envelope nonce"))?;
    Ok(Some(SecretEnvelope {
        wrapped,
        nonce: *nonce,
        ciphertext,
    }))
}

fn secret_cipher(key: &[u8]) -> anyhow::Result<aead::LessSafeKey> {
    let key = aead::UnboundKey::new(&aead::AES_256_GCM, key)
        .map_err(|_| anyhow::anyhow!("invalid TPM unsealed secret key"))?;
    Ok(aead::LessSafeKey::new(key))
}

fn decrypt_secret(
    key: &[u8],
    nonce: [u8; aead::NONCE_LEN],
    ciphertext: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let mut data = Zeroizing::new(ciphertext.to_vec());
    let plaintext = secret_cipher(key)?
        .open_in_place(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(SECRET_ENVELOPE),
            &mut data,
        )
        .map_err(|_| anyhow::anyhow!("authenticate sealed secret"))?;
    Ok(plaintext.to_vec())
}

fn object_tpm_command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .arg("-T")
        .arg(format!("device:{TPM_RESOURCE_MANAGER}"));
    command
}

fn create_object_primary(context: &Path) -> anyhow::Result<()> {
    tpm_output(
        "tpm2_createprimary",
        object_tpm_command("tpm2_createprimary")
            .args(["-Q", "-C", "o"])
            .arg("-c")
            .arg(context)
            .output()?,
    )?;
    Ok(())
}

fn tpm_output(program: &str, output: std::process::Output) -> anyhow::Result<Vec<u8>> {
    if !output.status.success() {
        anyhow::bail!(
            "{program} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn write_private_file(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(data)?;
    Ok(())
}

pub fn unseal_from_handle(handle: u32) -> anyhow::Result<Vec<u8>> {
    if !is_tpm_available() {
        anyhow::bail!("no TPM2 device found");
    }
    let handle_hex = format!("0x{handle:08x}");
    let output = Command::new("tpm2_unseal")
        .args(["-c", &handle_hex])
        .output()
        .map_err(|error| anyhow::anyhow!("spawn tpm2_unseal: {error}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "tpm2_unseal {handle_hex}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

pub fn evict_handle(handle: u32) -> anyhow::Result<()> {
    if !is_tpm_available() {
        anyhow::bail!("no TPM2 device found");
    }
    let handle_hex = format!("0x{handle:08x}");
    run_tpm2(CommandSpec::new("tpm2_evictcontrol").args(["-C", "o", "-c", &handle_hex]))
}

pub fn verify_tpm2_quote(
    ak_public: &[u8],
    quote_blob: &[u8],
    signature: &[u8],
    pcr_values: &[u8],
) -> anyhow::Result<bool> {
    let tmp = tempfile_dir("katana-crypto-tpm-quote")?;
    let ak_path = tmp.join("ak.pub");
    let quote_path = tmp.join("quote.bin");
    let sig_path = tmp.join("quote.sig");
    let pcr_path = tmp.join("pcrs.bin");

    std::fs::write(&ak_path, ak_public)?;
    std::fs::write(&quote_path, quote_blob)?;
    std::fs::write(&sig_path, signature)?;
    std::fs::write(&pcr_path, pcr_values)?;

    let output = Command::new("tpm2_checkquote")
        .args([
            "--public",
            path_str(&ak_path)?,
            "--message",
            path_str(&quote_path)?,
            "--signature",
            path_str(&sig_path)?,
            "--pcrs",
            path_str(&pcr_path)?,
            "--hash-algorithm",
            "sha256",
        ])
        .output()
        .map_err(|error| anyhow::anyhow!("spawn tpm2_checkquote: {error}"))?;
    let _ = std::fs::remove_dir_all(&tmp);
    if !output.status.success() {
        warn!(
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "tpm2_checkquote rejected quote"
        );
        return Ok(false);
    }
    Ok(true)
}

fn configured_handle() -> anyhow::Result<Option<u32>> {
    let Ok(raw) = std::env::var("KATANA_TPM_SEAL_HANDLE") else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let value = trimmed.strip_prefix("0x").unwrap_or(trimmed);
    Ok(Some(u32::from_str_radix(value, 16)?))
}

fn configured_policy_file() -> anyhow::Result<Option<PathBuf>> {
    let Ok(path) = std::env::var("KATANA_TPM_SEAL_POLICY_FILE") else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    if !path.is_file() {
        anyhow::bail!(
            "KATANA_TPM_SEAL_POLICY_FILE does not exist or is not a file: {}",
            path.display()
        );
    }
    Ok(Some(path))
}

struct CommandSpec {
    cmd: String,
    args: Vec<String>,
}

impl CommandSpec {
    fn new(cmd: &str) -> Self {
        Self {
            cmd: cmd.to_string(),
            args: Vec::new(),
        }
    }

    fn args<const N: usize>(mut self, args: [&str; N]) -> Self {
        self.args.extend(args.into_iter().map(str::to_string));
        self
    }
}

fn run_tpm2(spec: CommandSpec) -> anyhow::Result<()> {
    let output = Command::new(&spec.cmd)
        .args(&spec.args)
        .output()
        .map_err(|error| anyhow::anyhow!("spawn {}: {error}", spec.cmd))?;
    if !output.status.success() {
        anyhow::bail!(
            "{} failed: {}",
            spec.cmd,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn tempfile_dir(prefix: &str) -> anyhow::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid_like_suffix()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn uuid_like_suffix() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    )
}

fn path_str(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow::anyhow!("path is not UTF-8: {}", path.display()))
}

#[cfg(test)]
mod secret_tests {
    use super::*;

    #[test]
    fn state_requires_persistent_handle_policy_registry_and_hardware_mode() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let policy = dir.path().join("policy.bin");
        let registry = dir.path().join("registry.json");
        let handle = Some(0x81010020);
        let file = Some(policy.as_path());
        std::fs::write(&policy, [1; 32])?;
        assert!(read_enrollment(handle, file, &registry, false).is_err());
        std::fs::write(
            &registry,
            serde_json::to_vec(
                &serde_json::json!({"ak_public_sha256":format!("sha256:{}", "01".repeat(32))}),
            )?,
        )?;
        assert!(read_enrollment(None, file, &registry, false).is_err());
        assert!(read_enrollment(Some(1), file, &registry, false).is_err());
        assert!(read_enrollment(handle, None, &registry, false).is_err());
        assert!(read_enrollment(handle, file, &registry, true).is_err());
        read_enrollment(handle, file, &registry, false)?;
        std::fs::write(&policy, [])?;
        assert!(read_enrollment(handle, file, &registry, false).is_err());
        Ok(())
    }

    #[test]
    fn state_rejects_wrong_public_policy_or_password_bypass() {
        let mut record = vec![0, 78, 0, 8, 0, 11, 0, 0, 0, 0x12, 0, 32];
        record.extend_from_slice(&[5; 32]);
        record.extend_from_slice(&[0; 36]);
        assert!(verify_state_public(&record, &[5; 32]).is_ok());
        assert!(verify_state_public(&record, &[6; 32]).is_err());
        assert!(verify_state_public(&record[..9], &[5; 32]).is_err());
        record[9] |= 0x40;
        assert!(verify_state_public(&record, &[5; 32]).is_err());
    }

    #[test]
    fn secret_backend_prefers_resource_manager_and_requires_explicit_fallback() {
        use SecretSealingBackend::*;
        assert_eq!(SecretSealingBackend::select(true, true, false), Hardware);
        assert_eq!(SecretSealingBackend::select(true, true, true), Hardware);
        assert_eq!(SecretSealingBackend::select(true, false, true), Disabled);
        assert_eq!(SecretSealingBackend::select(false, true, false), Disabled);
        assert_eq!(SecretSealingBackend::select(false, false, true), Software);
    }

    #[test]
    fn secret_envelope_authenticates_large_values_and_accepts_legacy_objects() {
        let key = [9; 32];
        let nonce = [5; aead::NONCE_LEN];
        let plaintext = vec![42; 1024];
        let mut ciphertext = plaintext.clone();
        secret_cipher(&key)
            .unwrap()
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(SECRET_ENVELOPE),
                &mut ciphertext,
            )
            .unwrap();
        let mut record = SECRET_ENVELOPE.to_vec();
        record.extend_from_slice(&2u16.to_be_bytes());
        record.extend_from_slice(&[1, 2]);
        record.extend_from_slice(&nonce);
        record.extend_from_slice(&ciphertext);
        let envelope = parse_secret_envelope(&record).unwrap().unwrap();
        assert_eq!(envelope.wrapped, &[1, 2]);
        assert_eq!(
            decrypt_secret(&key, envelope.nonce, envelope.ciphertext).unwrap(),
            plaintext
        );
        assert!(decrypt_secret(&[0; 32], envelope.nonce, envelope.ciphertext).is_err());
        assert!(parse_secret_envelope(SECRET_ENVELOPE).is_err());
        assert!(parse_secret_envelope(&[0, 32, 42]).unwrap().is_none());
    }

    #[test]
    #[ignore = "requires /dev/tpmrm0 and the TPM2 tools"]
    fn secret_round_trips_through_tpm_resource_manager() {
        assert_eq!(
            SecretSealingBackend::detect(),
            SecretSealingBackend::Hardware
        );
        let dir = tempfile::tempdir().unwrap();
        let public = dir.path().join("secret.pub");
        let private = dir.path().join("secret.priv");
        let data = vec![42; 1024];
        seal_to_object_files(&data, &public, &private).unwrap();
        assert_eq!(
            unseal_from_object_files(&public, &private, &[]).unwrap(),
            data
        );
    }
}
