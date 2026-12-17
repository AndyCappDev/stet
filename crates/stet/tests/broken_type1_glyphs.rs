// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A Type 1 glyph whose charstring is malformed is drawn as Ghostscript
//! draws it, by every show operator.
//!
//! An operator with too few operands, or a call to a subroutine the font
//! does not have, stopped `show`, `stringwidth`, `charpath` and the rest
//! with `invalidfont`, while `xshow`, `yshow` and `xyshow` left the glyph
//! out without a word. Now an operator short of operands is ignored, and a
//! glyph calling a missing subroutine draws nothing but keeps its width.
//! A glyph that runs past the interpreter's limits, which no real font
//! comes near, is `invalidfont` in all of them.

use std::cell::RefCell;
use std::rc::Rc;

use stet::Interpreter;

/// A writer that keeps what the interpreter prints.
struct Shared(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `body` and returns what it prints.
fn printed(body: &str) -> String {
    let out = Rc::new(RefCell::new(Vec::new()));
    let mut interp = Interpreter::builder().build();
    interp.context().stdout = Box::new(Shared(out.clone()));
    stet_engine::eval::parse_and_exec(interp.context(), body.as_bytes()).expect("runs");
    let bytes = out.borrow().clone();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A box 400 units wide from the origin, after `hsbw 0 500`, with `bad`
/// spliced in after its first edge.
fn box_with(bad: &str) -> String {
    format!("8bf8880d8b8b15f8248b05{bad}8bf82405fc248b05090e")
}

/// Short of operands: `rlineto` with none.
const UNDERFLOW: &str = "05";
/// `callsubr 5`, where the font has only subroutine 0.
const MISSING_SUBR: &str = "900a";
/// `callsubr 0`, and subroutine 0 calls itself.
const RUNAWAY: &str = "8b0a";

/// Type 1 font `/Broken` at 50 points: `A` a box, `B` the box with `bad`.
fn base_font(bad: &str) -> String {
    format!(
        "10 dict begin\n\
         /FontType 1 def /FontName /Broken def /PaintType 0 def\n\
         /FontMatrix [0.001 0 0 0.001 0 0] def /FontBBox [0 0 500 500] def\n\
         /Encoding 256 array def 0 1 255 {{ Encoding exch /.notdef put }} for\n\
         Encoding 65 /A put Encoding 66 /B put\n\
         /CharStrings 3 dict def\n\
         CharStrings /.notdef <8bf8880d0e> put\n\
         CharStrings /A <{a}> put\n\
         CharStrings /B <{b}> put\n\
         /Private 3 dict def Private /lenIV -1 put Private /Subrs [ <8b0a> ] put\n\
         currentdict end /Broken exch definefont 50 scalefont setfont\n",
        a = box_with(""),
        b = box_with(bad),
    )
}

/// `seac` with five zero operands: in a CIDFont it draws nothing.
const SEAC: &str = "8b8b8b8b8b0c06";

/// CIDFont with Type 1 charstrings in a `GlyphDirectory`, composed and set
/// at 50 points: CID 1 the box, CIDs 2, 3, 4 and 5 the box with
/// [`UNDERFLOW`], [`MISSING_SUBR`], [`RUNAWAY`] and [`SEAC`].
fn cid_font() -> String {
    let glyph = |bad: &str| format!("<00{}>", box_with(bad));
    format!(
        "20 dict begin\n\
         /CIDFontName /BrokenCID def /CIDFontType 0 def\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> def\n\
         /FontBBox [0 0 1000 1000] def /FontMatrix [1 0 0 1 0 0] def\n\
         /CIDCount 6 def /FDBytes 1 def /GDBytes 1 def /CIDMapOffset 0 def\n\
         /FDArray [ << /FontType 1 /FontMatrix [0.001 0 0 0.001 0 0]\n\
                       /Private << /lenIV -1 /Subrs [ <8b0a> ] >> >> ] def\n\
         /GlyphDirectory << 0 <008bf8880d0e> 1 {g1} 2 {g2} 3 {g3} 4 {g4} 5 {g5} >> def\n\
         CIDFontName currentdict end /CIDFont defineresource pop\n\
         /F /Identity-H [/BrokenCID /CIDFont findresource] composefont pop\n\
         /F findfont 50 scalefont setfont\n",
        g1 = glyph(""),
        g2 = glyph(UNDERFLOW),
        g3 = glyph(MISSING_SUBR),
        g4 = glyph(RUNAWAY),
        g5 = glyph(SEAC),
    )
}

/// Runs `op` at (100, 100) in `font`, and prints the error it stopped with,
/// or `ok`, and where the current point is.
fn after(font: &str, op: &str) -> String {
    printed(&format!(
        "{font} 100 100 moveto {{ {op} }} stopped \
         {{ $error /errorname get =only }} {{ (ok) print }} ifelse \
         ( ) print currentpoint exch round cvi =only ( ) print round cvi ="
    ))
}

/// Each glyph is 25 points wide at 50 points; `xshow` and the others move
/// by the 60 points given.
const SHOW_OPERATORS: [(&str, &str); 8] = [
    ("(AB) show", "ok 150 100\n"),
    ("(AB) [60 60] xshow", "ok 220 100\n"),
    ("(AB) [60 60] yshow", "ok 100 220\n"),
    ("(AB) [60 0 60 0] xyshow", "ok 220 100\n"),
    ("(AB) true charpath", "ok 150 100\n"),
    ("/B glyphshow", "ok 125 100\n"),
    ("5 0 (AB) ashow", "ok 160 100\n"),
    ("{pop pop} (AB) kshow", "ok 150 100\n"),
];

#[test]
fn a_glyph_short_of_operands_is_shown_by_every_show_operator() {
    let font = base_font(UNDERFLOW);
    for (op, expected) in SHOW_OPERATORS {
        assert_eq!(after(&font, op), expected, "{op}");
    }
    assert_eq!(
        printed(&format!("{font} (AB) stringwidth exch == ==")),
        "50.0\n0.0\n"
    );
}

#[test]
fn a_glyph_short_of_operands_draws_the_rest_of_its_outline() {
    // The `rlineto` that had nothing to draw is passed over, and the box's
    // other edges close it: its full 20 points square.
    assert_eq!(
        printed(&format!(
            "{} 100 100 moveto (B) true charpath pathbbox \
             4 {{ cvi =only ( ) print }} repeat (\\n) print",
            base_font(UNDERFLOW)
        )),
        "120 120 100 100 \n"
    );
}

#[test]
fn a_glyph_calling_a_missing_subroutine_keeps_its_width_and_draws_nothing() {
    let font = base_font(MISSING_SUBR);
    for (op, expected) in SHOW_OPERATORS {
        assert_eq!(after(&font, op), expected, "{op}");
    }
    // Not the edge drawn before the call.
    assert_eq!(
        printed(&format!(
            "{font} newpath 100 100 moveto (B) true charpath \
             0 {{pop pop}} {{pop pop 1 add}} {{6 {{pop}} repeat 1 add}} {{}} pathforall ="
        )),
        "0\n"
    );
    assert_eq!(
        printed(&format!("{font} (AB) stringwidth exch == ==")),
        "50.0\n0.0\n"
    );
}

#[test]
fn a_runaway_glyph_is_invalidfont_in_every_show_operator() {
    let font = base_font(RUNAWAY);
    for (op, _) in SHOW_OPERATORS {
        // `kshow` has shown `A` when it comes to `B`.
        let at = if op.contains("kshow") { 125 } else { 100 };
        assert_eq!(after(&font, op), format!("invalidfont {at} 100\n"), "{op}");
    }
    assert_eq!(
        after(&font, "(AB) stringwidth pop pop"),
        "invalidfont 100 100\n"
    );
}

#[test]
fn broken_glyphs_of_a_cidfont_are_shown_as_a_base_font_shows_them() {
    // CID 1, then the glyph short of operands and the one calling a missing
    // subroutine, each 25 points wide.
    let font = cid_font();
    for (op, expected) in [
        ("<000100020003> show", "ok 175 100\n"),
        ("<000100020003> [60 60 60] xshow", "ok 280 100\n"),
        ("<000100020003> true charpath", "ok 175 100\n"),
    ] {
        assert_eq!(after(&font, op), expected, "{op}");
    }
    assert_eq!(
        printed(&format!("{font} <000100020003> stringwidth exch == ==")),
        "75.0\n0.0\n"
    );
}

#[test]
fn a_runaway_cidfont_glyph_is_invalidfont_in_every_show_operator() {
    // `xshow`, `stringwidth` and `charpath` left it out without a word.
    let font = cid_font();
    for op in [
        "<0004> show",
        "<0004> [60] xshow",
        "<0004> stringwidth pop pop",
        "<0004> true charpath",
    ] {
        assert_eq!(after(&font, op), "invalidfont 100 100\n", "{op}");
    }
}

/// Bounding boxes of the fills among `elements`.
#[cfg(feature = "pdf-output")]
fn fills(elements: &[stet::DisplayElement]) -> Vec<[f64; 4]> {
    use stet::DisplayElement;
    use stet_fonts::geometry::PathSegment;
    elements
        .iter()
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => Some(path.segments.iter().fold(
                [
                    f64::INFINITY,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::NEG_INFINITY,
                ],
                |b, s| match *s {
                    PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => {
                        [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)]
                    }
                    _ => b,
                },
            )),
            _ => None,
        })
        .collect()
}

