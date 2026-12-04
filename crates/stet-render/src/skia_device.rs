// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! tiny-skia implementation of the `OutputDevice` trait.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

#[cfg(feature = "parallel")]
use rayon::prelude::*;
use stet_tiny_skia::{
    BlendMode, Color, FillRule as SkiaFillRule, LineCap as SkiaLineCap, LineJoin as SkiaLineJoin,
    Mask, Paint, Path, PathBuilder, Pixmap, Stroke, StrokeDash, Transform,
};

use crate::clip_neighbours::{ClipEdgeState, ClipNeighbours, Meeting, MetPiece, clip_key};
#[cfg(feature = "ps-device")]
use stet_core::device::OutputDevice;
use stet_fonts::geometry::{Matrix, PathSegment, PsPath};
use stet_graphics::color::{DeviceColor, FillRule, LineCap, LineJoin};
#[cfg(feature = "ps-device")]
use stet_graphics::device::PageSinkFactory;
use stet_graphics::device::{
    AxialShadingParams, ClipParams, FillParams, ImageColorSpace, ImageParams, MeshShadingParams,
    PatchShadingParams, RadialShadingParams, ShadingColorSpace, ShadingVertex, StrokeParams,
    TintLookupTable, TransferState, TransferTable,
};
use stet_graphics::icc::{BpcMode, IccCache, IccCacheOptions};
use stet_graphics::layer_set::LayerSet;

/// Axis-aligned rectangle in device pixel coordinates.
#[derive(Clone, Copy)]
struct ClipRect {
    x0: u32,
    y0: u32, // top-left (inclusive)
    x1: u32,
    y1: u32, // bottom-right (exclusive)
}

impl ClipRect {
    /// The rectangle that holds no pixel.
    const EMPTY: ClipRect = ClipRect {
        x0: 0,
        y0: 0,
        x1: 0,
        y1: 0,
    };

    /// The whole of a `w` x `h` surface.
    fn whole(w: u32, h: u32) -> ClipRect {
        ClipRect {
            x0: 0,
            y0: 0,
            x1: w,
            y1: h,
        }
    }

    /// How many pixels the rectangle holds.
    fn area(&self) -> u64 {
        if self.is_empty() {
            0
        } else {
            (self.x1 - self.x0) as u64 * (self.y1 - self.y0) as u64
        }
    }

    /// Intersect two rectangles. Result may be empty.
    fn intersect(&self, other: &ClipRect) -> ClipRect {
        ClipRect {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }

    fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    /// True if this rect covers the entire page.
    fn is_full_page(&self, w: u32, h: u32) -> bool {
        self.x0 == 0 && self.y0 == 0 && self.x1 == w && self.y1 == h
    }

    /// Create a mask with 255 inside the rect, 0 outside.
    fn make_mask(self, w: u32, h: u32) -> Option<Mask> {
        if self.is_empty() {
            return None;
        }
        let mut mask = Mask::new(w, h)?;
        let data = mask.data_mut();
        let stride = w as usize;
        for y in self.y0..self.y1 {
            let row_start = y as usize * stride + self.x0 as usize;
            let row_end = y as usize * stride + self.x1 as usize;
            data[row_start..row_end].fill(255);
        }
        Some(mask)
    }
}

/// Clip region: either a simple rectangle (fast) or a full rasterized mask.
enum ClipRegion {
    Rect(ClipRect, RectMask),
    Mask(Arc<ClipMask>),
}

impl ClipRegion {
    /// A rectangular clip, with no mask made for it yet.
    fn rect(rect: ClipRect) -> Self {
        ClipRegion::Rect(rect, RectMask::default())
    }

    /// A clip that is the whole of `mask`, about which nothing is known.
    #[cfg(feature = "ps-device")]
    fn mask(mask: Mask) -> Self {
        ClipRegion::Mask(Arc::new(ClipMask::whole(mask)))
    }
}

/// A rasterised clip, and the rectangle outside which it lets nothing
/// through.
///
/// A mask is a byte for every pixel of the surface, but a clip is usually a
/// small part of it, and a page may set thousands of them. Copying,
/// clearing and intersecting whole masks made the cost of each clip the
/// size of the surface; knowing where a mask can be other than zero makes
/// it the size of the clip. Painting sees an ordinary mask.
///
/// A mask is shared between the clip in force and the cache of masks
/// already rasterised, so that a clip set a second time is not copied. One
/// that is shared is never written to.
struct ClipMask {
    mask: Mask,
    /// Every sample outside this is 0.
    bounds: ClipRect,
    /// What the mask was made from, if that is known: the hash of the clip
    /// path rasterised into it, combined with that of each mask and
    /// rectangle it has since been intersected with. Two masks of one
    /// surface with the same key hold the same samples, which is what lets
    /// an intersection made before be found again instead of made again.
    key: Option<u64>,
}

/// The key of what two things with keys `a` and `b` make together.
fn combine_clip_keys(a: u64, b: u64, kind: u8) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (kind, a, b).hash(&mut hasher);
    hasher.finish()
}

/// The key of a mask with key `key` once nothing is let through outside
/// `rect`.
fn clip_key_within(key: Option<u64>, rect: &ClipRect) -> Option<u64> {
    let corners = ((rect.x0 as u64) << 32 | rect.y0 as u64).rotate_left(17)
        ^ ((rect.x1 as u64) << 32 | rect.y1 as u64);
    key.map(|key| combine_clip_keys(key, corners, 1))
}

impl ClipMask {
    /// A mask about whose contents nothing is known.
    fn whole(mask: Mask) -> Self {
        let bounds = ClipRect::whole(mask.width(), mask.height());
        ClipMask {
            mask,
            bounds,
            key: None,
        }
    }

    /// A mask that lets nothing through.
    fn blank(w: u32, h: u32) -> Self {
        ClipMask {
            mask: Mask::new(w, h).expect("Failed to create mask"),
            bounds: ClipRect::EMPTY,
            key: None,
        }
    }

    /// The samples of the mask, a row of the surface after another.
    fn data(&self) -> &[u8] {
        self.mask.data()
    }

    /// Let nothing through.
    fn clear(&mut self) {
        self.zero_outside(&ClipRect::EMPTY);
        self.key = None;
    }

    /// Let nothing through outside `rect`.
    fn clip_to(&mut self, rect: &ClipRect) {
        self.zero_outside(rect);
        self.key = clip_key_within(self.key, rect);
    }

    /// Zero the samples outside `rect`, and draw the bounds in to it.
    fn zero_outside(&mut self, rect: &ClipRect) {
        let old = self.bounds;
        let kept = old.intersect(rect);
        let stride = self.mask.width() as usize;
        let data = self.mask.data_mut();
        let mut zero = |y: u32, x0: u32, x1: u32| {
            let row = y as usize * stride;
            data[row + x0 as usize..row + x1 as usize].fill(0);
        };
        if kept.is_empty() {
            for y in old.y0..old.y1 {
                zero(y, old.x0, old.x1);
            }
            self.bounds = ClipRect::EMPTY;
            return;
        }
        for y in (old.y0..kept.y0).chain(kept.y1..old.y1) {
            zero(y, old.x0, old.x1);
        }
        for y in kept.y0..kept.y1 {
            zero(y, old.x0, kept.x0);
            zero(y, kept.x1, old.x1);
        }
        self.bounds = kept;
    }

    /// Intersect with `other`: each sample becomes the lesser of itself and
    /// the sample of `other` at the same place.
    ///
    /// The lesser, not the product. For masks of 0 and 255 they are the
    /// same. Where edges are soft, a pixel that both clips cover in part
    /// is most often one edge met twice — the same path set again, a shape
    /// inside the box that bounds it — and that pixel is covered as far as
    /// either clip covers it, not that far squared.
    fn multiply_by(&mut self, other: &ClipMask) {
        self.key = ClipMask::product_key(self, other);
        self.zero_outside(&other.bounds);
        let both = self.bounds;
        let stride = self.mask.width() as usize;
        let (dst, src) = (self.mask.data_mut(), other.mask.data());
        for y in both.y0..both.y1 {
            let row = y as usize * stride;
            let span = row + both.x0 as usize..row + both.x1 as usize;
            least_samples(&mut dst[span.clone()], &src[span]);
        }
    }

    /// Become the intersection of `a` and `b`. The mask must be letting
    /// nothing through, as one fresh from the pool is.
    fn set_product(&mut self, a: &ClipMask, b: &ClipMask) {
        self.copy_part(a, &b.bounds);
        self.key = a.key;
        self.multiply_by(b);
    }

    /// The key of the intersection of two masks. A product is the same
    /// either way round, so the key is too.
    fn product_key(a: &ClipMask, b: &ClipMask) -> Option<u64> {
        let (a, b) = (a.key?, b.key?);
        Some(combine_clip_keys(a.min(b), a.max(b), 0))
    }

    /// Become `source` inside `rect` and nothing outside it. The mask must
    /// be letting nothing through.
    fn set_part(&mut self, source: &ClipMask, rect: &ClipRect) {
        self.copy_part(source, rect);
        self.key = clip_key_within(source.key, rect);
    }

    /// Copy the samples of `source` inside `rect` into a mask that is
    /// letting nothing through.
    fn copy_part(&mut self, source: &ClipMask, rect: &ClipRect) {
        debug_assert!(self.bounds.is_empty());
        let part = source.bounds.intersect(rect);
        if part.is_empty() {
            return;
        }
        let stride = self.mask.width() as usize;
        let (dst, src) = (self.mask.data_mut(), source.mask.data());
        for y in part.y0..part.y1 {
            let row = y as usize * stride;
            let span = row + part.x0 as usize..row + part.x1 as usize;
            dst[span.clone()].copy_from_slice(&src[span]);
        }
        self.bounds = part;
    }

    /// Whether every sample outside the bounds is 0, as it must be. Looks
    /// at every sample, so it is for assertions and tests.
    fn is_zero_outside_bounds(&self) -> bool {
        let stride = self.mask.width() as usize;
        let b = self.bounds;
        self.mask.data().iter().enumerate().all(|(i, &sample)| {
            let (x, y) = ((i % stride) as u32, (i / stride) as u32);
            sample == 0 || (x >= b.x0 && x < b.x1 && y >= b.y0 && y < b.y1)
        })
    }

    /// The mask alone, copied only if something else still holds it.
    #[cfg(feature = "ps-device")]
    fn into_mask(shared: Arc<ClipMask>) -> Mask {
        match Arc::try_unwrap(shared) {
            Ok(own) => own.mask,
            Err(shared) => shared.mask.clone(),
        }
    }
}

/// The mask of a rectangular clip, made the first time something is painted
/// through it and kept for as long as the clip stands.
///
/// Painting takes a mask, so a rectangle that is not the whole surface has
/// to become one. Making it afresh for every element allocated and filled a
/// surface-sized buffer per glyph: on a page of text inside a clipping
/// rectangle, which is how word processors write every page, that was more
/// work than drawing the glyphs. The clip changes a few dozen times on such
/// a page and is painted through thousands of times.
#[derive(Default)]
struct RectMask(std::sync::OnceLock<(u32, u32, Option<Mask>)>);

impl RectMask {
    /// The mask of `rect` on a `w` x `h` surface, if this is the size it
    /// was first asked for at. `None` means it was made for another size:
    /// the caller makes its own.
    fn get(&self, rect: ClipRect, w: u32, h: u32) -> Option<Option<&Mask>> {
        let (made_w, made_h, mask) = self.0.get_or_init(|| (w, h, rect.make_mask(w, h)));
        ((*made_w, *made_h) == (w, h)).then_some(mask.as_ref())
    }
}

/// tiny-skia based raster device.
// `SkiaDevice` exists only to be driven by the PostScript interpreter
// through `OutputDevice`; the free rendering entry points work straight
// from a `DisplayList` and never touch it. Gated with the trait impl so a
// consumer that only rasterizes drops `stet-core` entirely.
#[cfg(feature = "ps-device")]
pub struct SkiaDevice {
    pixmap: Pixmap,
    /// Page dimensions in device pixels. Stored separately so we can shrink
    /// the pixmap during banded rendering without losing page size info.
    page_w: u32,
    page_h: u32,
    /// Device resolution in DPI (for hairline width decisions).
    dpi: f64,
    clip_region: Option<ClipRegion>,
    /// Cache of rasterized clip masks keyed by path hash.
    /// Only paths seen more than once are cached (cache-on-second-sight).
    clip_mask_cache: HashMap<u64, Mask>,
    clip_mask_seen: HashSet<u64>,
    /// Recycled mask buffer to avoid repeated alloc/dealloc of large masks.
    spare_mask: Option<Mask>,
    /// Receiver for background render result (pipelined multi-page rendering).
    /// Uses rayon::spawn + oneshot channel to avoid OS thread spawn overhead.
    pending_render: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    /// Factory for creating page sinks (PNG, viewer, etc.).
    sink_factory: Box<dyn PageSinkFactory>,
    /// Raw bytes of the system CMYK ICC profile (for building render-thread IccCaches).
    system_cmyk_bytes: Option<std::sync::Arc<Vec<u8>>>,
    /// Black-point compensation for the render-thread IccCaches, so
    /// conversions made at render time (DeviceCMYK images, overprint)
    /// agree with the ones the interpreter made while painting.
    bpc_mode: BpcMode,
    /// Transient IccCache used during non-banded replay_to_device rendering.
    render_icc_cache: Option<IccCache>,
    /// Disable anti-aliasing for all fill/stroke operations (matches GhostScript).
    no_aa: bool,
    /// Route `replay_and_show` through the viewport code path instead of the
    /// banded full-page path. Used by `--device viewport-png` to audit the
    /// viewport pipeline against the banded PNG baselines — same display list,
    /// different culling/epoch logic, same expected output.
    use_viewport_path: bool,
    /// OCG visibility overrides applied to every render that consults
    /// the layer system. Defaults to empty (every layer falls back to
    /// its `default_visible`); a consumer building a layer panel can
    /// install an explicit set via `set_layer_set`.
    layer_set: LayerSet,
    /// What the page's unpainted areas are left as.
    page_background: PageBackground,
}

/// What a page's unpainted areas are left as.
///
/// [`White`](Self::White) gives an opaque page on white paper, as printed.
/// [`Transparent`](Self::Transparent) leaves every pixel no mark covers at
/// alpha 0 and hands the result back as straight (non-premultiplied) RGBA —
/// what artwork placed over other content wants.
///
/// Marked `#[non_exhaustive]`: other backgrounds may be added, so `match` on
/// it with a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum PageBackground {
    /// Composite onto white paper. The output is opaque.
    #[default]
    White,
    /// Leave unpainted areas clear. The output is straight-alpha RGBA.
    Transparent,
}

impl PageBackground {
    fn is_transparent(self) -> bool {
        matches!(self, PageBackground::Transparent)
    }
}

#[cfg(feature = "ps-device")]
impl SkiaDevice {
    /// Create a new device with the given page dimensions and default PNG output.
    ///
    /// Defers the full-page pixmap allocation — only a 1×1 placeholder is
    /// created here. The full pixmap is allocated lazily in `replay_and_show`
    /// only when the non-banded rendering path is needed.
    pub fn new(width: u32, height: u32) -> Self {
        Self::with_sink_factory(width, height, Box::new(crate::PngSinkFactory))
    }

    /// Create a new device with a custom page sink factory.
    pub fn with_sink_factory(
        width: u32,
        height: u32,
        sink_factory: Box<dyn PageSinkFactory>,
    ) -> Self {
        // Only the lower bound is enforced here, and deliberately so.
        //
        // These dimensions are `page_points * dpi / 72`, and the two factors
        // have different provenance: the points come from the file and are
        // untrusted, but the DPI is the caller's explicit request. Capping the
        // product punishes the caller for the file's exaggeration — a 1200 dpi
        // prepress proof of a large-format page is a legitimate gigapixel
        // render, and refusing it is worse than the attack it prevents. The
        // page size is bounded upstream, in points, where the untrusted value
        // actually enters (see `Context::max_page_size_points`).
        //
        // Zero, on the other hand, is never meaningful: `Pixmap::new` returns
        // `None` for a zero dimension and the call below used to `.expect()`
        // on it, so `<< /PageSize [-1 -1] >> setpagedevice` panicked the
        // renderer outright.
        let width = width.max(1);
        let height = height.max(1);
        // Estimate DPI from page height (assumes ~792pt US Letter as reference).
        // Close enough for hairline width threshold decisions.
        let dpi = height as f64 * 72.0 / 792.0;

        // Start with a tiny placeholder. The full-page pixmap is allocated
        // lazily only when the non-banded path is used (small pages / low DPI).
        // For banded rendering, band-sized pixmaps are created in replay_and_show.
        let pixmap = Pixmap::new(1, 1).expect("Failed to create placeholder pixmap");
        Self {
            pixmap,
            page_w: width,
            page_h: height,
            dpi,
            clip_region: None,
            clip_mask_cache: HashMap::new(),
            clip_mask_seen: HashSet::new(),
            spare_mask: None,
            pending_render: None,
            sink_factory,
            system_cmyk_bytes: None,
            bpc_mode: BpcMode::default(),
            render_icc_cache: None,
            no_aa: false,
            use_viewport_path: false,
            layer_set: LayerSet::new(),
            page_background: PageBackground::default(),
        }
    }

    /// Route rendering through the viewport pipeline. Used by the visual
    /// test runner's `--device viewport-png` mode.
    pub fn set_use_viewport_path(&mut self, on: bool) {
        self.use_viewport_path = on;
    }

    /// Replace the device's OCG visibility overrides.
    ///
    /// The empty default has every layer fall back to its
    /// `default_visible` baked into the display list. Callers building
    /// a layer panel hand in a populated [`LayerSet`] each render
    /// pass.
    pub fn set_layer_set(&mut self, layer_set: LayerSet) {
        self.layer_set = layer_set;
    }

    /// Read-only view of the device's current OCG visibility overrides.
    pub fn layer_set(&self) -> &LayerSet {
        &self.layer_set
    }

    /// Ensure `self.pixmap` is allocated at full page dimensions.
    /// Called before non-banded rendering which operates on the full pixmap.
    fn ensure_full_pixmap(&mut self) {
        if self.pixmap.width() != self.page_w || self.pixmap.height() != self.page_h {
            // Dimensions are clamped at construction, so this only fails when
            // the allocation itself does — a page large enough to exhaust
            // memory. Keep the existing pixmap and carry on: the page renders
            // wrong, which is what a page that size was always going to do,
            // rather than taking the process down.
            let Some(pixmap) = Pixmap::new(self.page_w, self.page_h) else {
                eprintln!(
                    "Warning: could not allocate a {}x{} page pixmap; \
                     rendering into the existing {}x{} buffer instead",
                    self.page_w,
                    self.page_h,
                    self.pixmap.width(),
                    self.pixmap.height()
                );
                return;
            };
            self.pixmap = pixmap;
            // Clear, not paper: the page is an isolated group, composited
            // onto paper by `show_page` (ISO 32000-1 §11.4.7).
            self.pixmap.fill(Color::TRANSPARENT);
        }
    }

    /// Get the underlying pixmap (for testing).
    pub fn pixmap(&self) -> &Pixmap {
        &self.pixmap
    }

    /// Set the system CMYK ICC profile bytes for ICC-aware rendering.
    pub fn set_system_cmyk_bytes(&mut self, bytes: std::sync::Arc<Vec<u8>>) {
        self.system_cmyk_bytes = Some(bytes);
    }

    /// Set the black-point compensation mode for render-time colour
    /// conversion. Pass the interpreter's
    /// [`IccCache::bpc_mode`](stet_graphics::icc::IccCache::bpc_mode) so
    /// colours converted while rendering (DeviceCMYK images, overprint)
    /// agree with the ones converted while painting.
    pub fn set_bpc_mode(&mut self, bpc_mode: BpcMode) {
        self.bpc_mode = bpc_mode;
    }

    /// Disable anti-aliasing for all fill/stroke operations.
    pub fn set_no_aa(&mut self, no_aa: bool) {
        self.no_aa = no_aa;
    }

    /// What the page's unpainted areas are left as. Applies to the banded and
    /// full-page paths; the viewport audit path (`set_use_viewport_path`)
    /// always composites onto paper.
    pub fn set_page_background(&mut self, background: PageBackground) {
        self.page_background = background;
    }
}

/// Convert a PostScript `Matrix` to tiny-skia `Transform` (f32).
fn to_transform(m: &Matrix) -> Transform {
    Transform::from_row(
        m.a as f32,
        m.b as f32,
        m.c as f32,
        m.d as f32,
        m.tx as f32,
        m.ty as f32,
    )
}

/// Convert a `DeviceColor` to tiny-skia `Paint`.
fn to_paint(color: &DeviceColor) -> Paint<'static> {
    to_paint_alpha(color, 1.0, 0, false)
}

/// Convert a `DeviceColor` to tiny-skia `Paint` with the given opacity and blend mode.
fn to_paint_alpha(color: &DeviceColor, alpha: f64, blend_mode: u8, no_aa: bool) -> Paint<'static> {
    let mut paint = Paint::default();
    let a = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
    paint.set_color_rgba8(
        (color.r * 255.0).round().clamp(0.0, 255.0) as u8,
        (color.g * 255.0).round().clamp(0.0, 255.0) as u8,
        (color.b * 255.0).round().clamp(0.0, 255.0) as u8,
        a,
    );
    paint.anti_alias = !no_aa;
    paint.blend_mode = u8_to_blend_mode(blend_mode);
    paint
}

/// The transfer function a paint applies: its own when the paint is fully
/// opaque, and otherwise none, the page default (ISO 32000-1 §11.7.5.2).
/// Fully opaque means alpha 1 and the Normal blend mode here, and nothing
/// transparent enclosing the paint (`suppressed`, from
/// [`RenderContext::transfer_suppressed`]).
///
/// The rule is applied per paint, so a transparent paint over an opaque one
/// leaves the opaque one's function in place beneath it, where the spec
/// reverts that region to the default. Ghostscript does the same; being
/// exact would need a per-pixel record of whose function applies.
fn paint_transfer(
    transfer: &TransferState,
    alpha: f64,
    blend_mode: u8,
    suppressed: bool,
) -> Option<&TransferState> {
    (!suppressed && alpha >= 1.0 && blend_mode == 0 && transfer.has_functions()).then_some(transfer)
}

/// `color` with its RGB passed through `transfer`. The native CMYK is kept:
/// the CMYK buffer tracks ink, which a transfer function on an RGB device
/// leaves alone.
fn transfer_color<'c>(
    color: &'c DeviceColor,
    transfer: Option<&TransferState>,
) -> std::borrow::Cow<'c, DeviceColor> {
    match transfer {
        None => std::borrow::Cow::Borrowed(color),
        Some(t) => {
            let [r, g, b] = t.apply_rgb([color.r, color.g, color.b]);
            std::borrow::Cow::Owned(DeviceColor {
                r,
                g,
                b,
                ..color.clone()
            })
        }
    }
}

/// An RGB colour in `[0, 1]` passed through `transfer`, if any.
fn transfer_rgb(transfer: Option<&TransferState>, rgb: (f64, f64, f64)) -> (f64, f64, f64) {
    match transfer {
        None => rgb,
        Some(t) => {
            let [r, g, b] = t.apply_rgb([rgb.0, rgb.1, rgb.2]);
            (r, g, b)
        }
    }
}

/// Map a blend mode byte (0–15) to the corresponding tiny-skia `BlendMode`.
fn u8_to_blend_mode(mode: u8) -> BlendMode {
    match mode {
        1 => BlendMode::Multiply,
        2 => BlendMode::Screen,
        3 => BlendMode::Overlay,
        4 => BlendMode::Darken,
        5 => BlendMode::Lighten,
        6 => BlendMode::ColorDodge,
        7 => BlendMode::ColorBurn,
        8 => BlendMode::HardLight,
        9 => BlendMode::SoftLight,
        10 => BlendMode::Difference,
        11 => BlendMode::Exclusion,
        12 => BlendMode::Hue,
        13 => BlendMode::Saturation,
        14 => BlendMode::Color,
        15 => BlendMode::Luminosity,
        _ => BlendMode::SourceOver,
    }
}

/// Convert a `PsPath` to tiny-skia `Path`.
/// Maximum coordinate magnitude for path rasterization.
/// Coordinates beyond this cause integer overflow in the scanline rasterizer.
/// 1e6 is well beyond any real page (e.g. 612×792 pt at 600 DPI = ~5100×6600 px)
/// but safely within f32 precision and fixed-point limits.
const MAX_PATH_COORD: f32 = 1e6;

fn build_skia_path(path: &PsPath) -> Option<stet_tiny_skia::Path> {
    // Sized up front, so that the builder never has to grow. A page of text
    // makes one of these per glyph per band, and growing each one a few
    // points at a time kept every band's thread waiting on the allocator.
    let points: usize = path
        .segments
        .iter()
        .map(|seg| match seg {
            PathSegment::MoveTo(..) | PathSegment::LineTo(..) => 1,
            PathSegment::CurveTo { .. } => 3,
            PathSegment::ClosePath => 0,
        })
        .sum();
    // A segment drawn without a `MoveTo` before it has one put in for it,
    // which the room for one more of each allows for a path's first.
    let mut pb = PathBuilder::with_capacity(path.segments.len() + 1, points + 1);

    for seg in &path.segments {
        match seg {
            PathSegment::MoveTo(x, y) => {
                pb.move_to(*x as f32, *y as f32);
            }
            PathSegment::LineTo(x, y) => {
                pb.line_to(*x as f32, *y as f32);
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                pb.cubic_to(
                    *x1 as f32, *y1 as f32, *x2 as f32, *y2 as f32, *x3 as f32, *y3 as f32,
                );
            }
            PathSegment::ClosePath => {
                pb.close();
            }
        }
    }

    let result = pb.finish()?;

    // Reject paths with extreme coordinates that would overflow the scanline
    // rasterizer's integer math. This handles corrupted PDF content streams
    // with garbled coordinates.
    let b = result.bounds();
    if b.left().abs() > MAX_PATH_COORD
        || b.top().abs() > MAX_PATH_COORD
        || b.right().abs() > MAX_PATH_COORD
        || b.bottom().abs() > MAX_PATH_COORD
    {
        return None;
    }

    Some(result)
}

/// One edge of a subpath, for telling whether the subpath has any area.
#[derive(Clone, Copy)]
struct PathEdge {
    from: (f64, f64),
    to: (f64, f64),
    /// The control points of a curve.
    controls: Option<((f64, f64), (f64, f64))>,
}

/// A stretch of a straight line that a subpath of no area lies along.
///
/// The line is held by its direction and its distance from the origin, and
/// the stretch by how far along the line it starts and ends, so that two
/// stretches of one line can be told to overlap.
#[derive(Clone, Copy)]
struct LineStretch {
    /// Unit direction, pointing right, or up when the line is vertical.
    direction: (f64, f64),
    /// Distance of the line from the origin, to the left of `direction`.
    offset: f64,
    low: f64,
    high: f64,
    /// How far apart two points of the subpath may be and count as one.
    eps: f64,
}

impl LineStretch {
    /// The stretch of the line through `origin` along `d`, a unit vector,
    /// from `low` to `high` measured from `origin`.
    fn new(origin: (f64, f64), d: (f64, f64), low: f64, high: f64, eps: f64) -> Self {
        // Directions a rounding error apart are one direction, and so are
        // the two ways along a line.
        let round = |v: f64| (v * 1e9).round() / 1e9;
        let (mut d, mut low, mut high) = ((round(d.0), round(d.1)), low, high);
        if d.0 < 0.0 || (d.0 == 0.0 && d.1 < 0.0) {
            d = (-d.0, -d.1);
            (low, high) = (-high, -low);
        }
        let along = d.0 * origin.0 + d.1 * origin.1;
        LineStretch {
            direction: d,
            offset: d.0 * origin.1 - d.1 * origin.0,
            low: low + along,
            high: high + along,
            eps,
        }
    }

    /// The point `along` the line.
    fn point(&self, along: f64) -> (f64, f64) {
        let d = self.direction;
        (
            d.0 * along - d.1 * self.offset,
            d.1 * along + d.0 * self.offset,
        )
    }
}

/// Adds `stretches` to `lines`, each line drawn once however many of the
/// stretches lie along it: two lines drawn over each other come out darker
/// than one where their edges are smoothed.
fn add_line_stretches(mut stretches: Vec<LineStretch>, lines: &mut Vec<PathSegment>) {
    let order = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal);
    stretches.sort_by(|a, b| {
        order(a.direction.0, b.direction.0)
            .then(order(a.direction.1, b.direction.1))
            .then(order(a.offset, b.offset))
    });
    let mut from = 0;
    while from < stretches.len() {
        // The stretches of one line: the same direction, and offsets that
        // run on from each other within a rounding error.
        let mut to = from + 1;
        while to < stretches.len()
            && stretches[to].direction == stretches[from].direction
            && stretches[to].offset - stretches[to - 1].offset
                <= stretches[to].eps.max(stretches[to - 1].eps)
        {
            to += 1;
        }
        let line = &mut stretches[from..to];
        line.sort_by(|a, b| order(a.low, b.low));
        let mut run = line[0];
        for next in &line[1..] {
            if next.low <= run.high + run.eps.max(next.eps) {
                run.high = run.high.max(next.high);
                continue;
            }
            push_line_stretch(&run, lines);
            run = LineStretch {
                offset: run.offset,
                ..*next
            };
        }
        push_line_stretch(&run, lines);
        from = to;
    }
}

/// Adds one stretch of a line to `lines`.
fn push_line_stretch(stretch: &LineStretch, lines: &mut Vec<PathSegment>) {
    let (from, to) = (stretch.point(stretch.low), stretch.point(stretch.high));
    lines.push(PathSegment::MoveTo(from.0, from.1));
    lines.push(PathSegment::LineTo(to.0, to.1));
}

/// A fill's path with the subpaths that enclose no area taken out of it.
struct ZeroAreaSplit {
    /// The lines the subpaths that enclosed no area lie along, each drawn
    /// once.
    lines: PsPath,
    /// The subpaths that enclose area, as they were.
    rest: PsPath,
}

/// Takes out of a fill's path the subpaths that enclose no area, or gives
/// `None` when every subpath encloses some.
///
/// A fill colours what its path encloses, and a path that runs out along a
/// line and back along the same line encloses nothing, so the rasterizer
/// paints no pixel for it. PostScript and PDF both paint such a path as a
/// line one pixel wide (PLRM 7.5.1: a pixel is painted if any part of it
/// lies inside the shape), and files rely on it: PDFs draw table rules as
/// rectangles of no height (`8 0 1031 0 re f`), and PostScript programs
/// fill a bare `moveto lineto`.
///
/// Two shapes of subpath are taken to enclose nothing:
///
/// - one whose points all lie on one straight line, which becomes the
///   piece of that line from its first point along the line to its last;
/// - one whose second half is its first half run backwards, curves
///   included, which becomes its first half.
///
/// Points are compared in the path's own space to within a part in ten
/// million of the largest coordinate, which is what a point carried through
/// a matrix and back can be out by; a shape that is merely thin is left to
/// the rasterizer.
fn split_zero_area(path: &PsPath) -> Option<ZeroAreaSplit> {
    let segments = &path.segments;
    let mut lines: Vec<PathSegment> = Vec::new();
    // The ranges of `segments` that are subpaths enclosing no area, each
    // with the point its subpath started at.
    let mut taken: Vec<(usize, usize, (f64, f64))> = Vec::new();
    let mut edges: Vec<PathEdge> = Vec::new();
    let mut stretches: Vec<LineStretch> = Vec::new();

    let mut start = (0.0, 0.0);
    let mut at = 0;
    while at < segments.len() {
        // A subpath runs from a `MoveTo`, or from where the one before it
        // was closed, up to the next `MoveTo` or just past a `ClosePath`.
        let first = at;
        if let PathSegment::MoveTo(x, y) = segments[at] {
            start = (x, y);
            at += 1;
        }
        let mut end = at;
        while end < segments.len() {
            match segments[end] {
                PathSegment::MoveTo(..) => break,
                PathSegment::ClosePath => {
                    end += 1;
                    break;
                }
                _ => end += 1,
            }
        }
        if zero_area_line(
            start,
            &segments[at..end],
            &mut edges,
            &mut stretches,
            &mut lines,
        ) {
            taken.push((first, end, start));
        }
        at = end.max(first + 1);
    }

    if taken.is_empty() {
        return None;
    }
    add_line_stretches(stretches, &mut lines);
    let mut rest = Vec::with_capacity(segments.len());
    let mut from = 0;
    for &(first, end, start) in &taken {
        rest.extend_from_slice(&segments[from..first]);
        // A subpath that follows a closed one without a `MoveTo` of its own
        // starts where that one did, and still must once that one is gone.
        if segments
            .get(end)
            .is_some_and(|next| !matches!(next, PathSegment::MoveTo(..)))
        {
            rest.push(PathSegment::MoveTo(start.0, start.1));
        }
        from = end;
    }
    rest.extend_from_slice(&segments[from..]);
    Some(ZeroAreaSplit {
        lines: PsPath { segments: lines },
        rest: PsPath { segments: rest },
    })
}

/// Tells whether the subpath that starts at `start` and runs through
/// `segments` encloses no area, and if so adds the line it lies along: to
/// `stretches` if that is a straight line, and to `lines` if it bends.
/// `edges` is scratch space.
fn zero_area_line(
    start: (f64, f64),
    segments: &[PathSegment],
    edges: &mut Vec<PathEdge>,
    stretches: &mut Vec<LineStretch>,
    lines: &mut Vec<PathSegment>,
) -> bool {
    let mut largest = start.0.abs().max(start.1.abs());
    for seg in segments {
        match *seg {
            PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => {
                largest = largest.max(x.abs()).max(y.abs());
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                for v in [x1, y1, x2, y2, x3, y3] {
                    largest = largest.max(v.abs());
                }
            }
            PathSegment::ClosePath => {}
        }
    }
    let eps = largest * 1e-7;
    let near = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() <= eps && (a.1 - b.1).abs() <= eps;

    // The subpath's edges, the closing one included (a fill closes a
    // subpath left open), without those of no length.
    edges.clear();
    let mut current = start;
    for seg in segments {
        match *seg {
            PathSegment::LineTo(x, y) => {
                if !near(current, (x, y)) {
                    edges.push(PathEdge {
                        from: current,
                        to: (x, y),
                        controls: None,
                    });
                }
                current = (x, y);
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                if !(near(current, (x1, y1)) && near(current, (x2, y2)) && near(current, (x3, y3)))
                {
                    edges.push(PathEdge {
                        from: current,
                        to: (x3, y3),
                        controls: Some(((x1, y1), (x2, y2))),
                    });
                }
                current = (x3, y3);
            }
            PathSegment::MoveTo(..) | PathSegment::ClosePath => {}
        }
    }
    if !near(current, start) {
        edges.push(PathEdge {
            from: current,
            to: start,
            controls: None,
        });
    }
    // A single point: nothing to draw a line along.
    let Some(first) = edges.first().copied() else {
        return false;
    };

    // All on one straight line? Measure each point's distance from the
    // line through the first edge that has a direction.
    let origin = first.from;
    let direction = edges.iter().find_map(|e| {
        let d = (e.to.0 - origin.0, e.to.1 - origin.1);
        let length = d.0.hypot(d.1);
        (length > eps).then_some((d.0 / length, d.1 / length))
    });
    if let Some(d) = direction {
        let (mut low, mut high) = (0.0f64, 0.0f64);
        let mut on_line = |p: (f64, f64)| {
            let v = (p.0 - origin.0, p.1 - origin.1);
            if (d.0 * v.1 - d.1 * v.0).abs() > eps {
                return false;
            }
            let along = d.0 * v.0 + d.1 * v.1;
            low = low.min(along);
            high = high.max(along);
            true
        };
        let straight = edges
            .iter()
            .all(|e| on_line(e.to) && e.controls.is_none_or(|(c1, c2)| on_line(c1) && on_line(c2)));
        if straight {
            stretches.push(LineStretch::new(origin, d, low, high, eps));
            return true;
        }
    }

    // Out and back the same way? Each edge of the first half is then an
    // edge of the second half reversed, the last against the first.
    let count = edges.len();
    if !count.is_multiple_of(2) {
        return false;
    }
    let retraced = (0..count / 2).all(|i| {
        let (out, back) = (edges[i], edges[count - 1 - i]);
        near(out.from, back.to)
            && near(out.to, back.from)
            && match (out.controls, back.controls) {
                (None, None) => true,
                (Some((o1, o2)), Some((b1, b2))) => near(o1, b2) && near(o2, b1),
                _ => false,
            }
    });
    if !retraced {
        return false;
    }
    lines.push(PathSegment::MoveTo(first.from.0, first.from.1));
    for e in &edges[..count / 2] {
        lines.push(match e.controls {
            None => PathSegment::LineTo(e.to.0, e.to.1),
            Some(((x1, y1), (x2, y2))) => PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3: e.to.0,
                y3: e.to.1,
            },
        });
    }
    true
}

/// The stroke that draws the lines of a fill whose path encloses no area:
/// as thin as a stroke gets, in the fill's colour and with its overprint
/// and transparency.
fn zero_area_stroke(params: &FillParams) -> StrokeParams {
    StrokeParams {
        color: params.color.clone(),
        line_width: 0.0,
        line_cap: LineCap::Butt,
        line_join: LineJoin::Round,
        miter_limit: 10.0,
        dash_pattern: stet_graphics::color::DashPattern::solid(),
        ctm: params.ctm,
        stroke_adjust: true,
        is_text_glyph: false,
        overprint: params.overprint,
        overprint_mode: params.overprint_mode,
        opm_paired: params.opm_paired,
        painted_channels: params.painted_channels,
        is_device_cmyk: params.is_device_cmyk,
        spot_color: params.spot_color.clone(),
        icc_color: params.icc_color.clone(),
        rendering_intent: params.rendering_intent,
        transfer: params.transfer.clone(),
        halftone: params.halftone.clone(),
        bg_ucr: params.bg_ucr.clone(),
        alpha: params.alpha,
        blend_mode: params.blend_mode,
        alpha_is_shape: params.alpha_is_shape,
    }
}

/// The lines of a fill whose path has subpaths enclosing no area, with the
/// stroke that draws them. A glyph has none: a font's outlines carry stray
/// contours that were never meant to show.
fn zero_area_lines(path: &PsPath, params: &FillParams) -> Option<(ZeroAreaSplit, StrokeParams)> {
    if params.is_text_glyph {
        return None;
    }
    split_zero_area(path).map(|split| (split, zero_area_stroke(params)))
}

/// Convert PostScript FillRule to tiny-skia FillRule.
fn to_fill_rule(rule: &FillRule) -> SkiaFillRule {
    match rule {
        FillRule::NonZeroWinding => SkiaFillRule::Winding,
        FillRule::EvenOdd => SkiaFillRule::EvenOdd,
        _ => SkiaFillRule::Winding,
    }
}

/// Convert PostScript LineCap to tiny-skia LineCap.
fn to_line_cap(cap: LineCap) -> SkiaLineCap {
    match cap {
        LineCap::Butt => SkiaLineCap::Butt,
        LineCap::Round => SkiaLineCap::Round,
        LineCap::Square => SkiaLineCap::Square,
        _ => SkiaLineCap::Butt,
    }
}

/// Convert PostScript LineJoin to tiny-skia LineJoin.
fn to_line_join(join: LineJoin) -> SkiaLineJoin {
    match join {
        LineJoin::Miter => SkiaLineJoin::Miter,
        LineJoin::Round => SkiaLineJoin::Round,
        LineJoin::Bevel => SkiaLineJoin::Bevel,
        _ => SkiaLineJoin::Miter,
    }
}

/// Detect if a path is an axis-aligned rectangle. Returns pixel-coordinate ClipRect if so.
/// Handles both CW and CCW winding, with optional trailing ClosePath.
fn detect_rect(path: &PsPath, page_w: u32, page_h: u32) -> Option<ClipRect> {
    let segs = &path.segments;
    // Expect: MoveTo + 3 LineTo + ClosePath (5 segments)
    // or MoveTo + 3 LineTo + LineTo(back to start) + ClosePath (6 segments)
    // or MoveTo + 3 LineTo (4 segments, implicitly closed)
    let (move_to, lines, _has_close) = match segs.len() {
        5 => {
            // MoveTo + 3 LineTo + ClosePath
            if !matches!(segs[4], PathSegment::ClosePath) {
                return None;
            }
            (&segs[0], &segs[1..4], true)
        }
        6 => {
            // MoveTo + 4 LineTo + ClosePath (4th LineTo returns to start)
            if !matches!(segs[5], PathSegment::ClosePath) {
                return None;
            }
            (&segs[0], &segs[1..5], true)
        }
        4 => {
            // MoveTo + 3 LineTo (no explicit close)
            (&segs[0], &segs[1..4], false)
        }
        _ => return None,
    };

    let PathSegment::MoveTo(mx, my) = move_to else {
        return None;
    };

    // Collect all corner points
    let mut pts = vec![(*mx, *my)];
    for seg in lines {
        match seg {
            PathSegment::LineTo(x, y) => pts.push((*x, *y)),
            _ => return None,
        }
    }

    // If 5 points (4 LineTos), last must return to start
    if pts.len() == 5 {
        let (fx, fy) = pts[0];
        let (lx, ly) = pts[4];
        if (fx - lx).abs() > 0.01 || (fy - ly).abs() > 0.01 {
            return None;
        }
        pts.truncate(4);
    }

    // Check axis-aligned: each edge must be horizontal or vertical
    for i in 0..4 {
        let (x1, y1) = pts[i];
        let (x2, y2) = pts[(i + 1) % 4];
        let dx = (x2 - x1).abs();
        let dy = (y2 - y1).abs();
        if dx > 0.01 && dy > 0.01 {
            return None; // diagonal edge
        }
    }

    // Compute bounding box
    let min_x = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let min_y = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let max_x = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
    let max_y = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);

    // Convert to pixel coords: floor for top-left, ceil for bottom-right, clamp to page
    let x0 = (min_x.floor().max(0.0) as u32).min(page_w);
    let y0 = (min_y.floor().max(0.0) as u32).min(page_h);
    let x1 = (max_x.ceil().max(0.0) as u32).min(page_w);
    let y1 = (max_y.ceil().max(0.0) as u32).min(page_h);

    Some(ClipRect { x0, y0, x1, y1 })
}

/// Zero out mask pixels outside the given rectangle bounds.
#[cfg(feature = "ps-device")]
fn intersect_mask_with_rect(mask: &mut Mask, rect: &ClipRect, w: u32, h: u32) {
    let data = mask.data_mut();
    let stride = w as usize;

    // Zero rows above rect
    if rect.y0 > 0 {
        let end = (rect.y0 as usize * stride).min(data.len());
        data[..end].fill(0);
    }

    // Zero rows below rect
    if rect.y1 < h {
        let start = (rect.y1 as usize * stride).min(data.len());
        data[start..].fill(0);
    }

    // Zero left and right margins within rect rows
    for y in rect.y0..rect.y1.min(h) {
        let row_start = y as usize * stride;
        // Left margin
        if rect.x0 > 0 {
            let end = row_start + rect.x0 as usize;
            data[row_start..end].fill(0);
        }
        // Right margin
        if rect.x1 < w {
            let start = row_start + rect.x1 as usize;
            let end = row_start + stride;
            data[start..end].fill(0);
        }
    }
}

/// Resolve a ClipRegion to an Option<&Mask> for paint operations.
/// Returns `None` if the clip is empty (caller should skip painting).
/// Returns `Some(None)` if no mask is needed (full page or no clip).
/// Returns `Some(Some(&Mask))` if a mask should be applied.
fn resolve_clip_mask<'a>(
    clip_region: &'a Option<ClipRegion>,
    temp_mask: &'a mut Option<Mask>,
    w: u32,
    h: u32,
) -> Option<Option<&'a Mask>> {
    match clip_region {
        None => Some(None),
        Some(ClipRegion::Mask(m)) => Some(Some(&m.mask)),
        Some(ClipRegion::Rect(rect, kept)) => {
            if rect.is_empty() {
                return None; // empty clip → skip painting
            }
            if rect.is_full_page(w, h) {
                return Some(None); // full page → no mask needed
            }
            if let Some(mask) = kept.get(*rect, w, h) {
                return Some(mask);
            }
            *temp_mask = rect.make_mask(w, h);
            Some(temp_mask.as_ref())
        }
    }
}

/// Hash a PsPath's segments for clip mask caching. Uses bit-exact f64 comparison
/// since paths are already in device space.
#[cfg(any(feature = "ps-device", test))]
fn hash_clip_path(path: &PsPath, fill_rule: &FillRule) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(fill_rule).hash(&mut hasher);
    for seg in &path.segments {
        match seg {
            PathSegment::MoveTo(x, y) => {
                0u8.hash(&mut hasher);
                x.to_bits().hash(&mut hasher);
                y.to_bits().hash(&mut hasher);
            }
            PathSegment::LineTo(x, y) => {
                1u8.hash(&mut hasher);
                x.to_bits().hash(&mut hasher);
                y.to_bits().hash(&mut hasher);
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                2u8.hash(&mut hasher);
                x1.to_bits().hash(&mut hasher);
                y1.to_bits().hash(&mut hasher);
                x2.to_bits().hash(&mut hasher);
                y2.to_bits().hash(&mut hasher);
                x3.to_bits().hash(&mut hasher);
                y3.to_bits().hash(&mut hasher);
            }
            PathSegment::ClosePath => {
                3u8.hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// Pixel-multiply two masks: dst[i] = dst[i] * src[i] / 255.
///
/// A clip mask is nearly all 0 and 255, where the product is 0 or the
/// other sample, so eight samples of `src` that are all one or all the
/// other are dealt with at once; only a mixed eight is multiplied out.
fn intersect_masks(dst: &mut Mask, src: &Mask) {
    multiply_samples(dst.data_mut(), src.data());
}

/// [`intersect_masks`] on two runs of samples of the same length.
fn multiply_samples(dst: &mut [u8], src: &[u8]) {
    let multiply = |d: &mut u8, s: u8| *d = ((*d as u16 * s as u16 + 127) / 255) as u8;
    let (dst_chunks, dst_tail) = dst.as_chunks_mut::<8>();
    let (src_chunks, src_tail) = src.as_chunks::<8>();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks) {
        match u64::from_ne_bytes(*s) {
            u64::MAX => {}
            0 => *d = [0; 8],
            _ => {
                for (d, &s) in d.iter_mut().zip(s) {
                    multiply(d, s);
                }
            }
        }
    }
    for (d, &s) in dst_tail.iter_mut().zip(src_tail) {
        multiply(d, s);
    }
}

/// What a clip's mask is remembered by within a band: everything the mask
/// depends on. That is the path, its fill rule and the matrix that places
/// it, and for a clip set by stroking, the stroke.
fn clip_mask_key(path: &PsPath, params: &ClipParams) -> u64 {
    let key = clip_key(path, params);
    match &params.stroke_params {
        None => key,
        Some(stroke) => {
            // Rare enough that its many fields are hashed as they print.
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            key.hash(&mut hasher);
            format!("{stroke:?}").hash(&mut hasher);
            hasher.finish()
        }
    }
}

/// Each sample of `dst` becomes the lesser of itself and the sample of
/// `src` at the same place, eight at a time where `src` lets everything or
/// nothing through.
fn least_samples(dst: &mut [u8], src: &[u8]) {
    let (dst_chunks, dst_tail) = dst.as_chunks_mut::<8>();
    let (src_chunks, src_tail) = src.as_chunks::<8>();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks) {
        match u64::from_ne_bytes(*s) {
            u64::MAX => {}
            0 => *d = [0; 8],
            _ => {
                for (d, &s) in d.iter_mut().zip(s) {
                    *d = (*d).min(s);
                }
            }
        }
    }
    for (d, &s) in dst_tail.iter_mut().zip(src_tail) {
        *d = (*d).min(s);
    }
}

/// How far from a hard piece of a clip's edge, in output pixels, a pixel's
/// centre may be and still take the hard mask's sample. It has to reach
/// every pixel the edge covers in part, from either side of it and for a
/// neighbour whose edge is a little way off.
const HARD_EDGE_REACH: f32 = 1.5;

/// Give `soft`, a clip path filled with anti-aliasing, the samples of
/// `hard`, the same path filled without, along the pieces of its edge
/// that another clip runs beside.
///
/// Neighbours that are both hard along the edge they share each let a
/// pixel through wholly or not at all there, as two hard clips do, and
/// between them they let through every pixel once. A neighbour that lies
/// over the others is left smooth, and has their colour carried across
/// first ([`pixels_to_carry`]).
fn harden_met_edges(
    soft: &mut Mask,
    hard: &Mask,
    met: crate::clip_neighbours::Met<'_>,
    scale: f32,
    ctx: &RenderContext<'_>,
) {
    let (w, h) = (soft.width() as usize, soft.height() as usize);
    let (dst, src) = (soft.data_mut(), hard.data());
    let place = |p: [f32; 2]| {
        (
            (p[0] - ctx.vp_x) * ctx.scale_x,
            (p[1] - ctx.vp_y) * ctx.scale_y,
        )
    };
    let reach = HARD_EDGE_REACH;
    let rows = rows_in_reach(ctx, reach);
    for piece in met
        .between(rows)
        .filter(|p| p.meeting(scale) == Meeting::Hard)
    {
        let (ax, ay) = place(piece.a);
        let (bx, by) = place(piece.b);
        // Most pieces of a path that crosses many bands are in another.
        if ay.max(by) + reach < 0.0
            || ay.min(by) - reach > h as f32
            || ax.max(bx) + reach < 0.0
            || ax.min(bx) - reach > w as f32
        {
            continue;
        }
        // Pixel centres are at half-integers.
        let x0 = (ax.min(bx) - reach - 0.5).ceil().max(0.0) as usize;
        let y0 = (ay.min(by) - reach - 0.5).ceil().max(0.0) as usize;
        let x1 = (((ax.max(bx) + reach - 0.5).floor() + 1.0).max(0.0) as usize).min(w);
        let y1 = (((ay.max(by) + reach - 0.5).floor() + 1.0).max(0.0) as usize).min(h);
        let (dx, dy) = (bx - ax, by - ay);
        let length_sq = dx * dx + dy * dy;
        for y in y0..y1 {
            let cy = y as f32 + 0.5 - ay;
            for x in x0..x1 {
                // Away from the edge the two fills agree.
                if dst[y * w + x] == src[y * w + x] {
                    continue;
                }
                let cx = x as f32 + 0.5 - ax;
                // The nearest point of the piece to the pixel's centre.
                let t = if length_sq > 0.0 {
                    ((cx * dx + cy * dy) / length_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let (ox, oy) = (cx - t * dx, cy - t * dy);
                if ox * ox + oy * oy <= reach * reach {
                    dst[y * w + x] = src[y * w + x];
                }
            }
        }
    }
}

/// The rows of the display list's device space that come within `reach`
/// output pixels of the pixmap being rendered.
fn rows_in_reach(ctx: &RenderContext<'_>, reach: f32) -> [f32; 2] {
    let from = |y: f32| y / ctx.scale_y + ctx.vp_y;
    // And a pixel more, against rounding.
    let reach = reach + 1.0;
    let (top, bottom) = (from(-reach), from(ctx.out_h as f32 + reach));
    [top.min(bottom), top.max(bottom)]
}

/// How far from a piece of edge, in output pixels, a pixel's centre may be
/// for the piece to cover the pixel in part.
const CARRY_REACH: f32 = 1.0;

/// The sine of the least lean of an edge's normal towards an axis for the
/// colour carried across the edge to be taken from the next pixel along
/// that axis: half a right angle either side of the diagonal.
const CARRY_LEAN: f32 = 0.38;

/// The pixels along `pieces`, which lie over neighbours painted before
/// them, that must be given a neighbour's colour before the path is first
/// painted through, each with the pixel to take it from.
///
/// `soft` is the path filled with anti-aliasing and `hard` without. A
/// pixel `hard` lets through was cut away from every neighbour, which are
/// hard along this edge and were filled by the same rule; if `soft` covers
/// it only in part, the path's paint will blend there with what the pixel
/// holds, and that has to be the neighbour's colour. It is taken from the
/// nearest pixel outward that `hard` does not let through: one the
/// neighbour was not cut away from.
fn pixels_to_carry<'p>(
    soft: &Mask,
    hard: &Mask,
    pieces: impl Iterator<Item = &'p MetPiece>,
    ctx: &RenderContext<'_>,
) -> Vec<(u32, u32)> {
    let (w, h) = (soft.width() as i64, soft.height() as i64);
    let (soft, hard) = (soft.data(), hard.data());
    let mut pixels = Vec::new();
    for piece in pieces {
        let (ax, ay) = (
            (piece.a[0] - ctx.vp_x) * ctx.scale_x,
            (piece.a[1] - ctx.vp_y) * ctx.scale_y,
        );
        let (bx, by) = (
            (piece.b[0] - ctx.vp_x) * ctx.scale_x,
            (piece.b[1] - ctx.vp_y) * ctx.scale_y,
        );
        let reach = CARRY_REACH;
        // Most pieces of a path that crosses many bands are in another.
        if ay.max(by) + reach < 0.0
            || ay.min(by) - reach > h as f32
            || ax.max(bx) + reach < 0.0
            || ax.min(bx) - reach > w as f32
        {
            continue;
        }
        let (dx, dy) = (bx - ax, by - ay);
        let length_sq = dx * dx + dy * dy;
        let [nx, ny] = piece.inward();
        // One step out along each axis the normal leans to, and failing
        // that along the one it leans to more, one step and then two.
        let out = |lean: f32| -lean.signum() as i64;
        let leans = |lean: f32| lean.abs() > CARRY_LEAN;
        let main = if nx.abs() >= ny.abs() {
            (out(nx), 0)
        } else {
            (0, out(ny))
        };
        let steps = [
            (
                if leans(nx) { out(nx) } else { 0 },
                if leans(ny) { out(ny) } else { 0 },
            ),
            main,
            (2 * main.0, 2 * main.1),
        ];
        let x0 = ((ax.min(bx) - reach - 0.5).ceil() as i64).max(0);
        let y0 = ((ay.min(by) - reach - 0.5).ceil() as i64).max(0);
        let x1 = ((ax.max(bx) + reach - 0.5).floor() as i64).min(w - 1);
        let y1 = ((ay.max(by) + reach - 0.5).floor() as i64).min(h - 1);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let to = (y * w + x) as usize;
                if hard[to] != 255 || soft[to] == 255 {
                    continue;
                }
                let (cx, cy) = (x as f32 + 0.5 - ax, y as f32 + 0.5 - ay);
                let t = if length_sq > 0.0 {
                    ((cx * dx + cy * dy) / length_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let (ox, oy) = (cx - t * dx, cy - t * dy);
                if ox * ox + oy * oy > reach * reach {
                    continue;
                }
                let from = steps.iter().find_map(|&(sx, sy)| {
                    let (fx, fy) = (x + sx, y + sy);
                    let inside = fx >= 0 && fy >= 0 && fx < w && fy < h;
                    let from = (fy * w + fx) as usize;
                    (inside && hard[from] == 0).then_some(from)
                });
                if let Some(from) = from {
                    pixels.push((to as u32, from as u32));
                }
            }
        }
    }
    pixels
}

/// Give each of `pixels` the colour of the pixel it is paired with, and
/// what is kept beside the pixmap about that pixel.
fn carry_across_met_edges(pixmap: &mut Pixmap, band_state: &mut BandState, pixels: &[(u32, u32)]) {
    let count = (pixmap.width() * pixmap.height()) as usize;
    let data = pixmap.data_mut();
    let mut cmyk = band_state
        .cmyk_buffer
        .as_deref_mut()
        .filter(|buf| buf.len() == count * 4);
    let mut spot = band_state
        .spot_mask
        .as_deref_mut()
        .filter(|buf| buf.len() == count);
    for &(to, from) in pixels {
        let (to, from) = (to as usize, from as usize);
        if to >= count || from >= count {
            continue;
        }
        data.copy_within(from * 4..from * 4 + 4, to * 4);
        if let Some(cmyk) = cmyk.as_deref_mut() {
            cmyk.copy_within(from * 4..from * 4 + 4, to * 4);
        }
        if let Some(spot) = spot.as_deref_mut() {
            spot[to] = spot[from];
        }
    }
}

// ---- Banded rendering support ----

use stet_graphics::display_list::{DisplayElement, DisplayList, OcgVisibility};

/// Band-local clip state, rebuilt for each band.
struct BandState {
    clip_region: Option<ClipRegion>,
    spare_mask: Option<Mask>,
    /// Per-band cache (cleared each band since masks are band-sized).
    clip_mask_cache: HashMap<u64, Arc<ClipMask>>,
    /// Persists across bands for cache-on-second-sight.
    clip_mask_seen: HashSet<u64>,
    /// The clips that lie over a neighbour painted before them.
    clip_meetings: ClipMeetings,
    /// The lines being stroked side by side, if the last stroke was one
    /// that could begin or carry on such a run.
    stroke_run: StrokeRun,
    /// Pool of recycled masks to avoid alloc/dealloc (mmap/munmap) per band.
    /// Nothing else holds a mask that is in the pool.
    mask_pool: Vec<Arc<ClipMask>>,
    /// Per-pixel CMYK tracking buffer for overprint simulation.
    /// Only allocated when the display list contains overprint elements.
    /// Layout: [C, M, Y, K] as f32 per pixel, band_w * band_h * 4 entries.
    cmyk_buffer: Option<Vec<f32>>,
    /// Per-pixel snapshot of pixmap RGBA *before* the first overprint paint
    /// touched that pixel in this band. Subsequent overprint paints at the
    /// same pixel blend their result against this snapshot instead of the
    /// current (already-overprinted) pixmap, so AA edges of stacked overprints
    /// do not leak earlier colour through later paints.
    /// Lazily allocated on first overprint paint. 4 bytes per pixel.
    op_bg_snapshot: Option<Vec<u8>>,
    /// Parallel to `op_bg_snapshot`: 1 byte per pixel, non-zero iff the
    /// snapshot for that pixel has been captured. Reset to zero over the
    /// paint bbox on non-overprint writes so a later non-overprint fill
    /// establishes a fresh backdrop for subsequent overprints.
    op_touched: Option<Vec<u8>>,
    /// Per-pixel marker for "this pixel's pixmap colour includes spot-
    /// colorant contribution not reflected in `cmyk_buffer`". Set by
    /// DeviceN/Separation paints that include at least one spot colorant
    /// (i.e. `process_cmyk != native_cmyk`). Consulted by CMYK overprint
    /// rendering so the no-op-delta skip only fires on pixels where
    /// preserving the pixmap actually preserves spot colour — other pixels
    /// still go through the ICC(new_cmyk) replace path.
    spot_mask: Option<Vec<u8>>,
}

/// A run of straight lines stroked side by side, each a step across from
/// the last and no farther than its own width: a blend drawn the way
/// programs drew one before there were shadings, as a few hundred lines of
/// slowly changing colour that overlap a little.
///
/// Painted one after another with smooth edges, such lines let the page
/// show between them. A pixel that one line covers the top six tenths of
/// and the next the bottom six tenths is covered, yet painting them in
/// turn leaves a sixth of what was underneath: each line is laid over the
/// pixel as though the other might lie anywhere in it. Where the pixels
/// are finer than the lines only the rows at the joins show it; where the
/// lines are finer than the pixels every row does, by an amount that
/// drifts as the lines fall differently on the rows, and the blend is
/// striped.
///
/// Within a run each line is known to lie a step across from the last,
/// so it is known how much fresh ground it can cover in a pixel: a strip
/// as wide as the step. What the run has covered of each pixel is kept,
/// and a line is painted so that the page shows through by what is still
/// uncovered after it, not by what the line alone would leave.
#[derive(Default)]
struct StrokeRun {
    /// The last stroke, if it could begin or carry on a run.
    last: Option<RunStroke>,
    /// Whether a second line has joined the first. Until then nothing is
    /// kept and nothing is painted differently.
    running: bool,
    /// How much of each pixel the run has covered, 255 for all of it.
    covered: Vec<u8>,
    /// The coverage one line is painted through; clear between lines.
    through: Option<Mask>,
    /// The pixels `covered` has been written in: columns, then rows.
    touched: Option<(usize, usize, usize, usize)>,
}

/// A stroke that could be one of a [`StrokeRun`]: a single straight line.
struct RunStroke {
    /// The ends of the line as its path gives them.
    line: [(f32, f32); 2],
    stroke: Stroke,
    transform: Transform,
    /// The colour it is painted.
    color: [f64; 3],
    /// The ends of the line on the page, in pixels.
    ends: [(f32, f32); 2],
    /// How thick the line is drawn, in pixels across it.
    thickness: f32,
}

impl RunStroke {
    fn of(
        path: &PsPath,
        stroke: &Stroke,
        transform: Transform,
        color: &DeviceColor,
    ) -> Option<Self> {
        let [PathSegment::MoveTo(x0, y0), PathSegment::LineTo(x1, y1)] = path.segments[..] else {
            return None;
        };
        if stroke.dash.is_some() {
            return None;
        }
        let (x0, y0, x1, y1) = (x0 as f32, y0 as f32, x1 as f32, y1 as f32);
        let on_page = |x: f32, y: f32| {
            (
                transform.sx * x + transform.kx * y + transform.tx,
                transform.ky * x + transform.sy * y + transform.ty,
            )
        };
        let ends = [on_page(x0, y0), on_page(x1, y1)];
        let along = (ends[1].0 - ends[0].0, ends[1].1 - ends[0].1);
        let (length, drawn) = (along.0.hypot(along.1), (x1 - x0).hypot(y1 - y0));
        if !(length > 0.0 && drawn > 0.0 && length.is_finite()) {
            return None;
        }
        // The pen's width lies across the line as it is drawn; on the page
        // the matrix may have squeezed it.
        let across = (
            -(y1 - y0) / drawn * stroke.width,
            (x1 - x0) / drawn * stroke.width,
        );
        let across = (
            transform.sx * across.0 + transform.kx * across.1,
            transform.ky * across.0 + transform.sy * across.1,
        );
        let thickness = (along.0 * across.1 - along.1 * across.0).abs() / length;
        Some(RunStroke {
            line: [(x0, y0), (x1, y1)],
            stroke: stroke.clone(),
            transform,
            color: [color.r, color.g, color.b],
            ends,
            thickness,
        })
    }

    /// The most two neighbours' colours may differ by, in any of red,
    /// green and blue, and still be steps of one blend.
    ///
    /// A pixel two lines share is given to the later one by as much as it
    /// covers of what the earlier left uncovered, which may be more or
    /// less than its own coverage of the pixel. Between two steps of a
    /// blend the difference in colour cannot be seen. Between a black
    /// line and a white one drawn against it, it would move the edge.
    const BLEND_STEP: f64 = 0.125;

    /// If `self` is `last` moved across — the same pen and the same line
    /// in nearly the same colour, a step to one side, and no farther than
    /// the line is thick, so that the two touch or overlap — the most of
    /// a pixel that `self` covers and `last` did not: the strip between
    /// their leading edges, as wide as the step, where it crosses a pixel
    /// the long way.
    fn fresh_beside(&self, last: &RunStroke) -> Option<f32> {
        if self.stroke != last.stroke || self.transform != last.transform {
            return None;
        }
        if (self.color.iter().zip(&last.color)).any(|(a, b)| (a - b).abs() > Self::BLEND_STEP) {
            return None;
        }
        // Drawn the same way round, or back the other way.
        [[0, 1], [1, 0]].into_iter().find_map(|[a, b]| {
            let step = (
                self.ends[a].0 - last.ends[0].0,
                self.ends[a].1 - last.ends[0].1,
            );
            let other = (
                self.ends[b].0 - last.ends[1].0,
                self.ends[b].1 - last.ends[1].1,
            );
            let along = (
                last.ends[1].0 - last.ends[0].0,
                last.ends[1].1 - last.ends[0].1,
            );
            let length = along.0.hypot(along.1);
            let across = (along.0 * step.1 - along.1 * step.0).abs() / length;
            let slid = (along.0 * step.0 + along.1 * step.1).abs() / length;
            let beside = (step.0 - other.0).abs() <= 0.05
                && (step.1 - other.1).abs() <= 0.05
                && across > 0.01
                && across <= last.thickness + 0.05
                && slid < length;
            beside.then(|| across * length / along.0.abs().max(along.1.abs()))
        })
    }

    /// How much of each pixel the line covers, as its stroke paints it:
    /// the corner of the pixels it reaches, and their coverage in the alpha
    /// of a pixmap of them.
    fn coverage(&self, width: u32, height: u32) -> Option<(usize, usize, Pixmap)> {
        let reach = self.thickness.max(self.stroke.width) + 2.0;
        let x0 = (self.ends[0].0.min(self.ends[1].0) - reach)
            .floor()
            .max(0.0);
        let y0 = (self.ends[0].1.min(self.ends[1].1) - reach)
            .floor()
            .max(0.0);
        let x1 = (self.ends[0].0.max(self.ends[1].0) + reach)
            .ceil()
            .min(width as f32);
        let y1 = (self.ends[0].1.max(self.ends[1].1) + reach)
            .ceil()
            .min(height as f32);
        if !(x1 > x0 && y1 > y0) {
            return None;
        }
        let mut pixmap = Pixmap::new((x1 - x0) as u32, (y1 - y0) as u32)?;
        let mut path = stet_tiny_skia::PathBuilder::new();
        path.move_to(self.line[0].0, self.line[0].1);
        path.line_to(self.line[1].0, self.line[1].1);
        let path = path.finish()?;
        let mut paint = Paint::default();
        paint.set_color_rgba8(255, 255, 255, 255);
        paint.anti_alias = true;
        pixmap.stroke_path(
            &path,
            &paint,
            &self.stroke,
            self.transform.post_translate(-x0, -y0),
            None,
        );
        Some((x0 as usize, y0 as usize, pixmap))
    }
}

impl StrokeRun {
    /// The run is over: something other than its next line is being
    /// painted.
    fn end(&mut self) {
        self.last = None;
        if self.running {
            self.running = false;
            self.forget_covered();
        }
    }

    fn forget_covered(&mut self) {
        if let Some((x0, x1, y0, y1)) = self.touched.take() {
            let width = self.through.as_ref().map_or(0, |m| m.width() as usize);
            for y in y0..y1 {
                self.covered[y * width + x0..y * width + x1].fill(0);
            }
        }
    }

    /// Paint `stroke` as the next line of the run, if it is one. `false`
    /// when it is not, with nothing painted: the caller strokes it as it
    /// would any line, and it may be the first of a run to come.
    fn paint(
        &mut self,
        pixmap: &mut Pixmap,
        this: Option<RunStroke>,
        paint: &Paint,
        clip: Option<&Mask>,
    ) -> bool {
        let Some(this) = this else {
            self.end();
            return false;
        };
        let fresh = self.last.as_ref().and_then(|last| this.fresh_beside(last));
        let (Some(last), Some(fresh)) = (self.last.take(), fresh) else {
            self.end();
            self.last = Some(this);
            return false;
        };
        // In 255ths of a pixel, as coverage is; a step too fine to count
        // still covers something.
        let fresh = ((fresh * 255.0).round() as u32).clamp(1, 255);
        let (width, height) = (pixmap.width(), pixmap.height());
        let size = width as usize * height as usize;
        if self.through.as_ref().map(|m| (m.width(), m.height())) != Some((width, height)) {
            self.touched = None;
            self.covered = vec![0; size];
            self.through = Mask::new(width, height);
        }
        if !self.running {
            // The line before this one was painted as any line is, and
            // covered what such a line covers.
            self.running = true;
            if let Some((x0, y0, cover)) = last.coverage(width, height) {
                self.cover(x0, y0, &cover, None, None);
            }
        }
        if let Some((x0, y0, cover)) = this.coverage(width, height) {
            self.cover(x0, y0, &cover, Some(fresh), clip);
            if let (Some(through), Some(rect)) = (
                self.through.as_mut(),
                stet_tiny_skia::Rect::from_xywh(
                    x0 as f32,
                    y0 as f32,
                    cover.width() as f32,
                    cover.height() as f32,
                ),
            ) {
                pixmap.fill_rect(rect, paint, Transform::identity(), Some(through));
                let stride = width as usize;
                for y in y0..y0 + cover.height() as usize {
                    through.data_mut()[y * stride + x0..y * stride + x0 + cover.width() as usize]
                        .fill(0);
                }
            }
        }
        self.last = Some(this);
        true
    }

    /// Add a line's coverage to what the run has covered. The first line
    /// of a run covers what it covers. A later one, about to be painted,
    /// covers at most `fresh` of a pixel that the run had not, and
    /// `through` is left holding how much of each pixel to give it, as far
    /// as `clip` lets it through.
    fn cover(
        &mut self,
        x0: usize,
        y0: usize,
        cover: &Pixmap,
        fresh: Option<u32>,
        clip: Option<&Mask>,
    ) {
        let Some(through) = self.through.as_mut() else {
            return;
        };
        let stride = through.width() as usize;
        let (w, h) = (cover.width() as usize, cover.height() as usize);
        for (row, line) in cover.data().chunks_exact(w * 4).enumerate() {
            let at = (y0 + row) * stride + x0;
            let covered = &mut self.covered[at..at + w];
            let through = &mut through.data_mut()[at..at + w];
            for (x, px) in line.as_chunks::<4>().0.iter().enumerate() {
                let line = u32::from(px[3]);
                if line == 0 {
                    continue;
                }
                let before = u32::from(covered[x]);
                let Some(fresh) = fresh else {
                    covered[x] = (before + line).min(255) as u8;
                    continue;
                };
                let gained = line.min(fresh).min(255 - before);
                covered[x] = (before + gained) as u8;
                through[x] = share_of_uncovered(line, gained, before);
            }
        }
        if let Some(clip) = clip {
            for row in 0..h {
                let at = (y0 + row) * stride + x0;
                for (t, &c) in through.data_mut()[at..at + w]
                    .iter_mut()
                    .zip(&clip.data()[at..at + w])
                {
                    *t = ((u32::from(*t) * u32::from(c) + 127) / 255) as u8;
                }
            }
        }
        let (x1, y1) = (x0 + w, y0 + h);
        self.touched = Some(match self.touched {
            Some((a, b, c, d)) => (a.min(x0), b.max(x1), c.min(y0), d.max(y1)),
            None => (x0, x1, y0, y1),
        });
    }
}

/// How much of a pixel to give a line that covers `line` parts in 255 of
/// it, `gained` of them where the run it belongs to had covered `before`
/// parts and not these.
///
/// Painting it at this share leaves the page showing by exactly what is
/// uncovered after it. In a pixel the run had covered already, where no
/// page shows, it is the line's own coverage laid over the lines before.
fn share_of_uncovered(line: u32, gained: u32, before: u32) -> u8 {
    let uncovered = 255 - before;
    match (gained * 255 + uncovered / 2).checked_div(uncovered) {
        Some(share) => share.min(255) as u8,
        None => line as u8,
    }
}

/// Which clip paths have still to have their neighbours' colour carried
/// across the edges they share, and which have had it.
///
/// A path that lies smooth over a neighbour painted before it blends, in
/// the pixels its edge covers in part, with what is there. Where such a
/// pixel's centre is on the path's own side the neighbour was cut away
/// from it, so before the first paint through the path it is given the
/// neighbour's colour ([`carry_across_met_edges`]). Once only: after
/// that the pixel holds the path's own paint.
#[derive(Default)]
struct ClipMeetings {
    /// Set since the last paint, in the order they were set.
    waiting: Vec<u64>,
    /// For each path not yet done, the pixels to be given a colour and
    /// the pixels to take it from, as places in the pixmap.
    pixels: HashMap<u64, Vec<(u32, u32)>>,
    /// Done on this pixmap.
    carried: HashSet<u64>,
}

/// Maximum masks to keep in the recycling pool. Enough to avoid alloc churn
/// without accumulating unbounded memory across bands.
const MAX_POOL_MASKS: usize = 8;

/// The most memory one clip-mask cache may hold. A mask is a byte per pixel
/// of the band (or page) being rendered, so at 300 dpi a letter-width band
/// of 256 rows is about 0.7 MB and this is some 48 masks.
///
/// The cache keeps the rasterised mask of any clip path used twice, so
/// that a clip re-established after each `Q` is not rasterised again. It
/// had no limit, and a page that builds its gradients out of thousands of
/// differently-clipped strips (pdf.js `bug1721218_reduced.pdf`: 24,710
/// clips on a letter page) held a mask for each: 1.7 GB at 72 dpi. Such
/// clips are used a few times close together and never again, so emptying
/// the cache when it fills loses nothing that would have been used.
///
/// Every band being rendered in parallel, and every transparency group
/// nested inside one, has a cache of its own, so the worst case is this
/// times their number; before, there was no worst case.
const CLIP_MASK_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// How many masks of `mask_bytes` each a clip-mask cache may hold.
fn clip_mask_cache_capacity(mask_bytes: usize) -> usize {
    (CLIP_MASK_CACHE_BYTES / mask_bytes.max(1)).max(4)
}

impl BandState {
    /// Empty the clip-mask cache, keeping a few of its masks in the pool for
    /// reuse and freeing the rest.
    fn recycle_cache(&mut self) {
        let cached: Vec<_> = self.clip_mask_cache.drain().map(|(_, mask)| mask).collect();
        for mask in cached {
            self.recycle_mask(mask);
        }
    }

    /// Return a mask to the pool if under capacity and nothing else holds
    /// it (the cache, or the clip in force), otherwise let go of it.
    fn recycle_mask(&mut self, mask: Arc<ClipMask>) {
        if self.mask_pool.len() < MAX_POOL_MASKS && Arc::strong_count(&mask) == 1 {
            self.mask_pool.push(mask);
        }
    }

    /// A mask that lets nothing through and that nothing else holds:
    /// a recycled one, cleared where it was not already, or a new one.
    fn take_mask(&mut self, w: u32, h: u32) -> Arc<ClipMask> {
        let mut mask = match self.spare_mask.take() {
            Some(spare) => Arc::new(ClipMask::whole(spare)),
            None => match self.mask_pool.pop() {
                Some(pooled) => pooled,
                None => return Arc::new(ClipMask::blank(w, h)),
            },
        };
        Arc::get_mut(&mut mask)
            .expect("a pooled mask is held by nothing else")
            .clear();
        mask
    }

    /// The intersection of two clip masks. Whichever of them nothing else
    /// holds is written to, the one with less to go over for preference;
    /// if both are shared the result is made in a mask from the pool.
    ///
    /// A page that clips to the same few paths in the same order before
    /// each thing it draws asks for the same intersection each time, so one
    /// asked for twice is kept, as a clip path rasterised twice is.
    fn intersect_clip_masks(&mut self, a: Arc<ClipMask>, b: Arc<ClipMask>) -> Arc<ClipMask> {
        let key = ClipMask::product_key(&a, &b);
        if let Some(key) = key
            && let Some(made) = self.clip_mask_cache.get(&key)
        {
            let made = Arc::clone(made);
            self.recycle_mask(a);
            self.recycle_mask(b);
            return made;
        }
        let (mut small, mut large) = if a.bounds.area() <= b.bounds.area() {
            (a, b)
        } else {
            (b, a)
        };
        let product = if let Some(own) = Arc::get_mut(&mut small) {
            own.multiply_by(&large);
            self.recycle_mask(large);
            small
        } else if let Some(own) = Arc::get_mut(&mut large) {
            own.multiply_by(&small);
            large
        } else {
            let mut product = self.take_mask(small.mask.width(), small.mask.height());
            Arc::get_mut(&mut product)
                .expect("a mask from the pool is held by nothing else")
                .set_product(&small, &large);
            product
        };
        if let Some(key) = key {
            self.cache_on_second_sight(key, &product);
        }
        product
    }

    /// Keep `mask` under `key` if that key has been seen before, making
    /// room first if the cache is full.
    fn cache_on_second_sight(&mut self, key: u64, mask: &Arc<ClipMask>) {
        if !self.clip_mask_seen.insert(key) {
            if self.clip_mask_cache.len() >= clip_mask_cache_capacity(mask.data().len()) {
                self.recycle_cache();
            }
            self.clip_mask_cache.insert(key, Arc::clone(mask));
        }
    }

    /// A clip mask with nothing let through outside `rect`.
    fn clip_mask_to_rect(&mut self, mut mask: Arc<ClipMask>, rect: &ClipRect) -> Arc<ClipMask> {
        if let Some(own) = Arc::get_mut(&mut mask) {
            own.clip_to(rect);
            return mask;
        }
        let mut part = self.take_mask(mask.mask.width(), mask.mask.height());
        Arc::get_mut(&mut part)
            .expect("a mask from the pool is held by nothing else")
            .set_part(&mask, rect);
        part
    }

    /// Take (or lazily allocate) the overprint background snapshot and
    /// touched-flag buffers. Caller must pass them back via
    /// `restore_op_buffers`. Layout: snapshot is 4 bytes/pixel (RGBA),
    /// touched is 1 byte/pixel.
    fn take_op_buffers(&mut self, w: u32, h: u32) -> (Vec<u8>, Vec<u8>) {
        let n = w as usize * h as usize;
        let bg = self
            .op_bg_snapshot
            .take()
            .unwrap_or_else(|| vec![0u8; n * 4]);
        let touched = self.op_touched.take().unwrap_or_else(|| vec![0u8; n]);
        (bg, touched)
    }

    /// Put the overprint buffers back after an overprint render pass.
    fn restore_op_buffers(&mut self, bg: Vec<u8>, touched: Vec<u8>) {
        self.op_bg_snapshot = Some(bg);
        self.op_touched = Some(touched);
    }

    /// Take (or lazily allocate) the spot-contribution mask (1 byte/pixel).
    fn take_spot_mask(&mut self, w: u32, h: u32) -> Vec<u8> {
        let n = w as usize * h as usize;
        self.spot_mask.take().unwrap_or_else(|| vec![0u8; n])
    }

    /// Put the spot-contribution mask back after a paint.
    fn restore_spot_mask(&mut self, mask: Vec<u8>) {
        self.spot_mask = Some(mask);
    }

    /// Clear the overprint touched flag for pixels in the given bbox. Called
    /// by non-overprint paints so a subsequent overprint at those pixels
    /// captures a fresh backdrop snapshot instead of reusing a stale one.
    #[allow(dead_code)]
    fn invalidate_op_snapshot(
        &mut self,
        bbox_x0: usize,
        bbox_y0: usize,
        bbox_x1: usize,
        bbox_y1: usize,
        stride: usize,
    ) {
        if let Some(touched) = self.op_touched.as_mut() {
            for y in bbox_y0..bbox_y1 {
                let row = y * stride;
                for x in bbox_x0..bbox_x1 {
                    touched[row + x] = 0;
                }
            }
        }
    }
}

/// Unified rendering context that parameterizes both band and viewport rendering.
///
/// Band rendering is viewport rendering with `scale_x = scale_y = 1.0`.
/// `viewport_transform(t, vp_x, vp_y, 1.0, 1.0)` == `offset_transform_xy(t, vp_x, vp_y)`.
struct RenderContext<'a> {
    /// Viewport/band origin X in device space.
    vp_x: f32,
    /// Viewport/band origin Y in device space.
    vp_y: f32,
    /// Horizontal scale (1.0 for band rendering, zoom for viewport).
    scale_x: f32,
    /// Vertical scale (1.0 for band rendering, zoom for viewport).
    scale_y: f32,
    /// Output pixmap width in pixels.
    out_w: u32,
    /// Output pixmap height in pixels.
    out_h: u32,
    /// Effective DPI at output scale.
    effective_dpi: f64,
    /// ICC color profile cache (for CMYK conversions).
    icc: Option<&'a IccCache>,
    /// Pre-converted image data (for viewport rendering): the entries of
    /// the list being rendered.
    image_cache: Option<&'a [CacheEntry<Vec<u8>>]>,
    /// Pre-converted and prescaled images (for banded rendering): the
    /// entries of the list being rendered.
    preprocessed: Option<&'a [CacheEntry<PreprocessedImage>]>,
    /// Element index in the list being rendered (for image cache lookup).
    elem_idx: usize,
    /// Disable anti-aliasing for all fill/stroke operations.
    no_aa: bool,
    /// When true, CMYK(0,0,0,0) pixels in images produce alpha=0 (OPM=1).
    opm_zero_transparent: bool,
    /// Knockout group painter rendering pass override. The knockout group
    /// renders each Group painter twice — once for the blended-color result
    /// (`ColorPass`), once for the painter's coverage mask (`CoveragePass`).
    /// Both passes need to override `render_group`'s usual decisions:
    ///   * `ColorPass` expands the per-pixel CMYK composite-back gate to all
    ///     non-Normal blend modes so painters with separable blends like
    ///     Screen / ColorDodge / Overlay / SoftLight blend in DeviceCMYK
    ///     (matching the spec for `/CS DeviceCMYK` knockout groups) instead
    ///     of in tiny-skia's sRGB blend.
    ///   * `CoveragePass` disables the CMYK composite-back (its
    ///     "source==backdrop" guard would discard white-CMYK painters
    ///     against the transparent coverage backdrop) and forces the
    ///     painter's alpha to 1.0 with Normal blend so the coverage offscreen
    ///     captures the painter's *shape* even when the original alpha was 0
    ///     (Opacity 0% test) or its blend mode would erase the source.
    knockout_painter_pass: KnockoutPainterPass,
    /// True when the immediately enclosing transparency group was isolated.
    /// GWG 16.2's nested CMYK painter pattern (Painter B → Sub A/B) only
    /// requires CMYK math at the inner non-isolated layer when Painter B
    /// itself is isolated; for non-isolated parents (the 907 p28 financial
    /// chart pattern) the existing sRGB compositing path produces the right
    /// result and the new CMYK math would over-darken anti-aliased gray
    /// strokes.
    parent_group_isolated: bool,
    /// The colour space the painting composites in is DeviceCMYK: the page
    /// group's, or that of the innermost group that names one (PDF 2.0
    /// §11.3.4, §11.4.7). Read by [`cmyk_composite_pixels`].
    blending_cmyk: bool,
    /// True when rendering an alpha-extraction pass for a non-isolated group
    /// with non-Normal blend mode.  Nested groups must render as isolated
    /// (no backdrop preload, no two-pass) so the alpha channel reflects
    /// pure element coverage rather than backdrop-blended results.
    alpha_extraction_pass: bool,
    /// OCG visibility overrides. Empty (every layer at its
    /// `default_visible`) when the caller didn't supply one.
    layer_set: &'a LayerSet,
    /// Which edges of the page's clip paths have another clip against
    /// them, for the list being rendered and the lists nested in it.
    /// `None` where there is no such table — a pattern tile, the
    /// PostScript device painting as it goes — and every clip is hard.
    clip_neighbours: Option<&'a ClipNeighbours>,
    /// Where on the output two or more mesh shadings meet, for the list
    /// being rendered and the lists nested in it. `None` where there is
    /// no such table — a pattern tile, a soft mask's mask drawn by itself,
    /// the PostScript device painting as it goes — and every mesh's edge
    /// is hard.
    mesh_crowd: Option<&'a MeshCrowd>,
    /// The clip the group being painted will be composited through, for a
    /// painter that has to meet its smooth edge. `None` outside a group,
    /// and where the group meets no mask.
    enclosing_clip: Option<EnclosingClip<'a>>,
    /// True when nothing painted here is fully opaque, so no transfer
    /// function applies (ISO 32000-1 §11.7.5.2): inside a soft mask's mask
    /// or content, or inside a group drawn with alpha below 1 or a blend
    /// mode other than Normal. See [`paint_transfer`].
    transfer_suppressed: bool,
}

/// Override mode applied to `render_group` while the knockout group renders
/// one of its painters; see [`RenderContext::knockout_painter_pass`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum KnockoutPainterPass {
    /// Default rendering — no knockout overrides.
    None,
    /// Pass 1 (color): widen `plan_cmyk_compose` to any non-Normal blend mode.
    ColorPass,
    /// Pass 2 (coverage): disable CMYK composite-back, force full alpha and
    /// Normal blend so the coverage offscreen captures the painter's shape.
    CoveragePass,
}

impl RenderContext<'_> {
    /// Where on this output two or more mesh shadings meet, if a mesh's
    /// own edge may be smooth here at all.
    fn mesh_crowd(&self) -> Option<MeshCrowdView<'_>> {
        if self.no_aa {
            return None;
        }
        self.mesh_crowd?
            .view(self.vp_x, self.vp_y, self.scale_x, self.scale_y)
    }

    /// Apply viewport transform to a PostScript matrix.
    fn transform(&self, m: &Matrix) -> Transform {
        viewport_transform(
            to_transform(m),
            self.vp_x,
            self.vp_y,
            self.scale_x,
            self.scale_y,
        )
    }
}

/// Y-axis bounding box in device pixels.
struct YBBox {
    y_min: f64,
    y_max: f64,
}

/// A group of display list elements between consecutive InitClip boundaries.
/// Each epoch starts with an InitClip (except possibly the first) and contains
/// all elements up to the next InitClip. Epochs whose paint elements don't
/// overlap a band can be skipped entirely.
struct ClipEpoch {
    /// Index of the first element in this epoch (the InitClip, or 0).
    start_idx: usize,
    /// One past the last element in this epoch.
    end_idx: usize,
    /// Y bounding box of all paint elements (Fill/Stroke/Image) in this epoch.
    /// None if the epoch has no paint elements (pure clip setup).
    paint_bbox: Option<YBBox>,
    /// True if this epoch contains an ErasePage element (must process for all bands).
    has_erase_page: bool,
}

/// Rows in a band of a page that is rendered in bands.
///
/// One height for every page, whatever its width and whatever the number of
/// threads. A page's pixels are not quite independent of where its bands
/// fall — anti-aliasing at a seam, a row of a fine pattern, the edge of a
/// shading can each come out differently — so a height that followed the
/// machine would make the same page render differently on another one.
///
/// 128 rows was measured twice. At 2400 dpi, where smaller bands replay the
/// display list too often (16 rows: 31.3 s, 64: 22.5 s, 128: 21.8 s,
/// 256: 22.1 s). And at 72 and 144 dpi, where bands used to be sized to fill
/// 2 MB — 256 rows at 144 dpi, the whole page at 72 — which left a Letter
/// page with seven bands or one, and most threads with nothing to do: over
/// 41 first pages, 128 rows took the median render from 9.6 ms to about 5 ms
/// at 72 dpi (on 8 threads or 24) and from 8.2 ms to 6.0 ms at 144 dpi on 24
/// threads, made no difference at 144 dpi on 8, and added about 2% on one. A band and its two clip masks stay under 2 MB up to
/// 2730 pixels wide.
const BAND_ROWS: u32 = 128;

/// The height of the bands a `w` × `h` page is rendered in: [`BAND_ROWS`],
/// or `h` — one band — when the page is no taller than two of them.
fn select_band_height(w: u32, h: u32) -> u32 {
    if w == 0 || h.div_ceil(BAND_ROWS) <= 2 {
        return h;
    }
    BAND_ROWS
}

/// True if this display list contains any `Clip`/`InitClip` op, recursively
/// descending into `OcgGroup` / `Group` / `SoftMasked` children. When an
/// `OcgGroup` wraps clip ops, Y-bbox culling would skip the whole group for
/// bands its paint content doesn't overlap, but the clip state changes inside
/// must still be applied — otherwise subsequent top-level elements inherit a
/// stale clip. Use this to force such `OcgGroup`s to always be processed.
fn contains_clip_op(list: &DisplayList) -> bool {
    list.elements().iter().any(|e| match e {
        DisplayElement::Clip { .. } | DisplayElement::InitClip => true,
        DisplayElement::OcgGroup { elements, .. } => contains_clip_op(elements),
        DisplayElement::Group { elements, .. } => contains_clip_op(elements),
        DisplayElement::SoftMasked { content, .. } => contains_clip_op(content),
        _ => false,
    })
}

/// Compute conservative Y bounding boxes for display list elements.
/// Returns `None` for elements that must always be processed (Clip, InitClip, ErasePage).
///
/// All returned Y values are in **device space** (pixel coordinates) so they can be
/// compared directly against band boundaries.
fn precompute_bboxes(list: &DisplayList, dpi: f64) -> Vec<Option<YBBox>> {
    list.elements()
        .iter()
        .map(|elem| match elem {
            DisplayElement::Fill { path, params } => {
                let filled = fill_device_y_bbox(path, &params.ctm);
                // Lines drawn for subpaths of no area reach past the path.
                match zero_area_lines(path, params) {
                    Some((split, stroke)) => {
                        match (filled, stroke_device_y_bbox(&split.lines, &stroke, dpi)) {
                            (Some(a), Some(b)) => Some(YBBox {
                                y_min: a.y_min.min(b.y_min),
                                y_max: a.y_max.max(b.y_max),
                            }),
                            (a, b) => a.or(b),
                        }
                    }
                    None => filled,
                }
            }
            DisplayElement::Stroke { path, params } => stroke_device_y_bbox(path, params, dpi),
            DisplayElement::Image { params, .. } => image_y_bbox(params),
            DisplayElement::AxialShading { params } => {
                shading_y_bbox_from_bbox(&params.bbox, &params.ctm)
            }
            DisplayElement::RadialShading { params } => {
                shading_y_bbox_from_bbox(&params.bbox, &params.ctm)
            }
            DisplayElement::MeshShading { params } => {
                shading_y_bbox_from_bbox(&params.bbox, &params.ctm)
            }
            DisplayElement::PatchShading { params } => {
                shading_y_bbox_from_bbox(&params.bbox, &params.ctm)
            }
            DisplayElement::PatternFill { params } => pattern_fill_y_bbox(params),
            DisplayElement::Group { params, .. } => Some(YBBox {
                y_min: params.bbox[1],
                y_max: params.bbox[3],
            }),
            DisplayElement::SoftMasked { params, .. } => Some(YBBox {
                y_min: params.bbox[1],
                y_max: params.bbox[3],
            }),
            DisplayElement::OcgGroup { elements, .. } => {
                // The bounds of what the layer draws when it is shown,
                // whatever its default visibility: these are computed once
                // for the page and serve every `LayerSet` it is rendered
                // with, so a layer hidden by default must still be found
                // when an override shows it. A hidden layer costs a visit
                // per band it covers and paints nothing —
                // `render_element` evaluates its visibility.
                let child_bboxes = precompute_bboxes(elements, dpi);
                let mut y_min = f64::INFINITY;
                let mut y_max = f64::NEG_INFINITY;
                for cb in child_bboxes.into_iter().flatten() {
                    y_min = y_min.min(cb.y_min);
                    y_max = y_max.max(cb.y_max);
                }
                if y_min <= y_max {
                    Some(YBBox { y_min, y_max })
                } else {
                    None
                }
            }
            // Paint nothing, so they have no extent; visiting them in every
            // band costs nothing because rendering them is a no-op.
            DisplayElement::Text { .. } | DisplayElement::TextRun { .. } => None,
            _ => None, // Clip, InitClip, ErasePage: always process
        })
        .collect()
}

/// Compute device-space Y bounding box for a shading element.
/// Uses the BBox if present, otherwise returns a full-page sentinel
/// (y_min=0, y_max=very large) so the element is never culled.
fn shading_y_bbox_from_bbox(bbox: &Option<[f64; 4]>, ctm: &Matrix) -> Option<YBBox> {
    if let Some(bbox) = bbox {
        let corners = [
            (bbox[0], bbox[1]),
            (bbox[2], bbox[1]),
            (bbox[0], bbox[3]),
            (bbox[2], bbox[3]),
        ];
        let mut y_min = f64::INFINITY;
        let mut y_max = f64::NEG_INFINITY;
        for (x, y) in &corners {
            let (_, dy) = ctm.transform_point(*x, *y);
            y_min = y_min.min(dy);
            y_max = y_max.max(dy);
        }
        Some(YBBox { y_min, y_max })
    } else {
        // No BBox — shading covers unbounded area; return sentinel so it's
        // never culled by band processing.
        Some(YBBox {
            y_min: 0.0,
            y_max: 1e9,
        })
    }
}

/// Compute device-space Y bounding box for a stroke element.
///
/// Isotropic strokes have paths already in device space (Identity CTM), so
/// `path_y_bbox` gives device-space bounds directly. Anisotropic strokes have
/// paths in user space with the full CTM — we must transform the bounding box
/// through the CTM to get device-space bounds.
fn stroke_device_y_bbox(path: &PsPath, params: &StrokeParams, dpi: f64) -> Option<YBBox> {
    let m = &params.ctm;
    let is_identity =
        m.a == 1.0 && m.b == 0.0 && m.c == 0.0 && m.d == 1.0 && m.tx == 0.0 && m.ty == 0.0;

    // Use effective line width: actual width or hairline minimum, whichever is larger
    let effective_lw = params.line_width.max(hairline_min_width(&params.ctm, dpi));

    if is_identity {
        // Path in device space — just read Y coords and expand for stroke width.
        return path_y_bbox(path).map(|mut bbox| {
            let expand = effective_lw * params.miter_limit * 0.5;
            bbox.y_min -= expand;
            bbox.y_max += expand;
            bbox
        });
    }

    // Anisotropic: path in user space. Compute full XY bbox, transform corners
    // through CTM to get device-space Y range.
    let (mut x_min, mut x_max) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut y_min, mut y_max) = (f64::INFINITY, f64::NEG_INFINITY);
    for seg in &path.segments {
        match seg {
            PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => {
                x_min = x_min.min(*x);
                x_max = x_max.max(*x);
                y_min = y_min.min(*y);
                y_max = y_max.max(*y);
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                x_min = x_min.min(*x1).min(*x2).min(*x3);
                x_max = x_max.max(*x1).max(*x2).max(*x3);
                y_min = y_min.min(*y1).min(*y2).min(*y3);
                y_max = y_max.max(*y1).max(*y2).max(*y3);
            }
            PathSegment::ClosePath => {}
        }
    }
    if x_min > x_max {
        return None;
    }

    // Transform all 4 corners of user-space bbox to device space
    let corners = [
        (x_min, y_min),
        (x_max, y_min),
        (x_min, y_max),
        (x_max, y_max),
    ];
    let mut dev_y_min = f64::INFINITY;
    let mut dev_y_max = f64::NEG_INFINITY;
    for (x, y) in &corners {
        let dy = m.b * x + m.d * y + m.ty;
        dev_y_min = dev_y_min.min(dy);
        dev_y_max = dev_y_max.max(dy);
    }

    // Expand for stroke width + miter in device-space units.
    // ||[c,d]|| converts user-space line_width to device-space Y expansion.
    let col_y_len = (m.c * m.c + m.d * m.d).sqrt().max(1.0);
    let expand = effective_lw * col_y_len * params.miter_limit * 0.5;
    dev_y_min -= expand;
    dev_y_max += expand;

    Some(YBBox {
        y_min: dev_y_min,
        y_max: dev_y_max,
    })
}

/// Compute device-space Y bounds for a Fill element, accounting for CTM.
/// Mirrors `stroke_device_y_bbox` but without stroke-width expansion.
/// Paths may be stored either in device space (identity CTM, content streams)
/// or user space (non-identity CTM, synthesized annotation appearances).
fn fill_device_y_bbox(path: &PsPath, ctm: &Matrix) -> Option<YBBox> {
    let is_identity = ctm.a == 1.0
        && ctm.b == 0.0
        && ctm.c == 0.0
        && ctm.d == 1.0
        && ctm.tx == 0.0
        && ctm.ty == 0.0;
    if is_identity {
        return path_y_bbox(path);
    }
    let bbox = path_full_bbox(path)?;
    let corners = [
        (bbox.x_min, bbox.y_min),
        (bbox.x_max, bbox.y_min),
        (bbox.x_min, bbox.y_max),
        (bbox.x_max, bbox.y_max),
    ];
    let mut dev_y_min = f64::INFINITY;
    let mut dev_y_max = f64::NEG_INFINITY;
    for (x, y) in &corners {
        let dy = ctm.b * x + ctm.d * y + ctm.ty;
        dev_y_min = dev_y_min.min(dy);
        dev_y_max = dev_y_max.max(dy);
    }
    Some(YBBox {
        y_min: dev_y_min,
        y_max: dev_y_max,
    })
}

/// Compute Y bounds from path segments (conservative: uses control points for curves).
fn path_y_bbox(path: &PsPath) -> Option<YBBox> {
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    for seg in &path.segments {
        match seg {
            PathSegment::MoveTo(_, y) | PathSegment::LineTo(_, y) => {
                y_min = y_min.min(*y);
                y_max = y_max.max(*y);
            }
            PathSegment::CurveTo { y1, y2, y3, .. } => {
                y_min = y_min.min(*y1).min(*y2).min(*y3);
                y_max = y_max.max(*y1).max(*y2).max(*y3);
            }
            PathSegment::ClosePath => {}
        }
    }
    if y_min <= y_max {
        Some(YBBox { y_min, y_max })
    } else {
        None
    }
}

/// Compute Y bounds for an image element from its transform.
fn image_y_bbox(params: &ImageParams) -> Option<YBBox> {
    let image_inv = params.image_matrix.invert()?;
    let combined = params.ctm.concat(&image_inv);
    let corners = [
        (0.0, 0.0),
        (params.width as f64, 0.0),
        (params.width as f64, params.height as f64),
        (0.0, params.height as f64),
    ];
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    for (x, y) in &corners {
        let (_, dy) = combined.transform_point(*x, *y);
        y_min = y_min.min(dy);
        y_max = y_max.max(dy);
    }
    Some(YBBox { y_min, y_max })
}

/// Pre-populate clip_mask_seen with hashes of clip paths that appear ≥2 times.
/// This lets the first band immediately cache repeated clip paths.
fn precompute_clip_seen(list: &DisplayList) -> HashSet<u64> {
    let mut counts: HashMap<u64, u32> = HashMap::new();
    for elem in list.elements() {
        if let DisplayElement::Clip { path, params } = elem {
            let hash = clip_mask_key(path, params);
            *counts.entry(hash).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .filter(|(_, c)| *c > 1)
        .map(|(h, _)| h)
        .collect()
}

/// Build clip epochs — groups of elements between InitClip boundaries.
/// Each epoch's paint_bbox is the union of Y ranges for all paint elements in it.
fn build_clip_epochs(list: &DisplayList, bboxes: &[Option<YBBox>]) -> Vec<ClipEpoch> {
    let elements = list.elements();
    let mut epochs = Vec::new();
    let mut epoch_start = 0;
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    let mut has_erase = false;

    for (i, element) in elements.iter().enumerate() {
        // InitClip starts a new epoch (close the previous one first)
        if matches!(element, DisplayElement::InitClip) && i > epoch_start {
            epochs.push(ClipEpoch {
                start_idx: epoch_start,
                end_idx: i,
                paint_bbox: if y_min <= y_max {
                    Some(YBBox { y_min, y_max })
                } else {
                    None
                },
                has_erase_page: has_erase,
            });
            epoch_start = i;
            y_min = f64::INFINITY;
            y_max = f64::NEG_INFINITY;
            has_erase = false;
        }
        if matches!(element, DisplayElement::ErasePage) {
            has_erase = true;
        }
        if let Some(ref bbox) = bboxes[i] {
            y_min = y_min.min(bbox.y_min);
            y_max = y_max.max(bbox.y_max);
        }
    }
    // Final epoch
    if epoch_start < elements.len() {
        epochs.push(ClipEpoch {
            start_idx: epoch_start,
            end_idx: elements.len(),
            paint_bbox: if y_min <= y_max {
                Some(YBBox { y_min, y_max })
            } else {
                None
            },
            has_erase_page: has_erase,
        });
    }
    epochs
}

/// Apply a device-space Y offset to a tiny-skia Transform.
/// The original transform maps from path space to full-page device space;
/// we subtract `y_offset` from `ty` so band rows [y_start, y_start+band_h)
/// map to pixmap rows [0, band_h).
/// Composite premultiplied-alpha RGBA pixels onto a white background.
/// After this, all pixels are fully opaque (alpha=255).
fn composite_onto_white(data: &mut [u8]) {
    for pixel in data.as_chunks_mut::<4>().0 {
        let a = pixel[3] as u16;
        if a == 255 {
            continue; // fully opaque — no compositing needed
        }
        let inv_a = 255 - a;
        pixel[0] = (pixel[0] as u16 + inv_a).min(255) as u8;
        pixel[1] = (pixel[1] as u16 + inv_a).min(255) as u8;
        pixel[2] = (pixel[2] as u16 + inv_a).min(255) as u8;
        pixel[3] = 255;
    }
}

/// Convert premultiplied-alpha RGBA pixels to straight alpha, the form PNG
/// and most RGBA consumers expect. Fully transparent pixels become (0,0,0,0).
fn unpremultiply(data: &mut [u8]) {
    for pixel in data.as_chunks_mut::<4>().0 {
        let a = pixel[3] as u32;
        match a {
            255 => {}
            0 => pixel[..3].fill(0),
            _ => {
                for channel in &mut pixel[..3] {
                    *channel = ((*channel as u32 * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
    }
}

/// Last step before rendered pixels leave the renderer: composite onto white
/// paper, or keep the page transparent and convert to straight alpha.
fn finish_page_pixels(data: &mut [u8], page_background: PageBackground) {
    if page_background.is_transparent() {
        unpremultiply(data);
    } else {
        composite_onto_white(data);
    }
}

/// Extract the contribution of a non-isolated transparency group and composite
/// it onto the parent using the group's blend mode and alpha.
///
/// Composite a (possibly cropped) non-isolated group offscreen onto the parent pixmap.
///
/// Like `extract_and_composite_contribution`, but the offscreen and backdrop
/// are crop-sized (only covering the group's bounding box region), positioned
/// at `(crop_x, crop_y)` in the parent's coordinate system.
fn composite_non_isolated_group_cropped(
    target: &mut Pixmap,
    source: &Pixmap,
    backdrop: &[u8],
    params: &stet_graphics::display_list::GroupParams,
    clip_mask: Option<&stet_tiny_skia::Mask>,
    crop_x: i32,
    crop_y: i32,
) {
    let cw = source.width();
    let ch = source.height();

    // Build a contribution pixmap: pixels that changed vs backdrop
    let Some(mut contribution) = Pixmap::new(cw, ch) else {
        return;
    };
    let src_data = source.data();
    let contrib_data = contribution.data_mut();

    for (i, chunk) in contrib_data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let off = i * 4;
        if src_data[off] != backdrop[off]
            || src_data[off + 1] != backdrop[off + 1]
            || src_data[off + 2] != backdrop[off + 2]
            || src_data[off + 3] != backdrop[off + 3]
        {
            chunk.copy_from_slice(&src_data[off..off + 4]);
        }
    }

    let paint = stet_tiny_skia::PixmapPaint {
        opacity: params.alpha as f32,
        blend_mode: u8_to_blend_mode(params.blend_mode),
        quality: stet_tiny_skia::FilterQuality::Nearest,
    };
    target.draw_pixmap(
        crop_x,
        crop_y,
        contribution.as_ref(),
        &paint,
        Transform::identity(),
        clip_mask,
    );
}

/// Non-isolated group composite-back using the proper source-extraction
/// formula (ISO 32000-1 §11.4.8).
///
/// `source` was rendered against the `backdrop`; `isolated` was rendered
/// against transparent.  The isolated render's alpha channel gives the
/// group's shape, which lets us extract the source color:
///
///   C_g_premul = R - B · (1 - α_g)      (premultiplied source color)
///   α_g        = isolated alpha channel
///
/// The extracted contribution is then composited onto `target` with the
/// group's blend mode and opacity.
// Compositing needs both pixmaps, the backdrop, the group params, the clip
// and the crop origin; none of them group into a smaller concept.
#[expect(clippy::too_many_arguments)]
fn composite_non_isolated_extracted(
    target: &mut Pixmap,
    source: &Pixmap,
    isolated: &Pixmap,
    backdrop: &[u8],
    params: &stet_graphics::display_list::GroupParams,
    clip_mask: Option<&stet_tiny_skia::Mask>,
    crop_x: i32,
    crop_y: i32,
) {
    let cw = source.width();
    let ch = source.height();

    let Some(mut contribution) = Pixmap::new(cw, ch) else {
        return;
    };
    let src_data = source.data();
    let iso_data = isolated.data();
    let contrib_data = contribution.data_mut();

    for i in 0..(cw as usize * ch as usize) {
        let off = i * 4;
        let alpha_g = iso_data[off + 3];
        if alpha_g == 0 {
            continue; // no group contribution at this pixel
        }

        // Extract premultiplied source: C_g_premul = R - B · (1 - α_g/255)
        let inv_alpha = 255 - alpha_g as i32;
        for c in 0..3 {
            let r = src_data[off + c] as i32;
            let b = backdrop[off + c] as i32;
            let raw = r - (b * inv_alpha + 127) / 255;
            contrib_data[off + c] = raw.clamp(0, 255) as u8;
        }
        contrib_data[off + 3] = alpha_g;
    }

    let paint = stet_tiny_skia::PixmapPaint {
        opacity: params.alpha as f32,
        blend_mode: u8_to_blend_mode(params.blend_mode),
        quality: stet_tiny_skia::FilterQuality::Nearest,
    };
    target.draw_pixmap(
        crop_x,
        crop_y,
        contribution.as_ref(),
        &paint,
        Transform::identity(),
        clip_mask,
    );
}

/// Apply a combined offset + scale to a tiny-skia Transform for viewport rendering.
/// Maps device-space coordinates into viewport-local pixel coordinates:
///   output_x = (device_x - vp_x) * scale_x
///   output_y = (device_y - vp_y) * scale_y
fn viewport_transform(t: Transform, vp_x: f32, vp_y: f32, scale_x: f32, scale_y: f32) -> Transform {
    // Post-compose: first apply `t` (path→device), then translate(-vp_x,-vp_y), then scale
    Transform::from_row(
        t.sx * scale_x,
        t.ky * scale_y,
        t.kx * scale_x,
        t.sy * scale_y,
        (t.tx - vp_x) * scale_x,
        (t.ty - vp_y) * scale_y,
    )
}

/// Fast area-average box filter resample for downscaling.
///
/// Each output pixel averages all source pixels that fall within its footprint.
/// Two-pass separable (horizontal then vertical) for O(src) total work regardless
/// of scale ratio. Produces quality equivalent to Lanczos3 for downscaling at a
/// fraction of the cost.
///
/// [`BoxResampler`] runs the same two passes a source row at a time, for a
/// caller that does not have the whole source in memory.
#[cfg(test)]
fn box_resample(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    box_resample_part(src, sw, sh, dw, dh, &ImagePart::whole(dw, dh))
}

/// [`box_resample`] for `part` of the output alone: the rest is left
/// transparent, and the source pixels it would have been made from are
/// not read.
fn box_resample_part(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32, part: &ImagePart) -> Vec<u8> {
    if dw == 0 || dh == 0 {
        return Vec::new();
    }
    let mut resampler = BoxResampler::for_part(sw, sh, dw, dh, part);
    let stride = sw as usize * 4;
    for sy in resampler.source_part().rows {
        resampler.push_row(&src[sy * stride..][..stride]);
    }
    resampler.finish()
}

/// A part of an image: some of its rows, and some of the columns of those.
#[derive(Clone, Debug, PartialEq)]
struct ImagePart {
    rows: std::ops::Range<usize>,
    cols: std::ops::Range<usize>,
}

impl ImagePart {
    /// All of a `w × h` image.
    fn whole(w: u32, h: u32) -> Self {
        ImagePart {
            rows: 0..h as usize,
            cols: 0..w as usize,
        }
    }

    /// No part of an image.
    fn none() -> Self {
        ImagePart {
            rows: 0..0,
            cols: 0..0,
        }
    }

    /// The part that lies within a `w × h` image; if that is nothing, both
    /// ranges are empty.
    fn within(&self, w: usize, h: usize) -> Self {
        let rows = self.rows.start.min(h)..self.rows.end.min(h);
        let cols = self.cols.start.min(w)..self.cols.end.min(w);
        if rows.is_empty() || cols.is_empty() {
            ImagePart::none()
        } else {
            ImagePart { rows, cols }
        }
    }
}

/// The part of an image that drawing it can read.
///
/// A viewport is rendered in bands, and each band draws the images that
/// cross it. A band reads only the part of an image that falls on it — a
/// few rows of one that is upright, a few columns of one on its side — so
/// converting and resampling the whole image for every band did the work
/// of the page once per band. An image made for a band has its full size
/// and its place on the page, so that it is drawn exactly as the whole
/// would be, but only the part the band reads is filled in.
#[derive(Clone, Copy)]
enum Drawn {
    /// All of it: the image is being made to be kept.
    All,
    /// The part that falls on a surface of this size.
    Onto { width: u32, height: u32 },
}

impl Drawn {
    /// Pixels either side of those that fall on the surface that sampling
    /// may reach: a bicubic filter reads two beyond the pixel a centre
    /// lands in, and one is for rounding.
    const MARGIN: f64 = 3.0;

    /// The part of a `w × h` image, drawn through `transform`, that the
    /// draw can read.
    fn of(self, transform: Transform, w: u32, h: u32) -> ImagePart {
        let whole = ImagePart::whole(w, h);
        let Drawn::Onto { width, height } = self else {
            return whole;
        };
        // The image column and row a point of the surface comes from.
        let (sx, kx, ky, sy) = (
            transform.sx as f64,
            transform.kx as f64,
            transform.ky as f64,
            transform.sy as f64,
        );
        let (tx, ty) = (transform.tx as f64, transform.ty as f64);
        let det = sx * sy - kx * ky;
        let col_at = |x: f64, y: f64| (sy * (x - tx) - kx * (y - ty)) / det;
        let row_at = |x: f64, y: f64| (sx * (y - ty) - ky * (x - tx)) / det;
        let (sw, sh) = (width as f64, height as f64);
        let corners = [(0.0, 0.0), (sw, 0.0), (0.0, sh), (sw, sh)];
        // The range of a coordinate over the surface, widened and held to
        // the image; `None` if it is not made of numbers.
        let range = |at: &dyn Fn(f64, f64) -> f64, size: u32| {
            let values = corners.map(|(x, y)| at(x, y));
            let low = values.iter().copied().fold(f64::INFINITY, f64::min);
            let high = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            if !(low.is_finite() && high.is_finite()) {
                return None;
            }
            // A cast from float saturates, so a far-off pixel lands on an edge.
            let first = ((low.floor() - Self::MARGIN).max(0.0) as usize).min(size as usize);
            let end = ((high.ceil() + Self::MARGIN).max(0.0) as usize).min(size as usize);
            Some(first..end.max(first))
        };
        match (range(&row_at, h), range(&col_at, w)) {
            (Some(rows), Some(cols)) => ImagePart { rows, cols }.within(w as usize, h as usize),
            _ => whole,
        }
    }
}

/// The source rows one output row of the box filter's vertical pass covers.
struct BoxRowSpan {
    /// First source row.
    top: usize,
    /// One past the last source row.
    bottom: usize,
    /// The output row's top edge in source rows.
    top_f: f32,
    /// The output row's bottom edge in source rows.
    bottom_f: f32,
}

impl BoxRowSpan {
    fn of(dy: usize, ratio_y: f32, sh: usize) -> Self {
        let top_f = dy as f32 * ratio_y;
        let bottom_f = (dy + 1) as f32 * ratio_y;
        Self {
            top: (top_f as usize).min(sh - 1),
            bottom: (bottom_f.ceil() as usize).min(sh),
            top_f,
            bottom_f,
        }
    }
}

/// The source pixels one output column of the box filter's horizontal pass
/// covers.
struct BoxColumnSpan {
    /// First source pixel.
    left: usize,
    /// How many source pixels.
    len: usize,
    /// Where their weights start in `BoxResampler::column_weights`.
    first_weight: usize,
    /// One over the column's width in source pixels.
    inv_area: f32,
}

/// The area-average box filter of [`box_resample`], fed one RGBA source row
/// at a time.
///
/// The horizontal pass turns each source row into one row of `dw` float
/// pixels; the vertical pass turns the float rows an output row covers into
/// that output row. Only the float rows the next output row still needs are
/// kept, in a ring, so the working memory is a few rows of the *output*
/// width, where filtering a whole image at once holds a float row for every
/// source row. The arithmetic and its order are those of the whole-image
/// filter: the two give the same bytes.
struct BoxResampler {
    sh: usize,
    dw: usize,
    ratio_y: f32,
    /// The source pixels each output column of the horizontal pass covers.
    columns: Vec<BoxColumnSpan>,
    /// The weights of those source pixels, column after column.
    column_weights: Vec<f32>,
    /// `ring_rows` float rows of `dw * 4`; source row `sy` is in slot
    /// `sy % ring_rows`.
    ring: Vec<f32>,
    ring_rows: usize,
    /// The source row the next push is.
    pushed: usize,
    /// The output row to write next.
    emitted: usize,
    /// One past the last output row to write.
    last: usize,
    /// One past the last source row those output rows are made from.
    last_source: usize,
    /// The output columns to write.
    cols: std::ops::Range<usize>,
    /// Scratch: the (source row, weight) pairs of the row being written.
    weights: Vec<(usize, f32)>,
    /// Scratch: the weighted sums of the row being written, `dw * 4`.
    sums: Vec<f32>,
    out: Vec<u8>,
}

impl BoxResampler {
    /// A resampler from `sw × sh` to `dw × dh`, all non-zero, that writes
    /// `part` of the output alone and leaves the rest transparent. It is
    /// fed the rows of [`Self::source_part`], in order and whole, and reads
    /// the columns of that part of them.
    fn for_part(sw: u32, sh: u32, dw: u32, dh: u32, part: &ImagePart) -> Self {
        let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
        let ImagePart { rows, cols } = part.within(dw, dh);
        let (first, last) = (rows.start, rows.end);
        let ratio_y = sh as f32 / dh as f32;
        // The ring holds as many rows as the output row that covers the
        // most source rows.
        let ring_rows = (0..dh)
            .map(|dy| {
                let span = BoxRowSpan::of(dy, ratio_y, sh);
                span.bottom.saturating_sub(span.top)
            })
            .max()
            .unwrap_or(0)
            .max(1);
        let ratio_x = sw as f32 / dw as f32;
        let mut columns = Vec::with_capacity(dw);
        let mut column_weights = Vec::new();
        for dx in 0..dw {
            let left_f = dx as f32 * ratio_x;
            let right_f = (dx + 1) as f32 * ratio_x;
            let left = (left_f as usize).min(sw - 1);
            let right = (right_f.ceil() as usize).min(sw);
            let first_weight = column_weights.len();
            // Weight: fraction of this source pixel covered by the output pixel
            column_weights.extend((left..right).map(|sx| {
                let pixel_left = sx as f32;
                let pixel_right = (sx + 1) as f32;
                pixel_right.min(right_f) - pixel_left.max(left_f)
            }));
            columns.push(BoxColumnSpan {
                left,
                len: right.saturating_sub(left),
                first_weight,
                inv_area: 1.0 / (right_f - left_f),
            });
        }
        Self {
            sh,
            dw,
            ratio_y,
            columns,
            column_weights,
            ring: vec![0.0; ring_rows * dw * 4],
            ring_rows,
            pushed: if first < last {
                BoxRowSpan::of(first, ratio_y, sh).top
            } else {
                0
            },
            emitted: first,
            last,
            last_source: if first < last {
                BoxRowSpan::of(last - 1, ratio_y, sh).bottom
            } else {
                0
            },
            cols,
            weights: Vec::new(),
            sums: vec![0.0; dw * 4],
            out: vec![0u8; dw * dh * 4],
        }
    }

    /// The part of the source the output is made from: the rows to feed,
    /// and the columns of them that are read.
    fn source_part(&self) -> ImagePart {
        let rows = self.pushed.min(self.last_source)..self.last_source;
        if rows.is_empty() || self.cols.is_empty() {
            return ImagePart::none();
        }
        let (first, last) = (
            &self.columns[self.cols.start],
            &self.columns[self.cols.end - 1],
        );
        ImagePart {
            rows,
            cols: first.left..last.left + last.len,
        }
    }

    /// Feed the next source row, `sw * 4` bytes of RGBA. Rows past the
    /// last one needed are ignored.
    fn push_row(&mut self, src_row: &[u8]) {
        if self.pushed >= self.last_source {
            return;
        }
        // Horizontal pass (sw → dw) with fractional edge weights. Each
        // output pixel covers [left_f, right_f] in source space. Edge source
        // pixels get proportional weight; interior pixels get weight 1.0.
        // The spans and weights are the same for every row, so they are
        // worked out once, in `new`.
        let dw = self.dw;
        let slot = (self.pushed % self.ring_rows) * dw * 4;
        let dst = &mut self.ring[slot + self.cols.start * 4..slot + self.cols.end * 4];
        let columns = &self.columns[self.cols.clone()];
        for (span, out) in columns.iter().zip(dst.as_chunks_mut::<4>().0) {
            let weights = &self.column_weights[span.first_weight..][..span.len];
            let pixels = src_row[span.left * 4..][..span.len * 4].as_chunks::<4>().0;
            let mut sum = [0.0f32; 4];
            for (px, &w) in pixels.iter().zip(weights) {
                sum[0] += px[0] as f32 * w;
                sum[1] += px[1] as f32 * w;
                sum[2] += px[2] as f32 * w;
                sum[3] += px[3] as f32 * w;
            }
            out[0] = sum[0] * span.inv_area;
            out[1] = sum[1] * span.inv_area;
            out[2] = sum[2] * span.inv_area;
            out[3] = sum[3] * span.inv_area;
        }
        self.pushed += 1;

        // Vertical pass (sh → dh) for every output row whose source rows
        // are now all in the ring.
        while self.emitted < self.last {
            let span = BoxRowSpan::of(self.emitted, self.ratio_y, self.sh);
            if span.bottom > self.pushed {
                break;
            }
            self.emit_row(&span);
        }
    }

    /// Write output row `self.emitted` from the ring.
    fn emit_row(&mut self, span: &BoxRowSpan) {
        let dw = self.dw;
        let inv_area = 1.0 / (span.bottom_f - span.top_f);
        self.weights.clear();
        self.weights.extend((span.top..span.bottom).map(|sy| {
            let pixel_top = sy as f32;
            let pixel_bottom = (sy + 1) as f32;
            let w = pixel_bottom.min(span.bottom_f) - pixel_top.max(span.top_f);
            (sy, w)
        }));
        // Sum a source row at a time: each pixel still adds its rows in
        // order, so the sums are the ones a pixel-at-a-time loop gives.
        let cols = self.cols.start * 4..self.cols.end * 4;
        let sums = &mut self.sums[cols.clone()];
        sums.fill(0.0);
        for &(sy, w) in &self.weights {
            let row = &self.ring[(sy % self.ring_rows) * dw * 4..][cols.clone()];
            for (sum, &v) in sums.iter_mut().zip(row) {
                *sum += v * w;
            }
        }
        let dst = &mut self.out[self.emitted * dw * 4..][cols];
        for (out, &sum) in dst.iter_mut().zip(sums.iter()) {
            *out = (sum * inv_area + 0.5).clamp(0.0, 255.0) as u8;
        }
        self.emitted += 1;
    }

    /// The resampled image, `dw * dh * 4` bytes.
    fn finish(self) -> Vec<u8> {
        self.out
    }
}

/// The integer box filter [`prescale_image`] uses for rotated and sheared
/// images, fed one RGBA source row at a time: each output pixel is the
/// rounded mean of a `factor × factor` block.
struct IntegerBoxResampler {
    sw: usize,
    factor: usize,
    nw: usize,
    /// Channel sums of the output row being accumulated, `nw * 4`.
    sums: Vec<u32>,
    /// The source row the next push is.
    pushed: usize,
    /// One past the last source row the output is made from.
    last_source: usize,
    /// The output columns to write.
    cols: std::ops::Range<usize>,
    out: Vec<u8>,
}

impl IntegerBoxResampler {
    /// A resampler from a source `sw` wide to `nw × nh`, where
    /// `nw * factor <= sw`, that writes `part` of the output alone and
    /// leaves the rest transparent. It is fed the rows of
    /// [`Self::source_part`], in order and whole, and reads the columns of
    /// that part of them.
    fn for_part(sw: u32, factor: u32, nw: u32, nh: u32, part: &ImagePart) -> Self {
        let (nw, nh) = (nw as usize, nh as usize);
        let ImagePart { rows, cols } = part.within(nw, nh);
        Self {
            sw: sw as usize,
            factor: factor as usize,
            nw,
            sums: vec![0; nw * 4],
            pushed: rows.start * factor as usize,
            last_source: rows.end * factor as usize,
            cols,
            out: vec![0u8; nw * nh * 4],
        }
    }

    /// The part of the source the output is made from: the rows to feed,
    /// and the columns of them that are read. The rest is not needed.
    fn source_part(&self) -> ImagePart {
        ImagePart {
            rows: self.pushed..self.last_source,
            cols: self.cols.start * self.factor..self.cols.end * self.factor,
        }
    }

    /// Feed the next source row, `sw * 4` bytes of RGBA. Rows past
    /// [`Self::source_part`] are ignored.
    fn push_row(&mut self, src_row: &[u8]) {
        if self.pushed >= self.last_source {
            return;
        }
        debug_assert!(src_row.len() >= self.sw * 4);
        let factor = self.factor;
        let cols = self.cols.clone();
        let sums = &mut self.sums.as_chunks_mut::<4>().0[cols.clone()];
        for (dx, sum) in cols.clone().zip(sums.iter_mut()) {
            let block = &src_row[dx * factor * 4..(dx + 1) * factor * 4];
            for px in block.as_chunks::<4>().0 {
                for (acc, &v) in sum.iter_mut().zip(px) {
                    *acc += v as u32;
                }
            }
        }
        self.pushed += 1;
        if self.pushed.is_multiple_of(factor) {
            let area = (factor * factor) as u32;
            let half = area / 2;
            let dy = self.pushed / factor - 1;
            let dst = &mut self.out[dy * self.nw * 4..][cols.start * 4..cols.end * 4];
            let sums = &mut self.sums[cols.start * 4..cols.end * 4];
            for (d, sum) in dst.iter_mut().zip(sums) {
                *d = ((*sum + half) / area) as u8;
                *sum = 0;
            }
        }
    }

    /// The resampled image, `nw * nh * 4` bytes.
    fn finish(self) -> Vec<u8> {
        self.out
    }
}

/// Bicubic (Catmull-Rom) resample for upscaling — two-pass separable.
///
/// Pass 1: horizontal resample (sw → dw) at f32 precision.
/// Pass 2: vertical resample (sh → dh) and quantize to u8.
///
/// Separable approach: O(dw×sh + dw×dh) × 4 taps instead of O(dw×dh) × 16 taps.
#[cfg(test)]
fn bicubic_resample(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    bicubic_resample_part(src, sw, sh, dw, dh, &ImagePart::whole(dw, dh))
}

/// The source pixels along one axis that the bicubic filter makes the
/// output pixels `wanted` from, for a source `source` long and an output
/// `output` long. `wanted` lies within the output.
fn bicubic_source_range(
    source: usize,
    output: usize,
    wanted: &std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    if wanted.is_empty() || source == 0 {
        return 0..0;
    }
    let ratio = source as f32 / output as f32;
    // The pixel a tap `offset` from the one output pixel `at` centres on
    // is read from.
    let tap = |at: usize, offset: i32| {
        let centre = (at as f32 + 0.5) * ratio - 0.5;
        (centre.floor() as i32 + offset).clamp(0, source as i32 - 1) as usize
    };
    tap(wanted.start, -1)..tap(wanted.end - 1, 2) + 1
}

/// The part of a `sw × sh` source that the bicubic filter makes `part` of
/// a `dw × dh` output from.
fn bicubic_source_part(sw: u32, sh: u32, dw: u32, dh: u32, part: &ImagePart) -> ImagePart {
    let part = part.within(dw as usize, dh as usize);
    ImagePart {
        rows: bicubic_source_range(sh as usize, dh as usize, &part.rows),
        cols: bicubic_source_range(sw as usize, dw as usize, &part.cols),
    }
}

/// [`bicubic_resample`] for `part` of the output alone: the rest is left
/// transparent, and the source pixels it would have been made from are
/// not read.
fn bicubic_resample_part(
    src: &[u8],
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
    part: &ImagePart,
) -> Vec<u8> {
    if dw == 0 || dh == 0 {
        return Vec::new();
    }
    let source = bicubic_source_part(sw, sh, dw, dh, part).rows;
    let ImagePart { rows, cols } = part.within(dw as usize, dh as usize);

    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let ratio_x = sw as f32 / dw as f32;
    let ratio_y = sh as f32 / dh as f32;

    // Pass 1: horizontal (sw → dw), keep the source rows, store as f32.
    let mut tmp = vec![0.0f32; dw * source.len() * 4];
    for y in source.clone() {
        let src_row = y * sw * 4;
        let dst_row = (y - source.start) * dw * 4;
        for dx in cols.clone() {
            let sx = (dx as f32 + 0.5) * ratio_x - 0.5;
            let sx_floor = sx.floor() as i32;
            let fx = sx - sx_floor as f32;
            let w0 = catmull_rom(fx + 1.0);
            let w1 = catmull_rom(fx);
            let w2 = catmull_rom(1.0 - fx);
            let w3 = catmull_rom(2.0 - fx);
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0, 0.0, 0.0);
            for (k, w) in [
                (sx_floor - 1, w0),
                (sx_floor, w1),
                (sx_floor + 1, w2),
                (sx_floor + 2, w3),
            ] {
                let px = k.clamp(0, sw as i32 - 1) as usize;
                let i = src_row + px * 4;
                r += src[i] as f32 * w;
                g += src[i + 1] as f32 * w;
                b += src[i + 2] as f32 * w;
                a += src[i + 3] as f32 * w;
            }
            let di = dst_row + dx * 4;
            tmp[di] = r;
            tmp[di + 1] = g;
            tmp[di + 2] = b;
            tmp[di + 3] = a;
        }
    }

    // Pass 2: vertical (sh → dh) on the dw-wide tmp, quantize to u8.
    // Row-major order for cache-friendly access.
    let mut out = vec![0u8; dw * dh * 4];
    let tmp_stride = dw * 4;
    let out_stride = dw * 4;
    for dy in rows {
        let sy = (dy as f32 + 0.5) * ratio_y - 0.5;
        let sy_floor = sy.floor() as i32;
        let fy = sy - sy_floor as f32;
        let w0 = catmull_rom(fy + 1.0);
        let w1 = catmull_rom(fy);
        let w2 = catmull_rom(1.0 - fy);
        let w3 = catmull_rom(2.0 - fy);
        let kept = |row: i32| (row.clamp(0, sh as i32 - 1) as usize - source.start) * tmp_stride;
        let py0 = kept(sy_floor - 1);
        let py1 = kept(sy_floor);
        let py2 = kept(sy_floor + 1);
        let py3 = kept(sy_floor + 2);
        let dst_row = dy * out_stride;
        for dx in cols.clone() {
            let col = dx * 4;
            let r = tmp[py0 + col] * w0
                + tmp[py1 + col] * w1
                + tmp[py2 + col] * w2
                + tmp[py3 + col] * w3;
            let g = tmp[py0 + col + 1] * w0
                + tmp[py1 + col + 1] * w1
                + tmp[py2 + col + 1] * w2
                + tmp[py3 + col + 1] * w3;
            let b = tmp[py0 + col + 2] * w0
                + tmp[py1 + col + 2] * w1
                + tmp[py2 + col + 2] * w2
                + tmp[py3 + col + 2] * w3;
            let a = tmp[py0 + col + 3] * w0
                + tmp[py1 + col + 3] * w1
                + tmp[py2 + col + 3] * w2
                + tmp[py3 + col + 3] * w3;
            let di = dst_row + col;
            out[di] = r.round().clamp(0.0, 255.0) as u8;
            out[di + 1] = g.round().clamp(0.0, 255.0) as u8;
            out[di + 2] = b.round().clamp(0.0, 255.0) as u8;
            out[di + 3] = a.round().clamp(0.0, 255.0) as u8;
        }
    }

    out
}

/// Catmull-Rom spline weight (a = -0.5).
#[inline]
fn catmull_rom(t: f32) -> f32 {
    let t = t.abs();
    if t < 1.0 {
        (1.5 * t - 2.5) * t * t + 1.0
    } else if t < 2.0 {
        ((-0.5 * t + 2.5) * t - 4.0) * t + 2.0
    } else {
        0.0
    }
}

/// Build an `IccCache` from ICC profiles found in a display list.
///
/// Registers all unique ICCBased profiles and optionally the system CMYK
/// profile. When `proofing_enabled` is true, ICCBased profiles registered
/// while scanning the display list are color-managed *through* the system
/// CMYK (the PDF's OutputIntent), so a render-thread cache built from the
/// effective OutputIntent matches the bake-time cache that produced the
/// display list. PostScript callers should pass `false` (no
/// PDF/X OutputIntent semantics).
pub fn build_icc_cache_for_list(
    list: &DisplayList,
    system_cmyk_bytes: Option<&std::sync::Arc<Vec<u8>>>,
    proofing_enabled: bool,
) -> IccCache {
    build_icc_cache_for_list_with_bpc(
        list,
        system_cmyk_bytes,
        proofing_enabled,
        BpcMode::default(),
    )
}

/// [`build_icc_cache_for_list`] with an explicit black-point compensation
/// mode. Pass the mode of the cache that produced the display list, or
/// colours converted at render time (images, overprint) disagree with the
/// ones converted while it was built.
pub fn build_icc_cache_for_list_with_bpc(
    list: &DisplayList,
    system_cmyk_bytes: Option<&std::sync::Arc<Vec<u8>>>,
    proofing_enabled: bool,
    bpc_mode: BpcMode,
) -> IccCache {
    let mut cache = IccCache::new_with_options(IccCacheOptions {
        bpc_mode,
        source_cmyk_profile: None,
    });
    let mut seen = HashSet::new();

    // Register system CMYK profile first. Proofing must stay off here: the
    // OutputIntent itself converts directly to sRGB, not through itself.
    if let Some(cmyk_bytes) = system_cmyk_bytes
        && let Some(hash) = cache.register_profile(cmyk_bytes)
    {
        seen.insert(hash);
        // Set the default CMYK hash so convert_image_8bit works for DeviceCMYK
        cache.set_default_cmyk_hash(hash);
        // Pre-warm the sRGB→CMYK reverse transform so band renderers, which
        // only hold an `&IccCache`, can use `convert_rgb_to_cmyk_readonly`
        // when populating the parallel CMYK buffer for non-CMYK painters.
        cache.prepare_reverse_cmyk();
        // Pre-build the per-intent Lab → OI CMYK samplers so Lab fills can
        // populate `native_cmyk` from `&IccCache` (mirrors the PNG path's
        // `apply_output_intent_as_default_cmyk`). Required for GWG 22.1.
        cache.prepare_lab_to_oi_cmyk();
    }

    // Enable proofing AFTER the OutputIntent itself is registered so the
    // chain logic in `register_profile` sees `default_cmyk_hash` set when
    // subsequent ICCBased profiles arrive — those get chained through the
    // OutputIntent.
    cache.set_proofing_enabled(proofing_enabled);

    // Scan display list for ICCBased images and shadings (recursing into Groups)
    fn scan_elements(
        elements: &[DisplayElement],
        seen: &mut HashSet<stet_graphics::icc::ProfileHash>,
        cache: &mut IccCache,
    ) {
        for element in elements {
            // Recurse into groups
            if let DisplayElement::Group { elements: sub, .. } = element {
                scan_elements(sub.elements(), seen, cache);
            }
            if let DisplayElement::SoftMasked { content, mask, .. } = element {
                scan_elements(content.elements(), seen, cache);
                scan_elements(mask.elements(), seen, cache);
            }
            if let DisplayElement::OcgGroup { elements: sub, .. } = element {
                scan_elements(sub.elements(), seen, cache);
            }
            // Shading color spaces
            let shading_cs = match element {
                DisplayElement::AxialShading { params } => Some(&params.color_space),
                DisplayElement::RadialShading { params } => Some(&params.color_space),
                DisplayElement::MeshShading { params } => Some(&params.color_space),
                DisplayElement::PatchShading { params } => Some(&params.color_space),
                _ => None,
            };
            if let Some(stet_graphics::device::ShadingColorSpace::ICCBased {
                n,
                profile_hash,
                profile_data,
            }) = shading_cs
                && seen.insert(*profile_hash)
            {
                cache.register_profile_with_n(profile_data, Some(*n));
            }
            // Image color spaces
            if let DisplayElement::Image { params, .. } = element {
                match &params.color_space {
                    ImageColorSpace::ICCBased {
                        n,
                        profile_hash,
                        profile_data,
                    } if seen.insert(*profile_hash) => {
                        cache.register_profile_with_n(profile_data, Some(*n));
                    }
                    ImageColorSpace::Indexed { base, .. }
                        if matches!(base.as_ref(), ImageColorSpace::ICCBased { .. }) =>
                    {
                        if let ImageColorSpace::ICCBased {
                            n,
                            profile_hash,
                            profile_data,
                        } = base.as_ref()
                            && seen.insert(*profile_hash)
                        {
                            cache.register_profile_with_n(profile_data, Some(*n));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    scan_elements(list.elements(), &mut seen, &mut cache);

    cache
}

/// Register ICC profiles from shading elements in a display list.
///
/// Recursively scans Groups and SoftMasks for ICCBased shading color spaces
/// and registers their profiles in the cache.
fn register_shading_icc_profiles(list: &DisplayList, cache: &mut IccCache) {
    fn register_image_iccs(
        cs: &ImageColorSpace,
        seen: &mut HashSet<stet_graphics::icc::ProfileHash>,
        cache: &mut IccCache,
    ) {
        match cs {
            ImageColorSpace::ICCBased {
                n,
                profile_hash,
                profile_data,
            } => {
                if seen.insert(*profile_hash) {
                    cache.register_profile_with_n(profile_data, Some(*n));
                }
            }
            ImageColorSpace::Indexed { base, .. } => register_image_iccs(base, seen, cache),
            ImageColorSpace::Separation { alt_space, .. }
            | ImageColorSpace::DeviceN { alt_space, .. } => {
                register_image_iccs(alt_space, seen, cache)
            }
            _ => {}
        }
    }
    fn scan(
        elements: &[DisplayElement],
        seen: &mut HashSet<stet_graphics::icc::ProfileHash>,
        cache: &mut IccCache,
    ) {
        for element in elements {
            if let DisplayElement::Group { elements: sub, .. } = element {
                scan(sub.elements(), seen, cache);
            }
            if let DisplayElement::SoftMasked { content, mask, .. } = element {
                scan(content.elements(), seen, cache);
                scan(mask.elements(), seen, cache);
            }
            if let DisplayElement::OcgGroup { elements: sub, .. } = element {
                scan(sub.elements(), seen, cache);
            }
            let shading_cs = match element {
                DisplayElement::AxialShading { params } => Some(&params.color_space),
                DisplayElement::RadialShading { params } => Some(&params.color_space),
                DisplayElement::MeshShading { params } => Some(&params.color_space),
                DisplayElement::PatchShading { params } => Some(&params.color_space),
                _ => None,
            };
            if let Some(stet_graphics::device::ShadingColorSpace::ICCBased {
                n,
                profile_hash,
                profile_data,
            }) = shading_cs
                && seen.insert(*profile_hash)
            {
                cache.register_profile_with_n(profile_data, Some(*n));
            }
            if let DisplayElement::Image { params, .. } = element {
                register_image_iccs(&params.color_space, seen, cache);
            }
        }
    }
    let mut seen = HashSet::new();
    scan(list.elements(), &mut seen, cache);
}

/// An image's samples as premultiplied RGBA, `width` x `height` x 4 bytes,
/// as the renderer paints them: colour converted through `icc` (the device
/// formulas without one), then the pixels the colour key (`/MaskColor`)
/// names cleared. For a consumer that takes images out of a display list.
///
/// No transfer function is applied, and overprint is not simulated: a CMYK
/// sample that paints nothing under OPM 1 still comes out opaque. An image
/// kept as JPEG data ([`ImageParams::jpeg`]) is decoded; one that doesn't
/// decode to its size gives no pixels.
pub fn image_samples_to_rgba(
    sample_data: &[u8],
    params: &ImageParams,
    icc: Option<&IccCache>,
) -> Vec<u8> {
    match params.samples(sample_data) {
        Some(samples) => image_to_rgba(&samples, params, icc, false, None),
        None => Vec::new(),
    }
}

/// An image's samples as premultiplied RGBA: [`samples_to_rgba`], then the
/// transfer function the paint applies (see [`paint_transfer`]) on each
/// pixel's colour, then the colour key's pixels cleared.
fn image_to_rgba(
    sample_data: &[u8],
    params: &ImageParams,
    icc: Option<&IccCache>,
    opm_zero_transparent: bool,
    transfer: Option<&TransferState>,
) -> Vec<u8> {
    let mut rgba = samples_to_rgba(sample_data, params, icc, opm_zero_transparent);
    if let Some(transfer) = transfer {
        transfer.apply_to_rgba(&mut rgba, true);
    }
    if params.mask_color.is_some() {
        apply_mask_color_rgba(&mut rgba, sample_data, params);
    }
    rgba
}

/// Convert raw image samples to RGBA for rasterization.
///
/// Handles all `ImageColorSpace` variants, producing width×height×4 RGBA bytes.
fn samples_to_rgba(
    data: &[u8],
    params: &ImageParams,
    icc: Option<&IccCache>,
    opm_zero_transparent: bool,
) -> Vec<u8> {
    let w = params.width as usize;
    let h = params.height as usize;
    let npixels = w * h;
    let bpc = params.bits_per_component;
    match &params.color_space {
        ImageColorSpace::PreconvertedRGBA => {
            // Already RGBA — just return as-is
            data.to_vec()
        }
        ImageColorSpace::DeviceGray => {
            let mut rgba = vec![255u8; npixels * 4];
            if bpc == 16 {
                for i in 0..npixels {
                    let g = data.get(i * 2).copied().unwrap_or(0);
                    let pi = i * 4;
                    rgba[pi] = g;
                    rgba[pi + 1] = g;
                    rgba[pi + 2] = g;
                }
            } else {
                for i in 0..npixels {
                    let g = data.get(i).copied().unwrap_or(0);
                    let pi = i * 4;
                    rgba[pi] = g;
                    rgba[pi + 1] = g;
                    rgba[pi + 2] = g;
                }
            }
            rgba
        }
        ImageColorSpace::DeviceRGB => {
            let mut rgba = vec![255u8; npixels * 4];
            if bpc == 16 {
                // 16 BPC: 6 bytes per pixel (R_hi R_lo G_hi G_lo B_hi B_lo)
                // Take high byte of each 16-bit sample
                for i in 0..npixels {
                    let si = i * 6;
                    let pi = i * 4;
                    rgba[pi] = data.get(si).copied().unwrap_or(0);
                    rgba[pi + 1] = data.get(si + 2).copied().unwrap_or(0);
                    rgba[pi + 2] = data.get(si + 4).copied().unwrap_or(0);
                }
            } else {
                for i in 0..npixels {
                    let si = i * 3;
                    let pi = i * 4;
                    rgba[pi] = data.get(si).copied().unwrap_or(0);
                    rgba[pi + 1] = data.get(si + 1).copied().unwrap_or(0);
                    rgba[pi + 2] = data.get(si + 2).copied().unwrap_or(0);
                }
            }
            rgba
        }
        ImageColorSpace::DeviceCMYK => {
            // Try ICC-based CMYK→RGB conversion via system CMYK profile.
            // Convert as many complete pixels as the data allows; PLRM-fallback
            // for any remaining pixels with insufficient data.
            if let Some(cache) = icc
                && let Some(cmyk_hash) = cache.default_cmyk_hash()
            {
                let avail_pixels = data.len() / 4;
                let icc_pixels = avail_pixels.min(npixels);
                let intent = stet_graphics::icc::intent_from_byte(params.rendering_intent);
                if icc_pixels > 0
                    && let Some(rgb) =
                        cache.convert_image_8bit_with_intent(cmyk_hash, data, icc_pixels, intent)
                {
                    let mut rgba = vec![255u8; npixels * 4];
                    for i in 0..icc_pixels {
                        rgba[i * 4] = rgb[i * 3];
                        rgba[i * 4 + 1] = rgb[i * 3 + 1];
                        rgba[i * 4 + 2] = rgb[i * 3 + 2];
                        // OPM=1: CMYK(0,0,0,0) = no ink = transparent
                        if opm_zero_transparent {
                            let si = i * 4;
                            if data[si] == 0
                                && data[si + 1] == 0
                                && data[si + 2] == 0
                                && data[si + 3] == 0
                            {
                                rgba[i * 4 + 3] = 0;
                            }
                        }
                    }
                    // Remaining pixels (if data was short) stay white (0xFF)
                    return rgba;
                }
            }
            // Fallback: PLRM CMYK→RGB formula
            let mut rgba = vec![255u8; npixels * 4];
            for i in 0..npixels {
                let si = i * 4;
                let c = data.get(si).copied().unwrap_or(0) as f64 / 255.0;
                let m = data.get(si + 1).copied().unwrap_or(0) as f64 / 255.0;
                let y = data.get(si + 2).copied().unwrap_or(0) as f64 / 255.0;
                let k = data.get(si + 3).copied().unwrap_or(0) as f64 / 255.0;
                let r = (1.0 - c.min(1.0)) * (1.0 - k.min(1.0));
                let g = (1.0 - m.min(1.0)) * (1.0 - k.min(1.0));
                let b = (1.0 - y.min(1.0)) * (1.0 - k.min(1.0));
                let pi = i * 4;
                rgba[pi] = (r * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 1] = (g * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 2] = (b * 255.0).round().clamp(0.0, 255.0) as u8;
                // OPM=1: CMYK(0,0,0,0) = no ink = transparent
                if opm_zero_transparent
                    && data.get(si).copied().unwrap_or(0) == 0
                    && data.get(si + 1).copied().unwrap_or(0) == 0
                    && data.get(si + 2).copied().unwrap_or(0) == 0
                    && data.get(si + 3).copied().unwrap_or(0) == 0
                {
                    rgba[pi + 3] = 0;
                }
            }
            rgba
        }
        ImageColorSpace::ICCBased {
            n,
            profile_hash,
            profile_data,
        } => {
            // Try ICC-based conversion if cache is available. Routes through
            // the proofing chain (`chain_per_intent_8bit[intent]`) when the
            // chain has been populated for this intent — the proofing chain
            // is what `convert_color_with_intent` uses for vector paints,
            // so images need it too to match. Without this, an Adobe-RGB
            // image renders via the source profile's direct RGB→sRGB while
            // the surrounding CMYK paint goes through the OutputIntent
            // CMYK→sRGB; the two sRGB outputs diverge. GWG 17.2 calibrates
            // both so they match under correct CMS, and the test's "X"
            // appears whenever the image bypasses the OI roundtrip.
            let intent = stet_graphics::icc::intent_from_byte(params.rendering_intent);
            if let Some(cache) = icc
                && cache.has_profile(profile_hash)
                && let Some(rgb) =
                    cache.convert_image_8bit_with_intent(profile_hash, data, npixels, intent)
            {
                let mut rgba = vec![255u8; npixels * 4];
                for i in 0..npixels {
                    rgba[i * 4] = rgb[i * 3];
                    rgba[i * 4 + 1] = rgb[i * 3 + 1];
                    rgba[i * 4 + 2] = rgb[i * 3 + 2];
                    // OPM=1 on 4-component (CMYK) ICC profiles
                    if opm_zero_transparent && *n == 4 {
                        let si = i * *n as usize;
                        if si + 3 < data.len()
                            && data[si] == 0
                            && data[si + 1] == 0
                            && data[si + 2] == 0
                            && data[si + 3] == 0
                        {
                            rgba[i * 4 + 3] = 0;
                        }
                    }
                }
                return rgba;
            }
            // Fallback to device equivalent based on component count
            let _ = (profile_hash, profile_data);
            let fallback = match n {
                1 => ImageColorSpace::DeviceGray,
                4 => ImageColorSpace::DeviceCMYK,
                _ => ImageColorSpace::DeviceRGB,
            };
            let p = ImageParams {
                color_space: fallback,
                bits_per_component: 8,
                ..params.clone()
            };
            samples_to_rgba(data, &p, icc, opm_zero_transparent)
        }
        ImageColorSpace::Indexed {
            base,
            hival,
            lookup,
        } => {
            let base_ncomp = base.num_components() as usize;
            // Expand indexed samples to base color space, then convert
            let mut expanded = Vec::with_capacity(npixels * base_ncomp);
            for i in 0..npixels {
                let idx = data.get(i).copied().unwrap_or(0) as usize;
                let idx = idx.min(*hival as usize);
                let offset = idx * base_ncomp;
                for c in 0..base_ncomp {
                    expanded.push(lookup.get(offset + c).copied().unwrap_or(0));
                }
            }
            let p = ImageParams {
                color_space: *base.clone(),
                bits_per_component: 8,
                ..params.clone()
            };
            samples_to_rgba(&expanded, &p, icc, opm_zero_transparent)
        }
        ImageColorSpace::CIEBasedABC { params: cie_params } => {
            let mut rgba = vec![255u8; npixels * 4];
            for i in 0..npixels {
                let si = i * 3;
                let a = data.get(si).copied().unwrap_or(0) as f64 / 255.0;
                let b = data.get(si + 1).copied().unwrap_or(0) as f64 / 255.0;
                let c = data.get(si + 2).copied().unwrap_or(0) as f64 / 255.0;
                let color = DeviceColor::from_cie_abc(a, b, c, cie_params);
                let pi = i * 4;
                rgba[pi] = (color.r * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 1] = (color.g * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 2] = (color.b * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            rgba
        }
        ImageColorSpace::CIEBasedA { params: cie_params } => {
            let mut rgba = vec![255u8; npixels * 4];
            for i in 0..npixels {
                let val = data.get(i).copied().unwrap_or(0) as f64 / 255.0;
                let color = DeviceColor::from_cie_a(val, cie_params);
                let pi = i * 4;
                rgba[pi] = (color.r * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 1] = (color.g * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 2] = (color.b * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            rgba
        }
        ImageColorSpace::Lab { range, .. } => {
            let mut rgba = vec![255u8; npixels * 4];
            let a_span = range[1] - range[0];
            let b_span = range[3] - range[2];
            for i in 0..npixels {
                let si = i * 3;
                let l = data.get(si).copied().unwrap_or(0) as f64 / 255.0 * 100.0;
                let a = data.get(si + 1).copied().unwrap_or(0) as f64 / 255.0 * a_span + range[0];
                let b = data.get(si + 2).copied().unwrap_or(0) as f64 / 255.0 * b_span + range[2];
                let color = DeviceColor::from_lab(l, a, b, range);
                let pi = i * 4;
                rgba[pi] = (color.r * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 1] = (color.g * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 2] = (color.b * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            rgba
        }
        ImageColorSpace::Separation {
            alt_space,
            tint_table,
            ..
        } => {
            // 1 byte per pixel → lookup in tint table → convert alt space to RGB
            // For CMYK alt space with ICC, build bulk CMYK data and convert via ICC
            if matches!(alt_space.as_ref(), ImageColorSpace::DeviceCMYK)
                && let Some(rgba) =
                    tint_separation_via_icc(data, npixels, tint_table, icc, params.rendering_intent)
            {
                return rgba;
            }
            let mut rgba = vec![255u8; npixels * 4];
            let no = tint_table.num_outputs as usize;
            let mut alt_comps = vec![0.0f32; no];
            for i in 0..npixels {
                let tint = data.get(i).copied().unwrap_or(0) as f32 / 255.0;
                tint_table.lookup_1d(tint, &mut alt_comps);
                let (r, g, b) = alt_comps_to_rgb(&alt_comps, alt_space);
                let pi = i * 4;
                rgba[pi] = r;
                rgba[pi + 1] = g;
                rgba[pi + 2] = b;
            }
            rgba
        }
        ImageColorSpace::DeviceN {
            alt_space,
            tint_table,
            ..
        } => {
            let ni = tint_table.num_inputs as usize;
            let no = tint_table.num_outputs as usize;
            // For CMYK alt space with ICC, build bulk CMYK data and convert via ICC
            if matches!(alt_space.as_ref(), ImageColorSpace::DeviceCMYK)
                && let Some(rgba) = tint_devicen_via_icc(
                    data,
                    npixels,
                    ni,
                    tint_table,
                    icc,
                    params.rendering_intent,
                )
            {
                return rgba;
            }
            let mut rgba = vec![255u8; npixels * 4];
            let mut inputs = vec![0.0f32; ni];
            let mut alt_comps = vec![0.0f32; no];
            for i in 0..npixels {
                let si = i * ni;
                for (c, inp) in inputs.iter_mut().enumerate() {
                    *inp = data.get(si + c).copied().unwrap_or(0) as f32 / 255.0;
                }
                tint_table.lookup_nd(&inputs, &mut alt_comps);
                let (r, g, b) = alt_comps_to_rgb(&alt_comps, alt_space);
                let pi = i * 4;
                rgba[pi] = r;
                rgba[pi + 1] = g;
                rgba[pi + 2] = b;
            }
            rgba
        }
        ImageColorSpace::Mask {
            color, polarity, ..
        } => {
            let mut rgba = vec![0u8; npixels * 4];
            let r = (color.r * 255.0).round().clamp(0.0, 255.0) as u8;
            let g = (color.g * 255.0).round().clamp(0.0, 255.0) as u8;
            let b = (color.b * 255.0).round().clamp(0.0, 255.0) as u8;
            let bytes_per_row = (w).div_ceil(8);
            for row in 0..h {
                for col in 0..w {
                    let byte_idx = row * bytes_per_row + col / 8;
                    let bit_offset = 7 - (col % 8);
                    let bit = if byte_idx < data.len() {
                        (data[byte_idx] >> bit_offset) & 1
                    } else {
                        0
                    };
                    let paint = if *polarity { bit == 1 } else { bit == 0 };
                    if paint {
                        let pi = (row * w + col) * 4;
                        rgba[pi] = r;
                        rgba[pi + 1] = g;
                        rgba[pi + 2] = b;
                        rgba[pi + 3] = 255;
                    }
                }
            }
            rgba
        }
        _ => vec![0u8; npixels * 4],
    }
}

/// Convert Separation (1-input) tint table output through ICC CMYK profile.
/// Builds 4-byte CMYK data from tint table, then bulk-converts via ICC 8-bit
/// transform with the image's rendering intent (display-list byte).
fn tint_separation_via_icc(
    data: &[u8],
    npixels: usize,
    tint_table: &TintLookupTable,
    icc: Option<&IccCache>,
    rendering_intent: u8,
) -> Option<Vec<u8>> {
    let cache = icc?;
    let cmyk_hash = cache.default_cmyk_hash()?;
    // Build CMYK byte buffer from tint table
    // A sample is one byte, so there are 256 answers: work each out once.
    let mut by_sample = [[0u8; 4]; 256];
    for (sample, cmyk) in by_sample.iter_mut().enumerate() {
        let mut alt_comps = [0.0f32; 4];
        tint_table.lookup_1d(sample as f32 / 255.0, &mut alt_comps);
        *cmyk = alt_comps.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
    }
    let mut cmyk_data = vec![0u8; npixels * 4];
    for (i, out) in cmyk_data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let sample = data.get(i).copied().unwrap_or(0);
        *out = by_sample[usize::from(sample)];
    }
    let intent = stet_graphics::icc::intent_from_byte(rendering_intent);
    let rgb = cache.convert_image_8bit_with_intent(cmyk_hash, &cmyk_data, npixels, intent)?;
    let mut rgba = vec![255u8; npixels * 4];
    for i in 0..npixels {
        rgba[i * 4] = rgb[i * 3];
        rgba[i * 4 + 1] = rgb[i * 3 + 1];
        rgba[i * 4 + 2] = rgb[i * 3 + 2];
    }
    Some(rgba)
}

/// Convert DeviceN (N-input) tint table output through ICC CMYK profile,
/// with the image's rendering intent (display-list byte).
fn tint_devicen_via_icc(
    data: &[u8],
    npixels: usize,
    ni: usize,
    tint_table: &TintLookupTable,
    icc: Option<&IccCache>,
    rendering_intent: u8,
) -> Option<Vec<u8>> {
    let cache = icc?;
    let cmyk_hash = cache.default_cmyk_hash()?;
    let mut cmyk_data = vec![0u8; npixels * 4];
    let mut inputs = vec![0.0f32; ni];
    let mut alt_comps = [0.0f32; 4];
    let mut convert = |samples: &[u8]| {
        for (inp, sample) in inputs.iter_mut().zip(samples) {
            *inp = *sample as f32 / 255.0;
        }
        tint_table.lookup_nd(&inputs, &mut alt_comps);
        alt_comps.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
    };
    if (1..=4).contains(&ni) && data.len() >= npixels * ni {
        // A pixel's CMYK depends on its samples alone, and an image repeats
        // them: flat areas, and every pixel of a colorant the image leaves
        // unused. The last answer for each of a few thousand sample values
        // is kept, found by a hash of the samples.
        const SLOTS: usize = 1 << 12;
        let mut seen: Vec<Option<(u32, [u8; 4])>> = vec![None; SLOTS];
        for (samples, out) in data.chunks_exact(ni).zip(cmyk_data.as_chunks_mut::<4>().0) {
            let key = samples.iter().fold(0u32, |key, s| key << 8 | u32::from(*s));
            let slot = (key.wrapping_mul(0x9E37_79B1) >> 20) as usize;
            let cmyk = match seen[slot] {
                Some((held, cmyk)) if held == key => cmyk,
                _ => {
                    let cmyk = convert(samples);
                    seen[slot] = Some((key, cmyk));
                    cmyk
                }
            };
            *out = cmyk;
        }
    } else {
        let mut samples = vec![0u8; ni];
        for (i, out) in cmyk_data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            for (c, sample) in samples.iter_mut().enumerate() {
                *sample = data.get(i * ni + c).copied().unwrap_or(0);
            }
            *out = convert(&samples);
        }
    }
    let intent = stet_graphics::icc::intent_from_byte(rendering_intent);
    let rgb = cache.convert_image_8bit_with_intent(cmyk_hash, &cmyk_data, npixels, intent)?;
    let mut rgba = vec![255u8; npixels * 4];
    for i in 0..npixels {
        rgba[i * 4] = rgb[i * 3];
        rgba[i * 4 + 1] = rgb[i * 3 + 1];
        rgba[i * 4 + 2] = rgb[i * 3 + 2];
    }
    Some(rgba)
}

/// Convert alt-space f32 component values to RGB bytes.
fn alt_comps_to_rgb(comps: &[f32], alt_space: &ImageColorSpace) -> (u8, u8, u8) {
    match alt_space {
        ImageColorSpace::DeviceGray => {
            let g = (comps.first().copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0).round() as u8;
            (g, g, g)
        }
        ImageColorSpace::DeviceRGB => {
            let r = (comps.first().copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0).round() as u8;
            let g = (comps.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0).round() as u8;
            let b = (comps.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0).round() as u8;
            (r, g, b)
        }
        ImageColorSpace::DeviceCMYK => {
            let c = comps.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let m = comps.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let y = comps.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let k = comps.get(3).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let r = ((1.0 - (c + k).min(1.0)) * 255.0).round() as u8;
            let g = ((1.0 - (m + k).min(1.0)) * 255.0).round() as u8;
            let b = ((1.0 - (y + k).min(1.0)) * 255.0).round() as u8;
            (r, g, b)
        }
        _ => (0, 0, 0),
    }
}

/// Apply ImageType 4 mask color transparency to RGBA data.
///
/// The key is in 8-bit values. A 16-bit sample is tested by its high byte,
/// the value [`samples_to_rgba`] paints it with, so a pixel is cleared
/// exactly when the colour it would have had is in the key.
fn apply_mask_color_rgba(rgba: &mut [u8], sample_data: &[u8], params: &ImageParams) {
    let mask_color = match &params.mask_color {
        Some(mc) => mc,
        None => return,
    };
    let ncomp = params.color_space.num_components() as usize;
    let npixels = params.width as usize * params.height as usize;
    let is_range = mask_color.len() == 2 * ncomp;
    let sample_bytes = sample_bytes(params);
    // Component `c` of pixel `i`: the first byte of its sample.
    let sample = |i: usize, c: usize| {
        sample_data
            .get((i * ncomp + c) * sample_bytes)
            .copied()
            .unwrap_or(0)
    };

    for i in 0..npixels {
        let matched = if is_range {
            (0..ncomp).all(|c| {
                let sample = sample(i, c);
                let min_val = mask_color.get(c * 2).copied().unwrap_or(0);
                let max_val = mask_color.get(c * 2 + 1).copied().unwrap_or(0);
                sample >= min_val && sample <= max_val
            })
        } else {
            (0..ncomp).all(|c| {
                let sample = sample(i, c);
                let target = mask_color.get(c).copied().unwrap_or(0);
                sample == target
            })
        };
        if matched {
            let pi = i * 4;
            if pi + 3 < rgba.len() {
                rgba[pi] = 0;
                rgba[pi + 1] = 0;
                rgba[pi + 2] = 0;
                rgba[pi + 3] = 0;
            }
        }
    }
}

/// Choose filter quality for image drawing.
///
/// When `interpolate` is false, use Nearest for upscaling (crisp pixel edges)
/// and Bilinear only for downscaling (proper area averaging). When `interpolate`
/// is true, use Bilinear for any scaling.
fn image_filter_quality(transform: Transform, interpolate: bool) -> stet_tiny_skia::FilterQuality {
    let eff_sx = (transform.sx * transform.sx + transform.ky * transform.ky).sqrt();
    let eff_sy = (transform.kx * transform.kx + transform.sy * transform.sy).sqrt();
    let min_scale = eff_sx.min(eff_sy);
    // Near-exact 1:1: Nearest is pixel-perfect and faster
    if (eff_sx - 1.0).abs() < 0.01 && (eff_sy - 1.0).abs() < 0.01 {
        stet_tiny_skia::FilterQuality::Nearest
    } else if !interpolate && min_scale >= 0.95 {
        // Non-interpolated upscaling: nearest-neighbor for crisp pixel edges
        stet_tiny_skia::FilterQuality::Nearest
    } else {
        stet_tiny_skia::FilterQuality::Bilinear
    }
}

/// How [`prescale_image`] will resample an image for a transform.
enum Prescale {
    /// Bicubic upscale to `dw × dh`.
    Bicubic {
        dw: u32,
        dh: u32,
        adjusted: Transform,
    },
    /// Area-average box filter down to `dw × dh`.
    Box {
        dw: u32,
        dh: u32,
        adjusted: Transform,
    },
    /// Integer box filter by `factor` down to `nw × nh`, for a rotated or
    /// sheared image; tiny-skia's bilinear takes the fractional remainder.
    IntegerBox {
        factor: u32,
        nw: u32,
        nh: u32,
        adjusted: Transform,
    },
}

impl Prescale {
    /// The size of the prescaled image.
    fn size(&self) -> (u32, u32) {
        match *self {
            Prescale::Bicubic { dw, dh, .. } | Prescale::Box { dw, dh, .. } => (dw, dh),
            Prescale::IntegerBox { nw, nh, .. } => (nw, nh),
        }
    }

    /// The transform the prescaled image is drawn through.
    fn adjusted(&self) -> Transform {
        match *self {
            Prescale::Bicubic { adjusted, .. }
            | Prescale::Box { adjusted, .. }
            | Prescale::IntegerBox { adjusted, .. } => adjusted,
        }
    }

    /// What decides the prescaled pixels, which the transform beyond that
    /// does not: the filter and the size it resamples to.
    fn resampling(&self) -> (u8, u32, u32) {
        match *self {
            Prescale::Bicubic { dw, dh, .. } => (1, dw, dh),
            Prescale::Box { dw, dh, .. } => (2, dw, dh),
            // `nw` and `nh` follow from the factor and the image's size.
            Prescale::IntegerBox { factor, .. } => (3, factor, factor),
        }
    }
}

/// Decide how an image of `w × h` drawn through `transform` is prescaled,
/// if at all, and the transform the prescaled image is drawn through.
fn plan_prescale(w: u32, h: u32, transform: Transform, interpolate: bool) -> Option<Prescale> {
    // Compute effective scale factors from the 2×2 part of the transform.
    let scale_x = (transform.sx * transform.sx + transform.ky * transform.ky).sqrt();
    let scale_y = (transform.kx * transform.kx + transform.sy * transform.sy).sqrt();
    let min_scale = scale_x.min(scale_y);
    // The transform with its scale adjusted for a `dw × dh` image (sign
    // preserved, same translation).
    let rescaled = |dw: u32, dh: u32| {
        Transform::from_row(
            transform.sx * w as f32 / dw as f32,
            transform.ky,
            transform.kx,
            transform.sy * h as f32 / dh as f32,
            transform.tx,
            transform.ty,
        )
    };

    // Upscaling: only apply bicubic resampling when Interpolate is true.
    // Per PLRM/PDF spec, non-interpolated images should use nearest-neighbor
    // for upscaling (crisp pixel boundaries, no smoothing).
    if min_scale > 1.05 {
        if interpolate {
            let is_axis_aligned = transform.kx.abs() < 1e-4 && transform.ky.abs() < 1e-4;
            if is_axis_aligned && w >= 2 && h >= 2 {
                let dw = (w as f32 * transform.sx.abs()).round().max(1.0) as u32;
                let dh = (h as f32 * transform.sy.abs()).round().max(1.0) as u32;
                if dw > w || dh > h {
                    return Some(Prescale::Bicubic {
                        dw,
                        dh,
                        adjusted: rescaled(dw, dh),
                    });
                }
            }
        }
        return None;
    }

    // Near 1:1 — no prescaling needed.
    if min_scale >= 0.95 {
        return None;
    }

    // Axis-aligned: use area-average box filter to target dimensions.
    // Much faster than Lanczos3 and produces equally good results for downscaling.
    let is_axis_aligned = transform.kx.abs() < 1e-4 && transform.ky.abs() < 1e-4;
    if is_axis_aligned && w >= 2 && h >= 2 {
        let dw = (w as f32 * transform.sx.abs()).ceil().max(1.0) as u32;
        let dh = (h as f32 * transform.sy.abs()).ceil().max(1.0) as u32;
        if dw < w || dh < h {
            return Some(Prescale::Box {
                dw,
                dh,
                adjusted: rescaled(dw, dh),
            });
        }
    }

    // Fallback for rotated/sheared: integer box filter.
    let factor = (1.0 / min_scale) as u32;
    if factor < 2 || w < factor || h < factor {
        return None;
    }
    let nw = w / factor;
    let nh = h / factor;
    if nw == 0 || nh == 0 {
        return None;
    }
    let f = factor as f32;
    Some(Prescale::IntegerBox {
        factor,
        nw,
        nh,
        adjusted: Transform::from_row(
            transform.sx * f,
            transform.ky * f,
            transform.kx * f,
            transform.sy * f,
            transform.tx,
            transform.ty,
        ),
    })
}

/// Pre-downsample an image when the transform indicates significant
/// downscaling, or upsample one that is to be interpolated.
///
/// tiny-skia's bilinear filter only samples a 2×2 neighborhood — it has no
/// mipmap support, so large downscale ratios cause severe aliasing (e.g.,
/// 300 DPI bitmap fonts rendered at screen resolution).
///
/// For axis-aligned transforms: box-filter resample to the exact target
/// dimensions. For rotated/sheared transforms: integer box-filter
/// pre-downsample, leaving the fractional remainder to tiny-skia's bilinear.
///
/// Returns `None` if no pre-scaling is needed.
///
/// [`convert_prescaled`] gives the same result from an image's samples
/// without the full-size RGBA this takes.
fn prescale_image(
    rgba_data: &[u8],
    w: u32,
    h: u32,
    transform: Transform,
    interpolate: bool,
) -> Option<(Vec<u8>, u32, u32, Transform)> {
    prescale_image_part(rgba_data, w, h, transform, interpolate, Drawn::All)
}

/// [`prescale_image`] for the part a draw reads: the result has the size
/// and the transform of the whole, with the rest left transparent. Of
/// `rgba_data`, only [`prescale_source_part`] is read.
fn prescale_image_part(
    rgba_data: &[u8],
    w: u32,
    h: u32,
    transform: Transform,
    interpolate: bool,
    drawn: Drawn,
) -> Option<(Vec<u8>, u32, u32, Transform)> {
    match plan_prescale(w, h, transform, interpolate)? {
        Prescale::Bicubic { dw, dh, adjusted } => {
            let part = drawn.of(adjusted, dw, dh);
            let data = bicubic_resample_part(rgba_data, w, h, dw, dh, &part);
            Some((data, dw, dh, adjusted))
        }
        Prescale::Box { dw, dh, adjusted } => {
            let part = drawn.of(adjusted, dw, dh);
            let data = box_resample_part(rgba_data, w, h, dw, dh, &part);
            Some((data, dw, dh, adjusted))
        }
        Prescale::IntegerBox {
            factor,
            nw,
            nh,
            adjusted,
        } => {
            let part = drawn.of(adjusted, nw, nh);
            let mut resampler = IntegerBoxResampler::for_part(w, factor, nw, nh, &part);
            let stride = w as usize * 4;
            for sy in resampler.source_part().rows {
                resampler.push_row(&rgba_data[sy * stride..][..stride]);
            }
            Some((resampler.finish(), nw, nh, adjusted))
        }
    }
}

/// The part of a `w × h` image that drawing it through `transform` reads,
/// whether it is prescaled first or drawn as it is: what
/// [`prescale_image_part`] reads of the image it is given.
fn prescale_source_part(
    w: u32,
    h: u32,
    transform: Transform,
    interpolate: bool,
    drawn: Drawn,
) -> ImagePart {
    match plan_prescale(w, h, transform, interpolate) {
        None => drawn.of(transform, w, h),
        Some(Prescale::Bicubic { dw, dh, adjusted }) => {
            bicubic_source_part(w, h, dw, dh, &drawn.of(adjusted, dw, dh))
        }
        Some(Prescale::Box { dw, dh, adjusted }) => {
            BoxResampler::for_part(w, h, dw, dh, &drawn.of(adjusted, dw, dh)).source_part()
        }
        Some(Prescale::IntegerBox {
            factor,
            nw,
            nh,
            adjusted,
        }) => IntegerBoxResampler::for_part(w, factor, nw, nh, &drawn.of(adjusted, nw, nh))
            .source_part(),
    }
}

/// An image's samples converted to premultiplied RGBA, as [`image_to_rgba`]
/// gives them, for `part` of the image alone: the result has the size of
/// the whole, with the rest left transparent and its samples not
/// converted.
///
/// Converts the whole image where [`convert_prescaled`] would not convert
/// it by rows either: a colour space not read row by row, or short data.
fn image_part_to_rgba(
    sample_data: &[u8],
    params: &ImageParams,
    icc: Option<&IccCache>,
    opm_zero_transparent: bool,
    transfer: Option<&TransferState>,
    part: &ImagePart,
) -> Vec<u8> {
    let (w, h) = (params.width as usize, params.height as usize);
    let whole = || image_to_rgba(sample_data, params, icc, opm_zero_transparent, transfer);
    if *part == ImagePart::whole(params.width, params.height) {
        return whole();
    }
    let Some(row_bytes) = sample_row_bytes(params) else {
        return whole();
    };
    if row_bytes == 0 || sample_data.len() / row_bytes < h {
        return whole();
    }
    let mut rgba = vec![0u8; w * h * 4];
    let part = part.within(w, h);
    let mut at = part.rows.start;
    convert_sample_part(
        sample_data,
        params,
        row_bytes,
        &part,
        icc,
        opm_zero_transparent,
        transfer,
        &mut |row| {
            rgba[at * w * 4..][..w * 4].copy_from_slice(row);
            at += 1;
        },
    );
    rgba
}

/// The number of bytes one pixel of an image's samples takes, where every
/// pixel takes the same whole number of them, so that a run of columns can
/// be lifted out of a row.
fn sample_pixel_bytes(params: &ImageParams, row_bytes: usize) -> Option<usize> {
    let w = params.width as usize;
    let whole_bytes = !matches!(params.color_space, ImageColorSpace::Mask { .. });
    (whole_bytes && w > 0 && row_bytes.is_multiple_of(w)).then(|| row_bytes / w)
}

/// Convert `part` of an image's samples to premultiplied RGBA, a strip of
/// rows at a time, handing each row of the part to `push` as a row of the
/// whole image's width in which the columns outside the part are
/// transparent. The samples must be all there, `row_bytes` to a row, and
/// the part within the image.
///
/// Each pixel is converted by itself, so the pixels of a part come out as
/// they do when the whole image is converted.
#[expect(clippy::too_many_arguments)]
fn convert_sample_part(
    sample_data: &[u8],
    params: &ImageParams,
    row_bytes: usize,
    part: &ImagePart,
    icc: Option<&IccCache>,
    opm_zero_transparent: bool,
    transfer: Option<&TransferState>,
    push: &mut dyn FnMut(&[u8]),
) {
    let w = params.width as usize;
    let rows = part.rows.clone();
    // The columns to lift out of each row, and the bytes of a pixel, if
    // there are columns to leave out and they can be.
    let lifted = (part.cols != (0..w))
        .then(|| sample_pixel_bytes(params, row_bytes))
        .flatten()
        .filter(|_| !part.cols.is_empty());
    let cols = if lifted.is_some() {
        part.cols.clone()
    } else {
        0..w
    };
    let strip_rows = (CONVERT_STRIP_PIXELS / cols.len().max(1)).max(1);
    let mut strip_params = params.clone();
    strip_params.width = cols.len() as u32;
    let mut lifted_samples = Vec::new();
    let mut wide_row = vec![0u8; if lifted.is_some() { w * 4 } else { 0 }];
    let mut start = rows.start;
    while start < rows.end {
        let n = strip_rows.min(rows.end - start);
        strip_params.height = n as u32;
        let strip = &sample_data[start * row_bytes..(start + n) * row_bytes];
        let samples = match lifted {
            Some(pixel_bytes) => {
                lifted_samples.clear();
                for row in strip.chunks_exact(row_bytes) {
                    lifted_samples
                        .extend_from_slice(&row[cols.start * pixel_bytes..cols.end * pixel_bytes]);
                }
                lifted_samples.as_slice()
            }
            None => strip,
        };
        let rgba = image_to_rgba(samples, &strip_params, icc, opm_zero_transparent, transfer);
        for row in rgba.chunks_exact(cols.len() * 4) {
            if lifted.is_some() {
                wide_row[cols.start * 4..cols.end * 4].copy_from_slice(row);
                push(&wide_row);
            } else {
                push(row);
            }
        }
        start += n;
    }
}

/// The number of bytes one sample of an image takes, as [`samples_to_rgba`]
/// reads them: two, high byte first, for DeviceGray and DeviceRGB at 16 bits
/// per component, and one for everything else.
fn sample_bytes(params: &ImageParams) -> usize {
    let two_byte_space = matches!(
        params.color_space,
        ImageColorSpace::DeviceGray | ImageColorSpace::DeviceRGB
    );
    if params.bits_per_component == 16 && two_byte_space {
        2
    } else {
        1
    }
}

/// The number of bytes one row of an image's samples takes, as
/// [`samples_to_rgba`] reads them, or `None` for a colour space it does not
/// read row by row.
fn sample_row_bytes(params: &ImageParams) -> Option<usize> {
    let w = params.width as usize;
    let wide = sample_bytes(params);
    Some(match &params.color_space {
        ImageColorSpace::PreconvertedRGBA => w * 4,
        ImageColorSpace::DeviceGray => w * wide,
        ImageColorSpace::DeviceRGB => w * 3 * wide,
        ImageColorSpace::DeviceCMYK => w * 4,
        ImageColorSpace::ICCBased { n, .. } => w * *n as usize,
        ImageColorSpace::Indexed { .. } => w,
        ImageColorSpace::CIEBasedABC { .. } | ImageColorSpace::Lab { .. } => w * 3,
        ImageColorSpace::CIEBasedA { .. } | ImageColorSpace::Separation { .. } => w,
        ImageColorSpace::DeviceN { tint_table, .. } => w * tint_table.num_inputs as usize,
        // One bit per pixel, each row padded to a byte.
        ImageColorSpace::Mask { .. } => w.div_ceil(8),
        _ => return None,
    })
}

/// The number of source pixels [`convert_prescaled`] converts at a time.
const CONVERT_STRIP_PIXELS: usize = 1 << 18;

/// An image's samples converted to premultiplied RGBA and prescaled for
/// `transform`: what [`image_to_rgba`] then [`prescale_image`] give, byte
/// for byte, without the image at full size in between.
///
/// A large image drawn small is converted a strip of rows at a time, and
/// each row goes straight into the filter, which keeps a few rows of the
/// output's width. Converting the whole image first costs four bytes for
/// every source pixel only to throw them away: 116 MB for a 4500×6442
/// image that ends up 800 pixels wide.
///
/// Returns `None`, and the caller converts the whole image, when there is
/// nothing to save or the strips could differ from the whole:
///
/// - the image is not being scaled down (the result is at least as large as
///   the source);
/// - the sample data is short. Each colour conversion is per pixel, but an
///   ICC conversion refuses short data and the *whole* image then falls back
///   to its device space, which a strip that happens to be complete would
///   not do.
fn convert_prescaled(
    sample_data: &[u8],
    params: &ImageParams,
    icc: Option<&IccCache>,
    opm_zero_transparent: bool,
    transfer: Option<&TransferState>,
    transform: Transform,
    drawn: Drawn,
) -> Option<(Vec<u8>, u32, u32, Transform)> {
    let (w, h) = (params.width, params.height);
    let plan = match plan_prescale(w, h, transform, params.interpolate)? {
        Prescale::Bicubic { .. } => return None,
        plan => plan,
    };
    let row_bytes = sample_row_bytes(params)?;
    if row_bytes == 0 || sample_data.len() / row_bytes < h as usize {
        return None;
    }

    let convert = |part: ImagePart, push: &mut dyn FnMut(&[u8])| {
        convert_sample_part(
            sample_data,
            params,
            row_bytes,
            &part,
            icc,
            opm_zero_transparent,
            transfer,
            push,
        );
    };

    match plan {
        Prescale::Box { dw, dh, adjusted } => {
            let part = drawn.of(adjusted, dw, dh);
            let mut resampler = BoxResampler::for_part(w, h, dw, dh, &part);
            convert(resampler.source_part(), &mut |row| resampler.push_row(row));
            Some((resampler.finish(), dw, dh, adjusted))
        }
        Prescale::IntegerBox {
            factor,
            nw,
            nh,
            adjusted,
        } => {
            let part = drawn.of(adjusted, nw, nh);
            let mut resampler = IntegerBoxResampler::for_part(w, factor, nw, nh, &part);
            convert(resampler.source_part(), &mut |row| resampler.push_row(row));
            Some((resampler.finish(), nw, nh, adjusted))
        }
        Prescale::Bicubic { .. } => None,
    }
}

/// Translate a device-space ClipRect into band-local coordinates.
fn translate_clip_rect(rect: &ClipRect, y_start: u32, band_h: u32) -> ClipRect {
    ClipRect {
        x0: rect.x0,
        y0: rect.y0.saturating_sub(y_start).min(band_h),
        x1: rect.x1,
        y1: rect.y1.saturating_sub(y_start).min(band_h),
    }
}

/// Ensure an image transform maps to at least 1 device pixel in each dimension.
///
/// PDFs commonly draw rules and borders using tiny image masks (1×1 or 4×1 pixels)
/// scaled via the CTM to thin rectangles. At low DPI these can map to sub-pixel
/// device dimensions and vanish. This adjusts the transform's scale components
/// so the image covers at least 1 pixel in each direction.
fn enforce_min_image_size(transform: Transform, img_w: u32, img_h: u32) -> Transform {
    // Effective device-space dimensions
    let eff_w =
        ((transform.sx * img_w as f32).powi(2) + (transform.ky * img_w as f32).powi(2)).sqrt();
    let eff_h =
        ((transform.kx * img_h as f32).powi(2) + (transform.sy * img_h as f32).powi(2)).sqrt();

    if eff_w >= 1.0 && eff_h >= 1.0 {
        return transform;
    }

    // Only boost if the image is a thin rule (large aspect ratio).
    // Small images that are sub-pixel in both dimensions (e.g. tiny dots)
    // are left as-is — boosting them would create visible artifacts.
    let ratio = eff_w.max(eff_h) / eff_w.min(eff_h).max(0.001);
    if ratio < 3.0 {
        return transform;
    }

    let mut t = transform;
    if eff_w < 1.0 && eff_w > 0.001 {
        let boost = 1.0 / eff_w;
        t.sx *= boost;
        t.ky *= boost;
    }
    if eff_h < 1.0 && eff_h > 0.001 {
        let boost = 1.0 / eff_h;
        t.kx *= boost;
        t.sy *= boost;
    }
    t
}

/// Compute minimum line width for hairline strokes at a given DPI and CTM.
/// Returns the minimum width in user-space units that ensures at least
/// 0.5 device pixels at ≤150 DPI or 1.0 device pixel above 150 DPI.
fn hairline_min_width(ctm: &Matrix, dpi: f64) -> f64 {
    let (a, b, c, d) = (ctm.a, ctm.b, ctm.c, ctm.d);
    let sum_sq = a * a + b * b + c * c + d * d;
    let diff = ((a * a + b * b - c * c - d * d).powi(2) + 4.0 * (a * c + b * d).powi(2)).sqrt();
    let s_max = (0.5 * (sum_sq + diff)).max(0.0).sqrt();
    let min_px = if dpi <= 150.0 { 0.5 } else { 1.0 };
    if s_max > 1e-10 {
        min_px / s_max
    } else {
        min_px
    }
}

/// True when the paint's source CMYK is K-only (C=M=Y=0, any K).
/// Used to route OPM 0 DeviceCMYK paints that encode "K-only" — like
/// `0 0 0 0.5 k` — through the per-pixel overprint path, so the no-op delta
/// skip can preserve a spot-painted backdrop at pixels where K already equals
/// the source value.
fn is_k_only_src(color: &DeviceColor) -> bool {
    if let Some((c, m, y, _k)) = color.native_cmyk {
        c == 0.0 && m == 0.0 && y == 0.0
    } else {
        false
    }
}

/// Detect a DeviceGray paint that should be promoted to CMYK_K for overprint.
///
/// DeviceGray `g` sets `painted_channels = 0` and leaves `native_cmyk = None`,
/// so overprint dispatch can't see it as a K-ink paint. When overprint is
/// active we re-describe the paint as DeviceCMYK `(0, 0, 0, 1-g)` with
/// `painted_channels = CMYK_K`: it flows through the subset path, only the K
/// plate is touched, and the pixmap is updated multiplicatively so any
/// backdrop spot contribution survives.
fn needs_gray_promotion(
    overprint: bool,
    painted_channels: u8,
    is_device_cmyk: bool,
    color: &DeviceColor,
) -> Option<f64> {
    if !overprint
        || painted_channels != 0
        || is_device_cmyk
        || color.native_cmyk.is_some()
        || color.process_cmyk.is_some()
    {
        return None;
    }
    let r = color.r;
    if (r - color.g).abs() > f64::EPSILON || (r - color.b).abs() > f64::EPSILON {
        return None;
    }
    Some(r.clamp(0.0, 1.0))
}

/// Promote a gray `FillParams` to a DeviceCMYK K-only overprint description if
/// the paint qualifies (see [`needs_gray_promotion`]).
fn maybe_promote_gray_fill<'a>(
    params: &'a FillParams,
    buf: &'a mut Option<FillParams>,
) -> &'a FillParams {
    if let Some(gray) = needs_gray_promotion(
        params.overprint,
        params.painted_channels,
        params.is_device_cmyk,
        &params.color,
    ) {
        let mut promoted = params.clone();
        promoted.is_device_cmyk = true;
        promoted.painted_channels = stet_graphics::device::CMYK_K;
        promoted.color.native_cmyk = Some((0.0, 0.0, 0.0, 1.0 - gray));
        promoted.color.process_cmyk = Some((0.0, 0.0, 0.0, 1.0 - gray));
        *buf = Some(promoted);
        return buf.as_ref().unwrap();
    }
    params
}

/// Promote a gray `StrokeParams` to a DeviceCMYK K-only overprint description.
fn maybe_promote_gray_stroke<'a>(
    params: &'a StrokeParams,
    buf: &'a mut Option<StrokeParams>,
) -> &'a StrokeParams {
    if let Some(gray) = needs_gray_promotion(
        params.overprint,
        params.painted_channels,
        params.is_device_cmyk,
        &params.color,
    ) {
        let mut promoted = params.clone();
        promoted.is_device_cmyk = true;
        promoted.painted_channels = stet_graphics::device::CMYK_K;
        promoted.color.native_cmyk = Some((0.0, 0.0, 0.0, 1.0 - gray));
        promoted.color.process_cmyk = Some((0.0, 0.0, 0.0, 1.0 - gray));
        *buf = Some(promoted);
        return buf.as_ref().unwrap();
    }
    params
}

/// Build a stroke with minimum line-width enforcement (shared by trait impl and band rendering).
/// `dpi` is the device resolution, used to select the hairline minimum width:
/// at ≤150 DPI use 0.6 device pixels; above 150 DPI use 1.0 device pixel.
fn build_stroke(params: &StrokeParams, dpi: f64) -> Stroke {
    let min_lw = hairline_min_width(&params.ctm, dpi);
    let mut stroke = Stroke {
        width: (params.line_width as f32).max(min_lw as f32),
        line_cap: to_line_cap(params.line_cap),
        line_join: to_line_join(params.line_join),
        miter_limit: params.miter_limit as f32,
        ..Stroke::default()
    };
    if !params.dash_pattern.array.is_empty() {
        let mut dash_array: Vec<f32> = params
            .dash_pattern
            .array
            .iter()
            .map(|&v| v as f32)
            .collect();
        // PostScript allows odd-length dash arrays (implicitly doubled),
        // but tiny-skia requires even length. Double odd arrays to match PS semantics.
        if dash_array.len() % 2 == 1 {
            let clone = dash_array.clone();
            dash_array.extend_from_slice(&clone);
        }
        if let Some(dash) = StrokeDash::new(dash_array, params.dash_pattern.offset as f32) {
            stroke.dash = Some(dash);
        }
    }
    stroke
}

/// Apply stroke adjustment: snap axis-aligned path segments to device pixel
/// centers so thin strokes render with consistent weight.
///
/// For a stroke of width W in device pixels:
/// - Odd-integer width (1, 3, ...): snap to half-pixel (floor(x) + 0.5)
/// - Even-integer width or non-integer: snap to pixel edge (round(x))
/// - For hairlines (device width < 1.5): always snap to half-pixel
///
/// Only axis-aligned segments (horizontal/vertical lines) are snapped.
/// Diagonal/curved segments are left as-is since snapping would distort them.
///
/// Check whether a CTM indicates the path is already in device space (identity
/// or simple Y-flip/translation). Stroke adjustment snaps coordinates to pixel
/// boundaries, which only makes sense when path coordinates are device pixels.
/// PDF Form XObjects with large scale factors (e.g. [405, 0, 0, 283, ...]) would
/// cause catastrophic snapping if treated as device-space paths.
fn ctm_is_device_space(ctm: &Matrix) -> bool {
    (ctm.a.abs() - 1.0).abs() < 0.01
        && ctm.b.abs() < 0.01
        && ctm.c.abs() < 0.01
        && (ctm.d.abs() - 1.0).abs() < 0.01
}

/// Apply stroke adjustment for viewport rendering.
///
/// Path coordinates are in reference-DPI device space. The viewport transform
/// maps them to output pixels: out = (ref - vp_origin) * scale.
/// We snap in output pixel space then map back to reference space.
fn stroke_adjust_path_viewport(
    path: &PsPath,
    device_width: f64,
    scale_x: f64,
    scale_y: f64,
    vp_x: f64,
    vp_y: f64,
) -> PsPath {
    let use_half_pixel = device_width < 1.5 || (device_width.round() as i32) % 2 == 1;

    // Snap a reference-space coordinate to the output pixel grid, then map back
    let snap_x = |v: f64| -> f64 {
        let out = (v - vp_x) * scale_x;
        let snapped = if use_half_pixel {
            out.floor() + 0.5
        } else {
            out.round()
        };
        snapped / scale_x + vp_x
    };
    let snap_y = |v: f64| -> f64 {
        let out = (v - vp_y) * scale_y;
        let snapped = if use_half_pixel {
            out.floor() + 0.5
        } else {
            out.round()
        };
        snapped / scale_y + vp_y
    };

    let mut result = PsPath::new();
    let mut prev_x = 0.0_f64;
    let mut prev_y = 0.0_f64;

    for seg in &path.segments {
        match *seg {
            PathSegment::MoveTo(x, y) => {
                prev_x = x;
                prev_y = y;
                result.segments.push(PathSegment::MoveTo(x, y));
            }
            PathSegment::LineTo(x, y) => {
                let is_horizontal = (y - prev_y).abs() < 1e-6;
                let is_vertical = (x - prev_x).abs() < 1e-6;

                if is_horizontal {
                    let snapped_y = snap_y(y);
                    if let Some(PathSegment::MoveTo(_, ly) | PathSegment::LineTo(_, ly)) =
                        result.segments.last_mut()
                    {
                        *ly = snapped_y;
                    }
                    result.segments.push(PathSegment::LineTo(x, snapped_y));
                    prev_x = x;
                    prev_y = snapped_y;
                } else if is_vertical {
                    let snapped_x = snap_x(x);
                    if let Some(PathSegment::MoveTo(lx, _) | PathSegment::LineTo(lx, _)) =
                        result.segments.last_mut()
                    {
                        *lx = snapped_x;
                    }
                    result.segments.push(PathSegment::LineTo(snapped_x, y));
                    prev_x = snapped_x;
                    prev_y = y;
                } else {
                    result.segments.push(PathSegment::LineTo(x, y));
                    prev_x = x;
                    prev_y = y;
                }
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                result.segments.push(PathSegment::CurveTo {
                    x1,
                    y1,
                    x2,
                    y2,
                    x3,
                    y3,
                });
                prev_x = x3;
                prev_y = y3;
            }
            PathSegment::ClosePath => {
                result.segments.push(PathSegment::ClosePath);
            }
        }
    }
    result
}

/// Process a single display list element into a pixmap using the given render context.
///
/// This unified function handles both band rendering (scale=1.0) and viewport
/// rendering (arbitrary scale). Band rendering is viewport rendering with
/// `scale_x = scale_y = 1.0`.
fn render_element(
    pixmap: &mut Pixmap,
    band_state: &mut BandState,
    element: &DisplayElement,
    ctx: &RenderContext<'_>,
) {
    // Lines stroked side by side are a run only with nothing between.
    if !matches!(element, DisplayElement::Stroke { .. }) {
        band_state.stroke_run.end();
    }
    // The first paint through a clip that lies over its neighbours is
    // what the neighbours' colour has to be carried across for.
    match element {
        DisplayElement::InitClip | DisplayElement::ErasePage => {
            band_state.clip_meetings.waiting.clear()
        }
        // These paint nothing, or (a layer) only by their children.
        DisplayElement::Clip { .. }
        | DisplayElement::Text { .. }
        | DisplayElement::TextRun { .. }
        | DisplayElement::OcgGroup { .. } => {}
        _ => {
            for key in std::mem::take(&mut band_state.clip_meetings.waiting) {
                if let Some(pixels) = band_state.clip_meetings.pixels.remove(&key) {
                    band_state.clip_meetings.carried.insert(key);
                    carry_across_met_edges(pixmap, band_state, &pixels);
                }
            }
        }
    }
    match element {
        DisplayElement::Fill { path, params } => {
            // Subpaths that enclose no area are drawn as lines; the rest
            // of the path is filled as it would have been.
            if let Some((split, stroke)) = zero_area_lines(path, params) {
                if !split.rest.segments.is_empty() {
                    let rest = DisplayElement::Fill {
                        path: split.rest,
                        params: params.clone(),
                    };
                    render_element(pixmap, band_state, &rest, ctx);
                }
                let lines = DisplayElement::Stroke {
                    path: split.lines,
                    params: stroke,
                };
                render_element(pixmap, band_state, &lines, ctx);
                return;
            }
            // DeviceGray with overprint behaves as a K-only process paint —
            // promote it to DeviceCMYK (0, 0, 0, 1-gray) with painted_channels
            // set to CMYK_K so it flows through the overprint subset path,
            // preserving backdrop CMY plates and the spot-derived visual
            // instead of knocking the pixmap out with plain RGB gray.
            let mut promoted_fill: Option<FillParams> = None;
            let params = maybe_promote_gray_fill(params, &mut promoted_fill);
            let transfer = paint_transfer(
                &params.transfer,
                params.alpha,
                params.blend_mode,
                ctx.transfer_suppressed,
            );
            // Use the overprint compositing path whenever the fill needs
            // per-channel CMYK rendering. Five cases trigger it:
            //   1. Subset painted_channels (Separation /Magenta, DeviceN, etc.)
            //      — only the named channels touch the buffer; the rest are
            //      preserved from the backdrop.
            //   2. DeviceCMYK + OPM 1 — zero-valued components don't paint, so
            //      a per-pixel filter is required.
            //   3. Custom spot (painted_channels=0, non-CMYK, with native_cmyk)
            //      under overprint — process plates must be preserved; the
            //      spot's alt-CMYK only contributes multiplicatively to RGB.
            //   4. DeviceCMYK + overprint (any OPM) with CMYK_ALL — the per-
            //      pixel path lets us recognise a "no-op" overprint (src CMYK
            //      == backdrop CMYK) and leave the pixmap untouched, which
            //      preserves any spot-derived colour already visible there.
            //   5. (Combinations of the above.)
            // Only fires for Normal blend; non-Normal blend modes handle zero
            // values through their blend math, not through overprint filtering.
            // Includes text glyphs: when overprint is meaningful (the test
            // suite's GWG 1.0 swatches f/a use Separation /Magenta + glyphs),
            // correctness wins over the slight AA difference vs tiny-skia.
            let painted = params.painted_channels;
            let subset_channels = painted != 0 && painted != stet_graphics::device::CMYK_ALL;
            let opm1_cmyk = params.is_device_cmyk && params.overprint_mode == 1;
            // Real Separation/DeviceN custom spots set `process_cmyk` (even pure
            // spots set it to `(0, 0, 0, 0)`); ICCBased RGB routed through the
            // proofing chain has `native_cmyk` populated but leaves
            // `process_cmyk == None`. Per PDF 1.7 §11.7.4.5 a non-process source
            // colour space (CalGray/CalRGB/Lab/ICCBased) must paint as if /OP
            // were false — gating on `process_cmyk.is_some()` keeps ICCBased RGB
            // out of the overprint path so GWG 13.3 (ICC RGB X over CMYK BG)
            // knocks out instead of preserving the backdrop's CMYK plates.
            let custom_spot = painted == 0
                && !params.is_device_cmyk
                && params.color.native_cmyk.is_some()
                && params.color.process_cmyk.is_some();
            // A "near-K-only" DeviceCMYK paint under OPM 0 — e.g. `0 0 0 0.5 k`
            // — matches the Black-component plate of a DeviceN [Black, spot]
            // backdrop exactly. Routing it through the per-pixel path lets the
            // no-op-delta skip preserve the spot-derived colour instead of
            // wiping it with plain grey (GWG 3.0 "50% K over spot").
            let is_k_only_cmyk =
                params.is_device_cmyk && params.overprint_mode == 0 && is_k_only_src(&params.color);
            let needs_overprint = params.overprint
                && band_state.cmyk_buffer.is_some()
                && params.blend_mode == 0
                && (subset_channels || opm1_cmyk || custom_spot || is_k_only_cmyk);

            if needs_overprint {
                let mut cmyk_buf = band_state.cmyk_buffer.take().unwrap();
                let (mut op_bg, mut op_touched) = band_state.take_op_buffers(ctx.out_w, ctx.out_h);
                let spot_mask = band_state.take_spot_mask(ctx.out_w, ctx.out_h);
                render_overprint_fill(
                    pixmap,
                    &mut cmyk_buf,
                    &mut op_bg,
                    &mut op_touched,
                    &spot_mask,
                    band_state,
                    path,
                    params,
                    ctx.vp_x,
                    ctx.vp_y,
                    ctx.scale_x,
                    ctx.scale_y,
                    ctx.out_w,
                    ctx.out_h,
                    ctx.icc,
                    ctx.no_aa,
                    transfer,
                );
                band_state.cmyk_buffer = Some(cmyk_buf);
                band_state.restore_op_buffers(op_bg, op_touched);
                band_state.restore_spot_mask(spot_mask);
            } else {
                let Some(skia_path) = build_skia_path(path) else {
                    return;
                };
                // Worked out against the backdrop, so before the fill paints.
                let cmyk_composite = if transfer.is_none() {
                    cmyk_composite_pixels(pixmap, band_state, path, params, ctx)
                } else {
                    None
                };
                let mut temp_mask = None;
                let Some(mask_ref) = resolve_clip_mask(
                    &band_state.clip_region,
                    &mut temp_mask,
                    ctx.out_w,
                    ctx.out_h,
                ) else {
                    return;
                };
                let paint = to_paint_alpha(
                    &transfer_color(&params.color, transfer),
                    params.alpha,
                    params.blend_mode,
                    ctx.no_aa,
                );
                let transform = ctx.transform(&params.ctm);

                let fill_rule = to_fill_rule(&params.fill_rule);
                pixmap.fill_path(&skia_path, &paint, fill_rule, transform, mask_ref);

                // Update CMYK tracking buffer for non-overprint fills
                if band_state.cmyk_buffer.is_some() {
                    let mut cmyk_buf = band_state.cmyk_buffer.take().unwrap();
                    let mut spot_mask = band_state.take_spot_mask(ctx.out_w, ctx.out_h);
                    update_cmyk_buffer_for_fill(
                        &mut cmyk_buf,
                        &mut spot_mask,
                        path,
                        params,
                        ctx.vp_x,
                        ctx.vp_y,
                        ctx.scale_x,
                        ctx.scale_y,
                        ctx.out_w,
                        ctx.out_h,
                        &band_state.clip_region,
                        ctx.no_aa,
                        ctx.icc,
                    );
                    band_state.cmyk_buffer = Some(cmyk_buf);
                    band_state.restore_spot_mask(spot_mask);
                }
                if let Some(pixels) = cmyk_composite {
                    apply_cmyk_composite(pixmap, band_state, &pixels);
                }
            }
        }
        DisplayElement::Stroke { path, params } => {
            let mut promoted_stroke: Option<StrokeParams> = None;
            let params = maybe_promote_gray_stroke(params, &mut promoted_stroke);
            let transfer = paint_transfer(
                &params.transfer,
                params.alpha,
                params.blend_mode,
                ctx.transfer_suppressed,
            );
            let transform = ctx.transform(&params.ctm);
            // Build stroke using the composited transform so hairline width
            // calculations account for the actual output resolution.
            let vp_ctm = Matrix {
                a: transform.sx as f64,
                b: transform.ky as f64,
                c: transform.kx as f64,
                d: transform.sy as f64,
                tx: 0.0,
                ty: 0.0,
            };
            let vp_params = StrokeParams {
                ctm: vp_ctm,
                ..params.clone()
            };
            let stroke = build_stroke(&vp_params, ctx.effective_dpi);

            // Apply stroke adjustment — snap in output device space
            let adjusted;
            let draw_path = if params.stroke_adjust
                && stroke.width <= 2.0
                && ctm_is_device_space(&params.ctm)
            {
                adjusted = stroke_adjust_path_viewport(
                    path,
                    stroke.width as f64,
                    ctx.scale_x as f64,
                    ctx.scale_y as f64,
                    ctx.vp_x as f64,
                    ctx.vp_y as f64,
                );
                &adjusted
            } else {
                path
            };

            // Mirror the Fill gating: per-channel CMYK rendering kicks in for
            // subset painted_channels (Separation /Magenta, DeviceN, etc.), for
            // DeviceCMYK + OPM 1 (zero-valued source components don't paint),
            // or for a custom spot (painted=0, non-CMYK) under overprint — so
            // the spot applies multiplicatively to RGB without disturbing the
            // process plates. GWG 1.0 swatch a/b/f/g need this for the magenta
            // X stroke that overlays the same path the fill already drew.
            let painted = params.painted_channels;
            let subset_channels = painted != 0 && painted != stet_graphics::device::CMYK_ALL;
            let opm1_cmyk = params.is_device_cmyk && params.overprint_mode == 1;
            // Mirror the Fill custom-spot gate: ICCBased RGB (proofing-chain
            // `native_cmyk`, no `process_cmyk`) must not reach the overprint
            // path. PDF 1.7 §11.7.4.5: non-process source spaces paint as if
            // /OP were false.
            let custom_spot = painted == 0
                && !params.is_device_cmyk
                && params.color.native_cmyk.is_some()
                && params.color.process_cmyk.is_some();
            let is_k_only_cmyk =
                params.is_device_cmyk && params.overprint_mode == 0 && is_k_only_src(&params.color);
            let needs_overprint = params.overprint
                && band_state.cmyk_buffer.is_some()
                && params.blend_mode == 0
                && (subset_channels || opm1_cmyk || custom_spot || is_k_only_cmyk);

            let Some(skia_path) = build_skia_path(draw_path) else {
                return;
            };
            let mut temp_mask = None;
            let Some(mask_ref) = resolve_clip_mask(
                &band_state.clip_region,
                &mut temp_mask,
                ctx.out_w,
                ctx.out_h,
            ) else {
                return;
            };

            if needs_overprint {
                band_state.stroke_run.end();
                // Convert the stroke outline to a fill path and route it
                // through the same per-channel CMYK compositing logic the
                // fill path uses, so the post-overprint result lands in the
                // pixmap (not the raw source colour).
                let mut cmyk_buf = band_state.cmyk_buffer.take().unwrap();
                let (mut op_bg, mut op_touched) = band_state.take_op_buffers(ctx.out_w, ctx.out_h);
                let spot_mask = band_state.take_spot_mask(ctx.out_w, ctx.out_h);
                render_overprint_stroke(
                    pixmap,
                    &mut cmyk_buf,
                    &mut op_bg,
                    &mut op_touched,
                    &spot_mask,
                    band_state,
                    &skia_path,
                    &stroke,
                    transform,
                    params,
                    ctx.out_w,
                    ctx.out_h,
                    ctx.icc,
                    ctx.no_aa,
                    transfer,
                );
                band_state.cmyk_buffer = Some(cmyk_buf);
                band_state.restore_op_buffers(op_bg, op_touched);
                band_state.restore_spot_mask(spot_mask);
            } else {
                let paint = to_paint_alpha(
                    &transfer_color(&params.color, transfer),
                    params.alpha,
                    params.blend_mode,
                    ctx.no_aa,
                );
                // One of a run of lines side by side is painted with the
                // run; any other line, and the first of a run, as itself.
                let plain = !ctx.no_aa && params.alpha >= 1.0 && params.blend_mode == 0;
                let in_run = plain
                    .then(|| {
                        let color = transfer_color(&params.color, transfer);
                        RunStroke::of(draw_path, &stroke, transform, &color)
                    })
                    .flatten();
                if !band_state
                    .stroke_run
                    .paint(pixmap, in_run, &paint, mask_ref)
                {
                    pixmap.stroke_path(&skia_path, &paint, &stroke, transform, mask_ref);
                }

                if band_state.cmyk_buffer.is_some() {
                    let mut cmyk_buf = band_state.cmyk_buffer.take().unwrap();
                    let mut spot_mask = band_state.take_spot_mask(ctx.out_w, ctx.out_h);
                    update_cmyk_buffer_for_stroke(
                        &mut cmyk_buf,
                        &mut spot_mask,
                        draw_path,
                        params,
                        &stroke,
                        transform,
                        ctx.out_w,
                        ctx.out_h,
                        &band_state.clip_region,
                        ctx.no_aa,
                        ctx.icc,
                    );
                    band_state.cmyk_buffer = Some(cmyk_buf);
                    band_state.restore_spot_mask(spot_mask);
                }
            }
        }
        DisplayElement::Clip { path, params } => {
            clip_path_unified(band_state, path, params, ctx);
        }
        DisplayElement::InitClip => {
            if let Some(ClipRegion::Mask(mask)) = band_state.clip_region.take() {
                band_state.recycle_mask(mask);
            }
            band_state.clip_region = None;
        }
        DisplayElement::ErasePage => {
            pixmap.fill(Color::TRANSPARENT);
            if let Some(ClipRegion::Mask(mask)) = band_state.clip_region.take() {
                band_state.recycle_mask(mask);
            }
            band_state.clip_region = None;
        }
        DisplayElement::Image {
            sample_data,
            params,
        } => {
            let iw = params.width;
            let ih = params.height;
            if iw == 0 || ih == 0 {
                return;
            }
            let needs_overprint = params.overprint
                && band_state.cmyk_buffer.is_some()
                && image_supports_overprint(&params.color_space);

            // An image kept as JPEG data has no samples until it is decoded,
            // which only the branches below that read them need: not a cached
            // image with no CMYK buffer to update, drawn once per band.
            let needs_samples = needs_overprint
                || band_state.cmyk_buffer.is_some()
                || cached_image(ctx.preprocessed, ctx.elem_idx).is_none();
            let samples = if needs_samples {
                let Some(samples) = params.samples(sample_data) else {
                    return;
                };
                samples
            } else {
                std::borrow::Cow::Borrowed(&sample_data[..])
            };
            let sample_data: &[u8] = &samples;

            if needs_overprint {
                let mut cmyk_buf = band_state.cmyk_buffer.take().unwrap();
                let (mut op_bg, mut op_touched) = band_state.take_op_buffers(ctx.out_w, ctx.out_h);
                render_overprint_image(
                    pixmap,
                    &mut cmyk_buf,
                    &mut op_bg,
                    &mut op_touched,
                    band_state,
                    sample_data,
                    params,
                    ctx.vp_x,
                    ctx.vp_y,
                    ctx.scale_x,
                    ctx.scale_y,
                    ctx.out_w,
                    ctx.out_h,
                    ctx.icc,
                    paint_transfer(
                        &params.transfer,
                        params.alpha,
                        params.blend_mode,
                        ctx.transfer_suppressed,
                    ),
                );
                band_state.cmyk_buffer = Some(cmyk_buf);
                band_state.restore_op_buffers(op_bg, op_touched);
            } else if let Some(pp) = cached_image(ctx.preprocessed, ctx.elem_idx) {
                // Fast path: use pre-converted and prescaled image data.
                // Only the per-band translation differs; scale factors are cached.
                // The entries are prescaled for a context of scale 1, which
                // the banded renderer's are, group and soft-mask offscreens
                // included: they move the viewport and keep the scale.
                debug_assert!(ctx.scale_x == 1.0 && ctx.scale_y == 1.0);
                let Some(image_inv) = params.image_matrix.invert() else {
                    return;
                };
                let combined = params.ctm.concat(&image_inv);
                let raw_transform = ctx.transform(&combined);
                let transform = Transform::from_row(
                    pp.adj_sx,
                    pp.adj_ky,
                    pp.adj_kx,
                    pp.adj_sy,
                    raw_transform.tx,
                    raw_transform.ty,
                );

                let Some(img_pixmap) =
                    stet_tiny_skia::PixmapRef::from_bytes(&pp.data, pp.width, pp.height)
                else {
                    return;
                };
                #[allow(unused_assignments)]
                let mut temp_mask = None;
                let mask_ref = match &band_state.clip_region {
                    None => None,
                    Some(ClipRegion::Mask(m)) => Some(&m.mask),
                    Some(ClipRegion::Rect(rect, kept)) => {
                        if rect.is_empty() {
                            return;
                        } else if rect.is_full_page(ctx.out_w, ctx.out_h) {
                            None
                        } else if let Some(mask) = kept.get(*rect, ctx.out_w, ctx.out_h) {
                            mask
                        } else {
                            temp_mask = rect.make_mask(ctx.out_w, ctx.out_h);
                            temp_mask.as_ref()
                        }
                    }
                };
                let img_paint = stet_tiny_skia::PixmapPaint {
                    quality: pp.quality,
                    opacity: params.alpha as f32,
                    blend_mode: u8_to_blend_mode(params.blend_mode),
                };
                pixmap.draw_pixmap(0, 0, img_pixmap, &img_paint, transform, mask_ref);

                // Update CMYK tracking buffer for non-overprint images on the
                // fast path. Reading from the post-draw pixmap means the same
                // helper handles native-CMYK and non-CMYK source images, even
                // though `pp.data` is prescaled and we no longer have a
                // matching native RGBA buffer.
                if let Some(ref mut cmyk_buf) = band_state.cmyk_buffer {
                    update_cmyk_buffer_for_image(
                        cmyk_buf,
                        sample_data,
                        pixmap.data(),
                        params,
                        ctx.vp_x,
                        ctx.vp_y,
                        ctx.scale_x,
                        ctx.scale_y,
                        ctx.out_w,
                        ctx.out_h,
                        &band_state.clip_region,
                        ctx.icc,
                    );
                }
            } else {
                let Some(image_inv) = params.image_matrix.invert() else {
                    return;
                };
                let combined = params.ctm.concat(&image_inv);
                let raw_transform = enforce_min_image_size(ctx.transform(&combined), iw, ih);

                // Use pre-converted RGBA from image cache when available.
                // Without it, an image drawn small is converted and
                // prescaled in one pass, never held at full size.
                let cached = cached_image(ctx.image_cache, ctx.elem_idx);
                // Only the part of the image that falls on this surface
                // is converted and resampled: a band of a viewport is a
                // strip of the page, and an image crosses many bands.
                let drawn = Drawn::Onto {
                    width: ctx.out_w,
                    height: ctx.out_h,
                };
                let transfer = paint_transfer(
                    &params.transfer,
                    params.alpha,
                    params.blend_mode,
                    ctx.transfer_suppressed,
                );
                let streamed = if cached.is_none() {
                    convert_prescaled(
                        sample_data,
                        params,
                        ctx.icc,
                        ctx.opm_zero_transparent,
                        transfer,
                        raw_transform,
                        drawn,
                    )
                } else {
                    None
                };
                let owned_rgba;
                let prescaled;
                let (img_data, img_w, img_h, transform) = if let Some((data, w, h, t)) = &streamed {
                    (data.as_slice(), *w, *h, *t)
                } else {
                    let rgba_data: &[u8] = match cached {
                        Some(cached) => cached,
                        None => {
                            owned_rgba = image_part_to_rgba(
                                sample_data,
                                params,
                                ctx.icc,
                                ctx.opm_zero_transparent,
                                transfer,
                                &prescale_source_part(
                                    iw,
                                    ih,
                                    raw_transform,
                                    params.interpolate,
                                    drawn,
                                ),
                            );
                            &owned_rgba
                        }
                    };
                    let expected = (iw * ih * 4) as usize;
                    if rgba_data.len() < expected {
                        return;
                    }
                    // Pre-scale images that are being downscaled. Even
                    // non-interpolated images need proper area averaging when
                    // shrinking — "no interpolation" means don't smooth when
                    // *upscaling*, but downscaling without averaging produces
                    // aliased garbage.
                    prescaled = prescale_image_part(
                        rgba_data,
                        iw,
                        ih,
                        raw_transform,
                        params.interpolate,
                        drawn,
                    );
                    match &prescaled {
                        Some((data, w, h, t)) => (data.as_slice(), *w, *h, *t),
                        None => (rgba_data, iw, ih, raw_transform),
                    }
                };

                let Some(img_pixmap) =
                    stet_tiny_skia::PixmapRef::from_bytes(img_data, img_w, img_h)
                else {
                    return;
                };
                #[allow(unused_assignments)]
                let mut temp_mask = None;
                let mask_ref = match &band_state.clip_region {
                    None => None,
                    Some(ClipRegion::Mask(m)) => Some(&m.mask),
                    Some(ClipRegion::Rect(rect, kept)) => {
                        if rect.is_empty() {
                            return;
                        } else if rect.is_full_page(ctx.out_w, ctx.out_h) {
                            None
                        } else if let Some(mask) = kept.get(*rect, ctx.out_w, ctx.out_h) {
                            mask
                        } else {
                            temp_mask = rect.make_mask(ctx.out_w, ctx.out_h);
                            temp_mask.as_ref()
                        }
                    }
                };
                let img_paint = stet_tiny_skia::PixmapPaint {
                    quality: image_filter_quality(transform, params.interpolate),
                    opacity: params.alpha as f32,
                    blend_mode: u8_to_blend_mode(params.blend_mode),
                };
                pixmap.draw_pixmap(0, 0, img_pixmap, &img_paint, transform, mask_ref);

                // Update CMYK tracking buffer for non-overprint images. Sample
                // the now-composited pixmap so non-CMYK source images can be
                // reverse-converted to CMYK via the system profile.
                if let Some(ref mut cmyk_buf) = band_state.cmyk_buffer {
                    update_cmyk_buffer_for_image(
                        cmyk_buf,
                        sample_data,
                        pixmap.data(),
                        params,
                        ctx.vp_x,
                        ctx.vp_y,
                        ctx.scale_x,
                        ctx.scale_y,
                        ctx.out_w,
                        ctx.out_h,
                        &band_state.clip_region,
                        ctx.icc,
                    );
                }
            }
        }
        DisplayElement::AxialShading { params } => {
            let mut temp_mask = None;
            let Some(mask_ref) = resolve_clip_mask(
                &band_state.clip_region,
                &mut temp_mask,
                ctx.out_w,
                ctx.out_h,
            ) else {
                return;
            };
            render_axial_shading(
                pixmap,
                params,
                ctx.vp_x,
                ctx.vp_y,
                ctx.scale_x,
                ctx.scale_y,
                mask_ref,
                ctx.no_aa,
                band_state.cmyk_buffer.as_deref_mut(),
                ctx.icc,
                paint_transfer(
                    &params.transfer,
                    params.alpha,
                    params.blend_mode,
                    ctx.transfer_suppressed,
                ),
            );
        }
        DisplayElement::RadialShading { params } => {
            let mut temp_mask = None;
            let Some(mask_ref) = resolve_clip_mask(
                &band_state.clip_region,
                &mut temp_mask,
                ctx.out_w,
                ctx.out_h,
            ) else {
                return;
            };
            render_radial_shading(
                pixmap,
                params,
                ctx.vp_x,
                ctx.vp_y,
                ctx.scale_x,
                ctx.scale_y,
                mask_ref,
                ctx.no_aa,
                band_state.cmyk_buffer.as_deref_mut(),
                ctx.icc,
                paint_transfer(
                    &params.transfer,
                    params.alpha,
                    params.blend_mode,
                    ctx.transfer_suppressed,
                ),
            );
        }
        DisplayElement::MeshShading { params } => {
            let mut temp_mask = None;
            let Some(mask_ref) = resolve_clip_mask(
                &band_state.clip_region,
                &mut temp_mask,
                ctx.out_w,
                ctx.out_h,
            ) else {
                return;
            };
            render_mesh_shading(
                pixmap,
                params,
                ctx.vp_x,
                ctx.vp_y,
                ctx.scale_x,
                ctx.scale_y,
                mask_ref,
                ctx.enclosing_clip,
                band_state.cmyk_buffer.as_deref_mut(),
                ctx.icc,
                paint_transfer(
                    &params.transfer,
                    params.alpha,
                    params.blend_mode,
                    ctx.transfer_suppressed,
                ),
                None,
                None,
                ctx.mesh_crowd(),
            );
        }
        DisplayElement::PatchShading { params } => {
            let mut temp_mask = None;
            let Some(mask_ref) = resolve_clip_mask(
                &band_state.clip_region,
                &mut temp_mask,
                ctx.out_w,
                ctx.out_h,
            ) else {
                return;
            };
            render_patch_shading(
                pixmap,
                params,
                ctx.vp_x,
                ctx.vp_y,
                ctx.scale_x,
                ctx.scale_y,
                mask_ref,
                ctx.enclosing_clip,
                band_state.cmyk_buffer.as_deref_mut(),
                ctx.icc,
                paint_transfer(
                    &params.transfer,
                    params.alpha,
                    params.blend_mode,
                    ctx.transfer_suppressed,
                ),
                ctx.mesh_crowd(),
            );
        }
        DisplayElement::PatternFill { params } => {
            render_pattern_fill(pixmap, band_state, params, ctx);
        }
        DisplayElement::Group { elements, params } => {
            render_group(pixmap, band_state, elements, params, ctx);
        }
        DisplayElement::SoftMasked {
            mask,
            content,
            params,
            mask_cache,
        } => {
            render_soft_masked(pixmap, band_state, mask, content, params, mask_cache, ctx);
        }
        DisplayElement::Text { .. } => {} // PDF-only, ignored by rasterizer
        DisplayElement::TextRun { .. } => {} // for text extraction; paints nothing
        DisplayElement::OcgGroup {
            elements,
            visibility,
        } => {
            // Visible groups render every child. OFF-by-default groups still
            // apply Clip/InitClip so the band's clip state stays in sync —
            // otherwise a transient clip from the previous group would leak
            // into the next visible one. Paint ops are skipped; that's what
            // "hidden layer" means.
            let visible = ctx.layer_set.evaluate(visibility);
            // The children find their images in the layer's own entries.
            let image_cache = cached_children(ctx.image_cache, ctx.elem_idx);
            let preprocessed = cached_children(ctx.preprocessed, ctx.elem_idx);
            for (idx, elem) in elements.elements().iter().enumerate() {
                if !visible
                    && !matches!(elem, DisplayElement::Clip { .. } | DisplayElement::InitClip)
                {
                    continue;
                }
                let elem_ctx = RenderContext {
                    image_cache,
                    preprocessed,
                    elem_idx: idx,
                    ..*ctx
                };
                render_element(pixmap, band_state, elem, &elem_ctx);
            }
        }
        _ => {}
    }
}

/// Whether a group's device-space bounding box, taken out to whole pixels,
/// lies wholly outside the output: the case in which
/// [`compute_group_crop`] has no region to give.
fn group_misses_output(bbox: &[f64; 4], ctx: &RenderContext<'_>) -> bool {
    let px_min = ((bbox[0] as f32 - ctx.vp_x) * ctx.scale_x).floor() as i32;
    let py_min = ((bbox[1] as f32 - ctx.vp_y) * ctx.scale_y).floor() as i32;
    let px_max = ((bbox[2] as f32 - ctx.vp_x) * ctx.scale_x).ceil() as i32;
    let py_max = ((bbox[3] as f32 - ctx.vp_y) * ctx.scale_y).ceil() as i32;
    px_min.max(0) >= px_max.min(ctx.out_w as i32) || py_min.max(0) >= py_max.min(ctx.out_h as i32)
}

/// Compute the cropped output-pixel region for a group's device-space bounding box.
///
/// Returns `(crop_x, crop_y, crop_w, crop_h)` in output pixels, or `None` if
/// the group is entirely outside the viewport or cropping isn't worthwhile.
fn compute_group_crop(bbox: &[f64; 4], ctx: &RenderContext<'_>) -> Option<(i32, i32, u32, u32)> {
    // Transform device-space bbox to output pixel coords
    let px_min = ((bbox[0] as f32 - ctx.vp_x) * ctx.scale_x).floor() as i32;
    let py_min = ((bbox[1] as f32 - ctx.vp_y) * ctx.scale_y).floor() as i32;
    let px_max = ((bbox[2] as f32 - ctx.vp_x) * ctx.scale_x).ceil() as i32;
    let py_max = ((bbox[3] as f32 - ctx.vp_y) * ctx.scale_y).ceil() as i32;

    // Clip to output bounds
    let x0 = px_min.max(0);
    let y0 = py_min.max(0);
    let x1 = px_max.min(ctx.out_w as i32);
    let y1 = py_max.min(ctx.out_h as i32);

    if x0 >= x1 || y0 >= y1 {
        return None;
    }

    let crop_w = (x1 - x0) as u32;
    let crop_h = (y1 - y0) as u32;

    // Only crop if it saves at least 25% of pixels
    let crop_pixels = crop_w as u64 * crop_h as u64;
    let full_pixels = ctx.out_w as u64 * ctx.out_h as u64;
    if crop_pixels * 4 >= full_pixels * 3 {
        return None;
    }

    Some((x0, y0, crop_w, crop_h))
}

/// Apply a separable PDF blend mode in DeviceCMYK using the spec's "effective"
/// inversion convention (PDF 1.7 §11.3.5.2): the inverse value `1−c` is used as
/// input to the RGB-style blend function, and the result is inverted back.
fn blend_cmyk_separable_channel(cb: f64, cs: f64, mode: u8) -> f64 {
    let cbi = 1.0 - cb;
    let csi = 1.0 - cs;
    let result_inv = match mode {
        1 => cbi * csi,             // Multiply
        2 => cbi + csi - cbi * csi, // Screen
        3 => {
            // Overlay(b, s) = HardLight(s, b)
            if cbi <= 0.5 {
                2.0 * cbi * csi
            } else {
                1.0 - 2.0 * (1.0 - cbi) * (1.0 - csi)
            }
        }
        4 => cbi.min(csi), // Darken
        5 => cbi.max(csi), // Lighten
        6 => {
            // ColorDodge
            if csi >= 1.0 {
                1.0
            } else {
                (cbi / (1.0 - csi)).min(1.0)
            }
        }
        7 => {
            // ColorBurn
            if csi <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cbi) / csi).min(1.0)
            }
        }
        8 => {
            // HardLight
            if csi <= 0.5 {
                2.0 * cbi * csi
            } else {
                1.0 - 2.0 * (1.0 - cbi) * (1.0 - csi)
            }
        }
        9 => {
            // SoftLight (Adobe formulation)
            let d = if cbi <= 0.25 {
                ((16.0 * cbi - 12.0) * cbi + 4.0) * cbi
            } else {
                cbi.sqrt()
            };
            if csi <= 0.5 {
                cbi - (1.0 - 2.0 * csi) * cbi * (1.0 - cbi)
            } else {
                cbi + (2.0 * csi - 1.0) * (d - cbi)
            }
        }
        10 => (cbi - csi).abs(),           // Difference
        11 => cbi + csi - 2.0 * cbi * csi, // Exclusion
        _ => csi,                          // Normal/fallback
    };
    1.0 - result_inv.clamp(0.0, 1.0)
}

/// Apply a non-separable HSL-style PDF blend mode (Hue, Saturation, Color,
/// Luminosity) in DeviceCMYK. Per the spec, the inverted CMY components are
/// treated as "effective RGB" and the standard non-separable formulas are
/// applied; the K channel is taken from the source (it acts as the source's
/// luminosity contribution for the purposes of the blend).
fn blend_cmyk_nonseparable(cb: [f64; 4], cs: [f64; 4], mode: u8) -> [f64; 4] {
    fn lum(c: [f64; 3]) -> f64 {
        0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
    }
    fn clip_color(mut c: [f64; 3]) -> [f64; 3] {
        let l = lum(c);
        let n = c[0].min(c[1]).min(c[2]);
        let x = c[0].max(c[1]).max(c[2]);
        if n < 0.0 {
            for ci in c.iter_mut() {
                *ci = l + (*ci - l) * l / (l - n);
            }
        }
        if x > 1.0 {
            for ci in c.iter_mut() {
                *ci = l + (*ci - l) * (1.0 - l) / (x - l);
            }
        }
        c
    }
    fn set_lum(c: [f64; 3], l: f64) -> [f64; 3] {
        let d = l - lum(c);
        clip_color([c[0] + d, c[1] + d, c[2] + d])
    }
    fn sat(c: [f64; 3]) -> f64 {
        c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
    }
    fn set_sat(c: [f64; 3], s: f64) -> [f64; 3] {
        // Index components by rank: min, mid, max.
        let mut idx = [0usize, 1, 2];
        idx.sort_by(|a, b| {
            c[*a]
                .partial_cmp(&c[*b])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let (i_min, i_mid, i_max) = (idx[0], idx[1], idx[2]);
        let mut out = c;
        if c[i_max] > c[i_min] {
            out[i_mid] = (c[i_mid] - c[i_min]) * s / (c[i_max] - c[i_min]);
            out[i_max] = s;
        } else {
            out[i_mid] = 0.0;
            out[i_max] = 0.0;
        }
        out[i_min] = 0.0;
        out
    }

    let cb_rgb = [1.0 - cb[0], 1.0 - cb[1], 1.0 - cb[2]];
    let cs_rgb = [1.0 - cs[0], 1.0 - cs[1], 1.0 - cs[2]];
    let result_rgb = match mode {
        12 => set_lum(set_sat(cs_rgb, sat(cb_rgb)), lum(cb_rgb)), // Hue
        13 => set_lum(set_sat(cb_rgb, sat(cs_rgb)), lum(cb_rgb)), // Saturation
        14 => set_lum(cs_rgb, lum(cb_rgb)),                       // Color
        15 => set_lum(cb_rgb, lum(cs_rgb)),                       // Luminosity
        _ => cs_rgb,
    };
    // Hue/Saturation/Color preserve the backdrop's luminosity, which in CMYK
    // is carried primarily by the K channel. Luminosity transfers the source's
    // luminosity, so it takes K from the source.
    let result_k = if mode == 15 { cs[3] } else { cb[3] };
    [
        (1.0 - result_rgb[0]).clamp(0.0, 1.0),
        (1.0 - result_rgb[1]).clamp(0.0, 1.0),
        (1.0 - result_rgb[2]).clamp(0.0, 1.0),
        result_k,
    ]
}

/// Render a transparency group into a pixmap.
/// Device-space axis-aligned bbox of a path, computed from its segment
/// endpoints and curve control points. Returned as (x0, y0, x1, y1) with
/// x0 ≤ x1, y0 ≤ y1. Returns `None` for an empty path.
fn ps_path_bbox(path: &PsPath) -> Option<(f64, f64, f64, f64)> {
    let mut it = path.segments.iter().filter_map(|seg| match *seg {
        PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => Some(vec![(x, y)]),
        PathSegment::CurveTo {
            x1,
            y1,
            x2,
            y2,
            x3,
            y3,
        } => Some(vec![(x1, y1), (x2, y2), (x3, y3)]),
        PathSegment::ClosePath => None,
    });
    let first = it.next()?.into_iter().next()?;
    let (mut x0, mut y0) = first;
    let (mut x1, mut y1) = first;
    for seg_points in std::iter::once(vec![first]).chain(it) {
        for (x, y) in seg_points {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    }
    Some((x0, y0, x1, y1))
}

/// True when rectangle `inner` fits inside `outer` with `tolerance` slack
/// (positive tolerance = inner may protrude by up to `tolerance` units).
fn bbox_contains(outer: (f64, f64, f64, f64), inner: (f64, f64, f64, f64), tolerance: f64) -> bool {
    inner.0 >= outer.0 - tolerance
        && inner.1 >= outer.1 - tolerance
        && inner.2 <= outer.2 + tolerance
        && inner.3 <= outer.3 + tolerance
}

/// Detect the GWG "reference-under-test" authoring pattern: a parent Fill
/// that will be fully covered by the first Fill of a following isolated
/// transparency group. When detected, the parent's Fill can be skipped —
/// its AA edges otherwise bleed into the dest under the group's partial-
/// alpha source during composite-back, producing a visible outline where
/// Acrobat shows none (see GWG 16.2 Opacity(0%) analysis in
/// `project_icc_profile_stability.md`).
///
/// Returns indices in `elements` that should be skipped. Safety conditions:
///   1. Parent fill is fully opaque, Normal blend.
///   2. Next paint (ignoring Clip/InitClip) is an isolated, alpha-1,
///      Normal-blend Group whose first paint is a Fill with matching
///      path (within tolerance) and the same opacity/blend conditions.
///   3. The group's declared bbox fully contains the parent path's bbox
///      — i.e. the form's own BBox clip won't carve the fill away.
///   4. Every Clip element between the parent fill and the group, and
///      every Clip between the group's start and its first fill, has a
///      bbox that also fully contains the parent path — so no additional
///      clip can cut the group's first fill to a subset of the parent's
///      extent.
///   5. PDF's isolated transparency semantics guarantee that once the
///      first fill establishes alpha=1 at the parent-path pixels, later
///      Normal-blend paints can only add colour there; alpha can't
///      decrease. So nothing in the group's tail can re-expose backdrop,
///      even without auditing those elements explicitly.
fn compute_obscured_fill_skips(elements: &DisplayList) -> Vec<usize> {
    let mut skips = Vec::new();
    let els = elements.elements();
    for i in 0..els.len() {
        let DisplayElement::Fill {
            path: parent_path,
            params: parent_params,
        } = &els[i]
        else {
            continue;
        };
        if (parent_params.alpha - 1.0).abs() > 1e-6 || parent_params.blend_mode != 0 {
            continue;
        }
        let Some(parent_bbox) = ps_path_bbox(parent_path) else {
            continue;
        };
        // Walk forward past Clip/InitClip between parent fill and the
        // group. Each such clip must contain the parent's extent; any
        // other element type ends the scan.
        let mut j = i + 1;
        let mut clips_ok = true;
        while j < els.len() {
            match &els[j] {
                // Paints nothing; must not decide whether the skip applies.
                DisplayElement::InitClip | DisplayElement::TextRun { .. } => {}
                DisplayElement::Clip {
                    path: clip_path, ..
                } => match ps_path_bbox(clip_path) {
                    Some(cb) if bbox_contains(cb, parent_bbox, 0.5) => {}
                    _ => {
                        clips_ok = false;
                        break;
                    }
                },
                _ => break,
            }
            j += 1;
        }
        if !clips_ok {
            continue;
        }
        let Some(DisplayElement::Group {
            elements: group_elements,
            params: group_params,
        }) = els.get(j)
        else {
            continue;
        };
        if !group_params.isolated
            || (group_params.alpha - 1.0).abs() > 1e-6
            || group_params.blend_mode != 0
        {
            continue;
        }
        // The form's declared BBox acts as a clip inside the group; the
        // parent's fill must fit inside it or the group's output will be
        // carved away where we'd rely on coverage.
        let group_bbox = (
            group_params.bbox[0],
            group_params.bbox[1],
            group_params.bbox[2],
            group_params.bbox[3],
        );
        if !bbox_contains(group_bbox, parent_bbox, 0.5) {
            continue;
        }
        // Walk past Clip/InitClip inside the group to its first paint,
        // requiring each clip to contain the parent's extent.
        let inner_els = group_elements.elements();
        let mut k = 0;
        let mut inner_clips_ok = true;
        while k < inner_els.len() {
            match &inner_els[k] {
                DisplayElement::InitClip | DisplayElement::TextRun { .. } => {}
                DisplayElement::Clip {
                    path: clip_path, ..
                } => match ps_path_bbox(clip_path) {
                    Some(cb) if bbox_contains(cb, parent_bbox, 0.5) => {}
                    _ => {
                        inner_clips_ok = false;
                        break;
                    }
                },
                _ => break,
            }
            k += 1;
        }
        if !inner_clips_ok {
            continue;
        }
        let Some(DisplayElement::Fill {
            path: group_path,
            params: group_fill_params,
        }) = inner_els.get(k)
        else {
            continue;
        };
        if (group_fill_params.alpha - 1.0).abs() > 1e-6 || group_fill_params.blend_mode != 0 {
            continue;
        }
        if paths_approximately_equal(parent_path, group_path, 0.5) {
            skips.push(i);
        }
    }
    skips
}

/// True when two device-space paths have the same segment sequence and
/// matching endpoints within `tolerance` device pixels per coordinate.
/// Used by `compute_obscured_fill_skips` to recognise PDF-authored patterns
/// where the same logical X path is emitted twice with sub-unit rounding
/// differences (GWG test suite authoring style from InDesign CS6).
fn paths_approximately_equal(a: &PsPath, b: &PsPath, tolerance: f64) -> bool {
    if a.segments.len() != b.segments.len() {
        return false;
    }
    for (sa, sb) in a.segments.iter().zip(b.segments.iter()) {
        let close_pair = |(x1, y1): (f64, f64), (x2, y2): (f64, f64)| -> bool {
            (x1 - x2).abs() <= tolerance && (y1 - y2).abs() <= tolerance
        };
        match (sa, sb) {
            (PathSegment::MoveTo(x1, y1), PathSegment::MoveTo(x2, y2)) => {
                if !close_pair((*x1, *y1), (*x2, *y2)) {
                    return false;
                }
            }
            (PathSegment::LineTo(x1, y1), PathSegment::LineTo(x2, y2)) => {
                if !close_pair((*x1, *y1), (*x2, *y2)) {
                    return false;
                }
            }
            (
                PathSegment::CurveTo {
                    x1: ax1,
                    y1: ay1,
                    x2: ax2,
                    y2: ay2,
                    x3: ax3,
                    y3: ay3,
                },
                PathSegment::CurveTo {
                    x1: bx1,
                    y1: by1,
                    x2: bx2,
                    y2: by2,
                    x3: bx3,
                    y3: by3,
                },
            ) => {
                if !close_pair((*ax1, *ay1), (*bx1, *by1))
                    || !close_pair((*ax2, *ay2), (*bx2, *by2))
                    || !close_pair((*ax3, *ay3), (*bx3, *by3))
                {
                    return false;
                }
            }
            (PathSegment::ClosePath, PathSegment::ClosePath) => {}
            _ => return false,
        }
    }
    true
}

/// Whether anything in `list` paints: a clip, a text run and a group or
/// soft mask holding only those do not.
fn list_paints(list: &DisplayList) -> bool {
    list.elements().iter().any(|element| match element {
        DisplayElement::Clip { .. } | DisplayElement::InitClip | DisplayElement::TextRun { .. } => {
            false
        }
        DisplayElement::Group { elements, .. } | DisplayElement::OcgGroup { elements, .. } => {
            list_paints(elements)
        }
        DisplayElement::SoftMasked { content, .. } => list_paints(content),
        _ => true,
    })
}

///
/// Creates an offscreen pixmap, renders the group's child elements into it,
/// then composites back onto the parent with the group's blend mode and alpha.
fn render_group(
    pixmap: &mut Pixmap,
    band_state: &mut BandState,
    elements: &DisplayList,
    params: &stet_graphics::display_list::GroupParams,
    ctx: &RenderContext<'_>,
) {
    // A group that does not reach this pixmap draws nothing in it. Bands
    // already pass over a page-level group by its bbox; this is the same
    // for a group inside another, which no band looks at by itself. Without
    // it the group was given an offscreen the size of the whole pixmap —
    // "no crop" — rendered into it and composited back, for every band of
    // the page it is not in.
    if group_misses_output(&params.bbox, ctx) {
        return;
    }
    // Nor does a group with nothing in it to paint. InDesign leaves groups
    // holding only a clip, each with a `/BBox` larger than the page: every
    // one was given an offscreen the size of the page and composited back.
    if !list_paints(elements) {
        return;
    }

    if params.knockout {
        render_knockout_group(pixmap, band_state, elements, params, ctx);
        return;
    }

    let crop = compute_group_crop(&params.bbox, ctx);

    let (eff_w, eff_h, crop_x, crop_y, eff_vp_x, eff_vp_y) = match crop {
        Some((cx, cy, cw, ch)) => (
            cw,
            ch,
            cx,
            cy,
            ctx.vp_x + cx as f32 / ctx.scale_x,
            ctx.vp_y + cy as f32 / ctx.scale_y,
        ),
        None => (ctx.out_w, ctx.out_h, 0, 0, ctx.vp_x, ctx.vp_y),
    };

    let Some(mut offscreen) = Pixmap::new(eff_w, eff_h) else {
        return;
    };

    // Decide upfront whether the composite-back will run in CMYK. The CMYK
    // path needs the parent backdrop pre-loaded into the offscreen so that
    // per-element painting accumulates in the right starting state. The
    // sRGB contribution-extraction path renders against an empty offscreen
    // for non-Normal BMs to avoid anti-aliased clip artifacts at the BBox
    // edges (the diff-against-backdrop logic mishandles partially-blended
    // edge pixels otherwise).
    use stet_graphics::display_list::GroupColorSpace;

    // Allocate a CMYK buffer for the group when:
    //   - it tracks overprint, OR
    //   - the parent already has one (CMYK context inheritance), OR
    //   - this group itself or one of its descendants declares an explicit
    //     `/CS DeviceCMYK`, meaning compositing within it needs CMYK math.
    let needs_group_cmyk = has_overprint_elements(elements)
        || band_state.cmyk_buffer.is_some()
        || params.color_space == GroupColorSpace::DeviceCMYK
        || has_cmyk_group(elements);

    // Decide whether to run the per-pixel CMYK composite-back. The default
    // (gated) rule restricts it to the cases the prior rendering session
    // explicitly validated. The `STET_FORCE_CMYK_COMPOSITE_BACK=1` env var
    // bypasses both gates and switches to the principled rule that the rest
    // of this plan will adopt — useful for A/B-comparing the broader fix
    // before flipping the default in Step 9.
    let force_cmyk_compose =
        std::env::var_os("STET_FORCE_CMYK_COMPOSITE_BACK").as_deref() == Some("1".as_ref());
    // The knockout group's coverage pass disables CMYK composite-back so the
    // painter falls through to the simple sRGB draw_pixmap path. Without this,
    // a white-source painter (CMYK 0,0,0,0) would be skipped by the
    // composite-back's "source==backdrop" guard against the transparent
    // coverage backdrop, and pass 2 wouldn't capture the painter's coverage.
    //
    // The color pass widens the gate to all non-Normal blend modes so a
    // `/CS DeviceCMYK` knockout group's painters with separable blends like
    // Screen / ColorDodge / Overlay / SoftLight blend in CMYK math (matching
    // the spec) instead of in tiny-skia's sRGB blend.
    let plan_cmyk_compose = match ctx.knockout_painter_pass {
        KnockoutPainterPass::CoveragePass => false,
        KnockoutPainterPass::ColorPass => {
            !params.isolated
                && params.blend_mode != 0
                && needs_group_cmyk
                && band_state.cmyk_buffer.is_some()
                && group_content_is_native_cmyk(elements)
        }
        KnockoutPainterPass::None if force_cmyk_compose => {
            // Principled rule: non-isolated group with an inversion-sensitive
            // blend mode (Difference, Exclusion, Hue, Saturation, Color,
            // Luminosity) whose painters all supply native CMYK source colors.
            //
            // The blend-mode restriction is intentional: bm 10..=15 produce
            // visibly *wrong* results in sRGB (the GWG 16.0 transparency test
            // exists exactly to expose this), so CMYK math is unambiguously
            // correct there. The separable modes 1..=9 (Multiply, Screen, etc.)
            // are spec-defensible in either color space but look noticeably
            // different — most renderers blend them in sRGB, and PDFs authored
            // for that look "wrong" if we suddenly switch them to CMYK math.
            //
            // The painter-set restriction (no shadings, no non-CMYK content)
            // exists because the parallel CMYK buffer can only faithfully track
            // single-CMYK-value-per-pixel painters; gradients interpolate
            // differently in pixmap RGB vs buffer CMYK and the divergence makes
            // the composite-back read stale source values.
            !params.isolated
                && matches!(params.blend_mode, 10..=15)
                && needs_group_cmyk
                && band_state.cmyk_buffer.is_some()
                && group_content_is_native_cmyk(elements)
        }
        KnockoutPainterPass::None => {
            // Default rule: only the inversion-sensitive blend modes
            // (Difference, Exclusion, HSL non-separable) need CMYK math; the
            // separable modes 1..=9 are spec-defensible in either color space
            // and most sRGB-authored PDFs expect them to blend in sRGB.
            let inversion_sensitive = !params.isolated
                && matches!(params.blend_mode, 10..=15)
                && group_only_native_cmyk_fills(elements);
            // GWG 16.2 ("Transparency Basic Blend Modes — DeviceCMYK,
            // Isolated") nests non-isolated `/CS DeviceCMYK` painter sub-groups
            // inside an isolated `/CS DeviceCMYK` group, with the swatch's
            // blend mode applied at the inner Do. Per PDF spec §11.6.7 the
            // compositing for those inner groups must happen in DeviceCMYK,
            // not sRGB — otherwise their colored X-shape produces the wrong
            // color and fails to cover the painter-A black X. The explicit
            // `/CS DeviceCMYK` declaration plus the isolated parent are the
            // spec signal that the author wants CMYK-space compositing for
            // a fresh transparent backdrop. The `parent_group_isolated`
            // gate keeps the rule from firing for non-isolated parents like
            // 907 page 28's chart panels, where the existing sRGB
            // contribution-extraction path correctly preserves anti-aliased
            // gray strokes.
            //
            // GWG 16.1 ("Transparency Basic Blend Modes — ICCBasedRGB")
            // exercises the same DeviceCMYK page group but the parent is
            // *non-isolated*, so the `parent_group_isolated` gate refused
            // to fire and every separable blend swatch fell back to sRGB
            // blending (visible as the test's "X" markers). PDF/X
            // workflows already declare their target compositing space via
            // `/OutputIntents`, and the proofing chain in
            // `register_profile_with_n` flips `IccCache::proofing_enabled`
            // on once that's been honoured. Use that as the PDF/X-specific
            // signal for "blend in DeviceCMYK regardless of group
            // isolation"; non-proofing documents (907 p28 et al.) keep
            // the original `parent_group_isolated` requirement.
            let proofing_enabled = ctx.icc.is_some_and(|c| c.proofing_enabled());
            // Per PDF 1.7 §11.6.6, a transparency group with no `/CS` inherits
            // its color space from the enclosing group. When the parent has
            // already allocated a CMYK buffer (the only way `cmyk_buffer` is
            // `Some` on this band_state when we enter `render_group`), the
            // parent's effective compositing space is DeviceCMYK and an
            // `Inherited` child should join it. Without this, GWG 16.4 swatch
            // groups (no `/CS`) fell back to sRGB blending and the Multiply /
            // Color Burn blends produced visible X markers.
            let effective_cs_is_cmyk = params.color_space == GroupColorSpace::DeviceCMYK
                || (params.color_space == GroupColorSpace::Inherited
                    && band_state.cmyk_buffer.is_some());
            let cmyk_group_blend = !params.isolated
                && (ctx.parent_group_isolated || proofing_enabled)
                && params.blend_mode != 0
                && effective_cs_is_cmyk
                && needs_group_cmyk
                && band_state.cmyk_buffer.is_some()
                && group_content_is_native_cmyk(elements);
            inversion_sensitive || cmyk_group_blend
        }
    };
    // Non-isolated groups with non-Normal blend modes on the sRGB path
    // need a two-pass render: once against the backdrop (for correct
    // internal blending) and once against transparent (to extract the
    // group's shape/alpha for the proper source-contribution formula).
    let needs_alpha_extraction = !params.isolated
        && params.blend_mode != 0
        && !plan_cmyk_compose
        && !ctx.alpha_extraction_pass;
    let needs_backdrop_preload =
        !params.isolated && (params.blend_mode == 0 || plan_cmyk_compose || needs_alpha_extraction);
    let backdrop = if needs_backdrop_preload {
        let data = if crop.is_some() {
            copy_backdrop_crop(pixmap, crop_x, crop_y, eff_w, eff_h)
        } else {
            pixmap.data().to_vec()
        };
        offscreen.data_mut().copy_from_slice(&data);
        Some(data)
    } else {
        None
    };
    let group_cmyk = if needs_group_cmyk {
        let buf_size = eff_w as usize * eff_h as usize * 4;
        let mut buf = vec![0.0f32; buf_size];
        if let Some(ref parent_cmyk) = band_state.cmyk_buffer {
            let parent_stride = ctx.out_w as usize * 4;
            let group_stride = eff_w as usize * 4;
            for gy in 0..eff_h as usize {
                let py = crop_y as usize + gy;
                if py < ctx.out_h as usize {
                    let p_start = py * parent_stride + crop_x as usize * 4;
                    let g_start = gy * group_stride;
                    let copy_len = group_stride.min(parent_stride - crop_x as usize * 4);
                    buf[g_start..g_start + copy_len]
                        .copy_from_slice(&parent_cmyk[p_start..p_start + copy_len]);
                }
            }
        }
        Some(buf)
    } else {
        None
    };

    // Snapshot the pre-load CMYK so the composite-back can identify pixels
    // the group actually modified. Without a separate snapshot we'd have to
    // diff against the parent CMYK buffer, which would lose any in-place
    // updates to the parent across the group's lifetime.
    let backdrop_cmyk: Option<Vec<f32>> = if !params.isolated {
        group_cmyk.clone()
    } else {
        None
    };

    // The clip the group is put on the page through. Its children are told
    // of it, for those that have to meet its edge.
    let mut temp_mask = None;
    let mask_ref = match resolve_clip_mask(
        &band_state.clip_region,
        &mut temp_mask,
        ctx.out_w,
        ctx.out_h,
    ) {
        None => return, // empty clip → nothing visible
        Some(m) => m,
    };

    let mut group_band = BandState {
        clip_region: None,
        spare_mask: None,
        clip_mask_cache: HashMap::new(),
        clip_mask_seen: HashSet::new(),
        clip_meetings: ClipMeetings::default(),
        stroke_run: StrokeRun::default(),
        mask_pool: Vec::new(),
        cmyk_buffer: group_cmyk,
        op_bg_snapshot: None,
        op_touched: None,
        spot_mask: None,
    };

    let group_ctx = RenderContext {
        vp_x: eff_vp_x,
        vp_y: eff_vp_y,
        scale_x: ctx.scale_x,
        scale_y: ctx.scale_y,
        out_w: eff_w,
        out_h: eff_h,
        effective_dpi: ctx.effective_dpi,
        icc: ctx.icc,
        // The children find their images in the group's own entries.
        image_cache: cached_children(ctx.image_cache, ctx.elem_idx),
        preprocessed: cached_children(ctx.preprocessed, ctx.elem_idx),
        elem_idx: 0,
        no_aa: ctx.no_aa,
        opm_zero_transparent: ctx.opm_zero_transparent,
        knockout_painter_pass: ctx.knockout_painter_pass,
        // The children of this group see *this* group as their parent.
        parent_group_isolated: params.isolated,
        blending_cmyk: blends_in_cmyk(params.color_space, ctx.blending_cmyk),
        alpha_extraction_pass: ctx.alpha_extraction_pass,
        layer_set: ctx.layer_set,
        clip_neighbours: ctx.clip_neighbours,
        mesh_crowd: ctx.mesh_crowd,
        enclosing_clip: EnclosingClip::for_group(mask_ref, ctx.enclosing_clip, crop_x, crop_y),
        transfer_suppressed: group_suppresses_transfer(ctx.transfer_suppressed, params),
    };

    let skip_indices = compute_obscured_fill_skips(elements);
    for (idx, elem) in elements.elements().iter().enumerate() {
        if skip_indices.contains(&idx) {
            continue;
        }
        let elem_ctx = RenderContext {
            elem_idx: idx,
            ..group_ctx
        };
        render_element(&mut offscreen, &mut group_band, elem, &elem_ctx);
    }

    // Second pass: render against transparent to extract the group's
    // shape/alpha.  Only needed for the sRGB two-pass composite-back
    // path (non-isolated, non-Normal blend, no CMYK compose).
    let alpha_offscreen = if needs_alpha_extraction {
        let mut iso = Pixmap::new(eff_w, eff_h);
        if let Some(ref mut iso_pm) = iso {
            let mut iso_band = BandState {
                clip_region: None,
                spare_mask: None,
                clip_mask_cache: HashMap::new(),
                clip_mask_seen: HashSet::new(),
                clip_meetings: ClipMeetings::default(),
                stroke_run: StrokeRun::default(),
                mask_pool: Vec::new(),
                cmyk_buffer: None,
                op_bg_snapshot: None,
                op_touched: None,
                spot_mask: None,
            };
            let iso_ctx = RenderContext {
                parent_group_isolated: true,
                blending_cmyk: blends_in_cmyk(params.color_space, ctx.blending_cmyk),
                alpha_extraction_pass: true,
                ..group_ctx
            };
            for (idx, elem) in elements.elements().iter().enumerate() {
                let elem_ctx = RenderContext {
                    elem_idx: idx,
                    ..iso_ctx
                };
                render_element(iso_pm, &mut iso_band, elem, &elem_ctx);
            }
        }
        iso
    } else {
        None
    };

    // Coverage pass override: force opacity 1.0 + Normal blend so the
    // painter's shape reaches the coverage offscreen even when the
    // original alpha was 0 (Opacity 0% test) or the blend mode would
    // erase the source against the transparent coverage backdrop.
    let coverage_params;
    let effective_params: &stet_graphics::display_list::GroupParams =
        if ctx.knockout_painter_pass == KnockoutPainterPass::CoveragePass {
            coverage_params = stet_graphics::display_list::GroupParams {
                alpha: 1.0,
                blend_mode: 0,
                ..params.clone()
            };
            &coverage_params
        } else {
            params
        };

    let mut cmyk_compose_done = false;
    if let Some(backdrop) = &backdrop {
        // Non-isolated group. For the inversion-sensitive blend modes
        // (Difference, Exclusion) and the HSL non-separable modes (Hue,
        // Saturation, Color, Luminosity), tiny-skia's sRGB blend math gives
        // visibly wrong results for the GWG 16.0 transparency test, where
        // the source colors are chosen so that, in CMYK, the blend produces
        // the backdrop color exactly. Run the composite-back per pixel in
        // CMYK for those modes when the inner content is exclusively
        // native-CMYK fills (so the inner CMYK buffer faithfully represents
        // the source). The other separable modes (Multiply / Lighten /
        // Darken / etc.) and non-CMYK content stay on the existing sRGB
        // contribution-extraction path because their CMYK pipeline currently
        // depends on `interpolate_cmyk_from_stops`, which derives CMYK from
        // sRGB via the lossy `(1−r,1−g,1−b,0)` inverse for shadings/images
        // and would shift their colors. Lifting that restriction requires
        // computing exact CMYK from each shading/image's source color space
        // (e.g. running the DeviceN tint transform), which is a larger
        // change than this fix attempts.
        let inner_cmyk = group_band.cmyk_buffer.as_deref();
        let pre_cmyk = backdrop_cmyk.as_deref();
        if plan_cmyk_compose && let (Some(inner), Some(pre)) = (inner_cmyk, pre_cmyk) {
            composite_non_isolated_cmyk(
                pixmap,
                band_state.cmyk_buffer.as_deref_mut(),
                &offscreen,
                inner,
                pre,
                backdrop,
                effective_params,
                mask_ref,
                crop_x,
                crop_y,
                ctx.icc,
            );
            cmyk_compose_done = true;
        } else if let Some(ref alpha_os) = alpha_offscreen {
            composite_non_isolated_extracted(
                pixmap,
                &offscreen,
                alpha_os,
                backdrop,
                effective_params,
                mask_ref,
                crop_x,
                crop_y,
            );
        } else {
            composite_non_isolated_group_cropped(
                pixmap,
                &offscreen,
                backdrop,
                effective_params,
                mask_ref,
                crop_x,
                crop_y,
            );
        }
    } else {
        let paint = stet_tiny_skia::PixmapPaint {
            opacity: effective_params.alpha as f32,
            blend_mode: u8_to_blend_mode(effective_params.blend_mode),
            quality: stet_tiny_skia::FilterQuality::Nearest,
        };
        pixmap.draw_pixmap(
            crop_x,
            crop_y,
            offscreen.as_ref(),
            &paint,
            Transform::identity(),
            mask_ref,
        );
    }

    // Write group CMYK buffer back to parent. Skip when the CMYK composite-back
    // already wrote the blended values into the parent CMYK buffer — running
    // `copy_cmyk_buffer_to_parent` afterwards would overwrite those blended
    // values with the inner buffer's raw source colors, breaking subsequent
    // siblings that read the parent CMYK as their backdrop.
    if !cmyk_compose_done
        && let (Some(group_cmyk), Some(parent_cmyk)) =
            (&group_band.cmyk_buffer, &mut band_state.cmyk_buffer)
    {
        copy_cmyk_buffer_to_parent(
            parent_cmyk,
            group_cmyk,
            offscreen.data(),
            crop_x as usize,
            crop_y as usize,
            eff_w as usize,
            eff_h as usize,
            ctx.out_w as usize,
            ctx.out_h as usize,
        );
    }
}

/// CMYK-aware composite-back for a non-isolated transparency group.
///
/// For each pixel in the group's region:
///   1. If the inner CMYK buffer matches the snapshot taken when the group
///      started, the group painted nothing there → leave the parent unchanged.
///   2. Otherwise apply the group blend mode in DeviceCMYK using the spec's
///      effective inversion formulas (`blend_cmyk_separable_channel` or
///      `blend_cmyk_nonseparable`), convert the result to sRGB through the
///      ICC system CMYK profile so it sits seamlessly next to the rest of the
///      page, and write the result to both the parent pixmap and (when
///      present) the parent CMYK buffer. The conversion is relative
///      colorimetric: the CMYK buffer records no rendering intent per pixel,
///      and a group composite has no single painting element to take one
///      from.
#[expect(clippy::too_many_arguments)]
fn composite_non_isolated_cmyk(
    target: &mut Pixmap,
    parent_cmyk: Option<&mut [f32]>,
    source: &Pixmap,
    source_cmyk: &[f32],
    backdrop_cmyk: &[f32],
    backdrop_pixels: &[u8],
    params: &stet_graphics::display_list::GroupParams,
    clip_mask: Option<&stet_tiny_skia::Mask>,
    crop_x: i32,
    crop_y: i32,
    icc: Option<&IccCache>,
) {
    let cw = source.width() as usize;
    let ch = source.height() as usize;
    let target_w = target.width() as usize;
    let target_h = target.height() as usize;

    let opacity = params.alpha.clamp(0.0, 1.0);
    let blend_mode = params.blend_mode;
    let is_nonseparable = matches!(blend_mode, 12..=15);

    let target_data = target.data_mut();
    let target_stride = target_w * 4;
    let group_stride = cw * 4;

    let clip_data = clip_mask.map(|m| m.data());

    for gy in 0..ch {
        let ty = crop_y + gy as i32;
        if ty < 0 || ty as usize >= target_h {
            continue;
        }
        let ty = ty as usize;
        let group_row = gy * group_stride;
        let target_row = ty * target_stride;

        for gx in 0..cw {
            let tx = crop_x + gx as i32;
            if tx < 0 || tx as usize >= target_w {
                continue;
            }
            let tx = tx as usize;
            let gi = group_row + gx * 4;
            let ti = target_row + tx * 4;

            // Did the group actually paint this pixel?
            let bc = backdrop_cmyk[gi] as f64;
            let bm = backdrop_cmyk[gi + 1] as f64;
            let by_ = backdrop_cmyk[gi + 2] as f64;
            let bk = backdrop_cmyk[gi + 3] as f64;
            let sc = source_cmyk[gi] as f64;
            let sm = source_cmyk[gi + 1] as f64;
            let sy_ = source_cmyk[gi + 2] as f64;
            let sk = source_cmyk[gi + 3] as f64;
            if (sc - bc).abs() < 1.0 / 255.0
                && (sm - bm).abs() < 1.0 / 255.0
                && (sy_ - by_).abs() < 1.0 / 255.0
                && (sk - bk).abs() < 1.0 / 255.0
            {
                continue;
            }

            // Clip mask coverage in target coordinates.
            let cov = if let Some(cd) = clip_data {
                cd[ty * target_w + tx] as f64 / 255.0
            } else {
                1.0
            };
            if cov <= 0.0 {
                continue;
            }

            // Transparent-backdrop fast path: when the backdrop pixmap's alpha
            // is 0 the parent group hasn't painted this pixel, so PDF spec
            // §11.4.6 says the blended result reduces to α_s · source — the
            // blend formula must NOT be applied. Without this check, formulas
            // like ColorBurn / ColorDodge / Lighten / Screen produce visibly
            // wrong colors (yellow instead of orange-yellow, white instead of
            // the source) because an all-zero CMYK backdrop is identical to
            // opaque white in CMYK terms. Using the pixmap alpha as the
            // sentinel correctly distinguishes "truly nothing painted"
            // (alpha 0) from "white painted" (alpha 1, CMYK 0,0,0,0).
            //
            // For this branch we composite the source pixmap directly via
            // SourceOver (rather than converting source CMYK→sRGB) so the
            // source's per-pixel alpha — including anti-aliased edges and
            // partially-transparent paint like 907 page 28's gray rules —
            // is preserved. The CMYK→sRGB direct path used the un-modulated
            // painter color and the group opacity, which forced antialiased
            // gray strokes to opaque black.
            let backdrop_alpha = backdrop_pixels[gi + 3];
            let backdrop_transparent = backdrop_alpha == 0;

            let mix = cov * opacity;
            let dst_a = target_data[ti + 3] as f64 / 255.0;

            if backdrop_transparent {
                // SourceOver of the source pixmap (already correctly rendered
                // for transparent-backdrop semantics) modulated by the group's
                // mix factor. To ensure inner-group AA edges don't leave
                // sliver gaps where the outer parent pixmap had previously
                // drawn a near-identical path (GWG 16.2 directly-drawn black
                // X covered by Painter B's slightly-offset colored X), we
                // promote any non-zero source alpha to the painter's full
                // unpremultiplied source CMYK converted to sRGB. This
                // produces fully-opaque coverage at edge pixels matching
                // what the inner painter would render at the path interior,
                // so the inner group can fully knock out the outer's AA
                // edge when composited back to its parent.
                let src_data = source.data();
                let src_a_pm = src_data[gi + 3] as f64 / 255.0;
                if src_a_pm <= 0.0 {
                    continue;
                }
                // Convert source CMYK directly to sRGB. The CMYK at this
                // pixel was written by the inner painter at its full
                // un-modulated value (the cmyk_buf doesn't track AA), so
                // this is the pure painter color regardless of AA cov.
                let (full_r, full_g, full_b) = icc
                    .and_then(|i| i.convert_cmyk_readonly(sc, sm, sy_, sk))
                    .unwrap_or_else(|| cmyk_to_rgb_plrm(sc, sm, sy_, sk));
                let alpha_s = mix;
                let inv_sa = 1.0 - alpha_s;
                let dst_r_pm = target_data[ti] as f64 / 255.0;
                let dst_g_pm = target_data[ti + 1] as f64 / 255.0;
                let dst_b_pm = target_data[ti + 2] as f64 / 255.0;
                let out_r = full_r * alpha_s + dst_r_pm * inv_sa;
                let out_g = full_g * alpha_s + dst_g_pm * inv_sa;
                let out_b = full_b * alpha_s + dst_b_pm * inv_sa;
                let out_a = alpha_s + dst_a * inv_sa;
                target_data[ti] = (out_r * 255.0).round().clamp(0.0, 255.0) as u8;
                target_data[ti + 1] = (out_g * 255.0).round().clamp(0.0, 255.0) as u8;
                target_data[ti + 2] = (out_b * 255.0).round().clamp(0.0, 255.0) as u8;
                target_data[ti + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                continue;
            }

            // Apply the group's blend mode in CMYK.
            let (rc, rm, ry, rk) = if is_nonseparable {
                let r = blend_cmyk_nonseparable([bc, bm, by_, bk], [sc, sm, sy_, sk], blend_mode);
                (r[0], r[1], r[2], r[3])
            } else {
                (
                    blend_cmyk_separable_channel(bc, sc, blend_mode),
                    blend_cmyk_separable_channel(bm, sm, blend_mode),
                    blend_cmyk_separable_channel(by_, sy_, blend_mode),
                    blend_cmyk_separable_channel(bk, sk, blend_mode),
                )
            };

            let (new_r, new_g, new_b) = icc
                .and_then(|i| i.convert_cmyk_readonly(rc, rm, ry, rk))
                .unwrap_or_else(|| cmyk_to_rgb_plrm(rc, rm, ry, rk));

            // tiny-skia stores premultiplied sRGB. Apply the PDF
            // §11.4.6 result formula in straight-color form. We force the
            // source alpha to 1 (subject to clip + group opacity) at any
            // pixel where the source CMYK was written by the inner painter
            // — the cmyk_buf flags coverage at the path's full extent, even
            // at AA edges. Using full alpha here ensures the inner group
            // fully covers the outer parent's previously-drawn content
            // when both reference near-identical paths (GWG 16.2 directly-
            // drawn outer X path covered by Painter B's slightly-offset
            // colored X path). Without this, the formula's partial-cover
            // mix produces a 1-pixel sliver of darker color where the two
            // paths' rasterizations diverge sub-pixel-wise.
            let alpha_s = mix;
            let alpha_b = dst_a;
            let out_a = alpha_s + alpha_b * (1.0 - alpha_s);
            if out_a <= 0.0 {
                continue;
            }
            let (dst_r, dst_g, dst_b) = if alpha_b > 0.0 {
                let inv_a = 1.0 / alpha_b;
                (
                    (target_data[ti] as f64 / 255.0) * inv_a,
                    (target_data[ti + 1] as f64 / 255.0) * inv_a,
                    (target_data[ti + 2] as f64 / 255.0) * inv_a,
                )
            } else {
                (0.0, 0.0, 0.0)
            };
            // Spec §11.4.6 result computation:
            //   C_o = (α_s·(1−α_b)·C_s + α_s·α_b·B(C_b,C_s) + (1−α_s)·α_b·C_b) / α_o
            // Here we already have B(C_b,C_s) computed in CMYK and converted
            // to sRGB as (new_r, new_g, new_b). The "C_s" term — the source
            // color un-blended — uses the same value because the spec says
            // when α_b = 0 the formula reduces to source-as-is, which the
            // (1−α_b) coefficient already handles.
            let coef_b = alpha_s * alpha_b;
            let coef_s = alpha_s * (1.0 - alpha_b);
            let coef_d = (1.0 - alpha_s) * alpha_b;
            let out_r = (coef_s * new_r + coef_b * new_r + coef_d * dst_r) / out_a;
            let out_g = (coef_s * new_g + coef_b * new_g + coef_d * dst_g) / out_a;
            let out_b = (coef_s * new_b + coef_b * new_b + coef_d * dst_b) / out_a;

            target_data[ti] = (out_r * out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            target_data[ti + 1] = (out_g * out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            target_data[ti + 2] = (out_b * out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            target_data[ti + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    // Write the blended CMYK back to the parent CMYK buffer so subsequent
    // sibling groups see consistent backdrop values. We re-walk the same
    // region — keeps the inner loop above tight (no double-borrow on the
    // parent buffer) and only touches pixels we actually modified.
    if let Some(parent_cmyk) = parent_cmyk {
        for gy in 0..ch {
            let ty = crop_y + gy as i32;
            if ty < 0 || ty as usize >= target_h {
                continue;
            }
            let ty = ty as usize;
            let group_row = gy * group_stride;
            let parent_row = ty * target_stride;

            for gx in 0..cw {
                let tx = crop_x + gx as i32;
                if tx < 0 || tx as usize >= target_w {
                    continue;
                }
                let tx = tx as usize;
                let gi = group_row + gx * 4;
                let pi = parent_row + tx * 4;

                let bc = backdrop_cmyk[gi] as f64;
                let bm = backdrop_cmyk[gi + 1] as f64;
                let by_ = backdrop_cmyk[gi + 2] as f64;
                let bk = backdrop_cmyk[gi + 3] as f64;
                let sc = source_cmyk[gi] as f64;
                let sm = source_cmyk[gi + 1] as f64;
                let sy_ = source_cmyk[gi + 2] as f64;
                let sk = source_cmyk[gi + 3] as f64;
                if (sc - bc).abs() < 1.0 / 255.0
                    && (sm - bm).abs() < 1.0 / 255.0
                    && (sy_ - by_).abs() < 1.0 / 255.0
                    && (sk - bk).abs() < 1.0 / 255.0
                {
                    continue;
                }

                // Same transparent-backdrop fast path as above: use source
                // as-is. We read the original backdrop alpha from the saved
                // backdrop_pixels slice, NOT the live target — the live
                // target's alpha was already updated by the first loop's
                // composite-back writes.
                let backdrop_transparent = backdrop_pixels[gi + 3] == 0;
                let (rc, rm, ry, rk) = if backdrop_transparent {
                    (sc, sm, sy_, sk)
                } else if is_nonseparable {
                    let r =
                        blend_cmyk_nonseparable([bc, bm, by_, bk], [sc, sm, sy_, sk], blend_mode);
                    (r[0], r[1], r[2], r[3])
                } else {
                    (
                        blend_cmyk_separable_channel(bc, sc, blend_mode),
                        blend_cmyk_separable_channel(bm, sm, blend_mode),
                        blend_cmyk_separable_channel(by_, sy_, blend_mode),
                        blend_cmyk_separable_channel(bk, sk, blend_mode),
                    )
                };
                parent_cmyk[pi] = rc as f32;
                parent_cmyk[pi + 1] = rm as f32;
                parent_cmyk[pi + 2] = ry as f32;
                parent_cmyk[pi + 3] = rk as f32;
            }
        }
    }
}

/// Render a knockout transparency group into a pixmap.
///
/// In a knockout group, each element composites against the group's initial
/// backdrop (not the accumulated result of previous elements).
fn render_knockout_group(
    pixmap: &mut Pixmap,
    band_state: &mut BandState,
    elements: &DisplayList,
    params: &stet_graphics::display_list::GroupParams,
    ctx: &RenderContext<'_>,
) {
    let crop = compute_group_crop(&params.bbox, ctx);

    let (eff_w, eff_h, crop_x, crop_y, eff_vp_x, eff_vp_y) = match crop {
        Some((cx, cy, cw, ch)) => (
            cw,
            ch,
            cx,
            cy,
            ctx.vp_x + cx as f32 / ctx.scale_x,
            ctx.vp_y + cy as f32 / ctx.scale_y,
        ),
        None => (ctx.out_w, ctx.out_h, 0, 0, ctx.vp_x, ctx.vp_y),
    };

    let Some(mut offscreen) = Pixmap::new(eff_w, eff_h) else {
        return;
    };

    let initial_backdrop = if !params.isolated {
        if crop.is_some() {
            copy_backdrop_crop(pixmap, crop_x, crop_y, eff_w, eff_h)
        } else {
            pixmap.data().to_vec()
        }
    } else {
        vec![0u8; (eff_w * eff_h * 4) as usize]
    };

    let Some(mut accumulated) = Pixmap::new(eff_w, eff_h) else {
        return;
    };
    accumulated.data_mut().copy_from_slice(&initial_backdrop);

    // Initial CMYK values for the knockout group
    let needs_cmyk = has_overprint_elements(elements) || band_state.cmyk_buffer.is_some();
    let initial_cmyk = if needs_cmyk {
        let buf_size = eff_w as usize * eff_h as usize * 4;
        let mut buf = vec![0.0f32; buf_size];
        if let Some(ref parent_cmyk) = band_state.cmyk_buffer {
            let parent_stride = ctx.out_w as usize * 4;
            let group_stride = eff_w as usize * 4;
            for gy in 0..eff_h as usize {
                let py = crop_y as usize + gy;
                if py < ctx.out_h as usize {
                    let p_start = py * parent_stride + crop_x as usize * 4;
                    let g_start = gy * group_stride;
                    let copy_len = group_stride.min(parent_stride - crop_x as usize * 4);
                    buf[g_start..g_start + copy_len]
                        .copy_from_slice(&parent_cmyk[p_start..p_start + copy_len]);
                }
            }
        }
        Some(buf)
    } else {
        None
    };

    let mut accumulated_cmyk = initial_cmyk.clone();

    // Disable anti-aliasing in knockout groups to prevent seam artifacts.
    // Each element composites independently against the backdrop, so adjacent
    // fills' AA edges don't mesh — both blend toward the backdrop color,
    // creating visible 1px white lines at shared boundaries.
    let group_ctx = RenderContext {
        vp_x: eff_vp_x,
        vp_y: eff_vp_y,
        scale_x: ctx.scale_x,
        scale_y: ctx.scale_y,
        out_w: eff_w,
        out_h: eff_h,
        effective_dpi: ctx.effective_dpi,
        icc: ctx.icc,
        // The children find their images in the group's own entries.
        image_cache: cached_children(ctx.image_cache, ctx.elem_idx),
        preprocessed: cached_children(ctx.preprocessed, ctx.elem_idx),
        elem_idx: 0,
        no_aa: true,
        opm_zero_transparent: ctx.opm_zero_transparent,
        knockout_painter_pass: ctx.knockout_painter_pass,
        // Knockout groups composite each element against the initial backdrop;
        // children effectively see this group's "fresh" backdrop. Treat the
        // knockout group as isolated for the purposes of the inner CMYK rule.
        parent_group_isolated: true,
        blending_cmyk: blends_in_cmyk(params.color_space, ctx.blending_cmyk),
        alpha_extraction_pass: false,
        layer_set: ctx.layer_set,
        clip_neighbours: ctx.clip_neighbours,
        mesh_crowd: ctx.mesh_crowd,
        enclosing_clip: None,
        transfer_suppressed: group_suppresses_transfer(ctx.transfer_suppressed, params),
    };

    // Persistent band state for clip tracking — clips must accumulate across
    // elements in the knockout group (each paint element still composites
    // against the initial backdrop, but it must respect the current clip).
    let mut ko_band = BandState {
        clip_region: None,
        spare_mask: None,
        clip_mask_cache: HashMap::new(),
        clip_mask_seen: HashSet::new(),
        clip_meetings: ClipMeetings::default(),
        stroke_run: StrokeRun::default(),
        mask_pool: Vec::new(),
        cmyk_buffer: None,
        op_bg_snapshot: None,
        op_touched: None,
        spot_mask: None,
    };

    // Coverage offscreen for two-pass painter rendering of nested transparency
    // groups. Reused (zeroed) across painters; allocated lazily on first need.
    let mut coverage_offscreen: Option<Pixmap> = None;

    for (idx, elem) in elements.elements().iter().enumerate() {
        // Each element looks its image entry up by its index in the group.
        let group_ctx = RenderContext {
            elem_idx: idx,
            ..group_ctx
        };
        match elem {
            // State-only elements: update persistent clip, no knockout compositing
            DisplayElement::Clip { .. } | DisplayElement::InitClip => {
                render_element(&mut offscreen, &mut ko_band, elem, &group_ctx);
            }
            // Paint nothing: skip the backdrop copy and compare the
            // single-pass arm below would spend on them.
            DisplayElement::Text { .. } | DisplayElement::TextRun { .. } => {}
            // Group painters need two-pass rendering. Knockout semantics
            // require each painter to overwrite previous siblings within its
            // coverage area, even when the painter's blend mode happens to
            // produce a result that equals the initial backdrop (e.g.
            // Darken(red, white)=red, SoftLight(red, black)=red,
            // Multiply(red, magenta)=red — which is exactly what GWG 16.1
            // tests). The single-pass change-against-backdrop check used for
            // simpler painter types would miss those pixels, and earlier
            // siblings' contributions would bleed through.
            DisplayElement::Group { .. } => {
                // Pass 1: render painter against initial_backdrop to compute
                // the blended-color result (the painter's contribution).
                // Use ColorPass mode so any non-Normal blend mode goes through
                // the per-pixel CMYK composite-back — required for separable
                // blends like Screen / ColorDodge / Overlay / SoftLight whose
                // sRGB result drifts away from the CMYK-math result.
                let pass1_ctx = RenderContext {
                    knockout_painter_pass: KnockoutPainterPass::ColorPass,
                    ..group_ctx
                };
                offscreen.data_mut().copy_from_slice(&initial_backdrop);
                ko_band.cmyk_buffer = initial_cmyk.clone();
                render_element(&mut offscreen, &mut ko_band, elem, &pass1_ctx);
                let pass1_cmyk = ko_band.cmyk_buffer.take();

                // Pass 2: render painter into a fresh transparent offscreen so
                // the alpha channel captures the painter's coverage, which the
                // result-color comparison cannot recover when the blend mode
                // outputs the backdrop color exactly.
                let cov = match coverage_offscreen.as_mut() {
                    Some(p) => {
                        p.data_mut().fill(0);
                        p
                    }
                    None => {
                        let Some(p) = Pixmap::new(eff_w, eff_h) else {
                            // Out of memory for coverage buffer — fall back
                            // to the change-detection path so the painter
                            // still appears (just without proper knockout).
                            replace_changed_pixels(
                                accumulated.data_mut(),
                                offscreen.data(),
                                &initial_backdrop,
                            );
                            if let (Some(p1), Some(acc)) = (&pass1_cmyk, &mut accumulated_cmyk) {
                                replace_changed_cmyk(acc, p1, offscreen.data(), &initial_backdrop);
                            }
                            continue;
                        };
                        coverage_offscreen = Some(p);
                        coverage_offscreen.as_mut().unwrap()
                    }
                };
                ko_band.cmyk_buffer = None;
                // Coverage pass: render through the simple sRGB path with
                // alpha forced to 1.0 and Normal blend so the painter's
                // shape reaches the coverage offscreen even for white-source
                // CMYK painters and zero-alpha painters (Opacity 0% test).
                let coverage_ctx = RenderContext {
                    knockout_painter_pass: KnockoutPainterPass::CoveragePass,
                    ..group_ctx
                };
                render_element(cov, &mut ko_band, elem, &coverage_ctx);

                // Use the coverage offscreen's alpha as a knockout mask: the
                // painter's contribution from pass 1 source-overs onto
                // accumulated weighted by the coverage alpha.
                replace_with_coverage_mask(accumulated.data_mut(), offscreen.data(), cov.data());

                if let (Some(p1_cmyk), Some(acc_cmyk)) = (&pass1_cmyk, &mut accumulated_cmyk) {
                    replace_cmyk_with_coverage_mask(acc_cmyk, p1_cmyk, cov.data());
                }
                ko_band.cmyk_buffer = None;
            }
            // Other paint elements: single-pass with change-against-backdrop.
            // Direct path/image/shading paints always change pixels they cover,
            // so the simpler detection works and avoids the second-pass cost.
            _ => {
                offscreen.data_mut().copy_from_slice(&initial_backdrop);

                ko_band.cmyk_buffer = initial_cmyk.clone();

                render_element(&mut offscreen, &mut ko_band, elem, &group_ctx);

                if let (Some(elem_cmyk), Some(acc_cmyk)) =
                    (&ko_band.cmyk_buffer, &mut accumulated_cmyk)
                {
                    replace_changed_cmyk(acc_cmyk, elem_cmyk, offscreen.data(), &initial_backdrop);
                }
                ko_band.cmyk_buffer = None;

                replace_changed_pixels(accumulated.data_mut(), offscreen.data(), &initial_backdrop);
            }
        }
    }

    let mut temp_mask = None;
    let mask_ref = resolve_clip_mask(
        &band_state.clip_region,
        &mut temp_mask,
        ctx.out_w,
        ctx.out_h,
    );
    let mask_ref = match mask_ref {
        None => return,
        Some(m) => m,
    };

    composite_non_isolated_group_cropped(
        pixmap,
        &accumulated,
        &initial_backdrop,
        params,
        mask_ref,
        crop_x,
        crop_y,
    );

    if let (Some(acc_cmyk), Some(parent_cmyk)) = (&accumulated_cmyk, &mut band_state.cmyk_buffer) {
        copy_cmyk_buffer_to_parent(
            parent_cmyk,
            acc_cmyk,
            accumulated.data(),
            crop_x as usize,
            crop_y as usize,
            eff_w as usize,
            eff_h as usize,
            ctx.out_w as usize,
            ctx.out_h as usize,
        );
    }
}
/// Source-over `source` onto `target` weighted by `coverage`'s alpha channel.
/// Used for the two-pass knockout group rendering: `coverage` is rendered
/// into a transparent offscreen so its alpha records the painter's coverage
/// regardless of whether the painter's blend mode produced backdrop-equal
/// pixels in the color pass. Both `source` and `target` are assumed fully
/// opaque pixmaps (alpha=255 everywhere) since the knockout offscreens are
/// pre-loaded with the opaque initial backdrop.
fn replace_with_coverage_mask(target: &mut [u8], source: &[u8], coverage: &[u8]) {
    for i in (0..target.len()).step_by(4) {
        let cov_a = coverage[i + 3];
        if cov_a == 0 {
            continue;
        }
        if cov_a == 255 {
            target[i..i + 4].copy_from_slice(&source[i..i + 4]);
            continue;
        }
        let a = cov_a as u32;
        let inv = 255 - a;
        for c in 0..4 {
            let s = source[i + c] as u32;
            let t = target[i + c] as u32;
            target[i + c] = ((s * a + t * inv + 127) / 255) as u8;
        }
    }
}

/// Source-over CMYK values from `source` onto `target` weighted by the
/// coverage offscreen's alpha channel. Companion to
/// `replace_with_coverage_mask` for the parallel CMYK buffer.
fn replace_cmyk_with_coverage_mask(target: &mut [f32], source: &[f32], coverage: &[u8]) {
    let pixel_count = target.len() / 4;
    for i in 0..pixel_count {
        let pi = i * 4;
        let cov_a = coverage[pi + 3];
        if cov_a == 0 {
            continue;
        }
        if cov_a == 255 {
            target[pi..pi + 4].copy_from_slice(&source[pi..pi + 4]);
            continue;
        }
        let a = cov_a as f32 / 255.0;
        let inv = 1.0 - a;
        for c in 0..4 {
            target[pi + c] = source[pi + c] * a + target[pi + c] * inv;
        }
    }
}

/// Replace pixels in `target` with pixels from `source` wherever `source`
/// differs from `backdrop`. Used for knockout group per-element compositing
/// where each element replaces (not blends with) previous elements.
fn replace_changed_pixels(target: &mut [u8], source: &[u8], backdrop: &[u8]) {
    for i in (0..target.len()).step_by(4) {
        if source[i] != backdrop[i]
            || source[i + 1] != backdrop[i + 1]
            || source[i + 2] != backdrop[i + 2]
            || source[i + 3] != backdrop[i + 3]
        {
            target[i..i + 4].copy_from_slice(&source[i..i + 4]);
        }
    }
}

/// Copy a group's CMYK buffer back to the parent's CMYK buffer after compositing.
/// Only copies values for pixels where the group offscreen has non-zero alpha,
/// indicating the group actually painted something at that position.
#[expect(clippy::too_many_arguments)]
fn copy_cmyk_buffer_to_parent(
    parent_cmyk: &mut [f32],
    group_cmyk: &[f32],
    group_pixels: &[u8],
    crop_x: usize,
    crop_y: usize,
    group_w: usize,
    group_h: usize,
    parent_w: usize,
    parent_h: usize,
) {
    let parent_stride = parent_w * 4;
    let group_stride = group_w * 4;
    for gy in 0..group_h {
        let py = crop_y + gy;
        if py >= parent_h {
            break;
        }
        for gx in 0..group_w {
            let px = crop_x + gx;
            if px >= parent_w {
                break;
            }
            // Only copy if the group pixel has non-zero alpha AND
            // the group's cmyk at that pixel is non-zero.
            // Zero cmyk means "not tracked by a CMYK fill in this group"
            // — writing it back would erase the parent's tracked values.
            let g_pixel_idx = (gy * group_w + gx) * 4;
            let g_cmyk_idx = gy * group_stride + gx * 4;
            if group_pixels[g_pixel_idx + 3] > 0
                && (group_cmyk[g_cmyk_idx] != 0.0
                    || group_cmyk[g_cmyk_idx + 1] != 0.0
                    || group_cmyk[g_cmyk_idx + 2] != 0.0
                    || group_cmyk[g_cmyk_idx + 3] != 0.0)
            {
                let p_cmyk_idx = py * parent_stride + px * 4;
                parent_cmyk[p_cmyk_idx..p_cmyk_idx + 4]
                    .copy_from_slice(&group_cmyk[g_cmyk_idx..g_cmyk_idx + 4]);
            }
        }
    }
}

/// Copy CMYK values for pixels that changed in a knockout element.
/// Used alongside replace_changed_pixels to keep CMYK in sync with RGB.
fn replace_changed_cmyk(
    target_cmyk: &mut [f32],
    source_cmyk: &[f32],
    source_pixels: &[u8],
    backdrop_pixels: &[u8],
) {
    let pixel_count = target_cmyk.len() / 4;
    for i in 0..pixel_count {
        let pi = i * 4;
        if source_pixels[pi] != backdrop_pixels[pi]
            || source_pixels[pi + 1] != backdrop_pixels[pi + 1]
            || source_pixels[pi + 2] != backdrop_pixels[pi + 2]
            || source_pixels[pi + 3] != backdrop_pixels[pi + 3]
        {
            target_cmyk[pi..pi + 4].copy_from_slice(&source_cmyk[pi..pi + 4]);
        }
    }
}

/// Render soft-masked content.
///
/// 1. Renders the mask display list to an offscreen pixmap.
/// 2. Extracts a grayscale mask (luminosity or alpha).
/// 3. Renders content into another offscreen pixmap.
/// 4. Multiplies content alpha by the mask values.
/// 5. Composites the masked content onto the parent.
fn render_soft_masked(
    pixmap: &mut Pixmap,
    band_state: &mut BandState,
    mask_list: &DisplayList,
    content_list: &DisplayList,
    params: &stet_graphics::display_list::SoftMaskParams,
    mask_cache: &Arc<Mutex<Option<Option<stet_graphics::display_list::MaskRaster>>>>,
    ctx: &RenderContext<'_>,
) {
    // The SoftMask's display list elements are in absolute device space (page coords).
    // params.bbox is the SoftMasked element's compositing bounds, derived
    // from the form's /BBox transformed by the gs-time CTM. The mask raster
    // (built lazily by `rasterize_mask` and cached on the display-list
    // element) is anchored independently to the *actual* mask paint bounds,
    // which may differ from params.bbox when the form's internal `cm`
    // operators translated paint elements outside the form bbox.
    //
    // The cached-raster path can produce truncated output when the
    // SoftMasked is rendered inside an outer offscreen (a Group, an
    // outer SoftMasked, etc.) — the nested offscreen's coordinate
    // system clips the mask raster's right edge unexpectedly. Detect
    // "nested" via `ctx.vp_x != 0.0` (top-level banded rendering uses
    // vp_x = 0; nested rendering inherits the parent offscreen's vp).
    // For nested cases, fall back to the inline band-local mask
    // rendering that worked before Step 4 of cosmic-masking-bird.
    let use_inline_mask = ctx.vp_x != 0.0;
    let bbox = &params.bbox;
    let smask_px_x0 = ((bbox[0] as f32 - ctx.vp_x) * ctx.scale_x).floor() as i32;
    let smask_px_y0 = ((bbox[1] as f32 - ctx.vp_y) * ctx.scale_y).floor() as i32;
    let smask_px_x1 = ((bbox[2] as f32 - ctx.vp_x) * ctx.scale_x).ceil() as i32;
    let smask_px_y1 = ((bbox[3] as f32 - ctx.vp_y) * ctx.scale_y).ceil() as i32;

    // Clip to parent output bounds
    let mut crop_x = smask_px_x0.max(0);
    let mut crop_y = smask_px_y0.max(0);
    let mut crop_x1 = smask_px_x1.min(ctx.out_w as i32);
    let mut crop_y1 = smask_px_y1.min(ctx.out_h as i32);
    if crop_x >= crop_x1 || crop_y >= crop_y1 {
        return;
    }

    // The content and the mask each find their images in their own entries.
    let (content_images, mask_images) = cached_masked(ctx.image_cache, ctx.elem_idx);
    let (content_preprocessed, mask_preprocessed) = cached_masked(ctx.preprocessed, ctx.elem_idx);

    // 1b. CACHED RASTER PATH: simple masks (no nested offscreens).
    let raster_owned: Option<stet_graphics::display_list::MaskRaster> = if use_inline_mask {
        None
    } else {
        let mut guard = mask_cache.lock().unwrap();
        let needs_build = match guard.as_ref() {
            None => true,
            Some(None) => false, // memoized "no mask"
            Some(Some(r)) => {
                (r.scale_x - ctx.scale_x).abs() > 1e-4 || (r.scale_y - ctx.scale_y).abs() > 1e-4
            }
        };
        if needs_build {
            let built = rasterize_mask(
                mask_list,
                params,
                ctx.icc,
                ctx.no_aa,
                ctx.effective_dpi,
                ctx.scale_x,
                ctx.scale_y,
                ctx.layer_set,
                ctx.clip_neighbours,
                mask_images,
                mask_preprocessed,
            );
            *guard = Some(built);
        }
        guard.as_ref().and_then(|inner| inner.clone())
    };

    // Default mask value for content pixels that fall outside the mask
    // raster (e.g. backdrop region for a Luminosity mask with non-black
    // /BC, or always 0 for Alpha masks).
    let fallback_mask = out_of_bounds_mask_value(params) as i32;

    // Where the mask is nought the content shows nothing, and outside its
    // raster the mask is `fallback_mask`. So when that is nought the
    // content is wanted only within the raster. InDesign gives a feathered
    // or glowing object a form whose `/BBox` is far larger than the page,
    // so `params.bbox` bounds nothing: a page of a hundred such objects
    // drew a hundred gradients the size of the page, to show a small part
    // of each.
    if !use_inline_mask && fallback_mask == 0 {
        let Some(raster) = raster_owned.as_ref() else {
            return;
        };
        let left = raster.origin_x - (ctx.vp_x * ctx.scale_x).round() as i32;
        let top = raster.origin_y - (ctx.vp_y * ctx.scale_y).round() as i32;
        crop_x = crop_x.max(left);
        crop_y = crop_y.max(top);
        crop_x1 = crop_x1.min(left.saturating_add(raster.width as i32));
        crop_y1 = crop_y1.min(top.saturating_add(raster.height as i32));
        if crop_x >= crop_x1 || crop_y >= crop_y1 {
            return;
        }
    }
    let eff_w = (crop_x1 - crop_x) as u32;
    let eff_h = (crop_y1 - crop_y) as u32;

    // Viewport for the content offscreen: derived from the SoftMask's bbox
    // position relative to the parent's viewport. The content offscreen
    // still uses params.bbox because params.bbox correctly bounds where
    // the content can paint.
    let eff_vp_x = ctx.vp_x + crop_x as f32 / ctx.scale_x;
    let eff_vp_y = ctx.vp_y + crop_y as f32 / ctx.scale_y;

    let sub_ctx = RenderContext {
        vp_x: eff_vp_x,
        vp_y: eff_vp_y,
        scale_x: ctx.scale_x,
        scale_y: ctx.scale_y,
        out_w: eff_w,
        out_h: eff_h,
        effective_dpi: ctx.effective_dpi,
        icc: ctx.icc,
        image_cache: content_images,
        preprocessed: content_preprocessed,
        elem_idx: 0,
        no_aa: ctx.no_aa,
        opm_zero_transparent: ctx.opm_zero_transparent,
        knockout_painter_pass: ctx.knockout_painter_pass,
        parent_group_isolated: ctx.parent_group_isolated,
        blending_cmyk: ctx.blending_cmyk,
        // Soft masks render into their own independent offscreen and must
        // not inherit the alpha extraction pass — their groups need normal
        // backdrop preloading regardless of the outer extraction context.
        alpha_extraction_pass: false,
        layer_set: ctx.layer_set,
        clip_neighbours: ctx.clip_neighbours,
        mesh_crowd: ctx.mesh_crowd,
        enclosing_clip: None,
        transfer_suppressed: true,
    };

    // 1a. INLINE PATH: Mask form contains nested offscreens.
    // Render the mask form into a band-local offscreen sized to the
    // SoftMasked's bbox crop. This matches the pre-Step-4 behavior.
    let mut mask_values_inline: Vec<u8> = Vec::new();
    if use_inline_mask {
        let Some(mut mask_pixmap) = Pixmap::new(eff_w, eff_h) else {
            return;
        };
        let mut mask_band = BandState {
            clip_region: None,
            spare_mask: None,
            clip_mask_cache: HashMap::new(),
            clip_mask_seen: HashSet::new(),
            clip_meetings: ClipMeetings::default(),
            stroke_run: StrokeRun::default(),
            mask_pool: Vec::new(),
            cmyk_buffer: None,
            op_bg_snapshot: None,
            op_touched: None,
            spot_mask: None,
        };
        for (idx, elem) in mask_list.elements().iter().enumerate() {
            let elem_ctx = RenderContext {
                image_cache: mask_images,
                preprocessed: mask_preprocessed,
                elem_idx: idx,
                ..sub_ctx
            };
            render_element(&mut mask_pixmap, &mut mask_band, elem, &elem_ctx);
        }
        if params.has_nested_mask_scope
            && params.subtype == stet_graphics::display_list::SoftMaskSubtype::Luminosity
        {
            let bc = params.backdrop_color.as_ref();
            let bd_r = bc.map_or(0u8, |c| (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            let bd_g = bc.map_or(0u8, |c| (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            let bd_b = bc.map_or(0u8, |c| (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            for chunk in mask_pixmap.data_mut().as_chunks_mut::<4>().0 {
                let a = chunk[3] as u16;
                if a == 255 {
                    continue;
                }
                let inv_a = 255 - a;
                chunk[0] = ((chunk[0] as u16 * 255 + bd_r as u16 * inv_a + 127) / 255) as u8;
                chunk[1] = ((chunk[1] as u16 * 255 + bd_g as u16 * inv_a + 127) / 255) as u8;
                chunk[2] = ((chunk[2] as u16 * 255 + bd_b as u16 * inv_a + 127) / 255) as u8;
                chunk[3] = 255;
            }
        }
        mask_values_inline = vec![0u8; (eff_w * eff_h) as usize];
        extract_soft_mask_values(mask_pixmap.data(), &mut mask_values_inline, params);
    }

    // 2. Render content into an offscreen, initialized with the parent's
    // backdrop so non-isolated groups with blend modes (e.g. Multiply) see
    // the correct background and produce the right composited result.
    let Some(mut content_pixmap) = Pixmap::new(eff_w, eff_h) else {
        return;
    };
    let backdrop = copy_backdrop_crop(pixmap, crop_x, crop_y, eff_w, eff_h);
    content_pixmap.data_mut().copy_from_slice(&backdrop);

    let content_cmyk = if has_overprint_elements(content_list) || band_state.cmyk_buffer.is_some() {
        let buf_size = eff_w as usize * eff_h as usize * 4;
        let mut buf = vec![0.0f32; buf_size];
        if let Some(ref parent_cmyk) = band_state.cmyk_buffer {
            let parent_stride = ctx.out_w as usize * 4;
            let group_stride = eff_w as usize * 4;
            for gy in 0..eff_h as usize {
                let py = crop_y as usize + gy;
                if py < ctx.out_h as usize {
                    let p_start = py * parent_stride + crop_x as usize * 4;
                    let g_start = gy * group_stride;
                    let copy_len = group_stride.min(parent_stride - crop_x as usize * 4);
                    buf[g_start..g_start + copy_len]
                        .copy_from_slice(&parent_cmyk[p_start..p_start + copy_len]);
                }
            }
        }
        Some(buf)
    } else {
        None
    };
    // Snapshot the pre-content CMYK state so the mask blend can run in CMYK
    // space. Without this, the downstream sRGB blend interpolates between
    // CMYK backdrop and source after each has been ICC-converted separately,
    // which shifts the midtones away from the CMYK-interpolated result the
    // source was authored against (pink cast vs warm peach on GWG 16.10
    // inner-glow in PDFX-ready_Output-Test_X4.pdf).
    let backdrop_cmyk: Option<Vec<f32>> = content_cmyk.clone();
    let mut content_band = BandState {
        clip_region: None,
        spare_mask: None,
        clip_mask_cache: HashMap::new(),
        clip_mask_seen: HashSet::new(),
        clip_meetings: ClipMeetings::default(),
        stroke_run: StrokeRun::default(),
        mask_pool: Vec::new(),
        cmyk_buffer: content_cmyk,
        op_bg_snapshot: None,
        op_touched: None,
        spot_mask: None,
    };
    for (idx, elem) in content_list.elements().iter().enumerate() {
        let elem_ctx = RenderContext {
            elem_idx: idx,
            ..sub_ctx
        };
        render_element(&mut content_pixmap, &mut content_band, elem, &elem_ctx);
    }

    // 3. Apply soft mask: compute per-pixel masked contribution and write
    // to parent. result[c] = parent[c] + m * (content_on_backdrop[c] - backdrop[c]) / 255
    //
    // Mask sampling: the mask raster is in page-pixel coordinates at the
    // current render scale, anchored at `(raster.origin_x, raster.origin_y)`.
    // The combine loop iterates over content pixel `(x, y)` band-local in
    // the content offscreen. To translate to a mask raster index:
    //
    //   page_x = vp_x_pixels + crop_x + x
    //   page_y = vp_y_pixels + crop_y + y
    //   mask_x = page_x - raster.origin_x
    //   mask_y = page_y - raster.origin_y
    //
    // where `vp_x_pixels = round(ctx.vp_x * ctx.scale_x)` is the page-pixel
    // offset of the band's top-left. For banded rendering this is exact
    // (vp = 0, scale = 1, so vp_x_pixels = 0). For viewport rendering with
    // a fractional `vp_x`, there is at most a 0.5-pixel sub-pixel offset
    // between the content render grid and the cached mask grid; this is
    // bounded and visually acceptable for nearest-neighbor sampling.
    let vp_x_pixels = (ctx.vp_x * ctx.scale_x).round() as i32;
    let vp_y_pixels = (ctx.vp_y * ctx.scale_y).round() as i32;

    let mut temp_mask = None;
    let clip_ref = resolve_clip_mask(
        &band_state.clip_region,
        &mut temp_mask,
        ctx.out_w,
        ctx.out_h,
    );
    let clip_ref = match clip_ref {
        None => return,
        Some(m) => m,
    };

    // Decide whether to interpolate the masked delta in CMYK (with ICC→sRGB
    // on the way out) instead of sRGB. The CMYK path matches Acrobat's
    // behaviour when the transparency group declares /CS DeviceCMYK and all
    // content is native CMYK — the blend color space is then CMYK, and
    // sRGB-space interpolation on ICC-converted endpoints loses the warm
    // midtone that M+Y mixing produces under a proper CMYK profile.
    //
    // Gate strictly: content_list must be a flat list of native-CMYK fills
    // or strokes with Normal blend and full opacity. Any nested Group,
    // SoftMasked, Image, or blend-mode-modulated paint means the parallel
    // cmyk_buffer can't be trusted to match the pixmap — running CMYK
    // interpolation against a mismatched CMYK snapshot produced wrong
    // colors on GWG 16.10 outer-glow C (Fm5 is a Screen-blend white rect
    // inside a Group; cmyk_buffer held raw white while pixmap held the
    // screen-blended light gray).
    let use_cmyk_blend = ctx.icc.is_some()
        && backdrop_cmyk.is_some()
        && content_band.cmyk_buffer.is_some()
        && content_list_is_simple_native_cmyk(content_list);

    let content_data = content_pixmap.data();
    let parent_data = pixmap.data_mut();
    let parent_stride = ctx.out_w as usize * 4;
    let content_stride = eff_w as usize * 4;
    let clip_data = clip_ref.map(|m| m.data());
    // The mask along one row, as far as the clip lets it through.
    let mut row_mask = vec![0u8; eff_w as usize];

    for y in 0..eff_h as usize {
        let py = crop_y as usize + y;
        if py >= ctx.out_h as usize {
            break;
        }
        let ci_row = y * content_stride;
        let pi_row = py * parent_stride;
        let page_y = vp_y_pixels + crop_y + y as i32;

        if !use_cmyk_blend {
            // Nothing below asks a question of a single pixel unless the
            // blend is in CMYK, so the row is done at once: the mask
            // gathered for it, then every channel moved from the backdrop
            // toward the content by that much. The arithmetic is the
            // per-pixel loop's; a pixel it passes over is one this leaves
            // as it was.
            let width = eff_w as usize;
            if use_inline_mask {
                row_mask.copy_from_slice(&mask_values_inline[y * width..(y + 1) * width]);
            } else {
                row_mask.fill(fallback_mask as u8);
                if let Some(ref raster) = raster_owned {
                    let my = page_y - raster.origin_y;
                    // The raster's column under the row's first pixel.
                    let first = i64::from(vp_x_pixels + crop_x) - i64::from(raster.origin_x);
                    let x0 = (-first).max(0);
                    let x1 = (i64::from(raster.width) - first).min(width as i64);
                    if my >= 0 && (my as u32) < raster.height && x0 < x1 {
                        let at = my as usize * raster.width as usize + (first + x0) as usize;
                        row_mask[x0 as usize..x1 as usize]
                            .copy_from_slice(&raster.data[at..at + (x1 - x0) as usize]);
                    }
                }
            }
            if let Some(clip) = clip_data {
                let at = py * ctx.out_w as usize + crop_x as usize;
                for (m, &cov) in row_mask.iter_mut().zip(&clip[at..at + width]) {
                    if cov != 255 {
                        *m = ((u32::from(*m) * u32::from(cov) + 127) / 255) as u8;
                    }
                }
            }
            let at = pi_row + crop_x as usize * 4;
            blend_row_by_mask(
                &mut parent_data[at..at + width * 4],
                &content_data[ci_row..ci_row + width * 4],
                &backdrop[ci_row..ci_row + width * 4],
                &row_mask,
            );
            continue;
        }

        for x in 0..eff_w as usize {
            let px = crop_x as usize + x;
            if px >= ctx.out_w as usize {
                break;
            }

            // Check clip mask (in parent coordinates)
            let cov = clip_coverage(clip_data, py * ctx.out_w as usize + px);
            if cov == 0 {
                continue;
            }

            // Sample the mask: inline-rendered values for masks with
            // nested offscreens, cached raster for simple masks.
            let m = if use_inline_mask {
                mask_values_inline[y * eff_w as usize + x] as i32
            } else if let Some(ref raster) = raster_owned {
                let page_x = vp_x_pixels + crop_x + x as i32;
                let mx = page_x - raster.origin_x;
                let my = page_y - raster.origin_y;
                if mx >= 0 && (mx as u32) < raster.width && my >= 0 && (my as u32) < raster.height {
                    raster.data[my as usize * raster.width as usize + mx as usize] as i32
                } else {
                    fallback_mask
                }
            } else {
                fallback_mask
            };
            // The clip lets the masked content through as far as it covers
            // the pixel.
            let m = if cov == 255 {
                m
            } else {
                (m * i32::from(cov) + 127) / 255
            };
            if m == 0 {
                continue;
            }

            let ci = ci_row + x * 4;
            let pi = pi_row + px * 4;

            // The conversions here are relative colorimetric: the CMYK
            // buffer records no rendering intent per pixel.
            //
            // Per-pixel gate: CMYK interpolation is only safe when both
            // endpoints are faithfully tracked. ICC-convert both cmyk
            // snapshots and compare with the sRGB endpoints; only take
            // the CMYK path if BOTH agree within tolerance. The backdrop
            // check catches image/RGB paints upstream (tile_clamp_bug.pdf
            // photo background) where cmyk_buffer is an approximate
            // reverse-transform. The content check catches cases where
            // non-CMYK paints inside content leave the cmyk_buffer stale
            // relative to the sRGB content pixmap.
            let ci_cmyk = (y * eff_w as usize + x) * 4;
            let cmyk_path_ok = use_cmyk_blend && {
                let bc_cmyk = &backdrop_cmyk.as_ref().unwrap()[ci_cmyk..ci_cmyk + 4];
                let cc_cmyk = &content_band.cmyk_buffer.as_ref().unwrap()[ci_cmyk..ci_cmyk + 4];
                let icc_match = |cmyk: &[f32], rgb: &[u8]| -> bool {
                    let (r, g, b) = ctx
                        .icc
                        .and_then(|i| {
                            i.convert_cmyk_readonly(
                                cmyk[0] as f64,
                                cmyk[1] as f64,
                                cmyk[2] as f64,
                                cmyk[3] as f64,
                            )
                        })
                        .unwrap_or_else(|| {
                            cmyk_to_rgb_plrm(
                                cmyk[0] as f64,
                                cmyk[1] as f64,
                                cmyk[2] as f64,
                                cmyk[3] as f64,
                            )
                        });
                    let r = (r * 255.0).round() as i32;
                    let g = (g * 255.0).round() as i32;
                    let b = (b * 255.0).round() as i32;
                    (r - rgb[0] as i32).abs() <= 3
                        && (g - rgb[1] as i32).abs() <= 3
                        && (b - rgb[2] as i32).abs() <= 3
                };
                icc_match(bc_cmyk, &backdrop[ci..ci + 3])
                    && icc_match(cc_cmyk, &content_data[ci..ci + 3])
            };

            if cmyk_path_ok {
                // CMYK-space mask blend: result_cmyk = backdrop + m*(content - backdrop)
                let bc_cmyk = &backdrop_cmyk.as_ref().unwrap()[ci_cmyk..ci_cmyk + 4];
                let cc_cmyk = &content_band.cmyk_buffer.as_ref().unwrap()[ci_cmyk..ci_cmyk + 4];
                let mf = m as f64 / 255.0;
                let rc = bc_cmyk[0] as f64 + mf * (cc_cmyk[0] as f64 - bc_cmyk[0] as f64);
                let rm = bc_cmyk[1] as f64 + mf * (cc_cmyk[1] as f64 - bc_cmyk[1] as f64);
                let ry = bc_cmyk[2] as f64 + mf * (cc_cmyk[2] as f64 - bc_cmyk[2] as f64);
                let rk = bc_cmyk[3] as f64 + mf * (cc_cmyk[3] as f64 - bc_cmyk[3] as f64);
                let (fr, fg, fb) = ctx
                    .icc
                    .and_then(|i| i.convert_cmyk_readonly(rc, rm, ry, rk))
                    .unwrap_or_else(|| cmyk_to_rgb_plrm(rc, rm, ry, rk));
                parent_data[pi] = (fr * 255.0).round().clamp(0.0, 255.0) as u8;
                parent_data[pi + 1] = (fg * 255.0).round().clamp(0.0, 255.0) as u8;
                parent_data[pi + 2] = (fb * 255.0).round().clamp(0.0, 255.0) as u8;
                // Alpha channel: keep sRGB delta blend.
                let content_a = content_data[ci + 3] as i32;
                let backdrop_a = backdrop[ci + 3] as i32;
                let delta = content_a - backdrop_a;
                if delta != 0 {
                    let masked_delta = if delta > 0 {
                        (delta * m + 128) / 255
                    } else {
                        (delta * m - 128) / 255
                    };
                    let result = (parent_data[pi + 3] as i32 + masked_delta).clamp(0, 255);
                    parent_data[pi + 3] = result as u8;
                }
                // The parent's cmyk_buffer is deliberately NOT written here.
                // Writing back mask-blended CMYK would overwrite backdrop
                // tracking that downstream CMYK consumers (outer groups,
                // subsequent masks) depend on and cause them to render
                // nearby pixels as pure CMYK channels (e.g. the outer-glow
                // C regression: adjacent gray pixels ICC-resolved to a
                // black K silhouette). The sRGB pixmap carries the mask-
                // blended color; parent_cmyk stays untouched.
            } else {
                for c in 0..4 {
                    let content_val = content_data[ci + c] as i32;
                    let backdrop_val = backdrop[ci + c] as i32;
                    let delta = content_val - backdrop_val;
                    if delta != 0 {
                        let masked_delta = if delta > 0 {
                            (delta * m + 128) / 255
                        } else {
                            (delta * m - 128) / 255
                        };
                        let result = (parent_data[pi + c] as i32 + masked_delta).clamp(0, 255);
                        parent_data[pi + c] = result as u8;
                    }
                }
            }
        }
    }

    // Write content CMYK buffer back to parent. Skip when the CMYK blend
    // loop already updated band_state.cmyk_buffer with mask-blended values
    // — copying the unmodulated content CMYK here would overwrite them.
    if !use_cmyk_blend
        && let (Some(content_cmyk), Some(parent_cmyk)) =
            (&content_band.cmyk_buffer, &mut band_state.cmyk_buffer)
    {
        copy_cmyk_buffer_to_parent(
            parent_cmyk,
            content_cmyk,
            content_pixmap.data(),
            crop_x as usize,
            crop_y as usize,
            eff_w as usize,
            eff_h as usize,
            ctx.out_w as usize,
            ctx.out_h as usize,
        );
    }
}
/// Extract grayscale mask values from rendered RGBA pixels.
fn extract_soft_mask_values(
    rgba: &[u8],
    out: &mut [u8],
    params: &stet_graphics::display_list::SoftMaskParams,
) {
    use stet_graphics::display_list::SoftMaskSubtype;
    let pixel_count = out.len();

    match params.subtype {
        SoftMaskSubtype::Alpha => {
            for i in 0..pixel_count {
                let a = rgba[i * 4 + 3]; // alpha channel
                out[i] = if params.transfer_invert { 255 - a } else { a };
            }
        }
        SoftMaskSubtype::Luminosity => {
            // Backdrop luminosity for transparent pixels
            let backdrop_lum = if let Some(bc) = &params.backdrop_color {
                (0.2126 * bc[0] + 0.7152 * bc[1] + 0.0722 * bc[2]).clamp(0.0, 1.0)
            } else {
                0.0 // black backdrop
            };
            let backdrop_byte = (backdrop_lum * 255.0 + 0.5) as u8;

            #[expect(clippy::needless_range_loop)]
            for i in 0..pixel_count {
                let off = i * 4;
                let a = rgba[off + 3];
                let lum_byte = if a == 0 {
                    backdrop_byte
                } else if a < 255 {
                    // Composite premultiplied RGB onto backdrop before computing
                    // luminosity (PDF spec 11.6.5.3): premul_rgb + BC × (1 - α/255)
                    let af = a as f64;
                    let bd = backdrop_lum * 255.0;
                    let r = rgba[off] as f64 + bd * (255.0 - af) / 255.0;
                    let g = rgba[off + 1] as f64 + bd * (255.0 - af) / 255.0;
                    let b = rgba[off + 2] as f64 + bd * (255.0 - af) / 255.0;
                    let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                    (lum + 0.5).clamp(0.0, 255.0) as u8
                } else {
                    // Fully opaque: premultiplied == straight RGB
                    let lum = 0.2126 * rgba[off] as f64
                        + 0.7152 * rgba[off + 1] as f64
                        + 0.0722 * rgba[off + 2] as f64;
                    (lum + 0.5).clamp(0.0, 255.0) as u8
                };
                // Apply transfer function inversion: {1 exch sub} → 255 - value
                out[i] = if params.transfer_invert {
                    255 - lum_byte
                } else {
                    lum_byte
                };
            }
        }
    }
}

/// Compute the byte the mask sample loop should use for content pixels
/// that fall outside the rasterized mask raster.
///
/// For Luminosity masks, transparent pixels (no rendered mask paint)
/// composite onto the backdrop color, so the effective mask value is the
/// backdrop's luminosity. For Alpha masks, transparent = 0 = mask off.
/// Both subtypes apply the `/TR {1 exch sub}` transfer inversion.
fn out_of_bounds_mask_value(params: &stet_graphics::display_list::SoftMaskParams) -> u8 {
    use stet_graphics::display_list::SoftMaskSubtype;
    let raw = match params.subtype {
        SoftMaskSubtype::Alpha => 0u8,
        SoftMaskSubtype::Luminosity => {
            let lum = if let Some(bc) = &params.backdrop_color {
                (0.2126 * bc[0] + 0.7152 * bc[1] + 0.0722 * bc[2]).clamp(0.0, 1.0)
            } else {
                0.0
            };
            (lum * 255.0 + 0.5) as u8
        }
    };
    if params.transfer_invert {
        255 - raw
    } else {
        raw
    }
}

/// Maximum mask raster area in pixels.  A malformed PDF that asks for a
/// gigantic mask form would otherwise OOM. 64 megapixels = 64 MB for
/// grayscale or 256 MB for RGBA — generous but bounded.  Using an area
/// limit instead of a per-dimension limit correctly handles narrow-but-tall
/// pages (e.g. infographics that exceed 8192 pixels in height while being
/// only ~1000 pixels wide).
const MAX_MASK_RASTER_PIXELS: u64 = 64 * 1024 * 1024;

/// Rasterize a soft mask form's display list into a `MaskRaster`.
///
/// Walks the mask display list to compute its actual paint bounds (which
/// may differ from the SoftMasked element's `params.bbox` because the
/// form's internal `cm` operators may translate paint elements outside
/// the form's `/BBox`), allocates a pixmap that exactly covers those
/// bounds in device-space pixels, and renders the mask elements with the
/// viewport set to the bounds origin so each element rasterizes at
/// `(device_x - origin_x, device_y - origin_y)`.
///
/// Returns `None` when the mask paints nothing.
// The mask is rasterised standalone, so it needs the full render
// configuration passed in rather than read off a device.
#[expect(clippy::too_many_arguments)]
fn rasterize_mask(
    mask_list: &DisplayList,
    params: &stet_graphics::display_list::SoftMaskParams,
    icc: Option<&IccCache>,
    no_aa: bool,
    effective_dpi: f64,
    scale_x: f32,
    scale_y: f32,
    layer_set: &LayerSet,
    clip_neighbours: Option<&ClipNeighbours>,
    image_cache: Option<&[CacheEntry<Vec<u8>>]>,
    preprocessed: Option<&[CacheEntry<PreprocessedImage>]>,
) -> Option<stet_graphics::display_list::MaskRaster> {
    // 1. Find the actual paint bounds in device space, then cap them to
    // the parent gstate's clip path bbox if known. The cap is critical
    // for masks whose form contains an unbounded shading inside a
    // sentinel-sized internal clip — without it, the raster blows past
    // the size limit and produces no output. Pixels outside the parent
    // clip can never affect the final image, so the cap is safe.
    let mut bounds = compute_paint_bounds(mask_list, effective_dpi)?;
    if let Some(cap) = params.parent_clip_bbox {
        let cap_bbox = BBox2D {
            x_min: cap[0],
            y_min: cap[1],
            x_max: cap[2],
            y_max: cap[3],
        };
        bounds = intersect_bbox(&bounds, &cap_bbox)?;
    }

    // 2. Snap to integer device pixels at the current render scale, with a
    // 1-pixel pad on each side to avoid antialiasing edge clipping.
    let px_x_min = (bounds.x_min as f32 * scale_x).floor() as i32 - 1;
    let px_y_min = (bounds.y_min as f32 * scale_y).floor() as i32 - 1;
    let px_x_max = (bounds.x_max as f32 * scale_x).ceil() as i32 + 1;
    let px_y_max = (bounds.y_max as f32 * scale_y).ceil() as i32 + 1;
    if px_x_min >= px_x_max || px_y_min >= px_y_max {
        return None;
    }
    let raster_w = (px_x_max - px_x_min) as u32;
    let raster_h = (px_y_max - px_y_min) as u32;
    if raster_w == 0 || raster_h == 0 {
        return None;
    }
    if (raster_w as u64) * (raster_h as u64) > MAX_MASK_RASTER_PIXELS {
        return None;
    }

    // 3. Allocate the offscreen pixmap (transparent backdrop).
    let mut mask_pixmap = Pixmap::new(raster_w, raster_h)?;

    // 4. Build a RenderContext that maps device pixel `(dx, dy)` to
    // raster pixel `(dx - px_x_min, dy - px_y_min)`. The viewport is in
    // device-space units (not pixels), so divide by scale.
    let sub_ctx = RenderContext {
        vp_x: px_x_min as f32 / scale_x,
        vp_y: px_y_min as f32 / scale_y,
        scale_x,
        scale_y,
        out_w: raster_w,
        out_h: raster_h,
        effective_dpi,
        icc,
        image_cache,
        preprocessed,
        elem_idx: 0,
        no_aa,
        opm_zero_transparent: false,
        knockout_painter_pass: KnockoutPainterPass::None,
        parent_group_isolated: false,
        blending_cmyk: false,
        alpha_extraction_pass: false,
        layer_set,
        clip_neighbours,
        mesh_crowd: None,
        enclosing_clip: None,
        transfer_suppressed: true,
    };

    // 5. Mask rendering doesn't participate in CMYK overprint compositing.
    let mut mask_band = BandState {
        clip_region: None,
        spare_mask: None,
        clip_mask_cache: HashMap::new(),
        clip_mask_seen: HashSet::new(),
        clip_meetings: ClipMeetings::default(),
        stroke_run: StrokeRun::default(),
        mask_pool: Vec::new(),
        cmyk_buffer: None,
        op_bg_snapshot: None,
        op_touched: None,
        spot_mask: None,
    };

    // 6. Render every element of the mask display list into the offscreen.
    for (idx, elem) in mask_list.elements().iter().enumerate() {
        let elem_ctx = RenderContext {
            elem_idx: idx,
            ..sub_ctx
        };
        render_element(&mut mask_pixmap, &mut mask_band, elem, &elem_ctx);
    }

    // 7. If the mask form contained nested gs-set SMask scopes, composite
    // the rendered mask onto the backdrop color before extracting
    // luminosity. Nested masks produce semi-transparent pixels where
    // alpha encodes the mask modulation; without compositing,
    // un-premultiplying would amplify the color and lose the modulation.
    // Only Luminosity: Alpha masks extract the alpha channel directly,
    // so forcing alpha=255 via compositing would destroy the mask info.
    if params.has_nested_mask_scope
        && params.subtype == stet_graphics::display_list::SoftMaskSubtype::Luminosity
    {
        let bc = params.backdrop_color.as_ref();
        let bd_r = bc.map_or(0u8, |c| (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
        let bd_g = bc.map_or(0u8, |c| (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
        let bd_b = bc.map_or(0u8, |c| (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
        for chunk in mask_pixmap.data_mut().as_chunks_mut::<4>().0 {
            let a = chunk[3] as u16;
            if a == 255 {
                continue;
            }
            let inv_a = 255 - a;
            chunk[0] = ((chunk[0] as u16 * 255 + bd_r as u16 * inv_a + 127) / 255) as u8;
            chunk[1] = ((chunk[1] as u16 * 255 + bd_g as u16 * inv_a + 127) / 255) as u8;
            chunk[2] = ((chunk[2] as u16 * 255 + bd_b as u16 * inv_a + 127) / 255) as u8;
            chunk[3] = 255;
        }
    }

    // 8. Extract grayscale mask values into a flat single-channel buffer.
    let pixel_count = (raster_w * raster_h) as usize;
    let mut data = vec![0u8; pixel_count];
    extract_soft_mask_values(mask_pixmap.data(), &mut data, params);

    Some(stet_graphics::display_list::MaskRaster {
        data,
        width: raster_w,
        height: raster_h,
        origin_x: px_x_min,
        origin_y: px_y_min,
        scale_x,
        scale_y,
    })
}

/// Transform a display element's CTM through a matrix so that pattern-space
/// coordinates map to device space.  Recursively transforms children of
/// Group and SoftMasked elements, and adjusts their bboxes.
fn transform_element_ctm(elem: &DisplayElement, pm: &Matrix) -> DisplayElement {
    match elem {
        DisplayElement::Fill { path, params } => {
            let mut p = params.clone();
            p.ctm = pm.concat(&p.ctm);
            DisplayElement::Fill {
                path: path.clone(),
                params: p,
            }
        }
        DisplayElement::Stroke { path, params } => {
            let mut p = params.clone();
            p.ctm = pm.concat(&p.ctm);
            DisplayElement::Stroke {
                path: path.clone(),
                params: p,
            }
        }
        DisplayElement::Clip { path, params } => {
            let mut p = params.clone();
            p.ctm = pm.concat(&p.ctm);
            if let Some(ref mut sp) = p.stroke_params {
                sp.ctm = pm.concat(&sp.ctm);
            }
            DisplayElement::Clip {
                path: path.clone(),
                params: p,
            }
        }
        DisplayElement::Image {
            sample_data,
            params,
        } => {
            let mut p = params.clone();
            p.ctm = pm.concat(&p.ctm);
            DisplayElement::Image {
                sample_data: sample_data.clone(),
                params: p,
            }
        }
        DisplayElement::MeshShading { params } => {
            let mut p = params.clone();
            p.ctm = pm.concat(&p.ctm);
            DisplayElement::MeshShading { params: p }
        }
        DisplayElement::PatchShading { params } => {
            let mut p = params.clone();
            p.ctm = pm.concat(&p.ctm);
            DisplayElement::PatchShading { params: p }
        }
        DisplayElement::AxialShading { params } => {
            let mut p = params.clone();
            p.ctm = pm.concat(&p.ctm);
            DisplayElement::AxialShading { params: p }
        }
        DisplayElement::RadialShading { params } => {
            let mut p = params.clone();
            p.ctm = pm.concat(&p.ctm);
            DisplayElement::RadialShading { params: p }
        }
        DisplayElement::Group { elements, params } => {
            let mut t = DisplayList::new();
            for child in elements.elements() {
                t.push(transform_element_ctm(child, pm));
            }
            let mut p = params.clone();
            let corners = [
                pm.transform_point(p.bbox[0], p.bbox[1]),
                pm.transform_point(p.bbox[2], p.bbox[1]),
                pm.transform_point(p.bbox[0], p.bbox[3]),
                pm.transform_point(p.bbox[2], p.bbox[3]),
            ];
            p.bbox = [
                corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min),
                corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min),
                corners
                    .iter()
                    .map(|c| c.0)
                    .fold(f64::NEG_INFINITY, f64::max),
                corners
                    .iter()
                    .map(|c| c.1)
                    .fold(f64::NEG_INFINITY, f64::max),
            ];
            DisplayElement::Group {
                elements: t,
                params: p,
            }
        }
        DisplayElement::SoftMasked {
            mask,
            content,
            params,
            ..
        } => {
            let mut t_mask = DisplayList::new();
            for child in mask.elements() {
                t_mask.push(transform_element_ctm(child, pm));
            }
            let mut t_content = DisplayList::new();
            for child in content.elements() {
                t_content.push(transform_element_ctm(child, pm));
            }
            let mut p = params.clone();
            let corners = [
                pm.transform_point(p.bbox[0], p.bbox[1]),
                pm.transform_point(p.bbox[2], p.bbox[1]),
                pm.transform_point(p.bbox[0], p.bbox[3]),
                pm.transform_point(p.bbox[2], p.bbox[3]),
            ];
            p.bbox = [
                corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min),
                corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min),
                corners
                    .iter()
                    .map(|c| c.0)
                    .fold(f64::NEG_INFINITY, f64::max),
                corners
                    .iter()
                    .map(|c| c.1)
                    .fold(f64::NEG_INFINITY, f64::max),
            ];
            // parent_clip_bbox was captured in the original (pattern)
            // coordinate system. Transform it through pm to match the
            // device-space coords that mask/content elements were just
            // moved into; otherwise the renderer would intersect a
            // device-space mask bbox with a pattern-space clip and get
            // an empty raster.
            if let Some(pcb) = p.parent_clip_bbox {
                let pcb_corners = [
                    pm.transform_point(pcb[0], pcb[1]),
                    pm.transform_point(pcb[2], pcb[1]),
                    pm.transform_point(pcb[0], pcb[3]),
                    pm.transform_point(pcb[2], pcb[3]),
                ];
                p.parent_clip_bbox = Some([
                    pcb_corners
                        .iter()
                        .map(|c| c.0)
                        .fold(f64::INFINITY, f64::min),
                    pcb_corners
                        .iter()
                        .map(|c| c.1)
                        .fold(f64::INFINITY, f64::min),
                    pcb_corners
                        .iter()
                        .map(|c| c.0)
                        .fold(f64::NEG_INFINITY, f64::max),
                    pcb_corners
                        .iter()
                        .map(|c| c.1)
                        .fold(f64::NEG_INFINITY, f64::max),
                ]);
            }
            // The transformed element's coordinate system is different
            // from the original; the original cache (if any) is invalid.
            // Allocate a fresh cache cell.
            DisplayElement::SoftMasked {
                mask: t_mask,
                content: t_content,
                params: p,
                mask_cache: Arc::new(Mutex::new(None)),
            }
        }
        DisplayElement::PatternFill { params } => {
            let mut p = params.clone();
            p.pattern_matrix = pm.concat(&p.pattern_matrix);
            // Transform the fill path (device-space coordinates)
            p.path = transform_path_by_matrix(&p.path, pm);
            if let Some(ref mut sp) = p.stroke_params {
                sp.ctm = pm.concat(&sp.ctm);
            }
            DisplayElement::PatternFill { params: p }
        }
        DisplayElement::OcgGroup {
            elements,
            visibility,
        } => {
            let mut t = DisplayList::new();
            for child in elements.elements() {
                t.push(transform_element_ctm(child, pm));
            }
            DisplayElement::OcgGroup {
                elements: t,
                visibility: visibility.clone(),
            }
        }
        other => other.clone(),
    }
}

/// Transform all points in a path through a matrix.
fn transform_path_by_matrix(path: &PsPath, m: &Matrix) -> PsPath {
    use stet_fonts::geometry::PathSegment;
    let mut out = PsPath::new();
    for seg in &path.segments {
        out.segments.push(match *seg {
            PathSegment::MoveTo(x, y) => {
                let (nx, ny) = m.transform_point(x, y);
                PathSegment::MoveTo(nx, ny)
            }
            PathSegment::LineTo(x, y) => {
                let (nx, ny) = m.transform_point(x, y);
                PathSegment::LineTo(nx, ny)
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                let (nx1, ny1) = m.transform_point(x1, y1);
                let (nx2, ny2) = m.transform_point(x2, y2);
                let (nx3, ny3) = m.transform_point(x3, y3);
                PathSegment::CurveTo {
                    x1: nx1,
                    y1: ny1,
                    x2: nx2,
                    y2: ny2,
                    x3: nx3,
                    y3: ny3,
                }
            }
            PathSegment::ClosePath => PathSegment::ClosePath,
        });
    }
    out
}

/// Render a tiled pattern fill.
/// Bilinear downscale of premultiplied RGBA image data.
///
/// Used to pre-scale pattern tile images when the device-space tile is smaller
/// than the image resolution, since tiny-skia's `draw_pixmap` doesn't handle
/// sub-1.0 scale transforms.
fn bilinear_prescale(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut dst = vec![0u8; (dw * dh * 4) as usize];
    for dy in 0..dh {
        let sy_f = (dy as f64 + 0.5) * sh as f64 / dh as f64 - 0.5;
        let sy0 = sy_f.floor().max(0.0) as u32;
        let sy1 = (sy0 + 1).min(sh - 1);
        let fy = (sy_f - sy0 as f64) as f32;
        let ify = 1.0 - fy;
        for dx in 0..dw {
            let sx_f = (dx as f64 + 0.5) * sw as f64 / dw as f64 - 0.5;
            let sx0 = sx_f.floor().max(0.0) as u32;
            let sx1 = (sx0 + 1).min(sw - 1);
            let fx = (sx_f - sx0 as f64) as f32;
            let ifx = 1.0 - fx;

            let i00 = (sy0 * sw + sx0) as usize * 4;
            let i10 = (sy0 * sw + sx1) as usize * 4;
            let i01 = (sy1 * sw + sx0) as usize * 4;
            let i11 = (sy1 * sw + sx1) as usize * 4;
            let di = (dy * dw + dx) as usize * 4;
            for c in 0..4 {
                dst[di + c] = (src[i00 + c] as f32 * ifx * ify
                    + src[i10 + c] as f32 * fx * ify
                    + src[i01 + c] as f32 * ifx * fy
                    + src[i11 + c] as f32 * fx * fy)
                    .round() as u8;
            }
        }
    }
    dst
}

/// The most tiles one pattern fill draws; a fill asking for more is not
/// painted.
const MAX_PATTERN_TILES: i64 = 10000;

/// The pixel of the surface a tile's corner at device coordinate `corner`
/// is stamped at, the surface starting at `origin`.
///
/// The same pixel of the page wherever the surface starts. The corner used
/// to be truncated after the origin was taken off, which rounds towards the
/// surface's own edge — up for a tile starting above or left of it, down for
/// the rest — so a tile crossing from one band into the next was drawn a
/// pixel apart in the two. When the origin is a whole pixel, as a band's
/// always is, the corner is placed on the page first and the origin taken
/// off afterwards, so that no rounding of the difference can move it.
fn tile_pixel(corner: f64, origin: f64, scale: f64) -> i32 {
    let origin_px = origin * scale;
    if origin_px.fract() == 0.0 {
        ((corner * scale).floor() - origin_px) as i32
    } else {
        ((corner - origin) * scale).floor() as i32
    }
}

fn render_pattern_fill(
    pixmap: &mut Pixmap,
    band_state: &mut BandState,
    params: &stet_graphics::device::PatternFillParams,
    ctx: &RenderContext<'_>,
) {
    let mut temp_mask = None;
    let Some(mask_ref) = resolve_clip_mask(
        &band_state.clip_region,
        &mut temp_mask,
        ctx.out_w,
        ctx.out_h,
    ) else {
        return;
    };

    // The tiles are drawn into a buffer of their own and that buffer is
    // painted through the shape, so the work is the buffer's size whatever
    // the shape's. Give it only the rows the shape can reach: a page of
    // small pattern-filled shapes paid for the whole surface once per shape.
    let Some((row_start, row_end)) = pattern_fill_rows(params, ctx) else {
        return;
    };
    if row_start == 0 && row_end == ctx.out_h {
        paint_pattern_fill(&mut pixmap.as_mut(), mask_ref, params, ctx);
        return;
    }
    let rows = row_end - row_start;
    let width = ctx.out_w as usize;
    let row_clip = match mask_ref {
        Some(mask) => {
            let data = mask.data()[row_start as usize * width..row_end as usize * width].to_vec();
            let Some(size) = stet_tiny_skia::IntSize::from_wh(ctx.out_w, rows) else {
                return;
            };
            let Some(mask) = Mask::from_vec(data, size) else {
                return;
            };
            Some(mask)
        }
        None => None,
    };
    let row_ctx = RenderContext {
        vp_y: ctx.vp_y + row_start as f32 / ctx.scale_y,
        out_h: rows,
        ..*ctx
    };
    let pixels =
        &mut pixmap.data_mut()[row_start as usize * width * 4..row_end as usize * width * 4];
    let Some(mut row_pixmap) = stet_tiny_skia::PixmapMut::from_bytes(pixels, ctx.out_w, rows)
    else {
        return;
    };
    paint_pattern_fill(&mut row_pixmap, row_clip.as_ref(), params, &row_ctx);
}

/// The rows of the surface a pattern fill can paint, as `(first, one past
/// the last)`, or `None` when it can paint none.
///
/// Generous: a stroke's reach is taken as its mitre limit's, and a few rows
/// are added for anti-aliasing and for a hairline drawn wider than it is.
fn pattern_fill_rows(
    params: &stet_graphics::device::PatternFillParams,
    ctx: &RenderContext<'_>,
) -> Option<(u32, u32)> {
    const SLACK_ROWS: f64 = 3.0;
    let bbox = pattern_fill_full_bbox(params)?;
    let (mut y_min, mut y_max) = (bbox.y_min, bbox.y_max);
    if let Some(ref sp) = params.stroke_params {
        // `pattern_fill_full_bbox` allowed half the line width; a mitre or
        // a square cap reaches further.
        let ctm = &sp.ctm;
        let half_w = sp.line_width
            * 0.5
            * (ctm.a * ctm.a + ctm.b * ctm.b)
                .sqrt()
                .max((ctm.c * ctm.c + ctm.d * ctm.d).sqrt());
        let reach = half_w * (sp.miter_limit.max(1.5) - 1.0);
        y_min -= reach;
        y_max += reach;
    }
    let scale = ctx.scale_y as f64;
    let first = ((y_min - ctx.vp_y as f64) * scale).floor() - SLACK_ROWS;
    let last = ((y_max - ctx.vp_y as f64) * scale).ceil() + SLACK_ROWS;
    if !(first.is_finite() && last.is_finite()) {
        return Some((0, ctx.out_h));
    }
    let first = first.clamp(0.0, ctx.out_h as f64) as u32;
    let last = last.clamp(0.0, ctx.out_h as f64) as u32;
    (first < last).then_some((first, last))
}

/// Paint a pattern fill onto `pixmap`, which is `ctx.out_w` × `ctx.out_h`
/// and may be only some rows of the surface (see [`render_pattern_fill`]).
/// `mask_ref` is the clip in force, the same size.
fn paint_pattern_fill(
    pixmap: &mut stet_tiny_skia::PixmapMut<'_>,
    mask_ref: Option<&Mask>,
    params: &stet_graphics::device::PatternFillParams,
    ctx: &RenderContext<'_>,
) {
    let pm = &params.pattern_matrix;

    // Tile step vectors in device space (handles rotation/shear)
    let (step_ux, step_uy) = pm.transform_delta(params.xstep, 0.0);
    let (step_vx, step_vy) = pm.transform_delta(0.0, params.ystep);

    let step_u_len = (step_ux * step_ux + step_uy * step_uy).sqrt();
    let step_v_len = (step_vx * step_vx + step_vy * step_vy).sqrt();
    if step_u_len < 0.01 || step_v_len < 0.01 {
        return;
    }

    let origin_x = pm.tx;
    let origin_y = pm.ty;

    // Viewport bounds in device space
    let dev_vp_x = ctx.vp_x as f64;
    let dev_vp_y = ctx.vp_y as f64;
    let dev_vp_w = ctx.out_w as f64 / ctx.scale_x as f64;
    let dev_vp_h = ctx.out_h as f64 / ctx.scale_y as f64;

    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for seg in &params.path.segments {
        let (x, y) = match seg {
            PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => (*x, *y),
            PathSegment::CurveTo { x3, y3, .. } => (*x3, *y3),
            PathSegment::ClosePath => continue,
        };
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }

    // For stroke patterns, the path extends beyond the centerline by half
    // the stroke width.  The path is in user space; transform the bbox
    // corners through the CTM to get device-space bounds.
    if let Some(ref sp) = params.stroke_params {
        // Transform user-space bbox corners through CTM to device space
        let ctm = &sp.ctm;
        let corners = [
            ctm.transform_point(min_x, min_y),
            ctm.transform_point(max_x, min_y),
            ctm.transform_point(min_x, max_y),
            ctm.transform_point(max_x, max_y),
        ];
        min_x = f64::MAX;
        min_y = f64::MAX;
        max_x = f64::MIN;
        max_y = f64::MIN;
        for (cx, cy) in &corners {
            min_x = min_x.min(*cx);
            min_y = min_y.min(*cy);
            max_x = max_x.max(*cx);
            max_y = max_y.max(*cy);
        }
        // Expand by half stroke width in device space
        let half_w = sp.line_width
            * 0.5
            * (ctm.a * ctm.a + ctm.b * ctm.b)
                .sqrt()
                .max((ctm.c * ctm.c + ctm.d * ctm.d).sqrt());
        min_x -= half_w;
        min_y -= half_w;
        max_x += half_w;
        max_y += half_w;
    }

    // Clamp to viewport bounds in device space
    min_x = min_x.max(dev_vp_x);
    min_y = min_y.max(dev_vp_y);
    max_x = max_x.min(dev_vp_x + dev_vp_w);
    max_y = max_y.min(dev_vp_y + dev_vp_h);
    if min_x >= max_x || min_y >= max_y {
        return;
    }

    let det = step_ux * step_vy - step_uy * step_vx;
    if det.abs() < 1e-10 {
        return;
    }
    let inv_det = 1.0 / det;

    let mut tu_min = f64::MAX;
    let mut tu_max = f64::MIN;
    let mut tv_min = f64::MAX;
    let mut tv_max = f64::MIN;
    for &(cx, cy) in &[
        (min_x, min_y),
        (max_x, min_y),
        (min_x, max_y),
        (max_x, max_y),
    ] {
        let dx = cx - origin_x;
        let dy = cy - origin_y;
        let tu = (dx * step_vy - dy * step_vx) * inv_det;
        let tv = (-dx * step_uy + dy * step_ux) * inv_det;
        tu_min = tu_min.min(tu);
        tu_max = tu_max.max(tu);
        tv_min = tv_min.min(tv);
        tv_max = tv_max.max(tv);
    }

    // Every tile whose cell reaches the area, not only those whose origin is
    // within a step of it. A cell need not sit at its tile's origin — a
    // `/BBox` of [144 472 429 540] with a 68-unit step is seven steps from
    // it — and one larger than the step reaches over its neighbours; taking
    // tiles by their origins left such fills partly or wholly unpainted. In
    // steps, a cell runs from `cell_min` to `cell_max` past its tile's
    // origin; one within a step of the origin gives the range used before.
    let cell_u = (params.bbox[0] / params.xstep, params.bbox[2] / params.xstep);
    let cell_v = (params.bbox[1] / params.ystep, params.bbox[3] / params.ystep);
    let reach = |cell: (f64, f64)| {
        let (lo, hi) = (cell.0.min(cell.1), cell.0.max(cell.1));
        if lo.is_finite() && hi.is_finite() {
            (lo.min(0.0), hi.max(1.0))
        } else {
            (0.0, 1.0)
        }
    };
    let (cell_u_min, cell_u_max) = reach(cell_u);
    let (cell_v_min, cell_v_max) = reach(cell_v);
    let mut tile_x_start = (tu_min - cell_u_max).floor() as i32;
    let mut tile_x_end = (tu_max - cell_u_min).ceil() as i32 + 1;
    let mut tile_y_start = (tv_min - cell_v_max).floor() as i32;
    let mut tile_y_end = (tv_max - cell_v_min).ceil() as i32 + 1;
    // A cell many steps across would ask for more tiles than are drawn at
    // all (below); for those, the tiles a step either side, as before.
    if (tile_x_end as i64 - tile_x_start as i64) * (tile_y_end as i64 - tile_y_start as i64)
        > MAX_PATTERN_TILES
    {
        tile_x_start = tu_min.floor() as i32 - 1;
        tile_x_end = tu_max.ceil() as i32 + 1;
        tile_y_start = tv_min.floor() as i32 - 1;
        tile_y_end = tv_max.ceil() as i32 + 1;
    }

    let tile_count = (tile_x_end - tile_x_start) as i64 * (tile_y_end - tile_y_start) as i64;
    if tile_count > MAX_PATTERN_TILES {
        return;
    }

    let Some(mut tile_buf) = Pixmap::new(ctx.out_w, ctx.out_h) else {
        return;
    };

    let sx_f = ctx.scale_x as f64;
    let sy_f = ctx.scale_y as f64;

    if params.device_space_tile {
        // Device-space tile path: tile elements have CTMs in device space
        // (pattern matrix baked in). Use the full render_element pipeline
        // which handles all element types (clips, soft masks, shadings,
        // groups). For each tile position, shift the viewport origin by the
        // tile offset in device space.
        for tv in tile_y_start..tile_y_end {
            for tu in tile_x_start..tile_x_end {
                let offset_x = tu as f64 * step_ux + tv as f64 * step_vx;
                let offset_y = tu as f64 * step_uy + tv as f64 * step_vy;

                let tile_ctx = RenderContext {
                    vp_x: ctx.vp_x - offset_x as f32,
                    vp_y: ctx.vp_y - offset_y as f32,
                    scale_x: ctx.scale_x,
                    scale_y: ctx.scale_y,
                    out_w: ctx.out_w,
                    out_h: ctx.out_h,
                    effective_dpi: ctx.effective_dpi,
                    icc: ctx.icc,
                    image_cache: None,
                    preprocessed: None,
                    elem_idx: 0,
                    no_aa: ctx.no_aa,
                    opm_zero_transparent: params.overprint_mode == 1,
                    knockout_painter_pass: ctx.knockout_painter_pass,
                    parent_group_isolated: ctx.parent_group_isolated,
                    blending_cmyk: ctx.blending_cmyk,
                    alpha_extraction_pass: ctx.alpha_extraction_pass,
                    layer_set: ctx.layer_set,
                    // A tile is a list of its own, in a space of its own.
                    clip_neighbours: None,
                    mesh_crowd: None,
                    enclosing_clip: None,
                    transfer_suppressed: ctx.transfer_suppressed,
                };

                let mut tile_band = BandState {
                    clip_region: None,
                    spare_mask: None,
                    clip_mask_cache: HashMap::new(),
                    clip_mask_seen: HashSet::new(),
                    clip_meetings: ClipMeetings::default(),
                    stroke_run: StrokeRun::default(),
                    mask_pool: Vec::new(),
                    cmyk_buffer: None,
                    op_bg_snapshot: None,
                    op_touched: None,
                    spot_mask: None,
                };

                for (idx, elem) in params.tile.elements().iter().enumerate() {
                    let elem_ctx = RenderContext {
                        elem_idx: idx,
                        ..tile_ctx
                    };
                    render_element(&mut tile_buf, &mut tile_band, elem, &elem_ctx);
                }
            }
        }
    } else if params.tile.elements().iter().any(|e| {
        // `TextRun` paints nothing and the fast path skips it, so it must
        // not push a tile onto the complex path: rendering has to be the
        // same whether or not text extraction recorded runs.
        !matches!(
            e,
            DisplayElement::Fill { .. }
                | DisplayElement::Stroke { .. }
                | DisplayElement::Image { .. }
                | DisplayElement::Clip { .. }
                | DisplayElement::InitClip
                | DisplayElement::TextRun { .. }
        )
    }) {
        // Complex tile path: pre-render one tile into a small pixmap using
        // the full render_element pipeline (handles shadings, groups,
        // soft masks, etc.), then stamp copies at each tile position.
        let bbox = &params.bbox;
        let corners_dev = [
            pm.transform_point(bbox[0], bbox[1]),
            pm.transform_point(bbox[2], bbox[1]),
            pm.transform_point(bbox[0], bbox[3]),
            pm.transform_point(bbox[2], bbox[3]),
        ];
        let (mut td_x0, mut td_y0) = (f64::MAX, f64::MAX);
        let (mut td_x1, mut td_y1) = (f64::MIN, f64::MIN);
        for (x, y) in &corners_dev {
            td_x0 = td_x0.min(*x);
            td_y0 = td_y0.min(*y);
            td_x1 = td_x1.max(*x);
            td_y1 = td_y1.max(*y);
        }
        let tile_pw = ((td_x1 - td_x0) * sx_f).ceil().max(1.0) as u32;
        let tile_ph = ((td_y1 - td_y0) * sy_f).ceil().max(1.0) as u32;

        // The part of the tile `w` × `h` pixels in size that starts
        // `(left, top)` pixels into it.
        let render_part = |left: u32, top: u32, w: u32, h: u32| {
            let mut part = Pixmap::new(w, h)?;
            let part_ctx = RenderContext {
                vp_x: (td_x0 + left as f64 / sx_f) as f32,
                vp_y: (td_y0 + top as f64 / sy_f) as f32,
                scale_x: ctx.scale_x,
                scale_y: ctx.scale_y,
                out_w: w,
                out_h: h,
                effective_dpi: ctx.effective_dpi,
                icc: ctx.icc,
                image_cache: None,
                preprocessed: None,
                elem_idx: 0,
                no_aa: ctx.no_aa,
                opm_zero_transparent: params.overprint_mode == 1,
                knockout_painter_pass: ctx.knockout_painter_pass,
                parent_group_isolated: ctx.parent_group_isolated,
                blending_cmyk: ctx.blending_cmyk,
                alpha_extraction_pass: ctx.alpha_extraction_pass,
                layer_set: ctx.layer_set,
                // A tile is a list of its own, in a space of its own.
                clip_neighbours: None,
                mesh_crowd: None,
                enclosing_clip: None,
                transfer_suppressed: ctx.transfer_suppressed,
            };
            let mut part_bs = BandState {
                clip_region: None,
                spare_mask: None,
                clip_mask_cache: HashMap::new(),
                clip_mask_seen: HashSet::new(),
                clip_meetings: ClipMeetings::default(),
                stroke_run: StrokeRun::default(),
                mask_pool: Vec::new(),
                cmyk_buffer: None,
                op_bg_snapshot: None,
                op_touched: None,
                spot_mask: None,
            };
            for (idx, elem) in params.tile.elements().iter().enumerate() {
                let transformed = transform_element_ctm(elem, pm);
                let elem_ctx = RenderContext {
                    elem_idx: idx,
                    ..part_ctx
                };
                render_element(&mut part, &mut part_bs, &transformed, &elem_ctx);
            }
            Some(part)
        };
        let stamp = |onto: &mut Pixmap, px: i32, py: i32, part: &Pixmap| {
            let paint = stet_tiny_skia::PixmapPaint {
                opacity: 1.0,
                blend_mode: BlendMode::SourceOver,
                quality: stet_tiny_skia::FilterQuality::Nearest,
            };
            onto.draw_pixmap(px, py, part.as_ref(), &paint, Transform::identity(), None);
        };

        // Where each tile is stamped, and the part of it that lands on the
        // surface: `(left, top, width, height)` within the tile.
        let mut places = Vec::new();
        let mut shown_pixels = 0u64;
        for tv in tile_y_start..tile_y_end {
            for tu in tile_x_start..tile_x_end {
                let offset_x = tu as f64 * step_ux + tv as f64 * step_vx;
                let offset_y = tu as f64 * step_uy + tv as f64 * step_vy;
                let px = tile_pixel(td_x0 + offset_x, dev_vp_x, sx_f);
                let py = tile_pixel(td_y0 + offset_y, dev_vp_y, sy_f);
                let left = (-(px as i64)).max(0);
                let top = (-(py as i64)).max(0);
                let right = (ctx.out_w as i64 - px as i64).min(tile_pw as i64);
                let bottom = (ctx.out_h as i64 - py as i64).min(tile_ph as i64);
                if left >= right || top >= bottom {
                    continue;
                }
                let shown = (
                    left as u32,
                    top as u32,
                    (right - left) as u32,
                    (bottom - top) as u32,
                );
                shown_pixels += shown.2 as u64 * shown.3 as u64;
                places.push((px, py, shown));
            }
        }

        // A tile is drawn once and stamped wherever it falls, which is the
        // least work when it is small and repeats. One larger than the
        // surface — a gradient made as a single tile bigger than the page,
        // of which a band shows a strip — cost its whole area for every
        // band, so when the parts that show come to less than the tile,
        // each is drawn on its own. The pixels are those the whole tile
        // would have had there.
        if shown_pixels < tile_pw as u64 * tile_ph as u64 {
            for (px, py, (left, top, w, h)) in places {
                if let Some(part) = render_part(left, top, w, h) {
                    stamp(&mut tile_buf, px + left as i32, py + top as i32, &part);
                }
            }
        } else if let Some(one_tile) = render_part(0, 0, tile_pw, tile_ph) {
            for (px, py, _) in places {
                stamp(&mut tile_buf, px, py, &one_tile);
            }
        }
    } else {
        // Simple tile path: tile elements have identity CTMs.
        // Manually apply the pattern matrix + tile offset for each element.
        // Only handles Fill, Stroke, Image, and Clip.

        // Pre-process Image elements: convert to RGBA once and pre-scale if
        // the combined transform would require downscaling (scale < 1.0).
        // tiny-skia's draw_pixmap doesn't handle sub-1.0 scale transforms.
        struct PreprocessedImage {
            rgba: Vec<u8>,
            width: u32,
            height: u32,
            /// Transform from pixel coords to pattern space, possibly adjusted
            /// to account for pre-scaling.
            img_transform: Transform,
        }
        let tile_elements = params.tile.elements();
        let mut preprocessed: Vec<Option<PreprocessedImage>> =
            Vec::with_capacity(tile_elements.len());
        // Tile transform scale components (constant across all tiles)
        let tt_sx = (pm.a * sx_f) as f32;
        let tt_sy = (pm.d * sy_f) as f32;
        let tt_kx = (pm.c * sx_f) as f32;
        let tt_ky = (pm.b * sy_f) as f32;
        for elem in tile_elements {
            if let DisplayElement::Image {
                sample_data,
                params: ip,
            } = elem
            {
                let iw = ip.width;
                let ih = ip.height;
                if iw > 0
                    && ih > 0
                    && let Some(samples) = ip.samples(sample_data)
                {
                    let rgba = image_to_rgba(
                        &samples,
                        ip,
                        ctx.icc,
                        ctx.opm_zero_transparent,
                        paint_transfer(
                            &ip.transfer,
                            ip.alpha,
                            ip.blend_mode,
                            ctx.transfer_suppressed,
                        ),
                    );
                    let expected = (iw * ih * 4) as usize;
                    if rgba.len() >= expected {
                        if let Some(inv) = ip.image_matrix.invert() {
                            let combined_mat = ip.ctm.concat(&inv);
                            let t = to_transform(&combined_mat);
                            // Check effective scale: t maps image pixels → pattern space,
                            // tile_transform maps pattern space → device space.
                            let test = t.post_concat(Transform::from_row(
                                tt_sx, tt_ky, tt_kx, tt_sy, 0.0, 0.0,
                            ));
                            let eff_sx = (test.sx * test.sx + test.ky * test.ky).sqrt();
                            let eff_sy = (test.kx * test.kx + test.sy * test.sy).sqrt();
                            if eff_sx < 0.99 || eff_sy < 0.99 {
                                // Pre-scale image to avoid sub-1.0 draw_pixmap transform.
                                // Use floor so the scaled image is smaller than the
                                // device-space tile, ensuring the adjusted scale >= 1.0.
                                let tw = (iw as f32 * eff_sx).floor().max(1.0) as u32;
                                let th = (ih as f32 * eff_sy).floor().max(1.0) as u32;
                                let scaled = bilinear_prescale(&rgba, iw, ih, tw, th);
                                // Adjust transform: pre-multiply a scale that maps new
                                // pixel coords back to original pixel coords
                                let adj = Transform::from_scale(
                                    iw as f32 / tw as f32,
                                    ih as f32 / th as f32,
                                );
                                preprocessed.push(Some(PreprocessedImage {
                                    rgba: scaled,
                                    width: tw,
                                    height: th,
                                    img_transform: t.pre_concat(adj),
                                }));
                            } else {
                                preprocessed.push(Some(PreprocessedImage {
                                    rgba,
                                    width: iw,
                                    height: ih,
                                    img_transform: t,
                                }));
                            }
                        } else {
                            preprocessed.push(None);
                        }
                    } else {
                        preprocessed.push(None);
                    }
                } else {
                    preprocessed.push(None);
                }
                // Note: only Image elements push to preprocessed, so img_idx
                // in the tile loop correctly indexes this array.
            }
        }

        for tv in tile_y_start..tile_y_end {
            for tu in tile_x_start..tile_x_end {
                let pat_offset_x = tu as f64 * params.xstep;
                let pat_offset_y = tv as f64 * params.ystep;

                let tile_transform = Transform::from_row(
                    tt_sx,
                    tt_ky,
                    tt_kx,
                    tt_sy,
                    ((pm.a * pat_offset_x + pm.c * pat_offset_y + pm.tx - dev_vp_x) * sx_f) as f32,
                    ((pm.b * pat_offset_x + pm.d * pat_offset_y + pm.ty - dev_vp_y) * sy_f) as f32,
                );

                // Clip tile elements to BBox (PDF spec 8.7.4.2)
                let bbox_clip = {
                    let bb = &params.bbox;
                    let mut bp = stet_tiny_skia::PathBuilder::new();
                    bp.move_to(bb[0] as f32, bb[1] as f32);
                    bp.line_to(bb[2] as f32, bb[1] as f32);
                    bp.line_to(bb[2] as f32, bb[3] as f32);
                    bp.line_to(bb[0] as f32, bb[3] as f32);
                    bp.close();
                    bp.finish().and_then(|sp| {
                        let mut m = Mask::new(ctx.out_w, ctx.out_h)?;
                        m.fill_path(
                            &sp,
                            stet_tiny_skia::FillRule::Winding,
                            false,
                            tile_transform,
                        );
                        Some(m)
                    })
                };
                let mut tile_clip: Option<Mask> = bbox_clip;
                let mut img_idx = 0usize;
                for elem in tile_elements {
                    let clip_ref = tile_clip.as_ref();
                    match elem {
                        DisplayElement::Clip { path, params: cp } => {
                            if let Some(sp) = build_skia_path(path) {
                                let t = to_transform(&cp.ctm);
                                let combined = t.post_concat(tile_transform);
                                let mut mask = Mask::new(ctx.out_w, ctx.out_h).expect("mask");
                                mask.fill_path(&sp, to_fill_rule(&cp.fill_rule), false, combined);
                                if let Some(prev) = tile_clip.take() {
                                    intersect_masks(&mut mask, &prev);
                                }
                                tile_clip = Some(mask);
                            }
                        }
                        DisplayElement::InitClip => {
                            tile_clip = None;
                        }
                        DisplayElement::Fill { path, params: fp } => {
                            if let Some(sp) = build_skia_path(path) {
                                let transfer = paint_transfer(
                                    &fp.transfer,
                                    fp.alpha,
                                    fp.blend_mode,
                                    ctx.transfer_suppressed,
                                );
                                let mut paint = if params.paint_type == 1 {
                                    to_paint(&transfer_color(&fp.color, transfer))
                                } else {
                                    to_paint(&transfer_color(
                                        params
                                            .underlying_color
                                            .as_ref()
                                            .unwrap_or(&DeviceColor::black()),
                                        transfer,
                                    ))
                                };
                                paint.anti_alias = false;
                                let t = to_transform(&fp.ctm);
                                let combined = t.post_concat(tile_transform);
                                let fr = to_fill_rule(&fp.fill_rule);
                                tile_buf.fill_path(&sp, &paint, fr, combined, clip_ref);
                            }
                        }
                        DisplayElement::Stroke { path, params: sp } => {
                            if let Some(skp) = build_skia_path(path) {
                                // Compose element CTM with pattern matrix so
                                // hairline_min_width sees the real device scale,
                                // not the tile's identity CTM.
                                let effective_ctm = pm.concat(&sp.ctm);
                                let mut sp_adj = sp.clone();
                                sp_adj.ctm = effective_ctm;
                                let stroke = build_stroke(&sp_adj, ctx.effective_dpi);
                                let transfer = paint_transfer(
                                    &sp.transfer,
                                    sp.alpha,
                                    sp.blend_mode,
                                    ctx.transfer_suppressed,
                                );
                                let paint = if params.paint_type == 1 {
                                    to_paint(&transfer_color(&sp.color, transfer))
                                } else {
                                    to_paint(&transfer_color(
                                        params
                                            .underlying_color
                                            .as_ref()
                                            .unwrap_or(&DeviceColor::black()),
                                        transfer,
                                    ))
                                };
                                let t = to_transform(&sp.ctm);
                                let combined = t.post_concat(tile_transform);
                                tile_buf.stroke_path(&skp, &paint, &stroke, combined, clip_ref);
                            }
                        }
                        DisplayElement::Image { .. } => {
                            if let Some(ref pi) = preprocessed[img_idx] {
                                let combined = pi.img_transform.post_concat(tile_transform);
                                if let Some(img_ref) = stet_tiny_skia::PixmapRef::from_bytes(
                                    &pi.rgba, pi.width, pi.height,
                                ) {
                                    let paint = stet_tiny_skia::PixmapPaint {
                                        opacity: 1.0,
                                        blend_mode: BlendMode::SourceOver,
                                        quality: stet_tiny_skia::FilterQuality::Nearest,
                                    };
                                    tile_buf.draw_pixmap(0, 0, img_ref, &paint, combined, clip_ref);
                                }
                            }
                            img_idx += 1;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // Composite tile_buf onto main pixmap through the fill/stroke path
    let Some(fill_skia_path) = build_skia_path(&params.path) else {
        return;
    };
    let fill_rule = to_fill_rule(&params.fill_rule);
    let mut fill_mask = Mask::new(ctx.out_w, ctx.out_h).expect("mask");
    let path_transform = viewport_transform(
        Transform::identity(),
        ctx.vp_x,
        ctx.vp_y,
        ctx.scale_x,
        ctx.scale_y,
    );
    if let Some(ref sp) = params.stroke_params {
        // Stroke pattern: expand the centerline path to a fill outline
        // using the stroke parameters (width, cap, join, miter, dash).
        // Apply dash pattern first (Path::stroke doesn't handle dashing).
        let stroke = build_stroke(sp, ctx.effective_dpi);
        let ctm_transform = to_transform(&sp.ctm);
        let combined = ctm_transform.post_concat(path_transform);
        let res_scale = stet_tiny_skia::PathStroker::compute_resolution_scale(&combined);
        let dashed;
        let stroke_path = if let Some(ref dash) = stroke.dash {
            dashed = fill_skia_path.dash(dash, res_scale);
            match dashed.as_ref() {
                Some(p) => p,
                None => &fill_skia_path,
            }
        } else {
            &fill_skia_path
        };
        if let Some(outline) = stroke_path.stroke(&stroke, res_scale) {
            fill_mask.fill_path(
                &outline,
                stet_tiny_skia::FillRule::Winding,
                !ctx.no_aa,
                combined,
            );
        }
    } else {
        fill_mask.fill_path(&fill_skia_path, fill_rule, !ctx.no_aa, path_transform);
    }

    if let Some(clip_mask) = mask_ref {
        intersect_masks(&mut fill_mask, clip_mask);
    }

    let img_paint = stet_tiny_skia::PixmapPaint::default();
    pixmap.draw_pixmap(
        0,
        0,
        tile_buf.as_ref(),
        &img_paint,
        Transform::identity(),
        Some(&fill_mask),
    );
}

/// Intersect the clip with a rectangle of the pixmap.
fn clip_to_rect(band_state: &mut BandState, rect: &ClipRect) {
    match band_state.clip_region.take() {
        None => {
            band_state.clip_region = Some(ClipRegion::rect(*rect));
        }
        Some(ClipRegion::Rect(existing, _)) => {
            band_state.clip_region = Some(ClipRegion::rect(existing.intersect(rect)));
        }
        Some(ClipRegion::Mask(mask)) => {
            let mask = band_state.clip_mask_to_rect(mask, rect);
            band_state.clip_region = Some(ClipRegion::Mask(mask));
        }
    }
}

/// The bounding box, in pixels, of the points of `path` as `transform`
/// places them, control points included: `(x0, y0, x1, y1)`. A curve lies
/// within its control points, so the path lies within the box. `None` for
/// a path with no points.
fn clip_path_point_box(path: &PsPath, transform: &Transform) -> Option<(f32, f32, f32, f32)> {
    let (mut x0, mut y0) = (f32::INFINITY, f32::INFINITY);
    let (mut x1, mut y1) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    let mut any = false;
    let mut add = |x: f64, y: f64| {
        let (x, y) = (x as f32, y as f32);
        let px = transform.sx * x + transform.kx * y + transform.tx;
        let py = transform.ky * x + transform.sy * y + transform.ty;
        x0 = x0.min(px);
        x1 = x1.max(px);
        y0 = y0.min(py);
        y1 = y1.max(py);
        any = true;
    };
    for segment in &path.segments {
        match *segment {
            PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => add(x, y),
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                add(x1, y1);
                add(x2, y2);
                add(x3, y3);
            }
            PathSegment::ClosePath => {}
        }
    }
    any.then_some((x0, y0, x1, y1))
}

/// Whether `path`, taken to pixels by `transform`, lies wholly outside a
/// `width` × `height` pixmap, so that filling it marks no pixel.
///
/// A pixel of margin is left for the rasteriser's rounding. A path with no
/// points is not a miss: it is not a clip at all, and the caller leaves the
/// clip as it was.
fn clip_path_misses_output(path: &PsPath, transform: &Transform, width: u32, height: u32) -> bool {
    // Written so that a bound that is not a number is not a miss.
    clip_path_point_box(path, transform).is_some_and(|(x0, y0, x1, y1)| {
        x1 <= -1.0 || y1 <= -1.0 || x0 >= width as f32 + 1.0 || y0 >= height as f32 + 1.0
    })
}

/// The pixels of a `width` × `height` pixmap that filling `path` can mark:
/// the box of its points, a pixel wider on every side for the rasteriser's
/// rounding. The whole pixmap if the box is not made of numbers.
fn clip_path_bounds(path: &PsPath, transform: &Transform, width: u32, height: u32) -> ClipRect {
    let Some((x0, y0, x1, y1)) = clip_path_point_box(path, transform) else {
        return ClipRect::EMPTY;
    };
    if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
        return ClipRect::whole(width, height);
    }
    // A cast from float saturates, so a far-off bound lands on an edge.
    let low = |v: f32, limit: u32| ((v.floor() - 1.0).max(0.0) as u32).min(limit);
    let high = |v: f32, limit: u32| ((v.ceil() + 1.0).max(0.0) as u32).min(limit);
    ClipRect {
        x0: low(x0, width),
        y0: low(y0, height),
        x1: high(x1, width),
        y1: high(y1, height),
    }
}

/// Unified clip path handling for both band and viewport rendering.
///
/// For band rendering (scale=1.0), includes rect fast-path and Y-bbox early exit.
/// For viewport rendering (scale!=1.0), uses the general mask path.
fn clip_path_unified(
    band_state: &mut BandState,
    path: &PsPath,
    params: &ClipParams,
    ctx: &RenderContext<'_>,
) {
    let is_unit_scale = ctx.scale_x == 1.0 && ctx.scale_y == 1.0;

    // Band-mode optimizations (scale=1.0): Y-bbox early exit and rect fast-path
    if is_unit_scale {
        let y_start = ctx.vp_y as u32;
        let x_start = ctx.vp_x as u32;

        // Y-bbox early exit: if clip path doesn't overlap this band, set empty clip
        // (only valid when CTM is identity — path coords must be in device space).
        // Skip when stroke_params is present: the path is in user space and
        // needs the stroke CTM transform, so raw Y bounds are meaningless here.
        if x_start == 0
            && params.stroke_params.is_none()
            && params.ctm.a == 1.0
            && params.ctm.d == 1.0
            && params.ctm.tx == 0.0
            && params.ctm.ty == 0.0
            && let Some(bbox) = path_y_bbox(path)
            && (bbox.y_max <= y_start as f64 || bbox.y_min >= (y_start + ctx.out_h) as f64)
        {
            if let Some(ClipRegion::Mask(mask)) = band_state.clip_region.take() {
                band_state.recycle_mask(mask);
            }
            band_state.clip_region = Some(ClipRegion::rect(ClipRect {
                x0: 0,
                y0: 0,
                x1: 0,
                y1: 0,
            }));
            return;
        }

        // Rect fast-path (only when x_start==0 and CTM is identity —
        // detect_rect uses raw path coords which are only in device space
        // when the CTM is identity)
        let ctm_is_identity = params.ctm.a == 1.0
            && params.ctm.b == 0.0
            && params.ctm.c == 0.0
            && params.ctm.d == 1.0
            && params.ctm.tx == 0.0
            && params.ctm.ty == 0.0;
        if x_start == 0
            && ctm_is_identity
            && params.stroke_params.is_none()
            && let Some(dev_rect) = detect_rect(path, ctx.out_w, u32::MAX)
        {
            let new_rect = translate_clip_rect(&dev_rect, y_start, ctx.out_h);
            clip_to_rect(band_state, &new_rect);
            return;
        }
    }

    // Nothing is let through already: no further clip changes that, so the
    // path need not be rasterised to find out.
    if let Some(ClipRegion::Rect(rect, _)) = &band_state.clip_region
        && rect.is_empty()
    {
        return;
    }

    // A clip path that lies wholly outside this pixmap lets nothing
    // through. The band-mode test above says so for a page rendered at its
    // own resolution; this says so at any scale and for any CTM, which is
    // how a viewport is rendered. Without it every clip of the page was
    // rasterised to an empty mask and intersected, for every band.
    if params.stroke_params.is_none()
        && clip_path_misses_output(path, &ctx.transform(&params.ctm), ctx.out_w, ctx.out_h)
    {
        if let Some(ClipRegion::Mask(mask)) = band_state.clip_region.take() {
            band_state.recycle_mask(mask);
        }
        band_state.clip_region = Some(ClipRegion::rect(ClipRect {
            x0: 0,
            y0: 0,
            x1: 0,
            y1: 0,
        }));
        return;
    }

    // General path: non-rectangular clip with cache + mask reuse
    let fill_rule = to_fill_rule(&params.fill_rule);
    let path_hash = clip_mask_key(path, params);

    let prev_region = band_state.clip_region.take();

    let path_mask = if let Some(cached) = band_state.clip_mask_cache.get(&path_hash) {
        Arc::clone(cached)
    } else {
        let Some(skia_path) = build_skia_path(path) else {
            band_state.clip_region = prev_region;
            return;
        };
        let mut shared = band_state.take_mask(ctx.out_w, ctx.out_h);
        let own = Arc::get_mut(&mut shared).expect("a mask from the pool is held by nothing else");
        let mask = &mut own.mask;
        if let Some(ref sp) = params.stroke_params {
            // Stroke-based clip: expand centerline to stroke outline.
            // Apply dash pattern first (Path::stroke doesn't handle dashing).
            let stroke = build_stroke(sp, ctx.effective_dpi);
            let transform = ctx.transform(&sp.ctm);
            let res_scale = stet_tiny_skia::PathStroker::compute_resolution_scale(&transform);
            let dashed;
            let stroke_path = if let Some(ref dash) = stroke.dash {
                dashed = skia_path.dash(dash, res_scale);
                match dashed.as_ref() {
                    Some(p) => p,
                    None => &skia_path,
                }
            } else {
                &skia_path
            };
            if let Some(outline) = stroke_path.stroke(&stroke, res_scale) {
                mask.fill_path(
                    &outline,
                    stet_tiny_skia::FillRule::Winding,
                    false,
                    transform,
                );
            }
            // A stroke reaches beyond the points of its centre line.
            own.bounds = ClipRect::whole(ctx.out_w, ctx.out_h);
            own.key = Some(path_hash);
        } else {
            let transform = ctx.transform(&params.ctm);
            // An edge is smooth unless another clip runs along it from the
            // other side; a clip the table does not know is hard throughout.
            let key = clip_key(path, params);
            let scale = ctx.scale_x.min(ctx.scale_y);
            let neighbours = ctx.clip_neighbours.filter(|_| !ctx.no_aa);
            let edges = neighbours.map_or(ClipEdgeState::Hard, |n| n.edges(key, scale));
            // The pieces that lie over a neighbour painted earlier, if the
            // neighbours' colour is still to be carried across to them.
            let mut over = neighbours
                .filter(|_| {
                    !matches!(edges, ClipEdgeState::Hard)
                        && !band_state.clip_meetings.carried.contains(&key)
                        && !band_state.clip_meetings.pixels.contains_key(&key)
                })
                .map(|n| {
                    n.lying_over(key, scale, rows_in_reach(ctx, CARRY_REACH))
                        .peekable()
                });
            let carrying = over.as_mut().is_some_and(|pieces| pieces.peek().is_some());
            match edges {
                ClipEdgeState::Hard => {
                    mask.fill_path(&skia_path, fill_rule, false, transform);
                }
                ClipEdgeState::Smooth if !carrying => {
                    mask.fill_path(&skia_path, fill_rule, true, transform);
                }
                ClipEdgeState::Smooth | ClipEdgeState::Mixed { .. } => {
                    mask.fill_path(&skia_path, fill_rule, true, transform);
                    let mut hard = band_state.take_mask(ctx.out_w, ctx.out_h);
                    let hard_own = Arc::get_mut(&mut hard)
                        .expect("a mask from the pool is held by nothing else");
                    hard_own
                        .mask
                        .fill_path(&skia_path, fill_rule, false, transform);
                    if let ClipEdgeState::Mixed { met, scale } = edges {
                        harden_met_edges(mask, &hard_own.mask, met, scale, ctx);
                    }
                    if carrying && let Some(pieces) = over {
                        let pixels = pixels_to_carry(mask, &hard_own.mask, pieces, ctx);
                        band_state.clip_meetings.pixels.insert(key, pixels);
                    }
                    hard_own.bounds = clip_path_bounds(path, &transform, ctx.out_w, ctx.out_h);
                    band_state.recycle_mask(hard);
                }
            }
            own.bounds = clip_path_bounds(path, &transform, ctx.out_w, ctx.out_h);
            own.key = Some(path_hash);
        }
        debug_assert!(
            own.is_zero_outside_bounds(),
            "a clip path marked a pixel outside the box of its points"
        );
        band_state.cache_on_second_sight(path_hash, &shared);
        shared
    };

    // A path with colour still to be carried across its edges has it
    // carried before the next paint.
    if !band_state.clip_meetings.pixels.is_empty() && params.stroke_params.is_none() {
        let key = clip_key(path, params);
        if band_state.clip_meetings.pixels.contains_key(&key) {
            band_state.clip_meetings.waiting.push(key);
        }
    }

    match prev_region {
        None => {
            band_state.clip_region = Some(ClipRegion::Mask(path_mask));
        }
        Some(ClipRegion::Rect(rect, _)) => {
            if rect.is_empty() {
                band_state.recycle_mask(path_mask);
                // Intersection with empty clip is still empty — preserve empty state.
                // Without this, clip_region stays None (= no clip = paint everything).
                band_state.clip_region = Some(ClipRegion::rect(rect));
            } else {
                let mask = band_state.clip_mask_to_rect(path_mask, &rect);
                band_state.clip_region = Some(ClipRegion::Mask(mask));
            }
        }
        Some(ClipRegion::Mask(existing)) => {
            let mask = band_state.intersect_clip_masks(existing, path_mask);
            band_state.clip_region = Some(ClipRegion::Mask(mask));
        }
    }
}
// Only compiled with the `ps-device` feature. The trait lives in `stet-core`
// and hands the device the live interpreter `Context` at end of job, so
// implementing it links the PostScript VM. A consumer that only rasterizes a
// display list needs none of that — see the feature comment in Cargo.toml.
#[cfg(feature = "ps-device")]
impl OutputDevice for SkiaDevice {
    fn fill_path(&mut self, path: &PsPath, params: &FillParams) {
        self.ensure_full_pixmap();
        let Some(skia_path) = build_skia_path(path) else {
            return;
        };
        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        let mut temp_mask = None;
        let Some(mask_ref) = resolve_clip_mask(&self.clip_region, &mut temp_mask, w, h) else {
            return; // empty clip
        };

        let transfer = paint_transfer(&params.transfer, params.alpha, params.blend_mode, false);
        let paint = to_paint_alpha(
            &transfer_color(&params.color, transfer),
            params.alpha,
            params.blend_mode,
            self.no_aa,
        );
        let transform = to_transform(&params.ctm);
        let fill_rule = to_fill_rule(&params.fill_rule);

        self.pixmap
            .fill_path(&skia_path, &paint, fill_rule, transform, mask_ref);
    }

    fn stroke_path(&mut self, path: &PsPath, params: &StrokeParams) {
        self.ensure_full_pixmap();
        let stroke = build_stroke(params, self.dpi);
        let adjusted;
        let draw_path =
            if params.stroke_adjust && stroke.width <= 2.0 && ctm_is_device_space(&params.ctm) {
                adjusted =
                    stroke_adjust_path_viewport(path, stroke.width as f64, 1.0, 1.0, 0.0, 0.0);
                &adjusted
            } else {
                path
            };
        let Some(skia_path) = build_skia_path(draw_path) else {
            return;
        };
        let transfer = paint_transfer(&params.transfer, params.alpha, params.blend_mode, false);
        let paint = to_paint_alpha(
            &transfer_color(&params.color, transfer),
            params.alpha,
            params.blend_mode,
            self.no_aa,
        );
        let transform = to_transform(&params.ctm);

        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        let mut temp_mask = None;
        let Some(mask_ref) = resolve_clip_mask(&self.clip_region, &mut temp_mask, w, h) else {
            return; // empty clip
        };

        self.pixmap
            .stroke_path(&skia_path, &paint, &stroke, transform, mask_ref);
    }

    fn clip_path(&mut self, path: &PsPath, params: &ClipParams) {
        self.ensure_full_pixmap();
        let (w, h) = (self.pixmap.width(), self.pixmap.height());

        // Fast path: detect axis-aligned rectangle
        if let Some(new_rect) = detect_rect(path, w, h) {
            match self.clip_region.take() {
                None => {
                    self.clip_region = Some(ClipRegion::rect(new_rect));
                }
                Some(ClipRegion::Rect(existing, _)) => {
                    // O(1) rect-rect intersection
                    self.clip_region = Some(ClipRegion::rect(existing.intersect(&new_rect)));
                }
                Some(ClipRegion::Mask(mask)) => {
                    // Zero mask pixels outside rect
                    let mut mask = ClipMask::into_mask(mask);
                    intersect_mask_with_rect(&mut mask, &new_rect, w, h);
                    self.clip_region = Some(ClipRegion::mask(mask));
                }
            }
            return;
        }

        // Slow path: non-rectangular clip with mask caching + allocation reuse.
        let fill_rule = to_fill_rule(&params.fill_rule);
        let path_hash = hash_clip_path(path, &params.fill_rule);
        let prev_region = self.clip_region.take();

        // Reuse a spare mask buffer if available (avoids alloc/dealloc per tile).
        macro_rules! take_spare {
            ($self:expr, $w:expr, $h:expr) => {
                $self
                    .spare_mask
                    .take()
                    .unwrap_or_else(|| Mask::new($w, $h).expect("Failed to create mask"))
            };
        }

        // Try cache first; rasterize only on miss
        let path_mask = if let Some(cached) = self.clip_mask_cache.get(&path_hash) {
            // Cache hit: copy cached data into reused buffer (memcpy, no alloc)
            let mut mask = take_spare!(self, w, h);
            mask.data_mut().copy_from_slice(cached.data());
            mask
        } else {
            let Some(skia_path) = build_skia_path(path) else {
                self.clip_region = prev_region;
                return;
            };
            let transform = to_transform(&params.ctm);
            let mut mask = take_spare!(self, w, h);
            mask.data_mut().fill(0); // zero before rasterizing (spare may have old data)
            mask.fill_path(&skia_path, fill_rule, false, transform);
            // Cache on second sight: first time just record, second time store
            if !self.clip_mask_seen.insert(path_hash) {
                // Seen before — cache it (this clone only happens once per unique path)
                if self.clip_mask_cache.len() >= clip_mask_cache_capacity(mask.data().len()) {
                    self.clip_mask_cache.clear();
                }
                self.clip_mask_cache.insert(path_hash, mask.clone());
            }
            mask
        };

        match prev_region {
            None => {
                self.clip_region = Some(ClipRegion::mask(path_mask));
            }
            Some(ClipRegion::Rect(rect, _)) => {
                if rect.is_empty() {
                    self.spare_mask = Some(path_mask); // recycle
                } else {
                    let mut mask = path_mask;
                    intersect_mask_with_rect(&mut mask, &rect, w, h);
                    self.clip_region = Some(ClipRegion::mask(mask));
                }
            }
            Some(ClipRegion::Mask(existing)) => {
                let mut existing = ClipMask::into_mask(existing);
                intersect_masks(&mut existing, &path_mask);
                self.spare_mask = Some(path_mask); // recycle the copy
                self.clip_region = Some(ClipRegion::mask(existing));
            }
        }
    }

    fn init_clip(&mut self) {
        if let Some(ClipRegion::Mask(mask)) = self.clip_region.take() {
            self.spare_mask = Some(ClipMask::into_mask(mask));
        }
        self.clip_region = None;
    }

    fn erase_page(&mut self) {
        // The pixmap holds only what the direct paint methods draw
        // (`replay_to_device`, for `flushpage`); `replay_and_show` renders
        // each page from its own clear bands. Clear it, as a band starts:
        // `show_page` puts it on paper.
        self.pixmap.fill(Color::TRANSPARENT);
        if let Some(ClipRegion::Mask(mask)) = self.clip_region.take() {
            self.spare_mask = Some(ClipMask::into_mask(mask));
        }
        self.clip_region = None;
    }

    fn show_page(&mut self, output_path: &str) -> Result<(), String> {
        let w = self.pixmap.width();
        let h = self.pixmap.height();
        // Composite onto white background (or keep it transparent) before output
        finish_page_pixels(self.pixmap.data_mut(), self.page_background);
        let mut sink = self.sink_factory.create_sink(output_path)?;
        sink.begin_page(w, h)?;
        sink.write_rows(self.pixmap.data(), h)?;
        sink.end_page()
    }

    fn draw_image(&mut self, sample_data: &[u8], params: &ImageParams) {
        self.ensure_full_pixmap();
        let w = params.width;
        let h = params.height;
        if w == 0 || h == 0 {
            return;
        }
        let Some(samples) = params.samples(sample_data) else {
            return;
        };
        let sample_data: &[u8] = &samples;
        let rgba_data = image_to_rgba(
            sample_data,
            params,
            self.render_icc_cache.as_ref(),
            false,
            paint_transfer(&params.transfer, params.alpha, params.blend_mode, false),
        );
        let expected = (w * h * 4) as usize;
        if rgba_data.len() < expected {
            return;
        }

        let Some(image_inv) = params.image_matrix.invert() else {
            return;
        };
        let combined = params.ctm.concat(&image_inv);
        let raw_transform = enforce_min_image_size(to_transform(&combined), w, h);

        let prescaled = prescale_image(&rgba_data, w, h, raw_transform, params.interpolate);
        let (img_data, img_w, img_h, transform) = match &prescaled {
            Some((data, pw, ph, t)) => (data.as_slice(), *pw, *ph, *t),
            None => (rgba_data.as_slice(), w, h, raw_transform),
        };

        let Some(img_pixmap) = stet_tiny_skia::PixmapRef::from_bytes(img_data, img_w, img_h) else {
            return;
        };

        let (pw, ph) = (self.pixmap.width(), self.pixmap.height());
        let mut temp_mask = None;
        let Some(mask_ref) = resolve_clip_mask(&self.clip_region, &mut temp_mask, pw, ph) else {
            return;
        };

        let paint = stet_tiny_skia::PixmapPaint {
            quality: image_filter_quality(transform, params.interpolate),
            opacity: params.alpha as f32,
            blend_mode: u8_to_blend_mode(params.blend_mode),
        };
        self.pixmap
            .draw_pixmap(0, 0, img_pixmap, &paint, transform, mask_ref);
    }

    fn paint_axial_shading(&mut self, params: &AxialShadingParams) {
        self.ensure_full_pixmap();
        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        let mut temp_mask = None;
        let Some(mask_ref) = resolve_clip_mask(&self.clip_region, &mut temp_mask, w, h) else {
            return;
        };
        render_axial_shading(
            &mut self.pixmap,
            params,
            0.0,
            0.0,
            1.0,
            1.0,
            mask_ref,
            self.no_aa,
            None,
            None,
            paint_transfer(&params.transfer, params.alpha, params.blend_mode, false),
        );
    }

    fn paint_radial_shading(&mut self, params: &RadialShadingParams) {
        self.ensure_full_pixmap();
        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        let mut temp_mask = None;
        let Some(mask_ref) = resolve_clip_mask(&self.clip_region, &mut temp_mask, w, h) else {
            return;
        };
        render_radial_shading(
            &mut self.pixmap,
            params,
            0.0,
            0.0,
            1.0,
            1.0,
            mask_ref,
            self.no_aa,
            None,
            None,
            paint_transfer(&params.transfer, params.alpha, params.blend_mode, false),
        );
    }

    fn paint_mesh_shading(&mut self, params: &MeshShadingParams) {
        self.ensure_full_pixmap();
        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        let mut temp_mask = None;
        let Some(mask_ref) = resolve_clip_mask(&self.clip_region, &mut temp_mask, w, h) else {
            return;
        };
        render_mesh_shading(
            &mut self.pixmap,
            params,
            0.0,
            0.0,
            1.0,
            1.0,
            mask_ref,
            None,
            None,
            None,
            paint_transfer(&params.transfer, params.alpha, params.blend_mode, false),
            None,
            None,
            None,
        );
    }

    fn paint_patch_shading(&mut self, params: &PatchShadingParams) {
        self.ensure_full_pixmap();
        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        let mut temp_mask = None;
        let Some(mask_ref) = resolve_clip_mask(&self.clip_region, &mut temp_mask, w, h) else {
            return;
        };
        render_patch_shading(
            &mut self.pixmap,
            params,
            0.0,
            0.0,
            1.0,
            1.0,
            mask_ref,
            None,
            None,
            None,
            paint_transfer(&params.transfer, params.alpha, params.blend_mode, false),
            None,
        );
    }

    fn paint_pattern_fill(&mut self, params: &stet_graphics::device::PatternFillParams) {
        self.ensure_full_pixmap();
        let w = self.pixmap.width();
        let h = self.pixmap.height();
        let mut band_state = BandState {
            clip_region: self.clip_region.take(),
            spare_mask: self.spare_mask.take(),
            clip_mask_cache: HashMap::new(),
            clip_mask_seen: HashSet::new(),
            clip_meetings: ClipMeetings::default(),
            stroke_run: StrokeRun::default(),
            mask_pool: Vec::new(),
            cmyk_buffer: None,
            op_bg_snapshot: None,
            op_touched: None,
            spot_mask: None,
        };
        {
            let ctx = RenderContext {
                vp_x: 0.0,
                vp_y: 0.0,
                scale_x: 1.0,
                scale_y: 1.0,
                out_w: w,
                out_h: h,
                effective_dpi: self.dpi,
                icc: None,
                image_cache: None,
                preprocessed: None,
                elem_idx: 0,
                no_aa: self.no_aa,
                opm_zero_transparent: false,
                knockout_painter_pass: KnockoutPainterPass::None,
                parent_group_isolated: false,
                blending_cmyk: false,
                alpha_extraction_pass: false,
                layer_set: &self.layer_set,
                clip_neighbours: None,
                mesh_crowd: None,
                enclosing_clip: None,
                transfer_suppressed: false,
            };
            render_pattern_fill(&mut self.pixmap, &mut band_state, params, &ctx);
        }
        self.clip_region = band_state.clip_region.take();
        if let Some(mask) = band_state.spare_mask.take() {
            self.spare_mask = Some(mask);
        }
    }

    fn page_size(&self) -> (u32, u32) {
        (self.page_w, self.page_h)
    }

    fn replay_and_show(&mut self, list: DisplayList, output_path: &str) -> Result<(), String> {
        // Wait for any previous background render to complete
        self.join_pending()?;

        let (page_w, page_h) = self.page_size();

        // Audit mode: re-render through the viewport pipeline so visual tests
        // can catch viewport-only bugs against the same baselines. Same
        // `render_element`, same display list — differs only in how culling
        // and epochs are computed.
        if self.use_viewport_path {
            let icc_cache = build_icc_cache_for_list_with_bpc(
                &list,
                self.system_cmyk_bytes.as_ref(),
                false,
                self.bpc_mode,
            );
            let rgba = render_to_rgba_viewport(
                &list,
                page_w,
                page_h,
                self.dpi,
                Some(&icc_cache),
                self.no_aa,
            );
            let mut sink = self.sink_factory.create_sink(output_path)?;
            sink.begin_page(page_w, page_h)?;
            sink.write_rows(&rgba, page_h)?;
            sink.end_page()?;
            return Ok(());
        }

        let band_h = select_band_height(page_w, page_h);

        // Build ICC cache for this page's display list
        let icc_cache = build_icc_cache_for_list_with_bpc(
            &list,
            self.system_cmyk_bytes.as_ref(),
            false,
            self.bpc_mode,
        );

        // Every page renders banded, however small — a single band if it
        // fits — from clear bands, as the library's render functions do.
        // Drawing small pages into `self.pixmap` instead put them on
        // whatever it held: white paper (so blend modes blended with it),
        // the page before a `copypage`, or a `flushpage` replay.
        //
        // Shrink self.pixmap to free memory — the bands have their own
        // pixmaps. This avoids holding a multi-GB full-page buffer during
        // rendering.
        if self.pixmap.width() > 1 {
            self.pixmap = Pixmap::new(1, 1).expect("Failed to create placeholder pixmap");
        }

        // Create the sink for this page before spawning background work
        let mut sink = self.sink_factory.create_sink(output_path)?;
        let dpi = self.dpi;
        let layer_set = self.layer_set.clone();

        #[cfg(feature = "parallel")]
        {
            // Spawn banded rendering on rayon's thread pool, overlapping with
            // interpretation of the next page. Using rayon::spawn avoids OS thread
            // creation overhead and keeps work on the warmed-up pool.
            let no_aa = self.no_aa;
            let page_background = self.page_background;
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            rayon::spawn(move || {
                let result = render_banded_to_sink(
                    page_w,
                    page_h,
                    band_h,
                    dpi,
                    &list,
                    &mut *sink,
                    &icc_cache,
                    no_aa,
                    page_background,
                    &layer_set,
                );
                let _ = tx.send(result);
            });
            self.pending_render = Some(rx);
        }
        #[cfg(not(feature = "parallel"))]
        {
            render_banded_to_sink(
                page_w,
                page_h,
                band_h,
                dpi,
                &list,
                &mut *sink,
                &icc_cache,
                self.no_aa,
                self.page_background,
                &layer_set,
            )?;
        }

        Ok(())
    }

    fn finish(&mut self) -> Result<(), String> {
        self.join_pending()
    }
}

#[cfg(feature = "ps-device")]
impl Drop for SkiaDevice {
    fn drop(&mut self) {
        // Safety net: ensure background render completes before device is destroyed.
        if let Some(rx) = self.pending_render.take() {
            let _ = rx.recv();
        }
    }
}

#[cfg(feature = "ps-device")]
impl SkiaDevice {
    /// Wait for the pending background render to complete, if any.
    fn join_pending(&mut self) -> Result<(), String> {
        if let Some(rx) = self.pending_render.take() {
            match rx.recv() {
                Ok(result) => result?,
                Err(_) => return Err("Background render task failed".to_string()),
            }
        }
        Ok(())
    }
}

/// Returns true if any descendant transparency group declares an explicit
/// `/CS DeviceCMYK`. The renderer uses this to decide whether to allocate a
/// parallel CMYK buffer for the band/page so that compositing inside CMYK
/// groups can read the exact backdrop CMYK rather than rounding-trip via sRGB.
fn has_cmyk_group(list: &DisplayList) -> bool {
    use stet_graphics::display_list::GroupColorSpace;
    for elem in list.elements() {
        match elem {
            DisplayElement::Group { elements, params } => {
                if params.color_space == GroupColorSpace::DeviceCMYK {
                    return true;
                }
                if has_cmyk_group(elements) {
                    return true;
                }
            }
            DisplayElement::SoftMasked { content, mask, .. } => {
                if has_cmyk_group(content) || has_cmyk_group(mask) {
                    return true;
                }
            }
            DisplayElement::OcgGroup { elements, .. } if has_cmyk_group(elements) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Returns true if every visible element in `elements` is a `Fill` whose
/// color carries `native_cmyk`. Clip and `InitClip` ops are skipped (they
/// don't paint). Returns `false` for any other shape (shadings, images,
/// patterns, nested groups, etc.) where the inner CMYK buffer would be
/// derived from sRGB via the lossy `interpolate_cmyk_from_stops` /
/// `(1-r,1-g,1-b,0)` inverse rather than tracked from the source CMYK.
fn group_only_native_cmyk_fills(elements: &DisplayList) -> bool {
    let mut found_paint = false;
    for elem in elements.elements() {
        match elem {
            DisplayElement::InitClip => continue,
            DisplayElement::Clip { .. } => continue,
            // Paint nothing; must not change which blend path a group takes.
            // A PostScript `show` records a `Text` beside its glyph fills,
            // and the fills are what this checks — so text in a CMYK group
            // used to send the whole group to sRGB blending.
            DisplayElement::Text { .. } | DisplayElement::TextRun { .. } => continue,
            DisplayElement::Fill { params, .. } => {
                if params.color.native_cmyk.is_none() {
                    return false;
                }
                found_paint = true;
            }
            DisplayElement::Stroke { params, .. } => {
                // Strokes write a single CMYK value per painted pixel just
                // like fills, so the parallel CMYK buffer stays in sync with
                // the pixmap. Including strokes here is required by GWG 16.1
                // painters whose X path is both filled and stroked with the
                // same registration color.
                if params.color.native_cmyk.is_none() {
                    return false;
                }
                found_paint = true;
            }
            _ => return false,
        }
    }
    found_paint
}

/// Stronger predicate: returns `true` when every paint operation in `elements`
/// supplies its color directly as CMYK with one CMYK value per painted pixel
/// — i.e. the parallel CMYK buffer is *guaranteed* to match the rendered
/// pixmap on a per-pixel basis. When this holds, the per-pixel CMYK
/// composite-back can run safely.
///
/// Importantly, this excludes **shadings** even when their declared color
/// space is DeviceCMYK. The pixmap rasterizer interpolates the per-stop
/// `.color` (RGB) linearly across the gradient via [`build_gradient_lut`],
/// while [`interpolate_cmyk_from_stops`] interpolates the per-stop CMYK
/// `raw_components` linearly. Because the system CMYK ICC profile is
/// non-linear, the two interpolation strategies produce different intermediate
/// colors at each gradient pixel — the buffer no longer represents what the
/// pixmap shows, and feeding that into the composite-back yields visibly
/// shifted colors. Until the per-pixel rasterizer is taught to interpolate
/// CMYK directly (or the buffer is filled by ICC-reversing the pixmap), keep
/// shadings on the existing sRGB compositing path.
///
/// Recurses into nested groups and soft masks. Returns `false` if the group
/// contains no paint operations at all (so the composite-back has no work).
fn group_content_is_native_cmyk(elements: &DisplayList) -> bool {
    let mut found_paint = false;
    for elem in elements.elements() {
        match elem {
            DisplayElement::InitClip => continue,
            DisplayElement::Clip { .. } => continue,
            DisplayElement::Text { .. } => continue,
            DisplayElement::TextRun { .. } => continue,
            DisplayElement::ErasePage => continue,
            DisplayElement::Fill { params, .. } => {
                if params.color.native_cmyk.is_none() {
                    return false;
                }
                found_paint = true;
            }
            DisplayElement::Stroke { params, .. } => {
                if params.color.native_cmyk.is_none() {
                    return false;
                }
                found_paint = true;
            }
            DisplayElement::Image { params, .. } => {
                if !is_cmyk_color_space(&params.color_space) {
                    return false;
                }
                found_paint = true;
            }
            DisplayElement::AxialShading { .. }
            | DisplayElement::RadialShading { .. }
            | DisplayElement::MeshShading { .. }
            | DisplayElement::PatchShading { .. } => {
                // See doc comment above: shading interpolation strategies
                // diverge between pixmap and buffer.
                return false;
            }
            DisplayElement::PatternFill { .. } => {
                // Pattern tiles render through their own BandState with
                // `cmyk_buffer: None`, so the parallel CMYK buffer can't track
                // per-tile source CMYK. Treat patterns as non-CMYK content.
                return false;
            }
            DisplayElement::Group { elements: sub, .. } => {
                if !group_content_is_native_cmyk(sub) {
                    return false;
                }
                found_paint = true;
            }
            DisplayElement::SoftMasked { .. } => {
                // Soft masks apply a per-pixel alpha modulation that the
                // parallel CMYK buffer cannot represent: the buffer holds raw
                // source CMYK while the pixmap holds the soft-masked blend
                // (`backdrop * (1 − mask) + source * mask`). Running
                // `composite_non_isolated_cmyk` over a soft-masked region
                // would feed the unmodulated source CMYK into the blend
                // formula and produce the wrong result for any non-Normal
                // parent blend mode (5310.pdf phone highlight regression).
                // Fall back to the sRGB contribution-extraction path, which
                // handles soft masks correctly.
                return false;
            }
            DisplayElement::OcgGroup { elements: sub, .. } => {
                if !group_content_is_native_cmyk(sub) {
                    return false;
                }
                found_paint = true;
            }
            _ => return false,
        }
    }
    found_paint
}

/// True when `list` is a flat sequence of native-CMYK Fill/Stroke paints
/// with Normal blend and full opacity — i.e. the cmyk_buffer's content
/// faithfully represents what the pixmap shows. Used by `render_soft_masked`
/// to decide whether to interpolate the mask blend in CMYK (ICC→sRGB).
/// Rejects Group/SoftMasked/Image/Shading/Pattern and any blend-mode-modulated
/// paint because those would diverge from the parallel CMYK snapshot.
fn content_list_is_simple_native_cmyk(list: &DisplayList) -> bool {
    let mut found_paint = false;
    for elem in list.elements() {
        match elem {
            DisplayElement::InitClip
            | DisplayElement::Clip { .. }
            | DisplayElement::Text { .. }
            | DisplayElement::TextRun { .. }
            | DisplayElement::ErasePage => continue,
            DisplayElement::Fill { params, .. } => {
                if params.color.native_cmyk.is_none() {
                    return false;
                }
                if params.blend_mode != 0 || params.alpha != 1.0 {
                    return false;
                }
                found_paint = true;
            }
            DisplayElement::Stroke { params, .. } => {
                if params.color.native_cmyk.is_none() {
                    return false;
                }
                if params.blend_mode != 0 || params.alpha != 1.0 {
                    return false;
                }
                found_paint = true;
            }
            // Recurse into a transparency Group only when the group itself is
            // Normal-blend / full-opacity AND its contents are themselves
            // simple native CMYK. This lets gradient-feather-style content
            // (a Group wrapping a single CMYK fill, GWG 16.11) qualify for
            // CMYK-domain mask blending while the prior outer-glow C
            // regression (a Group wrapping a Screen-blend white rect, GWG
            // 16.10) still gets rejected on the inner blend_mode check.
            DisplayElement::Group { params, elements } => {
                if params.blend_mode != 0 || params.alpha != 1.0 {
                    return false;
                }
                if !content_list_is_simple_native_cmyk(elements) {
                    return false;
                }
                // A Group whose contents are all clip/text without paint
                // adds no paint of its own; don't flip `found_paint` here —
                // the recursive call already counted any inner paints.
                if elements.elements().iter().any(|e| {
                    matches!(
                        e,
                        DisplayElement::Fill { .. } | DisplayElement::Stroke { .. }
                    )
                }) {
                    found_paint = true;
                }
            }
            _ => return false,
        }
    }
    found_paint
}

/// Whether rendering a page needs the page-level CMYK buffer: overprint
/// simulation, an explicit DeviceCMYK page-level transparency group (PDF
/// spec §11.6.7), or any descendant group that declares its own DeviceCMYK
/// transparency colour space.
///
/// Every entry point that starts a page must allocate the buffer from this
/// one rule. The PostScript device's single-band path once built its own
/// `BandState` without it, so overprint silently turned off whenever a page
/// was small enough not to be banded — PostScript overprint then depended on
/// the page size and resolution.
fn page_needs_cmyk_buffer(list: &DisplayList) -> bool {
    has_overprint_elements(list)
        || list.page_group_color_space() == stet_graphics::display_list::GroupColorSpace::DeviceCMYK
        || has_cmyk_group(list)
}

/// Scan a display list for any overprint fill/stroke elements that need CMYK simulation.
fn has_overprint_elements(list: &DisplayList) -> bool {
    for elem in list.elements() {
        match elem {
            DisplayElement::Fill { params, .. } => {
                if params.overprint {
                    return true;
                }
            }
            DisplayElement::Stroke { params, .. } => {
                if params.overprint {
                    return true;
                }
            }
            DisplayElement::Image { params, .. } => {
                if params.overprint {
                    return true;
                }
            }
            DisplayElement::AxialShading { params } => {
                if params.overprint {
                    return true;
                }
            }
            DisplayElement::RadialShading { params } => {
                if params.overprint {
                    return true;
                }
            }
            DisplayElement::MeshShading { params } => {
                if params.overprint {
                    return true;
                }
            }
            DisplayElement::PatchShading { params } => {
                if params.overprint {
                    return true;
                }
            }
            DisplayElement::Group { elements, .. } => {
                if has_overprint_elements(elements) {
                    return true;
                }
            }
            DisplayElement::SoftMasked { content, mask, .. } => {
                if has_overprint_elements(content) || has_overprint_elements(mask) {
                    return true;
                }
            }
            DisplayElement::OcgGroup { elements, .. } if has_overprint_elements(elements) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Render an overprint fill: rasterize path to coverage mask, then composite
/// at the CMYK level, converting the result to RGB for the pixmap.
#[expect(clippy::too_many_arguments)]
fn render_overprint_fill(
    pixmap: &mut Pixmap,
    cmyk_buf: &mut [f32],
    op_bg: &mut [u8],
    op_touched: &mut [u8],
    spot_mask: &[u8],
    band_state: &mut BandState,
    path: &PsPath,
    params: &FillParams,
    vp_x: f32,
    vp_y: f32,
    scale_x: f32,
    scale_y: f32,
    out_w: u32,
    out_h: u32,
    icc: Option<&IccCache>,
    no_aa: bool,
    transfer: Option<&TransferState>,
) {
    // Overprint re-converts the composited CMYK with the painting
    // element's intent.
    let intent = stet_graphics::icc::intent_from_byte(params.rendering_intent);
    let Some(skia_path) = build_skia_path(path) else {
        return;
    };
    let fill_rule = to_fill_rule(&params.fill_rule);

    let mut coverage_mask = match Mask::new(out_w, out_h) {
        Some(m) => m,
        None => return,
    };
    let transform = viewport_transform(to_transform(&params.ctm), vp_x, vp_y, scale_x, scale_y);
    coverage_mask.fill_path(&skia_path, fill_rule, !no_aa, transform);

    // Compute path bbox for constrained iteration
    let (bbox_x0, bbox_y0, bbox_x1, bbox_y1) =
        path_device_bbox(&skia_path, transform, out_w, out_h);

    // Intersect with clip mask
    let clip_coverage: Option<&[u8]> = match &band_state.clip_region {
        None => None,
        Some(ClipRegion::Rect(r, _)) => {
            // Only zero coverage within the path bbox (not the full page)
            let data = coverage_mask.data_mut();
            let stride = out_w as usize;
            for y in bbox_y0..bbox_y1 {
                let row_start = y * stride;
                for x in bbox_x0..bbox_x1 {
                    let yu = y as u32;
                    let xu = x as u32;
                    if yu < r.y0 || yu >= r.y1 || xu < r.x0 || xu >= r.x1 {
                        data[row_start + x] = 0;
                    }
                }
            }
            None
        }
        Some(ClipRegion::Mask(clip_mask)) => Some(clip_mask.data()),
    };

    // Custom spot paints (Separation/DeviceN whose named colorants don't include
    // any process channel) go to a separation plate, not CMYK. In the composite
    // preview we layer the spot's alt-CMYK onto the pixmap via multiplicative
    // ink stacking and leave the cmyk_buffer untouched — otherwise a later OPM 1
    // overprint would see the spot's alt-CMYK as "backdrop" and knock it out.
    let is_custom_spot = params.painted_channels == 0 && !params.is_device_cmyk;

    // Source CMYK preference: for paints with a process colorant in the mix
    // (Separation /Black, DeviceN [Black, …]), prefer `process_cmyk` — it
    // carries the named-colorant tint at full f64 precision (e.g. `(0, 0, 0,
    // 0.5)` for 50% /Black), matching what `update_cmyk_buffer_for_fill` writes
    // into the process buffer. Without this, the X paint reads native (e.g.
    // 0.502 from an 8-bit-quantized sampled Function) while the BG wrote
    // process (0.500), the per-pixel delta clears the 1e-4 no-op skip
    // threshold, and the X over-paints the spot backdrop with plain ICC-grey
    // (GWG 3.0 swatches c/i, "50% sep. black over spot").
    //
    // Custom spots (no process colorant) keep reading `native_cmyk` — that's
    // the spot's visual alt-CMYK representation, while `process_cmyk` is
    // `(0, 0, 0, 0)` for pure spots (the process buffer should not record
    // their tint). Falling back to native here keeps spot-coloured text
    // visible (1307.pdf "Business of the Meeting" in PANTONE 7427 C).
    let (src_c, src_m, src_y, src_k) = if !is_custom_spot && let Some(c) = params.color.process_cmyk
    {
        c
    } else if let Some(c) = params.color.native_cmyk {
        c
    } else {
        let r = params.color.r;
        let g = params.color.g;
        let b = params.color.b;
        (1.0 - r, 1.0 - g, 1.0 - b, 0.0)
    };

    let mut channels = params.painted_channels;
    // Non-CMYK fills (painted_channels=0, e.g. Separation spot colors, RGB, Gray)
    // replace all color at each pixel — update all CMYK channels to keep buffer in sync.
    if channels == 0 {
        channels = stet_graphics::device::CMYK_ALL;
    }
    // OPM 1 per-pixel zero filtering only applies to DeviceCMYK, not DeviceN/Separation
    if params.overprint_mode == 1
        && channels == stet_graphics::device::CMYK_ALL
        && params.is_device_cmyk
    {
        channels = 0;
        if src_c != 0.0 {
            channels |= stet_graphics::device::CMYK_C;
        }
        if src_m != 0.0 {
            channels |= stet_graphics::device::CMYK_M;
        }
        if src_y != 0.0 {
            channels |= stet_graphics::device::CMYK_Y;
        }
        if src_k != 0.0 {
            channels |= stet_graphics::device::CMYK_K;
        }
        // PDF 1.7 §7.6.4.5: OPM 1 with /op true preserves zero-source
        // components — leave `channels = 0` for an all-zero CMYK source only
        // when the gstate signals "strict overprint": /OPM and /op|/OP were
        // set together in the same ExtGState dict (as Adobe Illustrator
        // emits) OR /OP and /op were paired in one dict (legacy old-style
        // overprint, e.g. GWG 12.0 White Overprint where /GS6 sets both).
        // When the current /op was set standalone and OPM was merely
        // inherited (e.g. 2495.pdf page 5 page-icon, where /R20 has only
        // /op and OPM=1 came from /R11), fall back to legacy knockout so
        // a `0 0 0 0 k` paint still acts as a white knockout.
        if channels == 0 && !params.opm_paired {
            channels = stet_graphics::device::CMYK_ALL;
        }
    }

    // Bulk tiny-skia fast path for the plain CMYK_ALL replace case. Skipped
    // only for K-only DeviceCMYK paints under OPM 0 (C=M=Y=0, any K) because
    // those match the Black plate of a DeviceN [Black, spot] backdrop and
    // need the per-pixel no-op-delta skip to preserve spot-derived colour —
    // the bulk fill_path here would otherwise wipe the spot. Other CMYK
    // overprints (teal, full-colour, etc.) stay on the fast path to avoid
    // AA drift vs the non-overprint rasteriser.
    let is_k_only_cmyk = params.is_device_cmyk
        && params.overprint_mode == 0
        && src_c == 0.0
        && src_m == 0.0
        && src_y == 0.0;
    if channels == stet_graphics::device::CMYK_ALL && !is_custom_spot && !is_k_only_cmyk {
        let cov_data = coverage_mask.data();
        let stride = out_w as usize;
        for y in bbox_y0..bbox_y1 {
            for x in bbox_x0..bbox_x1 {
                let mi = y * stride + x;
                let mut cov = cov_data[mi] as f32 / 255.0;
                if let Some(clip) = clip_coverage {
                    cov *= clip[mi] as f32 / 255.0;
                }
                if cov > 0.0 {
                    let ci = mi * 4;
                    cmyk_buf[ci] = src_c as f32;
                    cmyk_buf[ci + 1] = src_m as f32;
                    cmyk_buf[ci + 2] = src_y as f32;
                    cmyk_buf[ci + 3] = src_k as f32;
                }
            }
        }
        let mut temp_mask = None;
        let Some(mask_ref) =
            resolve_clip_mask(&band_state.clip_region, &mut temp_mask, out_w, out_h)
        else {
            return;
        };
        let paint = to_paint_alpha(
            &transfer_color(&params.color, transfer),
            params.alpha,
            params.blend_mode,
            no_aa,
        );
        pixmap.fill_path(&skia_path, &paint, fill_rule, transform, mask_ref);
        return;
    }

    let cov_data = coverage_mask.data();
    let stride = out_w as usize;
    let px_data = pixmap.data_mut();
    let px_stride = out_w as usize * 4;

    for y in bbox_y0..bbox_y1 {
        for x in bbox_x0..bbox_x1 {
            let mi = y * stride + x;
            let mut cov = cov_data[mi] as f32 / 255.0;
            if let Some(clip) = clip_coverage {
                cov *= clip[mi] as f32 / 255.0;
            }
            if cov <= 0.0 {
                continue;
            }

            let ci = mi * 4;
            let pi = y * px_stride + x * 4;
            // Snapshot-based AA blending: on the first overprint touch of a
            // pixel that already has a backdrop (alpha > 0), capture the
            // pre-paint pixmap RGBA. Subsequent overprints at the same pixel
            // blend against the snapshot rather than the current pixmap, so
            // AA edges of stacked OPM-1 overprints do not leak colour from
            // earlier paints into later ones.
            if op_touched[mi] == 0 && px_data[pi + 3] > 0 {
                op_bg[pi] = px_data[pi];
                op_bg[pi + 1] = px_data[pi + 1];
                op_bg[pi + 2] = px_data[pi + 2];
                op_bg[pi + 3] = px_data[pi + 3];
                op_touched[mi] = 1;
            }
            let cur_c = cmyk_buf[ci] as f64;
            let cur_m = cmyk_buf[ci + 1] as f64;
            let cur_y = cmyk_buf[ci + 2] as f64;
            let cur_k = cmyk_buf[ci + 3] as f64;
            // Switch to multiplicative ink-stacking when the pixmap carries a
            // contribution not reflected in cmyk_buffer: either this paint is
            // itself a custom spot (painted_channels=0, non-CMYK) or the
            // process-ink state is empty while the pixmap shows colour *and*
            // is actually opaque — that signals a spot (or RGB) paint landed
            // here and the "replace" CMYK→RGB model would erase the
            // contribution for the channels being overwritten. Fully
            // transparent pixels are stored as premultiplied (0,0,0,0), so we
            // must require alpha>0 before trusting the RGB — otherwise fresh
            // paper (alpha=0) looks like "black backdrop" and multiplicative
            // darkening would paint the fill pure black.
            let cur_is_clean = cur_c == 0.0 && cur_m == 0.0 && cur_y == 0.0 && cur_k == 0.0;
            let pixmap_has_colour = px_data[pi + 3] > 0
                && (px_data[pi] < 250 || px_data[pi + 1] < 250 || px_data[pi + 2] < 250);
            // Multiplicative ink-stacking only when the pixmap carries a real
            // backdrop: either this paint is a custom spot landing on an
            // already-coloured pixel, or the process-ink buffer is empty but
            // the pixmap shows colour (prior spot/RGB paint). On fresh paper
            // (alpha=0 → premultiplied (0,0,0,0)) multiplicative would darken
            // the fill to pure black, so those pixels fall through to the
            // replace path where the source RGB paints normally.
            let use_multiplicative = (is_custom_spot || cur_is_clean) && pixmap_has_colour;

            // Promoted DeviceGray on a non-spot backdrop: fall back to a
            // plain knockout that replaces all four CMYK plates. The
            // `maybe_promote_gray_fill` path describes the paint as a
            // K-only subset so spot-backed swatches can preserve the spot
            // plate (GWG 3.0 "50% gray over spot"), but on a plain CMYK
            // backdrop that would preserve the old CMY values and turn the
            // cross into the bg colour (GWG 3.0 "50% gray over CMYK" e/k).
            // Expanding to CMYK_ALL here restores the regular-fill result
            // at those pixels.
            //
            // Gate on `params.painted_channels == CMYK_K` so this only fires
            // for genuinely-promoted DeviceGray. A `0 0 0 0.5 k` DeviceCMYK
            // paint filtered to CMYK_K by OPM 1 has `params.painted_channels
            // = CMYK_ALL`, and must stay K-subset so its CMY=0 values do
            // not wipe a CMYK backdrop (GWG 3.0 "50% K over CMYK" j/d).
            let is_promoted_gray = params.painted_channels == stet_graphics::device::CMYK_K
                && channels == stet_graphics::device::CMYK_K
                && params.is_device_cmyk
                && src_c == 0.0
                && src_m == 0.0
                && src_y == 0.0;
            let effective_channels = if is_promoted_gray && spot_mask[mi] == 0 {
                stet_graphics::device::CMYK_ALL
            } else {
                channels
            };

            let new_c = if effective_channels & stet_graphics::device::CMYK_C != 0 {
                src_c
            } else {
                cur_c
            };
            let new_m = if effective_channels & stet_graphics::device::CMYK_M != 0 {
                src_m
            } else {
                cur_m
            };
            let new_y = if effective_channels & stet_graphics::device::CMYK_Y != 0 {
                src_y
            } else {
                cur_y
            };
            let new_k = if effective_channels & stet_graphics::device::CMYK_K != 0 {
                src_k
            } else {
                cur_k
            };

            // Custom spot paints live on a separation plate — skip the
            // cmyk_buffer write so a later OPM 1 overprint still sees the
            // original process-ink state as backdrop.
            if !is_custom_spot {
                cmyk_buf[ci] = new_c as f32;
                cmyk_buf[ci + 1] = new_m as f32;
                cmyk_buf[ci + 2] = new_y as f32;
                cmyk_buf[ci + 3] = new_k as f32;
            }

            // No-op overprint: the paint's effective CMYK equals the existing
            // process state, so no plate actually changes. Skip the pixmap
            // write entirely — otherwise ICC(new_cmyk) paints a plain process
            // composite that erases any spot-derived colour already visible
            // at this pixel (GWG 3.0 "50% K over spot" swatches where the
            // backdrop's Black component and the cross's K value match).
            //
            // Only fire when a DeviceN/Separation paint with spot colorants
            // actually landed on this pixel (spot_mask[mi] != 0). On plain
            // CMYK backdrops, ICC(cmyk_buf) == pixmap_rgb already, and
            // skipping vs replacing produces the same result — but making
            // the skip unconditional subtly drifts AA edges because prior
            // stroke/fill precision accumulates (regressed GWG 1.0/1.1).
            let delta = (new_c - cur_c)
                .abs()
                .max((new_m - cur_m).abs())
                .max((new_y - cur_y).abs())
                .max((new_k - cur_k).abs());
            if delta < 1e-4 && spot_mask[mi] != 0 && pixmap_has_colour && !is_custom_spot {
                continue;
            }

            let (r, g, b) =
                if is_promoted_gray && effective_channels == stet_graphics::device::CMYK_ALL {
                    // Promoted DeviceGray collapsing to a full replace — use the
                    // paint's RGB directly so the pixmap matches the colour a
                    // regular non-overprint gray fill would paint at the same
                    // pixel. Going through ICC(CMYK) here would produce a
                    // slightly different gray (e.g. 151 vs 127) and leave a
                    // darker outline where a subsequent non-promoted gray
                    // stroke overpaints on top of it.
                    //
                    // Checked before `use_multiplicative` because a white gray
                    // paint (`1 g`, native CMYK (0,0,0,0)) on a coloured RGB
                    // backdrop (e.g. the red `Reset Form` button in 682.pdf
                    // page 2) would otherwise hit the multiplicative branch
                    // with all-zero source CMYK, which leaves the backdrop
                    // unchanged — hiding the white label.
                    transfer_rgb(transfer, (params.color.r, params.color.g, params.color.b))
                } else if use_multiplicative {
                    // Multiplicative ink stacking: each painted channel attenuates
                    // the corresponding RGB component; preserved channels leave
                    // the pixmap's existing colour untouched. This keeps any spot
                    // contribution already in the pixmap visible under overprints
                    // whose zero-valued CMYK components should not erase it.
                    let bg_r = px_data[pi] as f64 / 255.0;
                    let bg_g = px_data[pi + 1] as f64 / 255.0;
                    let bg_b = px_data[pi + 2] as f64 / 255.0;
                    let over_r = if channels & stet_graphics::device::CMYK_C != 0 {
                        1.0 - src_c
                    } else {
                        1.0
                    };
                    let over_g = if channels & stet_graphics::device::CMYK_M != 0 {
                        1.0 - src_m
                    } else {
                        1.0
                    };
                    let over_b = if channels & stet_graphics::device::CMYK_Y != 0 {
                        1.0 - src_y
                    } else {
                        1.0
                    };
                    let k_fac = if channels & stet_graphics::device::CMYK_K != 0 {
                        1.0 - src_k
                    } else {
                        1.0
                    };
                    (
                        (bg_r * over_r * k_fac).clamp(0.0, 1.0),
                        (bg_g * over_g * k_fac).clamp(0.0, 1.0),
                        (bg_b * over_b * k_fac).clamp(0.0, 1.0),
                    )
                } else {
                    // The transfer function goes on the colour this paint
                    // resolves. Ink stacked onto a backdrop (above) is left
                    // as it is: the backdrop already carries its own.
                    let rgb = if let Some(icc_cache) = icc {
                        icc_cache
                            .convert_cmyk_readonly_with_intent(new_c, new_m, new_y, new_k, intent)
                            .unwrap_or_else(|| cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k))
                    } else {
                        cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k)
                    };
                    transfer_rgb(transfer, rgb)
                };

            let a = (cov * params.alpha as f32).min(1.0);
            // Blend backdrop: prefer the pre-overprint snapshot only when
            // this paint's colour is close to the snapshot — that signals
            // the paint effectively returns the pixel to its original
            // backdrop (e.g. the almost-white cross in GWG 4.1 cancelling
            // the red cross's M/Y contributions). In that case blending
            // against the snapshot keeps AA edges clean.
            //
            // When the paint introduces colour (e.g. a magenta stroke
            // following a magenta fill — both lay down ink that should
            // stack), fall through to the current pixmap so repeated
            // same-colour paints keep compounding at edges instead of
            // snapping back to bg.
            let (bk_r, bk_g, bk_b, bk_a) = if op_touched[mi] != 0 {
                let new_r = (r as f32 * 255.0).clamp(0.0, 255.0);
                let new_g = (g as f32 * 255.0).clamp(0.0, 255.0);
                let new_b = (b as f32 * 255.0).clamp(0.0, 255.0);
                let dr = (op_bg[pi] as f32 - new_r).abs();
                let dg = (op_bg[pi + 1] as f32 - new_g).abs();
                let db = (op_bg[pi + 2] as f32 - new_b).abs();
                if dr.max(dg).max(db) <= 4.0 {
                    (op_bg[pi], op_bg[pi + 1], op_bg[pi + 2], op_bg[pi + 3])
                } else {
                    (
                        px_data[pi],
                        px_data[pi + 1],
                        px_data[pi + 2],
                        px_data[pi + 3],
                    )
                }
            } else {
                (
                    px_data[pi],
                    px_data[pi + 1],
                    px_data[pi + 2],
                    px_data[pi + 3],
                )
            };
            let dst_a = bk_a as f32 / 255.0;
            let one_minus_a = 1.0 - a;
            let out_a = a + dst_a * one_minus_a;
            if out_a > 0.0 {
                // tiny-skia stores premultiplied RGBA. Use the standard
                // src-over formula in premul space: result_pre = src*a + dst_pre*(1-a).
                // The backdrop values are already premultiplied, so no
                // additional divide-by-out_a step is needed.
                px_data[pi] = ((r as f32 * a + (bk_r as f32 / 255.0) * one_minus_a) * 255.0)
                    .clamp(0.0, 255.0)
                    .round() as u8;
                px_data[pi + 1] = ((g as f32 * a + (bk_g as f32 / 255.0) * one_minus_a) * 255.0)
                    .clamp(0.0, 255.0)
                    .round() as u8;
                px_data[pi + 2] = ((b as f32 * a + (bk_b as f32 / 255.0) * one_minus_a) * 255.0)
                    .clamp(0.0, 255.0)
                    .round() as u8;
                px_data[pi + 3] = (out_a * 255.0).round() as u8;
            }
        }
    }
}
/// PLRM CMYK-to-RGB formula fallback.
fn cmyk_to_rgb_plrm(c: f64, m: f64, y: f64, k: f64) -> (f64, f64, f64) {
    (
        1.0 - (c + k).min(1.0),
        1.0 - (m + k).min(1.0),
        1.0 - (y + k).min(1.0),
    )
}

/// Compute the device-space bounding box of a tiny-skia path after transform,
/// clamped to `(0, 0, w, h)`. Returns `(x0, y0, x1, y1)` as pixel indices.
fn path_device_bbox(
    skia_path: &stet_tiny_skia::Path,
    transform: Transform,
    w: u32,
    h: u32,
) -> (usize, usize, usize, usize) {
    let b = skia_path.bounds();
    let mut corners = [
        stet_tiny_skia::Point {
            x: b.left(),
            y: b.top(),
        },
        stet_tiny_skia::Point {
            x: b.right(),
            y: b.top(),
        },
        stet_tiny_skia::Point {
            x: b.right(),
            y: b.bottom(),
        },
        stet_tiny_skia::Point {
            x: b.left(),
            y: b.bottom(),
        },
    ];
    transform.map_points(&mut corners);
    let min_x = corners.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
    let min_y = corners.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
    let max_x = corners
        .iter()
        .map(|p| p.x)
        .fold(f32::NEG_INFINITY, f32::max);
    let max_y = corners
        .iter()
        .map(|p| p.y)
        .fold(f32::NEG_INFINITY, f32::max);
    // Floor/ceil + clamp to output dimensions (with 1px margin for AA)
    let x0 = (min_x.floor() as i32 - 1).max(0) as usize;
    let y0 = (min_y.floor() as i32 - 1).max(0) as usize;
    let x1 = (max_x.ceil() as i32 + 1).clamp(0, w as i32) as usize;
    let y1 = (max_y.ceil() as i32 + 1).clamp(0, h as i32) as usize;
    (x0, y0, x1, y1)
}

/// Update the CMYK buffer for a non-overprint fill, to track the backdrop
/// for future overprints.
#[expect(clippy::too_many_arguments)]
fn update_cmyk_buffer_for_fill(
    cmyk_buf: &mut [f32],
    spot_mask: &mut [u8],
    path: &PsPath,
    params: &FillParams,
    vp_x: f32,
    vp_y: f32,
    scale_x: f32,
    scale_y: f32,
    out_w: u32,
    out_h: u32,
    clip_region: &Option<ClipRegion>,
    no_aa: bool,
    icc: Option<&IccCache>,
) {
    // Custom spot paints (Separation/DeviceN naming no process channel) go to
    // their own separation plate — the process CMYK buffer must be zeroed
    // under the paint (knockout) so a later overprint sees "no process ink"
    // and falls into the multiplicative-blend branch that preserves the
    // spot's visible contribution in the pixmap.
    //
    // The `process_cmyk.is_some()` guard distinguishes "Separation/DeviceN
    // custom spot" (where `process_cmyk` is `Some((0,0,0,0))` per
    // `separation_process_cmyk`) from "any other non-CMYK fill that
    // happens to satisfy `painted_channels == 0 && !is_device_cmyk`" —
    // notably DeviceRGB, DeviceGray, and ICCBased RGB. The latter need to
    // deposit their full process CMYK into the buffer (via `native_cmyk`
    // from the proofing chain or via the ICC reverse) so the
    // `cmyk_group_blend` composite-back in `composite_non_isolated_cmyk`
    // can blend them correctly. Without this guard, GWG 16.1's
    // ICCBased-RGB swatches landed `(0,0,0,0)` in the form's CMYK
    // buffer; every separable blend then composited the X mark against a
    // zero source CMYK, painting the X with the form's source pixmap
    // RGB unchanged and producing the test's "X visible" failure.
    let is_custom_spot = params.painted_channels == 0
        && !params.is_device_cmyk
        && params.color.process_cmyk.is_some();

    // A DeviceN/Separation paint leaves "spot contribution" on the pixmap
    // when its full alt-CMYK (`native_cmyk`) differs from the process-only
    // tint (`process_cmyk`) — the extra RGB in the pixmap comes from a spot
    // plate that `cmyk_buf` cannot reflect. Pure DeviceCMYK paints have
    // `process_cmyk == None` (fall back to native), so no spot contribution.
    //
    // A "real" custom spot paint (`is_custom_spot && native_cmyk.is_some()`)
    // also deposits spot RGB that `cmyk_buf` loses (it's zeroed by the
    // custom-spot branch). Exclude DeviceRGB / DeviceGray / ICCBased-RGB
    // paints — those also satisfy `is_custom_spot = painted==0 &&
    // !is_device_cmyk` but carry no spot-plate contribution, and flagging
    // them would gate later OPM-1 cancel skips on a signal that doesn't
    // actually mean anything.
    let has_spot_contrib = (is_custom_spot && params.color.native_cmyk.is_some())
        || matches!(
            (params.color.native_cmyk, params.color.process_cmyk),
            (Some(nat), Some(proc_))
                if (nat.0 - proc_.0).abs() > 1e-6
                    || (nat.1 - proc_.1).abs() > 1e-6
                    || (nat.2 - proc_.2).abs() > 1e-6
                    || (nat.3 - proc_.3).abs() > 1e-6
        );

    // Source CMYK preference: process-only CMYK (from Separation/DeviceN paints
    // so spot-colorant tint contributions stay out of the process buffer) >
    // native CMYK (full alt-CMYK tint, fine for pure DeviceCMYK paints) > ICC
    // reverse (sRGB→CMYK via the system CMYK profile) > PLRM (1−r, 1−g, 1−b, 0)
    // fallback. The ICC reverse keeps non-CMYK fills (RGB/Gray/Lab/etc.)
    // representable as accurate CMYK in the parallel buffer so the
    // non-isolated CMYK composite-back can blend them correctly.
    let (src_c, src_m, src_y, src_k) = if is_custom_spot {
        (0.0, 0.0, 0.0, 0.0)
    } else if let Some(c) = params.color.process_cmyk {
        c
    } else if let Some(c) = params.color.native_cmyk {
        c
    } else if let Some(cmyk) = icc.and_then(|i| {
        i.convert_rgb_to_cmyk_readonly(params.color.r, params.color.g, params.color.b)
    }) {
        (cmyk[0], cmyk[1], cmyk[2], cmyk[3])
    } else {
        (
            (1.0 - params.color.r).clamp(0.0, 1.0),
            (1.0 - params.color.g).clamp(0.0, 1.0),
            (1.0 - params.color.b).clamp(0.0, 1.0),
            0.0,
        )
    };
    let Some(skia_path) = build_skia_path(path) else {
        return;
    };

    let mut coverage_mask = match Mask::new(out_w, out_h) {
        Some(m) => m,
        None => return,
    };
    let transform = viewport_transform(to_transform(&params.ctm), vp_x, vp_y, scale_x, scale_y);
    let fill_rule = to_fill_rule(&params.fill_rule);
    coverage_mask.fill_path(&skia_path, fill_rule, !no_aa, transform);

    let cov_data = coverage_mask.data();
    let clip_data: Option<&[u8]> = match clip_region {
        Some(ClipRegion::Mask(m)) => Some(m.data()),
        _ => None,
    };

    // Constrain iteration to the path's device-space bounding box
    let (mut bx0, mut by0, mut bx1, mut by1) =
        path_device_bbox(&skia_path, transform, out_w, out_h);
    if let Some(ClipRegion::Rect(r, _)) = clip_region {
        bx0 = bx0.max(r.x0 as usize);
        by0 = by0.max(r.y0 as usize);
        bx1 = bx1.min(r.x1 as usize);
        by1 = by1.min(r.y1 as usize);
    }

    let stride = out_w as usize;
    for y in by0..by1 {
        for x in bx0..bx1 {
            let mi = y * stride + x;
            let mut cov = cov_data[mi] as f32 / 255.0;
            if let Some(clip) = clip_data {
                cov *= clip[mi] as f32 / 255.0;
            }
            if cov > 0.0 {
                let ci = mi * 4;
                cmyk_buf[ci] = src_c as f32;
                cmyk_buf[ci + 1] = src_m as f32;
                cmyk_buf[ci + 2] = src_y as f32;
                cmyk_buf[ci + 3] = src_k as f32;
                if has_spot_contrib {
                    spot_mask[mi] = 1;
                }
            }
        }
    }
}

/// Whether a group composites in DeviceCMYK: it names DeviceCMYK, or names
/// no colour space and its parent does (PDF 2.0 §11.4.7).
fn blends_in_cmyk(
    color_space: stet_graphics::display_list::GroupColorSpace,
    parent_cmyk: bool,
) -> bool {
    use stet_graphics::display_list::GroupColorSpace;
    match color_space {
        GroupColorSpace::DeviceCMYK => true,
        GroupColorSpace::Inherited => parent_cmyk,
        GroupColorSpace::DeviceGray | GroupColorSpace::DeviceRGB => false,
    }
}

/// A pixel a fill composites in CMYK: its index in the coverage mask, its new
/// colour and its new CMYK.
struct CmykAlphaPixel {
    index: usize,
    rgb: [u8; 3],
    cmyk: [f32; 4],
}

/// The pixels of a DeviceCMYK fill with constant alpha or a blend mode that
/// composite in CMYK, worked out before the fill is painted; `None` when the
/// fill does not composite in CMYK.
///
/// A PDF/X document (an output intent, so `proofing_enabled`) composites in
/// DeviceCMYK, as stet already does for the blend modes of its groups. A
/// single fill with constant alpha or a blend mode was still composited by
/// tiny-skia with both colours converted to sRGB, so CMYK white at `ca 0.75`
/// over 100 % magenta came out darker than the 25 % magenta compositing in
/// CMYK gives (PDF 2.0 §11.3.4; GWG 16.8, "Inner Glow", paints it with
/// `/BM /Screen`). Here the fill's native CMYK is blended with the
/// backdrop's CMYK from the parallel buffer
/// ([`blend_cmyk_separable_channel`], [`blend_cmyk_nonseparable`]), mixed
/// with the backdrop by the fill's alpha and coverage (PDF 2.0 §11.3.6 for an
/// opaque backdrop), and converted once.
///
/// Only where the painting composites in DeviceCMYK (`blending_cmyk`: the
/// page group's colour space, or that of the innermost group naming one),
/// and only for a fill of DeviceCMYK; strokes, text, images, shadings and
/// fills in other colour spaces keep compositing in sRGB.
///
/// A pixel takes part only when the buffer is known to hold what the pixmap
/// shows: the pixel is opaque, has no spot contribution, and its buffered
/// CMYK converts to its colour. Its share of the fill's coverage, the
/// fill's own anti-aliased edge included, scales the fill's alpha. Where
/// the buffer does not match (a transparent backdrop in an isolated group,
/// the anti-aliased edge of an earlier paint, whose full colour the buffer
/// records; a shading or image the buffer does not follow exactly) the
/// pixel keeps the sRGB composite the fill paints.
fn cmyk_composite_pixels(
    pixmap: &Pixmap,
    band_state: &BandState,
    path: &PsPath,
    params: &FillParams,
    ctx: &RenderContext<'_>,
) -> Option<Vec<CmykAlphaPixel>> {
    if !ctx.blending_cmyk {
        return None;
    }
    let icc = ctx.icc.filter(|icc| icc.proofing_enabled())?;
    let cmyk_buf = band_state.cmyk_buffer.as_deref()?;
    let (src_c, src_m, src_y, src_k) = params.color.native_cmyk?;
    if !(params.alpha > 0.0 && params.alpha <= 1.0)
        || (params.alpha == 1.0 && params.blend_mode == 0)
        || !params.is_device_cmyk
        || ctx.knockout_painter_pass != KnockoutPainterPass::None
        || ctx.alpha_extraction_pass
    {
        return None;
    }
    let intent = stet_graphics::icc::intent_from_byte(params.rendering_intent);
    let to_rgb = |c: f64, m: f64, y: f64, k: f64| {
        icc.convert_cmyk_readonly_with_intent(c, m, y, k, intent)
            .map(|(r, g, b)| [r, g, b].map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8))
    };

    let skia_path = build_skia_path(path)?;
    let mut coverage_mask = Mask::new(ctx.out_w, ctx.out_h)?;
    let transform = ctx.transform(&params.ctm);
    coverage_mask.fill_path(
        &skia_path,
        to_fill_rule(&params.fill_rule),
        !ctx.no_aa,
        transform,
    );
    let cov_data = coverage_mask.data();
    let (mut bx0, mut by0, mut bx1, mut by1) =
        path_device_bbox(&skia_path, transform, ctx.out_w, ctx.out_h);
    let clip_data: Option<&[u8]> = match &band_state.clip_region {
        Some(ClipRegion::Mask(m)) => Some(m.data()),
        Some(ClipRegion::Rect(r, _)) => {
            bx0 = bx0.max(r.x0 as usize);
            by0 = by0.max(r.y0 as usize);
            bx1 = bx1.min(r.x1 as usize);
            by1 = by1.min(r.y1 as usize);
            None
        }
        None => None,
    };
    let spot_mask = band_state.spot_mask.as_deref();
    let px_data = pixmap.data();
    let stride = ctx.out_w as usize;
    let alpha = params.alpha as f32;

    let mut pixels = Vec::new();
    for y in by0..by1 {
        for x in bx0..bx1 {
            let mi = y * stride + x;
            let mut cov = cov_data[mi] as f32 / 255.0;
            if let Some(clip) = clip_data {
                cov *= clip[mi] as f32 / 255.0;
            }
            let pi = mi * 4;
            if cov <= 0.0 || px_data[pi + 3] != 255 || spot_mask.is_some_and(|m| m[mi] != 0) {
                continue;
            }
            let ci = mi * 4;
            let cur = [
                cmyk_buf[ci],
                cmyk_buf[ci + 1],
                cmyk_buf[ci + 2],
                cmyk_buf[ci + 3],
            ];
            let Some(shown) = to_rgb(cur[0].into(), cur[1].into(), cur[2].into(), cur[3].into())
            else {
                continue;
            };
            let matches = (0..3).all(|i| shown[i].abs_diff(px_data[pi + i]) <= 2);
            if !matches {
                continue;
            }
            let backdrop = cur.map(f64::from);
            let source = [src_c, src_m, src_y, src_k];
            let blended = match params.blend_mode {
                0 => source,
                12..=15 => blend_cmyk_nonseparable(backdrop, source, params.blend_mode),
                mode => std::array::from_fn(|i| {
                    blend_cmyk_separable_channel(backdrop[i], source[i], mode)
                }),
            };
            let a = alpha * cov;
            let cmyk: [f32; 4] = std::array::from_fn(|i| cur[i] + a * (blended[i] as f32 - cur[i]));
            let Some(rgb) = to_rgb(
                cmyk[0].into(),
                cmyk[1].into(),
                cmyk[2].into(),
                cmyk[3].into(),
            ) else {
                continue;
            };
            pixels.push(CmykAlphaPixel {
                index: mi,
                rgb,
                cmyk,
            });
        }
    }
    Some(pixels)
}

/// Writes the pixels [`cmyk_composite_pixels`] worked out over what the
/// fill painted in sRGB, and their CMYK into the parallel buffer.
fn apply_cmyk_composite(
    pixmap: &mut Pixmap,
    band_state: &mut BandState,
    pixels: &[CmykAlphaPixel],
) {
    let px_data = pixmap.data_mut();
    for pixel in pixels {
        let pi = pixel.index * 4;
        px_data[pi..pi + 3].copy_from_slice(&pixel.rgb);
        px_data[pi + 3] = 255;
    }
    if let Some(cmyk_buf) = band_state.cmyk_buffer.as_deref_mut() {
        for pixel in pixels {
            let ci = pixel.index * 4;
            cmyk_buf[ci..ci + 4].copy_from_slice(&pixel.cmyk);
        }
    }
}

/// Render an overprint stroke: convert the stroke outline to a fill path,
/// rasterize a coverage mask, then composite per-pixel in CMYK so the painted
/// channels of the stroke colour replace the matching backdrop channels and
/// the result lands in the pixmap as RGB. Mirrors `render_overprint_fill`.
#[expect(clippy::too_many_arguments)]
fn render_overprint_stroke(
    pixmap: &mut Pixmap,
    cmyk_buf: &mut [f32],
    op_bg: &mut [u8],
    op_touched: &mut [u8],
    spot_mask: &[u8],
    band_state: &mut BandState,
    skia_path: &stet_tiny_skia::Path,
    stroke: &Stroke,
    transform: Transform,
    params: &StrokeParams,
    out_w: u32,
    out_h: u32,
    icc: Option<&IccCache>,
    no_aa: bool,
    transfer: Option<&TransferState>,
) {
    // Overprint re-converts the composited CMYK with the painting
    // element's intent.
    let intent = stet_graphics::icc::intent_from_byte(params.rendering_intent);
    // Convert stroke outline to fill path. Mirrors update_cmyk_buffer_for_stroke_overprint.
    let resolution_scale = (transform.sx * transform.sx + transform.sy * transform.sy)
        .sqrt()
        .max(1.0);
    let dashed_op;
    let stroke_src = if let Some(ref dash) = stroke.dash {
        dashed_op = skia_path.dash(dash, resolution_scale);
        match dashed_op.as_ref() {
            Some(p) => p,
            None => skia_path,
        }
    } else {
        skia_path
    };
    let Some(stroked_user) = stroke_src.stroke(stroke, resolution_scale) else {
        return;
    };
    let Some(stroked) = stroked_user.transform(transform) else {
        return;
    };

    let mut coverage_mask = match Mask::new(out_w, out_h) {
        Some(m) => m,
        None => return,
    };
    coverage_mask.fill_path(
        &stroked,
        SkiaFillRule::Winding,
        !no_aa,
        Transform::identity(),
    );

    let (bbox_x0, bbox_y0, bbox_x1, bbox_y1) =
        path_device_bbox(&stroked, Transform::identity(), out_w, out_h);

    // Intersect with clip mask (same logic as render_overprint_fill).
    let clip_coverage: Option<&[u8]> = match &band_state.clip_region {
        None => None,
        Some(ClipRegion::Rect(r, _)) => {
            let data = coverage_mask.data_mut();
            let stride = out_w as usize;
            for y in bbox_y0..bbox_y1 {
                let row_start = y * stride;
                for x in bbox_x0..bbox_x1 {
                    let yu = y as u32;
                    let xu = x as u32;
                    if yu < r.y0 || yu >= r.y1 || xu < r.x0 || xu >= r.x1 {
                        data[row_start + x] = 0;
                    }
                }
            }
            None
        }
        Some(ClipRegion::Mask(clip_mask)) => Some(clip_mask.data()),
    };

    // See render_overprint_fill for the rationale: a custom spot stroke must
    // preserve the process CMYK buffer and blend multiplicatively in RGB so
    // later OPM 1 overprints don't knock out the spot's visible colour.
    let is_custom_spot = params.painted_channels == 0 && !params.is_device_cmyk;

    // Source CMYK preference: for paints with a process colorant in the mix,
    // prefer `process_cmyk` so the no-op-delta skip in the per-pixel loop sees
    // the same exact value the BG paint wrote into `cmyk_buf`. Custom spots
    // keep reading `native_cmyk` (the spot's visual alt-CMYK; process_cmyk is
    // (0,0,0,0) for pure spots). See `render_overprint_fill` for the full
    // rationale (GWG 3.0 swatches c/i, 1307.pdf spot text).
    let (src_c, src_m, src_y, src_k) = if !is_custom_spot && let Some(c) = params.color.process_cmyk
    {
        c
    } else if let Some(c) = params.color.native_cmyk {
        c
    } else {
        let r = params.color.r;
        let g = params.color.g;
        let b = params.color.b;
        (1.0 - r, 1.0 - g, 1.0 - b, 0.0)
    };

    let mut channels = params.painted_channels;
    if channels == 0 {
        channels = stet_graphics::device::CMYK_ALL;
    }
    if params.overprint_mode == 1
        && channels == stet_graphics::device::CMYK_ALL
        && params.is_device_cmyk
    {
        channels = 0;
        if src_c != 0.0 {
            channels |= stet_graphics::device::CMYK_C;
        }
        if src_m != 0.0 {
            channels |= stet_graphics::device::CMYK_M;
        }
        if src_y != 0.0 {
            channels |= stet_graphics::device::CMYK_Y;
        }
        if src_k != 0.0 {
            channels |= stet_graphics::device::CMYK_K;
        }
        // See render_overprint_fill: an all-zero CMYK source preserves the
        // backdrop only when /OPM and /op|/OP were set together (paired) in
        // the same ExtGState. Inherited-OPM cases fall back to legacy
        // knockout.
        if channels == 0 && !params.opm_paired {
            channels = stet_graphics::device::CMYK_ALL;
        }
    }

    let is_k_only_cmyk = params.is_device_cmyk
        && params.overprint_mode == 0
        && src_c == 0.0
        && src_m == 0.0
        && src_y == 0.0;
    if channels == stet_graphics::device::CMYK_ALL && !is_custom_spot && !is_k_only_cmyk {
        // Full-channel replacement: write source CMYK to buffer for covered
        // pixels and let tiny-skia stroke the pixmap with the source colour.
        // Only K-only DeviceCMYK OPM 0 paints are routed to the per-pixel
        // path (see render_overprint_fill).
        let cov_data = coverage_mask.data();
        let stride = out_w as usize;
        for y in bbox_y0..bbox_y1 {
            for x in bbox_x0..bbox_x1 {
                let mi = y * stride + x;
                let mut cov = cov_data[mi] as f32 / 255.0;
                if let Some(clip) = clip_coverage {
                    cov *= clip[mi] as f32 / 255.0;
                }
                if cov > 0.0 {
                    let ci = mi * 4;
                    cmyk_buf[ci] = src_c as f32;
                    cmyk_buf[ci + 1] = src_m as f32;
                    cmyk_buf[ci + 2] = src_y as f32;
                    cmyk_buf[ci + 3] = src_k as f32;
                }
            }
        }
        let mut temp_mask = None;
        let Some(mask_ref) =
            resolve_clip_mask(&band_state.clip_region, &mut temp_mask, out_w, out_h)
        else {
            return;
        };
        let paint = to_paint_alpha(
            &transfer_color(&params.color, transfer),
            params.alpha,
            params.blend_mode,
            no_aa,
        );
        pixmap.stroke_path(skia_path, &paint, stroke, transform, mask_ref);
        return;
    }

    let cov_data = coverage_mask.data();
    let stride = out_w as usize;
    let px_data = pixmap.data_mut();
    let px_stride = out_w as usize * 4;

    for y in bbox_y0..bbox_y1 {
        for x in bbox_x0..bbox_x1 {
            let mi = y * stride + x;
            let mut cov = cov_data[mi] as f32 / 255.0;
            if let Some(clip) = clip_coverage {
                cov *= clip[mi] as f32 / 255.0;
            }
            if cov <= 0.0 {
                continue;
            }

            let ci = mi * 4;
            let pi = y * px_stride + x * 4;
            // Snapshot-based AA blending — see render_overprint_fill for the
            // rationale. Capture the pre-paint pixmap on first overprint touch
            // so stacked overprints at the same pixel blend against the
            // original backdrop rather than each other.
            if op_touched[mi] == 0 && px_data[pi + 3] > 0 {
                op_bg[pi] = px_data[pi];
                op_bg[pi + 1] = px_data[pi + 1];
                op_bg[pi + 2] = px_data[pi + 2];
                op_bg[pi + 3] = px_data[pi + 3];
                op_touched[mi] = 1;
            }
            let cur_c = cmyk_buf[ci] as f64;
            let cur_m = cmyk_buf[ci + 1] as f64;
            let cur_y = cmyk_buf[ci + 2] as f64;
            let cur_k = cmyk_buf[ci + 3] as f64;
            let cur_is_clean = cur_c == 0.0 && cur_m == 0.0 && cur_y == 0.0 && cur_k == 0.0;
            let pixmap_has_colour = px_data[pi + 3] > 0
                && (px_data[pi] < 250 || px_data[pi + 1] < 250 || px_data[pi + 2] < 250);
            // Multiplicative ink-stacking only when the pixmap carries a real
            // backdrop: either this paint is a custom spot landing on an
            // already-coloured pixel, or the process-ink buffer is empty but
            // the pixmap shows colour (prior spot/RGB paint). On fresh paper
            // (alpha=0 → premultiplied (0,0,0,0)) multiplicative would darken
            // the fill to pure black, so those pixels fall through to the
            // replace path where the source RGB paints normally.
            let use_multiplicative = (is_custom_spot || cur_is_clean) && pixmap_has_colour;

            // Promoted DeviceGray on non-spot backdrop: replace all channels
            // (see render_overprint_fill).
            let is_promoted_gray = params.painted_channels == stet_graphics::device::CMYK_K
                && channels == stet_graphics::device::CMYK_K
                && params.is_device_cmyk
                && src_c == 0.0
                && src_m == 0.0
                && src_y == 0.0;
            let effective_channels = if is_promoted_gray && spot_mask[mi] == 0 {
                stet_graphics::device::CMYK_ALL
            } else {
                channels
            };

            let new_c = if effective_channels & stet_graphics::device::CMYK_C != 0 {
                src_c
            } else {
                cur_c
            };
            let new_m = if effective_channels & stet_graphics::device::CMYK_M != 0 {
                src_m
            } else {
                cur_m
            };
            let new_y = if effective_channels & stet_graphics::device::CMYK_Y != 0 {
                src_y
            } else {
                cur_y
            };
            let new_k = if effective_channels & stet_graphics::device::CMYK_K != 0 {
                src_k
            } else {
                cur_k
            };

            if !is_custom_spot {
                cmyk_buf[ci] = new_c as f32;
                cmyk_buf[ci + 1] = new_m as f32;
                cmyk_buf[ci + 2] = new_y as f32;
                cmyk_buf[ci + 3] = new_k as f32;
            }

            // No-op overprint skip — see render_overprint_fill for rationale.
            let delta = (new_c - cur_c)
                .abs()
                .max((new_m - cur_m).abs())
                .max((new_y - cur_y).abs())
                .max((new_k - cur_k).abs());
            if delta < 1e-4 && spot_mask[mi] != 0 && pixmap_has_colour && !is_custom_spot {
                continue;
            }

            let (r, g, b) =
                if is_promoted_gray && effective_channels == stet_graphics::device::CMYK_ALL {
                    // Promoted DeviceGray collapsing to a full replace — see
                    // render_overprint_fill for the rationale (must run before
                    // the multiplicative branch so a `1 g` / `1 G` white paint
                    // doesn't get folded into the backdrop via zero-source
                    // multiplication).
                    transfer_rgb(transfer, (params.color.r, params.color.g, params.color.b))
                } else if use_multiplicative {
                    let bg_r = px_data[pi] as f64 / 255.0;
                    let bg_g = px_data[pi + 1] as f64 / 255.0;
                    let bg_b = px_data[pi + 2] as f64 / 255.0;
                    let over_r = if channels & stet_graphics::device::CMYK_C != 0 {
                        1.0 - src_c
                    } else {
                        1.0
                    };
                    let over_g = if channels & stet_graphics::device::CMYK_M != 0 {
                        1.0 - src_m
                    } else {
                        1.0
                    };
                    let over_b = if channels & stet_graphics::device::CMYK_Y != 0 {
                        1.0 - src_y
                    } else {
                        1.0
                    };
                    let k_fac = if channels & stet_graphics::device::CMYK_K != 0 {
                        1.0 - src_k
                    } else {
                        1.0
                    };
                    (
                        (bg_r * over_r * k_fac).clamp(0.0, 1.0),
                        (bg_g * over_g * k_fac).clamp(0.0, 1.0),
                        (bg_b * over_b * k_fac).clamp(0.0, 1.0),
                    )
                } else {
                    // The transfer function goes on the colour this paint
                    // resolves. Ink stacked onto a backdrop (above) is left
                    // as it is: the backdrop already carries its own.
                    let rgb = if let Some(icc_cache) = icc {
                        icc_cache
                            .convert_cmyk_readonly_with_intent(new_c, new_m, new_y, new_k, intent)
                            .unwrap_or_else(|| cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k))
                    } else {
                        cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k)
                    };
                    transfer_rgb(transfer, rgb)
                };

            let a = (cov * params.alpha as f32).min(1.0);
            // Blend backdrop: prefer snapshot only when this paint's colour
            // closely matches the snapshot — see render_overprint_fill for
            // the rationale (keeps aw-on-red-style cancel paints clean at
            // edges while preserving additive same-colour stacking).
            let (bk_r, bk_g, bk_b, bk_a) = if op_touched[mi] != 0 {
                let new_r = (r as f32 * 255.0).clamp(0.0, 255.0);
                let new_g = (g as f32 * 255.0).clamp(0.0, 255.0);
                let new_b = (b as f32 * 255.0).clamp(0.0, 255.0);
                let dr = (op_bg[pi] as f32 - new_r).abs();
                let dg = (op_bg[pi + 1] as f32 - new_g).abs();
                let db = (op_bg[pi + 2] as f32 - new_b).abs();
                if dr.max(dg).max(db) <= 4.0 {
                    (op_bg[pi], op_bg[pi + 1], op_bg[pi + 2], op_bg[pi + 3])
                } else {
                    (
                        px_data[pi],
                        px_data[pi + 1],
                        px_data[pi + 2],
                        px_data[pi + 3],
                    )
                }
            } else {
                (
                    px_data[pi],
                    px_data[pi + 1],
                    px_data[pi + 2],
                    px_data[pi + 3],
                )
            };
            let dst_a = bk_a as f32 / 255.0;
            let one_minus_a = 1.0 - a;
            let out_a = a + dst_a * one_minus_a;
            if out_a > 0.0 {
                // tiny-skia stores premultiplied RGBA (see render_overprint_fill).
                px_data[pi] = ((r as f32 * a + (bk_r as f32 / 255.0) * one_minus_a) * 255.0)
                    .clamp(0.0, 255.0)
                    .round() as u8;
                px_data[pi + 1] = ((g as f32 * a + (bk_g as f32 / 255.0) * one_minus_a) * 255.0)
                    .clamp(0.0, 255.0)
                    .round() as u8;
                px_data[pi + 2] = ((b as f32 * a + (bk_b as f32 / 255.0) * one_minus_a) * 255.0)
                    .clamp(0.0, 255.0)
                    .round() as u8;
                px_data[pi + 3] = (out_a * 255.0).round() as u8;
            }
        }
    }
}

/// Update the CMYK buffer for a non-overprint stroke. Mirrors
/// [`update_cmyk_buffer_for_fill`] but rasterizes a stroked outline path
/// instead of a filled one. Source-CMYK selection follows the same
/// native_cmyk → ICC reverse → PLRM cascade.
#[expect(clippy::too_many_arguments)]
fn update_cmyk_buffer_for_stroke(
    cmyk_buf: &mut [f32],
    spot_mask: &mut [u8],
    path: &PsPath,
    params: &StrokeParams,
    stroke: &Stroke,
    transform: Transform,
    out_w: u32,
    out_h: u32,
    clip_region: &Option<ClipRegion>,
    no_aa: bool,
    icc: Option<&IccCache>,
) {
    // Custom spot strokes knockout the process CMYK plates — zero the buffer
    // under the stroke so later overprints fall into the multiplicative-blend
    // branch (see update_cmyk_buffer_for_fill, including the
    // `process_cmyk.is_some()` carve-out that keeps DeviceRGB / ICCBased-RGB
    // strokes off this branch so their proofing-chain CMYK reaches the
    // buffer).
    let is_custom_spot = params.painted_channels == 0
        && !params.is_device_cmyk
        && params.color.process_cmyk.is_some();
    // See update_cmyk_buffer_for_fill for rationale.
    let has_spot_contrib = (is_custom_spot && params.color.native_cmyk.is_some())
        || matches!(
            (params.color.native_cmyk, params.color.process_cmyk),
            (Some(nat), Some(proc_))
                if (nat.0 - proc_.0).abs() > 1e-6
                    || (nat.1 - proc_.1).abs() > 1e-6
                    || (nat.2 - proc_.2).abs() > 1e-6
                    || (nat.3 - proc_.3).abs() > 1e-6
        );

    let (src_c, src_m, src_y, src_k) = if is_custom_spot {
        (0.0, 0.0, 0.0, 0.0)
    } else if let Some(c) = params.color.process_cmyk {
        c
    } else if let Some(c) = params.color.native_cmyk {
        c
    } else if let Some(cmyk) = icc.and_then(|i| {
        i.convert_rgb_to_cmyk_readonly(params.color.r, params.color.g, params.color.b)
    }) {
        (cmyk[0], cmyk[1], cmyk[2], cmyk[3])
    } else {
        (
            (1.0 - params.color.r).clamp(0.0, 1.0),
            (1.0 - params.color.g).clamp(0.0, 1.0),
            (1.0 - params.color.b).clamp(0.0, 1.0),
            0.0,
        )
    };

    let Some(skia_path) = build_skia_path(path) else {
        return;
    };

    // Convert the stroke outline into a fill path so we can rasterize it via
    // Mask::fill_path. Mirrors the dance in the overprint stroke branch:
    // dash → stroke-to-outline (in user space) → device transform.
    let resolution_scale = (transform.sx * transform.sx + transform.sy * transform.sy)
        .sqrt()
        .max(1.0);
    let dashed_op;
    let stroke_src = if let Some(ref dash) = stroke.dash {
        dashed_op = skia_path.dash(dash, resolution_scale);
        match dashed_op.as_ref() {
            Some(p) => p,
            None => &skia_path,
        }
    } else {
        &skia_path
    };
    let Some(stroked_user) = stroke_src.stroke(stroke, resolution_scale) else {
        return;
    };
    let Some(stroked) = stroked_user.transform(transform) else {
        return;
    };

    let mut coverage_mask = match Mask::new(out_w, out_h) {
        Some(m) => m,
        None => return,
    };
    coverage_mask.fill_path(
        &stroked,
        SkiaFillRule::Winding,
        !no_aa,
        Transform::identity(),
    );

    let cov_data = coverage_mask.data();
    let clip_data: Option<&[u8]> = match clip_region {
        Some(ClipRegion::Mask(m)) => Some(m.data()),
        _ => None,
    };

    let (mut bx0, mut by0, mut bx1, mut by1) =
        path_device_bbox(&stroked, Transform::identity(), out_w, out_h);
    if let Some(ClipRegion::Rect(r, _)) = clip_region {
        bx0 = bx0.max(r.x0 as usize);
        by0 = by0.max(r.y0 as usize);
        bx1 = bx1.min(r.x1 as usize);
        by1 = by1.min(r.y1 as usize);
    }

    let stride = out_w as usize;
    for y in by0..by1 {
        for x in bx0..bx1 {
            let mi = y * stride + x;
            let mut cov = cov_data[mi] as f32 / 255.0;
            if let Some(clip) = clip_data {
                cov *= clip[mi] as f32 / 255.0;
            }
            if cov > 0.0 {
                let ci = mi * 4;
                cmyk_buf[ci] = src_c as f32;
                cmyk_buf[ci + 1] = src_m as f32;
                cmyk_buf[ci + 2] = src_y as f32;
                cmyk_buf[ci + 3] = src_k as f32;
                if has_spot_contrib {
                    spot_mask[mi] = 1;
                }
            }
        }
    }
}

/// How much of pixel `(bx, by)` a clip lets an overprinting image through,
/// the clip being taken a pixel wider than it is: as far as it lets through
/// that pixel or any of the eight touching it.
///
/// The widening covers the anti-aliased edge of a path painted under the
/// image, which reaches a pixel beyond a clip of the same outline.
fn widened_clip_coverage(clip: &[u8], width: usize, height: usize, bx: usize, by: usize) -> u8 {
    let mut cov = clip[by * width + bx];
    if cov == 255 {
        return cov;
    }
    for ny in by.saturating_sub(1)..(by + 2).min(height) {
        for nx in bx.saturating_sub(1)..(bx + 2).min(width) {
            cov = cov.max(clip[ny * width + nx]);
        }
    }
    cov
}

/// Render an overprint image with viewport params.
#[expect(clippy::too_many_arguments)]
fn render_overprint_image(
    pixmap: &mut Pixmap,
    cmyk_buf: &mut [f32],
    op_bg: &mut [u8],
    op_touched: &mut [u8],
    band_state: &mut BandState,
    sample_data: &[u8],
    params: &ImageParams,
    vp_x: f32,
    vp_y: f32,
    scale_x: f32,
    scale_y: f32,
    out_w: u32,
    out_h: u32,
    icc: Option<&IccCache>,
    transfer: Option<&TransferState>,
) {
    // Overprint re-converts the composited CMYK with the painting
    // element's intent.
    let intent = stet_graphics::icc::intent_from_byte(params.rendering_intent);
    let iw = params.width as usize;
    let ih = params.height as usize;
    let Some(image_inv) = params.image_matrix.invert() else {
        return;
    };
    let combined = params.ctm.concat(&image_inv);
    let Some(inv_combined) = combined.invert() else {
        return;
    };

    let px_data = pixmap.data_mut();
    let stride = out_w as usize;
    let inv_sx = 1.0 / scale_x as f64;
    let inv_sy = 1.0 / scale_y as f64;

    let clip_data: Option<&[u8]> = match &band_state.clip_region {
        Some(ClipRegion::Mask(m)) => Some(m.data()),
        _ => None,
    };
    let clip_rect = match &band_state.clip_region {
        Some(ClipRegion::Rect(r, _)) => Some(*r),
        _ => None,
    };

    let mask_info = if let ImageColorSpace::Mask {
        color, polarity, ..
    } = &params.color_space
    {
        let (src_c, src_m, src_y, src_k) = color.native_cmyk.unwrap_or_else(|| {
            let r = color.r;
            let g = color.g;
            let b = color.b;
            (1.0 - r, 1.0 - g, 1.0 - b, 0.0)
        });
        Some((src_c, src_m, src_y, src_k, *polarity, iw.div_ceil(8)))
    } else {
        None
    };

    // Only the pixels the image lands on are visited.
    let Some((rows, cols)) = image_pixel_span(
        &combined,
        (params.width, params.height),
        (vp_x as f64, vp_y as f64),
        (scale_x as f64, scale_y as f64),
        (out_w, out_h),
    ) else {
        return;
    };

    for by in rows {
        for bx in cols.clone() {
            if let Some(ref r) = clip_rect
                && ((by as u32) < r.y0
                    || (by as u32) >= r.y1
                    || (bx as u32) < r.x0
                    || (bx as u32) >= r.x1)
            {
                continue;
            }
            let cov = match clip_data {
                None => 255,
                Some(clip) => widened_clip_coverage(clip, stride, out_h as usize, bx, by),
            };
            if cov == 0 {
                continue;
            }

            // Map output pixel to device space, then to image space
            let dx = (bx as f64 + 0.5) * inv_sx + vp_x as f64;
            let dy = (by as f64 + 0.5) * inv_sy + vp_y as f64;
            let ix = inv_combined.a * dx + inv_combined.c * dy + inv_combined.tx;
            let iy = inv_combined.b * dx + inv_combined.d * dy + inv_combined.ty;

            let col = ix.floor() as i64;
            let row = iy.floor() as i64;
            if col < 0 || col >= iw as i64 || row < 0 || row >= ih as i64 {
                continue;
            }
            let col = col as usize;
            let row = row as usize;

            let (src_c, src_m, src_y, src_k) =
                if let Some((mc, mm, my, mk, polarity, bytes_per_row)) = mask_info {
                    let byte_idx = row * bytes_per_row + col / 8;
                    let bit_offset = 7 - (col % 8);
                    let bit = if byte_idx < sample_data.len() {
                        (sample_data[byte_idx] >> bit_offset) & 1
                    } else {
                        0
                    };
                    let paint = if polarity { bit == 1 } else { bit == 0 };
                    if !paint {
                        continue;
                    }
                    (mc, mm, my, mk)
                } else if let Some(cmyk) =
                    sample_pixel_cmyk(sample_data, &params.color_space, iw, row, col)
                {
                    cmyk
                } else {
                    continue;
                };

            let mi = by * stride + bx;
            let ci = mi * 4;
            let pi = mi * 4;
            // Painted once below, then blended with this where the clip
            // covers the pixel in part.
            let was = [
                px_data[pi],
                px_data[pi + 1],
                px_data[pi + 2],
                px_data[pi + 3],
            ];

            // Spot-tint images (Separation / DeviceN with CMYK alt and at
            // least one non-process colorant): per PDF spec 11.7.4.5 the
            // image affects only the device colorants identified by its color
            // space.  In composite preview that means:
            //   * Where the CMYK buffer is empty (fresh paper or a custom
            //     spot painted earlier whose alt-CMYK we never tracked),
            //     paint the pixel directly from the image's tint output —
            //     the spot's full alt-CMYK contribution shows up, and a
            //     same-spot underlying paint (e.g. a /GWG-Green X under an
            //     image whose GWG-Green is zero) is knocked out because
            //     ICC(0,0,0,0) is white.
            //   * Where the CMYK buffer carries prior CMYK (a `1 0 1 0.5 k`
            //     ✓ underneath), REPLACE only the NAMED PROCESS plates with
            //     the image's tint output and PRESERVE the rest, then
            //     recompose the pixmap.  A duotone DeviceN [Black, Green]
            //     image's "no ink" pixel knocks the ✓'s K=0.5 down to 0 —
            //     lightening it to (C=1, M=0, Y=1, K=0) — while leaving its
            //     C=1, Y=1 untouched.
            if image_cs_has_spot_tint_transform(&params.color_space) {
                let cur_c = cmyk_buf[ci] as f64;
                let cur_m = cmyk_buf[ci + 1] as f64;
                let cur_y = cmyk_buf[ci + 2] as f64;
                let cur_k = cmyk_buf[ci + 3] as f64;
                let cur_is_zero = cur_c == 0.0 && cur_m == 0.0 && cur_y == 0.0 && cur_k == 0.0;
                let named = params.painted_channels;
                // OPM=1 zero-source preservation: when the image's tint
                // output for a named plate is zero, the underlying value is
                // preserved instead of replaced.  Without this, a duotone
                // DeviceN [Black, GWG-Green] image's "no ink" pixel
                // overwrote the K=0.5 of an underlying CMYK ✓ with 0,
                // rendering the checkmark too light versus Adobe Acrobat.
                let opm1 = params.overprint_mode == 1;
                let (new_c, new_m, new_y, new_k) = if cur_is_zero {
                    (src_c, src_m, src_y, src_k)
                } else {
                    let nc =
                        if named & stet_graphics::device::CMYK_C != 0 && !(opm1 && src_c == 0.0) {
                            src_c
                        } else {
                            cur_c
                        };
                    let nm =
                        if named & stet_graphics::device::CMYK_M != 0 && !(opm1 && src_m == 0.0) {
                            src_m
                        } else {
                            cur_m
                        };
                    let ny =
                        if named & stet_graphics::device::CMYK_Y != 0 && !(opm1 && src_y == 0.0) {
                            src_y
                        } else {
                            cur_y
                        };
                    let nk =
                        if named & stet_graphics::device::CMYK_K != 0 && !(opm1 && src_k == 0.0) {
                            src_k
                        } else {
                            cur_k
                        };
                    (nc, nm, ny, nk)
                };
                cmyk_buf[ci] = new_c as f32;
                cmyk_buf[ci + 1] = new_m as f32;
                cmyk_buf[ci + 2] = new_y as f32;
                cmyk_buf[ci + 3] = new_k as f32;
                // When the alt space is non-CMYK (e.g., DeviceN with Lab alt),
                // src_* came from named-colorant extraction and only describes
                // the named process plates — spot contributions are missing.
                // For fresh-paper pixels (cur_is_zero), reconstruct the visual
                // via the tint transform's alt → RGB output instead so the
                // spot's true colour shows through. Composite cells (cur not
                // zero) still go through CMYK → RGB on the plate-replaced
                // values so process plates from the underlay are honoured.
                let alt_is_non_cmyk = image_cs_alt_is_non_cmyk(&params.color_space);
                let (r, g, b) = if cur_is_zero
                    && alt_is_non_cmyk
                    && let Some(rgb) =
                        sample_pixel_visual_rgb(sample_data, &params.color_space, iw, row, col)
                {
                    rgb
                } else if let Some(icc_cache) = icc {
                    icc_cache
                        .convert_cmyk_readonly_with_intent(new_c, new_m, new_y, new_k, intent)
                        .unwrap_or_else(|| cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k))
                } else {
                    cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k)
                };
                let (r, g, b) = transfer_rgb(transfer, (r, g, b));
                if op_touched[mi] == 0 && px_data[pi + 3] > 0 {
                    op_bg[pi] = px_data[pi];
                    op_bg[pi + 1] = px_data[pi + 1];
                    op_bg[pi + 2] = px_data[pi + 2];
                    op_bg[pi + 3] = px_data[pi + 3];
                    op_touched[mi] = 1;
                }
                px_data[pi] = (r * 255.0).round() as u8;
                px_data[pi + 1] = (g * 255.0).round() as u8;
                px_data[pi + 2] = (b * 255.0).round() as u8;
                px_data[pi + 3] = 255;
                settle_covered(&mut px_data[pi..pi + 4], was, cov);
                continue;
            }

            let mut channels = params.painted_channels;
            // Non-CMYK images (painted_channels=0, e.g. Separation/DeviceN spot colors)
            // replace all CMYK channels with the tinted equivalent.
            if channels == 0 {
                channels = stet_graphics::device::CMYK_ALL;
            }
            let is_direct_cmyk = matches!(
                &params.color_space,
                ImageColorSpace::DeviceCMYK
                    | ImageColorSpace::ICCBased { n: 4, .. }
                    | ImageColorSpace::Mask { .. }
            );
            // Custom spot image: process plates stay untouched and the per-pixel
            // sampled CMYK is the spot's alt-CMYK, which we layer multiplicatively
            // onto the pixmap. For image masks, the spot identity lives on the
            // fill color (recognise them via painted_channels=0 paired with a
            // native-CMYK fill color from the alt-space conversion). Indexed
            // images inherit the base space, so an Indexed /DeviceCMYK palette
            // is NOT a custom spot even when painted_channels=0. Plain DeviceCMYK
            // / ICCBased(4) images keep is_custom_spot=false so standard OPM 1
            // behaviour still applies.
            let is_custom_spot = params.painted_channels == 0
                && !is_cmyk_color_space(&params.color_space)
                && match &params.color_space {
                    ImageColorSpace::Mask { color, .. } => color.native_cmyk.is_some(),
                    _ => true,
                };
            if params.overprint_mode == 1
                && channels == stet_graphics::device::CMYK_ALL
                && is_direct_cmyk
            {
                channels = 0;
                if src_c != 0.0 {
                    channels |= stet_graphics::device::CMYK_C;
                }
                if src_m != 0.0 {
                    channels |= stet_graphics::device::CMYK_M;
                }
                if src_y != 0.0 {
                    channels |= stet_graphics::device::CMYK_Y;
                }
                if src_k != 0.0 {
                    channels |= stet_graphics::device::CMYK_K;
                }
            }

            let cur_c = cmyk_buf[ci] as f64;
            let cur_m = cmyk_buf[ci + 1] as f64;
            let cur_y = cmyk_buf[ci + 2] as f64;
            let cur_k = cmyk_buf[ci + 3] as f64;
            let cur_is_clean = cur_c == 0.0 && cur_m == 0.0 && cur_y == 0.0 && cur_k == 0.0;
            let pixmap_has_colour = px_data[pi + 3] > 0
                && (px_data[pi] < 250 || px_data[pi + 1] < 250 || px_data[pi + 2] < 250);
            // Multiplicative ink-stacking only when the pixmap carries a real
            // backdrop: either this paint is a custom spot landing on an
            // already-coloured pixel, or the process-ink buffer is empty but
            // the pixmap shows colour (prior spot/RGB paint). On fresh paper
            // (alpha=0 → premultiplied (0,0,0,0)) multiplicative would darken
            // the fill to pure black, so those pixels fall through to the
            // replace path where the source RGB paints normally.
            let use_multiplicative = (is_custom_spot || cur_is_clean) && pixmap_has_colour;

            let new_c = if channels & stet_graphics::device::CMYK_C != 0 {
                src_c
            } else {
                cur_c
            };
            let new_m = if channels & stet_graphics::device::CMYK_M != 0 {
                src_m
            } else {
                cur_m
            };
            let new_y = if channels & stet_graphics::device::CMYK_Y != 0 {
                src_y
            } else {
                cur_y
            };
            let new_k = if channels & stet_graphics::device::CMYK_K != 0 {
                src_k
            } else {
                cur_k
            };

            if !is_custom_spot {
                cmyk_buf[ci] = new_c as f32;
                cmyk_buf[ci + 1] = new_m as f32;
                cmyk_buf[ci + 2] = new_y as f32;
                cmyk_buf[ci + 3] = new_k as f32;
            }

            let (r, g, b) = if use_multiplicative {
                let bg_r = px_data[pi] as f64 / 255.0;
                let bg_g = px_data[pi + 1] as f64 / 255.0;
                let bg_b = px_data[pi + 2] as f64 / 255.0;
                let over_r = if channels & stet_graphics::device::CMYK_C != 0 {
                    1.0 - src_c
                } else {
                    1.0
                };
                let over_g = if channels & stet_graphics::device::CMYK_M != 0 {
                    1.0 - src_m
                } else {
                    1.0
                };
                let over_b = if channels & stet_graphics::device::CMYK_Y != 0 {
                    1.0 - src_y
                } else {
                    1.0
                };
                let k_fac = if channels & stet_graphics::device::CMYK_K != 0 {
                    1.0 - src_k
                } else {
                    1.0
                };
                (
                    (bg_r * over_r * k_fac).clamp(0.0, 1.0),
                    (bg_g * over_g * k_fac).clamp(0.0, 1.0),
                    (bg_b * over_b * k_fac).clamp(0.0, 1.0),
                )
            } else {
                // As in render_overprint_fill: the transfer function goes on
                // the colour this paint resolves, not on stacked ink.
                let rgb = if let Some(icc_cache) = icc {
                    icc_cache
                        .convert_cmyk_readonly_with_intent(new_c, new_m, new_y, new_k, intent)
                        .unwrap_or_else(|| cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k))
                } else {
                    cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k)
                };
                transfer_rgb(transfer, rgb)
            };

            // Snapshot the pre-paint pixmap so a later overprint fill/stroke
            // at this pixel can blend against it (see render_overprint_fill).
            if op_touched[mi] == 0 && px_data[pi + 3] > 0 {
                op_bg[pi] = px_data[pi];
                op_bg[pi + 1] = px_data[pi + 1];
                op_bg[pi + 2] = px_data[pi + 2];
                op_bg[pi + 3] = px_data[pi + 3];
                op_touched[mi] = 1;
            }

            px_data[pi] = (r * 255.0).round() as u8;
            px_data[pi + 1] = (g * 255.0).round() as u8;
            px_data[pi + 2] = (b * 255.0).round() as u8;
            px_data[pi + 3] = 255;
            settle_covered(&mut px_data[pi..pi + 4], was, cov);
        }
    }
}

/// The rows and columns of an `out` pixmap that an image `size` pixels
/// across can reach, where `image_to_device` takes image pixels to device
/// space and pixel `(bx, by)` has its centre at
/// `((bx + 0.5) / scale + vp)`. `None` when it reaches none of them.
///
/// It is a bound, two pixels generous each way: whether a pixel takes a
/// sample is still decided by taking its centre back to the image, and the
/// two transforms need not agree to the last bit about a pixel on the edge.
fn image_pixel_span(
    image_to_device: &Matrix,
    size: (u32, u32),
    vp: (f64, f64),
    scale: (f64, f64),
    out: (u32, u32),
) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    let m = image_to_device;
    let (w, h) = (size.0 as f64, size.1 as f64);
    let (mut x0, mut y0) = (f64::INFINITY, f64::INFINITY);
    let (mut x1, mut y1) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (ix, iy) in [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)] {
        let bx = (m.a * ix + m.c * iy + m.tx - vp.0) * scale.0 - 0.5;
        let by = (m.b * ix + m.d * iy + m.ty - vp.1) * scale.1 - 0.5;
        if !bx.is_finite() || !by.is_finite() {
            // No bound to be had: every pixel is tested, as before.
            return Some((0..out.1 as usize, 0..out.0 as usize));
        }
        x0 = x0.min(bx);
        x1 = x1.max(bx);
        y0 = y0.min(by);
        y1 = y1.max(by);
    }
    const SLACK: f64 = 2.0;
    let span = |lo: f64, hi: f64, len: u32| {
        let first = (lo.floor() - SLACK).clamp(0.0, len as f64) as usize;
        let end = (hi.ceil() + SLACK + 1.0).clamp(0.0, len as f64) as usize;
        (first < end).then_some(first..end)
    };
    Some((span(y0, y1, out.1)?, span(x0, x1, out.0)?))
}

/// Update CMYK buffer for a non-overprint image.
///
/// For native-CMYK image color spaces (DeviceCMYK / ICCBased(4) / Separation
/// or DeviceN with CMYK alt), the source CMYK is sampled directly via
/// `sample_pixel_cmyk`. For non-CMYK source spaces (RGB/Gray/Lab/etc.), the
/// already-composited pixmap pixel is read and reverse-converted to CMYK via
/// the system CMYK ICC profile, falling back to the PLRM formula. This keeps
/// the parallel CMYK buffer faithful for any image painter inside a
/// CMYK-tracked context.
#[expect(clippy::too_many_arguments)]
fn update_cmyk_buffer_for_image(
    cmyk_buf: &mut [f32],
    sample_data: &[u8],
    pixmap_rgba: &[u8],
    params: &ImageParams,
    vp_x: f32,
    vp_y: f32,
    scale_x: f32,
    scale_y: f32,
    out_w: u32,
    out_h: u32,
    clip_region: &Option<ClipRegion>,
    icc: Option<&IccCache>,
) {
    let iw = params.width as usize;
    let ih = params.height as usize;
    let Some(image_inv) = params.image_matrix.invert() else {
        return;
    };
    let combined = params.ctm.concat(&image_inv);
    let Some(inv_combined) = combined.invert() else {
        return;
    };
    let stride = out_w as usize;
    let inv_sx = 1.0 / scale_x as f64;
    let inv_sy = 1.0 / scale_y as f64;

    let mask_info = if let ImageColorSpace::Mask {
        color, polarity, ..
    } = &params.color_space
    {
        let Some((c, m, y, k)) = color.native_cmyk else {
            return;
        };
        Some((
            c as f32,
            m as f32,
            y as f32,
            k as f32,
            *polarity,
            iw.div_ceil(8),
        ))
    } else {
        None
    };

    let clip_data: Option<&[u8]> = match clip_region {
        Some(ClipRegion::Mask(m)) => Some(m.data()),
        _ => None,
    };
    let clip_rect = match clip_region {
        Some(ClipRegion::Rect(r, _)) => Some(*r),
        _ => None,
    };

    // Only the pixels the image lands on are visited. A page can paint
    // thousands of small images, and looking at every pixel of the band for
    // each of them cost far more than painting them did.
    let Some((rows, cols)) = image_pixel_span(
        &combined,
        (params.width, params.height),
        (vp_x as f64, vp_y as f64),
        (scale_x as f64, scale_y as f64),
        (out_w, out_h),
    ) else {
        return;
    };

    for by in rows {
        for bx in cols.clone() {
            if let Some(ref r) = clip_rect
                && ((by as u32) < r.y0
                    || (by as u32) >= r.y1
                    || (bx as u32) < r.x0
                    || (bx as u32) >= r.x1)
            {
                continue;
            }
            // The record of inks takes any pixel the clip lets through at
            // all, as a fill's does (`update_cmyk_buffer_for_fill`).
            if let Some(clip) = clip_data
                && clip[by * stride + bx] == 0
            {
                continue;
            }

            let dx = (bx as f64 + 0.5) * inv_sx + vp_x as f64;
            let dy = (by as f64 + 0.5) * inv_sy + vp_y as f64;
            let ix = inv_combined.a * dx + inv_combined.c * dy + inv_combined.tx;
            let iy = inv_combined.b * dx + inv_combined.d * dy + inv_combined.ty;

            let col = ix.floor() as i64;
            let row = iy.floor() as i64;
            if col < 0 || col >= iw as i64 || row < 0 || row >= ih as i64 {
                continue;
            }
            let col = col as usize;
            let row = row as usize;

            let ci = (by * stride + bx) * 4;
            if let Some((sc, sm, sy, sk, polarity, bytes_per_row)) = mask_info {
                let byte_idx = row * bytes_per_row + col / 8;
                let bit_offset = 7 - (col % 8);
                let bit = if byte_idx < sample_data.len() {
                    (sample_data[byte_idx] >> bit_offset) & 1
                } else {
                    0
                };
                let paint = if polarity { bit == 1 } else { bit == 0 };
                if paint {
                    cmyk_buf[ci] = sc;
                    cmyk_buf[ci + 1] = sm;
                    cmyk_buf[ci + 2] = sy;
                    cmyk_buf[ci + 3] = sk;
                }
            } else if let Some((sc, sm, sy, sk)) =
                sample_pixel_cmyk(sample_data, &params.color_space, iw, row, col)
            {
                cmyk_buf[ci] = sc as f32;
                cmyk_buf[ci + 1] = sm as f32;
                cmyk_buf[ci + 2] = sy as f32;
                cmyk_buf[ci + 3] = sk as f32;
            } else if ci + 3 < pixmap_rgba.len() && pixmap_rgba[ci + 3] > 0 {
                // Non-CMYK source space: reverse-convert the composited pixmap
                // pixel to CMYK via the system profile. Falls back to PLRM
                // (1 − r, 1 − g, 1 − b, 0) when no ICC reverse is available.
                let r = pixmap_rgba[ci] as f64 / 255.0;
                let g = pixmap_rgba[ci + 1] as f64 / 255.0;
                let b = pixmap_rgba[ci + 2] as f64 / 255.0;
                let cmyk =
                    if let Some(c) = icc.and_then(|i| i.convert_rgb_to_cmyk_readonly(r, g, b)) {
                        c
                    } else {
                        [
                            (1.0 - r).clamp(0.0, 1.0),
                            (1.0 - g).clamp(0.0, 1.0),
                            (1.0 - b).clamp(0.0, 1.0),
                            0.0,
                        ]
                    };
                cmyk_buf[ci] = cmyk[0] as f32;
                cmyk_buf[ci + 1] = cmyk[1] as f32;
                cmyk_buf[ci + 2] = cmyk[2] as f32;
                cmyk_buf[ci + 3] = cmyk[3] as f32;
            }
        }
    }
}
/// Check if an image color space can be rendered through the overprint path.
/// Image masks always work (they use the fill color's native CMYK).
/// Other color spaces must be CMYK-resolvable via `sample_pixel_cmyk`.
fn image_supports_overprint(cs: &ImageColorSpace) -> bool {
    use stet_graphics::device::cmyk_channel_for_name;
    match cs {
        ImageColorSpace::Mask { .. } => true,
        ImageColorSpace::DeviceCMYK | ImageColorSpace::ICCBased { n: 4, .. } => true,
        ImageColorSpace::Separation {
            alt_space, name, ..
        } => {
            matches!(
                alt_space.as_ref(),
                ImageColorSpace::DeviceCMYK | ImageColorSpace::ICCBased { n: 4, .. }
            ) || cmyk_channel_for_name(name) != 0
        }
        ImageColorSpace::DeviceN {
            alt_space, names, ..
        } => {
            matches!(
                alt_space.as_ref(),
                ImageColorSpace::DeviceCMYK | ImageColorSpace::ICCBased { n: 4, .. }
            ) || names.iter().any(|n| cmyk_channel_for_name(n) != 0)
        }
        ImageColorSpace::Indexed { base, .. } => image_supports_overprint(base),
        _ => false,
    }
}

/// Check if an image color space is CMYK-based (DeviceCMYK, ICCBased 4-component, or Indexed over CMYK).
fn is_cmyk_color_space(cs: &ImageColorSpace) -> bool {
    match cs {
        ImageColorSpace::DeviceCMYK => true,
        ImageColorSpace::ICCBased { n: 4, .. } => true,
        ImageColorSpace::Indexed { base, .. } => is_cmyk_color_space(base),
        _ => false,
    }
}

/// True when an image's color space is a Separation/DeviceN with at least
/// one non-process spot colorant. These images represent paint that affects
/// a virtual spot plate; the per-pixel CMYK produced by the tint transform
/// (when alt is CMYK) — or extracted directly from named process colorants
/// (when alt is non-CMYK) — must blend with the tracked CMYK buffer per
/// OPM=1: named process plates are replaced and unnamed plates are preserved.
fn image_cs_has_spot_tint_transform(cs: &ImageColorSpace) -> bool {
    use stet_graphics::device::cmyk_channel_for_name;
    let is_cmyk_alt = |alt: &ImageColorSpace| {
        matches!(
            alt,
            ImageColorSpace::DeviceCMYK | ImageColorSpace::ICCBased { n: 4, .. }
        )
    };
    match cs {
        ImageColorSpace::Separation {
            name, alt_space, ..
        } => cmyk_channel_for_name(name) == 0 && is_cmyk_alt(alt_space.as_ref()),
        ImageColorSpace::DeviceN {
            names, alt_space, ..
        } => {
            let has_spot = names.iter().any(|n| cmyk_channel_for_name(n) == 0);
            let has_process = names.iter().any(|n| cmyk_channel_for_name(n) != 0);
            has_spot && (is_cmyk_alt(alt_space.as_ref()) || has_process)
        }
        ImageColorSpace::Indexed { base, .. } => image_cs_has_spot_tint_transform(base),
        _ => false,
    }
}

/// True when the image's tint transform alt is non-CMYK (Lab/RGB/Gray/etc.).
/// In that case the per-pixel CMYK from `sample_pixel_cmyk` only carries the
/// named process colorants extracted directly — it doesn't capture spot
/// colorant contributions, so visual painting (when the buffer is fresh)
/// must come from `sample_pixel_visual_rgb` instead of CMYK→RGB conversion.
fn image_cs_alt_is_non_cmyk(cs: &ImageColorSpace) -> bool {
    let is_cmyk_alt = |alt: &ImageColorSpace| {
        matches!(
            alt,
            ImageColorSpace::DeviceCMYK | ImageColorSpace::ICCBased { n: 4, .. }
        )
    };
    match cs {
        ImageColorSpace::Separation { alt_space, .. }
        | ImageColorSpace::DeviceN { alt_space, .. } => !is_cmyk_alt(alt_space.as_ref()),
        ImageColorSpace::Indexed { base, .. } => image_cs_alt_is_non_cmyk(base),
        _ => false,
    }
}

/// Sample a pixel's visual RGB (0..1) via the tint-transform → alt-space →
/// RGB chain. Used by the spot-tint overprint path when the image's alt is
/// non-CMYK; for those images the named-colorant CMYK extraction loses the
/// spot contribution, but the tint table still produces the correct visual.
fn sample_pixel_visual_rgb(
    sample_data: &[u8],
    cs: &ImageColorSpace,
    iw: usize,
    row: usize,
    col: usize,
) -> Option<(f64, f64, f64)> {
    let to_f64 = |(r, g, b): (u8, u8, u8)| (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    match cs {
        ImageColorSpace::Separation {
            alt_space,
            tint_table,
            ..
        } => {
            let si = row * iw + col;
            if si >= sample_data.len() {
                return None;
            }
            let tint = sample_data[si] as f32 / 255.0;
            let no = tint_table.num_outputs as usize;
            let mut comps = vec![0.0f32; no];
            tint_table.lookup_1d(tint, &mut comps);
            Some(to_f64(alt_comps_to_rgb(&comps, alt_space)))
        }
        ImageColorSpace::DeviceN {
            alt_space,
            tint_table,
            ..
        } => {
            let ni = tint_table.num_inputs as usize;
            let si = (row * iw + col) * ni;
            if si + ni > sample_data.len() {
                return None;
            }
            let mut inputs = vec![0.0f32; ni];
            for (c, inp) in inputs.iter_mut().enumerate() {
                *inp = sample_data[si + c] as f32 / 255.0;
            }
            let no = tint_table.num_outputs as usize;
            let mut comps = vec![0.0f32; no];
            tint_table.lookup_nd(&inputs, &mut comps);
            Some(to_f64(alt_comps_to_rgb(&comps, alt_space)))
        }
        ImageColorSpace::Indexed {
            base,
            hival,
            lookup,
        } => {
            let pi = row * iw + col;
            if pi >= sample_data.len() {
                return None;
            }
            let idx = (sample_data[pi] as usize).min(*hival as usize);
            let base_ncomp = base.num_components() as usize;
            let li = idx * base_ncomp;
            if li + base_ncomp > lookup.len() {
                return None;
            }
            match base.as_ref() {
                ImageColorSpace::Separation {
                    alt_space,
                    tint_table,
                    ..
                } => {
                    let tint = lookup[li] as f32 / 255.0;
                    let no = tint_table.num_outputs as usize;
                    let mut comps = vec![0.0f32; no];
                    tint_table.lookup_1d(tint, &mut comps);
                    Some(to_f64(alt_comps_to_rgb(&comps, alt_space)))
                }
                ImageColorSpace::DeviceN {
                    alt_space,
                    tint_table,
                    ..
                } => {
                    let ni = tint_table.num_inputs as usize;
                    let mut inputs = vec![0.0f32; ni];
                    for (c, inp) in inputs.iter_mut().enumerate() {
                        if c < base_ncomp {
                            *inp = lookup[li + c] as f32 / 255.0;
                        }
                    }
                    let no = tint_table.num_outputs as usize;
                    let mut comps = vec![0.0f32; no];
                    tint_table.lookup_nd(&inputs, &mut comps);
                    Some(to_f64(alt_comps_to_rgb(&comps, alt_space)))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Extract CMYK values from DeviceN colorant inputs by mapping each named
/// process colorant directly to its CMYK channel. Spot colorants and `/None`
/// don't contribute. Used when the DeviceN's alt is non-CMYK so the tint
/// transform can't produce CMYK; the named-colorant inputs are themselves the
/// per-pixel ink amounts for the named process plates.
fn devicen_named_cmyk(names: &[Vec<u8>], inputs: &[u8]) -> (f64, f64, f64, f64) {
    use stet_graphics::device::{CMYK_C, CMYK_K, CMYK_M, CMYK_Y, cmyk_channel_for_name};
    let mut c = 0.0;
    let mut m = 0.0;
    let mut y = 0.0;
    let mut k = 0.0;
    for (i, name) in names.iter().enumerate() {
        let bit = cmyk_channel_for_name(name);
        if bit == 0 {
            continue;
        }
        let v = inputs.get(i).copied().unwrap_or(0) as f64 / 255.0;
        if bit & CMYK_C != 0 {
            c = v;
        }
        if bit & CMYK_M != 0 {
            m = v;
        }
        if bit & CMYK_Y != 0 {
            y = v;
        }
        if bit & CMYK_K != 0 {
            k = v;
        }
    }
    (c, m, y, k)
}

/// Sample a single pixel's CMYK values from image data, handling DeviceCMYK,
/// ICCBased(4), Separation/DeviceN (CMYK alt via tint table, or non-CMYK alt
/// via named-colorant extraction), and Indexed color spaces. Returns None for
/// non-CMYK images.
fn sample_pixel_cmyk(
    sample_data: &[u8],
    cs: &ImageColorSpace,
    iw: usize,
    row: usize,
    col: usize,
) -> Option<(f64, f64, f64, f64)> {
    use stet_graphics::device::cmyk_channel_for_name;
    let is_cmyk_alt = |alt: &ImageColorSpace| {
        matches!(
            alt,
            ImageColorSpace::DeviceCMYK | ImageColorSpace::ICCBased { n: 4, .. }
        )
    };
    match cs {
        ImageColorSpace::DeviceCMYK | ImageColorSpace::ICCBased { n: 4, .. } => {
            let si = (row * iw + col) * 4;
            if si + 3 < sample_data.len() {
                Some((
                    sample_data[si] as f64 / 255.0,
                    sample_data[si + 1] as f64 / 255.0,
                    sample_data[si + 2] as f64 / 255.0,
                    sample_data[si + 3] as f64 / 255.0,
                ))
            } else {
                None
            }
        }
        ImageColorSpace::Separation {
            alt_space,
            tint_table,
            name,
        } => {
            let si = row * iw + col;
            if si >= sample_data.len() {
                return None;
            }
            let tint = sample_data[si] as f32 / 255.0;
            if is_cmyk_alt(alt_space.as_ref()) {
                let mut alt = [0.0f32; 4];
                tint_table.lookup_1d(tint, &mut alt);
                return Some((alt[0] as f64, alt[1] as f64, alt[2] as f64, alt[3] as f64));
            }
            // Non-CMYK alt: only a named process colorant is recoverable.
            let bit = cmyk_channel_for_name(name);
            if bit == 0 {
                return None;
            }
            let names = vec![name.clone()];
            let inputs = [(tint * 255.0).round() as u8];
            Some(devicen_named_cmyk(&names, &inputs))
        }
        ImageColorSpace::DeviceN {
            alt_space,
            tint_table,
            names,
        } => {
            let ni = tint_table.num_inputs as usize;
            let si = (row * iw + col) * ni;
            if si + ni > sample_data.len() {
                return None;
            }
            if is_cmyk_alt(alt_space.as_ref()) {
                let mut inputs = vec![0.0f32; ni];
                for (c, inp) in inputs.iter_mut().enumerate() {
                    *inp = sample_data[si + c] as f32 / 255.0;
                }
                let mut alt = [0.0f32; 4];
                tint_table.lookup_nd(&inputs, &mut alt);
                return Some((alt[0] as f64, alt[1] as f64, alt[2] as f64, alt[3] as f64));
            }
            // Non-CMYK alt: extract from named process colorants directly.
            if !names.iter().any(|n| cmyk_channel_for_name(n) != 0) {
                return None;
            }
            Some(devicen_named_cmyk(names, &sample_data[si..si + ni]))
        }
        ImageColorSpace::Indexed {
            base,
            hival,
            lookup,
        } => {
            let pi = row * iw + col;
            if pi >= sample_data.len() {
                return None;
            }
            let idx = sample_data[pi] as usize;
            let idx = idx.min(*hival as usize);
            let base_ncomp = base.num_components() as usize;
            let li = idx * base_ncomp;
            // For direct CMYK base (4 components): read CMYK from lookup table
            if is_cmyk_color_space(base) && base_ncomp == 4 && li + 3 < lookup.len() {
                return Some((
                    lookup[li] as f64 / 255.0,
                    lookup[li + 1] as f64 / 255.0,
                    lookup[li + 2] as f64 / 255.0,
                    lookup[li + 3] as f64 / 255.0,
                ));
            }
            // For Separation/DeviceN base: extract base components from lookup, then tint
            if li + base_ncomp <= lookup.len() {
                match base.as_ref() {
                    ImageColorSpace::Separation {
                        alt_space,
                        tint_table,
                        name,
                    } => {
                        let tint = lookup[li] as f32 / 255.0;
                        if is_cmyk_alt(alt_space.as_ref()) {
                            let mut alt = [0.0f32; 4];
                            tint_table.lookup_1d(tint, &mut alt);
                            return Some((
                                alt[0] as f64,
                                alt[1] as f64,
                                alt[2] as f64,
                                alt[3] as f64,
                            ));
                        }
                        // Non-CMYK alt: only named process colorants extractable.
                        let bit = cmyk_channel_for_name(name);
                        if bit == 0 {
                            return None;
                        }
                        let names = vec![name.clone()];
                        let inputs = [(tint * 255.0).round() as u8];
                        return Some(devicen_named_cmyk(&names, &inputs));
                    }
                    ImageColorSpace::DeviceN {
                        alt_space,
                        tint_table,
                        names,
                    } => {
                        let ni = tint_table.num_inputs as usize;
                        if is_cmyk_alt(alt_space.as_ref()) {
                            let mut inputs = vec![0.0f32; ni];
                            for (c, inp) in inputs.iter_mut().enumerate() {
                                if c < base_ncomp {
                                    *inp = lookup[li + c] as f32 / 255.0;
                                }
                            }
                            let mut alt = [0.0f32; 4];
                            tint_table.lookup_nd(&inputs, &mut alt);
                            return Some((
                                alt[0] as f64,
                                alt[1] as f64,
                                alt[2] as f64,
                                alt[3] as f64,
                            ));
                        }
                        // Non-CMYK alt: extract from named process colorants directly.
                        if !names.iter().any(|n| cmyk_channel_for_name(n) != 0) {
                            return None;
                        }
                        let take = ni.min(base_ncomp);
                        return Some(devicen_named_cmyk(names, &lookup[li..li + take]));
                    }
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}
/// Banded rendering as a free function — runs on a background thread.
///
/// Renders the display list in horizontal bands and streams the output
/// to a `PageSink`. This function is self-contained: it creates its own
/// band pixmaps, clip state, and streams rows to the sink.
#[expect(clippy::too_many_arguments)]
fn render_banded_to_sink(
    page_w: u32,
    page_h: u32,
    band_h: u32,
    dpi: f64,
    list: &DisplayList,
    sink: &mut dyn stet_graphics::device::PageSink,
    icc_cache: &IccCache,
    no_aa: bool,
    page_background: PageBackground,
    layer_set: &LayerSet,
) -> Result<(), String> {
    // Precompute Y bounding boxes for culling
    let bboxes = precompute_bboxes(list, dpi);

    // Build clip epochs — groups of elements between InitClip boundaries.
    // Epochs whose paint elements don't overlap a band can be skipped entirely,
    // avoiding both the per-element iteration AND clip mask rasterization.
    let epochs = build_clip_epochs(list, &bboxes);

    // Pre-populate clip_mask_seen so repeated clip paths get cached from first band
    let clip_seen = precompute_clip_seen(list);
    let clip_neighbours = ClipNeighbours::build(list);

    let needs_cmyk_buffer = page_needs_cmyk_buffer(list);

    // Pre-convert and prescale images once (instead of per-band)
    let preprocessed_images = preprocess_images_for_bands(list, Some(icc_cache), layer_set);

    // Extra rows rendered above and below each band to provide anti-aliasing
    // context at band seams. Without this, tiny-skia clips geometry at the
    // pixmap edge, producing visible discontinuities in thin diagonal strokes.
    const BAND_OVERLAP: u32 = 6;

    let render_h = band_h + 2 * BAND_OVERLAP;

    // Initialize the sink for this page
    sink.begin_page(page_w, page_h)?;

    let num_bands = page_h.div_ceil(band_h);
    let elements = list.elements();
    let row_bytes = page_w as usize * 4;
    let icc_ref = Some(icc_cache);

    // Closure that renders a single band and returns its RGBA pixels.
    let render_band = |band_idx: u32| -> Vec<u8> {
        let y_start = band_idx * band_h;
        let actual_h = (page_h - y_start).min(band_h);

        let render_y_start = y_start.saturating_sub(BAND_OVERLAP);
        let render_y_end_f = ((y_start + actual_h + BAND_OVERLAP).min(page_h)) as f64;
        let band_offset = y_start - render_y_start;

        let mut band_pixmap = Pixmap::new(page_w, render_h).expect("Failed to create band pixmap");
        // Start transparent — white background composited after content rendering
        band_pixmap.as_mut().data_mut().fill(0x00);
        let mesh_crowd = MeshCrowd::build(
            list,
            layer_set,
            (0.0, render_y_start as f32),
            (1.0, 1.0),
            (page_w, render_h),
        );

        let cmyk_buf = if needs_cmyk_buffer {
            // CMYK buffer for the render region (including overlap)
            Some(vec![0.0f32; page_w as usize * render_h as usize * 4])
        } else {
            None
        };

        let mut band_state = BandState {
            clip_region: None,
            spare_mask: None,
            clip_mask_cache: HashMap::new(),
            clip_mask_seen: clip_seen.clone(),
            clip_meetings: ClipMeetings::default(),
            stroke_run: StrokeRun::default(),
            mask_pool: Vec::new(),
            cmyk_buffer: cmyk_buf,
            op_bg_snapshot: None,
            op_touched: None,
            spot_mask: None,
        };

        // Epoch-based replay
        for epoch in &epochs {
            if !epoch.has_erase_page {
                match epoch.paint_bbox {
                    Some(ref pb)
                        if pb.y_max <= render_y_start as f64 || pb.y_min >= render_y_end_f =>
                    {
                        continue;
                    }
                    None => continue,
                    _ => {}
                }
            }

            for i in epoch.start_idx..epoch.end_idx {
                // OcgGroups containing Clip/InitClip must always be
                // processed so their clip-state changes apply for every
                // band — per-element Y culling would strand clip mutations
                // inside a group whose paint content doesn't touch the
                // current band.
                let force_process = matches!(
                    &elements[i],
                    DisplayElement::OcgGroup { elements: inner, .. }
                        if contains_clip_op(inner)
                );
                if !force_process
                    && let Some(ref bbox) = bboxes[i]
                    && (bbox.y_max <= render_y_start as f64 || bbox.y_min >= render_y_end_f)
                {
                    continue;
                }
                let ctx = RenderContext {
                    vp_x: 0.0,
                    vp_y: render_y_start as f32,
                    scale_x: 1.0,
                    scale_y: 1.0,
                    out_w: page_w,
                    out_h: render_h,
                    effective_dpi: dpi,
                    icc: icc_ref,
                    image_cache: None,
                    preprocessed: Some(&preprocessed_images),
                    elem_idx: i,
                    no_aa,
                    opm_zero_transparent: false,
                    knockout_painter_pass: KnockoutPainterPass::None,
                    parent_group_isolated: false,
                    blending_cmyk: list.page_group_color_space()
                        == stet_graphics::display_list::GroupColorSpace::DeviceCMYK,
                    alpha_extraction_pass: false,
                    layer_set,
                    clip_neighbours: Some(&clip_neighbours),
                    mesh_crowd: Some(&mesh_crowd),
                    enclosing_clip: None,
                    transfer_suppressed: false,
                };
                render_element(&mut band_pixmap, &mut band_state, &elements[i], &ctx);
            }
        }

        // Composite content onto white background (premultiplied alpha), or
        // keep it transparent
        finish_page_pixels(band_pixmap.data_mut(), page_background);

        // Extract only the actual band rows (skip overlap)
        let start_byte = band_offset as usize * row_bytes;
        let total_bytes = actual_h as usize * row_bytes;
        band_pixmap.data()[start_byte..start_byte + total_bytes].to_vec()
    };

    // Render bands in parallel (when available), write to sink in order.
    #[cfg(feature = "parallel")]
    {
        // Process in chunks of `chunk_size` bands to limit peak memory
        // (each rendered band is ~band_h * page_w * 4 bytes).
        // Cap at 8 threads — sequential sink writing bottleneck means
        // additional cores yield no speedup (benchmarked: 8→7.8s plateau).
        let chunk_size = rayon::current_num_threads().max(1);

        for chunk_start in (0..num_bands).step_by(chunk_size) {
            let chunk_end = (chunk_start + chunk_size as u32).min(num_bands);

            let rendered: Vec<Vec<u8>> = (chunk_start..chunk_end)
                .into_par_iter()
                .map(&render_band)
                .collect();

            for (i, band_data) in rendered.iter().enumerate() {
                let band_idx = chunk_start + i as u32;
                let y_start = band_idx * band_h;
                let actual_h = (page_h - y_start).min(band_h);
                sink.write_rows(band_data, actual_h)?;
            }
        }
    }
    #[cfg(not(feature = "parallel"))]
    {
        // Sequential single-threaded rendering
        for band_idx in 0..num_bands {
            let band_data = render_band(band_idx);
            let y_start = band_idx * band_h;
            let actual_h = (page_h - y_start).min(band_h);
            sink.write_rows(&band_data, actual_h)?;
        }
    }

    sink.end_page()
}

/// 2D bounding box in device pixels.
#[derive(Clone, Copy)]
struct BBox2D {
    x_min: f64,
    y_min: f64,
    x_max: f64,
    y_max: f64,
}

/// Compute full 2D bounding boxes for display list elements (for viewport culling).
fn precompute_full_bboxes(list: &DisplayList, dpi: f64) -> Vec<Option<BBox2D>> {
    list.elements()
        .iter()
        .map(|elem| match elem {
            DisplayElement::Fill { path, params } => fill_painted_full_bbox(path, params, dpi),
            DisplayElement::Stroke { path, params } => stroke_device_full_bbox(path, params, dpi),
            DisplayElement::Image { params, .. } => image_full_bbox(params),
            DisplayElement::AxialShading { params } => shading_full_bbox(&params.bbox, &params.ctm),
            DisplayElement::RadialShading { params } => {
                shading_full_bbox(&params.bbox, &params.ctm)
            }
            DisplayElement::MeshShading { params } => shading_full_bbox(&params.bbox, &params.ctm),
            DisplayElement::PatchShading { params } => shading_full_bbox(&params.bbox, &params.ctm),
            DisplayElement::PatternFill { params } => pattern_fill_full_bbox(params),
            DisplayElement::Group { params, .. } => Some(BBox2D {
                x_min: params.bbox[0],
                y_min: params.bbox[1],
                x_max: params.bbox[2],
                y_max: params.bbox[3],
            }),
            DisplayElement::SoftMasked { params, .. } => Some(BBox2D {
                x_min: params.bbox[0],
                y_min: params.bbox[1],
                x_max: params.bbox[2],
                y_max: params.bbox[3],
            }),
            DisplayElement::OcgGroup { elements, .. } => {
                // The layer's bounds whatever its default visibility, as
                // in `precompute_bboxes`: a `PreparedDisplayList` outlives
                // any one `LayerSet`.
                let child_bboxes = precompute_full_bboxes(elements, dpi);
                let mut x_min = f64::INFINITY;
                let mut y_min = f64::INFINITY;
                let mut x_max = f64::NEG_INFINITY;
                let mut y_max = f64::NEG_INFINITY;
                for cb in child_bboxes.into_iter().flatten() {
                    x_min = x_min.min(cb.x_min);
                    y_min = y_min.min(cb.y_min);
                    x_max = x_max.max(cb.x_max);
                    y_max = y_max.max(cb.y_max);
                }
                if x_min <= x_max && y_min <= y_max {
                    Some(BBox2D {
                        x_min,
                        y_min,
                        x_max,
                        y_max,
                    })
                } else {
                    None
                }
            }
            // Paint nothing, so they have no extent; see `precompute_bboxes`.
            DisplayElement::Text { .. } | DisplayElement::TextRun { .. } => None,
            _ => None, // Clip, InitClip, ErasePage: always process
        })
        .collect()
}

/// Compute the device-space bounding box of a Clip element's path.
///
/// Clip paths emitted by the PDF reader use `ctm = identity`, so the path
/// segments are already in device space. For Clips that come from other
/// sources (PostScript, the pattern transform path), the `ctm` field may
/// be non-identity and the path is in user space — transform the path's
/// bbox corners through the CTM in that case. Stroke-clips are expanded
/// by half the line width.
fn clip_path_bbox(path: &PsPath, params: &ClipParams) -> Option<BBox2D> {
    let mut bbox = path_full_bbox(path)?;
    let ctm = &params.ctm;
    let is_identity = ctm.a == 1.0
        && ctm.b == 0.0
        && ctm.c == 0.0
        && ctm.d == 1.0
        && ctm.tx == 0.0
        && ctm.ty == 0.0;
    if !is_identity {
        let corners = [
            ctm.transform_point(bbox.x_min, bbox.y_min),
            ctm.transform_point(bbox.x_max, bbox.y_min),
            ctm.transform_point(bbox.x_min, bbox.y_max),
            ctm.transform_point(bbox.x_max, bbox.y_max),
        ];
        bbox.x_min = corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min);
        bbox.x_max = corners
            .iter()
            .map(|c| c.0)
            .fold(f64::NEG_INFINITY, f64::max);
        bbox.y_min = corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
        bbox.y_max = corners
            .iter()
            .map(|c| c.1)
            .fold(f64::NEG_INFINITY, f64::max);
    }
    if let Some(sp) = &params.stroke_params {
        let scale = (ctm.a * ctm.a + ctm.b * ctm.b)
            .sqrt()
            .max((ctm.c * ctm.c + ctm.d * ctm.d).sqrt())
            .max(1.0);
        let expand = sp.line_width * 0.5 * scale;
        bbox.x_min -= expand;
        bbox.x_max += expand;
        bbox.y_min -= expand;
        bbox.y_max += expand;
    }
    Some(bbox)
}

/// Intersect two bboxes; returns `None` if they don't overlap.
fn intersect_bbox(a: &BBox2D, b: &BBox2D) -> Option<BBox2D> {
    let x_min = a.x_min.max(b.x_min);
    let y_min = a.y_min.max(b.y_min);
    let x_max = a.x_max.min(b.x_max);
    let y_max = a.y_max.min(b.y_max);
    if x_min < x_max && y_min < y_max {
        Some(BBox2D {
            x_min,
            y_min,
            x_max,
            y_max,
        })
    } else {
        None
    }
}

/// Compute the union of all paint elements' device-space bounds in
/// `list`, with awareness of the active clip stack.
///
/// Used by the soft-mask rasterization path: a SoftMasked element's
/// `params.bbox` is derived from the form's `/BBox` transformed by the
/// gs-time CTM, but the form's internal `cm` operators may translate
/// individual paint elements outside that bbox. The mask raster needs to
/// be sized against the actual paint bounds, not the form bbox.
///
/// **Why clip-awareness matters**: a mask form may contain a shading
/// without an explicit `/BBox`, in which case `precompute_full_bboxes`
/// returns a sentinel "infinite" bbox (`shading_full_bbox` falls back to
/// `0..1e9`) so band rendering doesn't cull it. If `compute_paint_bounds`
/// just unioned that, the result would exceed the mask raster size cap
/// and `rasterize_mask` would return `None`, making the entire SoftMasked
/// element invisible. Tracking the active clip stack lets us bound those
/// shadings to their effective paint area.
///
/// Returns `None` when the list contains no paintable elements or when
/// no element survives clip culling.
fn compute_paint_bounds(list: &DisplayList, dpi: f64) -> Option<BBox2D> {
    // Active clip stack: each entry is the intersection so far. The
    // current clip is `clip_stack.last()`; an empty stack means
    // "unbounded" (no clip established yet, or just after InitClip).
    let mut clip_stack: Vec<BBox2D> = Vec::new();
    let mut union: Option<BBox2D> = None;

    let push_paint = |union: &mut Option<BBox2D>, clip_stack: &[BBox2D], bbox: BBox2D| {
        // Intersect against the active clip if any. If the clip is
        // tighter than the bbox, the visible region is the intersection;
        // if the bbox is fully clipped away, skip it.
        let visible = match clip_stack.last() {
            Some(clip) => match intersect_bbox(clip, &bbox) {
                Some(b) => b,
                None => return,
            },
            None => bbox,
        };
        *union = Some(match union.take() {
            None => visible,
            Some(u) => BBox2D {
                x_min: u.x_min.min(visible.x_min),
                y_min: u.y_min.min(visible.y_min),
                x_max: u.x_max.max(visible.x_max),
                y_max: u.y_max.max(visible.y_max),
            },
        });
    };

    for elem in list.elements() {
        match elem {
            DisplayElement::Clip { path, params } => {
                if let Some(cb) = clip_path_bbox(path, params) {
                    let new_top = match clip_stack.last() {
                        Some(prev) => match intersect_bbox(prev, &cb) {
                            Some(b) => b,
                            // Clip cleared the visible region; push an
                            // empty bbox so subsequent paints are
                            // clipped away.
                            None => BBox2D {
                                x_min: 0.0,
                                y_min: 0.0,
                                x_max: 0.0,
                                y_max: 0.0,
                            },
                        },
                        None => cb,
                    };
                    clip_stack.push(new_top);
                }
            }
            DisplayElement::InitClip | DisplayElement::ErasePage => {
                clip_stack.clear();
            }
            // Bounded through each element's CTM, as `precompute_full_bboxes`
            // does: a pattern tile's elements are moved into device space by
            // their CTM alone (`transform_element_ctm`), their paths left in
            // pattern space.
            DisplayElement::Fill { path, params } => {
                if let Some(b) = fill_painted_full_bbox(path, params, dpi) {
                    push_paint(&mut union, &clip_stack, b);
                }
            }
            DisplayElement::Stroke { path, params } => {
                if let Some(b) = stroke_device_full_bbox(path, params, dpi) {
                    push_paint(&mut union, &clip_stack, b);
                }
            }
            DisplayElement::Image { params, .. } => {
                if let Some(b) = image_full_bbox(params) {
                    push_paint(&mut union, &clip_stack, b);
                }
            }
            DisplayElement::AxialShading { params } => {
                let b = match &params.bbox {
                    Some(_) => shading_full_bbox(&params.bbox, &params.ctm),
                    None => clip_stack.last().copied(),
                };
                if let Some(b) = b {
                    push_paint(&mut union, &clip_stack, b);
                }
            }
            DisplayElement::RadialShading { params } => {
                let b = match &params.bbox {
                    Some(_) => shading_full_bbox(&params.bbox, &params.ctm),
                    None => clip_stack.last().copied(),
                };
                if let Some(b) = b {
                    push_paint(&mut union, &clip_stack, b);
                }
            }
            DisplayElement::MeshShading { params } => {
                let b = match &params.bbox {
                    Some(_) => shading_full_bbox(&params.bbox, &params.ctm),
                    None => clip_stack.last().copied(),
                };
                if let Some(b) = b {
                    push_paint(&mut union, &clip_stack, b);
                }
            }
            DisplayElement::PatchShading { params } => {
                let b = match &params.bbox {
                    Some(_) => shading_full_bbox(&params.bbox, &params.ctm),
                    None => clip_stack.last().copied(),
                };
                if let Some(b) = b {
                    push_paint(&mut union, &clip_stack, b);
                }
            }
            DisplayElement::PatternFill { params } => {
                if let Some(b) = pattern_fill_full_bbox(params) {
                    push_paint(&mut union, &clip_stack, b);
                }
            }
            DisplayElement::Group { params, .. } => {
                push_paint(
                    &mut union,
                    &clip_stack,
                    BBox2D {
                        x_min: params.bbox[0],
                        y_min: params.bbox[1],
                        x_max: params.bbox[2],
                        y_max: params.bbox[3],
                    },
                );
            }
            DisplayElement::SoftMasked { params, .. } => {
                push_paint(
                    &mut union,
                    &clip_stack,
                    BBox2D {
                        x_min: params.bbox[0],
                        y_min: params.bbox[1],
                        x_max: params.bbox[2],
                        y_max: params.bbox[3],
                    },
                );
            }
            DisplayElement::Text { .. } => {} // PDF-only, ignored by rasterizer
            DisplayElement::TextRun { .. } => {} // paints nothing
            DisplayElement::OcgGroup { .. } => {
                // OCG groups have no inherent bbox; their children's bounds
                // are unknown without recursion. Conservative: skip here —
                // if the mask form contains OCG layers, the parent bbox cap
                // provides a sufficient upper bound.
            }
            _ => {}
        }
    }
    union
}

/// Compute full 2D bounds from path segments.
/// Compute device-space 2D bounds for a Fill element, accounting for CTM.
/// Paths may be stored in device space (identity CTM) or user space
/// (non-identity CTM, e.g. synthesized annotation appearances).
/// A stroke's bounds in device space: its path expanded by the line
/// width — at least the hairline minimum at `dpi` — and taken through
/// its CTM when the path is in user space.
fn stroke_device_full_bbox(path: &PsPath, params: &StrokeParams, dpi: f64) -> Option<BBox2D> {
    path_full_bbox(path).map(|mut bbox| {
        // Use effective line width: actual width or hairline minimum
        let effective_lw = params.line_width.max(hairline_min_width(&params.ctm, dpi));
        let expand = effective_lw * params.miter_limit * 0.5;
        let m = &params.ctm;
        let is_identity =
            m.a == 1.0 && m.b == 0.0 && m.c == 0.0 && m.d == 1.0 && m.tx == 0.0 && m.ty == 0.0;
        if is_identity {
            bbox.x_min -= expand;
            bbox.x_max += expand;
            bbox.y_min -= expand;
            bbox.y_max += expand;
        } else {
            // Path is in user space — expand for stroke, then
            // transform bbox corners through CTM to device space.
            let col_x_len = (m.a * m.a + m.b * m.b).sqrt().max(1.0);
            let col_y_len = (m.c * m.c + m.d * m.d).sqrt().max(1.0);
            let expand_x = effective_lw * col_x_len * params.miter_limit * 0.5;
            let expand_y = effective_lw * col_y_len * params.miter_limit * 0.5;
            bbox.x_min -= expand_x;
            bbox.x_max += expand_x;
            bbox.y_min -= expand_y;
            bbox.y_max += expand_y;
            // Transform all 4 corners to device space
            let corners = [
                (
                    m.a * bbox.x_min + m.c * bbox.y_min + m.tx,
                    m.b * bbox.x_min + m.d * bbox.y_min + m.ty,
                ),
                (
                    m.a * bbox.x_max + m.c * bbox.y_min + m.tx,
                    m.b * bbox.x_max + m.d * bbox.y_min + m.ty,
                ),
                (
                    m.a * bbox.x_min + m.c * bbox.y_max + m.tx,
                    m.b * bbox.x_min + m.d * bbox.y_max + m.ty,
                ),
                (
                    m.a * bbox.x_max + m.c * bbox.y_max + m.tx,
                    m.b * bbox.x_max + m.d * bbox.y_max + m.ty,
                ),
            ];
            bbox.x_min = corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min);
            bbox.x_max = corners
                .iter()
                .map(|c| c.0)
                .fold(f64::NEG_INFINITY, f64::max);
            bbox.y_min = corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
            bbox.y_max = corners
                .iter()
                .map(|c| c.1)
                .fold(f64::NEG_INFINITY, f64::max);
        }
        bbox
    })
}

/// The device-space box a fill paints in: its path's, widened by the lines
/// drawn for subpaths that enclose no area.
fn fill_painted_full_bbox(path: &PsPath, params: &FillParams, dpi: f64) -> Option<BBox2D> {
    let filled = fill_device_full_bbox(path, &params.ctm);
    let Some((split, stroke)) = zero_area_lines(path, params) else {
        return filled;
    };
    match (filled, stroke_device_full_bbox(&split.lines, &stroke, dpi)) {
        (Some(a), Some(b)) => Some(BBox2D {
            x_min: a.x_min.min(b.x_min),
            y_min: a.y_min.min(b.y_min),
            x_max: a.x_max.max(b.x_max),
            y_max: a.y_max.max(b.y_max),
        }),
        (a, b) => a.or(b),
    }
}

fn fill_device_full_bbox(path: &PsPath, ctm: &Matrix) -> Option<BBox2D> {
    let bbox = path_full_bbox(path)?;
    let is_identity = ctm.a == 1.0
        && ctm.b == 0.0
        && ctm.c == 0.0
        && ctm.d == 1.0
        && ctm.tx == 0.0
        && ctm.ty == 0.0;
    if is_identity {
        return Some(bbox);
    }
    let corners = [
        (bbox.x_min, bbox.y_min),
        (bbox.x_max, bbox.y_min),
        (bbox.x_min, bbox.y_max),
        (bbox.x_max, bbox.y_max),
    ];
    let mut x_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    for (x, y) in &corners {
        let dx = ctm.a * x + ctm.c * y + ctm.tx;
        let dy = ctm.b * x + ctm.d * y + ctm.ty;
        x_min = x_min.min(dx);
        x_max = x_max.max(dx);
        y_min = y_min.min(dy);
        y_max = y_max.max(dy);
    }
    Some(BBox2D {
        x_min,
        y_min,
        x_max,
        y_max,
    })
}

fn path_full_bbox(path: &PsPath) -> Option<BBox2D> {
    let mut x_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    for seg in &path.segments {
        match seg {
            PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => {
                x_min = x_min.min(*x);
                x_max = x_max.max(*x);
                y_min = y_min.min(*y);
                y_max = y_max.max(*y);
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                x_min = x_min.min(*x1).min(*x2).min(*x3);
                x_max = x_max.max(*x1).max(*x2).max(*x3);
                y_min = y_min.min(*y1).min(*y2).min(*y3);
                y_max = y_max.max(*y1).max(*y2).max(*y3);
            }
            PathSegment::ClosePath => {}
        }
    }
    if x_min <= x_max {
        Some(BBox2D {
            x_min,
            y_min,
            x_max,
            y_max,
        })
    } else {
        None
    }
}

/// Compute full 2D bounds for a PatternFill element.
/// For stroke patterns, the path is in user space and must be transformed
/// through the CTM to get device-space bounds, then expanded by half
/// the stroke width.
fn pattern_fill_full_bbox(params: &stet_graphics::device::PatternFillParams) -> Option<BBox2D> {
    if let Some(ref sp) = params.stroke_params {
        let bbox = path_full_bbox(&params.path)?;
        let ctm = &sp.ctm;
        let corners = [
            ctm.transform_point(bbox.x_min, bbox.y_min),
            ctm.transform_point(bbox.x_max, bbox.y_min),
            ctm.transform_point(bbox.x_min, bbox.y_max),
            ctm.transform_point(bbox.x_max, bbox.y_max),
        ];
        let mut dev_bbox = BBox2D {
            x_min: f64::INFINITY,
            y_min: f64::INFINITY,
            x_max: f64::NEG_INFINITY,
            y_max: f64::NEG_INFINITY,
        };
        for (x, y) in &corners {
            dev_bbox.x_min = dev_bbox.x_min.min(*x);
            dev_bbox.y_min = dev_bbox.y_min.min(*y);
            dev_bbox.x_max = dev_bbox.x_max.max(*x);
            dev_bbox.y_max = dev_bbox.y_max.max(*y);
        }
        let half_w = sp.line_width
            * 0.5
            * (ctm.a * ctm.a + ctm.b * ctm.b)
                .sqrt()
                .max((ctm.c * ctm.c + ctm.d * ctm.d).sqrt());
        dev_bbox.x_min -= half_w;
        dev_bbox.y_min -= half_w;
        dev_bbox.x_max += half_w;
        dev_bbox.y_max += half_w;
        Some(dev_bbox)
    } else {
        path_full_bbox(&params.path)
    }
}

/// Compute Y-axis bounds for a PatternFill element (banded rendering).
fn pattern_fill_y_bbox(params: &stet_graphics::device::PatternFillParams) -> Option<YBBox> {
    let bbox = pattern_fill_full_bbox(params)?;
    Some(YBBox {
        y_min: bbox.y_min,
        y_max: bbox.y_max,
    })
}

/// Compute full 2D bounds for an image from its transform.
fn image_full_bbox(params: &ImageParams) -> Option<BBox2D> {
    let m = &params.ctm;
    let im = &params.image_matrix;
    let im_inv = im.invert()?;
    let combined = m.concat(&im_inv);
    // Image occupies [0, width] × [0, height] in image space
    let w = params.width as f64;
    let h = params.height as f64;
    let corners = [
        combined.transform_point(0.0, 0.0),
        combined.transform_point(w, 0.0),
        combined.transform_point(0.0, h),
        combined.transform_point(w, h),
    ];
    let mut x_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    for (x, y) in &corners {
        x_min = x_min.min(*x);
        x_max = x_max.max(*x);
        y_min = y_min.min(*y);
        y_max = y_max.max(*y);
    }
    Some(BBox2D {
        x_min,
        y_min,
        x_max,
        y_max,
    })
}

/// Compute full 2D bounds for a shading element from its BBox.
fn shading_full_bbox(bbox: &Option<[f64; 4]>, ctm: &Matrix) -> Option<BBox2D> {
    if let Some(bbox) = bbox {
        let corners = [
            ctm.transform_point(bbox[0], bbox[1]),
            ctm.transform_point(bbox[2], bbox[1]),
            ctm.transform_point(bbox[0], bbox[3]),
            ctm.transform_point(bbox[2], bbox[3]),
        ];
        let mut x_min = f64::INFINITY;
        let mut x_max = f64::NEG_INFINITY;
        let mut y_min = f64::INFINITY;
        let mut y_max = f64::NEG_INFINITY;
        for (x, y) in &corners {
            x_min = x_min.min(*x);
            x_max = x_max.max(*x);
            y_min = y_min.min(*y);
            y_max = y_max.max(*y);
        }
        Some(BBox2D {
            x_min,
            y_min,
            x_max,
            y_max,
        })
    } else {
        Some(BBox2D {
            x_min: 0.0,
            y_min: 0.0,
            x_max: 1e9,
            y_max: 1e9,
        })
    }
}

/// Build 2D clip epochs for viewport culling.
fn build_viewport_epochs(list: &DisplayList, bboxes: &[Option<BBox2D>]) -> Vec<ViewportEpoch> {
    let elements = list.elements();
    let mut epochs = Vec::new();
    let mut epoch_start = 0;
    let mut x_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    let mut has_erase = false;

    for (i, element) in elements.iter().enumerate() {
        if matches!(element, DisplayElement::InitClip) && i > epoch_start {
            epochs.push(ViewportEpoch {
                start_idx: epoch_start,
                end_idx: i,
                paint_bbox: if x_min <= x_max {
                    Some(BBox2D {
                        x_min,
                        y_min,
                        x_max,
                        y_max,
                    })
                } else {
                    None
                },
                has_erase_page: has_erase,
            });
            epoch_start = i;
            x_min = f64::INFINITY;
            x_max = f64::NEG_INFINITY;
            y_min = f64::INFINITY;
            y_max = f64::NEG_INFINITY;
            has_erase = false;
        }
        if matches!(element, DisplayElement::ErasePage) {
            has_erase = true;
        }
        if let Some(ref bbox) = bboxes[i] {
            x_min = x_min.min(bbox.x_min);
            x_max = x_max.max(bbox.x_max);
            y_min = y_min.min(bbox.y_min);
            y_max = y_max.max(bbox.y_max);
        }
    }
    if epoch_start < elements.len() {
        epochs.push(ViewportEpoch {
            start_idx: epoch_start,
            end_idx: elements.len(),
            paint_bbox: if x_min <= x_max {
                Some(BBox2D {
                    x_min,
                    y_min,
                    x_max,
                    y_max,
                })
            } else {
                None
            },
            has_erase_page: has_erase,
        });
    }
    epochs
}

/// Clip epoch with full 2D bounding box for viewport culling.
struct ViewportEpoch {
    start_idx: usize,
    end_idx: usize,
    paint_bbox: Option<BBox2D>,
    has_erase_page: bool,
}

/// Pre-computed metadata for fast viewport rendering.
///
/// Compute once per display list via [`prepare_display_list()`],
/// reuse across all [`render_region_prepared()`] calls. This avoids
/// three expensive traversals (bboxes, epochs, clip_seen) on every pan.
pub struct PreparedDisplayList {
    bboxes: Vec<Option<BBox2D>>,
    epochs: Vec<ViewportEpoch>,
    clip_seen: HashSet<u64>,
    clip_neighbours: ClipNeighbours,
}

/// Precompute display list metadata for fast viewport rendering.
///
/// Uses a conservative DPI (72.0) for hairline expansion in bounding boxes,
/// producing safe overestimates that work at any zoom level without recomputation.
pub fn prepare_display_list(list: &DisplayList) -> PreparedDisplayList {
    let bboxes = precompute_full_bboxes(list, 72.0);
    let epochs = build_viewport_epochs(list, &bboxes);
    let clip_seen = precompute_clip_seen(list);
    let clip_neighbours = ClipNeighbours::build(list);
    PreparedDisplayList {
        bboxes,
        epochs,
        clip_seen,
        clip_neighbours,
    }
}

/// Pre-converted and prescaled image for banded rendering.
///
/// Built once per page before the band loop so that expensive RGBA conversion
/// and box-filter prescaling run once instead of once-per-band.
struct PreprocessedImage {
    /// RGBA pixel data (prescaled if applicable). Shared between the
    /// placements of one image that convert to the same pixels.
    data: Arc<Vec<u8>>,
    /// Dimensions after prescaling.
    width: u32,
    height: u32,
    /// Scale/rotation part of the adjusted transform.
    /// Per-band rendering reconstructs the full transform by combining these
    /// with the band-specific translation (tx, ty).
    adj_sx: f32,
    adj_ky: f32,
    adj_kx: f32,
    adj_sy: f32,
    /// Filter quality for draw_pixmap.
    quality: stet_tiny_skia::FilterQuality,
}

/// One element's slot in a per-page image cache.
///
/// The caches have the shape of the page's containers: a layer
/// (`DisplayElement::OcgGroup`) or a transparency group holds its children's
/// entries, and a soft-masked element holds those of its content and of its
/// mask, so an image inside one finds its own entry by its index within the
/// list it is in. Pattern tiles clear the caches for their elements.
enum CacheEntry<T> {
    /// Not an image, or an image the cache does not hold.
    Empty,
    /// An image's converted data.
    Image(T),
    /// The children of a layer or of a transparency group.
    Children(Vec<CacheEntry<T>>),
    /// The two lists of a soft-masked element.
    Masked {
        /// The entries of the content list.
        content: Vec<CacheEntry<T>>,
        /// The entries of the mask list.
        mask: Vec<CacheEntry<T>>,
    },
}

/// Which containers [`build_cache_entries`] descends into, and how.
struct CacheDescent<'a> {
    /// Accepts the layers to descend into, by their visibility.
    layer: &'a (dyn Fn(&OcgVisibility) -> bool + Sync),
    /// Whether to descend into transparency groups and soft-masked
    /// elements as well.
    groups_and_masks: bool,
    /// Whether to convert the images of a list in parallel (with the
    /// `parallel` feature; without it every list is converted in order).
    /// The entries are the same either way.
    #[cfg_attr(not(feature = "parallel"), expect(dead_code))]
    parallel: bool,
}

/// A limit on the memory that conversions running at once may hold beyond
/// their results.
///
/// The images of a page are converted in parallel. One that is converted
/// and prescaled in a single pass holds a strip of rows while it works; one
/// that is not (it is drawn at about its own size or larger, or its data is
/// short) holds the whole image at full size, sometimes more than once.
/// Those take a share of the budget for as long as they run, so a page of
/// large images does not have one at full size in flight on every thread.
struct ConversionBudget {
    limit: usize,
    in_use: Mutex<usize>,
    released: std::sync::Condvar,
    /// The most ever in use at once.
    #[cfg(test)]
    most_in_use: std::sync::atomic::AtomicUsize,
}

/// A share of a [`ConversionBudget`], returned when dropped.
struct ConversionShare<'a> {
    budget: &'a ConversionBudget,
    bytes: usize,
}

impl ConversionBudget {
    /// The budget for a page's conversions: enough for a few images of
    /// ordinary size at once.
    const PAGE: usize = 256 << 20;

    fn new(limit: usize) -> Self {
        Self {
            limit,
            in_use: Mutex::new(0),
            released: std::sync::Condvar::new(),
            #[cfg(test)]
            most_in_use: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Wait until `bytes` fit in the budget and take them. A conversion
    /// larger than the whole budget runs once it would run alone, as it
    /// would if the images were converted one after another.
    fn take(&self, bytes: usize) -> ConversionShare<'_> {
        let mut in_use = self.in_use.lock().unwrap_or_else(|e| e.into_inner());
        while *in_use > 0 && *in_use + bytes > self.limit {
            in_use = self
                .released
                .wait(in_use)
                .unwrap_or_else(|e| e.into_inner());
        }
        *in_use += bytes;
        #[cfg(test)]
        self.most_in_use
            .fetch_max(*in_use, std::sync::atomic::Ordering::Relaxed);
        ConversionShare {
            budget: self,
            bytes,
        }
    }
}

impl Drop for ConversionShare<'_> {
    fn drop(&mut self) {
        let mut in_use = self.budget.in_use.lock().unwrap_or_else(|e| e.into_inner());
        *in_use -= self.bytes;
        self.budget.released.notify_all();
    }
}

/// Whether what a transparency group contains is painted with no transfer
/// function: `inherited` is the same question for the group itself. Nothing
/// in a group drawn with alpha below 1 or a blend mode other than Normal is
/// fully opaque (see [`RenderContext::transfer_suppressed`]).
///
/// The renderer's group contexts and the image caches both ask this, so a
/// cached image is converted as the group's context would convert it.
fn group_suppresses_transfer(
    inherited: bool,
    params: &stet_graphics::display_list::GroupParams,
) -> bool {
    inherited || params.alpha < 1.0 || params.blend_mode != 0
}

/// Build cache entries for `elements`, converting each image with `image`
/// and descending into the containers `descent` names. `image` is told
/// whether the image's context suppresses transfer functions, which
/// `transfer_suppressed` says of `elements` themselves.
///
/// With `descent.parallel` the elements of each list are converted in
/// parallel, a container's lists within its own task; the entries come out
/// in the elements' order whichever way they were made.
fn build_cache_entries<T: Send>(
    elements: &[DisplayElement],
    descent: &CacheDescent<'_>,
    transfer_suppressed: bool,
    image: &(impl Fn(&[u8], &ImageParams, bool) -> Option<T> + Sync),
) -> Vec<CacheEntry<T>> {
    let entry =
        |elem: &DisplayElement| build_cache_entry(elem, descent, transfer_suppressed, image);
    #[cfg(feature = "parallel")]
    if descent.parallel {
        return elements.par_iter().map(entry).collect();
    }
    elements.iter().map(entry).collect()
}

/// The cache entry of one element; see [`build_cache_entries`].
fn build_cache_entry<T: Send>(
    elem: &DisplayElement,
    descent: &CacheDescent<'_>,
    transfer_suppressed: bool,
    image: &(impl Fn(&[u8], &ImageParams, bool) -> Option<T> + Sync),
) -> CacheEntry<T> {
    match elem {
        DisplayElement::Image {
            sample_data,
            params,
        } => params
            .samples(sample_data)
            .and_then(|samples| image(&samples, params, transfer_suppressed))
            .map_or(CacheEntry::Empty, CacheEntry::Image),
        DisplayElement::OcgGroup {
            elements,
            visibility,
        } if (descent.layer)(visibility) => CacheEntry::Children(build_cache_entries(
            elements.elements(),
            descent,
            transfer_suppressed,
            image,
        )),
        DisplayElement::Group { elements, params } if descent.groups_and_masks => {
            CacheEntry::Children(build_cache_entries(
                elements.elements(),
                descent,
                group_suppresses_transfer(transfer_suppressed, params),
                image,
            ))
        }
        // Nothing in a soft mask's mask or content is fully opaque.
        DisplayElement::SoftMasked { mask, content, .. } if descent.groups_and_masks => {
            CacheEntry::Masked {
                content: build_cache_entries(content.elements(), descent, true, image),
                mask: build_cache_entries(mask.elements(), descent, true, image),
            }
        }
        _ => CacheEntry::Empty,
    }
}

/// The image entry at `index` in `entries`.
fn cached_image<T>(entries: Option<&[CacheEntry<T>]>, index: usize) -> Option<&T> {
    match entries?.get(index)? {
        CacheEntry::Image(image) => Some(image),
        _ => None,
    }
}

/// The children's entries of the layer or transparency group at `index` in
/// `entries`.
fn cached_children<T>(entries: Option<&[CacheEntry<T>]>, index: usize) -> Option<&[CacheEntry<T>]> {
    match entries?.get(index)? {
        CacheEntry::Children(children) => Some(children),
        _ => None,
    }
}

/// The entries of the content list and of the mask list of the soft-masked
/// element at `index` in `entries`.
#[expect(clippy::type_complexity)]
fn cached_masked<T>(
    entries: Option<&[CacheEntry<T>]>,
    index: usize,
) -> (Option<&[CacheEntry<T>]>, Option<&[CacheEntry<T>]>) {
    match entries.and_then(|entries| entries.get(index)) {
        Some(CacheEntry::Masked { content, mask }) => (Some(content), Some(mask)),
        _ => (None, None),
    }
}

/// Pre-converted RGBA image data cache, indexed by display list element index.
///
/// Built once per page after display list capture. Reused across all viewport
/// renders so that ICC color conversion (especially CMYK→sRGB) is not repeated
/// on every pan/zoom. Images inside layers are cached too, whatever the
/// layers' visibility, since a viewer toggles layers without rebuilding it.
pub struct ImageCache {
    /// RGBA data per element, shaped like the page's layers.
    entries: Vec<CacheEntry<Vec<u8>>>,
}

impl ImageCache {
    /// Build cache by pre-converting all images in the display list.
    pub fn build(list: &DisplayList, icc: Option<&IccCache>) -> Self {
        // Images inside transparency groups and soft masks stay out: the
        // cache holds full-size conversions for as long as the page is
        // shown, and those are converted as they are drawn.
        let descent = CacheDescent {
            layer: &|_| true,
            groups_and_masks: false,
            // Every conversion here is a full-size result; in order, the
            // conversions' own working memory is held one at a time.
            parallel: false,
        };
        let entries = build_cache_entries(
            list.elements(),
            &descent,
            false,
            &|sample_data, params, transfer_suppressed| {
                if params.width == 0 || params.height == 0 {
                    return None;
                }
                Some(image_to_rgba(
                    sample_data,
                    params,
                    icc,
                    false,
                    paint_transfer(
                        &params.transfer,
                        params.alpha,
                        params.blend_mode,
                        transfer_suppressed,
                    ),
                ))
            },
        );
        Self { entries }
    }

    /// Get pre-converted RGBA for the top-level element at the given index.
    pub fn get(&self, index: usize) -> Option<&[u8]> {
        cached_image(Some(&self.entries), index).map(Vec::as_slice)
    }

    /// The entries, as a render context holds them.
    fn entries(&self) -> &[CacheEntry<Vec<u8>>] {
        &self.entries
    }
}

/// Whether two image colour spaces convert the same samples to the same
/// colours. Says no when it cannot tell cheaply: two placements of one
/// image share their tables, so identity is enough for those.
fn same_image_color_space(a: &ImageColorSpace, b: &ImageColorSpace) -> bool {
    use ImageColorSpace as Cs;
    match (a, b) {
        (Cs::DeviceGray, Cs::DeviceGray)
        | (Cs::DeviceRGB, Cs::DeviceRGB)
        | (Cs::DeviceCMYK, Cs::DeviceCMYK)
        | (Cs::PreconvertedRGBA, Cs::PreconvertedRGBA) => true,
        (
            Cs::ICCBased {
                n: an,
                profile_hash: ah,
                ..
            },
            Cs::ICCBased {
                n: bn,
                profile_hash: bh,
                ..
            },
        ) => an == bn && ah == bh,
        (
            Cs::Indexed {
                base: ab,
                hival: ah,
                lookup: al,
            },
            Cs::Indexed {
                base: bb,
                hival: bh,
                lookup: bl,
            },
        ) => ah == bh && al == bl && same_image_color_space(ab, bb),
        (Cs::CIEBasedABC { params: a }, Cs::CIEBasedABC { params: b }) => Arc::ptr_eq(a, b),
        (Cs::CIEBasedA { params: a }, Cs::CIEBasedA { params: b }) => Arc::ptr_eq(a, b),
        (
            Cs::Lab {
                white_point: aw,
                range: ar,
            },
            Cs::Lab {
                white_point: bw,
                range: br,
            },
        ) => aw == bw && ar == br,
        (
            Cs::Separation {
                alt_space: aa,
                tint_table: at,
                ..
            },
            Cs::Separation {
                alt_space: ba,
                tint_table: bt,
                ..
            },
        )
        | (
            Cs::DeviceN {
                alt_space: aa,
                tint_table: at,
                ..
            },
            Cs::DeviceN {
                alt_space: ba,
                tint_table: bt,
                ..
            },
        ) => Arc::ptr_eq(at, bt) && same_image_color_space(aa, ba),
        (
            Cs::Mask {
                color: ac,
                polarity: ap,
                ..
            },
            Cs::Mask {
                color: bc,
                polarity: bp,
                ..
            },
        ) => ap == bp && (ac.r, ac.g, ac.b) == (bc.r, bc.g, bc.b),
        _ => false,
    }
}

/// Whether two transfer functions, as [`paint_transfer`] gives them, are
/// the same tables.
fn same_paint_transfer(a: Option<&TransferState>, b: Option<&TransferState>) -> bool {
    let same_table = |a: &Option<TransferTable>, b: &Option<TransferTable>| match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    };
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            same_table(&a.gray, &b.gray)
                && match (&a.color, &b.color) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.iter().zip(b).all(|(a, b)| same_table(a, b)),
                    _ => false,
                }
        }
        _ => false,
    }
}

/// The page's conversions so far, so that an image drawn several times is
/// converted once.
///
/// A logo or a texture is one image XObject placed again and again: the
/// reader hands every placement the same samples, and placements that are
/// converted the same way and resampled to the same size come out as the
/// same pixels. They share one buffer. What makes two conversions the same
/// is everything [`image_to_rgba`] and the prescale read: the samples, how
/// they are interpreted (size, depth, colour space, colour key, rendering
/// intent), the transfer function the paint applies, and the resampling.
/// Where the image is drawn is not part of it.
struct SharedConversions {
    /// Conversions by the cheap part of what identifies them; the rest is
    /// compared against each candidate.
    by_key: Mutex<HashMap<ConversionKey, Vec<SharedConversion>>>,
}

/// The hashable part of a conversion's identity: the samples (the address
/// and length of the buffer the display list holds, which outlives the
/// pass), the image's size, and the resampling.
type ConversionKey = (usize, usize, u32, u32, Option<(u8, u32, u32)>);

struct SharedConversion {
    params: ImageParams,
    transfer: Option<TransferState>,
    /// The converted pixels, set by the first placement to get here; the
    /// others wait for it.
    data: Arc<std::sync::OnceLock<Arc<Vec<u8>>>>,
}

impl SharedConversions {
    fn new() -> Self {
        Self {
            by_key: Mutex::new(HashMap::new()),
        }
    }

    /// The pixels of converting `sample_data` as `params` and `transfer`
    /// say and resampling as `resampling` says: an earlier placement's if
    /// there is one, `convert`'s otherwise.
    fn get_or_convert(
        &self,
        sample_data: &[u8],
        params: &ImageParams,
        transfer: Option<&TransferState>,
        resampling: Option<(u8, u32, u32)>,
        convert: impl FnOnce() -> Vec<u8>,
    ) -> Arc<Vec<u8>> {
        let key = (
            sample_data.as_ptr() as usize,
            sample_data.len(),
            params.width,
            params.height,
            resampling,
        );
        let cell = {
            let mut by_key = self.by_key.lock().unwrap_or_else(|e| e.into_inner());
            let candidates = by_key.entry(key).or_default();
            let same = candidates.iter().find(|c| {
                c.params.bits_per_component == params.bits_per_component
                    && c.params.interpolate == params.interpolate
                    && c.params.rendering_intent == params.rendering_intent
                    && c.params.mask_color == params.mask_color
                    && same_image_color_space(&c.params.color_space, &params.color_space)
                    && same_paint_transfer(c.transfer.as_ref(), transfer)
            });
            match same {
                Some(same) => Arc::clone(&same.data),
                None => {
                    let data = Arc::new(std::sync::OnceLock::new());
                    candidates.push(SharedConversion {
                        params: params.clone(),
                        transfer: transfer.cloned(),
                        data: Arc::clone(&data),
                    });
                    data
                }
            }
        };
        // Outside the map's lock: other images convert meanwhile, and a
        // second placement of this one waits here for the first.
        Arc::clone(cell.get_or_init(|| Arc::new(convert())))
    }
}

/// Build preprocessed image cache for banded rendering.
///
/// For each Image element, converts to RGBA and prescales once.
/// Banded rendering then only needs `draw_pixmap` per band. Images inside
/// transparency groups and soft masks are included, or every band that
/// touches one would convert the whole image for itself. Layers that
/// `layer_set` hides are skipped: their images paint nothing.
///
/// The images are converted in parallel.
fn preprocess_images_for_bands(
    list: &DisplayList,
    icc: Option<&IccCache>,
    layer_set: &LayerSet,
) -> Vec<CacheEntry<PreprocessedImage>> {
    let budget = ConversionBudget::new(ConversionBudget::PAGE);
    preprocess_images(list, icc, layer_set, true, &budget)
}

/// [`preprocess_images_for_bands`], in parallel or in order, with full-size
/// conversions held to `budget`; the entries are the same.
fn preprocess_images(
    list: &DisplayList,
    icc: Option<&IccCache>,
    layer_set: &LayerSet,
    parallel: bool,
    budget: &ConversionBudget,
) -> Vec<CacheEntry<PreprocessedImage>> {
    let descent = CacheDescent {
        layer: &|visibility| layer_set.evaluate(visibility),
        groups_and_masks: true,
        parallel,
    };
    let shared = SharedConversions::new();
    build_cache_entries(
        list.elements(),
        &descent,
        false,
        &|sample_data, params, transfer_suppressed| {
            let iw = params.width;
            let ih = params.height;
            if iw == 0 || ih == 0 {
                return None;
            }
            // Skip overprint images — they use a separate rendering path
            if params.overprint {
                return None;
            }

            // Compute the device-space transform (vp_y=0, scale=1.0)
            let image_inv = params.image_matrix.invert()?;
            let combined = params.ctm.concat(&image_inv);
            let base_transform = enforce_min_image_size(to_transform(&combined), iw, ih);

            // Convert to RGBA, as the image's context will ask for it:
            // `opm_zero_transparent` is set by pattern tiles only, which
            // these entries never reach.
            let transfer = paint_transfer(
                &params.transfer,
                params.alpha,
                params.blend_mode,
                transfer_suppressed,
            );
            // The size and the transform follow from the plan; the pixels
            // are another placement's if it converted the same image the
            // same way to the same size.
            let plan = plan_prescale(iw, ih, base_transform, params.interpolate);
            let (width, height) = plan.as_ref().map_or((iw, ih), Prescale::size);
            let adj_t = plan.as_ref().map_or(base_transform, Prescale::adjusted);
            let resampling = plan.as_ref().map(Prescale::resampling);
            let data = shared.get_or_convert(sample_data, params, transfer, resampling, || {
                // An image drawn small is converted and prescaled in one
                // pass; any other is converted whole and prescaled if it
                // needs it.
                convert_prescaled(
                    sample_data,
                    params,
                    icc,
                    false,
                    transfer,
                    base_transform,
                    Drawn::All,
                )
                .map(|(data, ..)| data)
                .unwrap_or_else(|| {
                    // The whole image at full size: within the budget.
                    let _share = budget.take(iw as usize * ih as usize * 4);
                    let rgba = image_to_rgba(sample_data, params, icc, false, transfer);
                    match prescale_image(&rgba, iw, ih, base_transform, params.interpolate) {
                        Some((prescaled, ..)) => prescaled,
                        None => rgba,
                    }
                })
            });

            let quality = image_filter_quality(adj_t, params.interpolate);

            Some(PreprocessedImage {
                data,
                width,
                height,
                adj_sx: adj_t.sx,
                adj_ky: adj_t.ky,
                adj_kx: adj_t.kx,
                adj_sy: adj_t.sy,
                quality,
            })
        },
    )
}

/// [`render_region_prepared`], with the layers a [`LayerSet`] shows or hides.
#[expect(clippy::too_many_arguments)]
fn render_region_prepared_inner(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
    layer_set: &LayerSet,
) -> Vec<u8> {
    if pixel_w == 0 || pixel_h == 0 || vp_w <= 0.0 || vp_h <= 0.0 {
        return vec![0xFF; pixel_w as usize * pixel_h as usize * 4];
    }

    let scale_x = pixel_w as f64 / vp_w;
    let scale_y = pixel_h as f64 / vp_h;
    let effective_dpi = dpi * scale_x;

    // Allocate a pixmap with the same OVERLAP padding as the banded page
    // renderer. This is essential for matching the banded baseline: the page
    // pipeline always allocates `band_h + 2*BAND_OVERLAP` rows, even for a
    // single-band render. tiny-skia's `Mask::fill_path` chooses between
    // edge-clipped and unclipped rasterization based on whether the path
    // bounds fit within the mask, and the two paths produce subtly different
    // winding counts at some pixels. Without the OVERLAP padding here, the
    // viewport pipeline rasterizes clip paths into a tighter mask than the
    // banded pipeline does, producing 39 (and other counts) of edge-pixel
    // divergences on samples like 1915_1.pdf.
    const OVERLAP: u32 = 6;
    let render_h = pixel_h + 2 * OVERLAP;
    let mut pixmap = Pixmap::new(pixel_w, render_h).expect("Failed to create viewport pixmap");
    // Start transparent — white background composited after content rendering
    pixmap.fill(Color::TRANSPARENT);

    let cmyk_buf = if page_needs_cmyk_buffer(list) {
        Some(vec![0.0f32; pixel_w as usize * render_h as usize * 4])
    } else {
        None
    };

    let mut state = BandState {
        clip_region: None,
        spare_mask: None,
        clip_mask_cache: HashMap::new(),
        clip_mask_seen: prepared.clip_seen.clone(),
        clip_meetings: ClipMeetings::default(),
        stroke_run: StrokeRun::default(),
        mask_pool: Vec::new(),
        cmyk_buffer: cmyk_buf,
        op_bg_snapshot: None,
        op_touched: None,
        spot_mask: None,
    };

    let elements = list.elements();
    let vp_x_f = vp_x as f32;
    let vp_y_f = vp_y as f32;
    let sx = scale_x as f32;
    let sy = scale_y as f32;
    let vp_x_max = vp_x + vp_w;
    let vp_y_max = vp_y + vp_h;
    let mesh_crowd = MeshCrowd::build(
        list,
        layer_set,
        (vp_x_f, vp_y_f),
        (sx, sy),
        (pixel_w, render_h),
    );

    for epoch in &prepared.epochs {
        if !epoch.has_erase_page {
            match epoch.paint_bbox {
                Some(ref pb)
                    if pb.x_max <= vp_x
                        || pb.x_min >= vp_x_max
                        || pb.y_max <= vp_y
                        || pb.y_min >= vp_y_max =>
                {
                    continue;
                }
                None => continue,
                _ => {}
            }
        }

        #[expect(clippy::needless_range_loop)]
        for i in epoch.start_idx..epoch.end_idx {
            // OcgGroups with Clip/InitClip must always be processed — see
            // the banded renderer for the rationale.
            let force_process = matches!(
                &elements[i],
                DisplayElement::OcgGroup { elements: inner, .. }
                    if contains_clip_op(inner)
            );
            if !force_process
                && let Some(ref bbox) = prepared.bboxes[i]
                && (bbox.x_max <= vp_x
                    || bbox.x_min >= vp_x_max
                    || bbox.y_max <= vp_y
                    || bbox.y_min >= vp_y_max)
            {
                continue;
            }
            let ctx = RenderContext {
                vp_x: vp_x_f,
                vp_y: vp_y_f,
                scale_x: sx,
                scale_y: sy,
                out_w: pixel_w,
                out_h: render_h,
                effective_dpi,
                icc,
                image_cache: image_cache.map(ImageCache::entries),
                preprocessed: None,
                elem_idx: i,
                no_aa,
                opm_zero_transparent: false,
                knockout_painter_pass: KnockoutPainterPass::None,
                parent_group_isolated: false,
                blending_cmyk: list.page_group_color_space()
                    == stet_graphics::display_list::GroupColorSpace::DeviceCMYK,
                alpha_extraction_pass: false,
                layer_set,
                clip_neighbours: Some(&prepared.clip_neighbours),
                mesh_crowd: Some(&mesh_crowd),
                enclosing_clip: None,
                transfer_suppressed: false,
            };
            render_element(&mut pixmap, &mut state, &elements[i], &ctx);
        }
    }

    // Composite onto white background
    composite_onto_white(pixmap.data_mut());
    // Extract only the requested pixel_h rows (skip the OVERLAP padding at the bottom).
    let row_bytes = pixel_w as usize * 4;
    let end = pixel_h as usize * row_bytes;
    pixmap.data()[..end].to_vec()
}

/// Compute the number of bands and band height for viewport banding.
///
/// Returns `(num_bands, band_height)`, the bands being the height the
/// full-page banded renderer uses.
pub fn viewport_band_count(pixel_w: u32, pixel_h: u32) -> (u32, u32) {
    let band_h = select_band_height(pixel_w, pixel_h);
    let num_bands = if band_h >= pixel_h {
        1
    } else {
        pixel_h.div_ceil(band_h)
    };
    (num_bands, band_h)
}

/// [`render_region_single_band`], with the layers a [`LayerSet`] shows or hides.
#[expect(clippy::too_many_arguments)]
fn render_region_single_band_inner(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    band_idx: u32,
    band_h: u32,
    num_bands: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
    layer_set: &LayerSet,
) -> Vec<u8> {
    if pixel_w == 0 || pixel_h == 0 || vp_w <= 0.0 || vp_h <= 0.0 {
        let actual_h = if band_idx < num_bands - 1 {
            band_h
        } else {
            pixel_h - band_idx * band_h
        };
        return vec![0xFF; pixel_w as usize * actual_h as usize * 4];
    }

    let scale_x = pixel_w as f64 / vp_w;
    let scale_y = pixel_h as f64 / vp_h;
    let effective_dpi = dpi * scale_x;

    // Output Y range for this band
    let out_y_start = band_idx * band_h;
    let actual_h = if band_idx < num_bands - 1 {
        band_h
    } else {
        pixel_h - out_y_start
    };

    // Add overlap above/below for anti-aliasing at seams.
    //
    // The pixmap is always `band_h + 2*OVERLAP` rows — matching the page
    // renderer (`render_banded_to_sink`) — even at the bottom band, where
    // content rendering stops at `pixel_h`. Without this, the bottom band's
    // pixmap is shorter than the page renderer's, and tiny-skia's
    // `Mask::fill_path` rasterizes clip paths into a tighter mask, producing
    // edge-pixel divergences from the banded baseline (39 pixels on
    // 1915_1.pdf, etc.). The extra rows below `pixel_h` are unused for output
    // but ensure mask-size-independent rasterization.
    const OVERLAP: u32 = 6;
    let render_y_start = out_y_start.saturating_sub(OVERLAP);
    let render_y_end = (out_y_start + actual_h + OVERLAP).min(pixel_h);
    let render_h = band_h + 2 * OVERLAP;
    let overlap_top = out_y_start - render_y_start;

    // Source-space Y range for culling
    let src_y_min = vp_y + render_y_start as f64 / scale_y;
    let src_y_max = vp_y + render_y_end as f64 / scale_y;

    // Adjusted viewport offset for this band's pixmap
    let band_vp_y = vp_y + render_y_start as f64 / scale_y;

    let mut pixmap = Pixmap::new(pixel_w, render_h).expect("Failed to create band pixmap");
    pixmap.fill(Color::TRANSPARENT);

    let cmyk_buf = if page_needs_cmyk_buffer(list) {
        Some(vec![0.0f32; pixel_w as usize * render_h as usize * 4])
    } else {
        None
    };

    let mut state = BandState {
        clip_region: None,
        spare_mask: None,
        clip_mask_cache: HashMap::new(),
        clip_mask_seen: prepared.clip_seen.clone(),
        clip_meetings: ClipMeetings::default(),
        stroke_run: StrokeRun::default(),
        mask_pool: Vec::new(),
        cmyk_buffer: cmyk_buf,
        op_bg_snapshot: None,
        op_touched: None,
        spot_mask: None,
    };

    let elements = list.elements();
    let vp_x_f = vp_x as f32;
    let band_vp_y_f = band_vp_y as f32;
    let sx = scale_x as f32;
    let sy = scale_y as f32;
    let mesh_crowd = MeshCrowd::build(
        list,
        layer_set,
        (vp_x_f, band_vp_y_f),
        (sx, sy),
        (pixel_w, render_h),
    );
    let vp_x_max = vp_x + vp_w;

    for epoch in &prepared.epochs {
        if !epoch.has_erase_page {
            match epoch.paint_bbox {
                Some(ref pb)
                    if pb.x_max <= vp_x
                        || pb.x_min >= vp_x_max
                        || pb.y_max <= src_y_min
                        || pb.y_min >= src_y_max =>
                {
                    continue;
                }
                None => continue,
                _ => {}
            }
        }

        #[expect(clippy::needless_range_loop)]
        for i in epoch.start_idx..epoch.end_idx {
            // OcgGroups containing Clip/InitClip must always be processed
            // regardless of this band's bbox — see the full-page banded
            // renderer for the rationale.
            let force_process = matches!(
                &elements[i],
                DisplayElement::OcgGroup { elements: inner, .. }
                    if contains_clip_op(inner)
            );
            if !force_process
                && let Some(ref bbox) = prepared.bboxes[i]
                && (bbox.x_max <= vp_x
                    || bbox.x_min >= vp_x_max
                    || bbox.y_max <= src_y_min
                    || bbox.y_min >= src_y_max)
            {
                continue;
            }
            let ctx = RenderContext {
                vp_x: vp_x_f,
                vp_y: band_vp_y_f,
                scale_x: sx,
                scale_y: sy,
                out_w: pixel_w,
                out_h: render_h,
                effective_dpi,
                icc,
                image_cache: image_cache.map(ImageCache::entries),
                preprocessed: None,
                elem_idx: i,
                no_aa,
                opm_zero_transparent: false,
                knockout_painter_pass: KnockoutPainterPass::None,
                parent_group_isolated: false,
                blending_cmyk: list.page_group_color_space()
                    == stet_graphics::display_list::GroupColorSpace::DeviceCMYK,
                alpha_extraction_pass: false,
                layer_set,
                clip_neighbours: Some(&prepared.clip_neighbours),
                mesh_crowd: Some(&mesh_crowd),
                enclosing_clip: None,
                transfer_suppressed: false,
            };
            render_element(&mut pixmap, &mut state, &elements[i], &ctx);
        }
    }

    // Composite onto white background
    composite_onto_white(pixmap.data_mut());

    // Extract only the non-overlap rows
    let row_bytes = pixel_w as usize * 4;
    let start = overlap_top as usize * row_bytes;
    let end = start + actual_h as usize * row_bytes;
    pixmap.data()[start..end].to_vec()
}

/// [`render_region_prepared_parallel`], with the layers a [`LayerSet`] shows or hides.
#[expect(clippy::too_many_arguments)]
fn render_region_prepared_parallel_inner(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
    layer_set: &LayerSet,
) -> Vec<u8> {
    let (num_bands, band_h) = viewport_band_count(pixel_w, pixel_h);

    if num_bands <= 1 {
        // Single band — no parallelism needed
        return render_region_prepared_inner(
            list,
            prepared,
            vp_x,
            vp_y,
            vp_w,
            vp_h,
            pixel_w,
            pixel_h,
            dpi,
            icc,
            image_cache,
            no_aa,
            layer_set,
        );
    }

    let render_band = |band_idx: u32| -> Vec<u8> {
        render_region_single_band_inner(
            list,
            prepared,
            vp_x,
            vp_y,
            vp_w,
            vp_h,
            pixel_w,
            pixel_h,
            band_idx,
            band_h,
            num_bands,
            dpi,
            icc,
            image_cache,
            no_aa,
            layer_set,
        )
    };

    let row_bytes = pixel_w as usize * 4;
    let mut result = vec![0u8; pixel_w as usize * pixel_h as usize * 4];

    #[cfg(feature = "parallel")]
    {
        let chunk_size = rayon::current_num_threads().max(1);

        for chunk_start in (0..num_bands).step_by(chunk_size) {
            let chunk_end = (chunk_start + chunk_size as u32).min(num_bands);

            let rendered: Vec<Vec<u8>> = (chunk_start..chunk_end)
                .into_par_iter()
                .map(&render_band)
                .collect();

            for (i, band_data) in rendered.iter().enumerate() {
                let band_idx = chunk_start + i as u32;
                let y_start = (band_idx * band_h) as usize;
                let dest_start = y_start * row_bytes;
                let len = band_data.len();
                result[dest_start..dest_start + len].copy_from_slice(band_data);
            }
        }
    }
    #[cfg(not(feature = "parallel"))]
    {
        for band_idx in 0..num_bands {
            let band_data = render_band(band_idx);
            let y_start = (band_idx * band_h) as usize;
            let dest_start = y_start * row_bytes;
            let len = band_data.len();
            result[dest_start..dest_start + len].copy_from_slice(&band_data);
        }
    }

    result
}

/// [`render_region_prepared_parallel_with_progress`], with the layers a [`LayerSet`] shows or hides.
#[expect(clippy::too_many_arguments)]
fn render_region_prepared_parallel_with_progress_inner(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
    layer_set: &LayerSet,
    progress: &std::sync::atomic::AtomicU32,
) -> Vec<u8> {
    let (num_bands, band_h) = viewport_band_count(pixel_w, pixel_h);

    if num_bands <= 1 {
        let result = render_region_prepared_inner(
            list,
            prepared,
            vp_x,
            vp_y,
            vp_w,
            vp_h,
            pixel_w,
            pixel_h,
            dpi,
            icc,
            image_cache,
            no_aa,
            layer_set,
        );
        progress.store(1, std::sync::atomic::Ordering::Relaxed);
        return result;
    }

    let render_band = |band_idx: u32| -> Vec<u8> {
        render_region_single_band_inner(
            list,
            prepared,
            vp_x,
            vp_y,
            vp_w,
            vp_h,
            pixel_w,
            pixel_h,
            band_idx,
            band_h,
            num_bands,
            dpi,
            icc,
            image_cache,
            no_aa,
            layer_set,
        )
    };

    let row_bytes = pixel_w as usize * 4;
    let mut result = vec![0u8; pixel_w as usize * pixel_h as usize * 4];

    #[cfg(feature = "parallel")]
    {
        let chunk_size = rayon::current_num_threads().max(1);

        for chunk_start in (0..num_bands).step_by(chunk_size) {
            let chunk_end = (chunk_start + chunk_size as u32).min(num_bands);

            let rendered: Vec<Vec<u8>> = (chunk_start..chunk_end)
                .into_par_iter()
                .map(&render_band)
                .collect();

            for (i, band_data) in rendered.iter().enumerate() {
                let band_idx = chunk_start + i as u32;
                let y_start = (band_idx * band_h) as usize;
                let dest_start = y_start * row_bytes;
                let len = band_data.len();
                result[dest_start..dest_start + len].copy_from_slice(band_data);
            }
            progress.store(chunk_end, std::sync::atomic::Ordering::Relaxed);
        }
    }
    #[cfg(not(feature = "parallel"))]
    {
        for band_idx in 0..num_bands {
            let band_data = render_band(band_idx);
            let y_start = (band_idx * band_h) as usize;
            let dest_start = y_start * row_bytes;
            let len = band_data.len();
            result[dest_start..dest_start + len].copy_from_slice(&band_data);
            progress.store(band_idx + 1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    result
}

/// [`render_region_prepared_parallel_cancellable`], with the layers a [`LayerSet`] shows or hides.
#[expect(clippy::too_many_arguments)]
fn render_region_prepared_parallel_cancellable_inner(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
    layer_set: &LayerSet,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<Vec<u8>> {
    if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }

    let (num_bands, band_h) = viewport_band_count(pixel_w, pixel_h);

    if num_bands <= 1 {
        return Some(render_region_prepared_inner(
            list,
            prepared,
            vp_x,
            vp_y,
            vp_w,
            vp_h,
            pixel_w,
            pixel_h,
            dpi,
            icc,
            image_cache,
            no_aa,
            layer_set,
        ));
    }

    let render_band = |band_idx: u32| -> Vec<u8> {
        render_region_single_band_inner(
            list,
            prepared,
            vp_x,
            vp_y,
            vp_w,
            vp_h,
            pixel_w,
            pixel_h,
            band_idx,
            band_h,
            num_bands,
            dpi,
            icc,
            image_cache,
            no_aa,
            layer_set,
        )
    };

    let row_bytes = pixel_w as usize * 4;
    let mut result = vec![0u8; pixel_w as usize * pixel_h as usize * 4];

    #[cfg(feature = "parallel")]
    {
        let chunk_size = rayon::current_num_threads().max(1);

        for chunk_start in (0..num_bands).step_by(chunk_size) {
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            let chunk_end = (chunk_start + chunk_size as u32).min(num_bands);

            let rendered: Vec<Vec<u8>> = (chunk_start..chunk_end)
                .into_par_iter()
                .map(&render_band)
                .collect();

            for (i, band_data) in rendered.iter().enumerate() {
                let band_idx = chunk_start + i as u32;
                let y_start = (band_idx * band_h) as usize;
                let dest_start = y_start * row_bytes;
                let len = band_data.len();
                result[dest_start..dest_start + len].copy_from_slice(band_data);
            }
        }
    }
    #[cfg(not(feature = "parallel"))]
    {
        for band_idx in 0..num_bands {
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            let band_data = render_band(band_idx);
            let y_start = (band_idx * band_h) as usize;
            let dest_start = y_start * row_bytes;
            let len = band_data.len();
            result[dest_start..dest_start + len].copy_from_slice(&band_data);
        }
    }

    Some(result)
}

/// Render a rectangular viewport region using precomputed metadata.
///
/// Like [`render_region()`] but skips the three precomputation passes,
/// using the [`PreparedDisplayList`] instead. Significantly faster for
/// repeated renders of the same display list (e.g., panning at a fixed zoom).
#[expect(clippy::too_many_arguments)]
pub fn render_region_prepared(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
) -> Vec<u8> {
    render_region_prepared_inner(
        list,
        prepared,
        vp_x,
        vp_y,
        vp_w,
        vp_h,
        pixel_w,
        pixel_h,
        dpi,
        icc,
        image_cache,
        no_aa,
        &LayerSet::new(),
    )
}

/// Render a single horizontal band of a viewport region.
///
/// This is the per-band counterpart to [`render_region_prepared()`]. The caller
/// loops over `band_idx` in `0..num_bands`, collecting RGBA strips that tile
/// vertically to form the full viewport image.
///
/// Returns RGBA pixel data for `actual_h` rows (may be less than `band_h` for
/// the last band).
#[expect(clippy::too_many_arguments)]
pub fn render_region_single_band(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    band_idx: u32,
    band_h: u32,
    num_bands: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
) -> Vec<u8> {
    render_region_single_band_inner(
        list,
        prepared,
        vp_x,
        vp_y,
        vp_w,
        vp_h,
        pixel_w,
        pixel_h,
        band_idx,
        band_h,
        num_bands,
        dpi,
        icc,
        image_cache,
        no_aa,
        &LayerSet::new(),
    )
}

/// Render a viewport region using parallel banded rendering via rayon.
///
/// This is the WASM counterpart to the parallel path in `render_banded_to_sink`.
/// All bands are rendered in parallel using `par_iter`, then assembled into the
/// final RGBA buffer in order.
///
/// Requires the `parallel` feature (rayon). Falls back to sequential rendering
/// if `parallel` is not enabled.
#[expect(clippy::too_many_arguments)]
pub fn render_region_prepared_parallel(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
) -> Vec<u8> {
    render_region_prepared_parallel_inner(
        list,
        prepared,
        vp_x,
        vp_y,
        vp_w,
        vp_h,
        pixel_w,
        pixel_h,
        dpi,
        icc,
        image_cache,
        no_aa,
        &LayerSet::new(),
    )
}

/// Like [`render_region_prepared_parallel()`] but with an atomic progress counter.
///
/// The counter is incremented after each chunk of bands completes. The total
/// number of bands is returned alongside the counter via [`viewport_band_count()`].
#[expect(clippy::too_many_arguments)]
pub fn render_region_prepared_parallel_with_progress(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
    progress: &std::sync::atomic::AtomicU32,
) -> Vec<u8> {
    render_region_prepared_parallel_with_progress_inner(
        list,
        prepared,
        vp_x,
        vp_y,
        vp_w,
        vp_h,
        pixel_w,
        pixel_h,
        dpi,
        icc,
        image_cache,
        no_aa,
        &LayerSet::new(),
        progress,
    )
}

/// Like [`render_region_prepared_parallel()`] but checks a cancellation flag
/// between band chunks. Returns `None` if cancelled.
#[expect(clippy::too_many_arguments)]
pub fn render_region_prepared_parallel_cancellable(
    list: &DisplayList,
    prepared: &PreparedDisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<Vec<u8>> {
    render_region_prepared_parallel_cancellable_inner(
        list,
        prepared,
        vp_x,
        vp_y,
        vp_w,
        vp_h,
        pixel_w,
        pixel_h,
        dpi,
        icc,
        image_cache,
        no_aa,
        &LayerSet::new(),
        cancelled,
    )
}

/// One region of a prepared display list, ready to render: the rectangle,
/// the size to render it at, and the options that apply.
///
/// This is the form of [`render_region_prepared()`] and its parallel
/// variants that takes a [`LayerSet`], so a viewer that renders a page in
/// tiles can show and hide layers without rebuilding the display list or
/// the [`ImageCache`]. Options are set by chained calls and default to
/// what those functions do: no ICC cache, no image cache, antialiasing on,
/// every layer at its default visibility.
///
/// ```no_run
/// # use stet_graphics::display_list::DisplayList;
/// # use stet_graphics::layer_set::LayerSet;
/// # use stet_render::{RegionRender, prepare_display_list};
/// # let list = DisplayList::new();
/// # let layers = LayerSet::new();
/// let prepared = prepare_display_list(&list);
/// // A 256 x 256 tile whose top-left corner is at (512, 0) in the list's
/// // device space, at the resolution the list was built for.
/// let rgba = RegionRender::new(&list, &prepared, [512.0, 0.0, 256.0, 256.0], 256, 256, 150.0)
///     .layer_set(&layers)
///     .render();
/// assert_eq!(rgba.len(), 256 * 256 * 4);
/// ```
#[derive(Clone, Copy)]
pub struct RegionRender<'a> {
    list: &'a DisplayList,
    prepared: &'a PreparedDisplayList,
    viewport: [f64; 4],
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&'a IccCache>,
    image_cache: Option<&'a ImageCache>,
    no_aa: bool,
    layer_set: Option<&'a LayerSet>,
}

impl<'a> RegionRender<'a> {
    /// A region of `list`, which `prepared` was computed from.
    ///
    /// - `viewport`: `[x, y, width, height]` in the display list's device
    ///   space, the pixels of the resolution it was built at.
    /// - `pixel_w`, `pixel_h`: the size of the output, which need not match
    ///   the viewport's: the ratio is the zoom.
    /// - `dpi`: the resolution the display list was built at (it decides
    ///   how hairlines are drawn).
    pub fn new(
        list: &'a DisplayList,
        prepared: &'a PreparedDisplayList,
        viewport: [f64; 4],
        pixel_w: u32,
        pixel_h: u32,
        dpi: f64,
    ) -> Self {
        Self {
            list,
            prepared,
            viewport,
            pixel_w,
            pixel_h,
            dpi,
            icc: None,
            image_cache: None,
            no_aa: false,
            layer_set: None,
        }
    }

    /// Convert colours through `icc`.
    pub fn icc(mut self, icc: &'a IccCache) -> Self {
        self.icc = Some(icc);
        self
    }

    /// Take converted images from `cache`, built once for the page with
    /// [`ImageCache::build`]. The cache does not depend on which layers are
    /// shown.
    pub fn image_cache(mut self, cache: &'a ImageCache) -> Self {
        self.image_cache = Some(cache);
        self
    }

    /// Turn antialiasing off (`true`) or leave it on.
    pub fn no_aa(mut self, no_aa: bool) -> Self {
        self.no_aa = no_aa;
        self
    }

    /// Show and hide layers as `layers` says. Without this, or with an
    /// empty set, each layer has the visibility the document gives it.
    pub fn layer_set(mut self, layers: &'a LayerSet) -> Self {
        self.layer_set = Some(layers);
        self
    }

    /// The region as RGBA, `pixel_w × pixel_h × 4` bytes, rendered on the
    /// calling thread. See [`render_region_prepared()`].
    pub fn render(&self) -> Vec<u8> {
        let [x, y, w, h] = self.viewport;
        self.with_layers(|layers| {
            render_region_prepared_inner(
                self.list,
                self.prepared,
                x,
                y,
                w,
                h,
                self.pixel_w,
                self.pixel_h,
                self.dpi,
                self.icc,
                self.image_cache,
                self.no_aa,
                layers,
            )
        })
    }

    /// One horizontal band of the region; see
    /// [`render_region_single_band()`] and [`viewport_band_count()`].
    pub fn render_band(&self, band_idx: u32, band_h: u32, num_bands: u32) -> Vec<u8> {
        let [x, y, w, h] = self.viewport;
        self.with_layers(|layers| {
            render_region_single_band_inner(
                self.list,
                self.prepared,
                x,
                y,
                w,
                h,
                self.pixel_w,
                self.pixel_h,
                band_idx,
                band_h,
                num_bands,
                self.dpi,
                self.icc,
                self.image_cache,
                self.no_aa,
                layers,
            )
        })
    }

    /// The region rendered in bands across the thread pool; see
    /// [`render_region_prepared_parallel()`].
    pub fn render_parallel(&self) -> Vec<u8> {
        let [x, y, w, h] = self.viewport;
        self.with_layers(|layers| {
            render_region_prepared_parallel_inner(
                self.list,
                self.prepared,
                x,
                y,
                w,
                h,
                self.pixel_w,
                self.pixel_h,
                self.dpi,
                self.icc,
                self.image_cache,
                self.no_aa,
                layers,
            )
        })
    }

    /// [`render_parallel`](Self::render_parallel), storing the number of
    /// bands finished in `progress` as it goes; see
    /// [`render_region_prepared_parallel_with_progress()`].
    pub fn render_parallel_with_progress(
        &self,
        progress: &std::sync::atomic::AtomicU32,
    ) -> Vec<u8> {
        let [x, y, w, h] = self.viewport;
        self.with_layers(|layers| {
            render_region_prepared_parallel_with_progress_inner(
                self.list,
                self.prepared,
                x,
                y,
                w,
                h,
                self.pixel_w,
                self.pixel_h,
                self.dpi,
                self.icc,
                self.image_cache,
                self.no_aa,
                layers,
                progress,
            )
        })
    }

    /// [`render_parallel`](Self::render_parallel), giving up with `None`
    /// once `cancelled` is set; see
    /// [`render_region_prepared_parallel_cancellable()`].
    pub fn render_parallel_cancellable(
        &self,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Option<Vec<u8>> {
        let [x, y, w, h] = self.viewport;
        self.with_layers(|layers| {
            render_region_prepared_parallel_cancellable_inner(
                self.list,
                self.prepared,
                x,
                y,
                w,
                h,
                self.pixel_w,
                self.pixel_h,
                self.dpi,
                self.icc,
                self.image_cache,
                self.no_aa,
                layers,
                cancelled,
            )
        })
    }

    /// Run `f` with the layer set in force: the caller's, or an empty one.
    fn with_layers<T>(&self, f: impl FnOnce(&LayerSet) -> T) -> T {
        match self.layer_set {
            Some(layers) => f(layers),
            None => f(&LayerSet::new()),
        }
    }
}

/// Render a full-page display list to RGBA pixels using the banded parallel renderer.
///
/// This is the preferred way to render a complete page — it uses rayon parallelism
/// (when the `parallel` feature is enabled), a band being 128 rows.
/// For sub-region / zoomed viewport rendering, use `render_region` instead.
///
/// Returns RGBA pixel data of size `pixel_w × pixel_h × 4`, composited onto white.
pub fn render_to_rgba(
    list: &DisplayList,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    no_aa: bool,
) -> Vec<u8> {
    render_to_rgba_with_layers(list, pixel_w, pixel_h, dpi, icc, no_aa, &LayerSet::new())
}

/// Like [`render_to_rgba`] but consults the supplied [`LayerSet`] when
/// evaluating each `OcgGroup`'s visibility.
///
/// Pass `&LayerSet::new()` (or use [`render_to_rgba`]) to fall back to
/// each OCG's `default_visible` baked from the document's default
/// configuration.
pub fn render_to_rgba_with_layers(
    list: &DisplayList,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    no_aa: bool,
    layer_set: &LayerSet,
) -> Vec<u8> {
    render_to_rgba_with_background(
        list,
        pixel_w,
        pixel_h,
        dpi,
        icc,
        no_aa,
        layer_set,
        PageBackground::White,
    )
}

/// Like [`render_to_rgba_with_layers`] but can leave the page transparent.
///
/// With [`PageBackground::Transparent`], unpainted areas stay at alpha 0
/// instead of being composited onto white paper, and the returned pixels are
/// straight (non-premultiplied) RGBA — for artwork placed over other content.
#[expect(clippy::too_many_arguments)]
pub fn render_to_rgba_with_background(
    list: &DisplayList,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    no_aa: bool,
    layer_set: &LayerSet,
    page_background: PageBackground,
) -> Vec<u8> {
    // A blank answer still answers what was asked: white paper is opaque, a
    // transparent page is clear.
    let blank = |w: u32, h: u32| {
        let fill = if page_background.is_transparent() {
            0x00
        } else {
            0xFF
        };
        vec![fill; w as usize * h as usize * 4]
    };
    if pixel_w == 0 || pixel_h == 0 {
        return blank(pixel_w, pixel_h);
    }

    let mut icc_cache = match icc {
        Some(c) => c.clone(),
        None => IccCache::new(),
    };
    // Register any ICC profiles from shadings in the display list
    // (the caller's cache only has image profiles)
    register_shading_icc_profiles(list, &mut icc_cache);

    let mut sink = MemorySink {
        data: Vec::new(),
        width: 0,
    };

    let band_h = select_band_height(pixel_w, pixel_h);
    if let Err(e) = render_banded_to_sink(
        pixel_w,
        pixel_h,
        band_h,
        dpi,
        list,
        &mut sink,
        &icc_cache,
        no_aa,
        page_background,
        layer_set,
    ) {
        eprintln!("render_to_rgba: banded render failed: {e}");
        return blank(pixel_w, pixel_h);
    }

    sink.data
}

/// Render a display list to RGBA using the **viewport** code path, with
/// the viewport set to the full page at 1:1 scale.
///
/// This exists to audit the viewport pipeline (`render_region_prepared_*`)
/// against the same baselines the banded PNG path uses. The two paths share
/// `render_element` and the same display list, so their output should be
/// pixel-identical on a correctly implemented display list. Differences
/// indicate a bug in one of the two culling / epoch / bbox pipelines.
///
/// The CLI exposes this as `--device viewport-png`; the visual test runner
/// uses it to double-cover each sample without maintaining a second
/// baseline.
pub fn render_to_rgba_viewport(
    list: &DisplayList,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    no_aa: bool,
) -> Vec<u8> {
    if pixel_w == 0 || pixel_h == 0 {
        return vec![0xFF; pixel_w as usize * pixel_h as usize * 4];
    }

    let mut icc_cache = match icc {
        Some(c) => c.clone(),
        None => IccCache::new(),
    };
    register_shading_icc_profiles(list, &mut icc_cache);

    let prepared = prepare_display_list(list);
    render_region_prepared_parallel(
        list,
        &prepared,
        0.0,
        0.0,
        pixel_w as f64,
        pixel_h as f64,
        pixel_w,
        pixel_h,
        dpi,
        Some(&icc_cache),
        None,
        no_aa,
    )
}

/// Debug helper: format both bbox precomputations side-by-side.
///
/// Returns one line per element describing its Y-only bbox (used by the
/// banded page pipeline) and its 2D bbox (used by the viewport pipeline).
/// Elements that disagree on presence, or whose 2D bbox's Y extent differs
/// from the Y-only bbox, are marked with `DIFF`.
fn debug_bbox_lines(list: &DisplayList, dpi: f64, depth: usize, out: &mut Vec<String>) {
    let y_bboxes = precompute_bboxes(list, dpi);
    let full_bboxes = precompute_full_bboxes(list, dpi);
    let elements = list.elements();
    let indent = "  ".repeat(depth);
    for (i, elem) in elements.iter().enumerate() {
        let kind = match elem {
            DisplayElement::Fill { .. } => "Fill",
            DisplayElement::Stroke { .. } => "Stroke",
            DisplayElement::Image { .. } => "Image",
            DisplayElement::AxialShading { .. } => "AxialShading",
            DisplayElement::RadialShading { .. } => "RadialShading",
            DisplayElement::MeshShading { .. } => "MeshShading",
            DisplayElement::PatchShading { .. } => "PatchShading",
            DisplayElement::PatternFill { .. } => "PatternFill",
            DisplayElement::Group { .. } => "Group",
            DisplayElement::SoftMasked { .. } => "SoftMasked",
            DisplayElement::OcgGroup { .. } => "OcgGroup",
            DisplayElement::Clip { .. } => "Clip",
            DisplayElement::InitClip => "InitClip",
            DisplayElement::ErasePage => "ErasePage",
            DisplayElement::Text { .. } => "Text",
            DisplayElement::TextRun { .. } => "TextRun",
            _ => "Unknown",
        };
        let yb = &y_bboxes[i];
        let fb = &full_bboxes[i];
        let mut diff = false;
        if yb.is_some() != fb.is_some() {
            diff = true;
        }
        if let (Some(yb), Some(fb)) = (yb, fb)
            && ((yb.y_min - fb.y_min).abs() > 1e-9 || (yb.y_max - fb.y_max).abs() > 1e-9)
        {
            diff = true;
        }
        let yb_s = match yb {
            Some(b) => format!("Y[{:8.3}..{:8.3}]", b.y_min, b.y_max),
            None => "Y[None]".to_string(),
        };
        let fb_s = match fb {
            Some(b) => format!(
                "2D[x {:8.3}..{:8.3} y {:8.3}..{:8.3}]",
                b.x_min, b.x_max, b.y_min, b.y_max
            ),
            None => "2D[None]".to_string(),
        };
        out.push(format!(
            "{}{:4} {:15} {:30} {:55} {}",
            indent,
            i,
            kind,
            yb_s,
            fb_s,
            if diff { "DIFF" } else { "" }
        ));
        if let DisplayElement::Stroke { path, params } = elem {
            let rp = path_full_bbox(path);
            let m = &params.ctm;
            out.push(format!(
                "{}        ctm=[{:.4} {:.4} {:.4} {:.4} {:.4} {:.4}] lw={:.4} miter={:.4} raw={}",
                indent,
                m.a,
                m.b,
                m.c,
                m.d,
                m.tx,
                m.ty,
                params.line_width,
                params.miter_limit,
                match rp {
                    Some(b) => format!(
                        "x[{:.3}..{:.3}] y[{:.3}..{:.3}]",
                        b.x_min, b.x_max, b.y_min, b.y_max
                    ),
                    None => "None".to_string(),
                }
            ));
        }
        if let DisplayElement::Clip { path, params } = elem {
            let rp = path_full_bbox(path);
            let m = &params.ctm;
            out.push(format!(
                "{}        clip ctm=[{:.4} {:.4} {:.4} {:.4} {:.4} {:.4}] rule={:?} raw={}",
                indent,
                m.a,
                m.b,
                m.c,
                m.d,
                m.tx,
                m.ty,
                params.fill_rule,
                match rp {
                    Some(b) => format!(
                        "x[{:.3}..{:.3}] y[{:.3}..{:.3}]",
                        b.x_min, b.x_max, b.y_min, b.y_max
                    ),
                    None => "None".to_string(),
                }
            ));
        }
        if let DisplayElement::PatchShading { params } = elem {
            out.push(format!(
                "{}        patch ctm=[{:.4} {:.4} {:.4} {:.4} {:.4} {:.4}] bbox={:?} patches={}",
                indent,
                params.ctm.a,
                params.ctm.b,
                params.ctm.c,
                params.ctm.d,
                params.ctm.tx,
                params.ctm.ty,
                params.bbox,
                params.patches.len()
            ));
            if !params.patches.is_empty() {
                let patch = &params.patches[0];
                // Compute device-space bbox of patch points
                let mut x_min = f64::INFINITY;
                let mut y_min = f64::INFINITY;
                let mut x_max = f64::NEG_INFINITY;
                let mut y_max = f64::NEG_INFINITY;
                for &(px, py) in &patch.points {
                    let (dx, dy) = params.ctm.transform_point(px, py);
                    x_min = x_min.min(dx);
                    y_min = y_min.min(dy);
                    x_max = x_max.max(dx);
                    y_max = y_max.max(dy);
                }
                out.push(format!(
                    "{}        patch[0] pts={} dev x[{:.3}..{:.3}] y[{:.3}..{:.3}]",
                    indent,
                    patch.points.len(),
                    x_min,
                    x_max,
                    y_min,
                    y_max
                ));
            }
        }
        if let DisplayElement::Group {
            elements: inner,
            params,
        } = elem
        {
            out.push(format!(
                "{}        group bbox={:?} iso={} ko={} alpha={} bm={} cs={:?}",
                indent,
                params.bbox,
                params.isolated,
                params.knockout,
                params.alpha,
                params.blend_mode,
                params.color_space
            ));
            debug_bbox_lines(inner, dpi, depth + 1, out);
        }
        if let DisplayElement::SoftMasked {
            content, params, ..
        } = elem
        {
            out.push(format!(
                "{}        softmasked bbox={:?}",
                indent, params.bbox
            ));
            debug_bbox_lines(content, dpi, depth + 1, out);
        }
        if let DisplayElement::OcgGroup {
            elements: inner,
            visibility,
        } = elem
        {
            out.push(format!(
                "{}        ocg default_visible={}",
                indent,
                visibility.default_visible()
            ));
            debug_bbox_lines(inner, dpi, depth + 1, out);
        }
    }
}

pub fn debug_bbox_comparison(list: &DisplayList, dpi: f64) -> Vec<String> {
    let mut out = Vec::new();
    debug_bbox_lines(list, dpi, 0, &mut out);
    out
}

/// In-memory page sink that collects RGBA rows into a Vec.
struct MemorySink {
    data: Vec<u8>,
    width: u32,
}

impl stet_graphics::device::PageSink for MemorySink {
    fn begin_page(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.width = width;
        self.data.reserve(width as usize * height as usize * 4);
        Ok(())
    }

    fn write_rows(&mut self, rgba_rows: &[u8], _num_rows: u32) -> Result<(), String> {
        self.data.extend_from_slice(rgba_rows);
        Ok(())
    }

    fn end_page(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// Render a rectangular viewport region of a display list to RGBA pixels.
///
/// - `list`: The display list to render (in device-space coordinates at the reference DPI)
/// - `vp_x, vp_y, vp_w, vp_h`: Viewport rectangle in device-space pixels
/// - `pixel_w, pixel_h`: Output pixel dimensions
/// - `dpi`: Reference DPI (for hairline width decisions)
///
/// Returns RGBA pixel data of size `pixel_w × pixel_h × 4`.
#[expect(clippy::too_many_arguments)]
pub fn render_region(
    list: &DisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
) -> Vec<u8> {
    render_region_with_background(
        list,
        vp_x,
        vp_y,
        vp_w,
        vp_h,
        pixel_w,
        pixel_h,
        dpi,
        icc,
        image_cache,
        no_aa,
        PageBackground::White,
    )
}

/// [`render_region`] with the page background chosen, as
/// [`render_to_rgba_with_background`] chooses it for a whole page:
/// [`PageBackground::White`] composites onto white paper (what
/// `render_region` does), [`PageBackground::Transparent`] leaves the
/// unpainted area clear and returns straight-alpha RGBA, for a consumer that
/// places the region over other content.
#[expect(clippy::too_many_arguments)]
pub fn render_region_with_background(
    list: &DisplayList,
    vp_x: f64,
    vp_y: f64,
    vp_w: f64,
    vp_h: f64,
    pixel_w: u32,
    pixel_h: u32,
    dpi: f64,
    icc: Option<&IccCache>,
    image_cache: Option<&ImageCache>,
    no_aa: bool,
    page_background: PageBackground,
) -> Vec<u8> {
    if pixel_w == 0 || pixel_h == 0 || vp_w <= 0.0 || vp_h <= 0.0 {
        // Nothing to paint: white paper is opaque, a transparent page clear.
        let fill = if page_background.is_transparent() {
            0x00
        } else {
            0xFF
        };
        return vec![fill; pixel_w as usize * pixel_h as usize * 4];
    }

    let layer_set = LayerSet::new();
    let scale_x = pixel_w as f64 / vp_w;
    let scale_y = pixel_h as f64 / vp_h;
    // Effective DPI for hairline decisions — reference DPI scaled by zoom
    let effective_dpi = dpi * scale_x;

    let bboxes = precompute_full_bboxes(list, effective_dpi);
    let epochs = build_viewport_epochs(list, &bboxes);
    let clip_seen = precompute_clip_seen(list);
    let clip_neighbours = ClipNeighbours::build(list);

    // OVERLAP padding to match `render_banded_to_sink`. See the comment in
    // `render_region_prepared` for why this is required for tiny-skia
    // mask-rasterization parity with the page renderer.
    const OVERLAP: u32 = 6;
    let render_h = pixel_h + 2 * OVERLAP;

    let mut pixmap = Pixmap::new(pixel_w, render_h).expect("Failed to create viewport pixmap");
    pixmap.fill(Color::TRANSPARENT);

    let cmyk_buf = if page_needs_cmyk_buffer(list) {
        Some(vec![0.0f32; pixel_w as usize * render_h as usize * 4])
    } else {
        None
    };

    let mut state = BandState {
        clip_region: None,
        spare_mask: None,
        clip_mask_cache: HashMap::new(),
        clip_mask_seen: clip_seen,
        clip_meetings: ClipMeetings::default(),
        stroke_run: StrokeRun::default(),
        mask_pool: Vec::new(),
        cmyk_buffer: cmyk_buf,
        op_bg_snapshot: None,
        op_touched: None,
        spot_mask: None,
    };

    let elements = list.elements();
    let vp_x_f = vp_x as f32;
    let vp_y_f = vp_y as f32;
    let sx = scale_x as f32;
    let sy = scale_y as f32;
    let vp_x_max = vp_x + vp_w;
    let vp_y_max = vp_y + vp_h;
    let mesh_crowd = MeshCrowd::build(
        list,
        &layer_set,
        (vp_x_f, vp_y_f),
        (sx, sy),
        (pixel_w, render_h),
    );

    for epoch in &epochs {
        // Epoch-level culling
        if !epoch.has_erase_page {
            match epoch.paint_bbox {
                Some(ref pb)
                    if pb.x_max <= vp_x
                        || pb.x_min >= vp_x_max
                        || pb.y_max <= vp_y
                        || pb.y_min >= vp_y_max =>
                {
                    continue;
                }
                None => continue,
                _ => {}
            }
        }

        for i in epoch.start_idx..epoch.end_idx {
            // OcgGroups with Clip/InitClip must always be processed — see
            // render_region_prepared for the rationale.
            let force_process = matches!(
                &elements[i],
                DisplayElement::OcgGroup { elements: inner, .. }
                    if contains_clip_op(inner)
            );
            // Element-level culling
            if !force_process
                && let Some(ref bbox) = bboxes[i]
                && (bbox.x_max <= vp_x
                    || bbox.x_min >= vp_x_max
                    || bbox.y_max <= vp_y
                    || bbox.y_min >= vp_y_max)
            {
                continue;
            }
            let ctx = RenderContext {
                vp_x: vp_x_f,
                vp_y: vp_y_f,
                scale_x: sx,
                scale_y: sy,
                out_w: pixel_w,
                out_h: render_h,
                effective_dpi,
                icc,
                image_cache: image_cache.map(ImageCache::entries),
                preprocessed: None,
                elem_idx: i,
                no_aa,
                opm_zero_transparent: false,
                knockout_painter_pass: KnockoutPainterPass::None,
                parent_group_isolated: false,
                blending_cmyk: list.page_group_color_space()
                    == stet_graphics::display_list::GroupColorSpace::DeviceCMYK,
                alpha_extraction_pass: false,
                layer_set: &layer_set,
                clip_neighbours: Some(&clip_neighbours),
                mesh_crowd: Some(&mesh_crowd),
                enclosing_clip: None,
                transfer_suppressed: false,
            };
            render_element(&mut pixmap, &mut state, &elements[i], &ctx);
        }
    }

    // Extract only the requested pixel_h rows (skip OVERLAP padding).
    let row_bytes = pixel_w as usize * 4;
    let end = pixel_h as usize * row_bytes;
    let mut rgba = pixmap.data()[..end].to_vec();
    finish_page_pixels(&mut rgba, page_background);
    rgba
}
/// Copy a rectangular region from parent pixmap into a smaller crop pixmap.
fn copy_backdrop_crop(
    parent: &Pixmap,
    crop_x: i32,
    crop_y: i32,
    crop_w: u32,
    crop_h: u32,
) -> Vec<u8> {
    let pw = parent.width() as usize;
    let src = parent.data();
    let cw = crop_w as usize;
    let ch = crop_h as usize;
    let cx = crop_x as usize;
    let cy = crop_y as usize;
    let mut backdrop = vec![0u8; cw * ch * 4];
    for row in 0..ch {
        let src_off = ((cy + row) * pw + cx) * 4;
        let dst_off = row * cw * 4;
        backdrop[dst_off..dst_off + cw * 4].copy_from_slice(&src[src_off..src_off + cw * 4]);
    }
    backdrop
}
// ---- Shading rendering ----

/// Sutherland-Hodgman polygon clipping against a half-plane.
/// Keeps the side where `nx*(x-px) + ny*(y-py) >= 0`.
fn clip_polygon_halfplane(
    poly: &[(f32, f32)],
    nx: f32,
    ny: f32,
    px: f32,
    py: f32,
) -> Vec<(f32, f32)> {
    if poly.is_empty() {
        return vec![];
    }
    let dot = |x: f32, y: f32| nx * (x - px) + ny * (y - py);
    let mut out = Vec::with_capacity(poly.len() + 1);
    let n = poly.len();
    for i in 0..n {
        let (ax, ay) = poly[i];
        let (bx, by) = poly[(i + 1) % n];
        let da = dot(ax, ay);
        let db = dot(bx, by);
        if da >= 0.0 {
            out.push((ax, ay));
        }
        if (da >= 0.0) != (db >= 0.0) {
            // Edge crosses the clipping line — compute intersection
            let t = da / (da - db);
            out.push((ax + t * (bx - ax), ay + t * (by - ay)));
        }
    }
    out
}

/// The part of row `py` between columns `x0` and `x1` that a clip mask
/// lets anything through: the first and one past the last column whose
/// mask sample is not zero, or `None` if the whole run is masked out.
///
/// A shading paints its whole bounding box, which with no `/BBox` is the
/// page, and a page that builds a gradient out of thin clipped strips
/// draws thousands of them. Visiting every pixel to find the mask zero
/// there costs the page area per strip; this finds the strip first, eight
/// mask samples at a time. Pixels inside the span are still tested one by
/// one, so what is painted is unchanged.
fn mask_row_span(mask: &[u8], width: usize, py: u32, x0: u32, x1: u32) -> Option<(u32, u32)> {
    let start = py as usize * width + x0 as usize;
    let row = mask.get(start..py as usize * width + x1 as usize)?;
    let (chunks, tail) = row.as_chunks::<8>();
    let first = match chunks.iter().position(|c| u64::from_ne_bytes(*c) != 0) {
        Some(c) => c * 8 + chunks[c].iter().position(|&b| b != 0)?,
        None => chunks.len() * 8 + tail.iter().position(|&b| b != 0)?,
    };
    let last = match tail.iter().rposition(|&b| b != 0) {
        Some(t) => chunks.len() * 8 + t,
        None => {
            let c = chunks.iter().rposition(|c| u64::from_ne_bytes(*c) != 0)?;
            c * 8 + chunks[c].iter().rposition(|&b| b != 0)?
        }
    };
    Some((x0 + first as u32, x0 + last as u32 + 1))
}

/// Move each channel of a row of `parent` by `mask` parts in 255 of the way
/// from `backdrop` to `content`: masked content laid over its backdrop.
///
/// A channel the content left alone, or a pixel the mask shuts out, moves
/// by nothing and keeps its value, so no pixel needs asking about, and the
/// compiler can work the row in lanes.
fn blend_row_by_mask(parent: &mut [u8], content: &[u8], backdrop: &[u8], mask: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has just said it has AVX2.
        unsafe { blend_row_by_mask_avx2(parent, content, backdrop, mask) };
        return;
    }
    blend_row_by_mask_lanes(parent, content, backdrop, mask);
}

/// [`blend_row_by_mask_lanes`] compiled for eight numbers to an
/// instruction. The arithmetic is the same and so are the bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn blend_row_by_mask_avx2(parent: &mut [u8], content: &[u8], backdrop: &[u8], mask: &[u8]) {
    blend_row_by_mask_lanes(parent, content, backdrop, mask);
}

#[inline(always)]
fn blend_row_by_mask_lanes(parent: &mut [u8], content: &[u8], backdrop: &[u8], mask: &[u8]) {
    let pixels = parent
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(content.as_chunks::<4>().0)
        .zip(backdrop.as_chunks::<4>().0)
        .zip(mask);
    for (((parent, content), backdrop), &m) in pixels {
        let m = i32::from(m);
        for c in 0..4 {
            let delta = i32::from(content[c]) - i32::from(backdrop[c]);
            // Rounded to the nearest, away from nought at a half.
            let half = if delta > 0 { 128 } else { -128 };
            let moved = i32::from(parent[c]) + (delta * m + half) / 255;
            parent[c] = moved.clamp(0, 255) as u8;
        }
    }
}

/// How much of a pixel a clip lets through: 0 for none of it, 255 for all.
///
/// The painters that write pixels themselves, rather than handing
/// tiny-skia a path and the mask, read the clip here and blend what they
/// paint by it ([`settle_covered`]), so the edge they leave is as smooth as
/// the mask's. Through a mask that holds only 0 and 255 that is the pixel
/// skipped or the pixel written, as testing the mask for zero gave.
#[inline]
fn clip_coverage(mask: Option<&[u8]>, index: usize) -> u8 {
    mask.map_or(255, |m| m[index])
}

/// Leave a pixel that has just been painted as the blend its coverage
/// calls for: `cov` parts of what was painted to `255 - cov` of `was`, what
/// it held before. `px` is as many channels as were painted.
///
/// Pixels are premultiplied, so blending the channels alike is painting
/// over at that coverage. At a coverage of 255 nothing changes.
#[inline]
fn settle_covered(px: &mut [u8], was: [u8; 4], cov: u8) {
    if cov == 255 {
        return;
    }
    let (new, old) = (u32::from(cov), 255 - u32::from(cov));
    for (p, w) in px.iter_mut().zip(was) {
        *p = ((u32::from(*p) * new + u32::from(w) * old + 127) / 255) as u8;
    }
}

/// What the pixels along the edge of a clip held before a shading began to
/// paint them.
///
/// A shading may write a pixel more than once: two triangles of a mesh
/// share the pixel on their common edge, a folded patch covers itself, and
/// an overprinting axial shading goes over its own work to recompose it
/// from the inks. Each of those is a whole pixel replacing the last, and
/// has to stay so where the clip covers the pixel only in part: the blend
/// is of the latest colour with what was there before the shading, not
/// with the shading's own earlier attempt. Only pixels of partial coverage
/// are remembered, so a hard-edged clip remembers none.
#[derive(Default)]
struct ClipEdgePixels(HashMap<usize, [u8; 4], PixelHash>);

/// Hashes the place of a pixel in a pixmap. Such keys are small whole
/// numbers that come a row at a time, so one multiplication spreads them
/// well enough, and the maps keyed by them are filled and read in the
/// loops that paint a shading, where the standard hasher costs more than
/// the painting.
#[derive(Default, Clone, Copy)]
struct PixelHasher(u64);

impl Hasher for PixelHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }

    #[inline]
    fn write_u64(&mut self, n: u64) {
        // The high bits of the product depend on every bit of `n`; fold
        // them down to where a table takes its index from.
        let mixed = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = mixed ^ (mixed >> 32);
    }

    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type PixelHash = std::hash::BuildHasherDefault<PixelHasher>;

impl ClipEdgePixels {
    /// What the pixel at `offset` held before the shading, noting it if
    /// this is the first time the shading has come to it.
    #[inline]
    fn before(&mut self, data: &[u8], offset: usize) -> [u8; 4] {
        *self.0.entry(offset).or_insert_with(|| {
            [
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]
        })
    }

    /// Note every pixel of the given rows and columns that `mask` covers
    /// in part, ahead of a painter that does not come through here.
    fn note_edges(
        &mut self,
        data: &[u8],
        mask: &[u8],
        width: usize,
        rows: std::ops::Range<usize>,
        cols: std::ops::Range<usize>,
    ) {
        for y in rows {
            let row = y * width;
            for x in cols.clone() {
                if !matches!(mask[row + x], 0 | 255) {
                    self.before(data, (row + x) * 4);
                }
            }
        }
    }
}

/// A colour component in 0..=1 scaled to a byte, exactly as
/// `(v * 255.0).round().clamp(0.0, 255.0) as u8` gives it, without the call
/// into libm that `round` is on a baseline x86-64 target. A gradient table
/// has up to 16,384 entries of three components, built once per shading.
#[inline]
fn unit_to_byte(v: f64) -> u8 {
    let scaled = v * 255.0;
    // NaN, zero and everything below it: `round` gives at most -0, and the
    // clamp and the cast make that 0.
    if scaled.is_nan() || scaled <= 0.0 {
        return 0;
    }
    if scaled >= 255.0 {
        return 255;
    }
    // Round half away from zero, for a value known to be in (0, 255).
    let whole = scaled as u32;
    if scaled - f64::from(whole) >= 0.5 {
        (whole + 1) as u8
    } else {
        whole as u8
    }
}

/// Render an axial (linear) gradient shading.
#[expect(clippy::too_many_arguments)]
fn render_axial_shading(
    pixmap: &mut Pixmap,
    params: &AxialShadingParams,
    vp_x: f32,
    vp_y: f32,
    scale_x: f32,
    scale_y: f32,
    clip_mask: Option<&Mask>,
    no_aa: bool,
    cmyk_buf: Option<&mut [f32]>,
    icc: Option<&IccCache>,
    transfer: Option<&TransferState>,
) {
    // Spot-tint and overprint re-conversions use the shading's intent.
    let intent = stet_graphics::icc::intent_from_byte(params.rendering_intent);
    let pw = pixmap.width();
    let ph = pixmap.height();
    if params.color_stops.is_empty() || pw == 0 || ph == 0 {
        return;
    }

    let (mut rx_min, mut ry_min, mut rx_max, mut ry_max) = if let Some(bbox) = &params.bbox {
        let corners = [
            params.ctm.transform_point(bbox[0], bbox[1]),
            params.ctm.transform_point(bbox[2], bbox[1]),
            params.ctm.transform_point(bbox[0], bbox[3]),
            params.ctm.transform_point(bbox[2], bbox[3]),
        ];
        let x_min = corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min);
        let y_min = corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
        let x_max = corners
            .iter()
            .map(|c| c.0)
            .fold(f64::NEG_INFINITY, f64::max);
        let y_max = corners
            .iter()
            .map(|c| c.1)
            .fold(f64::NEG_INFINITY, f64::max);
        (
            ((x_min as f32 - vp_x) * scale_x).max(0.0),
            ((y_min as f32 - vp_y) * scale_y).max(0.0),
            ((x_max as f32 - vp_x) * scale_x).min(pw as f32),
            ((y_max as f32 - vp_y) * scale_y).min(ph as f32),
        )
    } else {
        (0.0, 0.0, pw as f32, ph as f32)
    };

    if rx_max <= rx_min || ry_max <= ry_min {
        return;
    }

    // Transform endpoints to device space for perpendicular clipping
    let (dx0, dy0) = params.ctm.transform_point(params.x0, params.y0);
    let (dx1, dy1) = params.ctm.transform_point(params.x1, params.y1);

    // When extend is false on a side, clip the fill area along a line
    // perpendicular to the gradient axis through that endpoint. For diagonal
    // gradients this produces a diagonal cutoff (not axis-aligned).
    let needs_perpendicular_clip = (!params.extend_start || !params.extend_end) && {
        let axis_x = dx1 - dx0;
        let axis_y = dy1 - dy0;
        axis_x.abs() > 1e-6 && axis_y.abs() > 1e-6
    };

    // Detect rotated BBox: if CTM has rotation components (b or c non-zero),
    // the BBox is not axis-aligned in device space and needs proper polygon clipping.
    let bbox_is_rotated =
        params.bbox.is_some() && (params.ctm.b.abs() > 1e-10 || params.ctm.c.abs() > 1e-10);

    // An overprinting shading goes over its pixels a second time, below, to
    // recompose them from the inks. Where the clip covers a pixel in part,
    // that second colour is blended with what the pixel held before either.
    let mut edge_pixels = ClipEdgePixels::default();
    if cmyk_buf.is_some()
        && params.overprint
        && let Some(mask) = clip_mask
    {
        edge_pixels.note_edges(
            pixmap.data(),
            mask.data(),
            pw as usize,
            ry_min.floor() as usize..(ry_max.ceil() as usize).min(ph as usize),
            rx_min.floor() as usize..(rx_max.ceil() as usize).min(pw as usize),
        );
    }

    if needs_perpendicular_clip {
        // Diagonal gradient with non-extended side — fall back to tiny-skia
        // for Sutherland-Hodgman polygon clipping.
        let stops = build_gradient_stops(&params.color_stops, transfer);
        if stops.is_empty() {
            return;
        }
        let start = stet_tiny_skia::Point::from_xy(params.x0 as f32, params.y0 as f32);
        let end = stet_tiny_skia::Point::from_xy(params.x1 as f32, params.y1 as f32);
        let gradient_transform =
            viewport_transform(to_transform(&params.ctm), vp_x, vp_y, scale_x, scale_y);
        let Some(gradient) = stet_tiny_skia::LinearGradient::new(
            start,
            end,
            stops,
            stet_tiny_skia::SpreadMode::Pad,
            gradient_transform,
        ) else {
            return;
        };
        let paint = Paint {
            shader: gradient,
            anti_alias: !no_aa,
            ..Paint::default()
        };

        // Use rotated BBox polygon when CTM has rotation, otherwise axis-aligned rect
        let mut poly: Vec<(f32, f32)> = if bbox_is_rotated {
            let bbox = params.bbox.as_ref().unwrap();
            let corners = [
                params.ctm.transform_point(bbox[0], bbox[1]),
                params.ctm.transform_point(bbox[2], bbox[1]),
                params.ctm.transform_point(bbox[2], bbox[3]),
                params.ctm.transform_point(bbox[0], bbox[3]),
            ];
            corners
                .iter()
                .map(|(x, y)| ((*x as f32 - vp_x) * scale_x, (*y as f32 - vp_y) * scale_y))
                .collect()
        } else {
            vec![
                (rx_min, ry_min),
                (rx_max, ry_min),
                (rx_max, ry_max),
                (rx_min, ry_max),
            ]
        };
        let ax = (dx1 - dx0) as f32 * scale_x;
        let ay = (dy1 - dy0) as f32 * scale_y;
        if !params.extend_start {
            let px = (dx0 as f32 - vp_x) * scale_x;
            let py = (dy0 as f32 - vp_y) * scale_y;
            poly = clip_polygon_halfplane(&poly, ax, ay, px, py);
        }
        if !params.extend_end {
            let px = (dx1 as f32 - vp_x) * scale_x;
            let py = (dy1 as f32 - vp_y) * scale_y;
            poly = clip_polygon_halfplane(&poly, -ax, -ay, px, py);
        }
        if poly.len() >= 3 {
            let mut pb = PathBuilder::new();
            pb.move_to(poly[0].0, poly[0].1);
            for &(x, y) in &poly[1..] {
                pb.line_to(x, y);
            }
            pb.close();
            if let Some(path) = pb.finish() {
                pixmap.fill_path(
                    &path,
                    &paint,
                    SkiaFillRule::Winding,
                    Transform::identity(),
                    clip_mask,
                );
            }
        }
    } else {
        // Common case: axis-aligned or both sides extended — direct rasterization.
        // Clip fill rect to gradient extent when sides aren't extended.
        if !params.extend_start || !params.extend_end {
            let axis_x = dx1 - dx0;
            let axis_y = dy1 - dy0;
            let gx0 = (dx0 as f32 - vp_x) * scale_x;
            let gy0 = (dy0 as f32 - vp_y) * scale_y;
            let gx1 = (dx1 as f32 - vp_x) * scale_x;
            let gy1 = (dy1 as f32 - vp_y) * scale_y;

            if axis_x.abs() >= axis_y.abs() {
                if !params.extend_start {
                    if axis_x >= 0.0 {
                        rx_min = rx_min.max(gx0);
                    } else {
                        rx_max = rx_max.min(gx0);
                    }
                }
                if !params.extend_end {
                    if axis_x >= 0.0 {
                        rx_max = rx_max.min(gx1);
                    } else {
                        rx_min = rx_min.max(gx1);
                    }
                }
            } else {
                if !params.extend_start {
                    if axis_y >= 0.0 {
                        ry_min = ry_min.max(gy0);
                    } else {
                        ry_max = ry_max.min(gy0);
                    }
                }
                if !params.extend_end {
                    if axis_y >= 0.0 {
                        ry_max = ry_max.min(gy1);
                    } else {
                        ry_min = ry_min.max(gy1);
                    }
                }
            }
            if rx_max <= rx_min || ry_max <= ry_min {
                return;
            }
        }

        // Compute gradient axis in shading space.
        let ax = params.x1 - params.x0;
        let ay = params.y1 - params.y0;
        let axis_sq = ax * ax + ay * ay;
        if axis_sq < 1e-20 {
            return;
        }

        // Size the LUT to the gradient's pixel span so each entry covers ≤1 pixel.
        // This ensures nearest-neighbor lookup produces pixel-perfect sharp edges
        // at stitching function discontinuities without banding in smooth gradients.
        let pixel_dx = (dx1 - dx0) * scale_x as f64;
        let pixel_dy = (dy1 - dy0) * scale_y as f64;
        let pixel_axis_len = (pixel_dx * pixel_dx + pixel_dy * pixel_dy).sqrt();
        // Not `.clamp()`: the lower bound is data-driven, and a PDF with more
        // than 16384 colour stops would make it exceed the upper bound, which
        // `clamp` panics on. The max/min chain saturates instead.
        #[expect(clippy::manual_clamp)]
        let lut_size = (pixel_axis_len as usize)
            .max(params.color_stops.len())
            .max(256)
            .min(16384);
        let lut = build_gradient_lut(&params.color_stops, lut_size, transfer);

        let Some(inv) = params.ctm.invert() else {
            return;
        };
        let inv_sx = 1.0 / scale_x as f64;
        let inv_sy = 1.0 / scale_y as f64;
        let dev_origin_x = vp_x as f64;
        let dev_origin_y = vp_y as f64;

        // Shading-space coords as linear function of pixel coords:
        //   sx = sx_base + dsx_dx * px + dsx_dy * py
        //   sy = sy_base + dsy_dx * px + dsy_dy * py
        let sx_base = inv.a * dev_origin_x + inv.c * dev_origin_y + inv.tx;
        let sy_base = inv.b * dev_origin_x + inv.d * dev_origin_y + inv.ty;
        let dsx_dx = inv.a * inv_sx;
        let dsx_dy = inv.c * inv_sy;
        let dsy_dx = inv.b * inv_sx;
        let dsy_dy = inv.d * inv_sy;

        // t = dot(P_shading - P0, axis) / dot(axis, axis)
        let inv_axis_sq = 1.0 / axis_sq;
        let t_origin = ((sx_base - params.x0) * ax + (sy_base - params.y0) * ay) * inv_axis_sq;
        let dt_dx = (dsx_dx * ax + dsy_dx * ay) * inv_axis_sq;
        let dt_dy = (dsx_dy * ax + dsy_dy * ay) * inv_axis_sq;

        // Per-pixel rotated BBox clipping: reuse inverse CTM to map each pixel
        // back to shading space and check against the original BBox.
        let bbox_pixel_clip = if bbox_is_rotated {
            let bbox = params.bbox.as_ref().unwrap();
            let (bx0, bx1) = (bbox[0].min(bbox[2]), bbox[0].max(bbox[2]));
            let (by0, by1) = (bbox[1].min(bbox[3]), bbox[1].max(bbox[3]));
            Some((
                dsx_dx, dsx_dy, sx_base, dsy_dx, dsy_dy, sy_base, bx0, by0, bx1, by1,
            ))
        } else {
            None
        };

        let ix_min = rx_min.floor() as u32;
        let ix_max = rx_max.ceil().min(pw as f32) as u32;
        let iy_min = ry_min.floor() as u32;
        let iy_max = ry_max.ceil().min(ph as f32) as u32;

        let stride = pw as usize * 4;
        let data = pixmap.data_mut();
        let mask_data = clip_mask.map(|m| m.data());
        let alpha = (params.alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u16;

        for py in iy_min..iy_max {
            let t_row = t_origin + dt_dy * py as f64;
            let row_offset = py as usize * stride;

            // Precompute row-base values for rotated BBox check
            let (ux_row, uy_row) =
                if let Some((_, dux_dy, ux_base, _, duy_dy, uy_base, ..)) = &bbox_pixel_clip {
                    (ux_base + dux_dy * py as f64, uy_base + duy_dy * py as f64)
                } else {
                    (0.0, 0.0)
                };

            // Only the stretch of the row the clip lets through.
            let (row_min, row_max) = match mask_data {
                Some(md) => match mask_row_span(md, pw as usize, py, ix_min, ix_max) {
                    Some(span) => span,
                    None => continue,
                },
                None => (ix_min, ix_max),
            };

            for px in row_min..row_max {
                let cov = clip_coverage(mask_data, py as usize * pw as usize + px as usize);
                if cov == 0 {
                    continue;
                }

                // Per-pixel rotated BBox clip
                if let Some((dux_dx, _, _, duy_dx, _, _, bx0, by0, bx1, by1)) = &bbox_pixel_clip {
                    let ux = ux_row + dux_dx * px as f64;
                    let uy = uy_row + duy_dx * px as f64;
                    if ux < *bx0 || ux > *bx1 || uy < *by0 || uy > *by1 {
                        continue;
                    }
                }

                let t = t_row + dt_dx * px as f64;
                let t_clamped = t.clamp(0.0, 1.0);
                let idx = (t_clamped * (lut_size - 1) as f64 + 0.5) as usize;
                let [r, g, b, _] = lut[idx.min(lut_size - 1)];

                let offset = row_offset + px as usize * 4;
                // The shading's opacity, less what the clip keeps back.
                let a = if cov == 255 {
                    alpha
                } else {
                    (alpha * u16::from(cov) + 127) / 255
                };
                if a >= 255 {
                    data[offset] = r;
                    data[offset + 1] = g;
                    data[offset + 2] = b;
                    data[offset + 3] = 255;
                } else {
                    // Alpha blend: premultiply and composite over existing pixel
                    let inv_a = 255 - a;
                    data[offset] = ((r as u16 * a + data[offset] as u16 * inv_a + 127) / 255) as u8;
                    data[offset + 1] =
                        ((g as u16 * a + data[offset + 1] as u16 * inv_a + 127) / 255) as u8;
                    data[offset + 2] =
                        ((b as u16 * a + data[offset + 2] as u16 * inv_a + 127) / 255) as u8;
                    data[offset + 3] = ((a + data[offset + 3] as u16 * inv_a / 255).min(255)) as u8;
                }
            }
        }
    }

    // Update CMYK tracking buffer for axial shading
    if let Some(buf) = cmyk_buf {
        let pw = pixmap.width();
        let inv_sx = 1.0 / scale_x as f64;
        let inv_sy = 1.0 / scale_y as f64;
        let axis_x = params.x1 - params.x0;
        let axis_y = params.y1 - params.y0;
        let axis_len_sq = axis_x * axis_x + axis_y * axis_y;
        let Some(inv_ctm) = params.ctm.invert() else {
            return;
        };

        let iy_min = ry_min.floor() as u32;
        let iy_max = ry_max.ceil().min(pixmap.height() as f32) as u32;
        let ix_min = rx_min.floor() as u32;
        let ix_max = rx_max.ceil().min(pw as f32) as u32;

        for py in iy_min..iy_max {
            let dev_y = py as f64 * inv_sy + vp_y as f64;
            // Only the stretch of the row the clip lets through.
            let (row_min, row_max) = match clip_mask {
                Some(mask) => match mask_row_span(mask.data(), pw as usize, py, ix_min, ix_max) {
                    Some(span) => span,
                    None => continue,
                },
                None => (ix_min, ix_max),
            };
            for px in row_min..row_max {
                let dev_x = px as f64 * inv_sx + vp_x as f64;
                let (ux, uy) = inv_ctm.transform_point(dev_x, dev_y);
                let t = if axis_len_sq > 1e-10 {
                    ((ux - params.x0) * axis_x + (uy - params.y0) * axis_y) / axis_len_sq
                } else {
                    0.0
                };
                if t < 0.0 && !params.extend_start {
                    continue;
                }
                if t > 1.0 && !params.extend_end {
                    continue;
                }
                let clamped = t.clamp(0.0, 1.0);

                let cov = clip_coverage(
                    clip_mask.map(|m| m.data()),
                    py as usize * pw as usize + px as usize,
                );
                if cov == 0 {
                    continue;
                }

                let color = interpolate_color_stops(&params.color_stops, clamped);
                let cmyk = interpolate_cmyk_from_stops(
                    &params.color_stops,
                    &params.color_space,
                    clamped,
                    &color,
                    icc,
                );
                let ci = (py as usize * pw as usize + px as usize) * 4;
                if ci + 3 < buf.len() {
                    if params.spot_tint_blend && params.overprint {
                        // Per PDF spec 11.7.4.5 a Separation/DeviceN gradient
                        // only affects the device colorants identified by its
                        // color space: plates for NAMED PROCESS colorants are
                        // REPLACED with the gradient's CMYK value at this
                        // pixel, plates not tied to a named process colorant
                        // are PRESERVED.  The LUT-painted pixmap already
                        // carries the spot's full ICC-converted color, so:
                        //
                        // Gated on `overprint` because the LUT pass for
                        // non-overprint shadings carries the author-intended
                        // blend mode (e.g. 2265.pdf draws each circle wedge
                        // twice — Normal then Multiply — and the multiplied
                        // pixmap is the wedge's final color).  Recomposing
                        // here would overwrite the multiply-darkened result
                        // with a single ICC sample of the source CMYK.
                        //   * Where the CMYK buffer is empty (fresh paper),
                        //     leave the pixmap alone — re-running CMYK→RGB
                        //     here would round-trip through the system
                        //     profile and produce a perceptibly different
                        //     gradient curve (the snowman shading regression
                        //     guarded against in the original recompose
                        //     branch).  Just record the named-process
                        //     contribution to the buffer for later overprint
                        //     tracking.
                        //   * Where the CMYK buffer has prior values (a
                        //     CMYK fill underneath, e.g. a `1 0 1 0.5 k`
                        //     checkmark under the strip), the LUT-paint had
                        //     wiped that underlying paint from the pixmap.
                        //     Recompose the pixmap from the merged CMYK
                        //     (REPLACE named, preserve non-named) to restore
                        //     the checkmark with the gradient's named-plate
                        //     contribution layered on top.
                        let cur_c = buf[ci] as f64;
                        let cur_m = buf[ci + 1] as f64;
                        let cur_y = buf[ci + 2] as f64;
                        let cur_k = buf[ci + 3] as f64;
                        let cur_is_zero =
                            cur_c == 0.0 && cur_m == 0.0 && cur_y == 0.0 && cur_k == 0.0;
                        let named = params.painted_channels;
                        if cur_is_zero {
                            if named & stet_graphics::device::CMYK_C != 0 {
                                buf[ci] = cmyk.0 as f32;
                            }
                            if named & stet_graphics::device::CMYK_M != 0 {
                                buf[ci + 1] = cmyk.1 as f32;
                            }
                            if named & stet_graphics::device::CMYK_Y != 0 {
                                buf[ci + 2] = cmyk.2 as f32;
                            }
                            if named & stet_graphics::device::CMYK_K != 0 {
                                buf[ci + 3] = cmyk.3 as f32;
                            }
                        } else {
                            let new_c = if named & stet_graphics::device::CMYK_C != 0 {
                                cmyk.0
                            } else {
                                cur_c
                            };
                            let new_m = if named & stet_graphics::device::CMYK_M != 0 {
                                cmyk.1
                            } else {
                                cur_m
                            };
                            let new_y = if named & stet_graphics::device::CMYK_Y != 0 {
                                cmyk.2
                            } else {
                                cur_y
                            };
                            let new_k = if named & stet_graphics::device::CMYK_K != 0 {
                                cmyk.3
                            } else {
                                cur_k
                            };
                            buf[ci] = new_c as f32;
                            buf[ci + 1] = new_m as f32;
                            buf[ci + 2] = new_y as f32;
                            buf[ci + 3] = new_k as f32;
                            let (rv, gv, bv) = if let Some(icc_cache) = icc {
                                icc_cache
                                    .convert_cmyk_readonly_with_intent(
                                        new_c, new_m, new_y, new_k, intent,
                                    )
                                    .unwrap_or_else(|| cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k))
                            } else {
                                cmyk_to_rgb_plrm(new_c, new_m, new_y, new_k)
                            };
                            let (rv, gv, bv) = transfer_rgb(transfer, (rv, gv, bv));
                            let stride = pixmap.data().len() / pixmap.height() as usize;
                            let offset = py as usize * stride + px as usize * 4;
                            let data = pixmap.data_mut();
                            data[offset] = (rv * 255.0).round().clamp(0.0, 255.0) as u8;
                            data[offset + 1] = (gv * 255.0).round().clamp(0.0, 255.0) as u8;
                            data[offset + 2] = (bv * 255.0).round().clamp(0.0, 255.0) as u8;
                            if cov != 255 {
                                let was = edge_pixels.before(data, offset);
                                settle_covered(&mut data[offset..offset + 3], was, cov);
                            }
                        }
                    } else if params.overprint
                        && params.painted_channels != stet_graphics::device::CMYK_ALL
                    {
                        if params.painted_channels & stet_graphics::device::CMYK_C != 0 {
                            buf[ci] = cmyk.0 as f32;
                        }
                        if params.painted_channels & stet_graphics::device::CMYK_M != 0 {
                            buf[ci + 1] = cmyk.1 as f32;
                        }
                        if params.painted_channels & stet_graphics::device::CMYK_Y != 0 {
                            buf[ci + 2] = cmyk.2 as f32;
                        }
                        if params.painted_channels & stet_graphics::device::CMYK_K != 0 {
                            buf[ci + 3] = cmyk.3 as f32;
                        }
                        // Recomposite RGB from merged CMYK via ICC
                        let c = buf[ci] as f64;
                        let m = buf[ci + 1] as f64;
                        let y = buf[ci + 2] as f64;
                        let k = buf[ci + 3] as f64;
                        let (rv, gv, bv) = if let Some(icc_cache) = icc {
                            icc_cache
                                .convert_cmyk_readonly_with_intent(c, m, y, k, intent)
                                .unwrap_or_else(|| cmyk_to_rgb_plrm(c, m, y, k))
                        } else {
                            cmyk_to_rgb_plrm(c, m, y, k)
                        };
                        let (rv, gv, bv) = transfer_rgb(transfer, (rv, gv, bv));
                        let stride = pixmap.data().len() / pixmap.height() as usize;
                        let offset = py as usize * stride + px as usize * 4;
                        let data = pixmap.data_mut();
                        data[offset] = (rv * 255.0).round().clamp(0.0, 255.0) as u8;
                        data[offset + 1] = (gv * 255.0).round().clamp(0.0, 255.0) as u8;
                        data[offset + 2] = (bv * 255.0).round().clamp(0.0, 255.0) as u8;
                        if cov != 255 {
                            let was = edge_pixels.before(data, offset);
                            settle_covered(&mut data[offset..offset + 3], was, cov);
                        }
                    } else {
                        // Non-overprint axial shading: write the source CMYK
                        // to the buffer for any consumer that needs it (e.g.
                        // overprint sibling tracking) but leave the pixmap
                        // alone — `build_gradient_lut` already painted the
                        // pixel with linearly-interpolated source RGB, and
                        // round-tripping CMYK→RGB through the ICC profile
                        // produces a different gradient curve (linear in
                        // CMYK rather than linear in RGB) that diverges
                        // visibly from the LUT result. The CMYK buffer is
                        // only consumed by `composite_non_isolated_cmyk`,
                        // which excludes shading-containing groups via
                        // `group_content_is_native_cmyk`, so the
                        // buffer/pixmap mismatch never reaches a consumer
                        // that would notice. Reintroducing the round-trip
                        // here was the 3000_9 / 3000_10 snowman shading
                        // regression in the silly-weaving-bird plan.
                        buf[ci] = cmyk.0 as f32;
                        buf[ci + 1] = cmyk.1 as f32;
                        buf[ci + 2] = cmyk.2 as f32;
                        buf[ci + 3] = cmyk.3 as f32;
                    }
                }
            }
        }
    }
}

/// Render a radial gradient shading.
#[expect(clippy::too_many_arguments)]
fn render_radial_shading(
    pixmap: &mut Pixmap,
    params: &RadialShadingParams,
    vp_x: f32,
    vp_y: f32,
    scale_x: f32,
    scale_y: f32,
    clip_mask: Option<&Mask>,
    _no_aa: bool,
    mut cmyk_buf: Option<&mut [f32]>,
    icc: Option<&IccCache>,
    transfer: Option<&TransferState>,
) {
    // Spot-tint and overprint re-conversions use the shading's intent.
    let intent = stet_graphics::icc::intent_from_byte(params.rendering_intent);
    let pw = pixmap.width();
    let ph = pixmap.height();
    if params.color_stops.is_empty() || pw == 0 || ph == 0 {
        return;
    }

    let Some(inv_ctm) = params.ctm.invert() else {
        return;
    };

    let (px_min, py_min, px_max, py_max) = if let Some(bbox) = &params.bbox {
        let corners = [
            params.ctm.transform_point(bbox[0], bbox[1]),
            params.ctm.transform_point(bbox[2], bbox[1]),
            params.ctm.transform_point(bbox[0], bbox[3]),
            params.ctm.transform_point(bbox[2], bbox[3]),
        ];
        let x_min = corners
            .iter()
            .map(|c| c.0 as f32)
            .fold(f32::INFINITY, f32::min);
        let y_min = corners
            .iter()
            .map(|c| c.1 as f32)
            .fold(f32::INFINITY, f32::min);
        let x_max = corners
            .iter()
            .map(|c| c.0 as f32)
            .fold(f32::NEG_INFINITY, f32::max);
        let y_max = corners
            .iter()
            .map(|c| c.1 as f32)
            .fold(f32::NEG_INFINITY, f32::max);
        (
            ((x_min - vp_x) * scale_x).max(0.0) as u32,
            ((y_min - vp_y) * scale_y).max(0.0) as u32,
            (((x_max - vp_x) * scale_x).ceil() as u32).min(pw),
            (((y_max - vp_y) * scale_y).ceil() as u32).min(ph),
        )
    } else {
        (0, 0, pw, ph)
    };

    let inv_sx = 1.0 / scale_x as f64;
    let inv_sy = 1.0 / scale_y as f64;

    // Rotated BBox: check per-pixel user-space containment
    let rotated_bbox = if let Some(bbox) = &params.bbox {
        if params.ctm.b.abs() > 1e-10 || params.ctm.c.abs() > 1e-10 {
            let (bx0, bx1) = (bbox[0].min(bbox[2]), bbox[0].max(bbox[2]));
            let (by0, by1) = (bbox[1].min(bbox[3]), bbox[1].max(bbox[3]));
            Some((bx0, by0, bx1, by1))
        } else {
            None
        }
    } else {
        None
    };

    let data = pixmap.data_mut();
    let stride = pw as usize * 4;
    let mut stop_finder = StopFinder::new(&params.color_stops);
    let row_solver = RadialRow::new(params, &inv_ctm, rotated_bbox, inv_sx, vp_x as f64);
    let mut row_t = vec![0.0f64; px_max.saturating_sub(px_min) as usize];

    for py in py_min..py_max {
        let dev_y = py as f64 * inv_sy + vp_y as f64;
        // Only the stretch of the row the clip lets through, and within it
        // only the pixels it lets through.
        let (row_min, row_max) = match clip_mask {
            Some(mask) => match mask_row_span(mask.data(), pw as usize, py, px_min, px_max) {
                Some(span) => span,
                None => continue,
            },
            None => (px_min, px_max),
        };
        // The gradient is solved for the whole stretch at once, several
        // pixels to an instruction, before any of it is painted.
        let row_t = &mut row_t[..(row_max - row_min) as usize];
        row_solver.solve(row_t, row_min, dev_y);
        for (px, &t) in (row_min..row_max).zip(row_t.iter()) {
            let cov = clip_coverage(
                clip_mask.map(|m| m.data()),
                py as usize * pw as usize + px as usize,
            );
            if cov == 0 {
                continue;
            }
            // Not a number where the gradient paints nothing.
            if !t.is_nan() {
                let clamped = t.clamp(0.0, 1.0);
                let color = stop_finder.color(clamped);

                // Decide whether this pixel should use the multiplicative
                // ink-stacking blend to preserve a spot backdrop. We mirror
                // the rule in `render_overprint_fill`: overprint + subset
                // painted channels + buffer effectively empty at this pixel
                // means the pixmap carries a non-CMYK contribution (or the
                // pixel is fresh), so per-channel ink-stacking gives the
                // correct result whether the backdrop was spot-painted or
                // plain.
                // The CMYK is for the CMYK buffer and for inks stacked on
                // what it holds; with no buffer nothing reads it, and for a
                // gradient that is not CMYK it costs a conversion through
                // the profile for every pixel.
                let cmyk = if cmyk_buf.is_some() {
                    interpolate_cmyk_from_stops(
                        &params.color_stops,
                        &params.color_space,
                        clamped,
                        &color,
                        icc,
                    )
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };
                let ci = (py as usize * pw as usize + px as usize) * 4;
                let buffer_clean = if let Some(ref buf) = cmyk_buf {
                    if ci + 3 < buf.len() {
                        buf[ci] == 0.0
                            && buf[ci + 1] == 0.0
                            && buf[ci + 2] == 0.0
                            && buf[ci + 3] == 0.0
                    } else {
                        false
                    }
                } else {
                    false
                };
                let offset_for_check = py as usize * stride + px as usize * 4;
                let pixmap_has_colour = data[offset_for_check + 3] > 0
                    && (data[offset_for_check] < 250
                        || data[offset_for_check + 1] < 250
                        || data[offset_for_check + 2] < 250);
                let use_multiplicative = params.overprint
                    && params.painted_channels != stet_graphics::device::CMYK_ALL
                    && buffer_clean
                    && pixmap_has_colour;

                // Write CMYK buffer at non-clipped pixels
                if let Some(ref mut buf) = cmyk_buf
                    && ci + 3 < buf.len()
                {
                    if params.overprint
                        && params.painted_channels != stet_graphics::device::CMYK_ALL
                    {
                        if params.painted_channels & stet_graphics::device::CMYK_C != 0 {
                            buf[ci] = cmyk.0 as f32;
                        }
                        if params.painted_channels & stet_graphics::device::CMYK_M != 0 {
                            buf[ci + 1] = cmyk.1 as f32;
                        }
                        if params.painted_channels & stet_graphics::device::CMYK_Y != 0 {
                            buf[ci + 2] = cmyk.2 as f32;
                        }
                        if params.painted_channels & stet_graphics::device::CMYK_K != 0 {
                            buf[ci + 3] = cmyk.3 as f32;
                        }
                    } else {
                        buf[ci] = cmyk.0 as f32;
                        buf[ci + 1] = cmyk.1 as f32;
                        buf[ci + 2] = cmyk.2 as f32;
                        buf[ci + 3] = cmyk.3 as f32;
                    }
                }

                let offset = py as usize * stride + px as usize * 4;
                // Each pixel is painted once; one the clip covers in part is
                // then blended with what it held.
                let was = [
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ];
                if use_multiplicative {
                    // Ink-stack the per-stop CMYK onto the pixmap RGB. Only
                    // channels named by painted_channels contribute; others
                    // leave the pixmap untouched, so a spot-painted backdrop
                    // survives with just the named inks darkening it.
                    let bg_r = data[offset] as f64 / 255.0;
                    let bg_g = data[offset + 1] as f64 / 255.0;
                    let bg_b = data[offset + 2] as f64 / 255.0;
                    let over_r = if params.painted_channels & stet_graphics::device::CMYK_C != 0 {
                        1.0 - cmyk.0
                    } else {
                        1.0
                    };
                    let over_g = if params.painted_channels & stet_graphics::device::CMYK_M != 0 {
                        1.0 - cmyk.1
                    } else {
                        1.0
                    };
                    let over_b = if params.painted_channels & stet_graphics::device::CMYK_Y != 0 {
                        1.0 - cmyk.2
                    } else {
                        1.0
                    };
                    let k_fac = if params.painted_channels & stet_graphics::device::CMYK_K != 0 {
                        1.0 - cmyk.3
                    } else {
                        1.0
                    };
                    data[offset] = ((bg_r * over_r * k_fac).clamp(0.0, 1.0) * 255.0).round() as u8;
                    data[offset + 1] =
                        ((bg_g * over_g * k_fac).clamp(0.0, 1.0) * 255.0).round() as u8;
                    data[offset + 2] =
                        ((bg_b * over_b * k_fac).clamp(0.0, 1.0) * 255.0).round() as u8;
                    data[offset + 3] = 255;
                } else {
                    let (cr, cg, cb) = transfer_rgb(transfer, (color.r, color.g, color.b));
                    data[offset] = unit_to_byte(cr);
                    data[offset + 1] = unit_to_byte(cg);
                    data[offset + 2] = unit_to_byte(cb);
                    data[offset + 3] = 255;

                    // Recomposite RGB from the CMYK buffer via ICC only for
                    // overprint DeviceCMYK shadings on a CMYK-only backdrop,
                    // where the per-channel merge in the buffer means the
                    // displayed pixel must reflect the merged CMYK rather
                    // than the source's RGB. For non-overprint shadings the
                    // LUT-rendered pixmap (above) is already correct, and
                    // round-tripping CMYK→RGB through the ICC profile
                    // produces a different gradient curve (linear in CMYK
                    // rather than linear in RGB) — that drift was the
                    // 3000_9 / 3000_10 snowman shading regression. The CMYK
                    // buffer is only consumed by `composite_non_isolated_cmyk`,
                    // which excludes shading-containing groups via
                    // `group_content_is_native_cmyk`, so the buffer/pixmap
                    // mismatch never reaches a consumer that would notice.
                    if params.overprint
                        && params.painted_channels != stet_graphics::device::CMYK_ALL
                        && matches!(
                            params.color_space,
                            ShadingColorSpace::DeviceCMYK
                                | ShadingColorSpace::Separation { .. }
                                | ShadingColorSpace::DeviceN { .. }
                        )
                        && let Some(ref mut buf) = cmyk_buf
                        && ci + 3 < buf.len()
                        && let Some(icc_cache) = icc
                    {
                        let c = buf[ci] as f64;
                        let m = buf[ci + 1] as f64;
                        let y = buf[ci + 2] as f64;
                        let k = buf[ci + 3] as f64;
                        if let Some((r, g, b)) =
                            icc_cache.convert_cmyk_readonly_with_intent(c, m, y, k, intent)
                        {
                            let (r, g, b) = transfer_rgb(transfer, (r, g, b));
                            data[offset] = (r * 255.0).round().clamp(0.0, 255.0) as u8;
                            data[offset + 1] = (g * 255.0).round().clamp(0.0, 255.0) as u8;
                            data[offset + 2] = (b * 255.0).round().clamp(0.0, 255.0) as u8;
                        }
                    }
                }
                settle_covered(&mut data[offset..offset + 4], was, cov);
            }
        }
    }
}
/// Solves a radial gradient for a row of pixels at a time.
///
/// The answers are those of [`Matrix::transform_point`] and
/// [`solve_radial_t`] taken a pixel at a time, to the last bit, with "paints
/// nothing here" written as not-a-number. Done for a row, with nothing in
/// the loop to branch on, the compiler works several pixels to an
/// instruction; a pixel at a time, the square root and four divisions of
/// each were most of what a page of radial gradients cost.
struct RadialRow {
    inv_ctm: Matrix,
    /// The shading's box in its own space, when the page turns it so that
    /// its sides are not rows and columns of pixels.
    bbox: Option<(f64, f64, f64, f64)>,
    inv_sx: f64,
    vp_x: f64,
    x0: f64,
    y0: f64,
    r0: f64,
    x1: f64,
    y1: f64,
    r1: f64,
    extend_start: bool,
    extend_end: bool,
}

impl RadialRow {
    fn new(
        params: &RadialShadingParams,
        inv_ctm: &Matrix,
        bbox: Option<(f64, f64, f64, f64)>,
        inv_sx: f64,
        vp_x: f64,
    ) -> Self {
        RadialRow {
            inv_ctm: *inv_ctm,
            bbox,
            inv_sx,
            vp_x,
            x0: params.x0,
            y0: params.y0,
            r0: params.r0,
            x1: params.x1,
            y1: params.y1,
            r1: params.r1,
            extend_start: params.extend_start,
            extend_end: params.extend_end,
        }
    }

    /// Fill `out` with the gradient's parameter at pixels `px0..` of the
    /// row at `dev_y`.
    fn solve(&self, out: &mut [f64], px0: u32, dev_y: f64) {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: the processor has just said it has AVX2.
            unsafe { self.solve_avx2(out, px0, dev_y) };
            return;
        }
        self.solve_row(out, px0, dev_y);
    }

    /// [`solve_row`](Self::solve_row) compiled for four pixels to an
    /// instruction. The arithmetic is the same and so are the answers.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn solve_avx2(&self, out: &mut [f64], px0: u32, dev_y: f64) {
        self.solve_row(out, px0, dev_y);
    }

    #[inline(always)]
    fn solve_row(&self, out: &mut [f64], px0: u32, dev_y: f64) {
        let (x0, y0, r0) = (self.x0, self.y0, self.r0);
        let cdx = self.x1 - x0;
        let cdy = self.y1 - y0;
        let dr = self.r1 - r0;
        let a = cdx * cdx + cdy * cdy - dr * dr;
        let m = &self.inv_ctm;
        // A box that is not there shuts nothing out.
        let (bx0, by0, bx1, by1) = self.bbox.unwrap_or((
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::INFINITY,
        ));

        if a.abs() < 1e-10 {
            // The two circles grow as fast as they move apart, and the
            // equation is not a quadratic. Rare; a pixel at a time.
            for (i, t) in out.iter_mut().enumerate() {
                let dev_x = (px0 + i as u32) as f64 * self.inv_sx + self.vp_x;
                let (ux, uy) = m.transform_point(dev_x, dev_y);
                let outside = ux < bx0 || ux > bx1 || uy < by0 || uy > by1;
                *t = match solve_radial_t(
                    ux,
                    uy,
                    x0,
                    y0,
                    r0,
                    self.x1,
                    self.y1,
                    self.r1,
                    self.extend_start,
                    self.extend_end,
                ) {
                    Some(t) if !outside => t,
                    _ => f64::NAN,
                };
            }
            return;
        }

        let (extend_start, extend_end) = (self.extend_start, self.extend_end);
        let two_a = 2.0 * a;
        let r0_dr = r0 * dr;
        let r0_r0 = r0 * r0;
        for (i, t) in out.iter_mut().enumerate() {
            let dev_x = (px0 + i as u32) as f64 * self.inv_sx + self.vp_x;
            let ux = round_half_away(m.a * dev_x + m.c * dev_y + m.tx, 1e10) / 1e10;
            let uy = round_half_away(m.b * dev_x + m.d * dev_y + m.ty, 1e10) / 1e10;
            let outside = (ux < bx0) | (ux > bx1) | (uy < by0) | (uy > by1);

            let dpx = ux - x0;
            let dpy = uy - y0;
            let b = -2.0 * (dpx * cdx + dpy * cdy + r0_dr);
            let c = dpx * dpx + dpy * dpy - r0_r0;
            let discriminant = b * b - 4.0 * a * c;
            let sqrt_d = discriminant.sqrt();
            let t1 = (-b + sqrt_d) / two_a;
            let t2 = (-b - sqrt_d) / two_a;
            // A root counts where the circle it names has a radius and the
            // gradient reaches that far.
            let counts = |t: f64| {
                (r0 + t * dr >= 0.0)
                    & ((0.0..=1.0).contains(&t)
                        | ((t < 0.0) & extend_start)
                        | ((t > 1.0) & extend_end))
            };
            let (one, two) = (counts(t1), counts(t2));
            let larger = t1.max(t2);
            let root = if one & two {
                larger
            } else if one {
                t1
            } else if two {
                t2
            } else {
                f64::NAN
            };
            *t = if (discriminant < 0.0) | outside {
                f64::NAN
            } else {
                root
            };
        }
    }
}

/// `(v * scale).round()` as [`f64::round`] gives it, halves away from zero,
/// in arithmetic a compiler can do several numbers at a time. `round` on its
/// own is a call into the maths library on processors with no instruction
/// for it, and a call is what stops a loop being worked in lanes.
#[inline(always)]
fn round_half_away(v: f64, scale: f64) -> f64 {
    // Above this every number is whole already. Below it, adding and taking
    // away this much leaves the nearest whole number, a half going to the
    // even one; the half that went down is put up again.
    const WHOLE: f64 = 4503599627370496.0; // 2^52
    let v = v * scale;
    let size = v.abs();
    let nearest = (size + WHOLE) - WHOLE;
    let rounded = if size - nearest == 0.5 {
        nearest + 1.0
    } else {
        nearest
    };
    let rounded = if size < WHOLE { rounded } else { size };
    rounded.copysign(v)
}

/// Solve for the parameter t of a two-circle radial gradient at point (px, py).
///
/// Returns the largest root of the circle equation that falls within the valid
/// domain and has R(t) >= 0. The valid domain is [0,1], extended by extend flags.
#[expect(clippy::too_many_arguments)]
fn solve_radial_t(
    px: f64,
    py: f64,
    x0: f64,
    y0: f64,
    r0: f64,
    x1: f64,
    y1: f64,
    r1: f64,
    extend_start: bool,
    extend_end: bool,
) -> Option<f64> {
    // Parametric: C(t) = (1-t)*C0 + t*C1, R(t) = (1-t)*r0 + t*r1
    // Solve: (px - Cx(t))^2 + (py - Cy(t))^2 = R(t)^2
    let cdx = x1 - x0;
    let cdy = y1 - y0;
    let dr = r1 - r0;

    let a = cdx * cdx + cdy * cdy - dr * dr;
    let dpx = px - x0;
    let dpy = py - y0;
    let b = -2.0 * (dpx * cdx + dpy * cdy + r0 * dr);
    let c = dpx * dpx + dpy * dpy - r0 * r0;

    // Helper: check if a root is in the valid domain
    let in_domain = |t: f64| -> bool {
        (0.0..=1.0).contains(&t) || (t < 0.0 && extend_start) || (t > 1.0 && extend_end)
    };

    if a.abs() < 1e-10 {
        // Linear case
        if b.abs() < 1e-10 {
            return None;
        }
        let t = -c / b;
        let radius = r0 + t * dr;
        if radius >= 0.0 && in_domain(t) {
            return Some(t);
        }
        return None;
    }

    let discriminant = b * b - 4.0 * a * c;
    if discriminant < 0.0 {
        return None;
    }
    let sqrt_d = discriminant.sqrt();
    let t1 = (-b + sqrt_d) / (2.0 * a);
    let t2 = (-b - sqrt_d) / (2.0 * a);

    // Pick the largest root that is in the valid domain and has R(t) >= 0
    let mut best: Option<f64> = None;
    for t in [t1, t2] {
        let radius = r0 + t * dr;
        if radius >= 0.0 && in_domain(t) {
            best = Some(match best {
                Some(prev) => prev.max(t),
                None => t,
            });
        }
    }
    best
}

/// Render a Gouraud-shaded triangle mesh.
#[expect(clippy::too_many_arguments)]
fn render_mesh_shading(
    pixmap: &mut Pixmap,
    params: &MeshShadingParams,
    vp_x: f32,
    vp_y: f32,
    scale_x: f32,
    scale_y: f32,
    clip_mask: Option<&Mask>,
    enclosing: Option<EnclosingClip<'_>>,
    cmyk_buf: Option<&mut [f32]>,
    icc: Option<&IccCache>,
    transfer: Option<&TransferState>,
    places: Option<&PatchPlaces>,
    shape: Option<&MeshShape>,
    crowd: Option<MeshCrowdView<'_>>,
) {
    let pw = pixmap.width() as usize;
    let ph = pixmap.height() as usize;
    if pw == 0 || ph == 0 {
        return;
    }
    let data = pixmap.data_mut();
    let stride = pw * 4;

    let lut = params.color_lut.as_deref();
    let clip_data = clip_mask.map(|m| m.data());

    // A triangle colours the pixels whose centres it holds, and a clip's
    // smooth edge covers pixels whose centres lie outside the shape. Where
    // the mesh ends at such an edge those pixels would be left with
    // coverage and nothing to show through it, and the edge would come out
    // thin and light. So the mesh's colour is carried to the pixels of a
    // clip's edge that lie within `MESH_REACH` of it, each from the
    // nearest point of the nearest triangle. Away from a smooth clip edge
    // the mesh ends where it always did.
    let edge_coverage = |px: usize, py: usize| {
        let own = clip_coverage(clip_data, py * pw + px);
        enclosing.map_or(own, |outer| own.min(outer.coverage(px, py)))
    };
    // Where a triangle's corners fall in the pixmap, and the box of pixels
    // it may paint if it reaches `reach` beyond itself.
    let corners = |tri: &stet_graphics::device::ShadingTriangle| {
        let at = |v: &ShadingVertex| {
            let (dx, dy) = params.ctm.transform_point(v.x, v.y);
            ((dx as f32 - vp_x) * scale_x, (dy as f32 - vp_y) * scale_y)
        };
        [at(&tri.v0), at(&tri.v1), at(&tri.v2)]
    };
    let pixel_box = |[a, b, c]: [(f32, f32); 3], reach: f32| {
        // `as usize` takes a negative to zero, so a triangle a pixel off
        // the top or left still reaches in.
        (
            ((a.0.min(b.0).min(c.0).floor() - reach).max(0.0)) as usize,
            ((a.1.min(b.1).min(c.1).floor() - reach).max(0.0)) as usize,
            ((a.0.max(b.0).max(c.0).ceil() + reach) as usize).min(pw),
            ((a.1.max(b.1).max(c.1).ceil() + reach) as usize).min(ph),
        )
    };
    // The blocks of pixels in which a clip covers some pixel in part,
    // looked into as triangles come to them. A triangle that reaches none
    // is nowhere near a smooth edge and is painted as it always was; most
    // of a mesh is such triangles.
    let mut soft_blocks = (clip_data.is_some() || enclosing.is_some()).then(|| {
        let mut masks = Vec::with_capacity(2);
        masks.extend(clip_data.map(|own| (own, pw, (0, 0))));
        masks.extend(enclosing.map(|outer| (outer.mask, outer.width, (outer.x, outer.y))));
        SoftBlocks::new(pw, ph, masks)
    });
    // Edge pixels a triangle holds, and the nearest triangle to those none
    // has been found to hold.
    let mut held: HashSet<usize, PixelHash> = HashSet::default();
    let mut beyond: HashMap<usize, MeshReach, PixelHash> = HashMap::default();

    // Its own edge is smoothed where no other mesh comes near it; with no
    // table of where meshes crowd, it is hard throughout. The shape it
    // covers is the triangles', unless it was cut from patches and the
    // patches' shape comes with it.
    let cover = crowd.and_then(|crowd| {
        let built;
        let shape = match shape {
            Some(shape) => shape,
            None => {
                let place = |ctm: &Matrix, (x, y): (f64, f64)| {
                    let (dx, dy) = ctm.transform_point(x, y);
                    ((dx as f32 - vp_x) * scale_x, (dy as f32 - vp_y) * scale_y)
                };
                let cull = ShadingCull::new(
                    params.ctm, vp_x, vp_y, scale_x, scale_y, pw as u32, ph as u32, 2.0,
                );
                built = mesh_shape(CrowdMesh::Triangles(params), &place, cull.as_ref(), 1.0)?;
                &built
            }
        };
        MeshCover::of(shape, pw, ph, crowd)
    });

    let mut painter = MeshPainter {
        data,
        cmyk_buf,
        clip_data,
        cover: cover.as_ref(),
        enclosing,
        lut: lut.map(|v| v.as_slice()),
        params,
        icc,
        transfer,
        edge_pixels: ClipEdgePixels::default(),
        pw,
        stride,
    };

    // Every pixel some triangle holds, for finding those between
    // triangles that none does.
    let mut painted = MeshPixels::new(pw, ph);
    // The triangles that come near a pixel of the mesh's own edge.
    let mut near_edge: Vec<usize> = Vec::new();

    // What each pixel shows, while the triangles are those of a patch that
    // folds over itself.
    let mut fold: Option<FoldDepth> = None;
    let mut runs = places.map(|p| p.runs.iter().peekable());

    for (index, tri) in params.triangles.iter().enumerate() {
        if let Some(runs) = runs.as_mut() {
            while runs.next_if(|run| run.triangles.end <= index).is_some() {}
            if let Some(run) = runs.peek()
                && run.triangles.start == index
            {
                fold = run.keys.map(|keys| {
                    let mut bounds = (pw, ph, 0, 0);
                    for tri in &params.triangles[run.triangles.clone()] {
                        let (x0, y0, x1, y1) = pixel_box(corners(tri), 0.0);
                        bounds = (
                            bounds.0.min(x0),
                            bounds.1.min(y0),
                            bounds.2.max(x1),
                            bounds.3.max(y1),
                        );
                    }
                    FoldDepth::new(bounds, keys, index, fold.take())
                });
            }
        }
        let placed = corners(tri);
        if let Some(cover) = cover.as_ref() {
            let [a, b, c] = placed;
            let reach = MESH_REACH as f32;
            let lo = (a.0.min(b.0).min(c.0) - reach, a.1.min(b.1).min(c.1) - reach);
            let hi = (a.0.max(b.0).max(c.0) + reach, a.1.max(b.1).max(c.1) + reach);
            if cover.blocks.reach(lo, hi) {
                near_edge.push(index);
            }
        }
        // The pixels the triangle can hold, and those it may paint.
        let own = pixel_box(placed, 0.0);
        let reached = soft_blocks.as_mut().and_then(|blocks| {
            let reached = pixel_box(placed, 1.0);
            blocks.any_in(reached).then_some(reached)
        });
        let reach = reached.is_some();
        let (min_x, min_y, max_x, max_y) = reached.unwrap_or(own);

        if min_x >= max_x || min_y >= max_y {
            continue;
        }

        // Vertices 1 and 2 are swapped when the triangle has reversed
        // winding (from a CTM with negative determinant, e.g. X- or
        // Y-flip), so barycentric coordinates stay positive for interior
        // points regardless of the CTM orientation.
        let Some(placed) = PlacedTriangle::new(placed) else {
            continue;
        };
        let PlacedTriangle {
            x0,
            y0,
            x1,
            y1,
            x2,
            y2,
            swapped,
            ..
        } = placed;
        let (v1_ref, v2_ref) = if swapped {
            (&tri.v2, &tri.v1)
        } else {
            (&tri.v1, &tri.v2)
        };

        for py in min_y..max_y {
            for px in min_x..max_x {
                // A pixel only the reach brings in is outside the
                // triangle, and of no interest unless on a clip's edge.
                if reach
                    && (px < own.0 || px >= own.2 || py < own.1 || py >= own.3)
                    && matches!(edge_coverage(px, py), 0 | 255)
                {
                    continue;
                }
                let pxf = px as f64 + 0.5;
                let pyf = py as f64 + 0.5;

                let (w0, w1, w2) = placed.weights(pxf, pyf);

                if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                    if !reach || matches!(edge_coverage(px, py), 0 | 255) {
                        continue;
                    }
                    let (weights, distance) =
                        nearest_in_triangle((pxf, pyf), (x0, y0), (x1, y1), (x2, y2));
                    if distance > MESH_REACH * MESH_REACH {
                        continue;
                    }
                    let found = MeshReach {
                        distance,
                        triangle: index,
                        swapped,
                        weights,
                    };
                    beyond
                        .entry(py * pw + px)
                        .and_modify(|nearest| {
                            if found.distance < nearest.distance {
                                *nearest = found;
                            }
                        })
                        .or_insert(found);
                    continue;
                }

                if reach && !matches!(edge_coverage(px, py), 0 | 255) {
                    held.insert(py * pw + px);
                }
                painted.set(px, py);

                let w0c = w0.max(0.0);
                let w1c = w1.max(0.0);
                let w2c = w2.max(0.0);
                let wsum = w0c + w1c + w2c;
                let weights = [w0c / wsum, w1c / wsum, w2c / wsum];
                if let (Some(fold), Some(places)) = (fold.as_mut(), places) {
                    let [k0, k1, k2] = places.keys[fold.keys + index - fold.first];
                    let (k1, k2) = if swapped { (k2, k1) } else { (k1, k2) };
                    let here = (
                        weights[0] * k0.0 + weights[1] * k1.0 + weights[2] * k2.0,
                        weights[0] * k0.1 + weights[1] * k1.1 + weights[2] * k2.1,
                    );
                    if !fold.shows(px, py, here) {
                        continue;
                    }
                }
                painter.paint(px, py, &tri.v0, v1_ref, v2_ref, weights);
            }
        }
    }

    for (at, nearest) in beyond {
        if held.contains(&at) {
            continue;
        }
        let tri = &params.triangles[nearest.triangle];
        let (v1_ref, v2_ref) = if nearest.swapped {
            (&tri.v2, &tri.v1)
        } else {
            (&tri.v1, &tri.v2)
        };
        painter.paint(at % pw, at / pw, &tri.v0, v1_ref, v2_ref, nearest.weights);
        painted.set(at % pw, at / pw);
    }

    // Two triangles that should share an edge do not always: the patches
    // of a gradient mesh are each cut into triangles of their own, and
    // where a long edge of one patch runs beside the short edges of
    // several the two sides are different lines. A pixel whose centre
    // falls in the sliver between is held by no triangle, and what was
    // under the mesh shows through as a speck. Such a pixel has the mesh
    // on opposite sides of it and a triangle within `MESH_GAP` of its
    // centre, and is painted from the nearest.
    //
    // So is a pixel on the mesh's own edge that the mesh covers in part
    // but whose centre no triangle holds; it is painted at that part.
    let gaps = painted.gaps();
    let any_gap = !gaps.is_empty();
    let mut wanted: Vec<(usize, f64)> = gaps.into_iter().map(|at| (at, MESH_GAP)).collect();
    if let Some(cover) = cover.as_ref() {
        wanted.extend(
            cover
                .covered()
                .filter(|&at| !painted.get(at % pw, at / pw))
                .map(|at| (at, MESH_REACH)),
        );
    }
    if wanted.is_empty() {
        return;
    }
    let across = pw.div_ceil(8);
    let mut blocks = vec![false; across * ph.div_ceil(8)];
    let mut nearest: HashMap<usize, (f64, Option<MeshReach>), PixelHash> = HashMap::default();
    for &(at, limit) in &wanted {
        blocks[(at / pw / 8) * across + at % pw / 8] = true;
        nearest.entry(at).or_insert((limit, None));
    }
    // Any triangle may be the nearest to a gap; to a pixel of the edge, only
    // one found near the edge.
    let search: Box<dyn Iterator<Item = usize>> = if any_gap {
        Box::new(0..params.triangles.len())
    } else {
        Box::new(near_edge.into_iter())
    };
    for index in search {
        let tri = &params.triangles[index];
        let placed = corners(tri);
        let (min_x, min_y, max_x, max_y) = pixel_box(placed, 1.0);
        if min_x >= max_x || min_y >= max_y {
            continue;
        }
        let near_a_gap = (min_y / 8..=(max_y - 1) / 8)
            .any(|by| (min_x / 8..=(max_x - 1) / 8).any(|bx| blocks[by * across + bx]));
        if !near_a_gap {
            continue;
        }
        let [a, b, c] = placed.map(|(x, y)| (f64::from(x), f64::from(y)));
        let denom = (b.1 - c.1) * (a.0 - c.0) + (c.0 - b.0) * (a.1 - c.1);
        if denom.abs() < 1e-10 {
            continue;
        }
        let swapped = denom < 0.0;
        let (b, c) = if swapped { (c, b) } else { (b, c) };
        for py in min_y..max_y {
            for px in min_x..max_x {
                let Some((limit, best)) = nearest.get_mut(&(py * pw + px)) else {
                    continue;
                };
                let centre = (px as f64 + 0.5, py as f64 + 0.5);
                let (weights, distance) = nearest_in_triangle(centre, a, b, c);
                if distance <= *limit * *limit && best.is_none_or(|b| distance < b.distance) {
                    *best = Some(MeshReach {
                        distance,
                        triangle: index,
                        swapped,
                        weights,
                    });
                }
            }
        }
    }
    for (at, _) in wanted {
        let Some((_, Some(found))) = nearest.remove(&at) else {
            continue;
        };
        let tri = &params.triangles[found.triangle];
        let (v1_ref, v2_ref) = if found.swapped {
            (&tri.v2, &tri.v1)
        } else {
            (&tri.v1, &tri.v2)
        };
        painter.paint(at % pw, at / pw, &tri.v0, v1_ref, v2_ref, found.weights);
    }
}

/// Where the triangles of a patch mesh lie in their patches.
///
/// Where a patch folds over itself, the spec puts on top the part with the
/// larger v, and of parts with equal v the one with the larger u (ISO
/// 32000-1 §8.7.4.5.7). Painting the triangles in that order is right to
/// within a triangle, and where the two layers lie that close in v the
/// triangles' edges show as teeth. So for a patch that folds, each pixel
/// keeps the place in the patch of what it shows, and a later triangle
/// paints it only from a place that ranks higher.
struct PatchPlaces {
    /// Per triangle of a patch that folds, its corners' places in the
    /// patch, `(u, v)` as [`eval_coons_patch()`] takes them. Its `u` runs
    /// along the data's first side, which is the spec's v, so these rank
    /// as pairs: the first, then the second.
    keys: Vec<[(f64, f64); 3]>,
    /// The patches' triangles, in order.
    runs: Vec<PatchRun>,
}

/// The triangles of one patch.
struct PatchRun {
    triangles: std::ops::Range<usize>,
    /// Where the places of its triangles begin in [`PatchPlaces::keys`],
    /// if the patch folds over itself. One that does not keeps none: no
    /// pixel of it is painted twice.
    keys: Option<usize>,
}

/// What each pixel of a patch that folds over itself shows, as its place
/// in the patch (see [`PatchPlaces`]).
struct FoldDepth {
    /// Where the places of the patch's triangles begin in
    /// [`PatchPlaces::keys`], and the first of its triangles.
    keys: usize,
    first: usize,
    /// The pixels the patch can reach: the first, and one past the last.
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    /// A place a pixel, row after row; NaN where nothing is painted yet.
    places: Vec<(f32, f32)>,
}

impl FoldDepth {
    /// For a patch over the pixels in `bounds`, whose places begin at
    /// `keys` and triangles at `first`, reusing the storage of the patch
    /// before it.
    fn new(
        (x0, y0, x1, y1): (usize, usize, usize, usize),
        keys: usize,
        first: usize,
        before: Option<Self>,
    ) -> Self {
        let (x1, y1) = (x1.max(x0), y1.max(y0));
        let mut places = before.map(|b| b.places).unwrap_or_default();
        places.clear();
        places.resize((x1 - x0) * (y1 - y0), (f32::NAN, f32::NAN));
        FoldDepth {
            keys,
            first,
            x0,
            y0,
            x1,
            y1,
            places,
        }
    }

    /// Whether the pixel at `px`, `py` is to show the place `here`, which
    /// it then keeps: whether it ranks above the place it shows already.
    /// Places are kept as `f32`, so two closer than `TIE` in the first are
    /// taken to be level in it and ranked by the second; a later triangle
    /// wins a tie.
    fn shows(&mut self, px: usize, py: usize, here: (f64, f64)) -> bool {
        const TIE: f64 = 1e-6;
        if px < self.x0 || px >= self.x1 || py < self.y0 || py >= self.y1 {
            return true;
        }
        let at = (py - self.y0) * (self.x1 - self.x0) + (px - self.x0);
        let (u, v) = self.places[at];
        if !u.is_nan() {
            let (u, v) = (f64::from(u), f64::from(v));
            let higher = if (here.0 - u).abs() > TIE {
                here.0 > u
            } else {
                here.1 >= v
            };
            if !higher {
                return false;
            }
        }
        self.places[at] = (here.0 as f32, here.1 as f32);
        true
    }
}

/// How far from the nearest triangle of a mesh, in pixels, the centre of
/// a pixel between triangles may be and still be taken for one the mesh
/// was meant to cover.
const MESH_GAP: f64 = 0.5;

/// Which pixels of a pixmap the triangles of a mesh hold.
struct MeshPixels {
    /// A bit a pixel, a row after a row, each row a whole number of words.
    bits: Vec<u64>,
    /// Words to a row.
    across: usize,
    /// The rows any pixel is set in: the first, and one past the last.
    rows: (usize, usize),
    width: usize,
}

impl MeshPixels {
    fn new(width: usize, height: usize) -> Self {
        let across = width.div_ceil(64);
        MeshPixels {
            bits: vec![0; across * height],
            across,
            rows: (usize::MAX, 0),
            width,
        }
    }

    #[inline]
    fn set(&mut self, px: usize, py: usize) {
        self.bits[py * self.across + px / 64] |= 1 << (px % 64);
        self.rows = (self.rows.0.min(py), self.rows.1.max(py + 1));
    }

    #[inline]
    fn get(&self, px: usize, py: usize) -> bool {
        self.bits[py * self.across + px / 64] & (1 << (px % 64)) != 0
    }

    /// The box the set pixels lie in: the first column and row, and one
    /// past the last. `None` when none is set.
    fn bounds(&self) -> Option<(usize, usize, usize, usize)> {
        let (first, end) = self.rows;
        let (mut x0, mut x1) = (usize::MAX, 0);
        for py in first..end {
            let row = &self.bits[py * self.across..(py + 1) * self.across];
            if let Some(i) = row.iter().position(|&w| w != 0) {
                x0 = x0.min(i * 64 + row[i].trailing_zeros() as usize);
            }
            if let Some(i) = row.iter().rposition(|&w| w != 0) {
                x1 = x1.max(i * 64 + 64 - row[i].leading_zeros() as usize);
            }
        }
        (x0 < x1).then_some((x0, first, x1, end))
    }

    /// Sets the pixels in `within` — first column and row, and one past
    /// the last — whose centres `shape` holds. The first of these pixels
    /// lies at `origin` on the output the shape is placed on.
    fn fill(&mut self, shape: &MeshShape, origin: (i64, i64), within: [usize; 4]) {
        // No further than the shape reaches.
        let Some([left, top, right, bottom]) = shape.bounds() else {
            return;
        };
        let clamp = |v: f32, at: i64, lo: usize, hi: usize| {
            ((v as f64 - at as f64).clamp(lo as f64, hi as f64)) as usize
        };
        let x0 = clamp(left.floor(), origin.0, within[0], within[2]);
        let y0 = clamp(top.floor(), origin.1, within[1], within[3]);
        let x1 = clamp(right.ceil() + 1.0, origin.0, x0, within[2]);
        let y1 = clamp(bottom.ceil() + 1.0, origin.1, y0, within[3]);
        let Some(mut mask) = Mask::new((x1 - x0) as u32, (y1 - y0) as u32) else {
            return;
        };
        shape.fill(
            &mut mask,
            false,
            Transform::from_translate(
                -((origin.0 + x0 as i64) as f32),
                -((origin.1 + y0 as i64) as f32),
            ),
        );
        let w = x1 - x0;
        for (y, row) in mask.data().chunks_exact(w).enumerate() {
            let bits = &mut self.bits[(y0 + y) * self.across..(y0 + y + 1) * self.across];
            // Sets the pixels from `from` to `to` of the row of the mask.
            let mut set = |from: usize, to: usize| {
                let (mut px, end) = (x0 + from, x0 + to);
                while px < end {
                    let (word, bit) = (px / 64, px % 64);
                    let take = (64 - bit).min(end - px);
                    bits[word] |= (u64::MAX >> (64 - take)) << bit;
                    px += take;
                }
            };
            // Eight pixels at a time: inside a shape most are all set or
            // all clear, and a run of them all set is set at once.
            let (eights, rest) = row.as_chunks::<8>();
            let mut run: Option<usize> = None;
            let mut any = false;
            for (i, eight) in eights.iter().enumerate() {
                let word = u64::from_ne_bytes(*eight);
                if word != 0 && eight.iter().all(|&v| v != 0) {
                    run.get_or_insert(i * 8);
                    continue;
                }
                if let Some(from) = run.take() {
                    set(from, i * 8);
                    any = true;
                }
                if word != 0 {
                    for (k, &v) in eight.iter().enumerate() {
                        if v != 0 {
                            set(i * 8 + k, i * 8 + k + 1);
                            any = true;
                        }
                    }
                }
            }
            if let Some(from) = run {
                set(from, eights.len() * 8);
                any = true;
            }
            for (k, &v) in rest.iter().enumerate() {
                if v != 0 {
                    set(eights.len() * 8 + k, eights.len() * 8 + k + 1);
                    any = true;
                }
            }
            if any {
                self.touch_row(y0 + y);
            }
        }
    }

    /// Sets the pixels between set ones: a mesh paints those from the
    /// nearest triangle, so holds them too.
    fn close_gaps(&mut self) {
        for at in self.gaps() {
            self.set(at % self.width, at / self.width);
        }
    }

    /// Clears the set pixels `keep` turns down.
    fn retain(&mut self, keep: impl Fn(usize, usize) -> bool) {
        let (first, end) = self.rows;
        let mut rows = (usize::MAX, 0);
        for py in first.min(end)..end {
            for i in 0..self.across {
                let word = &mut self.bits[py * self.across + i];
                let mut set = *word;
                while set != 0 {
                    let bit = set.trailing_zeros() as usize;
                    set &= set - 1;
                    if !keep(i * 64 + bit, py) {
                        *word &= !(1 << bit);
                    }
                }
                if *word != 0 {
                    rows = (rows.0.min(py), py + 1);
                }
            }
        }
        self.rows = rows;
    }

    /// The rows the pixels these reach lie in, being set or beside a set
    /// one: the first, and one past the last.
    fn reach_rows(&self) -> std::ops::Range<usize> {
        let (first, end) = self.rows;
        let height = self.bits.len() / self.across;
        if first >= end {
            return 0..0;
        }
        first.saturating_sub(1)..(end + 1).min(height)
    }

    /// The pixels of row `py` these reach, into `reach`, a row's words.
    fn reach_row(&self, py: usize, reach: &mut [u64]) {
        let height = self.bits.len() / self.across;
        let row = |y: usize| &self.bits[y * self.across..(y + 1) * self.across];
        let left = |r: &[u64], i: usize| (r[i] << 1) | if i > 0 { r[i - 1] >> 63 } else { 0 };
        let right = |r: &[u64], i: usize| (r[i] >> 1) | r.get(i + 1).map_or(0, |next| next << 63);
        reach.fill(0);
        for r in (py.saturating_sub(1)..(py + 2).min(height)).map(row) {
            for (i, word) in reach.iter_mut().enumerate() {
                *word |= r[i] | left(r, i) | right(r, i);
            }
        }
    }

    /// Notes that row `py` may have pixels set.
    fn touch_row(&mut self, py: usize) {
        self.rows = (self.rows.0.min(py), self.rows.1.max(py + 1));
    }

    /// Adds to `once` the pixels these reach, and to `twice` those of them
    /// `once` held already; then clears these. All three are the same size.
    fn add_reach(&mut self, once: &mut MeshPixels, twice: &mut MeshPixels) {
        let mut reach = vec![0u64; self.across];
        for py in self.reach_rows() {
            self.reach_row(py, &mut reach);
            let at = py * self.across;
            let mut again = false;
            for (i, &word) in reach.iter().enumerate() {
                let both = once.bits[at + i] & word;
                twice.bits[at + i] |= both;
                once.bits[at + i] |= word;
                again |= both != 0;
            }
            once.touch_row(py);
            if again {
                twice.touch_row(py);
            }
        }
        let (first, end) = self.rows;
        if first < end {
            self.bits[first * self.across..end * self.across].fill(0);
        }
        self.rows = (usize::MAX, 0);
    }

    /// The pixels these reach.
    fn grown(&self) -> MeshPixels {
        let height = self.bits.len() / self.across;
        let mut grown = MeshPixels::new(self.width, height);
        let mut reach = vec![0u64; self.across];
        for py in self.reach_rows() {
            self.reach_row(py, &mut reach);
            grown.bits[py * self.across..(py + 1) * self.across].copy_from_slice(&reach);
            grown.touch_row(py);
        }
        grown
    }

    /// Taking these as the pixels a mesh holds in a frame one pixel wider
    /// all round than a pixmap `width` by `height`: the pixels of the
    /// pixmap on the mesh's edge. Those held with one of their eight
    /// neighbours not, and those not held with one of them held.
    fn edge(&self, width: usize, height: usize) -> MeshPixels {
        let mut edge = MeshPixels::new(width, height);
        let left = |r: &[u64], i: usize| (r[i] << 1) | if i > 0 { r[i - 1] >> 63 } else { 0 };
        let right = |r: &[u64], i: usize| (r[i] >> 1) | r.get(i + 1).map_or(0, |next| next << 63);
        let row = |y: usize| &self.bits[y * self.across..(y + 1) * self.across];
        // Rows of the frame that can hold an edge pixel: a held row, or
        // one beside it.
        let (first, end) = self.rows;
        for fy in first.saturating_sub(1).max(1)..(end + 1).min(height + 1) {
            let (up, here, down) = (row(fy - 1), row(fy), row(fy + 1));
            for i in 0..self.across {
                let rows = [up, here, down];
                let mut some = 0;
                let mut all = u64::MAX;
                for (k, r) in rows.iter().enumerate() {
                    let around = [left(r, i), right(r, i)];
                    let mid = if k == 1 { None } else { Some(r[i]) };
                    for n in around.into_iter().chain(mid) {
                        some |= n;
                        all &= n;
                    }
                }
                let held = here[i];
                let mut found = (held & !all) | (!held & some);
                while found != 0 {
                    let fx = i * 64 + found.trailing_zeros() as usize;
                    found &= found - 1;
                    if (1..=width).contains(&fx) {
                        edge.set(fx - 1, fy - 1);
                    }
                }
            }
        }
        edge
    }

    /// The pixels not set that have set pixels on opposite sides of them:
    /// left and right, above and below, or corner to corner. As places in
    /// the pixmap, row by row.
    fn gaps(&self) -> Vec<usize> {
        let mut gaps = Vec::new();
        let (first, end) = self.rows;
        // A pixel of the first or last row has nothing on one side of it
        // but along the row, and one in between has both rows.
        for py in first.min(end)..end {
            let row = |y: usize| &self.bits[y * self.across..(y + 1) * self.across];
            let here = row(py);
            let between = (py > first && py + 1 < end).then(|| (row(py - 1), row(py + 1)));
            // The pixel to the left of each of a word's, and to the right.
            let left = |r: &[u64], i: usize| (r[i] << 1) | if i > 0 { r[i - 1] >> 63 } else { 0 };
            let right =
                |r: &[u64], i: usize| (r[i] >> 1) | r.get(i + 1).map_or(0, |next| next << 63);
            for i in 0..self.across {
                let mut found = left(here, i) & right(here, i);
                if let Some((up, down)) = between {
                    found |= (up[i] & down[i])
                        | (left(up, i) & right(down, i))
                        | (right(up, i) & left(down, i));
                }
                found &= !here[i];
                while found != 0 {
                    let px = i * 64 + found.trailing_zeros() as usize;
                    found &= found - 1;
                    if px < self.width {
                        gaps.push(py * self.width + px);
                    }
                }
            }
        }
        gaps
    }
}

/// How much of each pixel on its own edge a mesh covers.
///
/// A triangle colours the pixels whose centres it holds, so a mesh drawn
/// that way ends in whole pixels and its edge comes out stepped. The
/// pixels of its edge are those it holds beside one it does not, and the
/// other way round; the shape the mesh covers ([`MeshShape`]) is filled
/// over them, which gives how much of each the mesh as a whole covers. A
/// pixel inside the mesh is covered whole, as before.
///
/// Where another mesh comes up to the edge ([`MeshCrowd`]) the edge is
/// left hard, as both meshes' are: each covering the pixels along the line
/// they share in part, the paper would show between them.
struct MeshCover {
    /// The pixels of the edge, in the pixmap.
    edge: MeshPixels,
    /// Where they lie, coarsely.
    blocks: EdgeBlocks,
    /// What the mesh covers of the box of pixels the edge lies in.
    mask: Mask,
    /// Where in the pixmap the mask's first pixel is.
    origin: (usize, usize),
}

impl MeshCover {
    /// For a mesh covering `shape`, placed in a pixmap `pw` by `ph`, where
    /// `crowd` says other meshes come. `None` when the mesh has no edge
    /// there that may be smooth.
    fn of(shape: &MeshShape, pw: usize, ph: usize, crowd: MeshCrowdView<'_>) -> Option<Self> {
        // The pixel centres the shape holds, in a frame one pixel wider than
        // the pixmap all round so a pixel on its border has neighbours.
        let mut held = MeshPixels::new(pw + 2, ph + 2);
        held.fill(shape, (-1, -1), [0, 0, pw + 2, ph + 2]);
        held.close_gaps();

        let mut edge = held.edge(pw, ph);
        edge.retain(|px, py| !crowd.shared(px, py));
        let (x0, y0, x1, y1) = edge.bounds()?;
        let blocks = EdgeBlocks::new(&edge, (x0, y0, x1, y1));
        let mut mask = Mask::new((x1 - x0) as u32, (y1 - y0) as u32)?;
        let near = MeshShape {
            front: shape.front.as_ref().and_then(|p| shape_near(p, &blocks)),
            back: shape.back.as_ref().and_then(|p| shape_near(p, &blocks)),
        };
        near.fill(
            &mut mask,
            true,
            Transform::from_translate(-(x0 as f32), -(y0 as f32)),
        );
        Some(MeshCover {
            edge,
            blocks,
            mask,
            origin: (x0, y0),
        })
    }

    /// How much of the pixel at `px`, `py` the mesh covers, of 255.
    #[inline]
    fn at(&self, px: usize, py: usize) -> u8 {
        if !self.edge.get(px, py) {
            return 255;
        }
        let (x, y) = (px - self.origin.0, py - self.origin.1);
        self.mask.data()[y * self.mask.width() as usize + x]
    }

    /// The pixels of the edge, as places in the pixmap, that the mesh
    /// covers some part of.
    fn covered(&self) -> impl Iterator<Item = usize> + '_ {
        let pw = self.edge.width;
        let (x0, y0) = self.origin;
        let (w, h) = (self.mask.width() as usize, self.mask.height() as usize);
        (y0..y0 + h)
            .flat_map(move |py| (x0..x0 + w).map(move |px| (px, py)))
            .filter(|&(px, py)| self.edge.get(px, py) && self.at(px, py) > 0)
            .map(move |(px, py)| py * pw + px)
    }
}

/// Which blocks of eight pixels by eight hold a pixel of a mesh's edge.
struct EdgeBlocks {
    /// The box of pixels the edge lies in: the first column and row, and
    /// one past the last.
    bounds: (usize, usize, usize, usize),
    across: usize,
    blocks: Vec<bool>,
}

impl EdgeBlocks {
    const SIDE: usize = 8;

    /// For the pixels of `edge`, which lie in `bounds`.
    fn new(edge: &MeshPixels, bounds: (usize, usize, usize, usize)) -> Self {
        let (x0, y0, x1, y1) = bounds;
        let across = (x1 - x0).div_ceil(Self::SIDE);
        let mut blocks = vec![false; across * (y1 - y0).div_ceil(Self::SIDE)];
        for py in y0..y1 {
            for px in x0..x1 {
                if edge.get(px, py) {
                    blocks[(py - y0) / Self::SIDE * across + (px - x0) / Self::SIDE] = true;
                }
            }
        }
        EdgeBlocks {
            bounds,
            across,
            blocks,
        }
    }

    /// Whether the box from `lo` to `hi`, in pixels, reaches a block that
    /// holds one.
    fn reach(&self, lo: (f32, f32), hi: (f32, f32)) -> bool {
        let (x0, y0, x1, y1) = self.bounds;
        if !(hi.0 >= x0 as f32 && hi.1 >= y0 as f32 && lo.0 < x1 as f32 && lo.1 < y1 as f32) {
            return false;
        }
        let down = self.blocks.len() / self.across;
        let block = |v: f32, from: usize, count: usize| {
            ((v.floor() as i64 - from as i64).max(0) as usize / Self::SIDE).min(count - 1)
        };
        let (bx0, bx1) = (block(lo.0, x0, self.across), block(hi.0, x0, self.across));
        (block(lo.1, y0, down)..=block(hi.1, y0, down))
            .any(|by| (bx0..=bx1).any(|bx| self.blocks[by * self.across + bx]))
    }
}

/// The parts of `shape` that may cover a pixel of a mesh's edge: those
/// whose control points' box reaches one of `blocks`. Most of a mesh of
/// many triangles is nowhere near its edge.
fn shape_near(shape: &Path, blocks: &EdgeBlocks) -> Option<Path> {
    use stet_tiny_skia::PathSegment as Segment;
    let mut near = PathBuilder::new();
    let mut part: Vec<Segment> = Vec::new();
    let keep = |part: &mut Vec<Segment>, near: &mut PathBuilder| {
        let (mut lo, mut hi) = (
            (f32::INFINITY, f32::INFINITY),
            (f32::NEG_INFINITY, f32::NEG_INFINITY),
        );
        let mut take = |p: stet_tiny_skia::Point| {
            lo = (lo.0.min(p.x), lo.1.min(p.y));
            hi = (hi.0.max(p.x), hi.1.max(p.y));
        };
        for segment in part.iter() {
            match *segment {
                Segment::MoveTo(a) | Segment::LineTo(a) => take(a),
                Segment::QuadTo(a, b) => [a, b].into_iter().for_each(&mut take),
                Segment::CubicTo(a, b, c) => [a, b, c].into_iter().for_each(&mut take),
                Segment::Close => {}
            }
        }
        if blocks.reach(lo, hi) {
            for segment in part.iter() {
                match *segment {
                    Segment::MoveTo(a) => near.move_to(a.x, a.y),
                    Segment::LineTo(a) => near.line_to(a.x, a.y),
                    Segment::QuadTo(a, b) => near.quad_to(a.x, a.y, b.x, b.y),
                    Segment::CubicTo(a, b, c) => near.cubic_to(a.x, a.y, b.x, b.y, c.x, c.y),
                    Segment::Close => near.close(),
                }
            }
        }
        part.clear();
    };
    for segment in shape.segments() {
        if matches!(segment, Segment::MoveTo(_)) && !part.is_empty() {
            keep(&mut part, &mut near);
        }
        part.push(segment);
    }
    keep(&mut part, &mut near);
    near.finish()
}

/// The shape a mesh covers, as two paths on an output, each filled
/// non-zero; the shape is the two together.
///
/// A patch that does not fold over itself covers what its four sides
/// enclose, and is that outline in `front`: four curves where its
/// triangles would be hundreds, and the edge itself rather than the chords
/// the triangles are cut along. Every outline is turned so the part of its
/// patch that most of its triangles cover winds positive.
///
/// A patch that does fold winds the other way where its triangles face
/// the other way, and where layers facing both ways lie on one another its
/// outline cancels out. Every such point lies in a triangle facing the
/// other way from most, so those triangles, turned to wind positive, are
/// `back`. Filled apart from the outlines they cannot cancel them, and
/// where outlines cancel one another — one patch winding back over
/// another — they cover what is missing.
///
/// A mesh of triangles is its triangles, each turned to wind positive, in
/// `front`.
struct MeshShape {
    front: Option<Path>,
    back: Option<Path>,
}

impl MeshShape {
    /// From what was added to `front` and `back`; `None` if nothing was.
    fn new(front: PathBuilder, back: PathBuilder) -> Option<Self> {
        let shape = MeshShape {
            front: front.finish(),
            back: back.finish(),
        };
        (shape.front.is_some() || shape.back.is_some()).then_some(shape)
    }

    /// The two paths there are.
    fn parts(&self) -> impl Iterator<Item = &Path> {
        self.front.iter().chain(&self.back)
    }

    /// Fills the shape into `mask`, each part over what is there.
    fn fill(&self, mask: &mut Mask, anti_alias: bool, transform: Transform) {
        for part in self.parts() {
            mask.fill_path(
                part,
                stet_tiny_skia::FillRule::Winding,
                anti_alias,
                transform,
            );
        }
    }

    /// The box the shape lies in: least x and y, greatest x and y.
    fn bounds(&self) -> Option<[f32; 4]> {
        self.parts().map(|p| p.bounds()).fold(None, |all, b| {
            let b = [b.left(), b.top(), b.right(), b.bottom()];
            Some(all.map_or(b, |a: [f32; 4]| {
                [
                    a[0].min(b[0]),
                    a[1].min(b[1]),
                    a[2].max(b[2]),
                    a[3].max(b[3]),
                ]
            }))
        })
    }
}

/// Adds to `front` and `back` what one patch of a mesh covers (see
/// [`MeshShape`]). `points` are the patch's points at `n` steps along each
/// side ([`patch_points`]), in the shading's space; `place` puts a point of
/// that space on the output, and triangles `cull` says cannot reach it are
/// left out.
#[expect(clippy::too_many_arguments)]
fn add_patch_shape(
    front: &mut PathBuilder,
    back: &mut PathBuilder,
    patch: &stet_graphics::device::ShadingPatch,
    points: &[(f64, f64)],
    n: usize,
    ctm: &Matrix,
    place: &impl Fn(&Matrix, (f64, f64)) -> (f32, f32),
    cull: Option<&ShadingCull>,
) {
    let turn = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| {
        (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
    };
    let cols = n + 1;
    // How many of its triangles face each way on the output, anticlockwise
    // and clockwise: as they face in the shading's space, unless the matrix
    // turns that space over. Each cell of the grid is cut from the corner
    // on whose sides `u` and `v` grow.
    let over = ctm.a * ctm.d - ctm.b * ctm.c < 0.0;
    let facing = |t: f64| if over { -t } else { t };
    let cell = |row: usize, col: usize| {
        let i00 = row * cols + col;
        let (i10, i01) = (i00 + 1, i00 + cols);
        [[i00, i10, i01], [i10, i01 + 1, i01]]
    };
    let mut faces = (0usize, 0usize);
    for row in 0..n {
        for col in 0..n {
            for [a, b, c] in cell(row, col) {
                let t = facing(turn(points[a], points[b], points[c]));
                faces.0 += usize::from(t > 0.0);
                faces.1 += usize::from(t < 0.0);
            }
        }
    }
    if faces == (0, 0) {
        return;
    }
    let forward = faces.0 >= faces.1;
    // Its sides run round the patch the way its triangles turn: p00 to p03
    // is along `u`, then `v`, and back.
    let ring: [usize; 12] = if forward {
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
    } else {
        [0, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1]
    };
    let point = |i: usize| place(ctm, patch.points[ring[i % 12]]);
    let start = point(0);
    front.move_to(start.0, start.1);
    for side in 0..4 {
        let [b, c, d] = [1, 2, 3].map(|k| point(side * 3 + k));
        front.cubic_to(b.0, b.1, c.0, c.1, d.0, d.1);
    }
    front.close();

    if faces.0 == 0 || faces.1 == 0 {
        return;
    }
    for row in 0..n {
        for col in 0..n {
            for [a, b, c] in cell(row, col) {
                let t = facing(turn(points[a], points[b], points[c]));
                if t == 0.0 || (t > 0.0) == forward {
                    continue;
                }
                let [da, db, dc] = [a, b, c].map(|k| ctm.transform_point(points[k].0, points[k].1));
                if cull.is_some_and(|cull| cull.rejects_triangle(da, db, dc)) {
                    continue;
                }
                let [a, b, c] = [a, b, c].map(|k| place(ctm, points[k]));
                // Placed on the output it turns as `t` does; turned to wind
                // positive.
                let (b, c) = if t > 0.0 { (b, c) } else { (c, b) };
                back.move_to(a.0, a.1);
                back.line_to(b.0, b.1);
                back.line_to(c.0, c.1);
                back.close();
            }
        }
    }
}

/// The shape a mesh covers ([`MeshShape`]) on an output: each point placed
/// by `place`, and the parts `cull` says cannot reach the output left out.
/// `scale` is how many pixels of the output a unit of device space comes
/// to, which decides how finely a patch is cut.
fn mesh_shape(
    mesh: CrowdMesh<'_>,
    place: &impl Fn(&Matrix, (f64, f64)) -> (f32, f32),
    cull: Option<&ShadingCull>,
    scale: f64,
) -> Option<MeshShape> {
    let mut front = PathBuilder::new();
    let mut back = PathBuilder::new();
    match mesh {
        CrowdMesh::Triangles(params) => {
            let ctm = &params.ctm;
            for t in &params.triangles {
                let [a, b, c] = [&t.v0, &t.v1, &t.v2].map(|v| (v.x, v.y));
                if cull.is_some_and(|cull| {
                    let [a, b, c] = [a, b, c].map(|p| ctm.transform_point(p.0, p.1));
                    cull.rejects_triangle(a, b, c)
                }) {
                    continue;
                }
                let [a, b, c] = [a, b, c].map(|p| place(ctm, p));
                let turn = (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
                if turn == 0.0 {
                    continue;
                }
                let (b, c) = if turn > 0.0 { (b, c) } else { (c, b) };
                front.move_to(a.0, a.1);
                front.line_to(b.0, b.1);
                front.line_to(c.0, c.1);
                front.close();
            }
        }
        CrowdMesh::Patches(params) => {
            let ctm = &params.ctm;
            for patch in params.patches.iter().filter(|p| p.points.len() >= 12) {
                if let Some(cull) = cull
                    && let Some((x0, y0, x1, y1)) = patch_hull_bbox(patch, ctm)
                    && cull.rejects(x0, y0, x1, y1)
                {
                    continue;
                }
                let n = patch_subdivisions(patch, ctm, scale);
                let points = patch_points(patch, n);
                add_patch_shape(&mut front, &mut back, patch, &points, n, ctm, place, cull);
            }
        }
    }
    MeshShape::new(front, back)
}

/// How many pixels past each side of the output the table of a
/// [`MeshCrowd`] reaches. A pixel is crowded when it is beside one that two
/// meshes reach, a mesh reaching the pixels it holds and those beside them,
/// and a mesh holds a pixel between two it holds; so which pixels are
/// crowded is known three pixels in from the table's sides, at every
/// pixel of the output.
const CROWD_MARGIN: usize = 3;

/// The side, in pixels, of the cells in which meshes' boxes are counted to
/// find where two might meet. Only a mesh whose box reaches a cell another
/// mesh's box reaches is filled into the table.
const CROWD_CELL: usize = 32;

/// A mesh shading, as a [`MeshCrowd`] finds it in a display list.
#[derive(Clone, Copy)]
enum CrowdMesh<'a> {
    /// Free-form or lattice triangles (types 4 and 5).
    Triangles(&'a MeshShadingParams),
    /// Coons or tensor-product patches (types 6 and 7).
    Patches(&'a PatchShadingParams),
}

/// Which pixels of an output two or more mesh shadings reach.
///
/// A mesh's own edge is smoothed by [`MeshCover`], each pixel along it
/// painted at the part of it the mesh covers. Where two meshes abut, each
/// covers part of the pixels along the line they share, and painted one
/// after the other at those parts they leave the paper showing between
/// them: a seam where the artwork has none. So each mesh is taken to reach
/// the pixels it holds and those beside them, and where two reach the same
/// pixel neither is smoothed there or beside it. Their edges stay hard, as
/// they always were, and meet without a seam; an edge no other mesh comes
/// near is smooth.
///
/// Worked out for each output a display list is rendered into — a band,
/// or a region of the page — from every mesh in the list and in the lists
/// nested in it that are drawn on the same pixels: groups, soft masks and
/// visible layers. Meshes in a pattern's tile, which is drawn in a space of
/// its own, are left out, and a mesh painted there is hard.
struct MeshCrowd {
    /// Where the output starts in device space.
    vp: (f32, f32),
    /// Pixels of the output to a unit of device space.
    scale: (f32, f32),
    /// The table's size: the output's, with [`CROWD_MARGIN`] pixels more
    /// on each side.
    width: usize,
    height: usize,
    /// The pixels two or more meshes reach, and those beside them. `None`
    /// when there are none.
    crowded: Option<MeshPixels>,
}

/// A [`MeshCrowd`] as seen from a pixmap drawn on its pixels: a group's,
/// or a soft mask's, which start some whole number of pixels into it.
#[derive(Clone, Copy)]
struct MeshCrowdView<'a> {
    crowd: &'a MeshCrowd,
    /// Where the pixmap's first pixel is in the table.
    dx: i64,
    dy: i64,
}

impl MeshCrowd {
    /// The table for the meshes of `list` as drawn on an output `size`
    /// pixels, starting at `vp` in device space and `scale` pixels to a
    /// unit of it, with the layers `layer_set` shows.
    fn build(
        list: &DisplayList,
        layer_set: &LayerSet,
        vp: (f32, f32),
        scale: (f32, f32),
        size: (u32, u32),
    ) -> Self {
        let m = CROWD_MARGIN;
        let (pw, ph) = (size.0 as usize, size.1 as usize);
        let (width, height) = (pw + 2 * m, ph + 2 * m);
        let mut crowd = MeshCrowd {
            vp,
            scale,
            width,
            height,
            crowded: None,
        };
        let mut meshes = Vec::new();
        collect_crowd_meshes(list, layer_set, &mut meshes);
        if meshes.len() < 2 {
            return crowd;
        }

        // Where a point of a mesh falls on the output, as `render_mesh_shading`
        // places it; and the box of table pixels a mesh reaches if its points
        // lie between `lo` and `hi`. A pixel between triangles and a pixel
        // beside one held are reached too, so the box reaches two further.
        let place = |ctm: &Matrix, (x, y): (f64, f64)| {
            let (dx, dy) = ctm.transform_point(x, y);
            ((dx as f32 - vp.0) * scale.0, (dy as f32 - vp.1) * scale.1)
        };
        let table_box = |lo: (f32, f32), hi: (f32, f32)| {
            let from =
                |v: f32, end: usize| ((v.floor() as i64 - 2 + m as i64).max(0) as usize).min(end);
            let to =
                |v: f32, end: usize| ((v.ceil() as i64 + 2 + m as i64).max(0) as usize).min(end);
            let b = [
                from(lo.0, width),
                from(lo.1, height),
                to(hi.0, width),
                to(hi.1, height),
            ];
            (b[0] < b[2] && b[1] < b[3]).then_some(b)
        };
        let corners_box = |corners: &[(f32, f32)]| {
            let lo = corners.iter().fold((f32::INFINITY, f32::INFINITY), |a, p| {
                (a.0.min(p.0), a.1.min(p.1))
            });
            let hi = corners
                .iter()
                .fold((f32::NEG_INFINITY, f32::NEG_INFINITY), |a, p| {
                    (a.0.max(p.0), a.1.max(p.1))
                });
            table_box(lo, hi)
        };
        let boxes: Vec<Option<[usize; 4]>> = meshes
            .iter()
            .map(|mesh| match *mesh {
                CrowdMesh::Triangles(params) => {
                    let corners: Vec<(f32, f32)> = params
                        .triangles
                        .iter()
                        .flat_map(|t| [&t.v0, &t.v1, &t.v2])
                        .map(|v| place(&params.ctm, (v.x, v.y)))
                        .collect();
                    corners_box(&corners)
                }
                CrowdMesh::Patches(params) => {
                    let corners: Vec<(f32, f32)> = params
                        .patches
                        .iter()
                        .filter_map(|patch| patch_hull_bbox(patch, &params.ctm))
                        .flat_map(|(x0, y0, x1, y1)| [(x0, y0), (x1, y1)])
                        .map(|p| place(&Matrix::default(), p))
                        .collect();
                    corners_box(&corners)
                }
            })
            .collect();

        // How many boxes reach each cell, as far as two.
        let across = width.div_ceil(CROWD_CELL);
        let down = height.div_ceil(CROWD_CELL);
        let cells = |b: &[usize; 4]| {
            let (x0, x1) = (b[0] / CROWD_CELL, (b[2] - 1) / CROWD_CELL);
            (b[1] / CROWD_CELL..=(b[3] - 1) / CROWD_CELL)
                .flat_map(move |cy| (x0..=x1).map(move |cx| cy * across + cx))
        };
        let mut counts = vec![0u8; across * down];
        for b in boxes.iter().flatten() {
            for cell in cells(b) {
                counts[cell] = (counts[cell] + 1).min(2);
            }
        }
        if !counts.contains(&2) {
            return crowd;
        }
        let hot: Vec<bool> = counts.iter().map(|&c| c == 2).collect();

        // Parts of a mesh are tested in device space, so the matrix here
        // goes unused.
        let cull = ShadingCull::new(
            Matrix::default(),
            vp.0,
            vp.1,
            scale.0,
            scale.1,
            size.0,
            size.1,
            m as f32 + 1.0,
        );
        let fineness = scale.0.max(scale.1) as f64;
        let mut held = MeshPixels::new(width, height);
        let mut once = MeshPixels::new(width, height);
        let mut twice = MeshPixels::new(width, height);
        for (mesh, b) in meshes.iter().zip(&boxes) {
            let Some(b) = b else { continue };
            if !cells(b).any(|cell| hot[cell]) {
                continue;
            }
            let Some(shape) = mesh_shape(*mesh, &place, cull.as_ref(), fineness) else {
                continue;
            };
            held.fill(&shape, (-(m as i64), -(m as i64)), *b);
            held.close_gaps();
            held.add_reach(&mut once, &mut twice);
        }
        // An edge pixel beside one left hard is left hard too: smoothed
        // between hard ones, it would show as a notch in the edge.
        if twice.rows.0 < twice.rows.1 {
            crowd.crowded = Some(twice.grown());
        }
        crowd
    }

    /// The table as seen from a pixmap drawn on the same pixels, starting
    /// at `vp_x`, `vp_y` in device space with pixels `scale_x` by `scale_y`
    /// to a unit of it. `None` if its pixels are not the table's.
    fn view(&self, vp_x: f32, vp_y: f32, scale_x: f32, scale_y: f32) -> Option<MeshCrowdView<'_>> {
        if (scale_x, scale_y) != self.scale {
            return None;
        }
        let shift = |at: f32, from: f32, scale: f32| {
            ((at - from) * scale).round() as i64 + CROWD_MARGIN as i64
        };
        Some(MeshCrowdView {
            crowd: self,
            dx: shift(vp_x, self.vp.0, scale_x),
            dy: shift(vp_y, self.vp.1, scale_y),
        })
    }
}

impl MeshCrowdView<'_> {
    /// Whether a mesh's edge at the pixel `px`, `py` of the pixmap may meet
    /// another mesh's there. Past the table's reach nothing is known, and
    /// it may.
    fn shared(&self, px: usize, py: usize) -> bool {
        let (x, y) = (px as i64 + self.dx, py as i64 + self.dy);
        let crowd = self.crowd;
        if x < 0 || y < 0 || x >= crowd.width as i64 || y >= crowd.height as i64 {
            return true;
        }
        crowd
            .crowded
            .as_ref()
            .is_some_and(|c| c.get(x as usize, y as usize))
    }
}

/// Every mesh shading of `list`, and of the lists nested in it, that is
/// drawn on the same pixels as `list` and shown by `layer_set`.
fn collect_crowd_meshes<'a>(
    list: &'a DisplayList,
    layer_set: &LayerSet,
    out: &mut Vec<CrowdMesh<'a>>,
) {
    for element in list.elements() {
        match element {
            DisplayElement::MeshShading { params } => out.push(CrowdMesh::Triangles(params)),
            DisplayElement::PatchShading { params } => out.push(CrowdMesh::Patches(params)),
            DisplayElement::Group { elements, .. } => {
                collect_crowd_meshes(elements, layer_set, out);
            }
            DisplayElement::SoftMasked { mask, content, .. } => {
                collect_crowd_meshes(mask, layer_set, out);
                collect_crowd_meshes(content, layer_set, out);
            }
            DisplayElement::OcgGroup {
                elements,
                visibility,
            } if layer_set.evaluate(visibility) => {
                collect_crowd_meshes(elements, layer_set, out);
            }
            _ => {}
        }
    }
}

/// A triangle of a mesh placed in a pixmap, for finding the pixel centres
/// it holds.
#[derive(Clone, Copy)]
struct PlacedTriangle {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    inv_denom: f64,
    /// Whether the second and third corners were exchanged so the weights
    /// of the points inside come out positive whichever way the triangle
    /// faces.
    swapped: bool,
}

impl PlacedTriangle {
    /// `None` for a triangle with no area.
    #[inline]
    fn new([(x0, y0), (x1, y1), (x2, y2)]: [(f32, f32); 3]) -> Option<Self> {
        let x0 = x0 as f64;
        let y0 = y0 as f64;
        let x1 = x1 as f64;
        let y1 = y1 as f64;
        let x2 = x2 as f64;
        let y2 = y2 as f64;
        let denom = (y1 - y2) * (x0 - x2) + (x2 - x1) * (y0 - y2);
        if denom.abs() < 1e-10 {
            return None;
        }
        let swapped = denom < 0.0;
        let (x1, y1, x2, y2) = if swapped {
            (x2, y2, x1, y1)
        } else {
            (x1, y1, x2, y2)
        };
        Some(PlacedTriangle {
            x0,
            y0,
            x1,
            y1,
            x2,
            y2,
            inv_denom: 1.0 / denom.abs(),
            swapped,
        })
    }

    /// The weights of the three corners at a point, in order, whether or
    /// not it lies inside.
    #[inline]
    fn weights(&self, x: f64, y: f64) -> (f64, f64, f64) {
        let PlacedTriangle {
            x0,
            y0,
            x1,
            y1,
            x2,
            y2,
            inv_denom,
            ..
        } = *self;
        let w0 = ((y1 - y2) * (x - x2) + (x2 - x1) * (y - y2)) * inv_denom;
        let w1 = ((y2 - y0) * (x - x2) + (x0 - x2) * (y - y2)) * inv_denom;
        (w0, w1, 1.0 - w0 - w1)
    }
}

/// Paints the pixels of a mesh, one at a time.
struct MeshPainter<'a> {
    data: &'a mut [u8],
    cmyk_buf: Option<&'a mut [f32]>,
    clip_data: Option<&'a [u8]>,
    /// How much of each pixel on its own edge the mesh covers.
    cover: Option<&'a MeshCover>,
    /// The clip a group the mesh is in will be put on the page through.
    enclosing: Option<EnclosingClip<'a>>,
    lut: Option<&'a [DeviceColor]>,
    params: &'a MeshShadingParams,
    icc: Option<&'a IccCache>,
    transfer: Option<&'a TransferState>,
    /// Triangles share the pixels along their common edges.
    edge_pixels: ClipEdgePixels,
    pw: usize,
    stride: usize,
}

impl MeshPainter<'_> {
    /// Paint the pixel at `px`, `py` with the colour the three vertices
    /// give at these weights.
    #[inline(always)]
    fn paint(
        &mut self,
        px: usize,
        py: usize,
        v0: &ShadingVertex,
        v1_ref: &ShadingVertex,
        v2_ref: &ShadingVertex,
        [w0n, w1n, w2n]: [f64; 3],
    ) {
        // Where the mesh's edge and a clip's both pass through a pixel they
        // are most often the same edge, the clip drawn along the mesh, and
        // the pixel is covered by the less of the two, not by a part of a
        // part. The clip round a group comes after, as the group is put on
        // the page, so under its edge the mesh is painted at its own part
        // of the clip's: what the clip then lets through is the less.
        let mut cov = clip_coverage(self.clip_data, py * self.pw + px);
        if let Some(cover) = self.cover {
            let mesh = u32::from(cover.at(px, py));
            let outer = self
                .enclosing
                .map_or(255, |outer| u32::from(outer.coverage(px, py)));
            if mesh < outer {
                cov = cov.min((mesh * 255 / outer) as u8);
            }
        }
        let clipped = cov == 0;

        // Per-pixel color: either LUT lookup (for function-based meshes)
        // or direct Gouraud interpolation of vertex DeviceColors.
        let (r, g, b) = if let Some(lut) = self.lut {
            // Interpolate raw function input values per-pixel
            let raw = w0n * v0.raw_components[0]
                + w1n * v1_ref.raw_components[0]
                + w2n * v2_ref.raw_components[0];
            let raw = raw.clamp(0.0, 1.0);
            // Linear interpolation in the LUT
            let fi = raw * (lut.len() - 1) as f64;
            let i0 = (fi as usize).min(lut.len().saturating_sub(2));
            let frac = fi - i0 as f64;
            let c0 = &lut[i0];
            let c1 = &lut[i0 + 1];
            (
                c0.r + frac * (c1.r - c0.r),
                c0.g + frac * (c1.g - c0.g),
                c0.b + frac * (c1.b - c0.b),
            )
        } else {
            (
                w0n * v0.color.r + w1n * v1_ref.color.r + w2n * v2_ref.color.r,
                w0n * v0.color.g + w1n * v1_ref.color.g + w2n * v2_ref.color.g,
                w0n * v0.color.b + w1n * v1_ref.color.b + w2n * v2_ref.color.b,
            )
        };

        // Write CMYK buffer
        if let Some(buf) = self.cmyk_buf.as_deref_mut() {
            let ci = (py * self.pw + px) * 4;
            if ci + 3 < buf.len() {
                let cmyk = interpolate_cmyk_from_vertices(
                    v0,
                    v1_ref,
                    v2_ref,
                    w0n,
                    w1n,
                    w2n,
                    &self.params.color_space,
                    r,
                    g,
                    b,
                    self.icc,
                );
                if self.params.overprint
                    && self.params.painted_channels != stet_graphics::device::CMYK_ALL
                {
                    if !clipped {
                        if self.params.painted_channels & stet_graphics::device::CMYK_C != 0 {
                            buf[ci] = cmyk.0 as f32;
                        }
                        if self.params.painted_channels & stet_graphics::device::CMYK_M != 0 {
                            buf[ci + 1] = cmyk.1 as f32;
                        }
                        if self.params.painted_channels & stet_graphics::device::CMYK_Y != 0 {
                            buf[ci + 2] = cmyk.2 as f32;
                        }
                        if self.params.painted_channels & stet_graphics::device::CMYK_K != 0 {
                            buf[ci + 3] = cmyk.3 as f32;
                        }
                    }
                } else {
                    buf[ci] = cmyk.0 as f32;
                    buf[ci + 1] = cmyk.1 as f32;
                    buf[ci + 2] = cmyk.2 as f32;
                    buf[ci + 3] = cmyk.3 as f32;
                }
            }
        }

        if clipped {
            return;
        }

        // The CMYK buffer above took the ink; the transfer function
        // applies to the colour painted.
        let (r, g, b) = transfer_rgb(self.transfer, (r, g, b));
        let offset = py * self.stride + px * 4;
        let was = (cov != 255).then(|| self.edge_pixels.before(self.data, offset));
        self.data[offset] = (r * 255.0).round().clamp(0.0, 255.0) as u8;
        self.data[offset + 1] = (g * 255.0).round().clamp(0.0, 255.0) as u8;
        self.data[offset + 2] = (b * 255.0).round().clamp(0.0, 255.0) as u8;
        self.data[offset + 3] = 255;
        if let Some(was) = was {
            settle_covered(&mut self.data[offset..offset + 4], was, cov);
        }
    }
}

/// How far beyond its own boundary, in pixels, a mesh's colour is carried
/// along a clip's smooth edge. A clip covers in part only pixels its edge
/// passes through, whose centres are within 0.71 of the edge; the rest
/// allows for the mesh being drawn as flat triangles. Kept short because
/// a mesh that ends across a clip edge, not along it, is carried this far
/// past its end on the pixels of that edge.
const MESH_REACH: f64 = 0.75;

/// Which blocks of a pixmap, eight pixels a side, have a pixel that one
/// of some masks covers in part: a sample that is neither 0 nor 255. Each
/// block is looked into the first time it is asked about.
struct SoftBlocks<'a> {
    /// Per block: not yet looked into, hard throughout, or soft somewhere.
    known: Vec<u8>,
    across: usize,
    width: usize,
    height: usize,
    /// Each mask's samples, how many make a row, and where the pixmap's
    /// first pixel is in it.
    masks: Vec<(&'a [u8], usize, (i32, i32))>,
}

impl<'a> SoftBlocks<'a> {
    const HARD: u8 = 1;
    const SOFT: u8 = 2;

    fn new(width: usize, height: usize, masks: Vec<(&'a [u8], usize, (i32, i32))>) -> Self {
        let across = width.div_ceil(8);
        Self {
            known: vec![0; across * height.div_ceil(8)],
            across,
            width,
            height,
            masks,
        }
    }

    /// Whether any mask covers in part a pixel of block `bx`, `by`. Pixels
    /// a mask does not reach are passed over.
    fn look(&self, bx: usize, by: usize) -> bool {
        let (x0, x1) = (bx * 8, (bx * 8 + 8).min(self.width));
        let (y0, y1) = (by * 8, (by * 8 + 8).min(self.height));
        self.masks.iter().any(|&(mask, stride, at)| {
            if stride == 0 {
                return false;
            }
            let rows = (mask.len() / stride) as i64;
            let (dx, dy) = (i64::from(at.0), i64::from(at.1));
            let from = (x0 as i64 + dx).max(0);
            let to = (x1 as i64 + dx).min(stride as i64);
            if from >= to {
                return false;
            }
            (y0..y1).any(|py| {
                let my = py as i64 + dy;
                if my < 0 || my >= rows {
                    return false;
                }
                let row = my as usize * stride;
                let samples = &mask[row + from as usize..row + to as usize];
                match <[u8; 8]>::try_from(samples) {
                    Ok(eight) => {
                        let all = u64::from_ne_bytes(eight);
                        all != 0 && all != u64::MAX && eight.iter().any(|v| !matches!(v, 0 | 255))
                    }
                    Err(_) => samples.iter().any(|v| !matches!(v, 0 | 255)),
                }
            })
        })
    }

    /// Whether a block that the box of pixels from `(x0, y0)` up to but
    /// not including `(x1, y1)` touches is soft somewhere.
    #[inline]
    fn any_in(&mut self, (x0, y0, x1, y1): (usize, usize, usize, usize)) -> bool {
        if x0 >= x1 || y0 >= y1 {
            return false;
        }
        let (bx0, by0, bx1, by1) = (x0 / 8, y0 / 8, (x1 - 1) / 8, (y1 - 1) / 8);
        // Most triangles are small and lie in a block already looked into.
        if bx0 == bx1 && by0 == by1 && self.known[by0 * self.across + bx0] == Self::HARD {
            return false;
        }
        for by in by0..=by1 {
            for bx in bx0..=bx1 {
                let at = by * self.across + bx;
                if self.known[at] == 0 {
                    self.known[at] = if self.look(bx, by) {
                        Self::SOFT
                    } else {
                        Self::HARD
                    };
                }
                if self.known[at] == Self::SOFT {
                    return true;
                }
            }
        }
        false
    }
}

/// The nearest triangle of a mesh to a pixel that none of them holds.
#[derive(Clone, Copy)]
struct MeshReach {
    /// Squared distance from the pixel's centre to the triangle.
    distance: f64,
    triangle: usize,
    /// Whether the triangle's second and third vertices were exchanged to
    /// give it the winding the weights are for.
    swapped: bool,
    weights: [f64; 3],
}

/// The point of triangle `a`, `b`, `c` nearest to `p`, as the weights of
/// the three vertices, and its squared distance from `p`.
fn nearest_in_triangle(
    p: (f64, f64),
    a: (f64, f64),
    b: (f64, f64),
    c: (f64, f64),
) -> ([f64; 3], f64) {
    let sub = |u: (f64, f64), v: (f64, f64)| (u.0 - v.0, u.1 - v.1);
    let dot = |u: (f64, f64), v: (f64, f64)| u.0 * v.0 + u.1 * v.1;
    let ab = sub(b, a);
    let ac = sub(c, a);
    let weights = 'found: {
        let ap = sub(p, a);
        let (d1, d2) = (dot(ab, ap), dot(ac, ap));
        if d1 <= 0.0 && d2 <= 0.0 {
            break 'found [1.0, 0.0, 0.0];
        }
        let bp = sub(p, b);
        let (d3, d4) = (dot(ab, bp), dot(ac, bp));
        if d3 >= 0.0 && d4 <= d3 {
            break 'found [0.0, 1.0, 0.0];
        }
        let vc = d1 * d4 - d3 * d2;
        if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
            let t = d1 / (d1 - d3);
            break 'found [1.0 - t, t, 0.0];
        }
        let cp = sub(p, c);
        let (d5, d6) = (dot(ab, cp), dot(ac, cp));
        if d6 >= 0.0 && d5 <= d6 {
            break 'found [0.0, 0.0, 1.0];
        }
        let vb = d5 * d2 - d1 * d6;
        if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
            let t = d2 / (d2 - d6);
            break 'found [1.0 - t, 0.0, t];
        }
        let va = d3 * d6 - d5 * d4;
        if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
            let t = (d4 - d3) / ((d4 - d3) + (d5 - d6));
            break 'found [0.0, 1.0 - t, t];
        }
        let sum = va + vb + vc;
        [va / sum, vb / sum, vc / sum]
    };
    let q = (
        weights[0] * a.0 + weights[1] * b.0 + weights[2] * c.0,
        weights[0] * a.1 + weights[1] * b.1 + weights[2] * c.1,
    );
    let d = sub(p, q);
    (weights, dot(d, d))
}

/// The clip a group will be composited through, as its children see it.
///
/// A group is painted into a pixmap of its own with no clip but what it
/// sets itself, and the clip in force outside is applied when the group is
/// put on the page. A painter inside that has to know where a smooth clip
/// edge will fall ([`render_mesh_shading`]) reads it here.
#[derive(Clone, Copy)]
struct EnclosingClip<'a> {
    mask: &'a [u8],
    width: usize,
    height: usize,
    /// Where the group's first pixel falls in the mask.
    x: i32,
    y: i32,
}

impl<'a> EnclosingClip<'a> {
    /// The clip a group is composited through, for the children of a group
    /// whose pixmap begins at `(x, y)` of its parent's. A group composited
    /// through no mask passes on what its parent was given.
    fn for_group(
        mask: Option<&'a Mask>,
        inherited: Option<EnclosingClip<'a>>,
        x: i32,
        y: i32,
    ) -> Option<Self> {
        match mask {
            Some(mask) => Some(Self {
                mask: mask.data(),
                width: mask.width() as usize,
                height: mask.height() as usize,
                x,
                y,
            }),
            None => inherited.map(|outer| Self {
                x: outer.x + x,
                y: outer.y + y,
                ..outer
            }),
        }
    }

    /// The coverage at a pixel of the group. Outside the mask nothing of
    /// the group is seen, and there is no edge to speak of.
    #[inline]
    fn coverage(&self, px: usize, py: usize) -> u8 {
        let x = px as i64 + i64::from(self.x);
        let y = py as i64 + i64::from(self.y);
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            return 255;
        }
        self.mask[y as usize * self.width + x as usize]
    }
}

/// The pixel rectangle a shading is being painted into, in the form needed to
/// decide whether a piece of geometry can reach it.
///
/// [`render_mesh_shading()`] maps a device-space point to pixel space as
/// `(d as f32 - vp) * scale` and skips any triangle whose pixel bounding box
/// misses `[0, w) x [0, h)`. [`ShadingCull::rejects()`] applies that same test
/// to a bounding box using the same arithmetic, so anything it rejects is
/// something `render_mesh_shading` would also have rejected — rejecting it
/// earlier avoids building the triangles rather than changing what is painted.
#[derive(Clone, Copy)]
struct ShadingCull {
    ctm: Matrix,
    vp_x: f32,
    vp_y: f32,
    scale_x: f32,
    scale_y: f32,
    w: f32,
    h: f32,
    /// How far outside its own bounds, in pixels, a triangle may paint:
    /// the mesh's reach along a smooth clip edge, or nothing.
    reach: f32,
}

impl ShadingCull {
    /// `None` when the target is empty or the scale is non-positive, in which
    /// case the comparisons in `rejects` would not be order-preserving.
    #[expect(clippy::too_many_arguments)]
    fn new(
        ctm: Matrix,
        vp_x: f32,
        vp_y: f32,
        scale_x: f32,
        scale_y: f32,
        w: u32,
        h: u32,
        reach: f32,
    ) -> Option<Self> {
        (scale_x > 0.0 && scale_y > 0.0 && w > 0 && h > 0).then_some(Self {
            ctm,
            vp_x,
            vp_y,
            scale_x,
            scale_y,
            w: w as f32,
            h: h as f32,
            reach,
        })
    }

    /// True when a device-space bounding box cannot cover any pixel of the
    /// target. Conversion to `f32` is monotonic and the scale is positive, so
    /// the projected bounds still bracket those of every point inside the box.
    fn rejects(&self, x_min: f64, y_min: f64, x_max: f64, y_max: f64) -> bool {
        let px_min = (x_min as f32 - self.vp_x) * self.scale_x;
        let px_max = (x_max as f32 - self.vp_x) * self.scale_x;
        let py_min = (y_min as f32 - self.vp_y) * self.scale_y;
        let py_max = (y_max as f32 - self.vp_y) * self.scale_y;
        px_max <= -self.reach
            || px_min >= self.w + self.reach
            || py_max <= -self.reach
            || py_min >= self.h + self.reach
    }

    /// True when a triangle with these three device-space vertices cannot
    /// cover any pixel of the target.
    fn rejects_triangle(&self, p0: (f64, f64), p1: (f64, f64), p2: (f64, f64)) -> bool {
        self.rejects(
            p0.0.min(p1.0).min(p2.0),
            p0.1.min(p1.1).min(p2.1),
            p0.0.max(p1.0).max(p2.0),
            p0.1.max(p1.1).max(p2.1),
        )
    }
}

/// One axis of the Coons-to-tensor conversion. See [`coons_tensor_net()`].
///
/// `c0`/`c2` are the u-direction Bezier coefficients of the two curves running
/// along u, `d0`/`d1` the v-direction coefficients of the two running along v,
/// and `corners` is `[p00, p10, p01, p11]`. The result is indexed
/// `[j * 4 + i]`, `i` stepping along u and `j` along v.
fn coons_tensor_axis(
    c0: [f64; 4],
    c2: [f64; 4],
    d0: [f64; 4],
    d1: [f64; 4],
    corners: [f64; 4],
) -> [f64; 16] {
    // Cubic Bernstein coefficients of the linear factors (1 - t) and t, which
    // is what degree-elevating the Coons blend weights to bicubic produces.
    const A: [f64; 4] = [1.0, 2.0 / 3.0, 1.0 / 3.0, 0.0];
    const B: [f64; 4] = [0.0, 1.0 / 3.0, 2.0 / 3.0, 1.0];
    let [p00, p10, p01, p11] = corners;
    let mut out = [0.0; 16];
    for j in 0..4 {
        for i in 0..4 {
            let bilinear =
                A[i] * A[j] * p00 + B[i] * A[j] * p10 + A[i] * B[j] * p01 + B[i] * B[j] * p11;
            out[j * 4 + i] = A[j] * c0[i] + B[j] * c2[i] + A[i] * d0[j] + B[i] * d1[j] - bilinear;
        }
    }
    out
}

/// The 16 tensor-product Bernstein coefficients of a Type 6 Coons patch.
///
/// A Coons patch is `S(u,v) = c(u,v) + d(u,v) - B(u,v)`, and the `- B` term
/// carries negative weight, so the surface is **not** confined to the convex
/// hull of the 12 boundary control points — it can bulge outside them. Written
/// in the bicubic Bernstein basis, though, the weights are non-negative and
/// sum to one, so the surface does lie in the hull of these 16 coefficients.
///
/// The index and direction conventions match [`eval_coons_patch()`], and
/// `coons_tensor_net_matches_coons_evaluation` checks the two agree.
///
/// Panics if `pts` holds fewer than 12 points.
fn coons_tensor_net(pts: &[(f64, f64)]) -> [(f64, f64); 16] {
    let c0 = [pts[0], pts[1], pts[2], pts[3]];
    // Side 2 runs u: 1 -> 0, so reverse it to share the u parameter with c0.
    let c2 = [pts[9], pts[8], pts[7], pts[6]];
    let d0 = [pts[0], pts[11], pts[10], pts[9]];
    let d1 = [pts[3], pts[4], pts[5], pts[6]];
    let corners = [pts[0], pts[3], pts[9], pts[6]];

    let xs = coons_tensor_axis(
        c0.map(|p| p.0),
        c2.map(|p| p.0),
        d0.map(|p| p.0),
        d1.map(|p| p.0),
        corners.map(|p| p.0),
    );
    let ys = coons_tensor_axis(
        c0.map(|p| p.1),
        c2.map(|p| p.1),
        d0.map(|p| p.1),
        d1.map(|p| p.1),
        corners.map(|p| p.1),
    );
    std::array::from_fn(|k| (xs[k], ys[k]))
}

/// Device-space bounding box of a patch's control net, guaranteed to contain
/// every point of the patch surface.
///
/// A Type 7 tensor patch is a bicubic Bernstein surface, so it lies in the
/// convex hull of its 16 control points. A Type 6 Coons patch is converted to
/// its equivalent tensor net first — see [`coons_tensor_net()`] for why its
/// own 12 points are not a bound. The `>= 16` split matches the one
/// [`subdivide_patch_to_triangles()`] uses to pick an evaluator.
fn patch_hull_bbox(
    patch: &stet_graphics::device::ShadingPatch,
    ctm: &Matrix,
) -> Option<(f64, f64, f64, f64)> {
    if patch.points.len() < 12 {
        return None;
    }
    let tensor_net;
    let net: &[(f64, f64)] = if patch.points.len() >= 16 {
        &patch.points[..16]
    } else {
        tensor_net = coons_tensor_net(&patch.points);
        &tensor_net
    };
    let mut x_min = f64::INFINITY;
    let mut y_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    for &(px, py) in net {
        let (dx, dy) = ctm.transform_point(px, py);
        x_min = x_min.min(dx);
        y_min = y_min.min(dy);
        x_max = x_max.max(dx);
        y_max = y_max.max(dy);
    }
    x_min.is_finite().then_some((x_min, y_min, x_max, y_max))
}

/// How many steps a patch is cut into along each side, when a pixel of the
/// display list comes out `scale` pixels across: about one to every two
/// pixels of its control points' extent, and between 8 and 64.
fn patch_subdivisions(
    patch: &stet_graphics::device::ShadingPatch,
    ctm: &Matrix,
    scale: f64,
) -> usize {
    let mut x_min = f64::INFINITY;
    let mut y_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    for &(px, py) in &patch.points {
        let (dx, dy) = ctm.transform_point(px, py);
        x_min = x_min.min(dx);
        y_min = y_min.min(dy);
        x_max = x_max.max(dx);
        y_max = y_max.max(dy);
    }
    let extent = (x_max - x_min).max(y_max - y_min).abs() * scale;
    (extent / 2.0).ceil().clamp(8.0, 64.0) as usize
}

/// The points of a patch at `n` + 1 steps along each side, in the shading's
/// space: a row after a row, `u` stepping along each row and `v` from one
/// row to the next, as [`eval_coons_patch()`] takes them.
fn patch_points(patch: &stet_graphics::device::ShadingPatch, n: usize) -> Vec<(f64, f64)> {
    // Tensor-product evaluation when 16 control points are available (Type
    // 7), otherwise Coons blending (Type 6, 12 points).
    let use_tensor = patch.points.len() >= 16;
    let mut points = Vec::with_capacity((n + 1) * (n + 1));
    for row in 0..=n {
        let v = row as f64 / n as f64;
        for col in 0..=n {
            let u = col as f64 / n as f64;
            points.push(if use_tensor {
                eval_tensor_patch(patch, u, v)
            } else {
                eval_coons_patch(patch, u, v)
            });
        }
    }
    points
}

/// Render a Coons/tensor-product patch mesh by subdividing into triangles.
#[expect(clippy::too_many_arguments)]
fn render_patch_shading(
    pixmap: &mut Pixmap,
    params: &PatchShadingParams,
    vp_x: f32,
    vp_y: f32,
    scale_x: f32,
    scale_y: f32,
    clip_mask: Option<&Mask>,
    enclosing: Option<EnclosingClip<'_>>,
    cmyk_buf: Option<&mut [f32]>,
    icc: Option<&IccCache>,
    transfer: Option<&TransferState>,
    crowd: Option<MeshCrowdView<'_>>,
) {
    let mut triangles = Vec::new();
    let mut places = PatchPlaces {
        keys: Vec::new(),
        runs: Vec::new(),
    };
    // The shape the patches cover, for smoothing the mesh's edge.
    let mut shape = crowd.map(|_| (PathBuilder::new(), PathBuilder::new()));
    let place = |ctm: &Matrix, (x, y): (f64, f64)| {
        let (dx, dy) = ctm.transform_point(x, y);
        ((dx as f32 - vp_x) * scale_x, (dy as f32 - vp_y) * scale_y)
    };
    let scale = scale_x.max(scale_y) as f64;
    // Every band renders the whole display list, so without this the patches
    // of a page-spanning shading are triangulated once per band, and with
    // bands running concurrently that cost scales with the thread count.
    let cull = ShadingCull::new(
        params.ctm,
        vp_x,
        vp_y,
        scale_x,
        scale_y,
        pixmap.width(),
        pixmap.height(),
        // As far as `render_mesh_shading` will reach: along a smooth clip
        // edge, and to the pixels of its own edge.
        if crowd.is_some() || clip_mask.is_some() || enclosing.is_some() {
            1.0
        } else {
            0.0
        },
    );
    for patch in &params.patches {
        if patch.points.len() >= 12 {
            let n = patch_subdivisions(patch, &params.ctm, scale);
            // Skip patches that cannot reach the target pixmap. `n` is chosen
            // from the extent of the raw control points, which is only a
            // heuristic; culling needs a bound that provably contains the
            // surface, which is what `patch_hull_bbox` returns.
            if let Some(cull) = cull.as_ref()
                && let Some((hx_min, hy_min, hx_max, hy_max)) = patch_hull_bbox(patch, &params.ctm)
                && cull.rejects(hx_min, hy_min, hx_max, hy_max)
            {
                continue;
            }
            // Extract ICC profile hash for per-grid-point color conversion
            let icc_profile_hash = match &params.color_space {
                stet_graphics::device::ShadingColorSpace::ICCBased { profile_hash, .. } => {
                    Some(profile_hash)
                }
                _ => None,
            };
            let points = patch_points(patch, n);
            if let Some((front, back)) = shape.as_mut() {
                add_patch_shape(
                    front,
                    back,
                    patch,
                    &points,
                    n,
                    &params.ctm,
                    &place,
                    cull.as_ref(),
                );
            }
            let start = triangles.len();
            let keys = places.keys.len();
            let folds = subdivide_patch_to_triangles(
                patch,
                &points,
                &mut triangles,
                &mut places.keys,
                n,
                icc_profile_hash,
                icc,
                stet_graphics::icc::intent_from_byte(params.rendering_intent),
                cull.as_ref(),
            );
            if !folds {
                places.keys.truncate(keys);
            }
            places.runs.push(PatchRun {
                triangles: start..triangles.len(),
                keys: folds.then_some(keys),
            });
        }
    }
    if !triangles.is_empty() {
        let mesh_params = MeshShadingParams {
            triangles,
            ctm: params.ctm,
            bbox: params.bbox,
            color_space: params.color_space.clone(),
            overprint: params.overprint,
            overprint_mode: params.overprint_mode,
            painted_channels: params.painted_channels,
            color_lut: params.color_lut.clone(),
            color_lut_components: params.color_lut_components.clone(),
            alpha: params.alpha,
            blend_mode: params.blend_mode,
            alpha_is_shape: params.alpha_is_shape,
            rendering_intent: params.rendering_intent,
            transfer: params.transfer.clone(),
        };
        render_mesh_shading(
            pixmap,
            &mesh_params,
            vp_x,
            vp_y,
            scale_x,
            scale_y,
            clip_mask,
            enclosing,
            cmyk_buf,
            icc,
            transfer,
            Some(&places),
            shape
                .and_then(|(front, back)| MeshShape::new(front, back))
                .as_ref(),
            crowd,
        );
    }
}
/// Subdivide a Coons/tensor patch into triangles via grid subdivision.
/// Triangulates the grid of `points`, the patch evaluated at `n` steps along
/// each side ([`patch_points`]).
/// When an ICC profile hash and cache are provided, interpolates colors in the
/// source ICC color space and converts per-grid-point for accurate rendering.
///
/// Each triangle's corners are also pushed onto `keys` as their places in
/// the patch, `(u, v)` as [`eval_coons_patch()`] takes them. Returns whether
/// the triangles face both ways, which they do where the patch folds over
/// itself.
#[expect(clippy::too_many_arguments)]
fn subdivide_patch_to_triangles(
    patch: &stet_graphics::device::ShadingPatch,
    points: &[(f64, f64)],
    triangles: &mut Vec<stet_graphics::device::ShadingTriangle>,
    keys: &mut Vec<[(f64, f64); 3]>,
    n: usize,
    icc_profile_hash: Option<&stet_graphics::icc::ProfileHash>,
    icc_cache: Option<&IccCache>,
    intent: stet_graphics::icc::IccRenderingIntent,
    cull: Option<&ShadingCull>,
) -> bool {
    // Evaluate patch at grid points.
    // Use tensor-product evaluation when 16 control points are available (Type 7),
    // otherwise fall back to Coons blending (Type 6, 12 points).
    let mut grid: Vec<(f64, f64, DeviceColor, Vec<f64>)> = Vec::with_capacity((n + 1) * (n + 1));
    // Device-space companions to `grid`, populated only when culling, so a
    // triangle can be tested without re-running the CTM per vertex.
    let mut device: Vec<(f64, f64)> = Vec::new();
    if cull.is_some() {
        device.reserve((n + 1) * (n + 1));
    }
    let has_raw = !patch.raw_colors[0].is_empty();
    // Use per-grid-point ICC conversion when profile info is available
    let use_icc_interp = has_raw && icc_profile_hash.is_some() && icc_cache.is_some();

    for row in 0..=n {
        let v = row as f64 / n as f64;
        for col in 0..=n {
            let u = col as f64 / n as f64;
            let (x, y) = points[row * (n + 1) + col];
            if let Some(cull) = cull {
                device.push(cull.ctm.transform_point(x, y));
            }
            let raw = if has_raw {
                bilinear_raw(&patch.raw_colors, u, v)
            } else {
                vec![]
            };
            // When ICC profile is available, convert the interpolated raw
            // components at each grid point for accurate color rendering.
            // This interpolates in the source color space (e.g. ProPhoto RGB)
            // and converts per-grid-point, rather than interpolating pre-converted
            // sRGB values from only the 4 corners.
            let color = if use_icc_interp {
                if let Some((r, g, b)) = icc_cache.unwrap().convert_color_readonly_with_intent(
                    icc_profile_hash.unwrap(),
                    &raw,
                    intent,
                ) {
                    DeviceColor::from_rgb(r, g, b)
                } else {
                    bilinear_color(&patch.colors, u, v)
                }
            } else {
                bilinear_color(&patch.colors, u, v)
            };
            grid.push((x, y, color, raw));
        }
    }

    // Triangulate grid. Where a patch folds over itself the triangle painted
    // last shows, and the spec puts the part with the larger v on top, then
    // the larger u. Its control points are named p_ij, i stepping along u and
    // j along v, and the first side of the data runs p00 to p03, which is
    // along v. Here `u` follows that first side, so it is the spec's v, and
    // the grid is walked `col` by `col` with `row` inside.
    let cols = n + 1;
    let step = 1.0 / n as f64;
    // Which ways the triangles face: anticlockwise, clockwise.
    let mut faces = (false, false);
    let mut face = |a: &(f64, f64, DeviceColor, Vec<f64>),
                    b: &(f64, f64, DeviceColor, Vec<f64>),
                    c: &(f64, f64, DeviceColor, Vec<f64>)| {
        let turn = (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
        faces.0 |= turn > 0.0;
        faces.1 |= turn < 0.0;
    };
    for col in 0..n {
        for row in 0..n {
            let (u0, v0) = (col as f64 * step, row as f64 * step);
            let (u1, v1) = ((col + 1) as f64 * step, (row + 1) as f64 * step);
            let i00 = row * cols + col;
            let i10 = i00 + 1;
            let i01 = i00 + cols;
            let i11 = i01 + 1;

            // Drop triangles that cannot cover a pixel of the target before
            // paying for a `ShadingTriangle` — three vertices, each cloning a
            // colour and a component vector. `render_mesh_shading` performs
            // the identical rejection, so what survives is unchanged.
            let (keep_lower, keep_upper) = match cull {
                Some(cull) => (
                    !cull.rejects_triangle(device[i00], device[i10], device[i01]),
                    !cull.rejects_triangle(device[i10], device[i11], device[i01]),
                ),
                None => (true, true),
            };
            if !keep_lower && !keep_upper {
                continue;
            }

            let (x00, y00, c00, r00) = &grid[i00];
            let (x10, y10, c10, r10) = &grid[i10];
            let (x01, y01, c01, r01) = &grid[i01];
            let (x11, y11, c11, r11) = &grid[i11];

            use stet_graphics::device::ShadingVertex;
            if keep_lower {
                face(&grid[i00], &grid[i10], &grid[i01]);
                keys.push([(u0, v0), (u1, v0), (u0, v1)]);
                triangles.push(stet_graphics::device::ShadingTriangle {
                    v0: ShadingVertex {
                        x: *x00,
                        y: *y00,
                        color: c00.clone(),
                        raw_components: r00.clone(),
                    },
                    v1: ShadingVertex {
                        x: *x10,
                        y: *y10,
                        color: c10.clone(),
                        raw_components: r10.clone(),
                    },
                    v2: ShadingVertex {
                        x: *x01,
                        y: *y01,
                        color: c01.clone(),
                        raw_components: r01.clone(),
                    },
                });
            }
            if keep_upper {
                face(&grid[i10], &grid[i11], &grid[i01]);
                keys.push([(u1, v0), (u1, v1), (u0, v1)]);
                triangles.push(stet_graphics::device::ShadingTriangle {
                    v0: ShadingVertex {
                        x: *x10,
                        y: *y10,
                        color: c10.clone(),
                        raw_components: r10.clone(),
                    },
                    v1: ShadingVertex {
                        x: *x11,
                        y: *y11,
                        color: c11.clone(),
                        raw_components: r11.clone(),
                    },
                    v2: ShadingVertex {
                        x: *x01,
                        y: *y01,
                        color: c01.clone(),
                        raw_components: r01.clone(),
                    },
                });
            }
        }
    }
    faces.0 && faces.1
}

/// Evaluate a Coons patch at parameter (u, v).
/// The 12 control points define 4 cubic Bezier boundary curves.
fn eval_coons_patch(patch: &stet_graphics::device::ShadingPatch, u: f64, v: f64) -> (f64, f64) {
    let pts = &patch.points;
    if pts.len() < 12 {
        return (0.0, 0.0);
    }

    // Side 0 (bottom): pts[0..4], u goes 0→1
    // Side 1 (right): pts[3..7], v goes 0→1
    // Side 2 (top): pts[6..10], u goes 1→0 (reversed)
    // Side 3 (left): pts[9..12] + pts[0], v goes 1→0 (reversed)
    let c0 = eval_cubic_bezier(pts[0], pts[1], pts[2], pts[3], u);
    let c2 = eval_cubic_bezier(pts[6], pts[7], pts[8], pts[9], 1.0 - u);
    let d0 = eval_cubic_bezier(pts[0], pts[11], pts[10], pts[9], v);
    let d1 = eval_cubic_bezier(pts[3], pts[4], pts[5], pts[6], v);

    // Bilinear blending of corners
    let p00 = pts[0];
    let p10 = pts[3];
    let p01 = pts[9];
    let p11 = pts[6];
    let bx = (1.0 - u) * (1.0 - v) * p00.0
        + u * (1.0 - v) * p10.0
        + (1.0 - u) * v * p01.0
        + u * v * p11.0;
    let by = (1.0 - u) * (1.0 - v) * p00.1
        + u * (1.0 - v) * p10.1
        + (1.0 - u) * v * p01.1
        + u * v * p11.1;

    // Coons blending: S(u,v) = c(u,v) + d(u,v) - B(u,v)
    let x = (1.0 - v) * c0.0 + v * c2.0 + (1.0 - u) * d0.0 + u * d1.0 - bx;
    let y = (1.0 - v) * c0.1 + v * c2.1 + (1.0 - u) * d0.1 + u * d1.1 - by;

    (x, y)
}

/// Evaluate a Type 7 tensor-product patch at parameter (u, v).
///
/// Uses 16 control points arranged in a 4×4 grid, evaluated as a bicubic
/// Bernstein surface: S(u,v) = ΣΣ B_i(u) * B_j(v) * P_ij
///
/// The data (ISO 32000-1 §8.7.4.5.8, flag 0) runs round the edge, then
/// through the middle:
///   p00 p01 p02 p03 p13 p23 p33 p32 p31 p30 p20 p10  p11 p12 p22 p21
/// where p_ij is the spec's i along u and j along v, so `grid[r][c]` below
/// is p_rc. As in [`eval_coons_patch()`], this function's `u` follows the
/// first side, p00 to p03, and so is the spec's v; `subdivide_patch_to_triangles`
/// orders folds by it accordingly.
fn eval_tensor_patch(patch: &stet_graphics::device::ShadingPatch, u: f64, v: f64) -> (f64, f64) {
    let pts = &patch.points;

    // Map data indices to 4×4 grid [row][col].
    // pts[0..12] are boundary points around the perimeter (same as Type 6).
    // pts[12..16] are the 4 interior control points.
    let grid: [[usize; 4]; 4] = [[0, 1, 2, 3], [11, 12, 13, 4], [10, 15, 14, 5], [9, 8, 7, 6]];

    // Cubic Bernstein basis values
    let su = 1.0 - u;
    let bu = [su * su * su, 3.0 * su * su * u, 3.0 * su * u * u, u * u * u];
    let sv = 1.0 - v;
    let bv = [sv * sv * sv, 3.0 * sv * sv * v, 3.0 * sv * v * v, v * v * v];

    let mut x = 0.0;
    let mut y = 0.0;
    for j in 0..4 {
        for i in 0..4 {
            let w = bu[i] * bv[j];
            let p = pts[grid[j][i]];
            x += w * p.0;
            y += w * p.1;
        }
    }
    (x, y)
}

/// Evaluate a cubic Bezier curve at parameter t.
fn eval_cubic_bezier(
    p0: (f64, f64),
    p1: (f64, f64),
    p2: (f64, f64),
    p3: (f64, f64),
    t: f64,
) -> (f64, f64) {
    let s = 1.0 - t;
    let s2 = s * s;
    let t2 = t * t;
    let b0 = s2 * s;
    let b1 = 3.0 * s2 * t;
    let b2 = 3.0 * s * t2;
    let b3 = t2 * t;
    (
        b0 * p0.0 + b1 * p1.0 + b2 * p2.0 + b3 * p3.0,
        b0 * p0.1 + b1 * p1.1 + b2 * p2.1 + b3 * p3.1,
    )
}

/// Bilinear color interpolation across patch corners.
fn bilinear_color(colors: &[DeviceColor; 4], u: f64, v: f64) -> DeviceColor {
    let r = (1.0 - u) * (1.0 - v) * colors[0].r
        + u * (1.0 - v) * colors[1].r
        + (1.0 - u) * v * colors[3].r
        + u * v * colors[2].r;
    let g = (1.0 - u) * (1.0 - v) * colors[0].g
        + u * (1.0 - v) * colors[1].g
        + (1.0 - u) * v * colors[3].g
        + u * v * colors[2].g;
    let b = (1.0 - u) * (1.0 - v) * colors[0].b
        + u * (1.0 - v) * colors[1].b
        + (1.0 - u) * v * colors[3].b
        + u * v * colors[2].b;
    DeviceColor::from_rgb(r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0))
}

/// Bilinear interpolation of raw color components across patch corners.
fn bilinear_raw(raw_colors: &[Vec<f64>; 4], u: f64, v: f64) -> Vec<f64> {
    let n = raw_colors[0].len();
    let mut result = vec![0.0; n];
    for i in 0..n {
        result[i] = (1.0 - u) * (1.0 - v) * raw_colors[0][i]
            + u * (1.0 - v) * raw_colors[1][i]
            + (1.0 - u) * v * raw_colors[3][i]
            + u * v * raw_colors[2][i];
    }
    result
}

/// Pre-rasterize color stops into a 256-entry RGBA lookup table.
///
/// Each entry is linearly interpolated from the color stops. Used by the
/// direct-rasterization axial shading path to replace per-pixel stop search
/// with a single array lookup.
///
/// `transfer` applies to each entry before it is quantised.
fn build_gradient_lut(
    stops: &[stet_graphics::device::ColorStop],
    size: usize,
    transfer: Option<&TransferState>,
) -> Vec<[u8; 4]> {
    let size = size.max(2);
    let mut lut = vec![[0u8; 4]; size];
    if stops.is_empty() {
        return lut;
    }
    let mut si = 0usize; // current stop index
    let last = (size - 1) as f64;
    for (i, entry) in lut.iter_mut().enumerate() {
        let t = i as f64 / last;
        // Advance stop index
        while si + 1 < stops.len() && stops[si + 1].position < t {
            si += 1;
        }
        let (r, g, b) = if si + 1 >= stops.len() {
            let c = &stops[stops.len() - 1].color;
            (c.r, c.g, c.b)
        } else if t <= stops[si].position {
            let c = &stops[si].color;
            (c.r, c.g, c.b)
        } else {
            let t0 = stops[si].position;
            let t1 = stops[si + 1].position;
            let frac = if (t1 - t0).abs() < 1e-10 {
                0.0
            } else {
                (t - t0) / (t1 - t0)
            };
            let c0 = &stops[si].color;
            let c1 = &stops[si + 1].color;
            (
                c0.r + frac * (c1.r - c0.r),
                c0.g + frac * (c1.g - c0.g),
                c0.b + frac * (c1.b - c0.b),
            )
        };
        let (r, g, b) = transfer_rgb(transfer, (r, g, b));
        *entry = [unit_to_byte(r), unit_to_byte(g), unit_to_byte(b), 255];
    }
    lut
}

/// Build tiny-skia gradient stops from color stops.
///
/// tiny-skia interpolates linearly between stops, and a transfer function
/// is not linear, so under one the span between each pair of stops is
/// sampled at 1/255 steps of the gradient and each sample passed through
/// the function. A pair of stops at one position (a hard edge) stays one.
fn build_gradient_stops(
    stops: &[stet_graphics::device::ColorStop],
    transfer: Option<&TransferState>,
) -> Vec<stet_tiny_skia::GradientStop> {
    let stop = |position: f64, (r, g, b): (f64, f64, f64)| {
        let (r, g, b) = transfer_rgb(transfer, (r, g, b));
        stet_tiny_skia::GradientStop::new(
            position as f32,
            Color::from_rgba8(
                (r * 255.0).round().clamp(0.0, 255.0) as u8,
                (g * 255.0).round().clamp(0.0, 255.0) as u8,
                (b * 255.0).round().clamp(0.0, 255.0) as u8,
                255,
            ),
        )
    };
    let mut result = Vec::with_capacity(stops.len());
    for (i, s0) in stops.iter().enumerate() {
        let c0 = &s0.color;
        result.push(stop(s0.position, (c0.r, c0.g, c0.b)));
        if transfer.is_none() {
            continue;
        }
        let Some(s1) = stops.get(i + 1) else {
            break;
        };
        let span = s1.position - s0.position;
        let samples = (span * 255.0).ceil() as usize;
        let c1 = &s1.color;
        for k in 1..samples {
            let frac = k as f64 / samples as f64;
            result.push(stop(
                s0.position + frac * span,
                (
                    c0.r + frac * (c1.r - c0.r),
                    c0.g + frac * (c1.g - c0.g),
                    c0.b + frac * (c1.b - c0.b),
                ),
            ));
        }
    }
    result
}

/// Interpolate between color stops at a given position (0.0..=1.0).
fn interpolate_color_stops(
    stops: &[stet_graphics::device::ColorStop],
    position: f64,
) -> DeviceColor {
    if stops.is_empty() {
        return DeviceColor::from_gray(0.0);
    }
    if stops.len() == 1 || position <= stops[0].position {
        return stops[0].color.clone();
    }
    if position >= stops.last().unwrap().position {
        return stops.last().unwrap().color.clone();
    }

    // Find the two stops bracketing this position
    for i in 1..stops.len() {
        if position <= stops[i].position {
            return blend_stops(stops, i, position);
        }
    }

    stops.last().unwrap().color.clone()
}

/// The colour at `position` between stop `i - 1` and stop `i`.
fn blend_stops(stops: &[stet_graphics::device::ColorStop], i: usize, position: f64) -> DeviceColor {
    let t0 = stops[i - 1].position;
    let t1 = stops[i].position;
    let frac = if (t1 - t0).abs() < 1e-10 {
        0.0
    } else {
        (position - t0) / (t1 - t0)
    };
    let c0 = &stops[i - 1].color;
    let c1 = &stops[i].color;
    DeviceColor::from_rgb(
        (c0.r + frac * (c1.r - c0.r)).clamp(0.0, 1.0),
        (c0.g + frac * (c1.g - c0.g)).clamp(0.0, 1.0),
        (c0.b + frac * (c1.b - c0.b)).clamp(0.0, 1.0),
    )
}

/// Finds colours along a gradient for a run of pixels, each search starting
/// from the stops the last one ended between.
///
/// A gradient sampled from a function has dozens of stops, and neighbouring
/// pixels fall between the same two or the next two along; looking from the
/// first stop for every pixel was most of the cost of a radial gradient.
/// The colours are those of [`interpolate_color_stops`], which is still
/// what answers when the stops are out of order.
struct StopFinder<'a> {
    stops: &'a [stet_graphics::device::ColorStop],
    in_order: bool,
    last: usize,
}

impl<'a> StopFinder<'a> {
    fn new(stops: &'a [stet_graphics::device::ColorStop]) -> Self {
        StopFinder {
            stops,
            in_order: stops
                .windows(2)
                .all(|pair| pair[0].position <= pair[1].position),
            last: 1,
        }
    }

    fn color(&mut self, position: f64) -> DeviceColor {
        let stops = self.stops;
        // Within the stops, and a number: everything else is an end colour,
        // or the slow way's to decide.
        if !self.in_order
            || stops.len() < 2
            || !(position > stops[0].position && position < stops[stops.len() - 1].position)
        {
            return interpolate_color_stops(stops, position);
        }
        // The first stop not before `position`, as the slow way finds it.
        let mut i = self.last;
        while i > 1 && position <= stops[i - 1].position {
            i -= 1;
        }
        while position > stops[i].position {
            i += 1;
        }
        self.last = i;
        blend_stops(stops, i, position)
    }
}

/// Derive CMYK values from color stops at parameter t.
///
/// For DeviceCMYK shading color spaces the per-stop `raw_components` carry the
/// authoritative 4-channel CMYK values (already tint-transformed for
/// Separation/DeviceN with a CMYK alt) — those are interpolated directly.
///
/// For non-CMYK source color spaces (DeviceRGB, DeviceGray, CalRGB, CalGray,
/// ICCBased non-4) the interpolated sRGB color is round-tripped to CMYK via
/// the system CMYK ICC profile so the parallel CMYK buffer holds an accurate
/// representation. Falls back to PLRM `(1−r, 1−g, 1−b, 0)` when no system
/// profile is registered (e.g. `--no-icc`).
fn interpolate_cmyk_from_stops(
    stops: &[stet_graphics::device::ColorStop],
    cs: &ShadingColorSpace,
    t: f64,
    color: &DeviceColor,
    icc: Option<&IccCache>,
) -> (f64, f64, f64, f64) {
    let rgb_to_cmyk = |c: &DeviceColor| -> (f64, f64, f64, f64) {
        if let Some(cmyk) = icc.and_then(|i| i.convert_rgb_to_cmyk_readonly(c.r, c.g, c.b)) {
            (cmyk[0], cmyk[1], cmyk[2], cmyk[3])
        } else {
            (
                (1.0 - c.r).clamp(0.0, 1.0),
                (1.0 - c.g).clamp(0.0, 1.0),
                (1.0 - c.b).clamp(0.0, 1.0),
                0.0,
            )
        }
    };

    match cs {
        // Separation/DeviceN with a CMYK alternate carry tint-transformed CMYK
        // in `raw_components`, the same shape as DeviceCMYK — handle them on
        // the same path so spot-shading round-trips render identically.
        ShadingColorSpace::DeviceCMYK
        | ShadingColorSpace::Separation { .. }
        | ShadingColorSpace::DeviceN { .. } => {
            // Interpolate raw CMYK components from stops
            if stops.len() == 1 {
                let rc = &stops[0].raw_components;
                if rc.len() >= 4 {
                    return (rc[0], rc[1], rc[2], rc[3]);
                }
            }
            // Find surrounding stops and interpolate
            let mut lo = &stops[0];
            let mut hi = stops.last().unwrap();
            for i in 0..stops.len() - 1 {
                if stops[i + 1].position >= t {
                    lo = &stops[i];
                    hi = &stops[i + 1];
                    break;
                }
            }
            let span = hi.position - lo.position;
            let frac = if span > 1e-10 {
                (t - lo.position) / span
            } else {
                0.0
            };
            let frac = frac.clamp(0.0, 1.0);
            if lo.raw_components.len() >= 4 && hi.raw_components.len() >= 4 {
                (
                    lo.raw_components[0] + frac * (hi.raw_components[0] - lo.raw_components[0]),
                    lo.raw_components[1] + frac * (hi.raw_components[1] - lo.raw_components[1]),
                    lo.raw_components[2] + frac * (hi.raw_components[2] - lo.raw_components[2]),
                    lo.raw_components[3] + frac * (hi.raw_components[3] - lo.raw_components[3]),
                )
            } else {
                rgb_to_cmyk(color)
            }
        }
        _ => rgb_to_cmyk(color),
    }
}

/// Derive CMYK values from triangle mesh vertices using barycentric weights.
///
/// Mirrors [`interpolate_cmyk_from_stops`]: DeviceCMYK source spaces use the
/// per-vertex `raw_components`, non-CMYK spaces ICC-reverse the interpolated
/// sRGB color, and PLRM is the last-resort fallback.
#[expect(clippy::too_many_arguments)]
fn interpolate_cmyk_from_vertices(
    v0: &ShadingVertex,
    v1: &ShadingVertex,
    v2: &ShadingVertex,
    w0: f64,
    w1: f64,
    w2: f64,
    cs: &ShadingColorSpace,
    r: f64,
    g: f64,
    b: f64,
    icc: Option<&IccCache>,
) -> (f64, f64, f64, f64) {
    let rgb_to_cmyk = |r: f64, g: f64, b: f64| -> (f64, f64, f64, f64) {
        if let Some(cmyk) = icc.and_then(|i| i.convert_rgb_to_cmyk_readonly(r, g, b)) {
            (cmyk[0], cmyk[1], cmyk[2], cmyk[3])
        } else {
            (
                (1.0 - r).clamp(0.0, 1.0),
                (1.0 - g).clamp(0.0, 1.0),
                (1.0 - b).clamp(0.0, 1.0),
                0.0,
            )
        }
    };

    match cs {
        ShadingColorSpace::DeviceCMYK
        | ShadingColorSpace::Separation { .. }
        | ShadingColorSpace::DeviceN { .. } => {
            if v0.raw_components.len() >= 4
                && v1.raw_components.len() >= 4
                && v2.raw_components.len() >= 4
            {
                (
                    w0 * v0.raw_components[0]
                        + w1 * v1.raw_components[0]
                        + w2 * v2.raw_components[0],
                    w0 * v0.raw_components[1]
                        + w1 * v1.raw_components[1]
                        + w2 * v2.raw_components[1],
                    w0 * v0.raw_components[2]
                        + w1 * v1.raw_components[2]
                        + w2 * v2.raw_components[2],
                    w0 * v0.raw_components[3]
                        + w1 * v1.raw_components[3]
                        + w2 * v2.raw_components[3],
                )
            } else {
                rgb_to_cmyk(r, g, b)
            }
        }
        _ => rgb_to_cmyk(r, g, b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "ps-device")]
    use stet_graphics::color::DashPattern;
    use stet_graphics::device::{BgUcrState, HalftoneState, TransferState};

    /// A deterministic pseudo-random 12-point Coons patch.
    ///
    /// The twelve control points are drawn independently over `[-1, 1]` rather
    /// than being tied to the edges of a quad. Patches built by perturbing a
    /// square stay inside their own control points, which would leave
    /// `patch_hull_bbox_contains_the_coons_surface` passing for the wrong
    /// reason; unconstrained points reach the cases that actually escape.
    fn sample_coons_patch(seed: u64) -> stet_graphics::device::ShadingPatch {
        let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) as f64 / (1u64 << 31) as f64) * 2.0 - 1.0
        };
        stet_graphics::device::ShadingPatch {
            points: (0..12).map(|_| (next(), next())).collect(),
            colors: std::array::from_fn(|_| DeviceColor::from_rgb(0.5, 0.5, 0.5)),
            raw_colors: std::array::from_fn(|_| Vec::new()),
        }
    }

    /// Evaluate a 4x4 tensor net laid out `[j * 4 + i]` at `(u, v)`.
    fn eval_tensor_net(net: &[(f64, f64); 16], u: f64, v: f64) -> (f64, f64) {
        let su = 1.0 - u;
        let bu = [su * su * su, 3.0 * su * su * u, 3.0 * su * u * u, u * u * u];
        let sv = 1.0 - v;
        let bv = [sv * sv * sv, 3.0 * sv * sv * v, 3.0 * sv * v * v, v * v * v];
        let mut x = 0.0;
        let mut y = 0.0;
        for j in 0..4 {
            for i in 0..4 {
                let w = bu[i] * bv[j];
                x += w * net[j * 4 + i].0;
                y += w * net[j * 4 + i].1;
            }
        }
        (x, y)
    }

    /// The conversion is only a valid bound if it describes the same surface.
    #[test]
    fn coons_tensor_net_matches_coons_evaluation() {
        for seed in 0..32 {
            let patch = sample_coons_patch(seed);
            let net = coons_tensor_net(&patch.points);
            for iu in 0..=8 {
                for iv in 0..=8 {
                    let (u, v) = (iu as f64 / 8.0, iv as f64 / 8.0);
                    let (ex, ey) = eval_coons_patch(&patch, u, v);
                    let (tx, ty) = eval_tensor_net(&net, u, v);
                    assert!(
                        (ex - tx).abs() < 1e-9 && (ey - ty).abs() < 1e-9,
                        "seed {seed} at ({u}, {v}): coons ({ex}, {ey}) != tensor ({tx}, {ty})"
                    );
                }
            }
        }
    }

    /// A worked counterexample to the tempting shortcut of culling on the
    /// bounding box of a Coons patch's own twelve control points.
    ///
    /// Here the control points span x in [-0.9, 0.9], yet the surface reaches
    /// x = 1.44 — outside by 30% of the box's own width. Culling on that box
    /// would drop a patch with pixels to paint, which is why
    /// [`patch_hull_bbox()`] converts to the tensor net first.
    #[test]
    fn coons_surface_can_escape_its_boundary_control_points() {
        let patch = stet_graphics::device::ShadingPatch {
            points: vec![
                (-0.5, 0.7),
                (0.88, 0.05),
                (0.86, 0.28),
                (-0.9, -0.49),
                (0.9, 0.78),
                (0.01, 0.22),
                (-0.67, -0.6),
                (0.83, 0.68),
                (0.87, -0.7),
                (-0.53, -0.88),
                (0.8, 0.76),
                (0.74, 0.84),
            ],
            colors: std::array::from_fn(|_| DeviceColor::from_rgb(0.5, 0.5, 0.5)),
            raw_colors: std::array::from_fn(|_| Vec::new()),
        };
        let control_x_max = patch
            .points
            .iter()
            .fold(f64::NEG_INFINITY, |m, p| m.max(p.0));
        let (surface_x, _) = eval_coons_patch(&patch, 0.475, 0.45);
        assert!(
            surface_x > control_x_max + 0.5,
            "surface x {surface_x} should escape control-point max {control_x_max}"
        );

        // The tensor net, and so the hull bound, does contain it.
        let (_, _, hull_x_max, _) = patch_hull_bbox(&patch, &Matrix::identity()).unwrap();
        assert!(hull_x_max >= surface_x);
    }

    /// The whole point of the hull bound: no surface point may fall outside it,
    /// or culling would drop a patch that had pixels to paint.
    #[test]
    fn patch_hull_bbox_contains_the_coons_surface() {
        let ctm = Matrix {
            a: 90.0,
            b: 12.0,
            c: -7.0,
            d: -80.0,
            tx: 15.0,
            ty: 400.0,
        };
        for seed in 0..64 {
            let patch = sample_coons_patch(seed);
            let (x_min, y_min, x_max, y_max) = patch_hull_bbox(&patch, &ctm).unwrap();
            for iu in 0..=16 {
                for iv in 0..=16 {
                    let (u, v) = (iu as f64 / 16.0, iv as f64 / 16.0);
                    let (x, y) = eval_coons_patch(&patch, u, v);
                    let (dx, dy) = ctm.transform_point(x, y);
                    assert!(
                        dx >= x_min - 1e-9
                            && dx <= x_max + 1e-9
                            && dy >= y_min - 1e-9
                            && dy <= y_max + 1e-9,
                        "seed {seed} at ({u}, {v}): ({dx}, {dy}) outside \
                         ({x_min}, {y_min})-({x_max}, {y_max})"
                    );
                }
            }
        }
    }

    /// Culling must not change which triangles get painted, only which get
    /// built: what survives has to match what an unculled run would have had
    /// `render_mesh_shading` accept, triangle for triangle.
    #[test]
    fn triangle_culling_keeps_exactly_the_paintable_triangles() {
        let patch = sample_coons_patch(7);
        let ctm = Matrix {
            a: 100.0,
            b: 0.0,
            c: 0.0,
            d: 100.0,
            tx: 20.0,
            ty: 30.0,
        };
        let n = 16;

        let mut all = Vec::new();
        subdivide_patch_to_triangles(
            &patch,
            &patch_points(&patch, n),
            &mut all,
            &mut Vec::new(),
            n,
            None,
            None,
            stet_graphics::icc::IccRenderingIntent::RelativeColorimetric,
            None,
        );
        assert_eq!(all.len(), 2 * n * n);

        // A target the patch sits entirely inside keeps every triangle. The
        // patch reaches negative device coordinates, so the target has to
        // start there too.
        let wide = ShadingCull::new(ctm, -500.0, -500.0, 1.0, 1.0, 4000, 4000, 0.0).unwrap();
        let mut kept = Vec::new();
        subdivide_patch_to_triangles(
            &patch,
            &patch_points(&patch, n),
            &mut kept,
            &mut Vec::new(),
            n,
            None,
            None,
            stet_graphics::icc::IccRenderingIntent::RelativeColorimetric,
            Some(&wide),
        );
        assert_eq!(kept.len(), all.len());

        // A target far below the patch keeps nothing.
        let elsewhere = ShadingCull::new(ctm, 0.0, 3000.0, 1.0, 1.0, 200, 140, 0.0).unwrap();
        let mut none = Vec::new();
        subdivide_patch_to_triangles(
            &patch,
            &patch_points(&patch, n),
            &mut none,
            &mut Vec::new(),
            n,
            None,
            None,
            stet_graphics::icc::IccRenderingIntent::RelativeColorimetric,
            Some(&elsewhere),
        );
        assert!(none.is_empty());

        // A band-sized target keeps precisely the triangles that reach it.
        let band = ShadingCull::new(ctm, -200.0, 0.0, 1.0, 1.0, 600, 40, 0.0).unwrap();
        let mut banded = Vec::new();
        subdivide_patch_to_triangles(
            &patch,
            &patch_points(&patch, n),
            &mut banded,
            &mut Vec::new(),
            n,
            None,
            None,
            stet_graphics::icc::IccRenderingIntent::RelativeColorimetric,
            Some(&band),
        );
        let expected = all
            .iter()
            .filter(|tri| {
                !band.rejects_triangle(
                    ctm.transform_point(tri.v0.x, tri.v0.y),
                    ctm.transform_point(tri.v1.x, tri.v1.y),
                    ctm.transform_point(tri.v2.x, tri.v2.y),
                )
            })
            .count();
        assert_eq!(banded.len(), expected);
        assert!(
            !banded.is_empty() && banded.len() < all.len(),
            "band should keep some but not all of {} triangles, kept {}",
            all.len(),
            banded.len()
        );
    }

    #[cfg(feature = "ps-device")]
    #[test]
    fn test_create_device() {
        let dev = SkiaDevice::new(100, 100);
        assert_eq!(dev.page_size(), (100, 100));
    }

    #[cfg(feature = "ps-device")]
    #[test]
    fn test_fill_rect() {
        let mut dev = SkiaDevice::new(100, 100);
        let mut path = PsPath::new();
        path.segments.push(PathSegment::MoveTo(10.0, 10.0));
        path.segments.push(PathSegment::LineTo(90.0, 10.0));
        path.segments.push(PathSegment::LineTo(90.0, 90.0));
        path.segments.push(PathSegment::LineTo(10.0, 90.0));
        path.segments.push(PathSegment::ClosePath);

        let params = FillParams {
            color: DeviceColor::from_rgb(1.0, 0.0, 0.0),
            fill_rule: FillRule::NonZeroWinding,
            ctm: Matrix::identity(),
            is_text_glyph: false,
            overprint: false,
            overprint_mode: 0,
            opm_paired: false,
            painted_channels: 0,
            is_device_cmyk: false,
            spot_color: None,
            icc_color: None,
            rendering_intent: 0,
            transfer: TransferState::default(),
            halftone: HalftoneState::default(),
            bg_ucr: BgUcrState::default(),
            alpha: 1.0,
            blend_mode: 0,
            alpha_is_shape: false,
        };
        dev.fill_path(&path, &params);

        // Check that pixel at center is red
        let pixel = dev.pixmap().pixel(50, 50).unwrap();
        assert_eq!(pixel.red(), 255);
        assert_eq!(pixel.green(), 0);
        assert_eq!(pixel.blue(), 0);
    }

    #[cfg(feature = "ps-device")]
    #[test]
    fn test_stroke_line() {
        let mut dev = SkiaDevice::new(100, 100);
        let mut path = PsPath::new();
        path.segments.push(PathSegment::MoveTo(10.0, 50.0));
        path.segments.push(PathSegment::LineTo(90.0, 50.0));

        let params = StrokeParams {
            color: DeviceColor::from_rgb(0.0, 0.0, 1.0),
            line_width: 4.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 10.0,
            dash_pattern: DashPattern::solid(),
            ctm: Matrix::identity(),
            stroke_adjust: false,
            is_text_glyph: false,
            overprint: false,
            overprint_mode: 0,
            opm_paired: false,
            painted_channels: 0,
            is_device_cmyk: false,
            spot_color: None,
            icc_color: None,
            rendering_intent: 0,
            transfer: TransferState::default(),
            halftone: HalftoneState::default(),
            bg_ucr: BgUcrState::default(),
            alpha: 1.0,
            blend_mode: 0,
            alpha_is_shape: false,
        };
        dev.stroke_path(&path, &params);

        // Check that pixel on the line is blue
        let pixel = dev.pixmap().pixel(50, 50).unwrap();
        assert_eq!(pixel.blue(), 255);
    }

    #[cfg(feature = "ps-device")]
    #[test]
    fn test_clip() {
        let mut dev = SkiaDevice::new(100, 100);

        // Set clip to left half
        let mut clip_path = PsPath::new();
        clip_path.segments.push(PathSegment::MoveTo(0.0, 0.0));
        clip_path.segments.push(PathSegment::LineTo(50.0, 0.0));
        clip_path.segments.push(PathSegment::LineTo(50.0, 100.0));
        clip_path.segments.push(PathSegment::LineTo(0.0, 100.0));
        clip_path.segments.push(PathSegment::ClosePath);

        let clip_params = ClipParams {
            fill_rule: FillRule::NonZeroWinding,
            ctm: Matrix::identity(),
            stroke_params: None,
        };
        dev.clip_path(&clip_path, &clip_params);

        // Fill entire page with red
        let mut fill_path = PsPath::new();
        fill_path.segments.push(PathSegment::MoveTo(0.0, 0.0));
        fill_path.segments.push(PathSegment::LineTo(100.0, 0.0));
        fill_path.segments.push(PathSegment::LineTo(100.0, 100.0));
        fill_path.segments.push(PathSegment::LineTo(0.0, 100.0));
        fill_path.segments.push(PathSegment::ClosePath);

        let fill_params = FillParams {
            color: DeviceColor::from_rgb(1.0, 0.0, 0.0),
            fill_rule: FillRule::NonZeroWinding,
            ctm: Matrix::identity(),
            is_text_glyph: false,
            overprint: false,
            overprint_mode: 0,
            opm_paired: false,
            painted_channels: 0,
            is_device_cmyk: false,
            spot_color: None,
            icc_color: None,
            rendering_intent: 0,
            transfer: TransferState::default(),
            halftone: HalftoneState::default(),
            bg_ucr: BgUcrState::default(),
            alpha: 1.0,
            blend_mode: 0,
            alpha_is_shape: false,
        };
        dev.fill_path(&fill_path, &fill_params);

        // Left half should be red
        let left_pixel = dev.pixmap().pixel(25, 50).unwrap();
        assert_eq!(left_pixel.red(), 255);

        // Right half should still be unpainted: clear, until `show_page`
        // puts the page on paper
        let right_pixel = dev.pixmap().pixel(75, 50).unwrap();
        assert_eq!(right_pixel.alpha(), 0);
    }

    #[cfg(feature = "ps-device")]
    #[test]
    fn test_erase_page() {
        let mut dev = SkiaDevice::new(100, 100);
        // Fill with red
        let mut path = PsPath::new();
        path.segments.push(PathSegment::MoveTo(0.0, 0.0));
        path.segments.push(PathSegment::LineTo(100.0, 0.0));
        path.segments.push(PathSegment::LineTo(100.0, 100.0));
        path.segments.push(PathSegment::LineTo(0.0, 100.0));
        path.segments.push(PathSegment::ClosePath);
        let params = FillParams {
            color: DeviceColor::from_rgb(1.0, 0.0, 0.0),
            fill_rule: FillRule::NonZeroWinding,
            ctm: Matrix::identity(),
            is_text_glyph: false,
            overprint: false,
            overprint_mode: 0,
            opm_paired: false,
            painted_channels: 0,
            is_device_cmyk: false,
            spot_color: None,
            icc_color: None,
            rendering_intent: 0,
            transfer: TransferState::default(),
            halftone: HalftoneState::default(),
            bg_ucr: BgUcrState::default(),
            alpha: 1.0,
            blend_mode: 0,
            alpha_is_shape: false,
        };
        dev.fill_path(&path, &params);

        dev.erase_page();

        // Should be clear again
        let pixel = dev.pixmap().pixel(50, 50).unwrap();
        assert_eq!(pixel.alpha(), 0);
    }

    #[cfg(feature = "ps-device")]
    #[test]
    fn test_show_page() {
        let mut dev = SkiaDevice::new(10, 10);
        let path = std::env::temp_dir().join("stet_test_output.png");
        let path_str = path.to_string_lossy();
        let result = dev.show_page(&path_str);
        assert!(result.is_ok());
        assert!(path.exists());
        std::fs::remove_file(&path).ok();
    }

    #[cfg(feature = "ps-device")]
    #[test]
    fn test_transform() {
        let mut dev = SkiaDevice::new(200, 200);
        // Draw at origin with a translate transform
        let mut path = PsPath::new();
        path.segments.push(PathSegment::MoveTo(0.0, 0.0));
        path.segments.push(PathSegment::LineTo(10.0, 0.0));
        path.segments.push(PathSegment::LineTo(10.0, 10.0));
        path.segments.push(PathSegment::LineTo(0.0, 10.0));
        path.segments.push(PathSegment::ClosePath);

        let params = FillParams {
            color: DeviceColor::from_rgb(0.0, 1.0, 0.0),
            fill_rule: FillRule::NonZeroWinding,
            ctm: Matrix::translate(100.0, 100.0),
            is_text_glyph: false,
            overprint: false,
            overprint_mode: 0,
            opm_paired: false,
            painted_channels: 0,
            is_device_cmyk: false,
            spot_color: None,
            icc_color: None,
            rendering_intent: 0,
            transfer: TransferState::default(),
            halftone: HalftoneState::default(),
            bg_ucr: BgUcrState::default(),
            alpha: 1.0,
            blend_mode: 0,
            alpha_is_shape: false,
        };
        dev.fill_path(&path, &params);

        // Pixel at translated location should be green
        let pixel = dev.pixmap().pixel(105, 105).unwrap();
        assert_eq!(pixel.green(), 255);
        assert_eq!(pixel.red(), 0);
    }

    fn make_test_fill_at(x: f64, y: f64, w: f64, h: f64) -> DisplayElement {
        let mut path = PsPath::new();
        path.segments.push(PathSegment::MoveTo(x, y));
        path.segments.push(PathSegment::LineTo(x + w, y));
        path.segments.push(PathSegment::LineTo(x + w, y + h));
        path.segments.push(PathSegment::LineTo(x, y + h));
        path.segments.push(PathSegment::ClosePath);
        DisplayElement::Fill {
            path,
            params: FillParams {
                color: DeviceColor::from_rgb(0.0, 0.0, 0.0),
                fill_rule: FillRule::NonZeroWinding,
                ctm: Matrix::identity(),
                is_text_glyph: false,
                overprint: false,
                overprint_mode: 0,
                opm_paired: false,
                painted_channels: 0,
                is_device_cmyk: false,
                spot_color: None,
                icc_color: None,
                rendering_intent: 0,
                transfer: TransferState::default(),
                halftone: HalftoneState::default(),
                bg_ucr: BgUcrState::default(),
                alpha: 1.0,
                blend_mode: 0,
                alpha_is_shape: false,
            },
        }
    }

    #[test]
    fn test_render_to_rgba_transparent_background_keeps_unpainted_area_clear() {
        let mut list = DisplayList::new();
        list.push(make_test_fill_at(0.0, 0.0, 10.0, 20.0)); // left half of a 20×20 page
        let pixel = |data: &[u8], x: usize, y: usize| {
            let i = (y * 20 + x) * 4;
            [data[i], data[i + 1], data[i + 2], data[i + 3]]
        };

        let paper = render_to_rgba(&list, 20, 20, 72.0, None, false);
        assert_eq!(pixel(&paper, 15, 10), [255, 255, 255, 255]);

        let clear = render_to_rgba_with_background(
            &list,
            20,
            20,
            72.0,
            None,
            false,
            &LayerSet::new(),
            PageBackground::Transparent,
        );
        assert_eq!(pixel(&clear, 15, 10), [0, 0, 0, 0]);
        assert_eq!(pixel(&clear, 5, 10), [0, 0, 0, 255]);
    }

    /// The device's own pixmap, which only the direct paint methods draw
    /// into (`replay_to_device`, for `flushpage`), starts clear and is
    /// erased clear, whatever the background: `show_page` puts it on paper.
    /// Erasing it to white used to leave every page but the first opaque
    /// under `--transparent`, and blend modes blending with the paper.
    #[cfg(feature = "ps-device")]
    #[test]
    fn test_skia_device_pixmap_starts_and_is_erased_clear() {
        for background in [PageBackground::White, PageBackground::Transparent] {
            let mut device = SkiaDevice::new(200, 200);
            device.set_page_background(background);

            device.ensure_full_pixmap();
            assert_eq!(
                device.pixmap().pixel(0, 0).map(|p| p.alpha()),
                Some(0),
                "the first page starts clear"
            );

            // What the interpreter does between one showpage and the next.
            device.erase_page();
            assert_eq!(
                device.pixmap().pixel(0, 0).map(|p| p.alpha()),
                Some(0),
                "a page erased for the next showpage must stay clear"
            );
        }
    }

    #[test]
    fn test_unpremultiply_restores_straight_alpha() {
        let mut data = [100u8, 50, 0, 128, 10, 20, 30, 0, 1, 2, 3, 255];
        unpremultiply(&mut data);
        assert_eq!(data, [199, 100, 0, 128, 0, 0, 0, 0, 1, 2, 3, 255]);
    }

    #[test]
    fn test_compute_paint_bounds_two_fills() {
        let mut list = DisplayList::new();
        list.push(make_test_fill_at(10.0, 20.0, 30.0, 40.0)); // [10..40, 20..60]
        list.push(make_test_fill_at(100.0, 50.0, 50.0, 25.0)); // [100..150, 50..75]

        let bounds = compute_paint_bounds(&list, 72.0).expect("expected union bounds");
        assert!(
            (bounds.x_min - 10.0).abs() < 1e-9,
            "x_min was {}",
            bounds.x_min
        );
        assert!(
            (bounds.y_min - 20.0).abs() < 1e-9,
            "y_min was {}",
            bounds.y_min
        );
        assert!(
            (bounds.x_max - 150.0).abs() < 1e-9,
            "x_max was {}",
            bounds.x_max
        );
        assert!(
            (bounds.y_max - 75.0).abs() < 1e-9,
            "y_max was {}",
            bounds.y_max
        );
    }

    #[test]
    fn test_compute_paint_bounds_empty_list() {
        let list = DisplayList::new();
        assert!(compute_paint_bounds(&list, 72.0).is_none());
    }

    #[test]
    fn test_compute_paint_bounds_only_clip_returns_none() {
        let mut list = DisplayList::new();
        list.push(DisplayElement::InitClip);
        // Clip / InitClip / ErasePage are skipped (return None from
        // precompute_full_bboxes), so a list of only clip ops yields no bounds.
        assert!(compute_paint_bounds(&list, 72.0).is_none());
    }

    #[test]
    fn test_rasterize_mask_anchors_to_paint_bounds() {
        use stet_graphics::display_list::{SoftMaskParams, SoftMaskSubtype};

        // A 50×40 white fill at page coords (200, 300)..(250, 340).
        // Mask paint bounds in device units: x [200..250], y [300..340].
        let mut mask = DisplayList::new();
        let mut path = PsPath::new();
        path.segments.push(PathSegment::MoveTo(200.0, 300.0));
        path.segments.push(PathSegment::LineTo(250.0, 300.0));
        path.segments.push(PathSegment::LineTo(250.0, 340.0));
        path.segments.push(PathSegment::LineTo(200.0, 340.0));
        path.segments.push(PathSegment::ClosePath);
        mask.push(DisplayElement::Fill {
            path,
            params: FillParams {
                color: DeviceColor::from_rgb(1.0, 1.0, 1.0),
                fill_rule: FillRule::NonZeroWinding,
                ctm: Matrix::identity(),
                is_text_glyph: false,
                overprint: false,
                overprint_mode: 0,
                opm_paired: false,
                painted_channels: 0,
                is_device_cmyk: false,
                spot_color: None,
                icc_color: None,
                rendering_intent: 0,
                transfer: TransferState::default(),
                halftone: HalftoneState::default(),
                bg_ucr: BgUcrState::default(),
                alpha: 1.0,
                blend_mode: 0,
                alpha_is_shape: false,
            },
        });

        let params = SoftMaskParams {
            subtype: SoftMaskSubtype::Luminosity,
            // Form bbox; intentionally tighter than paint bounds — the
            // raster should follow paint bounds, not this.
            bbox: [0.0, 0.0, 100.0, 100.0],
            backdrop_color: None, // black backdrop → out-of-bounds value = 0
            transfer_invert: false,
            has_nested_mask_scope: false,
            parent_clip_bbox: None,
        };

        let raster = rasterize_mask(
            &mask,
            &params,
            None,
            false,
            72.0,
            1.0,
            1.0,
            &LayerSet::new(),
            None,
            None,
            None,
        )
        .expect("expected raster");

        // Origin must be at (or just before) the paint bounds, with the
        // 1-pixel AA pad.
        assert_eq!(raster.origin_x, 199);
        assert_eq!(raster.origin_y, 299);
        // Width / height = paint bounds + 2 pixels of pad (1 each side).
        assert_eq!(raster.width, 52);
        assert_eq!(raster.height, 42);
        assert_eq!(raster.scale_x, 1.0);
        assert_eq!(raster.scale_y, 1.0);

        // The raster should be non-zero somewhere inside the painted region.
        // Sample the center of the painted area: page (225, 320) → mask
        // index (225 - 199, 320 - 299) = (26, 21).
        let mx = 225 - raster.origin_x;
        let my = 320 - raster.origin_y;
        assert!(mx >= 0 && (mx as u32) < raster.width);
        assert!(my >= 0 && (my as u32) < raster.height);
        let center_value = raster.data[(my as usize) * raster.width as usize + mx as usize];
        assert_eq!(
            center_value, 255,
            "center of painted mask should be opaque white (lum=255)"
        );

        // A point outside the paint bounds (page (300, 320)) maps to mask
        // index (101, 21) which is outside the raster width — sampling
        // there should fall back to out_of_bounds_mask_value(params) = 0.
        let mx_out = 300 - raster.origin_x;
        let in_bounds = mx_out >= 0 && (mx_out as u32) < raster.width;
        assert!(!in_bounds, "page x=300 should be outside the mask raster");
        assert_eq!(
            out_of_bounds_mask_value(&params),
            0,
            "black backdrop → out-of-bounds = 0"
        );
    }

    #[test]
    fn test_band_local_to_mask_formula() {
        // Verify the band-local → page-pixel → mask-index arithmetic for
        // several band offsets. This is the highest-risk part of Step 4
        // because it bridges three coordinate systems:
        //
        //   band-local pixel (x, y)
        //     + (crop_x, crop_y)            → soft-mask offset within band
        //     + (vp_x_pixels, vp_y_pixels)  → page-pixel position
        //     - (origin_x, origin_y)        → mask raster index

        // Mask raster anchored at page-pixel (200, 300).
        let raster_origin_x = 200i32;
        let raster_origin_y = 300i32;

        // Helper that runs the formula from render_soft_masked.
        let sample = |vp_x_dev: f32,
                      vp_y_dev: f32,
                      scale: f32,
                      crop_x: i32,
                      crop_y: i32,
                      x: i32,
                      y: i32|
         -> (i32, i32) {
            let vp_x_pixels = (vp_x_dev * scale).round() as i32;
            let vp_y_pixels = (vp_y_dev * scale).round() as i32;
            let page_x = vp_x_pixels + crop_x + x;
            let page_y = vp_y_pixels + crop_y + y;
            let mx = page_x - raster_origin_x;
            let my = page_y - raster_origin_y;
            (mx, my)
        };

        // Case 1: band starts at page Y=0 (top band of page).
        // vp_y=0, scale=1. The soft-mask top-left page (220, 310) must
        // map to mask index (20, 10).
        // crop_x = floor((220 - 0) * 1) = 220, crop_y = floor((310 - 0) * 1) = 310
        let (mx, my) = sample(0.0, 0.0, 1.0, 220, 310, 0, 0);
        assert_eq!((mx, my), (20, 10), "top band: smask top-left");

        // 5 pixels into the smask region (band-local): page (225, 315)
        let (mx, my) = sample(0.0, 0.0, 1.0, 220, 310, 5, 5);
        assert_eq!((mx, my), (25, 15), "top band: 5px into smask");

        // Case 2: band starts at page Y=400. The smask region [310..340]
        // doesn't intersect this band — covered by the early-return path.
        // But test a band that DOES intersect the smask, e.g. starting at
        // Y=305. Then page-Y 310 is band-local Y=5.
        // vp_y_pixels = round(305 * 1) = 305
        // crop_y = floor((310 - 305) * 1) = 5  (band-local)
        // For content y=0 (band-local), page_y = 305 + 5 + 0 = 310 ✓
        let (mx, my) = sample(0.0, 305.0, 1.0, 220, 5, 0, 0);
        assert_eq!((mx, my), (20, 10), "mid band: smask top-left");

        // Case 3: viewport rendering at scale 2. vp_x=100.0, vp_y=150.0,
        // scale=2. Page pixel offset = (200, 300). The smask region
        // [220..270] in device units = [440..540] in page-pixels at scale 2.
        // But the mask raster was built at scale 1, so this is a
        // SCALE-MISMATCH case — the cache would invalidate and rebuild.
        // We're not testing the rebuild, just that the formula computes
        // the right page-pixel coords:
        //   vp_x_pixels = round(100 * 2) = 200
        //   smask in band: page (440..540), band-local (240..340)
        //   crop_x = max(0, floor((220 - 100) * 2)) = 240
        //   For x=0 (band-local), page_x = 200 + 240 + 0 = 440 ✓
        let vp_x_pixels = (100.0_f32 * 2.0).round() as i32;
        let crop_x = ((220.0_f32 - 100.0) * 2.0).floor() as i32;
        let page_x_for_x_zero = vp_x_pixels + crop_x;
        assert_eq!(page_x_for_x_zero, 440, "viewport scale-2: page-x at x=0");
    }

    // --- fills whose path encloses no area ---

    fn path_of(segments: Vec<PathSegment>) -> PsPath {
        PsPath { segments }
    }

    /// The end points of each line in a path of `MoveTo` / `LineTo` pairs.
    fn line_ends(path: &PsPath) -> Vec<((f64, f64), (f64, f64))> {
        path.segments
            .chunks(2)
            .map(|pair| match pair {
                [PathSegment::MoveTo(x0, y0), PathSegment::LineTo(x1, y1)] => {
                    ((*x0, *y0), (*x1, *y1))
                }
                other => panic!("not a line: {other:?}"),
            })
            .collect()
    }

    fn assert_line(path: &PsPath, from: (f64, f64), to: (f64, f64)) {
        let ends = line_ends(path);
        assert_eq!(ends.len(), 1, "one line, got {ends:?}");
        let close = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).hypot(a.1 - b.1) < 1e-6;
        let (a, b) = ends[0];
        assert!(
            (close(a, from) && close(b, to)) || (close(a, to) && close(b, from)),
            "line {a:?} to {b:?}, wanted {from:?} to {to:?}"
        );
    }

    #[test]
    fn a_rectangle_of_no_height_is_one_line() {
        // `10 50 180 0 re`: a PDF table rule.
        let split = split_zero_area(&path_of(vec![
            PathSegment::MoveTo(10.0, 50.0),
            PathSegment::LineTo(190.0, 50.0),
            PathSegment::LineTo(190.0, 50.0),
            PathSegment::LineTo(10.0, 50.0),
            PathSegment::ClosePath,
        ]))
        .expect("no area");
        assert_line(&split.lines, (10.0, 50.0), (190.0, 50.0));
        assert!(split.rest.segments.is_empty());
    }

    #[test]
    fn a_sloped_line_left_open_is_one_line() {
        // `moveto lineto fill`: the fill closes it back along itself.
        let split = split_zero_area(&path_of(vec![
            PathSegment::MoveTo(10.0, 20.0),
            PathSegment::LineTo(110.0, 40.0),
        ]))
        .expect("no area");
        assert_line(&split.lines, (10.0, 20.0), (110.0, 40.0));
    }

    #[test]
    fn points_along_one_line_in_any_order_are_one_line() {
        // Out to the far end, back to the middle, then home.
        let split = split_zero_area(&path_of(vec![
            PathSegment::MoveTo(0.0, 0.0),
            PathSegment::LineTo(90.0, 30.0),
            PathSegment::LineTo(30.0, 10.0),
            PathSegment::LineTo(-30.0, -10.0),
            PathSegment::ClosePath,
        ]))
        .expect("no area");
        assert_line(&split.lines, (-30.0, -10.0), (90.0, 30.0));
    }

    #[test]
    fn a_curve_out_and_back_is_the_curve_once() {
        let split = split_zero_area(&path_of(vec![
            PathSegment::MoveTo(10.0, 60.0),
            PathSegment::CurveTo {
                x1: 60.0,
                y1: 100.0,
                x2: 140.0,
                y2: 100.0,
                x3: 190.0,
                y3: 60.0,
            },
            PathSegment::CurveTo {
                x1: 140.0,
                y1: 100.0,
                x2: 60.0,
                y2: 100.0,
                x3: 10.0,
                y3: 60.0,
            },
            PathSegment::ClosePath,
        ]))
        .expect("no area");
        assert!(split.rest.segments.is_empty());
        assert!(
            matches!(
                split.lines.segments[..],
                [
                    PathSegment::MoveTo(10.0, 60.0),
                    PathSegment::CurveTo {
                        x1: 60.0,
                        y1: 100.0,
                        x2: 140.0,
                        y2: 100.0,
                        x3: 190.0,
                        y3: 60.0
                    }
                ]
            ),
            "{:?}",
            split.lines.segments
        );
    }

    #[test]
    fn a_curve_closed_by_its_chord_has_area() {
        assert!(
            split_zero_area(&path_of(vec![
                PathSegment::MoveTo(10.0, 60.0),
                PathSegment::CurveTo {
                    x1: 60.0,
                    y1: 100.0,
                    x2: 140.0,
                    y2: 100.0,
                    x3: 190.0,
                    y3: 60.0,
                },
                PathSegment::ClosePath,
            ]))
            .is_none()
        );
    }

    #[test]
    fn a_curve_with_its_control_points_on_one_line_is_a_line() {
        let split = split_zero_area(&path_of(vec![
            PathSegment::MoveTo(10.0, 60.0),
            PathSegment::CurveTo {
                x1: 70.0,
                y1: 60.0,
                x2: 130.0,
                y2: 60.0,
                x3: 190.0,
                y3: 60.0,
            },
        ]))
        .expect("no area");
        assert_line(&split.lines, (10.0, 60.0), (190.0, 60.0));
    }

    #[test]
    fn a_bent_line_out_and_back_is_its_first_half() {
        let split = split_zero_area(&path_of(vec![
            PathSegment::MoveTo(10.0, 20.0),
            PathSegment::LineTo(100.0, 80.0),
            PathSegment::LineTo(190.0, 20.0),
            PathSegment::LineTo(100.0, 80.0),
            PathSegment::ClosePath,
        ]))
        .expect("no area");
        assert!(
            matches!(
                split.lines.segments[..],
                [
                    PathSegment::MoveTo(10.0, 20.0),
                    PathSegment::LineTo(100.0, 80.0),
                    PathSegment::LineTo(190.0, 20.0)
                ]
            ),
            "{:?}",
            split.lines.segments
        );
    }

    #[test]
    fn a_bow_tie_has_area() {
        // Its two halves wind opposite ways, so the areas sum to nothing,
        // but it is a shape and is filled as one.
        assert!(
            split_zero_area(&path_of(vec![
                PathSegment::MoveTo(0.0, 0.0),
                PathSegment::LineTo(10.0, 10.0),
                PathSegment::LineTo(10.0, 0.0),
                PathSegment::LineTo(0.0, 10.0),
                PathSegment::ClosePath,
            ]))
            .is_none()
        );
    }

    #[test]
    fn a_thin_shape_and_a_single_point_are_left_to_the_fill() {
        assert!(
            split_zero_area(&path_of(vec![
                PathSegment::MoveTo(10.0, 50.0),
                PathSegment::LineTo(190.0, 50.0),
                PathSegment::LineTo(190.0, 50.01),
                PathSegment::LineTo(10.0, 50.01),
                PathSegment::ClosePath,
            ]))
            .is_none()
        );
        assert!(
            split_zero_area(&path_of(vec![
                PathSegment::MoveTo(10.0, 50.0),
                PathSegment::ClosePath,
            ]))
            .is_none()
        );
    }

    #[test]
    fn a_line_carried_through_a_matrix_and_back_still_has_no_area() {
        // The way back misses the way out by a rounding error.
        let split = split_zero_area(&path_of(vec![
            PathSegment::MoveTo(1234.5, 678.25),
            PathSegment::LineTo(1500.125, 900.5),
            PathSegment::LineTo(1234.5 + 3e-11, 678.25 - 2e-11),
        ]))
        .expect("no area");
        assert_line(&split.lines, (1234.5, 678.25), (1500.125, 900.5));
    }

    #[test]
    fn only_the_subpaths_of_no_area_are_taken_out() {
        let triangle = [
            PathSegment::MoveTo(10.0, 10.0),
            PathSegment::LineTo(60.0, 10.0),
            PathSegment::LineTo(35.0, 40.0),
            PathSegment::ClosePath,
        ];
        let mut segments = triangle.to_vec();
        segments.extend([
            PathSegment::MoveTo(60.0, 10.0),
            PathSegment::LineTo(190.0, 40.0),
            PathSegment::ClosePath,
        ]);
        segments.extend(triangle.iter().cloned());
        let split = split_zero_area(&path_of(segments)).expect("one subpath of no area");
        assert_line(&split.lines, (60.0, 10.0), (190.0, 40.0));
        assert_eq!(split.rest.segments.len(), 8, "both triangles kept");
    }

    #[test]
    fn a_subpath_that_starts_where_one_of_no_area_closed_keeps_its_start() {
        // 4778.pdf: an arrowhead drawn as a line of no area, closed, and
        // then a triangle with no `MoveTo` of its own.
        let split = split_zero_area(&path_of(vec![
            PathSegment::MoveTo(96.0, 39.0),
            PathSegment::LineTo(96.0, 32.0),
            PathSegment::LineTo(96.0, 39.0),
            PathSegment::ClosePath,
            PathSegment::LineTo(99.0, 35.0),
            PathSegment::LineTo(96.0, 32.0),
            PathSegment::LineTo(96.0, 39.0),
            PathSegment::ClosePath,
        ]))
        .expect("one subpath of no area");
        assert_line(&split.lines, (96.0, 32.0), (96.0, 39.0));
        assert!(
            matches!(
                split.rest.segments[..],
                [
                    PathSegment::MoveTo(96.0, 39.0),
                    PathSegment::LineTo(99.0, 35.0),
                    PathSegment::LineTo(96.0, 32.0),
                    PathSegment::LineTo(96.0, 39.0),
                    PathSegment::ClosePath
                ]
            ),
            "{:?}",
            split.rest.segments
        );
    }

    #[test]
    fn lines_laid_over_each_other_are_drawn_once() {
        // zeroline.ps: a line, and a shorter one along part of it; then
        // one that runs on past its end, and one apart from all three.
        let split = split_zero_area(&path_of(vec![
            PathSegment::MoveTo(0.0, 0.0),
            PathSegment::LineTo(100.0, 100.0),
            PathSegment::MoveTo(20.0, 20.0),
            PathSegment::LineTo(70.0, 70.0),
            PathSegment::MoveTo(130.0, 130.0),
            PathSegment::LineTo(90.0, 90.0),
            PathSegment::MoveTo(200.0, 200.0),
            PathSegment::LineTo(210.0, 210.0),
            // The same slope, on another line.
            PathSegment::MoveTo(0.0, 5.0),
            PathSegment::LineTo(100.0, 105.0),
        ]))
        .expect("no area");
        let close = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).hypot(a.1 - b.1) < 1e-6;
        let ends = line_ends(&split.lines);
        assert_eq!(ends.len(), 3, "{ends:?}");
        for (from, to) in [
            ((0.0, 0.0), (130.0, 130.0)),
            ((200.0, 200.0), (210.0, 210.0)),
            ((0.0, 5.0), (100.0, 105.0)),
        ] {
            assert!(
                ends.iter().any(|&(a, b)| close(a, from) && close(b, to)),
                "no line {from:?} to {to:?} in {ends:?}"
            );
        }
    }

    #[test]
    fn a_glyph_gets_no_lines() {
        // A font's outlines carry stray contours of no area.
        let stray = path_of(vec![
            PathSegment::MoveTo(10.0, 20.0),
            PathSegment::LineTo(110.0, 40.0),
            PathSegment::ClosePath,
        ]);
        let DisplayElement::Fill { path, mut params } = fill(stray, 1.0, 0) else {
            unreachable!()
        };
        assert!(zero_area_lines(&path, &params).is_some());
        params.is_text_glyph = true;
        assert!(zero_area_lines(&path, &params).is_none());
    }

    // --- obscured-fill skip (§ GWG reference-under-test pattern) ---

    fn x_path() -> PsPath {
        let mut p = PsPath::new();
        p.segments.push(PathSegment::MoveTo(10.0, 10.0));
        p.segments.push(PathSegment::LineTo(20.0, 20.0));
        p.segments.push(PathSegment::LineTo(30.0, 10.0));
        p.segments.push(PathSegment::LineTo(20.0, 0.0));
        p.segments.push(PathSegment::ClosePath);
        p
    }

    fn x_path_perturbed() -> PsPath {
        // Same shape, sub-unit rounding — stand-in for GWG's 0.001-unit
        // coordinate drift between duplicated path emissions.
        let mut p = PsPath::new();
        p.segments.push(PathSegment::MoveTo(10.001, 10.0));
        p.segments.push(PathSegment::LineTo(20.0, 19.999));
        p.segments.push(PathSegment::LineTo(30.002, 10.001));
        p.segments.push(PathSegment::LineTo(19.999, 0.0));
        p.segments.push(PathSegment::ClosePath);
        p
    }

    fn fill(path: PsPath, alpha: f64, blend: u8) -> DisplayElement {
        DisplayElement::Fill {
            path,
            params: FillParams {
                color: DeviceColor::from_rgb(0.0, 0.0, 0.0),
                fill_rule: FillRule::NonZeroWinding,
                ctm: Matrix::identity(),
                is_text_glyph: false,
                overprint: false,
                overprint_mode: 0,
                opm_paired: false,
                painted_channels: 0,
                is_device_cmyk: false,
                spot_color: None,
                icc_color: None,
                rendering_intent: 0,
                transfer: TransferState::default(),
                halftone: HalftoneState::default(),
                bg_ucr: BgUcrState::default(),
                alpha,
                blend_mode: blend,
                alpha_is_shape: false,
            },
        }
    }

    fn rect_path(x0: f64, y0: f64, x1: f64, y1: f64) -> PsPath {
        let mut p = PsPath::new();
        p.segments.push(PathSegment::MoveTo(x0, y0));
        p.segments.push(PathSegment::LineTo(x1, y0));
        p.segments.push(PathSegment::LineTo(x1, y1));
        p.segments.push(PathSegment::LineTo(x0, y1));
        p.segments.push(PathSegment::ClosePath);
        p
    }

    fn clip_elem(path: PsPath) -> DisplayElement {
        DisplayElement::Clip {
            path,
            params: ClipParams {
                fill_rule: FillRule::NonZeroWinding,
                ctm: Matrix::identity(),
                stroke_params: None,
            },
        }
    }

    fn group_elem(
        inner: Vec<DisplayElement>,
        bbox: [f64; 4],
        isolated: bool,
        alpha: f64,
        blend: u8,
    ) -> DisplayElement {
        let mut dl = DisplayList::new();
        for e in inner {
            dl.push(e);
        }
        DisplayElement::Group {
            elements: dl,
            params: stet_graphics::display_list::GroupParams {
                bbox,
                isolated,
                knockout: false,
                blend_mode: blend,
                alpha,
                color_space: stet_graphics::display_list::GroupColorSpace::Inherited,
            },
        }
    }

    fn dl(elements: Vec<DisplayElement>) -> DisplayList {
        let mut d = DisplayList::new();
        for e in elements {
            d.push(e);
        }
        d
    }

    /// A page-sink factory that keeps the last page's RGBA for inspection.
    #[cfg(feature = "ps-device")]
    struct CaptureSinkFactory(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    #[cfg(feature = "ps-device")]
    struct CaptureSink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    #[cfg(feature = "ps-device")]
    impl stet_graphics::device::PageSink for CaptureSink {
        fn begin_page(&mut self, _width: u32, _height: u32) -> Result<(), String> {
            self.0.lock().unwrap().clear();
            Ok(())
        }
        fn write_rows(&mut self, rgba_rows: &[u8], _num_rows: u32) -> Result<(), String> {
            self.0.lock().unwrap().extend_from_slice(rgba_rows);
            Ok(())
        }
        fn end_page(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    #[cfg(feature = "ps-device")]
    impl PageSinkFactory for CaptureSinkFactory {
        fn create_sink(
            &self,
            _output_path: &str,
        ) -> Result<Box<dyn stet_graphics::device::PageSink>, String> {
            Ok(Box::new(CaptureSink(self.0.clone())))
        }
    }

    /// A custom spot overprinting a cyan square: the spot's process
    /// contribution is zero, so the cyan plate beneath it must survive.
    #[cfg(feature = "ps-device")]
    fn spot_over_cyan_list() -> DisplayList {
        let mut cyan = fill(rect_path(10.0, 10.0, 60.0, 60.0), 1.0, 0);
        if let DisplayElement::Fill { params, .. } = &mut cyan {
            params.color = DeviceColor::from_cmyk(1.0, 0.0, 0.0, 0.0);
            params.painted_channels = stet_graphics::device::CMYK_ALL;
            params.is_device_cmyk = true;
        }
        let mut spot = fill(rect_path(40.0, 40.0, 90.0, 90.0), 1.0, 0);
        if let DisplayElement::Fill { params, .. } = &mut spot {
            let mut color = DeviceColor::from_cmyk(0.0, 1.0, 0.0, 0.0);
            color.process_cmyk = Some((0.0, 0.0, 0.0, 0.0));
            params.color = color;
            params.overprint = true;
        }
        dl(vec![cyan, spot])
    }

    /// A page too small to band renders as one band, as larger pages and
    /// the library's render functions do. It used to take a path of its
    /// own, which built its own `BandState` and never allocated the CMYK
    /// buffer, so overprint silently turned off whenever the page was small
    /// — the same file overprinted at 600 dpi and knocked out at 72.
    #[cfg(feature = "ps-device")]
    #[test]
    fn single_band_device_path_simulates_overprint_like_banded() {
        let list = spot_over_cyan_list();
        let (w, h) = (100u32, 100u32);
        assert!(
            select_band_height(w, h) >= h,
            "the page must take the single-band path"
        );

        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut dev =
            SkiaDevice::with_sink_factory(w, h, Box::new(CaptureSinkFactory(captured.clone())));
        dev.replay_and_show(list.clone(), "unused").unwrap();
        dev.finish().unwrap();
        let single = captured.lock().unwrap().clone();

        let banded = render_to_rgba(&list, w, h, 72.0, None, false);
        let px = |buf: &[u8], x: u32, y: u32| {
            let i = ((y * w + x) * 4) as usize;
            [buf[i], buf[i + 1], buf[i + 2]]
        };
        // Overlap, and the spot alone for contrast.
        assert_eq!(px(&single, 50, 50), px(&banded, 50, 50));
        assert_ne!(px(&single, 50, 50), px(&single, 80, 80));
    }

    #[test]
    fn obscured_skip_fires_on_matching_fill_plus_iso_group() {
        // Classic GWG pattern: parent Fill, then a clip, then an isolated
        // alpha-1 Group whose first paint is a matching Fill.
        let parent = fill(x_path(), 1.0, 0);
        let inner = vec![fill(x_path_perturbed(), 1.0, 0)];
        let grp = group_elem(inner, [0.0, -5.0, 40.0, 30.0], true, 1.0, 0);
        let d = dl(vec![
            parent,
            clip_elem(rect_path(0.0, -5.0, 40.0, 30.0)),
            grp,
        ]);
        assert_eq!(compute_obscured_fill_skips(&d), vec![0]);
    }

    #[test]
    fn obscured_skip_does_not_fire_on_non_isolated_group() {
        let parent = fill(x_path(), 1.0, 0);
        let inner = vec![fill(x_path(), 1.0, 0)];
        let grp = group_elem(inner, [0.0, -5.0, 40.0, 30.0], false, 1.0, 0);
        let d = dl(vec![parent, grp]);
        assert!(compute_obscured_fill_skips(&d).is_empty());
    }

    #[test]
    fn obscured_skip_does_not_fire_on_partial_alpha_group() {
        let parent = fill(x_path(), 1.0, 0);
        let inner = vec![fill(x_path(), 1.0, 0)];
        let grp = group_elem(inner, [0.0, -5.0, 40.0, 30.0], true, 0.5, 0);
        let d = dl(vec![parent, grp]);
        assert!(compute_obscured_fill_skips(&d).is_empty());
    }

    #[test]
    fn obscured_skip_does_not_fire_on_non_normal_blend() {
        let parent = fill(x_path(), 1.0, 0);
        let inner = vec![fill(x_path(), 1.0, 0)];
        // blend_mode = 10 (Difference) on the group — composite-back
        // semantics differ from Normal, so skipping parent is unsafe.
        let grp = group_elem(inner, [0.0, -5.0, 40.0, 30.0], true, 1.0, 10);
        let d = dl(vec![parent, grp]);
        assert!(compute_obscured_fill_skips(&d).is_empty());
    }

    #[test]
    fn obscured_skip_does_not_fire_when_paths_differ() {
        let parent = fill(rect_path(0.0, 0.0, 5.0, 5.0), 1.0, 0);
        let inner = vec![fill(x_path(), 1.0, 0)];
        let grp = group_elem(inner, [0.0, -5.0, 40.0, 30.0], true, 1.0, 0);
        let d = dl(vec![parent, grp]);
        assert!(compute_obscured_fill_skips(&d).is_empty());
    }

    #[test]
    fn obscured_skip_does_not_fire_when_group_bbox_too_small() {
        // Parent fills a rectangle larger than the group's declared
        // bbox — the form's BBox would clip the inner fill to a subset
        // of the parent's extent, so the parent cannot be dropped.
        let big = rect_path(0.0, 0.0, 100.0, 100.0);
        let parent = fill(big.clone(), 1.0, 0);
        let inner = vec![fill(big, 1.0, 0)];
        // Group bbox only covers [0..10, 0..10], much smaller than parent.
        let grp = group_elem(inner, [0.0, 0.0, 10.0, 10.0], true, 1.0, 0);
        let d = dl(vec![parent, grp]);
        assert!(compute_obscured_fill_skips(&d).is_empty());
    }

    #[test]
    fn obscured_skip_does_not_fire_when_intervening_clip_too_small() {
        // A clip between the parent fill and the group is narrower than
        // the parent's extent — dropping the parent's fill would reveal
        // backdrop where the group couldn't paint.
        let parent = fill(x_path(), 1.0, 0);
        let narrow_clip = clip_elem(rect_path(12.0, 5.0, 18.0, 15.0));
        let inner = vec![fill(x_path(), 1.0, 0)];
        let grp = group_elem(inner, [0.0, -5.0, 40.0, 30.0], true, 1.0, 0);
        let d = dl(vec![parent, narrow_clip, grp]);
        assert!(compute_obscured_fill_skips(&d).is_empty());
    }

    #[test]
    fn obscured_skip_does_not_fire_when_inner_clip_too_small() {
        // Clip *inside* the group is narrower than the parent's extent.
        let parent = fill(x_path(), 1.0, 0);
        let inner = vec![
            clip_elem(rect_path(12.0, 5.0, 18.0, 15.0)),
            fill(x_path(), 1.0, 0),
        ];
        let grp = group_elem(inner, [0.0, -5.0, 40.0, 30.0], true, 1.0, 0);
        let d = dl(vec![parent, grp]);
        assert!(compute_obscured_fill_skips(&d).is_empty());
    }

    #[test]
    fn obscured_skip_fires_when_inner_clip_is_wider_than_parent_path() {
        // A clip inside the group that's larger than the parent's fill
        // doesn't threaten coverage; still safe to skip the parent.
        let parent = fill(x_path(), 1.0, 0);
        let inner = vec![
            clip_elem(rect_path(-10.0, -10.0, 40.0, 30.0)),
            fill(x_path_perturbed(), 1.0, 0),
        ];
        let grp = group_elem(inner, [0.0, -5.0, 40.0, 30.0], true, 1.0, 0);
        let d = dl(vec![parent, grp]);
        assert_eq!(compute_obscured_fill_skips(&d), vec![0]);
    }

    #[test]
    fn obscured_skip_does_not_fire_on_partial_alpha_parent() {
        // A parent fill at alpha < 1 might blend with backdrop; dropping
        // it changes the visual even when the group overpaints.
        let parent = fill(x_path(), 0.5, 0);
        let inner = vec![fill(x_path(), 1.0, 0)];
        let grp = group_elem(inner, [0.0, -5.0, 40.0, 30.0], true, 1.0, 0);
        let d = dl(vec![parent, grp]);
        assert!(compute_obscured_fill_skips(&d).is_empty());
    }

    /// `box_resample` as it was before it was built on [`BoxResampler`]: the
    /// whole-image filter, with a float row for every source row. Frozen
    /// here as the reference the streamed filters are held to.
    fn reference_box_resample(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
        if dw == 0 || dh == 0 {
            return Vec::new();
        }
        let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);

        // Pass 1: horizontal (sw → dw) with fractional edge weights.
        // Each output pixel covers [left_f, right_f] in source space. Edge source
        // pixels get proportional weight; interior pixels get weight 1.0.
        let ratio_x = sw as f32 / dw as f32;
        let mut tmp = vec![0.0f32; dw * sh * 4];
        let tmp_stride = dw * 4;

        for y in 0..sh {
            let row_off = y * sw * 4;
            let dst_row = y * tmp_stride;
            for dx in 0..dw {
                let left_f = dx as f32 * ratio_x;
                let right_f = (dx + 1) as f32 * ratio_x;
                let left = (left_f as usize).min(sw - 1);
                let right = (right_f.ceil() as usize).min(sw);
                let inv_area = 1.0 / (right_f - left_f);
                let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0, 0.0, 0.0);
                for sx in left..right {
                    // Weight: fraction of this source pixel covered by the output pixel
                    let pixel_left = sx as f32;
                    let pixel_right = (sx + 1) as f32;
                    let w = pixel_right.min(right_f) - pixel_left.max(left_f);
                    let i = row_off + sx * 4;
                    r += src[i] as f32 * w;
                    g += src[i + 1] as f32 * w;
                    b += src[i + 2] as f32 * w;
                    a += src[i + 3] as f32 * w;
                }
                let di = dst_row + dx * 4;
                tmp[di] = r * inv_area;
                tmp[di + 1] = g * inv_area;
                tmp[di + 2] = b * inv_area;
                tmp[di + 3] = a * inv_area;
            }
        }

        // Pass 2: vertical (sh → dh) with fractional edge weights, row-major order.
        let ratio_y = sh as f32 / dh as f32;
        let mut out = vec![0u8; dw * dh * 4];
        let out_stride = dw * 4;

        for dy in 0..dh {
            let top_f = dy as f32 * ratio_y;
            let bottom_f = (dy + 1) as f32 * ratio_y;
            let top = (top_f as usize).min(sh - 1);
            let bottom = (bottom_f.ceil() as usize).min(sh);
            let inv_area = 1.0 / (bottom_f - top_f);

            // Pre-compute row weights
            let n_rows = bottom - top;
            let mut row_weights_buf: [(usize, f32); 8] = [(0, 0.0); 8];
            let row_weights_vec: Vec<(usize, f32)>;
            let row_weights: &[(usize, f32)] = if n_rows <= 8 {
                for (i, sy) in (top..bottom).enumerate() {
                    let pixel_top = sy as f32;
                    let pixel_bottom = (sy + 1) as f32;
                    let w = pixel_bottom.min(bottom_f) - pixel_top.max(top_f);
                    row_weights_buf[i] = (sy, w);
                }
                &row_weights_buf[..n_rows]
            } else {
                row_weights_vec = (top..bottom)
                    .map(|sy| {
                        let pixel_top = sy as f32;
                        let pixel_bottom = (sy + 1) as f32;
                        let w = pixel_bottom.min(bottom_f) - pixel_top.max(top_f);
                        (sy, w)
                    })
                    .collect();
                &row_weights_vec
            };

            let dst_row = dy * out_stride;
            for dx in 0..dw {
                let col = dx * 4;
                let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0, 0.0, 0.0);
                for &(sy, w) in row_weights {
                    let i = sy * tmp_stride + col;
                    r += tmp[i] * w;
                    g += tmp[i + 1] * w;
                    b += tmp[i + 2] * w;
                    a += tmp[i + 3] * w;
                }
                let di = dst_row + col;
                out[di] = (r * inv_area + 0.5).clamp(0.0, 255.0) as u8;
                out[di + 1] = (g * inv_area + 0.5).clamp(0.0, 255.0) as u8;
                out[di + 2] = (b * inv_area + 0.5).clamp(0.0, 255.0) as u8;
                out[di + 3] = (a * inv_area + 0.5).clamp(0.0, 255.0) as u8;
            }
        }

        out
    }

    /// `prescale_image` as it was before [`plan_prescale`], on the frozen
    /// box filter above.
    fn reference_prescale_image(
        rgba_data: &[u8],
        w: u32,
        h: u32,
        transform: Transform,
        interpolate: bool,
    ) -> Option<(Vec<u8>, u32, u32, Transform)> {
        // Compute effective scale factors from the 2×2 part of the transform.
        let scale_x = (transform.sx * transform.sx + transform.ky * transform.ky).sqrt();
        let scale_y = (transform.kx * transform.kx + transform.sy * transform.sy).sqrt();
        let min_scale = scale_x.min(scale_y);

        // Upscaling: only apply bicubic resampling when Interpolate is true.
        // Per PLRM/PDF spec, non-interpolated images should use nearest-neighbor
        // for upscaling (crisp pixel boundaries, no smoothing).
        if min_scale > 1.05 {
            if interpolate {
                let is_axis_aligned = transform.kx.abs() < 1e-4 && transform.ky.abs() < 1e-4;
                if is_axis_aligned && w >= 2 && h >= 2 {
                    let dw = (w as f32 * transform.sx.abs()).round().max(1.0) as u32;
                    let dh = (h as f32 * transform.sy.abs()).round().max(1.0) as u32;
                    if dw > w || dh > h {
                        let resampled = bicubic_resample(rgba_data, w, h, dw, dh);
                        let new_sx = transform.sx * w as f32 / dw as f32;
                        let new_sy = transform.sy * h as f32 / dh as f32;
                        let adjusted = Transform::from_row(
                            new_sx,
                            transform.ky,
                            transform.kx,
                            new_sy,
                            transform.tx,
                            transform.ty,
                        );
                        return Some((resampled, dw, dh, adjusted));
                    }
                }
            }
            return None;
        }

        // Near 1:1 — no prescaling needed.
        if min_scale >= 0.95 {
            return None;
        }

        // Axis-aligned: use area-average box filter to target dimensions.
        // Much faster than Lanczos3 and produces equally good results for downscaling.
        let is_axis_aligned = transform.kx.abs() < 1e-4 && transform.ky.abs() < 1e-4;
        if is_axis_aligned && w >= 2 && h >= 2 {
            let dw = (w as f32 * transform.sx.abs()).ceil().max(1.0) as u32;
            let dh = (h as f32 * transform.sy.abs()).ceil().max(1.0) as u32;
            if dw < w || dh < h {
                let resampled = reference_box_resample(rgba_data, w, h, dw, dh);
                // Adjust transform so scale ≈ ±1 (sign preserved), same translation.
                let new_sx = transform.sx * w as f32 / dw as f32;
                let new_sy = transform.sy * h as f32 / dh as f32;
                let adjusted = Transform::from_row(
                    new_sx,
                    transform.ky,
                    transform.kx,
                    new_sy,
                    transform.tx,
                    transform.ty,
                );
                return Some((resampled, dw, dh, adjusted));
            }
        }

        // Fallback for rotated/sheared: integer box filter.
        let factor = (1.0 / min_scale) as u32;
        if factor < 2 || w < factor || h < factor {
            return None;
        }
        let nw = w / factor;
        let nh = h / factor;
        if nw == 0 || nh == 0 {
            return None;
        }
        let area = factor * factor;
        let half = area / 2;
        let stride = w as usize * 4;
        let mut out = vec![0u8; (nw * nh * 4) as usize];
        for dy in 0..nh {
            for dx in 0..nw {
                let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
                let sy0 = (dy * factor) as usize;
                let sx0 = (dx * factor) as usize;
                for iy in 0..factor as usize {
                    let row = (sy0 + iy) * stride + sx0 * 4;
                    for ix in 0..factor as usize {
                        let i = row + ix * 4;
                        r += rgba_data[i] as u32;
                        g += rgba_data[i + 1] as u32;
                        b += rgba_data[i + 2] as u32;
                        a += rgba_data[i + 3] as u32;
                    }
                }
                let di = (dy * nw + dx) as usize * 4;
                out[di] = ((r + half) / area) as u8;
                out[di + 1] = ((g + half) / area) as u8;
                out[di + 2] = ((b + half) / area) as u8;
                out[di + 3] = ((a + half) / area) as u8;
            }
        }
        let f = factor as f32;
        let adjusted = Transform::from_row(
            transform.sx * f,
            transform.ky * f,
            transform.kx * f,
            transform.sy * f,
            transform.tx,
            transform.ty,
        );
        Some((out, nw, nh, adjusted))
    }

    /// A deterministic stream of bytes for the resampling tests.
    struct TestBytes(u64);

    impl TestBytes {
        fn next(&mut self) -> u8 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 56) as u8
        }

        fn take(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next()).collect()
        }
    }

    /// Whether `got` is `whole` inside `part` and transparent outside it,
    /// for images `w` wide.
    fn assert_part_of(what: &str, got: &[u8], whole: &[u8], w: usize, part: &ImagePart) {
        assert_eq!(got.len(), whole.len(), "{what}");
        for (at, (got, whole)) in got
            .as_chunks::<4>()
            .0
            .iter()
            .zip(whole.as_chunks::<4>().0)
            .enumerate()
        {
            let (x, y) = (at % w, at / w);
            if part.rows.contains(&y) && part.cols.contains(&x) {
                assert_eq!(got, whole, "{what}: ({x}, {y}), inside {part:?}");
            } else {
                assert_eq!(got, &[0; 4], "{what}: ({x}, {y}), outside {part:?}");
            }
        }
    }

    /// Parts of a `w × h` image: all of it, none of it, bands across it,
    /// strips down it, one pixel, and one that runs off the edge.
    fn test_parts(w: usize, h: usize) -> Vec<ImagePart> {
        let part = |rows, cols| ImagePart { rows, cols };
        vec![
            part(0..h, 0..w),
            part(0..0, 0..0),
            part(0..h / 3, 0..w),
            part(h / 3..h / 2 + 1, 0..w),
            part(h - 1..h, 0..w),
            part(0..h, w / 4..w / 2),
            part(h / 5..h - 2, w - 3..w),
            part(h / 2..h / 2 + 1, w / 2..w / 2 + 1),
            part(h / 2..h + 9, w / 3..w + 9),
        ]
    }

    /// Each filter, asked for part of its output, gives that part of what
    /// it gives when asked for all of it, and leaves the rest transparent.
    #[test]
    fn a_part_of_a_resampled_image_is_that_part_of_the_whole() {
        let mut bytes = TestBytes(11);
        for (sw, sh, dw, dh) in [
            (97u32, 83u32, 31u32, 29u32),
            (64, 64, 16, 8),
            (50, 40, 49, 39),
        ] {
            let src = bytes.take((sw * sh * 4) as usize);
            let whole = box_resample(&src, sw, sh, dw, dh);
            for part in test_parts(dw as usize, dh as usize) {
                let got = box_resample_part(&src, sw, sh, dw, dh, &part);
                let within = part.within(dw as usize, dh as usize);
                assert_part_of("box", &got, &whole, dw as usize, &within);
            }
        }
        for (sw, sh, dw, dh) in [(20u32, 17u32, 61u32, 50u32), (9, 30, 40, 31), (2, 2, 7, 5)] {
            let src = bytes.take((sw * sh * 4) as usize);
            let whole = bicubic_resample(&src, sw, sh, dw, dh);
            for part in test_parts(dw as usize, dh as usize) {
                let got = bicubic_resample_part(&src, sw, sh, dw, dh, &part);
                let within = part.within(dw as usize, dh as usize);
                assert_part_of("bicubic", &got, &whole, dw as usize, &within);
            }
        }
        for (sw, sh, factor) in [(97u32, 83u32, 3u32), (64, 40, 2), (33, 70, 5)] {
            let (nw, nh) = (sw / factor, sh / factor);
            let src = bytes.take((sw * sh * 4) as usize);
            let all = |part: &ImagePart| {
                let mut resampler = IntegerBoxResampler::for_part(sw, factor, nw, nh, part);
                for sy in resampler.source_part().rows {
                    resampler.push_row(&src[sy * sw as usize * 4..][..sw as usize * 4]);
                }
                resampler.finish()
            };
            let whole = all(&ImagePart::whole(nw, nh));
            for part in test_parts(nw as usize, nh as usize) {
                let within = part.within(nw as usize, nh as usize);
                assert_part_of("integer box", &all(&part), &whole, nw as usize, &within);
            }
        }
    }

    /// Converting part of an image's samples gives that part of what
    /// converting all of them gives, in every colour space, with a transfer
    /// function and a colour key, and leaves the rest transparent.
    #[test]
    fn a_part_of_a_converted_image_is_that_part_of_the_whole() {
        let mut bytes = TestBytes(5);
        let (w, h) = (53u32, 41u32);
        let invert = TransferState {
            gray: Some(Arc::new((0..256).map(|i| 1.0 - i as f64 / 255.0).collect())),
            color: None,
        };
        for (name, space, bpc, pixel_bytes) in streamed_test_spaces() {
            let row_bytes = pixel_bytes.map_or(w.div_ceil(8) as usize, |n| w as usize * n);
            let samples = bytes.take(row_bytes * h as usize);
            let mut params = streamed_test_params(space, bpc, w, h);
            for keyed in [false, true] {
                if keyed {
                    if !matches!(params.color_space, ImageColorSpace::DeviceRGB) || bpc != 8 {
                        continue;
                    }
                    params.mask_color = Some(vec![0, 128, 0, 255, 0, 255]);
                }
                for transfer in [None, Some(&invert)] {
                    let whole = image_to_rgba(&samples, &params, None, false, transfer);
                    for part in test_parts(w as usize, h as usize) {
                        let got =
                            image_part_to_rgba(&samples, &params, None, false, transfer, &part);
                        let what = format!("{name}, keyed {keyed}");
                        // A space that is not lifted out by columns gives
                        // whole rows, which is more than was asked for.
                        let lifted = pixel_bytes.is_some();
                        let mut within = part.within(w as usize, h as usize);
                        if !lifted && !within.rows.is_empty() {
                            within.cols = 0..w as usize;
                        }
                        assert_part_of(&what, &got, &whole, w as usize, &within);
                    }
                }
            }
        }
    }

    /// An image put on a `width × height` surface as `render_element` puts
    /// one there, made in full or only in the part the surface shows, and
    /// whether any of it was left out.
    fn image_drawn(
        samples: &[u8],
        params: &ImageParams,
        transform: Transform,
        (width, height): (u32, u32),
        drawn: Drawn,
        streamed: bool,
    ) -> (Vec<u8>, bool) {
        let (iw, ih) = (params.width, params.height);
        let mut left_out = false;
        let stream = if streamed {
            convert_prescaled(samples, params, None, false, None, transform, drawn)
        } else {
            None
        };
        let owned;
        let prescaled;
        let (data, dw, dh, through) = if let Some((data, dw, dh, through)) = &stream {
            left_out |= data.as_chunks::<4>().0.iter().any(|px| px[3] == 0);
            (data.as_slice(), *dw, *dh, *through)
        } else {
            let part = prescale_source_part(iw, ih, transform, params.interpolate, drawn);
            left_out |= part != ImagePart::whole(iw, ih);
            owned = image_part_to_rgba(samples, params, None, false, None, &part);
            prescaled = prescale_image_part(&owned, iw, ih, transform, params.interpolate, drawn);
            match &prescaled {
                Some((data, dw, dh, through)) => (data.as_slice(), *dw, *dh, *through),
                None => (owned.as_slice(), iw, ih, transform),
            }
        };
        let mut surface = Pixmap::new(width, height).unwrap();
        surface.fill(Color::from_rgba8(40, 90, 200, 255));
        let paint = stet_tiny_skia::PixmapPaint {
            quality: image_filter_quality(through, params.interpolate),
            opacity: 1.0,
            blend_mode: stet_tiny_skia::BlendMode::SourceOver,
        };
        let image = stet_tiny_skia::PixmapRef::from_bytes(data, dw, dh).unwrap();
        surface.draw_pixmap(0, 0, image, &paint, through, None);
        (surface.data().to_vec(), left_out)
    }

    /// A band shows what the whole image would have shown there: making
    /// only the part of an image that falls on a surface draws the pixels
    /// that making all of it draws — upright, on its side, turned, flipped
    /// and sheared, scaled down and up, smoothed and not, converted as it
    /// is resampled or before, for bands down the page and strips across
    /// it.
    #[test]
    fn an_image_made_for_a_band_draws_as_the_whole_image_does() {
        let mut bytes = TestBytes(21);
        let (iw, ih) = (96u32, 70u32);
        let turned = |scale: f32, degrees: f32| {
            let (sin, cos) = degrees.to_radians().sin_cos();
            (scale * cos, scale * sin, -scale * sin, scale * cos)
        };
        let shapes = [
            (0.31, 0.0, 0.0, 0.31),
            (0.5, 0.0, 0.0, 0.61),
            (-0.5, 0.0, 0.0, 0.93),
            (0.45, 0.0, 0.0, -0.4),
            (0.97, 0.0, 0.0, 1.0),
            (1.0, 0.0, 0.0, 1.0),
            (1.7, 0.0, 0.0, 2.2),
            turned(0.48, 90.0),
            turned(0.3, 30.0),
            turned(0.9, 200.0),
            turned(1.6, 270.0),
            (0.2, 0.05, 0.1, 0.25),
        ];
        let surface = (40u32, 16u32);
        let (mut draws, mut partial) = (0, 0);
        for (name, space, bpc, pixel_bytes) in streamed_test_spaces() {
            let row_bytes = pixel_bytes.map_or(iw.div_ceil(8) as usize, |n| iw as usize * n);
            let samples = bytes.take(row_bytes * ih as usize);
            let mut params = streamed_test_params(space, bpc, iw, ih);
            for interpolate in [false, true] {
                params.interpolate = interpolate;
                for (sx, ky, kx, sy) in shapes {
                    // Where the image lands with nothing added, so that the
                    // surface can be stepped across it.
                    let xs = [
                        0.0,
                        sx * iw as f32,
                        kx * ih as f32,
                        sx * iw as f32 + kx * ih as f32,
                    ];
                    let ys = [
                        0.0,
                        ky * iw as f32,
                        sy * ih as f32,
                        ky * iw as f32 + sy * ih as f32,
                    ];
                    let left = xs.iter().copied().fold(f32::INFINITY, f32::min);
                    let top = ys.iter().copied().fold(f32::INFINITY, f32::min);
                    for (step_x, step_y) in [(0, 0), (1, 0), (0, 1), (1, 2), (2, 5), (3, 1)] {
                        let transform = Transform::from_row(
                            sx,
                            ky,
                            kx,
                            sy,
                            3.3 - left - step_x as f32 * 37.0,
                            2.6 - top - step_y as f32 * surface.1 as f32,
                        );
                        for streamed in [false, true] {
                            let what = format!(
                                "{name}, interpolate {interpolate}, {transform:?}, \
                                 streamed {streamed}"
                            );
                            let (whole, _) = image_drawn(
                                &samples,
                                &params,
                                transform,
                                surface,
                                Drawn::All,
                                streamed,
                            );
                            let (band, left_out) = image_drawn(
                                &samples,
                                &params,
                                transform,
                                surface,
                                Drawn::Onto {
                                    width: surface.0,
                                    height: surface.1,
                                },
                                streamed,
                            );
                            assert!(band == whole, "{what}");
                            draws += 1;
                            partial += left_out as u32;
                        }
                    }
                }
            }
        }
        // Most of the images were made in part, so the test tested
        // something.
        assert!(
            partial * 2 > draws,
            "{partial} of {draws} draws made part of the image"
        );
    }

    /// The row-at-a-time box filter gives the bytes of the whole-image one
    /// it replaced, across sizes that make the ring one row deep, many rows
    /// deep, and uneven from one output row to the next.
    #[test]
    fn box_resample_equals_the_whole_image_filter() {
        let mut bytes = TestBytes(1);
        for (sw, sh, dw, dh) in [
            (2, 2, 1, 1),
            (7, 5, 3, 2),
            (64, 64, 63, 63),
            (100, 37, 33, 36),
            (37, 100, 36, 7),
            (129, 257, 17, 13),
            (300, 200, 1, 1),
            (50, 400, 50, 3),
            (400, 50, 3, 50),
            // One axis scaled up while the other goes down.
            (40, 90, 47, 11),
            (90, 40, 11, 47),
        ] {
            let src = bytes.take(sw as usize * sh as usize * 4);
            assert!(
                box_resample(&src, sw, sh, dw, dh) == reference_box_resample(&src, sw, sh, dw, dh),
                "{sw}x{sh} -> {dw}x{dh}"
            );
        }
    }

    /// Transforms that take each of `prescale_image`'s branches: box filter
    /// down, one axis each way, integer box under rotation and shear,
    /// bicubic up, and the ones it leaves alone.
    fn prescale_test_transforms() -> Vec<Transform> {
        let rotated = |scale: f32, degrees: f32| {
            let (sin, cos) = degrees.to_radians().sin_cos();
            Transform::from_row(
                scale * cos,
                scale * sin,
                -scale * sin,
                scale * cos,
                9.0,
                4.0,
            )
        };
        vec![
            Transform::from_row(0.31, 0.0, 0.0, 0.31, 3.5, 7.25),
            Transform::from_row(0.07, 0.0, 0.0, -0.11, 0.0, 90.0),
            Transform::from_row(-0.5, 0.0, 0.0, 0.93, 80.0, 0.0),
            Transform::from_row(0.4, 0.0, 0.0, 1.3, 0.0, 0.0),
            Transform::from_row(0.94, 0.0, 0.0, 0.94, 0.0, 0.0),
            rotated(0.3, 30.0),
            rotated(0.12, 90.0),
            rotated(0.45, 200.0),
            Transform::from_row(0.2, 0.05, 0.1, 0.25, 1.0, 2.0),
            // Left alone: near 1:1, and a rotation too slight to halve.
            Transform::from_row(0.97, 0.0, 0.0, 1.0, 0.0, 0.0),
            rotated(0.6, 45.0),
            // Up.
            Transform::from_row(1.7, 0.0, 0.0, 2.2, 0.0, 0.0),
        ]
    }

    fn assert_same_prescale(
        what: &str,
        got: Option<(Vec<u8>, u32, u32, Transform)>,
        want: Option<(Vec<u8>, u32, u32, Transform)>,
    ) {
        match (got, want) {
            (None, None) => {}
            (Some((gd, gw, gh, gt)), Some((wd, ww, wh, wt))) => {
                assert_eq!((gw, gh), (ww, wh), "{what}: size");
                assert_eq!(gt, wt, "{what}: transform");
                assert!(gd == wd, "{what}: pixels differ");
            }
            (got, want) => panic!(
                "{what}: prescaled {} where the reference {}",
                if got.is_some() {
                    "something"
                } else {
                    "nothing"
                },
                if want.is_some() { "did" } else { "did not" },
            ),
        }
    }

    /// `prescale_image`, rebuilt on a plan and the row-at-a-time filters,
    /// decides and computes what it always did.
    #[test]
    fn prescale_image_equals_its_reference() {
        let mut bytes = TestBytes(2);
        for (w, h) in [(1, 1), (2, 3), (61, 47), (200, 130)] {
            let rgba = bytes.take(w as usize * h as usize * 4);
            for (i, t) in prescale_test_transforms().into_iter().enumerate() {
                for interpolate in [false, true] {
                    assert_same_prescale(
                        &format!("{w}x{h}, transform {i}, interpolate {interpolate}"),
                        prescale_image(&rgba, w, h, t, interpolate),
                        reference_prescale_image(&rgba, w, h, t, interpolate),
                    );
                }
            }
        }
    }

    /// An image of `width × height` in `color_space` with `samples`.
    fn streamed_test_params(
        color_space: ImageColorSpace,
        bits_per_component: u8,
        width: u32,
        height: u32,
    ) -> ImageParams {
        ImageParams {
            width,
            height,
            color_space,
            bits_per_component,
            ..ImageParams::default()
        }
    }

    /// Every colour space the streamed conversion reads row by row, with
    /// the bytes per pixel its samples take (`None`: one bit, rows padded).
    fn streamed_test_spaces() -> Vec<(&'static str, ImageColorSpace, u8, Option<usize>)> {
        let lookup: Vec<u8> = (0..=255u8).flat_map(|i| [i, 255 - i, i / 2]).collect();
        vec![
            ("gray", ImageColorSpace::DeviceGray, 8, Some(1)),
            ("gray16", ImageColorSpace::DeviceGray, 16, Some(2)),
            ("rgb", ImageColorSpace::DeviceRGB, 8, Some(3)),
            ("rgb16", ImageColorSpace::DeviceRGB, 16, Some(6)),
            ("cmyk", ImageColorSpace::DeviceCMYK, 8, Some(4)),
            ("rgba", ImageColorSpace::PreconvertedRGBA, 8, Some(4)),
            (
                "indexed",
                ImageColorSpace::Indexed {
                    base: Box::new(ImageColorSpace::DeviceRGB),
                    hival: 255,
                    lookup,
                },
                8,
                Some(1),
            ),
            (
                "lab",
                ImageColorSpace::Lab {
                    white_point: [0.9505, 1.0, 1.089],
                    range: [-100.0, 100.0, -100.0, 100.0],
                },
                8,
                Some(3),
            ),
            (
                "mask",
                ImageColorSpace::Mask {
                    color: DeviceColor::from_rgb(0.2, 0.4, 0.6),
                    polarity: true,
                    spot_color: None,
                },
                1,
                None,
            ),
        ]
    }

    /// The streamed conversion against converting the whole image and then
    /// prescaling it, for every transform in [`prescale_test_transforms`].
    /// It must give the same bytes wherever it gives anything, and give
    /// something exactly where the image is scaled down.
    fn assert_streamed_equals_whole(
        what: &str,
        samples: &[u8],
        params: &ImageParams,
        transfer: Option<&TransferState>,
        expect_streamed: bool,
    ) {
        let (w, h) = (params.width, params.height);
        let whole = image_to_rgba(samples, params, None, false, transfer);
        let mut streamed_any = false;
        for (i, t) in prescale_test_transforms().into_iter().enumerate() {
            let what = format!("{what}, transform {i}");
            let want = reference_prescale_image(&whole, w, h, t, params.interpolate);
            let got = convert_prescaled(samples, params, None, false, transfer, t, Drawn::All);
            let Some(got) = got else {
                let down = matches!(
                    plan_prescale(w, h, t, params.interpolate),
                    Some(Prescale::Box { .. } | Prescale::IntegerBox { .. })
                );
                assert!(!(down && expect_streamed), "{what}: not streamed");
                continue;
            };
            assert!(expect_streamed, "{what}: streamed");
            streamed_any = true;
            assert_same_prescale(&what, Some(got), want);
        }
        assert_eq!(streamed_any, expect_streamed, "{what}");
    }

    /// Converting and prescaling in strips gives the bytes of converting
    /// the whole image and prescaling that, in every colour space, across
    /// several strips and with the last strip short.
    #[test]
    fn streamed_conversion_equals_whole_image_conversion() {
        let mut bytes = TestBytes(3);
        // 700 wide: 374 rows to a strip, so 1000 rows is two strips and a
        // short third; 3 wide: one strip.
        for (w, h) in [(700u32, 1000u32), (3, 5), (333, 787)] {
            for (name, space, bpc, pixel_bytes) in streamed_test_spaces() {
                let row = match pixel_bytes {
                    Some(n) => w as usize * n,
                    None => (w as usize).div_ceil(8),
                };
                let samples = bytes.take(row * h as usize);
                let params = streamed_test_params(space, bpc, w, h);
                assert_eq!(sample_row_bytes(&params), Some(row), "{name}");
                assert_streamed_equals_whole(
                    &format!("{name} {w}x{h}"),
                    &samples,
                    &params,
                    None,
                    true,
                );
            }
        }
    }

    /// The transfer function and the colour key are applied strip by strip
    /// as they are to the whole image, and an interpolated image is streamed
    /// like any other when it is scaled down.
    #[test]
    fn streamed_conversion_applies_transfer_and_colour_key() {
        let mut bytes = TestBytes(4);
        let (w, h) = (500u32, 900u32);
        let invert = TransferState {
            gray: Some(Arc::new((0..256).map(|i| 1.0 - i as f64 / 255.0).collect())),
            color: None,
        };
        // A coarse palette, so the key matches a good share of the pixels.
        let samples: Vec<u8> = bytes
            .take(w as usize * h as usize * 3)
            .into_iter()
            .map(|b| b & 0xC0)
            .collect();
        let keyed = ImageParams {
            mask_color: Some(vec![0, 64, 0, 128, 64, 192]),
            interpolate: true,
            ..streamed_test_params(ImageColorSpace::DeviceRGB, 8, w, h)
        };
        assert_streamed_equals_whole("keyed", &samples, &keyed, Some(&invert), true);
        // The key cleared some pixels and left others.
        let whole = image_to_rgba(&samples, &keyed, None, false, Some(&invert));
        let clear = whole
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] == 0)
            .count();
        assert!(
            clear > 0 && clear < (w * h) as usize,
            "{clear} keyed pixels"
        );
    }

    /// Where strips could differ from the whole image, the streamed
    /// conversion declines and the whole image is converted: short data
    /// (an ICC conversion falls back for the whole image).
    #[test]
    fn streamed_conversion_declines_short_data() {
        let mut bytes = TestBytes(5);
        let (w, h) = (300u32, 400u32);
        let params = streamed_test_params(ImageColorSpace::DeviceRGB, 8, w, h);
        let samples = bytes.take(w as usize * h as usize * 3);
        // One byte short of complete.
        assert_streamed_equals_whole("short", &samples[..samples.len() - 1], &params, None, false);
        assert_streamed_equals_whole("complete", &samples, &params, None, true);
    }

    /// A colour key on a 16-bit image tests each sample's high byte, the
    /// value the pixel is painted with, at that pixel's own place in the
    /// data: the low bytes and the neighbours' samples do not come into it.
    #[test]
    fn a_colour_key_reads_16_bit_samples_at_their_own_place() {
        let cleared = |params: &ImageParams, samples: &[u8]| -> Vec<bool> {
            image_to_rgba(samples, params, None, false, None)
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[3] == 0)
                .collect()
        };

        // Gray: 0x10, 0x80, 0x30, 0x40 as high bytes, with low bytes that
        // would match the key if they were read as samples.
        let gray = ImageParams {
            mask_color: Some(vec![0x80, 0x80]),
            ..streamed_test_params(ImageColorSpace::DeviceGray, 16, 4, 1)
        };
        let samples = [0x10, 0x80, 0x80, 0x00, 0x30, 0x80, 0x40, 0x80];
        assert_eq!(cleared(&gray, &samples), [false, true, false, false]);
        // The same image at 8 bits keys the same pixel.
        let gray8 = ImageParams {
            bits_per_component: 8,
            ..gray.clone()
        };
        assert_eq!(
            cleared(&gray8, &[0x10, 0x80, 0x30, 0x40]),
            [false, true, false, false]
        );

        // RGB, a range per component: only the second pixel has all three
        // high bytes in range.
        let rgb = ImageParams {
            mask_color: Some(vec![0x20, 0x2F, 0x40, 0x4F, 0x60, 0x6F]),
            ..streamed_test_params(ImageColorSpace::DeviceRGB, 16, 3, 1)
        };
        #[rustfmt::skip]
        let samples = [
            0x20, 0x25, 0x40, 0x45, 0x70, 0x65,
            0x2F, 0x00, 0x40, 0xFF, 0x60, 0x00,
            0x00, 0x25, 0x00, 0x45, 0x00, 0x65,
        ];
        assert_eq!(cleared(&rgb, &samples), [false, true, false]);

        // Only DeviceGray and DeviceRGB have two-byte samples: any other
        // space is a byte per sample whatever depth it claims.
        let cmyk = ImageParams {
            mask_color: Some(vec![1, 2, 3, 4]),
            ..streamed_test_params(ImageColorSpace::DeviceCMYK, 16, 2, 1)
        };
        assert_eq!(cleared(&cmyk, &[9, 2, 9, 4, 1, 2, 3, 4]), [false, true]);

        // And 16-bit keyed images are streamed like any other.
        let mut bytes = TestBytes(6);
        let (w, h) = (300u32, 900u32);
        let keyed = ImageParams {
            mask_color: Some(vec![0, 127]),
            ..streamed_test_params(ImageColorSpace::DeviceGray, 16, w, h)
        };
        let samples = bytes.take(w as usize * h as usize * 2);
        assert_streamed_equals_whole("16-bit keyed", &samples, &keyed, None, true);
        let clear = cleared(&keyed, &samples).iter().filter(|&&c| c).count();
        assert!(
            clear > 0 && clear < (w * h) as usize,
            "{clear} keyed pixels"
        );
    }

    /// A one-pixel DeviceGray image, for the cache-shape tests.
    fn cache_test_image() -> DisplayElement {
        DisplayElement::Image {
            sample_data: Arc::new(vec![128]),
            params: ImageParams {
                width: 1,
                height: 1,
                color_space: ImageColorSpace::DeviceGray,
                bits_per_component: 8,
                ctm: Matrix::new(10.0, 0.0, 0.0, 10.0, 0.0, 0.0),
                image_matrix: Matrix::new(1.0, 0.0, 0.0, 1.0, 0.0, 0.0),
                ..ImageParams::default()
            },
        }
    }

    fn cache_test_layer(id: u32, visible: bool, elements: Vec<DisplayElement>) -> DisplayElement {
        DisplayElement::OcgGroup {
            elements: dl(elements),
            visibility: OcgVisibility::single(id, visible),
        }
    }

    fn cache_test_soft_masked(
        mask: Vec<DisplayElement>,
        content: Vec<DisplayElement>,
    ) -> DisplayElement {
        DisplayElement::SoftMasked {
            mask: dl(mask),
            content: dl(content),
            params: stet_graphics::display_list::SoftMaskParams {
                subtype: stet_graphics::display_list::SoftMaskSubtype::Luminosity,
                bbox: [0.0, 0.0, 10.0, 10.0],
                backdrop_color: None,
                transfer_invert: false,
                has_nested_mask_scope: false,
                parent_clip_bbox: None,
            },
            mask_cache: Arc::new(Mutex::new(None)),
        }
    }

    fn cache_test_group(alpha: f64, blend: u8, elements: Vec<DisplayElement>) -> DisplayElement {
        group_elem(elements, [0.0, 0.0, 10.0, 10.0], true, alpha, blend)
    }

    fn cache_test_knockout_group(elements: Vec<DisplayElement>) -> DisplayElement {
        match cache_test_group(1.0, 0, elements) {
            DisplayElement::Group { elements, params } => DisplayElement::Group {
                elements,
                params: stet_graphics::display_list::GroupParams {
                    knockout: true,
                    ..params
                },
            },
            _ => unreachable!(),
        }
    }

    /// Each entry's shape: `.` empty, an image whatever `image` writes for
    /// it, a layer's or a group's children in brackets, a soft-masked
    /// element's content and mask in braces either side of a bar.
    fn cache_shape_with<T>(entries: &[CacheEntry<T>], image: &impl Fn(&T) -> String) -> String {
        entries
            .iter()
            .map(|e| match e {
                CacheEntry::Empty => ".".to_string(),
                CacheEntry::Image(data) => image(data),
                CacheEntry::Children(children) => {
                    format!("[{}]", cache_shape_with(children, image))
                }
                CacheEntry::Masked { content, mask } => format!(
                    "{{{}|{}}}",
                    cache_shape_with(content, image),
                    cache_shape_with(mask, image)
                ),
            })
            .collect()
    }

    /// [`cache_shape_with`], every image an `I`.
    fn cache_shape<T>(entries: &[CacheEntry<T>]) -> String {
        cache_shape_with(entries, &|_| "I".to_string())
    }

    /// A page with an image, a visible layer holding an image and a nested
    /// visible layer, and a hidden layer holding an image.
    fn cache_test_page() -> DisplayList {
        dl(vec![
            cache_test_image(),
            cache_test_layer(
                1,
                true,
                vec![
                    cache_test_image(),
                    cache_test_layer(2, true, vec![cache_test_image()]),
                ],
            ),
            cache_test_layer(3, false, vec![cache_test_image()]),
            cache_test_image(),
        ])
    }

    /// The banded renderer's cache descends into the layers it will draw,
    /// and skips the layers the `LayerSet` hides.
    #[test]
    fn band_cache_has_the_shape_of_the_visible_layers() {
        let page = cache_test_page();
        let entries = preprocess_images_for_bands(&page, None, &LayerSet::new());
        assert_eq!(cache_shape(&entries), "I[I[I]].I");

        let mut layers = LayerSet::new();
        layers.set(2, false);
        layers.set(3, true);
        let entries = preprocess_images_for_bands(&page, None, &layers);
        assert_eq!(cache_shape(&entries), "I[I.][I]I");
    }

    /// A page with an image in each kind of container: a group, a knockout
    /// group, a soft mask's content and its mask, a group inside a soft
    /// mask's content, and a soft-masked image inside a group inside a layer.
    fn cache_test_container_page() -> DisplayList {
        let image = cache_test_image;
        dl(vec![
            cache_test_group(1.0, 0, vec![image()]),
            cache_test_knockout_group(vec![image(), image()]),
            cache_test_soft_masked(vec![image()], vec![image(), image()]),
            cache_test_soft_masked(vec![], vec![cache_test_group(1.0, 0, vec![image()])]),
            cache_test_layer(
                1,
                true,
                vec![cache_test_group(
                    1.0,
                    0,
                    vec![cache_test_soft_masked(vec![image()], vec![image()])],
                )],
            ),
        ])
    }

    /// The banded renderer's cache descends into transparency groups and
    /// soft masks: an image the cache misses still draws correctly, but
    /// every band converts the whole image to do it.
    #[test]
    fn band_cache_has_the_shape_of_the_groups_and_soft_masks() {
        let entries =
            preprocess_images_for_bands(&cache_test_container_page(), None, &LayerSet::new());
        assert_eq!(cache_shape(&entries), "[I][II]{II|I}{[I]|}[[{I|I}]]");

        // A hidden layer is skipped wherever it is.
        let page = dl(vec![cache_test_group(
            1.0,
            0,
            vec![cache_test_layer(1, false, vec![cache_test_image()])],
        )]);
        let entries = preprocess_images_for_bands(&page, None, &LayerSet::new());
        assert_eq!(cache_shape(&entries), "[.]");
    }

    /// The viewer's cache holds full-size conversions for as long as the
    /// page is shown, and stays out of groups and soft masks.
    #[test]
    fn image_cache_stays_out_of_groups_and_soft_masks() {
        let cache = ImageCache::build(&cache_test_container_page(), None);
        assert_eq!(cache_shape(cache.entries()), "....[.]");
    }

    /// Each image is converted as its context will ask for it: with no
    /// transfer function inside a soft mask's content or mask, or anywhere
    /// inside a group drawn with alpha below 1 or a blend mode.
    #[test]
    fn cache_entries_know_where_transfer_functions_are_suppressed() {
        let image = cache_test_image;
        let page = dl(vec![
            image(),
            cache_test_group(1.0, 0, vec![image()]),
            cache_test_group(0.5, 0, vec![image()]),
            cache_test_group(1.0, 1, vec![image()]),
            // Decided by the outer group for everything inside it.
            cache_test_group(0.5, 0, vec![cache_test_group(1.0, 0, vec![image()])]),
            cache_test_group(1.0, 0, vec![cache_test_group(1.0, 1, vec![image()])]),
            cache_test_soft_masked(vec![image()], vec![image()]),
            // A layer changes nothing; a group inside a soft mask inherits.
            cache_test_layer(1, true, vec![image()]),
            cache_test_group(0.5, 0, vec![cache_test_layer(2, true, vec![image()])]),
            cache_test_soft_masked(vec![], vec![cache_test_group(1.0, 0, vec![image()])]),
        ]);
        let descent = CacheDescent {
            layer: &|_| true,
            groups_and_masks: true,
            parallel: false,
        };
        let entries = build_cache_entries(page.elements(), &descent, false, &|_, _, suppressed| {
            Some(suppressed)
        });
        let flag = |suppressed: &bool| if *suppressed { "s" } else { "t" }.to_string();
        assert_eq!(
            cache_shape_with(&entries, &flag),
            "t[t][s][s][[s]][[s]]{s|s}[t][[s]]{[s]|}"
        );
    }

    /// A gradient image of `size × size`, drawn through `ctm`: each is
    /// different from the others, so entries in the wrong order show.
    fn cache_test_gradient(size: u32, seed: u8, ctm: Matrix) -> DisplayElement {
        let samples = (0..size * size)
            .flat_map(|i| {
                let (x, y) = (i % size, i / size);
                [(x * 255 / size) as u8, (y * 255 / size) as u8, seed]
            })
            .collect();
        DisplayElement::Image {
            sample_data: Arc::new(samples),
            params: ImageParams {
                width: size,
                height: size,
                color_space: ImageColorSpace::DeviceRGB,
                bits_per_component: 8,
                ctm,
                image_matrix: Matrix::new(size as f64, 0.0, 0.0, size as f64, 0.0, 0.0),
                // Interpolated, so one drawn larger is resampled up.
                interpolate: true,
                ..ImageParams::default()
            },
        }
    }

    /// Converting a page's images in parallel gives the entries converting
    /// them in order gives, image for image: scaled down (streamed), drawn
    /// at their own size and scaled up (whole, within the budget), at top
    /// level and inside containers.
    #[test]
    fn the_parallel_pass_gives_the_entries_of_the_serial_one() {
        use std::sync::atomic::Ordering;
        let mut seed = 0u8;
        let mut images = |n: usize| -> Vec<DisplayElement> {
            (0..n)
                .map(|i| {
                    seed += 1;
                    let scale = [20.0, 64.0, 150.0, 37.0][i % 4];
                    cache_test_gradient(
                        64,
                        seed,
                        Matrix::new(scale, 0.0, 0.0, scale, i as f64, 0.0),
                    )
                })
                .collect()
        };
        let page = dl(vec![
            cache_test_group(1.0, 0, images(9)),
            cache_test_soft_masked(images(5), images(6)),
            cache_test_layer(1, true, vec![cache_test_group(0.5, 0, images(7))]),
        ]
        .into_iter()
        .chain(images(13))
        .collect());

        let layers = LayerSet::new();
        // A 64×64 image at full size is 16 KiB: a budget of 40 KiB lets two
        // of the whole-image conversions run at once and never three.
        let budget = ConversionBudget::new(40 << 10);
        let serial = preprocess_images(&page, None, &layers, false, &budget);
        assert_eq!(budget.most_in_use.load(Ordering::Relaxed), 16 << 10);
        let parallel = preprocess_images(&page, None, &layers, true, &budget);
        let most = budget.most_in_use.load(Ordering::Relaxed);
        assert!(
            most == 16 << 10 || most == 32 << 10,
            "{most} bytes of full-size conversions at once"
        );
        let describe = |image: &PreprocessedImage| {
            let sum: u64 = image.data.iter().map(|&b| u64::from(b)).sum();
            format!(
                "<{}x{} {} {} {sum}>",
                image.width, image.height, image.adj_sx, image.adj_sy
            )
        };
        let shape = cache_shape_with(&serial, &describe);
        assert_eq!(cache_shape_with(&parallel, &describe), shape);
        assert_eq!(shape.matches('<').count(), 40);
        // The streamed, whole and upscaled paths were all taken.
        for size in ["<20x20 ", "<64x64 ", "<150x150 ", "<37x37 "] {
            assert!(shape.contains(size), "no {size} entry in {shape}");
        }
    }

    /// Each image entry's buffer, in the order of the page.
    fn cache_test_buffers(entries: &[CacheEntry<PreprocessedImage>]) -> Vec<*const Vec<u8>> {
        entries
            .iter()
            .flat_map(|e| match e {
                CacheEntry::Empty => vec![],
                CacheEntry::Image(image) => vec![Arc::as_ptr(&image.data)],
                CacheEntry::Children(children) => cache_test_buffers(children),
                CacheEntry::Masked { content, mask } => {
                    let mut buffers = cache_test_buffers(content);
                    buffers.extend(cache_test_buffers(mask));
                    buffers
                }
            })
            .collect()
    }

    /// For each image of `page`, the index of the first image whose buffer
    /// it shares: `[0, 0, 2, 0]` is three placements of one conversion and
    /// one of another. The same in parallel and in order.
    fn cache_test_sharing(page: &DisplayList) -> Vec<usize> {
        let layers = LayerSet::new();
        let budget = ConversionBudget::new(ConversionBudget::PAGE);
        let sharing = |parallel| {
            let entries = preprocess_images(page, None, &layers, parallel, &budget);
            let buffers = cache_test_buffers(&entries);
            buffers
                .iter()
                .map(|b| buffers.iter().position(|first| first == b).unwrap())
                .collect::<Vec<_>>()
        };
        let serial = sharing(false);
        assert_eq!(
            sharing(true),
            serial,
            "parallel and serial share differently"
        );
        serial
    }

    /// One image drawn several times is converted once: placements that
    /// differ only in where they are drawn share a buffer, and anything that
    /// changes the pixels gets its own.
    #[test]
    fn placements_of_one_image_share_a_conversion() {
        let samples = match cache_test_gradient(64, 7, Matrix::new(1.0, 0.0, 0.0, 1.0, 0.0, 0.0)) {
            DisplayElement::Image { sample_data, .. } => sample_data,
            _ => unreachable!(),
        };
        // A placement of `samples` drawn `size` wide at `x`, then changed
        // by `change`.
        let placed_with =
            |samples: &Arc<Vec<u8>>, size: f64, x: f64, change: &dyn Fn(&mut ImageParams)| {
                let mut params = ImageParams {
                    width: 64,
                    height: 64,
                    color_space: ImageColorSpace::DeviceRGB,
                    bits_per_component: 8,
                    ctm: Matrix::new(size, 0.0, 0.0, size.abs(), x, 0.0),
                    image_matrix: Matrix::new(64.0, 0.0, 0.0, 64.0, 0.0, 0.0),
                    ..ImageParams::default()
                };
                change(&mut params);
                DisplayElement::Image {
                    sample_data: Arc::clone(samples),
                    params,
                }
            };
        let placed = |size: f64, x: f64| placed_with(&samples, size, x, &|_| {});
        let invert = TransferState {
            gray: Some(Arc::new((0..256).map(|i| 1.0 - i as f64 / 255.0).collect())),
            color: None,
        };
        let inverted = |x: f64| {
            let invert = invert.clone();
            placed_with(&samples, 20.0, x, &move |p| p.transfer = invert.clone())
        };

        // Where it is drawn, mirrored or not, and in which container: one
        // conversion.
        let page = dl(vec![
            placed(20.0, 0.0),
            placed(20.0, 30.0),
            placed(-20.0, 90.0),
            cache_test_group(1.0, 0, vec![placed(20.0, 5.0)]),
            cache_test_soft_masked(vec![placed(20.0, 0.0)], vec![placed(20.0, 9.0)]),
        ]);
        assert_eq!(cache_test_sharing(&page), [0; 6]);

        // Anything the pixels depend on: its own conversion.
        let other_samples = Arc::new(samples.to_vec());
        let page = dl(vec![
            placed(20.0, 0.0),
            // 1: another size.
            placed(30.0, 0.0),
            // 2: drawn at its own size, not resampled; 3 shares it.
            placed(64.0, 0.0),
            placed(64.0, 70.0),
            // 4: a colour key.
            placed_with(&samples, 20.0, 0.0, &|p| p.mask_color = Some(vec![0, 0, 7])),
            // 5: another rendering intent.
            placed_with(&samples, 20.0, 0.0, &|p| p.rendering_intent ^= 1),
            // 6: the samples read as another colour space.
            placed_with(&samples, 20.0, 0.0, &|p| {
                p.color_space = ImageColorSpace::Lab {
                    white_point: [0.95, 1.0, 1.09],
                    range: [-100.0, 100.0, -100.0, 100.0],
                }
            }),
            // 7: other samples, though equal byte for byte.
            placed_with(&other_samples, 20.0, 0.0, &|_| {}),
            // 8: a transfer function; 9 shares it.
            inverted(0.0),
            inverted(40.0),
            // 10: the same function where it does not apply is no function,
            // so the image is the plain one again.
            cache_test_group(0.5, 0, vec![inverted(0.0)]),
            // 11: rotated, through the other filter.
            placed_with(&samples, 20.0, 0.0, &|p| {
                p.ctm = Matrix::new(0.0, 20.0, -20.0, 0.0, 30.0, 0.0)
            }),
            // 12: the samples read at another depth.
            placed_with(&samples, 20.0, 0.0, &|p| p.bits_per_component = 16),
            // 13: to be interpolated.
            placed_with(&samples, 20.0, 0.0, &|p| p.interpolate = true),
            // 14 and 15: the first rows of the samples read as a narrower
            // image and as a shorter one, drawn at their own size: not
            // resampled, like 2, but not the same image.
            placed_with(&samples, 20.0, 0.0, &|p| {
                p.width = 32;
                p.ctm = Matrix::new(32.0, 0.0, 0.0, 64.0, 0.0, 0.0);
                p.image_matrix = Matrix::new(32.0, 0.0, 0.0, 64.0, 0.0, 0.0);
            }),
            placed_with(&samples, 20.0, 0.0, &|p| {
                p.height = 32;
                p.ctm = Matrix::new(64.0, 0.0, 0.0, 32.0, 0.0, 0.0);
                p.image_matrix = Matrix::new(64.0, 0.0, 0.0, 32.0, 0.0, 0.0);
            }),
        ]);
        assert_eq!(
            cache_test_sharing(&page),
            [0, 1, 2, 2, 4, 5, 6, 7, 8, 8, 0, 11, 12, 13, 14, 15]
        );
    }

    /// Conversions that would exceed the budget together run one after
    /// another; one larger than the whole budget still runs, alone.
    #[test]
    fn the_conversion_budget_bounds_what_runs_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let budget = ConversionBudget::new(100);
        let (holding, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            // 60 at a time fits once; 500 fits only alone; 30 fits three
            // times but never beside a 500.
            for bytes in [60, 60, 500, 30, 30, 30, 60, 500, 30] {
                let (budget, holding, most) = (&budget, &holding, &most);
                scope.spawn(move || {
                    for _ in 0..50 {
                        let share = budget.take(bytes);
                        let now = holding.fetch_add(bytes, Ordering::SeqCst) + bytes;
                        most.fetch_max(now, Ordering::SeqCst);
                        assert!(now <= 100 || now == bytes, "{now} held with {bytes} taken");
                        std::thread::sleep(std::time::Duration::from_micros(200));
                        holding.fetch_sub(bytes, Ordering::SeqCst);
                        drop(share);
                    }
                });
            }
        });
        assert_eq!(*budget.in_use.lock().unwrap(), 0);
        // Shares did run side by side when they fitted.
        assert!(most.load(Ordering::SeqCst) >= 500);
    }

    /// The viewer's cache descends into every layer, since the viewer
    /// toggles layers without rebuilding it; `get` keeps its top-level
    /// meaning.
    #[test]
    fn image_cache_has_the_shape_of_every_layer() {
        let cache = ImageCache::build(&cache_test_page(), None);
        assert_eq!(cache_shape(cache.entries()), "I[I[I]][I]I");
        assert!(cache.get(0).is_some());
        assert!(cache.get(1).is_none());
        assert!(cache.get(3).is_some());
        assert!(cache.get(4).is_none());
    }
}

#[cfg(test)]
mod clip_span_tests {
    use super::{CLIP_MASK_CACHE_BYTES, clip_mask_cache_capacity, mask_row_span, unit_to_byte};

    /// The span by the obvious route: look at every sample.
    fn span_slowly(mask: &[u8], width: usize, py: u32, x0: u32, x1: u32) -> Option<(u32, u32)> {
        let row = &mask[py as usize * width..(py as usize + 1) * width];
        let lit: Vec<u32> = (x0..x1).filter(|&x| row[x as usize] != 0).collect();
        Some((*lit.first()?, *lit.last()? + 1))
    }

    #[test]
    fn a_row_span_is_the_first_and_last_unmasked_sample() {
        // Every run of every length at every offset, in a row long enough
        // to have whole eight-sample chunks and a tail, searched over every
        // sub-range.
        let width = 21;
        for start in 0..width {
            for end in start..=width {
                let mut mask = vec![0u8; width * 2];
                mask[width + start..width + end].fill(200);
                for x0 in 0..width as u32 {
                    for x1 in x0..=width as u32 {
                        assert_eq!(
                            mask_row_span(&mask, width, 1, x0, x1),
                            span_slowly(&mask, width, 1, x0, x1),
                            "run {start}..{end}, searched {x0}..{x1}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_row_span_runs_from_the_first_sample_to_the_last_across_gaps() {
        // The span is not the mask: holes inside it are still tested by
        // the caller, sample by sample.
        let mut mask = vec![0u8; 40];
        for x in [3, 4, 17, 30, 31] {
            mask[x] = 1;
        }
        assert_eq!(mask_row_span(&mask, 40, 0, 0, 40), Some((3, 32)));
        assert_eq!(mask_row_span(&mask, 40, 0, 5, 30), Some((17, 18)));
        assert_eq!(mask_row_span(&mask, 40, 0, 5, 17), None);
        assert_eq!(mask_row_span(&mask, 40, 0, 12, 12), None);
    }

    #[test]
    fn a_row_outside_the_mask_has_no_span() {
        let mask = vec![255u8; 16];
        assert_eq!(mask_row_span(&mask, 8, 1, 0, 8), Some((0, 8)));
        assert_eq!(mask_row_span(&mask, 8, 2, 0, 8), None);
    }

    #[test]
    fn a_component_becomes_the_byte_round_would_give() {
        let by_round = |v: f64| (v * 255.0).round().clamp(0.0, 255.0) as u8;
        // A fine sweep across and beyond the unit range ...
        for i in -2_000..=1_002_000 {
            let v = f64::from(i) / 1_000_000.0;
            assert_eq!(unit_to_byte(v), by_round(v), "{v}");
        }
        // ... every half-way point, where the rounding direction shows, and
        // the nearest values either side of each ...
        for byte in 0..=255u32 {
            let half = (f64::from(byte) + 0.5) / 255.0;
            for v in [
                half,
                half.next_down(),
                half.next_up(),
                f64::from(byte) / 255.0,
            ] {
                assert_eq!(unit_to_byte(v), by_round(v), "{v}");
            }
        }
        // ... and what is not a colour at all.
        for v in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -0.0,
            -1e-300,
            1e300,
            f64::MIN_POSITIVE,
        ] {
            assert_eq!(unit_to_byte(v), by_round(v), "{v}");
        }
    }

    #[test]
    fn the_clip_mask_cache_is_bounded_in_bytes() {
        // A letter-width band at 300 dpi: 2,550 x 268.
        let band = 2550 * 268;
        assert_eq!(clip_mask_cache_capacity(band), 49);
        assert!(clip_mask_cache_capacity(band) * band <= CLIP_MASK_CACHE_BYTES);
        // A mask too large for the budget is still worth keeping a few of:
        // a clip re-established after every `Q` is the common case.
        assert_eq!(clip_mask_cache_capacity(CLIP_MASK_CACHE_BYTES), 4);
        assert_eq!(clip_mask_cache_capacity(usize::MAX), 4);
        assert_eq!(clip_mask_cache_capacity(0), CLIP_MASK_CACHE_BYTES);
    }
}

#[cfg(test)]
mod image_pixel_span_tests {
    use super::*;

    /// Every pixel whose centre lands in the image is inside the span, for
    /// images placed upright, flipped, rotated and sheared, at several
    /// viewports and scales.
    #[test]
    fn the_span_holds_every_pixel_the_image_covers() {
        let (w, h) = (7u32, 5u32);
        let placements = [
            Matrix {
                a: 3.0,
                b: 0.0,
                c: 0.0,
                d: 3.0,
                tx: 10.2,
                ty: 4.7,
            },
            Matrix {
                a: 3.0,
                b: 0.0,
                c: 0.0,
                d: -3.0,
                tx: 10.0,
                ty: 30.0,
            },
            Matrix {
                a: 0.0,
                b: 2.5,
                c: -2.5,
                d: 0.0,
                tx: 40.0,
                ty: 3.0,
            },
            Matrix {
                a: 2.0,
                b: 1.0,
                c: -1.0,
                d: 2.0,
                tx: 25.5,
                ty: 8.25,
            },
            Matrix {
                a: 0.01,
                b: 0.0,
                c: 0.0,
                d: 0.01,
                tx: 12.5,
                ty: 12.5,
            },
            Matrix {
                a: 40.0,
                b: 0.0,
                c: 0.0,
                d: 40.0,
                tx: -100.0,
                ty: -80.0,
            },
            Matrix {
                a: 3.0,
                b: 0.0,
                c: 0.0,
                d: 3.0,
                tx: 500.0,
                ty: 500.0,
            },
        ];
        let (out_w, out_h) = (64u32, 48u32);
        for m in placements {
            let inv = m.invert().expect("placement inverts");
            for (vp, scale) in [
                ((0.0, 0.0), (1.0, 1.0)),
                ((3.0, 20.0), (1.0, 1.0)),
                ((-5.5, 2.25), (1.5, 0.75)),
            ] {
                let span = image_pixel_span(&m, (w, h), vp, scale, (out_w, out_h));
                let mut covered = 0;
                for by in 0..out_h as usize {
                    for bx in 0..out_w as usize {
                        let dx = (bx as f64 + 0.5) / scale.0 + vp.0;
                        let dy = (by as f64 + 0.5) / scale.1 + vp.1;
                        let ix = (inv.a * dx + inv.c * dy + inv.tx).floor();
                        let iy = (inv.b * dx + inv.d * dy + inv.ty).floor();
                        if ix < 0.0 || ix >= w as f64 || iy < 0.0 || iy >= h as f64 {
                            continue;
                        }
                        covered += 1;
                        let (rows, cols) = span.clone().expect("a covered pixel means a span");
                        assert!(
                            rows.contains(&by) && cols.contains(&bx),
                            "pixel ({bx}, {by}) outside {cols:?} × {rows:?} for {m:?}"
                        );
                    }
                }
                if let Some((rows, cols)) = &span {
                    assert!(rows.end <= out_h as usize && cols.end <= out_w as usize);
                    // The bound is tight to within its slack: a small image
                    // does not get the whole pixmap.
                    if covered > 0 && covered < 200 {
                        assert!(rows.len() * cols.len() < (out_w * out_h) as usize);
                    }
                }
            }
        }
    }

    /// An image wholly off the pixmap reaches no pixel.
    #[test]
    fn an_image_off_the_pixmap_has_no_span() {
        let m = Matrix {
            a: 3.0,
            b: 0.0,
            c: 0.0,
            d: 3.0,
            tx: 500.0,
            ty: 500.0,
        };
        assert!(image_pixel_span(&m, (7, 5), (0.0, 0.0), (1.0, 1.0), (64, 48)).is_none());
    }

    /// A placement with no finite bound falls back to every pixel.
    #[test]
    fn a_placement_without_a_bound_is_tested_everywhere() {
        let m = Matrix {
            a: f64::NAN,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        assert_eq!(
            image_pixel_span(&m, (7, 5), (0.0, 0.0), (1.0, 1.0), (64, 48)),
            Some((0..48, 0..64))
        );
    }
}

#[cfg(test)]
mod clip_shortcut_tests {
    use super::*;

    fn rect_path(x0: f64, y0: f64, x1: f64, y1: f64) -> PsPath {
        PsPath {
            segments: vec![
                PathSegment::MoveTo(x0, y0),
                PathSegment::LineTo(x1, y0),
                PathSegment::LineTo(x1, y1),
                PathSegment::LineTo(x0, y1),
                PathSegment::ClosePath,
            ],
        }
    }

    /// The mask `path` fills in a `w` × `h` pixmap under `transform`, as a
    /// clip makes it.
    fn filled(path: &PsPath, transform: Transform, w: u32, h: u32) -> Mask {
        let mut mask = Mask::new(w, h).unwrap();
        let skia_path = build_skia_path(path).unwrap();
        mask.fill_path(
            &skia_path,
            stet_tiny_skia::FillRule::Winding,
            false,
            transform,
        );
        mask
    }

    /// A path said to miss the pixmap fills none of it — at a scale that is
    /// not one, off the origin, flipped, and for curves, whose control
    /// points lie outside the curve itself.
    #[test]
    fn a_path_that_misses_fills_nothing() {
        let (w, h) = (64u32, 40u32);
        let transforms = [
            Transform::identity(),
            Transform::from_row(0.7, 0.0, 0.0, 0.7, -13.3, 5.9),
            Transform::from_row(1.9, 0.0, 0.0, -1.9, 20.0, 90.0),
            Transform::from_row(0.6, 0.8, -0.8, 0.6, 30.0, -10.0),
        ];
        let mut misses = 0;
        let mut hits = 0;
        for transform in transforms {
            for i in 0..40 {
                for j in 0..40 {
                    let (x, y) = (i as f64 * 9.0 - 150.0, j as f64 * 7.0 - 120.0);
                    let mut path = rect_path(x, y, x + 11.5, y + 6.25);
                    if (i + j) % 3 == 0 {
                        path.segments.insert(
                            2,
                            PathSegment::CurveTo {
                                x1: x + 30.0,
                                y1: y - 20.0,
                                x2: x + 30.0,
                                y2: y + 20.0,
                                x3: x + 11.5,
                                y3: y + 3.0,
                            },
                        );
                    }
                    if clip_path_misses_output(&path, &transform, w, h) {
                        misses += 1;
                        let mask = filled(&path, transform, w, h);
                        assert!(
                            mask.data().iter().all(|&b| b == 0),
                            "{path:?} {transform:?}"
                        );
                    } else {
                        hits += 1;
                    }
                }
            }
        }
        // Both answers were given, so the test tested something.
        assert!(misses > 1000 && hits > 100, "{misses} misses, {hits} hits");
    }

    /// Intersecting masks eight samples at a time gives what multiplying
    /// each sample out gives, for masks of 0 and 255 and for soft ones, and
    /// for lengths that are not a multiple of eight.
    #[test]
    fn masks_intersect_as_sample_by_sample() {
        let mut seed = 0x1234_5678_9ABC_DEF1u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for (w, h) in [(64u32, 3u32), (37, 5), (7, 1), (129, 2)] {
            for binary in [true, false] {
                let mut a = Mask::new(w, h).unwrap();
                let mut b = Mask::new(w, h).unwrap();
                for mask in [&mut a, &mut b] {
                    let mut run = 0;
                    let mut value = 0u8;
                    for sample in mask.data_mut() {
                        if run == 0 {
                            run = 1 + next() % 23;
                            value = match (binary, next() % 3) {
                                (_, 0) => 0,
                                (_, 1) => 255,
                                (true, _) => 255,
                                (false, _) => (next() % 256) as u8,
                            };
                        }
                        run -= 1;
                        *sample = value;
                    }
                }
                let expected: Vec<u8> = a
                    .data()
                    .iter()
                    .zip(b.data())
                    .map(|(&d, &s)| ((d as u16 * s as u16 + 127) / 255) as u8)
                    .collect();
                intersect_masks(&mut a, &b);
                assert_eq!(a.data(), expected.as_slice(), "{w}x{h} binary={binary}");
            }
        }
    }

    /// A path marks no pixel outside the bounds worked out for it, which is
    /// what a clip mask's bounds promise.
    #[test]
    fn a_path_marks_nothing_outside_its_bounds() {
        let (w, h) = (64u32, 40u32);
        let transforms = [
            Transform::identity(),
            Transform::from_row(0.7, 0.0, 0.0, 0.7, -13.3, 5.9),
            Transform::from_row(1.9, 0.0, 0.0, -1.9, 20.0, 90.0),
            Transform::from_row(0.6, 0.8, -0.8, 0.6, 30.0, -10.0),
        ];
        let mut marked = 0;
        for transform in transforms {
            for i in 0..40 {
                for j in 0..40 {
                    let (x, y) = (i as f64 * 4.5 - 60.0, j as f64 * 3.5 - 50.0);
                    let mut path = rect_path(x, y, x + 11.5, y + 6.25);
                    if (i + j) % 3 == 0 {
                        path.segments.insert(
                            2,
                            PathSegment::CurveTo {
                                x1: x + 30.0,
                                y1: y - 20.0,
                                x2: x + 30.0,
                                y2: y + 20.0,
                                x3: x + 11.5,
                                y3: y + 3.0,
                            },
                        );
                    }
                    let mask = ClipMask {
                        mask: filled(&path, transform, w, h),
                        bounds: clip_path_bounds(&path, &transform, w, h),
                        key: None,
                    };
                    assert!(mask.is_zero_outside_bounds(), "{path:?} {transform:?}");
                    marked += mask.data().iter().any(|&b| b != 0) as u32;
                }
            }
        }
        assert!(marked > 1000, "{marked} paths marked something");
    }

    fn band_state() -> BandState {
        BandState {
            clip_region: None,
            spare_mask: None,
            clip_mask_cache: HashMap::new(),
            clip_mask_seen: HashSet::new(),
            clip_meetings: ClipMeetings::default(),
            stroke_run: StrokeRun::default(),
            mask_pool: Vec::new(),
            cmyk_buffer: None,
            op_bg_snapshot: None,
            op_touched: None,
            spot_mask: None,
        }
    }

    const SURFACE: (u32, u32) = (64, 40);

    /// The clips the tests intersect: two that cover the surface, as a page
    /// and a frame on it do, and smaller ones that overlap, touch and miss
    /// each other.
    fn clip_paths() -> Vec<PsPath> {
        let mut curved = rect_path(20.0, 8.0, 50.0, 30.0);
        curved.segments.insert(
            2,
            PathSegment::CurveTo {
                x1: 70.0,
                y1: 0.0,
                x2: 70.0,
                y2: 40.0,
                x3: 50.0,
                y3: 30.0,
            },
        );
        vec![
            rect_path(-5.0, -5.0, 100.0, 100.0),
            rect_path(0.0, 0.0, 64.0, 40.0),
            rect_path(3.2, 4.7, 30.1, 20.6),
            rect_path(25.0, 10.0, 60.0, 38.0),
            rect_path(40.0, 1.0, 44.0, 39.0),
            rect_path(1.0, 30.0, 10.0, 39.0),
            curved,
        ]
    }

    /// The mask of the `index`th clip path, as `clip_path_unified` makes it.
    fn clip_mask(index: usize) -> ClipMask {
        let (w, h) = SURFACE;
        let path = &clip_paths()[index];
        ClipMask {
            mask: filled(path, Transform::identity(), w, h),
            bounds: clip_path_bounds(path, &Transform::identity(), w, h),
            key: Some(hash_clip_path(path, &FillRule::NonZeroWinding)),
        }
    }

    /// Intersecting clip masks within their bounds gives the samples that
    /// multiplying whole masks gives — whichever of the two is shared, in
    /// whichever order, and when the same intersection is asked for again
    /// and is found rather than made.
    #[test]
    fn bounded_intersections_are_whole_mask_intersections() {
        let (w, h) = SURFACE;
        let count = clip_paths().len();
        let mut state = band_state();
        let mut found = 0;
        for round in 0..3 {
            for i in 0..count {
                for j in 0..count {
                    for sharing in 0..4 {
                        let (a, b) = (Arc::new(clip_mask(i)), Arc::new(clip_mask(j)));
                        let mut expected = filled(&clip_paths()[i], Transform::identity(), w, h);
                        intersect_masks(&mut expected, &b.mask);
                        // Something else holding a mask is what makes it shared.
                        let _held_a = (sharing & 1 != 0).then(|| Arc::clone(&a));
                        let _held_b = (sharing & 2 != 0).then(|| Arc::clone(&b));
                        let before = state.clip_mask_cache.len();
                        let cached = ClipMask::product_key(&a, &b)
                            .is_some_and(|key| state.clip_mask_cache.contains_key(&key));
                        found += cached as u32;
                        let product = state.intersect_clip_masks(a, b);
                        let what = format!("round {round}: {i} x {j}, sharing {sharing}");
                        assert_eq!(product.data(), expected.data(), "{what}");
                        assert!(product.is_zero_outside_bounds(), "{what}");
                        assert!(state.clip_mask_cache.len() >= before, "{what}");
                        // A third clip on top, which is how a chain goes on.
                        let third = Arc::new(clip_mask((i + j) % count));
                        intersect_masks(&mut expected, &third.mask);
                        let chain = state.intersect_clip_masks(product, third);
                        assert_eq!(chain.data(), expected.data(), "{what}, then a third");
                        assert!(chain.is_zero_outside_bounds(), "{what}, then a third");
                        state.recycle_mask(chain);
                    }
                }
            }
        }
        assert!(found > 100, "{found} intersections were found already made");
    }

    /// A mask from the pool lets nothing through, whatever it held when it
    /// was put there.
    #[test]
    fn a_recycled_mask_comes_back_blank() {
        let (w, h) = SURFACE;
        let mut state = band_state();
        for index in 0..clip_paths().len() {
            state.recycle_mask(Arc::new(clip_mask(index)));
            let mask = state.take_mask(w, h);
            assert!(mask.data().iter().all(|&b| b == 0), "clip {index}");
            assert!(mask.bounds.is_empty() && mask.key.is_none());
            state.recycle_mask(mask);
        }
        // A spare mask handed over by the PostScript device says nothing of
        // what it holds.
        state.spare_mask = Some(filled(&clip_paths()[3], Transform::identity(), w, h));
        let mask = state.take_mask(w, h);
        assert!(mask.data().iter().all(|&b| b == 0));
    }

    /// Clipping a mask to a rectangle zeroes what lies outside it and
    /// nothing else, whether the mask is written to or, being shared,
    /// copied.
    #[test]
    fn a_mask_clipped_to_a_rectangle_is_zero_outside_it() {
        let (w, h) = SURFACE;
        let rects = [
            ClipRect::whole(w, h),
            ClipRect::EMPTY,
            ClipRect {
                x0: 10,
                y0: 5,
                x1: 45,
                y1: 33,
            },
            ClipRect {
                x0: 50,
                y0: 0,
                x1: 64,
                y1: 12,
            },
        ];
        let mut state = band_state();
        for index in 0..clip_paths().len() {
            for rect in rects {
                for shared in [false, true] {
                    let mask = Arc::new(clip_mask(index));
                    let held = shared.then(|| Arc::clone(&mask));
                    let expected: Vec<u8> = mask
                        .data()
                        .iter()
                        .enumerate()
                        .map(|(at, &sample)| {
                            let (x, y) = (at as u32 % w, at as u32 / w);
                            let inside = x >= rect.x0 && x < rect.x1 && y >= rect.y0 && y < rect.y1;
                            if inside { sample } else { 0 }
                        })
                        .collect();
                    let clipped = state.clip_mask_to_rect(mask, &rect);
                    assert_eq!(clipped.data(), expected.as_slice(), "clip {index}");
                    assert!(clipped.is_zero_outside_bounds(), "clip {index}");
                    if let Some(held) = held {
                        assert_eq!(held.data(), clip_mask(index).data(), "the shared mask");
                    }
                    state.recycle_mask(clipped);
                }
            }
        }
    }

    #[test]
    fn a_path_without_points_is_not_a_miss() {
        let empty = PsPath { segments: vec![] };
        assert!(!clip_path_misses_output(
            &empty,
            &Transform::identity(),
            10,
            10
        ));
        let closed = PsPath {
            segments: vec![PathSegment::ClosePath],
        };
        assert!(!clip_path_misses_output(
            &closed,
            &Transform::identity(),
            10,
            10
        ));
        let nan = rect_path(f64::NAN, 0.0, 5.0, 5.0);
        assert!(!clip_path_misses_output(
            &nan,
            &Transform::identity(),
            10,
            10
        ));
    }
}

#[cfg(test)]
mod clip_coverage_tests {
    use super::*;
    use stet_graphics::device::ColorStop;

    const WHITE: [u8; 4] = [255, 255, 255, 255];
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    /// Black over white through a clip that lets 128 of 255 through.
    const HALF: [u8; 4] = [127, 127, 127, 255];

    /// A white surface three pixels square, and a clip whose columns let
    /// through nothing, about half, and everything.
    fn surface_and_clip() -> (Pixmap, Mask) {
        let mut surface = Pixmap::new(3, 3).unwrap();
        surface.fill(stet_tiny_skia::Color::WHITE);
        let mut clip = Mask::new(3, 3).unwrap();
        for row in clip.data_mut().as_chunks_mut::<3>().0 {
            *row = [0, 128, 255];
        }
        (surface, clip)
    }

    /// Every row reads: untouched, half painted, painted.
    fn assert_blended(surface: &Pixmap) {
        for row in surface.data().as_chunks::<12>().0 {
            assert_eq!(row[0..4], WHITE, "outside the clip");
            assert_eq!(row[4..8], HALF, "on its edge");
            assert_eq!(row[8..12], BLACK, "inside it");
        }
    }

    fn black_stops() -> Vec<ColorStop> {
        [0.0, 1.0]
            .into_iter()
            .map(|position| ColorStop {
                position,
                color: DeviceColor::from_gray(0.0),
                raw_components: vec![0.0],
                source_components: Vec::new(),
            })
            .collect()
    }

    #[test]
    fn full_coverage_keeps_what_was_painted_and_none_what_was_there() {
        let was = [10, 20, 30, 40];
        let mut px = [200, 100, 50, 255];
        settle_covered(&mut px, was, 255);
        assert_eq!(px, [200, 100, 50, 255]);
        settle_covered(&mut px, was, 0);
        assert_eq!(px, was);
        let mut px = [0, 0, 0, 255];
        settle_covered(&mut px, WHITE, 128);
        assert_eq!(px, HALF);
        // Fewer channels painted, fewer blended.
        let mut px = [0, 0, 0, 77];
        settle_covered(&mut px[..3], WHITE, 128);
        assert_eq!(px, [127, 127, 127, 77]);
    }

    /// The second colour written to an edge pixel replaces the first, as it
    /// would on a pixel wholly inside: it is not laid over it.
    #[test]
    fn a_pixel_painted_twice_blends_with_what_it_first_held() {
        let mut data = WHITE.to_vec();
        let mut edges = ClipEdgePixels::default();
        for colour in [[255, 0, 0, 255], BLACK] {
            let was = edges.before(&data, 0);
            data.copy_from_slice(&colour);
            settle_covered(&mut data, was, 128);
        }
        assert_eq!(data, HALF);
    }

    #[test]
    fn only_pixels_covered_in_part_are_noted() {
        let (surface, clip) = surface_and_clip();
        let mut edges = ClipEdgePixels::default();
        edges.note_edges(surface.data(), clip.data(), 3, 0..3, 0..3);
        let mut noted: Vec<usize> = edges.0.keys().copied().collect();
        noted.sort_unstable();
        assert_eq!(noted, [4, 16, 28]);
    }

    /// For a clip of 0 and 255 the widened clip is the old rule: a pixel
    /// is painted if the clip lets it through or lets a neighbour through.
    #[test]
    fn a_widened_clip_reaches_one_pixel_further() {
        let (w, h): (usize, usize) = (5, 4);
        #[rustfmt::skip]
        let clip = [
            0,   0, 0,   0, 0,
            0, 255, 0,   0, 0,
            0,   0, 0,   0, 0,
            0,   0, 0,   0, 90,
        ];
        for by in 0..h {
            for bx in 0..w {
                let near = |x: usize, y: usize| bx.abs_diff(x) <= 1 && by.abs_diff(y) <= 1;
                let want = if near(1, 1) {
                    255
                } else if near(4, 3) {
                    90
                } else {
                    0
                };
                assert_eq!(
                    widened_clip_coverage(&clip, w, h, bx, by),
                    want,
                    "({bx}, {by})"
                );
            }
        }
    }

    #[test]
    fn an_axial_shading_blends_by_the_clip() {
        let (mut surface, clip) = surface_and_clip();
        let params = AxialShadingParams {
            x0: 0.0,
            y0: 0.0,
            x1: 3.0,
            y1: 0.0,
            color_stops: black_stops().into(),
            extend_start: true,
            extend_end: true,
            ctm: Matrix::default(),
            bbox: None,
            color_space: ShadingColorSpace::DeviceGray,
            overprint: false,
            overprint_mode: 0,
            painted_channels: stet_graphics::device::CMYK_ALL,
            alpha: 1.0,
            blend_mode: 0,
            alpha_is_shape: false,
            spot_tint_blend: false,
            rendering_intent: 0,
            transfer: TransferState::default(),
        };
        render_axial_shading(
            &mut surface,
            &params,
            0.0,
            0.0,
            1.0,
            1.0,
            Some(&clip),
            false,
            None,
            None,
            None,
        );
        assert_blended(&surface);
    }

    #[test]
    fn a_radial_shading_blends_by_the_clip() {
        let (mut surface, clip) = surface_and_clip();
        let params = RadialShadingParams {
            x0: 1.5,
            y0: 1.5,
            r0: 0.0,
            x1: 1.5,
            y1: 1.5,
            r1: 10.0,
            color_stops: black_stops().into(),
            extend_start: true,
            extend_end: true,
            ctm: Matrix::default(),
            bbox: None,
            color_space: ShadingColorSpace::DeviceGray,
            overprint: false,
            overprint_mode: 0,
            painted_channels: stet_graphics::device::CMYK_ALL,
            alpha: 1.0,
            blend_mode: 0,
            alpha_is_shape: false,
            spot_tint_blend: false,
            rendering_intent: 0,
            transfer: TransferState::default(),
        };
        render_radial_shading(
            &mut surface,
            &params,
            0.0,
            0.0,
            1.0,
            1.0,
            Some(&clip),
            false,
            None,
            None,
            None,
        );
        assert_blended(&surface);
    }

    /// A row blended by its mask at once is the row blended a pixel at a
    /// time, for every content value over every backdrop value at every
    /// mask value, on parents that start at the backdrop, at the content
    /// and at either end.
    #[test]
    fn a_row_blended_by_its_mask_is_its_pixels_blended() {
        // The loop as it stood: a shut pixel and an unmoved channel passed
        // over, the rest moved and held within a byte.
        fn one_at_a_time(parent: &mut [u8], content: &[u8], backdrop: &[u8], mask: &[u8]) {
            for (x, &m) in mask.iter().enumerate() {
                let m = i32::from(m);
                if m == 0 {
                    continue;
                }
                for c in 0..4 {
                    let i = x * 4 + c;
                    let delta = i32::from(content[i]) - i32::from(backdrop[i]);
                    if delta != 0 {
                        let masked_delta = if delta > 0 {
                            (delta * m + 128) / 255
                        } else {
                            (delta * m - 128) / 255
                        };
                        parent[i] = (i32::from(parent[i]) + masked_delta).clamp(0, 255) as u8;
                    }
                }
            }
        }

        // A pixel for each mask value and one over, so the lanes have a
        // remainder; every channel of a row holds the same content and
        // backdrop, and a different parent.
        let mask: Vec<u8> = (0..=256u32).map(|m| m as u8).collect();
        for content in 0..=255u8 {
            for backdrop in 0..=255u8 {
                let row = |px: [u8; 4]| px.repeat(mask.len());
                let content_row = row([content; 4]);
                let backdrop_row = row([backdrop; 4]);
                let mut got = row([backdrop, content, 0, 255]);
                let mut want = got.clone();
                blend_row_by_mask(&mut got, &content_row, &backdrop_row, &mask);
                one_at_a_time(&mut want, &content_row, &backdrop_row, &mask);
                assert_eq!(got, want, "content {content} over backdrop {backdrop}");
            }
        }
    }

    /// Rounding done in lanes is the library's rounding: halves away from
    /// zero either side of it, the numbers a breath off a half, numbers too
    /// large to have a fraction, and the ones that are not numbers.
    #[test]
    fn rounding_in_lanes_is_the_librarys_rounding() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut values = vec![
            0.0,
            -0.0,
            0.5,
            -0.5,
            1.5,
            2.5,
            -2.5,
            0.499_999_999_999_999_94,
            -0.499_999_999_999_999_94,
            4_503_599_627_370_495.5,
            4_503_599_627_370_496.0,
            9_007_199_254_740_993.0,
            1e300,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            f64::MIN_POSITIVE,
        ];
        for _ in 0..200_000 {
            let bits = next();
            // Any number at all, then ones the size a page works in, then
            // ones that sit on a half.
            values.push(f64::from_bits(bits));
            values.push((bits >> 11) as f64 / (1u64 << 53) as f64 * 4000.0 - 2000.0);
            values.push(((bits >> 40) as f64 - 8_000_000.0) / 2.0);
        }
        for v in values {
            for scale in [1.0, 255.0, 1e10] {
                let (got, want) = (round_half_away(v, scale), (v * scale).round());
                assert!(
                    got.to_bits() == want.to_bits() || (got.is_nan() && want.is_nan()),
                    "{v} by {scale}: {got} for {want}"
                );
            }
        }
    }

    /// A row of a radial gradient solved at once is the row solved a pixel
    /// at a time: circles one inside the other and side by side, a point
    /// for a start, the circles that make the equation a straight line,
    /// each way of extending, a page that turns the gradient, and a box.
    #[test]
    fn a_radial_row_is_solved_as_its_pixels_are() {
        let circles = [
            // x0, y0, r0, x1, y1, r1
            [300.0, 150.0, 0.0, 300.0, 150.0, 420.0],
            [300.0, 150.0, 0.0, 310.0, 160.0, 420.0],
            [100.0, 100.0, 30.0, 400.0, 180.0, 60.0],
            [100.0, 100.0, 80.0, 400.0, 100.0, 10.0],
            // As far apart as one is larger: not a quadratic.
            [100.0, 100.0, 0.0, 400.0, 100.0, 300.0],
            [250.0, 120.0, 40.0, 250.0, 120.0, 40.0],
            [0.5, 0.5, 0.0, 0.5, 0.5, 0.5],
        ];
        let pages = [
            Matrix {
                a: 1.3,
                b: 0.0,
                c: 0.0,
                d: -1.3,
                tx: 20.0,
                ty: 540.0,
            },
            Matrix {
                a: 0.9,
                b: 0.7,
                c: -0.6,
                d: 1.1,
                tx: 310.0,
                ty: -40.0,
            },
            Matrix {
                a: 800.0,
                b: 0.0,
                c: 0.0,
                d: 450.0,
                tx: 0.0,
                ty: 0.0,
            },
        ];
        let boxes = [None, Some((120.0, 60.0, 380.0, 200.0))];
        let mut rows = 0;
        for [x0, y0, r0, x1, y1, r1] in circles {
            for page in pages {
                let inv_ctm = page.invert().unwrap();
                for (bbox, extend) in boxes
                    .into_iter()
                    .zip([0u8, 3])
                    .chain([(None, 1), (None, 2)])
                {
                    let row = RadialRow {
                        inv_ctm,
                        bbox,
                        inv_sx: 1.0 / f64::from(300.0f32 / 72.0),
                        vp_x: 3.0,
                        x0,
                        y0,
                        r0,
                        x1,
                        y1,
                        r1,
                        extend_start: extend & 1 != 0,
                        extend_end: extend & 2 != 0,
                    };
                    for line in 0..40u32 {
                        let dev_y = f64::from(line * 17) * row.inv_sx + 1.5;
                        // Lengths that leave the lanes a remainder.
                        let px0 = line * 3;
                        let mut by_row = vec![0.0; 1001 + line as usize];
                        let mut dispatched = by_row.clone();
                        row.solve_row(&mut by_row, px0, dev_y);
                        row.solve(&mut dispatched, px0, dev_y);
                        for (i, (&got, &also)) in by_row.iter().zip(&dispatched).enumerate() {
                            let dev_x = f64::from(px0 + i as u32) * row.inv_sx + row.vp_x;
                            let (ux, uy) = inv_ctm.transform_point(dev_x, dev_y);
                            let outside = bbox.is_some_and(|(bx0, by0, bx1, by1)| {
                                ux < bx0 || ux > bx1 || uy < by0 || uy > by1
                            });
                            let want = solve_radial_t(
                                ux,
                                uy,
                                x0,
                                y0,
                                r0,
                                x1,
                                y1,
                                r1,
                                row.extend_start,
                                row.extend_end,
                            )
                            .filter(|_| !outside);
                            for got in [got, also] {
                                match want {
                                    // Either zero is the same place.
                                    Some(want) => assert_eq!(
                                        (got + 0.0).to_bits(),
                                        (want + 0.0).to_bits(),
                                        "pixel {i} of line {line}: {got} for {want}"
                                    ),
                                    None => assert!(got.is_nan(), "pixel {i} of line {line}"),
                                }
                            }
                        }
                        rows += 1;
                    }
                }
            }
        }
        assert_eq!(rows, 7 * 3 * 4 * 40);
    }

    /// Two triangles, the second over the first: the edge pixels are
    /// written twice and still come out as one layer of paint.
    /// A `StopFinder` gives the colour `interpolate_color_stops` does,
    /// wherever the last search left it: for stops in order, stops that
    /// share a position, stops out of order, and positions off the ends
    /// and not a number.
    #[test]
    fn a_stop_finder_finds_what_the_search_from_the_start_does() {
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let stop = |position: f64, shade: f64| stet_graphics::device::ColorStop {
            position,
            color: DeviceColor::from_rgb(shade, 1.0 - shade, shade * shade),
            raw_components: Vec::new(),
            source_components: Vec::new(),
        };
        let in_order: Vec<_> = (0..66).map(|i| stop(f64::from(i) / 65.0, next())).collect();
        let doubled: Vec<_> = [0.0, 0.25, 0.25, 0.25, 0.6, 0.6, 1.0]
            .into_iter()
            .map(|position| stop(position, next()))
            .collect();
        let out_of_order: Vec<_> = [0.0, 0.7, 0.3, 0.9, 0.5, 1.0]
            .into_iter()
            .map(|position| stop(position, next()))
            .collect();
        let one = vec![stop(0.5, 0.25)];
        for stops in [&in_order, &doubled, &out_of_order, &one, &Vec::new()] {
            let mut finder = StopFinder::new(stops);
            for trial in 0..4000 {
                let position = match trial % 9 {
                    0 => next() * 1.4 - 0.2,
                    1 => 0.25,
                    2 => 0.6,
                    3 => f64::NAN,
                    // A run of neighbours, as along a row of pixels.
                    _ => (f64::from(trial) / 4000.0 + next() * 0.01).fract(),
                };
                let (got, want) = (
                    finder.color(position),
                    interpolate_color_stops(stops, position),
                );
                assert_eq!(
                    [got.r, got.g, got.b].map(f64::to_bits),
                    [want.r, want.g, want.b].map(f64::to_bits),
                    "{} stops at {position}",
                    stops.len()
                );
            }
        }
    }

    #[test]
    fn a_mesh_shading_blends_by_the_clip_however_often_it_paints_a_pixel() {
        let (mut surface, clip) = surface_and_clip();
        let vertex = |x: f64, y: f64, gray: f64| ShadingVertex {
            x,
            y,
            color: DeviceColor::from_gray(gray),
            raw_components: vec![gray],
        };
        let covering = |gray: f64| stet_graphics::device::ShadingTriangle {
            v0: vertex(-10.0, -10.0, gray),
            v1: vertex(30.0, -10.0, gray),
            v2: vertex(-10.0, 30.0, gray),
        };
        let params = MeshShadingParams {
            triangles: vec![covering(0.5), covering(0.0)],
            ctm: Matrix::default(),
            bbox: None,
            color_space: ShadingColorSpace::DeviceGray,
            overprint: false,
            overprint_mode: 0,
            painted_channels: stet_graphics::device::CMYK_ALL,
            color_lut: None,
            color_lut_components: None,
            alpha: 1.0,
            blend_mode: 0,
            alpha_is_shape: false,
            rendering_intent: 0,
            transfer: TransferState::default(),
        };
        render_mesh_shading(
            &mut surface,
            &params,
            0.0,
            0.0,
            1.0,
            1.0,
            Some(&clip),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_blended(&surface);
    }
}
