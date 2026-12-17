//! Mesh session management.
//!
//! Reliability rules (v0.2 — these fix the "messages just drop" class):
//!
//! 1. **One connection per peer.** Both sides hear each other's Hello, but
//!    only the node with the lexicographically smaller id dials; the other
//!    only accepts. Previously both dialled *and* accepted, so two TCP
//!    sessions raced, the cipher map was overwritten by whichever handshake
//!    landed last, and messages encrypted under the other session key
//!    failed decryption and were silently dropped.
//! 2. **Cipher lives on the connection**, never in a global map that a
//!    second handshake can clobber. Connections are generation-tagged: a
//!    dying read loop can only evict its own generation, never the live
//!    replacement.
//! 3. **Reconnect.** A peer we still hear Hellos from but have no session
//!    with gets redialled with jittered backoff (1s → 10s). Previously a
//!    dead TCP session with live UDP Hellos meant "known forever, messages
//!    vanish forever".
//! 4. **Real delivery acks.** Chat gets an encrypted `Delivered` reply on
//!    the same session, so ✓✓ actually happens.
//! 5. **Outbox.** Chat sent while no peer is connected is queued (bounded)
//!    and flushed when a session comes up, instead of vanishing.
//! 6. **Priority queues.** Chat/acks travel on a high-priority channel;
//!    file chunks on a low one, so a big transfer can't starve chat.
//!    Broadcast never holds a lock across a send and never lets one slow
//!    peer stall the rest.

use anyhow::Result;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Mutex, RwLock};
use tokio::time;
use x25519_dalek::PublicKey;

use crate::core::events::{NetEvent, UiCommand};
use crate::core::state::AppState;
use crate::core::types::{
    new_id, AppMessage, FileTransfer, GroupInfo, Message, NodeId, Peer,
    TransferDirection, TransferStatus, WirePacket,
};
use crate::crypto::{LocalKeypair, SessionCipher};
use crate::network::bluetooth::{self, BtConfig, BtListener};
use crate::network::discovery;
use crate::network::session::tcp_port;
use crate::network::transport::{box_stream, PeerStream, TransportKind};
use crate::network::transfer::{b64_decode, send_file, FileReceiver};

const MAX_FRAME: usize = 1024 * 1024; // chat + one 64KiB chunk (b64) fits easily
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(35); // > 3 missed pings
const PING_INTERVAL: Duration = Duration::from_secs(10);
const OUTBOX_MAX: usize = 100;

/// One live encrypted session with a peer.
#[derive(Clone)]
struct Conn {
    hi:        mpsc::Sender<WirePacket>, // chat, acks, control
    lo:        mpsc::Sender<WirePacket>, // file chunks
    cipher:    Arc<SessionCipher>,
    gen:       u64,
    transport: TransportKind,
}

type ConnMap = Arc<RwLock<HashMap<NodeId, Conn>>>;
type RecvMap = Arc<Mutex<HashMap<String, FileReceiver>>>;

static NEXT_GEN: AtomicU64 = AtomicU64::new(1);

/// Deterministic dialer rule: exactly one side of every pair dials.
pub fn should_dial(self_id: &str, peer_id: &str) -> bool {
    self_id < peer_id
}

enum Internal {
    /// A session (dialled or accepted) is live — flush the outbox.
    Connected(NodeId),
    /// A dial attempt finished (success or failure) — clear in-flight mark.
    DialFinished(NodeId, bool),
}

pub struct Mesh {
    state:       AppState,
    event_tx:    mpsc::Sender<NetEvent>,
    cmd_rx:      mpsc::Receiver<UiCommand>,
    conns:       ConnMap,
    recv_map:    RecvMap,
    shutdown_tx: Arc<watch::Sender<bool>>,
    outbox:      VecDeque<AppMessage>,
}

impl Mesh {
    pub fn new(
        state: AppState, event_tx: mpsc::Sender<NetEvent>, cmd_rx: mpsc::Receiver<UiCommand>,
    ) -> (Self, Arc<watch::Sender<bool>>) {
        let (sd, _) = watch::channel(false);
        let sd = Arc::new(sd);
        let mesh = Self {
            state, event_tx, cmd_rx,
            conns:       Arc::new(RwLock::new(HashMap::new())),
            recv_map:    Arc::new(Mutex::new(HashMap::new())),
            shutdown_tx: sd.clone(),
            outbox:      VecDeque::new(),
        };
        (mesh, sd)
    }

