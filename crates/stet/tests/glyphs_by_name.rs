// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A base font's glyphs by name: `glyphshow` looks its operand up in the
//! font's `CharStrings`, and `show` the name the `Encoding` gives a code.
//! A name the font has no glyph for shows `.notdef` (PLRM, `glyphshow`).
//!
//! stet's `glyphshow` raised `invalidfont` for every Type 42 font, whose
//! `CharStrings` hold glyph indices, raised `undefined` for a missing name,
//! and ignored `Metrics`; `show` drew nothing for a code whose name the
//! font lacked, and did not advance; and a Type 42 font's `stringwidth`
//! and `charpath` read past a `GlyphDirectory`. The numbers are
//! Ghostscript's, with Helvetica's `.notdef` 278 wide and `A` and `B` 667.

mod common;

use common::{hex, sfnt};
use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// Glyph 2 of [`sfnt`], the half-em bar, as its `glyf` bytes.
fn bar_glyph() -> Vec<u8> {
    let font = sfnt();
    let table = |tag: &[u8; 4]| {
        let count = u16::from_be_bytes([font[4], font[5]]) as usize;
        (0..count)
            .map(|i| &font[12 + 16 * i..28 + 16 * i])
            .find(|record| &record[..4] == tag)
            .map(|record| {
                let offset = u32::from_be_bytes(record[8..12].try_into().unwrap()) as usize;
                let len = u32::from_be_bytes(record[12..16].try_into().unwrap()) as usize;
                &font[offset..offset + len]
            })
            .unwrap()
    };
    let loca = table(b"loca");
    let at = |i: usize| u16::from_be_bytes([loca[2 * i], loca[2 * i + 1]]) as usize * 2;
    table(b"glyf")[at(2)..at(3)].to_vec()
}

/// PostScript defining the fonts, and `near`, which divides by zero when a
/// value is off, so the page fails to render.
///
/// - `/T42`: the test TrueType font, `/sq` its full-em square advancing
///   1000, `/bar` its half-em bar advancing 500, `.notdef` empty and
///   advancing 250. Its `Encoding` names only `C`, as `/gone`, which it
///   has no glyph for.
/// - `/T42N`: the same font, with no `.notdef` entry.
/// - `/T42D`: the same font, with a `GlyphDirectory` giving glyph 1 the
///   bar's outline; `A` is glyph 1.
/// - `/H4`: Helvetica, its `A` encoded as `/nothere`.
/// - `/H2`: Helvetica, with `Metrics` making `A` 100 wide.
fn prelude() -> String {
    let font = hex(&sfnt());
    format!(
        r#"
/near {{ sub abs 0.01 gt {{ 1 0 div }} if }} def
/enc {{ 256 array 0 1 255 {{ 1 index exch /.notdef put }} for }} def
/T42 << /FontType 42 /FontName /T42 /FontMatrix [1 0 0 1 0 0] /FontBBox [0 0 1000 1000]
  /PaintType 0 /Encoding enc dup 67 /gone put
  /CharStrings << /.notdef 0 /sq 1 /bar 2 >> /sfnts [<{font}>] >> definefont pop
/T42N << /FontType 42 /FontName /T42N /FontMatrix [1 0 0 1 0 0] /FontBBox [0 0 1000 1000]
  /PaintType 0 /Encoding enc /CharStrings << /sq 1 /bar 2 >> /sfnts [<{font}>] >> definefont pop
/T42D << /FontType 42 /FontName /T42D /FontMatrix [1 0 0 1 0 0] /FontBBox [0 0 1000 1000]
  /PaintType 0 /Encoding enc dup 65 /sq put /CharStrings << /.notdef 0 /sq 1 >>
  /GlyphDirectory << 1 <{bar}> >> /sfnts [<{font}>] >> definefont pop
/H4 /Helvetica findfont dup length dict copy
  dup /Encoding 2 copy get 256 array copy dup 65 /nothere put put definefont pop
/H2 /Helvetica findfont dup length dict copy dup /Metrics << /A 100 >> put definefont pop
/advance {{ 0 0 moveto glyphshow currentpoint pop }} def
"#,
        bar = hex(&bar_glyph())
    )
}

