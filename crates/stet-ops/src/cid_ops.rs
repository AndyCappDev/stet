// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! CID-keyed fonts whose glyphs are Type 1 charstrings.
//!
//! Implements `.cid_startdata` — the internal operator that backs the
//! `CIDInit` ProcSet's `StartData` procedure — and `Type1CidFont`, which
//! builds glyphs from the data it reads.

use stet_core::context::Context;
use stet_core::dict::DictKey;
use stet_core::error::PsError;
use stet_core::object::{EntityId, PsObject, PsValue};
use stet_fonts::charstring::{self, CharstringResult};
use stet_fonts::cid_type0::{self, CidMap};
use stet_fonts::geometry::Matrix;

/// `.cid_startdata`: `(Binary)|(Hex) count → string`
///
/// Reads the `count` bytes of CIDFontType 0 glyph data that follow
/// `StartData` in the current file and returns them; `CIDInit`'s
/// `StartData` stores the string as the CIDFont's `GlyphData`, which
/// `Type1CidFont` reads glyphs from.
///
/// The blob sits inline in the PostScript source, immediately after the
/// font's header, and runs to several megabytes (14.7 MB for a CJK font in
/// the corpus); anything left unread would reach the scanner as PostScript.
///
/// The `(Hex)` form counts *decoded* bytes, matching Ghostscript's
/// `gs_cidfn.ps`, which reads through an `ASCIIHexDecode` filter and then
/// closes it — closing consumes the trailing `>`, so this does too. A short
/// read is not an error: in a truncated job the data simply runs to the end
/// of the file, and the glyphs past it are missing.
pub fn op_cid_startdata(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }

    let count = ctx.o_stack.peek(0)?.as_i32().ok_or(PsError::TypeCheck)?;
    if count < 0 {
        return Err(PsError::RangeCheck);
    }
    let format_obj = ctx.o_stack.peek(1)?;
    let is_hex = match format_obj.value {
        PsValue::String { entity, start, len } => ctx.strings.get(entity, start, len) == b"Hex",
        _ => return Err(PsError::TypeCheck),
    };

    ctx.o_stack.pop()?; // count
    ctx.o_stack.pop()?; // format

    let file_entity = current_file(ctx)?;
    ctx.pump_proc_sources(file_entity)?;

    let count = count as usize;
    let data = if is_hex {
        read_hex(ctx, file_entity, count)?
    } else {
        read_binary(ctx, file_entity, count)?
    };
    let len = u32::try_from(data.len()).map_err(|_| PsError::LimitCheck)?;
    let entity = crate::vm_ops::alloc_string(ctx, &data);
    ctx.o_stack.push(PsObject::string(entity, len))?;
    Ok(())
}

/// The topmost file on the execution stack — what `currentfile` returns.
fn current_file(ctx: &Context) -> Result<EntityId, PsError> {
    for i in 0..ctx.e_stack.len() {
        if let Ok(obj) = ctx.e_stack.peek(i)
            && let PsValue::File(e) = obj.value
        {
            return Ok(e);
        }
    }
    Err(PsError::InvalidFont)
}

/// Read up to `count` raw bytes.
///
/// The buffer grows with what is actually read rather than being sized from
/// `count`, which comes from the file and bounds nothing.
fn read_binary(ctx: &mut Context, file: EntityId, count: usize) -> Result<Vec<u8>, PsError> {
    let mut data = Vec::new();
    let mut buf = vec![0u8; 65536];
    while data.len() < count {
        let want = (count - data.len()).min(buf.len());
        let n = ctx
            .files
            .read_into(file, &mut buf[..want])
            .map_err(|_| PsError::IOError)?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
    }
    Ok(data)
}

