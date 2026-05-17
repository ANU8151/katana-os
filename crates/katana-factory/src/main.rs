mod models;

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use models::{CreateSchematicResponse, Schematic};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tracing::{info, warn};

type SchematicStore = Arc<RwLock<HashMap<String, Schematic>>>;

#[derive(Clone)]
struct AppState {
    schematics: SchematicStore,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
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
        .route("/schematics", post(create_schematic))
        .route("/image/:id/:format", get(build_image))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], 8080));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(%addr, "katana image factory listening");

    axum::serve(listener, app).await?;
    Ok(())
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
    let schematics = state.schematics.read().await;
    if !schematics.contains_key(&id) {
        warn!(schematic_id = %id, "schematic not found");
        return Err(FactoryError::not_found(format!("schematic {id} not found")));
    }

    info!(
        schematic_id = %id,
        image_format = %format,
        "Building image format {format} for schematic {id}"
    );

    Ok((
        StatusCode::OK,
        format!("mock image build complete: schematic={id} format={format}\n"),
    )
        .into_response())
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

#[derive(Debug)]
struct FactoryError {
    status: StatusCode,
    message: String,
}

impl FactoryError {
    fn not_found(message: String) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message,
        }
    }

    fn internal(message: String) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message,
        }
    }
}

impl IntoResponse for FactoryError {
    fn into_response(self) -> Response {
        (self.status, self.message).into_response()
    }
}
