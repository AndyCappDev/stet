// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! PostScript CIDFontType 0 fonts as PDF `CIDFontType0` fonts.
//!
//! PDF has no Type 1 CIDFont: a `CIDFontType0` descendant embeds CFF
//! (`FontFile3` with `/Subtype /CIDFontType0C`). Both PostScript forms end
//! up there, subset to the CIDs the document uses:
//!
//! - **Type 1 charstrings in `GlyphData`** (what `CIDInit`'s `StartData`
//!   builds, and how pdftops writes CID fonts) **or in `GlyphDirectory`**
//!   (how Adobe Illustrator embeds subset CID fonts): each charstring is
//!   converted to Type 2 by [`stet_fonts::type1_to_type2`] and the Private
//!   dict hints are carried into the CFF Private DICTs.
//! - **CFF loaded through `FontSetInit`** (`_CFFData`): the font is read
//!   back out of its FontSet and written again with only the used glyphs.
//!
//! **Matrices.** A glyph reaches the CIDFont's font space through its FD's
//! `FontMatrix` and then the CIDFont's. PDF readers agree on the CFF Top
//! DICT `FontMatrix` but not on how a Font DICT's own matrix combines with
//! it, so the GlyphData path writes one combined matrix at the top and
//! none per Font DICT. Glyphs whose FD combines to a different matrix than
//! the one chosen — no corpus font has one — get the difference folded into
//! their outlines. The CFF path keeps the source font's matrices as its
//! producer wrote them.
//!
//! **Widths** are the charstring advances through that matrix, in the
//! thousandths of text space `/W` counts in. They are also the widths the
//! content stream positions text with, so the two agree by construction.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use stet_core::dict::DictKey;
use stet_core::font_snapshot::{Frozen, FrozenDict};
use stet_fonts::cff_writer::{self, CidFont, FontDict, Glyph, PrivateDict};
use stet_fonts::cid_type0::{self, CidMap};
use stet_fonts::cid_unicode;
use stet_fonts::geometry::Matrix;
use stet_fonts::type1_to_type2::{self, Type2Glyph};
use stet_fonts::type2_charstring;

use crate::font_data::FontData;
use crate::font_embedder;
use crate::font_tracker::FontUsage;
use crate::pdf_objects::PdfObj;
use crate::pdf_writer::PdfWriter;

/// Whether `cidfont` is a CIDFontType 0 font this module embeds.
pub(crate) fn handles(fonts: &FontData, cidfont: &FrozenDict) -> bool {
    Type1Glyphs::of(fonts, cidfont).is_some() || cff_data(fonts, cidfont).is_some()
}

/// Widths of the used CIDs, in thousandths of text space, for positioning
/// text in the content stream, and the CIDFont matrix the font is embedded
/// with ([`Prepared::cidfont_matrix`]).
pub(crate) fn measure(
    usage: &FontUsage,
    fonts: &FontData,
    cidfont: &Arc<FrozenDict>,
) -> Option<(HashMap<u16, i32>, Matrix)> {
    let font = prepare(fonts, cidfont, &usage.used_codes).ok()?;
    let widths = usage
        .used_codes
        .iter()
        .map(|&cid| (cid, font.width_of(cid)))
        .collect();
    Some((widths, font.cidfont_matrix))
}

