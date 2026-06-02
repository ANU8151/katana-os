mod artifact_store;
mod builder;
mod iso;
mod jobs;
mod models;
mod policy;
mod registry;

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use artifact_store::ArtifactStore;
use axum::{
    body::Body,
    extract::{Form, Path, RawForm, State},
    http::{header, StatusCode},
    middleware,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use jobs::{BuildJob, JobStore};
use models::{
    ArtifactMetadata, BootModel, BuildImageResponse, CreateSchematicResponse, Customization,
    FactoryCatalog, Schematic, SchematicResponse,
};
use policy::SecurityPolicy;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, RwLock};
use tokio_util::io::ReaderStream;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};

type SchematicStore = Arc<RwLock<HashMap<String, Schematic>>>;
type BuildLocks = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;

#[derive(Clone)]
struct AppState {
    schematics: SchematicStore,
    build_locks: BuildLocks,
    artifact_store: ArtifactStore,
    jobs: JobStore,
    policy: SecurityPolicy,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    let _ = rustls::crypto::ring::default_provider().install_default();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "katana_factory=info,tower_http=info".into()),
        )
        .init();

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if let Some(build_dir) = args
        .as_slice()
        .strip_prefix(&["package-uki-iso".to_string()])
        .and_then(|args| args.first())
    {
        let output = iso::build_hybrid_iso(std::path::Path::new(build_dir))
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        println!("{}", output.display());
        return Ok(());
    }
    if let Some(arguments) = args.as_slice().strip_prefix(&["build-local".to_string()]) {
        return build_local_dist(arguments).await;
    }
    if let Some(arguments) = args
        .as_slice()
        .strip_prefix(&["verify-artifact".to_string()])
    {
        let [artifact] = arguments else {
            anyhow::bail!("usage: katana-factory verify-artifact <artifact-path>");
        };
        builder::verify_factory_artifact(std::path::Path::new(artifact))
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        println!("verified: {artifact}");
        return Ok(());
    }

    let policy = SecurityPolicy::from_env()?;
    let state = AppState {
        schematics: Arc::new(RwLock::new(HashMap::new())),
        build_locks: Arc::new(Mutex::new(HashMap::new())),
        artifact_store: ArtifactStore::from_env(),
        jobs: JobStore::new(),
        policy: policy.clone(),
    };

    let app = Router::new()
        .route("/", get(index))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/api/v1/catalog", get(catalog))
        .route(
            "/api/v1/schematics",
            post(create_schematic).get(list_schematics),
        )
        .route("/api/v1/schematics/:id", get(get_schematic))
        .route(
            "/api/v1/artifacts/:id/:version/:format",
            get(get_artifact_metadata),
        )
        .route(
            "/api/v1/image/:id/:version/:format",
            get(build_versioned_image),
        )
        .route("/api/v1/jobs", post(submit_build_job))
        .route("/api/v1/jobs/:id", get(get_build_job))
        .route("/ui/wizard/step1", get(wizard_step1))
        .route("/ui/wizard/step2", post(wizard_step2))
        .route("/ui/wizard/step3", post(wizard_step3))
        .route("/ui/wizard/finalize", post(wizard_finalize))
        .route("/schematics", post(create_schematic).get(list_schematics))
        .route("/schematics/:id", get(get_schematic))
        .route("/image/:id/:format", get(build_image))
        .route("/image/:id/:version/:format", get(build_versioned_image))
        .route("/v2/", get(registry_ping))
        .route("/v2/*path", get(registry_pull).head(registry_head))
        .layer(middleware::from_fn_with_state(
            policy.clone(),
            policy::enforce,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], 8080));
    if let Some((cert, key)) = policy.tls_paths() {
        let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key).await?;
        info!(%addr, "katana image factory listening with TLS");
        axum_server::bind_rustls(addr, config)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await?;
    } else {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        info!(%addr, "katana image factory listening");
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await?;
    }
    Ok(())
}

