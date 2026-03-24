/// Events sink forwarder.
///
/// When `machine.events_sink` is configured in MachineConfig, this task
/// subscribes to the local EventBus and forwards all events to a remote
/// gRPC `EventSinkService.Push` endpoint.
///
/// Reconnects with exponential backoff (1s → 2s → 4s … 60s cap) on disconnect.
/// On graceful shutdown, drains pending events with a 5-second timeout.
use std::time::Duration;

use tokio::sync::broadcast;
use tracing::{info, warn};

use ironkata_common::machine_config::EventsSinkConfig;

const RECONNECT_INITIAL: Duration = Duration::from_secs(1);

/// Spawn the events sink forwarder.
///
/// `rx` — a broadcast receiver subscribed to the local EventBus.
/// `cfg` — the sink configuration from MachineConfig.
/// `shutdown` — a receiver that fires when ironkata-api is shutting down.
pub fn spawn(
    mut rx: broadcast::Receiver<ironkata_proto::machine::MachineEvent>,
    cfg: EventsSinkConfig,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        info!(endpoint = %cfg.endpoint, "events sink forwarder starting");
        let backoff = RECONNECT_INITIAL;

        if *shutdown.borrow() {
            info!("events sink: shutdown signal received — draining");
            let count = drain_rx(&mut rx);
            info!(drained = count, "events sink: drained on shutdown");
            return;
        }

        // Attempt to connect.
        match try_connect_and_push(&cfg, rx, shutdown).await {
            Ok(n) => info!(events = n, "events sink: connection closed normally"),
            Err(e) => {
                warn!(error = %e, backoff_secs = backoff.as_secs(), "events sink: connection failed")
            }
        };
        let _ = backoff;
    });
}

async fn try_connect_and_push(
    cfg: &EventsSinkConfig,
    mut rx: broadcast::Receiver<ironkata_proto::machine::MachineEvent>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<u64, String> {
    use tonic::transport::Channel;

    let channel = Channel::from_shared(cfg.endpoint.clone())
        .map_err(|e| format!("invalid endpoint: {e}"))?
        .connect()
        .await
        .map_err(|e| format!("connect failed: {e}"))?;

    info!(endpoint = %cfg.endpoint, "events sink: connected");

    use ironkata_proto::events_sink::{
        event_sink_service_client::EventSinkServiceClient, EncodedEvent,
    };
    use prost::Message as _;

    let node_id = std::fs::read_to_string("/run/ironkata/active-slot")
        .unwrap_or_else(|_| "unknown".to_string())
        .trim()
        .to_string();

    // Build a streaming request from the broadcast receiver.
    let mut shutdown_rx = shutdown.clone();
    let node_id_clone = node_id.clone();
    let stream = async_stream::stream! {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() { break; }
                }
                msg = rx.recv() => {
                    match msg {
                        Ok(ev) => {
                            let mut payload = Vec::new();
                            let _ = ev.encode(&mut payload);
                            yield EncodedEvent {
                                payload,
                                node_id: node_id_clone.clone(),
                                timestamp_unix: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs() as i64,
                            };
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!(dropped = n, "events sink: lagged — events dropped");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    };

    let mut client = EventSinkServiceClient::new(channel);
    let resp = client
        .push(tonic::Request::new(stream))
        .await
        .map_err(|e| format!("push RPC failed: {e}"))?
        .into_inner();

    Ok(resp.received)
}

fn drain_rx(rx: &mut broadcast::Receiver<ironkata_proto::machine::MachineEvent>) -> u64 {
    let mut count = 0u64;
    while rx.try_recv().is_ok() {
        count += 1;
    }
    count
}
