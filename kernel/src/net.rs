use alloc::vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU64, Ordering};
use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::icmp;
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, HardwareAddress, Icmpv4Packet, Icmpv4Repr, IpAddress, IpCidr, Ipv4Address,
};
use virtio_drivers::device::net::RxBuffer;

use crate::println;
use crate::virtio::EmberVirtioNet;

static TSC_BASELINE: AtomicU64 = AtomicU64::new(0);

/// Records the initial TSC baseline for monotonic network timestamps.
fn init_clock() {
    let tsc = unsafe { core::arch::x86_64::_rdtsc() };
    TSC_BASELINE.store(tsc, Ordering::Relaxed);
}

/// Returns a monotonic `smoltcp` timestamp derived from `_rdtsc()`.
pub fn now() -> Instant {
    let start = TSC_BASELINE.load(Ordering::Relaxed);
    let current = unsafe { core::arch::x86_64::_rdtsc() };
    let delta = current.saturating_sub(start);
    // Conservative microsecond scaling for QEMU TCG monotonic ARP/ICMP timers.
    Instant::from_micros((delta / 1000) as i64)
}

/// `smoltcp::phy::Device` adapter around `virtio_drivers::device::net::VirtIONet`.
pub struct VirtioNetDevice {
    dev: RefCell<EmberVirtioNet>,
}

impl VirtioNetDevice {
    pub fn new(net: EmberVirtioNet) -> Self {
        Self {
            dev: RefCell::new(net),
        }
    }
}

pub struct VirtioRxToken<'a> {
    dev: &'a RefCell<EmberVirtioNet>,
    rx_buf: RxBuffer,
}

pub struct VirtioTxToken<'a> {
    dev: &'a RefCell<EmberVirtioNet>,
}

impl RxToken for VirtioRxToken<'_> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        // Pass the packet slice before borrowing `dev` so `smoltcp` can call `TxToken::consume`
        // inside `f` (e.g., auto-replying to ARP/ICMP) without a RefCell borrow conflict.
        let result = f(self.rx_buf.packet());
        self.dev
            .borrow_mut()
            .recycle_rx_buffer(self.rx_buf)
            .expect("failed to recycle virtio-net RX buffer");
        result
    }
}

impl TxToken for VirtioTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut tx_buf = self.dev.borrow().new_tx_buffer(len);
        let result = f(tx_buf.packet_mut());
        self.dev
            .borrow_mut()
            .send(tx_buf)
            .expect("virtio-net send failed");
        result
    }
}

impl Device for VirtioNetDevice {
    type RxToken<'a>
        = VirtioRxToken<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = VirtioTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let rx_buf = {
            let mut dev = self.dev.borrow_mut();
            if !dev.can_recv() {
                return None;
            }
            match dev.receive() {
                Ok(buf) => buf,
                Err(virtio_drivers::Error::NotReady) => return None,
                Err(err) => panic!("virtio-net receive error: {:?}", err),
            }
        };

        Some((
            VirtioRxToken {
                dev: &self.dev,
                rx_buf,
            },
            VirtioTxToken { dev: &self.dev },
        ))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if self.dev.borrow().can_send() {
            Some(VirtioTxToken { dev: &self.dev })
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1500;
        caps.max_burst_size = Some(1);
        caps
    }
}

/// Brings up the IPv4 interface (`10.0.2.15/24`, gw `10.0.2.2`) and verifies 3 ICMP pings.
pub fn run_ping_test(net: EmberVirtioNet) {
    init_clock();

    let mac = net.mac_address();
    let hw_addr = HardwareAddress::Ethernet(EthernetAddress(mac));
    let mut device = VirtioNetDevice::new(net);

    let config = Config::new(hw_addr);
    let mut iface = Interface::new(config, &mut device, now());
    iface.update_ip_addrs(|addrs| {
        addrs
            .push(IpCidr::new(IpAddress::v4(10, 0, 2, 15), 24))
            .expect("failed to configure IPv4 CIDR");
    });
    iface
        .routes_mut()
        .add_default_ipv4_route(Ipv4Address::new(10, 0, 2, 2))
        .expect("failed to add default IPv4 route");

    println!(
        "[NET] Interface up: ip=10.0.2.15/24 gw=10.0.2.2 mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );

    const ECHO_IDENT: u16 = 0x22b;
    const PING_PAYLOAD: &[u8] = b"ember-ping";

    let rx_buf = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 8], vec![0; 512]);
    let tx_buf = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 8], vec![0; 512]);
    let mut icmp_socket = icmp::Socket::new(rx_buf, tx_buf);
    icmp_socket
        .bind(icmp::Endpoint::Ident(ECHO_IDENT))
        .expect("failed to bind ICMP socket");

    let mut sockets = SocketSet::new(vec![]);
    let icmp_handle = sockets.add(icmp_socket);

    let gateway_ip = IpAddress::v4(10, 0, 2, 2);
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
            let sock = sockets.get_mut::<icmp::Socket>(icmp_handle);
            sock.send_slice(&pkt_bytes, gateway_ip)
                .expect("failed to enqueue ICMP echo request");
        }

        let mut got_reply = false;
        for _ in 0..500_000 {
            // Note: with `auto-icmp-echo-reply` enabled, `iface.poll` automatically replies to
            // incoming ICMP Echo Requests addressed to 10.0.2.15 (e.g., Firecracker TAP `ping`).
            iface.poll(now(), &mut device, &mut sockets);

            let sock = sockets.get_mut::<icmp::Socket>(icmp_handle);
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
    println!("[NET] Phase 2 network ping test passed (3/3 replies)");
}
