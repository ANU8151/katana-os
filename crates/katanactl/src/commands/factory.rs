use clap::Subcommand;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

use crate::error::{KatanaError, Result};
use crate::output::{self, OutputFormat};

const DEFAULT_FACTORY: &str = "http://localhost:8080";

pub async fn resolve_install_contract(
    factory: &str,
    schematic_id: &str,
    version: &str,
) -> Result<(String, String)> {
    let path = format!("/api/v1/boot-assets/{schematic_id}/{version}");
    let manifest = get_json(factory, &path, None).await?;
    let installer_image = manifest
        .get("installer_image")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            KatanaError::Other("factory boot-assets manifest has no installer_image".into())
        })?
        .to_string();
    let public_key = request_text(factory, "/installer/signing-key.hex", None).await?;
    let public_key = public_key.trim().to_string();
    if public_key.len() != 64 || !public_key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(KatanaError::Other(
            "factory returned an invalid Ed25519 installer public key".into(),
        ));
    }
    Ok((installer_image, public_key))
}

#[derive(Subcommand)]
pub enum FactoryCmd {
    /// Show factory catalog: formats, architectures, platforms, and boot models
    Catalog {
        #[arg(long, default_value = DEFAULT_FACTORY)]
        factory: String,
        #[arg(long)]
        token: Option<String>,
    },

    /// List versions published by the factory
    Versions {
        #[arg(long, default_value = DEFAULT_FACTORY)]
        factory: String,
        #[arg(long)]
        token: Option<String>,
    },

    /// Fetch the boot-assets manifest for a schematic/version pair
    BootAssets {
        schematic_id: String,
        version: String,
        #[arg(long, default_value = DEFAULT_FACTORY)]
        factory: String,
        #[arg(long)]
        token: Option<String>,
    },

    /// Fetch metadata for one generated artifact and its sibling artifact matrix
    Artifact {
        schematic_id: String,
        version: String,
        #[arg(value_name = "FORMAT")]
        artifact_format: String,
        #[arg(long, default_value = DEFAULT_FACTORY)]
        factory: String,
        #[arg(long)]
        token: Option<String>,
    },

    /// Register a schematic JSON document and print its content-addressed contract
    CreateSchematic {
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value = DEFAULT_FACTORY)]
        factory: String,
        #[arg(long)]
        token: Option<String>,
    },

    /// Submit an asynchronous factory build job
    SubmitJob {
        schematic_id: String,
        version: String,
        #[arg(value_name = "FORMAT")]
        artifact_format: String,
        #[arg(long, default_value = DEFAULT_FACTORY)]
        factory: String,
        #[arg(long)]
        token: Option<String>,
    },

    /// Show an asynchronous factory build job
    Job {
        job_id: String,
        #[arg(long, default_value = DEFAULT_FACTORY)]
        factory: String,
        #[arg(long)]
        token: Option<String>,
    },

    /// Wait for an asynchronous factory build job to finish
    WaitJob {
        job_id: String,
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
        #[arg(long, default_value_t = 2)]
        interval_secs: u64,
        #[arg(long, default_value = DEFAULT_FACTORY)]
        factory: String,
        #[arg(long)]
        token: Option<String>,
    },

    /// Download a generated factory artifact to disk
    Download {
        schematic_id: String,
        version: String,
        #[arg(value_name = "FORMAT")]
        artifact_format: String,
        #[arg(long, short)]
        output: Option<PathBuf>,
        #[arg(long)]
        force: bool,
        #[arg(long, default_value = DEFAULT_FACTORY)]
        factory: String,
        #[arg(long)]
        token: Option<String>,
    },

    /// Generate a schematic document locally
    SchematicTemplate {
        #[arg(long, default_value = "v0.1.0")]
        version: String,
        #[arg(long, default_value = "amd64")]
        architecture: String,
        #[arg(long, default_value = "metal")]
        platform: String,
        #[arg(long = "extension")]
        extensions: Vec<String>,
        #[arg(long = "kernel-arg")]
        kernel_args: Vec<String>,
        #[arg(long)]
        machine_config: Option<PathBuf>,
        #[arg(long)]
        oci_src: Option<String>,
    },
}

