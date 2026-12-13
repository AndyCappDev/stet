// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! CIDFontType 0 fonts whose glyphs are Type 1 charstrings reached through a
//! CID map — the form `CIDInit`'s `StartData` builds (Adobe TN 5014), and
//! how pdftops writes CFF-based CID fonts.
//!
//! stet used to read the glyph data only to skip it, so `show` raised
//! `invalidfont` and all such text vanished (161 corpus files). The font
//! below exercises each part of the format: two FDs, one with a `FontMatrix`
//! that doubles its glyphs; an unencrypted (`lenIV -1`) and an encrypted
//! (`lenIV` 4) charstring; a subroutine reached through `SubrMapOffset`; and
//! a CID whose map entry is empty.
//!
//! These fonts reach PDF output as embedded CFF (`/CIDFontType0C`); the
//! last tests check that the PDF draws what the interpreter draws.
//!
//! Every glyph is a 100-unit square drawn from (100, 100) that advances 500
//! units, so through FD 1 it is a 200-unit square from (200, 200) advancing
//! 1000. Shown at 100 points, a unit is 0.1 point.

use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// A Type 1 charstring number.
fn num(v: i32) -> Vec<u8> {
    match v {
        -107..=107 => vec![(v + 139) as u8],
        108..=1131 => {
            let v = v - 108;
            vec![(v / 256 + 247) as u8, (v % 256) as u8]
        }
        -1131..=-108 => {
            let v = -v - 108;
            vec![(v / 256 + 251) as u8, (v % 256) as u8]
        }
        _ => unreachable!("not needed here"),
    }
}

fn ops(parts: &[&[i32]]) -> Vec<u8> {
    // Each part: operands followed by one operator byte.
    let mut out = Vec::new();
    for part in parts {
        let (&op, operands) = part.split_last().unwrap();
        for &v in operands {
            out.extend(num(v));
        }
        out.push(op as u8);
    }
    out
}

/// Type 1 charstring encryption with four leading random bytes (lenIV 4).
fn encrypt(plain: &[u8]) -> Vec<u8> {
    let mut r: u32 = 4330;
    let mut out = Vec::new();
    for &p in [0u8; 4].iter().chain(plain) {
        let c = (p as u32 ^ (r >> 8)) as u8;
        r = ((c as u32 + r) * 52845 + 22719) & 0xFFFF;
        out.push(c);
    }
    out
}

const HSBW: i32 = 13;
const RMOVETO: i32 = 21;
const RLINETO: i32 = 5;
const CLOSEPATH: i32 = 9;
const ENDCHAR: i32 = 14;
const CALLSUBR: i32 = 10;
const RETURN: i32 = 11;

/// The charstrings of the test fonts: an empty `.notdef` advancing 250, the
/// square unencrypted (for FD 0, `lenIV -1`), and the square encrypted and
/// drawn by `subr` (for FD 1, `lenIV` 4).
struct Glyphs {
    notdef: Vec<u8>,
    cid1: Vec<u8>,
    subr: Vec<u8>,
    cid2: Vec<u8>,
}

fn glyphs() -> Glyphs {
    let notdef = ops(&[&[0, 250, HSBW], &[ENDCHAR]]);
    let square: &[&[i32]] = &[
        &[0, 500, HSBW],
        &[100, 100, RMOVETO],
        &[100, 0, RLINETO],
        &[0, 100, RLINETO],
        &[-100, 0, RLINETO],
        &[CLOSEPATH],
        &[ENDCHAR],
    ];
    let cid1 = ops(square);
    let subr = encrypt(&ops(&[
        &[100, 0, RLINETO],
        &[0, 100, RLINETO],
        &[-100, 0, RLINETO],
        &[RETURN],
    ]));
    let cid2 = encrypt(&ops(&[
        &[0, 500, HSBW],
        &[100, 100, RMOVETO],
        &[0, CALLSUBR],
        &[CLOSEPATH],
        &[ENDCHAR],
    ]));
    Glyphs {
        notdef,
        cid1,
        subr,
        cid2,
    }
}

