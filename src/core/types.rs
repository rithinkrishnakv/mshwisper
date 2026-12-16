use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

pub type NodeId = String;

// ── Peer ─────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Peer {
    pub id:         NodeId,
    pub nickname:   String,
    pub addr:       SocketAddr,
    pub subnet:     String,
    pub last_seen:  DateTime<Utc>,
    pub is_gateway: bool,
}
impl Peer {
    pub fn new(id: NodeId, nickname: String, addr: SocketAddr) -> Self {
        let subnet = subnet_from_addr(&addr);
        Self { id, nickname, addr, subnet, last_seen: Utc::now(), is_gateway: false }
    }
}

// ── Channel / Group ───────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct Channel {
    pub name:       String,
    pub messages:   Vec<Message>,
    pub unread:     usize,
    pub kind:       ChannelKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChannelKind {
    /// Open channel — anyone on the mesh can join by typing /join
    Open,
    /// Private group — must request to join; creator approves
    Group { creator_id: NodeId, members: Vec<NodeId>, pending: Vec<NodeId> },
}

impl Channel {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), messages: Vec::new(), unread: 0, kind: ChannelKind::Open }
    }
    pub fn new_group(name: impl Into<String>, creator_id: NodeId) -> Self {
        let creator = creator_id.clone();
        Self {
            name: name.into(),
            messages: Vec::new(),
            unread: 0,
            kind: ChannelKind::Group {
                creator_id,
                members: vec![creator],
                pending: Vec::new(),
            },
        }
    }
    #[allow(dead_code)]
    pub fn is_group(&self) -> bool { matches!(self.kind, ChannelKind::Group { .. }) }
    #[allow(dead_code)]
    pub fn is_member(&self, node_id: &str) -> bool {
        match &self.kind {
            ChannelKind::Open => true,
            ChannelKind::Group { members, .. } => members.iter().any(|m| m == node_id),
        }
    }
}

// ── Message ───────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub id:          String,
    pub sender_id:   NodeId,
    pub sender_nick: String,
    pub channel:     String,
    pub content:     MessageContent,
    pub timestamp:   DateTime<Utc>,
    pub status:      MessageStatus,
}

/// Delivery status — shown as tick marks (WhatsApp-style)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MessageStatus {
    /// Only exists locally (e.g. outgoing before any peer ack)
    Sending,
    /// Sent to at least one peer (single tick ✓)
    Sent,
    /// Delivered to all currently-connected peers (double tick ✓✓)
    Delivered,
    /// Read acknowledgement (not yet implemented — reserved)
    Read,
    /// System-generated, no tick shown
    System,
}

