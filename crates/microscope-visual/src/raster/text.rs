//! Pure-Rust hinted text shaping, `GPOS` `PairPos` kerning, `Mono -> Sans`
//! glyph fallback, and subpixel alpha-mask glyph caching over `skrifa 0.50`
//! and `tiny-skia 0.12`.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{
    DrawSettings, HintingInstance, HintingOptions, OutlinePen, SmoothMode, Target,
};
use skrifa::raw::TableProvider;
use skrifa::raw::tables::gpos::{PairPos, PositionSubtables};
use skrifa::raw::types::Tag;
use skrifa::{FontRef, GlyphId, MetadataProvider};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};

use crate::raster::shapes::WriteBudget;
use crate::{Anchor, Error};

static MONO_400: &[u8] = include_bytes!("../../fonts/IBMPlexMono-Regular.ttf");
static MONO_500: &[u8] = include_bytes!("../../fonts/IBMPlexMono-Medium.ttf");
static MONO_600: &[u8] = include_bytes!("../../fonts/IBMPlexMono-SemiBold.ttf");
static SANS_400: &[u8] = include_bytes!("../../fonts/IBMPlexSans-Regular.ttf");
static SANS_500: &[u8] = include_bytes!("../../fonts/IBMPlexSans-Medium.ttf");
static SANS_600: &[u8] = include_bytes!("../../fonts/IBMPlexSans-SemiBold.ttf");

/// Maximum cached glyph masks per session before evicting.
const MAX_GLYPH_CACHE_ENTRIES: usize = 4_096;
/// Maximum cached `HintingInstance` entries per session.
const MAX_HINTER_CACHE_ENTRIES: usize = 128;

/// Identifies one of the 6 embedded IBM Plex `.ttf` faces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FaceId {
    MonoRegular,
    MonoMedium,
    MonoSemiBold,
    SansRegular,
    SansMedium,
    SansSemiBold,
}

static FACE_FONTS: [OnceLock<Option<FontRef<'static>>>; 6] = [
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
];

impl FaceId {
    #[must_use]
    pub const fn select(mono: bool, weight: u16) -> Self {
        let tier = if weight >= 550 {
            2
        } else if weight >= 450 {
            1
        } else {
            0
        };
        match (mono, tier) {
            (true, 0) => Self::MonoRegular,
            (true, 1) => Self::MonoMedium,
            (true, _) => Self::MonoSemiBold,
            (false, 0) => Self::SansRegular,
            (false, 1) => Self::SansMedium,
            (false, _) => Self::SansSemiBold,
        }
    }

    #[must_use]
    pub const fn sans_fallback(self) -> Self {
        match self {
            Self::MonoRegular | Self::SansRegular => Self::SansRegular,
            Self::MonoMedium | Self::SansMedium => Self::SansMedium,
            Self::MonoSemiBold | Self::SansSemiBold => Self::SansSemiBold,
        }
    }

    #[must_use]
    pub const fn is_mono(self) -> bool {
        matches!(
            self,
            Self::MonoRegular | Self::MonoMedium | Self::MonoSemiBold
        )
    }

    #[must_use]
    pub const fn bytes(self) -> &'static [u8] {
        match self {
            Self::MonoRegular => MONO_400,
            Self::MonoMedium => MONO_500,
            Self::MonoSemiBold => MONO_600,
            Self::SansRegular => SANS_400,
            Self::SansMedium => SANS_500,
            Self::SansSemiBold => SANS_600,
        }
    }

    #[must_use]
    pub fn font_ref(self) -> Option<FontRef<'static>> {
        FACE_FONTS[face_index(self)]
            .get_or_init(|| FontRef::new(self.bytes()).ok())
            .clone()
    }
}

/// Precomputed `kern` lookup indices for a face so GPOS lookup avoids scanning
/// the entire feature list on every glyph pair.
struct FaceKernMeta {
    units_per_em: f32,
    kern_lookup_indices: Vec<u16>,
}

static FACE_KERN_META: [OnceLock<FaceKernMeta>; 6] = [
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
];

