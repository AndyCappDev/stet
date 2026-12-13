// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Glyphs shown by name are text in PDF output.
//!
//! The PDF device writes text from `Text` elements and leaves out the glyph
//! outlines beside them. `glyphshow` made only the outline, so its glyphs
//! were missing from every page that also had `show` text, and so were those
//! a CMap picks by name in a base font. They now have a `Text` element, with
//! the code the font's `Encoding` gives the glyph, or one made up for it.
//!
//! Each test draws a job through the interpreter, and again through PDF
//! output and the PDF reader, and compares the glyphs' outlines.
#![cfg(feature = "pdf-output")]

mod common;

use common::{hex, sfnt};
use stet::{DisplayElement, Interpreter, TextExtraction};
use stet_fonts::geometry::PathSegment;

/// The bounding box of each fill and stroke, in tenths of a point.
fn boxes<'a>(elements: impl IntoIterator<Item = &'a DisplayElement>) -> Vec<[i64; 4]> {
    elements
        .into_iter()
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } | DisplayElement::Stroke { path, .. } => {
                let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
                for s in &path.segments {
                    let (x, y) = match *s {
                        PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => (x, y),
                        PathSegment::CurveTo { x3, y3, .. } => (x3, y3),
                        PathSegment::ClosePath => continue,
                    };
                    b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                }
                Some(b.map(|v| (v * 10.0).round() as i64))
            }
            _ => None,
        })
        .collect()
}

/// Draws `body` both ways on a 600 × 400 page, checks that the outlines are
/// the same, and returns how many there are, the text of the PDF page, and
/// the PDF.
fn same_in_pdf(body: &str) -> (usize, String, Vec<u8>) {
    let ps = format!("%!PS\n<< /PageSize [600 400] >> setpagedevice\n{body}\nshowpage\n");
    let mut interp = Interpreter::builder().suppress_output().build();
    let pages = interp.render_to_display_list(ps.as_bytes(), 72.0).unwrap();
    let pdf = interp.render_to_pdf(ps.as_bytes(), 72.0).unwrap();
    let mut doc = stet_pdf_reader::PdfDocument::from_bytes(&pdf).unwrap();
    doc.set_host_files(false);
    doc.set_text_extraction(TextExtraction::Runs);
    let mut text = String::new();
    let mut count = 0;
    for (i, page) in pages.iter().enumerate() {
        let expected = boxes(page.display_list.elements());
        let list = doc.render_page(i, 72.0).unwrap();
        let drawn = boxes(list.elements());
        assert_eq!(drawn.len(), expected.len(), "page {i}");
        for (a, b) in drawn.iter().zip(&expected) {
            let near = a.iter().zip(b).all(|(a, b)| (a - b).abs() <= 1);
            assert!(near, "page {i}: {drawn:?}\n{expected:?}");
        }
        count += expected.len();
        for e in list.elements() {
            if let DisplayElement::TextRun { params } = e {
                text.push_str(&params.text);
            }
        }
    }
    (count, text, pdf)
}

/// How many font resources the PDF has.
fn font_count(pdf: &[u8]) -> usize {
    let key = b"/FirstChar";
    pdf.windows(key.len()).filter(|w| w == key).count()
}

/// Encoded and unencoded names, in a referenced and an embedded font. The
/// made-up codes are ones the `Encoding` leaves free, so the glyphs share
/// the font resource of the `show` text, in every size and after `restore`.
#[test]
fn type1_glyphs_by_name() {
    for font in ["Helvetica", "NimbusRoman-Regular"] {
        let (count, text, pdf) = same_in_pdf(&format!(
            "/{font} 40 selectfont 20 300 moveto (show) show\n\
             /A glyphshow /B glyphshow /Aacute glyphshow /one glyphshow /zcaron glyphshow\n\
             save /{font} 20 selectfont 20 200 moveto /Aacute glyphshow /ccaron glyphshow restore\n\
             showpage\n\
             /{font} 30 selectfont 20 200 moveto (x) show /Aacute glyphshow"
        ));
        // ž and č are two outlines in one fill each.
        assert_eq!(count, 13, "{font}");
        assert_eq!(text, "showABÁ1žÁčxÁ", "{font}");
        assert_eq!(font_count(&pdf), 1, "{font}");
    }
}

/// More glyphs than one encoding holds.
#[test]
fn more_unencoded_glyphs_than_codes() {
    let (count, _, pdf) = same_in_pdf(
        "/NimbusRoman-Regular 10 selectfont 10 10 moveto (A) show\n\
         /n 0 def\n\
         /NimbusRoman-Regular findfont /CharStrings get [ exch { pop } forall ]\n\
         { dup /.notdef eq { pop } {\n\
             n 25 mod 20 mul 10 add n 25 idiv 10 mul 30 add moveto glyphshow\n\
             /n n 1 add def } ifelse } forall",
    );
    assert!(count > 300, "{count}");
    assert!(font_count(&pdf) >= 2);
}

