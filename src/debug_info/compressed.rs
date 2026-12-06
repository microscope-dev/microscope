//! Bounded parallel decompression of `SHF_COMPRESSED` ELF sections (`zlib` and `zstd`).
//!
//! Validates per-section expansion ratios and total per-file size before allocating
//! so crafted or corrupt debug sections cannot trigger OOM or decompression bombs.

use std::borrow::Cow;
use std::io::Read as _;

use object::{CompressedData, CompressionFormat, ObjectSection as _};
use rayon::prelude::*;

/// Small sections compress very well (e.g. mostly zeros), so ratio checks only
/// apply above this threshold.
const SMALL_CLAIM: u64 = 1 << 20;

const MOST_RATIO: u64 = 64;

pub(super) const MOST_PER_FILE: u64 = 16 << 30;

#[derive(Debug, thiserror::Error)]
pub(super) enum SectionError {
    #[error("malformed ELF file: {0}")]
    Object(#[from] object::Error),

    #[error(
        "its {section} section claims to decompress to {claimed} bytes from {compressed}, more \
         than {MOST_RATIO} times as many"
    )]
    Ratio {
        section: String,
        claimed: u64,
        compressed: u64,
    },

    #[error(
        "its compressed sections claim to decompress to {claimed} bytes, more than the {limit} \
         one file may"
    )]
    Total { claimed: u64, limit: u64 },

    #[error("there is no memory for the {claimed} bytes its {section} section decompresses to")]
    NoMemory { section: String, claimed: u64 },

    #[error("its {section} section is not the {format} data of {claimed} bytes its header claims")]
    Data {
        section: String,
        format: &'static str,
        claimed: u64,
    },

    #[error("its {section} section is compressed in a format other than zlib or zstd")]
    Format { section: String },
}

pub(super) fn read<'data, R: object::ReadRef<'data>>(
    sections: Vec<Option<object::Section<'data, '_, R>>>,
    most: u64,
) -> Result<Vec<Cow<'data, [u8]>>, SectionError> {
    let mut claimed = 0_u64;
    let mut claims = Vec::with_capacity(sections.len());
    for section in sections {
        let Some(section) = section else {
            claims.push(None);
            continue;
        };

        let data = section.compressed_data()?;
        let name = if data.format == CompressionFormat::None {
            String::new()
        } else {
            section.name().unwrap_or("unnamed").to_owned()
        };

        let compressed = data.data.len() as u64;
        if data.format != CompressionFormat::None
            && data.uncompressed_size > SMALL_CLAIM
            && data.uncompressed_size > compressed.saturating_mul(MOST_RATIO)
        {
            return Err(SectionError::Ratio {
                section: name,
                claimed: data.uncompressed_size,
                compressed,
            });
        }

        if data.format != CompressionFormat::None {
            claimed = claimed.saturating_add(data.uncompressed_size);
        }
        claims.push(Some((name, data)));
    }

    if claimed > most {
        return Err(SectionError::Total {
            claimed,
            limit: most,
        });
    }

    let read = claims
        .into_par_iter()
        .map(|claim| match claim {
            Some((name, data)) => decompress(&name, data),
            None => Ok(Cow::Borrowed(&[][..])),
        })
        .collect::<Vec<_>>();

    read.into_iter().collect()
}

pub(super) fn read_one<'data, R: object::ReadRef<'data>>(
    section: Option<object::Section<'data, '_, R>>,
    most: u64,
) -> Result<Cow<'data, [u8]>, SectionError> {
    Ok(read(vec![section], most)?.pop().unwrap_or_default())
}

