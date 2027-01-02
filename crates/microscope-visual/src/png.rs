//! Fast RGBA8 / opaque-RGB24 PNG (`Up`-filtered, level 1) and zlib compression
//! using the workspace's existing `flate2` (`zlib-rs`) and `crc32fast` dependencies.

use std::io::{Read as _, Write as _};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::{Compress, Compression, FlushCompress, Status};

use crate::{Error, MAX_PIXELS};

const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
/// Target batch size for filtered scanline stripes fed into `flate2::Compress` (L2-resident).
const STRIPE_TARGET_BYTES: usize = 64 * 1024;

/// Reusable fast PNG encoder preserving deflate state and scratch buffers across frames.
///
/// Eliminates per-frame deflate table allocations and `madvise` churn during live
/// scrolling and interactive zooming.
pub struct PngEncoder {
    compress: Compress,
    stripe: Vec<u8>,
    compressed: Vec<u8>,
}

impl Default for PngEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl PngEncoder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            compress: Compress::new(Compression::fast(), true),
            stripe: Vec::with_capacity(STRIPE_TARGET_BYTES + 16 * 1024),
            compressed: Vec::with_capacity(128 * 1024),
        }
    }

    /// Encodes straight RGBA8 pixels into a fast `Up`-filtered 8-bit RGBA PNG (`color_type = 6`).
    pub fn encode_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, Error> {
        let stride = validate_rgba_dims(width, height, rgba)?;
        self.compress.reset();
        self.compressed.clear();
        self.stripe.clear();

        let row_filtered_len = stride + 1;
        let rows_per_stripe = (STRIPE_TARGET_BYTES / row_filtered_len).max(1);
        let stripe_cap = rows_per_stripe.saturating_mul(row_filtered_len);
        if self.stripe.len() < stripe_cap {
            self.stripe.resize(stripe_cap, 0);
        }

        let mut used = 0usize;
        let mut prev: Option<&[u8]> = None;
        for row in rgba.chunks_exact(stride) {
            if used + row_filtered_len > stripe_cap && used > 0 {
                pump_compress(
                    &mut self.compress,
                    &self.stripe[..used],
                    &mut self.compressed,
                    FlushCompress::None,
                )?;
                used = 0;
            }
            self.stripe[used] = 2; // PNG Up filter
            let dst = &mut self.stripe[used + 1..used + row_filtered_len];
            if let Some(above) = prev {
                if row == above {
                    dst.fill(0);
                } else {
                    up_filter_rgba(dst, row, above);
                }
            } else {
                dst.copy_from_slice(row);
            }
            used += row_filtered_len;
            prev = Some(row);
        }

        if used > 0 {
            pump_compress(
                &mut self.compress,
                &self.stripe[..used],
                &mut self.compressed,
                FlushCompress::None,
            )?;
        }
        pump_compress(
            &mut self.compress,
            &[],
            &mut self.compressed,
            FlushCompress::Finish,
        )?;

        assemble_png(width, height, 6, &self.compressed)
    }

    /// Encodes an opaque RGBA8 framebuffer (`alpha == 255` on every pixel) directly
    /// into a fast `Up`-filtered 8-bit RGB PNG (`color_type = 2`), fusing RGBA->RGB
    /// packing with the `Up` filter to feed 25% fewer bytes into `adler32` and deflate.
    pub fn encode_opaque_rgba_as_rgb(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let stride = validate_rgba_dims(width, height, rgba)?;
        let rgb_stride = (width as usize) * 3;
        self.compress.reset();
        self.compressed.clear();

        let row_filtered_len = rgb_stride + 1;
        let rows_per_stripe = (STRIPE_TARGET_BYTES / row_filtered_len).max(1);
        let stripe_cap = rows_per_stripe.saturating_mul(row_filtered_len);
        if self.stripe.len() < stripe_cap {
            self.stripe.resize(stripe_cap, 0);
        }

        let mut used = 0usize;
        let mut prev: Option<&[u8]> = None;
        for row in rgba.chunks_exact(stride) {
            if used + row_filtered_len > stripe_cap && used > 0 {
                pump_compress(
                    &mut self.compress,
                    &self.stripe[..used],
                    &mut self.compressed,
                    FlushCompress::None,
                )?;
                used = 0;
            }
            self.stripe[used] = 2; // PNG Up filter
            let dst = &mut self.stripe[used + 1..used + row_filtered_len];
            if let Some(above) = prev {
                if row == above {
                    dst.fill(0);
                } else {
                    up_filter_rgba_to_rgb(dst, row, above);
                }
            } else {
                pack_rgba_to_rgb(dst, row);
            }
            used += row_filtered_len;
            prev = Some(row);
        }

        if used > 0 {
            pump_compress(
                &mut self.compress,
                &self.stripe[..used],
                &mut self.compressed,
                FlushCompress::None,
            )?;
        }
        pump_compress(
            &mut self.compress,
            &[],
            &mut self.compressed,
            FlushCompress::Finish,
        )?;

        assemble_png(width, height, 2, &self.compressed)
    }
}

