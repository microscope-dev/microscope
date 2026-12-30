//! Format-neutral post-mortem core dump data model (`CoreDump`, `CoreMemory`,
//! `CoreThread`, `CoreSegment`, `FileBacking`), shared across ELF (`x86_64` and
//! `aarch64`) and Mach-O (`arm64`) core dump readers.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use object::{ReadCache, ReadRef, elf};
use zerocopy::little_endian::{U32, U64};
use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

use crate::arch::aarch64;
use crate::arch::x86_64::FLOATING_REGISTERS_SIZE;
use crate::arch::{FloatingRegisters, Registers};

const MACHO_MAGIC_64_LE: [u8; 4] = [0xcf, 0xfa, 0xed, 0xfe];

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("{0}")]
    Invalid(String),
}

pub fn invalid(message: impl Into<String>) -> CoreError {
    CoreError::Invalid(message.into())
}

#[derive(Debug)]
pub enum CoreMemoryError {
    Unavailable,
    Io(io::Error),
}

pub enum CoreBytes {
    File(File),

    Memory(Arc<[u8]>),
}

impl CoreBytes {
    pub(super) fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        match self {
            Self::File(file) => file.read_exact_at(buffer, offset),

            Self::Memory(bytes) => {
                let start = usize::try_from(offset)
                    .map_err(|_| io::Error::from(io::ErrorKind::UnexpectedEof))?;
                let source = start
                    .checked_add(buffer.len())
                    .and_then(|end| bytes.get(start..end))
                    .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
                buffer.copy_from_slice(source);
                Ok(())
            }
        }
    }
}

