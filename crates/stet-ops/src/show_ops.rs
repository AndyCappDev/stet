// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Text show operators: show, ashow, widthshow, awidthshow, kshow,
//! stringwidth, charpath, setcachedevice, setcharwidth.

use std::collections::HashMap;
use std::sync::Arc;

use stet_core::cmap::{CmapTables, Selector, Target};
use stet_core::context::{CidGlyphMetrics, Context};
use stet_core::dict::DictKey;
use stet_core::error::PsError;
use stet_core::glyph_cache::{CachedGlyph, CachedType3Glyph, Type3CacheMode};
use stet_core::object::{EntityId, PsObject, PsValue};
use stet_fonts::charstring;
use stet_fonts::geometry::{Matrix, PathSegment, PsPath};
use stet_fonts::truetype;
use stet_fonts::type2_charstring;
use stet_graphics::color::{DashPattern, FillRule, LineCap, LineJoin};
use stet_graphics::device::{FillParams, StrokeParams, TextParams};
use stet_graphics::display_list::DisplayElement;

use crate::text_record;

/// `show`: string → —
///
/// Render each character at the current point, advancing by glyph width.
pub fn op_show(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let str_obj = ctx.o_stack.peek(0)?;
    let (entity, start, len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let bytes = ctx.strings.get(entity, start, len).to_vec();
    ctx.o_stack.pop()?;

    recorded_show(ctx, |ctx| render_show(ctx, &bytes, 0.0, 0.0, -1, 0.0, 0.0))
}

/// `ashow`: ax ay string → —
///
/// Like show but adds (ax, ay) extra spacing after each character.
pub fn op_ashow(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 3 {
        return Err(PsError::StackUnderflow);
    }
    let str_obj = ctx.o_stack.peek(0)?;
    let ay_obj = ctx.o_stack.peek(1)?;
    let ax_obj = ctx.o_stack.peek(2)?;

    let (entity, start, len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;
    let ay = ay_obj.as_f64().ok_or(PsError::TypeCheck)?;
    let ax = ax_obj.as_f64().ok_or(PsError::TypeCheck)?;

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let bytes = ctx.strings.get(entity, start, len).to_vec();
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;

    recorded_show(ctx, |ctx| render_show(ctx, &bytes, ax, ay, -1, 0.0, 0.0))
}

/// `widthshow`: cx cy char string → —
///
/// Like show but adds (cx, cy) extra spacing for a specific character code.
pub fn op_widthshow(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 4 {
        return Err(PsError::StackUnderflow);
    }
    let str_obj = ctx.o_stack.peek(0)?;
    let char_obj = ctx.o_stack.peek(1)?;
    let cy_obj = ctx.o_stack.peek(2)?;
    let cx_obj = ctx.o_stack.peek(3)?;

    let (entity, start, len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;
    let width_char = match char_obj.value {
        PsValue::Int(v) => v,
        _ => return Err(PsError::TypeCheck),
    };
    let cy = cy_obj.as_f64().ok_or(PsError::TypeCheck)?;
    let cx = cx_obj.as_f64().ok_or(PsError::TypeCheck)?;

    if !(0..=255).contains(&width_char) && !current_font_is_composite(ctx) {
        return Err(PsError::RangeCheck);
    }

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let bytes = ctx.strings.get(entity, start, len).to_vec();
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;

    recorded_show(ctx, |ctx| {
        render_show(ctx, &bytes, 0.0, 0.0, width_char, cx, cy)
    })
}

/// `awidthshow`: cx cy char ax ay string → —
///
/// Combined ashow + widthshow.
pub fn op_awidthshow(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 6 {
        return Err(PsError::StackUnderflow);
    }
    let str_obj = ctx.o_stack.peek(0)?;
    let ay_obj = ctx.o_stack.peek(1)?;
    let ax_obj = ctx.o_stack.peek(2)?;
    let char_obj = ctx.o_stack.peek(3)?;
    let cy_obj = ctx.o_stack.peek(4)?;
    let cx_obj = ctx.o_stack.peek(5)?;

    let (entity, start, len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;
    let ay = ay_obj.as_f64().ok_or(PsError::TypeCheck)?;
    let ax = ax_obj.as_f64().ok_or(PsError::TypeCheck)?;
    let width_char = match char_obj.value {
        PsValue::Int(v) => v,
        _ => return Err(PsError::TypeCheck),
    };
    let cy = cy_obj.as_f64().ok_or(PsError::TypeCheck)?;
    let cx = cx_obj.as_f64().ok_or(PsError::TypeCheck)?;

    if !(0..=255).contains(&width_char) && !current_font_is_composite(ctx) {
        return Err(PsError::RangeCheck);
    }

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let bytes = ctx.strings.get(entity, start, len).to_vec();
    for _ in 0..6 {
        ctx.o_stack.pop()?;
    }

    recorded_show(ctx, |ctx| {
        render_show(ctx, &bytes, ax, ay, width_char, cx, cy)
    })
}

/// `kshow`: proc string → —
///
/// Show string, calling proc between each pair of adjacent characters.
/// For each call, pushes charcode_just_shown and charcode_next onto
/// the operand stack before invoking proc.
pub fn op_kshow(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let str_obj = ctx.o_stack.peek(0)?;
    let proc_obj = ctx.o_stack.peek(1)?;

    let (entity, start, len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;
    // Proc must be an executable array
    if !proc_obj.is_array_type() || !proc_obj.flags.is_executable() {
        return Err(PsError::TypeCheck);
    }

    // PLRM, `kshow`: it "can be applied only to base fonts. If the current
    // font is a composite font or a CIDFont, an invalidfont error occurs."
    let is_cidfont = match ctx.gstate.current_font.map(|f| f.value) {
        Some(PsValue::Dict(font)) => is_cidfont(ctx, font),
        _ => false,
    };
    if current_font_is_composite(ctx) || is_cidfont {
        return Err(PsError::InvalidFont);
    }

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let bytes = ctx.strings.get(entity, start, len).to_vec();
    let proc = proc_obj;
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;

    if bytes.is_empty() {
        return Ok(());
    }

    // One recording for the whole string. A show inside the procedure
    // records its own run, closing this one's so far (see
    // `text_record::begin_show`).
    recorded_show(ctx, |ctx| {
        // Show first character
        render_show(ctx, &bytes[..1], 0.0, 0.0, -1, 0.0, 0.0)?;

        // For each subsequent character, call proc then show
        for i in 1..bytes.len() {
            let code_shown = bytes[i - 1] as i32;
            let code_next = bytes[i] as i32;
            ctx.o_stack.push(PsObject::int(code_shown))?;
            ctx.o_stack.push(PsObject::int(code_next))?;

            let exec_fn = ctx.exec_sync_fn.ok_or(PsError::Unregistered)?;
            exec_fn(ctx, proc)?;

            render_show(ctx, &bytes[i..i + 1], 0.0, 0.0, -1, 0.0, 0.0)?;
        }
        Ok(())
    })
}

/// Whether the current font is a composite (Type 0) font, whose
/// `widthshow` character is any integer: it is compared with an integer
/// built from the font number and code (PLRM, `widthshow`), not a byte.
fn current_font_is_composite(ctx: &Context) -> bool {
    match ctx.gstate.current_font.map(|f| f.value) {
        Some(PsValue::Dict(font)) => {
            ctx.dicts
                .get(font, &DictKey::Name(ctx.name_cache.n_font_type))
                .and_then(|o| o.as_i32())
                == Some(0)
        }
        _ => false,
    }
}

/// Run a show operator's rendering with text recording around it (when
/// `Context::text_extraction` is on), closing the recording whether or not the
/// rendering succeeds.
fn recorded_show(
    ctx: &mut Context,
    render: impl FnOnce(&mut Context) -> Result<(), PsError>,
) -> Result<(), PsError> {
    let recording = text_record::begin_show(ctx);
    let result = render(ctx);
    text_record::end_show(ctx, recording);
    result
}

/// `stringwidth`: string → wx wy
///
/// Measure text width without rendering.
pub fn op_stringwidth(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let str_obj = ctx.o_stack.peek(0)?;
    let (entity, start, len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;

    let bytes = ctx.strings.get(entity, start, len).to_vec();
    ctx.o_stack.pop()?;

    let (wx, wy) = measure_string_width(ctx, &bytes)?;
    ctx.o_stack.push(PsObject::real(wx))?;
    ctx.o_stack.push(PsObject::real(wy))?;
    Ok(())
}

/// `charpath`: string bool → —
///
/// Append glyph outlines to the current path.
pub fn op_charpath(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let bool_obj = ctx.o_stack.peek(0)?;
    let str_obj = ctx.o_stack.peek(1)?;

    // Validate types: bool first, then string (PLRM order)
    if !matches!(bool_obj.value, PsValue::Bool(_)) {
        return Err(PsError::TypeCheck);
    }
    let (entity, start, len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let bytes = ctx.strings.get(entity, start, len).to_vec();
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;

    render_charpath(ctx, &bytes)?;
    Ok(())
}

/// `cshow`: proc string → —
///
/// Invoke proc for each character without painting. For each character,
/// pushes charcode wx wy on the operand stack and calls proc.
/// This is primarily used with composite fonts for per-character positioning.
///
/// For Type 0 composite fonts, multi-byte characters are decoded using the
/// CMap's CodeSpaceRange to determine byte width.
pub fn op_cshow(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let str_obj = ctx.o_stack.peek(0)?;
    let proc_obj = ctx.o_stack.peek(1)?;

    let (entity, start, len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;

    // Proc must be executable array
    if !proc_obj.is_array_type() || !proc_obj.flags.is_executable() {
        return Err(PsError::TypeCheck);
    }

    if ctx.gstate.current_font.is_none() {
        return Err(PsError::InvalidFont);
    }

    let bytes = ctx.strings.get(entity, start, len).to_vec();
    let proc = proc_obj;
    ctx.o_stack.pop()?; // string
    ctx.o_stack.pop()?; // proc

    if bytes.is_empty() {
        return Ok(());
    }

    // Determine font type and byte width for composite fonts
    let font_obj = ctx.gstate.current_font.ok_or(PsError::InvalidFont)?;
    let font_entity = match font_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::InvalidFont),
    };
    let font_type = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);

    if font_type == 0 {
        cshow_type0(ctx, font_obj, font_entity, &bytes, proc)?;
    } else {
        // Simple font: one byte per character, with its width.
        for &byte in &bytes {
            let (wx, wy) = measure_string_width(ctx, &[byte])?;
            ctx.o_stack.push(PsObject::int(byte as i32))?;
            ctx.o_stack.push(PsObject::real(wx))?;
            ctx.o_stack.push(PsObject::real(wy))?;

            ctx.exec_sync(proc)?;
        }
    }

    Ok(())
}

/// `cshow` with Type 0 font `font_obj`: for each code of `bytes`, call
/// `proc` with the code, the glyph's width, and the selected descendant,
/// scaled by the Type 0 font's matrix, as the current font (PLRM, `cshow`;
/// Ghostscript gives the same). Escape and shift bytes select a font and
/// are no character. The code is the string's,
/// its last byte if longer, when a CIDFont or a glyph name is selected,
/// the selected character code's last byte for a code, and 0 for an
/// unmapped code in a base font. A `show` of that byte inside `proc`
/// draws from the descendant: a base font's glyph for the byte, and for a
/// CIDFont the CID that was selected, which goes to it out of band
/// ([`Context::cshow_pending_cid`]) since a byte can't name it. The
/// current font is put back after each call, and `rootfont` is the Type 0
/// font meanwhile.
fn cshow_type0(
    ctx: &mut Context,
    font_obj: PsObject,
    font_entity: EntityId,
    bytes: &[u8],
    proc: PsObject,
) -> Result<(), PsError> {
    let type0_fm = read_font_matrix(ctx, font_entity);
    let wmode = font_wmode(ctx, font_entity);
    for c in type0_codes(ctx, font_entity, bytes)? {
        let font_num = c.target.font;
        let (code, (wx, wy), desc, pending) = match descendant(ctx, font_entity, font_num)? {
            Descendant::Cid(cidfont) => {
                let cid = c.cid_selector();
                let width = measure_cid_run(ctx, cidfont, wmode, &type0_fm, &[cid])?;
                (c.code & 0xff, width, PsObject::dict(cidfont), Some(cid))
            }
            Descendant::Base(base) => {
                let code = match c.target.selector {
                    Selector::Code(code) => code & 0xff,
                    Selector::Notdef => 0,
                    _ => c.code & 0xff,
                };
                let width = measure_base_run(ctx, base, &type0_fm, &[c])?;
                // A Type 3 descendant's procedure shows the CID selected
                // in it (PLRM 5.11.4).
                let pending = match base.value {
                    PsValue::Dict(base_entity) => match base_glyph(ctx, base_entity, &c) {
                        BaseGlyph::Cid { cid, .. } => Some(cid),
                        _ => None,
                    },
                    _ => None,
                };
                (code, width, base, pending)
            }
        };
        let proc_font = cshow_font(ctx, font_entity, font_num, desc, &type0_fm)?;
        ctx.o_stack.push(PsObject::int(code as i32))?;
        ctx.o_stack.push(PsObject::real(wx))?;
        ctx.o_stack.push(PsObject::real(wy))?;

        let saved_font = ctx.gstate.current_font.replace(proc_font);
        let saved_root = ctx.gstate.root_font.replace(font_obj);
        ctx.cshow_pending_cid = pending;
        ctx.cshow_pending_code = pending.map(|_| c.code);
        let result = ctx.exec_sync(proc);
        ctx.cshow_pending_cid = None;
        ctx.cshow_pending_code = None;
        ctx.gstate.current_font = saved_font;
        ctx.gstate.root_font = saved_root;
        result?;
    }
    Ok(())
}

/// The font `cshow` makes current for descendant `font_num` (`desc`) of
/// Type 0 font `root`: `desc` with `type0_fm` joined to its matrix, as
/// `makefont` makes it, made once per Type 0 font and kept in
/// [`Context::cshow_fonts`].
fn cshow_font(
    ctx: &mut Context,
    root: EntityId,
    font_num: usize,
    desc: PsObject,
    type0_fm: &Matrix,
) -> Result<PsObject, PsError> {
    if let Some(font) = ctx.cshow_fonts.get(&(root, font_num)) {
        return Ok(*font);
    }
    let PsValue::Dict(desc_entity) = desc.value else {
        return Err(PsError::InvalidFont);
    };
    let font = crate::font_ops::copy_font_with_matrix(ctx, desc_entity, type0_fm)?;
    ctx.cshow_fonts.insert((root, font_num), font);
    Ok(font)
}

/// Whether `font` is a CIDFont: the current font only while a `cshow`
/// procedure runs for a CID, where it is the selected CIDFont.
fn is_cidfont(ctx: &Context, font: EntityId) -> bool {
    ctx.names
        .find(b"CIDFontType")
        .is_some_and(|id| ctx.dicts.get(font, &DictKey::Name(id)).is_some())
}

/// With CIDFont `cidfont` current, inside a `cshow` procedure: the Type 0
/// font `cshow` was called with, its writing mode, and the code it
/// selected the CIDFont with, mapped to its CID. Anywhere else a CIDFont
/// can't be shown with (PLRM 5.11.3: it is no base font), `invalidfont`.
fn cshow_cid(ctx: &Context) -> Result<(EntityId, i32, ShownCode), PsError> {
    let cid = ctx.cshow_pending_cid.ok_or(PsError::InvalidFont)?;
    let Some(PsValue::Dict(root)) = ctx.gstate.root_font.map(|f| f.value) else {
        return Err(PsError::InvalidFont);
    };
    let code = ctx.cshow_pending_code.unwrap_or(cid as u32);
    Ok((root, font_wmode(ctx, root), ShownCode::cid(code, cid)))
}

/// With CIDFont `font_obj` current and a CID pending: the Type 0 font and
/// font number its Text elements name, the CIDFont whose character
/// collection gives their text, the writing mode, and the code. Inside a
/// `cshow` procedure the CIDFont is the descendant `cshow` made current,
/// and the text that descendant's. Inside a Type 3 descendant's
/// procedure, showing the CID a CMap selected in it (PLRM 5.11.4), the
/// CIDFont is whichever the procedure chose, so its text names it
/// composed with an Identity CMap, as `glyphshow` does.
fn pending_cid_target(
    ctx: &mut Context,
    font_obj: PsObject,
    font_entity: EntityId,
) -> Result<((EntityId, usize), EntityId, i32, ShownCode), PsError> {
    let (root, wmode, code) = cshow_cid(ctx)?;
    let cshow_num = ctx
        .cshow_fonts
        .iter()
        .find(|((r, _), f)| *r == root && f.value == font_obj.value)
        .map(|((_, n), _)| *n);
    match cshow_num {
        Some(font_num) => match descendant(ctx, root, font_num)? {
            Descendant::Cid(cidfont) => Ok(((root, font_num), cidfont, wmode, code)),
            Descendant::Base(_) => Err(PsError::InvalidFont),
        },
        None => {
            let PsValue::Dict(text_font) = cid_glyphshow_font(ctx, font_obj)?.value else {
                return Err(PsError::InvalidFont);
            };
            Ok(((text_font, 0), font_entity, wmode, code))
        }
    }
}

/// One character code of a string shown with a CMap-keyed Type 0 font.
struct CmapCode {
    /// Where the code starts in the string, and its length in bytes.
    start: usize,
    len: usize,
    /// What the CMap maps the code to.
    target: Target,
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

/// The CMap dictionary of a Type 0 font and the font number its `usefont`
/// selects.
fn font_cmap(ctx: &Context, font_entity: EntityId) -> Option<(EntityId, usize)> {
    let cmap_name_id = ctx.names.find(b"CMap")?;
    let cmap_obj = ctx.dicts.get(font_entity, &DictKey::Name(cmap_name_id))?;
    let cmap_entity = match cmap_obj.value {
        PsValue::Dict(e) => e,
        _ => return None,
    };
    let font_num = ctx
        .names
        .find(b"CurrentFontNum")
        .and_then(|id| ctx.dicts.get(cmap_entity, &DictKey::Name(id)))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(0) as usize;
    Some((cmap_entity, font_num))
}

/// Split `bytes` into the character codes of a CMap-keyed Type 0 font and
/// map each to its target ([`CmapTables::decode`]). Codes take their length
/// from the codespace, so one- and two-byte codes can mix, or from a
/// mapping when no mapping of that length holds the code.
fn decode_cmap_codes(
    ctx: &mut Context,
    font_entity: EntityId,
    bytes: &[u8],
) -> Option<(Vec<CmapCode>, usize)> {
    let (cmap_entity, font_num) = font_cmap(ctx, font_entity)?;
    let tables = cmap_tables(ctx, cmap_entity);
    if tables.is_empty() {
        return None;
    }
    let mut codes = Vec::new();
    let mut pos = 0;
    while let Some((len, target)) = tables.decode(&bytes[pos..]) {
        codes.push(CmapCode {
            start: pos,
            len,
            target,
        });
        pos += len;
    }
    Some((codes, font_num))
}

/// A character of a string shown with a Type 0 font that is not
/// CMap-keyed (FMapType 2–8): the code as the string spells it, the font
/// number, and the character code within that font.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FmapChar {
    code: u32,
    font: usize,
    char_code: u32,
}

/// The entries of a Type 0 font that drive the PLRM's character-mapping
/// algorithms (5.10.1, Table 5.11).
struct FmapKeys<'a> {
    fmap_type: i32,
    esc: u8,
    shift_in: u8,
    shift_out: u8,
    /// `SubsVector`, for FMapType 6.
    subs: &'a [u8],
}

/// Split `bytes` into the characters of a Type 0 font with FMapType 2–8
/// (PLRM 5.10.1). A font number chosen by an escape or shift byte lasts to
/// the end of the string, and every string starts in font 0. As in
/// Ghostscript, a string that ends inside a multiple-byte code, or with an
/// escape and no font number after it, is a `rangecheck`. An escape after
/// an escape selects font 0 and is its character code (PLRM 5.10.3: the
/// font has no parent to ascend to), except in FMapType 7, where the next
/// byte is font 256 + n.
fn decode_fmap(keys: &FmapKeys, bytes: &[u8]) -> Result<Vec<FmapChar>, PsError> {
    let mut chars = Vec::new();
    let mut font = 0usize;
    let mut pos = 0;
    let single = |b: u8, font: usize| FmapChar {
        code: b as u32,
        font,
        char_code: b as u32,
    };
    while pos < bytes.len() {
        let b = bytes[pos];
        match keys.fmap_type {
            // 8/8: font number, then character code. 9/7: the first byte
            // and the high bit of the second are the font number.
            2 | 5 => {
                let c = *bytes.get(pos + 1).ok_or(PsError::RangeCheck)?;
                let code = ((b as u32) << 8) | c as u32;
                chars.push(if keys.fmap_type == 2 {
                    FmapChar {
                        code,
                        font: b as usize,
                        char_code: c as u32,
                    }
                } else {
                    FmapChar {
                        code,
                        font: (code >> 7) as usize,
                        char_code: code & 0x7f,
                    }
                });
                pos += 2;
            }
            // 1/7: the high bit is the font number.
            4 => {
                chars.push(FmapChar {
                    code: b as u32,
                    font: (b >> 7) as usize,
                    char_code: (b & 0x7f) as u32,
                });
                pos += 1;
            }
            6 => {
                let (c, len) = decode_subs_vector(keys.subs, &bytes[pos..])?;
                chars.push(c);
                pos += len;
            }
            3 | 7 if b == keys.esc => {
                let n = *bytes.get(pos + 1).ok_or(PsError::RangeCheck)?;
                if n == keys.esc && keys.fmap_type == 7 {
                    let n = *bytes.get(pos + 2).ok_or(PsError::RangeCheck)?;
                    font = 256 + n as usize;
                    pos += 3;
                } else if n == keys.esc {
                    font = 0;
                    chars.push(single(n, font));
                    pos += 2;
                } else {
                    font = n as usize;
                    pos += 2;
                }
            }
            8 if b == keys.shift_out => {
                font = 1;
                pos += 1;
            }
            8 if b == keys.shift_in => {
                font = 0;
                pos += 1;
            }
            _ => {
                chars.push(single(b, font));
                pos += 1;
            }
        }
    }
    Ok(chars)
}

/// The first character of `bytes` under `SubsVector` mapping (FMapType 6,
/// PLRM 5.10.1): the vector's first byte is one less than the code
/// length; the rest are the sizes of consecutive code ranges, one per
/// font, each as long as a code, with an implicit last range holding every
/// code after them. The character code is the code less its range's base.
/// Returns the character and the bytes it took.
fn decode_subs_vector(subs: &[u8], bytes: &[u8]) -> Result<(FmapChar, usize), PsError> {
    let len = *subs.first().ok_or(PsError::InvalidFont)? as usize + 1;
    if len > 4 {
        return Err(PsError::InvalidFont);
    }
    let code_bytes = bytes.get(..len).ok_or(PsError::RangeCheck)?;
    let code = code_value(code_bytes);
    let mut base = 0u64;
    let mut font = 0;
    for size in subs[1..].chunks_exact(len) {
        let size = code_value(size) as u64;
        if (code as u64) < base + size {
            break;
        }
        base += size;
        font += 1;
    }
    Ok((
        FmapChar {
            code,
            font,
            char_code: (code as u64 - base) as u32,
        },
        len,
    ))
}

/// The characters of `bytes` in Type 0 font `font_entity`, which has no
/// CMap, with what each selects: a character code in a base or composite
/// descendant, or a CID in a CIDFont. A font with no mapping the PLRM
/// defines takes each byte as a character of font 0.
fn fmap_codes(
    ctx: &mut Context,
    font_entity: EntityId,
    bytes: &[u8],
) -> Result<Vec<ShownCode>, PsError> {
    let get = |key: &[u8]| {
        ctx.names
            .find(key)
            .and_then(|id| ctx.dicts.get(font_entity, &DictKey::Name(id)))
    };
    let byte_key = |key: &[u8], default: u8| {
        get(key)
            .and_then(|o| o.as_i32())
            .map_or(default, |v| v as u8)
    };
    let chars = match get(b"FMapType").and_then(|o| o.as_i32()) {
        Some(fmap_type @ 2..=8) => {
            let subs = match get(b"SubsVector").map(|o| o.value) {
                Some(PsValue::String { entity, start, len }) => {
                    ctx.strings.get(entity, start, len).to_vec()
                }
                _ => Vec::new(),
            };
            let keys = FmapKeys {
                fmap_type,
                esc: byte_key(b"EscChar", 255),
                shift_in: byte_key(b"ShiftIn", 15),
                shift_out: byte_key(b"ShiftOut", 14),
                subs: &subs,
            };
            decode_fmap(&keys, bytes)?
        }
        _ => bytes
            .iter()
            .map(|&b| FmapChar {
                code: b as u32,
                font: 0,
                char_code: b as u32,
            })
            .collect(),
    };
    // Whether each font number selects a CIDFont, looked up once per font.
    let mut cidfont: HashMap<usize, bool> = HashMap::new();
    let mut codes = Vec::with_capacity(chars.len());
    for c in chars {
        let is_cid = match cidfont.get(&c.font) {
            Some(&is_cid) => is_cid,
            None => {
                let is_cid = matches!(descendant(ctx, font_entity, c.font)?, Descendant::Cid(_));
                cidfont.insert(c.font, is_cid);
                is_cid
            }
        };
        codes.push(ShownCode {
            code: c.code,
            target: Target {
                font: c.font,
                selector: if is_cid {
                    Selector::Cid(c.char_code as i32)
                } else {
                    Selector::Code(c.char_code)
                },
            },
        });
    }
    Ok(codes)
}

/// Get the character count for a string with the current font.
/// For Type 0 composite fonts, characters may be multi-byte (via CMap or FMapType).
/// For all other font types, character count equals byte count.
fn get_char_count(ctx: &mut Context, bytes: &[u8]) -> Result<usize, PsError> {
    let font_obj = match ctx.gstate.current_font {
        Some(f) => f,
        None => return Ok(bytes.len()),
    };
    let font_entity = match font_obj.value {
        PsValue::Dict(e) => e,
        _ => return Ok(bytes.len()),
    };
    let font_type = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);
    if font_type == 0 {
        // A CMap's codes can differ in length (Shift-JIS); escape and shift
        // bytes select a font and are not characters.
        Ok(type0_codes(ctx, font_entity, bytes)?.len())
    } else {
        Ok(bytes.len())
    }
}

/// `xshow`: string numarray → —
///
/// Show with per-character x displacements. Each number in the array
/// specifies the x displacement for the corresponding character; y is 0.
pub fn op_xshow(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let disp_obj = ctx.o_stack.peek(0)?;
    let str_obj = ctx.o_stack.peek(1)?;

    let (str_entity, str_start, str_len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;
    let displacements = extract_displacements(ctx, &disp_obj)?;

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let bytes = ctx.strings.get(str_entity, str_start, str_len).to_vec();
    let char_count = get_char_count(ctx, &bytes)?;

    // xshow needs one displacement per character
    if displacements.len() < char_count {
        return Err(PsError::RangeCheck);
    }

    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;

    recorded_show(ctx, |ctx| {
        render_show_displaced(ctx, &bytes, &displacements, DisplacementMode::X)
    })
}

/// `yshow`: string numarray → —
///
/// Show with per-character y displacements. Each number in the array
/// specifies the y displacement for the corresponding character; x is 0.
pub fn op_yshow(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let disp_obj = ctx.o_stack.peek(0)?;
    let str_obj = ctx.o_stack.peek(1)?;

    let (str_entity, str_start, str_len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;
    let displacements = extract_displacements(ctx, &disp_obj)?;

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let bytes = ctx.strings.get(str_entity, str_start, str_len).to_vec();
    let char_count = get_char_count(ctx, &bytes)?;

    // yshow needs one displacement per character
    if displacements.len() < char_count {
        return Err(PsError::RangeCheck);
    }

    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;

    recorded_show(ctx, |ctx| {
        render_show_displaced(ctx, &bytes, &displacements, DisplacementMode::Y)
    })
}

/// `xyshow`: string numarray → —
///
/// Show with per-character x,y displacement pairs. The array must contain
/// 2 × len(string) numbers: x0 y0 x1 y1 ...
pub fn op_xyshow(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let disp_obj = ctx.o_stack.peek(0)?;
    let str_obj = ctx.o_stack.peek(1)?;

    let (str_entity, str_start, str_len) = match str_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    // Access check: string must be readable
    str_obj.flags.require_read()?;
    let displacements = extract_displacements(ctx, &disp_obj)?;

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let bytes = ctx.strings.get(str_entity, str_start, str_len).to_vec();
    let char_count = get_char_count(ctx, &bytes)?;

    // xyshow needs two displacements (x,y) per character
    if displacements.len() < char_count * 2 {
        return Err(PsError::RangeCheck);
    }

    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;

    recorded_show(ctx, |ctx| {
        render_show_displaced(ctx, &bytes, &displacements, DisplacementMode::XY)
    })
}

/// `setcachedevice`: wx wy llx lly urx ury → —
///
/// Set cache device parameters. Records the character width (wx, wy)
/// and bounding box for Type 3 font BuildChar procedures.
pub fn op_setcachedevice(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 6 {
        return Err(PsError::StackUnderflow);
    }
    // Read wx, wy before popping
    let wx = ctx.o_stack.peek(5)?.as_f64().ok_or(PsError::TypeCheck)?;
    let wy = ctx.o_stack.peek(4)?.as_f64().ok_or(PsError::TypeCheck)?;
    let bbox = [
        ctx.o_stack.peek(3)?.as_f64(),
        ctx.o_stack.peek(2)?.as_f64(),
        ctx.o_stack.peek(1)?.as_f64(),
        ctx.o_stack.peek(0)?.as_f64(),
    ];
    for _ in 0..6 {
        ctx.o_stack.pop()?;
    }
    ctx.char_width = Some((wx, wy));
    ctx.char_bbox = match bbox {
        [Some(llx), Some(lly), Some(urx), Some(ury)] => Some([llx, lly, urx, ury]),
        _ => None,
    };
    ctx.char_cache_mode = Some(Type3CacheMode::Cache);
    Ok(())
}

/// `setcachedevice2`: w0x w0y llx lly urx ury w1x w1y vx vy → —
///
/// Set cache device parameters for dual writing mode metrics.
/// Records the mode 0 character width (w0x, w0y) and mode 1 metrics
/// (w1x, w1y, vx, vy) for Type 3 font BuildChar procedures. A glyph set
/// vertically ([`Context::glyph_vertical`]) has its origin moved to v
/// before the current point (PLRM 5.4): the glyph space is translated by
/// −v, so what the procedure paints next is placed there.
pub fn op_setcachedevice2(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 10 {
        return Err(PsError::StackUnderflow);
    }
    // Validate all 10 operands are numeric
    for i in 0..10 {
        ctx.o_stack.peek(i)?.as_f64().ok_or(PsError::TypeCheck)?;
    }
    // Read all 10 parameters before popping
    let w0x = ctx.o_stack.peek(9)?.as_f64().unwrap();
    let w0y = ctx.o_stack.peek(8)?.as_f64().unwrap();
    let bbox = [
        ctx.o_stack.peek(7)?.as_f64().unwrap(),
        ctx.o_stack.peek(6)?.as_f64().unwrap(),
        ctx.o_stack.peek(5)?.as_f64().unwrap(),
        ctx.o_stack.peek(4)?.as_f64().unwrap(),
    ];
    let w1x = ctx.o_stack.peek(3)?.as_f64().unwrap();
    let w1y = ctx.o_stack.peek(2)?.as_f64().unwrap();
    let vx = ctx.o_stack.peek(1)?.as_f64().unwrap();
    let vy = ctx.o_stack.peek(0)?.as_f64().unwrap();
    for _ in 0..10 {
        ctx.o_stack.pop()?;
    }
    if std::mem::take(&mut ctx.glyph_vertical) {
        ctx.gstate.ctm = ctx.gstate.ctm.concat(&Matrix::translate(-vx, -vy));
    }
    ctx.char_width = Some((w0x, w0y));
    ctx.char_width_mode1 = Some(((w1x, w1y), (vx, vy)));
    ctx.char_bbox = Some(bbox);
    ctx.char_cache_mode = Some(Type3CacheMode::Cache);
    Ok(())
}

/// `setcharwidth`: wx wy → —
///
/// Set character width (for Type 3 fonts). Records the width for
/// BuildChar character advancement.
pub fn op_setcharwidth(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let wy = ctx.o_stack.peek(0)?.as_f64().ok_or(PsError::TypeCheck)?;
    let wx = ctx.o_stack.peek(1)?.as_f64().ok_or(PsError::TypeCheck)?;
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.char_width = Some((wx, wy));
    ctx.char_bbox = None;
    ctx.char_cache_mode = Some(Type3CacheMode::NoCache);
    Ok(())
}

/// The Type 0 font `glyphshow` shows a CID of `cidfont` through: the CIDFont
/// composed with Identity-H, or Identity-V for WMode 1, by
/// `.cidglyphshowfont` (sysdict.ps). Composed the first time and kept on the
/// context, so a CID table of thousands of `glyphshow`s composes one font.
fn cid_glyphshow_font(ctx: &mut Context, cidfont: PsObject) -> Result<PsObject, PsError> {
    let PsValue::Dict(cidfont_entity) = cidfont.value else {
        return Err(PsError::InvalidFont);
    };
    if let Some(font) = ctx.cid_glyphshow_fonts.get(&cidfont_entity) {
        return Ok(*font);
    }
    let proc = ctx
        .dicts
        .get(
            ctx.systemdict,
            &DictKey::Name(ctx.names.intern(b".cidglyphshowfont")),
        )
        .ok_or(PsError::InvalidFont)?;
    let depth = ctx.o_stack.len();
    ctx.o_stack.push(cidfont)?;
    ctx.exec_sync(proc)?;
    if ctx.o_stack.len() != depth + 1 {
        return Err(PsError::InvalidFont);
    }
    let font = ctx.o_stack.pop()?;
    if !matches!(font.value, PsValue::Dict(_)) {
        return Err(PsError::InvalidFont);
    }
    ctx.cid_glyphshow_fonts.insert(cidfont_entity, font);
    Ok(font)
}

/// `glyphshow`: name → —
///
/// Render a single glyph identified by name at the current point,
/// advancing by the glyph's width. The glyph is looked up in the
/// current font's CharStrings dictionary by name.
pub fn op_glyphshow(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let name_obj = ctx.o_stack.peek(0)?;
    let glyph_name_id = match name_obj.value {
        PsValue::Name(id) => id,
        // PLRM (`glyphshow`): with a CIDFont as the current font the operand
        // is a CID. It is shown as a Type 0 font's CIDs are, through the
        // CIDFont composed with an Identity CMap once.
        PsValue::Int(cid) => {
            let font = ctx.gstate.current_font.ok_or(PsError::InvalidFont)?;
            let is_cidfont = match font.value {
                PsValue::Dict(e) => ctx
                    .names
                    .find(b"CIDFontType")
                    .is_some_and(|id| ctx.dicts.get(e, &DictKey::Name(id)).is_some()),
                _ => false,
            };
            if !is_cidfont {
                return Err(PsError::TypeCheck);
            }
            if ctx.gstate.current_point.is_none() {
                return Err(PsError::NoCurrentPoint);
            }
            let code = u16::try_from(cid).map_err(|_| PsError::RangeCheck)?;
            let wrapper = cid_glyphshow_font(ctx, font)?;
            ctx.o_stack.pop()?;
            let saved = ctx.gstate.current_font.replace(wrapper);
            let result = recorded_show(ctx, |ctx| {
                render_show(ctx, &code.to_be_bytes(), 0.0, 0.0, -1, 0.0, 0.0)
            });
            ctx.gstate.current_font = saved;
            return result;
        }
        _ => return Err(PsError::TypeCheck),
    };

    if ctx.gstate.current_point.is_none() {
        return Err(PsError::NoCurrentPoint);
    }

    let font_obj = ctx.gstate.current_font.ok_or(PsError::InvalidFont)?;
    let font_entity = match font_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::InvalidFont),
    };

    ctx.o_stack.pop()?;

    recorded_show(ctx, |ctx| render_glyphshow(ctx, font_entity, glyph_name_id))
}

/// The rendering half of `glyphshow`, after its operand checks.
fn render_glyphshow(
    ctx: &mut Context,
    font_entity: EntityId,
    glyph_name_id: stet_core::object::NameId,
) -> Result<(), PsError> {
    let font_type = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);

    // Type 3 has no CharStrings — the glyph is a procedure, not a charstring.
    if font_type == 3 {
        return glyphshow_type3(ctx, font_entity, glyph_name_id);
    }

    // Get CharStrings dict
    let cs_entity = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_char_strings))
        .and_then(|obj| match obj.value {
            PsValue::Dict(e) => Some(e),
            _ => None,
        })
        .ok_or(PsError::InvalidFont)?;

    // Look up charstring by glyph name
    let cs_obj = ctx
        .dicts
        .get(cs_entity, &DictKey::Name(glyph_name_id))
        .ok_or(PsError::Undefined)?;

    let (cs_str_entity, cs_start, cs_len) = match cs_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::InvalidFont),
    };
    let cs_bytes = ctx.strings.get(cs_str_entity, cs_start, cs_len).to_vec();

    let font_matrix = read_font_matrix(ctx, font_entity);

    // Inverse-transform device-space current_point to user space
    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (cur_x, cur_y) = ictm.transform_point(dev_cpx, dev_cpy);
    let ctm = ctx.gstate.ctm;
    let (paint_type, stroke_width_dev) = get_paint_info(ctx, font_entity, &font_matrix, &ctm);

    // Check glyph cache
    let cached = ctx
        .glyph_caches
        .get(&font_entity)
        .and_then(|gc| gc.by_name.get(&glyph_name_id))
        .cloned();

    let (segments, width_x, width_y) = if let Some(cg) = cached {
        (cg.segments, cg.width_x, cg.width_y)
    } else if font_type == 2 {
        // Type 2 (CFF) charstring
        let info = get_type2_info(ctx, font_entity)?;
        let result = type2_charstring::execute_type2_charstring(
            &cs_bytes,
            &info.local_subrs,
            &info.global_subrs,
            info.default_width_x,
            info.nominal_width_x,
            false,
        )
        .map_err(|_| PsError::InvalidFont)?;

        let segments = Arc::new(result.path.segments);
        let cache = ctx.glyph_caches.entry(font_entity).or_default();
        cache.by_name.insert(
            glyph_name_id,
            CachedGlyph {
                segments: Arc::clone(&segments),
                width_x: result.width_x,
                width_y: result.width_y,
            },
        );
        (segments, result.width_x, result.width_y)
    } else {
        // Type 1 charstring
        let info = get_font_info(ctx)?;
        let subrs = get_subrs(ctx, &info);
        let result = run_type1_charstring(ctx, &info, &subrs, &cs_bytes)
            .map_err(|_| PsError::InvalidFont)?;

        let segments = Arc::new(result.path.segments);
        let cache = ctx.glyph_caches.entry(font_entity).or_default();
        cache.by_name.insert(
            glyph_name_id,
            CachedGlyph {
                segments: Arc::clone(&segments),
                width_x: result.width_x,
                width_y: result.width_y,
            },
        );
        (segments, result.width_x, result.width_y)
    };

    if !segments.is_empty() {
        let user_path = transform_segments(&segments, &font_matrix, cur_x, cur_y);
        let device_path = ctm_transform_path(&user_path, &ctm);
        push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
    }

    let (wx, wy) = font_matrix.transform_delta(width_x, width_y);
    record_glyphshow(
        ctx,
        font_entity,
        &font_matrix,
        text_record::GlyphMetrics::FontBBox,
        glyph_name_id,
        (cur_x, cur_y),
        (wx, wy),
    );
    let (dev_x, dev_y) = ctm.transform_point(cur_x + wx, cur_y + wy);
    ctx.gstate.current_point = Some((dev_x, dev_y));

    Ok(())
}

