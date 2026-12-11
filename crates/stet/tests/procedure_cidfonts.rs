// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Glyphs built by procedure in composite fonts: Type 1 CIDFonts, whose
//! `BuildGlyph` is given a CID (PLRM 5.11.3), and Type 3 descendants a
//! CMap selects a CID in (PLRM 5.11.4); with the `FontType` a CIDFont is
//! given when it is defined (PLRM Table 5.12) and the root font a
//! descendant's procedure sees.
//!
//! stet raised `invalidfont` for every Type 1 CIDFont, gave a Type 3
//! descendant `.notdef` for a CID, inserted no `FontType`, and answered
//! `rootfont` with the descendant. The numbers are Ghostscript's.

use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// PostScript defining the fonts, and `near`, which divides by zero when a
/// value is off, so the page fails to render.
///
/// - `/P`: a Type 1 CIDFont. CID 72 is a 700-unit square, cached; any
///   other a 400-unit square drawn with `setcharwidth`. `builds` counts
///   its procedure's runs.
/// - `/PV`: a Type 1 CIDFont whose glyphs are 100-unit squares with mode-1
///   metrics: w0 500, w1 (0, −200), v (50, 100).
/// - CMaps `/A` and `/AV` (WMode 1): `H` is CID 72, `e` CID 101.
/// - `/CF`: `/A` over `/P`.
const PRELUDE: &str = r#"
/near { sub abs 0.01 gt { 1 0 div } if } def
/builds 0 def
/cidfont { % name cidfonttype buildglyph -> cidfont
  20 dict begin /BuildGlyph exch def /CIDFontType exch def dup /CIDFontName exch def
  /CIDSystemInfo << /Registry (X) /Ordering (Y) /Supplement 0 >> def
  /FontMatrix [0.001 0 0 0.001 0 0] def /FontBBox [0 0 1000 1000] def
  currentdict end /CIDFont defineresource
} def
/cmap { % name wmode
  /CIDInit /ProcSet findresource begin 12 dict begin begincmap
  /WMode exch def /CMapName exch def /CMapType 1 def
  /CIDSystemInfo << /Registry (X) /Ordering (Y) /Supplement 0 >> def
  1 begincodespacerange <00> <FF> endcodespacerange
  2 begincidchar <48> 72 <65> 101 endcidchar
  endcmap CMapName currentdict /CMap defineresource pop end end
} def
/A 0 cmap /AV 1 cmap
/P 1 { exch pop /builds builds 1 add store
  72 eq { 700 0 0 0 700 700 setcachedevice 0 0 700 700 rectfill }
        { 400 0 setcharwidth 0 0 400 400 rectfill } ifelse } cidfont pop
/PV 1 { pop pop 500 0 0 0 100 100 0 -200 50 100 setcachedevice2 0 0 100 100 rectfill } cidfont pop
/CF /A [/P /CIDFont findresource] composefont pop
/error { stopped { $error /errorname get } { /none } ifelse } def
"#;

/// Runs `body` after [`PRELUDE`]; a passing program renders one page.
fn passes(body: &str) {
    let src = format!("%!PS\n{PRELUDE}\n{body}\nshowpage\n");
    let mut interp = Interpreter::builder().suppress_output().build();
    match interp.render(src.as_bytes(), 18.0) {
        Ok(pages) => assert_eq!(pages.len(), 1),
        Err(e) => panic!("{e:?}"),
    }
}