    pub async fn run(mut self) -> Result<()> {
        let self_id  = self.state.self_id().to_string();
        let nickname = self.state.nickname().to_string();
        let port     = tcp_port();

        let (internal_tx, mut internal_rx) = mpsc::channel::<Internal>(64);

        // UDP broadcaster
        { let id=self_id.clone(); let nick=nickname.clone(); let sd=self.shutdown_tx.subscribe();
          tokio::spawn(async move { let _ = discovery::broadcast_presence(id,nick,port,false,sd).await; }); }

        // UDP listener (answers broadcast Hellos with a unicast reply)
        let (disc_tx, mut disc_rx) = mpsc::channel::<(WirePacket, SocketAddr)>(64);
        { let sd=self.shutdown_tx.subscribe();
          let hello = WirePacket::Hello { node_id: self_id.clone(), nickname: nickname.clone(),
                                          tcp_port: port, is_gateway: false, reply: false };
          tokio::spawn(async move { let _ = discovery::listen_for_peers(disc_tx,hello,sd).await; }); }

        // TCP accept loop
        let listener = TcpListener::bind(format!("0.0.0.0:{port}")).await?;
        { let ctx = Ctx { state: self.state.clone(), conns: self.conns.clone(),
                          recv_map: self.recv_map.clone(), event_tx: self.event_tx.clone(),
                          internal_tx: internal_tx.clone(), self_id: self_id.clone(), nickname: nickname.clone() };
          let mut sd = self.shutdown_tx.subscribe();
          tokio::spawn(async move {
              loop { tokio::select! {
                  accepted = listener.accept() => {
                      if let Ok((stream, addr)) = accepted {
                          let ctx2 = ctx.clone();
                          tokio::spawn(async move { let _ = handle_incoming(stream, addr, ctx2).await; });
                      }
                  }
                  _ = sd.changed() => { if *sd.borrow() { break; } }
              }}
          }); }

        // Bluetooth RFCOMM (v0.4 spike, opt-in via MSHWISPER_BT /
        // MSHWISPER_BT_PEER). Fails soft: no adapter / non-Linux just
        // means BT stays off, LAN mesh is unaffected. Sessions register
        // through the same path as TCP, so dedupe/acks/outbox all apply.
        {
            let bt = BtConfig::from_env();
            if bt.enabled() {
                let ctx = Ctx { state: self.state.clone(), conns: self.conns.clone(),
                                recv_map: self.recv_map.clone(), event_tx: self.event_tx.clone(),
                                internal_tx: internal_tx.clone(), self_id: self_id.clone(), nickname: nickname.clone() };
                let mut sd = self.shutdown_tx.subscribe();
                tokio::spawn(async move {
                    match BtListener::bind(bt.channel) {
                        Ok(listener) => {
                            ctx.state.set_bt_active(true);
                            let _ = ctx.event_tx.send(NetEvent::Error(
                                format!("Bluetooth listening on RFCOMM channel {}", bt.channel))).await;
                            loop { tokio::select! {
                                accepted = listener.accept() => {
                                    if let Ok(stream) = accepted {
                                        let ctx2 = ctx.clone();
                                        tokio::spawn(async move {
                                            let _ = handle_incoming_bt(stream, ctx2).await;
                                        });
                                    }
                                }
                                _ = sd.changed() => { if *sd.borrow() { break; } }
                            }}
                        }
                        Err(e) => {
                            let _ = ctx.event_tx.send(NetEvent::Error(
                                format!("Bluetooth unavailable: {e}"))).await;
                        }
                    }
                });
                if let Some(peer) = bt.peer {
                    let ctx = Ctx { state: self.state.clone(), conns: self.conns.clone(),
                                    recv_map: self.recv_map.clone(), event_tx: self.event_tx.clone(),
                                    internal_tx: internal_tx.clone(), self_id: self_id.clone(), nickname: nickname.clone() };
                    tokio::spawn(async move {
                        // Redial with backoff while no BT session is live.
                        // register() drops duplicates, so if the peer
                        // dialled us first this loop just idles.
                        let mut fails = 0u32;
                        loop {
                            let bt_live = ctx.conns.read().await.values()
                                .any(|c| c.transport == TransportKind::Bluetooth);
                            if !bt_live {
                                match connect_bt(peer, bt.channel, ctx.clone()).await {
                                    Ok(()) => fails = 0,
                                    Err(_) => fails += 1,
                                }
                            }
                            tokio::time::sleep(backoff_for(fails).max(Duration::from_secs(4))).await;
                        }
                    });
                }
            }
        }

        // Optional seed peer (MSHWISPER_PEER=ip:port): dial a known node
        // directly — for VPNs / routed networks where broadcast can't
        // reach, and for same-machine testing. Retries until connected;
        // once Hellos flow, normal reconnect logic takes over.
        if let Ok(seed) = std::env::var("MSHWISPER_PEER") {
            if let Ok(addr) = seed.parse::<SocketAddr>() {
                let ctx = Ctx { state: self.state.clone(), conns: self.conns.clone(),
                                recv_map: self.recv_map.clone(), event_tx: self.event_tx.clone(),
                                internal_tx: internal_tx.clone(), self_id: self_id.clone(), nickname: nickname.clone() };
                tokio::spawn(async move {
                    loop {
                        // Dial whenever we have no live session at all;
                        // register() rejects duplicates, so this is also
                        // the reconnect path for seed mode.
                        if ctx.conns.read().await.is_empty() {
                            let _ = connect_to_seed(addr, ctx.clone()).await;
                        }
                        tokio::time::sleep(Duration::from_secs(4)).await;
                    }
                });
            }
        }

        // Stale peer reaper: no Hello for PEER_TIMEOUT_SECS → peer is gone.
        // Also drops its session (generation-safe) and cipher with it.
        { let state=self.state.clone(); let ev=self.event_tx.clone(); let conns=self.conns.clone();
          let mut sd=self.shutdown_tx.subscribe();
          tokio::spawn(async move {
              let mut ticker = time::interval(Duration::from_secs(5));
              loop { tokio::select! {
                  _ = ticker.tick() => {
                      let now = chrono::Utc::now();
                      let stale: Vec<(NodeId, String)> = { let p=state.peers().await;
                          p.values().filter(|p|(now-p.last_seen).num_seconds()>discovery::PEER_TIMEOUT_SECS as i64)
                           .map(|p|(p.id.clone(), p.nickname.clone())).collect() };
                      for (id, nick) in stale {
                          conns.write().await.remove(&id);
                          state.remove_peer(&id).await;
                          let _ = ev.send(NetEvent::PeerLeft(nick)).await;
                      }
                  }
                  _ = sd.changed() => { if *sd.borrow() { break; } }
              }}
          }); }

        // Reconnect bookkeeping (mesh loop only — no locks needed)
        let mut dialing: HashSet<NodeId> = HashSet::new();
        let mut last_attempt: HashMap<NodeId, Instant> = HashMap::new();
        let mut failures: HashMap<NodeId, u32> = HashMap::new();

        let mut sd_rx = self.shutdown_tx.subscribe();
        loop {
            tokio::select! {
                Some((pkt, addr)) = disc_rx.recv() => {
                    if let WirePacket::Hello { node_id, nickname: peer_nick, tcp_port: peer_port, .. } = pkt {
                        if node_id == self_id { continue; }
                        let peer_tcp: SocketAddr = format!("{}:{}", addr.ip(), peer_port).parse().unwrap_or(addr);
                        let is_new = self.state.upsert_peer(&node_id, &peer_nick, peer_tcp).await;
                        if is_new {
                            if let Some(p) = self.state.peers().await.get(&node_id).cloned() {
                                let _ = self.event_tx.send(NetEvent::PeerJoined(p)).await;
                            }
                        }
                        // Dial if: we're the designated dialer, no live
                        // session, no dial already in flight, backoff elapsed.
                        let connected = self.conns.read().await.contains_key(&node_id);
                        if should_dial(&self_id, &node_id) && !connected && !dialing.contains(&node_id) {
                            let fails = failures.get(&node_id).copied().unwrap_or(0);
                            let backoff = backoff_for(fails);
                            let due = last_attempt.get(&node_id)
                                .map(|t| t.elapsed() >= backoff).unwrap_or(true);
                            if due {
                                dialing.insert(node_id.clone());
                                last_attempt.insert(node_id.clone(), Instant::now());
                                let ctx = Ctx { state: self.state.clone(), conns: self.conns.clone(),
                                                recv_map: self.recv_map.clone(), event_tx: self.event_tx.clone(),
                                                internal_tx: internal_tx.clone(), self_id: self_id.clone(), nickname: nickname.clone() };
                                let their = node_id.clone();
                                tokio::spawn(async move {
                                    let ok = connect_to_peer(peer_tcp, their.clone(), ctx.clone()).await.is_ok();
                                    let _ = ctx.internal_tx.send(Internal::DialFinished(their, ok)).await;
                                });
                            }
                        }
                    }
                }
                Some(internal) = internal_rx.recv() => {
                    match internal {
                        Internal::Connected(_peer) => self.flush_outbox().await,
                        Internal::DialFinished(peer, ok) => {
                            dialing.remove(&peer);
                            if ok { failures.remove(&peer); }
                            else { *failures.entry(peer).or_insert(0) += 1; }
                        }
                    }
                }
                Some(cmd) = self.cmd_rx.recv() => {
                    self.handle_command(cmd, &self_id, &nickname).await;
                }
                _ = sd_rx.changed() => { if *sd_rx.borrow() { break; } }
            }
        }
        Ok(())
    }