fn validate_section<'data, R: object::ReadRef<'data>>(
    section: &object::Section<'data, '_, R>,
    most: u64,
) -> Result<(String, CompressedData<'data>), SectionError> {
    let data = section.compressed_data()?;
    let name = if data.format == CompressionFormat::None {
        String::new()
    } else {
        section.name().unwrap_or("unnamed").to_owned()
    };

    let compressed = data.data.len() as u64;
    if data.format != CompressionFormat::None
        && data.uncompressed_size > SMALL_CLAIM
        && data.uncompressed_size > compressed.saturating_mul(MOST_RATIO)
    {
        return Err(SectionError::Ratio {
            section: name,
            claimed: data.uncompressed_size,
            compressed,
        });
    }

    if data.format != CompressionFormat::None && data.uncompressed_size > most {
        return Err(SectionError::Total {
            claimed: data.uncompressed_size,
            limit: most,
        });
    }

    Ok((name, data))
}

pub(super) enum SectionReadMode {
    Full,
    Prefix(u64),
    DwarfLinePrefix {
        max_stmt_list: u64,
        little_endian: bool,
    },
}

/// Validates all requested sections sequentially (compatible with non-`Sync`
/// `ReadCache` readers) and decompresses them in parallel according to each
/// section's [`SectionReadMode`].
pub(super) fn read_mixed<'data, R: object::ReadRef<'data>>(
    sections: Vec<(Option<object::Section<'data, '_, R>>, SectionReadMode)>,
    most: u64,
) -> Result<Vec<Cow<'data, [u8]>>, SectionError> {
    let mut claimed = 0_u64;
    let mut claims = Vec::with_capacity(sections.len());
    for (section, mode) in sections {
        let Some(section) = section else {
            claims.push(None);
            continue;
        };
        let (name, data) = validate_section(&section, most)?;
        if data.format != CompressionFormat::None {
            claimed = claimed.saturating_add(data.uncompressed_size);
        }
        claims.push(Some((name, data, mode)));
    }

    if claimed > most {
        return Err(SectionError::Total {
            claimed,
            limit: most,
        });
    }

    let read = claims
        .into_par_iter()
        .map(|claim| match claim {
            Some((name, data, SectionReadMode::Full)) => decompress(&name, data),
            Some((name, data, SectionReadMode::Prefix(prefix_len))) => {
                decompress_prefix(&name, data, prefix_len)
            }
            Some((
                name,
                data,
                SectionReadMode::DwarfLinePrefix {
                    max_stmt_list,
                    little_endian,
                },
            )) => decompress_dwarf_line_prefix(&name, data, max_stmt_list, little_endian),
            None => Ok(Cow::Borrowed(&[][..])),
        })
        .collect::<Vec<_>>();

    read.into_iter().collect()
}

/// Decompresses at most `prefix_len` uncompressed bytes of `section`, stopping
/// the zlib/zstd decoder immediately once the prefix is filled.
#[cfg(test)]
#[expect(dead_code, reason = "exercised directly in prefix inflation tests")]
pub(super) fn read_prefix<'data, R: object::ReadRef<'data>>(
    section: Option<object::Section<'data, '_, R>>,
    prefix_len: u64,
    most: u64,
) -> Result<Cow<'data, [u8]>, SectionError> {
    let Some(section) = section else {
        return Ok(Cow::Borrowed(&[]));
    };
    let (name, data) = validate_section(&section, most)?;
    decompress_prefix(&name, data, prefix_len)
}

fn inflate_zlib_at_least(
    zlib: &mut flate2::Decompress,
    input: &[u8],
    out: &mut Vec<u8>,
    target: usize,
) -> bool {
    let mut consumed = usize::try_from(zlib.total_in()).unwrap_or(input.len());
    while out.len() < target {
        let Some(remaining) = input.get(consumed..) else {
            return false;
        };
        if remaining.is_empty() {
            return false;
        }
        let before_in = zlib.total_in();
        let before_out = out.len();
        let Ok(status) = zlib.decompress_vec(remaining, out, flate2::FlushDecompress::None) else {
            return false;
        };
        consumed = usize::try_from(zlib.total_in()).unwrap_or(input.len());
        if out.len() >= target {
            return true;
        }
        if status == flate2::Status::StreamEnd
            || (zlib.total_in() == before_in && out.len() == before_out)
        {
            return false;
        }
    }
    true
}

