mod artifact_store;
mod assets;
mod builder;
mod catalog;
mod imager;
mod iso;
mod jobs;
mod models;
mod oci_store;
mod policy;
mod registry;

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};

use artifact_store::ArtifactStore;
use axum::{
    body::Body,
    extract::{Form, Path, RawForm, State},
    http::{header, StatusCode},
    middleware,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use jobs::{BuildJob, JobStore};
use models::{
    ArtifactEndpoint, ArtifactMetadata, BootAssetsManifest, BootModel, BuildImageResponse,
    CreateSchematicResponse, Customization, FactoryCatalog, FactoryChannel, FactorySupplyChain,
    OfficialExtension, OfficialOverlay, PromoteReleaseRequest, PromoteReleaseResponse,
    PromotionArtifact, PromotionSourceIntegrity, Schematic, SchematicContract, SchematicResponse,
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
        .strip_prefix(&["stage-base-assets".to_string()])
    {
        return stage_base_assets(arguments).await;
    }
    if let Some(arguments) = args
        .as_slice()
        .strip_prefix(&["stage-offline-installer".to_string()])
    {
        let [build_dir, schematic_id, version, architecture, platform] = arguments else {
            anyhow::bail!(
                "usage: katana-factory stage-offline-installer <build-dir> <schematic-id> <version> <architecture> <platform>"
            );
        };
        let signing_key = std::env::var("KATANA_ARTIFACT_SIGNING_KEY_HEX")?;
        stage_offline_installer(
            FsPath::new(build_dir),
            schematic_id,
            version,
            architecture,
            platform,
            Vec::new(),
            &signing_key,
        )
        .await?;
        return Ok(());
    }
    if let Some(arguments) = args.as_slice().strip_prefix(&["imager-build".to_string()]) {
        let [request, response] = arguments else {
            anyhow::bail!("usage: katana-factory imager-build <request.json> <response.json>");
        };
        return imager::run_request(
            std::path::Path::new(request),
            std::path::Path::new(response),
        )
        .await
        .map_err(|error| anyhow::anyhow!(error.message));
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
    state.jobs.start_worker(state.clone());

    let app = Router::new()
        .route("/", get(index))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/api/v1/catalog", get(catalog))
        .route("/api/v1/releases/promotions", post(promote_release))
        .route("/versions", get(list_versions))
        .route(
            "/version/:version/extensions/official",
            get(list_official_extensions),
        )
        .route(
            "/version/:version/overlays/official",
            get(list_official_overlays),
        )
        .route("/secureboot/signing-cert.pem", get(secureboot_signing_cert))
        .route("/installer/signing-key.hex", get(installer_signing_key))
        .route("/oci/cosign/signing-key.pub", get(oci_cosign_signing_key))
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
            "/api/v1/boot-assets/:id/:version",
            get(get_boot_assets_manifest),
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
        .route("/pxe/:id/:version/:path", get(pxe_script))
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

async fn stage_base_assets(arguments: &[String]) -> anyhow::Result<()> {
    let [output_dir, kernel, initrd, rootfs, verity, verity_params, systemd_boot, uki_stub, version] =
        arguments
    else {
        anyhow::bail!(
            "usage: katana-factory stage-base-assets <output-dir> <kernel> <initrd> <rootfs> <verity> <verity-params> <systemd-boot> <uki-stub> <version>"
        );
    };
    let output_dir = FsPath::new(output_dir);
    match tokio::fs::remove_dir_all(output_dir).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let filename = output_dir
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("assets");
            let stale =
                output_dir.with_file_name(format!("{filename}.stale.{}", std::process::id()));
            tokio::fs::rename(output_dir, &stale).await?;
            warn!(
                stale = %stale.display(),
                "moved non-writable previous factory assets aside"
            );
        }
        Err(error) => return Err(error.into()),
    }
    tokio::fs::create_dir_all(output_dir).await?;
    for (source, filename) in [
        (kernel, katana_common::installer_artifact::KERNEL_FILE),
        (initrd, katana_common::installer_artifact::INITRD_FILE),
        (rootfs, katana_common::installer_artifact::ROOTFS_FILE),
        (verity, katana_common::installer_artifact::VERITY_FILE),
        (
            verity_params,
            katana_common::installer_artifact::VERITY_PARAMS_FILE,
        ),
        (
            systemd_boot,
            katana_common::installer_artifact::SYSTEMD_BOOT_FILE,
        ),
        (uki_stub, katana_common::installer_artifact::UKI_STUB_FILE),
    ] {
        let destination = output_dir.join(filename);
        tokio::fs::copy(source, &destination).await?;
        set_staged_asset_permissions(&destination).await?;
    }

    let manifest_path = output_dir.join(katana_common::installer_artifact::MANIFEST_FILE);
    let signing_key = std::env::var("KATANA_ARTIFACT_SIGNING_KEY_HEX")?;
    let manifest = katana_common::installer_artifact::InstallerManifest::from_payload_dir(
        output_dir,
        "local-base".into(),
        version.clone(),
        "amd64".into(),
        "metal".into(),
        Vec::new(),
    )?
    .with_provenance(katana_common::installer_artifact::InstallerProvenance {
        schematic_sha256: "local-base".into(),
        source: "local-build-assets".into(),
        built_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs().to_string())
            .unwrap_or_else(|_| "0".to_string()),
    });
    tokio::fs::write(
        &manifest_path,
        katana_common::installer_artifact::manifest_bytes(&manifest)?,
    )
    .await?;
    set_staged_asset_permissions(&manifest_path).await?;

    let signature_path = output_dir.join(katana_common::installer_artifact::SIGNATURE_FILE);
    tokio::fs::write(
        &signature_path,
        katana_common::installer_artifact::sign_manifest(&manifest, &signing_key)?,
    )
    .await?;
    set_staged_asset_permissions(&signature_path).await?;

    let public_key_path = output_dir.join("installer-public-key.hex");
    tokio::fs::write(
        &public_key_path,
        katana_common::installer_artifact::public_key_hex(&signing_key)?,
    )
    .await?;
    set_staged_asset_permissions(&public_key_path).await?;
    println!("staged: {}", output_dir.display());
    Ok(())
}

async fn set_staged_asset_permissions(path: &FsPath) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = tokio::fs::metadata(path).await?.permissions();
        permissions.set_mode(0o644);
        tokio::fs::set_permissions(path, permissions).await?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

