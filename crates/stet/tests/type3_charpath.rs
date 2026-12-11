// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! `charpath` with a Type 3 font runs the glyph's procedure every time, for
//! its path, and leaves the glyph cache alone (Ghostscript does both).
//!
//! The procedure's painting goes into the path during `charpath`, so the
//! glyph it built had no marks; stet cached it anyway, and every later
//! `charpath` or `show` of that glyph added or drew nothing.

use stet::Interpreter;

/// A Type 3 font whose glyph `A` is a 600-unit square, and `near`, which
/// divides by zero when a value is off so the page fails to render.
const PRELUDE: &str = r#"
/near { sub abs 0.01 gt { 1 0 div } if } def
/T3 << /FontType 3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 600 600]
  /Encoding 256 array dup 0 1 255 { /.notdef put dup } for pop dup 65 /A put
  /BuildChar { pop pop 600 0 0 0 600 600 setcachedevice
    0 0 moveto 600 0 lineto 600 600 lineto closepath fill } >> definefont pop
/T3 findfont 1000 scalefont setfont
/top { newpath 0 0 moveto (A) false charpath pathbbox 4 1 roll pop pop pop } def
"#;

/// The number of fills on the page `body` draws after [`PRELUDE`].
fn fills(body: &str) -> usize {
    let src = format!("%!PS\n{PRELUDE}\n{body}\nshowpage\n");
    let mut interp = Interpreter::builder().suppress_output().build();
    let pages = interp
        .render_to_display_list(src.as_bytes(), 18.0)
        .expect("renders");
    pages[0]
        .display_list
        .elements()
        .iter()
        .filter(|e| matches!(e, stet::DisplayElement::Fill { .. }))
        .count()
}

#[test]
fn a_second_charpath_has_the_outline_too() {
    assert_eq!(fills("top 600 near top 600 near"), 0);
}

#[test]
fn show_after_charpath_draws_the_glyph() {
    assert_eq!(fills("top 600 near newpath 0 0 moveto (A) show"), 1);
}

#[test]
fn charpath_after_show_has_the_outline() {
    assert_eq!(fills("0 0 moveto (A) show top 600 near"), 1);
}