const fn face_index(face: FaceId) -> usize {
    match face {
        FaceId::MonoRegular => 0,
        FaceId::MonoMedium => 1,
        FaceId::MonoSemiBold => 2,
        FaceId::SansRegular => 3,
        FaceId::SansMedium => 4,
        FaceId::SansSemiBold => 5,
    }
}

fn kern_meta(face: FaceId) -> &'static FaceKernMeta {
    FACE_KERN_META[face_index(face)].get_or_init(|| {
        let Some(font) = face.font_ref() else {
            return FaceKernMeta {
                units_per_em: 1000.0,
                kern_lookup_indices: Vec::new(),
            };
        };
        let units_per_em = font
            .head()
            .map_or(1000.0, |h| f32::from(h.units_per_em().max(1)));
        let mut indices = Vec::new();
        if let Ok(gpos) = font.gpos()
            && let Ok(features) = gpos.feature_list()
        {
            let kern_tag = Tag::new(b"kern");
            for rec in features.feature_records() {
                if rec.feature_tag() == kern_tag
                    && let Ok(feature) = rec.feature(features.offset_data())
                {
                    for idx in feature.lookup_list_indices() {
                        let v = idx.get();
                        if !indices.contains(&v) {
                            indices.push(v);
                        }
                    }
                }
            }
        }
        FaceKernMeta {
            units_per_em,
            kern_lookup_indices: indices,
        }
    })
}

/// Zero-copy `skrifa::raw` `GPOS` `PairPos` Format 1 & Format 2 kerning adjustment
/// in font units for `(left, right)` on `face`.
#[must_use]
pub fn gpos_pair_kern_fu(face: FaceId, left: GlyphId, right: GlyphId) -> i16 {
    let meta = kern_meta(face);
    if meta.kern_lookup_indices.is_empty() {
        return 0;
    }
    let Some(font) = face.font_ref() else {
        return 0;
    };
    let Ok(gpos) = font.gpos() else {
        return 0;
    };
    let Ok(lookup_list) = gpos.lookup_list() else {
        return 0;
    };
    let Ok(g1) = u16::try_from(left.to_u32()) else {
        return 0;
    };
    let Ok(g2) = u16::try_from(right.to_u32()) else {
        return 0;
    };
    let g1 = skrifa::raw::types::GlyphId16::new(g1);
    let g2 = skrifa::raw::types::GlyphId16::new(g2);

    let mut total: i32 = 0;
    for &lookup_idx in &meta.kern_lookup_indices {
        let Ok(lookup) = lookup_list.lookups().get(usize::from(lookup_idx)) else {
            continue;
        };
        let Ok(PositionSubtables::Pair(subtables)) = lookup.subtables() else {
            continue;
        };
        for subtable in subtables.iter() {
            let Ok(pair_pos) = subtable else {
                continue;
            };
            if let Some(delta) = eval_pair_pos(&pair_pos, g1, g2) {
                total += i32::from(delta);
                break;
            }
        }
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamped to i16 font-unit range"
    )]
    let clamped = total.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    clamped
}

fn eval_pair_pos(
    pair_pos: &PairPos<'_>,
    g1: skrifa::raw::types::GlyphId16,
    g2: skrifa::raw::types::GlyphId16,
) -> Option<i16> {
    match pair_pos {
        PairPos::Format1(f1) => {
            let cov_idx = f1.coverage().ok()?.get(g1)?;
            let pair_set = f1.pair_sets().get(usize::try_from(cov_idx).ok()?).ok()?;
            let records = pair_set.pair_value_records();
            let mut lo = 0usize;
            let mut hi = records.len();
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let Ok(rec) = records.get(mid) else {
                    return None;
                };
                match rec.second_glyph().cmp(&g2) {
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                    std::cmp::Ordering::Equal => {
                        return Some(rec.value_record1().x_advance().unwrap_or(0));
                    }
                }
            }
            None
        }
        PairPos::Format2(f2) => {
            f2.coverage().ok()?.get(g1)?;
            let c1 = f2.class_def1().ok()?.get(g1);
            let c2 = f2.class_def2().ok()?.get(g2);
            let class1_rec = f2.class1_records().get(usize::try_from(c1).ok()?).ok()?;
            let class2_rec = class1_rec
                .class2_records()
                .get(usize::try_from(c2).ok()?)
                .ok()?;
            Some(class2_rec.value_record1().x_advance().unwrap_or(0))
        }
        PairPos::Format3(_) | PairPos::Format4(_) => None,
    }
}