async fn stage_offline_installer(
    build_dir: &FsPath,
    schematic_id: &str,
    version: &str,
    architecture: &str,
    platform: &str,
    extensions: Vec<katana_common::installer_artifact::ExtensionArtifact>,
    signing_key: &str,
) -> anyhow::Result<()> {
    let manifest = katana_common::installer_artifact::InstallerManifest::from_payload_dir(
        build_dir,
        schematic_id.to_string(),
        version.to_string(),
        architecture.to_string(),
        platform.to_string(),
        extensions,
    )?
    .with_provenance(katana_common::installer_artifact::InstallerProvenance {
        schematic_sha256: schematic_id.to_string(),
        source: "offline-iso".into(),
        built_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs().to_string())
            .unwrap_or_else(|_| "0".to_string()),
    });
    let manifest_path = build_dir.join(katana_common::installer_artifact::MANIFEST_FILE);
    tokio::fs::write(
        &manifest_path,
        katana_common::installer_artifact::manifest_bytes(&manifest)?,
    )
    .await?;
    let signature_path = build_dir.join(katana_common::installer_artifact::SIGNATURE_FILE);
    tokio::fs::write(
        &signature_path,
        katana_common::installer_artifact::sign_manifest(&manifest, signing_key)?,
    )
    .await?;
    let public_key_path = build_dir.join("installer-public-key.hex");
    tokio::fs::write(
        &public_key_path,
        format!(
            "{}\n",
            katana_common::installer_artifact::public_key_hex(signing_key)?
        ),
    )
    .await?;
    for path in [manifest_path, signature_path, public_key_path] {
        set_staged_asset_permissions(&path).await?;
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
    let id = schematic_id(&schematic).map_err(|error| anyhow::anyhow!(error.message))?;
    persist_schematic(&id, &schematic)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    let dist = workspace_root().join("build/dist");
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
      <input class="mr-2 accent-emerald-400" type="radio" name="target" value="metal" checked>
      <span class="font-bold text-emerald-100">Bare-metal</span>
      <span class="mt-2 block text-sm text-zinc-400">Physical nodes, local disks, direct hardware boot.</span>
    </label>
    <label class="cursor-pointer rounded-md border border-emerald-900/70 bg-zinc-900/80 p-4 transition hover:border-emerald-400">
      <input class="mr-2 accent-emerald-400" type="radio" name="target" value="qemu">
      <span class="font-bold text-emerald-100">QEMU</span>
      <span class="mt-2 block text-sm text-zinc-400">Local virtualization and automated boot validation.</span>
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

async fn wizard_step2(Form(form): Form<Step1Form>) -> Result<Html<String>, FactoryError> {
    let target = escape_attr(&form.target);
    let versions = catalog::versions()
        .await
        .map_err(|error| FactoryError::unavailable(error.message))?;
    if versions.is_empty() {
        return Err(FactoryError::unavailable(
            "no Katana release tags are available; publish a base image or set KATANA_FACTORY_VERSIONS"
                .into(),
        ));
    }
    let options = versions
        .iter()
        .rev()
        .enumerate()
        .map(|(index, version)| {
            let version = escape_attr(version);
            let selected = if index == 0 { " selected" } else { "" };
            format!(r#"<option value="{version}"{selected}>{version}</option>"#)
        })
        .collect::<String>();
    Ok(Html(format!(
        r##"<form hx-post="/ui/wizard/step3" hx-target="#wizard-container" hx-swap="innerHTML transition:true" class="space-y-6">
  <input type="hidden" name="target" value="{target}">
  <div>
    <div class="text-xs font-bold uppercase tracking-[0.2em] text-emerald-400">Step 2 / Version</div>
    <h2 class="mt-2 text-2xl font-bold text-emerald-50">Select a Katana release.</h2>
  </div>
  <label class="block text-sm font-bold text-emerald-200" for="version">Version</label>
  <select id="version" name="version" class="w-full rounded-md border border-emerald-900/70 bg-zinc-950 p-3 text-emerald-50 outline-none focus:border-emerald-400">
    {options}
  </select>
  <button type="submit" class="w-full rounded-md bg-emerald-400 px-4 py-3 font-black text-zinc-950 transition hover:bg-emerald-300 md:w-auto">Next</button>
</form>"##
    )))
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
    let mut schematic = Schematic {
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
    canonicalize_schematic(&mut schematic);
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
    if let Some(store) = oci_store::OciStore::from_env("KATANA_FACTORY_OCI_SCHEMATIC_REPOSITORY") {
        store
            .ensure_ready()
            .await
            .map_err(|error| FactoryError::unavailable(error.message))?;
    }

    Ok(Json(serde_json::json!({
        "status": "ready",
        "service": "katana-factory",
        "api_version": "v1",
        "auth_configured": state.policy.auth_configured(),
        "rate_limit_per_minute": state.policy.rate_limit_per_minute(),
        "shared_artifact_store": state.artifact_store.configured(),
        "artifact_cache_backends": state.artifact_store.backends(),
        "cdn_configured": state.artifact_store.cdn_configured(),
        "cosign_blob_signing": env_present("KATANA_FACTORY_COSIGN_SIGNING_KEY"),
        "cosign_oci_verification": env_present("KATANA_FACTORY_COSIGN_PUBLIC_KEY"),
        "durable_job_store": state.jobs.configured(),
        "immutable_promotion_api": true,
        "immutable_channel_state": channel_state_path().is_some(),
    })))
}

async fn catalog(State(state): State<AppState>) -> Result<Json<FactoryCatalog>, FactoryError> {
    let versions = catalog::versions()
        .await
        .map_err(|error| FactoryError::unavailable(error.message))?;
    Ok(Json(FactoryCatalog {
        api_version: "v1",
        boot_models: vec!["uki-v1"],
        formats: vec![
            "iso",
            "uki",
            "pxe",
            "raw",
            "raw-xz",
            "raw-tar-gz",
            "installer-oci",
            "kernel",
            "initramfs",
            "initramfs-xz",
            "secureboot-iso",
            "secureboot-uki",
        ],
        architectures: vec!["amd64", "arm64"],
        platforms: assets::PLATFORMS.to_vec(),
        channels: release_channels(&versions),
        supply_chain: FactorySupplyChain {
            artifact_cache_backends: state.artifact_store.backends(),
            cdn_configured: state.artifact_store.cdn_configured(),
            ed25519_attestations: env_present("KATANA_FACTORY_SIGNING_KEY_HEX"),
            cosign_blob_signing: env_present("KATANA_FACTORY_COSIGN_SIGNING_KEY"),
            cosign_oci_verification: env_present("KATANA_FACTORY_COSIGN_PUBLIC_KEY"),
            immutable_promotion_api: true,
            immutable_channel_state: channel_state_path().is_some(),
        },
    }))
}

async fn list_versions() -> Result<Json<Vec<String>>, FactoryError> {
    catalog::versions()
        .await
        .map(Json)
        .map_err(|error| FactoryError::unavailable(error.message))
}

async fn list_official_extensions(
    Path(version): Path<String>,
) -> Result<Json<Vec<OfficialExtension>>, FactoryError> {
    catalog::extensions(&version)
        .await
        .map(Json)
        .map_err(|error| FactoryError::bad_request(error.message))
}

async fn list_official_overlays(
    Path(version): Path<String>,
) -> Result<Json<Vec<OfficialOverlay>>, FactoryError> {
    catalog::overlays(&version)
        .await
        .map(Json)
        .map_err(|error| FactoryError::bad_request(error.message))
}

async fn secureboot_signing_cert() -> Result<Response, FactoryError> {
    configured_text_file("KATANA_FACTORY_SECUREBOOT_SIGNING_CERT", "text/plain").await
}

async fn installer_signing_key() -> Result<Response, FactoryError> {
    let signing_key = std::env::var("KATANA_FACTORY_SIGNING_KEY_HEX").map_err(|_| {
        FactoryError::not_found("factory installer signing key is not configured".into())
    })?;
    let public_key = katana_common::installer_artifact::public_key_hex(&signing_key)
        .map_err(|error| FactoryError::internal(format!("derive installer public key: {error}")))?;
    text_response(format!("{public_key}\n"), "text/plain")
}

async fn oci_cosign_signing_key() -> Result<Response, FactoryError> {
    if let Ok(value) = std::env::var("KATANA_FACTORY_COSIGN_SIGNING_PUBLIC_KEY") {
        if !value.trim().is_empty() {
            return text_response(value, "text/plain");
        }
    }
    configured_text_file(
        "KATANA_FACTORY_COSIGN_SIGNING_PUBLIC_KEY_FILE",
        "text/plain",
    )
    .await
}

async fn configured_text_file(name: &str, content_type: &str) -> Result<Response, FactoryError> {
    let path = std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| FactoryError::not_found(format!("{name} is not configured")))?;
    let value = tokio::fs::read_to_string(&path)
        .await
        .map_err(|error| FactoryError::internal(format!("read {path}: {error}")))?;
    text_response(value, content_type)
}

fn text_response(value: String, content_type: &str) -> Result<Response, FactoryError> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(value))
        .map_err(|error| FactoryError::internal(format!("build text response: {error}")))
}

