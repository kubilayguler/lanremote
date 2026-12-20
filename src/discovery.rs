//! LAN discovery: every app broadcasts a beacon each second on every IPv4 interface
//! and answers other beacons by unicast, so one-way reachability is enough to pair up.
use crate::proto::{BEACON_MAGIC, Beacon, DISCOVERY_PORT};
use eframe::egui;
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;

#[derive(Clone)]
pub struct Peer {
    pub id: u64,
    pub name: String,
    pub addr: IpAddr,
    pub port: u16,
    last_seen: Instant,
    last_reply: Option<Instant>,
}

#[derive(Default)]
pub struct Discovery {
    peers: Mutex<HashMap<u64, Peer>>,
}

/// IPv4 address of the interface used for the default route (no packet is sent).
pub fn local_ip() -> Option<Ipv4Addr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("10.255.255.255:1").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    }
}

/// (address, subnet broadcast) of every IPv4 interface that is up (no loopback/link-local).
pub fn interfaces() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let mut out = Vec::new();
    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u64> = Vec::new(); // u64 for alignment
        for _ in 0..3 {
            buf.resize((size as usize).div_ceil(8), 0);
            let first = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            let rc = GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(first), &mut size);
            if rc == 111 {
                continue; // ERROR_BUFFER_OVERFLOW: size updated
            }
            if rc != 0 {
                return out;
            }
            let mut a = first;
            while !a.is_null() {
                let ad = &*a;
                if ad.OperStatus == IfOperStatusUp && ad.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
                    let mut u = ad.FirstUnicastAddress;
                    while !u.is_null() {
                        let ua = &*u;
                        let sa = ua.Address.lpSockaddr as *const SOCKADDR_IN;
                        if !sa.is_null() && (*sa).sin_family == AF_INET {
                            let ip = Ipv4Addr::from(u32::from_be((*sa).sin_addr.S_un.S_addr));
                            let prefix = ua.OnLinkPrefixLength.min(32) as u32;
                            if !ip.is_link_local() && !ip.is_loopback() && prefix > 0 {
                                let mask = if prefix == 32 { u32::MAX } else { !(u32::MAX >> prefix) };
                                let bcast = Ipv4Addr::from(u32::from(ip) | !mask);
                                out.push((ip, bcast));
                            }
                        }
                        u = ua.Next;
                    }
                }
                a = ad.Next;
            }
            break;
        }
    }
    out
}

fn listen_socket() -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    s.set_broadcast(true)?;
    s.bind(&SocketAddr::from(([0, 0, 0, 0], DISCOVERY_PORT)).into())?;
    let s: UdpSocket = s.into();
    s.set_read_timeout(Some(Duration::from_millis(500)))?;
    Ok(s)
}

/// Sends `packet` as a broadcast out of one specific interface.
fn broadcast_from(ip: Ipv4Addr, bcast: Ipv4Addr, packet: &[u8]) {
    let Ok(s) = UdpSocket::bind((ip, 0)) else { return };
    let _ = s.set_broadcast(true);
    let _ = s.send_to(packet, (bcast, DISCOVERY_PORT));
    let _ = s.send_to(packet, (Ipv4Addr::BROADCAST, DISCOVERY_PORT));
}

fn encode(b: &Beacon) -> Vec<u8> {
    let mut p = BEACON_MAGIC.to_vec();
    p.extend(bincode::serialize(b).unwrap_or_default());
    p
}

impl Discovery {
    pub fn start(my_id: u64, name: String, tcp_port: u16, ctx: egui::Context) -> std::io::Result<Arc<Self>> {
        let disc = Arc::new(Self::default());
        let sock = listen_socket()?;

        let beacon = Beacon { id: my_id, name, port: tcp_port, reply: false };
        let packet = encode(&beacon);
        let reply_packet = encode(&Beacon { reply: true, ..beacon });

        std::thread::spawn(move || {
            loop {
                for (ip, bcast) in interfaces() {
                    broadcast_from(ip, bcast, &packet);
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });

        let d = disc.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf) else {
                    d.prune(&ctx);
                    continue;
                };
                let data = &buf[..n];
                if !data.starts_with(BEACON_MAGIC) {
                    continue;
                }
                let Ok(b) = bincode::deserialize::<Beacon>(&data[BEACON_MAGIC.len()..]) else { continue };
                if b.id == my_id {
                    continue;
                }
                let (is_new, answer) = {
                    let mut peers = d.peers.lock().unwrap();
                    let prev = peers.get(&b.id);
                    let is_new = prev.is_none();
                    let last_reply = prev.and_then(|p| p.last_reply);
                    // Answer broadcasts by unicast (at most every 2 s): the reply takes the
                    // normal route to the sender even if our broadcast never reaches it.
                    let answer = !b.reply && last_reply.is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
                    peers.insert(
                        b.id,
                        Peer {
                            id: b.id,
                            name: b.name,
                            addr: from.ip(),
                            port: b.port,
                            last_seen: Instant::now(),
                            last_reply: if answer { Some(Instant::now()) } else { last_reply },
                        },
                    );
                    (is_new, answer)
                };
                if answer {
                    let _ = sock.send_to(&reply_packet, (from.ip(), DISCOVERY_PORT));
                }
                if is_new {
                    ctx.request_repaint();
                }
                d.prune(&ctx);
            }
        });
        Ok(disc)
    }

    fn prune(&self, ctx: &egui::Context) {
        let mut peers = self.peers.lock().unwrap();
        let before = peers.len();
        peers.retain(|_, p| p.last_seen.elapsed() < Duration::from_secs(4));
        if peers.len() != before {
            ctx.request_repaint();
        }
    }

    pub fn list(&self) -> Vec<Peer> {
        let mut v: Vec<Peer> = self.peers.lock().unwrap().values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        v
    }
}