/// The glyph data and header of `/T1CID`: CID 0 an empty `.notdef`
/// advancing 250, CID 1 through FD 0 (identity, unencrypted), CID 2 through
/// FD 1 (doubled, encrypted, drawn by a subroutine), CID 3 empty.
fn font(binary: bool) -> Vec<u8> {
    let Glyphs {
        notdef,
        cid1,
        subr,
        cid2,
    } = glyphs();

    // CID map: CIDCount 4 + 1 entries of FDBytes 1 + GDBytes 2.
    let map_len = 5 * 3;
    let subr_map = map_len; // one subroutine: two 2-byte offsets
    let subr_at = subr_map + 4;
    let cid0_at = subr_at + subr.len();
    let cid1_at = cid0_at + notdef.len();
    let cid2_at = cid1_at + cid1.len();
    let end = cid2_at + cid2.len();
    let mut data = Vec::new();
    for (fd, off) in [
        (0u8, cid0_at),
        (0, cid1_at),
        (1, cid2_at),
        (0, end),
        (0, end),
    ] {
        data.push(fd);
        data.extend((off as u16).to_be_bytes());
    }
    data.extend((subr_at as u16).to_be_bytes());
    data.extend((cid0_at as u16).to_be_bytes());
    data.extend(&subr);
    data.extend(&notdef);
    data.extend(&cid1);
    data.extend(&cid2);

    let mut ps = format!(
        "/CIDInit /ProcSet findresource begin\n20 dict begin\n\
         /CIDFontName /T1CID def /CIDFontType 0 def\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> def\n\
         /FontMatrix [0.001 0 0 0.001 0 0] def /FontBBox [0 0 1000 1000] def\n\
         /CIDCount 4 def /FDBytes 1 def /GDBytes 2 def /CIDMapOffset 0 def\n\
         /FDArray [\n\
           << /FontType 1 /FontMatrix [1 0 0 1 0 0] /Private << /lenIV -1 >> >>\n\
           << /FontType 1 /FontMatrix [2 0 0 2 0 0]\n\
              /Private << /SubrMapOffset {subr_map} /SDBytes 2 /SubrCount 1 >> >>\n\
         ] def\n"
    )
    .into_bytes();
    if binary {
        ps.extend(format!("(Binary) {} StartData ", data.len()).bytes());
        ps.extend(&data);
    } else {
        ps.extend(format!("(Hex) {} StartData\n", data.len()).bytes());
        for b in &data {
            ps.extend(format!("{b:02X}").bytes());
        }
        ps.push(b'>');
    }
    ps.extend(b"\n/F /Identity-H [/T1CID /CIDFont findresource] composefont pop\n");
    ps
}

/// Device bounding boxes of the fills `body` draws with `/F` at 100 points
/// on a 400-point-high page at 72 dpi (device y is flipped).
fn fills_with(binary: bool, body: &str) -> Vec<[f64; 4]> {
    fills_in(&font(binary), body)
}

/// [`fills_with`] for the font `font_ps` defines as `/F`.
fn fills_in(font_ps: &[u8], body: &str) -> Vec<[f64; 4]> {
    let mut ps = b"%!PS\n<< /PageSize [600 400] >> setpagedevice\n".to_vec();
    ps.extend(font_ps);
    ps.extend(format!("/F findfont 100 scalefont setfont\n{body}\nshowpage\n").bytes());
    let mut interp = Interpreter::builder().build();
    let pages = interp.render_to_display_list(&ps, 72.0).expect("renders");
    pages[0]
        .display_list
        .elements()
        .iter()
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => Some(bbox(&path.segments)),
            _ => None,
        })
        .collect()
}

fn fills(body: &str) -> Vec<[f64; 4]> {
    fills_with(false, body)
}

fn bbox(segments: &[PathSegment]) -> [f64; 4] {
    let mut b = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for s in segments {
        if let PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) = s {
            b = [b[0].min(*x), b[1].min(*y), b[2].max(*x), b[3].max(*y)];
        }
    }
    b
}

fn close(a: [f64; 4], b: [f64; 4]) -> bool {
    a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-6)
}

/// A tiny square at the current point, read back by [`marker_x`].
const MARK: &str = "currentpoint 0.5 0.5 rectfill";

fn marker_x(device_box: [f64; 4]) -> f64 {
    device_box[0]
}

/// CID 1 at (10, 100): a 10-point square from (20, 110), device y flipped.
const CID1_AT_10_100: [f64; 4] = [20.0, 280.0, 30.0, 290.0];
/// CID 2 at (60, 100): FD 1 doubles it — 20 points from (80, 120).
const CID2_AT_60_100: [f64; 4] = [80.0, 260.0, 100.0, 280.0];

#[test]
fn show_draws_each_fd_with_its_own_matrix_encryption_and_subrs() {
    let boxes = fills(&format!("10 100 moveto <00010002> show {MARK}"));
    assert_eq!(boxes.len(), 3, "{boxes:?}");
    assert!(close(boxes[0], CID1_AT_10_100), "{:?}", boxes[0]);
    assert!(close(boxes[1], CID2_AT_60_100), "{:?}", boxes[1]);
    // 50 points for CID 1, 100 for CID 2.
    assert_eq!(marker_x(boxes[2]), 160.0);
}

#[test]
fn binary_glyph_data_reads_like_hex() {
    let boxes = fills_with(true, "10 100 moveto <00010002> show");
    assert_eq!(boxes.len(), 2, "{boxes:?}");
    assert!(close(boxes[0], CID1_AT_10_100), "{:?}", boxes[0]);
    assert!(close(boxes[1], CID2_AT_60_100), "{:?}", boxes[1]);
}

