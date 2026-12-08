// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Where a transparency group's blend mode applies, and which colour space
//! a page blends in.
//!
//! - A group form painted with a blend mode is blended into its backdrop
//!   with it once, as a whole. Inside the group the blend mode starts as
//!   Normal, as alpha and the soft mask do (ISO 32000-1 §11.6.6); it was
//!   kept, so the group's own content blended with it as well and the
//!   group came out blended twice.
//! - A page group's `/CS` names the space the page blends in. A page group
//!   of `/DeviceRGB` blended in CMYK whenever the document had an output
//!   intent, and a `/CS` that is an indirect reference to `/DeviceCMYK`
//!   was not recognised at all.

use stet_pdf_reader::PdfDocument;

/// A PDF from object bodies numbered from 1; object 1 is the catalog.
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
    let mut s = format!("<< {dict} /Length {} >>\nstream\n", body.len()).into_bytes();
    s.extend(body);
    s.extend(b"\nendstream");
    s
}

const CMYK_PROFILE: &[u8] = include_bytes!("../src/default_cmyk.icc");

/// How the page declares its group and output intent.
struct Page<'a> {
    /// The page group's `/CS` as written in the page dict, or `None` for
    /// no page group. `"9 0 R"` refers to object 9, which is `/DeviceCMYK`.
    group_cs: Option<&'a str>,
    output_intent: bool,
}

/// A 300 × 100 page over a backdrop of `backdrop`, painting `source` in
/// three columns: through a group form drawn with `/BM /Multiply`, through
/// one drawn with `/BM /Difference`, and as a plain fill under
/// `/BM /Multiply`. Each group is non-isolated and names no `/CS`, so it
/// blends in the page's space.
fn page(p: &Page, backdrop: &str, source: &str) -> Vec<u8> {
    let group = |x: u32| {
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 300 100] \
             /Group << /S /Transparency >>",
            format!("{source} {x} 10 80 80 re f").as_bytes(),
        )
    };
    let catalog = if p.output_intent {
        "<< /Type /Catalog /Pages 2 0 R /OutputIntents [<< /Type /OutputIntent \
         /S /GTS_PDFX /OutputConditionIdentifier (test) /DestOutputProfile 8 0 R >>] >>"
    } else {
        "<< /Type /Catalog /Pages 2 0 R >>"
    };
    let group_entry = p
        .group_cs
        .map(|cs| format!("/Group << /S /Transparency /CS {cs} >>"))
        .unwrap_or_default();
    pdf_from(&[
        catalog.into(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 100] /Contents 4 0 R {group_entry} \
             /Resources << /XObject << /M 5 0 R /D 6 0 R >> /ExtGState 7 0 R >> >>"
        )
        .into_bytes(),
        stream(
            "",
            format!(
                "{backdrop} 0 0 300 100 re f q /Mul gs /M Do Q q /Dif gs /D Do Q \
                 q /Mul gs {source} 210 10 80 80 re f Q"
            )
            .as_bytes(),
        ),
        group(10),
        group(110),
        b"<< /Mul << /BM /Multiply >> /Dif << /BM /Difference >> >>".to_vec(),
        stream("/N 4", CMYK_PROFILE),
        b"/DeviceCMYK".to_vec(),
    ])
}

/// The colours at the centres of the three columns: the Multiply group,
/// the Difference group, the plain Multiply fill. The output intent, if
/// any, is applied as the CLI applies it by default.
fn columns(pdf: Vec<u8>) -> [[u8; 3]; 3] {
    let mut doc = PdfDocument::from_owned(pdf).expect("document opens");
    doc.set_host_files(false);
    doc.apply_output_intent_as_default_cmyk();
    let (rgba, w, h) = doc.render_page_to_rgba(0, 72.0).expect("page renders");
    assert_eq!((w, h), (300, 100));
    [50, 150, 250].map(|x| {
        let i = (50 * 300 + x) * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2]]
    })
}

fn assert_close(got: [u8; 3], want: [u8; 3], what: &str) {
    assert!(
        got.iter().zip(want).all(|(&g, w)| g.abs_diff(w) <= 1),
        "{what}: got {got:?}, want {want:?}"
    );
}

const MAGENTA_RGB: &str = "0.925 0 0.549 rg";
const CYAN_RGB: &str = "0 0.682 0.937 rg";

#[test]
fn a_group_is_blended_with_its_blend_mode_once() {
    let plain = Page {
        group_cs: None,
        output_intent: false,
    };
    let [multiply, difference, fill] = columns(page(&plain, MAGENTA_RGB, CYAN_RGB));
    // Multiply of (236, 0, 140) and (0, 174, 239): only blue survives,
    // 140 × 239 / 255. Blended twice it was 72.
    assert_close(multiply, [0, 0, 131], "Multiply group");
    assert_close(multiply, fill, "Multiply group against the same fill");
    // Difference: |236 − 0|, |0 − 174|, |140 − 239|. Twice, red cancelled.
    assert_close(difference, [236, 174, 99], "Difference group");
}

#[test]
fn a_page_group_of_device_rgb_blends_in_rgb_under_an_output_intent() {
    let rgb = Page {
        group_cs: Some("/DeviceRGB"),
        output_intent: true,
    };
    let [multiply, difference, fill] = columns(page(&rgb, "0 1 0 0 k", "1 0 0 0 k"));
    // The groups blend as the plain fill does, in RGB.
    assert_close(multiply, fill, "Multiply group against the same fill");

    // The same page with a DeviceCMYK page group blends its groups in CMYK,
    // which is what the RGB page group did before.
    let cmyk = Page {
        group_cs: Some("/DeviceCMYK"),
        output_intent: true,
    };
    let [cmyk_multiply, cmyk_difference, _] = columns(page(&cmyk, "0 1 0 0 k", "1 0 0 0 k"));
    assert_ne!(multiply, cmyk_multiply, "Multiply blends in RGB, not CMYK");
    assert_ne!(
        difference, cmyk_difference,
        "Difference blends in RGB, not CMYK"
    );
}

#[test]
fn a_page_group_cs_may_be_an_indirect_reference() {
    let blend = |group_cs| {
        columns(page(
            &Page {
                group_cs,
                output_intent: false,
            },
            "0 1 0 0 k",
            "1 0 0 0 k",
        ))
    };
    let direct = blend(Some("/DeviceCMYK"));
    let indirect = blend(Some("9 0 R"));
    assert_eq!(indirect, direct, "an indirect /DeviceCMYK is DeviceCMYK");
    // The test can tell: without the page group, Difference blends in RGB.
    assert_ne!(
        blend(None)[1],
        direct[1],
        "a CMYK page group changes Difference"
    );
}