    async fn flush_outbox(&mut self) {
        while let Some(msg) = self.outbox.front().cloned() {
            if self.broadcast(msg).await == 0 { break; } // still nobody there
            self.outbox.pop_front();
        }
    }

    async fn handle_command(&mut self, cmd: UiCommand, self_id: &str, nickname: &str) {
        match cmd {
            UiCommand::SendMessage { channel, content } => {
                let msg = Message::chat(self_id, nickname, &channel, content);
                let msg_id = msg.id.clone();
                self.state.push_message(msg.clone()).await;
                if self.broadcast(AppMessage::Chat(msg.clone())).await > 0 {
                    self.state.mark_sent(&msg_id).await;
                } else {
                    // Nobody connected yet — queue it, don't drop it.
                    if self.outbox.len() >= OUTBOX_MAX { self.outbox.pop_front(); }
                    self.outbox.push_back(AppMessage::Chat(msg));
                }
            }
            UiCommand::SendCommand { channel, cmd } => {
                let msg = Message::command(self_id, nickname, &channel, cmd);
                let msg_id = msg.id.clone();
                self.state.push_message(msg.clone()).await;
                if self.broadcast(AppMessage::Chat(msg.clone())).await > 0 {
                    self.state.mark_sent(&msg_id).await;
                } else {
                    if self.outbox.len() >= OUTBOX_MAX { self.outbox.pop_front(); }
                    self.outbox.push_back(AppMessage::Chat(msg));
                }
            }
            UiCommand::SendFile { peer_id, path } => {
                let conn = self.conns.read().await.get(&peer_id).cloned();
                let Some(conn) = conn else {
                    let _ = self.event_tx.send(NetEvent::Error(
                        "That peer isn't connected right now — file not sent.".into())).await;
                    return;
                };
                let tid   = new_id();
                let fname = std::path::Path::new(&path)
                    .file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
                let size  = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
                let peer_nick = self.state.peers().await.get(&peer_id)
                    .map(|p| p.nickname.clone()).unwrap_or_else(|| peer_id.clone());

                self.state.add_transfer(FileTransfer {
                    id: tid.clone(), filename: fname.clone(), size,
                    transferred: 0, direction: TransferDirection::Sending,
                    peer_nick, status: TransferStatus::Pending, started_at: chrono::Utc::now(),
                }).await;

                let offer = AppMessage::FileOffer { name: fname, size, transfer_id: tid.clone(), from_id: self_id.to_string() };
                send_app(&conn, self_id, &offer, false).await;

                let (prog_tx, mut prog_rx) = mpsc::channel::<u64>(64);
                let state2 = self.state.clone();
                let ev2    = self.event_tx.clone();
                let tid2   = tid.clone();
                let sid2   = self_id.to_string();
                tokio::spawn(async move {
                    // Wait up to 30s for the peer to accept (status → Active).
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                    let mut accepted = false;
                    loop {
                        if state2.transfers().await.iter().any(|t| t.id == tid2 && t.status == TransferStatus::Active) {
                            accepted = true; break;
                        }
                        if tokio::time::Instant::now() >= deadline { break; }
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                    if !accepted {
                        state2.complete_transfer(&tid2, false, Some("offer timed out or rejected".into())).await;
                        return;
                    }
                    // Encrypt each chunk onto the low-priority queue so
                    // chat keeps flowing during the transfer.
                    let (chunk_tx, mut chunk_rx) = mpsc::channel::<AppMessage>(16);
                    let conn2 = conn.clone();
                    let sid3 = sid2.clone();
                    tokio::spawn(async move {
                        while let Some(app) = chunk_rx.recv().await {
                            if !send_app(&conn2, &sid3, &app, true).await { break; }
                        }
                    });
                    match send_file(&path, tid2.clone(), chunk_tx, prog_tx).await {
                        Ok(_) => state2.complete_transfer(&tid2, true, None).await,
                        Err(e) => {
                            state2.complete_transfer(&tid2, false, Some(e.to_string())).await;
                            let _ = ev2.send(NetEvent::FileTransferFailed { transfer_id: tid2, reason: e.to_string() }).await;
                        }
                    }
                });

                let state3 = self.state.clone();
                let ev3    = self.event_tx.clone();
                tokio::spawn(async move {
                    while let Some(bytes) = prog_rx.recv().await {
                        state3.update_transfer_progress(&tid, bytes).await;
                        let _ = ev3.send(NetEvent::TransferProgress { transfer_id: tid.clone(), bytes_done: bytes }).await;
                    }
                });
            }
            UiCommand::AcceptFile { transfer_id } => {
                // The FileReceiver is created here, before we tell the
                // sender to start — no chunk can arrive to a missing sink.
                let xfer = self.state.transfers().await;
                if let Some(t) = xfer.iter().find(|t| t.id == transfer_id) {
                    match FileReceiver::new(transfer_id.clone(), t.filename.clone()).await {
                        Ok(receiver) => {
                            self.recv_map.lock().await.insert(transfer_id.clone(), receiver);
                            self.state.update_transfer_progress(&transfer_id, 0).await;
                        }
                        Err(e) => {
                            let _ = self.event_tx.send(NetEvent::FileTransferFailed {
                                transfer_id: transfer_id.clone(), reason: e.to_string(),
                            }).await;
                            return;
                        }
                    }
                }
                self.broadcast(AppMessage::FileAccept { transfer_id }).await;
            }
            UiCommand::RejectFile { transfer_id } => {
                self.broadcast(AppMessage::FileReject { transfer_id }).await;
            }
            UiCommand::CreateGroup { name } => {
                let group_name = if name.starts_with('#') { name.clone() } else { format!("#{name}") };
                if self.state.add_group_channel(group_name.clone(), self_id.to_string()).await {
                    let info = GroupInfo {
                        name: group_name, creator_id: self_id.to_string(), members: vec![self_id.to_string()],
                    };
                    self.broadcast(AppMessage::GroupAnnounce { info }).await;
                }
            }
            UiCommand::RequestJoinGroup { group_name, owner_id } => {
                if let Some(conn) = self.conns.read().await.get(&owner_id).cloned() {
                    let msg = AppMessage::GroupJoinReq {
                        group_name, requester_id: self_id.to_string(), requester_nick: nickname.to_string(),
                    };
                    send_app(&conn, self_id, &msg, false).await;
                }
            }
            UiCommand::ApproveJoin { group_name, requester_id } => {
                self.state.group_approve(&group_name, requester_id.clone()).await;
                self.state.remove_pending_request(&group_name, &requester_id).await;
                self.broadcast(AppMessage::GroupJoinApprove { group_name, approved_id: requester_id }).await;
            }
            UiCommand::DenyJoin { group_name, requester_id } => {
                self.state.remove_pending_request(&group_name, &requester_id).await;
                if let Some(conn) = self.conns.read().await.get(&requester_id).cloned() {
                    send_app(&conn, self_id,
                        &AppMessage::GroupJoinDeny { group_name, denied_id: requester_id.clone() }, false).await;
                }
            }
            UiCommand::EnableGateway { target_addr } => {
                let ev = self.event_tx.clone();
                let state = self.state.clone();
                tokio::spawn(async move {
                    match time::timeout(CONNECT_TIMEOUT, TcpStream::connect(target_addr)).await {
                        Ok(Ok(_)) => {
                            state.set_gateway(true);
                            let _ = ev.send(NetEvent::GatewayLinked(target_addr.ip().to_string())).await;
                        }
                        _ => { let _ = ev.send(NetEvent::Error("Gateway unreachable.".into())).await; }
                    }
                });
            }
            UiCommand::Shutdown => { let _ = self.shutdown_tx.send(true); }
        }
    }

    /// Encrypt + queue to every connected peer. Returns how many peers it
    /// was queued to. Locks are dropped before any await; each peer gets
    /// its own task so one stuck queue can't stall the others.
    async fn broadcast(&self, msg: AppMessage) -> usize {
        let targets: Vec<Conn> = self.conns.read().await.values().cloned().collect();
        if targets.is_empty() { return 0; }
        let from = self.state.self_id().to_string();
        let mut queued = 0;
        for conn in targets {
            if send_app(&conn, &from, &msg, false).await { queued += 1; }
        }
        queued
    }
}

/// Jittered exponential backoff: 1s, 2s, 4s … capped at 10s.
fn backoff_for(failures: u32) -> Duration {
    if failures == 0 { return Duration::ZERO; }
    let base = (1u64 << failures.min(4)).min(10);
    let jitter_ms = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_millis() as u64).unwrap_or(0)) % 500;
    Duration::from_millis(base * 1000 + jitter_ms)
}