/// An empty map entry is a missing glyph, shown as CID 0 (Adobe TN 5014
/// §2.5): here an empty `.notdef`, so nothing drawn and 250 units advanced.
#[test]
fn missing_cid_shows_cid_0() {
    let boxes = fills(&format!("10 100 moveto <0003> show {MARK}"));
    assert_eq!(boxes.len(), 1, "{boxes:?}");
    assert_eq!(marker_x(boxes[0]), 35.0);
}

#[test]
fn stringwidth_uses_the_charstring_widths() {
    let boxes = fills(&format!(
        "10 100 moveto <00010002> stringwidth rmoveto {MARK}"
    ));
    assert_eq!(marker_x(boxes[0]), 160.0);
}

#[test]
fn charpath_appends_the_outlines() {
    let boxes = fills(&format!(
        "10 100 moveto <00010002> false charpath currentpoint \
         /y exch def /x exch def fill x y moveto {MARK}"
    ));
    assert_eq!(boxes.len(), 2, "{boxes:?}");
    assert_eq!(boxes[0], [20.0, 260.0, 100.0, 290.0]);
    assert_eq!(marker_x(boxes[1]), 160.0);
}

/// pdftops shows each run with its PDF widths through `xyshow`.
#[test]
fn xyshow_draws_the_glyphs() {
    let boxes = fills("10 100 moveto <00010002> [50 0 100 0] xyshow");
    assert_eq!(boxes.len(), 2, "{boxes:?}");
    assert!(close(boxes[0], CID1_AT_10_100), "{:?}", boxes[0]);
    assert!(close(boxes[1], CID2_AT_60_100), "{:?}", boxes[1]);
}

/// A CMap can send codes to a CIDFont and to a base font in one string,
/// each by the font number of its `usefont` (PLRM 5.11.4). Here the CIDFont
/// is font 1 and Helvetica font 0: `A` and `C` are CIDs 1 and 2, `B` is
/// Helvetica's `B`, 66.7 points wide at 100.
#[test]
fn one_string_shows_cids_and_base_font_glyphs() {
    let boxes = fills(&format!(
        "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
         /CMapName /Mixed def /CMapType 1 def\n\
         1 begincodespacerange <00> <FF> endcodespacerange\n\
         0 usefont 1 beginbfchar <42> /B endbfchar\n\
         1 usefont 2 begincidchar <41> 1 <43> 2 endcidchar\n\
         endcmap CMapName currentdict /CMap defineresource pop end end\n\
         /M /Mixed [/Helvetica findfont /T1CID /CIDFont findresource] composefont\n\
         100 scalefont setfont\n\
         10 100 moveto (ABC) show {MARK}\n\
         10 100 moveto (ABC) stringwidth rmoveto {MARK}"
    ));
    assert_eq!(boxes.len(), 5, "{boxes:?}");
    assert!(close(boxes[0], CID1_AT_10_100), "{:?}", boxes[0]);
    // Helvetica's B from x = 60: its left side bearing is 79 units.
    assert!((boxes[1][0] - 67.9).abs() < 0.05, "{:?}", boxes[1]);
    // CID 2 after 50 + 66.7 points: FD 1 doubles it.
    let cid2 = [146.7, 260.0, 166.7, 280.0];
    assert!(
        boxes[2].iter().zip(cid2).all(|(a, b)| (a - b).abs() < 1e-6),
        "{:?}",
        boxes[2]
    );
    assert!((marker_x(boxes[3]) - 226.7).abs() < 1e-6, "{:?}", boxes[3]);
    assert!((marker_x(boxes[4]) - 226.7).abs() < 1e-6, "{:?}", boxes[4]);
}

/// The CMap of [`one_string_shows_cids_and_base_font_glyphs`].
const MIXED: &str = "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
     /CMapName /Mixed def /CMapType 1 def\n\
     1 begincodespacerange <00> <FF> endcodespacerange\n\
     0 usefont 1 beginbfchar <42> /B endbfchar\n\
     1 usefont 2 begincidchar <41> 1 <43> 2 endcidchar\n\
     endcmap CMapName currentdict /CMap defineresource pop end end\n\
     /M /Mixed [/Helvetica findfont /T1CID /CIDFont findresource] composefont\n\
     100 scalefont setfont\n";

/// pdftops clips text by showing each character from a `cshow` procedure:
/// `1 string dup 0 4 3 roll put show`. With a CIDFont selected the byte
/// can't name the CID, which still draws; with Helvetica the byte is
/// Helvetica's. The procedure gets each glyph's width, and the CIDFont, at
/// the composite font's size, as the current font.
#[test]
fn cshow_shows_cids_and_base_font_glyphs() {
    let boxes = fills(&format!(
        "{MIXED}10 100 moveto\n\
         {{ pop pop 1 string dup 0 4 -1 roll put show }} (ABC) cshow {MARK}\n\
         [ {{ pop exch pop currentfont /CIDFontName known }} (ABC) cshow ] /r exch def\n\
         r 0 get 50 sub abs 0.01 gt {{ 1 0 div }} if r 1 get not {{ 1 0 div }} if\n\
         r 2 get 66.7 sub abs 0.05 gt {{ 1 0 div }} if r 3 get {{ 1 0 div }} if\n\
         r 4 get 100 sub abs 0.01 gt {{ 1 0 div }} if r 5 get not {{ 1 0 div }} if"
    ));
    assert_eq!(boxes.len(), 4, "{boxes:?}");
    assert!(close(boxes[0], CID1_AT_10_100), "{:?}", boxes[0]);
    assert!((boxes[1][0] - 67.9).abs() < 0.05, "{:?}", boxes[1]);
    let cid2 = [146.7, 260.0, 166.7, 280.0];
    assert!(
        boxes[2].iter().zip(cid2).all(|(a, b)| (a - b).abs() < 1e-6),
        "{:?}",
        boxes[2]
    );
    assert!((marker_x(boxes[3]) - 226.7).abs() < 1e-6, "{:?}", boxes[3]);
}

