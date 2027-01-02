//! Safe viewport-culled compositing of cached panel [`RasterImage`]s onto one
//! opaque RGBA8 framebuffer (`#![forbid(unsafe_code)]`).

use std::sync::Arc;

use tiny_skia::Pixmap;

use crate::raster::shapes::{WriteBudget, paint_shapes};
use crate::raster::{RasterImage, RasterOptions, RasterSession};
use crate::scene::ResolvedShape;
use crate::{Color, Error, MAX_PIXELS};

/// One cached panel image positioned inside a [`CompositeFrame`] viewport.
#[derive(Clone, Debug)]
pub struct CompositePanel {
    /// Destination left edge in backing pixels (may be negative).
    pub x_px: i32,
    /// Destination top edge in backing pixels (may be negative when scrolled).
    pub y_px: i32,
    /// Clip bounds in viewport backing pixels (`[left, right) x [top, bottom)`).
    pub clip_left_px: i32,
    pub clip_top_px: i32,
    pub clip_right_px: i32,
    pub clip_bottom_px: i32,
    /// Opaque RGBA8 panel image (`alpha == 255` on every pixel).
    pub image: Arc<RasterImage>,
    /// `255` = full opacity (fast row-slice copy); `< 255` = dimmed stale panel.
    pub opacity_u8: u8,
}

/// Complete multi-panel dashboard viewport ready for safe CPU compositing.
#[derive(Clone, Debug)]
pub struct CompositeFrame {
    pub logical_width: f64,
    pub logical_height: f64,
    pub background: Color,
    /// Card fills, borders, titles, skeletons, and badges painted beneath panel bitmaps.
    pub chrome_under: Vec<ResolvedShape>,
    /// Visible cached panel bitmaps clipped and blitted into card bodies.
    pub panels: Vec<CompositePanel>,
    /// Focus rings, synchronized time hairlines, and scrollbars painted above panels.
    pub chrome_over: Vec<ResolvedShape>,
}

/// Validated backing pixel dimensions and clamped scale for a raster target.
pub(crate) fn validate_backing_size(
    logical_width: f64,
    logical_height: f64,
    options: RasterOptions,
) -> Result<(f32, u32, u32, usize), Error> {
    let scale = if options.scale.is_finite() && options.scale > 0.0 {
        options.scale.clamp(0.25, 8.0)
    } else {
        return Err(Error::Invalid("invalid raster scale".to_owned()));
    };
    if !logical_width.is_finite()
        || !logical_height.is_finite()
        || logical_width <= 0.0
        || logical_height <= 0.0
    {
        return Err(Error::Invalid("invalid scene dimensions".to_owned()));
    }

    let max_pixels = options.max_pixels.min(MAX_PIXELS);
    let raw_w = (logical_width * f64::from(scale)).round();
    let raw_h = (logical_height * f64::from(scale)).round();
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
    Ok((scale, width, height, total_pixels))
}

