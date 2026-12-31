//! Pure-Rust CPU rasterizer (`skrifa 0.50` + `tiny-skia 0.12`) over [`ResolvedScene`].
//!
//! Renders onto an opaque theme background (`alpha == 255` on every pixel) so
//! premultiplied RGBA8 equals straight RGBA8 identically and feeds directly
//! into PNG (`f=100`) and zlib (`f=32,o=z`) wire encoders.

pub mod shapes;
pub mod text;

use tiny_skia::Pixmap;

use crate::raster::shapes::{WriteBudget, paint_shapes};
use crate::raster::text::TextCache;
use crate::scene::{ResolvedScene, resolve_scene};
use crate::{Color, Drawing, Error, MAX_PIXELS, Palette};

pub use text::{
    FaceId, PositionedGlyph, ShapedRun, gpos_pair_kern_fu, gpos_pair_kern_px, measure_text_bounds,
    resolve_glyph, shape_text, truncate_to_width,
};

/// Options controlling device-pixel scaling and backing buffer limits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RasterOptions {
    /// Device pixel ratio (`1.0` for 1x, `2.0` for 2x Retina).
    pub scale: f32,
    /// Hard cap on backing pixels (`<= MAX_PIXELS`, i.e. 16,777,216 pixels = 64 MiB RGBA8).
    pub max_pixels: usize,
}

impl Default for RasterOptions {
    fn default() -> Self {
        Self {
            scale: 1.0,
            max_pixels: MAX_PIXELS,
        }
    }
}

/// Rendered opaque RGBA8 framebuffer (`width * height * 4` bytes, every pixel has `alpha == 255`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RasterImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Reusable rasterizer session caching font `HintingInstance`s, glyph alpha masks,
/// and at most two backing pixel buffers (main + optional translucent-layer scratch).
pub struct RasterSession {
    text_cache: TextCache,
    scratch: Option<Pixmap>,
}

impl Default for RasterSession {
    fn default() -> Self {
        Self::new()
    }
}

impl RasterSession {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            text_cache: TextCache::new(),
            scratch: None,
        }
    }

    /// Rasterizes a [`ResolvedScene`] into an opaque RGBA8 [`RasterImage`].
    pub fn rasterize_scene(
        &mut self,
        scene: &ResolvedScene,
        options: RasterOptions,
    ) -> Result<RasterImage, Error> {
        let scale = if options.scale.is_finite() && options.scale > 0.0 {
            options.scale.clamp(0.25, 8.0)
        } else {
            return Err(Error::Invalid("invalid raster scale".to_owned()));
        };
        if !scene.width.is_finite()
            || !scene.height.is_finite()
            || scene.width <= 0.0
            || scene.height <= 0.0
        {
            return Err(Error::Invalid("invalid scene dimensions".to_owned()));
        }

        let max_pixels = options.max_pixels.min(MAX_PIXELS);
        let raw_w = (scene.width * f64::from(scale)).round();
        let raw_h = (scene.height * f64::from(scale)).round();
        if !raw_w.is_finite() || !raw_h.is_finite() || raw_w < 1.0 || raw_h < 1.0 {
            return Err(Error::Invalid("degenerate raster dimensions".to_owned()));
        }
        if raw_w > f64::from(u32::MAX) || raw_h > f64::from(u32::MAX) {
            return Err(Error::WorkCapExceeded(
                "raster dimensions overflow u32".to_owned(),
            ));
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "validated in [1.0, u32::MAX]"
        )]
        let width = raw_w as u32;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "validated in [1.0, u32::MAX]"
        )]
        let height = raw_h as u32;

        let total_pixels = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| Error::WorkCapExceeded("raster pixel count overflow".to_owned()))?;
        if total_pixels > max_pixels {
            return Err(Error::WorkCapExceeded(format!(
                "raster size {width}x{height} ({total_pixels} px) exceeds {max_pixels} px cap"
            )));
        }

        let mut pixmap = Pixmap::new(width, height).ok_or_else(|| {
            Error::WorkCapExceeded(format!("failed to allocate {width}x{height} pixmap"))
        })?;

        // Fill opaque theme surface background so every pixel maintains alpha == 255.
        let (br, bg, bb) = match scene.background {
            Color::Rgb(r, g, b) => (r, g, b),
            Color::None | Color::Transparent => (255, 255, 255),
        };
        pixmap.fill(tiny_skia::Color::from_rgba8(br, bg, bb, 255));

        let mut budget = WriteBudget::new(total_pixels as u64);
        paint_shapes(
            &mut pixmap,
            &scene.shapes,
            scale,
            &mut self.text_cache,
            &mut budget,
            &mut self.scratch,
            0,
            1.0,
        )?;

        Ok(RasterImage {
            width,
            height,
            rgba: pixmap.take(),
        })
    }

    /// Convenience helper resolving `drawing` against `palette` and rasterizing it.
    pub fn rasterize_drawing(
        &mut self,
        drawing: &Drawing,
        palette: &Palette,
        options: RasterOptions,
    ) -> Result<RasterImage, Error> {
        let scene = resolve_scene(drawing, palette)?;
        self.rasterize_scene(&scene, options)
    }
}

/// One-shot convenience wrapper around [`RasterSession::rasterize_scene`].
pub fn rasterize_scene(
    scene: &ResolvedScene,
    options: RasterOptions,
) -> Result<RasterImage, Error> {
    let mut session = RasterSession::new();
    session.rasterize_scene(scene, options)
}

/// One-shot convenience wrapper around [`RasterSession::rasterize_drawing`].
pub fn rasterize_drawing(
    drawing: &Drawing,
    palette: &Palette,
    options: RasterOptions,
) -> Result<RasterImage, Error> {
    let mut session = RasterSession::new();
    session.rasterize_drawing(drawing, palette, options)
}
