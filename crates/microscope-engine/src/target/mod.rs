//! Platform-neutral target traits, capabilities, and signal tables.

pub mod capability;
pub mod signals;

pub use capability::{
    HardwareLayout, MacosVersionTier, PlatformCapabilities, Support, WatchTiming,
    classify_macos_version,
};
pub use signals::{Signal, SignalPolicies, describe, describe_for};
