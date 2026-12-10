// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A page that composites in CMYK looks the same whichever way it is
//! rendered.
//!
//! The page renderer, the viewport renderer (whole regions, single bands,
//! [`RegionRender`]), the unprepared region renderer and the PostScript
//! device each start a page on their own. A page whose group is DeviceCMYK
//! and which has transparency is drawn in complement passes and merged, so
//! each has to take that path, or the viewer and the PNG disagree.
//!
//! The page screens 50% black over cyan, which composited in CMYK is white
//! paper (the screen of complements gives no ink in either plate) and
//! composited in RGB is a light cyan.

use std::sync::{Arc, Once};

use stet_fonts::geometry::{Matrix, PathSegment, PsPath};
use stet_graphics::color::DeviceColor;
use stet_graphics::device::{CMYK_ALL, FillParams, ImageColorSpace, ImageParams};
use stet_graphics::display_list::{DisplayElement, DisplayList, GroupColorSpace};
use stet_graphics::icc::IccCache;
use stet_render::{
    ImageCache, RegionRender, prepare_display_list, render_region, render_region_prepared,
    render_region_single_band, render_to_rgba, render_to_rgba_viewport,
};

const W: u32 = 120;
const H: u32 = 200;
const DPI: f64 = 72.0;
/// PDF blend mode Screen.
const SCREEN: u8 = 2;

/// Turn the CMYK path on. It is behind `STET_CMYK_BLEND` while it is being
/// built; this goes when that does. Every test calls it before rendering,
/// so nothing reads the environment while it is set.
fn cmyk_path() {
    static ON: Once = Once::new();
    // SAFETY: the `Once` makes every test wait here until the variable is
    // set, and no test reads the environment before it calls this.
    ON.call_once(|| unsafe { std::env::set_var("STET_CMYK_BLEND", "1") });
}

fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> PsPath {
    let mut path = PsPath::new();
    path.segments.push(PathSegment::MoveTo(x0, y0));
    path.segments.push(PathSegment::LineTo(x1, y0));
    path.segments.push(PathSegment::LineTo(x1, y1));
    path.segments.push(PathSegment::LineTo(x0, y1));
    path.segments.push(PathSegment::ClosePath);
    path
}

fn cmyk_fill(path: PsPath, cmyk: [f64; 4], blend_mode: u8) -> DisplayElement {
    let [c, m, y, k] = cmyk;
    DisplayElement::Fill {
        path,
        params: FillParams {
            color: DeviceColor::from_cmyk(c, m, y, k),
            is_device_cmyk: true,
            painted_channels: CMYK_ALL,
            blend_mode,
            ..FillParams::default()
        },
    }
}

/// The page: a cyan DeviceCMYK image on the left half, a cyan fill on the
/// right, and 50% black screened over both, in a DeviceCMYK page group.
fn page() -> DisplayList {
    let (w, h) = (W as f64, H as f64);
    let image = DisplayElement::Image {
        sample_data: Arc::new(vec![255, 0, 0, 0]),
        params: ImageParams {
            width: 1,
            height: 1,
            color_space: ImageColorSpace::DeviceCMYK,
            bits_per_component: 8,
            ctm: Matrix::new(w / 2.0, 0.0, 0.0, h, 0.0, 0.0),
            image_matrix: Matrix::new(1.0, 0.0, 0.0, 1.0, 0.0, 0.0),
            ..ImageParams::default()
        },
    };
    let mut list = DisplayList::new();
    list.set_page_group_color_space(GroupColorSpace::DeviceCMYK);
    list.push(image);
    list.push(cmyk_fill(rect(w / 2.0, 0.0, w, h), [1.0, 0.0, 0.0, 0.0], 0));
    list.push(cmyk_fill(
        rect(0.0, 0.0, w, h),
        [0.0, 0.0, 0.0, 0.5],
        SCREEN,
    ));
    list
}

fn pixel(rgba: &[u8], x: u32, y: u32) -> [u8; 3] {
    let i = ((y * W + x) * 4) as usize;
    [rgba[i], rgba[i + 1], rgba[i + 2]]
}

/// The page renderer's pixels, checked to be the CMYK composite.
fn banded(list: &DisplayList, icc: &IccCache) -> Vec<u8> {
    let rgba = render_to_rgba(list, W, H, DPI, Some(icc), false);
    for x in [W / 4, 3 * W / 4] {
        assert_eq!(
            pixel(&rgba, x, H / 2),
            [255; 3],
            "black screened over cyan composites to paper in CMYK (x = {x})"
        );
    }
    rgba
}

