// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Character mapping for Type 0 (composite) fonts (PLRM 5.10, 5.11.5): how
//! the bytes of a shown string select glyphs in a font's descendants, which
//! may themselves be composite.
//!
//! [`type0_codes`] splits a string into [`ShownCode`]s, each naming the
//! character its code selects and the Type 0 font immediately above the
//! base font or CIDFont it is in. That font's `FontMatrix` is the only one
//! of the hierarchy a show operator uses, since `definefont` and `makefont`
//! carry each font's matrix into the Type 0 fonts below it (PLRM 5.10.3;
//! [`crate::font_ops`]).

use rustc_hash::FxHashMap;
use std::sync::Arc;
use stet_core::cmap::{CmapTables, Selector, Target};
use stet_core::context::Context;
use stet_core::dict::DictKey;
use stet_core::error::PsError;
use stet_core::object::{EntityId, PsObject, PsValue};

/// How deep Type 0 fonts may nest: "to a maximum depth of five levels"
/// (PLRM 5.10.3). It also ends a font that a program has made its own
/// descendant.
pub(crate) const MAX_TYPE0_DEPTH: usize = 5;

/// The longest character code, in bytes: what a `widthshow` integer, a
/// CMap code (Adobe TN 5014) and a `SubsVector` range can hold.
const MAX_CODE_BYTES: usize = 4;

/// A character code of a Type 0 font, and what its mapping selects.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ShownCode {
    /// The Type 0 font that selected the glyph: the immediate parent of the
    /// base font or CIDFont it is in.
    pub parent: EntityId,
    /// The code as the string spells it, big-endian, without the escape and
    /// shift bytes before it. A code a CMap of a nested font maps to a CID
    /// is the code that CMap was given.
    pub code: u32,
    /// The font number in `parent` and the character selected in that font.
    pub target: Target,
    /// The integer `widthshow` compares its `char` with
    /// ([`widthshow_key`]).
    pub widthshow_key: i64,
}

impl ShownCode {
    /// Code `code` mapped to CID `cid` in font 0 of Type 0 font `parent`.
    pub(crate) fn cid(parent: EntityId, code: u32, cid: i32) -> Self {
        Self {
            parent,
            code,
            target: Target {
                font: 0,
                selector: Selector::Cid(cid),
            },
            widthshow_key: i64::from(code),
        }
    }

    /// The CID a CIDFont shows for the code: CID 0 for a selector that is
    /// not a CID.
    pub(crate) fn cid_selector(&self) -> i32 {
        match self.target.selector {
            Selector::Cid(cid) => cid,
            _ => 0,
        }
    }

    /// Whether `other` is shown with the same descendant, so that one show
    /// of it can set both.
    pub(crate) fn same_font(&self, other: &Self) -> bool {
        self.parent == other.parent && self.target.font == other.target.font
    }
}

/// A byte string's value, big-endian.
pub(crate) fn code_value(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |a, &b| (a << 8) | b as u32)
}

/// A Type 0 font's descendant.
#[derive(Clone, Copy)]
pub(crate) enum Descendant {
    /// A CIDFont, which takes CIDs.
    Cid(EntityId),
    /// A base font, which takes character codes and glyph names.
    Base(PsObject),
    /// A Type 0 font, which maps the code again.
    Type0(EntityId),
}

/// Whether Type 0 font `font_entity` is CMap-keyed (FMapType 9).
fn has_cmap(ctx: &Context, font_entity: EntityId) -> bool {
    ctx.names
        .find(b"CMap")
        .and_then(|id| ctx.dicts.get(font_entity, &DictKey::Name(id)))
        .is_some()
}