/// Scales font-unit kerning to pixels.
#[must_use]
pub fn gpos_pair_kern_px(face: FaceId, left: GlyphId, right: GlyphId, px_size: f32) -> f32 {
    if face.is_mono() {
        return 0.0;
    }
    let fu = gpos_pair_kern_fu(face, left, right);
    if fu == 0 {
        return 0.0;
    }
    let upem = kern_meta(face).units_per_em;
    f32::from(fu) * (px_size / upem)
}

/// Resolves a character to `(actual_face, glyph_id)` using `Mono -> Sans` fallback
/// when the primary Mono face has no glyph for `ch`.
#[must_use]
pub fn resolve_glyph(primary: FaceId, ch: char) -> (FaceId, GlyphId) {
    if let Some(font) = primary.font_ref()
        && let Some(gid) = font.charmap().map(ch)
    {
        return (primary, gid);
    }
    if primary.is_mono() {
        let fallback = primary.sans_fallback();
        if let Some(font) = fallback.font_ref()
            && let Some(gid) = font.charmap().map(ch)
        {
            return (fallback, gid);
        }
    }
    (primary, GlyphId::NOTDEF)
}

/// Positioned glyph run item.
#[derive(Clone, Copy, Debug)]
pub struct PositionedGlyph {
    pub face: FaceId,
    pub glyph_id: GlyphId,
    pub x_px: f32,
    pub advance_px: f32,
}

/// Shaped run metrics in device pixels.
#[derive(Clone, Debug)]
pub struct ShapedRun {
    pub glyphs: Vec<PositionedGlyph>,
    pub width_px: f32,
    pub ascent_px: f32,
    pub descent_px: f32,
}

/// Shapes `text` into a caller-supplied `glyphs` buffer (reusing its heap
/// allocation) and returns `(width_px, ascent_px, descent_px)`.
fn shape_text_into(
    text: &str,
    mono: bool,
    weight: u16,
    px_size: f32,
    glyphs: &mut Vec<PositionedGlyph>,
) -> (f32, f32, f32) {
    glyphs.clear();
    let primary = FaceId::select(mono, weight);
    let fallback = primary.sans_fallback();
    let clamped_px = if px_size.is_finite() {
        px_size.clamp(1.0, 1024.0)
    } else {
        12.0
    };
    let size = Size::new(clamped_px);
    let loc = LocationRef::default();

    let primary_font = primary.font_ref();
    let fallback_font = if primary.is_mono() {
        fallback.font_ref()
    } else {
        None
    };

    let primary_charmap = primary_font.as_ref().map(MetadataProvider::charmap);
    let fallback_charmap = fallback_font.as_ref().map(MetadataProvider::charmap);
    let primary_metrics = primary_font.as_ref().map(|f| f.glyph_metrics(size, loc));
    let fallback_metrics = fallback_font.as_ref().map(|f| f.glyph_metrics(size, loc));

    let (ascent_px, descent_px) = primary_font
        .as_ref()
        .map(|f| f.metrics(size, loc))
        .map_or((clamped_px * 0.8, clamped_px * 0.2), |m| {
            (m.ascent, m.descent.abs())
        });

    glyphs.reserve(text.len());
    let mut cursor_x = 0.0f32;
    let mut prev: Option<(FaceId, GlyphId)> = None;

    for ch in text.chars() {
        let (face, gid) = primary_charmap
            .as_ref()
            .and_then(|cm| cm.map(ch))
            .map_or_else(
                || {
                    fallback_charmap
                        .as_ref()
                        .and_then(|cm| cm.map(ch))
                        .map_or((primary, GlyphId::NOTDEF), |gid| (fallback, gid))
                },
                |gid| (primary, gid),
            );

        if let Some((prev_face, prev_gid)) = prev
            && prev_face == face
            && !face.is_mono()
        {
            cursor_x += gpos_pair_kern_px(face, prev_gid, gid, clamped_px);
        }

        let adv = if face == primary {
            primary_metrics
                .as_ref()
                .and_then(|m| m.advance_width(gid))
                .unwrap_or(clamped_px * 0.6)
        } else {
            fallback_metrics
                .as_ref()
                .and_then(|m| m.advance_width(gid))
                .unwrap_or(clamped_px * 0.6)
        };

        glyphs.push(PositionedGlyph {
            face,
            glyph_id: gid,
            x_px: cursor_x,
            advance_px: adv,
        });
        cursor_x += adv;
        prev = Some((face, gid));
    }

    (cursor_x.max(0.0), ascent_px, descent_px)
}