async fn build_local_dist(arguments: &[String]) -> anyhow::Result<()> {
    let [schematic_path, alias, formats @ ..] = arguments else {
        anyhow::bail!(
            "usage: katana-factory build-local <schematic.json> <output-alias> <format>..."
        );
    };
    if formats.is_empty() {
        anyhow::bail!("build-local requires at least one output format");
    }
    if alias.is_empty()
        || !alias
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        anyhow::bail!("output alias must contain only letters, digits, '-' or '_'");
    }

    let bytes = tokio::fs::read(schematic_path).await?;
    let schematic: Schematic = serde_json::from_slice(&bytes)?;
    let id = hex_sha256(&serde_json::to_vec(&schematic)?);
    persist_schematic(&id, &schematic)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    let dist = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("katana-factory lives under crates/")
        .join("build/dist");
    tokio::fs::create_dir_all(&dist).await?;

    for format in formats {
        let image = builder::build_image(&id, format, &schematic)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        let source = std::path::Path::new(&image.artifact_path);
        builder::verify_factory_artifact(source)
            .await
            .map_err(|e| anyhow::anyhow!("refuse unverified factory output: {}", e.message))?;
        let extension = match format.as_str() {
            "iso" => "iso",
            "uki" => "efi",
            "pxe" => "pxe.tar",
            "raw" | "raw-disk" => "raw.img",
            "installer" | "installer-oci" => "installer.oci.tar",
            "kernel" => "vmlinuz",
            "initramfs" | "initrd" => "initrd",
            other => anyhow::bail!("unsupported build-local output format {other}"),
        };
        let named = dist.join(format!("katana-{alias}.{extension}"));
        replace_with_link_or_copy(source, &named).await?;
        replace_with_link_or_copy(
            std::path::Path::new(&format!("{}.attestation.json", source.display())),
            std::path::Path::new(&format!("{}.attestation.json", named.display())),
        )
        .await?;
        replace_with_link_or_copy(
            std::path::Path::new(&format!("{}.attestation.ed25519", source.display())),
            std::path::Path::new(&format!("{}.attestation.ed25519", named.display())),
        )
        .await?;
        println!("{}: {}", format, named.display());
    }

    let signing_key = std::env::var("KATANA_FACTORY_SIGNING_KEY_HEX")?;
    let public_key = katana_common::installer_artifact::public_key_hex(&signing_key)?;
    tokio::fs::write(
        dist.join(format!("katana-{alias}-installer-public-key.hex")),
        format!("{public_key}\n"),
    )
    .await?;
    println!(
        "installer-public-key: {}",
        dist.join(format!("katana-{alias}-installer-public-key.hex"))
            .display()
    );
    Ok(())
}

async fn replace_with_link_or_copy(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> anyhow::Result<()> {
    match tokio::fs::remove_file(destination).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    match tokio::fs::hard_link(source, destination).await {
        Ok(()) => Ok(()),
        Err(_) => {
            tokio::fs::copy(source, destination).await?;
            Ok(())
        }
    }
}

async fn index() -> Html<&'static str> {
    Html(
        r##"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Katana Factory</title>
  <script src="https://cdn.tailwindcss.com"></script>
  <script src="https://unpkg.com/htmx.org@1.9.11"></script>
  <style>
    :root { color-scheme: dark; }
    body {
      background:
        radial-gradient(circle at 50% -20%, rgba(16, 185, 129, 0.18), transparent 34rem),
        linear-gradient(180deg, #07100f 0%, #050708 50%, #020303 100%);
      font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace;
    }
    .htmx-swapping { opacity: 0; transform: translateY(6px); transition: all 150ms ease; }
    .htmx-settling { opacity: 1; transform: translateY(0); transition: all 180ms ease; }
  </style>
</head>
<body class="min-h-screen text-emerald-50">
  <main class="mx-auto flex min-h-screen w-full max-w-4xl items-center px-5 py-10">
    <section class="w-full rounded-lg border border-emerald-900/70 bg-zinc-950/85 p-6 shadow-2xl shadow-emerald-950/30 md:p-8">
      <div class="mb-8 border-b border-emerald-900/70 pb-6">
        <div class="mb-3 text-xs font-bold uppercase tracking-[0.24em] text-emerald-400">KatanaOS Image Factory</div>
        <h1 class="text-4xl font-black tracking-tight text-emerald-50 md:text-6xl">Bake a Custom ISO</h1>
        <p class="mt-4 max-w-2xl text-sm leading-6 text-zinc-400 md:text-base">
          Build a schematic in a stateless wizard, then stream the generated ISO through the factory service.
        </p>
      </div>
      <div id="wizard-container"
           hx-get="/ui/wizard/step1"
           hx-trigger="load"
           hx-target="#wizard-container"
           hx-swap="innerHTML transition:true"></div>
    </section>
  </main>
</body>
</html>"##,
    )
}

async fn wizard_step1() -> Html<&'static str> {
    Html(
        r##"<form hx-post="/ui/wizard/step2" hx-target="#wizard-container" hx-swap="innerHTML transition:true" class="space-y-6">
  <div>
    <div class="text-xs font-bold uppercase tracking-[0.2em] text-emerald-400">Step 1 / Hardware Target</div>
    <h2 class="mt-2 text-2xl font-bold text-emerald-50">Where will this image run?</h2>
  </div>
  <div class="grid gap-3 md:grid-cols-2">
    <label class="cursor-pointer rounded-md border border-emerald-900/70 bg-zinc-900/80 p-4 transition hover:border-emerald-400">
      <input class="mr-2 accent-emerald-400" type="radio" name="target" value="bare-metal" checked>
      <span class="font-bold text-emerald-100">Bare-metal</span>
      <span class="mt-2 block text-sm text-zinc-400">Physical nodes, local disks, direct hardware boot.</span>
    </label>
    <label class="cursor-pointer rounded-md border border-emerald-900/70 bg-zinc-900/80 p-4 transition hover:border-emerald-400">
      <input class="mr-2 accent-emerald-400" type="radio" name="target" value="cloud">
      <span class="font-bold text-emerald-100">Cloud</span>
      <span class="mt-2 block text-sm text-zinc-400">Virtualized targets and provider-managed hardware.</span>
    </label>
  </div>
  <button type="submit" class="w-full rounded-md bg-emerald-400 px-4 py-3 font-black text-zinc-950 transition hover:bg-emerald-300 md:w-auto">Next</button>
</form>"##,
    )
}