fn assert_same(got: &[u8], want: &[u8], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}: size");
    let differ = got.chunks(4).zip(want.chunks(4)).position(|(g, w)| g != w);
    if let Some(i) = differ {
        let (x, y) = (i as u32 % W, i as u32 / W);
        panic!(
            "{what}: pixel ({x}, {y}) is {:?}, the page renderer's {:?}",
            &got[i * 4..i * 4 + 4],
            &want[i * 4..i * 4 + 4]
        );
    }
}

#[test]
fn the_viewport_renderer_composites_in_cmyk() {
    cmyk_path();
    let list = page();
    let icc = IccCache::new();
    let want = banded(&list, &icc);

    assert_same(
        &render_to_rgba_viewport(&list, W, H, DPI, Some(&icc), false),
        &want,
        "render_to_rgba_viewport",
    );

    // The viewer's image cache holds the page's images, not the passes'.
    let prepared = prepare_display_list(&list);
    let cache = ImageCache::build(&list, Some(&icc));
    let region = |cache: Option<&ImageCache>| {
        render_region_prepared(
            &list,
            &prepared,
            0.0,
            0.0,
            W as f64,
            H as f64,
            W,
            H,
            DPI,
            Some(&icc),
            cache,
            false,
        )
    };
    assert_same(&region(None), &want, "render_region_prepared");
    assert_same(
        &region(Some(&cache)),
        &want,
        "render_region_prepared with an image cache",
    );

    let viewport = [0.0, 0.0, W as f64, H as f64];
    let tiled = RegionRender::new(&list, &prepared, viewport, W, H, DPI)
        .icc(&icc)
        .image_cache(&cache);
    assert_same(&tiled.render(), &want, "RegionRender::render");
    assert_same(
        &tiled.render_parallel(),
        &want,
        "RegionRender::render_parallel",
    );
}

#[test]
fn the_viewport_renderer_composites_bands_in_cmyk() {
    cmyk_path();
    let list = page();
    let icc = IccCache::new();
    let want = banded(&list, &icc);

    // Bands much shorter than the page, as the browser viewer asks for
    // them, the last one short.
    let band_h = 48;
    let num_bands = H.div_ceil(band_h);
    let prepared = prepare_display_list(&list);
    let cache = ImageCache::build(&list, Some(&icc));
    let mut rgba = Vec::new();
    for band in 0..num_bands {
        rgba.extend(render_region_single_band(
            &list,
            &prepared,
            0.0,
            0.0,
            W as f64,
            H as f64,
            W,
            H,
            band,
            band_h,
            num_bands,
            DPI,
            Some(&icc),
            Some(&cache),
            false,
        ));
    }
    assert_same(&rgba, &want, "render_region_single_band");
}

#[test]
fn the_unprepared_region_renderer_composites_in_cmyk() {
    cmyk_path();
    let list = page();
    let icc = IccCache::new();
    let want = banded(&list, &icc);
    let rgba = render_region(
        &list,
        0.0,
        0.0,
        W as f64,
        H as f64,
        W,
        H,
        DPI,
        Some(&icc),
        None,
        false,
    );
    assert_same(&rgba, &want, "render_region");
}

/// The PostScript device renders pages through the page renderer with a
/// colour cache of its own, which the path has to make ready itself.
#[cfg(feature = "ps-device")]
#[test]
fn the_postscript_device_composites_in_cmyk() {
    use std::sync::Mutex;
    use stet_core::device::OutputDevice;
    use stet_graphics::device::{PageSink, PageSinkFactory};
    use stet_render::SkiaDevice;

    type Pages = Arc<Mutex<Vec<u8>>>;
    struct Capture(Pages);
    struct CaptureSink(Pages);
    impl PageSink for CaptureSink {
        fn begin_page(&mut self, _width: u32, _height: u32) -> Result<(), String> {
            Ok(())
        }
        fn write_rows(&mut self, rgba_rows: &[u8], _num_rows: u32) -> Result<(), String> {
            self.0.lock().unwrap().extend_from_slice(rgba_rows);
            Ok(())
        }
        fn end_page(&mut self) -> Result<(), String> {
            Ok(())
        }
    }
    impl PageSinkFactory for Capture {
        fn create_sink(&self, _output_path: &str) -> Result<Box<dyn PageSink>, String> {
            Ok(Box::new(CaptureSink(self.0.clone())))
        }
    }

    cmyk_path();
    let want = banded(&page(), &IccCache::new());
    for viewport in [false, true] {
        let pixels: Pages = Arc::default();
        let mut device = SkiaDevice::with_sink_factory(W, H, Box::new(Capture(pixels.clone())));
        device.set_use_viewport_path(viewport);
        device.replay_and_show(page(), "page").unwrap();
        device.finish().unwrap();
        let what = if viewport {
            "SkiaDevice on the viewport path"
        } else {
            "SkiaDevice"
        };
        assert_same(&pixels.lock().unwrap(), &want, what);
    }
}