fn env_present(name: &str) -> bool {
    std::env::var(name)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

fn json_response<T: serde::Serialize>(value: &T) -> Result<Response, FactoryError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| FactoryError::internal(format!("serialize JSON response: {error}")))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .map_err(|error| FactoryError::internal(format!("build JSON response: {error}")))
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
            installer_image: installer_image_ref(
                &id,
                default_version(&schematic),
                &schematic.platform,
            ),
            contract: schematic_contract(&id, &schematic),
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
        installer_image: installer_image_ref(&id, default_version(&schematic), &schematic.platform),
        contract: schematic_contract(&id, &schematic),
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
    let version_ref = resolve_version_reference(&version).await?;
    let version = version_ref.version;
    let path = artifact_path(&id, &version, &format);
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
    let mut versioned_schematic = schematic.clone();
    versioned_schematic.base_version = version.clone();
    let contract = schematic_contract(&id, &versioned_schematic);
    let installer_image = installer_image_ref(&id, &version, &schematic.platform);
    let download_url = format!("/api/v1/image/{id}/{version}/{format}");
    Ok(Json(ArtifactMetadata {
        schematic_id: id.clone(),
        version: version.clone(),
        channel: version_ref.channel,
        architecture: schematic.architecture,
        platform: schematic.platform,
        format: format.clone(),
        download_url,
        boot_assets_url: format!("/api/v1/boot-assets/{id}/{}", contract.default_version),
        contract_url: format!("/schematics/{id}"),
        installer_image,
        artifacts: contract.artifacts,
        cached,
        verified,
    }))
}

async fn promote_release(
    State(state): State<AppState>,
    Json(request): Json<PromoteReleaseRequest>,
) -> Result<Json<PromoteReleaseResponse>, FactoryError> {
    catalog::validate_version(&request.channel)
        .map_err(|error| FactoryError::bad_request(error.message))?;
    catalog::validate_version(&request.version)
        .map_err(|error| FactoryError::bad_request(error.message))?;
    validate_schematic_id(&request.schematic_id)?;
    let _schematic = lookup_schematic(&state, &request.schematic_id).await?;
    let versions = catalog::versions()
        .await
        .map_err(|error| FactoryError::unavailable(error.message))?;
    if !versions.iter().any(|version| version == &request.version) {
        return Err(FactoryError::bad_request(format!(
            "version {} is not in factory catalog",
            request.version
        )));
    }

    let formats = if request.formats.is_empty() {
        vec![
            "iso".to_string(),
            "uki".to_string(),
            "raw".to_string(),
            "installer-oci".to_string(),
        ]
    } else {
        request.formats.clone()
    };
    for format in &formats {
        validate_format(format)?;
    }

    let ready = readyz(State(state.clone())).await?.0;
    let catalog = catalog(State(state.clone())).await?.0;
    let ready_sha256 = json_sha256(&ready)?;
    let catalog_sha256 = json_sha256(&catalog)?;

    let mut artifacts = Vec::new();
    for format in formats {
        let response =
            build_artifact_cached(&state, &request.schematic_id, &request.version, &format)
                .await
                .map_err(|error| FactoryError::internal(error.message))?;
        let path = FsPath::new(&response.artifact_path);
        builder::verify_factory_artifact(path)
            .await
            .map_err(|error| FactoryError::internal(error.message))?;
        artifacts.push(PromotionArtifact {
            format: format.clone(),
            digest: file_sha256(path).await?,
            download_url: format!(
                "/api/v1/image/{}/{}/{}",
                request.schematic_id, request.version, format
            ),
            cached: true,
            verified: true,
        });
    }
    artifacts.sort_unstable_by(|left, right| left.format.cmp(&right.format));

    let matrix_payload = serde_json::to_vec(&artifacts)
        .map_err(|error| FactoryError::internal(format!("serialize artifact matrix: {error}")))?;
    let artifact_matrix_digest = format!("sha256:{}", hex_sha256(&matrix_payload));
    let transaction_id = format!(
        "sha256:{}",
        hex_sha256(
            format!(
                "{}:{}:{}:{}",
                request.channel, request.version, request.schematic_id, artifact_matrix_digest
            )
            .as_bytes(),
        )
    );
    let commit = request.commit;
    let response = PromoteReleaseResponse {
        schema_version: "katana.io/factory-release-promotion/v1alpha1",
        transaction_id,
        promotion_state: "ready_for_immutable_channel_transaction",
        committed: false,
        channel: request.channel,
        version: request.version,
        schematic_id: request.schematic_id,
        artifact_matrix_digest,
        manifest_digest: String::new(),
        channel_state_path: channel_state_path().map(|path| path.display().to_string()),
        audit_path: channel_audit_path().map(|path| path.display().to_string()),
        source_integrity: PromotionSourceIntegrity {
            catalog_sha256,
            readyz_sha256: ready_sha256,
        },
        artifacts,
    };
    let manifest_payload = serde_json::to_vec(&response).map_err(|error| {
        FactoryError::internal(format!("serialize promotion manifest: {error}"))
    })?;
    let response = PromoteReleaseResponse {
        manifest_digest: format!("sha256:{}", hex_sha256(&manifest_payload)),
        ..response
    };
    let response = commit_channel_promotion_if_requested(commit, response).await?;
    Ok(Json(response))
}