#[derive(Debug, Deserialize)]
struct Step1Form {
    target: String,
}

async fn wizard_step2(Form(form): Form<Step1Form>) -> Html<String> {
    let target = escape_attr(&form.target);
    Html(format!(
        r##"<form hx-post="/ui/wizard/step3" hx-target="#wizard-container" hx-swap="innerHTML transition:true" class="space-y-6">
  <input type="hidden" name="target" value="{target}">
  <div>
    <div class="text-xs font-bold uppercase tracking-[0.2em] text-emerald-400">Step 2 / Version</div>
    <h2 class="mt-2 text-2xl font-bold text-emerald-50">Select a Katana release.</h2>
  </div>
  <label class="block text-sm font-bold text-emerald-200" for="version">Version</label>
  <select id="version" name="version" class="w-full rounded-md border border-emerald-900/70 bg-zinc-950 p-3 text-emerald-50 outline-none focus:border-emerald-400">
    <option value="v1.0.0" selected>v1.0.0</option>
    <option value="v1.1.0">v1.1.0</option>
    <option value="nightly">nightly</option>
  </select>
  <button type="submit" class="w-full rounded-md bg-emerald-400 px-4 py-3 font-black text-zinc-950 transition hover:bg-emerald-300 md:w-auto">Next</button>
</form>"##
    ))
}

#[derive(Debug, Deserialize)]
struct Step2Form {
    target: String,
    version: String,
}

async fn wizard_step3(Form(form): Form<Step2Form>) -> Html<String> {
    let target = escape_attr(&form.target);
    let version = escape_attr(&form.version);
    Html(format!(
        r##"<form hx-post="/ui/wizard/finalize" hx-target="#wizard-container" hx-swap="innerHTML transition:true" class="space-y-6">
  <input type="hidden" name="target" value="{target}">
  <input type="hidden" name="version" value="{version}">
  <div>
    <div class="text-xs font-bold uppercase tracking-[0.2em] text-emerald-400">Step 3 / Extensions</div>
    <h2 class="mt-2 text-2xl font-bold text-emerald-50">Choose optional system extensions.</h2>
  </div>
  <div class="space-y-3">
    <label class="flex cursor-pointer items-start gap-3 rounded-md border border-emerald-900/70 bg-zinc-900/80 p-4 transition hover:border-emerald-400">
      <input class="mt-1 accent-emerald-400" type="checkbox" name="extensions" value="katana/kvm-host">
      <span>
        <span class="block font-bold text-emerald-100">katana/kvm-host</span>
        <span class="text-sm text-zinc-400">Nested virtualization and host KVM helpers.</span>
      </span>
    </label>
    <label class="flex cursor-pointer items-start gap-3 rounded-md border border-emerald-900/70 bg-zinc-900/80 p-4 transition hover:border-emerald-400">
      <input class="mt-1 accent-emerald-400" type="checkbox" name="extensions" value="katana/network-tools">
      <span>
        <span class="block font-bold text-emerald-100">katana/network-tools</span>
        <span class="text-sm text-zinc-400">Diagnostics for links, routes, DNS, and connectivity.</span>
      </span>
    </label>
  </div>
  <button type="submit" class="w-full rounded-md bg-emerald-400 px-4 py-3 font-black text-zinc-950 transition hover:bg-emerald-300 md:w-auto">Finalize</button>
</form>"##
    ))
}

#[derive(Debug, Default, Deserialize)]
struct FinalizeForm {
    target: Option<String>,
    version: Option<String>,
    #[serde(default)]
    extensions: Vec<String>,
}

async fn wizard_finalize(
    State(state): State<AppState>,
    RawForm(raw_form): RawForm,
) -> Result<Html<String>, FactoryError> {
    let form = parse_finalize_form(&raw_form)?;
    let target = required_finalize_field(form.target, "target")?;
    let version = required_finalize_field(form.version, "version")?;
    let mut extension_names = form.extensions;
    extension_names.sort_unstable();
    let schematic = Schematic {
        base_version: version,
        architecture: "amd64".into(),
        platform: target.clone(),
        boot_model: BootModel::UkiV1,
        customization: Customization {
            system_extensions: extension_names,
            kernel_args: vec![format!("katana.target={target}")],
        },
        machine_config: None,
        oci_src: None,
    };
    let schematic_id = schematic_id(&schematic)?;
    persist_schematic(&schematic_id, &schematic).await?;
    state
        .schematics
        .write()
        .await
        .insert(schematic_id.clone(), schematic);

    Ok(Html(format!(
        r#"<div class="space-y-6">
  <div>
    <div class="text-xs font-bold uppercase tracking-[0.2em] text-emerald-400">Schematic Ready</div>
    <h2 class="mt-2 text-2xl font-bold text-emerald-50">Your deterministic ID is ready.</h2>
    <p class="mt-3 text-sm leading-6 text-zinc-400">The ID is the SHA-256 hash of the normalized wizard configuration.</p>
  </div>
  <pre class="overflow-x-auto rounded-md border border-emerald-900/70 bg-black/60 p-4 text-sm text-emerald-300">{schematic_id}</pre>
  <a href="/image/{schematic_id}/iso" download class="inline-flex w-full items-center justify-center rounded-md bg-emerald-400 px-4 py-3 font-black text-zinc-950 transition hover:bg-emerald-300 md:w-auto">Download ISO</a>
</div>"#
    )))
}

