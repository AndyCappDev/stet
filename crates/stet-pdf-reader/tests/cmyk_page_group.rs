// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A page whose group is DeviceCMYK composites in CMYK and shows the result
//! through the CMYK profile, as Acrobat and Ghostscript do.
//!
//! The page is drawn in complement passes, one per set of plates, and the
//! passes merged into ink and shown as a DeviceCMYK image is. These check
//! the whole route from the file: that an opaque colour looks as it does
//! when nothing on the page composites, that transparency mixes ink rather
//! than RGB, and that RGB paints and images take the same ink.

// Renders to pixels, which is the `render` feature.
#![cfg(feature = "render")]

use stet_graphics::icc::IccCache;
use stet_pdf_reader::PdfDocument;

/// A CMYK profile with B2A tables, which converting RGB to ink needs, as
/// the system's.
const PROFILE: &[u8] = include_bytes!("../../stet-graphics/tests/data/cmyk_intent/shadow.icc");

/// stet's own CMYK profile, whose B2A table stet computes from its A2B0.
const OWN_PROFILE: &[u8] = include_bytes!("../src/default_cmyk.icc");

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

/// The page is a row of 20-point columns, 20 points high.
const COLUMN: usize = 20;

/// Something transparent in the corner, outside every column, which puts
/// a page with a DeviceCMYK group on the CMYK path without touching what
/// is measured.
const TRANSPARENT_CORNER: &str = "q /Half gs 0 0 0 1 k 0 0 1 1 re f Q";

/// The pixel at the middle of each of `columns` columns of `content`, on
/// a page with a DeviceCMYK page group if `cmyk_group`, with `profile` as
/// the CMYK profile. `/Half` is an
/// ExtGState of opacity ½, `/Mul` one of Multiply, and `/Im` an RGB image
/// of one pixel, `rgb`.
fn columns(
    profile: &[u8],
    content: &str,
    columns: usize,
    cmyk_group: bool,
    rgb: [u8; 3],
) -> Vec<[u8; 3]> {
    let width = columns * COLUMN;
    let group = if cmyk_group {
        "/Group << /S /Transparency /CS /DeviceCMYK >>"
    } else {
        ""
    };
    let pdf = pdf_from(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {COLUMN}] /Contents 4 0 R \
             {group} /Resources << /ExtGState << /Half << /ca 0.5 /CA 0.5 >> \
             /Quarter << /ca 0.22 >> /Mul << /BM /Multiply >> >> \
             /XObject << /Im 5 0 R >> >> >>"
        )
        .into_bytes(),
        stream("", content.as_bytes()),
        stream(
            "/Type /XObject /Subtype /Image /Width 1 /Height 1 \
             /ColorSpace /DeviceRGB /BitsPerComponent 8",
            &rgb,
        ),
    ]);
    let mut icc = IccCache::new();
    icc.load_cmyk_profile_bytes(profile);
    let doc = PdfDocument::from_bytes_with_icc(&pdf, icc).expect("document opens");
    let (rgba, w, _) = doc.render_page_to_rgba(0, 72.0).expect("page renders");
    (0..columns)
        .map(|c| {
            let i = ((COLUMN / 2) * w as usize + c * COLUMN + COLUMN / 2) * 4;
            [rgba[i], rgba[i + 1], rgba[i + 2]]
        })
        .collect()
}

/// A fill of column `c` in `paint`.
fn column(c: usize, paint: &str) -> String {
    format!("{paint} {} 0 {COLUMN} {COLUMN} re f", c * COLUMN)
}

/// `ink` as an opaque DeviceCMYK fill on a page where nothing composites,
/// through `profile`.
fn shown(profile: &[u8], ink: [f64; 4]) -> [u8; 3] {
    let [c, m, y, k] = ink;
    columns(
        profile,
        &column(0, &format!("{c} {m} {y} {k} k")),
        1,
        false,
        [0; 3],
    )[0]
}

fn assert_close(got: [u8; 3], want: [u8; 3], tolerance: u8, what: &str) {
    assert!(
        got.iter()
            .zip(want)
            .all(|(&g, w)| g.abs_diff(w) <= tolerance),
        "{what}: got {got:?}, want {want:?}"
    );
}

const PAPER_INK: [f64; 4] = [0.0, 0.6, 0.2, 0.1];
const SOURCE_INK: [f64; 4] = [0.7, 0.1, 0.0, 0.3];

fn k_op(ink: [f64; 4]) -> String {
    let [c, m, y, k] = ink;
    format!("{c} {m} {y} {k} k")
}

/// An opaque CMYK colour shows the same whether or not the page
/// composites in CMYK: the merge shows ink as DeviceCMYK is shown.
#[test]
fn an_opaque_cmyk_colour_shows_as_without_the_group() {
    let inks = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
        PAPER_INK,
        SOURCE_INK,
    ];
    let content: String = inks
        .iter()
        .enumerate()
        .map(|(c, &ink)| column(c, &k_op(ink)) + "\n")
        .collect();
    let plain = columns(PROFILE, &content, inks.len(), false, [0; 3]);
    let composited = columns(
        PROFILE,
        &format!("{content}{TRANSPARENT_CORNER}"),
        inks.len(),
        true,
        [0; 3],
    );
    for (c, (got, want)) in composited.iter().zip(&plain).enumerate() {
        assert_close(*got, *want, 1, &format!("ink {:?}", inks[c]));
    }
}

