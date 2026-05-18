mod builder;
mod models;
mod registry;

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use models::{BuildImageResponse, CreateSchematicResponse, Schematic};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

type SchematicStore = Arc<RwLock<HashMap<String, Schematic>>>;

#[derive(Clone)]
struct AppState {
    schematics: SchematicStore,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "katana_factory=info,tower_http=info".into()),
        )
        .init();

    let state = AppState {
        schematics: Arc::new(RwLock::new(HashMap::new())),
    };

    let app = Router::new()
        .route("/", get(index))
        .route("/schematics", post(create_schematic))
        .route("/image/:id/:format", get(build_image))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], 8080));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(%addr, "katana image factory listening");

    axum::serve(listener, app).await?;
    Ok(())
}

async fn index() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Katana Factory</title>
  <style>
    :root {
      color-scheme: dark;
      --bg: #080c0d;
      --panel: #101819;
      --panel-2: #142022;
      --text: #d7fff0;
      --muted: #78958b;
      --line: #1f3834;
      --accent: #00e676;
      --accent-2: #38f8b8;
      --danger: #ff5370;
    }

    * {
      box-sizing: border-box;
    }

    body {
      margin: 0;
      min-height: 100vh;
      display: grid;
      place-items: center;
      background:
        linear-gradient(180deg, rgba(0, 230, 118, 0.08), transparent 34rem),
        radial-gradient(circle at 50% 0%, rgba(56, 248, 184, 0.13), transparent 28rem),
        var(--bg);
      color: var(--text);
      font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace;
    }

    main {
      width: min(92vw, 560px);
      padding: 2rem;
      border: 1px solid var(--line);
      border-radius: 8px;
      background: linear-gradient(180deg, rgba(20, 32, 34, 0.96), rgba(10, 16, 17, 0.96));
      box-shadow: 0 24px 80px rgba(0, 0, 0, 0.48), 0 0 40px rgba(0, 230, 118, 0.08);
    }

    .mark {
      color: var(--accent);
      font-size: 0.78rem;
      letter-spacing: 0.14em;
      text-transform: uppercase;
      margin-bottom: 0.85rem;
    }

    h1 {
      margin: 0 0 0.75rem;
      font-size: clamp(2rem, 7vw, 3.5rem);
      line-height: 0.95;
      font-weight: 800;
    }

    p {
      margin: 0 0 1.75rem;
      color: var(--muted);
      line-height: 1.6;
    }

    form {
      display: grid;
      gap: 0.9rem;
    }

    label {
      color: var(--accent-2);
      font-size: 0.86rem;
    }

    input {
      width: 100%;
      min-height: 3.2rem;
      border: 1px solid var(--line);
      border-radius: 6px;
      background: var(--panel);
      color: var(--text);
      padding: 0 1rem;
      font: inherit;
      outline: none;
    }

    input:focus {
      border-color: var(--accent);
      box-shadow: 0 0 0 3px rgba(0, 230, 118, 0.13);
    }

    button {
      min-height: 3.2rem;
      border: 0;
      border-radius: 6px;
      background: var(--accent);
      color: #06100b;
      font: inherit;
      font-weight: 800;
      cursor: pointer;
    }

    button:hover {
      background: var(--accent-2);
    }

    .error {
      min-height: 1.2rem;
      color: var(--danger);
      font-size: 0.84rem;
    }
  </style>
</head>
<body>
  <main>
    <div class="mark">KatanaOS Image Factory</div>
    <h1>Bake ISO</h1>
    <p>Enter a registered schematic ID and download the generated Katana ISO directly from this node.</p>
    <form id="download-form">
      <label for="schematic-id">Image/Schematic ID</label>
      <input id="schematic-id" name="schematic-id" type="text" placeholder="v1.0.0" autocomplete="off" required>
      <button type="submit">Bake &amp; Download ISO</button>
      <div id="error" class="error" aria-live="polite"></div>
    </form>
  </main>
  <script>
    const form = document.getElementById("download-form");
    const input = document.getElementById("schematic-id");
    const error = document.getElementById("error");

    form.addEventListener("submit", (event) => {
      event.preventDefault();
      const id = input.value.trim();
      if (!id) {
        error.textContent = "Enter an image or schematic ID.";
        input.focus();
        return;
      }
      error.textContent = "";
      window.location.href = `/image/${encodeURIComponent(id)}/iso`;
    });
  </script>
</body>
</html>"#,
    )
}

async fn create_schematic(
    State(state): State<AppState>,
    Json(schematic): Json<Schematic>,
) -> Result<Json<CreateSchematicResponse>, FactoryError> {
    let payload = serde_json::to_vec(&schematic)
        .map_err(|e| FactoryError::internal(format!("serialize schematic: {e}")))?;
    let id = hex_sha256(&payload);

    state.schematics.write().await.insert(id.clone(), schematic);

    info!(schematic_id = %id, "schematic registered");
    Ok(Json(CreateSchematicResponse { id }))
}

async fn build_image(
    State(state): State<AppState>,
    Path((id, format)): Path<(String, String)>,
) -> Result<Response, FactoryError> {
    if !is_sha256_hex(&id) {
        return Err(FactoryError::bad_request(format!(
            "schematic id must be a 64-character hex SHA-256 hash: {id}"
        )));
    }

    let schematic = {
        let schematics = state.schematics.read().await;
        match schematics.get(&id) {
            Some(schematic) => schematic.clone(),
            None => {
                warn!(schematic_id = %id, "schematic not found");
                return Err(FactoryError::not_found(format!("schematic {id} not found")));
            }
        }
    };

    info!(
        schematic_id = %id,
        image_format = %format,
        "Building image format {format} for schematic {id}"
    );

    let response = builder::build_image(&id, &format, &schematic)
        .await
        .map_err(|e| FactoryError::internal(e.message))?;

    if response.format == "iso" {
        stream_iso(response).await
    } else {
        Ok((StatusCode::OK, Json(response)).into_response())
    }
}

async fn stream_iso(image: BuildImageResponse) -> Result<Response, FactoryError> {
    let file = tokio::fs::File::open(&image.artifact_path)
        .await
        .map_err(|e| FactoryError::internal(format!("open generated ISO for streaming: {e}")))?;
    let metadata = file
        .metadata()
        .await
        .map_err(|e| FactoryError::internal(format!("stat generated ISO: {e}")))?;
    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-iso9660-image")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"katana-custom.iso\"",
        )
        .header(header::CONTENT_LENGTH, metadata.len().to_string())
        .body(body)
        .map_err(|e| FactoryError::internal(format!("build ISO stream response: {e}")))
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
}

impl IntoResponse for FactoryError {
    fn into_response(self) -> Response {
        (self.status, self.message).into_response()
    }
}
