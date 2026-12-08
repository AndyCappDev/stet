// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A paint's write mask: a channel it doesn't write keeps its distance
//! from the top of the alpha, so `alpha − channel` is unchanged while the
//! paint composites alpha. That is overprint for channels that hold the
//! complement of an ink.

use stet_tiny_skia::*;

/// A pixmap of `size`² filled with one premultiplied pixel.
fn filled(size: u32, px: [u8; 4]) -> Pixmap {
    let mut pixmap = Pixmap::new(size, size).unwrap();
    for p in pixmap.data_mut().chunks_exact_mut(4) {
        p.copy_from_slice(&px);
    }
    pixmap
}

/// `alpha − channel` for each colour channel of a premultiplied pixel.
fn ink(p: &[u8]) -> [i32; 3] {
    [0, 1, 2].map(|c| p[3] as i32 - p[c] as i32)
}

/// A circle off the pixel grid, so its edge covers pixels partly.
fn circle() -> Path {
    PathBuilder::from_circle(20.3, 20.7, 13.4).unwrap()
}

/// Every pixel's colour channels: those the mask leaves out keep the
/// backdrop's ink to a level, and those it writes are what an unmasked
/// paint gives.
fn check(backdrop: [u8; 4], color: Color, mode: BlendMode, hq: bool) {
    let write_mask = [true, false, true];
    let mut masked = filled(40, backdrop);
    let mut plain = filled(40, backdrop);
    let mut paint = Paint {
        blend_mode: mode,
        force_hq_pipeline: hq,
        ..Paint::default()
    };
    paint.set_color(color);
    plain.fill_path(
        &circle(),
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    paint.write_mask = write_mask;
    masked.fill_path(
        &circle(),
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );

    let before = ink(&backdrop);
    let mut touched = 0;
    for (m, p) in masked
        .data()
        .chunks_exact(4)
        .zip(plain.data().chunks_exact(4))
    {
        if p != backdrop {
            touched += 1;
        }
        // An unmasked paint may take a fused shortcut that rounds apart
        // by a level.
        assert!(
            (m[3] as i32 - p[3] as i32).abs() <= 1,
            "{:?} hq={}: alpha {:?} vs {:?}",
            mode,
            hq,
            m,
            p
        );
        let after = ink(m);
        for c in 0..3 {
            if write_mask[c] {
                assert!(
                    (m[c] as i32 - p[c] as i32).abs() <= 1,
                    "{:?} hq={}: written channel {}: {:?} vs {:?}",
                    mode,
                    hq,
                    c,
                    m,
                    p
                );
            } else {
                assert!(
                    (after[c] - before[c]).abs() <= 1,
                    "{:?} hq={}: kept channel {}: {:?} over {:?}",
                    mode,
                    hq,
                    c,
                    m,
                    backdrop
                );
            }
        }
    }
    assert!(touched > 400, "{:?} hq={}: the circle painted", mode, hq);
}

#[test]
fn a_channel_left_out_keeps_its_ink() {
    let color = Color::from_rgba8(40, 200, 90, 255);
    let half = Color::from_rgba8(40, 200, 90, 128);
    for hq in [false, true] {
        // Opaque backdrop: the kept channel is the backdrop's.
        check([200, 60, 150, 255], color, BlendMode::SourceOver, hq);
        check([200, 60, 150, 255], half, BlendMode::SourceOver, hq);
        check([200, 60, 150, 255], half, BlendMode::Multiply, hq);
        check([200, 60, 150, 255], half, BlendMode::Hue, hq);
        // Partly transparent backdrop: alpha grows, the ink doesn't.
        check([90, 20, 70, 128], half, BlendMode::SourceOver, hq);
        check([90, 20, 70, 128], half, BlendMode::Screen, hq);
        // Nothing beneath: a kept channel carries no ink.
        check([0, 0, 0, 0], half, BlendMode::SourceOver, hq);
    }
}

#[test]
fn a_pixmap_drawn_with_a_mask_keeps_the_ink_it_leaves_out() {
    let backdrop = [200, 60, 150, 255];
    let mut dst = filled(8, backdrop);
    let src = filled(8, [30, 30, 30, 128]);
    let paint = PixmapPaint {
        write_mask: [false, true, false],
        ..PixmapPaint::default()
    };
    dst.draw_pixmap(0, 0, src.as_ref(), &paint, Transform::identity(), None);
    for p in dst.data().chunks_exact(4) {
        assert_eq!(p[0], 200, "{:?}", p);
        assert_eq!(p[2], 150, "{:?}", p);
        // 30 + 60 * (1 − 128/255)
        assert!((p[1] as i32 - 60).abs() <= 1, "{:?}", p);
    }
}

#[test]
fn the_default_writes_every_channel() {
    assert_eq!(Paint::default().write_mask, [true; 3]);
    assert_eq!(PixmapPaint::default().write_mask, [true; 3]);
}