fn parse_finalize_form(raw_form: &[u8]) -> Result<FinalizeForm, FactoryError> {
    let raw_form_text = String::from_utf8_lossy(raw_form);
    info!(
        form = %raw_form_text,
        "received wizard finalize form payload"
    );

    let mut form = FinalizeForm::default();
    for field in raw_form.split(|byte| *byte == b'&') {
        if field.is_empty() {
            continue;
        }

        let mut parts = field.splitn(2, |byte| *byte == b'=');
        let key = parts.next().unwrap_or_default();
        let value = parts.next().unwrap_or_default();
        let key = decode_form_component(key)?;
        let value = decode_form_component(value)?;

        match key.as_str() {
            "target" => form.target = Some(value),
            "version" => form.version = Some(value),
            "extensions" if !value.trim().is_empty() => form.extensions.push(value),
            "extensions" => {}
            _ => {}
        }
    }

    Ok(form)
}

fn required_finalize_field(value: Option<String>, field: &str) -> Result<String, FactoryError> {
    let value = value.unwrap_or_default().trim().to_string();
    if value.is_empty() {
        error!(field, "wizard finalize form missing required field");
        return Err(FactoryError::bad_request(format!(
            "wizard finalize form missing required field: {field}"
        )));
    }
    Ok(value)
}

fn decode_form_component(input: &[u8]) -> Result<String, FactoryError> {
    let mut bytes = Vec::with_capacity(input.len());
    let mut idx = 0;
    while idx < input.len() {
        match input[idx] {
            b'+' => {
                bytes.push(b' ');
                idx += 1;
            }
            b'%' if idx + 2 < input.len() => {
                let high = decode_hex(input[idx + 1]);
                let low = decode_hex(input[idx + 2]);
                match (high, low) {
                    (Some(high), Some(low)) => {
                        bytes.push((high << 4) | low);
                        idx += 3;
                    }
                    _ => {
                        error!("wizard finalize form contains invalid percent encoding");
                        return Err(FactoryError::bad_request(
                            "wizard finalize form contains invalid percent encoding".to_string(),
                        ));
                    }
                }
            }
            b'%' => {
                error!("wizard finalize form contains truncated percent encoding");
                return Err(FactoryError::bad_request(
                    "wizard finalize form contains truncated percent encoding".to_string(),
                ));
            }
            byte => {
                bytes.push(byte);
                idx += 1;
            }
        }
    }

    String::from_utf8(bytes).map_err(|e| {
        error!(error = %e, "wizard finalize form contains invalid utf-8");
        FactoryError::bad_request("wizard finalize form contains invalid utf-8".to_string())
    })
}

fn decode_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

async fn healthz() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "service": "katana-factory",
    }))
}

async fn readyz(State(state): State<AppState>) -> Result<Json<serde_json::Value>, FactoryError> {
    let required = [
        "KATANA_FACTORY_SIGNING_KEY_HEX",
        "KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX",
    ];
    let missing = required
        .into_iter()
        .filter(|name| {
            std::env::var(name)
                .map(|value| value.trim().is_empty())
                .unwrap_or(true)
        })
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(FactoryError::unavailable(format!(
            "factory is not ready; missing required configuration: {}",
            missing.join(", ")
        )));
    }

    let directory = schematic_dir();
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|e| FactoryError::unavailable(format!("schematic store is not writable: {e}")))?;
    let probe = directory.join(".readyz");
    tokio::fs::write(&probe, b"ready")
        .await
        .map_err(|e| FactoryError::unavailable(format!("schematic store is not writable: {e}")))?;
    tokio::fs::remove_file(&probe)
        .await
        .map_err(|e| FactoryError::unavailable(format!("remove readiness probe file: {e}")))?;
    if !state.policy.https_policy_satisfied() {
        return Err(FactoryError::unavailable(
            "HTTPS is required but trusted ingress forwarding is not configured".into(),
        ));
    }
    state
        .artifact_store
        .ensure_ready()
        .await
        .map_err(|e| FactoryError::unavailable(e.message))?;

    Ok(Json(serde_json::json!({
        "status": "ready",
        "service": "katana-factory",
        "api_version": "v1",
        "auth_configured": state.policy.auth_configured(),
        "rate_limit_per_minute": state.policy.rate_limit_per_minute(),
        "shared_artifact_store": state.artifact_store.configured(),
    })))
}