/// Embed `cidfont` for `usage` as a Type 0 font over a `CIDFontType0`
/// descendant, returning the Type 0 font's object number.
pub(crate) fn build(
    writer: &mut PdfWriter,
    usage: &FontUsage,
    fonts: &FontData,
    cidfont: &Arc<FrozenDict>,
) -> Option<u32> {
    let font = match prepare(fonts, cidfont, &usage.used_codes) {
        Ok(font) => font,
        Err(e) => {
            eprintln!(
                "[font_embedder] CIDFontType 0 {}: {e}",
                String::from_utf8_lossy(&usage.font_name)
            );
            return None;
        }
    };
    let cff = match cff_writer::write_cid_font(&font.cff) {
        Ok(cff) => cff,
        Err(e) => {
            eprintln!(
                "[font_embedder] CIDFontType 0 {}: {e}",
                String::from_utf8_lossy(&usage.font_name)
            );
            return None;
        }
    };

    let font_file = writer.add_stream(
        vec![(b"Subtype".to_vec(), PdfObj::name("CIDFontType0C"))],
        &cff,
        true,
    );
    let bbox = font.text_bbox();
    let descriptor = writer.add_object(&PdfObj::Dict(vec![
        (b"Type".to_vec(), PdfObj::name("FontDescriptor")),
        (b"FontName".to_vec(), PdfObj::Name(usage.font_name.clone())),
        (b"Flags".to_vec(), PdfObj::Int(0x0004)), // Symbolic
        (
            b"FontBBox".to_vec(),
            PdfObj::Array(bbox.iter().map(|&v| PdfObj::Int(v)).collect()),
        ),
        (b"ItalicAngle".to_vec(), PdfObj::Int(0)),
        (b"Ascent".to_vec(), PdfObj::Int(bbox[3])),
        (b"Descent".to_vec(), PdfObj::Int(bbox[1])),
        (b"CapHeight".to_vec(), PdfObj::Int(bbox[3])),
        (b"StemV".to_vec(), PdfObj::Int(80)),
        (b"FontFile3".to_vec(), PdfObj::Ref(font_file)),
    ]));

    let mut cid_font = vec![
        (b"Type".to_vec(), PdfObj::name("Font")),
        (b"Subtype".to_vec(), PdfObj::name("CIDFontType0")),
        (b"BaseFont".to_vec(), PdfObj::Name(usage.font_name.clone())),
        (
            b"CIDSystemInfo".to_vec(),
            PdfObj::Dict(vec![
                (
                    b"Registry".to_vec(),
                    PdfObj::LitString(font.cff.registry.as_bytes().to_vec()),
                ),
                (
                    b"Ordering".to_vec(),
                    PdfObj::LitString(font.cff.ordering.as_bytes().to_vec()),
                ),
                (
                    b"Supplement".to_vec(),
                    PdfObj::Int(i64::from(font.cff.supplement)),
                ),
            ]),
        ),
        (b"FontDescriptor".to_vec(), PdfObj::Ref(descriptor)),
        (b"DW".to_vec(), PdfObj::Int(i64::from(font.default_width))),
    ];
    let w = w_array(&font, &usage.used_codes);
    if !w.is_empty() {
        cid_font.push((b"W".to_vec(), PdfObj::Array(w)));
    }
    if usage.wmode == 1 {
        let w2 = font_embedder::w2_array(fonts, cidfont, &usage.used_codes, &font.cidfont_matrix);
        if !w2.is_empty() {
            cid_font.push((b"W2".to_vec(), PdfObj::Array(w2)));
        }
    }
    let cid_font = writer.add_object(&PdfObj::Dict(cid_font));

    let mut type0 = vec![
        (b"Type".to_vec(), PdfObj::name("Font")),
        (b"Subtype".to_vec(), PdfObj::name("Type0")),
        (b"BaseFont".to_vec(), PdfObj::Name(usage.font_name.clone())),
        (b"Encoding".to_vec(), font_embedder::identity_cmap(usage)),
        (
            b"DescendantFonts".to_vec(),
            PdfObj::Array(vec![PdfObj::Ref(cid_font)]),
        ),
    ];
    if let Some(cmap) = to_unicode(&font.cff, &usage.used_codes, &usage.font_name) {
        type0.push((
            b"ToUnicode".to_vec(),
            PdfObj::Ref(writer.add_stream(Vec::new(), &cmap, true)),
        ));
    }
    Some(writer.add_object(&PdfObj::Dict(type0)))
}

// ---------------------------------------------------------------------------
// Preparation
// ---------------------------------------------------------------------------

