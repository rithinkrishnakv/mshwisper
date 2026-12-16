/// TCP port for encrypted peer sessions (env-overridable for testing /
/// running two nodes on one machine; the Hello carries the real port).
pub const TCP_PORT: u16 = 47801;

pub fn tcp_port() -> u16 {
    std::env::var("MSHWISPER_TCP_PORT")
        .ok().and_then(|v| v.parse().ok()).unwrap_or(TCP_PORT)
}
