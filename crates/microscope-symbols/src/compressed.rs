//! Bounded `zlib` and `zstd` decompression for `SHF_COMPRESSED` object sections.
//!
//! Enforces per-section expansion ratio checks and exact output lengths before
//! allocating so crafted or corrupt debug sections cannot trigger OOM or
//! decompression bombs.

use std::borrow::Cow;
use std::io::Read as _;

use object::{CompressedData, CompressionFormat};

/// Small sections compress very well (e.g. mostly zeros), so ratio checks only
/// apply above this threshold.
pub const SMALL_DECOMPRESS_CLAIM: u64 = 1 << 20;

/// Default maximum allowed `uncompressed / compressed` expansion ratio.
pub const DEFAULT_MAX_DECOMPRESSION_RATIO: u64 = 64;

/// Failure returned by bounded section decompression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecompressError {
    Ratio { claimed: u64, compressed: u64 },
    NoMemory { claimed: u64 },
    Data { format: &'static str, claimed: u64 },
    UnsupportedFormat,
}

/// Validates that a compressed section's claimed uncompressed size does not
/// exceed `max_ratio` times its compressed byte length (for claims above
/// [`SMALL_DECOMPRESS_CLAIM`]).
pub const fn check_decompression_ratio(
    compressed: u64,
    claimed: u64,
    max_ratio: u64,
) -> Result<(), DecompressError> {
    if claimed > SMALL_DECOMPRESS_CLAIM && claimed > compressed.saturating_mul(max_ratio) {
        return Err(DecompressError::Ratio {
            claimed,
            compressed,
        });
    }
    Ok(())
}

/// Decompresses a single `CompressedData` payload (`None`, `Zlib`, or
/// `Zstandard`), validating exact output length and bounded allocation.
pub fn decompress_section_data(data: CompressedData<'_>) -> Result<Cow<'_, [u8]>, DecompressError> {
    let claimed = data.uncompressed_size;
    let format = match data.format {
        CompressionFormat::None => return Ok(Cow::Borrowed(data.data)),
        CompressionFormat::Zlib => "zlib",
        CompressionFormat::Zstandard => "zstd",
        _ => return Err(DecompressError::UnsupportedFormat),
    };
    let wrong = || DecompressError::Data { format, claimed };
    let size = usize::try_from(claimed).map_err(|_| wrong())?;
    let mut decompressed = Vec::new();
    decompressed
        .try_reserve_exact(size)
        .map_err(|_| DecompressError::NoMemory { claimed })?;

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