fn decompress_prefix<'data>(
    name: &str,
    data: CompressedData<'data>,
    prefix_len: u64,
) -> Result<Cow<'data, [u8]>, SectionError> {
    let claimed = data.uncompressed_size;
    let target = prefix_len.min(claimed);
    if data.format == CompressionFormat::None {
        let end = usize::try_from(target).unwrap_or(data.data.len());
        return Ok(Cow::Borrowed(data.data.get(..end).unwrap_or(data.data)));
    }
    if target >= claimed {
        return decompress(name, data);
    }

    let format = match data.format {
        CompressionFormat::Zlib => "zlib",
        CompressionFormat::Zstandard => "zstd",
        _ => {
            return Err(SectionError::Format {
                section: name.to_owned(),
            });
        }
    };
    let wrong = || SectionError::Data {
        section: name.to_owned(),
        format,
        claimed,
    };
    let size = usize::try_from(target).map_err(|_| wrong())?;
    let mut out = Vec::new();
    out.try_reserve_exact(size)
        .map_err(|_| SectionError::NoMemory {
            section: name.to_owned(),
            claimed: target,
        })?;

    match data.format {
        CompressionFormat::Zlib => {
            let mut zlib = flate2::Decompress::new(true);
            if !inflate_zlib_at_least(&mut zlib, data.data, &mut out, size) {
                return Err(wrong());
            }
            out.truncate(size);
        }
        CompressionFormat::Zstandard => {
            out.resize(size, 0);
            let mut decoder =
                zstd::stream::read::Decoder::with_buffer(data.data).map_err(|_| wrong())?;
            decoder.read_exact(&mut out).map_err(|_| wrong())?;
        }
        _ => {
            return Err(SectionError::Format {
                section: name.to_owned(),
            });
        }
    }

    Ok(Cow::Owned(out))
}

/// Parses a DWARF32 or DWARF64 `unit_length` header starting at `bytes` and
/// returns the total byte length of the line program including its length field.
fn dwarf_unit_total_len(bytes: &[u8], little_endian: bool) -> Option<u64> {
    let first_bytes: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    let first = if little_endian {
        u32::from_le_bytes(first_bytes)
    } else {
        u32::from_be_bytes(first_bytes)
    };
    if first == 0xffff_ffff {
        let len_bytes: [u8; 8] = bytes.get(4..12)?.try_into().ok()?;
        let len64 = if little_endian {
            u64::from_le_bytes(len_bytes)
        } else {
            u64::from_be_bytes(len_bytes)
        };
        12u64.checked_add(len64)
    } else {
        4u64.checked_add(u64::from(first))
    }
}

/// Streaming-inflates `.debug_line` only through the end of the line program
/// beginning at `max_stmt_list`, avoiding decompression of all subsequent CUs.
#[cfg(test)]
#[expect(
    dead_code,
    reason = "exercised directly in line-prefix inflation tests"
)]
pub(super) fn read_dwarf_line_prefix<'data, R: object::ReadRef<'data>>(
    section: Option<object::Section<'data, '_, R>>,
    max_stmt_list: u64,
    little_endian: bool,
    most: u64,
) -> Result<Cow<'data, [u8]>, SectionError> {
    let Some(section) = section else {
        return Ok(Cow::Borrowed(&[]));
    };
    let (name, data) = validate_section(&section, most)?;
    decompress_dwarf_line_prefix(&name, data, max_stmt_list, little_endian)
}

