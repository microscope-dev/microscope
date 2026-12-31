//! Fast RGBA8 PNG (`Up`-filtered, level 1) and zlib compression using the
//! workspace's existing `flate2` and `crc32fast` dependencies.

use std::io::{Read as _, Write as _};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

use crate::{Error, MAX_PIXELS};

const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// Encodes straight RGBA8 pixels into a fast `Up`-filtered PNG (`filter = 2`).
///
/// Horizontal chart bars repeat identical scanlines vertically, so the 1-line
/// `Up` difference filter compresses dense flamegraphs ~42x in ~8 ms.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, Error> {
    if width == 0 || height == 0 {
        return Err(Error::Invalid("PNG dimensions must be positive".to_owned()));
    }
    let stride = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| Error::Invalid("PNG stride overflow".to_owned()))?;
    let expected = stride
        .checked_mul(height as usize)
        .ok_or_else(|| Error::Invalid("PNG pixel buffer overflow".to_owned()))?;
    if rgba.len() != expected {
        return Err(Error::Invalid(format!(
            "PNG RGBA buffer is {} bytes, expected {expected} for {width}x{height}",
            rgba.len()
        )));
    }

    let mut encoder = ZlibEncoder::new(Vec::with_capacity(expected / 16 + 64), Compression::fast());
    let mut filtered = vec![0_u8; stride + 1];
    filtered[0] = 2; // PNG Up filter
    let mut prev: Option<&[u8]> = None;

    for row in rgba.chunks_exact(stride) {
        if let Some(above) = prev {
            for ((dst, &cur), &up) in filtered[1..].iter_mut().zip(row).zip(above) {
                *dst = cur.wrapping_sub(up);
            }
        } else {
            filtered[1..].copy_from_slice(row);
        }
        encoder
            .write_all(&filtered)
            .map_err(|err| Error::Invalid(format!("PNG deflate failed: {err}")))?;
        prev = Some(row);
    }
    let compressed = encoder
        .finish()
        .map_err(|err| Error::Invalid(format!("PNG deflate finish failed: {err}")))?;

    let mut out = Vec::with_capacity(PNG_SIG.len() + 25 + 12 + compressed.len() + 12);
    out.extend_from_slice(&PNG_SIG);

    let mut ihdr = [0_u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8 bits per channel
    ihdr[9] = 6; // RGBA
    write_chunk(&mut out, *b"IHDR", &ihdr)?;
    write_chunk(&mut out, *b"IDAT", &compressed)?;
    write_chunk(&mut out, *b"IEND", &[])?;
    Ok(out)
}

/// Compresses raw RGBA8 pixels with fast zlib (`f=32,o=z`).
pub fn encode_rgba_zlib(rgba: &[u8]) -> Result<Vec<u8>, Error> {
    let mut encoder = ZlibEncoder::new(
        Vec::with_capacity(rgba.len() / 16 + 64),
        Compression::fast(),
    );
    encoder
        .write_all(rgba)
        .map_err(|err| Error::Invalid(format!("zlib encode failed: {err}")))?;
    encoder
        .finish()
        .map_err(|err| Error::Invalid(format!("zlib finish failed: {err}")))
}

/// Decompresses raw zlib-compressed RGBA8 bytes (`f=32,o=z`) up to `max_bytes`.
pub fn decode_rgba_zlib(compressed: &[u8], max_bytes: usize) -> Result<Vec<u8>, Error> {
    let limit = (max_bytes as u64).saturating_add(1);
    let mut decoder = ZlibDecoder::new(compressed).take(limit);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|err| Error::Invalid(format!("zlib decode failed: {err}")))?;
    if out.len() > max_bytes {
        return Err(Error::WorkCapExceeded(format!(
            "zlib payload exceeds {max_bytes}-byte cap"
        )));
    }
    Ok(out)
}