/// PDF output converts the CIDFont's glyphs to CFF, and the conversion
/// dropped a broken one, so the PDF showed CID 0 where the page drew the
/// glyph. It now converts each to what the page draws.
#[cfg(feature = "pdf-output")]
#[test]
fn pdf_output_draws_broken_cidfont_glyphs_as_the_page_does() {
    let ps = format!(
        "%!PS\n<< /PageSize [400 200] >> setpagedevice\n{}\
         100 100 moveto <00010002000300050001> show\nshowpage\n",
        cid_font()
    );
    let mut interp = Interpreter::builder().build();
    let pages = interp
        .render_to_display_list(ps.as_bytes(), 72.0)
        .expect("renders");
    let page = fills(pages[0].display_list.elements());
    // The box, the box short of operands, the box with `seac` in it and
    // the box again; the glyph calling a missing subroutine draws nothing.
    assert_eq!(page.len(), 4, "{page:?}");

    let pdf = Interpreter::builder()
        .build()
        .render_to_pdf(ps.as_bytes(), 72.0)
        .expect("writes a PDF");
    assert!(String::from_utf8_lossy(&pdf).contains("/CIDFontType0C"));
    let doc = stet_pdf_reader::PdfDocument::from_bytes(&pdf).expect("reads back");
    let read = fills(doc.render_page(0, 72.0).expect("renders").elements());
    assert_eq!(page.len(), read.len(), "page {page:?}\nPDF {read:?}");
    for (a, b) in page.iter().zip(&read) {
        assert!(
            a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.01),
            "page {a:?} PDF {b:?}"
        );
    }
}