#[test]
fn xshow_places_cids_and_base_font_glyphs() {
    let boxes = fills(&format!(
        "{MIXED}10 100 moveto (ABC) [50 70 100] xshow {MARK}"
    ));
    assert_eq!(boxes.len(), 4, "{boxes:?}");
    assert!(close(boxes[0], CID1_AT_10_100), "{:?}", boxes[0]);
    assert!((boxes[1][0] - 67.9).abs() < 0.05, "{:?}", boxes[1]);
    // CID 2 at 130: FD 1 doubles it, from (150, 120).
    assert!(
        close(boxes[2], [150.0, 260.0, 170.0, 280.0]),
        "{:?}",
        boxes[2]
    );
    assert_eq!(marker_x(boxes[3]), 230.0);
}

// ---------------------------------------------------------------------------
// PDF output
// ---------------------------------------------------------------------------

/// Device bounding boxes of the fills in the PDF stet writes for `ps`, as
/// the PDF reader draws them: the embedded font's glyphs and the markers.
#[cfg(feature = "pdf-output")]
fn pdf_fills(ps: &[u8]) -> Vec<[f64; 4]> {
    let pdf = Interpreter::builder()
        .build()
        .render_to_pdf(ps, 72.0)
        .expect("writes a PDF");
    let text = String::from_utf8_lossy(&pdf);
    assert!(text.contains("/CIDFontType0C"), "an embedded CFF CIDFont");
    let doc = stet_pdf_reader::PdfDocument::from_bytes(&pdf).expect("reads back");
    doc.render_page(0, 72.0)
        .expect("renders")
        .elements()
        .iter()
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => Some(bbox(&path.segments)),
            _ => None,
        })
        .collect()
}

/// The interpreter's fills for the same job, for comparison.
fn ps_fills(ps: &[u8]) -> Vec<[f64; 4]> {
    let mut interp = Interpreter::builder().build();
    let pages = interp.render_to_display_list(ps, 72.0).expect("renders");
    pages[0]
        .display_list
        .elements()
        .iter()
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => Some(bbox(&path.segments)),
            _ => None,
        })
        .collect()
}

/// Every fill in `pdf` matches the corresponding one in `ps`.
fn assert_same_fills(ps: &[[f64; 4]], pdf: &[[f64; 4]]) {
    assert_eq!(ps.len(), pdf.len(), "PS {ps:?}\nPDF {pdf:?}");
    for (a, b) in ps.iter().zip(pdf) {
        assert!(
            a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.01),
            "PS {a:?} PDF {b:?}"
        );
    }
}

/// The GlyphData font becomes a CFF CIDFont: both FDs, the subroutine,
/// and the missing CID, which shows CID 0 and advances its width.
#[cfg(feature = "pdf-output")]
#[test]
fn pdf_output_draws_glyph_data_fonts_as_the_interpreter_does() {
    let mut ps = b"%!PS\n<< /PageSize [600 400] >> setpagedevice\n".to_vec();
    ps.extend(font(false));
    ps.extend(
        format!(
            "/F findfont 100 scalefont setfont\n\
             10 100 moveto <0001000200030001> show {MARK}\nshowpage\n"
        )
        .bytes(),
    );
    let expected = ps_fills(&ps);
    // CID 1, CID 2, then CID 1 again after the 25-point notdef; the marker.
    assert_eq!(expected.len(), 4, "{expected:?}");
    assert_eq!(expected[2][0], 20.0 + 50.0 + 100.0 + 25.0);
    assert_same_fills(&expected, &pdf_fills(&ps));
}

/// A CIDFont that is not a Type 0 font's first descendant reaches PDF
/// output too: a device takes a Type 0 font's glyphs from its first
/// descendant, Helvetica in [`MIXED`], so the CIDs drew nothing there.
#[cfg(feature = "pdf-output")]
#[test]
fn pdf_output_draws_a_cidfont_at_any_font_number() {
    let mut ps = b"%!PS\n<< /PageSize [600 400] >> setpagedevice\n".to_vec();
    ps.extend(font(false));
    ps.extend(
        format!(
            "{MIXED}10 100 moveto (ABC) show {MARK}\n\
             10 200 moveto (ABC) [50 70 100] xshow {MARK}\n\
             10 300 moveto {{ pop pop 1 string dup 0 4 -1 roll put show }} (ABC) cshow\n\
             {MARK}\nshowpage\n"
        )
        .bytes(),
    );
    let expected = ps_fills(&ps);
    // CID 1, Helvetica's B, CID 2 and the marker, three times.
    assert_eq!(expected.len(), 12, "{expected:?}");
    assert_same_fills(&expected, &pdf_fills(&ps));
}

