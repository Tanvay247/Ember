use alloc::vec;
use core::cell::RefCell;
use core::future::poll_fn;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::task::Poll;
use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
#[cfg(feature = "selftest")]
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
#[cfg(feature = "selftest")]
use smoltcp::socket::icmp;
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
#[cfg(feature = "selftest")]
use smoltcp::wire::{Icmpv4Packet, Icmpv4Repr};
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address};
use spin::Mutex;

use crate::config::RuntimeConfig;
use crate::packet_pool::{PacketPool, SlotId, TX_SLOT_SIZE, TX_SLOTS};
#[cfg(feature = "selftest")]
use crate::virtio;
use crate::virtio::{EmberVirtioNet, NET_QUEUE_SIZE};
use crate::{println, time};

static NET_STACK: Mutex<Option<NetStack>> = Mutex::new(None);

static RX_PACKETS: AtomicU64 = AtomicU64::new(0);
static TX_PACKETS: AtomicU64 = AtomicU64::new(0);
static RX_BYTES: AtomicU64 = AtomicU64::new(0);
static TX_BYTES: AtomicU64 = AtomicU64::new(0);
static TX_POOL_FREE: AtomicU64 = AtomicU64::new(TX_SLOTS as u64);
static RX_RING_DEPTH: AtomicU64 = AtomicU64::new(0);
static DEBUG_NET: AtomicBool = AtomicBool::new(false);
static DBG_RX_COUNT: AtomicU64 = AtomicU64::new(0);
static DBG_TX_COUNT: AtomicU64 = AtomicU64::new(0);
static DBG_RX_ERR_COUNT: AtomicU64 = AtomicU64::new(0);
static NET_POLLS: AtomicU64 = AtomicU64::new(0);
static RECV_CALLS: AtomicU64 = AtomicU64::new(0);
static RECV_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static RX_ERRS: AtomicU64 = AtomicU64::new(0);

/// Returns whether runtime networking diagnostics (`ember.debug_net=1`) are enabled.
pub fn debug_enabled() -> bool {
    DEBUG_NET.load(Ordering::Relaxed)
}

/// Snapshot of RX/poll trace counters used by `[CHK-HB]` diagnostics.
pub struct NetDebugStats {
    pub polls: u64,
    pub recv_calls: u64,
    pub recv_attempts: u64,
    pub rx_errs: u64,
}

/// Returns a snapshot of `net::poll` / `Device::receive` trace counters.
pub fn debug_stats() -> NetDebugStats {
    NetDebugStats {
        polls: NET_POLLS.load(Ordering::Relaxed),
        recv_calls: RECV_CALLS.load(Ordering::Relaxed),
        recv_attempts: RECV_ATTEMPTS.load(Ordering::Relaxed),
        rx_errs: RX_ERRS.load(Ordering::Relaxed),
    }
}

/// Returns `true` if the `virtio-net` RX used ring has a completed packet waiting.
pub fn can_recv() -> bool {
    let guard = NET_STACK.lock();
    let Some(stack) = guard.as_ref() else {
        return false;
    };
    let ready = stack.device.state.borrow().raw.poll_receive().is_some();
    ready
}