/// Opacity and Multiply mix ink, and the mix shows as that ink would:
/// `3934`'s panels, a colour at 22% over another and one multiplied
/// over it.
#[test]
fn transparency_mixes_ink() {
    let paper = column(0, &k_op(PAPER_INK)) + &column(1, &k_op(PAPER_INK));
    let content = format!(
        "{paper}\nq /Quarter gs {} Q\nq /Mul gs {} Q",
        column(0, &k_op(SOURCE_INK)),
        column(1, &k_op(SOURCE_INK)),
    );
    let got = columns(PROFILE, &content, 2, true, [0; 3]);
    let quarter: [f64; 4] = std::array::from_fn(|i| 0.22 * SOURCE_INK[i] + 0.78 * PAPER_INK[i]);
    let multiply: [f64; 4] =
        std::array::from_fn(|i| 1.0 - (1.0 - PAPER_INK[i]) * (1.0 - SOURCE_INK[i]));
    assert_close(got[0], shown(PROFILE, quarter), 2, "22% over the paper ink");
    assert_close(
        got[1],
        shown(PROFILE, multiply),
        2,
        "Multiply over the paper ink",
    );
}

/// How far apart two colours are, in the channel they differ most in.
fn distance(a: [u8; 3], b: [u8; 3]) -> u8 {
    a.iter()
        .zip(b)
        .map(|(&x, y)| x.abs_diff(y))
        .max()
        .unwrap_or(0)
}

/// An opaque RGB colour looks the same on the CMYK path as off it: the
/// page shows it through the profile either way, and its ink is the one
/// it was shown with, not that colour converted back a second time.
#[test]
fn an_opaque_rgb_colour_shows_as_off_the_path() {
    opaque_rgb_shows_as_off_the_path(PROFILE);
}

/// So it does with stet's own profile, through the B2A table stet adds.
#[test]
fn with_stets_own_profile_an_opaque_rgb_colour_shows_as_off_the_path() {
    opaque_rgb_shows_as_off_the_path(OWN_PROFILE);
}

fn opaque_rgb_shows_as_off_the_path(profile: &[u8]) {
    let rgb = column(0, "0.06 0.37 0.67 rg");
    // The same page group, with and without something transparent. The
    // second column shows which path the page took: 22% of an ink over
    // another, mixed in CMYK only on the CMYK path.
    let mix = format!(
        "{}\nq /Quarter gs {} Q",
        column(1, &k_op(PAPER_INK)),
        column(1, &k_op(SOURCE_INK))
    );
    let off = columns(
        profile,
        &format!("{rgb}\n{}", column(1, &k_op(PAPER_INK))),
        2,
        true,
        [0; 3],
    );
    let on = columns(profile, &format!("{rgb}\n{mix}"), 2, true, [0; 3]);
    let quarter: [f64; 4] = std::array::from_fn(|i| 0.22 * SOURCE_INK[i] + 0.78 * PAPER_INK[i]);
    assert_close(
        on[1],
        shown(profile, quarter),
        2,
        "the page composites in CMYK",
    );
    assert_close(on[0], off[0], 1, "0.06 0.37 0.67 rg");
}

/// An RGB image's samples take the ink an RGB fill of the same colour
/// does, so the two match under opacity, where they mix in CMYK.
#[test]
fn an_rgb_image_takes_the_ink_of_its_colour() {
    rgb_image_takes_the_ink_of_its_colour(PROFILE);
}

/// So they do with stet's own profile.
#[test]
fn with_stets_own_profile_an_rgb_image_takes_the_ink_of_its_colour() {
    rgb_image_takes_the_ink_of_its_colour(OWN_PROFILE);
}

fn rgb_image_takes_the_ink_of_its_colour(profile: &[u8]) {
    let rgb = [51, 128, 178];
    let fill = format!(
        "{} {} {} rg",
        rgb[0] as f64 / 255.0,
        rgb[1] as f64 / 255.0,
        rgb[2] as f64 / 255.0
    );
    let content = format!(
        "{}\n{}\nq /Half gs {} Q\nq /Half gs {COLUMN} 0 0 {COLUMN} {COLUMN} 0 cm /Im Do Q",
        column(0, &k_op(PAPER_INK)),
        column(1, &k_op(PAPER_INK)),
        column(0, &fill),
    );
    let got = columns(profile, &content, 2, true, rgb);
    // Mixed in RGB, without the page group, the image comes out elsewhere.
    let in_rgb = columns(profile, &content, 2, false, rgb);
    assert!(
        distance(got[1], in_rgb[1]) > 10,
        "the page composites in CMYK: {:?} against {:?} in RGB",
        got[1],
        in_rgb[1]
    );
    assert_close(got[1], got[0], 2, "image against fill, at half opacity");
}
