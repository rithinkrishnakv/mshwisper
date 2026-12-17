//! Bluetooth Classic RFCOMM transport — v0.4 spike.
//!
//! Linux first, no new dependencies: RFCOMM is a plain `AF_BLUETOOTH`
//! stream socket, so the existing `socket2` dep + tokio `AsyncFd` is
//! enough. No BlueZ/dbus stack, no bluer — fewer moving parts, and the
//! code compiles in CI exactly as it runs.
//!
//! Honest spike limits:
//! - **Discovery is manual for now.** Set `MSHWISPER_BT=1` to listen and
//!   `MSHWISPER_BT_PEER=AA:BB:CC:DD:EE:FF` to dial a known, already-paired
//!   device. SDP service-record browse (scan for the mshwisper UUID) is
//!   the next step; pairing itself stays OS-owned.
//! - **Windows is not implemented yet.** WinSock `AF_BTH` is the route,
//!   but it can't be compile-checked from the Linux CI/dev box, so it
//!   ships as an honest stub instead of untested code.
//! - **Termux/Android:** no direct BT socket access — out of scope.
//! - Needs a real BT adapter + BlueZ running. In VirtualBox that means
//!   USB passthrough; NAT will not expose the host radio. Without an
//!   adapter the listener fails soft and LAN mesh is unaffected.
//! - ~10 m range, throughput far below Wi-Fi: chat yes, big files slow.

use anyhow::Result;

use crate::network::transport::PeerStream;

/// Fixed RFCOMM channel both sides agree on (SDP will advertise this
/// once discovery lands; until then it must match on both nodes).
pub const RFCOMM_CHANNEL: u8 = 22;

/// Service UUID reserved for the future SDP record. Discovery will scan
/// for this and ignore every other Bluetooth device.
pub const SERVICE_UUID: &str = "6d736877-6973-7065-7200-000000000001"; // "mshwisper" hex-ish

/// A Bluetooth device address (BD_ADDR), stored in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BdAddr(pub [u8; 6]);

impl BdAddr {
    pub fn parse(s: &str) -> Result<Self> {
        let parts: Vec<&str> = s.trim().split(':').collect();
        anyhow::ensure!(parts.len() == 6, "BD_ADDR must look like AA:BB:CC:DD:EE:FF");
        let mut bytes = [0u8; 6];
        for (i, p) in parts.iter().enumerate() {
            anyhow::ensure!(p.len() == 2, "BD_ADDR groups are 2 hex digits");
            bytes[i] = u8::from_str_radix(p, 16)
                .map_err(|_| anyhow::anyhow!("BD_ADDR group {p:?} is not hex"))?;
        }
        anyhow::ensure!(bytes != [0; 6], "BD_ADDR 00:00:00:00:00:00 is not a device");
        Ok(Self(bytes))
    }

    /// Kernel `bdaddr_t` is little-endian: reversed vs display order.
    pub fn to_kernel(self) -> [u8; 6] {
        let mut b = self.0;
        b.reverse();
        b
    }
    pub fn from_kernel(mut b: [u8; 6]) -> Self {
        b.reverse();
        Self(b)
    }
}

impl std::fmt::Display for BdAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let b = self.0;
        write!(f, "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
               b[0], b[1], b[2], b[3], b[4], b[5])
    }
}

/// Spike configuration from the environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BtConfig {
    /// Listen for incoming RFCOMM sessions.
    pub listen: bool,
    /// Dial this paired device (retried with backoff by the mesh loop).
    pub peer: Option<BdAddr>,
    pub channel: u8,
}

impl BtConfig {
    pub fn from_env() -> Self {
        let listen = std::env::var("MSHWISPER_BT")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let peer = std::env::var("MSHWISPER_BT_PEER").ok()
            .and_then(|v| BdAddr::parse(&v).ok());
        let channel = std::env::var("MSHWISPER_BT_CHANNEL").ok()
            .and_then(|v| v.parse::<u8>().ok())
            .filter(|c| (1..=30).contains(c))
            .unwrap_or(RFCOMM_CHANNEL);
        // Dialling implies listening: the peer may dial back after a drop.
        Self { listen: listen || peer.is_some(), peer, channel }
    }
    pub fn enabled(&self) -> bool { self.listen || self.peer.is_some() }
}