/// The `FDepVector` of Type 0 font `font_entity`: its array's entity, start
/// and length.
fn fdep_vector(ctx: &Context, font_entity: EntityId) -> Result<(EntityId, u32, u32), PsError> {
    match ctx
        .names
        .find(b"FDepVector")
        .and_then(|id| ctx.dicts.get(font_entity, &DictKey::Name(id)))
        .map(|o| o.value)
    {
        Some(
            PsValue::Array { entity, start, len } | PsValue::PackedArray { entity, start, len },
        ) => Ok((entity, start, len)),
        _ => Err(PsError::InvalidFont),
    }
}

/// The first descendant of Type 0 font `font_entity`, whatever its type.
pub(crate) fn first_descendant(ctx: &Context, font_entity: EntityId) -> Result<EntityId, PsError> {
    match fdep_vector(ctx, font_entity)? {
        (_, _, 0) => Err(PsError::InvalidFont),
        (entity, start, _) => match ctx.arrays.get_element(entity, start).value {
            PsValue::Dict(e) => Ok(e),
            _ => Err(PsError::InvalidFont),
        },
    }
}

/// Descendant `font_num` of Type 0 font `font_entity`: the font number
/// indexes the font's `Encoding`, and the integer there its `FDepVector`
/// (PLRM 5.10.1). A font number past the end of `Encoding` is a
/// `rangecheck`, as in Ghostscript.
pub(crate) fn descendant(
    ctx: &Context,
    font_entity: EntityId,
    font_num: usize,
) -> Result<Descendant, PsError> {
    let font_num = match ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_encoding))
        .map(|o| o.value)
    {
        Some(
            PsValue::Array { entity, start, len } | PsValue::PackedArray { entity, start, len },
        ) => {
            if font_num >= len as usize {
                return Err(PsError::RangeCheck);
            }
            let index = ctx.arrays.get_element(entity, start + font_num as u32);
            usize::try_from(index.as_i32().ok_or(PsError::InvalidFont)?)
                .map_err(|_| PsError::RangeCheck)?
        }
        _ => font_num,
    };
    let (entity, start, len) = fdep_vector(ctx, font_entity)?;
    if font_num >= len as usize {
        return Err(PsError::InvalidFont);
    }
    let font = ctx.arrays.get_element(entity, start + font_num as u32);
    let PsValue::Dict(desc) = font.value else {
        return Err(PsError::InvalidFont);
    };
    let is_cidfont = ctx
        .names
        .find(b"CIDFontType")
        .is_some_and(|id| ctx.dicts.get(desc, &DictKey::Name(id)).is_some());
    Ok(if is_cidfont {
        Descendant::Cid(desc)
    } else if is_type0(ctx, desc) {
        Descendant::Type0(desc)
    } else {
        Descendant::Base(font)
    })
}

/// Whether `font` is a Type 0 font.
pub(crate) fn is_type0(ctx: &Context, font: EntityId) -> bool {
    ctx.dicts
        .get(font, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|o| o.as_i32())
        == Some(0)
}

/// The `FMapType` of Type 0 font `font`.
fn fmap_type(ctx: &Context, font: EntityId) -> Option<i32> {
    ctx.names
        .find(b"FMapType")
        .and_then(|id| ctx.dicts.get(font, &DictKey::Name(id)))
        .and_then(|o| o.as_i32())
}

/// Whether a Type 0 font of FMapType `child` may be a descendant of one of
/// FMapType `parent` (PLRM 5.10.3): "The parent of an FMapType 3 font must
/// be of FMapType 3 or 7", and "fonts with FMapType 7 and 8 may not be used
/// as descendant fonts". Ghostscript refuses the same ones.
pub(crate) fn may_nest(parent: Option<i32>, child: Option<i32>) -> bool {
    match child {
        Some(3) => matches!(parent, Some(3 | 7)),
        Some(7 | 8) => false,
        _ => true,
    }
}