async fn get_boot_assets_manifest(
    State(state): State<AppState>,
    Path((id, version)): Path<(String, String)>,
) -> Result<Json<BootAssetsManifest>, FactoryError> {
    validate_schematic_id(&id)?;
    let version_ref = resolve_version_reference(&version).await?;
    let schematic = lookup_schematic(&state, &id).await?;
    Ok(Json(boot_assets_manifest(
        &id,
        &version_ref.version,
        version_ref.channel,
        &schematic,
    )))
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
    let _schematic = lookup_schematic(&state, &request.schematic_id).await?;
    let version = resolve_version_reference(&request.version).await?.version;
    let job = state
        .jobs
        .submit(state.clone(), request.schematic_id, version, request.format)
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
    Json(mut schematic): Json<Schematic>,
) -> Result<Json<CreateSchematicResponse>, FactoryError> {
    canonicalize_schematic(&mut schematic);
    validate_schematic(&schematic)?;
    let id = schematic_id(&schematic)?;
    let installer_image =
        installer_image_ref(&id, default_version(&schematic), &schematic.platform);
    let contract = schematic_contract(&id, &schematic);

    persist_schematic(&id, &schematic).await?;
    state.schematics.write().await.insert(id.clone(), schematic);

    info!(schematic_id = %id, "schematic registered");
    Ok(Json(CreateSchematicResponse {
        id,
        installer_image,
        contract,
    }))
}

async fn build_image(
    State(state): State<AppState>,
    Path((id, format)): Path<(String, String)>,
) -> Result<Response, FactoryError> {
    let schematic = lookup_schematic(&state, &id).await?;
    let version = required_default_version(&schematic)?;
    build_image_response(&state, &id, &version, &format).await
}

async fn build_versioned_image(
    State(state): State<AppState>,
    Path((id, version, format)): Path<(String, String, String)>,
) -> Result<Response, FactoryError> {
    if validate_format(&format).is_err() {
        return build_talos_style_image(&state, &id, &version, &format).await;
    }
    build_image_response(&state, &id, &version, &format).await
}

async fn build_talos_style_image(
    state: &AppState,
    id: &str,
    version: &str,
    path: &str,
) -> Result<Response, FactoryError> {
    validate_schematic_id(id)?;
    let schematic = lookup_schematic(state, id).await?;
    let version_ref = resolve_version_reference(version).await?;
    let version = version_ref.version;
    if let Some(platform) = path.strip_prefix("cmdline-") {
        let asset = assets::ImageAsset::pxe_path(platform)
            .map_err(|error| FactoryError::bad_request(error.message))?;
        ensure_asset_matches_schematic(&asset, &schematic)?;
        return text_response(kernel_cmdline(&schematic), "text/plain");
    }
    if matches!(path, "manifest" | "manifest.json" | "boot-assets.json") {
        let manifest = boot_assets_manifest(id, &version, version_ref.channel, &schematic);
        return json_response(&manifest);
    }
    let asset = assets::ImageAsset::parse(path)
        .map_err(|error| FactoryError::bad_request(error.message))?;
    ensure_asset_matches_schematic(&asset, &schematic)?;
    asset
        .ensure_buildable()
        .map_err(|error| FactoryError::unavailable(error.message))?;
    build_image_response(state, id, &version, asset.format).await
}

async fn pxe_script(
    State(state): State<AppState>,
    Path((id, version, path)): Path<(String, String, String)>,
) -> Result<Response, FactoryError> {
    validate_schematic_id(&id)?;
    let schematic = lookup_schematic(&state, &id).await?;
    let version = resolve_version_reference(&version).await?.version;
    let asset = assets::ImageAsset::pxe_path(&path)
        .map_err(|error| FactoryError::bad_request(error.message))?;
    ensure_asset_matches_schematic(&asset, &schematic)?;
    asset
        .ensure_buildable()
        .map_err(|error| FactoryError::unavailable(error.message))?;
    let image_base = format!(
        "{}/image/{id}/{version}",
        external_url("KATANA_FACTORY_EXTERNAL_URL", "http://localhost:8080")
    );
    let script = if asset.secure_boot {
        format!(
            "#!ipxe\nkernel {image_base}/{}-{}-secureboot-uki.efi\nboot\n",
            asset.platform, asset.architecture
        )
    } else {
        format!(
            "#!ipxe\nkernel {image_base}/kernel-{}\ninitrd {image_base}/initramfs-{}.xz\nboot\n",
            asset.architecture, asset.architecture
        )
    };
    text_response(script, "text/plain")
}

fn ensure_asset_matches_schematic(
    asset: &assets::ImageAsset,
    schematic: &Schematic,
) -> Result<(), FactoryError> {
    if asset.architecture != schematic.architecture || asset.platform != schematic.platform {
        return Err(FactoryError::bad_request(format!(
            "requested {}-{} asset does not match schematic {}-{}",
            asset.platform, asset.architecture, schematic.platform, schematic.architecture
        )));
    }
    Ok(())
}

fn kernel_cmdline(schematic: &Schematic) -> String {
    let mut cmdline =
        String::from("console=tty0 console=ttyS0 init=/init RUST_BACKTRACE=1 mds=full,nosmt");
    for argument in &schematic.customization.kernel_args {
        if !argument.trim().is_empty() {
            cmdline.push(' ');
            cmdline.push_str(argument.trim());
        }
    }
    cmdline.push('\n');
    cmdline
}

fn external_url(name: &str, fallback: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
        .trim_end_matches('/')
        .to_string()
}

