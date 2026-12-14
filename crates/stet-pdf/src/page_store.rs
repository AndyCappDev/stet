// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A finished page, kept until the end of the job.
//!
//! Content streams are built when every page is done: a font's widths must
//! cover the text of all of them. So each page's display list is kept, and
//! [`StoredPage`] keeps it small. It compresses the images as the page
//! arrives, and leaves out the glyph outlines the content stream would.

use std::collections::HashMap;
use std::sync::Arc;

use stet_graphics::device::{ImageColorSpace, ImageParams};
use stet_graphics::display_list::{DisplayElement, DisplayList};

use crate::content_stream::has_text;
use crate::image_ops::{StoredSamples, store_samples};

/// A page's display list without its images' samples.
pub struct StoredPage {
    list: DisplayList,
    images: PageImages,
}

impl StoredPage {
    pub fn new(mut list: DisplayList) -> Self {
        let mut images = PageImages(Vec::new());
        store(&mut list, &mut images, &mut HashMap::new());
        Self { list, images }
    }

    pub fn list(&self) -> &DisplayList {
        &self.list
    }

    pub fn images(&self) -> &PageImages {
        &self.images
    }
}

/// The samples of a page's images. An `Image` element of a [`StoredPage`]
/// has, in place of its samples, its number here.
pub struct PageImages(Vec<Arc<StoredSamples>>);

impl PageImages {
    /// The samples of the image whose element holds `sample_data`, or `None`
    /// if it has none: it is left out, as the `image` operator would have
    /// stopped on it.
    pub fn get(&self, sample_data: &[u8]) -> Option<Arc<StoredSamples>> {
        let number = usize::from_le_bytes(sample_data.try_into().ok()?);
        self.0.get(number).cloned()
    }

    fn add(&mut self, samples: StoredSamples) -> Arc<Vec<u8>> {
        let number = self.0.len();
        self.0.push(Arc::new(samples));
        Arc::new(number.to_le_bytes().to_vec())
    }
}

/// What an image's stored samples are made from. Two elements that agree on
/// it, as the uses of one pattern do, share them.
///
/// The addresses are of data the page holds when [`store`] starts on it, so
/// no two are the same, and one whose data is freed on the way is not met
/// again.
#[derive(PartialEq, Eq, Hash)]
struct Source {
    data: *const Vec<u8>,
    width: u32,
    height: u32,
    components: u32,
    conversion: Conversion,
}

/// How [`store_samples`] converts an image's samples.
#[derive(PartialEq, Eq, Hash)]
enum Conversion {
    None,
    Invert,
    SplitAlpha,
    /// Through the CIE color space whose parameters are at this address.
    Cie(*const ()),
    /// From Lab with this range.
    Lab([u64; 4]),
}

impl Source {
    fn new(sample_data: &Arc<Vec<u8>>, params: &ImageParams) -> Self {
        let data = match &params.jpeg {
            Some(jpeg) if sample_data.is_empty() => jpeg,
            _ => sample_data,
        };
        Self {
            data: Arc::as_ptr(data),
            width: params.width,
            height: params.height,
            components: params.color_space.num_components(),
            conversion: match &params.color_space {
                ImageColorSpace::Mask {
                    polarity: false, ..
                } => Conversion::Invert,
                ImageColorSpace::PreconvertedRGBA => Conversion::SplitAlpha,
                ImageColorSpace::CIEBasedABC { params } => {
                    Conversion::Cie(Arc::as_ptr(params).cast())
                }
                ImageColorSpace::CIEBasedA { params } => {
                    Conversion::Cie(Arc::as_ptr(params).cast())
                }
                ImageColorSpace::Lab { range, .. } => Conversion::Lab(range.map(f64::to_bits)),
                _ => Conversion::None,
            },
        }
    }
}

/// Store the images of one content stream's display list, a page's or a
/// tile's, and drop the outlines of glyphs it writes as text.
fn store(
    list: &mut DisplayList,
    images: &mut PageImages,
    seen: &mut HashMap<Source, Arc<Vec<u8>>>,
) {
    let outlines = !has_text(list);
    store_nested(list, outlines, images, seen);
}

/// [`store`] for a list that is part of a stream that keeps its glyphs'
/// `outlines`, or does not.
fn store_nested(
    list: &mut DisplayList,
    outlines: bool,
    images: &mut PageImages,
    seen: &mut HashMap<Source, Arc<Vec<u8>>>,
) {
    list.retain_mut(|element| {
        match element {
            DisplayElement::Fill { params, .. } if params.is_text_glyph && !outlines => {
                return false;
            }
            DisplayElement::Stroke { params, .. } if params.is_text_glyph && !outlines => {
                return false;
            }
            DisplayElement::Group { elements, .. } | DisplayElement::OcgGroup { elements, .. } => {
                store_nested(elements, outlines, images, seen);
            }
            DisplayElement::SoftMasked { mask, content, .. } => {
                store_nested(mask, outlines, images, seen);
                store_nested(content, outlines, images, seen);
            }
            DisplayElement::PatternFill { params } => store(&mut params.tile, images, seen),
            DisplayElement::Image {
                sample_data,
                params,
            } => {
                *sample_data = seen
                    .entry(Source::new(sample_data, params))
                    .or_insert_with(|| match params.samples(sample_data) {
                        Some(samples) => images.add(store_samples(&samples, params)),
                        None => Arc::default(),
                    })
                    .clone();
                params.jpeg = None;
            }
            _ => {}
        }
        true
    });
    list.shrink_to_fit();
}