/// Completes a Linux `TUN_F_CSUM` partial checksum in-place when `VIRTIO_NET_HDR_F_NEEDS_CSUM` is set.
fn complete_virtio_partial_checksum(hdr: &[u8], payload: &mut [u8]) -> bool {
    const VIRTIO_NET_HDR_F_NEEDS_CSUM: u8 = 0x01;
    if hdr.len() < 10 || (hdr[0] & VIRTIO_NET_HDR_F_NEEDS_CSUM) == 0 {
        return false;
    }

    let csum_start = u16::from_le_bytes([hdr[6], hdr[7]]) as usize;
    let csum_offset = u16::from_le_bytes([hdr[8], hdr[9]]) as usize;
    let Some(csum_pos) = csum_start.checked_add(csum_offset) else {
        return false;
    };
    let Some(csum_end) = csum_pos.checked_add(2) else {
        return false;
    };
    if csum_end > payload.len() {
        return false;
    }

    let mut sum: u32 = 0;
    let data = &payload[csum_start..];
    let mut i = 0usize;
    while i + 1 < data.len() {
        sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    let mut folded = !(sum as u16);
    // UDP checksum 0x0000 must be encoded as 0xFFFF per RFC 768.
    let is_ipv4_udp =
        payload.len() > 23 && payload[12] == 0x08 && payload[13] == 0x00 && payload[23] == 17;
    if folded == 0 && is_ipv4_udp {
        folded = 0xFFFF;
    }
    payload[csum_pos..csum_end].copy_from_slice(&folded.to_be_bytes());
    true
}

/// Live zero-copy networking telemetry counters.
pub struct NetStats {
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub tx_pool_free: u64,
    pub tx_pool_capacity: u64,
    pub rx_ring_depth: u64,
}

pub fn stats() -> NetStats {
    NetStats {
        rx_packets: RX_PACKETS.load(Ordering::Relaxed),
        tx_packets: TX_PACKETS.load(Ordering::Relaxed),
        rx_bytes: RX_BYTES.load(Ordering::Relaxed),
        tx_bytes: TX_BYTES.load(Ordering::Relaxed),
        tx_pool_free: TX_POOL_FREE.load(Ordering::Relaxed),
        tx_pool_capacity: TX_SLOTS as u64,
        rx_ring_depth: RX_RING_DEPTH.load(Ordering::Relaxed),
    }
}

struct ZeroCopyNetState {
    raw: EmberVirtioNet,
    pool: PacketPool,
    rx_inflight: [Option<SlotId>; NET_QUEUE_SIZE],
    tx_inflight: [Option<(SlotId, usize)>; NET_QUEUE_SIZE],
    rx_ring_depth: usize,
}

impl ZeroCopyNetState {
    fn new(raw: EmberVirtioNet) -> Self {
        let mut state = Self {
            raw,
            pool: PacketPool::new(),
            rx_inflight: [None; NET_QUEUE_SIZE],
            tx_inflight: [None; NET_QUEUE_SIZE],
            rx_ring_depth: 0,
        };
        state.prepost_rx();
        TX_POOL_FREE.store(state.pool.tx_free_count() as u64, Ordering::Relaxed);
        RX_RING_DEPTH.store(state.rx_ring_depth as u64, Ordering::Relaxed);
        if DEBUG_NET.load(Ordering::Relaxed) {
            let (rx_avail, rx_used, _, _) = crate::virtio::net_ring_indices();
            println!(
                "[CHK-NET-INIT] rx_posted={} can_recv={} rx_avail={} rx_used={}",
                state.rx_ring_depth,
                state.raw.poll_receive().is_some(),
                rx_avail,
                rx_used
            );
            crate::virtio::print_net_debug_init();
        }
        state
    }

    fn prepost_rx(&mut self) {
        while let Some(slot) = self.pool.acquire_rx() {
            let buf = unsafe { self.pool.slot_slice_mut(slot) };
            match unsafe { self.raw.receive_begin(buf) } {
                Ok(token) => {
                    assert!(self.rx_inflight[token as usize].is_none());
                    self.rx_inflight[token as usize] = Some(slot);
                    self.rx_ring_depth += 1;
                }
                Err(virtio_drivers::Error::QueueFull) => {
                    self.pool.release_rx(slot);
                    break;
                }
                Err(err) => panic!("virtio-net prepost RX failed: {:?}", err),
            }
        }
    }

    fn post_rx_slot(&mut self, slot: SlotId) {
        let buf = unsafe { self.pool.slot_slice_mut(slot) };
        let token = unsafe { self.raw.receive_begin(buf) }
            .expect("virtio-net RX ring full when recycling slot");
        assert!(self.rx_inflight[token as usize].is_none());
        self.rx_inflight[token as usize] = Some(slot);
        self.rx_ring_depth += 1;
        RX_RING_DEPTH.store(self.rx_ring_depth as u64, Ordering::Relaxed);
    }

    /// Reclaims all completed TX descriptors in a batch and returns their DMA slots to `pool`.
    fn reclaim_tx(&mut self) {
        while let Some(token) = self.raw.poll_transmit() {
            let (slot, tx_len) = self.tx_inflight[token as usize]
                .take()
                .expect("completed TX token missing from tx_inflight");
            let buf = unsafe { self.pool.slot_slice(slot) };
            let _ = unsafe { self.raw.transmit_complete(token, &buf[..tx_len]) }
                .expect("virtio-net transmit_complete failed");
            self.pool.release_tx(slot);
        }
        TX_POOL_FREE.store(self.pool.tx_free_count() as u64, Ordering::Relaxed);
    }
}

/// Zero-copy batched `smoltcp::phy::Device` backed by `VirtIONetRaw` and `PacketPool`.
pub struct ZeroCopyNetDriver {
    state: RefCell<ZeroCopyNetState>,
}

impl ZeroCopyNetDriver {
    pub fn new(raw: EmberVirtioNet) -> Self {
        Self {
            state: RefCell::new(ZeroCopyNetState::new(raw)),
        }
    }
}

pub struct ZeroCopyRxToken<'a> {
    state: &'a RefCell<ZeroCopyNetState>,
    slot: SlotId,
    pkt_ptr: NonNull<u8>,
    pkt_len: usize,
}