fn validate_rgba_dims(width: u32, height: u32, rgba: &[u8]) -> Result<usize, Error> {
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
    Ok(stride)
}

fn pump_compress(
    compress: &mut Compress,
    mut input: &[u8],
    out: &mut Vec<u8>,
    flush: FlushCompress,
) -> Result<(), Error> {
    loop {
        let before_in = compress.total_in();
        let before_out = compress.total_out();
        if out.capacity() - out.len() < 16 * 1024 {
            out.reserve(64 * 1024);
        }
        let status = compress
            .compress_vec(input, out, flush)
            .map_err(|err| Error::Invalid(format!("PNG deflate failed: {err}")))?;
        let consumed = usize::try_from(compress.total_in() - before_in).unwrap_or(0);
        input = &input[consumed..];
        let produced = compress.total_out() - before_out;
        match flush {
            FlushCompress::None => {
                if input.is_empty() {
                    return Ok(());
                }
            }
            FlushCompress::Finish => {
                if status == Status::StreamEnd {
                    return Ok(());
                }
            }
            _ => {
                if input.is_empty() && produced == 0 {
                    return Ok(());
                }
            }
        }
        if consumed == 0 && produced == 0 && status == Status::BufError {
            out.reserve(64 * 1024);
        }
    }
}

fn assemble_png(
    width: u32,
    height: u32,
    color_type: u8,
    compressed: &[u8],
) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(PNG_SIG.len() + 25 + 12 + compressed.len() + 12);
    out.extend_from_slice(&PNG_SIG);

    let mut ihdr = [0_u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8 bits per channel
    ihdr[9] = color_type;
    write_chunk(&mut out, *b"IHDR", &ihdr)?;
    write_chunk(&mut out, *b"IDAT", compressed)?;
    write_chunk(&mut out, *b"IEND", &[])?;
    Ok(out)
}

/// Auto-vectorizable 32-byte chunked `Up` filter for RGBA8 scanlines.
#[inline]
fn up_filter_rgba(dst: &mut [u8], cur: &[u8], above: &[u8]) {
    let (dst_chunks, dst_rem) = dst.as_chunks_mut::<32>();
    let (cur_chunks, cur_rem) = cur.as_chunks::<32>();
    let (up_chunks, up_rem) = above.as_chunks::<32>();
    for ((dc, cc), uc) in dst_chunks.iter_mut().zip(cur_chunks).zip(up_chunks) {
        for i in 0..32 {
            dc[i] = cc[i].wrapping_sub(uc[i]);
        }
    }
    for ((d, &c), &u) in dst_rem.iter_mut().zip(cur_rem).zip(up_rem) {
        *d = c.wrapping_sub(u);
    }
}

/// Packs straight RGBA8 pixels into RGB24 (`alpha` dropped) in 4-pixel chunks.
#[inline]
fn pack_rgba_to_rgb(dst: &mut [u8], cur: &[u8]) {
    let (dst_chunks, dst_rem) = dst.as_chunks_mut::<12>();
    let (cur_chunks, cur_rem) = cur.as_chunks::<16>();
    for (d, c) in dst_chunks.iter_mut().zip(cur_chunks) {
        d[0] = c[0];
        d[1] = c[1];
        d[2] = c[2];
        d[3] = c[4];
        d[4] = c[5];
        d[5] = c[6];
        d[6] = c[8];
        d[7] = c[9];
        d[8] = c[10];
        d[9] = c[12];
        d[10] = c[13];
        d[11] = c[14];
    }
    for (d, c) in dst_rem
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(cur_rem.as_chunks::<4>().0)
    {
        d[0] = c[0];
        d[1] = c[1];
        d[2] = c[2];
    }
}