/// Blits one opaque RGBA8 [`CompositePanel`] into `pixmap` with exact clip bounds
/// and zero allocations or `unsafe` code.
fn blit_panel(
    pixmap: &mut Pixmap,
    panel: &CompositePanel,
    budget: &mut WriteBudget,
) -> Result<(), Error> {
    if panel.opacity_u8 == 0 || panel.image.width == 0 || panel.image.height == 0 {
        return Ok(());
    }
    let expected_len = (panel.image.width as usize)
        .checked_mul(panel.image.height as usize)
        .and_then(|px| px.checked_mul(4));
    if expected_len != Some(panel.image.rgba.len()) {
        return Err(Error::Invalid(
            "composite panel rgba buffer length mismatch".to_owned(),
        ));
    }

    let dst_w = i64::from(pixmap.width());
    let dst_h = i64::from(pixmap.height());
    let src_w = i64::from(panel.image.width);
    let src_h = i64::from(panel.image.height);
    let px = i64::from(panel.x_px);
    let py = i64::from(panel.y_px);

    let x0 = px.max(i64::from(panel.clip_left_px)).max(0);
    let y0 = py.max(i64::from(panel.clip_top_px)).max(0);
    let x1 = px
        .saturating_add(src_w)
        .min(i64::from(panel.clip_right_px))
        .min(dst_w);
    let y1 = py
        .saturating_add(src_h)
        .min(i64::from(panel.clip_bottom_px))
        .min(dst_h);

    if x1 <= x0 || y1 <= y0 {
        return Ok(());
    }

    let copy_w = usize::try_from(x1 - x0).unwrap_or(0);
    let copy_h = usize::try_from(y1 - y0).unwrap_or(0);
    if copy_w == 0 || copy_h == 0 {
        return Ok(());
    }

    budget.charge((copy_w as u64).saturating_mul(copy_h as u64))?;

    let dst_stride = (pixmap.width() as usize) * 4;
    let src_stride = (panel.image.width as usize) * 4;
    let dst_x_off = usize::try_from(x0).unwrap_or(0) * 4;
    let src_x_off = usize::try_from(x0 - px).unwrap_or(0) * 4;
    let row_bytes = copy_w * 4;

    let dst_data = pixmap.data_mut();
    let src_data = panel.image.rgba.as_slice();
    let alpha = u16::from(panel.opacity_u8);
    let inv_alpha = 255_u16.saturating_sub(alpha);

    for row_idx in 0..copy_h {
        let dy = usize::try_from(y0).unwrap_or(0) + row_idx;
        let sy = usize::try_from(y0 - py).unwrap_or(0) + row_idx;
        let dst_start = dy * dst_stride + dst_x_off;
        let src_start = sy * src_stride + src_x_off;
        let dst_row = &mut dst_data[dst_start..dst_start + row_bytes];
        let src_row = &src_data[src_start..src_start + row_bytes];

        if panel.opacity_u8 == 255 {
            dst_row.copy_from_slice(src_row);
        } else {
            let (dst_px, _) = dst_row.as_chunks_mut::<4>();
            let (src_px, _) = src_row.as_chunks::<4>();
            for (d, s) in dst_px.iter_mut().zip(src_px.iter()) {
                d[0] = blend_channel(s[0], d[0], alpha, inv_alpha);
                d[1] = blend_channel(s[1], d[1], alpha, inv_alpha);
                d[2] = blend_channel(s[2], d[2], alpha, inv_alpha);
                d[3] = 255;
            }
        }
    }

    Ok(())
}

#[inline]
const fn blend_channel(src: u8, dst: u8, alpha: u16, inv_alpha: u16) -> u8 {
    let x = (src as u16)
        .wrapping_mul(alpha)
        .wrapping_add((dst as u16).wrapping_mul(inv_alpha));
    let t = x.wrapping_add(128);
    (t.wrapping_add(t >> 8) >> 8) as u8
}

impl RasterSession {
    fn composite_into_pixmap(
        pixmap: &mut Pixmap,
        frame: &CompositeFrame,
        scale: f32,
        total_pixels: usize,
        text_cache: &mut crate::raster::text::TextCache,
        scratch: &mut Option<Pixmap>,
    ) -> Result<(), Error> {
        let (br, bg, bb) = match frame.background {
            Color::Rgb(r, g, b) => (r, g, b),
            Color::None | Color::Transparent => (255, 255, 255),
        };
        pixmap.fill(tiny_skia::Color::from_rgba8(br, bg, bb, 255));

        let mut budget = WriteBudget::new(total_pixels as u64);
        if !frame.chrome_under.is_empty() {
            paint_shapes(
                pixmap,
                &frame.chrome_under,
                scale,
                text_cache,
                &mut budget,
                scratch,
                0,
                1.0,
            )?;
        }

        for panel in &frame.panels {
            blit_panel(pixmap, panel, &mut budget)?;
        }

        if !frame.chrome_over.is_empty() {
            paint_shapes(
                pixmap,
                &frame.chrome_over,
                scale,
                text_cache,
                &mut budget,
                scratch,
                0,
                1.0,
            )?;
        }

        Ok(())
    }