/// Decode hex digits until `count` bytes have been read, then consume the
/// `>` that ends the data — the byte an `ASCIIHexDecode` filter would eat when
/// it is closed. Whitespace between digits is ignored, as the filter does.
fn read_hex(ctx: &mut Context, file: EntityId, count: usize) -> Result<Vec<u8>, PsError> {
    let mut data = Vec::new();
    let mut high: Option<u8> = None;
    while data.len() < count {
        let b = match ctx.files.read_byte(file).map_err(|_| PsError::IOError)? {
            Some(b) => b,
            None => return Ok(data),
        };
        let nibble = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            // An odd final digit is padded with 0, as ASCIIHexDecode does.
            b'>' => {
                if let Some(h) = high {
                    data.push(h << 4);
                }
                return Ok(data);
            }
            _ => continue, // whitespace and anything else the filter ignores
        };
        match high.take() {
            Some(h) => data.push((h << 4) | nibble),
            None => high = Some(nibble),
        }
    }
    // Consume the EOD marker so the scanner does not meet it.
    loop {
        match ctx.files.read_byte(file).map_err(|_| PsError::IOError)? {
            Some(b) if b.is_ascii_whitespace() => continue,
            Some(b'>') | None => break,
            Some(b) => {
                ctx.files.putback_bytes(file, &[b]);
                break;
            }
        }
    }
    Ok(data)
}

/// One `FDArray` entry of a [`Type1CidFont`]: what its glyphs need to run.
struct FdType1 {
    /// Glyph space to the CIDFont's font space, `None` for the identity.
    /// The CIDFont's own `FontMatrix` applies after it, as for any glyph.
    font_matrix: Option<Matrix>,
    /// `lenIV`, with −1 (unencrypted) as the `usize::MAX` sentinel
    /// [`charstring::decrypt_charstring`] expects.
    len_iv: usize,
    /// Subroutines: the Private dict's `Subrs` array, or sliced out of
    /// `GlyphData` through its `SubrMapOffset` / `SDBytes` / `SubrCount`.
    subrs: Vec<Vec<u8>>,
}

/// A CIDFontType 0 font whose glyphs are Type 1 charstrings: in `GlyphData`,
/// the form `StartData` builds (Adobe TN 5014), or in `GlyphDirectory`.
///
/// `GlyphData` begins, at `CIDMapOffset`, with the CID map
/// ([`CidMap`]). Each entry's FD index picks the `FDArray` font whose
/// `Private` dict supplies `lenIV` and subroutines and whose `FontMatrix`
/// maps the glyph into the CIDFont's font space. Subroutines are optional:
/// Ghostscript reads them only when `SubrCount` is present
/// (`gs_cidfn.ps`), and fonts without any omit all three keys.
///
/// A font with a `GlyphDirectory` keeps its glyphs there instead (see
/// [`GlyphSource::Directory`]), and its `GlyphData`, when it has one, holds
/// only subroutines. Adobe Illustrator embeds subset CIDFonts this way.
pub(crate) struct Type1CidFont {
    glyphs: GlyphSource,
    fds: Vec<FdType1>,
}

/// Where a [`Type1CidFont`] finds the charstring of a CID.
enum GlyphSource {
    /// Through the CID map at `CIDMapOffset` in `GlyphData`.
    Map {
        glyph_data: (EntityId, u32, u32),
        map: CidMap,
    },
    /// In `GlyphDirectory`: the CID indexes it, and each entry is an FD
    /// index (`FDBytes` wide) followed by the charstring (PLRM 3e §5.11.1,
    /// "GlyphDirectory for Type 0 CIDFonts"); any CID map in `GlyphData` is
    /// ignored. Read at each lookup, not copied, so a glyph the program adds
    /// after the font was first shown is found (PLRM 3e §5.9.4).
    Directory {
        directory: Directory,
        fd_bytes: usize,
        /// `CIDCount`: CIDs from it up are undefined glyphs (Table 5.13).
        cid_count: Option<usize>,
    },
}

/// A `GlyphDirectory`: an array indexed by CID or a dict keyed by it.
enum Directory {
    Array {
        entity: EntityId,
        start: u32,
        len: u32,
    },
    Dict(EntityId),
}

impl Directory {
    fn of(ctx: &Context, cidfont: EntityId) -> Option<Self> {
        match get(ctx, cidfont, b"GlyphDirectory")?.value {
            PsValue::Array { entity, start, len } => Some(Self::Array { entity, start, len }),
            PsValue::Dict(entity) => Some(Self::Dict(entity)),
            _ => None,
        }
    }