/// A Type 42 font: its glyph indices are found by name too.
#[test]
fn type42_glyphs_by_name() {
    let (count, _, _) = same_in_pdf(&format!(
        "/enc 256 array 0 1 255 {{ 1 index exch /.notdef put }} for def\n\
         /T42 << /FontType 42 /FontName /T42 /FontMatrix [1 0 0 1 0 0] /FontBBox [0 0 1 1]\n\
           /PaintType 0 /Encoding enc dup 65 /sq put\n\
           /CharStrings << /.notdef 0 /sq 1 /bar 2 >> /sfnts [<{}>] >> definefont pop\n\
         /T42 40 selectfont 20 200 moveto (A) show /bar glyphshow /sq glyphshow",
        hex(&sfnt())
    ));
    assert_eq!(count, 3);
}

/// A Type 2 font, from the bundled CFF FontSet. Its resource took its
/// encoding from the first instance alone, which would lose the made-up
/// codes, and lost those of a font re-encoded in two halves.
#[test]
fn type2_glyphs_by_name() {
    let load = "/NimbusRoman-Regular-CFF /FontSet findresource /NimbusRoman-Regular get\n\
                dup /FontType get 2 ne { 1 0 div } if /CFF exch definefont pop\n";
    let (count, text, pdf) = same_in_pdf(&format!(
        "{load}/CFF 40 selectfont 20 300 moveto (show) show\n\
         /A glyphshow /Aacute glyphshow /zcaron glyphshow (B) show"
    ));
    assert_eq!((count, text.as_str()), (8, "showAÁžB"));
    assert_eq!(font_count(&pdf), 1);

    let (count, text, pdf) = same_in_pdf(&format!(
        "{load}/half {{ % code name -> sets the font\n\
           256 array 0 1 255 {{ 1 index exch /.notdef put }} for\n\
           dup 4 2 roll put /enc exch def\n\
           /CFF findfont dup length dict copy dup /FID undef dup /Encoding enc put\n\
           /Half exch definefont 40 scalefont setfont }} def\n\
         65 /A half 20 300 moveto (A) show 66 /B half (B) show"
    ));
    assert_eq!((count, text.as_str()), (2, "AB"));
    assert_eq!(font_count(&pdf), 1);
}

/// `.notdef` with an outline, and no code: it is drawn, as no text.
#[test]
fn notdef_without_a_code_is_drawn() {
    let (count, text, _) = same_in_pdf(&format!(
        "/T42 << /FontType 42 /FontName /T42 /FontMatrix [1 0 0 1 0 0] /FontBBox [0 0 1 1]\n\
           /PaintType 0 /Encoding [/A 255 {{ /B }} repeat]\n\
           /CharStrings << /.notdef 2 /A 1 /B 1 >> /sfnts [<{}>] >> definefont pop\n\
         /T42 40 selectfont 20 200 moveto <00> show /nosuch glyphshow <00> show",
        hex(&sfnt())
    ));
    assert_eq!((count, text.as_str()), (3, "AA"));
}

/// Stroked glyphs, and glyphs under a `Metrics` that moves them.
#[test]
fn stroked_and_moved_glyphs() {
    let (count, text, _) = same_in_pdf(
        "/copy1 { findfont dup length 3 add dict copy dup /FID undef } def\n\
         /Helvetica copy1 dup /PaintType 2 put dup /StrokeWidth 20 put\n\
           dup /FontName /Outlined put /Outlined exch definefont pop\n\
         /Helvetica copy1 dup /Metrics << /Aacute [200 900] >> put\n\
           dup /FontName /Moved put /Moved exch definefont pop\n\
         /Moved 40 selectfont 20 100 moveto (A) show /Aacute glyphshow /Aacute glyphshow (A) show\n\
         /Outlined 40 selectfont 20 200 moveto (A) show /Aacute glyphshow",
    );
    assert_eq!((count, text.as_str()), (6, "AÁÁAAÁ"));
}

/// Names a CMap picks in a base font, shown through every path that has its
/// own: `show`, and `xshow`; and measured, which must leave nothing behind.
#[test]
fn names_from_a_cmap() {
    let (count, text, _) = same_in_pdf(
        "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
         /CMapName /Named def /CMapType 1 def\n\
         1 begincodespacerange <00> <FF> endcodespacerange\n\
         3 beginbfchar <41> /Aacute <42> /B <43> /zcaron endbfchar\n\
         endcmap CMapName currentdict /CMap defineresource pop end end\n\
         /C /Named [/Helvetica findfont] composefont pop\n\
         /Helvetica 40 selectfont 20 300 moveto (x) show\n\
         /C 40 selectfont (ABC) show (ABC) stringwidth pop pop\n\
         20 200 moveto (AB) [50 50] xshow",
    );
    assert_eq!((count, text.as_str()), (6, "xÁBžÁB"));
}