/// Record the glyph `glyphshow` showed. It shows by name, not by
/// character code, so the recorded code is 0.
fn record_glyphshow(
    ctx: &mut Context,
    font_entity: EntityId,
    font_matrix: &Matrix,
    metrics: text_record::GlyphMetrics,
    glyph_name_id: stet_core::object::NameId,
    origin: (f64, f64),
    width: (f64, f64),
) {
    text_record::record_glyph(
        ctx,
        text_record::Glyph {
            font: font_entity,
            glyph_space: *font_matrix,
            metrics,
            code: 0,
            text: text_record::GlyphText::Name(glyph_name_id),
            origin,
            width,
            vertical: false,
        },
    );
}

// --- Internal rendering helpers ---

/// Extract font components needed for glyph rendering.
struct FontInfo {
    #[allow(dead_code)]
    font_entity: EntityId,
    font_matrix: Matrix,
    encoding_entity: EntityId,
    charstrings_entity: EntityId,
    subrs_entity: EntityId,
    subrs_len: u32,
    len_iv: usize,
    /// The share of each master design in a multiple master font, from
    /// `/WeightVector`. The charstrings of such a font carry every master's
    /// coordinates and blend them by these weights.
    weight_vector: Option<Vec<f64>>,
    /// Optional Metrics dict entity for width overrides (PLRM 5.9.2, used by dvips)
    metrics_entity: Option<EntityId>,
}

/// The `/WeightVector` of a multiple master font, or `None` for any other
/// font.
fn get_weight_vector(ctx: &Context, font_entity: EntityId) -> Option<Vec<f64>> {
    let obj = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_weight_vector))?;
    let PsValue::Array { entity, start, len } = obj.value else {
        return None;
    };
    let weights: Option<Vec<f64>> = ctx
        .arrays
        .get(entity, start, len)
        .iter()
        .map(|w| w.as_f64())
        .collect();
    weights.filter(|w| !w.is_empty())
}

/// Extract font info from the current font dict.
fn get_font_info(ctx: &Context) -> Result<FontInfo, PsError> {
    let font_obj = ctx.gstate.current_font.ok_or(PsError::InvalidFont)?;
    let font_entity = match font_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::InvalidFont),
    };

    // FontMatrix
    let fm_obj = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_font_matrix))
        .ok_or(PsError::InvalidFont)?;
    let (fm_e, fm_s, fm_l) = match fm_obj.value {
        PsValue::Array { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::InvalidFont),
    };
    let fm_elems = ctx.arrays.get(fm_e, fm_s, fm_l);
    let font_matrix = Matrix::new(
        fm_elems[0].as_f64().ok_or(PsError::InvalidFont)?,
        fm_elems[1].as_f64().ok_or(PsError::InvalidFont)?,
        fm_elems[2].as_f64().ok_or(PsError::InvalidFont)?,
        fm_elems[3].as_f64().ok_or(PsError::InvalidFont)?,
        fm_elems[4].as_f64().ok_or(PsError::InvalidFont)?,
        fm_elems[5].as_f64().ok_or(PsError::InvalidFont)?,
    );

    // Encoding
    let enc_obj = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_encoding))
        .ok_or(PsError::InvalidFont)?;
    let encoding_entity = match enc_obj.value {
        PsValue::Array { entity, .. } => entity,
        _ => return Err(PsError::InvalidFont),
    };

    // CharStrings
    let cs_obj = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_char_strings))
        .ok_or(PsError::InvalidFont)?;
    let charstrings_entity = match cs_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::InvalidFont),
    };

    // Private dict (contains Subrs and lenIV per Type 1 spec)
    let private_entity = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_private))
        .and_then(|obj| match obj.value {
            PsValue::Dict(e) => Some(e),
            _ => None,
        });

    // Subrs from Private dict
    let (subrs_entity, subrs_len) = private_entity
        .and_then(|pe| ctx.dicts.get(pe, &DictKey::Name(ctx.name_cache.n_subrs)))
        .and_then(|obj| match obj.value {
            PsValue::Array { entity, len, .. } => Some((entity, len)),
            _ => None,
        })
        .unwrap_or((EntityId(0), 0));

    // lenIV from Private dict
    let len_iv = private_entity
        .and_then(|pe| {
            ctx.dicts
                .get(pe, &DictKey::Name(ctx.name_cache.n_len_iv))
                .and_then(|v| v.as_i32())
        })
        .unwrap_or(4) as usize;

    // Metrics dict (optional, used by dvips for width overrides)
    let metrics_entity = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_metrics))
        .and_then(|obj| match obj.value {
            PsValue::Dict(e) => Some(e),
            _ => None,
        });

    Ok(FontInfo {
        font_entity,
        font_matrix,
        encoding_entity,
        charstrings_entity,
        subrs_entity,
        subrs_len,
        len_iv,
        weight_vector: get_weight_vector(ctx, font_entity),
        metrics_entity,
    })
}

/// Extract subroutines as a Vec<Vec<u8>> from the font's Subrs array.
fn get_subrs(ctx: &Context, info: &FontInfo) -> Vec<Vec<u8>> {
    if info.subrs_len == 0 {
        return Vec::new();
    }
    let elems = ctx.arrays.get(info.subrs_entity, 0, info.subrs_len);
    elems
        .iter()
        .map(|obj| match obj.value {
            PsValue::String { entity, start, len } => ctx.strings.get(entity, start, len).to_vec(),
            _ => Vec::new(),
        })
        .collect()
}

/// Run a Type 1 charstring of the font `info` describes.
///
/// Two things come from the font and not from the charstring. A glyph made
/// of a base letter and an accent (`seac`) names the two by their
/// StandardEncoding names, and they are looked up in the font's
/// `CharStrings`. The charstrings of a multiple master font blend their
/// master designs by the font's `/WeightVector`. Every operator that draws
/// or measures a glyph needs both, so every one runs its charstrings here.
fn run_type1_charstring(
    ctx: &Context,
    info: &FontInfo,
    subrs: &[Vec<u8>],
    cs_bytes: &[u8],
) -> Result<charstring::CharstringResult, String> {
    let lookup = |name: &str| -> Option<Vec<u8>> {
        let name_id = ctx.names.find(name.as_bytes())?;
        match ctx
            .dicts
            .get(info.charstrings_entity, &DictKey::Name(name_id))?
            .value
        {
            PsValue::String { entity, start, len } => {
                Some(ctx.strings.get(entity, start, len).to_vec())
            }
            _ => None,
        }
    };
    charstring::execute_charstring_mm(
        cs_bytes,
        subrs,
        info.len_iv,
        false,
        Some(&lookup as &charstring::CharstringLookup<'_>),
        info.weight_vector.as_deref(),
    )
}

/// Look up a Metrics dict width override for a character (PLRM 5.9.2).
///
/// Supports both dvips-style integer char code keys and PLRM-standard glyph name keys.
/// Returns width in character space (needs FontMatrix transform by caller).
fn get_metrics_width(
    ctx: &Context,
    info: &FontInfo,
    glyph_name_id: stet_core::object::NameId,
    char_code: u8,
) -> Option<f64> {
    let metrics_entity = info.metrics_entity?;

    // Try integer char code (dvips) first, then glyph name (PLRM standard)
    let entry = ctx
        .dicts
        .get(metrics_entity, &DictKey::Int(char_code as i64))
        .or_else(|| ctx.dicts.get(metrics_entity, &DictKey::Name(glyph_name_id)));

    let entry = entry?;

    // Extract numeric width from Metrics entry
    // PLRM formats: wx | [wx wy] | [llx lly wx wy]
    match entry.value {
        PsValue::Int(v) => Some(v as f64),
        PsValue::Real(v) => Some(v),
        PsValue::Array { entity, start, len } => {
            let elems = ctx.arrays.get(entity, start, len);
            if len == 4 {
                // [llx lly wx wy] — width is element 2
                elems[2].as_f64()
            } else if len >= 2 {
                // [wx wy]
                elems[0].as_f64()
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Core show rendering: iterate over string bytes, look up glyphs, render paths.
///
/// Glyph advancement is tracked in user space. Glyph paths are built in user space
/// via FontMatrix, then transformed through CTM to device space for rendering.
/// current_point is stored in device space.
fn render_show(
    ctx: &mut Context,
    bytes: &[u8],
    extra_ax: f64,
    extra_ay: f64,
    width_char: i64,
    cx: f64,
    cy: f64,
) -> Result<(), PsError> {
    if bytes.is_empty() {
        return Ok(());
    }

    // Check FontType to dispatch between Type 1 and Type 3
    let font_obj = ctx.gstate.current_font.ok_or(PsError::InvalidFont)?;
    let font_entity = match font_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::InvalidFont),
    };
    let font_type = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);

    if is_cidfont(ctx, font_entity) {
        let (target, text_cidfont, wmode, code) = pending_cid_target(ctx, font_obj, font_entity)?;
        let spacing = Spacing {
            ax: extra_ax,
            ay: extra_ay,
            width_char,
            cx,
            cy,
        };
        return show_cid_run(
            ctx,
            target,
            (font_entity, text_cidfont),
            wmode,
            &Matrix::identity(),
            &[code],
            &spacing,
        );
    }

    if font_type == 3 {
        return render_show_type3(ctx, bytes, extra_ax, extra_ay, width_char, cx, cy, false);
    }

    // Type 0 (composite) and Type 42 (TrueType)
    if font_type == 0 || font_type == 42 {
        return as_root(ctx, font_type == 0, |ctx| {
            render_show_composite(
                ctx,
                font_entity,
                bytes,
                extra_ax,
                extra_ay,
                width_char,
                cx,
                cy,
            )
        });
    }

    // Type 2 (CFF)
    if font_type == 2 {
        return render_show_type2(
            ctx,
            font_entity,
            bytes,
            extra_ax,
            extra_ay,
            width_char,
            cx,
            cy,
        );
    }

    // Determine if this is a spacing-adjusted show (ashow/widthshow/awidthshow)
    let is_adjusted = extra_ax != 0.0 || extra_ay != 0.0 || width_char >= 0;

    // For plain show: emit one Text for the whole string (Widths handle spacing)
    // For adjusted show: emit per-character Text inside the loop
    if !is_adjusted {
        emit_text_element(ctx, bytes.to_vec(), font_entity, font_type, None);
    }

    let info = get_font_info(ctx)?;
    let subrs = get_subrs(ctx, &info);

    // Inverse-transform device-space current_point to user space for advancement math
    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);

    let ctm = ctx.gstate.ctm;
    let (paint_type, stroke_width_dev) =
        get_paint_info(ctx, info.font_entity, &info.font_matrix, &ctm);

    let font_entity_for_cache = info.font_entity;

    for &byte in bytes {
        // For adjusted shows: emit per-character Text with exact device position
        if is_adjusted {
            let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
            emit_text_element(
                ctx,
                vec![byte],
                font_entity,
                font_type,
                Some((dev_x, dev_y)),
            );
        }
        // Look up glyph name from encoding
        let glyph_name_obj = ctx.arrays.get_element(info.encoding_entity, byte as u32);
        let glyph_name_id = match glyph_name_obj.value {
            PsValue::Name(id) => id,
            _ => continue,
        };

        // Check glyph cache first
        let cached = ctx
            .glyph_caches
            .get(&font_entity_for_cache)
            .and_then(|gc| gc.by_name.get(&glyph_name_id))
            .cloned();

        let (segments, width_x, width_y) = if let Some(cg) = cached {
            (cg.segments, cg.width_x, cg.width_y)
        } else {
            // Look up charstring (works for both .notdef and regular glyphs)
            let cs_key = DictKey::Name(glyph_name_id);
            let cs_obj = match ctx.dicts.get(info.charstrings_entity, &cs_key) {
                Some(obj) => obj,
                None => continue, // glyph not in font
            };

            let (cs_entity, cs_start, cs_len) = match cs_obj.value {
                PsValue::String { entity, start, len } => (entity, start, len),
                _ => continue,
            };

            let cs_bytes = ctx.strings.get(cs_entity, cs_start, cs_len).to_vec();

            let result = run_type1_charstring(ctx, &info, &subrs, &cs_bytes)
                .map_err(|_| PsError::InvalidFont)?;

            let segments = Arc::new(result.path.segments);
            // Store in cache
            let cache = ctx.glyph_caches.entry(font_entity_for_cache).or_default();
            cache.by_name.insert(
                glyph_name_id,
                CachedGlyph {
                    segments: Arc::clone(&segments),
                    width_x: result.width_x,
                    width_y: result.width_y,
                },
            );
            (segments, result.width_x, result.width_y)
        };

        // Transform glyph path: glyph space → user space (FontMatrix), then → device space (CTM)
        if !segments.is_empty() {
            let user_path = transform_segments(&segments, &info.font_matrix, cur_x, cur_y);
            let device_path = ctm_transform_path(&user_path, &ctm);
            push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
        }

        // Advance currentpoint: use Metrics override if present, else charstring width
        let (wx, wy) = if let Some(metrics_wx) = get_metrics_width(ctx, &info, glyph_name_id, byte)
        {
            // Metrics widths are in character space — transform through FontMatrix
            info.font_matrix.transform_delta(metrics_wx, 0.0)
        } else {
            info.font_matrix.transform_delta(width_x, width_y)
        };
        text_record::record_glyph(
            ctx,
            text_record::Glyph {
                font: info.font_entity,
                glyph_space: info.font_matrix,
                metrics: text_record::GlyphMetrics::FontBBox,
                code: byte as u32,
                text: text_record::GlyphText::Name(glyph_name_id),
                origin: (cur_x, cur_y),
                width: (wx, wy),
                vertical: false,
            },
        );
        cur_x += wx + extra_ax;
        cur_y += wy + extra_ay;

        if byte as i64 == width_char {
            cur_x += cx;
            cur_y += cy;
        }
    }

    // Transform final user-space position through CTM to device-space current_point
    let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
    ctx.gstate.current_point = Some((dev_x, dev_y));
    Ok(())
}

// ---------------------------------------------------------------------------
// Type 2 (CFF) font rendering
// ---------------------------------------------------------------------------

/// Extract Type 2 font info from a font dictionary.
struct Type2Info {
    font_matrix: Matrix,
    encoding_entity: EntityId,
    charstrings_entity: EntityId,
    default_width_x: f64,
    nominal_width_x: f64,
    local_subrs: Vec<Vec<u8>>,
    global_subrs: Vec<Vec<u8>>,
    metrics_entity: Option<EntityId>,
}

/// Extract Type 2 specific font info from a CFF font dictionary.
fn get_type2_info(ctx: &Context, font_entity: EntityId) -> Result<Type2Info, PsError> {
    let font_matrix = read_font_matrix(ctx, font_entity);

    // Encoding array
    let enc_obj = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_encoding))
        .ok_or(PsError::InvalidFont)?;
    let encoding_entity = match enc_obj.value {
        PsValue::Array { entity, .. } => entity,
        _ => return Err(PsError::InvalidFont),
    };

    // CharStrings dict
    let cs_obj = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_char_strings))
        .ok_or(PsError::InvalidFont)?;
    let charstrings_entity = match cs_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::InvalidFont),
    };

    // Private dict → defaultWidthX, nominalWidthX, Subrs
    let private_entity = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_private))
        .and_then(|obj| match obj.value {
            PsValue::Dict(e) => Some(e),
            _ => None,
        });

    let mut default_width_x = 0.0;
    let mut nominal_width_x = 0.0;
    let mut local_subrs = Vec::new();

    if let Some(pe) = private_entity {
        if let Some(obj) = ctx.dicts.get(
            pe,
            &DictKey::Name(
                ctx.names
                    .find(b"defaultWidthX")
                    .unwrap_or(ctx.name_cache.n_len_iv),
            ),
        ) && let Some(v) = obj.as_f64()
        {
            default_width_x = v;
        }
        // Try with interned name
        if let Some(name_id) = ctx.names.find(b"defaultWidthX")
            && let Some(obj) = ctx.dicts.get(pe, &DictKey::Name(name_id))
            && let Some(v) = obj.as_f64()
        {
            default_width_x = v;
        }
        if let Some(name_id) = ctx.names.find(b"nominalWidthX")
            && let Some(obj) = ctx.dicts.get(pe, &DictKey::Name(name_id))
            && let Some(v) = obj.as_f64()
        {
            nominal_width_x = v;
        }

        // Local subrs
        if let Some(obj) = ctx.dicts.get(pe, &DictKey::Name(ctx.name_cache.n_subrs))
            && let PsValue::Array { entity, start, len } = obj.value
        {
            let elems = ctx.arrays.get(entity, start, len);
            local_subrs = elems
                .iter()
                .map(|o| match o.value {
                    PsValue::String { entity, start, len } => {
                        ctx.strings.get(entity, start, len).to_vec()
                    }
                    _ => Vec::new(),
                })
                .collect();
        }
    }

    // Global subrs
    let mut global_subrs = Vec::new();
    if let Some(name_id) = ctx.names.find(b"_cff_global_subrs")
        && let Some(obj) = ctx.dicts.get(font_entity, &DictKey::Name(name_id))
        && let PsValue::Array { entity, start, len } = obj.value
    {
        let elems = ctx.arrays.get(entity, start, len);
        global_subrs = elems
            .iter()
            .map(|o| match o.value {
                PsValue::String { entity, start, len } => {
                    ctx.strings.get(entity, start, len).to_vec()
                }
                _ => Vec::new(),
            })
            .collect();
    }

    // Metrics dict (optional)
    let metrics_entity = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_metrics))
        .and_then(|obj| match obj.value {
            PsValue::Dict(e) => Some(e),
            _ => None,
        });

    Ok(Type2Info {
        font_matrix,
        encoding_entity,
        charstrings_entity,
        default_width_x,
        nominal_width_x,
        local_subrs,
        global_subrs,
        metrics_entity,
    })
}

/// Render show for Type 2 (CFF) fonts.
#[expect(clippy::too_many_arguments)]
fn render_show_type2(
    ctx: &mut Context,
    font_entity: EntityId,
    bytes: &[u8],
    extra_ax: f64,
    extra_ay: f64,
    width_char: i64,
    cx: f64,
    cy: f64,
) -> Result<(), PsError> {
    let is_adjusted = extra_ax != 0.0 || extra_ay != 0.0 || width_char >= 0;

    if !is_adjusted {
        emit_text_element(ctx, bytes.to_vec(), font_entity, 2, None);
    }

    let info = get_type2_info(ctx, font_entity)?;

    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);
    let ctm = ctx.gstate.ctm;
    let (paint_type, stroke_width_dev) = get_paint_info(ctx, font_entity, &info.font_matrix, &ctm);

    for &byte in bytes {
        if is_adjusted {
            let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
            emit_text_element(ctx, vec![byte], font_entity, 2, Some((dev_x, dev_y)));
        }
        // Look up glyph name from encoding
        let glyph_name_obj = ctx.arrays.get_element(info.encoding_entity, byte as u32);
        let glyph_name_id = match glyph_name_obj.value {
            PsValue::Name(id) => id,
            _ => continue,
        };

        // Check glyph cache
        let cached = ctx
            .glyph_caches
            .get(&font_entity)
            .and_then(|gc| gc.by_name.get(&glyph_name_id))
            .cloned();

        let (segments, width_x, width_y) = if let Some(cg) = cached {
            (cg.segments, cg.width_x, cg.width_y)
        } else {
            // Look up charstring
            let cs_key = DictKey::Name(glyph_name_id);
            let cs_obj = match ctx.dicts.get(info.charstrings_entity, &cs_key) {
                Some(obj) => obj,
                None => continue,
            };

            let (cs_entity, cs_start, cs_len) = match cs_obj.value {
                PsValue::String { entity, start, len } => (entity, start, len),
                _ => continue,
            };

            let cs_bytes = ctx.strings.get(cs_entity, cs_start, cs_len).to_vec();

            // Execute Type 2 charstring
            let result = type2_charstring::execute_type2_charstring(
                &cs_bytes,
                &info.local_subrs,
                &info.global_subrs,
                info.default_width_x,
                info.nominal_width_x,
                false,
            )
            .map_err(|_| PsError::InvalidFont)?;

            let segments = Arc::new(result.path.segments);
            let cache = ctx.glyph_caches.entry(font_entity).or_default();
            cache.by_name.insert(
                glyph_name_id,
                CachedGlyph {
                    segments: Arc::clone(&segments),
                    width_x: result.width_x,
                    width_y: result.width_y,
                },
            );
            (segments, result.width_x, result.width_y)
        };

        // Transform glyph path
        if !segments.is_empty() {
            let user_path = transform_segments(&segments, &info.font_matrix, cur_x, cur_y);
            let device_path = ctm_transform_path(&user_path, &ctm);
            push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
        }

        // Advance currentpoint
        let (wx, wy) = if let Some(metrics_entity) = info.metrics_entity {
            if let Some(mw) = get_metrics_width_type2(ctx, metrics_entity, glyph_name_id, byte) {
                info.font_matrix.transform_delta(mw, 0.0)
            } else {
                info.font_matrix.transform_delta(width_x, width_y)
            }
        } else {
            info.font_matrix.transform_delta(width_x, width_y)
        };
        text_record::record_glyph(
            ctx,
            text_record::Glyph {
                font: font_entity,
                glyph_space: info.font_matrix,
                metrics: text_record::GlyphMetrics::FontBBox,
                code: byte as u32,
                text: text_record::GlyphText::Name(glyph_name_id),
                origin: (cur_x, cur_y),
                width: (wx, wy),
                vertical: false,
            },
        );
        cur_x += wx + extra_ax;
        cur_y += wy + extra_ay;

        if byte as i64 == width_char {
            cur_x += cx;
            cur_y += cy;
        }
    }

    let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
    ctx.gstate.current_point = Some((dev_x, dev_y));
    Ok(())
}