/// Fused RGBA8->RGB24 packing and PNG `Up` filter in 4-pixel SIMD-friendly chunks.
#[inline]
fn up_filter_rgba_to_rgb(dst: &mut [u8], cur: &[u8], above: &[u8]) {
    let (dst_chunks, dst_rem) = dst.as_chunks_mut::<12>();
    let (cur_chunks, cur_rem) = cur.as_chunks::<16>();
    let (up_chunks, up_rem) = above.as_chunks::<16>();
    for ((d, c), u) in dst_chunks.iter_mut().zip(cur_chunks).zip(up_chunks) {
        if c == u {
            *d = [0u8; 12];
            continue;
        }
        let mut diff = [0u8; 16];
        for i in 0..16 {
            diff[i] = c[i].wrapping_sub(u[i]);
        }
        d[0] = diff[0];
        d[1] = diff[1];
        d[2] = diff[2];
        d[3] = diff[4];
        d[4] = diff[5];
        d[5] = diff[6];
        d[6] = diff[8];
        d[7] = diff[9];
        d[8] = diff[10];
        d[9] = diff[12];
        d[10] = diff[13];
        d[11] = diff[14];
    }
    for ((d, c), u) in dst_rem
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(cur_rem.as_chunks::<4>().0)
        .zip(up_rem.as_chunks::<4>().0)
    {
        d[0] = c[0].wrapping_sub(u[0]);
        d[1] = c[1].wrapping_sub(u[1]);
        d[2] = c[2].wrapping_sub(u[2]);
    }
}

/// Encodes straight RGBA8 pixels into a fast `Up`-filtered PNG (`filter = 2`).
///
/// Horizontal chart bars repeat identical scanlines vertically, so the 1-line
/// `Up` difference filter compresses dense flamegraphs ~42x.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, Error> {
    let mut enc = PngEncoder::new();
    enc.encode_rgba(width, height, rgba)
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
    let mut color_type = 0u8;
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
            if body[8] != 8
                || (body[9] != 6 && body[9] != 2)
                || body[10] != 0
                || body[11] != 0
                || body[12] != 0
            {
                return Err(Error::Invalid(
                    "only non-interlaced 8-bit RGB or RGBA PNG is supported".to_owned(),
                ));
            }
            color_type = body[9];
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
    let bpp: usize = if color_type == 2 { 3 } else { 4 };
    let stride = (width as usize) * bpp;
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

    let mut raw = vec![0u8; pixels * bpp];
    for y in 0..(height as usize) {
        let src_off = y * (stride + 1);
        let filter = scanlines[src_off];
        let row_data = &scanlines[src_off + 1..src_off + 1 + stride];
        let dst_off = y * stride;
        match filter {
            0 => raw[dst_off..dst_off + stride].copy_from_slice(row_data),
            1 => {
                for x in 0..stride {
                    let left = if x >= bpp { raw[dst_off + x - bpp] } else { 0 };
                    raw[dst_off + x] = row_data[x].wrapping_add(left);
                }
            }
            2 => {
                for x in 0..stride {
                    let up = if y > 0 { raw[(y - 1) * stride + x] } else { 0 };
                    raw[dst_off + x] = row_data[x].wrapping_add(up);
                }
            }
            3 => {
                for x in 0..stride {
                    let left = if x >= bpp {
                        u16::from(raw[dst_off + x - bpp])
                    } else {
                        0
                    };
                    let up = if y > 0 {
                        u16::from(raw[(y - 1) * stride + x])
                    } else {
                        0
                    };
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "u16::midpoint of two u8 values is <= 255"
                    )]
                    let avg = u16::midpoint(left, up) as u8;
                    raw[dst_off + x] = row_data[x].wrapping_add(avg);
                }
            }
            4 => {
                for x in 0..stride {
                    let a = if x >= bpp { raw[dst_off + x - bpp] } else { 0 };
                    let b = if y > 0 { raw[(y - 1) * stride + x] } else { 0 };
                    let c = if x >= bpp && y > 0 {
                        raw[(y - 1) * stride + x - bpp]
                    } else {
                        0
                    };
                    raw[dst_off + x] = row_data[x].wrapping_add(paeth(a, b, c));
                }
            }
            other => {
                return Err(Error::Invalid(format!("unsupported PNG filter {other}")));
            }
        }
    }
    let rgba = if color_type == 2 {
        let mut expanded = vec![255u8; pixels * 4];
        for (src, dst) in raw
            .as_chunks::<3>()
            .0
            .iter()
            .zip(expanded.as_chunks_mut::<4>().0)
        {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        }
        expanded
    } else {
        raw
    };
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
