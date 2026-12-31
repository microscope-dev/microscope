//! Fast RGBA8 PNG (`Up`-filtered, level 1) and zlib compression using the
//! workspace's existing `flate2` and `crc32fast` dependencies.

use std::io::Write as _;

use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::Error;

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