/// Measure string width for Type 2 (CFF) fonts.
fn measure_string_width_type2(
    ctx: &mut Context,
    font_entity: EntityId,
    bytes: &[u8],
) -> Result<(f64, f64), PsError> {
    let info = get_type2_info(ctx, font_entity)?;

    let mut total_wx = 0.0;
    let mut total_wy = 0.0;

    for &byte in bytes {
        let glyph_name_obj = ctx.arrays.get_element(info.encoding_entity, byte as u32);
        let glyph_name_id = match glyph_name_obj.value {
            PsValue::Name(id) => id,
            _ => continue,
        };

        // Check glyph cache for width
        let cached_width = ctx
            .glyph_caches
            .get(&font_entity)
            .and_then(|gc| gc.by_name.get(&glyph_name_id))
            .map(|cg| (cg.width_x, cg.width_y));

        let (width_x, width_y) = if let Some(w) = cached_width {
            w
        } else {
            let cs_key = DictKey::Name(glyph_name_id);
            let cs_obj = match ctx.dicts.get(info.charstrings_entity, &cs_key) {
                Some(obj) => obj,
                None => continue,
            };

            let (cs_entity, cs_start, cs_len) = match cs_obj.value {
                PsValue::String { entity, start, len } => (entity, start, len),
                _ => continue,
            };

            let cs_bytes = ctx.strings.get(cs_entity, cs_start, cs_len).to_vec();

            // Execute with width_only=false to cache full path for later use
            let result = type2_charstring::execute_type2_charstring(
                &cs_bytes,
                &info.local_subrs,
                &info.global_subrs,
                info.default_width_x,
                info.nominal_width_x,
                false,
            )
            .map_err(|_| PsError::InvalidFont)?;

            let cache = ctx.glyph_caches.entry(font_entity).or_default();
            cache
                .by_name
                .entry(glyph_name_id)
                .or_insert_with(|| CachedGlyph {
                    segments: Arc::new(result.path.segments),
                    width_x: result.width_x,
                    width_y: result.width_y,
                });
            (result.width_x, result.width_y)
        };

        let (wx, wy) = if let Some(metrics_entity) = info.metrics_entity {
            if let Some(mw) = get_metrics_width_type2(ctx, metrics_entity, glyph_name_id, byte) {
                info.font_matrix.transform_delta(mw, 0.0)
            } else {
                info.font_matrix.transform_delta(width_x, width_y)
            }
        } else {
            info.font_matrix.transform_delta(width_x, width_y)
        };
        total_wx += wx;
        total_wy += wy;
    }

    Ok((total_wx, total_wy))
}

/// Render charpath for Type 2 (CFF) fonts.
fn render_charpath_type2(
    ctx: &mut Context,
    font_entity: EntityId,
    bytes: &[u8],
) -> Result<(), PsError> {
    let info = get_type2_info(ctx, font_entity)?;

    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);
    let ctm = ctx.gstate.ctm;

    for &byte in bytes {
        let glyph_name_obj = ctx.arrays.get_element(info.encoding_entity, byte as u32);
        let glyph_name_id = match glyph_name_obj.value {
            PsValue::Name(id) => id,
            _ => continue,
        };

        // Check glyph cache
        let cached = ctx
            .glyph_caches
            .get(&font_entity)
            .and_then(|gc| gc.by_name.get(&glyph_name_id))
            .cloned();

        let (segments, width_x, width_y) = if let Some(cg) = cached {
            (cg.segments, cg.width_x, cg.width_y)
        } else {
            let cs_key = DictKey::Name(glyph_name_id);
            let cs_obj = match ctx.dicts.get(info.charstrings_entity, &cs_key) {
                Some(obj) => obj,
                None => continue,
            };

            let (cs_entity, cs_start, cs_len) = match cs_obj.value {
                PsValue::String { entity, start, len } => (entity, start, len),
                _ => continue,
            };

            let cs_bytes = ctx.strings.get(cs_entity, cs_start, cs_len).to_vec();

            let result = type2_charstring::execute_type2_charstring(
                &cs_bytes,
                &info.local_subrs,
                &info.global_subrs,
                info.default_width_x,
                info.nominal_width_x,
                false,
            )
            .map_err(|_| PsError::InvalidFont)?;

            let segments = Arc::new(result.path.segments);
            let cache = ctx.glyph_caches.entry(font_entity).or_default();
            cache.by_name.insert(
                glyph_name_id,
                CachedGlyph {
                    segments: Arc::clone(&segments),
                    width_x: result.width_x,
                    width_y: result.width_y,
                },
            );
            (segments, result.width_x, result.width_y)
        };

        // Append device-space glyph path to current path
        if !segments.is_empty() {
            let user_path = transform_segments(&segments, &info.font_matrix, cur_x, cur_y);
            let device_path = ctm_transform_path(&user_path, &ctm);

            let mut segs_iter = device_path.segments.into_iter();
            if let Some(first_seg) = segs_iter.next() {
                if let PathSegment::MoveTo(x, y) = first_seg {
                    crate::path_ops::path_moveto(&mut ctx.gstate.path, x, y);
                } else {
                    ctx.gstate.path.segments.push(first_seg);
                }
                ctx.gstate.path.segments.extend(segs_iter);
            }
        }

        let (wx, wy) = info.font_matrix.transform_delta(width_x, width_y);
        cur_x += wx;
        cur_y += wy;
    }

    let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
    ctx.gstate.current_point = Some((dev_x, dev_y));
    Ok(())
}

/// Look up a Metrics dict width override for Type 2 fonts.
fn get_metrics_width_type2(
    ctx: &Context,
    metrics_entity: EntityId,
    glyph_name_id: stet_core::object::NameId,
    char_code: u8,
) -> Option<f64> {
    let entry = ctx
        .dicts
        .get(metrics_entity, &DictKey::Int(char_code as i64))
        .or_else(|| ctx.dicts.get(metrics_entity, &DictKey::Name(glyph_name_id)));

    let entry = entry?;

    match entry.value {
        PsValue::Int(v) => Some(v as f64),
        PsValue::Real(v) => Some(v),
        PsValue::Array { entity, start, len } => {
            let elems = ctx.arrays.get(entity, start, len);
            if len == 4 {
                elems[2].as_f64()
            } else if len >= 2 {
                elems[0].as_f64()
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Read a FontMatrix from a font dictionary, returning a Matrix.
fn read_font_matrix(ctx: &Context, dict_entity: EntityId) -> Matrix {
    let fm_obj = match ctx
        .dicts
        .get(dict_entity, &DictKey::Name(ctx.name_cache.n_font_matrix))
    {
        Some(obj) => obj,
        None => return Matrix::new(0.001, 0.0, 0.0, 0.001, 0.0, 0.0),
    };
    match fm_obj.value {
        PsValue::Array { entity, start, len } if len >= 6 => {
            let elems = ctx.arrays.get(entity, start, len);
            Matrix::new(
                elems[0].as_f64().unwrap_or(0.001),
                elems[1].as_f64().unwrap_or(0.0),
                elems[2].as_f64().unwrap_or(0.0),
                elems[3].as_f64().unwrap_or(0.001),
                elems[4].as_f64().unwrap_or(0.0),
                elems[5].as_f64().unwrap_or(0.0),
            )
        }
        _ => Matrix::new(0.001, 0.0, 0.0, 0.001, 0.0, 0.0),
    }
}

/// Concatenate the sfnts array from a Type 42 / CIDFont dictionary into raw font data.
fn concatenate_sfnts_array(ctx: &Context, dict_entity: EntityId) -> Option<Vec<u8>> {
    let sfnts_name = ctx.names.find(b"sfnts")?;
    let sfnts_obj = ctx.dicts.get(dict_entity, &DictKey::Name(sfnts_name))?;
    let (arr_entity, arr_start, arr_len) = match sfnts_obj.value {
        PsValue::Array { entity, start, len } => (entity, start, len),
        _ => return None,
    };

    let mut strings: Vec<&[u8]> = Vec::new();
    for i in 0..arr_len {
        let elem = ctx.arrays.get_element(arr_entity, arr_start + i);
        if let PsValue::String { entity, start, len } = elem.value {
            strings.push(ctx.strings.get(entity, start, len));
        }
    }

    if strings.is_empty() {
        return None;
    }
    Some(truetype::concatenate_sfnts(&strings))
}

/// Render show for Type 0 (composite) and Type 42 (TrueType) fonts.
///
/// For Type 0 fonts with CIDFont Type 42 descendants, parses TrueType glyf
/// data from GlyphDirectory, converts quadratic B-splines to cubic Bezier
/// paths, and renders through the existing fill pipeline.
#[expect(clippy::too_many_arguments)]
fn render_show_composite(
    ctx: &mut Context,
    font_entity: EntityId,
    bytes: &[u8],
    extra_ax: f64,
    extra_ay: f64,
    width_char: i64,
    cx: f64,
    cy: f64,
) -> Result<(), PsError> {
    if bytes.is_empty() {
        return Ok(());
    }

    let font_type = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);

    let type0_fm = read_font_matrix(ctx, font_entity);

    // Inverse-transform device-space current_point to user space
    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);
    let ctm = ctx.gstate.ctm;

    if font_type == 0 {
        // For Type 0, CMap-decode bytes to CIDs first for proper Text emission.
        // Text elements are emitted per-character inside the CID loop below.
        // --- Type 0 composite font ---

        // Read WMode from root Type 0 font (default 0 = horizontal)
        let wmode = ctx
            .dicts
            .get(font_entity, &DictKey::Name(ctx.name_cache.n_wmode))
            .and_then(|o| o.as_i32())
            .unwrap_or(0);

        // Each code is drawn by the descendant its mapping names (PLRM
        // 5.10.1, 5.11.4). Inside a `cshow` procedure the code has already
        // been mapped, to a CID of font 0.
        let codes = match ctx.cshow_pending_cid.take() {
            Some(cid) => {
                let code = ctx
                    .cshow_pending_code
                    .take()
                    .unwrap_or_else(|| code_value(bytes));
                vec![ShownCode::cid(code, cid)]
            }
            None => type0_codes(ctx, font_entity, bytes)?,
        };
        let spacing = Spacing {
            ax: extra_ax,
            ay: extra_ay,
            width_char,
            cx,
            cy,
        };
        for run in codes.chunk_by(|a, b| a.target.font == b.target.font) {
            let desc = descendant(ctx, font_entity, run[0].target.font)?;
            match desc {
                Descendant::Cid(cidfont_entity) => show_cid_run(
                    ctx,
                    (font_entity, run[0].target.font),
                    (cidfont_entity, cidfont_entity),
                    wmode,
                    &type0_fm,
                    run,
                    &spacing,
                )?,
                Descendant::Base(base) => show_base_run(ctx, base, &type0_fm, run, &spacing)?,
            }
        }
        return Ok(());
    } else {
        // Type 42 simple TrueType font (non-composite)
        // Emit Text element with raw bytes (single-byte encoding)
        emit_text_element(ctx, bytes.to_vec(), font_entity, font_type, None);

        let font_data = concatenate_sfnts_array(ctx, font_entity);
        let upm = font_data
            .as_ref()
            .map(|fd| truetype::get_units_per_em(fd) as f64)
            .unwrap_or(1000.0);

        let em_scale = Matrix::scale(1.0 / upm, 1.0 / upm);
        let combined_fm = type0_fm.multiply(&em_scale);
        let (paint_type, stroke_width_dev) = get_paint_info(ctx, font_entity, &combined_fm, &ctm);

        // Get GlyphDirectory dict (PScript5.dll stores per-glyph data here
        // instead of in the sfnts glyf table)
        let gd_name = ctx.names.intern(b"GlyphDirectory");
        let glyph_dir_entity = ctx
            .dicts
            .get(font_entity, &DictKey::Name(gd_name))
            .and_then(|obj| match obj.value {
                PsValue::Dict(e) => Some(e),
                _ => None,
            });

        // Get CharStrings dict for glyph name → GID mapping
        let cs_entity = ctx
            .dicts
            .get(font_entity, &DictKey::Name(ctx.name_cache.n_char_strings))
            .and_then(|obj| match obj.value {
                PsValue::Dict(e) => Some(e),
                _ => None,
            });

        // Get Encoding array
        let enc_entity = ctx
            .dicts
            .get(font_entity, &DictKey::Name(ctx.name_cache.n_encoding))
            .and_then(|obj| match obj.value {
                PsValue::Array { entity, .. } => Some(entity),
                _ => None,
            });

        for &byte in bytes {
            // The glyph's width, once found, and its name for its text.
            let mut width = None;
            let mut shown_name = None;

            // Look up glyph name from Encoding, then GID from CharStrings
            if let (Some(enc_ent), Some(cs_ent)) = (enc_entity, cs_entity) {
                let glyph_name_obj = ctx.arrays.get_element(enc_ent, byte as u32);
                if let PsValue::Name(glyph_name_id) = glyph_name_obj.value {
                    shown_name = Some(glyph_name_id);
                    let cs_key = DictKey::Name(glyph_name_id);
                    if let Some(gid_obj) = ctx.dicts.get(cs_ent, &cs_key) {
                        let gid = gid_obj.as_i32().unwrap_or(0) as u16;

                        // Check glyph cache by GID
                        let cached = ctx
                            .glyph_caches
                            .get(&font_entity)
                            .and_then(|gc| gc.by_gid.get(&gid))
                            .cloned();

                        if let Some(cg) = cached {
                            if !cg.segments.is_empty() {
                                let user_path =
                                    transform_segments(&cg.segments, &combined_fm, cur_x, cur_y);
                                let device_path = ctm_transform_path(&user_path, &ctm);
                                push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
                            }
                            width = Some(combined_fm.transform_delta(cg.width_x, 0.0));
                        } else {
                            // Get glyf data: try GlyphDirectory first, then sfnts
                            let glyf_bytes = if let Some(gd_entity) = glyph_dir_entity {
                                ctx.dicts
                                    .get(gd_entity, &DictKey::Int(gid as i64))
                                    .and_then(|obj| match obj.value {
                                        PsValue::String { entity, start, len } => {
                                            Some(ctx.strings.get(entity, start, len).to_vec())
                                        }
                                        _ => None,
                                    })
                            } else {
                                font_data
                                    .as_ref()
                                    .and_then(|fd| truetype::get_glyf_data(fd, gid))
                            };

                            if let Some(ref glyf_bytes) = glyf_bytes
                                && glyf_bytes.len() >= 10
                            {
                                let glyf_path = {
                                    let dicts = &ctx.dicts;
                                    let strings = &ctx.strings;
                                    let gd = glyph_dir_entity;
                                    let fd_ref = font_data.as_deref();
                                    let resolver = |gid: u16| -> Option<Vec<u8>> {
                                        if let Some(gd_entity) = gd {
                                            let key = DictKey::Int(gid as i64);
                                            if let Some(obj) = dicts.get(gd_entity, &key)
                                                && let PsValue::String { entity, start, len } =
                                                    obj.value
                                            {
                                                return Some(
                                                    strings.get(entity, start, len).to_vec(),
                                                );
                                            }
                                        }
                                        fd_ref.and_then(|fd| truetype::get_glyf_data(fd, gid))
                                    };
                                    truetype::parse_glyf_to_path(glyf_bytes, &resolver)
                                };

                                let segments = Arc::new(glyf_path.segments);
                                if !segments.is_empty() {
                                    let user_path =
                                        transform_segments(&segments, &combined_fm, cur_x, cur_y);
                                    let device_path = ctm_transform_path(&user_path, &ctm);
                                    push_glyph_element(
                                        ctx,
                                        device_path,
                                        paint_type,
                                        stroke_width_dev,
                                    );
                                }
                                // Cache with advance width
                                let advance = font_data
                                    .as_ref()
                                    .and_then(|fd| truetype::get_advance_width(fd, gid))
                                    .unwrap_or(500);
                                let cache = ctx.glyph_caches.entry(font_entity).or_default();
                                cache.by_gid.insert(
                                    gid,
                                    CachedGlyph {
                                        segments,
                                        width_x: advance as f64,
                                        width_y: 0.0,
                                    },
                                );
                            }

                            // Advance by actual hmtx width (even if glyf data was
                            // missing or too short — e.g. space has no outlines)
                            let advance = font_data
                                .as_ref()
                                .and_then(|fd| truetype::get_advance_width(fd, gid))
                                .unwrap_or(500);
                            width = Some(combined_fm.transform_delta(advance as f64, 0.0));
                        } // close else (cache miss)
                    }
                }
            }

            let (wx, wy) = match width {
                Some(width) => width,
                // Fallback: advance by default width
                None => (combined_fm.transform_delta(500.0, 0.0).0, 0.0),
            };
            if ctx.text_capture.is_some() {
                text_record::record_glyph(
                    ctx,
                    text_record::Glyph {
                        font: font_entity,
                        glyph_space: combined_fm,
                        metrics: text_record::truetype_metrics(font_data.as_deref()),
                        code: byte as u32,
                        text: match shown_name {
                            Some(id) => text_record::GlyphText::Name(id),
                            None => text_record::GlyphText::None,
                        },
                        origin: (cur_x, cur_y),
                        width: (wx, wy),
                        vertical: false,
                    },
                );
            }
            cur_x += wx + extra_ax;
            cur_y += wy + extra_ay;

            if byte as i64 == width_char {
                cur_x += cx;
                cur_y += cy;
            }
        }
    }

    let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
    ctx.gstate.current_point = Some((dev_x, dev_y));
    Ok(())
}

/// A character code of a CMap-keyed Type 0 font, and what its CMap maps it
/// to.
#[derive(Clone, Copy)]
struct ShownCode {
    /// The code's bytes as a number, big-endian.
    code: u32,
    target: Target,
}

impl ShownCode {
    /// Code `code` mapped to CID `cid` in font 0.
    fn cid(code: u32, cid: i32) -> Self {
        Self {
            code,
            target: Target {
                font: 0,
                selector: Selector::Cid(cid),
            },
        }
    }

    /// The CID a CIDFont shows for the code: CID 0 for a selector that is
    /// not a CID.
    fn cid_selector(&self) -> i32 {
        match self.target.selector {
            Selector::Cid(cid) => cid,
            _ => 0,
        }
    }

    /// The integer `widthshow` compares its `char` with (PLRM, `widthshow`):
    /// for a character code selected in font f, (f · 256) + the code; for a
    /// CID or a glyph name, the whole input code.
    fn widthshow_key(&self) -> i64 {
        match self.target.selector {
            Selector::Code(c) => (self.target.font as i64) * 256 + (c & 0xff) as i64,
            _ => self.code as i64,
        }
    }
}

/// A byte string's value, big-endian.
fn code_value(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |a, &b| (a << 8) | b as u32)
}

/// The codes of `bytes` in Type 0 font `font_entity`, with their targets:
/// through its CMap (FMapType 9), or through the mapping its `FMapType`
/// names.
fn type0_codes(
    ctx: &mut Context,
    font_entity: EntityId,
    bytes: &[u8],
) -> Result<Vec<ShownCode>, PsError> {
    if let Some((codes, _)) = decode_cmap_codes(ctx, font_entity, bytes) {
        return Ok(codes
            .iter()
            .map(|c| ShownCode {
                code: code_value(&bytes[c.start..c.start + c.len]),
                target: c.target,
            })
            .collect());
    }
    if has_cmap(ctx, font_entity) {
        // A CMap with no codespace: each byte a CID of font 0.
        return Ok(bytes
            .iter()
            .map(|&b| ShownCode::cid(b as u32, b as i32))
            .collect());
    }
    fmap_codes(ctx, font_entity, bytes)
}

/// A Type 0 font's descendant: a CIDFont, which takes CIDs, or a base font,
/// which takes character codes and glyph names.
enum Descendant {
    Cid(EntityId),
    Base(PsObject),
}

/// Whether Type 0 font `font_entity` is CMap-keyed (FMapType 9).
fn has_cmap(ctx: &Context, font_entity: EntityId) -> bool {
    ctx.names
        .find(b"CMap")
        .and_then(|id| ctx.dicts.get(font_entity, &DictKey::Name(id)))
        .is_some()
}

/// The first descendant of Type 0 font `font_entity`, whatever its type.
fn first_descendant(ctx: &mut Context, font_entity: EntityId) -> Result<EntityId, PsError> {
    let fdep_name = ctx.names.intern(b"FDepVector");
    match ctx
        .dicts
        .get(font_entity, &DictKey::Name(fdep_name))
        .map(|o| o.value)
    {
        Some(PsValue::Array { entity, start, .. }) => {
            match ctx.arrays.get_element(entity, start).value {
                PsValue::Dict(e) => Ok(e),
                _ => Err(PsError::InvalidFont),
            }
        }
        _ => Err(PsError::InvalidFont),
    }
}

/// Descendant `font_num` of Type 0 font `font_entity`: the font number
/// indexes the font's `Encoding`, and the integer there its `FDepVector`
/// (PLRM 5.10.1). A font number past the end of `Encoding` is a
/// `rangecheck`, as in Ghostscript.
fn descendant(
    ctx: &mut Context,
    font_entity: EntityId,
    font_num: usize,
) -> Result<Descendant, PsError> {
    let font_num = match ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_encoding))
        .map(|o| o.value)
    {
        Some(PsValue::Array { entity, start, len }) => {
            if font_num >= len as usize {
                return Err(PsError::RangeCheck);
            }
            let index = ctx.arrays.get_element(entity, start + font_num as u32);
            usize::try_from(index.as_i32().ok_or(PsError::InvalidFont)?)
                .map_err(|_| PsError::RangeCheck)?
        }
        _ => font_num,
    };
    let fdep_name = ctx.names.intern(b"FDepVector");
    let (entity, start, len) = match ctx
        .dicts
        .get(font_entity, &DictKey::Name(fdep_name))
        .map(|o| o.value)
    {
        Some(PsValue::Array { entity, start, len }) => (entity, start, len),
        _ => return Err(PsError::InvalidFont),
    };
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
    } else {
        Descendant::Base(font)
    })
}

/// Run `f` with base font `desc` as the current font, in its glyph space
/// as the Type 0 font places it: the Type 0 `FontMatrix` (`type0_fm`)
/// joins the CTM, so the descendant's glyphs map through its own matrix,
/// then the Type 0 font's, then the CTM (PLRM 5.10). The current point is
/// in device space, so it carries through. Both are put back, on an error
/// too.
fn in_descendant<R>(
    ctx: &mut Context,
    desc: PsObject,
    type0_fm: &Matrix,
    f: impl FnOnce(&mut Context) -> Result<R, PsError>,
) -> Result<R, PsError> {
    let saved_font = ctx.gstate.current_font.replace(desc);
    let saved_ctm = ctx.gstate.ctm;
    ctx.gstate.ctm = saved_ctm.multiply(type0_fm);
    let result = f(ctx);
    ctx.gstate.current_font = saved_font;
    ctx.gstate.ctm = saved_ctm;
    result
}

/// Run `f`, a descendant showing the glyphs of `codes`, with the codes
/// queued for the text it records ([`Context::composite_codes`]), and
/// nothing left queued after it, whether or not it succeeded. Inside a
/// composite descendant the outermost font's codes are queued already, and
/// stay: they are the codes the shown string spells.
fn with_composite_codes<R>(
    ctx: &mut Context,
    codes: &[ShownCode],
    f: impl FnOnce(&mut Context) -> R,
) -> R {
    let queue = ctx.text_capture.is_some() && ctx.composite_codes.is_empty();
    if queue {
        ctx.composite_codes.extend(codes.iter().map(|c| c.code));
    }
    let result = f(ctx);
    if queue {
        ctx.composite_codes.clear();
    }
    result
}

/// What a base font shows for a CMap's selector.
#[derive(Clone, Copy)]
enum BaseGlyph {
    /// The glyph of a character code, through the font's `Encoding`.
    Code(u8),
    /// A glyph by name, as `glyphshow` shows it: one no code of the
    /// `Encoding` names.
    Name(stet_core::object::NameId),
    /// A Type 3 font's glyph for character `code`, the last byte of the
    /// code that selected CID `cid` in it: a CIDFont shown in its
    /// procedure shows the CID (PLRM 5.11.4).
    Cid { code: u8, cid: i32 },
}

/// The glyph base font `font` shows for code `c`. A code is its last byte,
/// and a name the `Encoding` holds its code there; a CID in a Type 3 font
/// is the shown code's last byte, with the CID pending for a CIDFont its
/// procedure shows (PLRM 5.11.4; Ghostscript does the same). A name the
/// font has no glyph for, any other CID and an unmapped code are
/// `.notdef` (Ghostscript: a CID or a missing name in Helvetica has
/// `.notdef`'s width, and `<0142>` shows `B`).
fn base_glyph(ctx: &Context, font: EntityId, c: &ShownCode) -> BaseGlyph {
    let notdef = ctx.name_cache.n_notdef;
    let name = match c.target.selector {
        Selector::Code(c) => return BaseGlyph::Code(c as u8),
        Selector::Cid(cid) if font_type_of(ctx, font) == 3 => {
            return BaseGlyph::Cid {
                code: (c.code & 0xff) as u8,
                cid,
            };
        }
        Selector::Name(name) if font_has_glyph(ctx, font, name) => name,
        _ => notdef,
    };
    match encoding_code_for_name(ctx, font, name) {
        Some(code) => BaseGlyph::Code(code),
        None => BaseGlyph::Name(name),
    }
}

/// The `FontType` of `font`, 1 if it has none.
fn font_type_of(ctx: &Context, font: EntityId) -> i32 {
    ctx.dicts
        .get(font, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|o| o.as_i32())
        .unwrap_or(1)
}

/// Run `f` with CID `cid`, selected with code `code`, pending
/// ([`Context::cshow_pending_cid`]), and what was pending before after it.
fn with_pending_cid<R>(
    ctx: &mut Context,
    cid: i32,
    code: u32,
    f: impl FnOnce(&mut Context) -> R,
) -> R {
    let saved_cid = ctx.cshow_pending_cid.replace(cid);
    let saved_code = ctx.cshow_pending_code.replace(code);
    let result = f(ctx);
    ctx.cshow_pending_cid = saved_cid;
    ctx.cshow_pending_code = saved_code;
    result
}

/// Run `f`, which shows a string of the current font, with the current
/// font as the root font when it is a Type 0 font (`composite`) and no
/// enclosing show set one: a descendant's procedure, and a `cshow`
/// procedure, then get it from `rootfont` (PLRM, `rootfont`).
fn as_root<R>(ctx: &mut Context, composite: bool, f: impl FnOnce(&mut Context) -> R) -> R {
    let saved = ctx.gstate.root_font;
    if composite && saved.is_none() {
        ctx.gstate.root_font = ctx.gstate.current_font;
    }
    let result = f(ctx);
    ctx.gstate.root_font = saved;
    result
}

/// Whether base font `font` has a glyph named `name`: a `CharStrings`
/// entry, or for a Type 3 font, whatever its procedure makes of it.
fn font_has_glyph(ctx: &Context, font: EntityId, name: stet_core::object::NameId) -> bool {
    match ctx
        .dicts
        .get(font, &DictKey::Name(ctx.name_cache.n_char_strings))
        .map(|o| o.value)
    {
        Some(PsValue::Dict(cs)) => ctx.dicts.get(cs, &DictKey::Name(name)).is_some(),
        _ => {
            ctx.dicts
                .get(font, &DictKey::Name(ctx.name_cache.n_font_type))
                .and_then(|o| o.as_i32())
                == Some(3)
        }
    }
}

/// The spacing a show operator adds, in user space: (`ax`, `ay`) after every
/// glyph (`ashow`), and (`cx`, `cy`) after each whose code is `width_char`
/// (`widthshow`; -1 for none).
struct Spacing {
    ax: f64,
    ay: f64,
    width_char: i64,
    cx: f64,
    cy: f64,
}

/// Move the current point by user-space (`dx`, `dy`).
fn shift_current_point(ctx: &mut Context, dx: f64, dy: f64) {
    if let Some((x, y)) = ctx.gstate.current_point {
        let (ddx, ddy) = ctx.gstate.ctm.transform_delta(dx, dy);
        ctx.gstate.current_point = Some((x + ddx, y + ddy));
    }
}

