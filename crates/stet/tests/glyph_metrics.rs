// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! The `Metrics` dictionary of a font or CIDFont (PLRM 5.9.2).
//!
//! An entry is a width, `[sbx wx]` or `[sbx sby wx wy]`. stet read the
//! arrays as `[wx wy]` and `[llx lly wx wy]`, never moved a glyph to its new
//! side bearing, read no `Metrics` in TrueType fonts and CIDFonts, and left
//! the widths out of PDF output.
//!
//! The same three entries are tried on glyph `A` of a font of each kind, 100
//! points high. Where the glyph goes depends on the side bearing it has of
//! its own: a Type 1 charstring states one, 50 units here; a Type 2
//! charstring starts from the origin; a TrueType glyph's is the left edge of
//! its outline.

use std::cell::RefCell;

use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

mod common;
use common::{hex, sfnt};

/// A charstring: numbers within ±1131, and `(op)` bytes as negatives of
/// [`OP`].
const OP: i32 = 10_000;
const RLINETO: i32 = OP + 5;
const CLOSEPATH: i32 = OP + 9;
const HSBW: i32 = OP + 13;
const ENDCHAR: i32 = OP + 14;
const RMOVETO: i32 = OP + 21;

fn charstring(parts: &[i32]) -> Vec<u8> {
    let mut out = Vec::new();
    for &v in parts {
        match v {
            OP.. => out.push((v - OP) as u8),
            -107..=107 => out.push((v + 139) as u8),
            108..=1131 => out.extend([((v - 108) / 256 + 247) as u8, ((v - 108) % 256) as u8]),
            _ => out.extend([((-v - 108) / 256 + 251) as u8, ((-v - 108) % 256) as u8]),
        }
    }
    out
}

/// Charstring encryption, with `lenIV` 4.
fn encrypted(plain: &[u8]) -> String {
    let mut r: u32 = 4330;
    let mut out = Vec::new();
    for &p in [0u8; 4].iter().chain(plain) {
        let c = (u32::from(p) ^ (r >> 8)) as u8;
        r = ((u32::from(c) + r) * 52845 + 22719) & 0xFFFF;
        out.push(c);
    }
    hex(&out)
}

/// A Type 1 charstring: side bearing 50, width 500, and a 100-unit square
/// that starts 100 units from the side bearing point, at (150, 100).
fn type1_square() -> Vec<u8> {
    charstring(&[
        50, 500, HSBW, 100, 100, RMOVETO, 100, 0, RLINETO, 0, 100, RLINETO, -100, 0, RLINETO,
        CLOSEPATH, ENDCHAR,
    ])
}

/// A Type 2 charstring: width 500 and the square at (100, 100).
fn type2_square() -> Vec<u8> {
    charstring(&[
        500, 100, 100, RMOVETO, 100, 0, RLINETO, 0, 100, RLINETO, -100, 0, RLINETO, ENDCHAR,
    ])
}

/// [`sfnt`] with glyph 1, which advances 1000, made a bar from x 200 to
/// 500, 1000 high.
fn bar_sfnt() -> String {
    let rect = |x: i16, w: i16| {
        let mut g = Vec::new();
        for v in [1, x, 0, x + w, 1000, 3, 0] {
            g.extend(v.to_be_bytes()); // contours, box, endPts, no instructions
        }
        g.extend([1u8; 4]); // on curve
        for d in [x, w, 0, -w, 0, 0, 1000, 0] {
            g.extend(d.to_be_bytes());
        }
        hex(&g)
    };
    let mut font = hex(&sfnt());
    for (own, new) in [
        (rect(0, 1000), rect(200, 300)),
        // hmtx: its side bearing is 200.
        ("00FA000003E80000".into(), "00FA000003E800C8".into()),
    ] {
        assert_eq!(font.matches(&own).count(), 1);
        font = font.replace(&own, &new);
    }
    font
}