// ── Linux RFCOMM via raw AF_BLUETOOTH sockets ───────────────────────────────

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::io;
    use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd};
    use tokio::io::unix::AsyncFd;

    const AF_BLUETOOTH: i32 = 31;
    const BTPROTO_RFCOMM: i32 = 3;

    /// `struct sockaddr_rc` from BlueZ headers.
    #[repr(C)]
    struct SockaddrRc {
        rc_family: u16,
        rc_bdaddr: [u8; 6],
        rc_channel: u8,
    }

    fn sock_addr(addr: BdAddr, channel: u8) -> socket2::SockAddr {
        let rc = SockaddrRc {
            rc_family: AF_BLUETOOTH as u16,
            rc_bdaddr: addr.to_kernel(),
            rc_channel: channel,
        };
        // SAFETY: storage is zeroed, then we copy a correctly-sized
        // sockaddr_rc into it and pass its real length.
        unsafe {
            let mut storage: libc_sockaddr_storage = std::mem::zeroed();
            std::ptr::copy_nonoverlapping(
                &rc as *const SockaddrRc as *const u8,
                &mut storage as *mut _ as *mut u8,
                std::mem::size_of::<SockaddrRc>(),
            );
            // Target type (libc::sockaddr_storage, 128 bytes) is inferred
            // from SockAddr::new; our mirror has the same size/alignment.
            #[allow(clippy::missing_transmute_annotations)]
            socket2::SockAddr::new(
                std::mem::transmute(storage),
                std::mem::size_of::<SockaddrRc>() as u32,
            )
        }
    }

    // socket2 re-exports its storage type only through SockAddr::new's
    // signature; mirror the layout (128 bytes, 8-aligned) instead of
    // pulling in libc just for one struct.
    #[repr(C)]
    struct libc_sockaddr_storage {
        _align: [u64; 16],
    }

    fn rfcomm_socket() -> io::Result<socket2::Socket> {
        socket2::Socket::new(
            socket2::Domain::from(AF_BLUETOOTH),
            socket2::Type::STREAM,
            Some(socket2::Protocol::from(BTPROTO_RFCOMM)),
        )
    }

    /// Async wrapper: RFCOMM fd driven by tokio readiness.
    pub struct BtStream {
        fd: AsyncFd<std::os::unix::net::UnixStream>,
    }

    impl BtStream {
        fn from_socket(sock: socket2::Socket) -> io::Result<Self> {
            sock.set_nonblocking(true)?;
            // SAFETY: fd is a live connected stream socket; UnixStream is
            // only used as an fd owner + read/write vehicle here.
            let std_stream = unsafe {
                std::os::unix::net::UnixStream::from_raw_fd(sock.into_raw_fd())
            };
            Ok(Self { fd: AsyncFd::new(std_stream)? })
        }
    }

    impl tokio::io::AsyncRead for BtStream {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            loop {
                let mut guard = match self.fd.poll_read_ready(cx) {
                    std::task::Poll::Ready(Ok(g)) => g,
                    std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                };
                let unfilled = buf.initialize_unfilled();
                match guard.try_io(|inner| {
                    use std::io::Read;
                    (&*inner.get_ref()).read(unfilled)
                }) {
                    Ok(Ok(n)) => {
                        buf.advance(n);
                        return std::task::Poll::Ready(Ok(()));
                    }
                    Ok(Err(e)) => return std::task::Poll::Ready(Err(e)),
                    Err(_would_block) => continue,
                }
            }
        }
    }

    impl tokio::io::AsyncWrite for BtStream {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            loop {
                let mut guard = match self.fd.poll_write_ready(cx) {
                    std::task::Poll::Ready(Ok(g)) => g,
                    std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                };
                match guard.try_io(|inner| {
                    use std::io::Write;
                    (&*inner.get_ref()).write(buf)
                }) {
                    Ok(res) => return std::task::Poll::Ready(res),
                    Err(_would_block) => continue,
                }
            }
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(())) // stream socket: nothing buffered here
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            let _ = self.fd.get_ref().shutdown(std::net::Shutdown::Write);
            std::task::Poll::Ready(Ok(()))
        }
    }

    pub struct BtListener {
        fd: AsyncFd<std::os::unix::net::UnixStream>,
    }

    impl BtListener {
        pub fn bind(channel: u8) -> io::Result<Self> {
            let sock = rfcomm_socket()?;
            // BDADDR_ANY = all zero.
            sock.bind(&sock_addr(BdAddr([0; 6]), channel))?;
            sock.listen(4)?;
            sock.set_nonblocking(true)?;
            // SAFETY: as in BtStream — fd owner only.
            let std_stream = unsafe {
                std::os::unix::net::UnixStream::from_raw_fd(sock.into_raw_fd())
            };
            Ok(Self { fd: AsyncFd::new(std_stream)? })
        }

        pub async fn accept(&self) -> io::Result<PeerStream> {
            loop {
                let mut guard = self.fd.readable().await?;
                match guard.try_io(|inner| {
                    // accept4 via socket2 on a borrowed fd.
                    let borrowed = unsafe {
                        socket2::Socket::from_raw_fd(inner.get_ref().as_raw_fd())
                    };
                    let res = borrowed.accept();
                    std::mem::forget(borrowed); // listener fd stays ours
                    res
                }) {
                    Ok(Ok((sock, _addr))) => {
                        // socket2 can't expose a raw RFCOMM peer address;
                        // identity comes from the ECDH handshake anyway.
                        let stream = BtStream::from_socket(sock)?;
                        return Ok(crate::network::transport::box_stream(stream));
                    }
                    Ok(Err(e)) => return Err(e),
                    Err(_would_block) => continue,
                }
            }
        }
    }

    pub async fn dial(peer: BdAddr, channel: u8) -> io::Result<PeerStream> {
        let sock = rfcomm_socket()?;
        sock.set_nonblocking(true)?;
        match sock.connect(&sock_addr(peer, channel)) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc_einprogress()) => {
                // Wait for writability, then check SO_ERROR.
                let stream = BtStream::from_socket(sock)?;
                let _guard = stream.fd.writable().await?;
                let err = stream.fd.get_ref().take_error()?;
                if let Some(e) = err { return Err(e); }
                return Ok(crate::network::transport::box_stream(stream));
            }
            Err(e) => return Err(e),
        }
        let stream = BtStream::from_socket(sock)?;
        Ok(crate::network::transport::box_stream(stream))
    }

    fn libc_einprogress() -> i32 { 115 } // EINPROGRESS on Linux
}