/// Check that each Type 0 font in `fonts` may be a descendant of a Type 0
/// font of FMapType `parent` ([`may_nest`]), else `invalidfont`.
pub(crate) fn check_nesting(
    ctx: &Context,
    parent: Option<i32>,
    fonts: &[PsObject],
) -> Result<(), PsError> {
    let allowed = fonts.iter().all(|font| match font.value {
        PsValue::Dict(e) if is_type0(ctx, e) => may_nest(parent, fmap_type(ctx, e)),
        _ => true,
    });
    if allowed {
        Ok(())
    } else {
        Err(PsError::InvalidFont)
    }
}

/// What `definefont` does to a Type 0 font (PLRM 5.10.2, 5.10.3), nothing
/// for any other: check that its descendants may be its descendants
/// ([`check_nesting`]), insert the `EscChar`, `ShiftIn` and `ShiftOut` its
/// mapping needs and it lacks, and when its `FontMatrix` is not the
/// identity, give it a new `FDepVector` in which each descendant Type 0 font
/// is the one `makefont` makes of it with that matrix.
///
/// The writes are copy-on-write, so `restore` takes them back. The fonts
/// made go in the VM of the font they are for, which its descendants, and
/// so all they hold, may already be referred to from.
pub(crate) fn complete_type0(ctx: &mut Context, font: EntityId) -> Result<(), PsError> {
    if !is_type0(ctx, font) {
        return Ok(());
    }
    let fmap = fmap_type(ctx, font);
    let fdep = match fdep_vector(ctx, font) {
        Ok((entity, start, len)) => ctx.arrays.get(entity, start, len).to_vec(),
        // Not a font a string can be shown with; that is reported there.
        Err(_) => return Ok(()),
    };
    check_nesting(ctx, fmap, &fdep)?;

    let needed: &[(&[u8], i32)] = match fmap {
        Some(3 | 7) => &[(b"EscChar", 255)],
        Some(8) => &[(b"ShiftIn", 15), (b"ShiftOut", 14)],
        _ => &[],
    };
    for &(name, value) in needed {
        let key = DictKey::Name(ctx.names.intern(name));
        if ctx.dicts.get(font, &key).is_none() {
            ctx.dict_put_cow(font, key, PsObject::int(value));
        }
    }
    crate::font_ops::apply_type0_matrix(ctx, font, &fdep)
}

/// How a Type 0 font maps a string's bytes (PLRM 5.10.1, Table 5.9).
enum Mapping {
    /// FMapType 3 or 7: an escape byte, then a font number, selects the
    /// font of the codes after it.
    Escape { two_bytes: bool },
    /// FMapType 8: a shift byte selects font 0 or 1.
    Shift { shift_in: u8, shift_out: u8 },
    /// FMapType 2: a byte of font number, then a byte of character code.
    EightEight,
    /// FMapType 4: one bit of font number, seven of character code.
    OneSeven,
    /// FMapType 5: nine bits of font number, seven of character code.
    NineSeven,
    /// FMapType 6: ranges of codes, one per font.
    Subs(Vec<u8>),
    /// FMapType 9, through a CMap.
    Cmap(Arc<CmapTables>),
    /// A CMap with neither a codespace nor mappings: each byte is a CID of
    /// font 0.
    CidBytes,
    /// No mapping the PLRM defines: each byte is a character of font 0.
    Bytes,
}

/// A CMap's tables, read the first time text is shown with it and kept on
/// the context: reading them for every string made a large CMap cost
/// seconds.
fn cmap_tables(ctx: &mut Context, cmap: EntityId) -> Arc<CmapTables> {
    if let Some(tables) = ctx.cmap_tables.get(&cmap) {
        return Arc::clone(tables);
    }
    let tables = Arc::new(CmapTables::read(ctx, cmap));
    ctx.cmap_tables.insert(cmap, Arc::clone(&tables));
    tables
}

