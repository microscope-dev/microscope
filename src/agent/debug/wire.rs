//! The records the agent and services trade on the debug tunnel.
//!
//! Each is a kind byte, a little-endian u32 page id, a little-endian u32 length, and that many
//! bytes. services keeps the same codec in `src/agent_protocol/debug.rs`; the tests here check
//! the same bytes.

use serde::{Deserialize, Serialize};

#[must_use]
pub fn down_path(session: u64) -> String {
    format!("/api/agent/v1/debug/{session}/down")
}

#[must_use]
pub fn up_path(session: u64) -> String {
    format!("/api/agent/v1/debug/{session}/up")
}

/// Bounds every record, so services cannot make the agent allocate much on one length field.
pub const MAX_RECORD: usize = 16 * 1024 * 1024;
const HEADER: usize = 9;

/// A session a poll names for this agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directive {
    pub session: u64,
    pub pid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Control,
    View,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Down {
    Join { page: u32, role: Role },
    Text { page: u32, text: Vec<u8> },
    Leave { page: u32 },
    End { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Up {
    Attached,
    Ended { reason: String },
    Text { page: u32, text: Vec<u8> },
    Binary { page: u32, bytes: Vec<u8> },
}

impl Up {
    /// Bytes this record takes on the wire.
    #[must_use]
    pub const fn size(&self) -> usize {
        HEADER
            + match self {
                Self::Attached => 0,
                Self::Ended { reason } => reason.len(),
                Self::Text { text, .. } => text.len(),
                Self::Binary { bytes, .. } => bytes.len(),
            }
    }
}

const JOIN: u8 = 1;
const TEXT_DOWN: u8 = 2;
const LEAVE: u8 = 3;
const END: u8 = 4;
const ATTACHED: u8 = 16;
const ENDED: u8 = 17;
const TEXT_UP: u8 = 18;
const BINARY_UP: u8 = 19;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Malformed {
    #[error("a debug record is cut short")]
    Short,
    #[error("a debug record is too long")]
    TooLong,
    #[error("a debug record has an unknown kind")]
    Kind,
    #[error("a debug record has a bad payload")]
    Payload,
}

/// Decodes what services sent. Never panics, whatever the bytes.
pub fn decode_down(mut bytes: &[u8]) -> Result<Vec<Down>, Malformed> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let (header, rest) = bytes.split_at_checked(HEADER).ok_or(Malformed::Short)?;
        let [kind, p0, p1, p2, p3, l0, l1, l2, l3] = *header else {
            return Err(Malformed::Short);
        };
        let page = u32::from_le_bytes([p0, p1, p2, p3]);
        let len = usize::try_from(u32::from_le_bytes([l0, l1, l2, l3]))
            .map_err(|_| Malformed::TooLong)?;
        if len > MAX_RECORD {
            return Err(Malformed::TooLong);
        }
        let (payload, rest) = rest.split_at_checked(len).ok_or(Malformed::Short)?;
        out.push(match kind {
            JOIN => Down::Join {
                page,
                role: match payload {
                    [0] => Role::Control,
                    [1] => Role::View,
                    _ => return Err(Malformed::Payload),
                },
            },
            TEXT_DOWN => Down::Text {
                page,
                text: payload.to_vec(),
            },
            LEAVE => Down::Leave { page },
            END => Down::End {
                reason: std::str::from_utf8(payload)
                    .map_err(|_| Malformed::Payload)?
                    .to_owned(),
            },
            _ => return Err(Malformed::Kind),
        });
        bytes = rest;
    }
    Ok(out)
}

/// Encodes for services. A payload over [`MAX_RECORD`] is a bug in the caller.
#[must_use]
pub fn encode_up(ups: &[Up]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ups.iter().map(Up::size).sum());
    for up in ups {
        let (kind, page, payload): (u8, u32, &[u8]) = match up {
            Up::Attached => (ATTACHED, 0, &[]),
            Up::Ended { reason } => (ENDED, 0, reason.as_bytes()),
            Up::Text { page, text } => (TEXT_UP, *page, text),
            Up::Binary { page, bytes } => (BINARY_UP, *page, bytes),
        };
        assert!(
            payload.len() <= MAX_RECORD,
            "an up record is over the limit"
        );
        out.push(kind);
        out.extend_from_slice(&page.to_le_bytes());
        out.extend_from_slice(
            &u32::try_from(payload.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        out.extend_from_slice(payload);
    }
    out
}