async fn build_image_response(
    state: &AppState,
    id: &str,
    requested_version: &str,
    format: &str,
) -> Result<Response, FactoryError> {
    validate_schematic_id(id)?;
    let _schematic = lookup_schematic(&state, &id).await?;
    let version = resolve_version_reference(requested_version).await?.version;
    validate_format(format)?;

    info!(
        schematic_id = %id,
        requested_version = %requested_version,
        version = %version,
        image_format = %format,
        "Building image format {format} for schematic {id}"
    );

    let response = match build_artifact_cached(state, id, &version, format).await {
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

    stream_artifact(state, response).await
}

async fn build_artifact_cached(
    state: &AppState,
    id: &str,
    version: &str,
    format: &str,
) -> Result<BuildImageResponse, models::BuildError> {
    // Builder staging filenames are shared per schematic, so serialize releases
    // while keeping the verified cache version-specific.
    let lock = build_lock(state, &format!("{id}:{format}")).await;
    let _guard = lock.lock().await;
    let artifact = artifact_path(id, version, format);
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
    let mut effective = schematic.clone();
    effective.base_version = version.to_string();
    let mut response = imager::build_image(id, version, format, &effective).await?;
    info!(
        schematic_id = %id,
        image_format = %format,
        source = %response.artifact_path,
        destination = %artifact.display(),
        "versioning generated factory artifact"
    );
    move_artifact_bundle(std::path::Path::new(&response.artifact_path), &artifact).await?;
    response.artifact_path = artifact.display().to_string();
    info!(
        schematic_id = %id,
        image_format = %format,
        artifact = %artifact.display(),
        "factory artifact cached with freshly signed attestation"
    );
    state
        .artifact_store
        .publish(std::path::Path::new(&response.artifact_path))
        .await?;
    info!(
        schematic_id = %id,
        image_format = %format,
        artifact = %response.artifact_path,
        "factory artifact ready for download"
    );
    Ok(response)
}

async fn move_artifact_bundle(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> Result<(), models::BuildError> {
    if source == destination {
        return Ok(());
    }
    info!(
        source = %source.display(),
        destination = %destination.display(),
        "moving factory artifact into versioned cache"
    );
    tokio::fs::rename(source, destination)
        .await
        .map_err(|error| models::BuildError::new(format!("version factory artifact: {error}")))?;
    for suffix in [".attestation.json", ".attestation.ed25519", ".cosign.sig"] {
        let source = std::path::PathBuf::from(format!("{}{}", source.display(), suffix));
        if !source.exists() {
            continue;
        }
        tokio::fs::rename(&source, format!("{}{}", destination.display(), suffix))
            .await
            .map_err(|error| {
                models::BuildError::new(format!("version artifact metadata: {error}"))
            })?;
    }
    info!(
        destination = %destination.display(),
        "factory artifact bundle moved into versioned cache"
    );
    Ok(())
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

async fn stream_artifact(
    state: &AppState,
    image: BuildImageResponse,
) -> Result<Response, FactoryError> {
    if let Some(url) = state
        .artifact_store
        .cdn_url(std::path::Path::new(&image.artifact_path))
    {
        return Ok(Redirect::temporary(&url).into_response());
    }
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
    info!(
        schematic_id = %image.id,
        image_format = %image.format,
        artifact = %image.artifact_path,
        bytes = metadata.len(),
        "streaming signed factory artifact"
    );
    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);

    let (content_type, extension) = match image.format.as_str() {
        "iso" => ("application/x-iso9660-image", "iso"),
        "uki" => ("application/vnd.microsoft.portable-executable", "efi"),
        "raw" | "raw-disk" => ("application/octet-stream", "img"),
        "raw-xz" => ("application/x-xz", "raw.xz"),
        "raw-tar-gz" => ("application/gzip", "raw.tar.gz"),
        "initramfs-xz" => ("application/x-xz", "initramfs.xz"),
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
    if components.len() < 4 || !is_sha256_hex(components[1]) {
        return Err(FactoryError::not_found(
            "unsupported OCI repository path".into(),
        ));
    }
    let platform = components[0]
        .strip_suffix("-installer")
        .or_else(|| (components[0] == "installer").then_some("metal"))
        .ok_or_else(|| FactoryError::not_found("unsupported OCI repository path".into()))?;
    let id = components[1];
    let schematic = lookup_schematic(&state, id).await?;
    if platform != schematic.platform {
        return Err(FactoryError::not_found(format!(
            "schematic {id} does not publish {platform} installer images"
        )));
    }
    if components[2] == "blobs" {
        let digest = components[3];
        let hex = digest
            .strip_prefix("sha256:")
            .filter(|hex| is_sha256_hex(hex))
            .ok_or_else(|| FactoryError::bad_request("OCI blob digest must be sha256".into()))?;
        let bytes = find_installer_blob(id, hex).await?;
        return registry_bytes_response(digest, "application/octet-stream", bytes, head_only);
    }
    let reference = components.get(3).copied().unwrap_or_default();
    let version = if reference == "latest" {
        latest_stable_version()
            .await
            .unwrap_or_else(|_| default_version(&schematic).to_string())
    } else if reference.starts_with("sha256:") || reference == id {
        required_default_version(&schematic)?
    } else {
        catalog::validate_version(reference)
            .map_err(|error| FactoryError::bad_request(error.message))?;
        reference.to_string()
    };
    let installer = build_artifact_cached(&state, id, &version, "installer-oci")
        .await
        .map_err(|e| FactoryError::internal(format!("cache installer OCI: {}", e.message)))?;
    let layout =
        builder::publish_installer_layout(id, std::path::Path::new(&installer.artifact_path))
            .await
            .map_err(|e| FactoryError::internal(format!("publish installer OCI: {}", e.message)))?;

    let (file_path, digest, media_type) = match (components[2], components[3]) {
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
            if reference != version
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
    registry_bytes_response(&digest, &media_type, bytes, head_only)
}

async fn find_installer_blob(id: &str, hex: &str) -> Result<Vec<u8>, FactoryError> {
    let dist = artifact_path(id, "lookup", "installer-oci")
        .parent()
        .map(FsPath::to_path_buf)
        .ok_or_else(|| FactoryError::internal("factory artifacts have no parent".into()))?;
    let mut entries = tokio::fs::read_dir(dist)
        .await
        .map_err(|error| FactoryError::internal(format!("read installer cache: {error}")))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| FactoryError::internal(format!("read installer cache entry: {error}")))?
    {
        let filename = entry.file_name();
        let filename = filename.to_string_lossy();
        if !filename.starts_with(&format!("katana-installer-{id}-")) || !filename.ends_with(".tar")
        {
            continue;
        }
        if builder::verify_factory_artifact(&entry.path())
            .await
            .is_err()
        {
            continue;
        }
        let layout = builder::publish_installer_layout(id, &entry.path())
            .await
            .map_err(|error| FactoryError::internal(error.message))?;
        let blob = tokio::fs::read(layout.join("blobs/sha256").join(hex)).await;
        let _ = tokio::fs::remove_dir_all(layout).await;
        if let Ok(bytes) = blob {
            return Ok(bytes);
        }
    }
    Err(FactoryError::not_found(format!(
        "OCI content sha256:{hex} not found"
    )))
}

fn registry_bytes_response(
    digest: &str,
    media_type: &str,
    bytes: Vec<u8>,
    head_only: bool,
) -> Result<Response, FactoryError> {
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

#[derive(Debug, Clone)]
struct VersionReference {
    version: String,
    channel: Option<String>,
}

async fn resolve_version_reference(reference: &str) -> Result<VersionReference, FactoryError> {
    let reference = reference.trim();
    catalog::validate_version(reference)
        .map_err(|error| FactoryError::bad_request(error.message))?;
    let versions = catalog::versions()
        .await
        .map_err(|error| FactoryError::unavailable(error.message))?;
    if let Some(channel) = release_channels(&versions).into_iter().find(|channel| {
        channel.name == reference || (reference == "latest" && channel.name == "stable")
    }) {
        return Ok(VersionReference {
            version: channel.version,
            channel: Some(channel.name),
        });
    }
    Ok(VersionReference {
        version: reference.to_string(),
        channel: None,
    })
}

async fn latest_stable_version() -> Result<String, FactoryError> {
    let versions = catalog::versions()
        .await
        .map_err(|error| FactoryError::unavailable(error.message))?;
    if let Some(channel) = release_channels(&versions)
        .into_iter()
        .find(|channel| channel.name == "stable")
    {
        return Ok(channel.version);
    }
    versions
        .into_iter()
        .rev()
        .find(|version| !version.contains('-'))
        .ok_or_else(|| FactoryError::not_found("no stable factory version is available".into()))
}

fn release_channels(versions: &[String]) -> Vec<FactoryChannel> {
    let mut channels = configured_release_channels();
    if !channels.iter().any(|channel| channel.name == "stable") {
        if let Some(version) = versions.iter().rev().find(|version| !version.contains('-')) {
            channels.push(FactoryChannel {
                name: "stable".into(),
                version: version.clone(),
            });
        }
    }
    if !channels.iter().any(|channel| channel.name == "latest") {
        if let Some(version) = versions.last() {
            channels.push(FactoryChannel {
                name: "latest".into(),
                version: version.clone(),
            });
        }
    }
    channels.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    channels.dedup_by(|left, right| left.name == right.name);
    channels
}

#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct ChannelStateFile {
    #[serde(default = "channel_state_schema_version")]
    schema_version: String,
    #[serde(default)]
    channels: Vec<FactoryChannel>,
}

fn channel_state_schema_version() -> String {
    "katana.io/factory-channel-state/v1alpha1".to_string()
}

fn channel_state_path() -> Option<PathBuf> {
    std::env::var("KATANA_FACTORY_CHANNELS_FILE")
        .ok()
        .map(|value| PathBuf::from(value.trim()))
        .filter(|path| !path.as_os_str().is_empty())
}

fn channel_audit_path() -> Option<PathBuf> {
    std::env::var("KATANA_FACTORY_CHANNEL_AUDIT_LOG")
        .ok()
        .map(|value| PathBuf::from(value.trim()))
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| {
            channel_state_path().and_then(|path| {
                path.parent()
                    .map(|parent| parent.join("factory-channel-promotions.audit.jsonl"))
            })
        })
}

fn channel_state_mutation_enabled() -> bool {
    std::env::var("KATANA_FACTORY_ENABLE_CHANNEL_MUTATION").as_deref() == Ok("1")
}

fn configured_channel_state() -> Vec<FactoryChannel> {
    let Some(path) = channel_state_path() else {
        return Vec::new();
    };
    let Ok(data) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<ChannelStateFile>(&data)
        .map(|state| state.channels)
        .unwrap_or_default()
}

fn configured_release_channels() -> Vec<FactoryChannel> {
    let mut channels = configured_channel_state();
    if let Ok(value) = std::env::var("KATANA_FACTORY_CHANNELS") {
        channels.extend(
            value
                .split(',')
                .filter_map(|entry| {
                    let (name, version) = entry.split_once('=')?;
                    let name = name.trim();
                    let version = version.trim();
                    if name.is_empty() || version.is_empty() {
                        return None;
                    }
                    Some(FactoryChannel {
                        name: name.to_string(),
                        version: version.to_string(),
                    })
                })
                .filter(|channel| {
                    catalog::validate_version(&channel.name).is_ok()
                        && catalog::validate_version(&channel.version).is_ok()
                }),
        );
    }
    let mut by_name = BTreeMap::new();
    for channel in channels.into_iter().filter(|channel| {
        catalog::validate_version(&channel.name).is_ok()
            && catalog::validate_version(&channel.version).is_ok()
    }) {
        by_name.insert(channel.name.clone(), channel);
    }
    by_name.into_values().collect()
}

async fn commit_channel_promotion_if_requested(
    commit: bool,
    mut response: PromoteReleaseResponse,
) -> Result<PromoteReleaseResponse, FactoryError> {
    if !commit {
        return Ok(response);
    }
    if !channel_state_mutation_enabled() {
        return Err(FactoryError::bad_request(
            "channel mutation requires KATANA_FACTORY_ENABLE_CHANNEL_MUTATION=1".into(),
        ));
    }
    let state_path = channel_state_path().ok_or_else(|| {
        FactoryError::bad_request("channel mutation requires KATANA_FACTORY_CHANNELS_FILE".into())
    })?;
    write_channel_state_transaction(&state_path, &response).await?;
    write_channel_promotion_audit(&response).await?;
    response.committed = true;
    response.promotion_state = "committed";
    response.channel_state_path = Some(state_path.display().to_string());
    response.audit_path = channel_audit_path().map(|path| path.display().to_string());
    Ok(response)
}

async fn write_channel_state_transaction(
    path: &PathBuf,
    promotion: &PromoteReleaseResponse,
) -> Result<(), FactoryError> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            FactoryError::internal(format!("create channel state dir: {error}"))
        })?;
    }
    let mut by_name: BTreeMap<String, FactoryChannel> = configured_release_channels()
        .into_iter()
        .map(|channel| (channel.name.clone(), channel))
        .collect();
    by_name.insert(
        promotion.channel.clone(),
        FactoryChannel {
            name: promotion.channel.clone(),
            version: promotion.version.clone(),
        },
    );
    let state = ChannelStateFile {
        schema_version: channel_state_schema_version(),
        channels: by_name.into_values().collect(),
    };
    let data = serde_json::to_vec_pretty(&state)
        .map_err(|error| FactoryError::internal(format!("serialize channel state: {error}")))?;
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("channels.json"),
        std::process::id()
    ));
    tokio::fs::write(&tmp, data)
        .await
        .map_err(|error| FactoryError::internal(format!("write channel state tmp: {error}")))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|error| FactoryError::internal(format!("commit channel state: {error}")))?;
    Ok(())
}