/// Show `codes`, all mapped to CIDFont `cidfont_entity`, descendant
/// `font_num` of Type 0 font `font_entity`, from the current point. Its
/// text names `text_cidfont`: the descendant itself, where
/// `cidfont_entity` may be a scaled copy of it (inside `cshow`).
fn show_cid_run(
    ctx: &mut Context,
    (font_entity, font_num): (EntityId, usize),
    (cidfont_entity, text_cidfont): (EntityId, EntityId),
    wmode: i32,
    type0_fm: &Matrix,
    codes: &[ShownCode],
    spacing: &Spacing,
) -> Result<(), PsError> {
    if is_proc_cidfont(ctx, cidfont_entity) {
        return show_proc_cid_run(
            ctx,
            (font_entity, cidfont_entity, text_cidfont),
            wmode,
            type0_fm,
            codes,
            spacing,
        );
    }
    let text_font = cid_text_font(ctx, font_entity, font_num, text_cidfont)?;
    let cidfont_fm = read_font_matrix(ctx, cidfont_entity);
    let cids: Vec<i32> = codes.iter().map(ShownCode::cid_selector).collect();
    let recording = CidRecording {
        codes: codes.iter().map(|c| c.code).collect(),
        text: if ctx.text_capture.is_some() {
            text_record::cid_text_source(ctx, font_entity, cidfont_entity)
        } else {
            Default::default()
        },
    };
    let cid_metrics = CidMetrics::of(ctx, cidfont_entity, wmode);
    let ctm = ctx.gstate.ctm;
    let text_start = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(text_start.0, text_start.1);
    let mut placed: Vec<PlacedGlyph> = Vec::with_capacity(cids.len());

    // Detect CIDFont type: sfnts → TrueType, CharStrings → CFF
    let has_sfnts = ctx
        .names
        .find(b"sfnts")
        .and_then(|id| ctx.dicts.get(cidfont_entity, &DictKey::Name(id)))
        .is_some();
    let Spacing {
        ax,
        ay,
        width_char,
        cx,
        cy,
    } = *spacing;
    let rendered = if has_sfnts {
        render_composite_truetype_cids(
            ctx,
            cidfont_entity,
            type0_fm,
            &cidfont_fm,
            &cids,
            &recording,
            &mut placed,
            &mut cur_x,
            &mut cur_y,
            ax,
            ay,
            width_char,
            cx,
            cy,
            &ctm,
            &cid_metrics,
        )
    } else {
        render_composite_cff_cids(
            ctx,
            cidfont_entity,
            type0_fm,
            &cidfont_fm,
            &cids,
            &recording,
            &mut placed,
            &mut cur_x,
            &mut cur_y,
            ax,
            ay,
            width_char,
            cx,
            cy,
            &ctm,
            &cid_metrics,
        )
    };
    // The Text elements go in even when a glyph failed, for the glyphs
    // drawn before it.
    let adjusted = ax != 0.0 || ay != 0.0 || width_char >= 0;
    emit_cid_show_text(ctx, text_font, &cids, text_start, &placed, adjusted);
    rendered?;
    ctx.gstate.current_point = Some(ctm.transform_point(cur_x, cur_y));
    Ok(())
}

/// Whether CIDFont `cidfont` is a Type 1 CIDFont, whose `BuildGlyph`
/// builds its glyphs (PLRM 5.11.3).
fn is_proc_cidfont(ctx: &Context, cidfont: EntityId) -> bool {
    ctx.names
        .find(b"CIDFontType")
        .and_then(|id| ctx.dicts.get(cidfont, &DictKey::Name(id)))
        .and_then(|o| o.as_i32())
        == Some(1)
}

/// Show `codes`, CIDs of Type 1 CIDFont `cidfont` (whose character
/// collection, or `text_cidfont`'s, gives their text), a descendant of
/// Type 0 font `root` whose `FontMatrix` is `type0_fm`. Each glyph is
/// built by the CIDFont's `BuildGlyph`, given the CID ([`show_proc_glyphs`]),
/// in the CIDFont's glyph space as the Type 0 font places it
/// ([`in_descendant`]). The spacing is user space, which the descendant
/// sees through `type0_fm`, so `ax` and `ay` go in through its inverse;
/// `widthshow` compares each glyph's code, so under it each glyph is shown
/// alone.
fn show_proc_cid_run(
    ctx: &mut Context,
    (root, cidfont, text_cidfont): (EntityId, EntityId, EntityId),
    wmode: i32,
    type0_fm: &Matrix,
    codes: &[ShownCode],
    spacing: &Spacing,
) -> Result<(), PsError> {
    let cid_text = if ctx.text_capture.is_some() {
        text_record::cid_text_source(ctx, root, text_cidfont)
    } else {
        Default::default()
    };
    let inverse = type0_fm.invert().ok_or(PsError::UndefinedResult)?;
    let (ax, ay) = inverse.transform_delta(spacing.ax, spacing.ay);
    let inner = Spacing {
        ax,
        ay,
        ..NO_SPACING
    };
    let per_glyph = spacing.width_char >= 0;
    let runs: Vec<&[ShownCode]> = if per_glyph {
        codes.chunks(1).collect()
    } else {
        vec![codes]
    };
    for run in runs {
        let glyphs: Vec<ProcGlyph> = run
            .iter()
            .map(|c| ProcGlyph::Cid(c.cid_selector()))
            .collect();
        with_composite_codes(ctx, run, |ctx| {
            in_descendant(ctx, PsObject::dict(cidfont), type0_fm, |ctx| {
                show_proc_glyphs(ctx, &glyphs, &inner, false, wmode == 1, cid_text)
            })
        })?;
        if per_glyph && run[0].widthshow_key() == spacing.width_char {
            shift_current_point(ctx, spacing.cx, spacing.cy);
        }
    }
    Ok(())
}

/// Show `codes`, all mapped to base font `desc`, a descendant of a Type 0
/// font whose `FontMatrix` is `type0_fm`, from the current point, through
/// the base font's own show (see [`in_descendant`]): each run of codes in
/// one show, so it is one Text element. The spacing is user space, which
/// the descendant's show sees through `type0_fm`, so `ax` and `ay` go in
/// through its inverse. `widthshow` compares with each code's own key, so
/// under it each glyph is shown alone and adjusted here.
fn show_base_run(
    ctx: &mut Context,
    desc: PsObject,
    type0_fm: &Matrix,
    codes: &[ShownCode],
    spacing: &Spacing,
) -> Result<(), PsError> {
    let PsValue::Dict(desc_entity) = desc.value else {
        return Err(PsError::InvalidFont);
    };
    let inverse = type0_fm.invert().ok_or(PsError::UndefinedResult)?;
    let (ax, ay) = inverse.transform_delta(spacing.ax, spacing.ay);
    let glyphs: Vec<BaseGlyph> = codes
        .iter()
        .map(|c| base_glyph(ctx, desc_entity, c))
        .collect();
    let mut k = 0;
    while k < glyphs.len() {
        let mut end = k + 1;
        match glyphs[k] {
            BaseGlyph::Code(_) => {
                if spacing.width_char < 0 {
                    while end < glyphs.len() && matches!(glyphs[end], BaseGlyph::Code(_)) {
                        end += 1;
                    }
                }
                let run: Vec<u8> = glyphs[k..end]
                    .iter()
                    .filter_map(|g| match g {
                        BaseGlyph::Code(c) => Some(*c),
                        _ => None,
                    })
                    .collect();
                with_composite_codes(ctx, &codes[k..end], |ctx| {
                    in_descendant(ctx, desc, type0_fm, |ctx| {
                        render_show(ctx, &run, ax, ay, -1, 0.0, 0.0)
                    })
                })?;
            }
            BaseGlyph::Name(name) => {
                with_composite_codes(ctx, &codes[k..end], |ctx| {
                    in_descendant(ctx, desc, type0_fm, |ctx| {
                        render_glyphshow(ctx, desc_entity, name)
                    })
                })?;
                shift_current_point(ctx, spacing.ax, spacing.ay);
            }
            BaseGlyph::Cid { code, cid } => {
                with_composite_codes(ctx, &codes[k..end], |ctx| {
                    in_descendant(ctx, desc, type0_fm, |ctx| {
                        with_pending_cid(ctx, cid, codes[k].code, |ctx| {
                            render_show(ctx, &[code], ax, ay, -1, 0.0, 0.0)
                        })
                    })
                })?;
            }
        }
        if spacing.width_char >= 0 && codes[k].widthshow_key() == spacing.width_char {
            shift_current_point(ctx, spacing.cx, spacing.cy);
        }
        k = end;
    }
    Ok(())
}

/// A glyph a CID show set, for its Text element.
struct PlacedGlyph {
    /// The current point it was shown at, in device space.
    origin: (f64, f64),
    /// Whether a PDF font advances past it as the interpreter did.
    pdf_advances: bool,
}

/// Emit the Text elements for the CIDs `cids` of a show with Type 0 font
/// `font` that began at device point `start` and set `placed`: one for the
/// whole string when a PDF font would advance through it as the
/// interpreter did, else one per glyph at its own origin. A PDF font
/// advances each glyph by its width alone, so a show that adds spacing
/// (`adjusted`: ashow, widthshow) places each glyph itself, as does one
/// with a glyph a PDF font in its writing mode cannot advance across.
fn emit_cid_show_text(
    ctx: &mut Context,
    (font, fm): (EntityId, Option<Matrix>),
    cids: &[i32],
    start: (f64, f64),
    placed: &[PlacedGlyph],
    adjusted: bool,
) {
    let cid_bytes = |cid: i32| [(cid >> 8) as u8, cid as u8];
    if !adjusted && placed.len() == cids.len() && placed.iter().all(|g| g.pdf_advances) {
        let text = cids.iter().flat_map(|&cid| cid_bytes(cid)).collect();
        emit_text_element_with_fm(ctx, text, font, 0, Some(start), fm);
    } else {
        for (&cid, glyph) in cids.iter().zip(placed) {
            let text = cid_bytes(cid).to_vec();
            emit_text_element_with_fm(ctx, text, font, 0, Some(glyph.origin), fm);
        }
    }
}

/// The font the Text elements of CIDs from descendant `font_num`
/// (`cidfont`) of CMap-keyed Type 0 font `root` name, and the `FontMatrix`
/// to give them in place of its own. A device takes a Type 0 font's glyphs
/// from its first descendant, so text from any other names that CIDFont
/// composed with an Identity CMap in the root's writing mode
/// (`.cidtextfont`), made once and kept in [`Context::cid_text_fonts`],
/// with the root's matrix.
fn cid_text_font(
    ctx: &mut Context,
    root: EntityId,
    font_num: usize,
    cidfont: EntityId,
) -> Result<(EntityId, Option<Matrix>), PsError> {
    if font_num == 0 {
        return Ok((root, None));
    }
    let fm = Some(read_font_matrix(ctx, root));
    if let Some(PsValue::Dict(font)) = ctx.cid_text_fonts.get(&(root, font_num)).map(|f| f.value) {
        return Ok((font, fm));
    }
    let proc = ctx
        .dicts
        .get(
            ctx.systemdict,
            &DictKey::Name(ctx.names.intern(b".cidtextfont")),
        )
        .ok_or(PsError::InvalidFont)?;
    let depth = ctx.o_stack.len();
    ctx.o_stack.push(PsObject::dict(cidfont))?;
    ctx.o_stack.push(PsObject::int(font_wmode(ctx, root)))?;
    ctx.exec_sync(proc)?;
    if ctx.o_stack.len() != depth + 1 {
        return Err(PsError::InvalidFont);
    }
    let font = ctx.o_stack.pop()?;
    let PsValue::Dict(entity) = font.value else {
        return Err(PsError::InvalidFont);
    };
    ctx.cid_text_fonts.insert((root, font_num), font);
    Ok((entity, fm))
}

/// Render CIDs using TrueType (sfnts) data from a CIDFont descriptor.
///
/// Each glyph set is added to `placed`, for the caller's Text elements.
#[expect(clippy::too_many_arguments)]
fn render_composite_truetype_cids(
    ctx: &mut Context,
    cidfont_entity: EntityId,
    type0_fm: &Matrix,
    cidfont_fm: &Matrix,
    cids: &[i32],
    recording: &CidRecording,
    placed: &mut Vec<PlacedGlyph>,
    cur_x: &mut f64,
    cur_y: &mut f64,
    extra_ax: f64,
    extra_ay: f64,
    width_char: i64,
    cx: f64,
    cy: f64,
    ctm: &Matrix,
    cid_metrics: &CidMetrics,
) -> Result<(), PsError> {
    let tt = TrueTypeCid::of(ctx, cidfont_entity);
    let font_data = tt.font_data.as_deref();
    let upm = tt.upm;

    let em_scale = Matrix::scale(1.0 / upm, 1.0 / upm);
    let combined_fm = type0_fm.multiply(cidfont_fm).multiply(&em_scale);
    let (paint_type, stroke_width_dev) = get_paint_info(ctx, cidfont_entity, &combined_fm, ctm);
    // A vertical glyph's box spans half the em either side of its origin.
    let metrics = |vertical: bool| {
        if vertical {
            text_record::GlyphMetrics::Given {
                ascent: upm / 2.0,
                descent: -upm / 2.0,
            }
        } else {
            text_record::truetype_metrics(font_data)
        }
    };

    for (i, &cid) in cids.iter().enumerate() {
        let glyph = tt.glyph(ctx, cidfont_entity, cid);
        let place = cid_metrics.place(ctx, cid, (glyph.width_x, 0.0), &glyph.segments, upm)?;
        placed.push(PlacedGlyph {
            origin: ctm.transform_point(*cur_x, *cur_y),
            pdf_advances: cid_metrics.pdf_advances(&place),
        });
        if !glyph.segments.is_empty() {
            let (gx, gy) = place.origin(&combined_fm, (*cur_x, *cur_y));
            let user_path = transform_segments(&glyph.segments, &combined_fm, gx, gy);
            let device_path = ctm_transform_path(&user_path, ctm);
            push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
        }

        let (wx, wy) = place.advance(&combined_fm);
        record_cid_glyph(
            ctx,
            cidfont_entity,
            &combined_fm,
            metrics(place.vertical),
            recording,
            (i, cid),
            (*cur_x, *cur_y),
            (wx, wy),
            place.vertical,
        );
        *cur_x += wx + extra_ax;
        *cur_y += wy + extra_ay;

        // PLRM, `widthshow`: a CID's adjustment goes by the whole input code.
        if recording.codes.get(i).map_or(cid as i64, |&c| c as i64) == width_char {
            *cur_x += cx;
            *cur_y += cy;
        }
    }
    Ok(())
}

/// The character codes and text source a CID loop needs to record its
/// glyphs' text, and to adjust them for `widthshow`.
#[derive(Default)]
struct CidRecording {
    /// The code each CID was shown with, in order: empty where neither
    /// needs them.
    codes: Vec<u32>,
    text: text_record::CidText,
}

/// Record the `index`th glyph of a CID loop, CID `cid`.
#[expect(clippy::too_many_arguments)]
fn record_cid_glyph(
    ctx: &mut Context,
    cidfont_entity: EntityId,
    glyph_space: &Matrix,
    metrics: text_record::GlyphMetrics,
    recording: &CidRecording,
    (index, cid): (usize, i32),
    origin: (f64, f64),
    width: (f64, f64),
    vertical: bool,
) {
    if ctx.text_capture.is_none() {
        return;
    }
    text_record::record_glyph(
        ctx,
        text_record::Glyph {
            font: cidfont_entity,
            glyph_space: *glyph_space,
            metrics,
            code: recording.codes.get(index).copied().unwrap_or(cid as u32),
            text: text_record::GlyphText::Cid {
                cid,
                source: recording.text,
            },
            origin,
            width,
            vertical,
        },
    );
}

/// A CIDFont's metric overrides (PLRM 5.9.2), which give its glyphs their
/// writing-mode-1 metrics: `Metrics2`, an entry `[w1x w1y vx vy]` per CID,
/// and `CDevProc`, a procedure that may change any glyph's metrics in
/// either writing mode.
///
/// A glyph with neither has only its mode-0 metrics, and "if a font
/// contains only one set of metrics, the WMode parameter is ignored" (PLRM
/// 5.4): it is drawn from the current point and advances by its width in
/// writing mode 1 too. Ghostscript does the same. Adobe's CJK CIDFonts
/// carry a `CDevProc` for their vertical metrics; PDF's `/DW2` is not a
/// PostScript key.
struct CidMetrics {
    cidfont: EntityId,
    wmode: i32,
    metrics2: Option<EntityId>,
    cdevproc: Option<PsObject>,
}

/// Where a CIDFont glyph is drawn, relative to the current point, and how
/// far it moves the current point, in stet's glyph units.
#[derive(Debug, Clone, Copy)]
struct Placement {
    /// Origin 0 from the current point: −v when set vertically, else zero.
    offset: (f64, f64),
    /// w1 when set vertically, else w0.
    advance: (f64, f64),
    /// Whether the glyph is set vertically: writing mode 1, and the glyph
    /// has mode-1 metrics.
    vertical: bool,
}

impl Placement {
    /// Where to draw the outline of a glyph whose current point is
    /// `current`, with `glyph_space` mapping glyph units to user space.
    fn origin(&self, glyph_space: &Matrix, current: (f64, f64)) -> (f64, f64) {
        let (dx, dy) = glyph_space.transform_delta(self.offset.0, self.offset.1);
        (current.0 + dx, current.1 + dy)
    }

    /// The advance in user space.
    fn advance(&self, glyph_space: &Matrix) -> (f64, f64) {
        glyph_space.transform_delta(self.advance.0, self.advance.1)
    }
}

impl CidMetrics {
    /// `cidfont`'s overrides, shown in writing mode `wmode`.
    fn of(ctx: &Context, cidfont: EntityId, wmode: i32) -> Self {
        let get = |key: &[u8]| {
            ctx.names
                .find(key)
                .and_then(|id| ctx.dicts.get(cidfont, &DictKey::Name(id)))
        };
        Self {
            cidfont,
            wmode,
            metrics2: get(b"Metrics2").and_then(|o| match o.value {
                PsValue::Dict(d) => Some(d),
                _ => None,
            }),
            cdevproc: get(b"CDevProc"),
        }
    }

    /// Whether glyphs of the font can be set vertically.
    fn has_vertical(&self) -> bool {
        self.metrics2.is_some() || self.cdevproc.is_some()
    }

    /// Whether a PDF font advances past a glyph placed `place` as the
    /// interpreter did. PDF output writes a font vertical when it is shown
    /// in writing mode 1 and has mode-1 metrics; a vertical PDF font
    /// advances only down the column, so a glyph set with its mode-0
    /// metrics (`Metrics2` lacks it and there is no `CDevProc`), or whose
    /// w1 has an x part, is not advanced past as shown.
    fn pdf_advances(&self, place: &Placement) -> bool {
        if self.wmode != 1 || !self.has_vertical() {
            return true;
        }
        place.vertical && place.advance.0 == 0.0
    }

    /// The placement of `cid`, whose native width is `w0` and outline
    /// `outline`, in glyph units `units` times the font's glyph space — a
    /// TrueType CIDFont's units per em, since stet keeps its glyphs in font
    /// units while its glyph space is the em; 1 otherwise.
    ///
    /// Records the metrics in [`Context::cid_glyph_metrics`] when the font
    /// has overrides.
    fn place(
        &self,
        ctx: &mut Context,
        cid: i32,
        w0: (f64, f64),
        outline: &[PathSegment],
        units: f64,
    ) -> Result<Placement, PsError> {
        if !self.has_vertical() {
            return Ok(Placement {
                offset: (0.0, 0.0),
                advance: w0,
                vertical: false,
            });
        }
        let w0 = [w0.0 / units, w0.1 / units];
        let metrics2 = match self.metrics2 {
            Some(dict) => metrics2_entry(ctx, dict, cid)?,
            None => None,
        };
        let metrics = match self.cdevproc {
            Some(proc) => {
                // `setcachedevice2`'s operands: without a Metrics2 entry,
                // w1 is w0 and v is zero (Ghostscript's `zchar_set_cache`).
                let [llx, lly, urx, ury] = outline_bbox(outline).map(|v| v / units);
                let (w1, v) = metrics2.unwrap_or((w0, [0.0, 0.0]));
                let r = call_cdevproc(
                    ctx,
                    proc,
                    [w0[0], w0[1], llx, lly, urx, ury, w1[0], w1[1], v[0], v[1]],
                    cid,
                )?;
                CidGlyphMetrics {
                    w0: [r[0], r[1]],
                    vertical: Some(([r[6], r[7]], [r[8], r[9]])),
                }
            }
            None => CidGlyphMetrics {
                w0,
                vertical: metrics2,
            },
        };
        if let Ok(cid) = u32::try_from(cid) {
            ctx.cid_glyph_metrics.insert((self.cidfont, cid), metrics);
        }
        let scale = |[x, y]: [f64; 2]| (x * units, y * units);
        Ok(match metrics.vertical {
            Some((w1, v)) if self.wmode == 1 => Placement {
                offset: scale([-v[0], -v[1]]),
                advance: scale(w1),
                vertical: true,
            },
            _ => Placement {
                offset: (0.0, 0.0),
                advance: scale(metrics.w0),
                vertical: false,
            },
        })
    }
}

/// A glyph's writing-mode-1 width w1 and its vector v from origin 0 to
/// origin 1 (PLRM 5.4), in glyph space.
type WritingMode1 = ([f64; 2], [f64; 2]);

/// `cid`'s entry in a `Metrics2` dictionary: w1 and v. The PLRM requires
/// "an array of four numbers".
fn metrics2_entry(
    ctx: &Context,
    metrics2: EntityId,
    cid: i32,
) -> Result<Option<WritingMode1>, PsError> {
    let Some(entry) = ctx.dicts.get(metrics2, &DictKey::Int(i64::from(cid))) else {
        return Ok(None);
    };
    let PsValue::Array { entity, start, len } = entry.value else {
        return Err(PsError::TypeCheck);
    };
    if len != 4 {
        return Err(PsError::RangeCheck);
    }
    let mut m = [0.0; 4];
    for (i, slot) in m.iter_mut().enumerate() {
        *slot = ctx
            .arrays
            .get_element(entity, start + i as u32)
            .as_f64()
            .ok_or(PsError::TypeCheck)?;
    }
    Ok(Some(([m[0], m[1]], [m[2], m[3]])))
}

/// Run a `CDevProc` on the ten `setcachedevice2` operands of glyph `cid`,
/// returning the ten it leaves (PLRM 5.9.2).
fn call_cdevproc(
    ctx: &mut Context,
    proc: PsObject,
    operands: [f64; 10],
    cid: i32,
) -> Result<[f64; 10], PsError> {
    if !(matches!(
        proc.value,
        PsValue::Array { .. } | PsValue::PackedArray { .. }
    ) && proc.flags.is_executable())
    {
        return Err(PsError::TypeCheck);
    }
    for v in operands {
        ctx.o_stack.push(PsObject::real(v))?;
    }
    ctx.o_stack.push(PsObject::int(cid))?;
    ctx.exec_sync(proc)?;
    if ctx.o_stack.len() < 10 {
        return Err(PsError::StackUnderflow);
    }
    let mut out = [0.0; 10];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = ctx
            .o_stack
            .peek(9 - i)?
            .as_f64()
            .ok_or(PsError::TypeCheck)?;
    }
    for _ in 0..10 {
        ctx.o_stack.pop()?;
    }
    Ok(out)
}

/// The bounding box of an outline's points, zero for an empty one.
fn outline_bbox(outline: &[PathSegment]) -> [f64; 4] {
    let mut b = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    let mut add = |x: f64, y: f64| b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
    for seg in outline {
        match *seg {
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
    if b[0] > b[2] { [0.0; 4] } else { b }
}

/// Read the `WMode` of a (root) font; 0 when absent.
fn font_wmode(ctx: &Context, font_entity: EntityId) -> i32 {
    ctx.dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_wmode))
        .and_then(|o| o.as_i32())
        .unwrap_or(0)
}

/// A Type 2 (TrueType) CIDFont's glyphs: outlines from `GlyphDirectory`
/// or the `sfnts` `glyf` table, advances from `hmtx`, both reached through
/// the font's `CIDMap` — `GlyphDirectory` "works exactly the same in a
/// Type 2 CIDFont as it does in a Type 42 font, except that the glyph index
/// used to access GlyphDirectory is obtained from the CIDMap table" (PLRM
/// Table 5.17). Outlines and advances are in font units.
struct TrueTypeCid {
    font_data: Option<Vec<u8>>,
    glyph_dir: Option<EntityId>,
    cid_map: crate::cid_ops::CidToGid,
    /// The font's units per em.
    upm: f64,
}

impl TrueTypeCid {
    /// Resolve the font's glyph data once per show operation.
    fn of(ctx: &Context, cidfont: EntityId) -> Self {
        let font_data = concatenate_sfnts_array(ctx, cidfont);
        let upm = font_data
            .as_ref()
            .map(|fd| truetype::get_units_per_em(fd) as f64)
            .unwrap_or(1000.0);
        let glyph_dir = ctx
            .names
            .find(b"GlyphDirectory")
            .and_then(|id| ctx.dicts.get(cidfont, &DictKey::Name(id)))
            .and_then(|obj| match obj.value {
                PsValue::Dict(e) => Some(e),
                _ => None,
            });
        Self {
            font_data,
            glyph_dir,
            cid_map: crate::cid_ops::CidToGid::of(ctx, cidfont),
            upm,
        }
    }

    /// The advance width of `cid`'s glyph.
    fn advance(&self, ctx: &Context, cid: i32) -> f64 {
        let gid = self.cid_map.gid(ctx, cid);
        self.font_data
            .as_ref()
            .and_then(|fd| truetype::get_advance_width(fd, gid))
            .map_or(500.0, f64::from)
    }

    /// `cid`'s outline and advance, from the font's glyph cache or built
    /// and cached on a miss. A glyph with no outline has no segments.
    fn glyph(&self, ctx: &mut Context, cidfont: EntityId, cid: i32) -> CachedGlyph {
        if let Some(cached) = ctx
            .glyph_caches
            .get(&cidfont)
            .and_then(|gc| gc.by_cid.get(&cid))
        {
            return cached.clone();
        }
        let gid = self.cid_map.gid(ctx, cid);
        let glyf = |gid: u16| -> Option<Vec<u8>> {
            if let Some(dir) = self.glyph_dir {
                return ctx
                    .dicts
                    .get(dir, &DictKey::Int(i64::from(gid)))
                    .and_then(|obj| match obj.value {
                        PsValue::String { entity, start, len } => {
                            Some(ctx.strings.get(entity, start, len).to_vec())
                        }
                        _ => None,
                    });
            }
            self.font_data
                .as_ref()
                .and_then(|fd| truetype::get_glyf_data(fd, gid))
        };
        let segments = match glyf(gid) {
            Some(bytes) if bytes.len() >= 10 => {
                truetype::parse_glyf_to_path(&bytes, &glyf).segments
            }
            _ => Vec::new(),
        };
        let glyph = CachedGlyph {
            segments: Arc::new(segments),
            width_x: self.advance(ctx, cid),
            width_y: 0.0,
        };
        ctx.glyph_caches
            .entry(cidfont)
            .or_default()
            .by_cid
            .insert(cid, glyph.clone());
        glyph
    }
}

/// Where a CIDFontType 0 font's glyphs come from.
///
/// Two forms share the CIDFontType: CFF Type 2 charstrings keyed by CID in
/// `CharStrings` (what `FontSetInit`'s `StartData` builds), and Type 1
/// charstrings reached through the CID map in `GlyphData` (what `CIDInit`'s
/// `StartData` builds — pdftops writes CFF-based CID fonts this way). Every
/// path that needs a CID glyph — `show`, `stringwidth`, `charpath` and the
/// displaced shows — goes through [`Self::glyph`].
enum CidGlyphSource {
    Cff {
        charstrings: EntityId,
        global_subrs: Vec<Vec<u8>>,
    },
    Type1(crate::cid_ops::Type1CidFont),
}

impl CidGlyphSource {
    /// Resolve the font's glyph source once per show operation, or `None`
    /// when it has neither form.
    fn of(ctx: &Context, cidfont: EntityId) -> Result<Option<Self>, PsError> {
        if let Some(font) = crate::cid_ops::Type1CidFont::of(ctx, cidfont)? {
            return Ok(Some(Self::Type1(font)));
        }
        let charstrings = ctx
            .dicts
            .get(cidfont, &DictKey::Name(ctx.name_cache.n_char_strings))
            .and_then(|obj| match obj.value {
                PsValue::Dict(e) => Some(e),
                _ => None,
            });
        Ok(charstrings.map(|charstrings| Self::Cff {
            charstrings,
            global_subrs: get_global_subrs(ctx, cidfont),
        }))
    }

    /// The glyph shown for `cid`: its own, or CID 0's when the font has
    /// none for it — "If the CIDFont file is missing glyph data for a
    /// particular CID, the CID with an index value of 0 (which must have
    /// glyph data) is used" (Adobe TN 5014 §2.5). `None` only when CID 0 is
    /// missing too; `Err` when a charstring is broken.
    fn glyph(
        &self,
        ctx: &mut Context,
        cidfont: EntityId,
        cid: i32,
    ) -> Result<Option<CachedGlyph>, PsError> {
        match self.lookup(ctx, cidfont, cid)? {
            None if cid != 0 => self.lookup(ctx, cidfont, 0),
            glyph => Ok(glyph),
        }
    }

    /// The glyph for `cid`, from the font's glyph cache or built and cached
    /// on a miss. `None` when the font has no glyph for it.
    fn lookup(
        &self,
        ctx: &mut Context,
        cidfont: EntityId,
        cid: i32,
    ) -> Result<Option<CachedGlyph>, PsError> {
        if let Some(cached) = ctx
            .glyph_caches
            .get(&cidfont)
            .and_then(|gc| gc.by_cid.get(&cid))
        {
            return Ok(Some(cached.clone()));
        }
        let (path, width_x, width_y) = match self {
            Self::Cff {
                charstrings,
                global_subrs,
            } => {
                let Some(PsValue::String { entity, start, len }) = ctx
                    .dicts
                    .get(*charstrings, &DictKey::Int(cid as i64))
                    .map(|obj| obj.value)
                else {
                    return Ok(None);
                };
                let cs_bytes = ctx.strings.get(entity, start, len).to_vec();
                let fd_info = get_cid_fd_info(ctx, cidfont, cid);
                let result = type2_charstring::execute_type2_charstring(
                    &cs_bytes,
                    &fd_info.local_subrs,
                    global_subrs,
                    fd_info.default_width_x,
                    fd_info.nominal_width_x,
                    false,
                )
                .map_err(|_| PsError::InvalidFont)?;
                (result.path, result.width_x, result.width_y)
            }
            Self::Type1(font) => match font.glyph(ctx, cid)? {
                Some(result) => (result.path, result.width_x, result.width_y),
                None => return Ok(None),
            },
        };
        let glyph = CachedGlyph {
            segments: Arc::new(path.segments),
            width_x,
            width_y,
        };
        ctx.glyph_caches
            .entry(cidfont)
            .or_default()
            .by_cid
            .insert(cid, glyph.clone());
        Ok(Some(glyph))
    }
}