    /// Composites card chrome and visible cached panel [`RasterImage`]s into a
    /// reusable internal backing buffer and returns `(width, height, rgba_bytes)`
    /// without allocating a new framebuffer when viewport dimensions are unchanged.
    pub fn composite_frame_ref(
        &mut self,
        frame: &CompositeFrame,
        options: RasterOptions,
    ) -> Result<(u32, u32, &[u8]), Error> {
        let (scale, width, height, total_pixels) =
            validate_backing_size(frame.logical_width, frame.logical_height, options)?;

        let need_alloc = self
            .composite_pixmap
            .as_ref()
            .is_none_or(|p| p.width() != width || p.height() != height);
        if need_alloc {
            let pixmap = Pixmap::new(width, height).ok_or_else(|| {
                Error::WorkCapExceeded(format!("failed to allocate {width}x{height} pixmap"))
            })?;
            self.composite_pixmap = Some(pixmap);
        }

        let pixmap = self
            .composite_pixmap
            .as_mut()
            .ok_or_else(|| Error::WorkCapExceeded("composite pixmap unavailable".to_owned()))?;
        Self::composite_into_pixmap(
            pixmap,
            frame,
            scale,
            total_pixels,
            &mut self.text_cache,
            &mut self.scratch,
        )?;

        Ok((width, height, pixmap.data()))
    }