impl Mapping {
    /// The mapping of Type 0 font `font`.
    fn of(ctx: &mut Context, font: EntityId) -> Self {
        let get = |ctx: &Context, key: &[u8]| {
            ctx.names
                .find(key)
                .and_then(|id| ctx.dicts.get(font, &DictKey::Name(id)))
                .map(|o| o.value)
        };
        if let Some(PsValue::Dict(cmap)) = get(ctx, b"CMap") {
            let tables = cmap_tables(ctx, cmap);
            if !tables.is_empty() {
                return Self::Cmap(tables);
            }
        }
        if has_cmap(ctx, font) {
            return Self::CidBytes;
        }
        match fmap_type(ctx, font) {
            Some(2) => Self::EightEight,
            Some(n @ (3 | 7)) => Self::Escape { two_bytes: n == 7 },
            Some(4) => Self::OneSeven,
            Some(5) => Self::NineSeven,
            Some(6) => Self::Subs(match get(ctx, b"SubsVector") {
                Some(PsValue::String { entity, start, len }) => {
                    ctx.strings.get(entity, start, len).to_vec()
                }
                _ => Vec::new(),
            }),
            Some(8) => Self::Shift {
                shift_in: byte_entry(ctx, font, b"ShiftIn", 15),
                shift_out: byte_entry(ctx, font, b"ShiftOut", 14),
            },
            _ => Self::Bytes,
        }
    }

    /// Whether the mapping is modal (PLRM 5.10.3): a font it selects lasts
    /// until another is selected.
    fn is_modal(&self) -> bool {
        matches!(self, Self::Escape { .. } | Self::Shift { .. })
    }
}

/// Entry `key` of `font`, a byte's value, or `default`.
fn byte_entry(ctx: &Context, font: EntityId, key: &[u8], default: u8) -> u8 {
    ctx.names
        .find(key)
        .and_then(|id| ctx.dicts.get(font, &DictKey::Name(id)))
        .and_then(|o| o.as_i32())
        .map_or(default, |v| v as u8)
}

/// The bytes of a string being mapped.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// A value to take in place of the next byte: the character code a
    /// parent font has passed down, which "is used in place of the first
    /// byte that would be extracted by the descendant font's mapping
    /// algorithm […] independent of the number of bits actually contained
    /// in the code" (PLRM 5.10.3).
    passed: Option<u32>,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            passed: None,
        }
    }

    /// The next byte, or the value passed down in its place. `rangecheck`
    /// past the end: as in Ghostscript, a string that ends inside a
    /// multiple-byte code, or with an escape and no font number after it,
    /// is one.
    fn next(&mut self) -> Result<u32, PsError> {
        if let Some(value) = self.passed.take() {
            return Ok(value);
        }
        let byte = *self.bytes.get(self.pos).ok_or(PsError::RangeCheck)?;
        self.pos += 1;
        Ok(u32::from(byte))
    }

    /// What [`next`](Self::next) would give, without taking it.
    fn peek(&self) -> Option<u32> {
        self.passed
            .or_else(|| self.bytes.get(self.pos).map(|&b| u32::from(b)))
    }
}

/// A Type 0 font of the hierarchy a string is being mapped through.
struct Level {
    font: EntityId,
    mapping: Mapping,
    /// The descendants looked up so far, by font number.
    descendants: FxHashMap<usize, Selected>,
}

/// A font a font number selects.
#[derive(Clone, Copy)]
enum Selected {
    Cid,
    Base,
    /// The nested Type 0 font at this index of [`Mapper::levels`].
    Type0(usize),
}

/// Maps strings through a Type 0 font and the Type 0 fonts below it. Each
/// font's mapping and descendants are looked up once.
struct Mapper<'c> {
    ctx: &'c mut Context,
    levels: Vec<Level>,
    /// The root font's `EscChar`, which "overrides the `EscChar` entry of
    /// descendant escape-mapped fonts" (PLRM 5.10.3).
    escape: u32,
}