pub struct ZeroCopyTxToken<'a> {
    state: &'a RefCell<ZeroCopyNetState>,
}

impl RxToken for ZeroCopyRxToken<'_> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        // Pass the pinned DMA payload slice directly to `smoltcp` without holding `RefCell`
        // so `smoltcp` can synchronously invoke `TxToken::consume` inside `f` (ARP/ICMP).
        let payload = unsafe { core::slice::from_raw_parts(self.pkt_ptr.as_ptr(), self.pkt_len) };
        let result = f(payload);

        // Immediately re-post the exact same DMA slot back to the RX virtqueue.
        self.state.borrow_mut().post_rx_slot(self.slot);
        result
    }
}

impl TxToken for ZeroCopyTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut state_guard = self.state.borrow_mut();
        let state = &mut *state_guard;
        state.reclaim_tx();

        let slot = loop {
            if let Some(s) = state.pool.acquire_tx() {
                break s;
            }
            core::hint::spin_loop();
            state.reclaim_tx();
        };

        let hdr_len = {
            let buf = unsafe { state.pool.slot_slice_mut(slot) };
            let hdr_len = state
                .raw
                .fill_buffer_header(buf)
                .expect("TX DMA slot too small for virtio net header");
            assert!(
                hdr_len + len <= TX_SLOT_SIZE,
                "TX packet ({} + {}B) exceeds DMA slot size {}",
                hdr_len,
                len,
                TX_SLOT_SIZE
            );
            hdr_len
        };

        let result = {
            let buf = unsafe { state.pool.slot_slice_mut(slot) };
            f(&mut buf[hdr_len..hdr_len + len])
        };

        let tx_len = hdr_len + len;
        let buf_ptr = state.pool.slot_ptr(slot);
        let token = loop {
            let tx_slice = unsafe { core::slice::from_raw_parts(buf_ptr, tx_len) };
            match unsafe { state.raw.transmit_begin(tx_slice) } {
                Ok(tok) => break tok,
                Err(virtio_drivers::Error::QueueFull) => {
                    state.reclaim_tx();
                    core::hint::spin_loop();
                }
                Err(err) => {
                    if DEBUG_NET.load(Ordering::Relaxed) {
                        let ethertype = if len >= 14 {
                            let frame = unsafe {
                                core::slice::from_raw_parts(buf_ptr.add(hdr_len), len)
                            };
                            u16::from_be_bytes([frame[12], frame[13]])
                        } else {
                            0
                        };
                        let n = DBG_TX_COUNT.fetch_add(1, Ordering::Relaxed);
                        if n < 8 {
                            println!(
                                "[CHK-TX] #{} hdr_len={} pkt_len={} ethertype={:#06x} ok=false",
                                n + 1,
                                hdr_len,
                                len,
                                ethertype
                            );
                        }
                    }
                    panic!("virtio-net transmit_begin failed: {:?}", err);
                }
            }
        };

        if DEBUG_NET.load(Ordering::Relaxed) {
            let n = DBG_TX_COUNT.fetch_add(1, Ordering::Relaxed);
            if n < 8 {
                let ethertype = if len >= 14 {
                    let frame = unsafe { core::slice::from_raw_parts(buf_ptr.add(hdr_len), len) };
                    u16::from_be_bytes([frame[12], frame[13]])
                } else {
                    0
                };
                println!(
                    "[CHK-TX] #{} hdr_len={} pkt_len={} ethertype={:#06x} ok=true",
                    n + 1,
                    hdr_len,
                    len,
                    ethertype
                );
            }
        }

        assert!(state.tx_inflight[token as usize].is_none());
        state.tx_inflight[token as usize] = Some((slot, tx_len));

        TX_PACKETS.fetch_add(1, Ordering::Relaxed);
        TX_BYTES.fetch_add(len as u64, Ordering::Relaxed);
        TX_POOL_FREE.store(state.pool.tx_free_count() as u64, Ordering::Relaxed);

        result
    }
}

