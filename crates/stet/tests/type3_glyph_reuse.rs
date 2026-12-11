// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A Type 3 glyph is built once and its marks reused, so long as reusing
//! them draws what building it again would.
//!
//! The marks are kept in device space, and stet replayed them under any
//! CTM: a glyph shown again after a `scale` came out at its first size. It
//! left a clip the glyph set where the glyph was first drawn, so a glyph
//! clipping to its own box drew only once, and put back the clip it was
//! first drawn inside, wherever it was drawn again. And a glyph procedure
//! that shows a second Type 3 font lost its own width to the second font's
//! glyph, which cleared it when it was built.

use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// Two Type 3 fonts whose glyph `A` is a square: `/Sq` 600 units wide,
/// cached; `/Small` 300 units, drawn with `setcharwidth`. `/Outer`'s `A`
/// advances 1000 units and draws `/Small`'s. `near` divides by zero when a
/// value is off, so the page fails to render.
const PRELUDE: &str = r#"
/near { sub abs 0.01 gt { 1 0 div } if } def
/enc { 256 array 0 1 255 { 1 index exch /.notdef put } for dup 65 /A put } def
/Sq << /FontType 3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 600 600] /Encoding enc
  /BuildChar { pop pop 600 0 0 0 600 600 setcachedevice
    0 0 moveto 600 0 lineto 600 600 lineto closepath fill } >> definefont pop
/Small << /FontType 3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 300 300] /Encoding enc
  /BuildChar { pop pop 300 0 setcharwidth 0 0 300 300 rectfill } >> definefont pop
/Clipped << /FontType 3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000] /Encoding enc
  /BuildChar { pop pop 1000 0 0 0 1000 1000 setcachedevice
    gsave 0 0 1000 1000 rectclip 0 0 1000 1000 rectfill grestore } >> definefont pop
/Outer << /FontType 3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000] /Encoding enc
  /BuildChar { pop pop 1000 0 0 0 1000 1000 setcachedevice
    /Small findfont 1000 scalefont setfont 0 0 moveto (A) show } >> definefont pop
"#;

/// The device widths of the fills on a 300 × 150 page at 72 dpi that
/// `body` draws after [`PRELUDE`].
fn fill_widths(body: &str) -> Vec<f64> {
    let src =
        format!("%!PS\n<< /PageSize [300 150] >> setpagedevice\n{PRELUDE}\n{body}\nshowpage\n");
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
                Some(hi - lo)
            }
            _ => None,
        })
        .collect()
}

/// Runs `body` after [`PRELUDE`]; a passing program renders one page.
fn passes(body: &str) {
    let src = format!("%!PS\n{PRELUDE}\n{body}\nshowpage\n");
    let mut interp = Interpreter::builder().suppress_output().build();
    match interp.render(src.as_bytes(), 18.0) {
        Ok(pages) => assert_eq!(pages.len(), 1),
        Err(e) => panic!("{e:?}"),
    }
}

/// Whether the pixel at (`x`, `y`) on a 300 × 150 page rendered at 72 dpi
/// is dark, for each of `points`, after `body` runs after [`PRELUDE`].
fn dark_at(body: &str, points: &[(usize, usize)]) -> Vec<bool> {
    let src =
        format!("%!PS\n<< /PageSize [300 150] >> setpagedevice\n{PRELUDE}\n{body}\nshowpage\n");
    let mut interp = Interpreter::builder().suppress_output().build();
    let pages = interp.render(src.as_bytes(), 72.0).expect("renders");
    let page = &pages[0];
    points
        .iter()
        .map(|&(x, y)| page.rgba[(y * page.width as usize + x) * 4] < 128)
        .collect()
}

/// `Clipped` fills its box inside a clip of its own: each copy is drawn,
/// whether or not it was first built inside a clip of the page's.
#[test]
fn a_glyph_that_clips_is_drawn_each_time_it_is_shown() {
    // Glyphs 20 points square: the first two inside the clip, along
    // y = 100..120 (rows 30..50 down), the rest along y = 30..50.
    let dark = dark_at(
        "/Clipped 20 selectfont \
         gsave 150 0 150 150 rectclip 160 100 moveto (AA) show grestore \
         10 30 moveto (AAA) show 160 30 moveto (AA) show",
        &[
            (20, 110),
            (40, 110),
            (60, 110),
            (170, 40),
            (190, 40),
            (170, 110),
            (190, 110),
        ],
    );
    assert_eq!(dark, vec![true; 7]);
}

#[test]
fn a_glyph_shown_again_after_scale_is_drawn_at_the_new_size() {
    let widths = fill_widths(
        "/Sq findfont 20 scalefont setfont 10 10 moveto (A) show \
         gsave 4 4 scale 10 5 moveto (A) show grestore",
    );
    assert_eq!(widths.len(), 2, "{widths:?}");
    assert!((widths[0] - 12.0).abs() < 0.5, "{widths:?}");
    assert!((widths[1] - 48.0).abs() < 0.5, "{widths:?}");
}

#[test]
fn a_glyph_that_shows_another_type3_font_keeps_its_width() {
    passes(
        "/Outer findfont 10 scalefont setfont \
         0 0 moveto (AA) show currentpoint pop 20 near \
         (AA) stringwidth pop 20 near",
    );
}
