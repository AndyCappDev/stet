// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Fonts whose matrix does more than scale: `makefont`'s order of
//! transformations, and a CMap's `usematrix`.
//!
//! `makefont` applied its matrix before the font's own, not after it (PLRM
//! `makefont`), so a translation came out a thousandth of its size and a
//! slanted font stretched wrongly. `usematrix` did nothing. The numbers here are
//! Ghostscript's.

mod common;

use common::{hex, sfnt_with_cmap};
use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// Fonts whose glyphs are easy to place, all advancing 1000 for `A` and
/// 500 for `B`, a full-em square and a half-em-wide bar:
///
/// - `/TT`: a Type 42 font; `/TC`: a TrueType CIDFont, CIDs 1 and 2.
/// - `/BC`: a Type 1 CIDFont, drawn by a procedure, CIDs 1 and 2.
///
/// and
///
/// - `name { ... } cmap`: a CMap of one-byte codes whose `A` and `B` are CIDs
///   1 and 2 of font 0, `a` and `b` codes `A` and `B` of font 1, with the
///   procedure run at its start.
/// - `name cmapname compose font`: `/TC` and `/TT` through it.
fn prelude() -> String {
    format!(
        r#"
/near {{ sub abs 0.02 gt {{ 1 0 div }} if }} def
/nears {{ % x y ... array of them in order
  dup length 1 sub -1 0 {{ 1 index exch get 3 -1 roll near }} for pop }} def
/sfnt [<{sfnt}>] def
/TT << /FontType 42 /PaintType 0 /FontName /TT /FontMatrix matrix /FontBBox [0 0 1 1]
  /Encoding 256 array 0 1 255 {{ 1 index exch /.notdef put }} for
    dup 65 /sq put dup 66 /bar put
  /CharStrings << /.notdef 0 /sq 1 /bar 2 >> /sfnts sfnt
>> definefont pop
/info << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> def
/TC << /CIDFontType 2 /CIDFontName /TC /FontType 42 /CIDSystemInfo info
  /FontMatrix matrix /FontBBox [0 0 1 1] /CIDCount 3 /GDBytes 2 /CIDMap <000000010002>
  /Encoding [] /CharStrings << /.notdef 0 >> /sfnts sfnt
>> /CIDFont defineresource pop
/BC << /CIDFontType 1 /CIDFontName /BC /CIDSystemInfo info
  /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000]
  /BuildGlyph {{ exch pop 1 eq {{ 1000 }} {{ 500 }} ifelse
    dup 0 0 0 1000 1000 setcachedevice 0 0 3 -1 roll 1000 rectfill }}
>> /CIDFont defineresource pop
/cmap {{ /before exch def /name exch def
  /CIDInit /ProcSet findresource begin 12 dict begin begincmap
  /CMapName name def /CMapType 1 def /CIDSystemInfo [info null] def
  before
  1 begincodespacerange <00> <FF> endcodespacerange
  0 usefont 2 begincidchar <41> 1 <42> 2 endcidchar
  1 usefont 2 beginbfchar <61> <41> <62> <42> endbfchar
  endcmap name currentdict /CMap defineresource pop end end }} def
/compose {{ [/TC /CIDFont findresource /TT findfont] composefont }} def
/error {{ stopped {{ $error /errorname get }} {{ /none }} ifelse }} def
"#,
        sfnt = hex(&sfnt_with_cmap(&[(65, 1), (66, 2)])),
    )
}

fn job(body: &str) -> Vec<u8> {
    format!(
        "%!PS\n<< /PageSize [400 300] >> setpagedevice\n{}\n{body}\nshowpage\n",
        prelude()
    )
    .into_bytes()
}

/// Runs `body` after [`prelude`]; a passing program renders one page.
fn passes(body: &str) {
    let mut interp = Interpreter::builder().suppress_output().build();
    match interp.render(&job(body), 18.0) {
        Ok(pages) => assert_eq!(pages.len(), 1),
        Err(e) => panic!("{e:?}"),
    }
}

/// Each fill's bounding box in points from the page's lower left corner,
/// rounded to a tenth.
fn boxes<'a>(elements: impl Iterator<Item = &'a DisplayElement>) -> Vec<[f64; 4]> {
    elements
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => {
                let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
                for s in &path.segments {
                    if let PathSegment::MoveTo(x, y)
                    | PathSegment::LineTo(x, y)
                    | PathSegment::CurveTo { x3: x, y3: y, .. } = *s
                    {
                        let y = 300.0 - y;
                        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                    }
                }
                Some(b.map(|v| (v * 10.0).round() / 10.0 + 0.0))
            }
            _ => None,
        })
        .collect()
}

/// The boxes of the glyphs `body` shows.
fn shown(body: &str) -> Vec<[f64; 4]> {
    let mut interp = Interpreter::builder().suppress_output().build();
    let pages = interp
        .render_to_display_list(&job(body), 72.0)
        .expect("renders");
    boxes(pages[0].display_list.elements().iter())
}

