// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Glyph path cache: caches charstring interpretation results per font.
//!
//! Stores glyph outlines in charstring coordinates (pre-FontMatrix, pre-CTM).
//! One cache entry per glyph per font, regardless of size/orientation.
//! FontMatrix and CTM transforms are still applied per-render.

use crate::display_list::DisplayElement;
use crate::graphics_state::PathSegment;
use crate::object::{EntityId, NameId};
use rustc_hash::FxHashMap;
use std::sync::Arc;

/// Cached glyph outline + width in charstring coordinates.
#[derive(Clone)]
pub struct CachedGlyph {
    pub segments: Arc<Vec<PathSegment>>,
    pub width_x: f64,
    pub width_y: f64,
}

/// Cached Type 3 glyph: display list elements + origin for translation.
#[derive(Clone)]
#[non_exhaustive]
pub struct CachedType3Glyph {
    pub elements: Vec<DisplayElement>,
    pub origin_dev_x: f64,
    pub origin_dev_y: f64,
    pub width: (f64, f64),
    /// The glyph's `setcachedevice` bounding box `[llx, lly, urx, ury]`, in
    /// glyph space.
    pub bbox: Option<[f64; 4]>,
    /// The glyph's writing-mode-1 metrics from `setcachedevice2`, in glyph
    /// space: the advance w1 and the vector v from its mode-0 origin to its
    /// mode-1 origin. `None` when the glyph gave only mode-0 metrics.
    pub mode1: Option<((f64, f64), (f64, f64))>,
    /// The linear part `[a b c d]` of the CTM the glyph was built under.
    /// Its marks are in device space, so they are replayed only under the
    /// same one: shown after a `scale` or a `rotate`, the glyph is built
    /// again. [`CachedType3Glyph::new`] gives the identity.
    pub device_matrix: [f64; 4],
    /// The indices in `elements` of each [`DisplayElement::InitClip`] that
    /// began putting back the clip the glyph was drawn inside, when a
    /// `grestore` in its procedure undid a clip of the glyph's own. The
    /// regions that followed it are left out: replaying the glyph puts
    /// back the clip in force then, which need not be the same. Every
    /// other clip in `elements` is the glyph's and moves with it.
    /// [`CachedType3Glyph::new`] gives none.
    pub clip_restores: Vec<usize>,
}

impl CachedType3Glyph {
    /// A cached glyph of `elements`, drawn with its origin at
    /// (`origin_dev_x`, `origin_dev_y`) in device space, advancing by
    /// `width`, with the `setcachedevice` bounding box `bbox` if it has one.
    /// The struct is `#[non_exhaustive]`, so outside this crate it is made
    /// here.
    pub fn new(
        elements: Vec<DisplayElement>,
        origin_dev_x: f64,
        origin_dev_y: f64,
        width: (f64, f64),
        bbox: Option<[f64; 4]>,
    ) -> Self {
        Self {
            elements,
            origin_dev_x,
            origin_dev_y,
            width,
            bbox,
            mode1: None,
            device_matrix: [1.0, 0.0, 0.0, 1.0],
            clip_restores: Vec::new(),
        }
    }
}

/// Cache mode set by setcachedevice/setcharwidth during Type 3 BuildChar.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Type3CacheMode {
    /// setcachedevice was called — glyph is cacheable.
    Cache,
    /// setcharwidth was called — glyph is not cacheable (may use color ops).
    NoCache,
}

/// Per-font glyph path cache.
#[derive(Default)]
pub struct GlyphCache {
    /// Type 1 and CFF glyphs keyed by glyph name.
    pub by_name: FxHashMap<NameId, CachedGlyph>,
    /// CIDFont glyphs keyed by CID.
    pub by_cid: FxHashMap<i32, CachedGlyph>,
    /// TrueType glyphs keyed by glyph ID.
    pub by_gid: FxHashMap<u16, CachedGlyph>,
    /// Type 3 glyphs keyed by char code (only setcachedevice glyphs).
    pub by_charcode: FxHashMap<u8, CachedType3Glyph>,
    /// Type 3 glyphs keyed by glyph name (only setcachedevice glyphs).
    ///
    /// Separate from [`Self::by_charcode`] because `glyphshow` bypasses the
    /// font's `Encoding` and can therefore name a glyph that no character code
    /// maps to — such a glyph has no code to key on.
    pub by_type3_name: FxHashMap<NameId, CachedType3Glyph>,
}

impl GlyphCache {
    pub fn new() -> Self {
        Self {
            by_name: FxHashMap::default(),
            by_cid: FxHashMap::default(),
            by_gid: FxHashMap::default(),
            by_charcode: FxHashMap::default(),
            by_type3_name: FxHashMap::default(),
        }
    }
}

/// Get or create the glyph cache for a font entity.
#[inline]
pub fn get_or_create_cache(
    caches: &mut FxHashMap<EntityId, GlyphCache>,
    font_entity: EntityId,
) -> &mut GlyphCache {
    caches.entry(font_entity).or_default()
}