/// The device bounding box of each fill `body` draws after [`PRELUDE`], on
/// a 300 × 150 page at 72 dpi, rounded to a tenth.
fn fill_boxes(body: &str) -> Vec<[f64; 4]> {
    let src =
        format!("%!PS\n<< /PageSize [300 150] >> setpagedevice\n{PRELUDE}\n{body}\nshowpage\n");
    let mut interp = Interpreter::builder().suppress_output().build();
    let pages = interp
        .render_to_display_list(src.as_bytes(), 72.0)
        .expect("renders");
    let round = |v: f64| (v * 10.0).round() / 10.0;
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
                Some(b.map(round))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_type1_cidfont_shows_and_measures_through_buildglyph() {
    passes(
        "/CF 1000 selectfont 0 0 moveto (HeH) show currentpoint pop 1800 near \
         builds 2 ne { 1 0 div } if \
         (HeH) stringwidth pop 1800 near builds 3 ne { 1 0 div } if",
    );
}

#[test]
fn a_type1_cidfonts_glyphs_are_drawn() {
    let boxes = fill_boxes("/CF 10 selectfont 20 20 moveto (HeH) show");
    assert_eq!(
        boxes,
        vec![
            [20.0, 123.0, 27.0, 130.0],
            [27.0, 126.0, 31.0, 130.0],
            [31.0, 123.0, 38.0, 130.0],
        ]
    );
}

#[test]
fn charpath_takes_a_type1_cidfonts_outline() {
    passes(
        "/CF 1000 selectfont newpath 0 0 moveto (H) false charpath pathbbox \
         700 near 700 near 0 near 0 near",
    );
}

/// `widthshow` keys on the code, `cshow` gives code and width with the
/// CIDFont current, `xshow` places each glyph, and `glyphshow` takes a CID.
#[test]
fn every_show_operator_takes_a_type1_cidfont() {
    passes(
        "/CF 1000 selectfont \
         0 0 moveto 500 0 72 (HeH) widthshow currentpoint pop 2800 near \
         0 0 moveto 100 0 (He) ashow currentpoint pop 1300 near \
         0 0 moveto (He) [2000 3000] xshow currentpoint pop 5000 near \
         /seen 2 array def /i 0 def \
         { pop currentfont /FontType get 3 array astore seen exch i exch put /i i 1 add def } \
         (He) cshow \
         seen 0 get aload pop 10 ne { 1 0 div } if 700 near 72 ne { 1 0 div } if \
         seen 1 get aload pop 10 ne { 1 0 div } if 400 near 101 ne { 1 0 div } if \
         /P /CIDFont findresource 1000 scalefont setfont 0 0 moveto 72 glyphshow \
         currentpoint pop 700 near",
    );
}

/// In writing mode 1 a glyph with mode-1 metrics advances by w1 and is
/// drawn with its origin v before the current point (PLRM 5.4), cached or
/// not; in writing mode 0 the same glyphs advance by w0 from the point.
#[test]
fn a_vertical_glyph_uses_its_mode1_metrics() {
    passes(
        "/CV /AV [/PV /CIDFont findresource] composefont pop /CV 1000 selectfont \
         0 0 moveto (He) show currentpoint 400 neg near 0 near \
         (He) stringwidth 400 neg near 0 near \
         newpath 0 0 moveto (H) false charpath pathbbox \
         0 near 50 near 100 neg near 50 neg near \
         /CH /A [/PV /CIDFont findresource] composefont pop /CH 1000 selectfont \
         0 0 moveto (He) show currentpoint 0 near 1000 near",
    );
    let boxes = fill_boxes(
        "/CV /AV [/PV /CIDFont findresource] composefont pop /CV 100 selectfont \
         100 100 moveto (HH) show",
    );
    assert_eq!(
        boxes,
        vec![[95.0, 50.0, 105.0, 60.0], [95.0, 70.0, 105.0, 80.0]]
    );
}

#[test]
fn a_cidfont_is_given_its_fonttype() {
    passes(
        "/Q0 20 dict begin /CIDFontName /Q0 def /CIDFontType 0 def \
           /CIDSystemInfo << /Registry (X) /Ordering (Y) /Supplement 0 >> def \
           /FontMatrix [1 0 0 1 0 0] def /FontBBox [0 0 1 1] def /CIDCount 1 def \
           /GDBytes 1 def /FDBytes 0 def /CIDMapOffset 0 def /GlyphData <00> def \
           /FDArray [ << /FontType 1 /FontMatrix [0.001 0 0 0.001 0 0] \
             /Private << /Subrs [] /SubrMapOffset 0 /SDBytes 0 /SubrCount 0 >> >> ] def \
           currentdict end /CIDFont defineresource /FontType get 9 ne { 1 0 div } if \
         /P /CIDFont findresource /FontType get 10 ne { 1 0 div } if \
         /Q2 20 dict begin /CIDFontName /Q2 def /CIDFontType 2 def /FontType 42 def \
           /CIDSystemInfo << /Registry (X) /Ordering (Y) /Supplement 0 >> def \
           /FontMatrix [1 0 0 1 0 0] def /FontBBox [0 0 1 1] def /CIDCount 1 def \
           /GDBytes 2 def /CIDMap <0000> def /sfnts [<00>] def \
           /Encoding [] def /CharStrings << /.notdef 0 >> def \
           currentdict end /CIDFont defineresource /FontType get 11 ne { 1 0 div } if \
         /Q3 20 dict begin /CIDFontName /Q3 def /CIDFontType 1 def /FontType 3 def \
           /CIDSystemInfo << /Registry (X) /Ordering (Y) /Supplement 0 >> def \
           /FontMatrix [1 0 0 1 0 0] def /FontBBox [0 0 1 1] def /BuildGlyph { pop pop } def \
           currentdict end definefont /FontType get 10 ne { 1 0 div } if",
    );
}

/// A Type 3 descendant given a CID builds the code's last byte, and a
/// CIDFont its procedure shows shows the CID; each CID's glyph is its own,
/// though two share a last byte (Ghostscript).
#[test]
fn a_type3_descendant_shows_the_cid_selected_in_it() {
    passes(
        "/codes 10 array def /nc 0 def /cids 10 array def /ni 0 def \
         /Q 1 { exch pop cids ni 3 -1 roll put /ni ni 1 add store 300 0 setcharwidth } cidfont pop \
         /CIDInit /ProcSet findresource begin 12 dict begin begincmap \
           /CMapName /B def /CMapType 1 def \
           /CIDSystemInfo << /Registry (X) /Ordering (Y) /Supplement 0 >> def \
           1 begincodespacerange <0000> <FFFF> endcodespacerange \
           2 begincidchar <0148> 500 <0248> 600 endcidchar \
           endcmap CMapName currentdict /CMap defineresource pop end end \
         /T << /FontType 3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000] \
           /Encoding 256 array \
           /BuildChar { exch pop dup codes nc 3 -1 roll put /nc nc 1 add store \
             1000 0 0 0 1000 1000 setcachedevice \
             /Q /CIDFont findresource setfont 1 string dup 0 4 -1 roll put show } >> definefont pop \
         /CT /B [/T findfont] composefont pop /CT 1000 selectfont \
         0 0 moveto <0148 0248 0148> show currentpoint pop 3000 near \
         nc 2 ne { 1 0 div } if codes 0 get 72 ne { 1 0 div } if codes 1 get 72 ne { 1 0 div } if \
         ni 2 ne { 1 0 div } if cids 0 get 500 ne { 1 0 div } if cids 1 get 600 ne { 1 0 div } if \
         <0148> stringwidth pop 1000 near \
         { pop 1000 near 72 ne { 1 0 div } if currentfont /FontType get 3 ne { 1 0 div } if } \
         <0148> cshow",
    );
}

/// `rootfont` in a descendant's procedure is the Type 0 font (PLRM,
/// `rootfont`), for every operator.
#[test]
fn rootfont_in_a_descendant_is_the_type0_font() {
    passes(
        "/types [] def \
         /T << /FontType 3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000] \
           /Encoding 256 array \
           /BuildChar { pop pop /types [types aload pop rootfont /FontType get] store \
             500 0 setcharwidth } >> definefont pop \
         /R << /FontType 0 /FMapType 2 /FontMatrix [1 0 0 1 0 0] /Encoding [0] \
           /FDepVector [/T findfont] >> definefont pop \
         /R 10 selectfont 0 0 moveto <0041> show <0042> stringwidth pop pop \
         newpath 0 0 moveto <0043> false charpath \
         types length 3 ne { 1 0 div } if types { 0 ne { 1 0 div } if } forall \
         rootfont /FontType get 0 ne { 1 0 div } if",
    );
}
