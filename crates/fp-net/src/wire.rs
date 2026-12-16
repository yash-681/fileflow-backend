//! Wire protocol: length-prefixed postcard frames inside TLS.
//!
//! A connection starts with `Hello` from the connecting side, answered by
//! `Hello` or `Reject`. What follows depends on `Purpose`:
//! - Probe: nothing (used by manual add).
//! - Pair: each side sends `PairDecision` once its user has compared codes.
//! - Transfer: `Offer` → `OfferReply` → `Plan` → per file `FileStart`,
//!   `Chunk`*, `FileEnd` (or `FileFailed`) → `AllSent` → `Done`. Either side
//!   may send `Cancel` (or `Reject` on an error) at any time.

use fp_core::dto::Os;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// File data chunk size.
pub const CHUNK: usize = 256 * 1024;
/// Largest frame accepted (a chunk plus framing; offers are bounded too).
pub const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    Probe,
    Pair,
    Transfer,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    pub name: String,
    pub os: Os,
    pub os_version: Option<String>,
    /// Port this device listens on, so the other side can connect back.
    pub port: u16,
    pub purpose: Purpose,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireItem {
    pub name: String,
    pub is_folder: bool,
    pub file_count: u32,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireFile {
    pub id: u32,
    /// '/'-separated path inside the transfer, e.g. "Design assets/logo.svg".
    pub rel_path: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub transfer_id: String,
    pub title: String,
    pub items: Vec<WireItem>,
    pub files: Vec<WireFile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Msg {
    Hello(Hello),
    /// Refusal or error, with an `E_*` code and a user-facing message.
    Reject {
        code: String,
        message: String,
    },
    PairDecision {
        accept: bool,
    },
    Offer(Offer),
    OfferReply {
        accept: bool,
    },
    /// Files the receiver doesn't want (skipped on conflict).
    Plan {
        skip: Vec<u32>,
    },
    FileStart {
        id: u32,
    },
    Chunk(Vec<u8>),
    FileEnd {
        blake3: [u8; 32],
    },
    /// The sender couldn't read this file (deleted, locked, ...).
    FileFailed {
        id: u32,
    },
    AllSent,
    /// Files that failed verification on the receiver.
    Done {
        failed: Vec<u32>,
    },
    Cancel,
}

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("connection error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame too large: {0} bytes")]
    TooLarge(usize),
    #[error("malformed message: {0}")]
    Decode(#[from] postcard::Error),
}

pub async fn write_msg<W: AsyncWrite + Unpin>(w: &mut W, msg: &Msg) -> Result<(), WireError> {
    let bytes = postcard::to_stdvec(msg)?;
    if bytes.len() > MAX_FRAME {
        return Err(WireError::TooLarge(bytes.len()));
    }
    w.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read_msg<R: AsyncRead + Unpin>(r: &mut R) -> Result<Msg, WireError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(WireError::TooLarge(len));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(postcard::from_bytes(&buf)?)
}

/// Read messages on a task of their own, so callers can wait for a message
/// and something else (a user decision, cancel) at the same time without
/// losing half-read frames. The channel ends after the first error.
pub fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut r: R,
) -> tokio::sync::mpsc::Receiver<Result<Msg, WireError>> {
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    tokio::spawn(async move {
        loop {
            let m = read_msg(&mut r).await;
            let stop = m.is_err();
            if tx.send(m).await.is_err() || stop {
                break;
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Garbage, truncated and oversized frames are errors, never panics or
    /// huge allocations.
    #[tokio::test]
    async fn hostile_frames_are_rejected() {
        // Simple deterministic PRNG so failures reproduce.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..2000 {
            let len = (next() % 300) as usize;
            let body: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let mut frame = (body.len() as u32).to_be_bytes().to_vec();
            frame.extend_from_slice(&body);
            if round % 3 == 0 {
                frame.truncate((next() as usize) % (frame.len() + 1)); // cut short
            }
            let _ = read_msg(&mut &frame[..]).await; // must not panic
        }
        // A length over the limit is refused before reading the body.
        let huge = ((MAX_FRAME as u32) + 1).to_be_bytes();
        assert!(read_msg(&mut &huge[..]).await.is_err());
        let max = u32::MAX.to_be_bytes();
        assert!(read_msg(&mut &max[..]).await.is_err());
        // Valid frames still round-trip after all that.
        let mut buf = Vec::new();
        write_msg(&mut buf, &Msg::Done { failed: vec![1, 2] })
            .await
            .unwrap();
        assert!(matches!(
            read_msg(&mut &buf[..]).await,
            Ok(Msg::Done { .. })
        ));
        // A valid frame with bytes flipped is an error or a different, valid message.
        for i in 0..buf.len() {
            let mut b = buf.clone();
            b[i] ^= 0xFF;
            let _ = read_msg(&mut &b[..]).await;
        }
    }

    #[tokio::test]
    async fn round_trip_and_limits() {
        let (mut a, mut b) = tokio::io::duplex(1 << 20);
        let msgs = vec![
            Msg::Hello(Hello {
                protocol: 1,
                name: "Mac".into(),
                os: Os::Macos,
                os_version: None,
                port: 47800,
                purpose: Purpose::Pair,
            }),
            Msg::Chunk(vec![7u8; CHUNK]),
            Msg::FileEnd { blake3: [1; 32] },
            Msg::Done { failed: vec![3] },
        ];
        for m in &msgs {
            write_msg(&mut a, m).await.unwrap();
        }
        for m in &msgs {
            assert_eq!(&read_msg(&mut b).await.unwrap(), m);
        }
        // A hostile length prefix is refused before allocating.
        a.write_all(&(u32::MAX).to_be_bytes()).await.unwrap();
        assert!(matches!(
            read_msg(&mut b).await,
            Err(WireError::TooLarge(_))
        ));
    }
}