/// Scans sparse file holes via `SEEK_HOLE`/`SEEK_DATA` so `CoreDump::written`
/// can tell unwritten stack pages apart from zeroed pages that were actually touched.
fn holes(file: &File, len: u64) -> Vec<Range<u64>> {
    crate::backend::sparse_file_holes(file, len)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreProcess {
    pub(crate) pid: u32,
    pub(crate) name: Arc<str>,
    pub(crate) arguments: Arc<str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreSignal {
    pub(crate) number: i32,
    pub(crate) code: i32,

    pub(crate) fault_address: Option<u64>,

    pub(crate) sender: Option<i32>,
}

#[derive(Clone)]
pub struct CoreThread {
    pub(crate) tid: u64,
    pub(crate) name: Option<Arc<str>>,

    pub(crate) current_signal: u16,
    pub(crate) registers: Registers,
    pub(crate) fxsave: Option<Arc<[u8; FLOATING_REGISTERS_SIZE]>>,
    pub(crate) xstate: Option<FloatingRegisters>,
    pub(crate) signal: Option<CoreSignal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreFileMapping {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) file_offset: u64,
    pub(crate) path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreSegment {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) file_offset: u64,
    pub(crate) recorded: u64,
    pub(crate) saved: u64,

    pub(crate) flags: u32,
}

pub struct CoreDump {
    pub(super) source: CoreBytes,
    target: crate::TargetDescription,
    address_bits: Option<u32>,
    pub(crate) process: CoreProcess,

    pub(crate) threads: Vec<CoreThread>,
    pub(crate) auxv: Vec<(u64, u64)>,
    pub(crate) files: Vec<CoreFileMapping>,
    macho_images: Vec<super::macho::MachoCoreImage>,
    pub(super) segments: Vec<CoreSegment>,

    holes: Vec<Range<u64>>,
}

pub struct ParsedCore {
    pub(crate) target: crate::TargetDescription,
    pub(crate) address_bits: Option<u32>,
    pub(crate) process: CoreProcess,
    pub(crate) threads: Vec<CoreThread>,
    pub(crate) auxv: Vec<(u64, u64)>,
    pub(crate) files: Vec<CoreFileMapping>,
    pub(crate) macho_images: Vec<super::macho::MachoCoreImage>,
    pub(crate) segments: Vec<CoreSegment>,
}

fn parse_any<'data, R: ReadRef<'data>>(data: R, len: u64) -> Result<ParsedCore, CoreError> {
    if len >= 4
        && let Ok(head) = data.read_bytes_at(0, 4)
        && head == MACHO_MAGIC_64_LE
    {
        return super::macho::parse(data, len);
    }

    super::elf::parse_elf(data, len)
}

impl CoreDump {
    pub(crate) fn open(path: &Path) -> Result<Self, CoreError> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let cache = ReadCache::new(file);
        let metadata = parse_any(&cache, len)?;
        let file = cache.into_inner();
        let holes = holes(&file, len);
        Ok(Self {
            holes,
            ..Self::new(CoreBytes::File(file), metadata)
        })
    }

    pub(crate) fn from_bytes(bytes: Arc<[u8]>) -> Result<Self, CoreError> {
        let metadata = parse_any(bytes.as_ref(), bytes.len() as u64)?;
        Ok(Self::new(CoreBytes::Memory(bytes), metadata))
    }

    pub(crate) fn from_macho_bytes(bytes: Arc<[u8]>) -> Result<Self, CoreError> {
        let metadata = super::macho::parse(bytes.as_ref(), bytes.len() as u64)?;
        Ok(Self::new(CoreBytes::Memory(bytes), metadata))
    }

    pub(crate) fn new(source: CoreBytes, metadata: ParsedCore) -> Self {
        Self {
            source,
            target: metadata.target,
            address_bits: metadata.address_bits,
            process: metadata.process,
            threads: metadata.threads,
            auxv: metadata.auxv,
            files: metadata.files,
            macho_images: metadata.macho_images,
            segments: metadata.segments,
            holes: Vec::new(),
        }
    }

    pub(crate) const fn target(&self) -> crate::TargetDescription {
        self.target
    }

    pub(crate) const fn address_bits(&self) -> Option<u32> {
        self.address_bits
    }

    pub(crate) const fn is_macho(&self) -> bool {
        matches!(self.target.os, crate::TargetOs::Macos)
    }

    pub(crate) fn macho_images(&self) -> &[super::macho::MachoCoreImage] {
        &self.macho_images
    }

    pub(crate) fn segments(&self) -> &[CoreSegment] {
        &self.segments
    }

    pub(crate) const fn strip_address(&self, address: u64) -> u64 {
        if let Some(bits) = self.address_bits
            && bits > 0
            && bits < 64
            && ((address >> 55) & 1) == 0
        {
            return address & ((1_u64 << bits) - 1);
        }
        crate::unwind::strip_code_address(self.target, address)
    }

    pub(crate) fn written(&self, address: u64) -> bool {
        self.saved_run(address).is_none_or(|(offset, _)| {
            let hole = self.holes.partition_point(|hole| hole.end <= offset);
            self.holes.get(hole).is_none_or(|hole| offset < hole.start)
        })
    }

    pub(crate) fn auxv(&self) -> &[(u64, u64)] {
        &self.auxv
    }

    pub(crate) fn auxv_value(&self, key: u64) -> Option<u64> {
        self.auxv
            .iter()
            .find_map(|&(entry, value)| (entry == key).then_some(value))
    }

    pub(crate) fn anonymous_code(&self) -> Vec<(Range<u64>, bool)> {
        self.segments
            .iter()
            .filter(|segment| {
                segment.flags & elf::PF_X != 0
                    && !self
                        .files
                        .iter()
                        .any(|file| file.start < segment.end && segment.start < file.end)
            })
            .map(|segment| (segment.start..segment.end, segment.flags & elf::PF_W != 0))
            .collect()
    }

    pub(crate) fn thread(&self, tid: u64) -> Option<&CoreThread> {
        self.threads.iter().find(|thread| thread.tid == tid)
    }

    fn segment(&self, address: u64) -> Option<&CoreSegment> {
        let index = self
            .segments
            .partition_point(|segment| segment.start <= address)
            .checked_sub(1)?;
        self.segments
            .get(index)
            .filter(|segment| address < segment.end)
    }

    pub(super) fn next_segment_start(&self, address: u64) -> u64 {
        let index = self
            .segments
            .partition_point(|segment| segment.start <= address);
        self.segments
            .get(index)
            .map_or(u64::MAX, |segment| segment.start)
    }

    pub(super) fn saved_run(&self, address: u64) -> Option<(u64, u64)> {
        let segment = self.segment(address)?;
        let offset = address - segment.start;
        (offset < segment.saved).then(|| (segment.file_offset + offset, segment.saved - offset))
    }

    pub(super) fn truncated(&self, address: u64) -> bool {
        self.segment(address).is_some_and(|segment| {
            let offset = address - segment.start;
            segment.saved <= offset && offset < segment.recorded
        })
    }

    pub(crate) fn read_saved(
        &self,
        address: u64,
        buffer: &mut [u8],
    ) -> Result<(), CoreMemoryError> {
        let mut done = 0;

        while done < buffer.len() {
            let current = address
                .checked_add(done as u64)
                .ok_or(CoreMemoryError::Unavailable)?;
            let (offset, run) = self
                .saved_run(current)
                .ok_or(CoreMemoryError::Unavailable)?;
            let count = usize::try_from(run)
                .unwrap_or(usize::MAX)
                .min(buffer.len() - done);
            #[expect(
                clippy::indexing_slicing,
                reason = "done < buffer.len() and count <= buffer.len() - done"
            )]
            let chunk = &mut buffer[done..done + count];
            self.source
                .read_exact_at(chunk, offset)
                .map_err(CoreMemoryError::Io)?;
            done += count;
        }

        Ok(())
    }

    pub(crate) fn saved_ranges(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.segments
            .iter()
            .filter(|segment| segment.saved != 0)
            .map(|segment| (segment.start, segment.start + segment.saved))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageMappings {
    pub(crate) path: PathBuf,
    pub(crate) mappings: Vec<CoreFileMapping>,
}

impl ImageMappings {
    #[expect(
        clippy::indexing_slicing,
        reason = "every instance is built from its mapping at file offset zero and only grows"
    )]
    pub(super) fn first(&self) -> &CoreFileMapping {
        debug_assert!(
            !self.mappings.is_empty(),
            "an image instance has no mappings"
        );
        &self.mappings[0]
    }

    pub(crate) fn start(&self) -> u64 {
        self.first().start
    }

    pub(crate) fn contains(&self, address: u64) -> bool {
        self.mappings
            .iter()
            .any(|mapping| (mapping.start..mapping.end).contains(&address))
    }
}

