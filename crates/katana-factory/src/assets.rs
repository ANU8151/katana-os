use crate::models::BuildError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageAsset {
    pub architecture: String,
    pub platform: String,
    pub format: &'static str,
    pub secure_boot: bool,
}

impl ImageAsset {
    pub fn parse(path: &str) -> Result<Self, BuildError> {
        if let Some(architecture) = path.strip_prefix("kernel-") {
            return Ok(Self::simple(architecture, "metal", "kernel"));
        }
        if let Some(architecture) = path
            .strip_prefix("initramfs-")
            .and_then(|value| value.strip_suffix(".xz"))
        {
            return Ok(Self::simple(architecture, "metal", "initramfs-xz"));
        }
        if let Some(architecture) = path
            .strip_prefix("installer-")
            .and_then(|value| value.strip_suffix(".tar"))
        {
            return Ok(Self::simple(architecture, "metal", "installer-oci"));
        }

        let (stem, format) = if let Some(stem) = path.strip_suffix("-enrollment.iso") {
            (stem, "secureboot-iso")
        } else if let Some(stem) = path.strip_suffix("-uki.efi") {
            (stem, "uki")
        } else if let Some(stem) = path.strip_suffix(".iso") {
            (stem, "iso")
        } else if let Some(stem) = path.strip_suffix(".raw.xz") {
            (stem, "raw-xz")
        } else if let Some(stem) = path.strip_suffix(".raw.tar.gz") {
            (stem, "raw-tar-gz")
        } else if let Some(stem) = path.strip_suffix(".tar") {
            (stem, "installer-oci")
        } else {
            return Err(BuildError::new(format!("unsupported image path '{path}'")));
        };

        let (stem, secure_boot) = match stem.strip_suffix("-secureboot") {
            Some(stem) => (stem, true),
            None => (stem, false),
        };
        let (platform, architecture) = stem
            .rsplit_once('-')
            .ok_or_else(|| BuildError::new(format!("image path '{path}' has no architecture")))?;
        let platform = platform.strip_suffix("-installer").unwrap_or(platform);
        validate_architecture(architecture)?;
        validate_platform(platform)?;
        let format = match (secure_boot, format) {
            (true, "iso") => "secureboot-iso",
            (true, "uki") => "secureboot-uki",
            _ => format,
        };
        Ok(Self {
            architecture: architecture.to_string(),
            platform: platform.to_string(),
            format,
            secure_boot,
        })
    }

    fn simple(architecture: &str, platform: &str, format: &'static str) -> Self {
        Self {
            architecture: architecture.to_string(),
            platform: platform.to_string(),
            format,
            secure_boot: false,
        }
    }

    pub fn pxe_path(path: &str) -> Result<Self, BuildError> {
        let (stem, secure_boot) = match path.strip_suffix("-secureboot") {
            Some(stem) => (stem, true),
            None => (path, false),
        };
        let (platform, architecture) = stem
            .rsplit_once('-')
            .ok_or_else(|| BuildError::new(format!("PXE path '{path}' has no architecture")))?;
        validate_architecture(architecture)?;
        validate_platform(platform)?;
        Ok(Self {
            architecture: architecture.to_string(),
            platform: platform.to_string(),
            format: "pxe",
            secure_boot,
        })
    }

    pub fn ensure_buildable(&self) -> Result<(), BuildError> {
        if self.secure_boot
            && (std::env::var("KATANA_FACTORY_SECUREBOOT_SIGNING_KEY").is_err()
                || std::env::var("KATANA_FACTORY_SECUREBOOT_SIGNING_CERT").is_err())
        {
            return Err(BuildError::new(
                "Secure Boot asset requested but signing key and certificate are not configured",
            ));
        }
        Ok(())
    }
}

pub const PLATFORMS: &[&str] = &[
    "metal",
    "qemu",
    "nocloud",
    "aws",
    "gcp",
    "vmware",
    "azure",
    "digitalocean",
];

fn validate_architecture(architecture: &str) -> Result<(), BuildError> {
    match architecture {
        "amd64" | "arm64" => Ok(()),
        _ => Err(BuildError::new(format!(
            "unsupported architecture '{architecture}'"
        ))),
    }
}

fn validate_platform(platform: &str) -> Result<(), BuildError> {
    if PLATFORMS.contains(&platform) {
        Ok(())
    } else {
        Err(BuildError::new(format!(
            "unsupported platform '{platform}'"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_talos_style_paths() {
        assert_eq!(
            ImageAsset::parse("metal-amd64.iso").unwrap(),
            ImageAsset {
                architecture: "amd64".into(),
                platform: "metal".into(),
                format: "iso",
                secure_boot: false,
            }
        );
        assert!(
            ImageAsset::parse("metal-amd64-secureboot-uki.efi")
                .unwrap()
                .secure_boot
        );
        assert_eq!(
            ImageAsset::parse("kernel-arm64").unwrap().architecture,
            "arm64"
        );
        assert_eq!(
            ImageAsset::parse("metal-arm64-secureboot-enrollment.iso")
                .unwrap()
                .format,
            "secureboot-iso"
        );
    }
}