pub async fn handle(cmd: FactoryCmd, format: OutputFormat) -> Result<()> {
    match cmd {
        FactoryCmd::Catalog { factory, token } => {
            let value = get_json(&factory, "/api/v1/catalog", token.as_deref()).await?;
            print_factory_json(value, format);
        }
        FactoryCmd::Versions { factory, token } => {
            let value = get_json(&factory, "/versions", token.as_deref()).await?;
            print_versions(value, format);
        }
        FactoryCmd::BootAssets {
            schematic_id,
            version,
            factory,
            token,
        } => {
            let path = format!("/api/v1/boot-assets/{schematic_id}/{version}");
            let value = get_json(&factory, &path, token.as_deref()).await?;
            print_boot_assets(value, format);
        }
        FactoryCmd::Artifact {
            schematic_id,
            version,
            artifact_format,
            factory,
            token,
        } => {
            let path = format!("/api/v1/artifacts/{schematic_id}/{version}/{artifact_format}");
            let value = get_json(&factory, &path, token.as_deref()).await?;
            print_artifact(value, format);
        }
        FactoryCmd::CreateSchematic {
            file,
            factory,
            token,
        } => {
            let schematic = read_json_file(&file)?;
            let value =
                post_json(&factory, "/api/v1/schematics", &schematic, token.as_deref()).await?;
            print_schematic_response(value, format);
        }
        FactoryCmd::SubmitJob {
            schematic_id,
            version,
            artifact_format,
            factory,
            token,
        } => {
            let body = serde_json::json!({
                "schematic_id": schematic_id,
                "version": version,
                "format": artifact_format,
            });
            let value = post_json(&factory, "/api/v1/jobs", &body, token.as_deref()).await?;
            print_job(value, format);
        }
        FactoryCmd::Job {
            job_id,
            factory,
            token,
        } => {
            let path = format!("/api/v1/jobs/{job_id}");
            let value = get_json(&factory, &path, token.as_deref()).await?;
            print_job(value, format);
        }
        FactoryCmd::WaitJob {
            job_id,
            timeout_secs,
            interval_secs,
            factory,
            token,
        } => {
            let value = wait_job(
                &factory,
                &job_id,
                timeout_secs,
                interval_secs,
                token.as_deref(),
            )
            .await?;
            print_job(value, format);
        }
        FactoryCmd::Download {
            schematic_id,
            version,
            artifact_format,
            output,
            force,
            factory,
            token,
        } => {
            let path = format!("/api/v1/image/{schematic_id}/{version}/{artifact_format}");
            let output = output.unwrap_or_else(|| {
                PathBuf::from(default_artifact_filename(
                    &schematic_id,
                    &version,
                    &artifact_format,
                ))
            });
            download_artifact(&factory, &path, &output, force, token.as_deref()).await?;
            println!("{}", output.display());
        }
        FactoryCmd::SchematicTemplate {
            version,
            architecture,
            platform,
            extensions,
            kernel_args,
            machine_config,
            oci_src,
        } => {
            let value = schematic_template(
                version,
                architecture,
                platform,
                extensions,
                kernel_args,
                machine_config,
                oci_src,
            )?;
            print_schematic_template(value, format);
        }
    }
    Ok(())
}

async fn wait_job(
    factory: &str,
    job_id: &str,
    timeout_secs: u64,
    interval_secs: u64,
    token: Option<&str>,
) -> Result<Value> {
    let timeout = Duration::from_secs(timeout_secs.max(1));
    let interval = Duration::from_secs(interval_secs.max(1));
    let deadline = tokio::time::Instant::now() + timeout;
    let path = format!("/api/v1/jobs/{job_id}");

    loop {
        let value = get_json(factory, &path, token).await?;
        if let Some(status) = job_status(&value) {
            if is_terminal_job_status(status) {
                return Ok(value);
            }
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(KatanaError::Other(format!(
                "factory job {job_id} did not finish within {timeout_secs}s"
            )));
        }
        tokio::time::sleep(std::cmp::min(
            interval,
            deadline.saturating_duration_since(now),
        ))
        .await;
    }
}

async fn get_json(factory: &str, path: &str, token: Option<&str>) -> Result<Value> {
    request_json(factory, reqwest::Method::GET, path, None, token).await
}

async fn post_json(factory: &str, path: &str, body: &Value, token: Option<&str>) -> Result<Value> {
    request_json(factory, reqwest::Method::POST, path, Some(body), token).await
}

async fn request_json(
    factory: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
    token: Option<&str>,
) -> Result<Value> {
    let url = format!("{}{}", factory.trim_end_matches('/'), path);
    let env_token = std::env::var("KATANA_FACTORY_AUTH_TOKEN").ok();
    let token = token.or(env_token.as_deref());
    let client = reqwest::Client::builder()
        .build()
        .map_err(|error| KatanaError::Other(format!("build factory client: {error}")))?;
    let mut request = client.request(method, &url);
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(body);
    }

    let response = request
        .send()
        .await
        .map_err(|error| KatanaError::ConnectionFailed {
            endpoint: url.clone(),
            reason: error.to_string(),
        })?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| KatanaError::Other(format!("read factory response: {error}")))?;
    if !status.is_success() {
        let message = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_string());
        return Err(KatanaError::Other(format!(
            "factory returned HTTP {}: {}",
            status.as_u16(),
            message
        )));
    }

    serde_json::from_slice(&bytes)
        .map_err(|error| KatanaError::Other(format!("parse factory JSON response: {error}")))
}