/// A CIDFont in a Type 0 font nested in another draws through the matrix
/// of its immediate parent, which holds the root's, and reaches PDF output
/// in the root's writing mode, at whatever font number and place in
/// `FDepVector` it has.
#[cfg(feature = "pdf-output")]
#[test]
fn pdf_output_draws_cidfonts_in_nested_type_0_fonts() {
    for wmode in [0, 1] {
        let mut ps = b"%!PS\n<< /PageSize [600 400] >> setpagedevice\n".to_vec();
        ps.extend(font(false));
        ps.extend(
            format!(
                "{MIXED}/Nested << /FontType 0 /FMapType 2 /FontMatrix [1 0 0 2 0 0]\n\
                 /WMode {wmode} /Encoding [1 0] /FDepVector [/F findfont /M findfont] >>\n\
                 definefont 50 scalefont setfont\n\
                 10 200 moveto <0041 010002 0042 010001 0043> show {MARK}\n\
                 10 300 moveto <0041 010002> [60 70] xshow {MARK}\n\
                 200 300 moveto {{ pop pop 1 string dup 0 4 -1 roll put show }}\n\
                 <0041 010002> cshow {MARK}\nshowpage\n"
            )
            .bytes(),
        );
        let expected = ps_fills(&ps);
        assert_eq!(expected.len(), 12, "{expected:?}");
        // CID 1's 10 × 10 square at 50 points, twice as tall.
        let size = [
            expected[0][2] - expected[0][0],
            expected[0][3] - expected[0][1],
        ];
        assert_eq!(size, [5.0, 10.0], "{expected:?}");
        assert_same_fills(&expected, &pdf_fills(&ps));
    }
}

/// A font whose `Encoding` gives font number 0 a later font of
/// `FDepVector`: its CIDs are that CIDFont's in PDF output too.
#[cfg(feature = "pdf-output")]
#[test]
fn pdf_output_takes_font_number_0_through_the_encoding() {
    let mut ps = b"%!PS\n<< /PageSize [600 400] >> setpagedevice\n".to_vec();
    ps.extend(font(false));
    ps.extend(
        format!(
            "/Swapped << /FontType 0 /FMapType 4 /FontMatrix [1 0 0 1 0 0] /Encoding [1 0]\n\
             /FDepVector [/Helvetica findfont /T1CID /CIDFont findresource] >>\n\
             definefont 100 scalefont setfont\n\
             10 100 moveto <01C202> show {MARK}\nshowpage\n"
        )
        .bytes(),
    );
    let expected = ps_fills(&ps);
    // CID 1, Helvetica's B, CID 2 and the marker.
    assert_eq!(expected.len(), 4, "{expected:?}");
    assert_same_fills(&expected, &pdf_fills(&ps));
}

/// Fonts `makefont` made of one CIDFont share its embedded font, and each
/// keeps its own matrix, whichever came first. They all drew with the
/// first one's.
#[cfg(feature = "pdf-output")]
#[test]
fn pdf_output_keeps_each_cidfonts_matrix() {
    let mut type1 = b"%!PS\n<< /PageSize [600 400] >> setpagedevice\n".to_vec();
    type1.extend(font(false));
    let mut cff = subset_cff_font();
    cff.truncate(cff.len() - "showpage\n".len());
    for (mut ps, name, codes) in [
        (type1, "T1CID", "<000100020001>"),
        (cff, "SubCID", "<000300070003>"),
    ] {
        ps.extend(
            format!(
                "/showas {{ % matrix x y\n\
                   moveto /{name} /CIDFont findresource exch makefont\n\
                   /G /Identity-H 3 -1 roll 1 array astore composefont\n\
                   100 scalefont setfont {codes} show {MARK} }} def\n\
                 [0 1 -1 0 0 0] 100 20 showas\n\
                 [1 0 0 1 0 0] 200 20 showas\n\
                 [1 0 .5 1 .1 .2] 200 150 showas\n\
                 [2 0 0 .5 0 0] 10 250 showas\nshowpage\n"
            )
            .bytes(),
        );
        let expected = ps_fills(&ps);
        // Three glyphs and the marker, four times, after any the font's own
        // job shows.
        assert!(expected.len() >= 16, "{expected:?}");
        assert_same_fills(&expected, &pdf_fills(&ps));
    }
}