async fn write_channel_promotion_audit(
    promotion: &PromoteReleaseResponse,
) -> Result<(), FactoryError> {
    let Some(path) = channel_audit_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            FactoryError::internal(format!("create channel audit dir: {error}"))
        })?;
    }
    let event = serde_json::json!({
        "schema_version": "katana.io/factory-channel-promotion-audit/v1alpha1",
        "committed_at_unix": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default(),
        "transaction_id": promotion.transaction_id,
        "channel": promotion.channel,
        "version": promotion.version,
        "schematic_id": promotion.schematic_id,
        "artifact_matrix_digest": promotion.artifact_matrix_digest,
        "manifest_digest": promotion.manifest_digest,
        "source_integrity": promotion.source_integrity,
    });
    let mut line = serde_json::to_vec(&event)
        .map_err(|error| FactoryError::internal(format!("serialize channel audit: {error}")))?;
    line.push(b'\n');
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .map_err(|error| FactoryError::internal(format!("open channel audit log: {error}")))?;
    file.write_all(&line)
        .await
        .map_err(|error| FactoryError::internal(format!("write channel audit log: {error}")))?;
    Ok(())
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

fn json_sha256<T: serde::Serialize>(value: &T) -> Result<String, FactoryError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| FactoryError::internal(format!("serialize JSON digest input: {error}")))?;
    Ok(format!("sha256:{}", hex_sha256(&bytes)))
}

async fn file_sha256(path: &FsPath) -> Result<String, FactoryError> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| FactoryError::internal(format!("read artifact for digest: {error}")))?;
    Ok(format!("sha256:{}", hex_sha256(&bytes)))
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
        | "initramfs" | "initrd" | "initramfs-xz" | "raw-xz" | "raw-tar-gz" | "secureboot-iso"
        | "secureboot-uki" => Ok(()),
        _ => Err(FactoryError::bad_request(format!(
            "unsupported image format {format}"
        ))),
    }
}

