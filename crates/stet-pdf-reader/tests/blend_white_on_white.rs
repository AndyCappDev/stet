// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! White blended onto white, through nested groups, stays white.
//!
//! The Ghent Workgroup's blend-mode patches draw white X marks in
//! non-isolated groups and blend them onto a white box inside an isolated
//! one. A non-isolated group's contribution is taken back out of its
//! backdrop, and rounding could leave a colour a level past its alpha; Color
//! Dodge read that as a source past white and painted black specks along the
//! marks' anti-aliased edges, and Hue and Saturation did the same for a
//! backdrop past its alpha. Every mode but Difference and Exclusion leaves
//! white on white white.

// Renders to pixels, which is the `render` feature.
#![cfg(feature = "render")]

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

fn stream(dict: &str, body: &str) -> String {
    format!(
        "<< {dict} /Length {} >>\nstream\n{body}\nendstream",
        body.len()
    )
}

/// The patches' X, at (15, 55) to (55, 21).
const X: &str = "q 1 0 0 1 15 55 cm 0 0 m 6 6 l 20 -8 l 34 6 l 40 0 l 26 -14 l \
                 40 -28 l 34 -34 l 20 -20 l 6 -34 l 0 -28 l 14 -14 l h";

/// A 70 × 70 page: a white box, then an isolated group holding two
/// non-isolated groups, each a white X (the second stroked as well), drawn
/// in `mode`.
fn page(mode: &str) -> Vec<u8> {
    let non_isolated = |body: String| {
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 70 70] \
             /Group << /S /Transparency /I false >>",
            &body,
        )
    };
    pdf_from(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 70 70] /Contents 4 0 R \
         /Group << /S /Transparency /CS /DeviceRGB >> \
         /Resources << /XObject << /G 5 0 R >> >> >>"
            .into(),
        stream("", "1 1 1 rg 10 10 50 50 re f /G Do"),
        stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [0 0 70 70] \
                 /Group << /S /Transparency /I true >> \
                 /Resources << /ExtGState << /B << /BM /{mode} >> >> \
                 /XObject << /A 6 0 R /C 7 0 R >> >>"
            ),
            "q /B gs /A Do Q q /B gs /C Do Q",
        ),
        non_isolated(format!("1 1 1 rg {X} f Q")),
        non_isolated(format!("1 1 1 rg {X} f Q 1 1 1 RG 0.5 w {X} S Q")),
    ])
}

/// The darkest channel inside the white box, at `dpi`.
fn darkest(pdf: &[u8], dpi: f64) -> u8 {
    let doc = PdfDocument::from_bytes_with_icc(pdf, IccCache::new()).unwrap();
    let (rgba, width, _) = doc.render_page_to_rgba(0, dpi).unwrap();
    let px = |v: f64| (v * dpi / 72.0) as usize;
    let mut min = 255;
    for y in px(11.0)..px(59.0) {
        for x in px(11.0)..px(59.0) {
            let i = (y * width as usize + x) * 4;
            min = min.min(rgba[i]).min(rgba[i + 1]).min(rgba[i + 2]);
        }
    }
    min
}

#[test]
fn white_marks_blended_onto_white_leave_it_white() {
    for mode in [
        "Normal",
        "Multiply",
        "Screen",
        "Overlay",
        "Darken",
        "Lighten",
        "ColorDodge",
        "ColorBurn",
        "HardLight",
        "SoftLight",
        "Hue",
        "Saturation",
        "Color",
        "Luminosity",
    ] {
        let pdf = page(mode);
        // Two resolutions, for edges of different coverage.
        for dpi in [110.0, 150.0] {
            let min = darkest(&pdf, dpi);
            assert!(min >= 250, "{mode} at {dpi} dpi: darkest {min}");
        }
    }
}