/// Fonts `/T1`, `/T2` and `/T42`, and CIDFonts `/C0` (Type 1 charstrings)
/// and `/C2` (TrueType), each showing the glyph above for `A` or CID 1.
/// `metrics FONT NAME` makes `/F`, the font with that `Metrics`.
fn prelude() -> String {
    format!(
        r#"
/enc {{ 256 array 0 1 255 {{ 1 index exch /.notdef put }} for dup 65 /A put }} def
/T1 << /FontType 1 /FontName /T1 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000]
  /PaintType 0 /Encoding enc /Private << /BlueValues [] >>
  /CharStrings << /.notdef <{notdef}> /A <{t1}> >> >> definefont pop
/T2 << /FontType 2 /FontName /T2 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000]
  /PaintType 0 /Encoding enc /Private << >> /CharStrings << /A <{t2}> >> >> definefont pop
/T42 << /FontType 42 /FontName /T42 /FontMatrix [1 0 0 1 0 0] /FontBBox [0 0 1 1]
  /PaintType 0 /Encoding enc /CharStrings << /.notdef 0 /A 1 >> /sfnts [<{sfnt}>] >> definefont pop
/info << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> def
/C0 << /CIDFontName /C0 /CIDFontType 0 /CIDSystemInfo info /FontBBox [0 0 1000 1000]
  /CIDCount 2 /FDBytes 1 /GDBytes 1 /CIDMapOffset 0
  /FDArray [<< /FontType 1 /FontMatrix [0.001 0 0 0.001 0 0] /Private << /BlueValues [] >> >>]
  /GlyphDirectory << 0 <00{notdef}> 1 <00{t1}> >> >> /CIDFont defineresource pop
/C2 << /CIDFontName /C2 /CIDFontType 2 /FontType 42 /CIDSystemInfo info
  /FontMatrix [1 0 0 1 0 0] /FontBBox [0 0 1 1] /CIDCount 2 /GDBytes 2 /CIDMap 0
  /Encoding [] /CharStrings << /.notdef 0 >>
  /sfnts [<{sfnt}>] >> /CIDFont defineresource pop
/with {{ % font metrics -> its copy
  exch dup length 2 add dict copy dup /FID undef dup 3 -1 roll /Metrics exch put }} def
/base {{ findfont exch with /F exch definefont pop }} def
/cid {{ /CIDFont findresource exch with dup /CIDFontName /FC put
  /FC exch /CIDFont defineresource /F /Identity-H 3 -1 roll 1 array astore composefont pop }} def
/mark {{ currentpoint 0.5 0.5 rectfill }} def
"#,
        notdef = encrypted(&charstring(&[0, 250, HSBW, ENDCHAR])),
        t1 = encrypted(&type1_square()),
        t2 = hex(&type2_square()),
        sfnt = bar_sfnt(),
    )
}

/// A job on a 600 × 400 page that shows with `/F` at 100 points from
/// (10, 100). `define` makes `/F`.
fn job(define: &str, body: &str) -> Vec<u8> {
    format!(
        "%!PS\n<< /PageSize [600 400] >> setpagedevice\n{}\n{define}\n\
         /F 100 selectfont 10 100 moveto\n{body}\nshowpage\n",
        prelude()
    )
    .into_bytes()
}

/// `[x0 y0 x1 y1]` of each fill, relative to (10, 100), in points.
fn fills<'a>(elements: impl IntoIterator<Item = &'a DisplayElement>) -> Vec<[f64; 4]> {
    elements
        .into_iter()
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => Some(&path.segments),
            _ => None,
        })
        .map(|segments| {
            let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
            for s in segments {
                if let PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) = *s {
                    let (x, y) = (x - 10.0, 300.0 - y);
                    b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                }
            }
            b.map(|v| (v * 100.0).round() / 100.0)
        })
        .collect()
}