/// Extract Type 2 charstring rendering info from a CIDFont's FD array for a given CID.
struct CidFdInfo {
    default_width_x: f64,
    nominal_width_x: f64,
    local_subrs: Vec<Vec<u8>>,
}

/// Get FD info for a CID from the CIDFont's _cff_fd_array / _cff_fd_select.
fn get_cid_fd_info(ctx: &Context, cidfont_entity: EntityId, cid: i32) -> CidFdInfo {
    // Try _cff_fd_select → _cff_fd_array path
    let fd_select_name = ctx.names.find(b"_cff_fd_select");
    let fd_array_name = ctx.names.find(b"_cff_fd_array");

    if let (Some(fds_name), Some(fda_name)) = (fd_select_name, fd_array_name)
        && let Some(fds_obj) = ctx.dicts.get(cidfont_entity, &DictKey::Name(fds_name))
        && let PsValue::Array {
            entity: fds_e,
            start: fds_s,
            len: fds_l,
        } = fds_obj.value
    {
        // Get FD index for this CID
        let fd_idx = if (cid as u32) < fds_l {
            ctx.arrays
                .get_element(fds_e, fds_s + cid as u32)
                .as_i32()
                .unwrap_or(0) as u32
        } else {
            0
        };

        if let Some(fda_obj) = ctx.dicts.get(cidfont_entity, &DictKey::Name(fda_name))
            && let PsValue::Array {
                entity: fda_e,
                start: fda_s,
                len: fda_l,
            } = fda_obj.value
            && fd_idx < fda_l
        {
            let fd_dict_obj = ctx.arrays.get_element(fda_e, fda_s + fd_idx);
            if let PsValue::Dict(fd_dict) = fd_dict_obj.value {
                return extract_fd_info(ctx, fd_dict);
            }
        }
    }

    // Fallback: use single Private dict from CIDFont
    if let Some(priv_obj) = ctx
        .dicts
        .get(cidfont_entity, &DictKey::Name(ctx.name_cache.n_private))
        && let PsValue::Dict(priv_entity) = priv_obj.value
    {
        return extract_private_info(ctx, priv_entity);
    }

    CidFdInfo {
        default_width_x: 0.0,
        nominal_width_x: 0.0,
        local_subrs: Vec::new(),
    }
}

/// Extract defaultWidthX, nominalWidthX, and local Subrs from an FD dict.
fn extract_fd_info(ctx: &Context, fd_dict: EntityId) -> CidFdInfo {
    if let Some(priv_obj) = ctx
        .dicts
        .get(fd_dict, &DictKey::Name(ctx.name_cache.n_private))
        && let PsValue::Dict(priv_entity) = priv_obj.value
    {
        return extract_private_info(ctx, priv_entity);
    }
    CidFdInfo {
        default_width_x: 0.0,
        nominal_width_x: 0.0,
        local_subrs: Vec::new(),
    }
}

/// Extract defaultWidthX, nominalWidthX, and local Subrs from a Private dict.
fn extract_private_info(ctx: &Context, priv_entity: EntityId) -> CidFdInfo {
    let default_width_x = ctx
        .names
        .find(b"defaultWidthX")
        .and_then(|id| ctx.dicts.get(priv_entity, &DictKey::Name(id)))
        .and_then(|obj| obj.as_f64())
        .unwrap_or(0.0);

    let nominal_width_x = ctx
        .names
        .find(b"nominalWidthX")
        .and_then(|id| ctx.dicts.get(priv_entity, &DictKey::Name(id)))
        .and_then(|obj| obj.as_f64())
        .unwrap_or(0.0);

    let local_subrs = ctx
        .dicts
        .get(priv_entity, &DictKey::Name(ctx.name_cache.n_subrs))
        .and_then(|obj| match obj.value {
            PsValue::Array { entity, start, len } => {
                let elems = ctx.arrays.get(entity, start, len);
                Some(
                    elems
                        .iter()
                        .map(|o| match o.value {
                            PsValue::String { entity, start, len } => {
                                ctx.strings.get(entity, start, len).to_vec()
                            }
                            _ => Vec::new(),
                        })
                        .collect(),
                )
            }
            _ => None,
        })
        .unwrap_or_default();

    CidFdInfo {
        default_width_x,
        nominal_width_x,
        local_subrs,
    }
}

/// Extract global subrs array from a font dict.
fn get_global_subrs(ctx: &Context, font_entity: EntityId) -> Vec<Vec<u8>> {
    ctx.names
        .find(b"_cff_global_subrs")
        .and_then(|id| ctx.dicts.get(font_entity, &DictKey::Name(id)))
        .and_then(|obj| match obj.value {
            PsValue::Array { entity, start, len } => {
                let elems = ctx.arrays.get(entity, start, len);
                Some(
                    elems
                        .iter()
                        .map(|o| match o.value {
                            PsValue::String { entity, start, len } => {
                                ctx.strings.get(entity, start, len).to_vec()
                            }
                            _ => Vec::new(),
                        })
                        .collect(),
                )
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// Render CIDs using CFF (Type 2 charstring) data from a CIDFont descriptor.
///
/// `placed` is as for [`render_composite_truetype_cids`].
#[expect(clippy::too_many_arguments)]
fn render_composite_cff_cids(
    ctx: &mut Context,
    cidfont_entity: EntityId,
    type0_fm: &Matrix,
    cidfont_fm: &Matrix,
    cids: &[i32],
    recording: &CidRecording,
    placed: &mut Vec<PlacedGlyph>,
    cur_x: &mut f64,
    cur_y: &mut f64,
    extra_ax: f64,
    extra_ay: f64,
    width_char: i64,
    cx: f64,
    cy: f64,
    ctm: &Matrix,
    cid_metrics: &CidMetrics,
) -> Result<(), PsError> {
    let source = CidGlyphSource::of(ctx, cidfont_entity)?.ok_or(PsError::InvalidFont)?;

    // CFF FontMatrix already handles scaling — no em_scale needed
    let combined_fm = type0_fm.multiply(cidfont_fm);
    let (paint_type, stroke_width_dev) = get_paint_info(ctx, cidfont_entity, &combined_fm, ctm);

    // Get DW (default width) from CIDFont
    let dw = ctx
        .names
        .find(b"DW")
        .and_then(|id| ctx.dicts.get(cidfont_entity, &DictKey::Name(id)))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1000);

    // A vertical glyph's box spans half the em either side of its origin.
    let metrics = |vertical: bool| {
        if vertical {
            text_record::GlyphMetrics::Given {
                ascent: 500.0,
                descent: -500.0,
            }
        } else {
            text_record::GlyphMetrics::FontBBox
        }
    };

    for (i, &cid) in cids.iter().enumerate() {
        // Not even CID 0 has a glyph: an empty one of the default width.
        let CachedGlyph {
            segments,
            width_x,
            width_y,
        } = source
            .glyph(ctx, cidfont_entity, cid)?
            .unwrap_or_else(|| CachedGlyph {
                segments: Default::default(),
                width_x: f64::from(dw),
                width_y: 0.0,
            });
        let place = cid_metrics.place(ctx, cid, (width_x, width_y), &segments, 1.0)?;
        placed.push(PlacedGlyph {
            origin: ctm.transform_point(*cur_x, *cur_y),
            pdf_advances: cid_metrics.pdf_advances(&place),
        });

        // Paint glyph path, from origin 0 in vertical writing.
        if !segments.is_empty() {
            let (gx, gy) = place.origin(&combined_fm, (*cur_x, *cur_y));
            let user_path = transform_segments(&segments, &combined_fm, gx, gy);
            let device_path = ctm_transform_path(&user_path, ctm);
            push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
        }

        let (wx, wy) = place.advance(&combined_fm);
        record_cid_glyph(
            ctx,
            cidfont_entity,
            &combined_fm,
            metrics(place.vertical),
            recording,
            (i, cid),
            (*cur_x, *cur_y),
            (wx, wy),
            place.vertical,
        );
        *cur_x += wx + extra_ax;
        *cur_y += wy + extra_ay;

        // PLRM, `widthshow`: a CID's adjustment goes by the whole input code.
        if recording.codes.get(i).map_or(cid as i64, |&c| c as i64) == width_char {
            *cur_x += cx;
            *cur_y += cy;
        }
    }
    Ok(())
}

/// Which glyph-construction procedure a Type 3 font supplies, and therefore
/// what the show operators must hand it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Type3BuildProc {
    /// `BuildGlyph` (PLRM 5.7.1, LanguageLevel 2) — takes the character *name*,
    /// obtained by indexing the font's `Encoding` with the character code.
    Glyph,
    /// `BuildChar` (PLRM 5.7.2, LanguageLevel 1) — takes the character *code*.
    Char,
}

/// Resolve a Type 3 font's glyph-construction procedure.
///
/// PLRM 5.7 lists `BuildGlyph` as preferred and `BuildChar` as "required for
/// LanguageLevel 1 **or if BuildGlyph is absent**" — so a font supplying only
/// one of the two is well-formed, and `invalidfont` is correct only when
/// neither is a usable procedure. A `BuildGlyph` entry that is present but not
/// an executable array falls through to `BuildChar` rather than failing
/// outright, matching the reference implementation.
fn resolve_type3_build_proc(
    ctx: &Context,
    font_entity: EntityId,
) -> Result<(PsObject, Type3BuildProc), PsError> {
    for (key, kind) in [
        (ctx.name_cache.n_build_glyph, Type3BuildProc::Glyph),
        (ctx.name_cache.n_build_char, Type3BuildProc::Char),
    ] {
        if let Some(proc_obj) = ctx.dicts.get(font_entity, &DictKey::Name(key))
            && proc_obj.flags.is_executable()
            && proc_obj.is_array_type()
        {
            return Ok((proc_obj, kind));
        }
    }
    Err(PsError::InvalidFont)
}

/// The operand a Type 3 build procedure expects on top of the font dict.
///
/// `BuildChar` gets the raw character code. `BuildGlyph` gets the character
/// name from the font's `Encoding` array (PLRM 5.7.1 step 1); a code that is
/// out of range, or maps to a non-name, yields `/.notdef`, which every Type 3
/// font is required to handle.
fn type3_build_operand(
    ctx: &Context,
    font_entity: EntityId,
    kind: Type3BuildProc,
    code: u8,
) -> PsObject {
    match kind {
        Type3BuildProc::Char => PsObject::int(code as i32),
        Type3BuildProc::Glyph => {
            let name_id =
                encoding_name_for_code(ctx, font_entity, code).unwrap_or(ctx.name_cache.n_notdef);
            PsObject::name_lit(name_id)
        }
    }
}

/// Index a font's `Encoding` array with a character code.
///
/// Respects the array's `start`/`len` so a subarray Encoding is indexed from
/// its own base, and bounds-checks the code against the array's length rather
/// than reading past it.
fn encoding_name_for_code(
    ctx: &Context,
    font_entity: EntityId,
    code: u8,
) -> Option<stet_core::object::NameId> {
    let enc_obj = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_encoding))?;
    let (entity, start, len) = match enc_obj.value {
        PsValue::Array { entity, start, len } => (entity, start, len),
        _ => return None,
    };
    let elems = ctx.arrays.get(entity, start, len);
    match elems.get(code as usize)?.value {
        PsValue::Name(id) => Some(id),
        _ => None,
    }
}

/// How one Type 3 glyph's cached result is keyed.
///
/// `show` and its variants select glyphs by character code. `glyphshow`
/// selects by name and bypasses `Encoding` entirely (PLRM: "glyphshow bypasses
/// the current font's Encoding array"), so it can reach a glyph no code maps
/// to — that glyph has no code to key on and needs the name. A glyph built
/// for a CID is kept by the CID ([`Context::type3_cid_glyphs`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Type3CacheKey {
    Code(u8),
    Name(stet_core::object::NameId),
    Cid(i32),
}

/// Look up a Type 3 glyph in the per-font cache, to be drawn under `ctm`:
/// one built under a CTM with another linear part is not found, since its
/// marks are in device space.
fn type3_cache_get(
    ctx: &Context,
    font_entity: EntityId,
    key: Type3CacheKey,
    ctm: &Matrix,
) -> Option<CachedType3Glyph> {
    type3_cached(ctx, font_entity, key)
        .filter(|cg| cg.device_matrix == linear_part(ctm))
        .cloned()
}

/// A Type 3 glyph in the per-font cache, built under any CTM: its metrics
/// are the same under every one.
fn type3_cached(
    ctx: &Context,
    font_entity: EntityId,
    key: Type3CacheKey,
) -> Option<&CachedType3Glyph> {
    match key {
        Type3CacheKey::Code(code) => ctx.glyph_caches.get(&font_entity)?.by_charcode.get(&code),
        Type3CacheKey::Name(name) => ctx.glyph_caches.get(&font_entity)?.by_type3_name.get(&name),
        Type3CacheKey::Cid(cid) => ctx.type3_cid_glyphs.get(&(font_entity, cid)),
    }
}

/// The linear part `[a b c d]` of `m`.
fn linear_part(m: &Matrix) -> [f64; 4] {
    [m.a, m.b, m.c, m.d]
}

/// Store a Type 3 glyph in the per-font cache.
fn type3_cache_put(
    ctx: &mut Context,
    font_entity: EntityId,
    key: Type3CacheKey,
    entry: CachedType3Glyph,
) {
    if let Type3CacheKey::Cid(cid) = key {
        ctx.type3_cid_glyphs.insert((font_entity, cid), entry);
        return;
    }
    let cache = ctx.glyph_caches.entry(font_entity).or_default();
    match key {
        Type3CacheKey::Code(code) => {
            cache.by_charcode.insert(code, entry);
        }
        Type3CacheKey::Name(name) => {
            cache.by_type3_name.insert(name, entry);
        }
        Type3CacheKey::Cid(_) => {}
    }
}

/// Replay an already-built Type 3 glyph with its origin at `origin` in user
/// space.
///
/// `setcachedevice` makes a glyph a stencil (PLRM), so the cached marks are
/// translated into place and recolored with the *current* colour rather than
/// the one in force when the glyph was first built.
fn replay_cached_type3(
    ctx: &mut Context,
    cg: &CachedType3Glyph,
    origin: (f64, f64),
    ctm: &Matrix,
    charpath: bool,
) {
    let (dev_x, dev_y) = ctm.transform_point(origin.0, origin.1);
    let dx = dev_x - cg.origin_dev_x;
    let dy = dev_y - cg.origin_dev_y;
    let paint = crate::paint_ops::capture_paint_color(ctx);
    let mut recolored = Vec::with_capacity(cg.elements.len());
    for (i, elem) in cg.elements.iter().enumerate() {
        if cg.clip_restores.binary_search(&i).is_ok() {
            // Back to the clip the glyph is drawn inside now.
            recolored.extend(crate::graphics_state_ops::device_clip_elements(ctx));
        } else {
            recolored.push(recolor_and_translate_element(elem, dx, dy, &paint));
        }
    }
    if charpath {
        append_charpath_outline(ctx, &recolored);
    } else {
        let target = ctx.current_display_list_mut();
        for elem in recolored {
            target.push(elem);
        }
    }
}

/// Take out of a glyph's `elements` the clip regions that put back `outer`,
/// the clip the glyph was drawn inside, and return the indices of the
/// [`DisplayElement::InitClip`]s they followed, for
/// [`CachedType3Glyph::clip_restores`].
///
/// A `grestore` that undoes a clip records `InitClip` and then every
/// region of the clip it restores, which, inside a glyph's procedure, are
/// the regions of `outer` and then any the glyph set before its `gsave`.
/// Those of `outer` are dropped; the rest are the glyph's.
fn lift_clip_restores(
    elements: &mut Vec<DisplayElement>,
    outer: &[(PsPath, stet_graphics::color::FillRule)],
) -> Vec<usize> {
    let restores_outer = |rest: &[DisplayElement]| {
        rest.len() >= outer.len()
            && rest.iter().zip(outer).all(|(e, (path, rule))| {
                matches!(e, DisplayElement::Clip { path: p, params }
                    if params.fill_rule == *rule && same_path(p, path))
            })
    };
    let mut restores = Vec::new();
    let mut i = 0;
    while i < elements.len() {
        if matches!(elements[i], DisplayElement::InitClip) && restores_outer(&elements[i + 1..]) {
            elements.drain(i + 1..i + 1 + outer.len());
            restores.push(i);
        }
        i += 1;
    }
    restores
}

/// Whether two device-space paths have the same segments.
fn same_path(a: &PsPath, b: &PsPath) -> bool {
    a.segments.len() == b.segments.len()
        && a.segments
            .iter()
            .zip(&b.segments)
            .all(|(s, t)| match (s, t) {
                (PathSegment::MoveTo(x, y), PathSegment::MoveTo(u, v))
                | (PathSegment::LineTo(x, y), PathSegment::LineTo(u, v)) => x == u && y == v,
                (
                    PathSegment::CurveTo {
                        x1,
                        y1,
                        x2,
                        y2,
                        x3,
                        y3,
                    },
                    PathSegment::CurveTo {
                        x1: u1,
                        y1: v1,
                        x2: u2,
                        y2: v2,
                        x3: u3,
                        y3: v3,
                    },
                ) => [x1, y1, x2, y2, x3, y3] == [u1, v1, u2, v2, u3, v3],
                (PathSegment::ClosePath, PathSegment::ClosePath) => true,
                _ => false,
            })
}

/// What a Type 3 glyph procedure declared about its glyph, in glyph space.
#[derive(Clone, Copy)]
struct Type3Metrics {
    /// The width from `setcachedevice` / `setcharwidth`: w0.
    width: (f64, f64),
    /// The bounding box from `setcachedevice`; `None` after `setcharwidth`.
    bbox: Option<[f64; 4]>,
    /// The writing-mode-1 metrics from `setcachedevice2`: w1, and v, from
    /// the glyph's mode-0 origin to its mode-1 origin.
    mode1: Option<((f64, f64), (f64, f64))>,
}

impl Type3Metrics {
    /// The metrics a cached glyph was built with.
    fn of(cg: &CachedType3Glyph) -> Self {
        Self {
            width: cg.width,
            bbox: cg.bbox,
            mode1: cg.mode1,
        }
    }

    /// Whether the glyph is set vertically: in writing mode 1 (`wmode1`),
    /// when it has mode-1 metrics. A glyph with one set of metrics ignores
    /// the writing mode (PLRM 5.4).
    fn vertical(&self, wmode1: bool) -> bool {
        wmode1 && self.mode1.is_some()
    }

    /// How far the glyph moves the current point, in glyph space: w1 when
    /// set vertically, else w0.
    fn advance(&self, wmode1: bool) -> (f64, f64) {
        match self.mode1 {
            Some((w1, _)) if wmode1 => w1,
            _ => self.width,
        }
    }

    /// Where the glyph's origin goes in user space, for current point `at`
    /// and `FontMatrix` `font_matrix`: at the current point, or v before
    /// it when set vertically (PLRM 5.4).
    fn origin(&self, font_matrix: &Matrix, at: (f64, f64), wmode1: bool) -> (f64, f64) {
        match self.mode1 {
            Some((_, v)) if wmode1 => {
                let (dx, dy) = font_matrix.transform_delta(v.0, v.1);
                (at.0 - dx, at.1 - dy)
            }
            _ => at,
        }
    }
}

/// A font whose glyphs a procedure builds: a Type 3 font (PLRM 5.7), or a
/// Type 1 CIDFont, "the CIDFont analog to Type 3 base fonts" (PLRM
/// 5.11.3), whose `BuildGlyph` is given a CID.
struct ProcFont {
    obj: PsObject,
    entity: EntityId,
    build_proc: PsObject,
    kind: Type3BuildProc,
    /// Its `FontMatrix`, as it was when the show began.
    matrix: Matrix,
}

impl ProcFont {
    /// The current font, which builds its glyphs by procedure.
    fn current(ctx: &Context) -> Result<Self, PsError> {
        let obj = ctx.gstate.current_font.ok_or(PsError::InvalidFont)?;
        let PsValue::Dict(entity) = obj.value else {
            return Err(PsError::InvalidFont);
        };
        let (build_proc, kind) = if is_cidfont(ctx, entity) {
            // A Type 1 CIDFont has a BuildGlyph and no BuildChar (PLRM
            // Table 5.16).
            let build_proc = ctx
                .dicts
                .get(entity, &DictKey::Name(ctx.name_cache.n_build_glyph))
                .filter(|p| p.flags.is_executable() && p.is_array_type())
                .ok_or(PsError::InvalidFont)?;
            (build_proc, Type3BuildProc::Glyph)
        } else {
            resolve_type3_build_proc(ctx, entity)?
        };
        let matrix = match ctx
            .dicts
            .get(entity, &DictKey::Name(ctx.name_cache.n_font_matrix))
            .map(|o| o.value)
        {
            Some(PsValue::Array { entity, start, len }) if len == 6 => {
                let m = ctx
                    .arrays
                    .get(entity, start, len)
                    .iter()
                    .map(|v| v.as_f64().ok_or(PsError::InvalidFont))
                    .collect::<Result<Vec<f64>, _>>()?;
                Matrix::new(m[0], m[1], m[2], m[3], m[4], m[5])
            }
            _ => return Err(PsError::InvalidFont),
        };
        Ok(Self {
            obj,
            entity,
            build_proc,
            kind,
            matrix,
        })
    }
}

/// What a glyph procedure is asked to build.
#[derive(Clone, Copy)]
enum ProcGlyph {
    /// A Type 3 font's character code: `BuildChar` is given the code,
    /// `BuildGlyph` its name in the `Encoding`.
    Code(u8),
    /// A Type 3 font's character code `code`, built while a CIDFont shown
    /// in its procedure shows CID `cid` ([`Context::cshow_pending_cid`]):
    /// the PLRM 5.11.4 case of a CMap selecting a CID in a Type 3
    /// descendant. The glyph is the CID's, so it is kept by the CID.
    Type3Cid { code: u8, cid: i32 },
    /// A glyph name of a Type 3 font, which `glyphshow` shows: a
    /// `BuildGlyph` is given it, a `BuildChar` the code `Encoding` gives it
    /// at, else `.notdef`'s (PLRM, `glyphshow`).
    Name(stet_core::object::NameId),
    /// A Type 1 CIDFont's CID, which its `BuildGlyph` is given.
    Cid(i32),
}

impl ProcGlyph {
    /// Character code `code` of a Type 3 font: built for the CID pending,
    /// if one is.
    fn of_code(ctx: &Context, code: u8) -> Self {
        match ctx.cshow_pending_cid {
            Some(cid) => Self::Type3Cid { code, cid },
            None => Self::Code(code),
        }
    }

    /// The procedure's operand above the font dictionary, and the key the
    /// glyph is cached under.
    fn operand(self, ctx: &Context, font: &ProcFont) -> Result<(PsObject, Type3CacheKey), PsError> {
        Ok(match self {
            Self::Code(code) => (
                type3_build_operand(ctx, font.entity, font.kind, code),
                Type3CacheKey::Code(code),
            ),
            Self::Type3Cid { code, cid } => (
                type3_build_operand(ctx, font.entity, font.kind, code),
                Type3CacheKey::Cid(cid),
            ),
            Self::Name(name) => match font.kind {
                Type3BuildProc::Glyph => (PsObject::name_lit(name), Type3CacheKey::Name(name)),
                Type3BuildProc::Char => {
                    let code = encoding_code_for_name(ctx, font.entity, name)
                        .or_else(|| {
                            encoding_code_for_name(ctx, font.entity, ctx.name_cache.n_notdef)
                        })
                        .ok_or(PsError::InvalidFont)?;
                    (PsObject::int(code as i32), Type3CacheKey::Code(code))
                }
            },
            Self::Cid(cid) => (PsObject::int(cid), Type3CacheKey::Cid(cid)),
        })
    }

    /// The character code it is, which `widthshow` compares and text
    /// extraction records: none for a name or a CIDFont's CID.
    fn code(self) -> Option<u8> {
        match self {
            Self::Code(code) | Self::Type3Cid { code, .. } => Some(code),
            Self::Name(_) | Self::Cid(_) => None,
        }
    }
}

/// Draw `glyph` of procedure font `font` for current point `at` in user
/// space, under `ctm`, from the cache or by its procedure; with `charpath`
/// its outline goes into the current path instead, and the procedure runs
/// every time. In writing mode 1 (`wmode1`) a glyph with mode-1 metrics is
/// set vertically. Returns what the procedure declared.
fn proc_glyph(
    ctx: &mut Context,
    font: &ProcFont,
    glyph: ProcGlyph,
    at: (f64, f64),
    ctm: &Matrix,
    charpath: bool,
    wmode1: bool,
) -> Result<Type3Metrics, PsError> {
    let (operand, key) = glyph.operand(ctx, font)?;
    let cached = if charpath {
        None
    } else {
        type3_cache_get(ctx, font.entity, key, ctm)
    };
    match cached {
        Some(cg) => {
            let metrics = Type3Metrics::of(&cg);
            let origin = metrics.origin(&font.matrix, at, wmode1);
            replay_cached_type3(ctx, &cg, origin, ctm, charpath);
            Ok(metrics)
        }
        None => build_type3_glyph(ctx, font, (operand, key, glyph), at, ctm, charpath, wmode1),
    }
}

/// The spacing of a show that adds none.
const NO_SPACING: Spacing = Spacing {
    ax: 0.0,
    ay: 0.0,
    width_char: -1,
    cx: 0.0,
    cy: 0.0,
};

/// Show `glyphs` of the current font, a Type 3 font or a Type 1 CIDFont,
/// from the current point, each from the cache or built by its procedure
/// ([`proc_glyph`]), adding `spacing` as `ashow` and `widthshow` do, the
/// latter comparing a character code. With `charpath` the glyphs'
/// outlines go into the current path instead: the procedure runs, and
/// what it would paint becomes the path (PLRM, `charpath`). In writing
/// mode 1 (`wmode1`) a glyph with mode-1 metrics is set vertically.
/// `cid_text` is where a CID's text comes from.
fn show_proc_glyphs(
    ctx: &mut Context,
    glyphs: &[ProcGlyph],
    spacing: &Spacing,
    charpath: bool,
    wmode1: bool,
    cid_text: text_record::CidText,
) -> Result<(), PsError> {
    let font = ProcFont::current(ctx)?;
    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ctm = ctx.gstate.ctm;
    let ictm = ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);

    for &glyph in glyphs {
        let metrics = proc_glyph(ctx, &font, glyph, (cur_x, cur_y), &ctm, charpath, wmode1)?;
        let (adv_x, adv_y) = metrics.advance(wmode1);
        let (wx, wy) = font.matrix.transform_delta(adv_x, adv_y);
        if !charpath && ctx.text_capture.is_some() {
            let (code, text) = match glyph {
                ProcGlyph::Cid(cid) => (
                    cid as u32,
                    text_record::GlyphText::Cid {
                        cid,
                        source: cid_text,
                    },
                ),
                ProcGlyph::Name(name) => (0, text_record::GlyphText::Name(name)),
                ProcGlyph::Code(code) | ProcGlyph::Type3Cid { code, .. } => (
                    code as u32,
                    match encoding_name_for_code(ctx, font.entity, code) {
                        Some(id) => text_record::GlyphText::Name(id),
                        None => text_record::GlyphText::None,
                    },
                ),
            };
            text_record::record_glyph(
                ctx,
                text_record::Glyph {
                    font: font.entity,
                    glyph_space: font.matrix,
                    metrics: text_record::GlyphMetrics::Type3 {
                        glyph_box: metrics.bbox,
                    },
                    code,
                    text,
                    origin: (cur_x, cur_y),
                    width: (wx, wy),
                    vertical: metrics.vertical(wmode1),
                },
            );
        }
        cur_x += wx + spacing.ax;
        cur_y += wy + spacing.ay;
        if glyph
            .code()
            .is_some_and(|code| i64::from(code) == spacing.width_char)
        {
            cur_x += spacing.cx;
            cur_y += spacing.cy;
        }
    }

    ctx.gstate.current_point = Some(ctm.transform_point(cur_x, cur_y));
    Ok(())
}

/// The width of `glyphs` of the current font, a Type 3 font or a Type 1
/// CIDFont, in its user space. A glyph has no width but what its procedure
/// hands `setcachedevice` or `setcharwidth`, so one not cached is built off
/// the page: its marks are taken off the display list again (PLRM:
/// `stringwidth` does not mark the page). No current point is needed.
fn measure_proc_glyphs(
    ctx: &mut Context,
    glyphs: &[ProcGlyph],
    wmode1: bool,
) -> Result<(f64, f64), PsError> {
    let font = ProcFont::current(ctx)?;
    let ctm = ctx.gstate.ctm;
    let (mut total_wx, mut total_wy) = (0.0, 0.0);
    for &glyph in glyphs {
        let (operand, key) = glyph.operand(ctx, &font)?;
        let metrics = match type3_cached(ctx, font.entity, key).map(Type3Metrics::of) {
            Some(metrics) => metrics,
            None => {
                let dl_start = ctx.current_display_list().len();
                let built = build_type3_glyph(
                    ctx,
                    &font,
                    (operand, key, glyph),
                    (0.0, 0.0),
                    &ctm,
                    false,
                    wmode1,
                );
                let _ = ctx.current_display_list_mut().split_off(dl_start);
                built?
            }
        };
        let (adv_x, adv_y) = metrics.advance(wmode1);
        let (wx, wy) = font.matrix.transform_delta(adv_x, adv_y);
        total_wx += wx;
        total_wy += wy;
    }
    Ok((total_wx, total_wy))
}