pub fn image_mappings(files: &[CoreFileMapping]) -> Vec<ImageMappings> {
    let mut sorted = files.to_vec();
    sorted.sort_by_key(|mapping| mapping.start);
    let mut images: Vec<ImageMappings> = Vec::new();
    let mut latest = BTreeMap::<PathBuf, usize>::new();

    for mapping in sorted {
        let path = strip_deleted(&mapping.path);
        if mapping.file_offset == 0 {
            latest.insert(path.clone(), images.len());
            images.push(ImageMappings {
                path,
                mappings: vec![mapping],
            });
        } else if let Some(image) = latest.get(&path).and_then(|&index| images.get_mut(index)) {
            image.mappings.push(mapping);
        }
    }

    images
}

pub(super) fn strip_deleted(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let trimmed = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
    PathBuf::from(OsStr::from_bytes(trimmed))
}

#[derive(Clone)]
pub struct FileBacking {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) file_offset: u64,
    pub(crate) data: Arc<[u8]>,
}

impl FileBacking {
    pub(crate) fn for_image(
        image: &ImageMappings,
        data: &Arc<[u8]>,
        read_only: &[Range<u64>],
    ) -> Vec<Self> {
        image
            .mappings
            .iter()
            .flat_map(|mapping| {
                read_only.iter().filter_map(move |range| {
                    let start = mapping.start.max(range.start);
                    let end = mapping.end.min(range.end);
                    (start < end).then(|| Self {
                        start,
                        end,
                        file_offset: mapping.file_offset.saturating_add(start - mapping.start),
                        data: Arc::clone(data),
                    })
                })
            })
            .collect()
    }
}

/// Virtual address space of a core dump, reading saved core segments first and
/// falling back to verified read-only `FileBacking` ranges for omitted pages.
pub struct CoreMemory {
    core: Arc<CoreDump>,
    backings: Vec<FileBacking>,
}

impl CoreMemory {
    pub(crate) fn new(core: Arc<CoreDump>, mut backings: Vec<FileBacking>) -> Self {
        backings.sort_by_key(|backing| backing.start);
        Self { core, backings }
    }

    pub(crate) const fn core(&self) -> &Arc<CoreDump> {
        &self.core
    }

    /// The file mappings that verified files back, including copies of their
    /// code outside their images.
    pub(crate) fn backed_files(&self) -> Vec<Range<u64>> {
        self.backings
            .iter()
            .map(|backing| backing.start..backing.end)
            .collect()
    }

    pub(crate) fn read(&self, address: u64, buffer: &mut [u8]) -> Result<(), CoreMemoryError> {
        let mut done = 0;

        while done < buffer.len() {
            let current = address
                .checked_add(done as u64)
                .ok_or(CoreMemoryError::Unavailable)?;
            #[expect(
                clippy::indexing_slicing,
                reason = "the loop runs while done < buffer.len()"
            )]
            let rest = &mut buffer[done..];
            let count = if let Some((offset, run)) = self.core.saved_run(current) {
                let count = usize::try_from(run).unwrap_or(usize::MAX).min(rest.len());
                #[expect(clippy::indexing_slicing, reason = "count <= rest.len()")]
                let chunk = &mut rest[..count];
                self.core
                    .source
                    .read_exact_at(chunk, offset)
                    .map_err(CoreMemoryError::Io)?;
                count
            } else if self.core.truncated(current) {
                return Err(CoreMemoryError::Unavailable);
            } else {
                let limit = self.core.next_segment_start(current) - current;
                self.read_backing(current, rest, limit)?
            };

