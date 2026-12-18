//! Pure-Rust reader for in-memory ELF `[vdso]` images (shared between live
//! Linux debugging and cross-platform Linux ELF core dumps).

use object::LittleEndian;
use object::elf;
use object::read::elf::{FileHeader as _, ProgramHeader as _};

use crate::LoadBias;

pub const VDSO_NAME: &str = "[vdso]";
pub const AT_SYSINFO_EHDR: u64 = 33;

const MAX_IMAGE_SIZE: u64 = 1024 * 1024;
const ELF_HEADER_SIZE: usize = size_of::<elf::FileHeader64<LittleEndian>>();
const PROGRAM_HEADER_SIZE: u64 = size_of::<elf::ProgramHeader64<LittleEndian>>() as u64;
const SECTION_HEADER_SIZE: u64 = size_of::<elf::SectionHeader64<LittleEndian>>() as u64;

#[derive(Debug)]
pub struct MemoryImage {
    pub data: Vec<u8>,
    pub load_bias: LoadBias,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MemoryImageError {
    #[error("memory at {0:#x} is unreadable")]
    Unreadable(u64),

    #[error("{0}")]
    Malformed(&'static str),
}

pub fn read_memory_image(
    start: u64,
    end: u64,
    mut read: impl FnMut(u64, &mut [u8]) -> bool,
) -> Result<MemoryImage, MemoryImageError> {
    use MemoryImageError::Malformed;

    let limit = end.saturating_sub(start).min(MAX_IMAGE_SIZE);
    let mut read_prefix = |length: u64| {
        if length > limit {
            return Err(Malformed("the image extends past its memory"));
        }

        let mut data =
            vec![0; usize::try_from(length).map_err(|_| Malformed("the image is too large"))?];
        if read(start, &mut data) {
            Ok(data)
        } else {
            Err(MemoryImageError::Unreadable(start))
        }
    };

    let header_bytes = read_prefix(ELF_HEADER_SIZE as u64)?;
    let header = elf::FileHeader64::<LittleEndian>::parse(header_bytes.as_slice())
        .map_err(|_| Malformed("no 64-bit ELF header"))?;
    let endian = header
        .endian()
        .map_err(|_| Malformed("the image is not little-endian"))?;
    if header.e_type.get(endian) != elf::ET_DYN {
        return Err(Malformed("the image is not a shared object"));
    }

    let program_headers_end = table_end(
        header.e_phoff.get(endian),
        header.e_phnum.get(endian).into(),
        header.e_phentsize.get(endian).into(),
        PROGRAM_HEADER_SIZE,
    )
    .ok_or(Malformed("the program headers are malformed"))?;
    let section_headers_end = table_end(
        header.e_shoff.get(endian),
        header.e_shnum.get(endian).into(),
        header.e_shentsize.get(endian).into(),
        SECTION_HEADER_SIZE,
    )
    .ok_or(Malformed("the section headers are malformed"))?;

    let prefix = read_prefix(program_headers_end.max(ELF_HEADER_SIZE as u64))?;
    let segments = header
        .program_headers(endian, prefix.as_slice())
        .map_err(|_| Malformed("the program headers are malformed"))?
        .iter()
        .filter(|segment| segment.p_type(endian) == elf::PT_LOAD)
        .map(|segment| {
            (
                segment.p_offset(endian),
                segment.p_vaddr(endian),
                segment.p_filesz(endian),
            )
        })
        .collect::<Vec<_>>();
    let link_base = segments
        .iter()
        .find_map(|&(offset, address, _)| (offset == 0).then_some(address))
        .ok_or(Malformed("no loadable segment maps the ELF header"))?;
    let mut size = program_headers_end.max(section_headers_end);

    for &(offset, address, file_size) in &segments {
        if address.checked_sub(offset) != Some(link_base) {
            return Err(Malformed("the image is not laid out as its file"));
        }

        let contents_end = offset
            .checked_add(file_size)
            .ok_or(Malformed("a loadable segment overflows"))?;
        size = size.max(contents_end);
    }

    let load_bias = start
        .checked_sub(link_base)
        .map(LoadBias::new)
        .ok_or(Malformed("the image is linked above its address"))?;
    Ok(MemoryImage {
        data: read_prefix(size)?,
        load_bias,
    })
}

fn table_end(offset: u64, count: u64, entry_size: u64, expected_size: u64) -> Option<u64> {
    match (offset, count) {
        (0, 0) => Some(0),
        (_, 0) => None,
        _ if entry_size != expected_size => None,
        _ => offset.checked_add(count.checked_mul(entry_size)?),
    }
}