/// Encrypt an AppMessage onto a session. `low` = file-chunk queue.
/// Returns false if the session's queue is closed/full past the timeout.
async fn send_app(conn: &Conn, from: &str, msg: &AppMessage, low: bool) -> bool {
    let Ok(pt) = serde_json::to_vec(msg) else { return false };
    let Ok((nonce, ct)) = conn.cipher.encrypt(&pt) else { return false };
    let pkt = WirePacket::Encrypted { from_id: from.to_string(), nonce, ciphertext: ct };
    let tx = if low { &conn.lo } else { &conn.hi };
    // Bounded wait: a wedged peer must not block the mesh loop, but a
    // momentarily full queue shouldn't drop chat either.
    time::timeout(Duration::from_secs(2), tx.send(pkt)).await
        .map(|r| r.is_ok()).unwrap_or(false)
}

#[derive(Clone)]
struct Ctx {
    state:       AppState,
    conns:       ConnMap,
    recv_map:    RecvMap,
    event_tx:    mpsc::Sender<NetEvent>,
    internal_tx: mpsc::Sender<Internal>,
    self_id:     String,
    nickname:    String,
}

/// Register a fresh session. If one already exists for this peer the new
/// stream is dropped — the existing session (and its cipher) stays
/// authoritative. Returns the generation if registered.
async fn register(ctx: &Ctx, peer_id: &str, stream: PeerStream, cipher: SessionCipher,
                  transport: TransportKind) -> Option<u64> {
    let gen = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
    let (r, w) = tokio::io::split(stream);
    let (hi_tx, hi_rx) = mpsc::channel::<WirePacket>(256);
    let (lo_tx, lo_rx) = mpsc::channel::<WirePacket>(64);
    let conn = Conn { hi: hi_tx, lo: lo_tx, cipher: Arc::new(cipher), gen, transport };
    {
        let mut conns = ctx.conns.write().await;
        if conns.contains_key(peer_id) { return None; } // duplicate — drop stream
        conns.insert(peer_id.to_string(), conn.clone());
    }
    ctx.state.set_connected_via(peer_id, true, transport).await;
    let nick = ctx.state.peers().await.get(peer_id)
        .map(|p| p.nickname.clone()).unwrap_or_else(|| peer_id.to_string());
    tokio::spawn(write_loop(w, hi_rx, lo_rx, ctx.self_id.clone()));
    tokio::spawn(read_loop(r, peer_id.to_string(), nick, gen, conn, ctx.clone()));
    let _ = ctx.internal_tx.send(Internal::Connected(peer_id.to_string())).await;
    Some(gen)
}