fn validate_schematic(schematic: &Schematic) -> Result<(), FactoryError> {
    if !matches!(schematic.architecture.as_str(), "amd64" | "arm64") {
        return Err(FactoryError::bad_request(format!(
            "unsupported schematic architecture {}; supported architectures: amd64, arm64",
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

fn canonicalize_schematic(schematic: &mut Schematic) {
    schematic.base_version = schematic.base_version.trim().to_string();
    schematic.architecture = schematic.architecture.trim().to_ascii_lowercase();
    schematic.platform = schematic.platform.trim().to_ascii_lowercase();
    schematic
        .customization
        .system_extensions
        .retain(|extension| !extension.trim().is_empty());
    for extension in &mut schematic.customization.system_extensions {
        *extension = extension.trim().to_string();
    }
    schematic.customization.system_extensions.sort_unstable();
    schematic.customization.system_extensions.dedup();
    schematic
        .customization
        .kernel_args
        .retain(|argument| !argument.trim().is_empty());
    for argument in &mut schematic.customization.kernel_args {
        *argument = argument.trim().to_string();
    }
    if let Some(machine_config) = schematic.machine_config.as_mut() {
        *machine_config = machine_config.trim().to_string();
        if machine_config.is_empty() {
            schematic.machine_config = None;
        }
    }
    if let Some(oci_src) = schematic.oci_src.as_mut() {
        *oci_src = oci_src.trim().to_string();
        if oci_src.is_empty() {
            schematic.oci_src = None;
        }
    }
}

fn schematic_id(schematic: &Schematic) -> Result<String, FactoryError> {
    let mut canonical = schematic.clone();
    canonicalize_schematic(&mut canonical);
    canonical.base_version.clear();
    let payload = serde_json::to_vec(&canonical)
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

fn installer_image_ref(id: &str, version: &str, platform: &str) -> String {
    let host =
        std::env::var("KATANA_FACTORY_REGISTRY_HOST").unwrap_or_else(|_| "localhost:8080".into());
    format!("{host}/{platform}-installer/{id}:{version}")
}

fn schematic_contract(id: &str, schematic: &Schematic) -> SchematicContract {
    let version = default_version(schematic).to_string();
    let platform = schematic.platform.clone();
    let architecture = schematic.architecture.clone();
    let installer_image = installer_image_ref(id, &version, &platform);
    let image_base = format!("/image/{id}/{version}");
    let pxe_script = format!("/pxe/{id}/{version}/{platform}-{architecture}");
    let artifacts = [
        ("manifest", "manifest.json".to_string()),
        ("iso", format!("{platform}-{architecture}.iso")),
        ("uki", format!("{platform}-{architecture}-uki.efi")),
        ("pxe", format!("{platform}-{architecture}-pxe.tar")),
        ("raw-xz", format!("{platform}-{architecture}.raw.xz")),
        (
            "installer-oci",
            format!("{platform}-installer-{architecture}.tar"),
        ),
        ("kernel", format!("kernel-{architecture}")),
        ("initramfs-xz", format!("initramfs-{architecture}.xz")),
    ]
    .into_iter()
    .map(|(format, path)| ArtifactEndpoint {
        format,
        url: format!("{image_base}/{path}"),
        path,
    })
    .collect();
    SchematicContract {
        schema_version: "katana.io/factory-schematic-contract/v1alpha1",
        id: id.to_string(),
        default_version: version,
        architecture,
        platform,
        boot_model: schematic.boot_model,
        installer_image,
        pxe_script,
        artifacts,
    }
}

fn boot_assets_manifest(
    id: &str,
    version: &str,
    channel: Option<String>,
    schematic: &Schematic,
) -> BootAssetsManifest {
    let mut contract_schematic = schematic.clone();
    contract_schematic.base_version = version.to_string();
    let contract = schematic_contract(id, &contract_schematic);
    BootAssetsManifest {
        schema_version: "katana.io/factory-boot-assets/v1alpha1",
        schematic_id: id.to_string(),
        version: version.to_string(),
        channel,
        architecture: contract.architecture,
        platform: contract.platform,
        boot_model: contract.boot_model,
        installer_image: contract.installer_image,
        cmdline: kernel_cmdline(schematic).trim().to_string(),
        pxe_script: contract.pxe_script,
        artifacts: contract.artifacts,
    }
}

fn default_version(schematic: &Schematic) -> &str {
    if schematic.base_version.trim().is_empty() {
        "latest"
    } else {
        schematic.base_version.trim()
    }
}

fn required_default_version(schematic: &Schematic) -> Result<String, FactoryError> {
    let version = default_version(schematic);
    if version == "latest" {
        return Err(FactoryError::bad_request(
            "version is required for version-independent schematics".into(),
        ));
    }
    Ok(version.to_string())
}

fn schematic_dir() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("KATANA_FACTORY_SCHEMATIC_STORE_DIR") {
        if !path.trim().is_empty() {
            return std::path::PathBuf::from(path);
        }
    }
    workspace_root().join("build/_factory/schematics")
}

fn artifact_path(id: &str, version: &str, format: &str) -> std::path::PathBuf {
    let version = version.replace(['/', ':'], "_");
    let filename = match format {
        "iso" => format!("katana-custom-{id}-{version}.iso"),
        "uki" => format!("katana-custom-{id}-{version}.efi"),
        "pxe" => format!("katana-custom-{id}-{version}-pxe.tar"),
        "raw" | "raw-disk" => format!("katana-custom-{id}-{version}.img"),
        "installer" | "installer-oci" => format!("katana-installer-{id}-{version}.tar"),
        "kernel" => format!("katana-custom-{id}-{version}-vmlinuz"),
        "initramfs" | "initrd" => format!("katana-custom-{id}-{version}.initrd"),
        "initramfs-xz" => format!("katana-custom-{id}-{version}.initrd.xz"),
        "raw-xz" => format!("katana-custom-{id}-{version}.raw.xz"),
        "raw-tar-gz" => format!("katana-custom-{id}-{version}.raw.tar.gz"),
        "secureboot-iso" => format!("katana-custom-{id}-{version}-secureboot.iso"),
        "secureboot-uki" => format!("katana-custom-{id}-{version}-secureboot.efi"),
        _ => format!("katana-custom-{id}.bin"),
    };
    workspace_root().join("build/dist").join(filename)
}

fn workspace_root() -> PathBuf {
    if let Ok(path) = std::env::var("KATANA_FACTORY_WORKSPACE_ROOT") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(FsPath::parent)
        .map(FsPath::to_path_buf)
        .unwrap_or(manifest)
}

async fn lookup_schematic(state: &AppState, id: &str) -> Result<Schematic, FactoryError> {
    if let Some(schematic) = state.schematics.read().await.get(id).cloned() {
        return Ok(schematic);
    }
    let path = schematic_dir().join(format!("{id}.json"));
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(_) => restore_schematic_from_oci(id, &path).await?,
    };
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
    let path = directory.join(format!("{id}.json"));
    tokio::fs::write(
        &path,
        serde_json::to_vec_pretty(schematic)
            .map_err(|e| FactoryError::internal(format!("serialize schematic: {e}")))?,
    )
    .await
    .map_err(|e| FactoryError::internal(format!("persist schematic: {e}")))?;
    if let Some(store) = oci_store::OciStore::from_env("KATANA_FACTORY_OCI_SCHEMATIC_REPOSITORY") {
        store
            .push(id, &[path])
            .await
            .map_err(|error| FactoryError::internal(error.message))?;
    }
    Ok(())
}

async fn restore_schematic_from_oci(
    id: &str,
    destination: &std::path::Path,
) -> Result<Vec<u8>, FactoryError> {
    let Some(store) = oci_store::OciStore::from_env("KATANA_FACTORY_OCI_SCHEMATIC_REPOSITORY")
    else {
        warn!(schematic_id = %id, "schematic not found");
        return Err(FactoryError::not_found(format!("schematic {id} not found")));
    };
    let directory = tempfile::tempdir().map_err(|error| {
        FactoryError::internal(format!("create schematic restore dir: {error}"))
    })?;
    if !store
        .pull(id, directory.path())
        .await
        .map_err(|error| FactoryError::internal(error.message))?
    {
        return Err(FactoryError::not_found(format!("schematic {id} not found")));
    }
    let source = directory.path().join(format!("{id}.json"));
    let bytes = tokio::fs::read(&source)
        .await
        .map_err(|error| FactoryError::internal(format!("read restored schematic: {error}")))?;
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| FactoryError::internal(format!("create schematic cache: {error}")))?;
    }
    tokio::fs::write(destination, &bytes)
        .await
        .map_err(|error| FactoryError::internal(format!("cache restored schematic: {error}")))?;
    Ok(bytes)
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

    #[tokio::test]
    async fn offline_installer_bundle_is_signed_and_verifiable() {
        let dir = tempfile::tempdir().unwrap();
        for filename in [
            katana_common::installer_artifact::KERNEL_FILE,
            katana_common::installer_artifact::INITRD_FILE,
            katana_common::installer_artifact::ROOTFS_FILE,
            katana_common::installer_artifact::VERITY_FILE,
            katana_common::installer_artifact::SYSTEMD_BOOT_FILE,
            katana_common::installer_artifact::UKI_STUB_FILE,
        ] {
            std::fs::write(dir.path().join(filename), filename).unwrap();
        }
        std::fs::write(
            dir.path()
                .join(katana_common::installer_artifact::VERITY_PARAMS_FILE),
            format!("1 1 {} {}\n", "a".repeat(64), "b".repeat(64)),
        )
        .unwrap();
        let signing_key = "42".repeat(32);
        stage_offline_installer(
            dir.path(),
            "schematic",
            "v1.0.0",
            "amd64",
            "metal",
            Vec::new(),
            &signing_key,
        )
        .await
        .unwrap();
        let public_key =
            std::fs::read_to_string(dir.path().join("installer-public-key.hex")).unwrap();
        let manifest =
            katana_common::installer_artifact::verify_payload_dir(dir.path(), public_key.trim())
                .unwrap();
        assert_eq!(manifest.schematic_id, "schematic");
        assert_eq!(manifest.version, "v1.0.0");
    }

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
    fn schematic_id_is_independent_from_release_version() {
        let first = schematic();
        let mut second = first.clone();
        second.base_version = "v9.9.9".into();
        assert_eq!(
            schematic_id(&first).unwrap(),
            schematic_id(&second).unwrap()
        );
    }

    #[test]
    fn schematic_id_canonicalizes_extension_order_and_whitespace() {
        let first = schematic();
        let mut second = first.clone();
        second.architecture = " AMD64 ".into();
        second.platform = " Metal ".into();
        second.customization.system_extensions = vec![
            " katana/network-tools ".into(),
            "katana/network-tools".into(),
            "".into(),
        ];
        second.customization.kernel_args = vec![" console=ttyS0 ".into(), "".into()];
        assert_eq!(
            schematic_id(&first).unwrap(),
            schematic_id(&second).unwrap()
        );
    }

    #[test]
    fn schematic_contract_exposes_versioned_artifact_matrix() {
        let value = schematic();
        let id = schematic_id(&value).unwrap();
        let contract = schematic_contract(&id, &value);
        assert_eq!(
            contract.schema_version,
            "katana.io/factory-schematic-contract/v1alpha1"
        );
        assert_eq!(contract.default_version, "v1.0.0");
        assert_eq!(
            contract.installer_image,
            format!("localhost:8080/metal-installer/{id}:v1.0.0")
        );
        assert!(contract
            .artifacts
            .iter()
            .any(|artifact| artifact.url == format!("/image/{id}/v1.0.0/metal-amd64.iso")));
        assert!(contract
            .artifacts
            .iter()
            .any(|artifact| artifact.url == format!("/image/{id}/v1.0.0/manifest.json")));
        assert_eq!(contract.pxe_script, format!("/pxe/{id}/v1.0.0/metal-amd64"));
    }

    #[test]
    fn boot_assets_manifest_matches_schematic_contract() {
        let mut value = schematic();
        value.customization.kernel_args = vec!["katana.target=metal".into()];
        let id = schematic_id(&value).unwrap();
        let manifest = boot_assets_manifest(&id, "v1.2.3", Some("stable".into()), &value);

        assert_eq!(
            manifest.schema_version,
            "katana.io/factory-boot-assets/v1alpha1"
        );
        assert_eq!(manifest.schematic_id, id);
        assert_eq!(manifest.version, "v1.2.3");
        assert_eq!(manifest.channel.as_deref(), Some("stable"));
        assert_eq!(
            manifest.installer_image,
            format!(
                "localhost:8080/metal-installer/{}:v1.2.3",
                manifest.schematic_id
            )
        );
        assert!(manifest.cmdline.contains("katana.target=metal"));
        assert!(manifest
            .artifacts
            .iter()
            .any(|artifact| artifact.format == "manifest"));
        assert!(manifest
            .artifacts
            .iter()
            .any(|artifact| artifact.url.ends_with("/metal-amd64-uki.efi")));
    }

    #[test]
    fn schematic_validation_accepts_arm64_and_rejects_unknown_architecture() {
        let mut value = schematic();
        value.architecture = "arm64".into();
        assert!(validate_schematic(&value).is_ok());
        value.architecture = "riscv64".into();
        let error = validate_schematic(&value).unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn image_format_validation_matches_catalog_surface() {
        assert!(validate_format("installer-oci").is_ok());
        assert!(artifact_path("abc", "v1.0.0", "installer-oci")
            .ends_with("katana-installer-abc-v1.0.0.tar"));
        assert_eq!(
            validate_format("qcow2").unwrap_err().status,
            StatusCode::BAD_REQUEST
        );
    }
}