async fn catalog() -> Json<FactoryCatalog> {
    Json(FactoryCatalog {
        api_version: "v1",
        boot_models: vec!["uki-v1"],
        formats: vec![
            "iso",
            "uki",
            "pxe",
            "raw",
            "installer-oci",
            "kernel",
            "initramfs",
        ],
        architectures: vec!["amd64"],
        platforms: vec!["metal", "qemu"],
    })
}

async fn list_schematics(
    State(state): State<AppState>,
) -> Result<Json<Vec<SchematicResponse>>, FactoryError> {
    let mut schematics = state.schematics.read().await.clone();
    match tokio::fs::read_dir(schematic_dir()).await {
        Ok(mut entries) => {
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| FactoryError::internal(format!("read schematic store entry: {e}")))?
            {
                let Some(id) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_suffix(".json"))
                    .filter(|id| is_sha256_hex(id))
                    .map(str::to_string)
                else {
                    continue;
                };
                if schematics.contains_key(&id) {
                    continue;
                }
                let bytes = tokio::fs::read(entry.path()).await.map_err(|e| {
                    FactoryError::internal(format!("read persisted schematic: {e}"))
                })?;
                let schematic: Schematic = serde_json::from_slice(&bytes).map_err(|e| {
                    FactoryError::internal(format!("parse persisted schematic {id}: {e}"))
                })?;
                validate_schematic(&schematic)?;
                let actual_id = schematic_id(&schematic)?;
                if actual_id != id {
                    warn!(
                        schematic_id = %id,
                        actual_id = %actual_id,
                        "skipping persisted schematic with stale or invalid hash"
                    );
                    continue;
                }
                schematics.insert(id, schematic);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(FactoryError::internal(format!("read schematic store: {e}"))),
    }

    let mut response = schematics
        .into_iter()
        .map(|(id, schematic)| SchematicResponse {
            installer_image: installer_image_ref(&id, &schematic.base_version),
            id,
            schematic,
        })
        .collect::<Vec<_>>();
    response.sort_unstable_by(|left, right| left.id.cmp(&right.id));
    Ok(Json(response))
}