async fn request_text(factory: &str, path: &str, token: Option<&str>) -> Result<String> {
    let url = format!("{}{}", factory.trim_end_matches('/'), path);
    let env_token = std::env::var("KATANA_FACTORY_AUTH_TOKEN").ok();
    let token = token.or(env_token.as_deref());
    let client = reqwest::Client::builder()
        .build()
        .map_err(|error| KatanaError::Other(format!("build factory client: {error}")))?;
    let mut request = client.get(&url);
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|error| KatanaError::ConnectionFailed {
            endpoint: url.clone(),
            reason: error.to_string(),
        })?;
    let status = response.status();
    let value = response
        .text()
        .await
        .map_err(|error| KatanaError::Other(format!("read factory response: {error}")))?;
    if !status.is_success() {
        return Err(KatanaError::Other(format!(
            "factory returned HTTP {}: {}",
            status.as_u16(),
            value.trim()
        )));
    }
    Ok(value)
}

async fn download_artifact(
    factory: &str,
    path: &str,
    output: &PathBuf,
    force: bool,
    token: Option<&str>,
) -> Result<()> {
    if output.exists() && !force {
        return Err(KatanaError::Other(format!(
            "refusing to overwrite {}; pass --force",
            output.display()
        )));
    }
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }

    let url = format!("{}{}", factory.trim_end_matches('/'), path);
    let env_token = std::env::var("KATANA_FACTORY_AUTH_TOKEN").ok();
    let token = token.or(env_token.as_deref());
    let client = reqwest::Client::builder()
        .build()
        .map_err(|error| KatanaError::Other(format!("build factory client: {error}")))?;
    let mut request = client.get(&url);
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|error| KatanaError::ConnectionFailed {
            endpoint: url.clone(),
            reason: error.to_string(),
        })?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| KatanaError::Other(format!("read factory artifact: {error}")))?;
    if !status.is_success() {
        let message = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_string());
        return Err(KatanaError::Other(format!(
            "factory returned HTTP {}: {}",
            status.as_u16(),
            message
        )));
    }

    let tmp = output.with_extension(format!(
        "{}.tmp",
        output
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("download")
    ));
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, output)?;
    Ok(())
}

fn default_artifact_filename(schematic_id: &str, version: &str, format: &str) -> String {
    let extension = match format {
        "iso" | "secureboot-iso" | "enroll-iso" => "iso",
        "uki" | "secureboot-uki" => "efi",
        "pxe" => "tar",
        "raw" | "raw-disk" => "img",
        "raw-xz" => "raw.xz",
        "installer" | "installer-oci" => "tar",
        "kernel" => "vmlinuz",
        "initramfs-xz" => "initramfs.xz",
        other => other,
    };
    format!("katana-{schematic_id}-{version}-{format}.{extension}")
}

fn read_json_file(path: &PathBuf) -> Result<Value> {
    let bytes = std::fs::read(path).map_err(|error| KatanaError::InvalidFile {
        path: path.clone(),
        reason: error.to_string(),
    })?;
    serde_json::from_slice(&bytes).map_err(|error| KatanaError::InvalidFile {
        path: path.clone(),
        reason: error.to_string(),
    })
}

fn schematic_template(
    version: String,
    architecture: String,
    platform: String,
    extensions: Vec<String>,
    kernel_args: Vec<String>,
    machine_config: Option<PathBuf>,
    oci_src: Option<String>,
) -> Result<Value> {
    let machine_config = machine_config
        .map(|path| {
            std::fs::read_to_string(&path).map_err(|error| KatanaError::InvalidFile {
                path,
                reason: error.to_string(),
            })
        })
        .transpose()?;
    let extensions = normalize_list(extensions);
    let kernel_args = normalize_list(kernel_args);
    let oci_src = oci_src
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    Ok(serde_json::json!({
        "base_version": version.trim(),
        "architecture": architecture.trim(),
        "platform": platform.trim(),
        "boot_model": "uki-v1",
        "customization": {
            "system_extensions": extensions,
            "kernel_args": kernel_args,
        },
        "machine_config": machine_config,
        "oci_src": oci_src,
    }))
}