impl Device for ZeroCopyNetDriver {
    type RxToken<'a>
        = ZeroCopyRxToken<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = ZeroCopyTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let debug = DEBUG_NET.load(Ordering::Relaxed);
        if debug {
            RECV_CALLS.fetch_add(1, Ordering::Relaxed);
        }
        let mut state_guard = self.state.borrow_mut();
        let state = &mut *state_guard;
        state.reclaim_tx();

        let token = state.raw.poll_receive()?;
        if debug {
            RECV_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        }
        let slot = state.rx_inflight[token as usize]
            .take()
            .expect("completed RX token missing from rx_inflight");

        let recv_res = {
            let buf = unsafe { state.pool.slot_slice_mut(slot) };
            match unsafe { state.raw.receive_complete(token, buf) } {
                Ok((hdr_len, pkt_len)) => {
                    let (hdr, rest) = buf.split_at_mut(hdr_len);
                    let payload = &mut rest[..pkt_len];
                    let csum_fixed = complete_virtio_partial_checksum(hdr, payload);
                    let flags = hdr.first().copied().unwrap_or(0);
                    let csum = if hdr.len() >= 10 {
                        (
                            u16::from_le_bytes([hdr[6], hdr[7]]),
                            u16::from_le_bytes([hdr[8], hdr[9]]),
                        )
                    } else {
                        (0, 0)
                    };
                    let ethertype = if payload.len() >= 14 {
                        u16::from_be_bytes([payload[12], payload[13]])
                    } else {
                        0
                    };
                    Ok((hdr_len, pkt_len, csum_fixed, flags, csum, ethertype))
                }
                Err(err) => Err(err),
            }
        };

        let (hdr_len, pkt_len, csum_fixed, dbg_hdr_flags, dbg_csum, dbg_ethertype) = match recv_res
        {
            Ok(tuple) => tuple,
            Err(err) => {
                if debug {
                    RX_ERRS.fetch_add(1, Ordering::Relaxed);
                    let err_n = DBG_RX_ERR_COUNT.fetch_add(1, Ordering::Relaxed);
                    if err_n < 8 {
                        println!("[CHK-RX-ERR] token={} err={:?}", token, err);
                    }
                    state.rx_inflight[token as usize] = Some(slot);
                    return None;
                }
                panic!("virtio-net receive_complete failed: {:?}", err);
            }
        };

        state.rx_ring_depth -= 1;
        RX_RING_DEPTH.store(state.rx_ring_depth as u64, Ordering::Relaxed);

        if debug {
            let n = DBG_RX_COUNT.fetch_add(1, Ordering::Relaxed);
            if n < 8 {
                println!(
                    "[CHK-RX] #{} hdr_len={} pkt_len={} hdr_flags={:#x} csum=({},{}) ethertype={:#06x} csum_fixed={}",
                    n + 1,
                    hdr_len,
                    pkt_len,
                    dbg_hdr_flags,
                    dbg_csum.0,
                    dbg_csum.1,
                    dbg_ethertype,
                    csum_fixed
                );
            }
        }

        let pkt_ptr = unsafe { NonNull::new_unchecked(state.pool.slot_ptr(slot).add(hdr_len)) };

        RX_PACKETS.fetch_add(1, Ordering::Relaxed);
        RX_BYTES.fetch_add(pkt_len as u64, Ordering::Relaxed);

        drop(state_guard);