async fn get_schematic(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<SchematicResponse>, FactoryError> {
    validate_schematic_id(&id)?;
    let schematic = lookup_schematic(&state, &id).await?;
    Ok(Json(SchematicResponse {
        installer_image: installer_image_ref(&id, &schematic.base_version),
        id,
        schematic,
    }))
}

async fn get_artifact_metadata(
    State(state): State<AppState>,
    Path((id, version, format)): Path<(String, String, String)>,
) -> Result<Json<ArtifactMetadata>, FactoryError> {
    validate_schematic_id(&id)?;
    validate_format(&format)?;
    let schematic = lookup_schematic(&state, &id).await?;
    if version != schematic.base_version {
        return Err(FactoryError::not_found(format!(
            "schematic {id} does not publish version {version}"
        )));
    }

    let path = artifact_path(&id, &format);
    let cache_path = if path.exists() {
        Some(path)
    } else {
        state
            .artifact_store
            .resolve(&path)
            .filter(|path| path.exists())
    };
    let cached = cache_path.is_some();
    let verified = match cache_path {
        Some(path) => builder::verify_factory_artifact(&path).await.is_ok(),
        None => false,
    };
    let installer_image = installer_image_ref(&id, &schematic.base_version);
    let download_url = format!("/api/v1/image/{id}/{}/{}", schematic.base_version, format);
    Ok(Json(ArtifactMetadata {
        schematic_id: id.clone(),
        version,
        architecture: schematic.architecture,
        platform: schematic.platform,
        format: format.clone(),
        download_url,
        installer_image,
        cached,
        verified,
    }))
}

#[derive(Debug, Deserialize)]
struct SubmitBuildJob {
    schematic_id: String,
    version: String,
    format: String,
}

async fn submit_build_job(
    State(state): State<AppState>,
    Json(request): Json<SubmitBuildJob>,
) -> Result<(StatusCode, Json<BuildJob>), FactoryError> {
    validate_schematic_id(&request.schematic_id)?;
    validate_format(&request.format)?;
    let schematic = lookup_schematic(&state, &request.schematic_id).await?;
    if request.version != schematic.base_version {
        return Err(FactoryError::not_found(format!(
            "schematic {} does not publish version {}",
            request.schematic_id, request.version
        )));
    }
    let job = state
        .jobs
        .submit(
            state.clone(),
            request.schematic_id,
            request.version,
            request.format,
        )
        .await;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

async fn get_build_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<BuildJob>, FactoryError> {
    state
        .jobs
        .get(&id)
        .await
        .map(Json)
        .ok_or_else(|| FactoryError::not_found(format!("build job {id} not found")))
}

async fn create_schematic(
    State(state): State<AppState>,
    Json(schematic): Json<Schematic>,
) -> Result<Json<CreateSchematicResponse>, FactoryError> {
    validate_schematic(&schematic)?;
    let id = schematic_id(&schematic)?;
    let installer_image = installer_image_ref(&id, &schematic.base_version);

    persist_schematic(&id, &schematic).await?;
    state.schematics.write().await.insert(id.clone(), schematic);

    info!(schematic_id = %id, "schematic registered");
    Ok(Json(CreateSchematicResponse {
        id,
        installer_image,
    }))
}

async fn build_image(
    State(state): State<AppState>,
    Path((id, format)): Path<(String, String)>,
) -> Result<Response, FactoryError> {
    build_image_response(&state, &id, None, &format).await
}

async fn build_versioned_image(
    State(state): State<AppState>,
    Path((id, version, format)): Path<(String, String, String)>,
) -> Result<Response, FactoryError> {
    build_image_response(&state, &id, Some(&version), &format).await
}

async fn build_image_response(
    state: &AppState,
    id: &str,
    requested_version: Option<&str>,
    format: &str,
) -> Result<Response, FactoryError> {
    validate_schematic_id(id)?;
    let schematic = lookup_schematic(&state, &id).await?;
    if requested_version.is_some_and(|version| version != schematic.base_version) {
        return Err(FactoryError::not_found(format!(
            "schematic {id} does not publish version {}",
            requested_version.unwrap_or_default()
        )));
    }
    validate_format(format)?;

    info!(
        schematic_id = %id,
        image_format = %format,
        "Building image format {format} for schematic {id}"
    );

    let response = match build_artifact_cached(state, id, format).await {
        Ok(response) => response,
        Err(e) => {
            error!(
                schematic_id = %id,
                image_format = %format,
                error = %e.message,
                "image build failed"
            );
            return Err(FactoryError::internal(e.message));
        }
    };

    stream_artifact(response).await
}

async fn build_artifact_cached(
    state: &AppState,
    id: &str,
    format: &str,
) -> Result<BuildImageResponse, models::BuildError> {
    let lock = build_lock(state, &format!("{id}:{format}")).await;
    let _guard = lock.lock().await;
    let artifact = artifact_path(id, format);
    if artifact.exists() && builder::verify_factory_artifact(&artifact).await.is_ok() {
        info!(schematic_id = %id, image_format = %format, "using verified local artifact cache");
        return Ok(cached_build_response(id, format, &artifact));
    }
    if state.artifact_store.restore(&artifact).await? {
        builder::verify_factory_artifact(&artifact).await?;
        return Ok(cached_build_response(id, format, &artifact));
    }

    let schematic = lookup_schematic(state, id)
        .await
        .map_err(|e| models::BuildError::new(e.message))?;
    let response = builder::build_image(id, format, &schematic).await?;
    builder::verify_factory_artifact(std::path::Path::new(&response.artifact_path)).await?;
    state
        .artifact_store
        .publish(std::path::Path::new(&response.artifact_path))
        .await?;
    Ok(response)
}

fn cached_build_response(id: &str, format: &str, artifact: &std::path::Path) -> BuildImageResponse {
    BuildImageResponse {
        id: id.to_string(),
        format: format.to_string(),
        artifact_path: artifact.display().to_string(),
        schematic_path: schematic_dir()
            .join(format!("{id}.json"))
            .display()
            .to_string(),
    }
}

async fn stream_artifact(image: BuildImageResponse) -> Result<Response, FactoryError> {
    builder::verify_factory_artifact(std::path::Path::new(&image.artifact_path))
        .await
        .map_err(|e| {
            FactoryError::internal(format!("refuse unverified factory output: {}", e.message))
        })?;
    let file = tokio::fs::File::open(&image.artifact_path)
        .await
        .map_err(|e| {
            error!(
                schematic_id = %image.id,
                artifact_path = %image.artifact_path,
                error = %e,
                "failed to open generated artifact for streaming"
            );
            FactoryError::internal(format!("open generated artifact for streaming: {e}"))
        })?;
    let metadata = file.metadata().await.map_err(|e| {
        error!(
            schematic_id = %image.id,
            artifact_path = %image.artifact_path,
            error = %e,
            "failed to stat generated artifact before streaming"
        );
        FactoryError::internal(format!("stat generated artifact: {e}"))
    })?;
    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);

    let (content_type, extension) = match image.format.as_str() {
        "iso" => ("application/x-iso9660-image", "iso"),
        "uki" => ("application/vnd.microsoft.portable-executable", "efi"),
        "raw" | "raw-disk" => ("application/octet-stream", "img"),
        "pxe" => ("application/x-tar", "tar"),
        "installer" | "installer-oci" => ("application/vnd.oci.image.layer.v1.tar", "tar"),
        _ => ("application/octet-stream", "bin"),
    };
    let filename = format!(
        "attachment; filename=\"katana-custom-{}.{}\"",
        image.id, extension
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, filename)
        .header(header::CONTENT_LENGTH, metadata.len().to_string())
        .body(body)
        .map_err(|e| FactoryError::internal(format!("build artifact stream response: {e}")))
}

async fn registry_ping() -> StatusCode {
    StatusCode::OK
}

async fn registry_head(
    State(state): State<AppState>,
    Path(path): Path<String>,
) -> Result<Response, FactoryError> {
    registry_response(state, &path, true).await
}

async fn registry_pull(
    State(state): State<AppState>,
    Path(path): Path<String>,
) -> Result<Response, FactoryError> {
    registry_response(state, &path, false).await
}

async fn registry_response(
    state: AppState,
    path: &str,
    head_only: bool,
) -> Result<Response, FactoryError> {
    let components = path.trim_matches('/').split('/').collect::<Vec<_>>();
    if components.len() < 4 || components[0] != "installer" || !is_sha256_hex(components[1]) {
        return Err(FactoryError::not_found(
            "unsupported OCI repository path".into(),
        ));
    }
    let id = components[1];
    let schematic = lookup_schematic(&state, id).await?;
    build_artifact_cached(&state, id, "installer-oci")
        .await
        .map_err(|e| FactoryError::internal(format!("cache installer OCI: {}", e.message)))?;
    let layout = builder::publish_installer_layout(id, &schematic)
        .await
        .map_err(|e| FactoryError::internal(format!("publish installer OCI: {}", e.message)))?;

    let (file_path, digest, media_type) = match (components[2], components[3]) {
        ("blobs", digest) => {
            let hex = digest
                .strip_prefix("sha256:")
                .filter(|hex| is_sha256_hex(hex))
                .ok_or_else(|| {
                    FactoryError::bad_request("OCI blob digest must be sha256".into())
                })?;
            (
                layout.join("blobs/sha256").join(hex),
                digest.to_string(),
                "application/octet-stream".to_string(),
            )
        }
        ("manifests", reference) => {
            let index: serde_json::Value = serde_json::from_slice(
                &tokio::fs::read(layout.join("index.json"))
                    .await
                    .map_err(|e| FactoryError::internal(format!("read OCI index: {e}")))?,
            )
            .map_err(|e| FactoryError::internal(format!("parse OCI index: {e}")))?;
            let descriptor = index["manifests"]
                .as_array()
                .and_then(|entries| entries.first())
                .ok_or_else(|| {
                    FactoryError::internal("published OCI index has no manifest".into())
                })?;
            let digest = descriptor["digest"].as_str().ok_or_else(|| {
                FactoryError::internal("published OCI manifest has no digest".into())
            })?;
            if reference != schematic.base_version
                && reference != "latest"
                && reference != id
                && reference != digest
            {
                return Err(FactoryError::not_found(format!(
                    "installer tag {reference} not found"
                )));
            }
            let hex = digest.strip_prefix("sha256:").ok_or_else(|| {
                FactoryError::internal("published OCI digest is not sha256".into())
            })?;
            (
                layout.join("blobs/sha256").join(hex),
                digest.to_string(),
                "application/vnd.oci.image.manifest.v1+json".to_string(),
            )
        }
        _ => {
            return Err(FactoryError::not_found(
                "unsupported OCI distribution operation".into(),
            ))
        }
    };
    let bytes = tokio::fs::read(&file_path).await;
    tokio::fs::remove_dir_all(&layout)
        .await
        .map_err(|e| FactoryError::internal(format!("remove OCI serving layout: {e}")))?;
    let bytes =
        bytes.map_err(|_| FactoryError::not_found(format!("OCI content {digest} not found")))?;
    let actual = format!("sha256:{}", hex_sha256(&bytes));
    if actual != digest {
        return Err(FactoryError::internal(format!(
            "refuse corrupted OCI cache object {digest}"
        )));
    }
    let body = if head_only {
        Body::empty()
    } else {
        Body::from(bytes.clone())
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, media_type)
        .header("Docker-Content-Digest", digest)
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .body(body)
        .map_err(|e| FactoryError::internal(format!("build OCI registry response: {e}")))
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn is_sha256_hex(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_schematic_id(id: &str) -> Result<(), FactoryError> {
    if is_sha256_hex(id) {
        return Ok(());
    }
    Err(FactoryError::bad_request(format!(
        "schematic id must be a 64-character hex SHA-256 hash: {id}"
    )))
}

fn validate_format(format: &str) -> Result<(), FactoryError> {
    match format {
        "iso" | "uki" | "pxe" | "raw" | "raw-disk" | "installer" | "installer-oci" | "kernel"
        | "initramfs" | "initrd" => Ok(()),
        _ => Err(FactoryError::bad_request(format!(
            "unsupported image format {format}"
        ))),
    }
}

fn validate_schematic(schematic: &Schematic) -> Result<(), FactoryError> {
    if schematic.base_version.trim().is_empty() {
        return Err(FactoryError::bad_request(
            "schematic base_version must not be empty".into(),
        ));
    }
    if schematic.architecture != "amd64" {
        return Err(FactoryError::bad_request(format!(
            "unsupported schematic architecture {}; supported architectures: amd64",
            schematic.architecture
        )));
    }
    if schematic.platform.trim().is_empty() {
        return Err(FactoryError::bad_request(
            "schematic platform must not be empty".into(),
        ));
    }
    Ok(())
}

fn schematic_id(schematic: &Schematic) -> Result<String, FactoryError> {
    let payload = serde_json::to_vec(schematic)
        .map_err(|e| FactoryError::internal(format!("serialize schematic: {e}")))?;
    Ok(hex_sha256(&payload))
}

async fn build_lock(state: &AppState, key: &str) -> Arc<Mutex<()>> {
    let mut locks = state.build_locks.lock().await;
    Arc::clone(
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn installer_image_ref(id: &str, version: &str) -> String {
    let host =
        std::env::var("KATANA_FACTORY_REGISTRY_HOST").unwrap_or_else(|_| "localhost:8080".into());
    format!("{host}/installer/{id}:{version}")
}

fn schematic_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("katana-factory lives under crates/")
        .join("build/_factory/schematics")
}

fn artifact_path(id: &str, format: &str) -> std::path::PathBuf {
    let filename = match format {
        "iso" => format!("katana-custom-{id}.iso"),
        "uki" => format!("katana-custom-{id}.efi"),
        "pxe" => format!("katana-custom-{id}-pxe.tar"),
        "raw" | "raw-disk" => format!("katana-custom-{id}.img"),
        "installer" | "installer-oci" => format!("katana-installer-{id}.tar"),
        "kernel" => format!("katana-custom-{id}-vmlinuz"),
        "initramfs" | "initrd" => format!("katana-custom-{id}.initrd"),
        _ => format!("katana-custom-{id}.bin"),
    };
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("katana-factory lives under crates/")
        .join("build/dist")
        .join(filename)
}

async fn lookup_schematic(state: &AppState, id: &str) -> Result<Schematic, FactoryError> {
    if let Some(schematic) = state.schematics.read().await.get(id).cloned() {
        return Ok(schematic);
    }
    let path = schematic_dir().join(format!("{id}.json"));
    let bytes = tokio::fs::read(&path).await.map_err(|_| {
        warn!(schematic_id = %id, "schematic not found");
        FactoryError::not_found(format!("schematic {id} not found"))
    })?;
    let schematic: Schematic = serde_json::from_slice(&bytes)
        .map_err(|e| FactoryError::internal(format!("parse persisted schematic: {e}")))?;
    validate_schematic(&schematic)?;
    let actual_id = schematic_id(&schematic)?;
    if actual_id != id {
        return Err(FactoryError::internal(format!(
            "persisted schematic hash mismatch: requested {id}, actual {actual_id}"
        )));
    }
    state
        .schematics
        .write()
        .await
        .insert(id.to_string(), schematic.clone());
    Ok(schematic)
}

async fn persist_schematic(id: &str, schematic: &Schematic) -> Result<(), FactoryError> {
    let directory = schematic_dir();
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|e| FactoryError::internal(format!("create schematic store: {e}")))?;
    tokio::fs::write(
        directory.join(format!("{id}.json")),
        serde_json::to_vec_pretty(schematic)
            .map_err(|e| FactoryError::internal(format!("serialize schematic: {e}")))?,
    )
    .await
    .map_err(|e| FactoryError::internal(format!("persist schematic: {e}")))
}

fn escape_attr(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[derive(Debug)]
struct FactoryError {
    status: StatusCode,
    message: String,
}

impl FactoryError {
    fn bad_request(message: String) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message,
        }
    }

    fn internal(message: String) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message,
        }
    }

    fn not_found(message: String) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message,
        }
    }

    fn unavailable(message: String) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message,
        }
    }

    fn unauthorized(message: String) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message,
        }
    }

    fn too_many_requests(message: String) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            message,
        }
    }

    fn upgrade_required(message: String) -> Self {
        Self {
            status: StatusCode::UPGRADE_REQUIRED,
            message,
        }
    }
}