            done += count;
        }

        Ok(())
    }

    fn read_backing(
        &self,
        address: u64,
        buffer: &mut [u8],
        limit: u64,
    ) -> Result<usize, CoreMemoryError> {
        let index = self
            .backings
            .partition_point(|backing| backing.start <= address)
            .checked_sub(1)
            .ok_or(CoreMemoryError::Unavailable)?;
        let backing = self
            .backings
            .get(index)
            .ok_or(CoreMemoryError::Unavailable)?;
        if address >= backing.end {
            return Err(CoreMemoryError::Unavailable);
        }

        let run = (backing.end - address).min(limit);
        let count = usize::try_from(run).unwrap_or(usize::MAX).min(buffer.len());
        let offset = backing
            .file_offset
            .checked_add(address - backing.start)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or(CoreMemoryError::Unavailable)?;

        let source = offset
            .checked_add(count)
            .and_then(|end| backing.data.get(offset..end))
            .ok_or(CoreMemoryError::Unavailable)?;
        #[expect(clippy::indexing_slicing, reason = "count <= buffer.len()")]
        let target = &mut buffer[..count];
        target.copy_from_slice(source);
        Ok(count)
    }
}

pub(super) const CONTENT_COMPARE_CHUNK: u64 = 64 * 1024;

pub(super) fn c_string_bytes(bytes: &[u8]) -> &[u8] {
    bytes.split(|&byte| byte == 0).next().unwrap_or(bytes)
}

#[expect(
    clippy::too_many_arguments,
    reason = "segment bounds and metadata are validated together before inserting into CoreSegment"
)]
pub(super) fn push_checked_segment(
    segments: &mut Vec<CoreSegment>,
    label: &str,
    start: u64,
    memory_size: u64,
    file_offset: u64,
    file_size: u64,
    file_len: u64,
    flags: u32,
) -> Result<(), CoreError> {
    if file_size > memory_size {
        return Err(invalid(format!(
            "{label} at {start:#x} saves more bytes than it maps"
        )));
    }
    if memory_size == 0 {
        return Ok(());
    }
    let end = start
        .checked_add(memory_size)
        .ok_or_else(|| invalid(format!("{label} at {start:#x} overflows")))?;
    file_offset
        .checked_add(file_size)
        .ok_or_else(|| invalid(format!("{label} at {start:#x} overflows")))?;
    let saved = file_size.min(file_len.saturating_sub(file_offset));
    segments.push(CoreSegment {
        start,
        end,
        file_offset,
        recorded: file_size,
        saved,
        flags,
    });
    Ok(())
}

pub(super) fn finalize_segments(
    segments: &mut [CoreSegment],
    label: &str,
) -> Result<(), CoreError> {
    segments.sort_by_key(|segment| segment.start);
    if let Some((first, second)) = segments
        .iter()
        .zip(segments.iter().skip(1))
        .find(|(first, second)| first.end > second.start)
    {
        return Err(invalid(format!(
            "{label} at {:#x} and {:#x} overlap",
            first.start, second.start
        )));
    }
    Ok(())
}

/// Binary layout shared by Linux `AArch64` `user_pt_regs` (`NT_PRSTATUS`) and
/// Darwin `arm_thread_state64_t` (`LC_THREAD` flavor `ARM_THREAD_STATE64`).
#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
pub(super) struct Arm64ThreadRegsRaw {
    pub(super) x: [U64; 29],
    pub(super) fp: U64,
    pub(super) lr: U64,
    pub(super) sp: U64,
    pub(super) pc: U64,
    pub(super) cpsr: U32,
    pub(super) _pad: U32,
}

const _: () = assert!(std::mem::size_of::<Arm64ThreadRegsRaw>() == 272);

impl Arm64ThreadRegsRaw {
    pub(super) fn to_registers(&self) -> aarch64::Registers {
        aarch64::Registers {
            x: self.x.map(U64::get),
            fp: self.fp.get(),
            lr: self.lr.get(),
            sp: self.sp.get(),
            pc: self.pc.get(),
            cpsr: self.cpsr.get(),
            tpidrro: 0,
        }
    }
}

/// Binary layout shared by Linux `AArch64` `user_fpsimd_state` (`NT_PRFPREG`)
/// and Darwin `arm_neon_state64_t` (`LC_THREAD` flavor `ARM_NEON_STATE64`).
#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
pub(super) struct Arm64FpRegsRaw {
    pub(super) v: [[u8; 16]; 32],
    pub(super) fpsr: U32,
    pub(super) fpcr: U32,
}

const _: () = assert!(std::mem::size_of::<Arm64FpRegsRaw>() == 520);

impl Arm64FpRegsRaw {
    pub(super) const fn to_floating_registers(&self) -> aarch64::FloatingRegisters {
        aarch64::FloatingRegisters {
            v: self.v,
            fpsr: self.fpsr.get(),
            fpcr: self.fpcr.get(),
        }
    }
}
