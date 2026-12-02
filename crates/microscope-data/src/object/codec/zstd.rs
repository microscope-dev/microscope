//! zstd for object pages. Native builds use C zstd with per-thread contexts; the browser build
//! uses ruzstd, which decodes the same frames bit for bit but compresses less well.

use super::ObjectError;

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::cell::RefCell;

    use super::ObjectError;

    thread_local! {
        static DCTX: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
        static CCTX: RefCell<Option<(i32, zstd::bulk::Compressor<'static>)>> = const { RefCell::new(None) };
    }

    pub fn compress(raw: &[u8], level: i32) -> Result<Vec<u8>, ObjectError> {
        CCTX.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let needs_new = borrow.as_ref().is_none_or(|(lvl, _)| *lvl != level);
            if needs_new {
                let c = zstd::bulk::Compressor::new(level)
                    .map_err(|error| ObjectError::Compression(error.to_string()))?;
                *borrow = Some((level, c));
            }
            let Some((_, compressor)) = borrow.as_mut() else {
                return Err(ObjectError::Compression("missing zstd compressor".into()));
            };
            compressor
                .compress(raw)
                .map_err(|error| ObjectError::Compression(error.to_string()))
        })
    }

    pub fn decompress(stored: &[u8], capacity: usize) -> Result<Vec<u8>, ObjectError> {
        DCTX.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let decompressor = if let Some(d) = borrow.as_mut() {
                d
            } else {
                let d = zstd::bulk::Decompressor::new()
                    .map_err(|e| ObjectError::Compression(e.to_string()))?;
                borrow.insert(d)
            };
            decompressor
                .decompress(stored, capacity)
                .map_err(|e| ObjectError::Compression(e.to_string()))
        })
    }

    /// The compressed size at level 3, used to pick a column encoding.
    pub fn compressed_len(raw: &[u8]) -> Option<usize> {
        zstd::bulk::compress(raw, 3).ok().map(|c| c.len())
    }
}

#[cfg(target_arch = "wasm32")]
mod imp {
    use ruzstd::decoding::FrameDecoder;
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};

    use super::ObjectError;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches the native signature, which can fail"
    )]
    pub fn compress(raw: &[u8], _level: i32) -> Result<Vec<u8>, ObjectError> {
        Ok(compress_to_vec(raw, CompressionLevel::Fastest))
    }

    pub fn decompress(stored: &[u8], capacity: usize) -> Result<Vec<u8>, ObjectError> {
        let mut out = vec![0_u8; capacity];
        let written = FrameDecoder::new()
            .decode_all(stored, &mut out)
            .map_err(|e| ObjectError::Compression(e.to_string()))?;
        debug_assert!(written <= capacity, "ruzstd wrote past its output");
        out.truncate(written);
        Ok(out)
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches the native signature, which can fail"
    )]
    pub fn compressed_len(raw: &[u8]) -> Option<usize> {
        Some(compress_to_vec(raw, CompressionLevel::Fastest).len())
    }
}

pub fn compress(raw: &[u8], level: i32) -> Result<Vec<u8>, ObjectError> {
    imp::compress(raw, level)
}

/// Decodes every frame in `stored` into at most `capacity` bytes.
pub fn decompress(stored: &[u8], capacity: usize) -> Result<Vec<u8>, ObjectError> {
    imp::decompress(stored, capacity)
}

pub fn compressed_len(raw: &[u8]) -> Option<usize> {
    imp::compressed_len(raw)
}