/// Decodes a standard 8-bit RGBA (`color_type = 6`) PNG into `(width, height, rgba)`.
///
/// Validates the PNG signature, chunk CRCs, `IHDR` dimensions (`<= MAX_PIXELS`),
/// and reconstructs all 5 standard PNG scanline filters (`None`, `Sub`, `Up`,
/// `Average`, `Paeth`).
#[expect(
    clippy::too_many_lines,
    reason = "validates IHDR, CRCs, zlib stream, and all 5 PNG scanline filters"
)]
pub fn decode_rgba_png(png: &[u8]) -> Result<(u32, u32, Vec<u8>), Error> {
    if png.len() < 8 || png[..8] != PNG_SIG {
        return Err(Error::Invalid("invalid PNG signature".to_owned()));
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut saw_ihdr = false;
    let mut saw_iend = false;
    let mut idat = Vec::new();

    while pos < png.len() {
        if pos + 12 > png.len() {
            return Err(Error::Invalid("truncated PNG chunk header".to_owned()));
        }
        let len = u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
        let kind = &png[pos + 4..pos + 8];
        let body_end = pos
            .checked_add(8)
            .and_then(|v| v.checked_add(len))
            .ok_or_else(|| Error::Invalid("PNG chunk length overflow".to_owned()))?;
        let crc_end = body_end
            .checked_add(4)
            .ok_or_else(|| Error::Invalid("PNG chunk CRC overflow".to_owned()))?;
        if crc_end > png.len() {
            return Err(Error::Invalid("truncated PNG chunk".to_owned()));
        }
        let body = &png[pos + 8..body_end];
        let expected_crc = u32::from_be_bytes([
            png[body_end],
            png[body_end + 1],
            png[body_end + 2],
            png[body_end + 3],
        ]);
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(kind);
        hasher.update(body);
        if hasher.finalize() != expected_crc {
            return Err(Error::Invalid("PNG chunk CRC mismatch".to_owned()));
        }

        if kind == b"IHDR" {
            if saw_ihdr || pos != 8 {
                return Err(Error::Invalid(
                    "PNG IHDR must appear exactly once as the first chunk".to_owned(),
                ));
            }
            if body.len() != 13 {
                return Err(Error::Invalid("invalid PNG IHDR length".to_owned()));
            }
            width = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
            height = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
            if width == 0 || height == 0 {
                return Err(Error::Invalid("PNG dimensions must be positive".to_owned()));
            }
            if body[8] != 8 || body[9] != 6 || body[10] != 0 || body[11] != 0 || body[12] != 0 {
                return Err(Error::Invalid(
                    "only non-interlaced 8-bit RGBA PNG is supported".to_owned(),
                ));
            }
            saw_ihdr = true;
        } else if !saw_ihdr {
            return Err(Error::Invalid("PNG chunk appeared before IHDR".to_owned()));
        } else if kind == b"IDAT" {
            idat.extend_from_slice(body);
        } else if kind == b"IEND" {
            if len != 0 {
                return Err(Error::Invalid("PNG IEND chunk must be empty".to_owned()));
            }
            saw_iend = true;
            break;
        }
        pos = crc_end;
    }

    if !saw_ihdr {
        return Err(Error::Invalid("PNG missing IHDR chunk".to_owned()));
    }
    if !saw_iend {
        return Err(Error::Invalid("PNG missing IEND chunk".to_owned()));
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| Error::WorkCapExceeded("PNG pixel count overflow".to_owned()))?;
    if pixels > MAX_PIXELS {
        return Err(Error::WorkCapExceeded(format!(
            "PNG dimensions {width}x{height} exceed {MAX_PIXELS} pixel cap"
        )));
    }
    let stride = (width as usize) * 4;
    let raw_expected = (stride + 1)
        .checked_mul(height as usize)
        .ok_or_else(|| Error::WorkCapExceeded("PNG scanline buffer overflow".to_owned()))?;
    let scanlines = decode_rgba_zlib(&idat, raw_expected)?;
    if scanlines.len() != raw_expected {
        return Err(Error::Invalid(format!(
            "PNG inflated to {} bytes, expected {raw_expected}",
            scanlines.len()
        )));
    }

    let mut rgba = vec![0u8; pixels * 4];
    for y in 0..(height as usize) {
        let src_off = y * (stride + 1);
        let filter = scanlines[src_off];
        let row_data = &scanlines[src_off + 1..src_off + 1 + stride];
        let dst_off = y * stride;
        match filter {
            0 => rgba[dst_off..dst_off + stride].copy_from_slice(row_data),
            1 => {
                for x in 0..stride {
                    let left = if x >= 4 { rgba[dst_off + x - 4] } else { 0 };
                    rgba[dst_off + x] = row_data[x].wrapping_add(left);
                }
            }
            2 => {
                for x in 0..stride {
                    let up = if y > 0 { rgba[(y - 1) * stride + x] } else { 0 };
                    rgba[dst_off + x] = row_data[x].wrapping_add(up);
                }
            }
            3 => {
                for x in 0..stride {
                    let left = if x >= 4 {
                        u16::from(rgba[dst_off + x - 4])
                    } else {
                        0
                    };
                    let up = if y > 0 {
                        u16::from(rgba[(y - 1) * stride + x])
                    } else {
                        0
                    };
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "u16::midpoint of two u8 values is <= 255"
                    )]
                    let avg = u16::midpoint(left, up) as u8;
                    rgba[dst_off + x] = row_data[x].wrapping_add(avg);
                }
            }
            4 => {
                for x in 0..stride {
                    let a = if x >= 4 { rgba[dst_off + x - 4] } else { 0 };
                    let b = if y > 0 { rgba[(y - 1) * stride + x] } else { 0 };
                    let c = if x >= 4 && y > 0 {
                        rgba[(y - 1) * stride + x - 4]
                    } else {
                        0
                    };
                    rgba[dst_off + x] = row_data[x].wrapping_add(paeth(a, b, c));
                }
            }
            other => {
                return Err(Error::Invalid(format!("unsupported PNG filter {other}")));
            }
        }
    }
    Ok((width, height, rgba))
}

const fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let ai = a as i16;
    let bi = b as i16;
    let ci = c as i16;
    let p = ai + bi - ci;
    let pa = (p - ai).abs();
    let pb = (p - bi).abs();
    let pc = (p - ci).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn write_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) -> Result<(), Error> {
    let len = u32::try_from(data.len())
        .map_err(|_| Error::Invalid("PNG chunk exceeds 4 GiB".to_owned()))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&kind);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
    Ok(())
}