fn ps_fills(job: &[u8]) -> Vec<[f64; 4]> {
    thread_local! {
        static INTERPRETER: RefCell<Interpreter> =
            RefCell::new(Interpreter::builder().suppress_output().build());
    }
    let pages = INTERPRETER
        .with_borrow_mut(|interp| interp.render_to_display_list(job, 72.0))
        .expect("renders");
    fills(pages[0].display_list.elements())
}

/// Each kind of font: how to give it a `Metrics`, the string that shows its
/// glyph, its units per em of glyph space, and the glyph's box and width.
struct Kind {
    metrics: &'static str,
    text: &'static str,
    em: f64,
    glyph: [f64; 4],
    /// Where the glyph goes for a side bearing of zero.
    at_zero: [f64; 4],
}

const KINDS: [Kind; 5] = [
    Kind {
        metrics: "<< /A ENTRY >> /T1 base",
        text: "(A)",
        em: 1000.0,
        glyph: [15.0, 10.0, 25.0, 20.0],
        at_zero: [10.0, 10.0, 20.0, 20.0],
    },
    Kind {
        metrics: "<< /A ENTRY >> /T2 base",
        text: "(A)",
        em: 1000.0,
        glyph: [10.0, 10.0, 20.0, 20.0],
        at_zero: [10.0, 10.0, 20.0, 20.0],
    },
    Kind {
        metrics: "<< /A ENTRY >> /T42 base",
        text: "(A)",
        em: 1.0,
        glyph: [20.0, 0.0, 50.0, 100.0],
        at_zero: [0.0, 0.0, 30.0, 100.0],
    },
    Kind {
        metrics: "<< 1 ENTRY >> /C0 cid",
        text: "<0001>",
        em: 1000.0,
        glyph: [15.0, 10.0, 25.0, 20.0],
        at_zero: [10.0, 10.0, 20.0, 20.0],
    },
    Kind {
        metrics: "<< 1 ENTRY >> /C2 cid",
        text: "<0001>",
        em: 1.0,
        glyph: [20.0, 0.0, 50.0, 100.0],
        at_zero: [0.0, 0.0, 30.0, 100.0],
    },
];

impl Kind {
    /// A job showing `body`, where `TEXT` is the glyph's string, with
    /// `entry`, in thousandths of an em, as the glyph's `Metrics` entry.
    fn job(&self, entry: &[f64], body: &str) -> Vec<u8> {
        let numbers: Vec<String> = entry
            .iter()
            .map(|v| (v * self.em / 1000.0).to_string())
            .collect();
        let entry = match &numbers[..] {
            [width] => width.clone(),
            many => format!("[{}]", many.join(" ")),
        };
        job(
            &self.metrics.replace("ENTRY", &entry),
            &body.replace("TEXT", self.text),
        )
    }
}

fn moved(b: [f64; 4], x: f64, y: f64) -> [f64; 4] {
    [b[0] + x, b[1] + y, b[2] + x, b[3] + y].map(|v| (v * 100.0).round() / 100.0)
}

/// The box of `mark` at (x, y).
fn mark(x: f64, y: f64) -> [f64; 4] {
    [x, y, x + 0.5, y + 0.5]
}

