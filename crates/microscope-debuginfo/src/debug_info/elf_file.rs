//! Safe `pread`-backed ELF access (`FileExt::read_at`) and streaming
//! `XxHash3_128` file hashing.
//!
//! Lets disassembly, profile loading, and lazy DWARF symbolication inspect ELF
//! headers and read only needed sections without allocating a full-file heap
//! `Vec<u8>` or risking `SIGBUS` from `mmap`.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::Path;

use object::ReadCacheOps;

use crate::image::backing::MAX_INPUT;

const HASH_CHUNK: usize = 2 * 1024 * 1024;

/// Opens `path` as a regular file within [`MAX_INPUT`] and returns `(file, len)`.
pub fn open_checked(path: &Path) -> io::Result<(File, u64)> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let len = metadata.len();
    if len > MAX_INPUT {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("file exceeds {MAX_INPUT} bytes"),
        ));
    }
    Ok((file, len))
}

/// Computes the exact `XxHash3_128` digest of the first `len` bytes of `file`
/// using `read_at` in fixed 256 KiB chunks (0 MB retained heap, no fd seek).
pub fn streaming_digest(file: &File, len: u64) -> io::Result<[u8; 16]> {
    let mut hasher = twox_hash::XxHash3_128::new();
    let mut buf = vec![0u8; HASH_CHUNK.min(usize::try_from(len).unwrap_or(HASH_CHUNK))];
    let mut offset = 0u64;
    while offset < len {
        let want = usize::try_from(len - offset)
            .unwrap_or(buf.len())
            .min(buf.len());
        let Some(slice) = buf.get_mut(..want) else {
            break;
        };
        let n = file.read_at(slice, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file truncated while hashing",
            ));
        }
        if let Some(read) = slice.get(..n) {
            hasher.write(read);
        }
        offset = offset.saturating_add(n as u64);
    }
    Ok(hasher.finish_128().to_le_bytes())
}

/// Reads the first `len` bytes of `file` into a `Vec<u8>` via `read_at`.
pub fn read_all(file: &File, len: u64) -> io::Result<Vec<u8>> {
    let size = usize::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::FileTooLarge, "file too large"))?;
    let mut out = vec![0u8; size];
    file.read_exact_at(&mut out, 0)?;
    Ok(out)
}

/// `ReadCacheOps` implementation backed by `FileExt::read_at` on a borrowed
/// `&File` (zero `lseek` syscalls, does not mutate the file cursor).
#[derive(Debug)]
pub struct PreadStream<'a> {
    file: &'a File,
    len: u64,
    pos: u64,
}

impl<'a> PreadStream<'a> {
    #[must_use]
    pub const fn new(file: &'a File, len: u64) -> Self {
        Self { file, len, pos: 0 }
    }
}

impl ReadCacheOps for PreadStream<'_> {
    fn len(&mut self) -> Result<u64, ()> {
        Ok(self.len)
    }

    fn seek(&mut self, pos: u64) -> Result<u64, ()> {
        self.pos = pos;
        Ok(pos)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        let avail = self.len.saturating_sub(self.pos);
        let want = usize::try_from(avail).unwrap_or(buf.len()).min(buf.len());
        let slice = buf.get_mut(..want).ok_or(())?;
        let n = self.file.read_at(slice, self.pos).map_err(|_| ())?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), ()> {
        let end = self.pos.checked_add(buf.len() as u64).ok_or(())?;
        if end > self.len {
            return Err(());
        }
        self.file.read_exact_at(buf, self.pos).map_err(|_| ())?;
        self.pos = end;
        Ok(())
    }
}

/// Creates a scoped `object::ReadCache` backed by `pread` on `file`.
#[must_use]
pub fn read_cache(file: &File, len: u64) -> object::ReadCache<PreadStream<'_>> {
    object::ReadCache::new(PreadStream::new(file, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_digest_matches_oneshot_and_pread_parses_elf() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/profile-stacks-gcc-o0");
        let bytes = std::fs::read(&path).expect("fixture");
        let (file, len) = open_checked(&path).expect("open");
        assert_eq!(len, bytes.len() as u64);

        let expected = twox_hash::XxHash3_128::oneshot(&bytes).to_le_bytes();
        let actual = streaming_digest(&file, len).expect("digest");
        assert_eq!(actual, expected);

        let cache = read_cache(&file, len);
        let parsed_file = object::File::parse(&cache).expect("pread elf");
        let parsed_bytes = object::File::parse(bytes.as_slice()).expect("bytes elf");
        assert_eq!(
            object::Object::architecture(&parsed_file),
            object::Object::architecture(&parsed_bytes)
        );
        assert_eq!(
            object::Object::build_id(&parsed_file).ok(),
            object::Object::build_id(&parsed_bytes).ok()
        );
    }
}