fn normalize_list(values: Vec<String>) -> Vec<String> {
    let mut values = values
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    values.sort_unstable();
    values.dedup();
    values
}

fn job_status(value: &Value) -> Option<&str> {
    value
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|status| !status.is_empty())
}

fn is_terminal_job_status(status: &str) -> bool {
    matches!(
        status.to_ascii_lowercase().as_str(),
        "completed" | "complete" | "succeeded" | "success" | "failed" | "error" | "cancelled"
    )
}

fn print_factory_json(value: Value, format: OutputFormat) {
    match format {
        OutputFormat::Json => print_json(&value),
        OutputFormat::Yaml => print_yaml(&value),
        OutputFormat::Table => {
            let mut table = output::styled_table(&["FIELD", "VALUE"]);
            for field in [
                "api_version",
                "boot_models",
                "formats",
                "architectures",
                "platforms",
            ] {
                table.add_row([
                    field,
                    &compact_json(value.get(field).unwrap_or(&Value::Null)),
                ]);
            }
            println!("{table}");
        }
    }
}

fn print_versions(value: Value, format: OutputFormat) {
    match format {
        OutputFormat::Json => print_json(&value),
        OutputFormat::Yaml => print_yaml(&value),
        OutputFormat::Table => {
            let versions = value.as_array().cloned().unwrap_or_default();
            let mut table = output::styled_table(&["VERSION"]);
            for version in versions {
                table.add_row([version.as_str().unwrap_or_default()]);
            }
            println!("{table}");
        }
    }
}

fn print_boot_assets(value: Value, format: OutputFormat) {
    match format {
        OutputFormat::Json => print_json(&value),
        OutputFormat::Yaml => print_yaml(&value),
        OutputFormat::Table => {
            let mut summary = output::styled_table(&["FIELD", "VALUE"]);
            for field in [
                "schematic_id",
                "version",
                "architecture",
                "platform",
                "boot_model",
                "installer_image",
                "pxe_script",
            ] {
                summary.add_row([field.to_string(), display_value(value.get(field))]);
            }
            println!("{summary}");

            if let Some(artifacts) = value.get("artifacts").and_then(Value::as_array) {
                let mut artifacts_table = output::styled_table(&["FORMAT", "PATH", "URL"]);
                for artifact in artifacts {
                    artifacts_table.add_row([
                        display_value(artifact.get("format")),
                        display_value(artifact.get("path")),
                        display_value(artifact.get("url")),
                    ]);
                }
                println!("{artifacts_table}");
            }
        }
    }
}

fn print_artifact(value: Value, format: OutputFormat) {
    match format {
        OutputFormat::Json => print_json(&value),
        OutputFormat::Yaml => print_yaml(&value),
        OutputFormat::Table => {
            let mut summary = output::styled_table(&["FIELD", "VALUE"]);
            for field in [
                "schematic_id",
                "version",
                "format",
                "download_url",
                "boot_assets_url",
                "installer_image",
                "cached",
                "verified",
            ] {
                summary.add_row([field.to_string(), display_value(value.get(field))]);
            }
            println!("{summary}");

            if let Some(artifacts) = value.get("artifacts").and_then(Value::as_array) {
                let mut artifacts_table = output::styled_table(&["FORMAT", "URL"]);
                for artifact in artifacts {
                    artifacts_table.add_row([
                        display_value(artifact.get("format")),
                        display_value(artifact.get("url")),
                    ]);
                }
                println!("{artifacts_table}");
            }
        }
    }
}

fn print_schematic_template(value: Value, format: OutputFormat) {
    match format {
        OutputFormat::Json => print_json(&value),
        OutputFormat::Yaml => print_yaml(&value),
        OutputFormat::Table => {
            let mut table = output::styled_table(&["FIELD", "VALUE"]);
            for field in ["base_version", "architecture", "platform", "boot_model"] {
                table.add_row([field.to_string(), display_value(value.get(field))]);
            }
            if let Some(customization) = value.get("customization") {
                table.add_row([
                    "system_extensions".to_string(),
                    display_value(customization.get("system_extensions")),
                ]);
                table.add_row([
                    "kernel_args".to_string(),
                    display_value(customization.get("kernel_args")),
                ]);
            }
            table.add_row([
                "machine_config".to_string(),
                if value
                    .get("machine_config")
                    .is_some_and(|value| !value.is_null())
                {
                    "embedded".to_string()
                } else {
                    String::new()
                },
            ]);
            table.add_row(["oci_src".to_string(), display_value(value.get("oci_src"))]);
            println!("{table}");
        }
    }
}

