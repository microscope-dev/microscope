//! zstd for object pages. Native builds use C zstd with per-thread contexts; the browser build
//! uses ruzstd, which decodes the same frames bit for bit but compresses less well.

use super::ObjectError;

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::cell::RefCell;

    use super::ObjectError;

    const MAX_SCRATCH_RETAIN: usize = 4 << 20;

    struct ThreadCompressors {
        lvl1: Option<zstd::bulk::Compressor<'static>>,
        lvl3: Option<zstd::bulk::Compressor<'static>>,
        lvl9: Option<zstd::bulk::Compressor<'static>>,
        other: Option<(i32, zstd::bulk::Compressor<'static>)>,
        scratch: Vec<u8>,
    }

    impl ThreadCompressors {
        const fn new() -> Self {
            Self {
                lvl1: None,
                lvl3: None,
                lvl9: None,
                other: None,
                scratch: Vec::new(),
            }
        }

        fn get_or_init(
            &mut self,
            level: i32,
        ) -> Result<&mut zstd::bulk::Compressor<'static>, ObjectError> {
            match level {
                1 => {
                    if self.lvl1.is_none() {
                        self.lvl1 = Some(
                            zstd::bulk::Compressor::new(1)
                                .map_err(|e| ObjectError::Compression(e.to_string()))?,
                        );
                    }
                    self.lvl1
                        .as_mut()
                        .ok_or_else(|| ObjectError::Compression("missing zstd compressor".into()))
                }
                3 => {
                    if self.lvl3.is_none() {
                        self.lvl3 = Some(
                            zstd::bulk::Compressor::new(3)
                                .map_err(|e| ObjectError::Compression(e.to_string()))?,
                        );
                    }
                    self.lvl3
                        .as_mut()
                        .ok_or_else(|| ObjectError::Compression("missing zstd compressor".into()))
                }
                9 => {
                    if self.lvl9.is_none() {
                        self.lvl9 = Some(
                            zstd::bulk::Compressor::new(9)
                                .map_err(|e| ObjectError::Compression(e.to_string()))?,
                        );
                    }
                    self.lvl9
                        .as_mut()
                        .ok_or_else(|| ObjectError::Compression("missing zstd compressor".into()))
                }
                _ => {
                    let needs_new = self.other.as_ref().is_none_or(|(lvl, _)| *lvl != level);
                    if needs_new {
                        let c = zstd::bulk::Compressor::new(level)
                            .map_err(|e| ObjectError::Compression(e.to_string()))?;
                        self.other = Some((level, c));
                    }
                    self.other
                        .as_mut()
                        .map(|(_, c)| c)
                        .ok_or_else(|| ObjectError::Compression("missing zstd compressor".into()))
                }
            }
        }
    }

    thread_local! {
        static DCTX: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
        static CCTX: RefCell<ThreadCompressors> = const { RefCell::new(ThreadCompressors::new()) };
    }

    pub fn compress(raw: &[u8], level: i32) -> Result<Vec<u8>, ObjectError> {
        CCTX.with(|cell| {
            let mut state = cell.borrow_mut();
            let bound = zstd::zstd_safe::compress_bound(raw.len());
            let mut scratch = std::mem::take(&mut state.scratch);
            if scratch.len() < bound {
                scratch.resize(bound, 0);
            }
            let res = state.get_or_init(level).and_then(|c| {
                c.compress_to_buffer(raw, &mut scratch)
                    .map_err(|e| ObjectError::Compression(e.to_string()))
            });
            let out = res.map(|written| scratch[..written].to_vec());
            if scratch.capacity() <= MAX_SCRATCH_RETAIN {
                state.scratch = scratch;
            }
            out
        })
    }

    /// Compresses `raw` into a thread-local buffer and invokes `f` with the compressed slice
    /// without allocating an intermediate output `Vec`.
    pub fn with_compressed<R>(
        raw: &[u8],
        level: i32,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R, ObjectError> {
        CCTX.with(|cell| {
            let mut state = cell.borrow_mut();
            let bound = zstd::zstd_safe::compress_bound(raw.len());
            let mut scratch = std::mem::take(&mut state.scratch);
            if scratch.len() < bound {
                scratch.resize(bound, 0);
            }
            let res = state.get_or_init(level).and_then(|c| {
                c.compress_to_buffer(raw, &mut scratch)
                    .map_err(|e| ObjectError::Compression(e.to_string()))
            });
            let out = res.map(|written| f(&scratch[..written]));
            if scratch.capacity() <= MAX_SCRATCH_RETAIN {
                state.scratch = scratch;
            }
            out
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
        with_compressed(raw, 3, <[u8]>::len).ok()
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

    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches the native signature, which can fail"
    )]
    pub fn with_compressed<R>(
        raw: &[u8],
        _level: i32,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R, ObjectError> {
        let compressed = compress_to_vec(raw, CompressionLevel::Fastest);
        Ok(f(&compressed))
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

pub fn with_compressed<R>(
    raw: &[u8],
    level: i32,
    f: impl FnOnce(&[u8]) -> R,
) -> Result<R, ObjectError> {
    imp::with_compressed(raw, level, f)
}

/// Decodes every frame in `stored` into at most `capacity` bytes.
pub fn decompress(stored: &[u8], capacity: usize) -> Result<Vec<u8>, ObjectError> {
    imp::decompress(stored, capacity)
}

pub fn compressed_len(raw: &[u8]) -> Option<usize> {
    imp::compressed_len(raw)
}
