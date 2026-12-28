//! Typed error enum for `microscope-telemetry`.

use std::fmt;

use microscope_data::object::ObjectError;

/// Crate-wide result alias for `microscope-telemetry`.
pub type Result<T> = std::result::Result<T, Error>;

/// Structured errors returned by telemetry receivers, decoders, normalizer,
/// and collector loops.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Nix(nix::Error),
    Protobuf(prost::DecodeError),
    PromProtobuf(prost::DecodeError),
    Json(serde_json::Error),
    SnappyHeader(snap::Error),
    SnappyDecompress(snap::Error),
    RemoteWriteTooLarge { actual: usize, max: usize },
    HttpScrape(Box<ureq::Error>),
    Regex(regex::Error),
    Object(ObjectError),
    PostTooLarge { actual: usize, max: usize },
    IntegerOverflow(std::num::TryFromIntError),
    Sink(Box<dyn std::error::Error + Send + Sync>),
    Lifecycle(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// Wraps a sink-specific error for [`crate::normalizer::TelemetrySink::emit`].
    pub fn sink(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Sink(err.into())
    }

    /// Wraps a pluggable lifecycle-source startup error.
    pub fn lifecycle(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Lifecycle(err.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Nix(e) => write!(f, "{e}"),
            Self::Protobuf(e) => write!(f, "{e}"),
            Self::PromProtobuf(e) => write!(f, "invalid Prometheus WriteRequest protobuf: {e}"),
            Self::Json(e) => write!(f, "{e}"),
            Self::SnappyHeader(e) => write!(f, "invalid snappy header: {e}"),
            Self::SnappyDecompress(e) => write!(f, "snappy decompress failed: {e}"),
            Self::RemoteWriteTooLarge { actual, max } => {
                write!(
                    f,
                    "remote write decompressed size {actual} exceeds cap {max}"
                )
            }
            Self::HttpScrape(e) => write!(f, "{e}"),
            Self::Regex(e) => write!(f, "{e}"),
            Self::Object(e) => write!(f, "{e}"),
            Self::PostTooLarge { actual, max } => {
                write!(
                    f,
                    "telemetry part ({actual} bytes) exceeds post limit ({max} bytes)"
                )
            }
            Self::IntegerOverflow(e) => write!(f, "{e}"),
            Self::Sink(e) | Self::Lifecycle(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Nix(e) => Some(e),
            Self::Protobuf(e) | Self::PromProtobuf(e) => Some(e),
            Self::Json(e) => Some(e),
            Self::SnappyHeader(e) | Self::SnappyDecompress(e) => Some(e),
            Self::HttpScrape(e) => Some(e),
            Self::Regex(e) => Some(e),
            Self::Object(e) => Some(e),
            Self::IntegerOverflow(e) => Some(e),
            Self::Sink(e) | Self::Lifecycle(e) => Some(e.as_ref()),
            Self::RemoteWriteTooLarge { .. } | Self::PostTooLarge { .. } => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<nix::Error> for Error {
    fn from(e: nix::Error) -> Self {
        Self::Nix(e)
    }
}

impl From<prost::DecodeError> for Error {
    fn from(e: prost::DecodeError) -> Self {
        Self::Protobuf(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

impl From<ureq::Error> for Error {
    fn from(e: ureq::Error) -> Self {
        Self::HttpScrape(Box::new(e))
    }
}

impl From<regex::Error> for Error {
    fn from(e: regex::Error) -> Self {
        Self::Regex(e)
    }
}

impl From<ObjectError> for Error {
    fn from(e: ObjectError) -> Self {
        Self::Object(e)
    }
}

impl From<std::num::TryFromIntError> for Error {
    fn from(e: std::num::TryFromIntError) -> Self {
        Self::IntegerOverflow(e)
    }
}
