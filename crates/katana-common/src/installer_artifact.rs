use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MANIFEST_FILE: &str = "installer-manifest.json";
pub const SIGNATURE_FILE: &str = "installer-manifest.ed25519";
pub const KERNEL_FILE: &str = "vmlinuz";
pub const INITRD_FILE: &str = "initrd";
pub const ROOTFS_FILE: &str = "rootfs.squashfs";
pub const VERITY_FILE: &str = "rootfs.squashfs.verity";
pub const VERITY_PARAMS_FILE: &str = "verity.params";
pub const SYSTEMD_BOOT_FILE: &str = "systemd-bootx64.efi";
pub const UKI_STUB_FILE: &str = "linuxx64.efi.stub";

pub const MEDIA_TYPE_KERNEL: &str = "application/vnd.katana.kernel.v1+bin";
pub const MEDIA_TYPE_INITRD: &str = "application/vnd.katana.initrd.v1+bin";
pub const MEDIA_TYPE_ROOTFS: &str = "application/vnd.katana.rootfs.v1+squashfs";
pub const MEDIA_TYPE_VERITY: &str = "application/vnd.katana.rootfs-verity.v1+bin";
pub const MEDIA_TYPE_VERITY_PARAMS: &str = "application/vnd.katana.verity-params.v1+text";
pub const MEDIA_TYPE_SYSTEMD_BOOT_EFI: &str = "application/vnd.katana.systemd-bootx64.v1+efi";
pub const MEDIA_TYPE_UKI_STUB: &str = "application/vnd.katana.linuxx64-uki-stub.v1+efi";
pub const MEDIA_TYPE_INSTALLER_MANIFEST: &str = "application/vnd.katana.installer-manifest.v1+json";
pub const MEDIA_TYPE_INSTALLER_SIGNATURE: &str =
    "application/vnd.katana.installer-signature.v1+ed25519";
pub const MEDIA_TYPE_EXTENSION_CATALOG: &str = "application/vnd.katana.extension-catalog.v1+json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PayloadDigest {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerityDescriptor {
    pub root_hash: String,
    pub salt: String,
    pub data_blocks: u64,
    pub hash_start: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtensionArtifact {
    pub name: String,
    pub image: String,
    pub digest: String,
    pub compatible_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct InstallerProvenance {
    pub schematic_sha256: String,
    pub source: String,
    pub built_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstallerManifest {
    pub schema_version: String,
    pub schematic_id: String,
    pub version: String,
    pub architecture: String,
    pub platform: String,
    pub kernel: PayloadDigest,
    pub initrd: PayloadDigest,
    pub rootfs: PayloadDigest,
    pub verity: PayloadDigest,
    pub verity_params: VerityDescriptor,
    pub systemd_boot: PayloadDigest,
    pub uki_stub: PayloadDigest,
    #[serde(default)]
    pub extensions: Vec<ExtensionArtifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<InstallerProvenance>,
}

impl InstallerManifest {
    pub fn from_payload_dir(
        dir: &Path,
        schematic_id: String,
        version: String,
        architecture: String,
        platform: String,
        extensions: Vec<ExtensionArtifact>,
    ) -> Result<Self> {
        Ok(Self {
            schema_version: "katana.io/installer/v1alpha1".into(),
            schematic_id,
            version,
            architecture,
            platform,
            kernel: digest_file(&dir.join(KERNEL_FILE))?,
            initrd: digest_file(&dir.join(INITRD_FILE))?,
            rootfs: digest_file(&dir.join(ROOTFS_FILE))?,
            verity: digest_file(&dir.join(VERITY_FILE))?,
            verity_params: parse_verity_params(&dir.join(VERITY_PARAMS_FILE))?,
            systemd_boot: digest_file(&dir.join(SYSTEMD_BOOT_FILE))?,
            uki_stub: digest_file(&dir.join(UKI_STUB_FILE))?,
            extensions,
            provenance: None,
        })
    }

    pub fn with_provenance(mut self, provenance: InstallerProvenance) -> Self {
        self.provenance = Some(provenance);
        self
    }
}

pub fn digest_file(path: &Path) -> Result<PayloadDigest> {
    let mut file =
        fs::File::open(path).with_context(|| format!("read artifact {}", path.display()))?;
    let size = file
        .metadata()
        .with_context(|| format!("stat artifact {}", path.display()))?
        .len();
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 1024 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("digest artifact {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(PayloadDigest {
        sha256: hex::encode(hasher.finalize()),
        size,
    })
}

pub fn parse_verity_params(path: &Path) -> Result<VerityDescriptor> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("read verity parameters {}", path.display()))?;
    let positional: Vec<&str> = text.split_whitespace().collect();
    if positional.len() == 4 && !text.contains('=') {
        return Ok(VerityDescriptor {
            data_blocks: positional[0]
                .parse()
                .context("parse positional DATA_BLOCKS in verity parameters")?,
            hash_start: positional[1]
                .parse()
                .context("parse positional HASH_START in verity parameters")?,
            root_hash: positional[2].to_string(),
            salt: positional[3].to_string(),
        });
    }
    let value = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("missing {name} in {}", path.display()))
    };
    Ok(VerityDescriptor {
        root_hash: value("ROOT_HASH")?.to_string(),
        salt: value("SALT")?.to_string(),
        data_blocks: value("DATA_BLOCKS")?
            .parse()
            .context("parse DATA_BLOCKS in verity parameters")?,
        hash_start: value("HASH_START")?
            .parse()
            .context("parse HASH_START in verity parameters")?,
    })
}