/// Inside the `gsave` a Type 3 glyph procedure runs in: move to the glyph's
/// `origin` in user space (if given), concatenate the font's FontMatrix, and
/// push the procedure's operands, the font dict and then `operand` (the
/// character name for BuildGlyph, the code for BuildChar).
///
/// The FontMatrix is read from the dict afresh, in case an earlier glyph
/// procedure changed it.
fn enter_glyph_space(
    ctx: &mut Context,
    font_entity: EntityId,
    font_obj: PsObject,
    operand: PsObject,
    origin: Option<(f64, f64)>,
) -> Result<(), PsError> {
    if let Some((x, y)) = origin {
        ctx.o_stack.push(PsObject::real(x))?;
        ctx.o_stack.push(PsObject::real(y))?;
        crate::matrix_ops::op_translate(ctx)?;
    }
    let fm_obj = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_font_matrix))
        .ok_or(PsError::InvalidFont)?;
    ctx.o_stack.push(fm_obj)?;
    crate::matrix_ops::op_concat(ctx)?;
    ctx.o_stack.push(font_obj)?;
    ctx.o_stack.push(operand)?;
    Ok(())
}

/// Run the build procedure of `font` for one glyph, with the glyph's
/// current point at `at` in user space: its operand and cache key, and
/// what it is.
///
/// The procedure runs inside a gsave/grestore with the current position and
/// `FontMatrix` concatenated, is handed the font dict plus the operand, and
/// declares its own width via `setcachedevice`/`setcharwidth`. Glyphs built
/// with `setcachedevice` are cached under the key; `setcharwidth` glyphs are
/// defined as uncacheable and are not. In writing mode 1 (`wmode1`),
/// `setcachedevice2` moves the glyph's origin to v before the current point
/// ([`Context::glyph_vertical`]). A CID pending stays so only for the
/// glyph built for it ([`ProcGlyph::Type3Cid`]).
///
/// In `charpath` mode the marks are taken back off the display list and
/// appended to the current path instead of reaching the page.
///
/// Returns the metrics the procedure declared, in glyph space.
fn build_type3_glyph(
    ctx: &mut Context,
    font: &ProcFont,
    (operand, key, glyph): (PsObject, Type3CacheKey, ProcGlyph),
    at: (f64, f64),
    ctm: &Matrix,
    charpath: bool,
    wmode1: bool,
) -> Result<Type3Metrics, PsError> {
    // What a glyph being built around this one has declared so far, put
    // back afterwards: its procedure may show a font whose glyphs are built
    // by procedure too.
    let outer = (
        ctx.char_width.take(),
        ctx.char_width_mode1.take(),
        ctx.char_bbox.take(),
        ctx.char_cache_mode.take(),
    );

    // Record display list position before the build procedure (on the active
    // emit target, which may be a transparency group's list).
    let dl_start = ctx.current_display_list().len();

    let outer_depth = ctx.gstate_stack.len();
    crate::graphics_state_ops::op_gsave(ctx)?;
    let mut captured = None;
    let build_result =
        enter_glyph_space(ctx, font.entity, font.obj, operand, Some(at)).and_then(|()| {
            // Execute the procedure synchronously. In charpath mode the
            // painting operators divert their paths into
            // `charpath_capture` instead of marking the page; anything
            // else the procedure emits lands on the display list and is
            // drained below. A nested `show` leaves the installed buffer
            // alone, so painting inside it still diverts to the charpath
            // that is running.
            let outer_capture = if charpath {
                ctx.charpath_capture.replace(PsPath::new())
            } else {
                None
            };
            // What the procedure shows draws the glyph; the glyph itself
            // is the text, recorded by the caller.
            let suspended = text_record::suspend(ctx);
            let outer_vertical = std::mem::replace(&mut ctx.glyph_vertical, wmode1);
            let outer_pending = match glyph {
                ProcGlyph::Type3Cid { .. } => None,
                _ => Some((ctx.cshow_pending_cid.take(), ctx.cshow_pending_code.take())),
            };
            let result = ctx.exec_sync(font.build_proc);
            if let Some((cid, code)) = outer_pending {
                ctx.cshow_pending_cid = cid;
                ctx.cshow_pending_code = code;
            }
            ctx.glyph_vertical = outer_vertical;
            text_record::resume(ctx, suspended);
            if charpath {
                captured = std::mem::replace(&mut ctx.charpath_capture, outer_capture);
            }
            result
        });
    // Undo the gsave, and any the procedure left unmatched, whether or not
    // it succeeded.
    let restored =
        crate::graphics_state_ops::end_procedure_gsave(ctx, outer_depth, build_result.is_ok());

    // The metrics set by setcachedevice/setcharwidth during the procedure
    let metrics = Type3Metrics {
        width: ctx.char_width.take().unwrap_or((0.0, 0.0)),
        bbox: ctx.char_bbox.take(),
        mode1: ctx.char_width_mode1.take(),
    };
    let cache_mode = ctx.char_cache_mode.take();
    (
        ctx.char_width,
        ctx.char_width_mode1,
        ctx.char_bbox,
        ctx.char_cache_mode,
    ) = outer;
    build_result?;
    restored?;

    // In charpath mode the glyph's marks must not reach the page:
    // take them back off the display list and keep them for the path.
    let drained: Option<Vec<DisplayElement>> = if charpath {
        Some(
            ctx.current_display_list_mut()
                .split_off(dl_start)
                .into_elements(),
        )
    } else {
        None
    };

    // Cache if setcachedevice was called (not setcharwidth). A glyph built
    // for `charpath` painted into the path, not the page, so it has no
    // marks to cache.
    if !charpath && cache_mode == Some(Type3CacheMode::Cache) {
        let elements: Vec<DisplayElement> =
            ctx.current_display_list().elements_from(dl_start).to_vec();
        // Where the glyph's origin went, in device space.
        let origin = metrics.origin(&font.matrix, at, wmode1);
        let (origin_dev_x, origin_dev_y) = ctm.transform_point(origin.0, origin.1);
        let mut cached = CachedType3Glyph::new(
            elements,
            origin_dev_x,
            origin_dev_y,
            metrics.width,
            metrics.bbox,
        );
        cached.mode1 = metrics.mode1;
        cached.device_matrix = linear_part(ctm);
        // The procedure's graphics state is undone, so the clip now is the
        // one the glyph was drawn inside.
        let outer = crate::graphics_state_ops::device_clip_regions(ctx);
        cached.clip_restores = lift_clip_restores(&mut cached.elements, &outer);
        type3_cache_put(ctx, font.entity, key, cached);
    }

    if let Some(elements) = drained {
        let mut segments = captured.map(|p| p.segments).unwrap_or_default();
        collect_painted_segments(&elements, &mut segments);
        append_charpath_segments(ctx, segments);
    }

    Ok(metrics)
}

/// Run a Type 3 font's BuildChar/BuildGlyph procedure over `bytes`.
///
/// With `charpath` false this is `show`: the marks the glyph procedure makes
/// stay on the display list. With `charpath` true the marks are drained off
/// again and their outlines appended to the current path instead, which is what
/// `charpath` means for a Type 3 font (PLRM: the glyph procedure runs, and
/// whatever it would have painted becomes part of the path).
#[expect(clippy::too_many_arguments)]
fn render_show_type3(
    ctx: &mut Context,
    bytes: &[u8],
    extra_ax: f64,
    extra_ay: f64,
    width_char: i64,
    cx: f64,
    cy: f64,
    charpath: bool,
) -> Result<(), PsError> {
    let glyphs: Vec<ProcGlyph> = bytes
        .iter()
        .map(|&code| ProcGlyph::of_code(ctx, code))
        .collect();
    let spacing = Spacing {
        ax: extra_ax,
        ay: extra_ay,
        width_char,
        cx,
        cy,
    };
    show_proc_glyphs(
        ctx,
        &glyphs,
        &spacing,
        charpath,
        false,
        text_record::CidText::default(),
    )
}

/// `glyphshow` for a Type 3 font.
///
/// PLRM (`glyphshow`): if the font has a `BuildGlyph` procedure, the font dict
/// and `name` are pushed and `BuildGlyph` invoked directly — the `Encoding`
/// array is bypassed, which is the whole point of `glyphshow` and lets it
/// reach glyphs no character code maps to.
///
/// With only a `BuildChar` procedure there is no way to pass a name, so
/// `glyphshow` "searches the font's Encoding array for an occurrence of name.
/// If it finds one, it pushes the font dictionary and the array index". Failing
/// that it "substitutes the name .notdef and repeats the search. If .notdef is
/// not present either, an invalidfont error occurs."
fn glyphshow_type3(
    ctx: &mut Context,
    font_entity: EntityId,
    glyph_name_id: stet_core::object::NameId,
) -> Result<(), PsError> {
    let font = ProcFont::current(ctx)?;
    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ctm = ctx.gstate.ctm;
    let ictm = ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (cur_x, cur_y) = ictm.transform_point(dev_cpx, dev_cpy);

    let metrics = proc_glyph(
        ctx,
        &font,
        ProcGlyph::Name(glyph_name_id),
        (cur_x, cur_y),
        &ctm,
        false,
        false,
    )?;

    let (wx, wy) = font
        .matrix
        .transform_delta(metrics.width.0, metrics.width.1);
    record_glyphshow(
        ctx,
        font_entity,
        &font.matrix,
        text_record::GlyphMetrics::Type3 {
            glyph_box: metrics.bbox,
        },
        glyph_name_id,
        (cur_x, cur_y),
        (wx, wy),
    );
    let (dev_x, dev_y) = ctm.transform_point(cur_x + wx, cur_y + wy);
    ctx.gstate.current_point = Some((dev_x, dev_y));

    Ok(())
}

/// Find the first character code whose `Encoding` entry is `name`.
///
/// This is the reverse of [`encoding_name_for_code`], needed by `glyphshow`
/// when a Type 3 font supplies only `BuildChar` and therefore can only be
/// handed a code. "First" matters: PLRM says to push *the* array index, and a
/// name may legitimately appear at several codes.
fn encoding_code_for_name(
    ctx: &Context,
    font_entity: EntityId,
    name: stet_core::object::NameId,
) -> Option<u8> {
    let enc_obj = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_encoding))?;
    let (entity, start, len) = match enc_obj.value {
        PsValue::Array { entity, start, len } => (entity, start, len),
        _ => return None,
    };
    let elems = ctx.arrays.get(entity, start, len);
    elems
        .iter()
        .take(256)
        .position(|obj| matches!(obj.value, PsValue::Name(id) if id == name))
        .map(|i| i as u8)
}

/// Append the outlines a Type 3 glyph procedure produced to the current path.
///
/// Both the captured paths and the display list are already in device space,
/// as is `gstate.path`, so no transform is needed here.
fn append_charpath_outline(ctx: &mut Context, elements: &[DisplayElement]) {
    let mut segments: Vec<PathSegment> = Vec::new();
    collect_painted_segments(elements, &mut segments);
    append_charpath_segments(ctx, segments);
}

/// Append collected device-space segments to the current path.
fn append_charpath_segments(ctx: &mut Context, segments: Vec<PathSegment>) {
    // Per PLRM: consecutive movetos replace the previous one, so the first
    // segment goes through path_moveto rather than straight onto the vector.
    let mut segs_iter = segments.into_iter();
    if let Some(first_seg) = segs_iter.next() {
        if let PathSegment::MoveTo(x, y) = first_seg {
            crate::path_ops::path_moveto(&mut ctx.gstate.path, x, y);
        } else {
            ctx.gstate.path.segments.push(first_seg);
        }
        ctx.gstate.path.segments.extend(segs_iter);
    }
}

/// Collect the path of every painting element, descending into containers.
///
/// `Image` is skipped because PLRM says so outright: "charpath does not produce
/// results for portions of a glyph defined as images or masks rather than as
/// paths." `Clip` marks nothing, `Text` duplicates the `Fill`/`Stroke` element
/// emitted beside it, and the shadings paint through the clip rather than a
/// path of their own.
fn collect_painted_segments(elements: &[DisplayElement], out: &mut Vec<PathSegment>) {
    for elem in elements {
        match elem {
            DisplayElement::Fill { path, .. } | DisplayElement::Stroke { path, .. } => {
                out.extend_from_slice(&path.segments);
            }
            DisplayElement::PatternFill { params } => {
                out.extend_from_slice(&params.path.segments);
            }
            DisplayElement::Group { elements, .. } | DisplayElement::OcgGroup { elements, .. } => {
                collect_painted_segments(elements.elements(), out);
            }
            DisplayElement::SoftMasked { content, .. } => {
                collect_painted_segments(content.elements(), out);
            }
            _ => {}
        }
    }
}

/// Measure total string width without rendering.
fn measure_string_width(ctx: &mut Context, bytes: &[u8]) -> Result<(f64, f64), PsError> {
    let font_obj = ctx.gstate.current_font.ok_or(PsError::InvalidFont)?;
    let font_entity_id = match font_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::InvalidFont),
    };
    let font_type = ctx
        .dicts
        .get(font_entity_id, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);
    if font_type == 2 {
        return measure_string_width_type2(ctx, font_entity_id, bytes);
    }
    if is_cidfont(ctx, font_entity_id) {
        let (_, wmode, code) = cshow_cid(ctx)?;
        let cid = code.cid_selector();
        return measure_cid_run(ctx, font_entity_id, wmode, &Matrix::identity(), &[cid]);
    }
    if font_type == 0 || font_type == 42 {
        return as_root(ctx, font_type == 0, |ctx| {
            measure_string_width_composite(ctx, font_entity_id, bytes)
        });
    }
    if font_type == 3 {
        return measure_string_width_type3(ctx, bytes);
    }

    let info = get_font_info(ctx)?;
    let subrs = get_subrs(ctx, &info);
    let font_entity_for_cache = info.font_entity;

    let mut total_wx = 0.0;
    let mut total_wy = 0.0;

    for &byte in bytes {
        let glyph_name_obj = ctx.arrays.get_element(info.encoding_entity, byte as u32);
        let glyph_name_id = match glyph_name_obj.value {
            PsValue::Name(id) => id,
            _ => continue,
        };

        // Check glyph cache for width
        let cached_width = ctx
            .glyph_caches
            .get(&font_entity_for_cache)
            .and_then(|gc| gc.by_name.get(&glyph_name_id))
            .map(|cg| (cg.width_x, cg.width_y));

        let (width_x, width_y) = if let Some(w) = cached_width {
            w
        } else {
            let cs_key = DictKey::Name(glyph_name_id);
            let cs_obj = match ctx.dicts.get(info.charstrings_entity, &cs_key) {
                Some(obj) => obj,
                None => continue,
            };

            let (cs_entity, cs_start, cs_len) = match cs_obj.value {
                PsValue::String { entity, start, len } => (entity, start, len),
                _ => continue,
            };

            let cs_bytes = ctx.strings.get(cs_entity, cs_start, cs_len).to_vec();

            // Execute with width_only=false so we cache the full path
            // (stringwidth often precedes charpath/show on the same glyphs)
            let result = run_type1_charstring(ctx, &info, &subrs, &cs_bytes)
                .map_err(|_| PsError::InvalidFont)?;

            let cache = ctx.glyph_caches.entry(font_entity_for_cache).or_default();
            cache
                .by_name
                .entry(glyph_name_id)
                .or_insert_with(|| CachedGlyph {
                    segments: Arc::new(result.path.segments),
                    width_x: result.width_x,
                    width_y: result.width_y,
                });
            (result.width_x, result.width_y)
        };

        let (wx, wy) = if let Some(metrics_wx) = get_metrics_width(ctx, &info, glyph_name_id, byte)
        {
            info.font_matrix.transform_delta(metrics_wx, 0.0)
        } else {
            info.font_matrix.transform_delta(width_x, width_y)
        };
        total_wx += wx;
        total_wy += wy;
    }

    Ok((total_wx, total_wy))
}

/// Render glyph outlines to the current path (for charpath).
///
/// Glyph paths are built in user space via FontMatrix, then transformed through CTM
/// to device space before appending to `ctx.gstate.path`.
fn render_charpath(ctx: &mut Context, bytes: &[u8]) -> Result<(), PsError> {
    let font_obj = ctx.gstate.current_font.ok_or(PsError::InvalidFont)?;
    let font_entity_id = match font_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::InvalidFont),
    };
    let font_type = ctx
        .dicts
        .get(font_entity_id, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);
    if font_type == 2 {
        return render_charpath_type2(ctx, font_entity_id, bytes);
    }
    if is_cidfont(ctx, font_entity_id) {
        let (_, wmode, code) = cshow_cid(ctx)?;
        let cid = code.cid_selector();
        return charpath_cid_run(ctx, font_entity_id, wmode, &Matrix::identity(), &[cid]);
    }
    if font_type == 0 || font_type == 42 {
        return as_root(ctx, font_type == 0, |ctx| {
            render_charpath_composite(ctx, font_entity_id, bytes)
        });
    }
    if font_type == 3 {
        // No character can equal -1, so no widthshow adjustment applies.
        return render_show_type3(ctx, bytes, 0.0, 0.0, -1, 0.0, 0.0, true);
    }

    let info = get_font_info(ctx)?;
    let subrs = get_subrs(ctx, &info);
    let font_entity_for_cache = info.font_entity;

    // Inverse-transform device-space current_point to user space
    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);

    let ctm = ctx.gstate.ctm;

    for &byte in bytes {
        let glyph_name_obj = ctx.arrays.get_element(info.encoding_entity, byte as u32);
        let glyph_name_id = match glyph_name_obj.value {
            PsValue::Name(id) => id,
            _ => continue,
        };

        // Check glyph cache
        let cached = ctx
            .glyph_caches
            .get(&font_entity_for_cache)
            .and_then(|gc| gc.by_name.get(&glyph_name_id))
            .cloned();

        let (segments, width_x, width_y) = if let Some(cg) = cached {
            (cg.segments, cg.width_x, cg.width_y)
        } else {
            let cs_key = DictKey::Name(glyph_name_id);
            let cs_obj = match ctx.dicts.get(info.charstrings_entity, &cs_key) {
                Some(obj) => obj,
                None => continue,
            };

            let (cs_entity, cs_start, cs_len) = match cs_obj.value {
                PsValue::String { entity, start, len } => (entity, start, len),
                _ => continue,
            };

            let cs_bytes = ctx.strings.get(cs_entity, cs_start, cs_len).to_vec();

            let result = run_type1_charstring(ctx, &info, &subrs, &cs_bytes)
                .map_err(|_| PsError::InvalidFont)?;

            let segments = Arc::new(result.path.segments);
            let cache = ctx.glyph_caches.entry(font_entity_for_cache).or_default();
            cache.by_name.insert(
                glyph_name_id,
                CachedGlyph {
                    segments: Arc::clone(&segments),
                    width_x: result.width_x,
                    width_y: result.width_y,
                },
            );
            (segments, result.width_x, result.width_y)
        };

        // Append device-space glyph path to current path
        if !segments.is_empty() {
            let user_path = transform_segments(&segments, &info.font_matrix, cur_x, cur_y);
            let device_path = ctm_transform_path(&user_path, &ctm);
            // Per PLRM: consecutive movetos replace the previous one.
            // If the glyph path starts with MoveTo and the current path's last
            // segment is also a bare MoveTo, replace it instead of appending.
            let mut segs_iter = device_path.segments.into_iter();
            if let Some(first_seg) = segs_iter.next() {
                if let PathSegment::MoveTo(x, y) = first_seg {
                    crate::path_ops::path_moveto(&mut ctx.gstate.path, x, y);
                } else {
                    ctx.gstate.path.segments.push(first_seg);
                }
                ctx.gstate.path.segments.extend(segs_iter);
            }
        }

        let (wx, wy) = info.font_matrix.transform_delta(width_x, width_y);
        cur_x += wx;
        cur_y += wy;
    }

    // Transform final user-space position to device-space current_point
    let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
    ctx.gstate.current_point = Some((dev_x, dev_y));
    Ok(())
}

/// Measure string width for a Type 3 font.
///
/// A Type 3 font has no width table to consult: the only way to learn a
/// glyph's width is to run its build procedure and see what it hands
/// `setcachedevice`/`setcharwidth`. The procedure runs inside a
/// gsave/grestore and any marks it makes are taken back off the display list,
/// so measuring paints nothing (PLRM: `stringwidth` does not mark the page).
///
/// Unlike the show path this needs no current point, because `stringwidth`
/// returns a displacement rather than moving anything.
fn measure_string_width_type3(ctx: &mut Context, bytes: &[u8]) -> Result<(f64, f64), PsError> {
    let glyphs: Vec<ProcGlyph> = bytes
        .iter()
        .map(|&code| ProcGlyph::of_code(ctx, code))
        .collect();
    measure_proc_glyphs(ctx, &glyphs, false)
}

/// The width of CIDs `cids` in CIDFont `cidfont_entity`, a descendant of a
/// Type 0 font whose `FontMatrix` is `type0_fm`, in user space.
fn measure_cid_run(
    ctx: &mut Context,
    cidfont_entity: EntityId,
    wmode: i32,
    type0_fm: &Matrix,
    cids: &[i32],
) -> Result<(f64, f64), PsError> {
    if is_proc_cidfont(ctx, cidfont_entity) {
        let glyphs: Vec<ProcGlyph> = cids.iter().map(|&cid| ProcGlyph::Cid(cid)).collect();
        let (wx, wy) = in_descendant(ctx, PsObject::dict(cidfont_entity), type0_fm, |ctx| {
            measure_proc_glyphs(ctx, &glyphs, wmode == 1)
        })?;
        return Ok(type0_fm.transform_delta(wx, wy));
    }
    let cidfont_fm = read_font_matrix(ctx, cidfont_entity);

    let has_sfnts = ctx
        .names
        .find(b"sfnts")
        .and_then(|id| ctx.dicts.get(cidfont_entity, &DictKey::Name(id)))
        .is_some();

    let mut total_wx = 0.0;
    let mut total_wy = 0.0;
    let cid_metrics = CidMetrics::of(ctx, cidfont_entity, wmode);

    if has_sfnts {
        // TrueType CIDFont
        let tt = TrueTypeCid::of(ctx, cidfont_entity);
        let em_scale = Matrix::scale(1.0 / tt.upm, 1.0 / tt.upm);
        let combined_fm = type0_fm.multiply(&cidfont_fm).multiply(&em_scale);

        for cid in cids {
            // The outline only matters to a CDevProc.
            let (advance, outline) = if cid_metrics.cdevproc.is_some() {
                let glyph = tt.glyph(ctx, cidfont_entity, *cid);
                (glyph.width_x, glyph.segments)
            } else {
                (tt.advance(ctx, *cid), Default::default())
            };
            let place = cid_metrics.place(ctx, *cid, (advance, 0.0), &outline, tt.upm)?;
            let (wx, wy) = place.advance(&combined_fm);
            total_wx += wx;
            total_wy += wy;
        }
    } else {
        // CIDFontType 0 (CFF or Type 1 charstrings)
        let source = CidGlyphSource::of(ctx, cidfont_entity).ok().flatten();

        let combined_fm = type0_fm.multiply(&cidfont_fm);
        let dw = ctx
            .names
            .find(b"DW")
            .and_then(|id| ctx.dicts.get(cidfont_entity, &DictKey::Name(id)))
            .and_then(|obj| obj.as_i32())
            .unwrap_or(1000);

        for cid in cids {
            let glyph = match &source {
                Some(source) => source.glyph(ctx, cidfont_entity, *cid).ok().flatten(),
                None => None,
            };
            let (width, outline) = glyph.map_or(((dw as f64, 0.0), Default::default()), |g| {
                ((g.width_x, g.width_y), g.segments)
            });
            let place = cid_metrics.place(ctx, *cid, width, &outline, 1.0)?;
            let (wx, wy) = place.advance(&combined_fm);
            total_wx += wx;
            total_wy += wy;
        }
    }
    Ok((total_wx, total_wy))
}

/// The width of `codes`, all mapped to base font `desc`, a descendant of a
/// Type 0 font whose `FontMatrix` is `type0_fm`, in user space: each run of
/// codes measured by the base font's own `stringwidth`, a glyph name by
/// showing it off the page.
fn measure_base_run(
    ctx: &mut Context,
    desc: PsObject,
    type0_fm: &Matrix,
    codes: &[ShownCode],
) -> Result<(f64, f64), PsError> {
    let PsValue::Dict(desc_entity) = desc.value else {
        return Err(PsError::InvalidFont);
    };
    let glyphs: Vec<BaseGlyph> = codes
        .iter()
        .map(|c| base_glyph(ctx, desc_entity, c))
        .collect();
    let (mut total_wx, mut total_wy) = (0.0, 0.0);
    for run in glyphs.chunk_by(|a, b| matches!((a, b), (BaseGlyph::Code(_), BaseGlyph::Code(_)))) {
        let (wx, wy) = match run[0] {
            BaseGlyph::Code(_) => {
                let bytes: Vec<u8> = run
                    .iter()
                    .filter_map(|g| match g {
                        BaseGlyph::Code(c) => Some(*c),
                        _ => None,
                    })
                    .collect();
                let saved = ctx.gstate.current_font.replace(desc);
                let width = measure_string_width(ctx, &bytes);
                ctx.gstate.current_font = saved;
                width?
            }
            BaseGlyph::Name(name) => glyphshow_off_page(ctx, desc, desc_entity, name)?,
            BaseGlyph::Cid { code, cid } => {
                let saved = ctx.gstate.current_font.replace(desc);
                let width = with_pending_cid(ctx, cid, u32::from(code), |ctx| {
                    measure_string_width(ctx, &[code])
                });
                ctx.gstate.current_font = saved;
                width?
            }
        };
        total_wx += wx;
        total_wy += wy;
    }
    Ok(type0_fm.transform_delta(total_wx, total_wy))
}

/// The width of glyph `name` of base font `desc`, in the font's user space:
/// it is shown at the origin of an identity CTM and taken off the page
/// again, the text it records too.
fn glyphshow_off_page(
    ctx: &mut Context,
    desc: PsObject,
    desc_entity: EntityId,
    name: stet_core::object::NameId,
) -> Result<(f64, f64), PsError> {
    let saved_point = ctx.gstate.current_point.replace((0.0, 0.0));
    let saved_ctm = std::mem::replace(&mut ctx.gstate.ctm, Matrix::identity());
    let saved_font = ctx.gstate.current_font.replace(desc);
    let capture = ctx.text_capture.take();
    let dl_start = ctx.current_display_list().len();
    let result = render_glyphshow(ctx, desc_entity, name);
    let _ = ctx.current_display_list_mut().split_off(dl_start);
    let end = ctx.gstate.current_point;
    ctx.text_capture = capture;
    ctx.gstate.current_font = saved_font;
    ctx.gstate.ctm = saved_ctm;
    ctx.gstate.current_point = saved_point;
    result?;
    Ok(end.unwrap_or((0.0, 0.0)))
}

/// Measure string width for Type 0 (composite) and Type 42 (TrueType) fonts.
fn measure_string_width_composite(
    ctx: &mut Context,
    font_entity_id: EntityId,
    bytes: &[u8],
) -> Result<(f64, f64), PsError> {
    let font_type = ctx
        .dicts
        .get(font_entity_id, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);

    let type0_fm = read_font_matrix(ctx, font_entity_id);

    if font_type == 0 {
        let wmode = ctx
            .dicts
            .get(font_entity_id, &DictKey::Name(ctx.name_cache.n_wmode))
            .and_then(|o| o.as_i32())
            .unwrap_or(0);
        // Each run of codes measured by its own descendant.
        let codes = type0_codes(ctx, font_entity_id, bytes)?;
        let (mut total_wx, mut total_wy) = (0.0, 0.0);
        for run in codes.chunk_by(|a, b| a.target.font == b.target.font) {
            let (wx, wy) = match descendant(ctx, font_entity_id, run[0].target.font)? {
                Descendant::Cid(cidfont_entity) => {
                    let cids: Vec<i32> = run.iter().map(ShownCode::cid_selector).collect();
                    measure_cid_run(ctx, cidfont_entity, wmode, &type0_fm, &cids)?
                }
                Descendant::Base(base) => measure_base_run(ctx, base, &type0_fm, run)?,
            };
            total_wx += wx;
            total_wy += wy;
        }
        Ok((total_wx, total_wy))
    } else {
        // Type 42: simple TrueType font
        let font_data = concatenate_sfnts_array(ctx, font_entity_id);
        let upm = font_data
            .as_ref()
            .map(|fd| truetype::get_units_per_em(fd) as f64)
            .unwrap_or(1000.0);
        let em_scale = Matrix::scale(1.0 / upm, 1.0 / upm);
        let combined_fm = type0_fm.multiply(&em_scale);

        let cs_entity = ctx
            .dicts
            .get(
                font_entity_id,
                &DictKey::Name(ctx.name_cache.n_char_strings),
            )
            .and_then(|obj| match obj.value {
                PsValue::Dict(e) => Some(e),
                _ => None,
            });
        let enc_entity = ctx
            .dicts
            .get(font_entity_id, &DictKey::Name(ctx.name_cache.n_encoding))
            .and_then(|obj| match obj.value {
                PsValue::Array { entity, .. } => Some(entity),
                _ => None,
            });

        let mut total_wx = 0.0;
        let mut total_wy = 0.0;

        for &byte in bytes {
            if let (Some(enc_ent), Some(cs_ent), Some(fd)) = (enc_entity, cs_entity, &font_data) {
                let glyph_name_obj = ctx.arrays.get_element(enc_ent, byte as u32);
                if let PsValue::Name(glyph_name_id) = glyph_name_obj.value
                    && let Some(gid_obj) = ctx.dicts.get(cs_ent, &DictKey::Name(glyph_name_id))
                {
                    let gid = gid_obj.as_i32().unwrap_or(0) as u16;
                    let advance = truetype::get_advance_width(fd, gid).unwrap_or(500);
                    let (wx, wy) = combined_fm.transform_delta(advance as f64, 0.0);
                    total_wx += wx;
                    total_wy += wy;
                    continue;
                }
            }
            // Fallback
            let (wx, _) = combined_fm.transform_delta(500.0, 0.0);
            total_wx += wx;
        }
        Ok((total_wx, total_wy))
    }
}

