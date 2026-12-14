// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Type 1 fonts in PDF output, whatever their `lenIV`.
//!
//! `lenIV -1` means that the charstrings are not encrypted. stet-pdf took it
//! for a very large number: it decrypted them anyway, so the glyphs had no
//! widths, and wrote a font that readers refuse. Such a font is now written
//! with its charstrings encrypted the usual way.
#![cfg(feature = "pdf-output")]

mod common;

use common::hex;
use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// A charstring as a font with this `lenIV` holds it.
fn stored(plain: &[u8], len_iv: i64) -> String {
    let Ok(prefix) = usize::try_from(len_iv) else {
        return hex(plain);
    };
    let mut r: u32 = 4330;
    let mut out = Vec::new();
    for &p in vec![0u8; prefix].iter().chain(plain) {
        let c = (u32::from(p) ^ (r >> 8)) as u8;
        r = ((u32::from(c) + r) * 52845 + 22719) & 0xFFFF;
        out.push(c);
    }
    hex(&out)
}

/// A job showing `AA` in a font with this `lenIV`: a 100-unit square, drawn
/// by `Subrs` entry 1, on an advance of 500.
fn job(len_iv: i64) -> String {
    // Numbers are one byte, 139 more than they are, or two from 108 up.
    let n100 = 239;
    let sub = [
        n100, 139, 5, // 100 0 rlineto
        139, n100, 5, // 0 100 rlineto
        39, 139, 5, // -100 0 rlineto
        9, 11, // closepath return
    ];
    let glyph = [
        139, 248, 136, 13, // 0 500 hsbw
        n100, n100, 21, // 100 100 rmoveto
        140, 10, 14, // 1 callsubr endchar
    ];
    let notdef = [139, 248, 136, 13, 14];
    format!(
        "%!PS\n<< /PageSize [300 100] >> setpagedevice\n\
         /F << /FontType 1 /FontName /Plain /PaintType 0\n\
           /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000]\n\
           /Encoding 256 array 0 1 255 {{ 1 index exch /.notdef put }} for dup 65 /A put\n\
           /Private << /lenIV {len_iv} /BlueValues [] /Subrs [<{}> <{}>] >>\n\
           /CharStrings << /.notdef <{}> /A <{}> >> >> definefont pop\n\
         /F 100 selectfont 10 10 moveto (AA) show showpage\n",
        stored(&[11], len_iv),
        stored(&sub, len_iv),
        stored(&notdef, len_iv),
        stored(&glyph, len_iv),
    )
}

/// `[x0 y0 x1 y1]` of each fill, rounded to a tenth of a point.
fn boxes<'a>(elements: impl IntoIterator<Item = &'a DisplayElement>) -> Vec<[f64; 4]> {
    elements
        .into_iter()
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => {
                let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
                for s in &path.segments {
                    if let PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) = *s {
                        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                    }
                }
                Some(b.map(|v| (v * 10.0).round() / 10.0))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn glyphs_are_drawn_whatever_the_len_iv() {
    for len_iv in [-1, 0, 1, 4, 6] {
        let ps = job(len_iv);
        let mut interp = Interpreter::builder().suppress_output().build();
        let pages = interp.render_to_display_list(ps.as_bytes(), 72.0).unwrap();
        let expected = vec![[20.0, 70.0, 30.0, 80.0], [70.0, 70.0, 80.0, 80.0]];
        assert_eq!(boxes(pages[0].display_list.elements()), expected);

        let pdf = interp.render_to_pdf(ps.as_bytes(), 72.0).unwrap();
        let mut doc = stet_pdf_reader::PdfDocument::from_bytes(&pdf).unwrap();
        doc.set_host_files(false);
        let list = doc.render_page(0, 72.0).unwrap();
        assert_eq!(boxes(list.elements()), expected, "lenIV {len_iv}");
        // The widths a reader advances by.
        let widths = b"/Widths [500]";
        assert!(
            pdf.windows(widths.len()).any(|w| w == widths),
            "lenIV {len_iv}"
        );
    }
}