/// A character as a nonmodal mapping extracts it.
struct Extracted {
    font: usize,
    selector: Selector,
    /// The integer `widthshow` compares with ([`ShownCode::widthshow_key`]).
    widthshow_key: i64,
    /// The code the CMap was given, for a selector that is no character
    /// code.
    cmap_code: Option<u32>,
}

/// The integer `widthshow` compares its `char` with for character code
/// `code` selected in font `font` (PLRM, `widthshow`): "for FMapType values
/// of 4 and 5, the integer value is (f · 128) + c; for all other FMapType
/// values […] it is (f · 256) + c".
fn widthshow_key(mapping: &Mapping, font: usize, code: u32) -> i64 {
    let scale = match mapping {
        Mapping::OneSeven | Mapping::NineSeven => 128,
        _ => 256,
    };
    font as i64 * scale + i64::from(code)
}

impl Mapper<'_> {
    /// The index in `levels` of Type 0 font `font`, added if new.
    fn level(&mut self, font: EntityId) -> usize {
        if let Some(i) = self.levels.iter().position(|l| l.font == font) {
            return i;
        }
        let mapping = Mapping::of(self.ctx, font);
        self.levels.push(Level {
            font,
            mapping,
            descendants: FxHashMap::default(),
        });
        self.levels.len() - 1
    }

    /// The font that font number `number` selects in level `level`.
    /// `invalidfont` for a Type 0 font that may not be a descendant of that
    /// one ([`may_nest`]).
    fn select(&mut self, level: usize, number: usize) -> Result<Selected, PsError> {
        if let Some(&selected) = self.levels[level].descendants.get(&number) {
            return Ok(selected);
        }
        let parent = self.levels[level].font;
        let selected = match descendant(self.ctx, parent, number)? {
            Descendant::Cid(_) => Selected::Cid,
            Descendant::Base(_) => Selected::Base,
            Descendant::Type0(font) => {
                if !may_nest(fmap_type(self.ctx, parent), fmap_type(self.ctx, font)) {
                    return Err(PsError::InvalidFont);
                }
                Selected::Type0(self.level(font))
            }
        };
        self.levels[level].descendants.insert(number, selected);
        Ok(selected)
    }

    /// Map all of `bytes` through the root font.
    fn map(&mut self, bytes: &[u8]) -> Result<Vec<ShownCode>, PsError> {
        let mut reader = Reader::new(bytes);
        let mut codes = Vec::with_capacity(bytes.len());
        if self.levels[0].mapping.is_modal() {
            self.map_modal(&mut reader, &mut codes)?;
        } else {
            while reader.pos < bytes.len() {
                let start = reader.pos;
                let Some(code) = self.map_nonmodal(0, 1, &mut reader, start)? else {
                    break;
                };
                codes.push(code);
            }
        }
        Ok(codes)
    }

    /// Map the rest of `reader` through a root font that is modal (PLRM
    /// 5.10.3).
    ///
    /// A font number lasts until the next escape or shift, and every string
    /// starts in the root font. An escape or shift is for the nearest modal
    /// font above the font last selected, and one escape more for the font
    /// above that. A modal font just selected is itself the nearest, and
    /// selects its font 0 when the next byte is no escape. Escape-escape in
    /// the root font, which has no parent, selects font 0 and passes the
    /// second escape down to it as a code; Ghostscript takes it for font
    /// number 255. In an FMapType 7 font the byte after escape-escape is
    /// font 256 + n.
    ///
    /// Bytes in which a nested CMap finds no code end the string, as they do
    /// in a CMap-keyed root font.
    fn map_modal(
        &mut self,
        reader: &mut Reader,
        codes: &mut Vec<ShownCode>,
    ) -> Result<(), PsError> {
        // The modal fonts selected, the root first, and the font number the
        // last has selected and what it is, unless that is another modal
        // font, which is then the last itself.
        let mut path = vec![0];
        let mut selected: Option<(usize, Selected)> = None;
        while let Some(byte) = reader.peek() {
            let modal = path[path.len() - 1];
            let number = match self.levels[modal].mapping {
                Mapping::Escape { two_bytes } if byte == self.escape => {
                    reader.next()?;
                    match reader.next()? {
                        n if n != self.escape => n as usize,
                        _ if two_bytes => 256 + reader.next()? as usize,
                        _ => {
                            if path.len() > 1 {
                                // Ascend, and read the byte after this
                                // escape as the one after the parent's.
                                path.pop();
                                reader.passed = Some(self.escape);
                                selected = None;
                                continue;
                            }
                            reader.passed = Some(self.escape);
                            0
                        }
                    }
                }
                Mapping::Shift { shift_out, .. } if byte == u32::from(shift_out) => {
                    reader.next()?;
                    1
                }
                Mapping::Shift { shift_in, .. } if byte == u32::from(shift_in) => {
                    reader.next()?;
                    0
                }
                _ => {
                    let (number, font) = match selected {
                        Some(selected) => selected,
                        None => (0, self.select(modal, 0)?),
                    };
                    if !self.enter(font, &mut path)? {
                        selected = Some((number, font));
                        let Some(code) =
                            self.map_selected(modal, number, font, path.len(), reader)?
                        else {
                            break;
                        };
                        codes.push(code);
                    }
                    continue;
                }
            };
            let font = self.select(modal, number)?;
            selected = if self.enter(font, &mut path)? {
                None
            } else {
                Some((number, font))
            };
            // An escape passed down to a font that is not modal is a code.
            if reader.passed.is_some() && selected.is_some() {
                let Some(code) = self.map_selected(modal, number, font, path.len(), reader)? else {
                    break;
                };
                codes.push(code);
            }
        }
        Ok(())
    }

    /// Add `font` to the path of modal fonts and return true, if it is one.
    fn enter(&self, font: Selected, path: &mut Vec<usize>) -> Result<bool, PsError> {
        let Selected::Type0(level) = font else {
            return Ok(false);
        };
        if !self.levels[level].mapping.is_modal() {
            return Ok(false);
        }
        if path.len() == MAX_TYPE0_DEPTH {
            return Err(PsError::InvalidFont);
        }
        path.push(level);
        Ok(true)
    }

    /// The next character of `reader` in `font`, font number `number` of the
    /// modal font at `modal`, `depth` levels down.
    fn map_selected(
        &mut self,
        modal: usize,
        number: usize,
        font: Selected,
        depth: usize,
        reader: &mut Reader,
    ) -> Result<Option<ShownCode>, PsError> {
        // An escape passed down was the byte before.
        let start = reader.pos - usize::from(reader.passed.is_some());
        let selector: fn(u32) -> Selector = match font {
            Selected::Type0(level) => return self.map_nonmodal(level, depth + 1, reader, start),
            Selected::Cid => |code| Selector::Cid(code as i32),
            Selected::Base => Selector::Code,
        };
        let code = reader.next()?;
        Ok(Some(ShownCode {
            parent: self.levels[modal].font,
            code,
            target: Target {
                font: number,
                selector: selector(code),
            },
            widthshow_key: widthshow_key(&self.levels[modal].mapping, number, code),
        }))
    }

    /// The next character of `reader`, which starts at byte `start`, in the
    /// nonmodal font at `level`, `depth` levels down; `None` when a CMap
    /// finds no code in what is left.
    fn map_nonmodal(
        &mut self,
        level: usize,
        depth: usize,
        reader: &mut Reader,
        start: usize,
    ) -> Result<Option<ShownCode>, PsError> {
        if depth > MAX_TYPE0_DEPTH {
            return Err(PsError::InvalidFont);
        }
        let Some(extracted) = extract(&self.levels[level].mapping, reader)? else {
            return Ok(None);
        };
        let Extracted {
            font,
            mut selector,
            widthshow_key,
            cmap_code,
        } = extracted;
        let from_cmap = matches!(
            self.levels[level].mapping,
            Mapping::Cmap(_) | Mapping::CidBytes
        );
        match self.select(level, font) {
            Ok(Selected::Type0(child)) => {
                return if from_cmap {
                    self.map_cmap_code(child, depth + 1, &selector, reader, start)
                        .map(Some)
                } else {
                    let Selector::Code(code) = selector else {
                        return Err(PsError::InvalidFont);
                    };
                    reader.passed = Some(code);
                    self.map_nonmodal(child, depth + 1, reader, start)
                };
            }
            Ok(Selected::Cid) if !from_cmap => {
                if let Selector::Code(code) = selector {
                    selector = Selector::Cid(code as i32);
                }
            }
            Ok(_) => {}
            // The show reports it where it gets to the character, after
            // those before it are shown.
            Err(_) => {}
        }
        let code = match (selector, cmap_code) {
            (Selector::Code(_), _) | (_, None) => code_value(&reader.bytes[start..reader.pos]),
            (_, Some(code)) => code,
        };
        Ok(Some(ShownCode {
            parent: self.levels[level].font,
            code,
            target: Target { font, selector },
            widthshow_key,
        }))
    }

    /// The character that `selector`, from a CMap, selects in the Type 0
    /// font at `child` (PLRM 5.11.5). The selector must be a character code,
    /// "interpreted according to the mapping algorithm specified by the
    /// `FMapType` value for that font. During this interpretation, no
    /// additional bytes will be consumed from the show string" — so the
    /// font takes as many bytes of the code as it needs, with zeros before
    /// a shorter one. A code with more bytes than it needs is its last ones,
    /// as a base font takes it. Code 0, where no mapping holds the string's
    /// code: what that shows "is implementation-dependent", and Ghostscript
    /// shows that.
    fn map_cmap_code(
        &mut self,
        child: usize,
        depth: usize,
        selector: &Selector,
        reader: &Reader,
        start: usize,
    ) -> Result<ShownCode, PsError> {
        let value = match *selector {
            Selector::Code(value) => value,
            Selector::Notdef => 0,
            _ => return Err(PsError::InvalidFont),
        };
        let bytes = value.to_be_bytes();
        let shortest = (MAX_CODE_BYTES - value.leading_zeros() as usize / 8).max(1);
        let mut result = Err(PsError::RangeCheck);
        for len in (shortest..=MAX_CODE_BYTES).chain((1..shortest).rev()) {
            let mut inner = Reader::new(&bytes[MAX_CODE_BYTES - len..]);
            match self.map_nonmodal(child, depth, &mut inner, 0) {
                Ok(Some(mut code)) if inner.pos == len => {
                    // The string's code, unless a CMap below chose the glyph
                    // by the code it was given.
                    if matches!(code.target.selector, Selector::Code(_))
                        || !has_cmap(self.ctx, code.parent)
                    {
                        code.code = code_value(&reader.bytes[start..reader.pos]);
                    }
                    return Ok(code);
                }
                Ok(_) => {}
                Err(PsError::RangeCheck) => {}
                Err(e) => result = Err(e),
            }
        }
        result
    }
}