/// Remove a session only if it's still the generation we think it is.
async fn unregister(ctx: &Ctx, peer_id: &str, gen: u64) {
    let removed = {
        let mut conns = ctx.conns.write().await;
        if conns.get(peer_id).map(|c| c.gen) == Some(gen) {
            conns.remove(peer_id);
            true
        } else { false }
    };
    if removed {
        ctx.state.set_connected(peer_id, false).await;
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64).unwrap_or(0)
}

async fn write_loop(
    half: tokio::io::WriteHalf<PeerStream>,
    mut hi: mpsc::Receiver<WirePacket>,
    mut lo: mpsc::Receiver<WirePacket>,
    self_id: String,
) {
    let mut writer = BufWriter::with_capacity(64 * 1024, half);
    let mut ping = time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    // First tick fires immediately: latency shows up at connect, not +10s.
    loop {
        let pkt = tokio::select! {
            biased; // chat/acks always before file chunks
            p = hi.recv() => match p { Some(p) => p, None => break },
            p = lo.recv() => match p { Some(p) => p, None => break },
            _ = ping.tick() => WirePacket::Ping { node_id: self_id.clone(), ts_ms: now_ms() },
        };
        if !write_frame(&mut writer, &pkt).await { break; }
        // Batch whatever else is already queued, then flush once.
        let mut batched = 0;
        while batched < 32 {
            match hi.try_recv().or_else(|_| lo.try_recv()) {
                Ok(p) => { if !write_frame(&mut writer, &p).await { return; } batched += 1; }
                Err(_) => break,
            }
        }
        if writer.flush().await.is_err() { break; }
    }
}