/// Append the outlines of CIDs `cids` in CIDFont `cidfont_entity`, a
/// descendant of a Type 0 font whose `FontMatrix` is `type0_fm`, to the
/// current path from the current point, and move the current point past
/// them.
fn charpath_cid_run(
    ctx: &mut Context,
    cidfont_entity: EntityId,
    wmode: i32,
    type0_fm: &Matrix,
    cids: &[i32],
) -> Result<(), PsError> {
    if is_proc_cidfont(ctx, cidfont_entity) {
        let glyphs: Vec<ProcGlyph> = cids.iter().map(|&cid| ProcGlyph::Cid(cid)).collect();
        return in_descendant(ctx, PsObject::dict(cidfont_entity), type0_fm, |ctx| {
            show_proc_glyphs(
                ctx,
                &glyphs,
                &NO_SPACING,
                true,
                wmode == 1,
                Default::default(),
            )
        });
    }
    let type0_fm = *type0_fm;
    let cidfont_fm = read_font_matrix(ctx, cidfont_entity);
    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);
    let ctm = ctx.gstate.ctm;
    let has_sfnts = ctx
        .names
        .find(b"sfnts")
        .and_then(|id| ctx.dicts.get(cidfont_entity, &DictKey::Name(id)))
        .is_some();
    let cid_metrics = CidMetrics::of(ctx, cidfont_entity, wmode);

    if has_sfnts {
        // TrueType CIDFont charpath
        let tt = TrueTypeCid::of(ctx, cidfont_entity);
        let em_scale = Matrix::scale(1.0 / tt.upm, 1.0 / tt.upm);
        let combined_fm = type0_fm.multiply(&cidfont_fm).multiply(&em_scale);

        for cid in cids {
            let glyph = tt.glyph(ctx, cidfont_entity, *cid);
            let place =
                cid_metrics.place(ctx, *cid, (glyph.width_x, 0.0), &glyph.segments, tt.upm)?;
            if !glyph.segments.is_empty() {
                // From origin 0 in vertical writing.
                let (gx, gy) = place.origin(&combined_fm, (cur_x, cur_y));
                let user_path = transform_segments(&glyph.segments, &combined_fm, gx, gy);
                let device_path = ctm_transform_path(&user_path, &ctm);
                append_path_to_current(&mut ctx.gstate.path, device_path);
            }

            let (wx, wy) = place.advance(&combined_fm);
            cur_x += wx;
            cur_y += wy;
        }
    } else {
        // CIDFontType 0 charpath (CFF or Type 1 charstrings)
        let source = CidGlyphSource::of(ctx, cidfont_entity)?.ok_or(PsError::InvalidFont)?;

        let combined_fm = type0_fm.multiply(&cidfont_fm);

        for cid in cids {
            if let Ok(Some(glyph)) = source.glyph(ctx, cidfont_entity, *cid) {
                let width = (glyph.width_x, glyph.width_y);
                let place = cid_metrics.place(ctx, *cid, width, &glyph.segments, 1.0)?;
                if !glyph.segments.is_empty() {
                    // From origin 0 in vertical writing.
                    let (gx, gy) = place.origin(&combined_fm, (cur_x, cur_y));
                    let user_path = transform_segments(&glyph.segments, &combined_fm, gx, gy);
                    let device_path = ctm_transform_path(&user_path, &ctm);
                    append_path_to_current(&mut ctx.gstate.path, device_path);
                }
                let (wx, wy) = place.advance(&combined_fm);
                cur_x += wx;
                cur_y += wy;
            }
        }
    }
    ctx.gstate.current_point = Some(ctm.transform_point(cur_x, cur_y));
    Ok(())
}

/// Append the outlines of `codes`, all mapped to base font `desc`, a
/// descendant of a Type 0 font whose `FontMatrix` is `type0_fm`, to the
/// current path, through the base font's own `charpath` (see
/// [`in_descendant`]). A glyph name is shown and its marks taken back as
/// its outline, as a Type 3 glyph's are.
fn charpath_base_run(
    ctx: &mut Context,
    desc: PsObject,
    type0_fm: &Matrix,
    codes: &[ShownCode],
) -> Result<(), PsError> {
    let PsValue::Dict(desc_entity) = desc.value else {
        return Err(PsError::InvalidFont);
    };
    let glyphs: Vec<BaseGlyph> = codes
        .iter()
        .map(|c| base_glyph(ctx, desc_entity, c))
        .collect();
    for run in glyphs.chunk_by(|a, b| matches!((a, b), (BaseGlyph::Code(_), BaseGlyph::Code(_)))) {
        match run[0] {
            BaseGlyph::Code(_) => {
                let bytes: Vec<u8> = run
                    .iter()
                    .filter_map(|g| match g {
                        BaseGlyph::Code(c) => Some(*c),
                        _ => None,
                    })
                    .collect();
                in_descendant(ctx, desc, type0_fm, |ctx| render_charpath(ctx, &bytes))?;
            }
            BaseGlyph::Cid { code, cid } => {
                in_descendant(ctx, desc, type0_fm, |ctx| {
                    with_pending_cid(ctx, cid, u32::from(code), |ctx| {
                        render_charpath(ctx, &[code])
                    })
                })?;
            }
            BaseGlyph::Name(name) => {
                let capture = ctx.text_capture.take();
                let dl_start = ctx.current_display_list().len();
                let result = in_descendant(ctx, desc, type0_fm, |ctx| {
                    render_glyphshow(ctx, desc_entity, name)
                });
                let marks = ctx.current_display_list_mut().split_off(dl_start);
                ctx.text_capture = capture;
                result?;
                append_charpath_outline(ctx, marks.elements());
            }
        }
    }
    Ok(())
}

/// Render charpath for Type 0 (composite) and Type 42 (TrueType) fonts.
fn render_charpath_composite(
    ctx: &mut Context,
    font_entity_id: EntityId,
    bytes: &[u8],
) -> Result<(), PsError> {
    let font_type = ctx
        .dicts
        .get(font_entity_id, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);

    let type0_fm = read_font_matrix(ctx, font_entity_id);

    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);
    let ctm = ctx.gstate.ctm;

    if font_type == 0 {
        let wmode = font_wmode(ctx, font_entity_id);
        // Inside a `cshow` procedure the character has already been mapped,
        // and the one-byte string the procedure hands back names the code,
        // not the CID. Take the CID that was selected for it, exactly as the
        // painting path does — `pdftops` builds its text clip path this way.
        if let Some(cid) = ctx.cshow_pending_cid.take() {
            let cidfont_entity = first_descendant(ctx, font_entity_id)?;
            return charpath_cid_run(ctx, cidfont_entity, wmode, &type0_fm, &[cid]);
        }
        // Each run of codes by its own descendant.
        let codes = type0_codes(ctx, font_entity_id, bytes)?;
        for run in codes.chunk_by(|a, b| a.target.font == b.target.font) {
            match descendant(ctx, font_entity_id, run[0].target.font)? {
                Descendant::Cid(cidfont_entity) => {
                    let cids: Vec<i32> = run.iter().map(ShownCode::cid_selector).collect();
                    charpath_cid_run(ctx, cidfont_entity, wmode, &type0_fm, &cids)?;
                }
                Descendant::Base(base) => charpath_base_run(ctx, base, &type0_fm, run)?,
            }
        }
        return Ok(());
    } else {
        // Type 42: simple TrueType font charpath
        let font_data = concatenate_sfnts_array(ctx, font_entity_id);
        let upm = font_data
            .as_ref()
            .map(|fd| truetype::get_units_per_em(fd) as f64)
            .unwrap_or(1000.0);
        let em_scale = Matrix::scale(1.0 / upm, 1.0 / upm);
        let combined_fm = type0_fm.multiply(&em_scale);

        let cs_entity = ctx
            .dicts
            .get(
                font_entity_id,
                &DictKey::Name(ctx.name_cache.n_char_strings),
            )
            .and_then(|obj| match obj.value {
                PsValue::Dict(e) => Some(e),
                _ => None,
            });
        let enc_entity = ctx
            .dicts
            .get(font_entity_id, &DictKey::Name(ctx.name_cache.n_encoding))
            .and_then(|obj| match obj.value {
                PsValue::Array { entity, .. } => Some(entity),
                _ => None,
            });

        for &byte in bytes {
            if let (Some(enc_ent), Some(cs_ent), Some(fd)) = (enc_entity, cs_entity, &font_data) {
                let glyph_name_obj = ctx.arrays.get_element(enc_ent, byte as u32);
                if let PsValue::Name(glyph_name_id) = glyph_name_obj.value
                    && let Some(gid_obj) = ctx.dicts.get(cs_ent, &DictKey::Name(glyph_name_id))
                {
                    let gid = gid_obj.as_i32().unwrap_or(0) as u16;
                    if let Some(glyf_bytes) = truetype::get_glyf_data(fd, gid)
                        && glyf_bytes.len() >= 10
                    {
                        let glyf_path = {
                            let fd_ref = Some(fd.as_slice());
                            let resolver = |gid: u16| -> Option<Vec<u8>> {
                                fd_ref.and_then(|fd| truetype::get_glyf_data(fd, gid))
                            };
                            truetype::parse_glyf_to_path(&glyf_bytes, &resolver)
                        };
                        if !glyf_path.is_empty() {
                            let user_path = transform_path(&glyf_path, &combined_fm, cur_x, cur_y);
                            let device_path = ctm_transform_path(&user_path, &ctm);
                            append_path_to_current(&mut ctx.gstate.path, device_path);
                        }
                    }
                    let advance = truetype::get_advance_width(fd, gid).unwrap_or(500);
                    let (wx, wy) = combined_fm.transform_delta(advance as f64, 0.0);
                    cur_x += wx;
                    cur_y += wy;
                    continue;
                }
            }
            // Fallback
            let (wx, _) = combined_fm.transform_delta(500.0, 0.0);
            cur_x += wx;
        }
    }

    let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
    ctx.gstate.current_point = Some((dev_x, dev_y));
    Ok(())
}

/// Append a glyph path to the current path, handling MoveTo properly.
fn append_path_to_current(current_path: &mut PsPath, glyph_path: PsPath) {
    let mut segs_iter = glyph_path.segments.into_iter();
    if let Some(first_seg) = segs_iter.next() {
        if let PathSegment::MoveTo(x, y) = first_seg {
            crate::path_ops::path_moveto(current_path, x, y);
        } else {
            current_path.segments.push(first_seg);
        }
        current_path.segments.extend(segs_iter);
    }
}

/// Displacement mode for xshow/yshow/xyshow.
enum DisplacementMode {
    /// xshow: one value per char (x displacement, y = 0)
    X,
    /// yshow: one value per char (y displacement, x = 0)
    Y,
    /// xyshow: two values per char (x, y displacement pair)
    XY,
}

/// Extract displacement values from an array or numstring.
fn extract_displacements(ctx: &Context, obj: &PsObject) -> Result<Vec<f64>, PsError> {
    match obj.value {
        PsValue::Array { entity, start, len } | PsValue::PackedArray { entity, start, len } => {
            let elems = ctx.arrays.get(entity, start, len);
            let mut values = Vec::with_capacity(len as usize);
            for elem in elems {
                values.push(elem.as_f64().ok_or(PsError::TypeCheck)?);
            }
            Ok(values)
        }
        PsValue::String { entity, start, len } => {
            // Encoded number string: whitespace-separated floats
            let bytes = ctx.strings.get(entity, start, len);
            let s = std::str::from_utf8(bytes).map_err(|_| PsError::TypeCheck)?;
            let values: Result<Vec<f64>, _> =
                s.split_whitespace().map(|w| w.parse::<f64>()).collect();
            values.map_err(|_| PsError::TypeCheck)
        }
        _ => Err(PsError::TypeCheck),
    }
}

/// Render glyphs with explicit per-character displacements (xshow/yshow/xyshow).
///
/// Like `render_show`, but instead of advancing by glyph width, advances by
/// the displacement values from the array. Displacements are in user space.
fn render_show_displaced(
    ctx: &mut Context,
    bytes: &[u8],
    displacements: &[f64],
    mode: DisplacementMode,
) -> Result<(), PsError> {
    // Check FontType for Type 2 dispatch
    let font_obj = ctx.gstate.current_font.ok_or(PsError::InvalidFont)?;
    let font_entity_check = match font_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::InvalidFont),
    };
    let font_type = ctx
        .dicts
        .get(
            font_entity_check,
            &DictKey::Name(ctx.name_cache.n_font_type),
        )
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);

    // Per-character Text emission happens inside each handler's character loop

    if is_cidfont(ctx, font_entity_check) {
        let (target, text_cidfont, wmode, code) =
            pending_cid_target(ctx, font_obj, font_entity_check)?;
        return show_cid_run_displaced(
            ctx,
            target,
            (font_entity_check, text_cidfont),
            wmode,
            &Matrix::identity(),
            &[code],
            (displacements, 0, &mode),
        );
    }
    if font_type == 2 {
        return render_show_displaced_type2(ctx, font_entity_check, bytes, displacements, mode);
    }
    if font_type == 0 || font_type == 42 {
        return as_root(ctx, font_type == 0, |ctx| {
            render_show_displaced_composite(ctx, font_entity_check, bytes, displacements, mode)
        });
    }
    if font_type == 3 {
        return render_show_displaced_type3(ctx, bytes, displacements, mode);
    }

    let info = get_font_info(ctx)?;
    let subrs = get_subrs(ctx, &info);
    let font_entity_for_cache = info.font_entity;

    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);

    let ctm = ctx.gstate.ctm;
    let (paint_type, stroke_width_dev) =
        get_paint_info(ctx, info.font_entity, &info.font_matrix, &ctm);

    for (i, &byte) in bytes.iter().enumerate() {
        // Emit per-character Text element for PDF (exact device-space position)
        let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
        emit_text_element(
            ctx,
            vec![byte],
            font_entity_check,
            font_type,
            Some((dev_x, dev_y)),
        );

        // Look up glyph name from encoding
        let glyph_name_obj = ctx.arrays.get_element(info.encoding_entity, byte as u32);
        let glyph_name_id = match glyph_name_obj.value {
            PsValue::Name(id) => id,
            _ => {
                advance_by_displacement(&mut cur_x, &mut cur_y, displacements, i, &mode);
                continue;
            }
        };

        // Render glyph (check cache first), keeping its width.
        let mut width = None;
        {
            let cached = ctx
                .glyph_caches
                .get(&font_entity_for_cache)
                .and_then(|gc| gc.by_name.get(&glyph_name_id))
                .cloned();

            if let Some(cg) = cached {
                width = Some((cg.width_x, cg.width_y));
                if !cg.segments.is_empty() {
                    let user_path =
                        transform_segments(&cg.segments, &info.font_matrix, cur_x, cur_y);
                    let device_path = ctm_transform_path(&user_path, &ctm);
                    push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
                }
            } else {
                let cs_key = DictKey::Name(glyph_name_id);
                if let Some(cs_obj) = ctx.dicts.get(info.charstrings_entity, &cs_key)
                    && let PsValue::String {
                        entity: cs_entity,
                        start: cs_start,
                        len: cs_len,
                    } = cs_obj.value
                {
                    let cs_bytes = ctx.strings.get(cs_entity, cs_start, cs_len).to_vec();
                    if let Ok(result) = run_type1_charstring(ctx, &info, &subrs, &cs_bytes) {
                        width = Some((result.width_x, result.width_y));
                        let segments = Arc::new(result.path.segments);
                        if !segments.is_empty() {
                            let user_path =
                                transform_segments(&segments, &info.font_matrix, cur_x, cur_y);
                            let device_path = ctm_transform_path(&user_path, &ctm);
                            push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
                        }
                        let cache = ctx.glyph_caches.entry(font_entity_for_cache).or_default();
                        cache.by_name.insert(
                            glyph_name_id,
                            CachedGlyph {
                                segments,
                                width_x: result.width_x,
                                width_y: result.width_y,
                            },
                        );
                    }
                }
            }
        }

        if let Some((width_x, width_y)) = width
            && ctx.text_capture.is_some()
        {
            let width = match get_metrics_width(ctx, &info, glyph_name_id, byte) {
                Some(metrics_wx) => info.font_matrix.transform_delta(metrics_wx, 0.0),
                None => info.font_matrix.transform_delta(width_x, width_y),
            };
            text_record::record_glyph(
                ctx,
                text_record::Glyph {
                    font: info.font_entity,
                    glyph_space: info.font_matrix,
                    metrics: text_record::GlyphMetrics::FontBBox,
                    code: byte as u32,
                    text: text_record::GlyphText::Name(glyph_name_id),
                    origin: (cur_x, cur_y),
                    width,
                    vertical: false,
                },
            );
        }

        // Advance by custom displacement (overrides glyph width)
        advance_by_displacement(&mut cur_x, &mut cur_y, displacements, i, &mode);
    }

    let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
    ctx.gstate.current_point = Some((dev_x, dev_y));
    Ok(())
}

/// Like `render_show_displaced`, but for Type 2 (CFF) fonts.
fn render_show_displaced_type2(
    ctx: &mut Context,
    font_entity: EntityId,
    bytes: &[u8],
    displacements: &[f64],
    mode: DisplacementMode,
) -> Result<(), PsError> {
    let info = get_type2_info(ctx, font_entity)?;

    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);
    let ctm = ctx.gstate.ctm;
    let (paint_type, stroke_width_dev) = get_paint_info(ctx, font_entity, &info.font_matrix, &ctm);

    for (i, &byte) in bytes.iter().enumerate() {
        let glyph_name_obj = ctx.arrays.get_element(info.encoding_entity, byte as u32);
        let glyph_name_id = match glyph_name_obj.value {
            PsValue::Name(id) => id,
            _ => {
                advance_by_displacement(&mut cur_x, &mut cur_y, displacements, i, &mode);
                continue;
            }
        };

        // Render glyph (check cache first), keeping its width.
        let mut width = None;
        {
            let cached = ctx
                .glyph_caches
                .get(&font_entity)
                .and_then(|gc| gc.by_name.get(&glyph_name_id))
                .cloned();

            if let Some(cg) = cached {
                width = Some((cg.width_x, cg.width_y));
                if !cg.segments.is_empty() {
                    let user_path =
                        transform_segments(&cg.segments, &info.font_matrix, cur_x, cur_y);
                    let device_path = ctm_transform_path(&user_path, &ctm);
                    push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
                }
            } else {
                let cs_key = DictKey::Name(glyph_name_id);
                if let Some(cs_obj) = ctx.dicts.get(info.charstrings_entity, &cs_key)
                    && let PsValue::String {
                        entity: cs_entity,
                        start: cs_start,
                        len: cs_len,
                    } = cs_obj.value
                {
                    let cs_bytes = ctx.strings.get(cs_entity, cs_start, cs_len).to_vec();
                    if let Ok(result) = type2_charstring::execute_type2_charstring(
                        &cs_bytes,
                        &info.local_subrs,
                        &info.global_subrs,
                        info.default_width_x,
                        info.nominal_width_x,
                        false,
                    ) {
                        width = Some((result.width_x, result.width_y));
                        let segments = Arc::new(result.path.segments);
                        if !segments.is_empty() {
                            let user_path =
                                transform_segments(&segments, &info.font_matrix, cur_x, cur_y);
                            let device_path = ctm_transform_path(&user_path, &ctm);
                            push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
                        }
                        let cache = ctx.glyph_caches.entry(font_entity).or_default();
                        cache.by_name.insert(
                            glyph_name_id,
                            CachedGlyph {
                                segments,
                                width_x: result.width_x,
                                width_y: result.width_y,
                            },
                        );
                    }
                }
            }
        }

        if let Some((width_x, width_y)) = width
            && ctx.text_capture.is_some()
        {
            let metrics_width = info
                .metrics_entity
                .and_then(|m| get_metrics_width_type2(ctx, m, glyph_name_id, byte));
            let width = match metrics_width {
                Some(mw) => info.font_matrix.transform_delta(mw, 0.0),
                None => info.font_matrix.transform_delta(width_x, width_y),
            };
            text_record::record_glyph(
                ctx,
                text_record::Glyph {
                    font: font_entity,
                    glyph_space: info.font_matrix,
                    metrics: text_record::GlyphMetrics::FontBBox,
                    code: byte as u32,
                    text: text_record::GlyphText::Name(glyph_name_id),
                    origin: (cur_x, cur_y),
                    width,
                    vertical: false,
                },
            );
        }

        advance_by_displacement(&mut cur_x, &mut cur_y, displacements, i, &mode);
    }

    let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
    ctx.gstate.current_point = Some((dev_x, dev_y));
    Ok(())
}

/// Like `render_show_displaced`, but for Type 0 (composite) and Type 42 (TrueType) fonts.
fn render_show_displaced_composite(
    ctx: &mut Context,
    font_entity: EntityId,
    bytes: &[u8],
    displacements: &[f64],
    mode: DisplacementMode,
) -> Result<(), PsError> {
    let font_type = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_font_type))
        .and_then(|obj| obj.as_i32())
        .unwrap_or(1);

    let type0_fm = read_font_matrix(ctx, font_entity);

    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);
    let ctm = ctx.gstate.ctm;

    if font_type == 0 {
        // Each run of codes by its own descendant.
        ctx.gstate.current_point = Some(ctm.transform_point(cur_x, cur_y));
        let codes = type0_codes(ctx, font_entity, bytes)?;
        let wmode = font_wmode(ctx, font_entity);
        let mut first = 0;
        for run in codes.chunk_by(|a, b| a.target.font == b.target.font) {
            match descendant(ctx, font_entity, run[0].target.font)? {
                Descendant::Cid(cidfont_entity) => show_cid_run_displaced(
                    ctx,
                    (font_entity, run[0].target.font),
                    (cidfont_entity, cidfont_entity),
                    wmode,
                    &type0_fm,
                    run,
                    (displacements, first, &mode),
                )?,
                Descendant::Base(base) => {
                    let PsValue::Dict(base_entity) = base.value else {
                        return Err(PsError::InvalidFont);
                    };
                    for (k, c) in run.iter().enumerate() {
                        // Drawn as the base font draws it, then placed by
                        // its displacement, which is user space.
                        let start = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
                        let glyph = base_glyph(ctx, base_entity, c);
                        with_composite_codes(ctx, std::slice::from_ref(c), |ctx| {
                            in_descendant(ctx, base, &type0_fm, |ctx| match glyph {
                                BaseGlyph::Code(code) => {
                                    render_show(ctx, &[code], 0.0, 0.0, -1, 0.0, 0.0)
                                }
                                BaseGlyph::Name(name) => render_glyphshow(ctx, base_entity, name),
                                BaseGlyph::Cid { code, cid } => {
                                    with_pending_cid(ctx, cid, c.code, |ctx| {
                                        render_show(ctx, &[code], 0.0, 0.0, -1, 0.0, 0.0)
                                    })
                                }
                            })
                        })?;
                        let (mut x, mut y) = ictm.transform_point(start.0, start.1);
                        advance_by_displacement(&mut x, &mut y, displacements, first + k, &mode);
                        ctx.gstate.current_point = Some(ctm.transform_point(x, y));
                    }
                }
            }
            first += run.len();
        }
        return Ok(());
    } else {
        // Type 42: simple TrueType font
        let font_data = concatenate_sfnts_array(ctx, font_entity);
        let upm = font_data
            .as_ref()
            .map(|fd| truetype::get_units_per_em(fd) as f64)
            .unwrap_or(1000.0);
        let em_scale = Matrix::scale(1.0 / upm, 1.0 / upm);
        let combined_fm = type0_fm.multiply(&em_scale);
        let (paint_type, stroke_width_dev) = get_paint_info(ctx, font_entity, &combined_fm, &ctm);

        // Get GlyphDirectory dict (PScript5.dll stores per-glyph data here
        // instead of in the sfnts glyf table)
        let gd_name = ctx.names.intern(b"GlyphDirectory");
        let glyph_dir_entity = ctx
            .dicts
            .get(font_entity, &DictKey::Name(gd_name))
            .and_then(|obj| match obj.value {
                PsValue::Dict(e) => Some(e),
                _ => None,
            });

        let cs_entity = ctx
            .dicts
            .get(font_entity, &DictKey::Name(ctx.name_cache.n_char_strings))
            .and_then(|obj| match obj.value {
                PsValue::Dict(e) => Some(e),
                _ => None,
            });
        let enc_entity = ctx
            .dicts
            .get(font_entity, &DictKey::Name(ctx.name_cache.n_encoding))
            .and_then(|obj| match obj.value {
                PsValue::Array { entity, .. } => Some(entity),
                _ => None,
            });

        for (i, &byte) in bytes.iter().enumerate() {
            // Emit per-character Text element with device-space position
            let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
            emit_text_element(
                ctx,
                vec![byte],
                font_entity,
                font_type,
                Some((dev_x, dev_y)),
            );

            if let (Some(enc_ent), Some(cs_ent)) = (enc_entity, cs_entity) {
                let glyph_name_obj = ctx.arrays.get_element(enc_ent, byte as u32);
                if let PsValue::Name(glyph_name_id) = glyph_name_obj.value
                    && let Some(gid_obj) = ctx.dicts.get(cs_ent, &DictKey::Name(glyph_name_id))
                {
                    let gid = gid_obj.as_i32().unwrap_or(0) as u16;

                    if ctx.text_capture.is_some() {
                        let w0 = font_data
                            .as_ref()
                            .and_then(|fd| truetype::get_advance_width(fd, gid))
                            .unwrap_or(500);
                        text_record::record_glyph(
                            ctx,
                            text_record::Glyph {
                                font: font_entity,
                                glyph_space: combined_fm,
                                metrics: text_record::truetype_metrics(font_data.as_deref()),
                                code: byte as u32,
                                text: text_record::GlyphText::Name(glyph_name_id),
                                origin: (cur_x, cur_y),
                                width: combined_fm.transform_delta(w0 as f64, 0.0),
                                vertical: false,
                            },
                        );
                    }

                    // Get glyf data: try GlyphDirectory first, then sfnts
                    let glyf_bytes = if let Some(gd_entity) = glyph_dir_entity {
                        ctx.dicts
                            .get(gd_entity, &DictKey::Int(gid as i64))
                            .and_then(|obj| match obj.value {
                                PsValue::String { entity, start, len } => {
                                    Some(ctx.strings.get(entity, start, len).to_vec())
                                }
                                _ => None,
                            })
                    } else {
                        font_data
                            .as_ref()
                            .and_then(|fd| truetype::get_glyf_data(fd, gid))
                    };

                    if let Some(ref glyf_bytes) = glyf_bytes
                        && glyf_bytes.len() >= 10
                    {
                        let glyf_path = {
                            let dicts = &ctx.dicts;
                            let strings = &ctx.strings;
                            let gd = glyph_dir_entity;
                            let fd_ref = font_data.as_deref();
                            let resolver = |gid: u16| -> Option<Vec<u8>> {
                                if let Some(gd_entity) = gd {
                                    let key = DictKey::Int(gid as i64);
                                    if let Some(obj) = dicts.get(gd_entity, &key)
                                        && let PsValue::String { entity, start, len } = obj.value
                                    {
                                        return Some(strings.get(entity, start, len).to_vec());
                                    }
                                }
                                fd_ref.and_then(|fd| truetype::get_glyf_data(fd, gid))
                            };
                            truetype::parse_glyf_to_path(glyf_bytes, &resolver)
                        };
                        if !glyf_path.is_empty() {
                            let user_path = transform_path(&glyf_path, &combined_fm, cur_x, cur_y);
                            let device_path = ctm_transform_path(&user_path, &ctm);
                            push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
                        }
                    }
                }
            }
            advance_by_displacement(&mut cur_x, &mut cur_y, displacements, i, &mode);
        }
    }

    let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
    ctx.gstate.current_point = Some((dev_x, dev_y));
    Ok(())
}