pub fn manifest_bytes(manifest: &InstallerManifest) -> Result<Vec<u8>> {
    serde_json::to_vec(manifest).context("serialize installer manifest")
}

pub fn sign_manifest(manifest: &InstallerManifest, private_key_hex: &str) -> Result<String> {
    sign_bytes(&manifest_bytes(manifest)?, private_key_hex)
}

pub fn sign_bytes(bytes: &[u8], private_key_hex: &str) -> Result<String> {
    let key = decode_fixed::<32>(private_key_hex, "signing private key")?;
    let signing_key = SigningKey::from_bytes(&key);
    let signature = signing_key.sign(bytes);
    Ok(hex::encode(signature.to_bytes()))
}

pub fn public_key_hex(private_key_hex: &str) -> Result<String> {
    let key = decode_fixed::<32>(private_key_hex, "signing private key")?;
    Ok(hex::encode(
        SigningKey::from_bytes(&key).verifying_key().to_bytes(),
    ))
}

pub fn verify_manifest_signature(
    manifest: &InstallerManifest,
    signature_hex: &str,
    public_key_hex: &str,
) -> Result<()> {
    verify_bytes(&manifest_bytes(manifest)?, signature_hex, public_key_hex)
        .context("installer manifest signature verification failed")
}

pub fn verify_bytes(bytes: &[u8], signature_hex: &str, public_key_hex: &str) -> Result<()> {
    let key = decode_fixed::<32>(public_key_hex, "installer public key")?;
    let verifying_key =
        VerifyingKey::from_bytes(&key).context("parse installer Ed25519 public key")?;
    let signature = Signature::from_slice(
        &hex::decode(signature_hex.trim()).context("decode installer signature hex")?,
    )
    .context("parse installer Ed25519 signature")?;
    verifying_key
        .verify(bytes, &signature)
        .context("Ed25519 signature verification failed")
}