/// A subset font ready to write, with what the PDF font dicts need.
struct Prepared {
    cff: CidFont,
    /// The matrix from each output Font DICT's glyph space to font space.
    fd_matrices: Vec<Matrix>,
    /// Width of each glyph in the subset, in thousandths of text space.
    widths: BTreeMap<u16, i32>,
    /// Width of a CID the font has no glyph for: CID 0's.
    default_width: i32,
    /// The CIDFont `FontMatrix` the font is embedded with: the scale of the
    /// one it is shown with, or for a CFF font its own. Fonts `makefont` or a
    /// CMap's `usematrix` made of one CIDFont share one PDF font, and what
    /// each one's matrix does beyond this one goes to its text matrices
    /// ([`FontUsage::placements`]).
    cidfont_matrix: Matrix,
}

impl Prepared {
    /// The width text is set with for `cid`: its own, or CID 0's when the
    /// font lacks it, since CID 0 is what is shown (TN 5014 §2.5).
    fn width_of(&self, cid: u16) -> i32 {
        self.widths.get(&cid).copied().unwrap_or(self.default_width)
    }

    /// The bounding box of the subset's outlines in thousandths of text
    /// space, for the FontDescriptor.
    fn text_bbox(&self) -> [i64; 4] {
        let mut b = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        for g in &self.cff.glyphs {
            let fd = &self.cff.font_dicts[usize::from(g.fd)];
            let Ok(r) = type2_charstring::execute_type2_charstring(
                &g.charstring,
                &fd.local_subrs,
                &self.cff.global_subrs,
                fd.private.default_width_x,
                fd.private.nominal_width_x,
                false,
            ) else {
                continue;
            };
            let m = self.fd_matrices[usize::from(g.fd)];
            for (x, y) in points(&r.path) {
                let (x, y) = m.transform_point(x, y);
                b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
            }
        }
        if b[0] > b[2] {
            return [0; 4];
        }
        [
            (b[0] * 1000.0).floor() as i64,
            (b[1] * 1000.0).floor() as i64,
            (b[2] * 1000.0).ceil() as i64,
            (b[3] * 1000.0).ceil() as i64,
        ]
    }
}

/// Every point of a path, control points included.
fn points(path: &stet_fonts::PsPath) -> Vec<(f64, f64)> {
    use stet_fonts::PathSegment;
    let mut out = Vec::new();
    for seg in &path.segments {
        match *seg {
            PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => out.push((x, y)),
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => out.extend([(x1, y1), (x2, y2), (x3, y3)]),
            PathSegment::ClosePath => {}
        }
    }
    out
}

fn prepare(
    fonts: &FontData,
    cidfont: &Arc<FrozenDict>,
    used: &HashSet<u16>,
) -> Result<Prepared, String> {
    let mut font = if let Some(glyphs) = Type1Glyphs::of(fonts, cidfont) {
        prepare_glyph_data(fonts, cidfont, &glyphs?, used)
    } else if let Some((data, name)) = cff_data(fonts, cidfont) {
        prepare_cff(data, &name, used)
    } else {
        Err("neither GlyphData nor CFF data".into())
    }?;
    // A `CDevProc` may have shown a glyph with another width.
    let fm = font.cidfont_matrix;
    for &cid in used {
        if let Some(w) = font_embedder::shown_width(fonts, cidfont, cid, &fm) {
            font.widths.insert(cid, w);
        }
    }
    Ok(font)
}

/// The scale of `cidfont`'s `FontMatrix`, the length it gives a glyph
/// space unit along x, as a matrix: the `FontMatrix` itself, unless that
/// also turns, slants, stretches or moves the glyphs.
fn matrix_scale(fonts: &FontData, cidfont: &FrozenDict) -> Matrix {
    let scale = font_embedder::matrix(fonts, cidfont).map_or(0.001, |m| m.a.hypot(m.b));
    Matrix::scale(scale, scale)
}

/// One `FDArray` font of a GlyphData CIDFont.
struct SourceFd {
    matrix: Matrix,
    len_iv: usize,
    subrs: Vec<Vec<u8>>,
    private: PrivateDict,
}