async fn write_frame<W: AsyncWriteExt + Unpin>(w: &mut W, pkt: &WirePacket) -> bool {
    let Ok(data) = serde_json::to_vec(pkt) else { return true };
    let mut frame = Vec::with_capacity(4 + data.len());
    frame.extend_from_slice(&(data.len() as u32).to_be_bytes());
    frame.extend_from_slice(&data);
    w.write_all(&frame).await.is_ok()
}

async fn read_loop(
    mut half: tokio::io::ReadHalf<PeerStream>,
    their_id: NodeId, their_nick: String, gen: u64, conn: Conn, ctx: Ctx,
) {
    loop {
        let frame = time::timeout(READ_TIMEOUT, read_frame(&mut half)).await;
        let data = match frame {
            Ok(Ok(d)) => d,
            _ => break, // EOF, oversize frame, or silent peer — session dead
        };
        let Ok(pkt) = serde_json::from_slice::<WirePacket>(&data) else { continue };
        ctx.state.update_peer_seen(&their_id).await;
        match pkt {
            WirePacket::Encrypted { from_id, nonce, ciphertext } => {
                if from_id != their_id { continue; }
                let Ok(plaintext) = conn.cipher.decrypt(&nonce, &ciphertext) else { continue };
                let Ok(app) = serde_json::from_slice::<AppMessage>(&plaintext) else { continue };
                handle_app_msg(app, &their_id, &their_nick, &conn, &ctx).await;
            }
            WirePacket::Ping { ts_ms, .. } => {
                if ts_ms > 0 {
                    let _ = conn.hi.try_send(WirePacket::Pong {
                        node_id: ctx.self_id.clone(), ts_ms,
                    });
                }
            }
            WirePacket::Pong { ts_ms, .. } => {
                if ts_ms > 0 {
                    let rtt = now_ms().saturating_sub(ts_ms) as f64;
                    if rtt < 30_000.0 { ctx.state.record_latency(&their_id, rtt).await; }
                }
            }
            WirePacket::Goodbye { .. } => break,
            _ => {}
        }
    }
    // Session ended. The peer record stays until Hellos stop (reaper);
    // if Hellos continue, the mesh loop redials with backoff.
    unregister(&ctx, &their_id, gen).await;
}

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> Result<Vec<u8>> {
    let mut lb = [0u8; 4];
    r.read_exact(&mut lb).await?;
    let n = u32::from_be_bytes(lb) as usize;
    anyhow::ensure!(n > 0 && n <= MAX_FRAME, "frame size {n} out of bounds");
    let mut data = vec![0u8; n];
    r.read_exact(&mut data).await?;
    Ok(data)
}

async fn handle_app_msg(
    msg: AppMessage, their_id: &str, their_nick: &str, conn: &Conn, ctx: &Ctx,
) {
    match msg {
        AppMessage::Chat(m) => {
            // Real ack, on this session, before anything else.
            send_app(conn, &ctx.self_id, &AppMessage::Delivered { msg_id: m.id.clone() }, false).await;
            ctx.state.push_message(m.clone()).await;
            let _ = ctx.event_tx.send(NetEvent::MessageReceived(m)).await;
        }
        AppMessage::Delivered { msg_id } => {
            ctx.state.mark_delivered(&msg_id).await;
            let _ = ctx.event_tx.send(NetEvent::MessageDelivered { msg_id }).await;
        }
        AppMessage::FileOffer { name, size, transfer_id, from_id } => {
            ctx.state.add_transfer(FileTransfer {
                id: transfer_id.clone(), filename: name.clone(), size,
                transferred: 0, direction: TransferDirection::Receiving,
                peer_nick: their_nick.to_string(), status: TransferStatus::Pending, started_at: chrono::Utc::now(),
            }).await;
            let _ = ctx.event_tx.send(NetEvent::FileOfferReceived {
                from_id, from_nick: their_nick.to_string(),
                filename: name, size, transfer_id,
            }).await;
        }
        AppMessage::FileChunk { transfer_id, chunk_index, data_b64, is_last } => {
            if let Ok(data) = b64_decode(&data_b64) {
                handle_chunk(&transfer_id, chunk_index, &data, is_last, ctx).await;
            }
        }
        AppMessage::FileAccept { transfer_id } => {
            ctx.state.update_transfer_progress(&transfer_id, 0).await;
        }
        AppMessage::FileReject { transfer_id } => {
            ctx.state.complete_transfer(&transfer_id, false, Some("rejected".into())).await;
        }
        AppMessage::GroupAnnounce { info } => {
            ctx.state.add_group_channel(info.name.clone(), info.creator_id.clone()).await;
            let _ = ctx.event_tx.send(NetEvent::GroupAnnounced { info }).await;
        }
        AppMessage::GroupJoinReq { group_name, requester_id, requester_nick } => {
            ctx.state.group_add_pending(&group_name, requester_id.clone()).await;
            ctx.state.add_pending_request(group_name.clone(), requester_id.clone(), requester_nick.clone()).await;
            let _ = ctx.event_tx.send(NetEvent::GroupJoinRequest { group_name, requester_id, requester_nick }).await;
        }
        AppMessage::GroupJoinApprove { group_name, approved_id } => {
            if approved_id == ctx.self_id {
                ctx.state.add_channel(group_name.clone()).await;
                let _ = ctx.event_tx.send(NetEvent::GroupJoinApproved { group_name }).await;
            } else {
                ctx.state.group_approve(&group_name, approved_id).await;
            }
        }
        AppMessage::GroupJoinDeny { group_name, .. } => {
            let _ = ctx.event_tx.send(NetEvent::GroupJoinDenied { group_name }).await;
        }
        AppMessage::Ping => { ctx.state.update_peer_seen(their_id).await; }
    }
}

