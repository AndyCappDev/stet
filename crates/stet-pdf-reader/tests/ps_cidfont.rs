// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A composite font embedded as a PostScript CIDFont program
//! (`%!PS-Adobe-3.0 Resource-CIDFont`) rather than as CFF.
//!
//! The PDF specification does not provide for one, but some producers embed
//! it and stet draws it. Its glyphs were read with the first `FDArray`
//! font's numbers only, those whose charstrings are not encrypted
//! (`lenIV -1`) as if they were, and only for the CIDs `/W` lists.

use stet_fonts::geometry::PathSegment;
use stet_graphics::display_list::DisplayElement;
use stet_pdf_reader::PdfDocument;

/// A charstring as a font with this `lenIV` holds it.
fn stored(plain: &[u8], len_iv: i64) -> Vec<u8> {
    let Ok(prefix) = usize::try_from(len_iv) else {
        return plain.to_vec();
    };
    let mut r: u32 = 4330;
    vec![0u8; prefix]
        .iter()
        .chain(plain)
        .map(|&p| {
            let c = (u32::from(p) ^ (r >> 8)) as u8;
            r = ((u32::from(c) + r) * 52845 + 22719) & 0xFFFF;
            c
        })
        .collect()
}

/// A `FDArray` font: its `lenIV` and the scale of its `FontMatrix`.
type Fd = (i64, &'static str);

/// A CIDFont program in which CID 1 is a square of 100 units in the first
/// `FDArray` font, and CID 2 one in the last. Each draws it by calling the
/// font's only subroutine.
fn cidfont(top: &str, fds: &[Fd], space: &[u8]) -> Vec<u8> {
    let square = [
        239, 139, 5, // 100 0 rlineto
        139, 239, 5, // 0 100 rlineto
        39, 139, 5, // -100 0 rlineto
        9, 11, // closepath return
    ];
    let glyph = [
        139, 248, 136, 13, // 0 500 hsbw
        239, 239, 21, // 100 100 rmoveto
        139, 10, 14, // 0 callsubr endchar
    ];
    // Four entries of FDBytes 1 and GDBytes 2, then each font's two
    // subroutine offsets, then the subroutines and the charstrings.
    let map_len = 4 * 3;
    let mut at = map_len + fds.len() * 4;
    let (mut subr_map, mut body) = (Vec::new(), Vec::new());
    for &(len_iv, _) in fds {
        let subr = stored(&square, len_iv);
        for end in [at, at + subr.len()] {
            subr_map.extend((end as u16).to_be_bytes());
        }
        at += subr.len();
        body.extend(subr);
    }
    let mut data = Vec::new();
    let last = fds.len() - 1;
    for (fd, has_glyph) in [(0, false), (0, true), (last, true), (0, false)] {
        data.push(fd as u8);
        data.extend((at as u16).to_be_bytes());
        if has_glyph {
            let charstring = stored(&glyph, fds[fd].0);
            at += charstring.len();
            body.extend(charstring);
        }
    }
    data.extend(subr_map);
    data.extend(body);

    let mut font = format!(
        "%!PS-Adobe-3.0 Resource-CIDFont\n/CIDFontType 0 def {top}\n\
         /CIDMapOffset 0 def /FDBytes 1 def /GDBytes 2 def /CIDCount 3 def\n\
         /FDArray {} array\n",
        fds.len()
    );
    for (i, (len_iv, scale)) in fds.iter().enumerate() {
        font += &format!(
            "dup {i} 5 dict begin /FontType 1 def\n\
             /FontMatrix [{scale} 0 0 {scale} 0 0] def\n\
             /Private 5 dict dup begin /lenIV {len_iv} def\n\
             /SubrMapOffset {} def /SDBytes 2 def /SubrCount 1 def end def\n\
             currentdict end put\n",
            map_len + i * 4
        );
    }
    font += &format!("def\n(Binary) {} StartData", data.len());
    let mut font = font.into_bytes();
    font.extend_from_slice(space);
    font.extend(data);
    font
}

/// `[x0 y0 x1 y1]` of each glyph of a page showing CIDs 1 and 2 at 100
/// points in `font`, with these entries in the CIDFont dictionary.
fn shown(font: &[u8], widths: &str) -> Vec<[f64; 4]> {
    let content = b"BT /F1 100 Tf 10 10 Td <00010002> Tj ET";
    let stream = |data: &[u8]| {
        let mut v = format!("<</Length {}>>\nstream\n", data.len()).into_bytes();
        v.extend_from_slice(data);
        v.extend_from_slice(b"\nendstream");
        v
    };
    let objects = [
        b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
        b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec(),
        b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Contents 4 0 R\
          /Resources<</Font<</F1 5 0 R>>>>>>"
            .to_vec(),
        stream(content),
        b"<</Type/Font/Subtype/Type0/BaseFont/Test/Encoding/Identity-H\
          /DescendantFonts[6 0 R]>>"
            .to_vec(),
        format!(
            "<</Type/Font/Subtype/CIDFontType0/BaseFont/Test/CIDSystemInfo\
             <</Registry(Test)/Ordering(Test)/Supplement 0>>\
             /FontDescriptor 7 0 R{widths}>>"
        )
        .into_bytes(),
        b"<</Type/FontDescriptor/FontName/Test/Flags 4/ItalicAngle 0/Ascent 800\
          /Descent -200/CapHeight 700/StemV 80/FontBBox[0 0 1000 1000]\
          /FontFile 8 0 R>>"
            .to_vec(),
        stream(font),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for (i, object) in objects.iter().enumerate() {
        xref += &format!("{:010} 00000 n \n", pdf.len());
        pdf.extend(format!("{} 0 obj\n", i + 1).bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let start = pdf.len();
    xref += &format!(
        "trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF\n",
        objects.len() + 1
    );
    pdf.extend(xref.bytes());

    let mut doc = PdfDocument::from_bytes(&pdf).unwrap();
    doc.set_host_files(false);
    let list = doc.render_page(0, 72.0).unwrap();
    list.elements()
        .iter()
        .filter_map(|element| {
            let DisplayElement::Fill { path, .. } = element else {
                return None;
            };
            let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
            for segment in &path.segments {
                if let PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) = *segment {
                    b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                }
            }
            Some(b.map(|v| (v * 10.0).round() / 10.0))
        })
        .collect()
}

const DW: &str = "/DW 500";
/// The two squares, 50 points apart.
const SQUARES: [[f64; 4]; 2] = [[20.0, 70.0, 30.0, 80.0], [70.0, 70.0, 80.0, 80.0]];

#[test]
fn glyphs_are_drawn_whatever_the_len_iv() {
    for len_iv in [-1, 0, 1, 4] {
        let font = cidfont("", &[(len_iv, "0.001")], b" ");
        let widths = "/W[1[500 500]]";
        assert_eq!(shown(&font, widths), SQUARES, "lenIV {len_iv}");
    }
}

/// `/W` need not list a CID whose width is the default one.
#[test]
fn glyphs_of_the_default_width_are_drawn() {
    let font = cidfont("", &[(4, "0.001")], b" ");
    assert_eq!(shown(&font, DW), SQUARES);
    assert_eq!(shown(&font, "/DW 500/W[1[500]]"), SQUARES);
}

#[test]
fn each_glyph_is_read_with_its_own_fd() {
    let font = cidfont("", &[(4, "0.001"), (-1, "0.002")], b"\n");
    let twice = [80.0, 50.0, 100.0, 70.0];
    assert_eq!(shown(&font, DW), [SQUARES[0], twice]);
}

/// The CIDFont's own `FontMatrix` applies after the `FDArray` font's.
#[test]
fn the_font_matrices_multiply() {
    let top = "/FontMatrix [0.001 0 0 0.001 0 0] def";
    assert_eq!(shown(&cidfont(top, &[(4, "1")], b" "), DW), SQUARES);
    let top = "/FontMatrix [1 0 0 1 0 0] def";
    assert_eq!(shown(&cidfont(top, &[(4, "0.001")], b" "), DW), SQUARES);
}

#[test]
fn a_line_end_may_follow_start_data() {
    for space in [&b" "[..], b"\n", b"\r", b"\r\n"] {
        let font = cidfont("", &[(4, "0.001")], space);
        assert_eq!(shown(&font, DW), SQUARES, "{space:?}");
    }
}