/// A subset CFF CIDFont, as a producer embeds one: its charset maps GIDs
/// to scattered CIDs, and its FDSelect picks between two Font DICTs with
/// different default widths. CID 3 is a 100-unit square at (100, 100),
/// CID 7 a 200-unit one through FD 1, which advances 800; CID 5 is not in
/// the font and shows CID 0, an empty glyph advancing 500.
fn subset_cff_font() -> Vec<u8> {
    use stet_fonts::cff_writer::{CidFont, FontDict, Glyph, write_cid_font};

    fn square(size: i32) -> Vec<u8> {
        // 100 100 rmoveto size 0 rlineto 0 size rlineto -size 0 rlineto endchar
        let n = |v: i32| num(v);
        [
            n(100),
            n(100),
            vec![21],
            n(size),
            n(0),
            n(0),
            n(size),
            n(-size),
            n(0),
            vec![5],
            vec![14],
        ]
        .concat()
    }

    let mut cff = CidFont::new("SubCID", "Adobe", "Identity", 0);
    cff.cid_count = 10;
    let mut fd0 = FontDict::default();
    fd0.private.default_width_x = 500.0;
    let mut fd1 = FontDict::default();
    fd1.private.default_width_x = 800.0;
    cff.font_dicts = vec![fd0, fd1];
    cff.glyphs = vec![
        Glyph::new(0, 0, vec![14]),
        Glyph::new(3, 0, square(100)),
        Glyph::new(7, 1, square(200)),
    ];
    let data = write_cid_font(&cff).unwrap();

    let mut ps = b"%!PS\n<< /PageSize [600 400] >> setpagedevice\n\
        /FontSetInit /ProcSet findresource begin\n"
        .to_vec();
    ps.extend(format!("/SubCID {} StartData ", data.len()).bytes());
    ps.extend(&data);
    ps.extend(
        format!(
            "\n/F /Identity-H [/SubCID /CIDFont findresource] composefont pop\n\
             /F findfont 100 scalefont setfont\n\
             10 100 moveto <000300070005> show {MARK}\nshowpage\n"
        )
        .bytes(),
    );
    ps
}

#[test]
fn a_subset_cff_cidfont_draws_its_cids() {
    let fills = ps_fills(&subset_cff_font());
    assert_eq!(fills.len(), 3, "{fills:?}");
    // CID 3 at x 10: 10 points from 20.
    assert!(
        close(fills[0], [20.0, 280.0, 30.0, 290.0]),
        "{:?}",
        fills[0]
    );
    // CID 7 at x 60: 20 points from 70.
    assert!(
        close(fills[1], [70.0, 270.0, 90.0, 290.0]),
        "{:?}",
        fills[1]
    );
    // 50 + 80 + 50 points on.
    assert_eq!(marker_x(fills[2]), 190.0);
}

#[cfg(feature = "pdf-output")]
#[test]
fn pdf_output_subsets_cff_cidfonts() {
    let ps = subset_cff_font();
    assert_same_fills(&ps_fills(&ps), &pdf_fills(&ps));
}

// ---------------------------------------------------------------------------
// Glyphs in GlyphDirectory, and a CIDFont without a FontMatrix
//
// Adobe Illustrator embeds a subset CIDFont as `/T1GD` below is built (issue
// #50): each glyph a string in `GlyphDirectory`, an FD index and then the
// charstring (PLRM 3e §5.11.1), `GlyphData` holding only the subroutines, no
// `FontMatrix` in the CIDFont and `[.001 0 0 .001 0 0]` in each FD. stet
// read glyphs only through a CID map, so it found none, and the glyphs it
// would have found went through the FD's .001 and the .001 a font without a
// matrix was read with.

/// How `/T1GD` keeps its glyphs.
#[derive(Clone, Copy)]
enum Directory {
    /// A dict keyed by CID, with an extra glyph at CID 4, past `CIDCount`.
    Dict,
    /// An array indexed by CID, with `null` for CID 3.
    Array,
    /// A dict without CID 2, which a test adds after showing CID 1.
    DictWithoutCid2,
}

fn hex(bytes: &[u8]) -> String {
    let digits: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    format!("<{digits}>")
}

