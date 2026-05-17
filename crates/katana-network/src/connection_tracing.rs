use aya::{maps::RingBuf, programs::TracePoint, Ebpf};
use tokio::{io::unix::AsyncFd, task::JoinHandle};
use tracing::{debug, info, warn};

use crate::flight_recorder::{FlightRecorder, RawConnectionEvent};

static EBPF_BYTES: &[u8] =
    aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/katana-network-ebpf"));

pub struct ConnectionTracing {
    _ebpf: Ebpf,
    collector: JoinHandle<()>,
}

impl ConnectionTracing {
    pub fn start(recorder: FlightRecorder) -> anyhow::Result<Option<Self>> {
        if EBPF_BYTES.is_empty() {
            warn!("katana-network eBPF connection tracing bytecode unavailable; continuing without probes");
            return Ok(None);
        }

        let mut ebpf = Ebpf::load(EBPF_BYTES)?;
        attach_tracepoint(&mut ebpf, "trace_connect", "syscalls", "sys_enter_connect")?;
        attach_tracepoint(&mut ebpf, "trace_sendto", "syscalls", "sys_enter_sendto")?;

        let ring_buf = RingBuf::try_from(
            ebpf.take_map("CONNECTION_EVENTS")
                .ok_or_else(|| anyhow::anyhow!("CONNECTION_EVENTS map not found"))?,
        )?;
        let collector = tokio::spawn(collect_events(ring_buf, recorder));

        info!("katana-network eBPF connection tracing probes attached");
        Ok(Some(Self {
            _ebpf: ebpf,
            collector,
        }))
    }
}

impl Drop for ConnectionTracing {
    fn drop(&mut self) {
        self.collector.abort();
    }
}

fn attach_tracepoint(
    ebpf: &mut Ebpf,
    program_name: &str,
    category: &str,
    name: &str,
) -> anyhow::Result<()> {
    let program: &mut TracePoint = ebpf
        .program_mut(program_name)
        .ok_or_else(|| anyhow::anyhow!("{program_name} program not found"))?
        .try_into()?;
    program.load()?;
    program.attach(category, name)?;
    Ok(())
}

async fn collect_events(ring_buf: RingBuf<aya::maps::MapData>, recorder: FlightRecorder) {
    let mut poll = match AsyncFd::new(ring_buf) {
        Ok(poll) => poll,
        Err(error) => {
            warn!(%error, "failed to poll eBPF connection event ring buffer");
            return;
        }
    };

    loop {
        let mut guard = match poll.readable_mut().await {
            Ok(guard) => guard,
            Err(error) => {
                warn!(%error, "connection event ring buffer polling failed");
                return;
            }
        };

        let ring_buf = guard.get_inner_mut();
        while let Some(item) = ring_buf.next() {
            if let Some(raw) = RawConnectionEvent::from_bytes(&item[..]) {
                recorder.push(raw.into());
            } else {
                debug!(bytes = item.len(), "dropped malformed connection event");
            }
        }
        guard.clear_ready();
    }
}
