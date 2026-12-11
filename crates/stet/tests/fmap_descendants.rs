// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Type 0 fonts with FMapType 2–8 (PLRM 5.10.1) over every kind of base
//! font. Each character's font number indexes the font's `Encoding`, the
//! integer there its `FDepVector`, and the descendant shows the character
//! code as it would on its own.
//!
//! stet drew only Type 1 descendants: a Type 3 or Type 42 descendant drew
//! nothing and advanced nothing, `stringwidth` gave every character the
//! same width, and `charpath` added no outline. `pdftops` writes a PDF's
//! TrueType text as FMapType 2 fonts over Type 42 descendants, so its pages
//! came out blank. The widths are Ghostscript's, at 1000 points so they are
//! whole numbers: Helvetica's `A` is 667 and `B` 667.

mod common;

use common::{hex, sfnt};
use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// PostScript defining the descendants and checking numbers: `near`
/// divides by zero when a value is off, so the page fails to render.
///
/// - `/T42`: the test TrueType font, `A` its full-em square advancing 1000,
///   `B` its half-em bar advancing 500.
/// - `/T3`: a Type 3 font whose every glyph is a 600-unit square.
/// - `/C`: FMapType 2 (8/8) over Helvetica, `/T3` and `/T42`.
fn prelude() -> String {
    format!(
        r#"
/near {{ sub abs 0.01 gt {{ 1 0 div }} if }} def
/enc {{ 256 array 0 1 255 {{ 1 index exch /.notdef put }} for }} def
/T42 << /FontType 42 /FontName /T42 /FontMatrix [1 0 0 1 0 0] /FontBBox [0 0 1000 1000]
  /PaintType 0 /Encoding enc dup 65 /sq put dup 66 /bar put
  /CharStrings << /.notdef 0 /sq 1 /bar 2 >> /sfnts [<{}>] >> definefont pop
/T3 << /FontType 3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 600 600]
  /Encoding enc dup 65 /A put
  /BuildChar {{ pop pop 600 0 0 0 600 600 setcachedevice
    0 0 moveto 600 0 lineto 600 600 lineto closepath fill }} >> definefont pop
/composite {{ % name fmaptype encoding fdepvector extra-entries
  12 dict begin
    {{ def }} forall /FDepVector exch def /Encoding exch def /FMapType exch def
    /FontType 0 def /FontMatrix [1 0 0 1 0 0] def
  currentdict end definefont pop
}} def
/C 2 [0 1 2] [/Helvetica findfont /T3 findfont /T42 findfont] << >> composite
/advance {{ 0 0 moveto show currentpoint pop }} def
/width {{ stringwidth pop }} def
/error {{ stopped {{ $error /errorname get }} {{ /none }} ifelse }} def
"#,
        hex(&sfnt())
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

/// The size of each fill's device bounding box when `body` runs after
/// [`prelude`] on a 400 × 200 page at 72 dpi.
fn fill_sizes(body: &str) -> Vec<(f64, f64)> {
    let src = format!(
        "%!PS\n<< /PageSize [400 200] >> setpagedevice\n{}\n{body}\nshowpage\n",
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
                let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
                for s in &path.segments {
                    if let PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) = *s {
                        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                    }
                }
                Some((b[2] - b[0], b[3] - b[1]))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn every_kind_of_descendant_shows_and_advances() {
    passes("/C 1000 selectfont (\\000A\\001A\\002A\\002B) advance 2767 near");
}

/// The Type 42 square and bar, and the Type 3 square, are drawn.
#[test]
fn type42_and_type3_descendants_are_drawn() {
    let sizes = fill_sizes("/C 100 selectfont 10 50 moveto (\\002A\\002B\\001A) show");
    let near =
        |(w, h): (f64, f64), want: (f64, f64)| (w - want.0).abs() < 1.0 && (h - want.1).abs() < 1.0;
    assert_eq!(sizes.len(), 3, "{sizes:?}");
    assert!(near(sizes[0], (100.0, 100.0)), "{sizes:?}");
    assert!(near(sizes[1], (50.0, 100.0)), "{sizes:?}");
    assert!(near(sizes[2], (60.0, 60.0)), "{sizes:?}");
}

#[test]
fn stringwidth_measures_each_descendant() {
    passes(
        "/C 1000 selectfont (\\000A) width 667 near (\\001A) width 600 near \
         (\\002A) width 1000 near (\\002B) width 500 near",
    );
}

#[test]
fn charpath_takes_each_descendants_outline() {
    passes(
        "/C 1000 selectfont \
         newpath 0 0 moveto (\\002B) false charpath pathbbox \
         1000 near 500 near 0 near 0 near \
         newpath 0 0 moveto (\\001A) false charpath pathbbox \
         600 near 600 near 0 near 0 near \
         newpath 0 0 moveto (\\000A) false charpath pathbbox 4 1 roll pop pop pop 700 lt { 1 0 div } if",
    );
}

/// Each mapping of PLRM Table 5.11 picks the descendant and code it
/// describes; the widths are Ghostscript's.
#[test]
fn each_mapping_selects_its_descendant() {
    passes(
        "/F [/Helvetica findfont /T42 findfont] def \
         /C3 3 [0 1] F << /EscChar 255 >> composite \
         /C3 1000 selectfont (A\\377\\001A\\377\\000A) width 2334 near \
         /C4 4 [0 1] F << >> composite \
         /C4 1000 selectfont (A\\301\\302) width 2167 near \
         /C5 5 [0 1] F << >> composite \
         /C5 1000 selectfont (\\000A\\000\\301) width 1667 near \
         /C6 6 [0 1] F << /SubsVector <01 0080> >> composite \
         /C6 1000 selectfont (\\000A\\000\\301) width 1667 near \
         /C7 7 [0 1 254 { 0 } repeat 2] [/Helvetica findfont /T42 findfont /T42 findfont] << /EscChar 255 >> composite \
         /C7 1000 selectfont (\\377\\001A\\377\\377\\000B) width 1500 near \
         /C8 8 [0 1] F << /ShiftIn 15 /ShiftOut 14 >> composite \
         /C8 1000 selectfont (A\\016AB\\017A) width 2834 near",
    );
}

/// An escape after an escape, in a font with no parent to ascend to,
/// selects font 0 and is its character code (PLRM 5.10.3).
#[test]
fn an_escape_after_an_escape_is_a_code_of_font_0() {
    passes(
        "/C3 3 [0 1] [/Helvetica findfont /T42 findfont] << /EscChar 65 >> composite \
         /C3 1000 selectfont (BAAB) width 2001 near",
    );
}

/// The font number indexes `Encoding`, and `widthshow` keys on it, not on
/// the `FDepVector` index (Ghostscript).
#[test]
fn encoding_picks_the_descendant_and_widthshow_keys_the_font_number() {
    passes(
        "/X 2 [2 0] [/Helvetica findfont /T3 findfont /T42 findfont] << >> composite \
         /X 1000 selectfont (\\000A) width 1000 near (\\001A) width 667 near \
         0 0 moveto 1000 0 65 (\\000A\\001A) widthshow currentpoint pop 2667 near \
         0 0 moveto 1000 0 577 (\\000A\\001A) widthshow currentpoint pop 1667 near",
    );
}

#[test]
fn cshow_gives_each_code_width_and_descendant() {
    passes(
        "/C 1000 selectfont 0 0 moveto \
         /seen 3 array def /i 0 def \
         { pop pop currentfont /FontType get 2 array astore seen exch i exch put /i i 1 add def } \
         (\\000A\\001A\\002B) cshow \
         seen 0 get aload pop 1 ne { 1 0 div } if 65 ne { 1 0 div } if \
         seen 1 get aload pop 3 ne { 1 0 div } if 65 ne { 1 0 div } if \
         seen 2 get aload pop 42 ne { 1 0 div } if 66 ne { 1 0 div } if \
         /w 0 def { pop exch pop w add /w exch def } (\\000A\\001A\\002B) cshow w 1767 near",
    );
}

/// Ghostscript: a font number past the end of `Encoding`, or a string
/// that ends inside a code or after an escape, is a `rangecheck`.
#[test]
fn a_bad_font_number_or_a_cut_off_code_is_a_rangecheck() {
    passes(
        "/C 1000 selectfont \
         { (\\005A) stringwidth } error /rangecheck ne { 1 0 div } if \
         { 0 0 moveto (\\005A) show } error /rangecheck ne { 1 0 div } if \
         { (\\000A\\002) stringwidth } error /rangecheck ne { 1 0 div } if \
         /C3 3 [0 1] [/Helvetica findfont /T42 findfont] << /EscChar 255 >> composite \
         /C3 1000 selectfont { (A\\377) stringwidth } error /rangecheck ne { 1 0 div } if",
    );
}