#[cfg(target_os = "linux")]
pub use imp::BtListener;

#[cfg(target_os = "linux")]
pub async fn dial(peer: BdAddr, channel: u8) -> Result<PeerStream> {
    Ok(imp::dial(peer, channel).await?)
}

// ── Non-Linux stub (Windows AF_BTH is the next spike) ───────────────────────

#[cfg(not(target_os = "linux"))]
pub struct BtListener;

#[cfg(not(target_os = "linux"))]
impl BtListener {
    pub fn bind(_channel: u8) -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Bluetooth RFCOMM is Linux-only in this spike (Windows AF_BTH next)",
        ))
    }
    pub async fn accept(&self) -> std::io::Result<PeerStream> {
        std::future::pending().await
    }
}

#[cfg(not(target_os = "linux"))]
pub async fn dial(_peer: BdAddr, _channel: u8) -> Result<PeerStream> {
    anyhow::bail!("Bluetooth RFCOMM is Linux-only in this spike (Windows AF_BTH next)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bdaddr_parse_format_roundtrip() {
        let a = BdAddr::parse("AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(a.to_string(), "AA:BB:CC:DD:EE:FF");
        assert_eq!(BdAddr::parse("aa:bb:cc:dd:ee:ff").unwrap(), a);
        // Kernel order is reversed.
        assert_eq!(a.to_kernel(), [0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA]);
        assert_eq!(BdAddr::from_kernel(a.to_kernel()), a);
    }

    #[test]
    fn bdaddr_rejects_garbage() {
        for bad in ["", "AA:BB:CC", "GG:BB:CC:DD:EE:FF", "00:00:00:00:00:00",
                    "AABBCCDDEEFF", "AA:BB:CC:DD:EE:FF:00"] {
            assert!(BdAddr::parse(bad).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn config_defaults_off() {
        let c = BtConfig::default();
        assert!(!c.enabled());
        assert_eq!(c.channel, 0); // Default; from_env applies RFCOMM_CHANNEL
    }
}
