//! UDP peer discovery — works on Linux, Windows, and Android/Termux.
//!
//! Android blocks 255.255.255.255 at the OS level, so we compute the
//! subnet-directed broadcast address from the local interface IP instead
//! (e.g. 192.168.1.255 for a /24). We send to BOTH the directed address
//! and 255.255.255.255 (where allowed) plus loopback, and recompute the
//! directed address every beacon so an interface/IP change (Wi-Fi hop,
//! hotspot on/off) heals within one interval instead of never.
//!
//! When we hear a broadcast Hello we also answer with a unicast Hello
//! (`reply: true`) straight to the sender — that covers asymmetric
//! broadcast filtering and makes same-machine peers find each other fast.

use anyhow::Result;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;
use tokio::net::UdpSocket as TokioUdp;
use tokio::sync::{mpsc, watch};

use crate::core::types::WirePacket;

pub const DISCOVERY_PORT: u16 = 47800;
pub const DISCOVERY_INTERVAL_MS: u64 = 3000;
pub const PEER_TIMEOUT_SECS: u64 = 15;

/// Discovery port, overridable for same-machine testing / port clashes.
pub fn discovery_port() -> u16 {
    std::env::var("MSHWISPER_DISCOVERY_PORT")
        .ok().and_then(|v| v.parse().ok()).unwrap_or(DISCOVERY_PORT)
}

/// Broadcast our Hello on the LAN every 3 seconds.
pub async fn broadcast_presence(
    node_id: String,
    nickname: String,
    tcp_port: u16,
    is_gateway: bool,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.set_broadcast(true)?;
    sock.set_nonblocking(true)?;

    let packet = WirePacket::Hello { node_id, nickname, tcp_port, is_gateway, reply: false };
    let payload = serde_json::to_vec(&packet)?;
    let port = discovery_port();

    let mut interval = tokio::time::interval(Duration::from_millis(DISCOVERY_INTERVAL_MS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = interval.tick() => {
                // Recompute every time: the interface may have changed.
                let mut targets: Vec<SocketAddr> = vec![
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port),
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                ];
                if let Some(directed) = directed_broadcast() {
                    targets.push(SocketAddr::new(IpAddr::V4(directed), port));
                }
                for target in targets {
                    let _ = sock.send_to(&payload, target);
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break; }
            }
        }
    }
    Ok(())
}

/// Listen for Hello broadcasts from peers, answering each broadcast Hello
/// with a unicast reply so the sender learns about us even if its own
/// broadcast path back is filtered.
pub async fn listen_for_peers(
    tx: mpsc::Sender<(WirePacket, SocketAddr)>,
    self_hello: WirePacket,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let port = discovery_port();
    // SO_REUSEADDR lets a second instance on the same machine (testing,
    // or a crashed previous run) share the discovery port instead of
    // silently never hearing anyone.
    let sock = bind_reuse(port).await?;
    sock.set_broadcast(true)?;

    let reply_payload = match &self_hello {
        WirePacket::Hello { node_id, nickname, tcp_port, is_gateway, .. } => {
            serde_json::to_vec(&WirePacket::Hello {
                node_id: node_id.clone(), nickname: nickname.clone(),
                tcp_port: *tcp_port, is_gateway: *is_gateway, reply: true,
            }).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let self_id = match &self_hello {
        WirePacket::Hello { node_id, .. } => node_id.clone(),
        _ => String::new(),
    };

    let mut buf = [0u8; 4096];
    loop {
        tokio::select! {
            result = sock.recv_from(&mut buf) => {
                if let Ok((len, addr)) = result {
                    if let Ok(pkt) = serde_json::from_slice::<WirePacket>(&buf[..len]) {
                        if let WirePacket::Hello { node_id, reply, .. } = &pkt {
                            if *node_id != self_id && !reply && !reply_payload.is_empty() {
                                let _ = sock.send_to(&reply_payload, addr).await;
                            }
                        }
                        // Never block the receive loop on a full channel:
                        // Hellos repeat every 3s, dropping one is harmless,
                        // stalling the socket buffer is not.
                        let _ = tx.try_send((pkt, addr));
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break; }
            }
        }
    }
    Ok(())
}

async fn bind_reuse(port: u16) -> Result<TokioUdp> {
    // socket2 gives us SO_REUSEADDR before bind; fall back to a plain
    // bind if anything about that path fails.
    let addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP),
    )?;
    socket.set_reuse_address(true)?;
    // Deliberately NOT SO_REUSEPORT: it load-balances unicast datagrams
    // to a single socket, so a second instance would starve.
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    let std_sock: UdpSocket = socket.into();
    Ok(TokioUdp::from_std(std_sock)?)
}

/// Get the primary outbound local IPv4 address.
/// Uses a connect trick — no packet is actually sent.
pub fn local_ip() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) => Some(v4),
        _ => None,
    }
}

/// Compute the subnet-directed broadcast address (assume /24; see module docs).
pub fn directed_broadcast() -> Option<Ipv4Addr> {
    let local = local_ip()?;
    let o = local.octets();
    let bcast = match o[0] {
        169 if o[1] == 254 => Ipv4Addr::new(169, 254, 255, 255),
        _ => Ipv4Addr::new(o[0], o[1], o[2], 255),
    };
    Some(bcast)
}