    /// The entry for `cid`: a string, or `None` for a null element, a
    /// missing key or anything else.
    fn entry<'c>(&self, ctx: &'c Context, cid: usize) -> Option<&'c [u8]> {
        let obj = match *self {
            Self::Array { entity, start, len } => {
                let index = u32::try_from(cid).ok().filter(|&i| i < len)?;
                ctx.arrays.get_element(entity, start + index)
            }
            Self::Dict(entity) => ctx
                .dicts
                .get(entity, &DictKey::Int(i64::try_from(cid).ok()?))?,
        };
        match obj.value {
            PsValue::String { entity, start, len } => Some(ctx.strings.get(entity, start, len)),
            _ => None,
        }
    }
}

impl Type1CidFont {
    /// Read the font's parameters, or `None` when `cidfont` has neither a
    /// string `GlyphData` nor, as a CIDFontType 0 font, a `GlyphDirectory`
    /// (a CFF CIDFont, or one this does not support).
    ///
    /// Resolved once per show operation: subroutines are copied out here
    /// rather than per glyph.
    pub(crate) fn of(ctx: &Context, cidfont: EntityId) -> Result<Option<Self>, PsError> {
        let glyph_data = match get(ctx, cidfont, b"GlyphData").map(|o| o.value) {
            Some(PsValue::String { entity, start, len }) => Some((entity, start, len)),
            _ => None,
        };
        // A TrueType (Type 2) CIDFont has a GlyphDirectory too, of glyf
        // data; only a Type 0 CIDFont's holds Type 1 charstrings.
        let directory = (get_usize(ctx, cidfont, b"CIDFontType") == Some(0))
            .then(|| Directory::of(ctx, cidfont))
            .flatten();
        let fd_bytes = || get_usize(ctx, cidfont, b"FDBytes").ok_or(PsError::InvalidFont);
        let glyphs = match (directory, glyph_data) {
            (Some(directory), _) => GlyphSource::Directory {
                directory,
                fd_bytes: fd_bytes()?,
                cid_count: get_usize(ctx, cidfont, b"CIDCount"),
            },
            (None, Some(glyph_data)) => {
                let gd_bytes = get_usize(ctx, cidfont, b"GDBytes").ok_or(PsError::InvalidFont)?;
                let cid_count = get_usize(ctx, cidfont, b"CIDCount").ok_or(PsError::InvalidFont)?;
                let cid_map_offset = get_usize(ctx, cidfont, b"CIDMapOffset").unwrap_or(0);
                let map = CidMap::new(cid_count, cid_map_offset, fd_bytes()?, gd_bytes)
                    .map_err(|_| PsError::InvalidFont)?;
                GlyphSource::Map { glyph_data, map }
            }
            (None, None) => return Ok(None),
        };

        // Subroutines a Private dict locates by offset live in GlyphData.
        let data = glyph_data.map_or(&[][..], |(entity, start, len)| {
            ctx.strings.get(entity, start, len)
        });
        let fds = match get(ctx, cidfont, b"FDArray").map(|o| o.value) {
            Some(PsValue::Array { entity, start, len }) => (0..len)
                .map(|i| match ctx.arrays.get_element(entity, start + i).value {
                    PsValue::Dict(fd) => fd_type1(ctx, fd, data),
                    _ => Err(PsError::InvalidFont),
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err(PsError::InvalidFont),
        };
        Ok(Some(Self { glyphs, fds }))
    }

    /// The outline and advance of `cid` in the CIDFont's font space (its
    /// FD's `FontMatrix` applied), or `None` when the font has no glyph for
    /// it. `Err` means the charstring itself is broken.
    pub(crate) fn glyph(
        &self,
        ctx: &Context,
        cid: i32,
    ) -> Result<Option<CharstringResult>, PsError> {
        let Ok(cid) = usize::try_from(cid) else {
            return Ok(None);
        };
        let found = match &self.glyphs {
            GlyphSource::Map { glyph_data, map } => map.glyph(
                ctx.strings.get(glyph_data.0, glyph_data.1, glyph_data.2),
                cid,
            ),
            GlyphSource::Directory {
                directory,
                fd_bytes,
                cid_count,
            } => cid_count
                .is_none_or(|count| cid < count)
                .then(|| directory.entry(ctx, cid))
                .flatten()
                .and_then(|entry| cid_type0::directory_glyph(entry, *fd_bytes)),
        };
        let Some((fd, charstring)) = found else {
            return Ok(None); // missing glyph
        };
        let Some(fd) = self.fds.get(fd) else {
            return Ok(None);
        };
        let mut glyph = charstring::execute_charstring(charstring, &fd.subrs, fd.len_iv, false)
            .map_err(|_| PsError::InvalidFont)?;
        if let Some(m) = &fd.font_matrix {
            glyph.path = glyph.path.transform(m);
            (glyph.width_x, glyph.width_y) = m.transform_delta(glyph.width_x, glyph.width_y);
            (glyph.lsb_x, glyph.lsb_y) = m.transform_point(glyph.lsb_x, glyph.lsb_y);
        }
        Ok(Some(glyph))
    }
}

/// The `FontType` `definefont` and `defineresource` insert in a CIDFont
/// (PLRM 3e Table 5.12): 9, 10, 11 or 32 for `CIDFontType` 0, 1, 2 or 4,
/// replacing what is there, as a Type 2 CIDFont's 42 must be. Ghostscript
/// does the same, in the dictionary it is given. Nothing for a dictionary
/// with no `CIDFontType` or an unknown one. The write is copy-on-write, so
/// `restore` takes it back.
pub(crate) fn insert_cidfont_type(ctx: &mut Context, cidfont: EntityId) {
    let font_type = match get_usize(ctx, cidfont, b"CIDFontType") {
        Some(0) => 9,
        Some(1) => 10,
        Some(2) => 11,
        Some(4) => 32,
        _ => return,
    };
    let key = DictKey::Name(ctx.name_cache.n_font_type);
    if ctx.dicts.get(cidfont, &key).and_then(|o| o.as_i32()) != Some(font_type) {
        ctx.dict_put_cow(cidfont, key, PsObject::int(font_type));
    }
}

/// What `defineresource` adds to a CIDFont: its `FontType`
/// ([`insert_cidfont_type`]), and to a CIDFontType 0 font that has no
/// `FontMatrix` of its own (PLRM 3e §5.11.1, "Type 0 CIDFonts"):
/// a `FontMatrix` of `[.001 0 0 .001 0 0]`, "since Type 0 CIDFonts, like
/// Type 1 fonts, are usually defined in terms of a 1000-unit glyph
/// coordinate system", and in each `FDArray` font a `FontMatrix` scaled by
/// 1000 to make up for it.
///
/// A glyph's coordinate system is its FD's matrix followed by the
/// CIDFont's, so the glyphs land where they would have; what changes is
/// that the CIDFont's space is the 1000-unit space its metrics are given
/// in. Adobe Illustrator embeds CIDFonts this way, with `[.001 0 0 .001 0 0]`
/// in every FD and none in the CIDFont. Without the rule each glyph went
/// through the FD's .001 and then the .001 a font without a matrix is
/// read with, a thousandth of its size.
///
/// As Ghostscript does, matrices are replaced rather than changed in place,
/// and in dictionaries that are read-only too. Unlike Ghostscript, an FD
/// listed twice in `FDArray` is scaled once, and an FD without a 6-number
/// `FontMatrix` is left as it is rather than raising `undefined`. Each new
/// matrix is allocated in the VM of the dictionary it is stored in, and the
/// writes are copy-on-write, so `restore` takes them back.
pub(crate) fn complete_cidfont(ctx: &mut Context, cidfont: EntityId) {
    insert_cidfont_type(ctx, cidfont);
    if get_usize(ctx, cidfont, b"CIDFontType") != Some(0)
        || get(ctx, cidfont, b"FontMatrix").is_some()
    {
        return;
    }
    let fm_key = DictKey::Name(ctx.name_cache.n_font_matrix);
    let mut fds: Vec<EntityId> = Vec::new();
    if let Some(PsValue::Array { entity, start, len }) =
        get(ctx, cidfont, b"FDArray").map(|o| o.value)
    {
        for i in 0..len {
            if let PsValue::Dict(fd) = ctx.arrays.get_element(entity, start + i).value
                && !fds.contains(&fd)
            {
                fds.push(fd);
            }
        }
    }
    for fd in fds {
        let Some(PsValue::Array {
            entity,
            start,
            len: 6,
        }) = ctx.dicts.get(fd, &fm_key).map(|o| o.value)
        else {
            continue;
        };
        let Some(scaled) = ctx
            .arrays
            .get(entity, start, 6)
            .iter()
            .map(|v| v.as_f64().map(|v| PsObject::real(v * 1000.0)))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let matrix = crate::vm_ops::alloc_array_from_in(ctx, &scaled, fd.is_global());
        ctx.dict_put_cow(fd, fm_key.clone(), PsObject::array(matrix, 6));
    }
    let top = [0.001, 0.0, 0.0, 0.001, 0.0, 0.0].map(|v| {
        if v == 0.0 {
            PsObject::int(0)
        } else {
            PsObject::real(v)
        }
    });
    let matrix = crate::vm_ops::alloc_array_from_in(ctx, &top, cidfont.is_global());
    ctx.dict_put_cow(cidfont, fm_key, PsObject::array(matrix, 6));
}

/// Resolve one `FDArray` font against the glyph data its subroutines live in.
fn fd_type1(ctx: &Context, fd: EntityId, data: &[u8]) -> Result<FdType1, PsError> {
    let font_matrix = match get(ctx, fd, b"FontMatrix").map(|o| o.value) {
        Some(PsValue::Array { entity, start, len }) if len == 6 => {
            let m = ctx.arrays.get(entity, start, len);
            let v = (0..6)
                .map(|i| m[i].as_f64().ok_or(PsError::InvalidFont))
                .collect::<Result<Vec<_>, _>>()?;
            (v != [1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
                .then(|| Matrix::new(v[0], v[1], v[2], v[3], v[4], v[5]))
        }
        _ => None,
    };
    let private = match get(ctx, fd, b"Private").map(|o| o.value) {
        Some(PsValue::Dict(p)) => Some(p),
        _ => None,
    };
    let len_iv = private
        .and_then(|p| get(ctx, p, b"lenIV"))
        .and_then(|o| o.as_i32())
        .unwrap_or(4);
    let len_iv = if len_iv < 0 {
        usize::MAX
    } else {
        len_iv as usize
    };
    let subrs = match private {
        Some(p) => match subrs_from_array(ctx, p) {
            Some(subrs) => subrs,
            None => subrs_from_map(ctx, p, data)?,
        },
        None => Vec::new(),
    };
    Ok(FdType1 {
        font_matrix,
        len_iv,
        subrs,
    })
}

/// A Private dict's subroutines as a `Subrs` array of strings, the usual
/// form; the offsets of Table 5.15 replace it only when it is absent (PLRM
/// 3e §5.11.1). `None` when there is no `Subrs` array. An element that is
/// not a string is an empty subroutine, so the numbering of the rest holds.
fn subrs_from_array(ctx: &Context, private: EntityId) -> Option<Vec<Vec<u8>>> {
    let PsValue::Array { entity, start, len } = get(ctx, private, b"Subrs")?.value else {
        return None;
    };
    Some(
        (0..len)
            .map(|i| match ctx.arrays.get_element(entity, start + i).value {
                PsValue::String { entity, start, len } => {
                    ctx.strings.get(entity, start, len).to_vec()
                }
                _ => Vec::new(),
            })
            .collect(),
    )
}

/// A Private dict's subroutines, located by its `SubrMapOffset` /
/// `SDBytes` / `SubrCount`. None when `SubrCount` is absent.
fn subrs_from_map(ctx: &Context, private: EntityId, data: &[u8]) -> Result<Vec<Vec<u8>>, PsError> {
    let Some(count) = get_usize(ctx, private, b"SubrCount") else {
        return Ok(Vec::new());
    };
    let sd_bytes = get_usize(ctx, private, b"SDBytes").ok_or(PsError::InvalidFont)?;
    let map_offset = get_usize(ctx, private, b"SubrMapOffset").ok_or(PsError::InvalidFont)?;
    cid_type0::subrs(data, map_offset, sd_bytes, count).map_err(|_| PsError::InvalidFont)
}

fn get(ctx: &Context, dict: EntityId, key: &[u8]) -> Option<PsObject> {
    let name = ctx.names.find(key)?;
    ctx.dicts.get(dict, &DictKey::Name(name))
}

fn get_usize(ctx: &Context, dict: EntityId, key: &[u8]) -> Option<usize> {
    get(ctx, dict, key)?
        .as_i64()
        .and_then(|v| usize::try_from(v).ok())
}

/// How a Type 2 (TrueType) CIDFont maps CIDs to glyph indices: its
/// `CIDMap`.
///
/// The PLRM defines `CIDMap` as a table of `GDBytes`-wide glyph indices,
/// one per CID, in a string or an array of strings (Table 5.17).
/// Ghostscript also accepts an integer, added to the CID, and a dictionary
/// from CID to glyph index; so does this. A font with no `CIDMap` maps each
/// CID to the glyph of the same index, as stet always did.
///
/// A CID the map does not define — past `CIDCount`, past the end of the
/// table — is an undefined glyph, and shows CID 0's (PLRM §5.11.3; Adobe
/// TN 5014 §2.5).
pub(crate) struct CidToGid {
    form: CidMapForm,
    /// `CIDCount`, when the font gives one.
    cid_count: Option<usize>,
}

enum CidMapForm {
    /// The table, as the strings holding it.
    Table {
        strings: Vec<(EntityId, u32, u32)>,
        gd_bytes: usize,
    },
    Offset(i64),
    Dict(EntityId),
    Identity,
}

impl CidToGid {
    /// Read `cidfont`'s `CIDMap`.
    pub(crate) fn of(ctx: &Context, cidfont: EntityId) -> Self {
        let cid_count = get_usize(ctx, cidfont, b"CIDCount");
        let gd_bytes = get_usize(ctx, cidfont, b"GDBytes").unwrap_or(2);
        let string = |obj: PsObject| match obj.value {
            PsValue::String { entity, start, len } => Some((entity, start, len)),
            _ => None,
        };
        let form = match get(ctx, cidfont, b"CIDMap") {
            Some(obj) => match obj.value {
                PsValue::String { .. } => CidMapForm::Table {
                    strings: string(obj).into_iter().collect(),
                    gd_bytes,
                },
                PsValue::Array { entity, start, len }
                | PsValue::PackedArray { entity, start, len } => CidMapForm::Table {
                    strings: (0..len)
                        .filter_map(|i| string(ctx.arrays.get_element(entity, start + i)))
                        .collect(),
                    gd_bytes,
                },
                PsValue::Int(n) => CidMapForm::Offset(n),
                PsValue::Dict(d) => CidMapForm::Dict(d),
                _ => CidMapForm::Identity,
            },
            None => CidMapForm::Identity,
        };
        Self { form, cid_count }
    }

    /// The glyph index shown for `cid`: its own, or CID 0's when the map
    /// does not define it, or glyph 0 when neither is defined.
    pub(crate) fn gid(&self, ctx: &Context, cid: i32) -> u16 {
        self.lookup(ctx, cid)
            .or_else(|| self.lookup(ctx, 0))
            .unwrap_or(0)
    }

    fn lookup(&self, ctx: &Context, cid: i32) -> Option<u16> {
        let cid = usize::try_from(cid).ok()?;
        if self.cid_count.is_some_and(|n| cid >= n) {
            return None;
        }
        match &self.form {
            CidMapForm::Table { strings, gd_bytes } => stet_fonts::truetype::cid_map_glyph_index(
                strings.iter().map(|&(e, s, l)| ctx.strings.get(e, s, l)),
                *gd_bytes,
                cid,
            ),
            CidMapForm::Offset(n) => (cid as i64)
                .checked_add(*n)
                .and_then(|g| u16::try_from(g).ok()),
            CidMapForm::Dict(d) => ctx
                .dicts
                .get(*d, &DictKey::Int(cid as i64))
                .and_then(|o| o.as_i64())
                .and_then(|g| u16::try_from(g).ok()),
            CidMapForm::Identity => u16::try_from(cid).ok(),
        }
    }
}