/// Where a CIDFontType 0 font with Type 1 charstrings keeps them, as the
/// interpreter reads them (`Type1CidFont` in `stet-ops`).
enum Type1Glyphs<'d> {
    /// Through the CID map at `CIDMapOffset` in `GlyphData`.
    Map { data: &'d [u8], map: CidMap },
    /// In `GlyphDirectory`, an array indexed by CID or a dict keyed by it,
    /// each entry an FD index and a charstring (PLRM 3e §5.11.1); CIDs from
    /// `CIDCount` up are undefined glyphs.
    Directory {
        directory: &'d Frozen,
        fd_bytes: usize,
        cid_count: Option<usize>,
    },
}

impl<'d> Type1Glyphs<'d> {
    /// The font's glyphs, `None` when it has neither form, or `Some(Err)`
    /// when its parameters are unusable. Only a Type 0 CIDFont's
    /// `GlyphDirectory` holds Type 1 charstrings: a TrueType CIDFont's holds
    /// glyf data.
    fn of(fonts: &FontData, cidfont: &'d FrozenDict) -> Option<Result<Self, String>> {
        let int = |key: &[u8]| {
            fonts
                .get(cidfont, key)
                .and_then(Frozen::as_i64)
                .and_then(|v| usize::try_from(v).ok())
        };
        let directory = fonts
            .get(cidfont, b"GlyphDirectory")
            .filter(|d| matches!(d, Frozen::Array(_) | Frozen::Dict(_)))
            .filter(|_| int(b"CIDFontType") == Some(0));
        if let Some(directory) = directory {
            return Some(
                int(b"FDBytes")
                    .ok_or_else(|| "no FDBytes".to_string())
                    .map(|fd_bytes| Self::Directory {
                        directory,
                        fd_bytes,
                        cid_count: int(b"CIDCount"),
                    }),
            );
        }
        let data = glyph_data(fonts, cidfont)?;
        Some((|| {
            let map = CidMap::new(
                int(b"CIDCount").ok_or("no CIDCount")?,
                int(b"CIDMapOffset").unwrap_or(0),
                int(b"FDBytes").ok_or("no FDBytes")?,
                int(b"GDBytes").ok_or("no GDBytes")?,
            )?;
            Ok(Self::Map { data, map })
        })())
    }

    /// The FD index and charstring of `cid`, or `None` when the font has
    /// no glyph for it.
    fn glyph(&self, cid: usize) -> Option<(usize, &'d [u8])> {
        match self {
            Self::Map { data, map } => map.glyph(data, cid),
            Self::Directory {
                directory,
                fd_bytes,
                cid_count,
            } => {
                if cid_count.is_some_and(|count| cid >= count) {
                    return None;
                }
                let entry = match directory {
                    Frozen::Array(entries) => entries.get(cid)?,
                    Frozen::Dict(dict) => dict.get(&DictKey::Int(i64::try_from(cid).ok()?))?,
                    _ => return None,
                };
                match entry {
                    Frozen::String(entry) => cid_type0::directory_glyph(entry, *fd_bytes),
                    _ => None,
                }
            }
        }
    }

    /// `CIDCount`, when the font gives one.
    fn cid_count(&self) -> Option<usize> {
        match self {
            Self::Map { map, .. } => Some(map.cid_count()),
            Self::Directory { cid_count, .. } => *cid_count,
        }
    }
}