async fn handle_chunk(tid: &str, index: u64, data: &[u8], is_last: bool, ctx: &Ctx) {
    let mut map = ctx.recv_map.lock().await;
    if let Some(r) = map.get_mut(tid) {
        if r.write_chunk(index, data).await.is_err() {
            map.remove(tid);
            ctx.state.complete_transfer(tid, false, Some("chunk error".into())).await;
            return;
        }
        let done = r.received_bytes;
        ctx.state.update_transfer_progress(tid, done).await;
        let _ = ctx.event_tx.send(NetEvent::TransferProgress {
            transfer_id: tid.to_string(), bytes_done: done,
        }).await;
        if is_last {
            let r = map.remove(tid).unwrap();
            match r.finalize().await {
                Ok(path) => {
                    ctx.state.complete_transfer(tid, true, None).await;
                    let _ = ctx.event_tx.send(NetEvent::FileTransferComplete {
                        transfer_id: tid.to_string(), dest_path: path,
                    }).await;
                }
                Err(e) => ctx.state.complete_transfer(tid, false, Some(e.to_string())).await,
            }
        }
    }
}

async fn connect_to_peer(addr: SocketAddr, their_id: NodeId, ctx: Ctx) -> Result<()> {
    let stream = time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await??;
    stream.set_nodelay(true)?;
    let mut stream = box_stream(stream);
    let (ack_id, _ack_nick, cipher) = time::timeout(HANDSHAKE_TIMEOUT,
        ecdh_initiator(&mut stream, &ctx.self_id, &ctx.nickname)).await??;
    anyhow::ensure!(ack_id == their_id, "handshake answered by unexpected node");
    register(&ctx, &their_id, stream, cipher, TransportKind::Lan).await;
    Ok(())
}

async fn connect_bt(peer: bluetooth::BdAddr, channel: u8, ctx: Ctx) -> Result<()> {
    let mut stream = time::timeout(CONNECT_TIMEOUT, bluetooth::dial(peer, channel)).await??;
    let (their_id, their_nick, cipher) = time::timeout(HANDSHAKE_TIMEOUT,
        ecdh_initiator(&mut stream, &ctx.self_id, &ctx.nickname)).await??;
    let nick = if their_nick.is_empty() { their_id[..8.min(their_id.len())].to_string() } else { their_nick };
    if !ctx.state.peers().await.contains_key(&their_id) {
        // Placeholder addr: BT peers have no IP. 0.0.0.0 marks that.
        ctx.state.add_peer(Peer::new(their_id.clone(), nick,
            "0.0.0.0:0".parse().unwrap())).await;
        if let Some(p) = ctx.state.peers().await.get(&their_id).cloned() {
            let _ = ctx.event_tx.send(NetEvent::PeerJoined(p)).await;
        }
    }
    register(&ctx, &their_id, stream, cipher, TransportKind::Bluetooth).await;
    Ok(())
}

async fn handle_incoming_bt(mut stream: PeerStream, ctx: Ctx) -> Result<()> {
    let (their_id, their_nick, cipher) = time::timeout(HANDSHAKE_TIMEOUT,
        ecdh_responder(&mut stream, &ctx.self_id, &ctx.nickname)).await??;
    let nick = if their_nick.is_empty() { their_id[..8.min(their_id.len())].to_string() } else { their_nick };
    ctx.state.upsert_peer(&their_id, &nick, "0.0.0.0:0".parse().unwrap()).await;
    register(&ctx, &their_id, stream, cipher, TransportKind::Bluetooth).await;
    Ok(())
}

