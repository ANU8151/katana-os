/// EventBus: in-process broadcast channel for typed machine events.
///
/// Published by the MachineService when phase transitions, config applies, and
/// upgrades happen. Consumed by the `Events` RPC handler which streams events
/// to connected clients.
///
/// A ring buffer of the last N events is kept so that new subscribers receive
/// recent history before switching to live streaming.
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;

use ironkata_proto::machine::{
    machine_event::Event, MachineEvent, MachineStatusEvent, PhaseEvent, ServiceStateEvent,
    TaskEvent,
};

const RING_BUFFER_SIZE: usize = 128;
const CHANNEL_CAPACITY: usize = 256;

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<MachineEvent>,
    /// Circular buffer of recent events for late subscribers.
    ring: Arc<RwLock<Vec<MachineEvent>>>,
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self {
            tx,
            ring: Arc::new(RwLock::new(Vec::with_capacity(RING_BUFFER_SIZE))),
        }
    }

    fn publish_inner(&self, event: MachineEvent) {
        // Store in ring buffer (drop oldest if full).
        if let Ok(mut ring) = self.ring.write() {
            if ring.len() >= RING_BUFFER_SIZE {
                ring.remove(0);
            }
            ring.push(event.clone());
        }
        // Broadcast to all live subscribers (ignore SendError if no subscribers).
        let _ = self.tx.send(event);
    }

    pub fn publish_phase(&self, phase: &str, transition: &str) {
        self.publish_inner(MachineEvent {
            event: Some(Event::PhaseEvent(PhaseEvent {
                phase: phase.to_string(),
                transition: transition.to_string(),
                timestamp_ns: now_ns(),
            })),
        });
    }

    pub fn publish_task(&self, task: &str, state: &str, message: &str) {
        self.publish_inner(MachineEvent {
            event: Some(Event::TaskEvent(TaskEvent {
                task: task.to_string(),
                state: state.to_string(),
                message: message.to_string(),
                timestamp_ns: now_ns(),
            })),
        });
    }

    #[allow(dead_code)]
    pub fn publish_service_state(&self, service: &str, state: &str, message: &str) {
        self.publish_inner(MachineEvent {
            event: Some(Event::ServiceStateEvent(ServiceStateEvent {
                service: service.to_string(),
                state: state.to_string(),
                message: message.to_string(),
                timestamp_ns: now_ns(),
            })),
        });
    }

    pub fn publish_status(&self, status: &str, message: &str) {
        self.publish_inner(MachineEvent {
            event: Some(Event::MachineStatusEvent(MachineStatusEvent {
                status: status.to_string(),
                message: message.to_string(),
                timestamp_ns: now_ns(),
            })),
        });
    }

    /// Subscribe for live events. Returns the ring-buffer snapshot and a live receiver.
    pub fn subscribe(&self) -> (Vec<MachineEvent>, broadcast::Receiver<MachineEvent>) {
        let snapshot = self.ring.read().map(|r| r.clone()).unwrap_or_default();
        let rx = self.tx.subscribe();
        (snapshot, rx)
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}
