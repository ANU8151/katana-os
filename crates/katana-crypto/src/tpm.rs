use std::path::{Path, PathBuf};
use std::process::Command;

use tracing::{info, warn};
use zeroize::Zeroize;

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
    let ak_registry = std::env::var("KATANA_TPM_AK_REGISTRY")
        .unwrap_or_else(|_| "/var/lib/katana/tpm/ak-registry.json".into());
    let seal_policy = std::env::var("KATANA_TPM_SEAL_POLICY_FILE").ok();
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
        "seal_handle": configured_handle().ok().flatten().map(|handle| format!("0x{handle:08x}")),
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

pub fn validate_fde_lifecycle_policy() -> anyhow::Result<()> {
    if !is_tpm_available() {
        anyhow::bail!("TPM/FDE lifecycle requires /dev/tpm0 or /dev/tpmrm0");
    }
    let Some(_handle) = configured_handle()? else {
        anyhow::bail!("TPM/FDE lifecycle requires KATANA_TPM_SEAL_HANDLE");
    };
    let Some(policy_file) = configured_policy_file()? else {
        anyhow::bail!("TPM/FDE lifecycle requires KATANA_TPM_SEAL_POLICY_FILE for PCR binding");
    };
    let ak_registry = std::env::var("KATANA_TPM_AK_REGISTRY")
        .unwrap_or_else(|_| "/var/lib/katana/tpm/ak-registry.json".into());
    if !Path::new(&ak_registry).is_file() {
        anyhow::bail!("TPM/FDE lifecycle requires AK registry: {ak_registry}");
    }
    if std::env::var("KATANA_TPM_INSECURE_SOFTWARE_SEAL").as_deref() == Ok("1") {
        anyhow::bail!("TPM/FDE lifecycle forbids insecure software seal fallback in production");
    }
    info!(
        policy_file = %policy_file.display(),
        ak_registry,
        "TPM/FDE lifecycle policy validated"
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

pub fn seal_to_object_files(
    data: &[u8],
    public_path: &Path,
    private_path: &Path,
) -> anyhow::Result<()> {
    if !is_tpm_available() {
        anyhow::bail!("no TPM2 device found");
    }
    let tmp = tempfile_dir("katana-crypto-tpm-object-seal")?;
    let data_file = tmp.join("data.bin");
    let primary_ctx = tmp.join("primary.ctx");
    let tmp_pub = tmp.join("seal.pub");
    let tmp_priv = tmp.join("seal.priv");
    std::fs::write(&data_file, data)?;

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
        path_str(&data_file)?,
        "-u",
        path_str(&tmp_pub)?,
        "-r",
        path_str(&tmp_priv)?,
    ]);
    if let Some(policy_file) = configured_policy_file()? {
        create = create.args(["-L", path_str(&policy_file)?]);
    }
    run_tpm2(create)?;

    if let Some(parent) = public_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = private_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&tmp_pub, public_path)?;
    std::fs::copy(&tmp_priv, private_path)?;
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

pub fn unseal_from_object_files(
    public_path: &Path,
    private_path: &Path,
) -> anyhow::Result<Vec<u8>> {
    if !is_tpm_available() {
        anyhow::bail!("no TPM2 device found");
    }
    let tmp = tempfile_dir("katana-crypto-tpm-object-unseal")?;
    let primary_ctx = tmp.join("primary.ctx");
    let ctx_file = tmp.join("seal.ctx");

    run_tpm2(CommandSpec::new("tpm2_createprimary").args([
        "-C",
        "o",
        "-c",
        path_str(&primary_ctx)?,
    ]))?;
    run_tpm2(CommandSpec::new("tpm2_load").args([
        "-C",
        path_str(&primary_ctx)?,
        "-u",
        path_str(public_path)?,
        "-r",
        path_str(private_path)?,
        "-c",
        path_str(&ctx_file)?,
    ]))?;

    let output = Command::new("tpm2_unseal")
        .args(["-c", path_str(&ctx_file)?])
        .output()
        .map_err(|error| anyhow::anyhow!("spawn tpm2_unseal: {error}"))?;
    let _ = std::fs::remove_dir_all(&tmp);
    if !output.status.success() {
        anyhow::bail!(
            "tpm2_unseal {}: {}",
            private_path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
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