impl IntoResponse for FactoryError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({
                "error": self.message,
                "status": self.status.as_u16(),
            })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schematic() -> Schematic {
        Schematic {
            base_version: "v1.0.0".into(),
            architecture: "amd64".into(),
            platform: "metal".into(),
            boot_model: BootModel::UkiV1,
            customization: Customization {
                system_extensions: vec!["katana/network-tools".into()],
                kernel_args: vec!["console=ttyS0".into()],
            },
            machine_config: None,
            oci_src: None,
        }
    }

    #[test]
    fn schematic_id_is_deterministic_and_sha256_shaped() {
        let first = schematic_id(&schematic()).unwrap();
        let second = schematic_id(&schematic()).unwrap();
        assert_eq!(first, second);
        assert!(is_sha256_hex(&first));
    }

    #[test]
    fn schematic_validation_rejects_unknown_architecture() {
        let mut value = schematic();
        value.architecture = "arm64".into();
        let error = validate_schematic(&value).unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn image_format_validation_matches_catalog_surface() {
        assert!(validate_format("installer-oci").is_ok());
        assert!(artifact_path("abc", "installer-oci").ends_with("katana-installer-abc.tar"));
        assert_eq!(
            validate_format("qcow2").unwrap_err().status,
            StatusCode::BAD_REQUEST
        );
    }
}