/// A CIDFont of Type 1 charstrings, in `GlyphData` or `GlyphDirectory`.
fn prepare_glyph_data(
    fonts: &FontData,
    cidfont: &FrozenDict,
    glyphs: &Type1Glyphs<'_>,
    used: &HashSet<u16>,
) -> Result<Prepared, String> {
    // Subroutines a Private dict locates by offset live in GlyphData; a
    // GlyphDirectory font may have none.
    let data = glyph_data(fonts, cidfont).unwrap_or_default();
    let fds = match fonts.get(cidfont, b"FDArray") {
        Some(Frozen::Array(entries)) => entries
            .iter()
            .map(|entry| match entry {
                Frozen::Dict(fd) => source_fd(fonts, fd, data),
                _ => Err("FDArray entry is not a dict".to_string()),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err("no FDArray".into()),
    };
    let font_matrix = matrix_scale(fonts, cidfont);
    let combined: Vec<Matrix> = fds
        .iter()
        .map(|fd| font_matrix.multiply(&fd.matrix))
        .collect();

    // The glyphs to embed: CID 0, which a CIDFont always has, and each used
    // CID the font has a glyph for.
    let mut cids: Vec<u16> = used.iter().copied().chain([0]).collect();
    cids.sort_unstable();
    cids.dedup();
    let found: Vec<(u16, usize, &[u8])> = cids
        .iter()
        .filter_map(|&cid| {
            let (fd, cs) = glyphs.glyph(usize::from(cid))?;
            (fd < fds.len()).then_some((cid, fd, cs))
        })
        .collect();

    // The top matrix: the combined matrix of the FD most glyphs use.
    let mut uses = vec![0usize; fds.len()];
    for &(_, fd, _) in &found {
        uses[fd] += 1;
    }
    let top_fd = (0..fds.len()).max_by_key(|&fd| uses[fd]).unwrap_or(0);
    let top = combined.get(top_fd).copied().unwrap_or(font_matrix);
    let top_inverse = top.invert().ok_or("singular FontMatrix")?;

    // Convert, folding any FD whose matrix differs into its outlines.
    let mut fd_out: Vec<Option<usize>> = vec![None; fds.len()];
    let mut out_fds: Vec<usize> = Vec::new();
    let mut converted: Vec<(u16, usize, Type2Glyph)> = Vec::new();
    for (cid, fd, cs) in found {
        let fold = if same(&combined[fd], &top) {
            Matrix::identity()
        } else {
            top_inverse.multiply(&combined[fd])
        };
        let source = &fds[fd];
        let Ok(glyph) =
            type1_to_type2::convert_charstring_transformed(cs, &source.subrs, source.len_iv, &fold)
        else {
            // A charstring that runs past the interpreter's limits, which
            // showing it raises `invalidfont` for, or whose outline Type 2
            // cannot write: the glyph is missing, so CID 0 shows.
            continue;
        };
        let out = *fd_out[fd].get_or_insert_with(|| {
            out_fds.push(fd);
            out_fds.len() - 1
        });
        converted.push((cid, out, glyph));
    }

    let mut cff = new_font(fonts, cidfont)?;
    cff.font_matrix = matrix_array(&top);
    cff.cid_count = cff
        .cid_count
        .max(glyphs.cid_count().unwrap_or(0) as u32)
        .max(converted.last().map_or(1, |&(cid, ..)| u32::from(cid) + 1));
    for &fd in &out_fds {
        let mut font_dict = FontDict::default();
        font_dict.private = fds[fd].private.clone();
        let widths: Vec<f64> = converted
            .iter()
            .filter(|&&(_, out, _)| out_fds[out] == fd)
            .map(|(_, _, g)| g.width)
            .collect();
        let (default_width_x, nominal_width_x) = type1_to_type2::choose_widths(&widths);
        font_dict.private.default_width_x = default_width_x;
        font_dict.private.nominal_width_x = nominal_width_x;
        cff.font_dicts.push(font_dict);
    }
    if cff.font_dicts.is_empty() {
        cff.font_dicts.push(FontDict::default());
    }
    if converted.first().is_none_or(|&(cid, ..)| cid != 0) {
        // CID 0 must exist; an empty .notdef stands in for a broken one.
        cff.glyphs.push(Glyph::new(0, 0, vec![14]));
    }
    let mut widths = BTreeMap::new();
    for (cid, out, glyph) in &converted {
        let private = &cff.font_dicts[*out].private;
        let charstring = glyph.charstring(private.default_width_x, private.nominal_width_x)?;
        cff.glyphs.push(Glyph::new(*cid, *out as u8, charstring));
        widths.insert(*cid, text_width(glyph.width, &top));
    }

    // Without a CID 0 either, the interpreter advances by `DW` (1000 when
    // absent) through the CIDFont's matrix.
    let dw = fonts
        .get(cidfont, b"DW")
        .and_then(Frozen::as_f64)
        .unwrap_or(1000.0);
    let default_width = widths
        .get(&0)
        .copied()
        .unwrap_or_else(|| text_width(dw, &font_matrix));
    let fd_matrices = vec![top; cff.font_dicts.len()];
    Ok(Prepared {
        cff,
        fd_matrices,
        widths,
        default_width,
        cidfont_matrix: font_matrix,
    })
}

/// A CIDFont loaded from CFF through `FontSetInit`.
fn prepare_cff(data: &[u8], name: &str, used: &HashSet<u16>) -> Result<Prepared, String> {
    let full = cff_writer::read_cid_font(data, name)?;
    let mut cff = full.subset(|cid| used.contains(&cid));
    cff.cid_count = cff
        .cid_count
        .max(cff.glyphs.last().map_or(1, |g| u32::from(g.cid) + 1));

    let top = matrix_of(&cff.font_matrix);
    let fd_matrices: Vec<Matrix> = cff
        .font_dicts
        .iter()
        .map(|fd| match &fd.font_matrix {
            Some(m) => top.multiply(&matrix_of(m)),
            None => top,
        })
        .collect();

    let mut widths = BTreeMap::new();
    for g in &cff.glyphs {
        let fd = &cff.font_dicts[usize::from(g.fd)];
        let r = type2_charstring::execute_type2_charstring(
            &g.charstring,
            &fd.local_subrs,
            &cff.global_subrs,
            fd.private.default_width_x,
            fd.private.nominal_width_x,
            true,
        )?;
        widths.insert(
            g.cid,
            text_width(r.width_x, &fd_matrices[usize::from(g.fd)]),
        );
    }
    let default_width = widths.get(&0).copied().unwrap_or(0);
    Ok(Prepared {
        cff,
        fd_matrices,
        widths,
        default_width,
        cidfont_matrix: top,
    })
}

/// A glyph advance in thousandths of text space.
fn text_width(width: f64, m: &Matrix) -> i32 {
    (m.transform_delta(width, 0.0).0 * 1000.0).round() as i32
}

// ---------------------------------------------------------------------------
// PostScript dictionaries
// ---------------------------------------------------------------------------

/// The CIDFont's `GlyphData` string.
fn glyph_data<'d>(fonts: &FontData, cidfont: &'d FrozenDict) -> Option<&'d [u8]> {
    match fonts.get(cidfont, b"GlyphData")? {
        Frozen::String(data) => Some(data),
        _ => None,
    }
}

