// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! The Separation colorant `All` as process ink.
//!
//! `All` paints every colorant at the tint (ISO 32000-1 §8.6.6.4), so its
//! process ink is the tint on C, M, Y and K alike, whatever the alternate
//! space. With a non-CMYK alternate the reader gave it no ink at all, which
//! is what overprint simulation and a CMYK page group's blending read:
//! registration-black text drawn in `All` over DeviceGray vanished there.

use stet_graphics::display_list::DisplayElement;
use stet_graphics::icc::IccCache;
use stet_pdf_reader::PdfDocument;

/// A one-page document whose colour space `/S` is `space`, filled once at
/// `tint`.
fn document(space: &str, tint: f64) -> Vec<u8> {
    let content = format!("/S cs {tint} scn 0 0 40 20 re f");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 40 20] \
             /Resources << /ColorSpace << /S {space} >> >> /Contents 4 0 R >>"
        ),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend(format!("xref\n0 {}\n0000000000 65535 f\r\n", objects.len() + 1).as_bytes());
    for off in offsets {
        pdf.extend(format!("{off:010} 00000 n\r\n").as_bytes());
    }
    pdf.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

/// The process ink of the page's one fill.
fn ink(space: &str, tint: f64) -> Option<(f64, f64, f64, f64)> {
    let pdf = document(space, tint);
    let doc = PdfDocument::from_bytes_with_icc(&pdf, IccCache::new()).unwrap();
    let list = doc.render_page(0, 72.0).unwrap();
    list.elements()
        .iter()
        .find_map(|e| match e {
            DisplayElement::Fill { params, .. } => Some(params.color.native_cmyk),
            _ => None,
        })
        .expect("one fill")
}

const ALL_OVER_GRAY: &str =
    "[/Separation /All /DeviceGray << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>]";

const ALL_OVER_RGB: &str = "[/Separation /All /DeviceRGB \
     << /FunctionType 2 /Domain [0 1] /C0 [1 1 1] /C1 [0 0 0] /N 1 >>]";

#[test]
fn all_over_a_gray_alternate_is_the_tint_on_every_ink() {
    assert_eq!(ink(ALL_OVER_GRAY, 1.0), Some((1.0, 1.0, 1.0, 1.0)));
    assert_eq!(ink(ALL_OVER_GRAY, 0.4), Some((0.4, 0.4, 0.4, 0.4)));
    assert_eq!(ink(ALL_OVER_GRAY, 0.0), Some((0.0, 0.0, 0.0, 0.0)));
}

#[test]
fn all_over_an_rgb_alternate_is_the_tint_on_every_ink() {
    assert_eq!(ink(ALL_OVER_RGB, 1.0), Some((1.0, 1.0, 1.0, 1.0)));
    assert_eq!(ink(ALL_OVER_RGB, 0.25), Some((0.25, 0.25, 0.25, 0.25)));
}

/// A single process colorant over a non-CMYK alternate, as before.
#[test]
fn black_over_a_gray_alternate_is_the_tint_on_k() {
    let black =
        "[/Separation /Black /DeviceGray << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>]";
    assert_eq!(ink(black, 0.6), Some((0.0, 0.0, 0.0, 0.6)));
}
