// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Font usage tracking for PDF text output.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use stet_core::font_snapshot::{Frozen, FrozenDict, FrozenFont};
use stet_core::object::NameId;
use stet_fonts::geometry::Matrix;
use stet_graphics::device::TextParams;

use crate::font_data::FontData;
use crate::font_embedder;

/// Standard 14 PDF font names that don't require embedding.
const STANDARD_14: &[&[u8]] = &[
    b"Times-Roman",
    b"Times-Bold",
    b"Times-Italic",
    b"Times-BoldItalic",
    b"Helvetica",
    b"Helvetica-Bold",
    b"Helvetica-Oblique",
    b"Helvetica-BoldOblique",
    b"Courier",
    b"Courier-Bold",
    b"Courier-Oblique",
    b"Courier-BoldOblique",
    b"Symbol",
    b"ZapfDingbats",
];

/// Usage info for a single font.
#[allow(dead_code)]
pub struct FontUsage {
    /// PDF resource name (e.g., "F0", "F1").
    pub pdf_name: String,
    /// Font name bytes from the font dict.
    pub font_name: Vec<u8>,
    /// FontType.
    pub font_type: i32,
    /// The first instance seen.
    pub font: FontId,
    /// The first instance's font dictionary, as the interpreter copied it —
    /// what CharStrings and Private are read from. `None` without a copy.
    pub root: Option<Arc<FrozenDict>>,
    /// The copied font dictionaries of the instances this resource draws
    /// with: every instance of the font whose encoding agrees with the
    /// others'. dvips creates several re-encoded instances of one base font,
    /// each encoding a different subset, so the resource's encoding, widths
    /// and ToUnicode map merge all of them.
    pub all_fonts: Vec<Arc<FrozenDict>>,
    /// The copies of every instance of the font, whatever its encoding: the
    /// glyphs to embed. Instances whose encodings conflict become separate
    /// resources but share this set, since a dvips instance may define
    /// glyphs another one encodes.
    pub program_fonts: Vec<Arc<FrozenDict>>,
    /// What each code shows, merged over `all_fonts`.
    encoding: Codes,
    /// Writing mode of a Type 0 font: 1 for vertical, 0 otherwise. A PDF
    /// font has one, set by its CMap, so the horizontal and vertical
    /// instances of a CIDFont are separate resources.
    pub wmode: u8,
    /// Whether `wmode` came from a font dict, rather than being assumed
    /// for an instance registered without its copy.
    wmode_known: bool,
    /// Set of character codes (or CIDs) used.
    pub used_codes: HashSet<u16>,
    /// Whether this is a Standard 14 font (skip embedding).
    pub is_standard_14: bool,
    /// First TextParams seen (used for font_size, ctm, font_matrix).
    pub sample_params: TextParams,
    /// Glyph widths in 1000ths of a unit (char_code → width), for every
    /// used code: set by `font_embedder::glyph_widths` once every page's text
    /// is tracked, before any content stream is built.
    pub widths: HashMap<u16, i32>,
    /// For each instance of a CIDFont that `makefont`, or a CMap's
    /// `usematrix`, gave another matrix than the one the font is embedded
    /// with: what its matrix does beyond that one, applied to the embedded
    /// font's text space before the Type 0 font's own matrix. Set with
    /// `widths`.
    pub placements: HashMap<FontId, Matrix>,
}

impl FontUsage {
    /// Set `widths` and `placements`, once every page's text is tracked.
    pub fn measure(&mut self, fonts: &FontData) {
        let (widths, embedded) = font_embedder::glyph_widths(self, fonts);
        self.widths = widths;
        let Some((embedded, to_glyphs)) = embedded.and_then(|m| Some((m, m.invert()?))) else {
            return;
        };
        self.placements = self
            .all_fonts
            .iter()
            .filter_map(|root| {
                let cidfont = font_embedder::get_cidfont_descendant(fonts, root)?;
                let own = font_embedder::matrix(fonts, cidfont)?;
                (own.to_array() != embedded.to_array()).then(|| {
                    (
                        FontId::Copy(Arc::as_ptr(root) as usize),
                        own.multiply(&to_glyphs),
                    )
                })
            })
            .collect();
    }
}