fn decompress_dwarf_line_prefix<'data>(
    name: &str,
    data: CompressedData<'data>,
    max_stmt_list: u64,
    little_endian: bool,
) -> Result<Cow<'data, [u8]>, SectionError> {
    let claimed = data.uncompressed_size;
    if data.format == CompressionFormat::None {
        let off = usize::try_from(max_stmt_list).ok();
        let end = off
            .and_then(|o| data.data.get(o..))
            .and_then(|tail| dwarf_unit_total_len(tail, little_endian))
            .and_then(|len| max_stmt_list.checked_add(len))
            .map_or(data.data.len(), |e| {
                usize::try_from(e.min(data.data.len() as u64)).unwrap_or(data.data.len())
            });
        return Ok(Cow::Borrowed(data.data.get(..end).unwrap_or(data.data)));
    }

    // When the target line program starts past 85% of the section, inflate in
    // one shot to avoid a second reserve/realloc pass.
    if max_stmt_list.saturating_add(4) > claimed
        || (claimed > SMALL_CLAIM && max_stmt_list >= claimed.saturating_mul(85) / 100)
    {
        return decompress(name, data);
    }

    let format = match data.format {
        CompressionFormat::Zlib => "zlib",
        CompressionFormat::Zstandard => "zstd",
        _ => {
            return Err(SectionError::Format {
                section: name.to_owned(),
            });
        }
    };
    let wrong = || SectionError::Data {
        section: name.to_owned(),
        format,
        claimed,
    };

    let header_end = max_stmt_list.saturating_add(12).min(claimed);
    let header_end_usize = usize::try_from(header_end).map_err(|_| wrong())?;
    let stmt_usize = usize::try_from(max_stmt_list).map_err(|_| wrong())?;

    if data.format == CompressionFormat::Zlib {
        let mut zlib = flate2::Decompress::new(true);
        let mut out = Vec::new();
        out.try_reserve_exact(header_end_usize)
            .map_err(|_| SectionError::NoMemory {
                section: name.to_owned(),
                claimed: header_end,
            })?;
        if !inflate_zlib_at_least(&mut zlib, data.data, &mut out, header_end_usize) {
            return Err(wrong());
        }

        let target = out
            .get(stmt_usize..)
            .and_then(|tail| dwarf_unit_total_len(tail, little_endian))
            .and_then(|len| max_stmt_list.checked_add(len))
            .map_or(claimed, |end| end.min(claimed));
        let target_usize = usize::try_from(target).map_err(|_| wrong())?;

        if target_usize > out.len() {
            out.try_reserve_exact(target_usize - out.len())
                .map_err(|_| SectionError::NoMemory {
                    section: name.to_owned(),
                    claimed: target,
                })?;
            if !inflate_zlib_at_least(&mut zlib, data.data, &mut out, target_usize) {
                return Err(wrong());
            }
        }
        out.truncate(target_usize);
        return Ok(Cow::Owned(out));
    }

    let mut decoder = zstd::stream::read::Decoder::with_buffer(data.data).map_err(|_| wrong())?;
    let mut out = Vec::new();
    out.try_reserve_exact(header_end_usize)
        .map_err(|_| SectionError::NoMemory {
            section: name.to_owned(),
            claimed: header_end,
        })?;
    out.resize(header_end_usize, 0);
    decoder.read_exact(&mut out).map_err(|_| wrong())?;

    let target = out
        .get(stmt_usize..)
        .and_then(|tail| dwarf_unit_total_len(tail, little_endian))
        .and_then(|len| max_stmt_list.checked_add(len))
        .map_or(claimed, |end| end.min(claimed));
    let target_usize = usize::try_from(target).map_err(|_| wrong())?;

    if target_usize > header_end_usize {
        out.try_reserve_exact(target_usize - header_end_usize)
            .map_err(|_| SectionError::NoMemory {
                section: name.to_owned(),
                claimed: target,
            })?;
        out.resize(target_usize, 0);
        if let Some(rest) = out.get_mut(header_end_usize..target_usize) {
            decoder.read_exact(rest).map_err(|_| wrong())?;
        }
    } else {
        out.truncate(target_usize);
    }

    Ok(Cow::Owned(out))
}

