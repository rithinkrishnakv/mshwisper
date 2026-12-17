//! Transport abstraction (v0.4 spike).
//!
//! A peer session is just a reliable byte stream: TCP on the LAN today,
//! Bluetooth Classic RFCOMM (SPP) as the fallback. Framing, ECDH,
//! AES-256-GCM, acks, outbox and file chunks are transport-agnostic and
//! ride on [`PeerStream`] unchanged — that is the whole point of picking
//! RFCOMM over BLE GATT (which is not a stream).
//!
//! Single-connection rule still applies per peer regardless of transport:
//! `register()` in mesh.rs keeps the first live session and drops any
//! duplicate, so a peer reachable on both LAN and BT ends up with exactly
//! one session (LAN wins in practice because discovery dials first).

use std::pin::Pin;
use tokio::io::{AsyncRead, AsyncWrite};

/// Which physical link a live session is riding on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    Lan,
    Bluetooth,
}

impl TransportKind {
    pub fn label(self) -> &'static str {
        match self {
            TransportKind::Lan => "WiFi",
            TransportKind::Bluetooth => "BT",
        }
    }
    /// Sidebar glyph: ≋ for WiFi mesh, β for Bluetooth.
    pub fn glyph(self) -> &'static str {
        match self {
            TransportKind::Lan => "≋",
            TransportKind::Bluetooth => "β",
        }
    }
}

/// Supertrait so TCP and RFCOMM erase to one boxed stream type.
pub trait PeerIo: AsyncRead + AsyncWrite + Send {}
impl<S: AsyncRead + AsyncWrite + Send> PeerIo for S {}

/// Boxed peer byte stream. TCP and RFCOMM both erase to this.
pub type PeerStream = Pin<Box<dyn PeerIo>>;

pub fn box_stream<S>(s: S) -> PeerStream
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    Box::pin(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_glyphs() {
        assert_eq!(TransportKind::Lan.label(), "WiFi");
        assert_eq!(TransportKind::Bluetooth.label(), "BT");
        assert_ne!(TransportKind::Lan.glyph(), TransportKind::Bluetooth.glyph());
    }

    #[tokio::test]
    async fn boxed_duplex_stream_roundtrips() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (a, b) = tokio::io::duplex(64);
        let mut a = box_stream(a);
        let mut b = box_stream(b);
        a.write_all(b"mshwisper").await.unwrap();
        let mut buf = [0u8; 9];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"mshwisper");
    }
}
