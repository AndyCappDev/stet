// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A fill's constant alpha and blend mode in a DeviceCMYK page group of a
//! PDF/X document.
//!
//! A PDF/X document declares DeviceCMYK as its compositing space, and stet
//! already blends the groups of such a document in CMYK. A single fill with
//! constant alpha or a blend mode was still composited with both colours
//! converted to sRGB: CMYK white at `ca 0.75` over 100 % magenta came out a
//! darker, more saturated pink than the 25 % magenta that compositing in
//! CMYK gives (PDF 2.0 §11.3.4). The Ghent PDF Output Suite's patch 16.8
//! ("Inner Glow") paints its glow this way, with `/BM /Screen`.
//!
//! A document without an output intent, and a group that names another
//! colour space, keep compositing in sRGB, as most renderers do and as
//! documents authored for screens expect.

use stet_pdf_reader::PdfDocument;

/// stet's own CMYK profile, used here as the output intent.
const CMYK_PROFILE: &[u8] = include_bytes!("../src/default_cmyk.icc");

fn pdf_from(objects: &[Vec<u8>]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend(body);
        pdf.extend(b"\nendobj\n");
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

fn stream(dict: &str, body: &[u8]) -> Vec<u8> {
    [
        format!("<< {dict} /Length {} >>\nstream\n", body.len()).as_bytes(),
        body,
        b"\nendstream",
    ]
    .concat()
}

const WIDTH: usize = 200;
const HEIGHT: usize = 100;

/// A 200 × 100 page whose group is DeviceCMYK: `left` paints the left half,
/// the right half is flat `right`, a DeviceCMYK colour. The resources have
/// the graphics states `/A25`, `/A50` and `/A75` of constant alpha, `/Screen`
/// (`ca 0.75`, Screen) and `/Multiply`, and `/Rgb`, a form whose group is
/// DeviceRGB, painting CMYK white at `ca 0.75` over the left half.
fn document(left: &str, right: &str, output_intent: bool) -> Vec<u8> {
    let states = "/A25 << /ca 0.25 >> /A50 << /ca 0.5 >> /A75 << /ca 0.75 >> \
                  /Screen << /ca 0.75 /BM /Screen >> /Multiply << /BM /Multiply >>";
    let content = format!("{left}\n{right} k 100 0 100 100 re f");
    let catalog = if output_intent {
        "<< /Type /Catalog /Pages 2 0 R /OutputIntents [<< /Type /OutputIntent \
         /S /GTS_PDFX /OutputConditionIdentifier (Test) /DestOutputProfile 5 0 R >>] >>"
    } else {
        "<< /Type /Catalog /Pages 2 0 R >>"
    };
    pdf_from(&[
        catalog.into(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {WIDTH} {HEIGHT}] /Contents 4 0 R \
             /Resources << /ExtGState << {states} >> /XObject << /Rgb 6 0 R >> >> \
             /Group << /Type /Group /S /Transparency /CS /DeviceCMYK >> >>"
        )
        .into_bytes(),
        stream("", content.as_bytes()),
        stream("/N 4", CMYK_PROFILE),
        stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [0 0 100 100] \
                 /Group << /S /Transparency /CS /DeviceRGB >> \
                 /Resources << /ExtGState << {states} >> >>"
            ),
            b"/A75 gs 0 0 0 0 k 0 0 100 100 re f",
        ),
    ])
}

/// Magenta, then CMYK white through the graphics state `state` over it.
fn white_over_magenta(state: &str) -> String {
    format!("0 1 0 0 k 0 0 100 100 re f q /{state} gs 0 0 0 0 k 0 0 100 100 re f Q")
}

/// Render at 72 dpi, with the output intent as the document's CMYK when it
/// has one, and return a sampler in PDF user space.
fn render(pdf: Vec<u8>) -> impl Fn(usize, usize) -> [u8; 3] {
    let mut doc = PdfDocument::from_owned(pdf).expect("document opens");
    doc.set_host_files(false);
    doc.apply_output_intent_as_default_cmyk();
    let (rgba, w, h) = doc.render_page_to_rgba(0, 72.0).expect("page renders");
    assert_eq!((w as usize, h as usize), (WIDTH, HEIGHT));
    assert!(
        doc.parse_warnings().is_empty(),
        "{:?}",
        doc.parse_warnings()
    );
    move |x, y| {
        let i = ((HEIGHT - 1 - y) * WIDTH + x) * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2]]
    }
}

fn distance(a: [u8; 3], b: [u8; 3]) -> u8 {
    (0..3).map(|i| a[i].abs_diff(b[i])).max().unwrap_or(0)
}

/// CMYK white at `ca 0.75` over the magenta of a document with or without
/// an output intent, mixed in sRGB.
fn srgb_mix(output_intent: bool) -> [u8; 3] {
    let magenta = render(document("", "0 1 0 0", output_intent))(150, 50);
    magenta.map(|c| (0.75 * 255.0 + 0.25 * f64::from(c)).round() as u8)
}

#[test]
fn constant_alpha_composites_in_cmyk_in_a_pdfx_document() {
    for (state, flat) in [
        ("A25", "0 0.75 0 0"),
        ("A50", "0 0.5 0 0"),
        ("A75", "0 0.25 0 0"),
    ] {
        let at = render(document(&white_over_magenta(state), flat, true));
        let (blended, flat) = (at(50, 50), at(150, 50));
        assert!(
            distance(blended, flat) <= 2,
            "{state}: blended {blended:?}, flat {flat:?}"
        );
        // The whole of the left half, not only its middle.
        for (x, y) in [(2, 2), (97, 97), (2, 97), (97, 2)] {
            assert_eq!(at(x, y), blended, "{state} at ({x}, {y})");
        }
    }
}

#[test]
fn blend_modes_composite_in_cmyk_in_a_pdfx_document() {
    for (left, flat) in [
        // White screened over magenta is white: 0.75 of it lets 25 % magenta through.
        (white_over_magenta("Screen"), "0 0.25 0 0"),
        // Multiplied in CMYK, cyan over magenta prints both inks.
        (
            "0 1 0 0 k 0 0 100 100 re f q /Multiply gs 1 0 0 0 k 0 0 100 100 re f Q".to_string(),
            "1 1 0 0",
        ),
    ] {
        let at = render(document(&left, flat, true));
        let (blended, flat) = (at(50, 50), at(150, 50));
        assert!(
            distance(blended, flat) <= 2,
            "{left}: blended {blended:?}, flat {flat:?}"
        );
    }
}

#[test]
fn a_group_of_another_colour_space_composites_in_srgb_in_a_pdfx_document() {
    let at = render(document(
        "0 1 0 0 k 0 0 100 100 re f /Rgb Do",
        "0 0.25 0 0",
        true,
    ));
    let blended = at(50, 50);
    assert!(
        distance(blended, srgb_mix(true)) <= 1,
        "{blended:?}, flat {:?}",
        at(150, 50)
    );
}

#[test]
fn constant_alpha_composites_in_srgb_without_an_output_intent() {
    let at = render(document(&white_over_magenta("A75"), "0 0.25 0 0", false));
    let blended = at(50, 50);
    assert!(distance(blended, srgb_mix(false)) <= 1, "{blended:?}");
}