/// Shapes `text` at `px_size` (device pixels), hoisting `charmap()` and
/// `glyph_metrics()` outside the character loop and applying `Mono -> Sans`
/// fallback and `GPOS` `PairPos` kerning on Sans.
#[must_use]
pub fn shape_text(text: &str, mono: bool, weight: u16, px_size: f32) -> ShapedRun {
    let mut glyphs = Vec::with_capacity(text.len());
    let (width_px, ascent_px, descent_px) =
        shape_text_into(text, mono, weight, px_size, &mut glyphs);
    ShapedRun {
        glyphs,
        width_px,
        ascent_px,
        descent_px,
    }
}

/// Truncates `text` to fit within `max_width_px` using real font advance metrics,
/// appending `U+2026` (`…`) when truncation occurs.
#[must_use]
pub fn truncate_to_width(
    text: &str,
    mono: bool,
    weight: u16,
    px_size: f32,
    max_width_px: f32,
) -> String {
    if !max_width_px.is_finite() || max_width_px <= 0.0 || text.is_empty() {
        return String::new();
    }
    let full = shape_text(text, mono, weight, px_size);
    if full.width_px <= max_width_px {
        return text.to_owned();
    }
    let ellipsis = "\u{2026}";
    let ell_width = shape_text(ellipsis, mono, weight, px_size).width_px;
    if ell_width > max_width_px {
        return String::new();
    }
    let budget = max_width_px - ell_width;
    let mut end_byte = 0usize;
    for ((byte_idx, ch), g) in text.char_indices().zip(full.glyphs.iter()) {
        let next_w = g.x_px + g.advance_px;
        if next_w <= budget {
            end_byte = byte_idx + ch.len_utf8();
        } else {
            break;
        }
    }
    let mut out = String::with_capacity(end_byte + ellipsis.len());
    out.push_str(&text[..end_byte]);
    out.push_str(ellipsis);
    // Re-check with actual Sans kerning before the ellipsis and trim if needed.
    while end_byte > 0 && shape_text(&out, mono, weight, px_size).width_px > max_width_px + 0.01 {
        let prev_len = text[..end_byte]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx);
        end_byte = prev_len;
        out.clear();
        out.push_str(&text[..end_byte]);
        out.push_str(ellipsis);
    }
    out
}

/// Computes the exact logical bounding box `[x0, y0, x1, y1]` for a `Text` shape,
/// shared between `hit.rs` and the rasterizer.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "matches ShapeBody::Text fields directly"
)]
pub fn measure_text_bounds(
    x: f64,
    y: f64,
    text: &str,
    size: f64,
    weight: u16,
    mono: bool,
    anchor: Anchor,
    middle_baseline: bool,
) -> [f64; 4] {
    #[expect(clippy::cast_possible_truncation, reason = "font size fits in f32")]
    let run = shape_text(text, mono, weight, size as f32);
    let w = f64::from(run.width_px);
    let x0 = match anchor {
        Anchor::Start => x,
        Anchor::Middle => w.mul_add(-0.5, x),
        Anchor::End => x - w,
    };
    let baseline_y = baseline_offset_y(
        y,
        f64::from(run.ascent_px),
        f64::from(run.descent_px),
        middle_baseline,
    );
    [
        x0,
        baseline_y - f64::from(run.ascent_px),
        x0 + w,
        baseline_y + f64::from(run.descent_px),
    ]
}

#[must_use]
pub fn baseline_offset_y(y: f64, ascent: f64, descent: f64, middle_baseline: bool) -> f64 {
    if middle_baseline {
        (ascent - descent).mul_add(0.5, y)
    } else {
        y
    }
}