/// Font deduplication key: (font_name, font_type).
/// Fonts with the same name and type share one font program regardless of
/// which page or scalefont/makefont created the font dict.
type FontKey = (Vec<u8>, i32);

/// A font instance as PDF output tells them apart: by the interpreter's copy
/// of it, when there is one — the same font dictionary, unchanged, is one
/// copy, while a font that reused a reclaimed one's id, or that a page
/// changed, is another — else by its font dictionary's id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FontId {
    /// The copy's address, stable while the job's copies are held.
    Copy(usize),
    /// The font dictionary's id, for text without a copy.
    Entity(u32),
}

impl FontId {
    fn of_copy(font: &FrozenFont) -> Self {
        FontId::Copy(Arc::as_ptr(&font.root) as usize)
    }
}

/// Tracks font usage across all pages in a PDF job.
///
/// Every page's text is tracked first ([`track`](Self::track)), and then the
/// fonts are given their PDF resources ([`assign`](Self::assign)).
///
/// One PDF font resource serves every instance of a font whose encodings
/// agree. Instances that map some code to different glyphs — pdftops
/// re-encodes ZapfDingbats beside the standard one, for example — each need
/// their own resource, since a PDF font has one encoding; they still share
/// the font program.
pub struct FontTracker {
    /// Every font instance, in the order the text shows them.
    instances: Vec<Instance>,
    /// Font instance → its index in `instances`.
    by_id: HashMap<FontId, usize>,
    /// Every font resource, in creation order.
    fonts: Vec<FontUsage>,
    /// Font key → indices of its resources in `fonts`.
    by_key: HashMap<FontKey, Vec<usize>>,
    /// Font instance → index of its resource (fast lookup during content
    /// stream generation).
    instance_to_font: HashMap<FontId, usize>,
    /// Each copied instance a `Text` element names
    /// ([`TextParams::font_snapshot`]), as told apart.
    snapshot_ids: HashMap<u32, FontId>,
}

/// A font instance and the text shown with it.
struct Instance {
    id: FontId,
    /// Its first text.
    params: TextParams,
    /// The interpreter's copy of it.
    root: Option<Arc<FrozenDict>>,
    /// The character codes (or CIDs) shown.
    used_codes: HashSet<u16>,
}

impl FontTracker {
    pub fn new() -> Self {
        Self {
            instances: Vec::new(),
            by_id: HashMap::new(),
            fonts: Vec::new(),
            by_key: HashMap::new(),
            instance_to_font: HashMap::new(),
            snapshot_ids: HashMap::new(),
        }
    }

    /// The instance a `Text` element's font is: its copy, once tracked,
    /// else its font dictionary's id.
    pub fn font_id(&self, params: &TextParams) -> FontId {
        params
            .font_snapshot
            .and_then(|s| self.snapshot_ids.get(&s))
            .copied()
            .unwrap_or(FontId::Entity(params.font_entity))
    }

    /// Register a Text element's font and record character usage.
    ///
    /// `fonts` supplies the font's copy.
    pub fn track(&mut self, params: &TextParams, fonts: Option<&FontData>) {
        let copy = fonts.and_then(|f| f.fonts.font(params.font_snapshot?));
        let id = match copy {
            Some(c) => FontId::of_copy(c),
            None => self.font_id(params),
        };
        if let (Some(s), Some(_)) = (params.font_snapshot, copy) {
            self.snapshot_ids.insert(s, id);
        }
        let index = *self.by_id.entry(id).or_insert_with(|| {
            self.instances.push(Instance {
                id,
                params: params.clone(),
                root: copy.map(|c| c.root.clone()),
                used_codes: HashSet::new(),
            });
            self.instances.len() - 1
        });
        let used_codes = &mut self.instances[index].used_codes;

        // Record used character codes
        if params.font_type == 0 {
            // CID font: 2-byte codes
            for chunk in params.text.chunks(2) {
                if chunk.len() == 2 {
                    used_codes.insert(((chunk[0] as u16) << 8) | chunk[1] as u16);
                }
            }
        } else {
            used_codes.extend(params.text.iter().map(|&b| u16::from(b)));
        }
    }