pub fn verify_payload_dir(dir: &Path, public_key_hex: &str) -> Result<InstallerManifest> {
    let manifest: InstallerManifest = serde_json::from_slice(
        &fs::read(dir.join(MANIFEST_FILE)).context("read installer manifest")?,
    )
    .context("parse installer manifest")?;
    let signature =
        fs::read_to_string(dir.join(SIGNATURE_FILE)).context("read installer signature")?;
    verify_manifest_signature(&manifest, &signature, public_key_hex)?;

    for (file, expected) in [
        (KERNEL_FILE, &manifest.kernel),
        (INITRD_FILE, &manifest.initrd),
        (ROOTFS_FILE, &manifest.rootfs),
        (VERITY_FILE, &manifest.verity),
        (SYSTEMD_BOOT_FILE, &manifest.systemd_boot),
        (UKI_STUB_FILE, &manifest.uki_stub),
    ] {
        let actual = digest_file(&dir.join(file))?;
        if &actual != expected {
            bail!("verified installer payload digest mismatch for {file}");
        }
    }
    if parse_verity_params(&dir.join(VERITY_PARAMS_FILE))? != manifest.verity_params {
        bail!("verified installer verity parameters do not match manifest");
    }
    if let Some(provenance) = &manifest.provenance {
        if provenance.schematic_sha256.trim().is_empty() {
            bail!("verified installer provenance is missing schematic_sha256");
        }
        if provenance.schematic_sha256 != manifest.schematic_id {
            bail!("verified installer provenance schematic_sha256 does not match schematic_id");
        }
        if provenance.source.trim().is_empty() {
            bail!("verified installer provenance source must not be empty");
        }
        if provenance.built_at.trim().is_empty() {
            bail!("verified installer provenance built_at must not be empty");
        }
    }
    Ok(manifest)
}

fn decode_fixed<const N: usize>(hex_value: &str, label: &str) -> Result<[u8; N]> {
    let bytes = hex::decode(hex_value.trim()).with_context(|| format!("decode {label} hex"))?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("{label} must be {N} bytes encoded as hex"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_installer_manifest_detects_payload_tampering() {
        let dir =
            std::env::temp_dir().join(format!("katana-installer-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for file in [
            KERNEL_FILE,
            INITRD_FILE,
            ROOTFS_FILE,
            VERITY_FILE,
            SYSTEMD_BOOT_FILE,
            UKI_STUB_FILE,
        ] {
            fs::write(dir.join(file), format!("payload-{file}")).unwrap();
        }
        fs::write(dir.join(VERITY_PARAMS_FILE), "2 1 deadbeef cafebabe\n").unwrap();
        let manifest = InstallerManifest::from_payload_dir(
            &dir,
            "schematic".into(),
            "v1".into(),
            "amd64".into(),
            "metal".into(),
            Vec::new(),
        )
        .unwrap()
        .with_provenance(InstallerProvenance {
            schematic_sha256: "schematic".into(),
            source: "test".into(),
            built_at: "1".into(),
        });
        let private_key = "11".repeat(32);
        fs::write(dir.join(MANIFEST_FILE), manifest_bytes(&manifest).unwrap()).unwrap();
        fs::write(
            dir.join(SIGNATURE_FILE),
            sign_manifest(&manifest, &private_key).unwrap(),
        )
        .unwrap();
        let public_key = public_key_hex(&private_key).unwrap();

        verify_payload_dir(&dir, &public_key).unwrap();
        fs::write(dir.join(ROOTFS_FILE), "changed").unwrap();
        assert!(verify_payload_dir(&dir, &public_key).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn installer_manifest_rejects_provenance_schematic_mismatch() {
        let dir = std::env::temp_dir().join(format!(
            "katana-installer-provenance-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for file in [
            KERNEL_FILE,
            INITRD_FILE,
            ROOTFS_FILE,
            VERITY_FILE,
            SYSTEMD_BOOT_FILE,
            UKI_STUB_FILE,
        ] {
            fs::write(dir.join(file), format!("payload-{file}")).unwrap();
        }
        fs::write(dir.join(VERITY_PARAMS_FILE), "2 1 deadbeef cafebabe\n").unwrap();
        let manifest = InstallerManifest::from_payload_dir(
            &dir,
            "schematic-a".into(),
            "v1".into(),
            "amd64".into(),
            "metal".into(),
            Vec::new(),
        )
        .unwrap()
        .with_provenance(InstallerProvenance {
            schematic_sha256: "schematic-b".into(),
            source: "test".into(),
            built_at: "1".into(),
        });
        let private_key = "11".repeat(32);
        fs::write(dir.join(MANIFEST_FILE), manifest_bytes(&manifest).unwrap()).unwrap();
        fs::write(
            dir.join(SIGNATURE_FILE),
            sign_manifest(&manifest, &private_key).unwrap(),
        )
        .unwrap();
        let public_key = public_key_hex(&private_key).unwrap();

        assert!(verify_payload_dir(&dir, &public_key).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