#[cfg(test)]
mod tests {
    use super::*;
    use stet_fonts::geometry::{Matrix, PsPath};
    use stet_graphics::color::{DeviceColor, FillRule};
    use stet_graphics::device::{FillParams, PatternFillParams, TextParams};

    fn image(samples: &Arc<Vec<u8>>, color_space: ImageColorSpace) -> DisplayElement {
        DisplayElement::Image {
            sample_data: samples.clone(),
            params: ImageParams {
                width: 4,
                height: 1,
                color_space,
                ..Default::default()
            },
        }
    }

    fn mask(polarity: bool) -> ImageColorSpace {
        ImageColorSpace::Mask {
            color: DeviceColor::from_gray(0.0),
            polarity,
            spot_color: None,
        }
    }

    fn glyph_outline() -> DisplayElement {
        DisplayElement::Fill {
            path: PsPath::new(),
            params: FillParams {
                is_text_glyph: true,
                ..Default::default()
            },
        }
    }

    fn text() -> DisplayElement {
        DisplayElement::Text {
            params: Box::new(TextParams::default()),
        }
    }

    fn list(elements: impl IntoIterator<Item = DisplayElement>) -> DisplayList {
        let mut list = DisplayList::new();
        elements.into_iter().for_each(|e| list.push(e));
        list
    }

    fn pattern(tile: DisplayList) -> DisplayElement {
        DisplayElement::PatternFill {
            params: Box::new(PatternFillParams {
                path: PsPath::new(),
                fill_rule: FillRule::NonZeroWinding,
                tile,
                pattern_matrix: Matrix::identity(),
                bbox: [0.0, 0.0, 10.0, 10.0],
                xstep: 10.0,
                ystep: 10.0,
                paint_type: 1,
                tiling_type: 1,
                underlying_color: None,
                pattern_id: 1,
                device_space_tile: false,
                flip_tile_y: false,
                stroke_params: None,
                overprint_mode: 0,
            }),
        }
    }

    /// Every page's samples were kept until the end of the job, so a long
    /// scanned document needed all its pages in memory, uncompressed.
    #[test]
    fn an_images_samples_are_not_kept() {
        let samples = Arc::new(vec![7u8; 4]);
        let held = Arc::downgrade(&samples);
        let elements = [
            image(&samples, ImageColorSpace::DeviceGray),
            pattern(list([image(&samples, ImageColorSpace::DeviceGray)])),
        ];
        drop(samples);
        let page = StoredPage::new(list(elements));
        assert!(held.upgrade().is_none());

        let DisplayElement::Image { sample_data, .. } = &page.list().elements()[0] else {
            panic!("the image is still an image");
        };
        assert!(page.images().get(sample_data).is_some());
    }

    /// One image drawn more than once, as a pattern's is by each use of it,
    /// is compressed once; the same samples inverted are others.
    #[test]
    fn uses_of_an_image_share_its_samples() {
        let samples = Arc::new(vec![7u8; 4]);
        let page = StoredPage::new(list([
            image(&samples, mask(true)),
            pattern(list([image(&samples, mask(true))])),
            image(&samples, mask(false)),
            image(&Arc::new(vec![7u8; 4]), mask(true)),
        ]));
        assert_eq!(page.images().0.len(), 3);
    }

    /// An image kept as JPEG data that does not decode is left out of the
    /// PDF, not drawn with another image's samples.
    #[test]
    fn an_image_that_does_not_decode_has_no_samples() {
        let mut broken = image(&Arc::default(), ImageColorSpace::DeviceGray);
        if let DisplayElement::Image { params, .. } = &mut broken {
            params.jpeg = Some(Arc::new(b"not a JPEG".to_vec()));
        }
        let good = image(&Arc::new(vec![7u8; 4]), ImageColorSpace::DeviceGray);
        let page = StoredPage::new(list([broken, good]));
        let found: Vec<bool> = page
            .list()
            .elements()
            .iter()
            .map(|e| match e {
                DisplayElement::Image { sample_data, .. } => {
                    page.images().get(sample_data).is_some()
                }
                _ => panic!("only images"),
            })
            .collect();
        assert_eq!(found, [false, true]);
    }

    /// A stream that has text writes its glyphs as text. A pattern's tile is
    /// a stream of its own.
    #[test]
    fn glyph_outlines_are_kept_only_where_they_are_drawn() {
        let page = StoredPage::new(list([
            text(),
            glyph_outline(),
            pattern(list([glyph_outline()])),
        ]));
        let [
            DisplayElement::Text { .. },
            DisplayElement::PatternFill { params },
        ] = page.list().elements()
        else {
            panic!("the page's outline is dropped");
        };
        assert_eq!(params.tile.len(), 1);

        let page = StoredPage::new(list([glyph_outline(), pattern(list([text()]))]));
        assert_eq!(page.list().len(), 2);
    }
}