/// `/T1GD`, the glyphs of [`font`] in a `GlyphDirectory`, composed as `/F`.
/// FD 1's subroutine is in `GlyphData` through a subroutine map, or, with
/// `subrs_array`, in a `Subrs` array and the font has no `GlyphData`.
fn directory_font(directory: Directory, subrs_array: bool) -> Vec<u8> {
    let g = glyphs();
    let entry = |fd: u8, cs: &[u8]| hex(&[&[fd][..], cs].concat());
    let (notdef, cid1, cid2) = (entry(0, &g.notdef), entry(0, &g.cid1), entry(1, &g.cid2));
    let directory = match directory {
        Directory::Dict => format!("<< 0 {notdef} 1 {cid1} 2 {cid2} 4 {cid1} >>"),
        Directory::Array => format!("[ {notdef} {cid1} {cid2} null ]"),
        Directory::DictWithoutCid2 => format!("<< 0 {notdef} 1 {cid1} >>"),
    };
    let (private1, glyph_data) = if subrs_array {
        (format!("/Subrs [ {} ]", hex(&g.subr)), String::new())
    } else {
        // A subroutine map of two 2-byte offsets, then the subroutine.
        let mut data = 4u16.to_be_bytes().to_vec();
        data.extend((4 + g.subr.len() as u16).to_be_bytes());
        data.extend(&g.subr);
        (
            "/SubrMapOffset 0 /SDBytes 2 /SubrCount 1".to_string(),
            format!("/GlyphData {} def", hex(&data)),
        )
    };
    format!(
        "20 dict begin\n\
         /CIDFontName /T1GD def /CIDFontType 0 def\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> def\n\
         /FontBBox [0 0 1000 1000] def\n\
         /CIDCount 4 def /FDBytes 1 def /GDBytes 1 def /CIDMapOffset 57 def\n\
         /FDArray [\n\
           << /FontType 1 /FontMatrix [0.001 0 0 0.001 0 0] /Private << /lenIV -1 >> >>\n\
           << /FontType 1 /FontMatrix [0.002 0 0 0.002 0 0] /Private << {private1} >> >>\n\
         ] def\n\
         {glyph_data}\n\
         /GlyphDirectory {directory} def\n\
         CIDFontName currentdict end /CIDFont defineresource pop\n\
         /F /Identity-H [/T1GD /CIDFont findresource] composefont pop\n"
    )
    .into_bytes()
}

/// Each form draws what the CID-map font [`font`] draws: the same squares in
/// the same places, so the CIDFont's matrices combine as an Adobe CIDFont
/// file's do.
#[test]
fn glyph_directory_glyphs_draw_as_glyph_data_glyphs_do() {
    for (directory, subrs_array) in [
        (Directory::Dict, false),
        (Directory::Array, false),
        (Directory::Dict, true),
    ] {
        let boxes = fills_in(
            &directory_font(directory, subrs_array),
            &format!("10 100 moveto <00010002> show {MARK}"),
        );
        assert_eq!(boxes.len(), 3, "{boxes:?}");
        assert!(close(boxes[0], CID1_AT_10_100), "{:?}", boxes[0]);
        assert!(close(boxes[1], CID2_AT_60_100), "{:?}", boxes[1]);
        assert_eq!(marker_x(boxes[2]), 160.0);
    }
}

/// CIDs from `CIDCount` up are undefined glyphs (PLRM 3e Table 5.13), even
/// with an entry in the directory; a null element is no glyph. Both show
/// CID 0, which draws nothing and advances 25 points.
#[test]
fn glyph_directory_cids_past_cid_count_or_null_are_missing() {
    for (directory, cid) in [(Directory::Dict, "0004"), (Directory::Array, "0003")] {
        let boxes = fills_in(
            &directory_font(directory, false),
            &format!("10 100 moveto <{cid}> show {MARK}"),
        );
        assert_eq!(boxes.len(), 1, "{cid}: {boxes:?}");
        assert_eq!(marker_x(boxes[0]), 35.0, "{cid}");
    }
}

/// The body of a page that shows CID 1, then adds CID 2 to the directory, as
/// Illustrator's `AddGlyphs` does, and shows it (PLRM 3e §5.9.4).
fn add_glyph_and_show() -> String {
    let g = glyphs();
    let cid2 = hex(&[&[1u8][..], &g.cid2].concat());
    format!(
        "10 100 moveto <0001> show\n\
         /T1GD /CIDFont findresource /GlyphDirectory get 2 {cid2} put\n\
         <0002> show {MARK}"
    )
}

#[test]
fn a_glyph_added_after_the_font_was_shown_is_drawn() {
    let boxes = fills_in(
        &directory_font(Directory::DictWithoutCid2, false),
        &add_glyph_and_show(),
    );
    assert_eq!(boxes.len(), 3, "{boxes:?}");
    assert!(close(boxes[0], CID1_AT_10_100), "{:?}", boxes[0]);
    assert!(close(boxes[1], CID2_AT_60_100), "{:?}", boxes[1]);
    assert_eq!(marker_x(boxes[2]), 160.0);
}

/// The page of [`add_glyph_and_show`] with `/T1GD` as `/F`, at 100 points.
#[cfg(feature = "pdf-output")]
fn directory_page(directory: Directory, subrs_array: bool, body: &str) -> Vec<u8> {
    let mut ps = b"%!PS\n<< /PageSize [600 400] >> setpagedevice\n".to_vec();
    ps.extend(directory_font(directory, subrs_array));
    ps.extend(format!("/F findfont 100 scalefont setfont\n{body}\nshowpage\n").bytes());
    ps
}