/// `makefont`'s matrix applies after the font's own: its translation is in
/// the space the font is shown in, `scalefont` scales an earlier one, and it
/// stretches a slanted font along the axes, not along the slant.
#[test]
fn makefont_applies_its_matrix_after_the_fonts_own() {
    passes(
        "/fm { /FontMatrix get aload pop } def\n\
         /H /Helvetica findfont def\n\
         H [10 0 0 10 3 5] makefont fm [.01 0 0 .01 3 5] nears\n\
         H 10 scalefont [1 0 0 1 3 5] makefont fm [.01 0 0 .01 3 5] nears\n\
         H [1 0 0 1 3 5] makefont 10 scalefont fm [.01 0 0 .01 30 50] nears\n\
         /Helvetica [10 0 0 10 3 5] selectfont currentfont fm [.01 0 0 .01 3 5] nears\n\
         H [1 0 .5 1 0 0] makefont [1000 0 0 2000 0 0] makefont fm [1 0 .5 2 0 0] nears\n\
         H [1 0 0 2 0 0] makefont [0 1000 -1000 0 0 0] makefont fm [0 1 -2 0 0 0] nears",
    );
}

/// A font's translation moves its glyphs, not the current point.
#[test]
fn a_font_matrix_translation_moves_the_glyphs() {
    assert_eq!(
        shown("/TT [20 0 0 20 3 5] selectfont 100 100 moveto (AB) show currentpoint 1 1 rectfill"),
        [
            [103.0, 105.0, 123.0, 125.0],
            [123.0, 105.0, 133.0, 125.0],
            [130.0, 100.0, 131.0, 101.0]
        ]
    );
}

/// `usematrix` transforms one descendant, its advance with it, for every
/// kind of descendant font; the others are as they were.
#[test]
fn usematrix_transforms_its_descendant() {
    passes(
        "/Turn { 0 beginusematrix [0 1 -1 0 0 0] endusematrix\n\
                 1 beginusematrix [2 0 0 1 0 .5] endusematrix } cmap\n\
         /F /Turn compose 10 scalefont setfont\n\
         (A) stringwidth [0 10] nears (B) stringwidth [0 5] nears\n\
         (a) stringwidth [20 0] nears (Aa) stringwidth [20 10] nears\n\
         0 0 moveto (A) true charpath flattenpath pathbbox [-10 0 0 10] nears newpath\n\
         0 0 moveto (b) true charpath flattenpath pathbbox [0 5 10 15] nears newpath\n\
         /T [0 1 -1 0 0 0] def\n\
         /Proc { 0 beginusematrix T endusematrix } cmap\n\
         /G /Proc [/BC /CIDFont findresource] composefont 10 scalefont setfont\n\
         (A) stringwidth [0 10] nears",
    );
    assert_eq!(
        shown(
            "/Turn { 0 beginusematrix [0 1 -1 0 0 0] endusematrix } cmap\n\
             /F /Turn compose 20 scalefont setfont 100 100 moveto (ABa) show\n\
             /G /Turn [/BC /CIDFont findresource] composefont 20 scalefont setfont\n\
             200 100 moveto (AB) show"
        ),
        [
            [80.0, 100.0, 100.0, 120.0],
            [80.0, 120.0, 100.0, 130.0],
            [100.0, 130.0, 120.0, 150.0],
            [180.0, 100.0, 200.0, 120.0],
            [180.0, 120.0, 200.0, 130.0]
        ]
    );
}

/// The last matrix given for a font number is the one used; `usecmap` gives
/// the CMap its parent's, and what the CMap sets after it leaves the
/// parent's alone. A number past the last font is unused.
#[test]
fn the_last_usematrix_wins_and_usecmap_inherits() {
    passes(
        "/two { beginusematrix [2 0 0 2 0 0] endusematrix } def\n\
         /three { beginusematrix [3 0 0 3 0 0] endusematrix } def\n\
         /check { % cmapname widthA widtha\n\
           3 -1 roll /F exch compose setfont\n\
           (a) stringwidth pop near (A) stringwidth pop near } def\n\
         /Twice { 0 two 0 three } cmap /Twice 3 1 check\n\
         /Parent { 0 two 1 two } cmap /Parent 2 2 check\n\
         /Child { /Parent usecmap 1 three } cmap /Child 2 3 check\n\
         /Grandchild { /Child usecmap 0 three } cmap /Grandchild 3 3 check\n\
         /Before { 0 three /Parent usecmap } cmap /Before 2 2 check\n\
         /Parent 2 2 check\n\
         /Far { 7 two } cmap /Far 1 1 check\n\
         /TC /CIDFont findresource /FontMatrix get aload pop [1 0 0 1 0 0] nears",
    );
}

/// A `usematrix` matrix is `makefont`'s operand, and its errors are
/// `composefont`'s.
#[test]
fn a_bad_usematrix_fails_composefont() {
    passes(
        "/Short { 0 beginusematrix [1 0 0 1] endusematrix } cmap\n\
         { /F /Short compose } error /rangecheck ne { 1 0 div } if clear\n\
         /Name { 1 beginusematrix /x endusematrix } cmap\n\
         { /F /Name compose } error /typecheck ne { 1 0 div } if clear",
    );
}