/// Runs `body` after [`prelude`]; a passing program renders one page.
fn passes(body: &str) {
    let src = format!("%!PS\n{}\n{body}\nshowpage\n", prelude());
    let mut interp = Interpreter::builder().suppress_output().build();
    match interp.render(src.as_bytes(), 18.0) {
        Ok(pages) => assert_eq!(pages.len(), 1),
        Err(e) => panic!("{e:?}"),
    }
}

/// The width of each fill `body` draws after [`prelude`], on a 300 × 150
/// page at 72 dpi, rounded to a tenth.
fn fill_widths(body: &str) -> Vec<f64> {
    let src = format!(
        "%!PS\n<< /PageSize [300 150] >> setpagedevice\n{}\n{body}\nshowpage\n",
        prelude()
    );
    let mut interp = Interpreter::builder().suppress_output().build();
    let pages = interp
        .render_to_display_list(src.as_bytes(), 72.0)
        .expect("renders");
    pages[0]
        .display_list
        .elements()
        .iter()
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => {
                let xs = path.segments.iter().filter_map(|s| match *s {
                    PathSegment::MoveTo(x, _) | PathSegment::LineTo(x, _) => Some(x),
                    _ => None,
                });
                let (lo, hi) = xs.fold((f64::MAX, f64::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
                Some(((hi - lo) * 10.0).round() / 10.0)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn glyphshow_takes_a_type42_glyph_by_name() {
    passes("/T42 1000 selectfont /sq advance 1000 near /bar advance 500 near");
    assert_eq!(
        fill_widths("/T42 50 selectfont 10 10 moveto /sq glyphshow /bar glyphshow"),
        vec![50.0, 25.0]
    );
}

#[test]
fn glyphshow_shows_notdef_for_a_name_the_font_lacks() {
    passes(
        "/T42 1000 selectfont /nothere advance 250 near \
         /T42N 1000 selectfont /nothere advance 250 near \
         /Helvetica 1000 selectfont /nothere advance 278 near",
    );
}

/// The name the `Encoding` gives a code is looked up as `glyphshow` looks
/// up its operand, by every show operator.
#[test]
fn show_shows_notdef_for_an_encoded_name_the_font_lacks() {
    passes(
        "/H4 1000 selectfont \
         0 0 moveto (A) show currentpoint pop 278 near \
         (A) stringwidth pop 278 near \
         newpath 0 0 moveto (AB) false charpath currentpoint pop 945 near \
         0 0 moveto 50 0 (AA) ashow currentpoint pop 656 near \
         /T42 1000 selectfont \
         0 0 moveto (C) show currentpoint pop 250 near \
         (C) stringwidth pop 250 near",
    );
}

#[test]
fn glyphshow_uses_the_fonts_metrics() {
    passes("/H2 1000 selectfont /A advance 100 near /B advance 667 near");
}

/// `stringwidth` and `charpath` take a Type 42 glyph from its
/// `GlyphDirectory`, as `show` does: the bar's outline, with the square's
/// advance from the `hmtx` table.
#[test]
fn a_type42_glyph_directory_serves_every_operator() {
    passes(
        "/T42D 1000 selectfont (A) stringwidth pop 1000 near \
         newpath 0 0 moveto (A) false charpath pathbbox \
         1000 near 500 near 0 near 0 near",
    );
    assert_eq!(
        fill_widths("/T42D 50 selectfont 10 10 moveto (A) show"),
        vec![25.0]
    );
}

/// An `Encoding` may be shorter than 256 elements, or an interval of a
/// longer array. stet read it from the start of the array's storage and past
/// its end, which stopped the interpreter. A code past the end shows
/// `.notdef`, as in Ghostscript.
#[test]
fn an_encoding_is_read_within_its_own_elements() {
    passes(
        "/as { /Helvetica findfont dup length dict copy dup /FID undef\n\
           dup 3 -1 roll /Encoding exch put /X exch definefont 1000 scalefont setfont } def\n\
         /width { stringwidth pop } def\n\
         [/.notdef /A] as (\\001) width 667 near (\\005\\377) width 556 near\n\
         0 0 moveto (\\005\\001) show currentpoint pop 945 near\n\
         [300 { /space } repeat] dup 11 /A put 10 256 getinterval as\n\
         (\\001) width 667 near (\\013) width 278 near",
    );
}
