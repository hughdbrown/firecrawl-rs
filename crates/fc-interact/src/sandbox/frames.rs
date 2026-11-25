//! The frame protocol between ferrocrawl and the sandbox shim (`deploy/sandbox/runner/shim.mjs`),
//! carried on the container's stdin and stdout.
//!
//! `u32` length of everything after it, `u8` type, `u32` id, payload; big endian. Everything
//! coming out of the container is untrusted: the shim runs as the same user as the code.

use tokio::io::{AsyncRead, AsyncReadExt};

/// Largest payload in either direction.
pub const MAX_PAYLOAD: usize = 1024 * 1024;
const HEADER: usize = 5;

/// Frame types.
pub mod kind {
    /// To the box: run a snippet (payload: JSON).
    pub const RUN: u8 = 1;
    /// To the box: kill the run.
    pub const KILL: u8 = 2;
    /// Both ways: stream bytes.
    pub const DATA: u8 = 3;
    /// Both ways: no more bytes in this direction.
    pub const END: u8 = 4;
    /// Both ways: the stream is gone.
    pub const RESET: u8 = 5;
    /// From the box: ready for runs.
    pub const READY: u8 = 16;
    /// From the box: output of a run.
    pub const STDOUT: u8 = 17;
    pub const STDERR: u8 = 18;
    /// From the box: the run ended (payload: JSON).
    pub const EXIT: u8 = 19;
    /// From the box: a new stream (payload: one service byte).
    pub const OPEN: u8 = 20;
}

/// One frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub id: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    /// Build a frame.
    pub fn new(kind: u8, id: u32, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            kind,
            id,
            payload: payload.into(),
        }
    }

    /// The bytes on the wire.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let length = u32::try_from(HEADER + self.payload.len()).unwrap_or(u32::MAX);
        let mut out = Vec::with_capacity(4 + HEADER + self.payload.len());
        out.extend_from_slice(&length.to_be_bytes());
        out.push(self.kind);
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Read one frame. `None` at the end of the stream, or when it stops making sense.
    pub async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> Option<Self> {
        let length = usize::try_from(reader.read_u32().await.ok()?).ok()?;
        if !(HEADER..=HEADER + MAX_PAYLOAD).contains(&length) {
            return None;
        }
        let kind = reader.read_u8().await.ok()?;
        let id = reader.read_u32().await.ok()?;
        let mut payload = vec![0; length - HEADER];
        reader.read_exact(&mut payload).await.ok()?;
        Some(Self { kind, id, payload })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip_and_nonsense_ends_the_stream() {
        let frames = [
            Frame::new(kind::READY, 0, Vec::new()),
            Frame::new(kind::DATA, 7, b"hello".to_vec()),
        ];
        let mut bytes: Vec<u8> = frames.iter().flat_map(Frame::encode).collect();
        bytes.extend_from_slice(&[0xff; 12]);
        let mut reader = bytes.as_slice();
        for frame in frames {
            assert_eq!(Frame::read(&mut reader).await, Some(frame));
        }
        assert_eq!(Frame::read(&mut reader).await, None, "absurd length");
        for bad in [&[0u8, 0, 0, 4, 1, 0, 0, 0, 0][..], &[0, 0, 0, 9, 3, 0], &[]] {
            assert_eq!(Frame::read(&mut &bad[..]).await, None, "{bad:?}");
        }
    }
}