fn decompress<'data>(
    name: &str,
    data: CompressedData<'data>,
) -> Result<Cow<'data, [u8]>, SectionError> {
    let claimed = data.uncompressed_size;
    let format = match data.format {
        CompressionFormat::None => return Ok(Cow::Borrowed(data.data)),
        CompressionFormat::Zlib => "zlib",
        CompressionFormat::Zstandard => "zstd",
        _ => {
            return Err(SectionError::Format {
                section: name.to_owned(),
            });
        }
    };
    let wrong = || SectionError::Data {
        section: name.to_owned(),
        format,
        claimed,
    };
    let size = usize::try_from(claimed).map_err(|_| wrong())?;
    let mut decompressed = Vec::new();
    decompressed
        .try_reserve_exact(size)
        .map_err(|_| SectionError::NoMemory {
            section: name.to_owned(),
            claimed,
        })?;

    if data.format == CompressionFormat::Zlib {
        let mut zlib = flate2::Decompress::new(true);
        let status = zlib
            .decompress_vec(
                data.data,
                &mut decompressed,
                flate2::FlushDecompress::Finish,
            )
            .map_err(|_| wrong())?;
        if status != flate2::Status::StreamEnd
            || zlib.total_in() != data.data.len() as u64
            || decompressed.len() != size
        {
            return Err(wrong());
        }
        return Ok(Cow::Owned(decompressed));
    }

    if data.data.is_empty() {
        return if size == 0 {
            Ok(Cow::Owned(decompressed))
        } else {
            Err(wrong())
        };
    }

    let decoder = zstd::stream::read::Decoder::with_buffer(data.data).map_err(|_| wrong())?;
    // Read at most one byte past the claimed length so overlong streams are
    // detected without allocating unbounded output.
    decoder
        .take(claimed.saturating_add(1))
        .read_to_end(&mut decompressed)
        .map_err(|_| wrong())?;

    if decompressed.len() != size {
        return Err(wrong());
    }

    Ok(Cow::Owned(decompressed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zstd(data: &[u8]) -> Vec<u8> {
        zstd::encode_all(data, 1).expect("zstd compress")
    }

    fn claiming(data: &[u8], uncompressed_size: u64) -> CompressedData<'_> {
        CompressedData {
            format: CompressionFormat::Zstandard,
            data,
            uncompressed_size,
        }
    }

    fn rle_frame(blocks: usize) -> Vec<u8> {
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x38];
        for index in 0..blocks {
            let last = u32::from(index + 1 == blocks);
            let header = last | (1 << 1) | ((128 << 10) << 3);
            frame.extend_from_slice(&header.to_le_bytes()[..3]);
            frame.push(0xaa);
        }
        frame
    }

    fn sequence_bomb(sequences: u16) -> Vec<u8> {
        assert!((128..0x7f00).contains(&sequences));
        let literals = usize::from(sequences);

        let mut block = vec![
            (0b11 << 2) | u8::try_from(literals & 0xf).expect("four bits"),
            u8::try_from((literals >> 4) & 0xff).expect("a byte"),
            u8::try_from(literals >> 12).expect("a byte"),
        ];
        block.resize(block.len() + literals, b'a');

        let [high, low] = sequences.to_be_bytes();
        block.extend_from_slice(&[high | 0x80, low, 0x54, 1, 0, 52]);
        block.resize(block.len() + 2 * literals, 0);
        block.push(1);

        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x68];
        let header = 1 | (2 << 1) | (u32::try_from(block.len()).expect("a block") << 3);
        frame.extend_from_slice(&header.to_le_bytes()[..3]);
        frame.extend_from_slice(&block);
        frame
    }

    #[test]
    fn zlib_is_read_to_its_claim() {
        use std::io::Write as _;

        let text = b"the quick brown fox jumps over the lazy dog ".repeat(100);
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&text).expect("compressed");
        let stream = encoder.finish().expect("compressed");
        let zlib = |data, claim: usize| {
            decompress(
                "s",
                CompressedData {
                    format: CompressionFormat::Zlib,
                    data,
                    uncompressed_size: claim as u64,
                },
            )
        };

        assert_eq!(zlib(&stream, text.len()).expect("the stream"), text);
        for claim in [text.len() - 1, text.len() + 1] {
            assert!(matches!(
                zlib(&stream, claim),
                Err(SectionError::Data { .. })
            ));
        }

        let trailing = [&stream[..], &[0]].concat();
        let cut = &stream[..stream.len() - 1];
        for data in [&trailing[..], cut] {
            assert!(matches!(
                zlib(data, text.len()),
                Err(SectionError::Data { .. })
            ));
        }
    }

    #[test]
    fn zstd_is_read_to_its_claim_and_no_further() {
        use crate::test_memory::memory_cap::{start_totals, stop_totals, totals};

        let text = b"the quick brown fox jumps over the lazy dog ".repeat(100);
        let mut frames = zstd(&text);
        frames.extend_from_slice(&[0x50, 0x2a, 0x4d, 0x18, 4, 0, 0, 0, 1, 2, 3, 4]);
        frames.extend_from_slice(&zstd(&text));
        let both = [&text[..], &text[..]].concat();
        assert_eq!(
            decompress("s", claiming(&frames, both.len() as u64)).expect("two frames"),
            both
        );

        for claim in [both.len() - 1, both.len() + 1] {
            assert!(matches!(
                decompress("s", claiming(&frames, claim as u64)),
                Err(SectionError::Data { .. })
            ));
        }

        let trailing = [&frames[..], &[0]].concat();
        let cut = &frames[..frames.len() - 1];
        for bad in [&trailing[..], cut] {
            assert!(matches!(
                decompress("s", claiming(bad, both.len() as u64)),
                Err(SectionError::Data { .. })
            ));
        }

        for bomb in [rle_frame(512), sequence_bomb(1024)] {
            start_totals();
            let before = totals();
            let result = decompress(".debug_info", claiming(&bomb, 1024));
            let used = totals().since(&before).allocated.bytes;
            stop_totals();
            assert!(
                matches!(result, Err(SectionError::Data { .. })),
                "{result:?}"
            );
            assert!(used < 4 << 20, "{used} bytes");
        }
    }

    #[test]
    fn prefix_and_dwarf_line_prefix_inflate_stop_early_for_zlib_and_zstd() {
        use std::io::Write as _;

        // Build a synthetic `.debug_line` containing 3 DWARF32 programs + 1 DWARF64 program.
        let mut raw = Vec::new();
        let p0_off = raw.len() as u64;
        raw.extend_from_slice(&40u32.to_le_bytes());
        raw.extend(std::iter::repeat_n(0x11u8, 40));

        let p1_off = raw.len() as u64;
        raw.extend_from_slice(&1000u32.to_le_bytes());
        raw.extend((0..1000).map(|i| u8::try_from(i % 251).expect("byte")));
        let p1_end = raw.len();

        let p2_off = raw.len() as u64;
        raw.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        raw.extend_from_slice(&600u64.to_le_bytes());
        raw.extend((0..600).map(|i| u8::try_from((i * 7) % 251).expect("byte")));
        let p2_end = raw.len();

        // Trailing 200 KiB of cold line programs that should never be decoded.
        raw.extend(std::iter::repeat_n(0x55u8, 200 * 1024));

        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&raw).expect("zlib");
        let zlib_bytes = enc.finish().expect("finish");
        let zstd_bytes = zstd(&raw);

        for (format, compressed) in [
            (CompressionFormat::None, raw.as_slice()),
            (CompressionFormat::Zlib, zlib_bytes.as_slice()),
            (CompressionFormat::Zstandard, zstd_bytes.as_slice()),
        ] {
            let cd = || CompressedData {
                format,
                data: compressed,
                uncompressed_size: raw.len() as u64,
            };

            let pref = decompress_prefix(".debug_info", cd(), p1_end as u64).expect("prefix");
            assert_eq!(pref.as_ref(), &raw[..p1_end]);

            let line0 =
                decompress_dwarf_line_prefix(".debug_line", cd(), p0_off, true).expect("line0");
            assert_eq!(line0.as_ref(), &raw[..44]);

            let line1 =
                decompress_dwarf_line_prefix(".debug_line", cd(), p1_off, true).expect("line1");
            assert_eq!(line1.as_ref(), &raw[..p1_end]);

            let line2 =
                decompress_dwarf_line_prefix(".debug_line", cd(), p2_off, true).expect("line2");
            assert_eq!(line2.as_ref(), &raw[..p2_end]);
        }
    }
}