fn print_schematic_response(value: Value, format: OutputFormat) {
    match format {
        OutputFormat::Json => print_json(&value),
        OutputFormat::Yaml => print_yaml(&value),
        OutputFormat::Table => {
            let mut summary = output::styled_table(&["FIELD", "VALUE"]);
            for field in ["id", "installer_image"] {
                summary.add_row([field.to_string(), display_value(value.get(field))]);
            }
            println!("{summary}");

            if let Some(contract) = value.get("contract") {
                print_contract_artifacts(contract);
            }
        }
    }
}

fn print_job(value: Value, format: OutputFormat) {
    match format {
        OutputFormat::Json => print_json(&value),
        OutputFormat::Yaml => print_yaml(&value),
        OutputFormat::Table => {
            let mut table = output::styled_table(&["FIELD", "VALUE"]);
            for field in [
                "id",
                "schematic_id",
                "version",
                "format",
                "status",
                "artifact_url",
                "error",
            ] {
                table.add_row([field.to_string(), display_value(value.get(field))]);
            }
            println!("{table}");
        }
    }
}

fn print_contract_artifacts(contract: &Value) {
    let mut summary = output::styled_table(&["FIELD", "VALUE"]);
    for field in [
        "default_version",
        "architecture",
        "platform",
        "boot_model",
        "installer_image",
        "pxe_script",
    ] {
        summary.add_row([field.to_string(), display_value(contract.get(field))]);
    }
    println!("{summary}");

    if let Some(artifacts) = contract.get("artifacts").and_then(Value::as_array) {
        let mut artifacts_table = output::styled_table(&["FORMAT", "PATH", "URL"]);
        for artifact in artifacts {
            artifacts_table.add_row([
                display_value(artifact.get("format")),
                display_value(artifact.get("path")),
                display_value(artifact.get("url")),
            ]);
        }
        println!("{artifacts_table}");
    }
}

fn display_value(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(value) => compact_json(value),
    }
}

fn compact_json(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn print_json(value: &Value) {
    if let Ok(json) = serde_json::to_string_pretty(value) {
        println!("{json}");
    }
}

fn print_yaml(value: &Value) {
    if let Ok(yaml) = serde_yaml::to_string(value) {
        print!("{yaml}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_artifact_filename_uses_expected_extensions() {
        assert_eq!(
            default_artifact_filename("abc", "v1.0.0", "iso"),
            "katana-abc-v1.0.0-iso.iso"
        );
        assert_eq!(
            default_artifact_filename("abc", "v1.0.0", "secureboot-uki"),
            "katana-abc-v1.0.0-secureboot-uki.efi"
        );
        assert_eq!(
            default_artifact_filename("abc", "v1.0.0", "raw-xz"),
            "katana-abc-v1.0.0-raw-xz.raw.xz"
        );
    }

    #[test]
    fn normalize_list_trims_sorts_and_deduplicates_values() {
        assert_eq!(
            normalize_list(vec![
                " katana/network-tools ".into(),
                String::new(),
                "katana/kvm-host".into(),
                "katana/network-tools".into(),
            ]),
            vec!["katana/kvm-host", "katana/network-tools"]
        );
    }

    #[test]
    fn schematic_template_contains_factory_contract_fields() {
        let value = schematic_template(
            " v1.0.0 ".into(),
            " amd64 ".into(),
            " metal ".into(),
            vec!["katana/network-tools".into()],
            vec!["console=ttyS0".into()],
            None,
            Some(" ghcr.io/example/katana:v1.0.0 ".into()),
        )
        .expect("schematic template");

        assert_eq!(value["base_version"], "v1.0.0");
        assert_eq!(value["architecture"], "amd64");
        assert_eq!(value["platform"], "metal");
        assert_eq!(value["boot_model"], "uki-v1");
        assert_eq!(
            value["customization"]["system_extensions"],
            serde_json::json!(["katana/network-tools"])
        );
        assert_eq!(
            value["customization"]["kernel_args"],
            serde_json::json!(["console=ttyS0"])
        );
        assert_eq!(value["machine_config"], Value::Null);
        assert_eq!(value["oci_src"], "ghcr.io/example/katana:v1.0.0");
    }

    #[test]
    fn terminal_job_statuses_cover_success_failure_and_cancelled() {
        for status in [
            "completed",
            "complete",
            "succeeded",
            "success",
            "failed",
            "error",
            "cancelled",
            "COMPLETED",
        ] {
            assert!(is_terminal_job_status(status), "{status}");
        }

        for status in ["queued", "running", "building", ""] {
            assert!(!is_terminal_job_status(status), "{status}");
        }
    }
}