/// Adapter from `skrifa::outline::OutlinePen` to `tiny_skia::PathBuilder`.
struct TinySkiaPen {
    pb: PathBuilder,
    ox: f32,
    oy: f32,
}

impl OutlinePen for TinySkiaPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.pb.move_to(self.ox + x, self.oy - y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.pb.line_to(self.ox + x, self.oy - y);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.pb
            .quad_to(self.ox + cx0, self.oy - cy0, self.ox + x, self.oy - y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.pb.cubic_to(
            self.ox + cx0,
            self.oy - cy0,
            self.ox + cx1,
            self.oy - cy1,
            self.ox + x,
            self.oy - y,
        );
    }

    fn close(&mut self) {
        self.pb.close();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct HinterKey {
    face: FaceId,
    px_tenths: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct GlyphKey {
    face: FaceId,
    px_tenths: u32,
    glyph_id: u32,
    subpixel_bin: u8,
}

struct CachedGlyph {
    width: u32,
    height: u32,
    left: i32,
    top: i32,
    alpha: Vec<u8>,
}

/// Reusable font hinting & alpha-mask glyph cache.
pub struct TextCache {
    hinters: BTreeMap<HinterKey, HintingInstance>,
    glyphs: BTreeMap<GlyphKey, Option<CachedGlyph>>,
    shaped_buf: Vec<PositionedGlyph>,
}

impl Default for TextCache {
    fn default() -> Self {
        Self::new()
    }
}

impl TextCache {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hinters: BTreeMap::new(),
            glyphs: BTreeMap::new(),
            shaped_buf: Vec::new(),
        }
    }

    fn hinter_for(&mut self, face: FaceId, px_tenths: u32) -> Option<&HintingInstance> {
        let key = HinterKey { face, px_tenths };
        if !self.hinters.contains_key(&key) {
            if self.hinters.len() >= MAX_HINTER_CACHE_ENTRIES {
                self.hinters.clear();
            }
            let font = face.font_ref()?;
            let outlines = font.outline_glyphs();
            #[expect(clippy::cast_precision_loss, reason = "px_tenths <= 10240")]
            let size = Size::new(px_tenths as f32 / 10.0);
            let target = Target::Smooth {
                mode: SmoothMode::Normal,
                symmetric_rendering: true,
                preserve_linear_metrics: false,
            };
            let inst = HintingInstance::new(
                &outlines,
                size,
                LocationRef::default(),
                HintingOptions::from(target),
            )
            .ok()?;
            self.hinters.insert(key, inst);
        }
        self.hinters.get(&key)
    }

    fn rasterize_glyph(
        &mut self,
        face: FaceId,
        px_tenths: u32,
        glyph_id: GlyphId,
        subpixel_bin: u8,
    ) -> Option<&CachedGlyph> {
        let key = GlyphKey {
            face,
            px_tenths,
            glyph_id: glyph_id.to_u32(),
            subpixel_bin,
        };
        if !self.glyphs.contains_key(&key) {
            if self.glyphs.len() >= MAX_GLYPH_CACHE_ENTRIES {
                self.glyphs.clear();
            }
            let entry = self.build_glyph_mask(face, px_tenths, glyph_id, subpixel_bin);
            self.glyphs.insert(key, entry);
        }
        self.glyphs.get(&key).and_then(Option::as_ref)
    }

    fn build_glyph_mask(
        &mut self,
        face: FaceId,
        px_tenths: u32,
        glyph_id: GlyphId,
        subpixel_bin: u8,
    ) -> Option<CachedGlyph> {
        let font = face.font_ref()?;
        let outlines = font.outline_glyphs();
        let outline = outlines.get(glyph_id)?;
        let hinter = self.hinter_for(face, px_tenths)?;

        let sub_x = f32::from(subpixel_bin) * 0.25;
        let mut pen = TinySkiaPen {
            pb: PathBuilder::new(),
            ox: sub_x,
            oy: 0.0,
        };
        outline
            .draw(DrawSettings::hinted(hinter, false), &mut pen)
            .ok()?;
        let path = pen.pb.finish()?;
        let bounds = path.bounds();
        if !bounds.left().is_finite()
            || !bounds.top().is_finite()
            || !bounds.right().is_finite()
            || !bounds.bottom().is_finite()
        {
            return None;
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "glyph bounds are bounded by clamped font size"
        )]
        let left = bounds.left().floor() as i32 - 1;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "glyph bounds are bounded by clamped font size"
        )]
        let top = bounds.top().floor() as i32 - 1;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "glyph bounds are bounded by clamped font size"
        )]
        let right = bounds.right().ceil() as i32 + 1;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "glyph bounds are bounded by clamped font size"
        )]
        let bottom = bounds.bottom().ceil() as i32 + 1;

        let width = u32::try_from(right.checked_sub(left)?).ok()?;
        let height = u32::try_from(bottom.checked_sub(top)?).ok()?;
        if width == 0 || height == 0 || width > 2048 || height > 2048 {
            return None;
        }

        let mut pixmap = Pixmap::new(width, height)?;
        let mut paint = Paint::default();
        paint.set_color_rgba8(255, 255, 255, 255);
        paint.anti_alias = true;
        #[expect(clippy::cast_precision_loss, reason = "glyph origin fits in f32")]
        let tx = Transform::from_translate(-left as f32, -top as f32);
        pixmap.fill_path(&path, &paint, FillRule::Winding, tx, None);

        let data = pixmap.data();
        let mut alpha = Vec::with_capacity((width as usize) * (height as usize));
        for px in data.as_chunks::<4>().0 {
            alpha.push(px[3]);
        }
        Some(CachedGlyph {
            width,
            height,
            left,
            top,
            alpha,
        })
    }

    /// Paints a text run onto `target` at device-pixel coordinates with optional
    /// fill and stroke colors, charging `budget` before blending/stroking each glyph.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "text paint parameters from ResolvedBody::Text"
    )]
    pub fn draw_text(
        &mut self,
        target: &mut Pixmap,
        x_dev: f32,
        y_dev: f32,
        text: &str,
        px_size_dev: f32,
        weight: u16,
        mono: bool,
        anchor: Anchor,
        middle_baseline: bool,
        fill_rgba: Option<[u8; 4]>,
        stroke_rgba: Option<([u8; 4], f32)>,
        budget: &mut WriteBudget,
    ) -> Result<(), Error> {
        if text.is_empty() || (fill_rgba.is_none() && stroke_rgba.is_none()) {
            return Ok(());
        }
        if !x_dev.is_finite() || !y_dev.is_finite() {
            return Ok(());
        }
        let clamped_px = if px_size_dev.is_finite() {
            px_size_dev.clamp(1.0, 1024.0)
        } else {
            12.0
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped_px is in [1.0, 1024.0]"
        )]
        let px_tenths = (clamped_px * 10.0).round() as u32;
        let mut shaped = std::mem::take(&mut self.shaped_buf);
        let (run_width, run_ascent, run_descent) =
            shape_text_into(text, mono, weight, clamped_px, &mut shaped);
        let start_x = match anchor {
            Anchor::Start => x_dev,
            Anchor::Middle => run_width.mul_add(-0.5, x_dev),
            Anchor::End => x_dev - run_width,
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "baseline coordinate fits in f32"
        )]
        let baseline_y = baseline_offset_y(
            f64::from(y_dev),
            f64::from(run_ascent),
            f64::from(run_descent),
            middle_baseline,
        ) as f32;

        #[expect(
            clippy::cast_precision_loss,
            reason = "viewport dimensions fit comfortably in f32"
        )]
        let canvas_width = target.width() as f32;
        #[expect(
            clippy::cast_precision_loss,
            reason = "viewport dimensions fit comfortably in f32"
        )]
        let canvas_height = target.height() as f32;
        let margin = clamped_px.mul_add(4.0, 256.0);
        if !baseline_y.is_finite() || baseline_y < -margin || baseline_y > canvas_height + margin {
            self.shaped_buf = shaped;
            return Ok(());
        }

        if let Some([r, g, b, a]) = fill_rgba
            && a > 0
        {
            let target_w = target.width();
            let target_h = target.height();
            let base_y_i = f64::from(baseline_y.round());
            for glyph in &shaped {
                let gx = start_x + glyph.x_px;
                if !gx.is_finite() || gx < -margin || gx > canvas_width + margin {
                    continue;
                }
                let gx_floor = gx.floor();
                let frac = gx - gx_floor;
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "frac in [0, 1)"
                )]
                let bin = ((frac * 4.0).floor() as u8).min(3);
                let Some(mask) = self.rasterize_glyph(glyph.face, px_tenths, glyph.glyph_id, bin)
                else {
                    continue;
                };
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "gx_floor is bounded within [-margin, vp + margin]"
                )]
                let Some(origin_x) = (gx_floor as i64)
                    .checked_add(i64::from(mask.left))
                    .and_then(|v| i32::try_from(v).ok())
                else {
                    continue;
                };
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "base_y_i is bounded within [-margin, vp + margin]"
                )]
                let Some(origin_y) = (base_y_i as i64)
                    .checked_add(i64::from(mask.top))
                    .and_then(|v| i32::try_from(v).ok())
                else {
                    continue;
                };
                let est = clipped_mask_area(target_w, target_h, origin_x, origin_y, mask);
                if est == 0 {
                    continue;
                }
                if let Err(e) = budget.charge(est) {
                    self.shaped_buf = shaped;
                    return Err(e);
                }
                let dst = target.data_mut();
                let _ = blend_alpha_mask(
                    dst,
                    target_w,
                    target_h,
                    origin_x,
                    origin_y,
                    mask,
                    [r, g, b, a],
                );
            }
        }

        if let Some(([r, g, b, a], stroke_w)) = stroke_rgba
            && a > 0
            && stroke_w.is_finite()
            && stroke_w > 0.0
        {
            let stroke_w = stroke_w.min(256.0);
            let mut paint = Paint::default();
            paint.set_color_rgba8(r, g, b, a);
            paint.anti_alias = true;
            let stroke = Stroke {
                width: stroke_w,
                ..Stroke::default()
            };
            for glyph in &shaped {
                let gx = start_x + glyph.x_px;
                if !gx.is_finite() || gx < -margin || gx > canvas_width + margin {
                    continue;
                }
                let Some(font) = glyph.face.font_ref() else {
                    continue;
                };
                let outlines = font.outline_glyphs();
                let Some(outline) = outlines.get(glyph.glyph_id) else {
                    continue;
                };
                let Some(hinter) = self.hinter_for(glyph.face, px_tenths) else {
                    continue;
                };
                let mut pen = TinySkiaPen {
                    pb: PathBuilder::new(),
                    ox: gx,
                    oy: baseline_y,
                };
                if outline
                    .draw(DrawSettings::hinted(hinter, false), &mut pen)
                    .is_ok()
                    && let Some(path) = pen.pb.finish()
                {
                    let b = path.bounds();
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "bounded glyph area estimate"
                    )]
                    let area = (stroke_w.mul_add(2.0, b.width().max(1.0))
                        * stroke_w.mul_add(2.0, b.height().max(1.0)))
                    .min(1e9) as u64;
                    if let Err(e) = budget.charge(area) {
                        self.shaped_buf = shaped;
                        return Err(e);
                    }
                    target.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                }
            }
        }

        self.shaped_buf = shaped;
        Ok(())
    }
}

