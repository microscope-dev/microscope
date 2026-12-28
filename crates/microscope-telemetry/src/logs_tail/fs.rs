//! File identity, checkpoints, fingerprinting, and confined `openat(..., O_NOFOLLOW)` FS abstraction.

use std::{
    fs::{self, File},
    io::{self, Read as _, Seek as _, SeekFrom},
    os::fd::AsFd as _,
    os::unix::fs::MetadataExt as _,
    path::{Component, Path},
};

use aws_lc_rs::digest::{SHA256, digest};
use nix::{
    fcntl::{OFlag, openat},
    sys::stat::Mode,
};

pub(super) const FINGERPRINT_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileCheckpoint {
    pub fingerprint: [u8; 32],
    pub dev: u64,
    pub ino: u64,
    pub offset: u64,
}

/// Abstract open file handle for the tailer state machine (real `File` or simulated).
#[expect(
    clippy::len_without_is_empty,
    reason = "file-handle abstraction mirrors std::fs::Metadata::len"
)]
pub trait TailHandle: Send {
    fn file_id(&self) -> io::Result<FileId>;
    fn len(&self) -> io::Result<u64>;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

/// Abstract filesystem for confined `openat(..., O_NOFOLLOW)` opening and statting.
pub trait TailFs: Send {
    type Handle: TailHandle;
    fn stat_path(&self, path: &Path) -> io::Result<FileId>;
    fn open_confined(&self, path: &Path) -> io::Result<Self::Handle>;
}

/// Real filesystem implementation using safe `nix::fcntl::openat(..., O_NOFOLLOW)`.
#[derive(Debug, Default)]
pub struct RealTailFs;

pub struct RealTailHandle {
    file: File,
    id: FileId,
}

impl TailHandle for RealTailHandle {
    fn file_id(&self) -> io::Result<FileId> {
        Ok(self.id)
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read(buf)
    }
}

/// Opens `path` component-by-component with `openat(..., O_NOFOLLOW)` so a
/// symlink swap inside `/var/log/pods` cannot escape confinement (zero `unsafe`).
pub fn open_confined_nofollow(path: &Path) -> io::Result<File> {
    let mut comps = path.components().peekable();
    let mut dir: File = if matches!(comps.peek(), Some(Component::RootDir)) {
        comps.next();
        File::open("/")?
    } else {
        File::open(".")?
    };

    while let Some(comp) = comps.next() {
        let Component::Normal(name) = comp else {
            continue;
        };
        let is_last = comps.peek().is_none();
        let flags = if is_last {
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK
        } else {
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
        };
        let fd = openat(dir.as_fd(), name, flags, Mode::empty()).map_err(io::Error::from)?;
        dir = File::from(fd);
    }
    if !dir.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular log file"));
    }
    Ok(dir)
}

impl TailFs for RealTailFs {
    type Handle = RealTailHandle;

    fn stat_path(&self, path: &Path) -> io::Result<FileId> {
        let meta = fs::symlink_metadata(path)?;
        Ok(FileId {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    fn open_confined(&self, path: &Path) -> io::Result<Self::Handle> {
        let file = open_confined_nofollow(path)?;
        let meta = file.metadata()?;
        Ok(RealTailHandle {
            file,
            id: FileId {
                dev: meta.dev(),
                ino: meta.ino(),
            },
        })
    }
}

pub(super) fn fingerprint_handle<H: TailHandle>(h: &mut H) -> io::Result<([u8; 32], usize)> {
    let mut head = [0_u8; FINGERPRINT_BYTES];
    let n = h.read_at(0, &mut head)?;
    let d = digest(&SHA256, &head[..n]);
    let mut out = [0_u8; 32];
    out.copy_from_slice(d.as_ref());
    Ok((out, n))
}

pub(super) fn prefix_matches<H: TailHandle>(
    h: &mut H,
    expected: [u8; 32],
    expected_len: usize,
) -> bool {
    if expected_len == 0 {
        return true;
    }
    let mut head = vec![0_u8; expected_len];
    let Ok(n) = h.read_at(0, &mut head) else {
        return true;
    };
    if n < expected_len {
        return false;
    }
    digest(&SHA256, &head[..expected_len]).as_ref() == expected
}
