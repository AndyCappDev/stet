// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Type 42 text in PDF output draws the glyphs the page does.
//!
//! PostScript finds a Type 42 glyph by name: the `Encoding` names a code's
//! glyph, and `CharStrings` gives its index in the TrueType data, whose own
//! `cmap` table is never read and often missing (pdftops leaves it out).
//! stet embedded the data as it was, for a PDF reader to find the glyphs by
//! name, so readers drew boxes or the wrong glyphs, and nothing at all for a
//! font that keeps its outlines in a `GlyphDirectory`.

#![cfg(feature = "pdf-output")]

mod common;

use common::{hex, sfnt, sfnt_with_cmap};
use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// `/name sfnts encoding charstrings entries t42`: a Type 42 font, with
/// `entries`, a dict, added.
const T42: &str = "/enc { 256 array 0 1 255 { 1 index exch /.notdef put } for } def\n\
    /t42 { 20 dict begin { def } forall /CharStrings exch def /Encoding exch def\n\
      /sfnts exch def /FontName exch def /FontType 42 def /PaintType 0 def\n\
      /FontMatrix matrix def /FontBBox [0 0 1 1] def\n\
      FontName currentdict end definefont pop } def\n";

/// Each page's fills as bounding boxes in points, rounded to a tenth.
type Pages = Vec<Vec<[f64; 4]>>;

fn boxes<'a>(elements: impl Iterator<Item = &'a DisplayElement>) -> Vec<[f64; 4]> {
    elements
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => {
                let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
                for s in &path.segments {
                    if let PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) = *s {
                        let y = 200.0 - y;
                        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                    }
                }
                Some(b.map(|v| (v * 10.0).round() / 10.0 + 0.0))
            }
            _ => None,
        })
        .collect()
}

/// What `body` draws, checked to be the same on the page and, read back, in
/// the PDF it makes.
fn drawn(body: &str) -> Pages {
    let job = format!("%!PS\n<< /PageSize [300 200] >> setpagedevice\n{T42}{body}\nshowpage\n");
    let mut interp = Interpreter::builder().suppress_output().build();
    let page: Pages = interp
        .render_to_display_list(job.as_bytes(), 72.0)
        .expect("renders")
        .iter()
        .map(|p| boxes(p.display_list.elements().iter()))
        .collect();
    let pdf = Interpreter::builder()
        .suppress_output()
        .build()
        .render_to_pdf(job.as_bytes(), 72.0)
        .expect("writes a PDF");
    let doc = stet_pdf_reader::PdfDocument::from_bytes(&pdf).expect("reads back");
    let read: Pages = (0..doc.page_count())
        .map(|i| boxes(doc.render_page(i, 72.0).expect("renders").elements().iter()))
        .collect();
    assert_eq!(page, read, "page, then PDF");
    page
}

/// A font without a `cmap`, whose glyph names say nothing, at codes above
/// and below ASCII, and one name at two codes.
#[test]
fn a_font_without_a_cmap() {
    let font = hex(&sfnt());
    assert_eq!(
        drawn(&format!(
            "/F [<{font}>] enc dup 1 /c01 put dup 65 /c41 put dup 200 /c01 put\n\
               << /.notdef 0 /c01 1 /c41 2 >> << >> t42\n\
             /F 20 selectfont 10 100 moveto <0141C8> show"
        )),
        [[
            [10.0, 100.0, 30.0, 120.0],
            [30.0, 100.0, 40.0, 120.0],
            [40.0, 100.0, 60.0, 120.0]
        ]]
    );
}

/// A `cmap` or a glyph name that points elsewhere does not change the glyph:
/// `A` is the bar, though the font's `cmap` says it is the square.
#[test]
fn a_cmap_that_disagrees_with_charstrings() {
    let font = hex(&sfnt_with_cmap(&[(65, 1), (66, 2)]));
    assert_eq!(
        drawn(&format!(
            "/F [<{font}>] enc dup 65 /A put dup 66 /g2 put\n\
               << /.notdef 0 /A 2 /g2 1 >> << >> t42\n\
             /F 20 selectfont 10 100 moveto (AB) show"
        )),
        [[[10.0, 100.0, 20.0, 120.0], [20.0, 100.0, 40.0, 120.0]]]
    );
}

