use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::models::{BuildImageResponse, Schematic};

#[derive(Debug)]
pub struct BuildError {
    pub message: String,
}

impl BuildError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

pub async fn build_image(
    id: &str,
    format: &str,
    schematic: &Schematic,
) -> Result<BuildImageResponse, BuildError> {
    let workspace = workspace_root();
    let factory_dir = workspace.join("build/_factory");
    let schematic_dir = factory_dir.join("schematics");
    let artifact_dir = workspace.join("build/dist");

    tokio::fs::create_dir_all(&schematic_dir)
        .await
        .map_err(|e| BuildError::new(format!("create schematic dir: {e}")))?;
    tokio::fs::create_dir_all(&artifact_dir)
        .await
        .map_err(|e| BuildError::new(format!("create artifact dir: {e}")))?;

    let schematic_path = schematic_dir.join(format!("{id}.json"));
    let schematic_json = serde_json::to_vec_pretty(schematic)
        .map_err(|e| BuildError::new(format!("serialize schematic: {e}")))?;
    tokio::fs::write(&schematic_path, schematic_json)
        .await
        .map_err(|e| BuildError::new(format!("write schematic: {e}")))?;

    let build = build_plan(format, &workspace, &artifact_dir, id)?;

    let output = Command::new("make")
        .arg("-C")
        .arg(workspace.join("build"))
        .arg(build.target)
        .env("KATANA_FACTORY_SCHEMATIC_ID", id)
        .env("KATANA_FACTORY_SCHEMATIC_PATH", &schematic_path)
        .env("KATANA_FACTORY_BASE_VERSION", &schematic.base_version)
        .env(
            "KATANA_FACTORY_KERNEL_ARGS",
            schematic.customization.kernel_args.join(" "),
        )
        .env(
            "KATANA_FACTORY_SYSTEM_EXTENSIONS",
            schematic.customization.system_extensions.join(","),
        )
        .env(
            "KATANA_FACTORY_MACHINE_CONFIG",
            schematic.machine_config.as_deref().unwrap_or_default(),
        )
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute make: {e}")))?;

    if !output.status.success() {
        return Err(BuildError::new(format!(
            "make -C build {} failed with status {}\nstdout:\n{}\nstderr:\n{}",
            build.target,
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    if let Some(parent) = build.output_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| BuildError::new(format!("create artifact parent: {e}")))?;
    }
    tokio::fs::copy(&build.source_path, &build.output_path)
        .await
        .map_err(|e| {
            BuildError::new(format!(
                "copy artifact {} -> {}: {e}",
                build.source_path.display(),
                build.output_path.display()
            ))
        })?;

    Ok(BuildImageResponse {
        id: id.to_string(),
        format: format.to_string(),
        artifact_path: build.output_path.display().to_string(),
        schematic_path: schematic_path.display().to_string(),
    })
}

struct BuildPlan {
    target: &'static str,
    source_path: PathBuf,
    output_path: PathBuf,
}

fn build_plan(
    format: &str,
    workspace: &Path,
    artifact_dir: &Path,
    id: &str,
) -> Result<BuildPlan, BuildError> {
    let build_dir = workspace.join("build/_build");
    let dist_dir = workspace.join("build/dist");

    match format {
        "iso" => Ok(BuildPlan {
            target: "iso",
            source_path: dist_dir.join("katana.iso"),
            output_path: artifact_dir.join(format!("katana-custom-{id}.iso")),
        }),
        "kernel" => Ok(BuildPlan {
            target: "kernel",
            source_path: build_dir.join("vmlinuz"),
            output_path: artifact_dir.join(format!("katana-custom-{id}-vmlinuz")),
        }),
        "initramfs" | "initrd" => Ok(BuildPlan {
            target: "iso",
            source_path: build_dir.join("katana.initrd"),
            output_path: artifact_dir.join(format!("katana-custom-{id}.initrd")),
        }),
        "raw" | "img" => Ok(BuildPlan {
            target: "image",
            source_path: dist_dir.join("katana.img"),
            output_path: artifact_dir.join(format!("katana-custom-{id}.img")),
        }),
        other => Err(BuildError::new(format!(
            "unsupported image format {other}; supported formats: iso, kernel, initramfs, raw"
        ))),
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("katana-factory lives under crates/")
        .to_path_buf()
}
