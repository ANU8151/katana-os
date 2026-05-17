#![no_std]
#![no_main]

use aya_ebpf::{
    helpers::{bpf_get_current_pid_tgid, bpf_ktime_get_ns, bpf_probe_read_user},
    macros::{map, tracepoint},
    maps::RingBuf,
    programs::TracePointContext,
};

const AF_INET: u16 = 2;
const IPPROTO_TCP: u8 = 6;
const IPPROTO_UDP: u8 = 17;
const EVENT_CONNECT: u8 = 1;
const EVENT_UDP_SENDTO: u8 = 2;
const EVENT_DNS_QUERY: u8 = 3;
const RINGBUF_BYTES: u32 = 256 * 1024;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ConnectionEvent {
    pub timestamp_ns: u64,
    pub pid: u32,
    pub tgid: u32,
    pub event_type: u8,
    pub protocol: u8,
    pub family: u16,
    pub dst_port: u16,
    pub _pad: u16,
    pub dst_addr: u32,
    pub payload_len: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrIn {
    family: u16,
    port: u16,
    addr: u32,
    zero: [u8; 8],
}

#[map]
static CONNECTION_EVENTS: RingBuf = RingBuf::with_byte_size(RINGBUF_BYTES, 0);

#[tracepoint(category = "syscalls", name = "sys_enter_connect")]
pub fn trace_connect(ctx: TracePointContext) -> u32 {
    match try_trace_connect(ctx) {
        Ok(_) => 0,
        Err(_) => 0,
    }
}

#[tracepoint(category = "syscalls", name = "sys_enter_sendto")]
pub fn trace_sendto(ctx: TracePointContext) -> u32 {
    match try_trace_sendto(ctx) {
        Ok(_) => 0,
        Err(_) => 0,
    }
}

fn try_trace_connect(ctx: TracePointContext) -> Result<(), i64> {
    let sockaddr_ptr: u64 = unsafe { ctx.read_at(24)? };
    let addrlen: u64 = unsafe { ctx.read_at(32)? };
    if sockaddr_ptr == 0 || addrlen < core::mem::size_of::<SockAddrIn>() as u64 {
        return Ok(());
    }

    let sockaddr = unsafe { bpf_probe_read_user(sockaddr_ptr as *const SockAddrIn)? };
    if sockaddr.family != AF_INET {
        return Ok(());
    }

    emit_event(EVENT_CONNECT, IPPROTO_TCP, &sockaddr, 0)
}

fn try_trace_sendto(ctx: TracePointContext) -> Result<(), i64> {
    let len: u64 = unsafe { ctx.read_at(32)? };
    let sockaddr_ptr: u64 = unsafe { ctx.read_at(48)? };
    let addrlen: u64 = unsafe { ctx.read_at(56)? };
    if sockaddr_ptr == 0 || addrlen < core::mem::size_of::<SockAddrIn>() as u64 {
        return Ok(());
    }

    let sockaddr = unsafe { bpf_probe_read_user(sockaddr_ptr as *const SockAddrIn)? };
    if sockaddr.family != AF_INET {
        return Ok(());
    }

    let dst_port = u16::from_be(sockaddr.port);
    let event_type = if dst_port == 53 {
        EVENT_DNS_QUERY
    } else {
        EVENT_UDP_SENDTO
    };

    emit_event(event_type, IPPROTO_UDP, &sockaddr, len.min(u32::MAX as u64) as u32)
}

fn emit_event(
    event_type: u8,
    protocol: u8,
    sockaddr: &SockAddrIn,
    payload_len: u32,
) -> Result<(), i64> {
    let pid_tgid = bpf_get_current_pid_tgid();
    let event = ConnectionEvent {
        timestamp_ns: unsafe { bpf_ktime_get_ns() },
        pid: pid_tgid as u32,
        tgid: (pid_tgid >> 32) as u32,
        event_type,
        protocol,
        family: sockaddr.family,
        dst_port: u16::from_be(sockaddr.port),
        _pad: 0,
        dst_addr: sockaddr.addr,
        payload_len,
    };

    CONNECTION_EVENTS.output(&event, 0)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