        Some((
            ZeroCopyRxToken {
                state: &self.state,
                slot,
                pkt_ptr,
                pkt_len,
            },
            ZeroCopyTxToken { state: &self.state },
        ))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        let mut state_guard = self.state.borrow_mut();
        let state = &mut *state_guard;
        state.reclaim_tx();
        if state.pool.tx_free_count() > 0 {
            Some(ZeroCopyTxToken { state: &self.state })
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1500;
        caps.max_burst_size = Some(16);
        caps
    }
}

/// Shared network stack holding the zero-copy VirtIO driver, IPv4 interface, and socket table.
pub struct NetStack {
    device: ZeroCopyNetDriver,
    iface: Interface,
    sockets: SocketSet<'static>,
}

fn create_interface(device: &mut ZeroCopyNetDriver, mac: [u8; 6], cfg: &RuntimeConfig) -> Interface {
    let hw_addr = HardwareAddress::Ethernet(EthernetAddress(mac));
    let config = Config::new(hw_addr);
    let mut iface = Interface::new(config, device, time::smoltcp_now());
    iface.update_ip_addrs(|addrs| {
        addrs
            .push(IpCidr::new(
                IpAddress::v4(cfg.ipv4[0], cfg.ipv4[1], cfg.ipv4[2], cfg.ipv4[3]),
                cfg.prefix_len,
            ))
            .expect("failed to configure IPv4 CIDR");
    });
    iface
        .routes_mut()
        .add_default_ipv4_route(Ipv4Address::new(
            cfg.gateway[0],
            cfg.gateway[1],
            cfg.gateway[2],
            cfg.gateway[3],
        ))
        .expect("failed to add default IPv4 route");
    iface
}

/// Initializes `ZeroCopyNetDriver` and promotes the live network stack into `NET_STACK`,
/// preserving the already-posted 32 DMA RX ring descriptors with zero re-allocation.
pub fn init_stack(virtio_net: EmberVirtioNet, cfg: &RuntimeConfig) {
    DEBUG_NET.store(cfg.debug_net, Ordering::Release);
    DBG_RX_COUNT.store(0, Ordering::Relaxed);
    DBG_TX_COUNT.store(0, Ordering::Relaxed);
    DBG_RX_ERR_COUNT.store(0, Ordering::Relaxed);
    NET_POLLS.store(0, Ordering::Relaxed);
    RECV_CALLS.store(0, Ordering::Relaxed);
    RECV_ATTEMPTS.store(0, Ordering::Relaxed);
    RX_ERRS.store(0, Ordering::Relaxed);

    let mac = virtio_net.mac_address();
    let mut device = ZeroCopyNetDriver::new(virtio_net);
    let iface = create_interface(&mut device, mac, cfg);
    let sockets = SocketSet::new(vec![]);

    println!(
        "[NET] Interface up: ip={}.{}.{}.{}/{} gw={}.{}.{}.{} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        cfg.ipv4[0],
        cfg.ipv4[1],
        cfg.ipv4[2],
        cfg.ipv4[3],
        cfg.prefix_len,
        cfg.gateway[0],
        cfg.gateway[1],
        cfg.gateway[2],
        cfg.gateway[3],
        mac[0],
        mac[1],
        mac[2],
        mac[3],
        mac[4],
        mac[5]
    );

    *NET_STACK.lock() = Some(NetStack {
        device,
        iface,
        sockets,
    });
}