/// PDF output embeds GlyphDirectory fonts as CFF and draws them as the
/// interpreter does, including a glyph added after the font was shown.
#[cfg(feature = "pdf-output")]
#[test]
fn pdf_output_draws_glyph_directory_fonts_as_the_interpreter_does() {
    let show = format!("10 100 moveto <0001000200030001> show {MARK}");
    for ps in [
        directory_page(Directory::Dict, false, &show),
        directory_page(Directory::Array, true, &show),
        directory_page(Directory::DictWithoutCid2, false, &add_glyph_and_show()),
    ] {
        let expected = ps_fills(&ps);
        assert!(expected.len() >= 3, "{expected:?}");
        assert_same_fills(&expected, &pdf_fills(&ps));
    }
}

/// Runs `body` and returns what it prints.
fn printed(body: &str) -> String {
    let out = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut interp = Interpreter::builder().build();
    interp.context().stdout = Box::new(Shared(out.clone()));
    interp
        .render(format!("%!PS\n{body}\n").as_bytes(), 72.0)
        .expect("runs");
    String::from_utf8_lossy(&out.borrow()).into_owned()
}

struct Shared(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl std::io::Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A CIDFontType 0 font named `/name` whose FDArray is `fd_array`, and
/// procedures that print a matrix and a font's matrices: `(top FD0 FD1 …)`,
/// `-` for a missing one.
fn matrix_font(name: &str, top: &str, fd_array: &str) -> String {
    format!(
        "/pm {{ dup null eq {{ pop (-) print }} {{ {{ =only ( ) print }} forall }} ifelse (| ) print }} def\n\
         /fm {{ dup /FontMatrix known {{ /FontMatrix get }} {{ pop null }} ifelse }} def\n\
         /show-matrices {{ dup fm pm /FDArray get {{ fm pm }} forall (\\n) print }} def\n\
         /{name} 20 dict begin\n\
         /CIDFontName /{name} def /CIDFontType 0 def {top}\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> def\n\
         /FontBBox [0 0 1000 1000] def /CIDCount 1 def /FDBytes 1 def /GDBytes 1 def\n\
         /FDArray {fd_array} def /GlyphData <00> def\n\
         currentdict end\n"
    )
}

const FD_001: &str = "<< /FontMatrix [0.001 0 0 0.001 0 0] /Private << >> >>";
const FD_002: &str = "<< /FontMatrix [0.002 0 0 0.001 5 0] /Private << >> >>";

/// `defineresource` gives a CIDFontType 0 font without a `FontMatrix` the
/// matrix `[.001 0 0 .001 0 0]` and scales each FD's by 1000 (PLRM 3e
/// §5.11.1), as Ghostscript does; a font with its own is left as it is.
#[test]
fn defineresource_gives_a_cidfont_a_font_matrix_and_scales_its_fds() {
    let out = printed(&format!(
        "{}/CIDFont defineresource show-matrices\n\
         {}/CIDFont defineresource show-matrices",
        matrix_font("A", "", &format!("[ {FD_001} {FD_002} ]")),
        matrix_font(
            "B",
            "/FontMatrix [0.002 0 0 0.002 0 0] def",
            &format!("[ {FD_001} ]")
        ),
    ));
    assert_eq!(
        out,
        "0.001 0 0 0.001 0 0 | 1.0 0.0 0.0 1.0 0.0 0.0 | 2.0 0.0 0.0 1.0 5000.0 0.0 | \n\
         0.002 0 0 0.002 0 0 | 0.001 0 0 0.001 0 0 | \n"
    );
}

/// An FD listed twice is scaled once (Ghostscript scales it twice, to
/// ×1,000,000); a read-only FD is scaled anyway, as in Ghostscript; one
/// without a `FontMatrix` is left without one.
#[test]
fn each_fd_is_scaled_once_read_only_or_not() {
    let out = printed(&format!(
        "/fd {FD_001} def\n\
         {}/CIDFont defineresource show-matrices",
        matrix_font(
            "C",
            "",
            "[ fd fd << /FontMatrix [0.001 0 0 0.001 0 0] /Private << >> >> readonly \
               << /Private << >> >> ]"
        ),
    ));
    assert_eq!(
        out,
        "0.001 0 0 0.001 0 0 | 1.0 0.0 0.0 1.0 0.0 0.0 | 1.0 0.0 0.0 1.0 0.0 0.0 | \
         1.0 0.0 0.0 1.0 0.0 0.0 | -| \n"
    );
}

/// The new matrices are allocated in the VM of the dictionary that holds
/// them, so a global font stays all global, and `restore` takes them back.
#[test]
fn the_new_matrices_are_in_the_fonts_vm_and_restore_takes_them_back() {
    let out = printed(&format!(
        "true setglobal {} false setglobal /CIDFont defineresource\n\
         dup /FontMatrix get gcheck =only ( ) print\n\
         /FDArray get 0 get /FontMatrix get gcheck =\n\
         {}dup 3 1 roll save 3 1 roll /CIDFont defineresource pop restore show-matrices",
        matrix_font("G", "", &format!("[ {FD_001} ]")),
        matrix_font("L", "", &format!("[ {FD_001} ]")),
    ));
    assert_eq!(out, "true true\n-| 0.001 0 0 0.001 0 0 | \n");
}