/// The FontSet a CFF CIDFont was loaded from, and its name there.
fn cff_data<'d>(fonts: &FontData, cidfont: &'d FrozenDict) -> Option<(&'d [u8], String)> {
    let data = match fonts.get(cidfont, b"_CFFData")? {
        Frozen::String(data) => data,
        _ => return None,
    };
    let name = fonts
        .get(cidfont, b"FontName")
        .or_else(|| fonts.get(cidfont, b"CIDFontName"))
        .and_then(|o| bytes(fonts, o))?;
    Some((data, String::from_utf8_lossy(&name).into_owned()))
}

/// The bytes of a name or string.
fn bytes(fonts: &FontData, obj: &Frozen) -> Option<Vec<u8>> {
    match obj {
        Frozen::Name(id) => Some(fonts.name(*id).to_vec()),
        Frozen::String(s) => Some(s.to_vec()),
        _ => None,
    }
}

/// The numbers of an array.
fn numbers(obj: &Frozen) -> Option<Vec<f64>> {
    match obj {
        Frozen::Array(a) | Frozen::PackedArray(a) => a.iter().map(Frozen::as_f64).collect(),
        _ => None,
    }
}

/// A CFF font named after the CIDFont, with its `CIDSystemInfo`,
/// `CIDCount` and `FontBBox`.
fn new_font(fonts: &FontData, cidfont: &FrozenDict) -> Result<CidFont, String> {
    let name = fonts
        .get(cidfont, b"CIDFontName")
        .and_then(|o| bytes(fonts, o))
        .unwrap_or_else(|| b"CIDFont".to_vec());
    let info = match fonts.get(cidfont, b"CIDSystemInfo") {
        Some(Frozen::Dict(info)) => Some(info),
        _ => None,
    };
    let entry = |key: &[u8]| {
        info.and_then(|i| fonts.get(i, key))
            .and_then(|o| bytes(fonts, o))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let supplement = info
        .and_then(|i| fonts.get(i, b"Supplement"))
        .and_then(Frozen::as_i32)
        .unwrap_or(0);
    let mut font = CidFont::new(
        &cff_name(&name),
        &entry(b"Registry").unwrap_or_else(|| "Adobe".into()),
        &entry(b"Ordering").unwrap_or_else(|| "Identity".into()),
        supplement,
    );
    if let Some(&[a, b, c, d]) = fonts.get(cidfont, b"FontBBox").and_then(numbers).as_deref() {
        font.font_bbox = [a, b, c, d];
    }
    Ok(font)
}

/// A name the CFF Name INDEX accepts: printable ASCII without the
/// delimiters TN#5176 §7 excludes.
fn cff_name(name: &[u8]) -> String {
    let name: String = name
        .iter()
        .map(|&b| match b {
            33..=126 if !b"[](){}<>/%".contains(&b) => b as char,
            _ => '-',
        })
        .take(127)
        .collect();
    if name.is_empty() {
        "CIDFont".into()
    } else {
        name
    }
}

/// Resolve one `FDArray` font against the glyph data its subroutines live
/// in.
fn source_fd(fonts: &FontData, fd: &FrozenDict, data: &[u8]) -> Result<SourceFd, String> {
    let matrix = font_embedder::matrix(fonts, fd).unwrap_or(Matrix::identity());
    let Some(Frozen::Dict(private)) = fonts.get(fd, b"Private") else {
        return Ok(SourceFd {
            matrix,
            len_iv: 4,
            subrs: Vec::new(),
            private: PrivateDict::default(),
        });
    };
    let int = |key: &[u8]| fonts.get(private, key).and_then(Frozen::as_i64);
    let len_iv = match int(b"lenIV") {
        Some(v) if v < 0 => usize::MAX,
        Some(v) => usize::try_from(v).map_err(|_| "bad lenIV")?,
        None => 4,
    };
    // A `Subrs` array is the usual form; the offsets of PLRM Table 5.15
    // replace it, and are read only when SubrCount is present, as in
    // Ghostscript.
    let subrs = match (fonts.get(private, b"Subrs"), int(b"SubrCount")) {
        (Some(Frozen::Array(subrs)), _) => subrs
            .iter()
            .map(|s| match s {
                Frozen::String(s) => s.to_vec(),
                _ => Vec::new(),
            })
            .collect(),
        (_, Some(count)) => {
            let offset = |key: &[u8]| {
                int(key)
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or_else(|| format!("bad {}", String::from_utf8_lossy(key)))
            };
            cid_type0::subrs(
                data,
                offset(b"SubrMapOffset")?,
                offset(b"SDBytes")?,
                usize::try_from(count).map_err(|_| "bad SubrCount")?,
            )?
        }
        (_, None) => Vec::new(),
    };
    Ok(SourceFd {
        matrix,
        len_iv,
        subrs,
        private: private_dict(fonts, private),
    })
}

/// The hint values of a Type 1 Private dict, in CFF terms.
fn private_dict(fonts: &FontData, private: &FrozenDict) -> PrivateDict {
    let array = |key: &[u8]| {
        fonts
            .get(private, key)
            .and_then(numbers)
            .unwrap_or_default()
    };
    let number = |key: &[u8]| fonts.get(private, key).and_then(Frozen::as_f64);
    // StdHW and StdVW are one-element arrays in Type 1, numbers in CFF.
    let first = |key: &[u8]| array(key).first().copied().or_else(|| number(key));
    let mut p = PrivateDict::default();
    p.blue_values = array(b"BlueValues");
    p.other_blues = array(b"OtherBlues");
    p.family_blues = array(b"FamilyBlues");
    p.family_other_blues = array(b"FamilyOtherBlues");
    p.blue_scale = number(b"BlueScale");
    p.blue_shift = number(b"BlueShift");
    p.blue_fuzz = number(b"BlueFuzz");
    p.std_hw = first(b"StdHW");
    p.std_vw = first(b"StdVW");
    p.stem_snap_h = array(b"StemSnapH");
    p.stem_snap_v = array(b"StemSnapV");
    p.force_bold = matches!(fonts.get(private, b"ForceBold"), Some(Frozen::Bool(true)));
    p.language_group = fonts
        .get(private, b"LanguageGroup")
        .and_then(Frozen::as_i32);
    p.expansion_factor = number(b"ExpansionFactor");
    p
}

// ---------------------------------------------------------------------------
// PDF pieces
// ---------------------------------------------------------------------------

/// `/W`: the widths of used CIDs that differ from `/DW`, in runs of
/// consecutive CIDs.
fn w_array(font: &Prepared, used: &HashSet<u16>) -> Vec<PdfObj> {
    let mut cids: Vec<u16> = used
        .iter()
        .copied()
        .filter(|cid| font.width_of(*cid) != font.default_width)
        .collect();
    cids.sort_unstable();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cids.len() {
        let mut run = vec![PdfObj::Int(i64::from(font.width_of(cids[i])))];
        let mut j = i + 1;
        while j < cids.len() && cids[j] == cids[j - 1] + 1 {
            run.push(PdfObj::Int(i64::from(font.width_of(cids[j]))));
            j += 1;
        }
        out.push(PdfObj::Int(i64::from(cids[i])));
        out.push(PdfObj::Array(run));
        i = j;
    }
    out
}

/// A ToUnicode CMap for the used CIDs of a font in one of the Adobe
/// character collections stet has tables for, or `None` for any other
/// (including `Identity`, whose CIDs carry no meaning of their own).
fn to_unicode(font: &CidFont, used: &HashSet<u16>, name: &[u8]) -> Option<Vec<u8>> {
    if font.registry != "Adobe" {
        return None;
    }
    let ordering = font.ordering.as_bytes();
    let mut cids: Vec<u16> = used.iter().copied().collect();
    cids.sort_unstable();
    let entries: Vec<(u16, &str)> = cids
        .into_iter()
        .filter_map(|cid| Some((cid, cid_unicode::cid_to_text(ordering, cid)?)))
        .collect();
    if entries.is_empty() {
        return None;
    }

    let name = String::from_utf8_lossy(name);
    let mut cmap = format!(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /{name}-UCS def\n/CMapType 2 def\n\
         1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n"
    );
    for chunk in entries.chunks(100) {
        cmap.push_str(&format!("{} beginbfchar\n", chunk.len()));
        for (cid, text) in chunk {
            let utf16: String = text.encode_utf16().map(|u| format!("{u:04X}")).collect();
            cmap.push_str(&format!("<{cid:04X}> <{utf16}>\n"));
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    Some(cmap.into_bytes())
}

// ---------------------------------------------------------------------------
// Matrices
// ---------------------------------------------------------------------------

fn same(a: &Matrix, b: &Matrix) -> bool {
    matrix_array(a) == matrix_array(b)
}

fn matrix_array(m: &Matrix) -> [f64; 6] {
    [m.a, m.b, m.c, m.d, m.tx, m.ty]
}

fn matrix_of(m: &[f64; 6]) -> Matrix {
    Matrix::new(m[0], m[1], m[2], m[3], m[4], m[5])
}