impl Message {
    pub fn chat(sid: &str, nick: &str, ch: &str, text: String) -> Self {
        Self {
            id: new_id(), sender_id: sid.into(), sender_nick: nick.into(),
            channel: ch.into(), content: MessageContent::Chat(text),
            timestamp: Utc::now(), status: MessageStatus::Sending,
        }
    }
    pub fn system(text: String) -> Self {
        Self {
            id: new_id(), sender_id: "system".into(), sender_nick: "system".into(),
            channel: "#general".into(), content: MessageContent::System(text),
            timestamp: Utc::now(), status: MessageStatus::System,
        }
    }
    pub fn command(sid: &str, nick: &str, ch: &str, cmd: String) -> Self {
        Self {
            id: new_id(), sender_id: sid.into(), sender_nick: nick.into(),
            channel: ch.into(), content: MessageContent::Command(cmd),
            timestamp: Utc::now(), status: MessageStatus::Sending,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum MessageContent {
    Chat(String),
    System(String),
    Command(String),
    FileOffer { name: String, size: u64, transfer_id: String },
}

// ── File Transfer ─────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct FileTransfer {
    pub id:          String,
    pub filename:    String,
    pub size:        u64,
    pub transferred: u64,
    pub direction:   TransferDirection,
    pub peer_nick:   String,
    pub status:      TransferStatus,
    /// When the offer was created — drives the real speed/ETA readout.
    pub started_at:  DateTime<Utc>,
}
impl FileTransfer {
    pub fn progress_pct(&self) -> u8 {
        if self.size == 0 { return 100; }
        ((self.transferred as f64 / self.size as f64) * 100.0).min(100.0) as u8
    }
    /// Measured average speed since the offer, bytes/sec. None until
    /// enough data/time has passed for the number to mean anything.
    pub fn speed_bps(&self, now: DateTime<Utc>) -> Option<f64> {
        speed_bps(self.transferred, (now - self.started_at).num_milliseconds())
    }
    pub fn eta_secs(&self, now: DateTime<Utc>) -> Option<u64> {
        eta_secs(self.size, self.transferred, self.speed_bps(now)?)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TransferDirection { Sending, Receiving }

#[derive(Clone, Debug, PartialEq)]
pub enum TransferStatus {
    Pending,
    Active,
    Complete,
    Failed(String),
}

pub fn speed_bps(transferred: u64, elapsed_ms: i64) -> Option<f64> {
    if transferred == 0 || elapsed_ms < 250 { return None; }
    Some(transferred as f64 / (elapsed_ms as f64 / 1000.0))
}
pub fn eta_secs(size: u64, transferred: u64, speed_bps: f64) -> Option<u64> {
    if speed_bps <= 0.0 || transferred >= size { return None; }
    Some(((size - transferred) as f64 / speed_bps).ceil() as u64)
}

// ── Group management wire messages ────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GroupInfo {
    pub name:       String,
    pub creator_id: NodeId,
    pub members:    Vec<NodeId>,
}

// ── Wire protocol ─────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum WirePacket {
    Hello          { node_id: NodeId, nickname: String, tcp_port: u16, is_gateway: bool,
                     #[serde(default)] reply: bool },
    KeyExchange    { node_id: NodeId, public_key: Vec<u8>, #[serde(default)] nickname: String },
    KeyExchangeAck { node_id: NodeId, public_key: Vec<u8>, #[serde(default)] nickname: String },
    Encrypted      { from_id: NodeId, nonce: Vec<u8>, ciphertext: Vec<u8> },
    /// Keepalive + latency probe. `ts_ms` is the sender's clock in ms;
    /// the peer echoes it in Pong so the sender measures real RTT.
    /// Old peers ignore the extra field and never Pong (latency = —).
    Ping           { node_id: NodeId, #[serde(default)] ts_ms: u64 },
    Pong           { node_id: NodeId, #[serde(default)] ts_ms: u64 },
    Goodbye        { node_id: NodeId },
}

/// Inner decrypted payload sent between peers
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum AppMessage {
    Chat(Message),
    /// Delivery acknowledgement for a message id
    Delivered      { msg_id: String },
    FileOffer      { name: String, size: u64, transfer_id: String, from_id: NodeId },
    FileAccept     { transfer_id: String },
    FileReject     { transfer_id: String },
    /// File data — inside the encrypted channel like everything else.
    /// Base64 keeps JSON overhead at ~33% instead of ~4x for a byte array.
    FileChunk      { transfer_id: String, chunk_index: u64, data_b64: String, is_last: bool },
    /// Group management
    GroupAnnounce  { info: GroupInfo },
    GroupJoinReq   { group_name: String, requester_id: NodeId, requester_nick: String },
    GroupJoinApprove { group_name: String, approved_id: NodeId },
    GroupJoinDeny  { group_name: String, denied_id: NodeId },
    Ping,
}

fn subnet_from_addr(addr: &SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) => { let o = v4.ip().octets(); format!("{}.{}.x.x", o[0], o[1]) }
        SocketAddr::V6(_)  => "IPv6".into(),
    }
}

pub fn new_id() -> String { uuid::Uuid::new_v4().to_string() }

#[cfg(test)]
mod tests {
    use super::{eta_secs, speed_bps};
    #[test]
    fn speed_and_eta_need_real_data() {
        assert_eq!(speed_bps(0, 5000), None);
        assert_eq!(speed_bps(1000, 100), None);
        assert_eq!(speed_bps(2000, 1000), Some(2000.0));
        assert_eq!(eta_secs(6000, 2000, 2000.0), Some(2));
        assert_eq!(eta_secs(2000, 2000, 2000.0), None);
    }
}