/// The next character of `reader` under nonmodal mapping `mapping`; `None`
/// when a CMap finds no code in what is left.
fn extract(mapping: &Mapping, reader: &mut Reader) -> Result<Option<Extracted>, PsError> {
    let (font, code) = match mapping {
        Mapping::EightEight => {
            let font = reader.next()?;
            (font as usize, reader.next()?)
        }
        Mapping::OneSeven => {
            let code = reader.next()?;
            ((code >> 7) as usize, code & 0x7f)
        }
        Mapping::NineSeven => {
            let high = reader.next()?;
            let code = (high << 8) | reader.next()?;
            ((code >> 7) as usize, code & 0x7f)
        }
        Mapping::Subs(subs) => subs_vector_code(subs, reader)?,
        Mapping::Cmap(tables) => return Ok(cmap_code(tables, reader)),
        Mapping::CidBytes => {
            let code = reader.next()?;
            return Ok(Some(Extracted {
                font: 0,
                selector: Selector::Cid(code as i32),
                widthshow_key: i64::from(code),
                cmap_code: Some(code),
            }));
        }
        // A modal font is never nonmodal's descendant, nor mapped here as
        // the root.
        Mapping::Escape { .. } | Mapping::Shift { .. } => return Err(PsError::InvalidFont),
        Mapping::Bytes => (0, reader.next()?),
    };
    Ok(Some(Extracted {
        font,
        selector: Selector::Code(code),
        widthshow_key: widthshow_key(mapping, font, code),
        cmap_code: None,
    }))
}