/// The forms of an entry, with the side bearing and width each gives, in
/// points.
type Form = (&'static [f64], Option<(f64, f64)>, (f64, f64));
const FORMS: [Form; 4] = [
    (&[300.0], None, (30.0, 0.0)),
    (&[0.0, 300.0], Some((0.0, 0.0)), (30.0, 0.0)),
    (&[120.0, 300.0], Some((12.0, 0.0)), (30.0, 0.0)),
    (&[120.0, 50.0, 300.0, 20.0], Some((12.0, 5.0)), (30.0, 2.0)),
];

#[test]
fn an_entry_gives_a_glyph_its_side_bearing_and_width() {
    for kind in &KINDS {
        for (entry, side_bearing, (wx, wy)) in FORMS {
            let glyph = match side_bearing {
                Some((x, y)) => moved(kind.at_zero, x, y),
                None => kind.glyph,
            };
            let expected = vec![glyph, moved(glyph, wx, wy), mark(2.0 * wx, 2.0 * wy)];
            let what = format!("{} {entry:?}", kind.metrics);
            for body in [
                "TEXT show TEXT show mark",
                "0 0 TEXT ashow 0 0 TEXT ashow mark",
                "TEXT show TEXT stringwidth 10 100 moveto 2 copy rmoveto rmoveto \
                 currentpoint currentpoint 4 -2 roll pop pop pop pop \
                 10 100 moveto TEXT stringwidth rmoveto TEXT show mark",
            ] {
                assert_eq!(ps_fills(&kind.job(entry, body)), expected, "{what}: {body}");
            }
            // The outlines alone, as one path, and placed by `xshow`.
            let path = ps_fills(&kind.job(entry, "TEXT false charpath fill"));
            assert_eq!(path, [glyph], "{what}: charpath");
            let placed = ps_fills(&kind.job(entry, "TEXT [70] xshow TEXT [70] xshow mark"));
            assert_eq!(
                placed,
                [glyph, moved(glyph, 70.0, 0.0), mark(140.0, 0.0)],
                "{what}: xshow"
            );
        }
    }
}

#[test]
fn glyphshow_uses_the_entry() {
    for kind in &KINDS[..3] {
        let boxes = ps_fills(&kind.job(&[120.0, 50.0, 300.0, 20.0], "/A glyphshow mark"));
        assert_eq!(boxes, [moved(kind.at_zero, 12.0, 5.0), mark(30.0, 2.0)]);
    }
}

/// The keys are character names (PLRM 5.9.2), not codes.
#[test]
fn a_base_fonts_entries_are_named() {
    let boxes = ps_fills(&job("<< 65 300 >> /T1 base", "(A) show mark"));
    assert_eq!(boxes, [KINDS[0].glyph, mark(50.0, 0.0)]);
}

/// The composite's own `hsbw` gives an accented glyph its side bearing, not
/// the accent's.
#[test]
fn an_accented_glyph_moves_from_its_own_side_bearing() {
    let accent = encrypted(&charstring(&[
        70, 333, HSBW, 100, 100, RMOVETO, 100, 0, RLINETO, 0, 100, RLINETO, -100, 0, RLINETO,
        CLOSEPATH, ENDCHAR,
    ]));
    // asb adx ady bchar achar seac
    let composite = encrypted(&charstring(&[
        50,
        500,
        HSBW,
        70,
        200,
        300,
        65,
        194,
        OP + 12,
        OP + 6,
    ]));
    let define = format!(
        "/T1 findfont dup length dict copy dup /FID undef dup /CharStrings \
         << /.notdef <{n}> /A <{a}> /acute <{accent}> /Aacute <{composite}> >> put \
         dup /Encoding enc dup 65 /Aacute put put /TA exch definefont pop \
         << /Aacute [0 300] >> /TA base",
        n = encrypted(&charstring(&[0, 250, HSBW, ENDCHAR])),
        a = encrypted(&type1_square()),
    );
    // Unmoved, its two squares span x 15 to 45.
    let boxes = ps_fills(&job(&define, "(A) show mark"));
    assert_eq!(boxes, [[10.0, 10.0, 40.0, 50.0], mark(30.0, 0.0)]);
}

/// "If a font contains only one set of metrics, the `WMode` parameter is
/// ignored" (PLRM 5.4); with `Metrics2`, `Metrics` is for writing mode 0.
#[test]
fn metrics_set_a_cid_in_writing_mode_1_only_without_metrics2() {
    let define = |extra: &str| {
        format!(
            "<< 1 [0.12 0.3] >> /C2 cid /FC /CIDFont findresource dup length 2 add dict copy \
             dup /CIDFontName /FV put {extra} /FV exch /CIDFont defineresource \
             /F /Identity-V 3 -1 roll 1 array astore composefont pop"
        )
    };
    let boxes = ps_fills(&job(&define(""), "<0001> show mark"));
    assert_eq!(boxes, [moved(KINDS[4].at_zero, 12.0, 0.0), mark(30.0, 0.0)]);
    let boxes = ps_fills(&job(
        &define("dup /Metrics2 << 1 [0 -1 0.5 0.9] >> put"),
        "<0001> show mark",
    ));
    assert_eq!(
        boxes,
        [moved(KINDS[4].glyph, -50.0, -90.0), mark(0.0, -100.0)]
    );
}

/// `CDevProc` is called with the metrics `Metrics` gave.
#[test]
fn cdevproc_sees_the_entry() {
    // w0x and llx go to the page as marks; the metrics go back unchanged.
    let define = "<< 1 [0.12 0.3] >> /C2 cid /FC /CIDFont findresource \
         dup length 2 add dict copy dup /CIDFontName /FD put \
         dup /CDevProc { pop 10 copy 7 {pop} repeat /llx exch def pop /w0x exch def } put \
         /FD exch /CIDFont defineresource /F /Identity-H 3 -1 roll 1 array astore composefont pop";
    let boxes = ps_fills(&job(
        define,
        "<0001> show 10 w0x 100 mul add 100 moveto mark 10 llx 100 mul add 100 moveto mark",
    ));
    assert_eq!(
        boxes,
        [
            moved(KINDS[4].at_zero, 12.0, 0.0),
            mark(30.0, 0.0),
            mark(12.0, 0.0)
        ]
    );
}

#[test]
fn a_malformed_entry_is_an_error() {
    for (entry, error) in [
        ("[0.3]", "rangecheck"),
        ("[0 0 0.3]", "rangecheck"),
        ("(wide)", "typecheck"),
        ("[0 (wide)]", "typecheck"),
    ] {
        for kind in &KINDS {
            let define = kind.metrics.replace("ENTRY", entry);
            let body = format!(
                "{{ {text} stringwidth }} stopped not {{ 1 0 div }} if \
                 $error /errorname get /{error} ne {{ 1 0 div }} if clear mark",
                text = kind.text
            );
            let boxes = ps_fills(&job(&define, &body));
            assert_eq!(boxes, [mark(0.0, 0.0)], "{define}");
        }
    }
}

/// PDF has no `Metrics`: the text must be placed as the interpreter placed
/// it, whatever the embedded font's widths.
#[cfg(feature = "pdf-output")]
#[test]
fn pdf_output_places_glyphs_as_the_interpreter_does() {
    let pair = |kind: &Kind| {
        kind.text
            .replace("(A)", "(AA)")
            .replace("<0001>", "<00010001>")
    };
    // `/T2` is a dictionary with no CFF program behind it, so there is
    // nothing to embed; its glyphs are placed by the code that places
    // `/T1`'s.
    for kind in KINDS.iter().filter(|k| !k.metrics.contains("/T2")) {
        for (entry, ..) in FORMS {
            let body = format!(
                "{pair} show mark 10 200 moveto 5 0 {pair} ashow mark \
                 10 50 moveto {pair} [60 60] xshow mark",
                pair = pair(kind)
            );
            let job = kind.job(entry, &body);
            let pdf = Interpreter::builder()
                .suppress_output()
                .build()
                .render_to_pdf(&job, 72.0)
                .expect("writes a PDF");
            let doc = stet_pdf_reader::PdfDocument::from_bytes(&pdf).expect("reads back");
            let page = doc.render_page(0, 72.0).expect("renders");
            let (shown, printed) = (ps_fills(&job), fills(page.elements()));
            let same = shown.len() == printed.len()
                && shown
                    .iter()
                    .zip(&printed)
                    .all(|(a, b)| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.06));
            assert!(
                same,
                "{} {entry:?}\nPS  {shown:?}\nPDF {printed:?}",
                kind.metrics
            );
        }
    }
}
