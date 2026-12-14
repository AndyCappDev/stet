// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Two instances of one font whose encodings disagree keep their own glyphs
//! in PDF output.
//!
//! stet-pdf gave every instance of a font name one PDF font resource, with
//! the encodings merged code by code, first instance first. pdftops
//! re-encodes a font beside the original — ZapfDingbats with a custom
//! encoding, say — so the second instance drew the first one's glyphs. A
//! PDF font has one encoding, so each such instance now gets its own
//! resource; instances whose encodings agree still share one, as dvips's
//! re-encoded copies do.
//!
//! The codes that show `.notdef` are part of an encoding too. stet-pdf gave
//! them no width, so the text after one moved left; left them out of
//! `/Differences`, so that a reader drew the glyph of the font's built-in or
//! standard encoding; and gave them another instance's glyph when one
//! encoded the code.
#![cfg(feature = "pdf-output")]

use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// `font` twice: re-encoded so that code 65 (`A`) names `/period`, then as it
/// is, each showing `(A)`.
fn job(font: &str) -> Vec<u8> {
    format!(
        "%!PS\n<< /PageSize [300 100] >> setpagedevice\n\
         /{font} findfont dup length dict begin\n\
           {{ 1 index /FID ne {{ def }} {{ pop pop }} ifelse }} forall\n\
           /Encoding 256 array 0 1 255 {{ 1 index exch /.notdef put }} for\n\
             dup 65 /period put def\n\
           currentdict end /Recoded exch definefont pop\n\
         /Recoded findfont 50 scalefont setfont 20 30 moveto (A) show\n\
         /{font} findfont 50 scalefont setfont 150 30 moveto (A) show\n\
         showpage\n"
    )
    .into_bytes()
}

/// Each fill's bounding box, rounded to a tenth of a point.
fn boxes<'a>(elements: impl Iterator<Item = &'a DisplayElement>) -> Vec<[i64; 4]> {
    elements
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => {
                let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
                for s in &path.segments {
                    let pts: &[(f64, f64)] = match s {
                        PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => &[(*x, *y)],
                        PathSegment::CurveTo { x3, y3, .. } => &[(*x3, *y3)],
                        PathSegment::ClosePath => &[],
                    };
                    for &(x, y) in pts {
                        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                    }
                }
                Some(b.map(|v| (v * 10.0).round() as i64))
            }
            _ => None,
        })
        .collect()
}

fn same_in_pdf(font: &str) {
    let expected = drawn_the_same(&job(font));
    // A period and an A: different glyphs.
    assert_eq!(expected.len(), 2, "{expected:?}");
    assert_ne!(
        expected[0][2] - expected[0][0],
        expected[1][2] - expected[1][0]
    );
}

/// Checks that the PDF of `ps` draws the glyphs the interpreter does, and
/// returns their boxes.
fn drawn_the_same(ps: &[u8]) -> Vec<[i64; 4]> {
    let mut interp = Interpreter::builder().build();
    let pages = interp.render_to_display_list(ps, 72.0).unwrap();
    let expected = boxes(pages[0].display_list.elements().iter());
    let pdf = Interpreter::builder()
        .build()
        .render_to_pdf(ps, 72.0)
        .unwrap();
    // Read with the machine's fonts off: a referenced font is then drawn
    // with the reader's own copy, the same file the interpreter used. An
    // installed copy can differ, or be the OpenType one, and the result
    // would depend on the machine.
    let mut doc = stet_pdf_reader::PdfDocument::from_bytes(&pdf).unwrap();
    doc.set_host_files(false);
    let list = doc.render_page(0, 72.0).unwrap();
    assert_eq!(boxes(list.elements().iter()), expected);
    expected
}

/// A standard 14 font is referenced, not embedded: each resource carries
/// its own `/Differences`.
#[test]
fn referenced_font_keeps_each_encoding() {
    same_in_pdf("Helvetica");
}

/// An embedded font: each resource embeds the glyphs its encoding names.
#[test]
fn embedded_font_keeps_each_encoding() {
    same_in_pdf("NimbusRoman-Regular");
}

/// Defines `encoded`, which takes a font, and an array of codes and names,
/// and sets a copy of the font with an encoding of those alone, at 40
/// points.
const ENCODED: &str = "%!PS\n<< /PageSize [300 100] >> setpagedevice\n\
     /encoded { /pairs exch def dup length dict copy dup /FID undef\n\
       dup /Encoding 256 array 0 1 255 { 1 index exch /.notdef put } for\n\
       0 2 pairs length 1 sub { 1 index exch pairs exch 2 getinterval aload pop put } for put\n\
       /Encoded exch definefont 40 scalefont setfont } def\n";

/// Codes the encoding gives `.notdef`, a name the font lacks, and nothing at
/// all, its array being short.
#[test]
fn notdef_codes_advance_and_draw_no_glyph() {
    for font in [
        "/Helvetica findfont",
        "/NimbusRoman-Regular findfont",
        "/NimbusRoman-Regular-CFF /FontSet findresource /NimbusRoman-Regular get",
    ] {
        let ps = format!(
            "{ENCODED}{font} [65 /A 67 /nosuch] encoded\n\
             10 50 moveto (ABACA) show\n\
             {font} dup length dict copy dup /FID undef\n\
             dup /Encoding [66 {{ /.notdef }} repeat] dup 65 /A put put\n\
             /Short exch definefont 40 scalefont setfont 10 10 moveto (ABA) show showpage"
        );
        assert_eq!(drawn_the_same(ps.as_bytes()).len(), 5, "{font}");
    }
}

/// Two instances, one with a glyph at a code the other shows `.notdef` for:
/// whichever comes first, and though the code is shown last.
#[test]
fn a_shown_notdef_is_not_another_instances_glyph() {
    for font in ["Helvetica", "NimbusRoman-Regular"] {
        let without = format!("/{font} findfont [65 /A] encoded");
        let with = format!("/{font} findfont [65 /A 66 /B] encoded");
        for body in [
            format!("{without} (ABA) show {with} (ABA) show"),
            format!("{with} (ABA) show {without} (ABA) show"),
            format!("{without} currentfont (A) show {with} (B) show setfont (BA) show"),
        ] {
            let ps = format!("{ENCODED}10 50 moveto {body} showpage");
            drawn_the_same(ps.as_bytes());
        }
    }
}