fn clipped_mask_area(
    target_w: u32,
    target_h: u32,
    origin_x: i32,
    origin_y: i32,
    mask: &CachedGlyph,
) -> u64 {
    let Ok(tw) = i32::try_from(target_w) else {
        return 0;
    };
    let Ok(th) = i32::try_from(target_h) else {
        return 0;
    };
    let Ok(mw) = i32::try_from(mask.width) else {
        return 0;
    };
    let Ok(mh) = i32::try_from(mask.height) else {
        return 0;
    };
    let x_start = origin_x.max(0);
    let y_start = origin_y.max(0);
    let x_end = origin_x.saturating_add(mw).min(tw);
    let y_end = origin_y.saturating_add(mh).min(th);
    if x_start >= x_end || y_start >= y_end {
        return 0;
    }
    u64::try_from(x_end - x_start)
        .unwrap_or(0)
        .saturating_mul(u64::try_from(y_end - y_start).unwrap_or(0))
}

#[inline]
const fn div255(x: u16) -> u8 {
    let t = x.wrapping_add(128);
    (t.wrapping_add(t >> 8) >> 8) as u8
}

/// Composites an alpha glyph mask with straight color `[r, g, b, a]` onto a
/// premultiplied RGBA8 target buffer, preserving `dst_alpha == 255` on opaque
/// backgrounds.
fn blend_alpha_mask(
    dst: &mut [u8],
    target_w: u32,
    target_h: u32,
    origin_x: i32,
    origin_y: i32,
    mask: &CachedGlyph,
    rgba: [u8; 4],
) -> u64 {
    let Ok(tw) = i32::try_from(target_w) else {
        return 0;
    };
    let Ok(th) = i32::try_from(target_h) else {
        return 0;
    };
    let Ok(mw) = i32::try_from(mask.width) else {
        return 0;
    };
    let Ok(mh) = i32::try_from(mask.height) else {
        return 0;
    };

    let x_start = origin_x.max(0);
    let y_start = origin_y.max(0);
    let x_end = origin_x.saturating_add(mw).min(tw);
    let y_end = origin_y.saturating_add(mh).min(th);
    if x_start >= x_end || y_start >= y_end {
        return 0;
    }

    let sr = u16::from(rgba[0]);
    let sg = u16::from(rgba[1]);
    let sb = u16::from(rgba[2]);
    let sa = u16::from(rgba[3]);
    let tw_usize = target_w as usize;
    let mw_usize = mask.width as usize;
    let ux_start = usize::try_from(x_start).unwrap_or(0);
    let ux_end = usize::try_from(x_end).unwrap_or(0);
    let mx_start = usize::try_from(x_start - origin_x).unwrap_or(0);
    let span_w = ux_end.saturating_sub(ux_start);
    let opaque_px = [rgba[0], rgba[1], rgba[2], 255];

    let mut writes = 0u64;
    for py in y_start..y_end {
        let my = usize::try_from(py - origin_y).unwrap_or(0);
        let row_dst_start = (usize::try_from(py).unwrap_or(0) * tw_usize + ux_start) * 4;
        let row_dst_end = row_dst_start + span_w * 4;
        let row_mask_start = my * mw_usize + mx_start;
        let row_mask_end = row_mask_start + span_w;
        if row_dst_end > dst.len() || row_mask_end > mask.alpha.len() {
            continue;
        }
        let dst_slice = &mut dst[row_dst_start..row_dst_end];
        let mask_slice = &mask.alpha[row_mask_start..row_mask_end];
        let (dst_pxs, _) = dst_slice.as_chunks_mut::<4>();

        if sa == 255 {
            for (d, &cov_u8) in dst_pxs.iter_mut().zip(mask_slice) {
                if cov_u8 == 0 {
                    continue;
                }
                if cov_u8 == 255 {
                    *d = opaque_px;
                    writes += 1;
                    continue;
                }
                let eff_a = u16::from(cov_u8);
                let inv_a = 255 - eff_a;
                d[0] = div255(sr * eff_a + u16::from(d[0]) * inv_a);
                d[1] = div255(sg * eff_a + u16::from(d[1]) * inv_a);
                d[2] = div255(sb * eff_a + u16::from(d[2]) * inv_a);
                if d[3] != 255 {
                    d[3] = (eff_a + u16::from(div255(u16::from(d[3]) * inv_a))).min(255) as u8;
                }
                writes += 1;
            }
        } else {
            for (d, &cov_u8) in dst_pxs.iter_mut().zip(mask_slice) {
                if cov_u8 == 0 {
                    continue;
                }
                let eff_a = u16::from(div255(u16::from(cov_u8) * sa));
                if eff_a == 0 {
                    continue;
                }
                let inv_a = 255 - eff_a;
                d[0] = div255(sr * eff_a + u16::from(d[0]) * inv_a);
                d[1] = div255(sg * eff_a + u16::from(d[1]) * inv_a);
                d[2] = div255(sb * eff_a + u16::from(d[2]) * inv_a);
                if d[3] != 255 {
                    d[3] = (eff_a + u16::from(div255(u16::from(d[3]) * inv_a))).min(255) as u8;
                }
                writes += 1;
            }
        }
    }
    writes
}