    /// Give every tracked instance its PDF font resource, once all the
    /// document's text is tracked.
    ///
    /// `fonts` reads an instance's encoding and writing mode from its copy,
    /// which decide whether it can share a resource with another instance of
    /// the same font; without a copy, the instance joins the font's first
    /// resource.
    pub fn assign(&mut self, fonts: Option<&FontData>) {
        for instance in std::mem::take(&mut self.instances) {
            self.assign_instance(instance, fonts);
        }
    }

    /// Place a font instance: in the first resource of its font whose
    /// encoding agrees with it, or in a new one.
    fn assign_instance(&mut self, instance: Instance, fonts: Option<&FontData>) {
        let Instance {
            id,
            params,
            root,
            used_codes,
        } = instance;
        let read = fonts.zip(root.as_deref());
        let key = (params.font_name.clone(), params.font_type);
        // A Type 0 font's Encoding picks descendant fonts, not glyphs.
        let encoding = match read {
            Some((f, root)) if params.font_type != 0 => glyph_encoding(f, root),
            _ => Vec::new(),
        };
        let encoding = Codes::new(encoding, &used_codes);
        let wmode = match read {
            Some((f, root)) if params.font_type == 0 => Some(writing_mode(f, root)),
            _ => None,
        };
        let group = self.by_key.entry(key).or_default();
        let idx = match group.iter().copied().find(|&i| {
            let usage = &self.fonts[i];
            usage.encoding.agrees(&encoding)
                && (!usage.wmode_known || wmode.is_none_or(|w| w == usage.wmode))
        }) {
            Some(i) => {
                let usage = &mut self.fonts[i];
                usage.encoding.merge(&encoding);
                usage.used_codes.extend(used_codes);
                if let Some(w) = wmode {
                    usage.wmode = w;
                    usage.wmode_known = true;
                }
                usage.all_fonts.extend(root);
                i
            }
            None => {
                let idx = self.fonts.len();
                self.fonts.push(FontUsage {
                    pdf_name: format!("F{idx}"),
                    font_name: params.font_name.clone(),
                    font_type: params.font_type,
                    font: id,
                    root: root.clone(),
                    all_fonts: root.into_iter().collect(),
                    program_fonts: Vec::new(),
                    encoding,
                    wmode: wmode.unwrap_or(0),
                    wmode_known: wmode.is_some(),
                    used_codes,
                    is_standard_14: STANDARD_14.contains(&params.font_name.as_slice()),
                    sample_params: params,
                    widths: HashMap::new(),
                    placements: HashMap::new(),
                });
                group.push(idx);
                idx
            }
        };
        // Every resource of the font sees every instance's glyphs; a new
        // resource starts with those of the instances before it.
        let program: Vec<Arc<FrozenDict>> = group
            .iter()
            .flat_map(|&i| self.fonts[i].all_fonts.iter().cloned())
            .collect();
        for &i in group.iter() {
            self.fonts[i].program_fonts.clone_from(&program);
        }
        self.instance_to_font.insert(id, idx);
    }

    /// Look up the PDF resource name for a font instance.
    pub fn get_pdf_name(&self, font: FontId) -> Option<&str> {
        self.instance_to_font
            .get(&font)
            .map(|&i| self.fonts[i].pdf_name.as_str())
    }

    /// Iterate over all tracked fonts.
    pub fn fonts(&self) -> impl Iterator<Item = &FontUsage> {
        self.fonts.iter()
    }

    /// Iterate over all tracked fonts mutably.
    pub fn fonts_mut(&mut self) -> impl Iterator<Item = &mut FontUsage> {
        self.fonts.iter_mut()
    }

    /// The writing mode of a font instance's resource: 1 for vertical.
    pub fn wmode(&self, font: FontId) -> u8 {
        self.instance_to_font
            .get(&font)
            .map_or(0, |&i| self.fonts[i].wmode)
    }