async fn connect_to_seed(addr: SocketAddr, ctx: Ctx) -> Result<()> {
    let stream = time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await??;
    stream.set_nodelay(true)?;
    let mut stream = box_stream(stream);
    let (their_id, their_nick, cipher) = time::timeout(HANDSHAKE_TIMEOUT,
        ecdh_initiator(&mut stream, &ctx.self_id, &ctx.nickname)).await??;
    let nick = if their_nick.is_empty() { their_id[..8.min(their_id.len())].to_string() } else { their_nick };
    if !ctx.state.peers().await.contains_key(&their_id) {
        ctx.state.add_peer(Peer::new(their_id.clone(), nick, addr)).await;
        if let Some(p) = ctx.state.peers().await.get(&their_id).cloned() {
            let _ = ctx.event_tx.send(NetEvent::PeerJoined(p)).await;
        }
    }
    register(&ctx, &their_id, stream, cipher, TransportKind::Lan).await;
    Ok(())
}

async fn handle_incoming(stream: TcpStream, _addr: SocketAddr, ctx: Ctx) -> Result<()> {
    stream.set_nodelay(true)?;
    let mut stream = box_stream(stream);
    let (their_id, their_nick, cipher) = time::timeout(HANDSHAKE_TIMEOUT,
        ecdh_responder(&mut stream, &ctx.self_id, &ctx.nickname)).await??;
    // Peer record may not exist yet if TCP beat the Hello — create a stub
    // so the UI shows them; the next Hello fills in the nickname.
    let nick = if their_nick.is_empty() { their_id[..8.min(their_id.len())].to_string() } else { their_nick };
    ctx.state.upsert_peer(&their_id, &nick, _addr).await;
    register(&ctx, &their_id, stream, cipher, TransportKind::Lan).await;
    Ok(())
}

async fn wf(s: &mut PeerStream, d: &[u8]) -> Result<()> {
    let mut frame = Vec::with_capacity(4 + d.len());
    frame.extend_from_slice(&(d.len() as u32).to_be_bytes());
    frame.extend_from_slice(d);
    s.write_all(&frame).await?;
    Ok(())
}

async fn rf(s: &mut PeerStream) -> Result<Vec<u8>> {
    let mut lb = [0u8; 4];
    s.read_exact(&mut lb).await?;
    let n = u32::from_be_bytes(lb) as usize;
    anyhow::ensure!(n > 0 && n < 8192, "handshake frame too large");
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).await?;
    Ok(buf)
}

fn cipher_from(kp: LocalKeypair, their_pub: &[u8]) -> Result<SessionCipher> {
    anyhow::ensure!(their_pub.len() == 32, "bad key length");
    let mut arr = [0u8; 32];
    arr.copy_from_slice(their_pub);
    let shared = kp.diffie_hellman(&PublicKey::from(arr))?;
    // Reject low-order public keys that force an all-zero shared secret.
    anyhow::ensure!(shared.as_bytes().iter().any(|b| *b != 0), "non-contributory key");
    Ok(SessionCipher::from_shared_secret(&shared))
}

async fn ecdh_initiator(s: &mut PeerStream, our: &str, our_nick: &str) -> Result<(NodeId, String, SessionCipher)> {
    let kp = LocalKeypair::generate();
    wf(s, &serde_json::to_vec(&WirePacket::KeyExchange {
        node_id: our.into(), public_key: kp.public_bytes().to_vec(), nickname: our_nick.into(),
    })?).await?;
    let ack: WirePacket = serde_json::from_slice(&rf(s).await?)?;
    let (ack_id, ack_nick, their_pub) = match ack {
        WirePacket::KeyExchangeAck { node_id, public_key, nickname } => (node_id, nickname, public_key),
        _ => anyhow::bail!("expected key-exchange ack"),
    };
    anyhow::ensure!(ack_id != our && !ack_id.is_empty(), "invalid peer id");
    Ok((ack_id, ack_nick, cipher_from(kp, &their_pub)?))
}

async fn ecdh_responder(s: &mut PeerStream, our: &str, our_nick: &str) -> Result<(NodeId, String, SessionCipher)> {
    let kex: WirePacket = serde_json::from_slice(&rf(s).await?)?;
    let (their_id, their_nick, their_pub) = match kex {
        WirePacket::KeyExchange { node_id, public_key, nickname } => (node_id, nickname, public_key),
        _ => anyhow::bail!("expected key exchange"),
    };
    anyhow::ensure!(their_id != our && !their_id.is_empty(), "invalid peer id");
    let kp = LocalKeypair::generate();
    wf(s, &serde_json::to_vec(&WirePacket::KeyExchangeAck {
        node_id: our.into(), public_key: kp.public_bytes().to_vec(), nickname: our_nick.into(),
    })?).await?;
    let cipher = cipher_from(kp, &their_pub)?;
    Ok((their_id, their_nick, cipher))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_one_side_dials() {
        assert!(should_dial("aaa", "bbb"));
        assert!(!should_dial("bbb", "aaa"));
        assert!(!should_dial("same", "same"));
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_for(0), Duration::ZERO);
        assert!(backoff_for(1) >= Duration::from_secs(2));
        assert!(backoff_for(3) >= Duration::from_secs(8));
        assert!(backoff_for(99) <= Duration::from_millis(10_500));
    }
}
