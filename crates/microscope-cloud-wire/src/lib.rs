//! Shared wire DTOs, TLS 1.3 helpers, selection rule matchers, agent CLI
//! arguments, and cryptographic/clock utilities shared by `microscope-cli`,
//! `microscope-telemetry`, and `microscope-agent`.

#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::digest::{SHA256, digest};

#[cfg(feature = "cli")]
pub mod args;
pub mod select;
#[cfg(feature = "tls")]
pub mod tls;
pub mod wire;

#[cfg(feature = "cli")]
pub use args::{AgentArgs, AgentCommand};
#[cfg(feature = "tls")]
pub use tls::{tls_config, tls13_crypto_provider};
pub use wire::{
    AgentKind, BootId, Cloud, ENROLL_KEY_LEN, EnrollKey, EnrollKeyError, EnrollRequest, ErrorBody,
    ErrorCode, Interface, Inventory, InventoryHash, KeyAlg, KeyPair, Kubernetes, Network, Previous,
    PreviousReason, PreviousRun, Primary, PublicKey, RefreshRequest, RekeyRequest, Signature,
    TokenResponse, fingerprint,
};

/// Lowercase hex-encoded SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    let mut out = String::with_capacity(sum.as_ref().len() * 2);
    for byte in sum.as_ref() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Current wall-clock Unix timestamp in whole seconds (0 before the epoch).
#[must_use]
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Current wall-clock Unix timestamp in nanoseconds (0 before the epoch).
#[must_use]
pub fn unix_now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
        })
}
