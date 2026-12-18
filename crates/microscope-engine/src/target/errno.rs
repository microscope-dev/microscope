//! OS-neutral errno representation for target control operations.

use std::fmt;

/// OS-neutral error code returned by low-level target control backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetErrno {
    EPERM,
    ESRCH,
    EIO,
    EAGAIN,
    EACCES,
    EFAULT,
    EINVAL,
    ECHILD,
    ENOSPC,
    Other(i32),
}

impl TargetErrno {
    #[must_use]
    pub const fn as_raw(self) -> i32 {
        match self {
            Self::EPERM => 1,
            Self::ESRCH => 3,
            Self::EIO => 5,
            Self::EAGAIN => 11,
            Self::EACCES => 13,
            Self::EFAULT => 14,
            Self::EINVAL => 22,
            Self::ECHILD => 10,
            Self::ENOSPC => 28,
            Self::Other(code) => code,
        }
    }
}

impl fmt::Display for TargetErrno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EPERM => f.write_str("EPERM: Operation not permitted"),
            Self::ESRCH => f.write_str("ESRCH: No such process"),
            Self::EIO => f.write_str("EIO: Input/output error"),
            Self::EAGAIN => f.write_str("EAGAIN: Resource temporarily unavailable"),
            Self::EACCES => f.write_str("EACCES: Permission denied"),
            Self::EFAULT => f.write_str("EFAULT: Bad address"),
            Self::EINVAL => f.write_str("EINVAL: Invalid argument"),
            Self::ECHILD => f.write_str("ECHILD: No child processes"),
            Self::ENOSPC => f.write_str("ENOSPC: No space left on device"),
            Self::Other(code) => write!(f, "OS error {code}"),
        }
    }
}

impl std::error::Error for TargetErrno {}
