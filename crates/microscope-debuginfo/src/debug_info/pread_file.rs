//! Safe `pread`-backed object file access (`FileExt::read_at`) and streaming
//! `XxHash3_128` file hashing.
//!
//! Lets disassembly, profile loading, and lazy DWARF symbolication inspect ELF
//! and Mach-O headers and read only needed sections without allocating a
//! full-file heap `Vec<u8>` or risking `SIGBUS` from `mmap`.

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
/// using `read_at` in fixed 2 MiB chunks (0 MB retained heap, no fd seek).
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

/// Read-only view of an object file backed by a private read-only `mmap` when
/// permissions permit (`AlignedBytes::map`), falling back to a heap `Vec<u8>`.
pub enum FileBytes {
    Mapped(crate::image::backing::AlignedBytes),
    Owned(Vec<u8>),
}

impl std::ops::Deref for FileBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Mapped(mapped) => mapped.as_bytes(),
            Self::Owned(bytes) => bytes.as_slice(),
        }
    }
}

/// Maps `file` read-only via [`crate::image::backing::AlignedBytes::map`],
/// falling back to [`read_all`] when `mmap` is disallowed by permissions.
///
/// Avoids allocating a full-file heap copy for large uncached binaries (such as
/// `libtorch_cpu.so` or `libLLVM.so`) so only parsed sections are faulted in.
pub fn map_or_read(file: &File, len: u64) -> io::Result<FileBytes> {
    if let Ok(size) = usize::try_from(len)
        && let Ok(mapped) = crate::image::backing::AlignedBytes::map(file, size)
    {
        return Ok(FileBytes::Mapped(mapped));
    }
    read_all(file, len).map(FileBytes::Owned)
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

/// A `ReadCache` that reads each ELF or Mach-O string table once, for scanning symbols.
///
/// `object` reads every symbol name on its own, and `ReadCache` answers each
/// with a fresh seek, read and allocation. Scanning Node's 200k symbols that way
/// took ~200 ms of syscalls, long enough to back up a recording's sample rings.
#[derive(Debug)]
pub struct SymbolReader<R: ReadCacheOps> {
    cache: object::ReadCache<R>,
    tables: Vec<(u64, Box<[u8]>)>,
}

impl<R: ReadCacheOps> SymbolReader<R> {
    pub fn new(read: R) -> Self {
        let cache = object::ReadCache::new(read);
        let ranges = string_tables(&cache);
        let mut read = cache.into_inner();
        let tables = ranges
            .into_iter()
            .filter_map(|range| Some((range.start, read_range(&mut read, range)?)))
            .collect();

        Self {
            cache: object::ReadCache::new(read),
            tables,
        }
    }

    /// The part of a string table that `range` lies in.
    fn table(&self, range: std::ops::Range<u64>) -> Option<&[u8]> {
        self.tables.iter().find_map(|(offset, bytes)| {
            let start = usize::try_from(range.start.checked_sub(*offset)?).ok()?;
            let end = usize::try_from(range.end.checked_sub(*offset)?).ok()?;
            bytes.get(start..end)
        })
    }
}

fn read_range<R: ReadCacheOps>(read: &mut R, range: std::ops::Range<u64>) -> Option<Box<[u8]>> {
    if range.end > read.len().ok()? {
        return None;
    }

    let size = usize::try_from(range.end - range.start).ok()?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).ok()?;
    bytes.resize(size, 0);
    read.seek(range.start).ok()?;
    read.read_exact(&mut bytes).ok()?;
    Some(bytes.into_boxed_slice())
}

impl<'a, R: ReadCacheOps> object::ReadRef<'a> for &'a SymbolReader<R> {
    fn len(self) -> Result<u64, ()> {
        self.cache.len()
    }

    fn read_bytes_at(self, offset: u64, size: u64) -> Result<&'a [u8], ()> {
        let end = offset.checked_add(size).ok_or(())?;
        self.table(offset..end)
            .map_or_else(|| self.cache.read_bytes_at(offset, size), Ok)
    }

    fn read_bytes_at_until(
        self,
        range: std::ops::Range<u64>,
        delimiter: u8,
    ) -> Result<&'a [u8], ()> {
        let Some(bytes) = self.table(range.clone()) else {
            return self.cache.read_bytes_at_until(range, delimiter);
        };
        let length = memchr::memchr(delimiter, bytes).ok_or(())?;
        bytes.get(..length).ok_or(())
    }
}

fn string_tables<'a, R: object::ReadRef<'a>>(data: R) -> Vec<std::ops::Range<u64>> {
    use object::read::elf::{FileHeader, SectionHeader as _};

    fn elf_ranges<'a, Elf: FileHeader, R: object::ReadRef<'a>>(
        elf: &object::read::elf::ElfFile<'a, Elf, R>,
    ) -> Vec<std::ops::Range<u64>> {
        let endian = elf.endian();
        elf.elf_section_table()
            .iter()
            .filter(|section| section.sh_type(endian) == object::elf::SHT_STRTAB)
            .filter_map(|section| section.file_range(endian))
            .filter_map(|(offset, size)| Some(offset..offset.checked_add(size)?))
            .collect()
    }

    fn macho_ranges<'a, Mach, R>(
        macho: &object::read::macho::MachOFile<'a, Mach, R>,
    ) -> Vec<std::ops::Range<u64>>
    where
        Mach: object::read::macho::MachHeader<Endian = object::Endianness>,
        R: object::ReadRef<'a>,
    {
        let endian = macho.endian();
        let Ok(mut commands) = macho.macho_load_commands() else {
            return Vec::new();
        };
        let mut ranges = Vec::new();
        while let Ok(Some(cmd)) = commands.next() {
            if let Ok(Some(symtab)) = cmd.symtab() {
                let off = u64::from(symtab.stroff.get(endian));
                let size = u64::from(symtab.strsize.get(endian));
                if size > 0
                    && let Some(end) = off.checked_add(size)
                {
                    ranges.push(off..end);
                }
            }
        }
        ranges
    }

    match object::File::parse(data) {
        Ok(object::File::Elf32(elf)) => elf_ranges(&elf),
        Ok(object::File::Elf64(elf)) => elf_ranges(&elf),
        Ok(object::File::MachO32(macho)) => macho_ranges(&macho),
        Ok(object::File::MachO64(macho)) => macho_ranges(&macho),
        _ => Vec::new(),
    }
}