/// Show `codes`, all mapped to CIDFont `cidfont_entity`, descendant
/// `font_num` of Type 0 font `font_entity`, from the current point, each
/// placed by its displacement: `displacements` from index `first`, read as
/// `mode` says (`xshow`, `yshow`, `xyshow`).
fn show_cid_run_displaced(
    ctx: &mut Context,
    (font_entity, font_num): (EntityId, usize),
    (cidfont_entity, text_cidfont): (EntityId, EntityId),
    wmode: i32,
    type0_fm: &Matrix,
    codes: &[ShownCode],
    (displacements, first, mode): (&[f64], usize, &DisplacementMode),
) -> Result<(), PsError> {
    if is_proc_cidfont(ctx, cidfont_entity) {
        // Each glyph as it is shown, then placed by its displacement,
        // which is user space.
        let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
        for (k, c) in codes.iter().enumerate() {
            let start = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
            show_proc_cid_run(
                ctx,
                (font_entity, cidfont_entity, text_cidfont),
                wmode,
                type0_fm,
                std::slice::from_ref(c),
                &NO_SPACING,
            )?;
            let (mut x, mut y) = ictm.transform_point(start.0, start.1);
            advance_by_displacement(&mut x, &mut y, displacements, first + k, mode);
            ctx.gstate.current_point = Some(ctx.gstate.ctm.transform_point(x, y));
        }
        return Ok(());
    }
    let (text_font, text_fm) = cid_text_font(ctx, font_entity, font_num, text_cidfont)?;
    let type0_fm = *type0_fm;
    let (dev_cpx, dev_cpy) = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    let (mut cur_x, mut cur_y) = ictm.transform_point(dev_cpx, dev_cpy);
    let ctm = ctx.gstate.ctm;
    let cidfont_fm = read_font_matrix(ctx, cidfont_entity);
    let cids: Vec<i32> = codes.iter().map(ShownCode::cid_selector).collect();
    let cid_metrics = CidMetrics::of(ctx, cidfont_entity, wmode);
    let recording = if ctx.text_capture.is_some() {
        CidRecording {
            codes: codes.iter().map(|c| c.code).collect(),
            text: text_record::cid_text_source(ctx, font_entity, cidfont_entity),
        }
    } else {
        CidRecording::default()
    };

    let has_sfnts = ctx
        .names
        .find(b"sfnts")
        .and_then(|id| ctx.dicts.get(cidfont_entity, &DictKey::Name(id)))
        .is_some();

    if has_sfnts {
        // TrueType CIDFont
        let tt = TrueTypeCid::of(ctx, cidfont_entity);
        let upm = tt.upm;
        let em_scale = Matrix::scale(1.0 / upm, 1.0 / upm);
        let combined_fm = type0_fm.multiply(&cidfont_fm).multiply(&em_scale);
        let (paint_type, stroke_width_dev) =
            get_paint_info(ctx, cidfont_entity, &combined_fm, &ctm);

        for (i, cid) in cids.iter().enumerate() {
            // Emit per-character Text element with device-space position
            let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
            let cid_bytes = vec![(*cid >> 8) as u8, (*cid & 0xFF) as u8];
            emit_text_element_with_fm(ctx, cid_bytes, text_font, 0, Some((dev_x, dev_y)), text_fm);

            let glyph = tt.glyph(ctx, cidfont_entity, *cid);
            let place = cid_metrics.place(ctx, *cid, (glyph.width_x, 0.0), &glyph.segments, upm)?;
            if !glyph.segments.is_empty() {
                // From origin 0 in vertical writing.
                let (gx, gy) = place.origin(&combined_fm, (cur_x, cur_y));
                let user_path = transform_segments(&glyph.segments, &combined_fm, gx, gy);
                let device_path = ctm_transform_path(&user_path, &ctm);
                push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
            }

            if ctx.text_capture.is_some() {
                let metrics = if place.vertical {
                    text_record::GlyphMetrics::Given {
                        ascent: upm / 2.0,
                        descent: -upm / 2.0,
                    }
                } else {
                    text_record::truetype_metrics(tt.font_data.as_deref())
                };
                record_cid_glyph(
                    ctx,
                    cidfont_entity,
                    &combined_fm,
                    metrics,
                    &recording,
                    (i, *cid),
                    (cur_x, cur_y),
                    place.advance(&combined_fm),
                    place.vertical,
                );
            }

            advance_by_displacement(&mut cur_x, &mut cur_y, displacements, first + i, mode);
        }
    } else {
        // CIDFontType 0 (CFF or Type 1 charstrings)
        let source = CidGlyphSource::of(ctx, cidfont_entity).ok().flatten();
        let combined_fm = type0_fm.multiply(&cidfont_fm);
        let (paint_type, stroke_width_dev) =
            get_paint_info(ctx, cidfont_entity, &combined_fm, &ctm);

        for (i, cid) in cids.iter().enumerate() {
            // Emit per-character Text element with device-space position
            let (dev_x, dev_y) = ctm.transform_point(cur_x, cur_y);
            let cid_bytes = vec![(*cid >> 8) as u8, (*cid & 0xFF) as u8];
            emit_text_element_with_fm(ctx, cid_bytes, text_font, 0, Some((dev_x, dev_y)), text_fm);

            let glyph = match &source {
                Some(source) => source.glyph(ctx, cidfont_entity, *cid).ok().flatten(),
                None => None,
            };
            if let Some(glyph) = glyph {
                let width = (glyph.width_x, glyph.width_y);
                let place = cid_metrics.place(ctx, *cid, width, &glyph.segments, 1.0)?;
                if !glyph.segments.is_empty() {
                    // From origin 0 in vertical writing.
                    let (gx, gy) = place.origin(&combined_fm, (cur_x, cur_y));
                    let user_path = transform_segments(&glyph.segments, &combined_fm, gx, gy);
                    let device_path = ctm_transform_path(&user_path, &ctm);
                    push_glyph_element(ctx, device_path, paint_type, stroke_width_dev);
                }
                let metrics = if place.vertical {
                    text_record::GlyphMetrics::Given {
                        ascent: 500.0,
                        descent: -500.0,
                    }
                } else {
                    text_record::GlyphMetrics::FontBBox
                };
                record_cid_glyph(
                    ctx,
                    cidfont_entity,
                    &combined_fm,
                    metrics,
                    &recording,
                    (i, *cid),
                    (cur_x, cur_y),
                    place.advance(&combined_fm),
                    place.vertical,
                );
            }
            advance_by_displacement(&mut cur_x, &mut cur_y, displacements, first + i, mode);
        }
    }
    ctx.gstate.current_point = Some(ctm.transform_point(cur_x, cur_y));
    Ok(())
}

/// Render displaced show for Type 3 fonts (BuildChar-based).
/// Each character is rendered through its BuildChar procedure, but advancement
/// uses the displacement values instead of the glyph width.
fn render_show_displaced_type3(
    ctx: &mut Context,
    bytes: &[u8],
    displacements: &[f64],
    mode: DisplacementMode,
) -> Result<(), PsError> {
    let ictm = ctx.gstate.ctm.invert().ok_or(PsError::UndefinedResult)?;
    for (i, &byte) in bytes.iter().enumerate() {
        let start = ctx.gstate.current_point.ok_or(PsError::NoCurrentPoint)?;
        let glyph = ProcGlyph::of_code(ctx, byte);
        show_proc_glyphs(
            ctx,
            &[glyph],
            &NO_SPACING,
            false,
            false,
            text_record::CidText::default(),
        )?;
        // Advance by displacement instead of glyph width
        let (mut x, mut y) = ictm.transform_point(start.0, start.1);
        advance_by_displacement(&mut x, &mut y, displacements, i, &mode);
        ctx.gstate.current_point = Some(ctx.gstate.ctm.transform_point(x, y));
    }
    Ok(())
}

/// Advance current position by the displacement for character at index `i`.
fn advance_by_displacement(
    cur_x: &mut f64,
    cur_y: &mut f64,
    displacements: &[f64],
    i: usize,
    mode: &DisplacementMode,
) {
    match mode {
        DisplacementMode::X => {
            if let Some(&dx) = displacements.get(i) {
                *cur_x += dx;
            }
        }
        DisplacementMode::Y => {
            if let Some(&dy) = displacements.get(i) {
                *cur_y += dy;
            }
        }
        DisplacementMode::XY => {
            if let Some(&dx) = displacements.get(i * 2) {
                *cur_x += dx;
            }
            if let Some(&dy) = displacements.get(i * 2 + 1) {
                *cur_y += dy;
            }
        }
    }
}

/// Push a glyph path to the display list as either Fill (PaintType 0) or Stroke (PaintType 2).
/// Emit a Text display element for a show operation.
///
/// The PDF device uses these for BT/ET/Tf/Tj operators; the rasterizer ignores them.
/// Called for Type 1, Type 2 (CFF), Type 0 (composite), and Type 42 fonts.
/// NOT called for Type 3 fonts (which can't be embedded in PDF).
/// Extract the best font name for a Text display element.
///
/// For Type 0 fonts, navigates to FDepVector[0] to get the CIDFont name.
/// For other font types, reads FontName directly from the font dict.
fn get_font_name_for_text(ctx: &Context, font_entity: EntityId, font_type: i32) -> Vec<u8> {
    // Try FontName on the font dict itself first
    let direct_name = ctx
        .dicts
        .get(font_entity, &DictKey::Name(ctx.name_cache.n_font_name))
        .and_then(|obj| match obj.value {
            PsValue::Name(id) => Some(ctx.names.get_bytes(id).to_vec()),
            _ => None,
        });

    if font_type == 0 {
        // For Type 0, try to get a better name from the CIDFont descendant
        if let Some(fdep_name) = ctx.names.find(b"FDepVector")
            && let Some(fdep_obj) = ctx.dicts.get(font_entity, &DictKey::Name(fdep_name))
            && let PsValue::Array { entity, start, .. } = fdep_obj.value
        {
            let cidfont_obj = ctx.arrays.get_element(entity, start);
            if let PsValue::Dict(cid_entity) = cidfont_obj.value {
                // Try CIDFontName first, then FontName
                if let Some(cid_fn_name) = ctx.names.find(b"CIDFontName")
                    && let Some(obj) = ctx.dicts.get(cid_entity, &DictKey::Name(cid_fn_name))
                    && let PsValue::Name(id) = obj.value
                {
                    return ctx.names.get_bytes(id).to_vec();
                }
                if let Some(obj) = ctx
                    .dicts
                    .get(cid_entity, &DictKey::Name(ctx.name_cache.n_font_name))
                    && let PsValue::Name(id) = obj.value
                {
                    return ctx.names.get_bytes(id).to_vec();
                }
            }
        }
    }

    direct_name.unwrap_or_else(|| b"Unknown".to_vec())
}

/// Emit a Text display element for the PDF device.
///
/// `device_pos`: explicit device-space position. If None, uses ctx.gstate.current_point.
fn emit_text_element(
    ctx: &mut Context,
    text: Vec<u8>,
    font_entity: EntityId,
    font_type: i32,
    device_pos: Option<(f64, f64)>,
) {
    emit_text_element_with_fm(ctx, text, font_entity, font_type, device_pos, None);
}

/// Emit a Text display element with an optional pre-composed font matrix override.
///
/// When `override_fm` is Some, it is used instead of reading FontMatrix from the font dict.
/// This is needed for FMapType composite fonts where the effective matrix is
/// descendant_FM × type0_FM but we track via the descendant entity.
fn emit_text_element_with_fm(
    ctx: &mut Context,
    text: Vec<u8>,
    font_entity: EntityId,
    font_type: i32,
    device_pos: Option<(f64, f64)>,
    override_fm: Option<Matrix>,
) {
    // Extract FontName — for Type 0, try CIDFont descendant's name
    let font_name = get_font_name_for_text(ctx, font_entity, font_type);

    // Read FontMatrix (or use override)
    let fm = override_fm.unwrap_or_else(|| read_font_matrix(ctx, font_entity));

    // Compute font_matrix scaled to point units.
    // Type 1/2: FontMatrix is [0.001 ...] → multiply by 1000 to get point-scale
    // Type 42/0: FontMatrix is [1 ...] identity → multiply by 1 (already in points after scalefont)
    let fm_scale = if font_type == 0 || font_type == 42 {
        1.0
    } else {
        1000.0
    };
    let font_matrix = [
        fm.a * fm_scale,
        fm.b * fm_scale,
        fm.c * fm_scale,
        fm.d * fm_scale,
        fm.tx * fm_scale,
        fm.ty * fm_scale,
    ];

    // Compute effective device-space font size:
    // point_size × sqrt(scale_x × scale_y)
    let point_size = fm.a * fm_scale;
    let ctm = ctx.gstate.ctm;
    let scale_x = (ctm.a * ctm.a + ctm.b * ctm.b).sqrt();
    let scale_y = (ctm.c * ctm.c + ctm.d * ctm.d).sqrt();
    let font_size = point_size * (scale_x * scale_y).sqrt();

    // Device-space position: explicit or from current_point
    let (start_x, start_y) =
        device_pos.unwrap_or_else(|| ctx.gstate.current_point.unwrap_or((0.0, 0.0)));

    // Get PaintType and stroke width for PaintType 2 (stroked) fonts
    let (paint_type, stroke_width) = get_paint_info(ctx, font_entity, &fm, &ctm);

    // Text painted with a pattern goes to the page as pattern-filled
    // outlines (see `push_glyph_element`). A text element can only name a
    // solid colour, and a device that writes text from it would lay that
    // colour under the pattern, showing through wherever the pattern leaves
    // gaps.
    if paint_type != 2 && ctx.gstate.current_pattern.is_some() {
        return;
    }

    // A device that reads the font after the page is sent (PDF output) gets
    // a copy taken before any `restore` can reclaim or revert it.
    let font_snapshot = ctx
        .device
        .as_ref()
        .is_some_and(|d| d.keeps_text_fonts())
        .then(|| ctx.font_snapshots.note_shown(font_entity));

    let params = TextParams {
        text,
        start_x,
        start_y,
        font_entity: font_entity.0,
        font_snapshot,
        font_name,
        font_type,
        font_size,
        color: ctx.gstate.color.clone(),
        ctm: [ctm.a, ctm.b, ctm.c, ctm.d, ctm.tx, ctm.ty],
        font_matrix,
        paint_type,
        stroke_width,
        spot_color: crate::paint_ops::capture_spot_color(ctx),
        icc_color: None,
        rendering_intent: ctx.gstate.rendering_intent,
        transfer: crate::paint_ops::capture_transfer_state(ctx),
        halftone: crate::paint_ops::capture_halftone_state(ctx),
        bg_ucr: crate::paint_ops::capture_bg_ucr_state(ctx),
        fill_opacity: ctx.gstate.fill_opacity,
        stroke_opacity: ctx.gstate.stroke_opacity,
        blend_mode: ctx.gstate.blend_mode,
        alpha_is_shape: ctx.gstate.alpha_is_shape,
        text_knockout: ctx.gstate.text_knockout,
    };
    ctx.current_display_list_mut().push(DisplayElement::Text {
        params: Box::new(params),
    });
}

fn push_glyph_element(
    ctx: &mut Context,
    device_path: PsPath,
    paint_type: i32,
    stroke_width_device: f64,
) {
    // A glyph painted with a pattern is the pattern seen through its outline.
    if paint_type != 2 && ctx.gstate.current_pattern.is_some() {
        crate::paint_ops::push_fill_element(ctx, device_path, FillRule::NonZeroWinding);
        return;
    }
    let paint = crate::paint_ops::capture_paint_color(ctx);
    let transfer = crate::paint_ops::capture_transfer_state(ctx);
    let halftone = crate::paint_ops::capture_halftone_state(ctx);
    let bg_ucr = crate::paint_ops::capture_bg_ucr_state(ctx);
    if paint_type == 2 {
        let params = StrokeParams {
            color: paint.color,
            line_width: stroke_width_device,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Round,
            miter_limit: 10.0,
            dash_pattern: DashPattern {
                array: Vec::new(),
                offset: 0.0,
            },
            ctm: Matrix::identity(),
            stroke_adjust: false,
            is_text_glyph: true,
            overprint: paint.overprint,
            overprint_mode: paint.overprint_mode,
            opm_paired: paint.opm_paired,
            painted_channels: paint.painted_channels,
            is_device_cmyk: paint.is_device_cmyk,
            spot_color: paint.spot_color,
            icc_color: None,
            rendering_intent: ctx.gstate.rendering_intent,
            transfer,
            halftone: halftone.clone(),
            bg_ucr: bg_ucr.clone(),
            alpha: ctx.gstate.stroke_opacity,
            blend_mode: ctx.gstate.blend_mode,
            alpha_is_shape: ctx.gstate.alpha_is_shape,
        };
        ctx.current_display_list_mut().push(DisplayElement::Stroke {
            path: device_path,
            params,
        });
    } else {
        let params = FillParams {
            color: paint.color,
            ctm: Matrix::identity(),
            fill_rule: FillRule::NonZeroWinding,
            is_text_glyph: true,
            overprint: paint.overprint,
            overprint_mode: paint.overprint_mode,
            opm_paired: paint.opm_paired,
            painted_channels: paint.painted_channels,
            is_device_cmyk: paint.is_device_cmyk,
            spot_color: paint.spot_color,
            icc_color: None,
            rendering_intent: ctx.gstate.rendering_intent,
            transfer,
            halftone,
            bg_ucr,
            alpha: ctx.gstate.fill_opacity,
            blend_mode: ctx.gstate.blend_mode,
            alpha_is_shape: ctx.gstate.alpha_is_shape,
        };
        ctx.current_display_list_mut().push(DisplayElement::Fill {
            path: device_path,
            params,
        });
    }
}

/// Read PaintType and StrokeWidth from a font dict, returning (paint_type, device_stroke_width).
/// StrokeWidth is transformed from glyph space through font_matrix and CTM to device space.
fn get_paint_info(
    ctx: &Context,
    font_dict: EntityId,
    font_matrix: &Matrix,
    ctm: &Matrix,
) -> (i32, f64) {
    let paint_type = ctx
        .dicts
        .get(font_dict, &DictKey::Name(ctx.name_cache.n_paint_type))
        .and_then(|o| o.as_i32())
        .unwrap_or(0);
    if paint_type != 2 {
        return (0, 0.0);
    }
    let stroke_width = ctx
        .dicts
        .get(font_dict, &DictKey::Name(ctx.name_cache.n_stroke_width))
        .and_then(|o| o.as_f64())
        .unwrap_or(0.0);
    // Transform StrokeWidth from glyph space → user space → device space
    let (sw_user, _) = font_matrix.transform_delta(stroke_width, 0.0);
    let ctm_scale = (ctm.a * ctm.a + ctm.b * ctm.b).sqrt();
    let sw_device = (sw_user * ctm_scale).abs();
    (2, sw_device)
}

/// Transform all points in a path through a matrix (e.g., CTM for user→device conversion).
fn ctm_transform_path(path: &PsPath, ctm: &Matrix) -> PsPath {
    ctm_transform_segments(&path.segments, ctm)
}

/// Transform path segments through a matrix, returning a new PsPath.
fn ctm_transform_segments(segments: &[PathSegment], ctm: &Matrix) -> PsPath {
    let mut result = PsPath::new();
    for seg in segments {
        match *seg {
            PathSegment::MoveTo(x, y) => {
                let (tx, ty) = ctm.transform_point(x, y);
                result.segments.push(PathSegment::MoveTo(tx, ty));
            }
            PathSegment::LineTo(x, y) => {
                let (tx, ty) = ctm.transform_point(x, y);
                result.segments.push(PathSegment::LineTo(tx, ty));
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                let (tx1, ty1) = ctm.transform_point(x1, y1);
                let (tx2, ty2) = ctm.transform_point(x2, y2);
                let (tx3, ty3) = ctm.transform_point(x3, y3);
                result.segments.push(PathSegment::CurveTo {
                    x1: tx1,
                    y1: ty1,
                    x2: tx2,
                    y2: ty2,
                    x3: tx3,
                    y3: ty3,
                });
            }
            PathSegment::ClosePath => {
                result.segments.push(PathSegment::ClosePath);
            }
        }
    }
    result
}

/// Transform a path from glyph space to user space.
/// Applies the font matrix and translates by the current point.
fn transform_path(path: &PsPath, font_matrix: &Matrix, origin_x: f64, origin_y: f64) -> PsPath {
    transform_segments(&path.segments, font_matrix, origin_x, origin_y)
}

/// Transform path segments from glyph space to user space.
fn transform_segments(
    segments: &[PathSegment],
    font_matrix: &Matrix,
    origin_x: f64,
    origin_y: f64,
) -> PsPath {
    let mut result = PsPath::new();
    for seg in segments {
        match *seg {
            PathSegment::MoveTo(x, y) => {
                let (tx, ty) = font_matrix.transform_point(x, y);
                result
                    .segments
                    .push(PathSegment::MoveTo(tx + origin_x, ty + origin_y));
            }
            PathSegment::LineTo(x, y) => {
                let (tx, ty) = font_matrix.transform_point(x, y);
                result
                    .segments
                    .push(PathSegment::LineTo(tx + origin_x, ty + origin_y));
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => {
                let (tx1, ty1) = font_matrix.transform_point(x1, y1);
                let (tx2, ty2) = font_matrix.transform_point(x2, y2);
                let (tx3, ty3) = font_matrix.transform_point(x3, y3);
                result.segments.push(PathSegment::CurveTo {
                    x1: tx1 + origin_x,
                    y1: ty1 + origin_y,
                    x2: tx2 + origin_x,
                    y2: ty2 + origin_y,
                    x3: tx3 + origin_x,
                    y3: ty3 + origin_y,
                });
            }
            PathSegment::ClosePath => {
                result.segments.push(PathSegment::ClosePath);
            }
        }
    }
    result
}

/// Translate and recolor a display element for Type 3 glyph cache replay.
/// Per PLRM, setcachedevice glyphs are stencils — painted with the current color at show time.
///
/// The whole paint of a vector glyph is replaced, not just the colour:
/// overprint, the painted colorants, the spot colour and the transfer
/// function belong to the colour in force at show time, and keeping the cached ones would overprint (or
/// knock out) according to whatever was current when the glyph was first
/// built. Image-mask glyphs take only the colour and the transfer function,
/// like every PostScript image:
/// images do not overprint yet, because the renderer's overprint image path
/// samples nearest-neighbour and loses a downscaled bitmap's smoothing.
fn recolor_and_translate_element(
    elem: &DisplayElement,
    dx: f64,
    dy: f64,
    paint: &crate::paint_ops::PaintColor,
) -> DisplayElement {
    let color = &paint.color;
    match elem {
        DisplayElement::Fill { path, params } => {
            let mut params = params.clone();
            params.color = color.clone();
            params.overprint = paint.overprint;
            params.overprint_mode = paint.overprint_mode;
            params.opm_paired = paint.opm_paired;
            params.painted_channels = paint.painted_channels;
            params.is_device_cmyk = paint.is_device_cmyk;
            params.spot_color = paint.spot_color.clone();
            params.transfer = paint.transfer.clone();
            DisplayElement::Fill {
                path: translate_path(path, dx, dy),
                params,
            }
        }
        DisplayElement::Stroke { path, params } => {
            let mut params = params.clone();
            params.color = color.clone();
            params.overprint = paint.overprint;
            params.overprint_mode = paint.overprint_mode;
            params.opm_paired = paint.opm_paired;
            params.painted_channels = paint.painted_channels;
            params.is_device_cmyk = paint.is_device_cmyk;
            params.spot_color = paint.spot_color.clone();
            params.transfer = paint.transfer.clone();
            DisplayElement::Stroke {
                path: translate_path(path, dx, dy),
                params,
            }
        }
        DisplayElement::Image {
            sample_data,
            params,
        } => {
            let mut params = params.clone();
            params.ctm.tx += dx;
            params.ctm.ty += dy;
            params.transfer = paint.transfer.clone();
            if let stet_graphics::device::ImageColorSpace::Mask { .. } = &params.color_space {
                // Update mask color to current color (raw 1-bit data stays unchanged)
                params.color_space = stet_graphics::device::ImageColorSpace::Mask {
                    color: color.clone(),
                    polarity: match &params.color_space {
                        stet_graphics::device::ImageColorSpace::Mask { polarity, .. } => *polarity,
                        _ => true,
                    },
                    spot_color: None,
                };
            }
            DisplayElement::Image {
                sample_data: sample_data.clone(),
                params,
            }
        }
        // Text shown inside the glyph procedure (a Type 3 font that wraps
        // another font's `show`). The PDF writer re-emits it as real text
        // and skips the glyph fills beside it, so it must move and recolour
        // with them: left in place, every cache hit stacked its text on the
        // first glyph's position in PDF output.
        DisplayElement::Text { params } => {
            let mut params = params.clone();
            params.color = color.clone();
            params.spot_color = paint.spot_color.clone();
            params.transfer = paint.transfer.clone();
            params.start_x += dx;
            params.start_y += dy;
            params.ctm[4] += dx;
            params.ctm[5] += dy;
            DisplayElement::Text { params }
        }
        // Positioned like the glyph it was cached with; the text is not
        // recoloured because it carries no colour.
        DisplayElement::TextRun { params } => {
            let mut params = params.clone();
            params.glyph_to_device.tx += dx;
            params.glyph_to_device.ty += dy;
            for glyph in &mut params.glyphs {
                glyph.origin.0 += dx;
                glyph.origin.1 += dy;
            }
            DisplayElement::TextRun { params }
        }
        // A clip of the glyph's own moves with it. Those that put back the
        // clip it was drawn inside are taken out by `lift_clip_restores`.
        // `params.ctm` takes the path to device space; for a `clip` it is
        // the identity, and the path itself moves, which keeps it so.
        DisplayElement::Clip { path, params } => {
            let mut params = params.clone();
            let m = &params.ctm;
            let identity = [m.a, m.b, m.c, m.d, m.tx, m.ty] == [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
            if identity && params.stroke_params.is_none() {
                DisplayElement::Clip {
                    path: translate_path(path, dx, dy),
                    params,
                }
            } else {
                params.ctm.tx += dx;
                params.ctm.ty += dy;
                if let Some(stroke) = &mut params.stroke_params {
                    stroke.ctm.tx += dx;
                    stroke.ctm.ty += dy;
                }
                DisplayElement::Clip {
                    path: path.clone(),
                    params,
                }
            }
        }
        // Other elements shouldn't appear in Type 3 BuildChar output
        other => other.clone(),
    }
}

/// Translate all coordinates in a path by (dx, dy).
fn translate_path(path: &PsPath, dx: f64, dy: f64) -> PsPath {
    let mut result = PsPath::new();
    for seg in &path.segments {
        result.segments.push(match *seg {
            PathSegment::MoveTo(x, y) => PathSegment::MoveTo(x + dx, y + dy),
            PathSegment::LineTo(x, y) => PathSegment::LineTo(x + dx, y + dy),
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => PathSegment::CurveTo {
                x1: x1 + dx,
                y1: y1 + dy,
                x2: x2 + dx,
                y2: y2 + dy,
                x3: x3 + dx,
                y3: y3 + dy,
            },
            PathSegment::ClosePath => PathSegment::ClosePath,
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use stet_core::context::Context;

    /// A context with Helvetica 12 set and a current point, or `None`
    /// outside the stet workspace (no bundled fonts). Inside it, any
    /// failure to load the font panics instead of skipping the test.
    fn test_ctx_with_font() -> Option<Context> {
        let font_dir = crate::test_support::font_dir()?;
        let font_path = font_dir.join("NimbusSans-Regular.t1");

        let mut ctx = Context::new();
        crate::build_system_dict(&mut ctx);
        ctx.font_resource_path = Some(font_dir.to_string_lossy().into_owned());

        // Load and scale font: Helvetica 12pt
        let font_data = std::fs::read(&font_path).expect("read bundled font");
        let font_obj = stet_core::font_loader::load_type1_font(&mut ctx, &font_data)
            .expect("load bundled font");

        // Scale by 12
        if let PsValue::Dict(_font_entity) = font_obj.value {
            let scaled = super::super::font_ops::op_scalefont;
            // Do it manually
            ctx.o_stack.push(font_obj).unwrap();
            ctx.o_stack.push(PsObject::real(12.0)).unwrap();
            scaled(&mut ctx).expect("scalefont");
            let scaled_font = ctx.o_stack.pop().unwrap();
            ctx.gstate.current_font = Some(scaled_font);
        }

        // Set current point
        ctx.gstate.current_point = Some((72.0, 700.0));

        Some(ctx)
    }

    #[test]
    fn test_stringwidth() {
        let mut ctx = match test_ctx_with_font() {
            Some(ctx) => ctx,
            None => return,
        };

        let hello = b"Hello";
        let entity = ctx.strings.allocate_from_at_level_zero(hello);
        ctx.o_stack
            .push(PsObject::string(entity, hello.len() as u32))
            .unwrap();
        op_stringwidth(&mut ctx).unwrap();

        let wy = ctx.o_stack.pop().unwrap().as_f64().unwrap();
        let wx = ctx.o_stack.pop().unwrap().as_f64().unwrap();
        assert!(
            wx > 0.0,
            "stringwidth should return positive wx, got {}",
            wx
        );
        assert!(
            (wy).abs() < 0.01,
            "wy should be ~0 for horizontal text, got {}",
            wy
        );
    }

    #[test]
    fn test_show_advances_currentpoint() {
        let mut ctx = match test_ctx_with_font() {
            Some(ctx) => ctx,
            None => return,
        };

        let (start_x, _start_y) = ctx.gstate.current_point.unwrap();

        let hello = b"Hello";
        let entity = ctx.strings.allocate_from_at_level_zero(hello);
        ctx.o_stack
            .push(PsObject::string(entity, hello.len() as u32))
            .unwrap();
        op_show(&mut ctx).unwrap();

        let (end_x, _end_y) = ctx.gstate.current_point.unwrap();
        assert!(
            end_x > start_x,
            "currentpoint should advance: {} > {}",
            end_x,
            start_x
        );
    }

    #[test]
    fn test_charpath_appends_to_path() {
        let mut ctx = match test_ctx_with_font() {
            Some(ctx) => ctx,
            None => return,
        };

        assert!(ctx.gstate.path.is_empty());

        let a = b"A";
        let entity = ctx.strings.allocate_from_at_level_zero(a);
        ctx.o_stack
            .push(PsObject::string(entity, a.len() as u32))
            .unwrap();
        ctx.o_stack.push(PsObject::bool(false)).unwrap();
        op_charpath(&mut ctx).unwrap();

        assert!(
            !ctx.gstate.path.is_empty(),
            "charpath should append segments to current path"
        );
    }

    #[test]
    fn test_setcachedevice_pops_six() {
        let mut ctx = Context::new();
        crate::build_system_dict(&mut ctx);

        for i in 0..6 {
            ctx.o_stack.push(PsObject::real(i as f64)).unwrap();
        }
        op_setcachedevice(&mut ctx).unwrap();
        assert!(ctx.o_stack.is_empty());
    }

    #[test]
    fn test_setcharwidth_pops_two() {
        let mut ctx = Context::new();
        crate::build_system_dict(&mut ctx);

        ctx.o_stack.push(PsObject::real(600.0)).unwrap();
        ctx.o_stack.push(PsObject::real(0.0)).unwrap();
        op_setcharwidth(&mut ctx).unwrap();
        assert!(ctx.o_stack.is_empty());
    }

    #[test]
    fn type3_cache_replay_translates_text_runs() {
        use stet_graphics::device::{ShownGlyph, TextRunParams};

        let run = DisplayElement::TextRun {
            params: TextRunParams {
                text: "x".into(),
                glyphs: vec![ShownGlyph {
                    text_range: 0..1,
                    origin: (1.0, 2.0),
                    advance: (5.0, 0.0),
                    ..ShownGlyph::default()
                }],
                glyph_to_device: Matrix::new(1.0, 0.0, 0.0, 1.0, 1.0, 2.0),
                ..TextRunParams::default()
            },
        };
        let paint = crate::paint_ops::PaintColor {
            color: stet_graphics::color::DeviceColor::from_gray(0.0),
            overprint: false,
            overprint_mode: 0,
            opm_paired: false,
            painted_channels: 0,
            is_device_cmyk: false,
            spot_color: None,
            transfer: Default::default(),
        };
        let replayed = recolor_and_translate_element(&run, 10.0, 20.0, &paint);
        let DisplayElement::TextRun { params } = replayed else {
            panic!("expected a TextRun");
        };
        assert_eq!(
            (params.glyph_to_device.tx, params.glyph_to_device.ty),
            (11.0, 22.0)
        );
        assert_eq!(params.glyphs[0].origin, (11.0, 22.0));
        assert_eq!(params.glyphs[0].advance, (5.0, 0.0));
    }
}
