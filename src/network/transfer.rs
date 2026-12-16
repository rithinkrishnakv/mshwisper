//! Chunked file transfer over the encrypted mesh session.
//!
//! Flow:
//!   Sender:  /mshsend <peer> <path>
//!     → sends AppMessage::FileOffer to peer
//!     → peer replies AppMessage::FileAccept or FileReject
//!     → sender streams AppMessage::FileChunk packets — encrypted with the
//!       session cipher like chat, base64 inside the JSON (~33% overhead,
//!       vs ~4x for a raw byte array).
//!
//!   Receiver: popup → Y accepts → FileReceiver writes chunks to ~/Downloads/

use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::core::types::AppMessage;

pub const CHUNK_SIZE: usize = 64 * 1024; // 64 KB

/// Stream a file as FileChunk AppMessages into `tx`.
/// The caller encrypts + frames them. Returns total bytes sent.
///
/// `is_last` is decided from the file size up front, so empty files and
/// files whose size is an exact multiple of CHUNK_SIZE still terminate
/// (the old `n < CHUNK_SIZE` check hung both cases forever).
pub async fn send_file(
    path:        &str,
    transfer_id: String,
    tx:          mpsc::Sender<AppMessage>,
    progress_tx: mpsc::Sender<u64>,
) -> Result<u64> {
    let mut file  = tokio::fs::File::open(path).await?;
    let size      = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let mut index = 0u64;
    let mut total = 0u64;
    let mut buf   = vec![0u8; CHUNK_SIZE];

    loop {
        let mut filled = 0usize;
        while filled < CHUNK_SIZE {
            let n = file.read(&mut buf[filled..]).await?;
            if n == 0 { break; }
            filled += n;
        }
        total += filled as u64;
        let last = total >= size;
        tx.send(AppMessage::FileChunk {
            transfer_id: transfer_id.clone(),
            chunk_index: index,
            data_b64:    b64_encode(&buf[..filled]),
            is_last:     last,
        }).await.map_err(|_| anyhow::anyhow!("connection closed during transfer"))?;
        let _ = progress_tx.try_send(total);
        index += 1;
        if last { break; }
    }
    Ok(total)
}

/// Assembles incoming chunks and writes them to ~/Downloads/<filename>.
pub struct FileReceiver {
    pub transfer_id:    String,
    pub filename:       String,
    pub dest_path:      String,
    file:               tokio::fs::File,
    pub received_bytes: u64,
    expected_next:      u64,
}

impl FileReceiver {
    pub async fn new(transfer_id: String, filename: String) -> Result<Self> {
        let dest = downloads_path(&filename);
        if let Some(parent) = std::path::Path::new(&dest).parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = tokio::fs::File::create(&dest).await?;
        Ok(Self { transfer_id, filename, dest_path: dest, file, received_bytes: 0, expected_next: 0 })
    }

    pub async fn write_chunk(&mut self, index: u64, data: &[u8]) -> Result<()> {
        if index != self.expected_next {
            anyhow::bail!("Out-of-order chunk: expected {} got {}", self.expected_next, index);
        }
        self.file.write_all(data).await?;
        self.received_bytes += data.len() as u64;
        self.expected_next  += 1;
        Ok(())
    }

    pub async fn finalize(mut self) -> Result<String> {
        self.file.flush().await?;
        Ok(self.dest_path)
    }
}

/// Strip path components a peer put in the filename — `../../.bashrc`
/// must land in Downloads as `bashrc`, nowhere else.
pub fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("file");
    let cleaned: String = base.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() { "file".to_string() } else { trimmed.to_string() }
}

/// Cross-platform path to the user's Downloads directory.
pub fn downloads_path(filename: &str) -> String {
    let filename = sanitize_filename(filename);
    #[cfg(target_os = "windows")]
    {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOMEPATH"))
            .unwrap_or_else(|_| "C:\\Users\\Public".into());
        format!("{}\\Downloads\\{}", home, filename)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        format!("{}/Downloads/{}", home, filename)
    }
}

// ── Minimal base64 (RFC 4648, padded) — avoids a dependency for one job ─────

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(B64[(b[0] >> 2) as usize] as char);
        out.push(B64[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 { B64[(((b[1] & 0xf) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[(b[2] & 0x3f) as usize] as char } else { '=' });
    }
    out
}

pub fn b64_decode(s: &str) -> Result<Vec<u8>> {
    fn val(c: u8) -> Result<u32> {
        match c {
            b'A'..=b'Z' => Ok((c - b'A') as u32),
            b'a'..=b'z' => Ok((c - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((c - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => anyhow::bail!("invalid base64"),
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() == 1 { anyhow::bail!("invalid base64 length"); }
        let mut acc = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            acc |= val(*c)? << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if chunk.len() > 2 { out.push((acc >> 8) as u8); }
        if chunk.len() > 3 { out.push(acc as u8); }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64_roundtrip() {
        for len in [0usize, 1, 2, 3, 4, 5, 63, 64, 65, 1024] {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 % 256) as u8).collect();
            assert_eq!(b64_decode(&b64_encode(&data)).unwrap(), data, "len {len}");
        }
        assert_eq!(b64_encode(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn sanitize_blocks_traversal() {
        assert_eq!(sanitize_filename("../../.bashrc"), "bashrc");
        assert_eq!(sanitize_filename("..\\..\\evil.exe"), "evil.exe");
        assert_eq!(sanitize_filename("/etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("report.pdf"), "report.pdf");
        assert_eq!(sanitize_filename("..."), "file");
        assert_eq!(sanitize_filename(""), "file");
    }

    #[tokio::test]
    async fn send_file_terminates_on_exact_multiple_and_empty() {
        for size in [0usize, CHUNK_SIZE, CHUNK_SIZE * 2] {
            let path = std::env::temp_dir().join(format!("mshwisper-test-{size}.bin"));
            std::fs::write(&path, vec![7u8; size]).unwrap();
            let (tx, mut rx) = mpsc::channel::<AppMessage>(64);
            let (ptx, _prx) = mpsc::channel::<u64>(64);
            let total = send_file(path.to_str().unwrap(), "t".into(), tx, ptx).await.unwrap();
            assert_eq!(total, size as u64);
            let mut last_seen = false;
            let mut got = 0usize;
            while let Ok(msg) = rx.try_recv() {
                if let AppMessage::FileChunk { data_b64, is_last, .. } = msg {
                    got += b64_decode(&data_b64).unwrap().len();
                    last_seen = is_last;
                }
            }
            assert!(last_seen, "size {size} never sent is_last");
            assert_eq!(got, size);
            let _ = std::fs::remove_file(&path);
        }
    }
}