/// Runs the ICMP ping self-test on the initialized `NET_STACK` and verifies zero DMA bounce copies.
#[cfg(feature = "selftest")]
pub fn run_ping_test(cfg: &RuntimeConfig) {
    const ECHO_IDENT: u16 = 0x22b;
    const PING_PAYLOAD: &[u8] = b"ember-ping";

    let mut guard = NET_STACK.lock();
    let stack = guard.as_mut().expect("NET_STACK not initialized");

    let rx_buf = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 8], vec![0; 512]);
    let tx_buf = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 8], vec![0; 512]);
    let mut icmp_socket = icmp::Socket::new(rx_buf, tx_buf);
    icmp_socket
        .bind(icmp::Endpoint::Ident(ECHO_IDENT))
        .expect("failed to bind ICMP socket");

    let icmp_handle = stack.sockets.add(icmp_socket);
    let gateway_ip = IpAddress::v4(
        cfg.gateway[0],
        cfg.gateway[1],
        cfg.gateway[2],
        cfg.gateway[3],
    );
    let mut replies_received = 0u16;

    for seq in 1u16..=3 {
        let echo_repr = Icmpv4Repr::EchoRequest {
            ident: ECHO_IDENT,
            seq_no: seq,
            data: PING_PAYLOAD,
        };
        let mut pkt_bytes = vec![0u8; echo_repr.buffer_len()];
        let mut icmp_pkt = Icmpv4Packet::new_unchecked(&mut pkt_bytes);
        echo_repr.emit(&mut icmp_pkt, &ChecksumCapabilities::default());

        {
            let sock = stack.sockets.get_mut::<icmp::Socket>(icmp_handle);
            sock.send_slice(&pkt_bytes, gateway_ip)
                .expect("failed to enqueue ICMP echo request");
        }

        let mut got_reply = false;
        for _ in 0..500_000 {
            stack
                .iface
                .poll(time::smoltcp_now(), &mut stack.device, &mut stack.sockets);

            let sock = stack.sockets.get_mut::<icmp::Socket>(icmp_handle);
            if sock.can_recv() {
                if let Ok((data, from)) = sock.recv() {
                    if let Ok(reply_pkt) = Icmpv4Packet::new_checked(data) {
                        if let Ok(Icmpv4Repr::EchoReply {
                            ident,
                            seq_no,
                            data: reply_data,
                        }) = Icmpv4Repr::parse(&reply_pkt, &ChecksumCapabilities::default())
                        {
                            if ident == ECHO_IDENT && seq_no == seq && reply_data == PING_PAYLOAD {
                                println!(
                                    "[NET] ICMP echo reply from {}: seq={} bytes={} (OK)",
                                    from,
                                    seq_no,
                                    reply_data.len()
                                );
                                replies_received += 1;
                                got_reply = true;
                                break;
                            }
                        }
                    }
                }
            }

            core::hint::spin_loop();
        }

        assert!(got_reply, "timed out waiting for ICMP echo reply seq={}", seq);
    }

    assert_eq!(replies_received, 3);
    let (zc_shares, bounce_copies) = virtio::dma_stats();
    assert_eq!(bounce_copies, 0, "unexpected DMA bounce copies during ping");
    println!(
        "[NET] Phase 2/4 zero-copy ping test passed (3/3 replies, dma_zero_copy_shares={}, dma_bounce_copies={})",
        zc_shares, bounce_copies
    );

    stack.sockets.remove(icmp_handle);
}

/// Polls the `smoltcp` interface once, returning `true` if network activity occurred.
pub fn poll() -> bool {
    if DEBUG_NET.load(Ordering::Relaxed) {
        NET_POLLS.fetch_add(1, Ordering::Relaxed);
    }
    let had_irq = crate::interrupts::take_net_irq_pending();
    let mut guard = NET_STACK.lock();
    let Some(stack) = guard.as_mut() else {
        return had_irq;
    };
    let res = stack
        .iface
        .poll(time::smoltcp_now(), &mut stack.device, &mut stack.sockets);
    had_irq || res != PollResult::None
}

/// Returns the delay until `smoltcp` next expects a protocol timeout or timer poll.
pub fn poll_delay_us() -> Option<u64> {
    let mut guard = NET_STACK.lock();
    let stack = guard.as_mut()?;
    stack
        .iface
        .poll_delay(time::smoltcp_now(), &stack.sockets)
        .map(|d| d.total_micros())
}

/// Allocates a new `tcp::Socket` with the requested RX/TX capacities and registers it.
pub fn add_tcp_socket(rx_capacity: usize, tx_capacity: usize) -> SocketHandle {
    let rx_buffer = tcp::SocketBuffer::new(vec![0; rx_capacity]);
    let tx_buffer = tcp::SocketBuffer::new(vec![0; tx_capacity]);
    let socket = tcp::Socket::new(rx_buffer, tx_buffer);

    let mut guard = NET_STACK.lock();
    let stack = guard.as_mut().expect("NET_STACK not initialized");
    stack.sockets.add(socket)
}

