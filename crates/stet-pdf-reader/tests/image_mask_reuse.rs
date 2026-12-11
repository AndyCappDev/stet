// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! An image mask painted more than once is decoded once and reused. Each
//! paint still fills it the way the graphics state says at that paint:
//! with its own colour, its own pattern, or, in overprint mode 1 with no
//! ink, not at all.

use stet_graphics::device::ImageColorSpace;
use stet_graphics::display_list::{DisplayElement, DisplayList};
use stet_graphics::icc::IccCache;
use stet_pdf_reader::PdfDocument;

fn pdf_from(objects: &[String]) -> Vec<u8> {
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

/// A page with the 1×1 image mask `/M` (object 5), the shading pattern
/// `/P` and the ExtGState `/OP` (overprint, mode 1). CMYK shows through
/// stet's own profile, whatever profile the machine has.
fn page(content: &str) -> DisplayList {
    let pdf = pdf_from(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
         /Resources << /XObject << /M 5 0 R >> \
         /Pattern << /P << /PatternType 2 /Shading << /ShadingType 2 \
         /ColorSpace /DeviceRGB /Coords [0 0 100 0] /Function << /FunctionType 2 \
         /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >> >> >> \
         /ExtGState << /OP << /OP true /op true /OPM 1 >> >> >> >>"
            .into(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
        "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ImageMask true \
         /Filter /ASCIIHexDecode /Length 3 >>\nstream\n00>\nendstream"
            .into(),
    ]);
    let mut icc = IccCache::new();
    icc.load_cmyk_profile_bytes(include_bytes!("../src/default_cmyk.icc"));
    let doc = PdfDocument::from_bytes_with_icc(&pdf, icc).expect("fixture parses");
    doc.render_page(0, 72.0).expect("page renders")
}

/// Each paint of the mask, in order: its colour as RGB and whether it is
/// DeviceCMYK, or `None` for a paint drawn through a soft mask (a pattern
/// fill).
fn paints(list: &DisplayList) -> Vec<Option<([f64; 3], bool)>> {
    list.elements()
        .iter()
        .filter_map(|e| match e {
            DisplayElement::Image { params, .. } => match &params.color_space {
                ImageColorSpace::Mask { color, .. } => Some(Some((
                    [color.r, color.g, color.b].map(|v| (v * 100.0).round() / 100.0),
                    params.is_device_cmyk,
                ))),
                _ => None,
            },
            DisplayElement::SoftMasked { .. } => Some(None),
            _ => None,
        })
        .collect()
}

#[test]
fn each_paint_of_a_mask_takes_its_own_colour() {
    let drawn = paints(&page(
        "q 1 0 0 rg /M Do Q q 0 0 1 rg /M Do Q q 0 0 0 1 k /M Do Q",
    ));
    assert_eq!(
        drawn,
        [
            Some(([1.0, 0.0, 0.0], false)),
            Some(([0.0, 0.0, 1.0], false)),
            // Full black through stet's own profile.
            Some(([0.14, 0.12, 0.13], true)),
        ]
    );
}

#[test]
fn a_reused_mask_takes_a_pattern_fill() {
    let drawn = paints(&page("q 1 0 0 rg /M Do Q q /Pattern cs /P scn /M Do Q"));
    assert_eq!(drawn, [Some(([1.0, 0.0, 0.0], false)), None]);
}

#[test]
fn a_reused_mask_with_no_ink_in_overprint_mode_1_paints_nothing() {
    let drawn = paints(&page(
        "q 1 0 0 rg /M Do Q q /OP gs 0 0 0 0 k /M Do Q q 0 0 1 rg /M Do Q",
    ));
    assert_eq!(
        drawn,
        [
            Some(([1.0, 0.0, 0.0], false)),
            Some(([0.0, 0.0, 1.0], false))
        ]
    );
}