    /// Whether a font instance's resource has widths to kern its text with.
    /// Any instance of the resource, not only the first.
    pub fn has_widths(&self, font: FontId) -> bool {
        self.instance_to_font
            .get(&font)
            .is_some_and(|&i| !self.fonts[i].widths.is_empty())
    }

    /// What a font instance's matrix does beyond the one its CIDFont is
    /// embedded with ([`FontUsage::placements`]), if anything.
    pub fn placement(&self, font: FontId) -> Option<&Matrix> {
        let &i = self.instance_to_font.get(&font)?;
        self.fonts[i].placements.get(&font)
    }

    /// Look up a glyph width for a font instance and character code.
    /// Returns width in 1000ths of a unit, or None if unavailable.
    pub fn get_glyph_width(&self, font: FontId, code: u16) -> Option<i32> {
        let &i = self.instance_to_font.get(&font)?;
        self.fonts[i].widths.get(&code).copied()
    }
}

/// The glyph name a font dict's `Encoding` gives each code, `None` for
/// `.notdef` and anything that is not a name. Empty when the font has no
/// encoding array.
fn glyph_encoding(fonts: &FontData, font: &FrozenDict) -> Vec<Option<NameId>> {
    let Some(encoding) = fonts.get(font, b"Encoding").and_then(Frozen::as_array) else {
        return Vec::new();
    };
    let notdef = fonts.find(b".notdef");
    encoding
        .iter()
        .take(256)
        .map(|o| o.as_name().filter(|&id| Some(id) != notdef))
        .collect()
}

/// A Type 0 font's writing mode as the interpreter sets its text: 1 when
/// the root font's `WMode` is 1 and its CIDFont has writing-mode-1
/// metrics, a `Metrics2` or a `CDevProc`; else 0. Without them "the WMode
/// parameter is ignored" (PLRM 5.4), and the text runs horizontally.
fn writing_mode(fonts: &FontData, font: &FrozenDict) -> u8 {
    let wmode = fonts.get(font, b"WMode").and_then(Frozen::as_i32);
    let cidfont = fonts
        .get(font, b"FDepVector")
        .and_then(Frozen::as_array)
        .and_then(<[Frozen]>::first)
        .and_then(Frozen::as_dict);
    let vertical_metrics = cidfont.is_some_and(|d| {
        fonts.get(d, b"Metrics2").is_some() || fonts.get(d, b"CDevProc").is_some()
    });
    u8::from(wmode == Some(1) && vertical_metrics)
}

/// What the codes of a font instance, or of the instances one resource
/// serves, show.
struct Codes {
    /// The glyph name at each code, `None` where there is none. Empty when
    /// the encoding could not be read, which agrees with any other.
    names: Vec<Option<NameId>>,
    /// The codes without a name that text shows: each stands for `.notdef`,
    /// and cannot be another instance's glyph.
    blank: HashSet<u16>,
}

impl Codes {
    fn new(names: Vec<Option<NameId>>, used: &HashSet<u16>) -> Self {
        let mut codes = Self {
            names,
            blank: HashSet::new(),
        };
        if !codes.names.is_empty() {
            codes.blank = used
                .iter()
                .copied()
                .filter(|&c| codes.name(c).is_none())
                .collect();
        }
        codes
    }

    fn name(&self, code: u16) -> Option<NameId> {
        self.names.get(usize::from(code)).copied().flatten()
    }

    /// Whether no code shows different glyphs in `self` and `other`.
    fn agrees(&self, other: &Self) -> bool {
        let names = self.names.iter().zip(&other.names);
        names.into_iter().all(|pair| match pair {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }) && self.blank.iter().all(|&c| other.name(c).is_none())
            && other.blank.iter().all(|&c| self.name(c).is_none())
    }

    /// Add what `other` shows.
    fn merge(&mut self, other: &Self) {
        if self.names.len() < other.names.len() {
            self.names.resize(other.names.len(), None);
        }
        for (slot, name) in self.names.iter_mut().zip(&other.names) {
            *slot = slot.or(*name);
        }
        self.blank.extend(&other.blank);
    }
}