fn with_socket<R>(handle: SocketHandle, f: impl FnOnce(&mut tcp::Socket<'static>) -> R) -> R {
    let mut guard = NET_STACK.lock();
    let stack = guard.as_mut().expect("NET_STACK not initialized");
    let socket = stack.sockets.get_mut::<tcp::Socket<'static>>(handle);
    f(socket)
}

/// Waker-driven async TCP socket wrapper backed by `NET_STACK`.
pub struct AsyncTcpSocket {
    handle: SocketHandle,
}

impl AsyncTcpSocket {
    pub fn new(rx_capacity: usize, tx_capacity: usize) -> Self {
        Self {
            handle: add_tcp_socket(rx_capacity, tx_capacity),
        }
    }

    /// Ensures this socket is listening on `port`, returning `true` if a connection is active.
    pub fn poll_accept(&self, port: u16, waker: &core::task::Waker) -> bool {
        with_socket(self.handle, |socket| match socket.state() {
            tcp::State::Closed | tcp::State::TimeWait => {
                if socket.state() == tcp::State::TimeWait {
                    socket.abort();
                }
                socket.listen(port).expect("tcp listen failed");
                socket.register_recv_waker(waker);
                false
            }
            tcp::State::Listen | tcp::State::SynReceived => {
                socket.register_recv_waker(waker);
                false
            }
            _ => true,
        })
    }

    /// Listens on `port` and resolves once a client connection reaches an active/readable state.
    #[allow(dead_code)]
    pub async fn accept(&self, port: u16) {
        poll_fn(|cx| {
            if self.poll_accept(port, cx.waker()) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    /// Reads available bytes into `buf`, returning `0` on EOF.
    pub async fn read(&self, buf: &mut [u8]) -> usize {
        poll_fn(|cx| {
            with_socket(self.handle, |socket| {
                if socket.can_recv() {
                    let n = socket.recv_slice(buf).expect("tcp recv_slice failed");
                    Poll::Ready(n)
                } else if !socket.may_recv() {
                    Poll::Ready(0)
                } else {
                    socket.register_recv_waker(cx.waker());
                    Poll::Pending
                }
            })
        })
        .await
    }

    /// Queues all bytes in `data` onto the TCP transmit buffer.
    pub async fn write_all(&self, mut data: &[u8]) -> Result<(), &'static str> {
        while !data.is_empty() {
            let written = poll_fn(|cx| {
                with_socket(self.handle, |socket| {
                    if !socket.may_send() {
                        return Poll::Ready(Err("tcp socket closed before write completed"));
                    }
                    if socket.can_send() {
                        let n = socket.send_slice(data).expect("tcp send_slice failed");
                        Poll::Ready(Ok(n))
                    } else {
                        socket.register_send_waker(cx.waker());
                        Poll::Pending
                    }
                })
            })
            .await?;

            data = &data[written..];
        }
        Ok(())
    }

    /// Flushes queued TX data, sends FIN, waits briefly for peer ACK, and resets to `Closed`.
    pub async fn flush_and_close(&self) {
        const CLOSE_TIMEOUT_MS: u64 = 200;

        let flush_deadline_us = time::now_us().saturating_add(CLOSE_TIMEOUT_MS * 1000);
        poll_fn(|cx| {
            with_socket(self.handle, |socket| {
                if socket.send_queue() == 0 || !socket.may_send() {
                    Poll::Ready(())
                } else if time::now_us() >= flush_deadline_us {
                    Poll::Ready(())
                } else {
                    socket.register_send_waker(cx.waker());
                    time::register_timer(flush_deadline_us, cx.waker().clone());
                    Poll::Pending
                }
            })
        })
        .await;

        with_socket(self.handle, |socket| {
            socket.close();
        });

        let close_deadline_us = time::now_us().saturating_add(CLOSE_TIMEOUT_MS * 1000);
        poll_fn(|cx| {
            with_socket(self.handle, |socket| match socket.state() {
                tcp::State::Closed => Poll::Ready(()),
                tcp::State::TimeWait => {
                    socket.abort();
                    Poll::Ready(())
                }
                _ if time::now_us() >= close_deadline_us => {
                    println!("[TCP] close timeout in state {:?}", socket.state());
                    socket.abort();
                    Poll::Ready(())
                }
                _ => {
                    socket.register_recv_waker(cx.waker());
                    time::register_timer(close_deadline_us, cx.waker().clone());
                    Poll::Pending
                }
            })
        })
        .await;
    }
}