/// The next character of `reader` under `SubsVector` mapping (FMapType 6,
/// PLRM 5.10.1): the vector's first byte is one less than the code
/// length; the rest are the sizes of consecutive code ranges, one per
/// font, each as long as a code, with an implicit last range holding every
/// code after them. The character code is the code less its range's base.
/// Returns the font number and the character code.
fn subs_vector_code(subs: &[u8], reader: &mut Reader) -> Result<(usize, u32), PsError> {
    let len = *subs.first().ok_or(PsError::InvalidFont)? as usize + 1;
    if len > MAX_CODE_BYTES {
        return Err(PsError::InvalidFont);
    }
    let mut code = 0u64;
    for _ in 0..len {
        code = (code << 8) + u64::from(reader.next()?);
    }
    let mut base = 0u64;
    let mut font = 0;
    for size in subs[1..].chunks_exact(len) {
        let size = u64::from(code_value(size));
        if code < base + size {
            break;
        }
        base += size;
        font += 1;
    }
    let code = u32::try_from(code - base).map_err(|_| PsError::RangeCheck)?;
    Ok((font, code))
}

/// The next character of `reader` through a CMap ([`CmapTables::decode`]).
/// Codes take their length from the codespace, so one- and two-byte codes
/// can mix, or from a mapping when no mapping of that length holds the
/// code. `None` when the CMap finds no code in what is left.
fn cmap_code(tables: &CmapTables, reader: &mut Reader) -> Option<Extracted> {
    let rest = &reader.bytes[reader.pos..];
    let (len, code, target) = match reader.passed.take() {
        None => {
            let (len, target) = tables.decode(rest)?;
            (len, code_value(&rest[..len]), target)
        }
        // The value passed down stands for the code's first byte.
        Some(first) => {
            let mut bytes = vec![first as u8];
            bytes.extend(rest.iter().take(MAX_CODE_BYTES - 1));
            let (len, target) = tables.decode(&bytes)?;
            (len.saturating_sub(1), code_value(&bytes[..len]), target)
        }
    };
    reader.pos += len;
    let widthshow_key = match target.selector {
        Selector::Code(c) => target.font as i64 * 256 + i64::from(c & 0xff),
        // "In this case, char is compared to an integer formed from the
        // entire input character code" (PLRM, `widthshow`).
        _ => i64::from(code),
    };
    Some(Extracted {
        font: target.font,
        selector: target.selector,
        widthshow_key,
        cmap_code: Some(code),
    })
}

/// The characters `bytes` selects in Type 0 font `font`: through its CMap
/// (FMapType 9) or the mapping its `FMapType` names, and through those of
/// the Type 0 fonts below it.
pub(crate) fn type0_codes(
    ctx: &mut Context,
    font: EntityId,
    bytes: &[u8],
) -> Result<Vec<ShownCode>, PsError> {
    let escape = u32::from(byte_entry(ctx, font, b"EscChar", 255));
    let mut mapper = Mapper {
        ctx,
        levels: Vec::new(),
        escape,
    };
    mapper.level(font);
    mapper.map(bytes)
}