    /// Composites card chrome and visible cached panel [`RasterImage`]s into a
    /// single opaque RGBA8 [`RasterImage`].
    pub fn composite_frame(
        &mut self,
        frame: &CompositeFrame,
        options: RasterOptions,
    ) -> Result<RasterImage, Error> {
        let (scale, width, height, total_pixels) =
            validate_backing_size(frame.logical_width, frame.logical_height, options)?;

        let mut pixmap = Pixmap::new(width, height).ok_or_else(|| {
            Error::WorkCapExceeded(format!("failed to allocate {width}x{height} pixmap"))
        })?;

        Self::composite_into_pixmap(
            &mut pixmap,
            frame,
            scale,
            total_pixels,
            &mut self.text_cache,
            &mut self.scratch,
        )?;

        Ok(RasterImage {
            width,
            height,
            rgba: pixmap.take(),
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn solid_image(w: u32, h: u32, rgb: [u8; 3]) -> Arc<RasterImage> {
        let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for _ in 0..(w as usize * h as usize) {
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        Arc::new(RasterImage {
            width: w,
            height: h,
            rgba,
        })
    }

    fn pixel_at(img: &RasterImage, x: u32, y: u32) -> [u8; 4] {
        let off = ((y as usize) * (img.width as usize) + (x as usize)) * 4;
        [
            img.rgba[off],
            img.rgba[off + 1],
            img.rgba[off + 2],
            img.rgba[off + 3],
        ]
    }

    #[test]
    fn composite_frame_blits_clips_and_dims_stale_panels_accurately() {
        let mut session = RasterSession::new();
        let panel_opaque = solid_image(20, 20, [200, 100, 50]);
        let panel_dim = solid_image(10, 10, [255, 0, 0]);
        let frame = CompositeFrame {
            logical_width: 40.0,
            logical_height: 30.0,
            background: Color::Rgb(10, 20, 30),
            chrome_under: Vec::new(),
            panels: vec![
                // Partially scrolled off top (`y_px = -5`), clipped to `[4, 18) x [2, 12)`.
                CompositePanel {
                    x_px: 2,
                    y_px: -5,
                    clip_left_px: 4,
                    clip_top_px: 2,
                    clip_right_px: 18,
                    clip_bottom_px: 12,
                    image: panel_opaque,
                    opacity_u8: 255,
                },
                // Dimmed stale panel (`opacity = 128` ~ 50%).
                CompositePanel {
                    x_px: 24,
                    y_px: 10,
                    clip_left_px: 24,
                    clip_top_px: 10,
                    clip_right_px: 34,
                    clip_bottom_px: 20,
                    image: panel_dim,
                    opacity_u8: 128,
                },
            ],
            chrome_over: Vec::new(),
        };

        let out = session
            .composite_frame(&frame, RasterOptions::default())
            .expect("composite");
        assert_eq!((out.width, out.height), (40, 30));
        // Background untouched outside clip.
        assert_eq!(pixel_at(&out, 3, 5), [10, 20, 30, 255]);
        assert_eq!(pixel_at(&out, 5, 1), [10, 20, 30, 255]);
        assert_eq!(pixel_at(&out, 5, 12), [10, 20, 30, 255]);
        // Opaque panel exact 1:1 blit inside clip.
        assert_eq!(pixel_at(&out, 4, 2), [200, 100, 50, 255]);
        assert_eq!(pixel_at(&out, 17, 11), [200, 100, 50, 255]);
        // Dimmed stale panel blended cleanly onto background with alpha == 255.
        let p = pixel_at(&out, 26, 15);
        assert_eq!(p[3], 255);
        assert!((130..=136).contains(&p[0]), "expected ~133 red, got {p:?}");
        assert!((8..=12).contains(&p[1]), "expected ~10 green, got {p:?}");
        assert!((13..=17).contains(&p[2]), "expected ~15 blue, got {p:?}");

        // Reused backing buffer via composite_frame_ref matches owned output identically.
        let (rw, rh, rbytes) = session
            .composite_frame_ref(&frame, RasterOptions::default())
            .expect("composite_frame_ref");
        assert_eq!((rw, rh), (out.width, out.height));
        assert_eq!(rbytes, out.rgba.as_slice());
        // Second call at same size reuses buffer cleanly; resized call reallocates cleanly.
        let (rw2, rh2, rbytes2) = session
            .composite_frame_ref(&frame, RasterOptions::default())
            .expect("composite_frame_ref reuse");
        assert_eq!((rw2, rh2), (40, 30));
        assert_eq!(rbytes2, out.rgba.as_slice());
        let (rw3, rh3, rbytes3) = session
            .composite_frame_ref(
                &frame,
                RasterOptions {
                    scale: 2.0,
                    ..RasterOptions::default()
                },
            )
            .expect("composite_frame_ref resize");
        assert_eq!((rw3, rh3), (80, 60));
        assert_eq!(rbytes3.len(), 80 * 60 * 4);
    }

    proptest! {
        #[test]
        fn prop_composite_never_panics_on_extreme_coords_and_preserves_opaque_alpha(
            x_px in any::<i32>(),
            y_px in any::<i32>(),
            cl in -500_i32..500,
            ct in -500_i32..500,
            cr in -500_i32..500,
            cb in -500_i32..500,
            opacity in any::<u8>(),
        ) {
            let mut session = RasterSession::new();
            let frame = CompositeFrame {
                logical_width: 32.0,
                logical_height: 24.0,
                background: Color::Rgb(16, 20, 28),
                chrome_under: Vec::new(),
                panels: vec![CompositePanel {
                    x_px,
                    y_px,
                    clip_left_px: cl,
                    clip_top_px: ct,
                    clip_right_px: cr,
                    clip_bottom_px: cb,
                    image: solid_image(16, 12, [90, 160, 240]),
                    opacity_u8: opacity,
                }],
                chrome_over: Vec::new(),
            };
            let img = session
                .composite_frame(&frame, RasterOptions::default())
                .expect("composite must succeed");
            prop_assert_eq!(img.rgba.len(), 32 * 24 * 4);
            prop_assert!(img.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
        }
    }
}