/// A code with no glyph shows `.notdef`, the glyph `CharStrings` says it is,
/// and advances by its width.
#[test]
fn a_code_without_a_glyph_shows_notdef() {
    let font = hex(&sfnt());
    assert_eq!(
        drawn(&format!(
            "/F [<{font}>] enc dup 65 /sq put dup 66 /gone put << /.notdef 2 /sq 1 >> << >> t42\n\
             /F 20 selectfont 10 100 moveto (ABCA) show"
        )),
        [[
            [10.0, 100.0, 30.0, 120.0],
            [30.0, 100.0, 40.0, 120.0],
            [40.0, 100.0, 50.0, 120.0],
            [50.0, 100.0, 70.0, 120.0]
        ]]
    );
    // Glyph 0, which is empty and 250 wide.
    assert_eq!(
        drawn(&format!(
            "/F [<{font}>] enc dup 65 /sq put << /sq 1 >> << >> t42\n\
             /F 20 selectfont 10 100 moveto (A) show (B) show (A) show"
        )),
        [[[10.0, 100.0, 30.0, 120.0], [35.0, 100.0, 55.0, 120.0]]]
    );
}

/// Instances of one font that each encode some of the codes.
#[test]
fn instances_that_encode_different_codes() {
    let font = hex(&sfnt());
    assert_eq!(
        drawn(&format!(
            "/sf [<{font}>] def /cs << /.notdef 0 /sq 1 /bar 2 >> def\n\
             /F sf enc dup 65 /sq put cs << >> t42 /F 20 selectfont 10 100 moveto (A) show\n\
             /F sf enc dup 66 /bar put cs << >> t42 /F 20 selectfont 50 100 moveto (B) show"
        )),
        [[[10.0, 100.0, 30.0, 120.0], [50.0, 100.0, 60.0, 120.0]]]
    );
}

/// A font downloaded glyph by glyph: each page adds the outline it needs to
/// `GlyphDirectory`, and the `sfnts` data has neither `glyf` nor `loca`.
#[test]
fn a_glyph_directory_that_grows() {
    let font = sfnt();
    let count = usize::from(u16::from_be_bytes([font[4], font[5]]));
    let record = |i: usize| 12 + 16 * i;
    let table = |tag: &[u8]| {
        let at = (0..count)
            .map(record)
            .find(|&at| &font[at..at + 4] == tag)
            .unwrap();
        let word = |at: usize| u32::from_be_bytes(font[at..at + 4].try_into().unwrap()) as usize;
        &font[word(at + 8)..word(at + 8) + word(at + 12)]
    };
    let glyph = |gid: usize| {
        let loca = table(b"loca");
        let at = |i: usize| 2 * usize::from(u16::from_be_bytes([loca[2 * i], loca[2 * i + 1]]));
        hex(&table(b"glyf")[at(gid)..at(gid + 1)])
    };
    // Renamed, the tables are not there.
    let mut bare = font.clone();
    for i in 0..count {
        let tag = &mut bare[record(i)..record(i) + 4];
        if tag == b"glyf" || tag == b"loca" {
            tag[0] = b'x';
        }
    }
    assert_eq!(
        drawn(&format!(
            "/F [<{bare}>] enc dup 65 /sq put dup 66 /bar put << /.notdef 0 /sq 1 /bar 2 >>\n\
               << /GlyphDirectory 3 dict >> t42\n\
             /download {{ /F findfont /GlyphDirectory get 3 1 roll put }} def\n\
             1 <{square}> download /F 20 selectfont 10 100 moveto (A) show showpage\n\
             2 <{bar}> download /F 20 selectfont 10 100 moveto (BA) show",
            bare = hex(&bare),
            square = glyph(1),
            bar = glyph(2),
        )),
        [
            vec![[10.0, 100.0, 30.0, 120.0]],
            vec![[10.0, 100.0, 20.0, 120.0], [20.0, 100.0, 40.0, 120.0]]
        ]
    );
}
