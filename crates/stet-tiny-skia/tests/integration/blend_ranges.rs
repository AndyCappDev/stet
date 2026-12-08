// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Blend modes at the ends of their range.
//!
//! White blended over white is white in every mode but Difference and
//! Exclusion. Two ways of reaching the end of the range used to paint
//! near-black instead:
//!
//! - the non-separable modes' ClipColor divided 0 by 0 for a gray whose
//!   luminosity sat on the edge it clips to, and the NaN came out as a
//!   black pixel along anti-aliased edges;
//! - Color Dodge found a source at white by equality, so a premultiplied
//!   colour a rounding error past its alpha took the division branch with
//!   a negative divisor.
//!
//! A third concerns the other end: ClipColor pulls a colour with a channel
//! below zero back toward its luminosity, and the vendored code tested the
//! wrong extreme, so that rescaling never ran and the negative channel was
//! simply clamped away.

use stet_tiny_skia::*;

/// An X, the shape the Ghent Workgroup's blend-mode patches use: its
/// diagonal edges give every anti-aliasing coverage.
fn x_path() -> Path {
    let points = [
        (0.0, 0.0),
        (6.0, 6.0),
        (20.0, -8.0),
        (34.0, 6.0),
        (40.0, 0.0),
        (26.0, -14.0),
        (40.0, -28.0),
        (34.0, -34.0),
        (20.0, -20.0),
        (6.0, -34.0),
        (0.0, -28.0),
        (14.0, -14.0),
    ];
    let mut pb = PathBuilder::new();
    for (i, &(x, y)) in points.iter().enumerate() {
        if i == 0 {
            pb.move_to(x, y)
        } else {
            pb.line_to(x, y)
        }
    }
    pb.close();
    pb.finish().unwrap()
}

/// A white box with white X marks blended over it in `mode`, the X filled
/// and stroked as the patches are: the darkest channel of any opaque pixel.
fn darkest_white_on_white(mode: BlendMode) -> u8 {
    let mut pixmap = Pixmap::new(120, 120).unwrap();
    let mut paint = Paint::default();
    paint.set_color_rgba8(255, 255, 255, 255);
    paint.anti_alias = true;
    let rect = PathBuilder::from_rect(Rect::from_xywh(5.0, 5.0, 110.0, 110.0).unwrap());
    pixmap.fill_path(
        &rect,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );

    paint.blend_mode = mode;
    // Off the pixel grid and scaled, so the edges cover pixels partly.
    let ts = Transform::from_row(1.53, 0.0, 0.0, -1.53, 22.9, 68.7);
    pixmap.fill_path(&x_path(), &paint, FillRule::Winding, ts, None);
    pixmap.fill_path(&x_path(), &paint, FillRule::Winding, ts, None);
    let stroke = Stroke {
        width: 0.5,
        ..Stroke::default()
    };
    pixmap.stroke_path(&x_path(), &paint, &stroke, ts, None);

    pixmap
        .data()
        .chunks_exact(4)
        .filter(|p| p[3] == 255)
        .map(|p| p[0].min(p[1]).min(p[2]))
        .min()
        .unwrap()
}

#[test]
fn white_over_white_stays_white() {
    for &mode in &WHITE_ON_WHITE {
        assert!(
            darkest_white_on_white(mode) >= 254,
            "{mode:?}: {}",
            darkest_white_on_white(mode)
        );
    }
}

/// One pixel of `source`, premultiplied as given, drawn over one of
/// `backdrop` in `mode`.
fn blend_one(source: [u8; 4], backdrop: [u8; 4], mode: BlendMode) -> [u8; 4] {
    let mut src = Pixmap::new(1, 1).unwrap();
    src.data_mut().copy_from_slice(&source);
    let mut dst = Pixmap::new(1, 1).unwrap();
    dst.data_mut().copy_from_slice(&backdrop);
    let paint = PixmapPaint {
        blend_mode: mode,
        ..PixmapPaint::default()
    };
    dst.draw_pixmap(0, 0, src.as_ref(), &paint, Transform::identity(), None);
    let d = dst.data();
    [d[0], d[1], d[2], d[3]]
}

/// Every mode in which white over white is white.
const WHITE_ON_WHITE: [BlendMode; 15] = [
    BlendMode::SourceOver,
    BlendMode::Darken,
    BlendMode::Multiply,
    BlendMode::ColorBurn,
    BlendMode::Lighten,
    BlendMode::Screen,
    BlendMode::ColorDodge,
    BlendMode::Overlay,
    BlendMode::SoftLight,
    BlendMode::HardLight,
    BlendMode::Hue,
    BlendMode::Saturation,
    BlendMode::Color,
    BlendMode::Luminosity,
    BlendMode::Plus,
];

/// A white one level past its alpha, as rounding leaves it where an
/// offscreen group's contribution is taken back out of its backdrop, is
/// white to every mode, as the source and as the backdrop.
#[test]
fn a_white_past_its_alpha_blends_as_white() {
    let past = [255, 255, 255, 254];
    let white = [255, 255, 255, 255];
    for &mode in &WHITE_ON_WHITE {
        for (source, backdrop) in [(past, white), (white, past), (past, past)] {
            let out = blend_one(source, backdrop, mode);
            assert!(
                out[..3].iter().all(|&c| c >= 254),
                "{:?} {:?} over {:?}: {:?}",
                mode,
                source,
                backdrop,
                out
            );
        }
    }
}

/// Luminosity takes the backdrop's hue and saturation at the source's
/// luminosity. Over orange, a dark source pushes blue below zero, and the
/// spec's ClipColor rescales all three channels toward the luminosity
/// rather than clamping blue alone, which left the other two too bright.
#[test]
fn luminosity_below_zero_rescales_toward_the_luminosity() {
    let orange = [255, 176, 0, 255];
    // Luminosity 0: every channel goes to 0.
    let out = blend_one([0, 0, 0, 255], orange, BlendMode::Luminosity);
    assert!(out[..3].iter().all(|&c| c <= 1), "black: {:?}", out);
    // Red's luminosity is 0.3. SetLum gives (0.593, 0.283, -0.407) and
    // ClipColor scales it by 0.3 / 0.707 about 0.3: (0.424, 0.293, 0),
    // which Ghostscript draws as (107, 75, 0).
    let out = blend_one([255, 0, 0, 255], orange, BlendMode::Luminosity);
    let want = [108, 75, 0];
    assert!(
        out[..3]
            .iter()
            .zip(&want)
            .all(|(&c, &w)| (c as i32 - w).abs() <= 2),
        "red: {:?}, want about {:?}",
        out,
        want
    );
}
