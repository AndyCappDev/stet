// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Convert display list images to PDF image XObjects.
//!
//! Preserves native color spaces (DeviceGray, DeviceRGB, DeviceCMYK, ICCBased,
//! Indexed) for PDF fidelity. Imagemasks are stored as 1-bit stencils.
//!
//! An image is converted in two steps. Its samples are far larger than
//! anything else in a document, so [`store_samples`] compresses them as soon
//! as the page is done and nothing keeps them as they were; the rest of the
//! XObject, [`image_xobject`], is made with the page's content stream, at the
//! end of the job.

use std::borrow::Cow;
use std::sync::Arc;

use stet_graphics::color::DeviceColor;
use stet_graphics::device::{ImageColorSpace, ImageParams, TintLookupTable};

use crate::pdf_writer::StreamData;

/// An image's samples as the PDF holds them.
pub struct StoredSamples {
    /// Samples in the color space of the XObject (or 1-bit mask data).
    pub samples: StreamData,
    /// The alpha channel (only if image has transparency from Type 3 masked images).
    pub smask: Option<StreamData>,
}

/// A prepared image XObject ready for inclusion in a PDF.
pub struct ImageXObject {
    pub stored: Arc<StoredSamples>,
    pub width: u32,
    pub height: u32,
    /// PDF color space name or array.
    pub pdf_color_space: PdfColorSpace,
    /// Bits per component (8 for most, 1 for imagemask).
    pub bits_per_component: u32,
    /// True if this is an imagemask (1-bit stencil).
    pub is_imagemask: bool,
    /// Fill color for imagemask. Stored as the full `DeviceColor` so the
    /// writer can emit it as `k` / `g` / `rg` matching the source paint's
    /// color space (preserving `native_cmyk` for overprint correctness on
    /// the round-trip — `r g b rg` would drop the CMYK channels and let
    /// PDF's OPM-1 painters reinterpret the masked region).
    pub mask_color: Option<DeviceColor>,
    /// Optional Separation/DeviceN paint for an imagemask. When `Some`, the
    /// writer emits the mask fill as `/CSn cs + tint scn` instead of the
    /// process-color fallback, preserving the spot identity required for
    /// correct spot-on-process overprint compositing on the round-trip.
    pub mask_spot_color: Option<stet_graphics::device::SpotColor>,
    /// ImageType 4 color key mask ranges.
    pub color_key_mask: Option<Vec<u8>>,
    /// ICC profile data to embed (if ICCBased color space).
    pub icc_profile: Option<IccProfileData>,
}

/// PDF color space representation.
#[derive(Clone, Debug)]
pub enum PdfColorSpace {
    DeviceGray,
    DeviceRGB,
    DeviceCMYK,
    /// ICCBased — needs profile stream reference (set during XObject build).
    ICCBased {
        n: u32,
    },
    /// Indexed — base space + hival + lookup table.
    Indexed {
        base: Box<PdfColorSpace>,
        hival: u32,
        lookup: Vec<u8>,
    },
    /// Separation — name + alt space + tint lookup table (full emission in item 1.3).
    Separation {
        name: Vec<u8>,
        alt: Box<PdfColorSpace>,
        tint_table: Arc<TintLookupTable>,
    },
    /// DeviceN — names + alt space + tint lookup table (full emission in item 1.3).
    DeviceN {
        names: Vec<Vec<u8>>,
        alt: Box<PdfColorSpace>,
        tint_table: Arc<TintLookupTable>,
    },
}

impl PdfColorSpace {
    /// Number of color components in this color space.
    pub fn num_components(&self) -> usize {
        match self {
            PdfColorSpace::DeviceGray => 1,
            PdfColorSpace::DeviceRGB => 3,
            PdfColorSpace::DeviceCMYK => 4,
            PdfColorSpace::ICCBased { n } => *n as usize,
            PdfColorSpace::Indexed { .. } => 1,
            PdfColorSpace::Separation { .. } => 1,
            PdfColorSpace::DeviceN { tint_table, .. } => tint_table.num_inputs as usize,
        }
    }
}

/// ICC profile data for embedding.
#[derive(Clone)]
pub struct IccProfileData {
    pub data: Arc<Vec<u8>>,
    pub n: u32,
}

/// The samples of a display list image as its XObject stores them.
/// `sample_data` is in the color space of `params`.
pub fn store_samples(sample_data: &[u8], params: &ImageParams) -> StoredSamples {
    let npixels = params.width as usize * params.height as usize;
    let sample = |i: usize| f64::from(sample_data.get(i).copied().unwrap_or(0)) / 255.0;
    let mut alpha: Option<Vec<u8>> = None;

    let samples: Cow<[u8]> = match &params.color_space {
        // The XObject's Decode is [1 0]: a 1 bit paints. Where a 0 bit does
        // (polarity false), the bits are inverted.
        ImageColorSpace::Mask {
            polarity: false, ..
        } => sample_data.iter().map(|b| !b).collect(),
        ImageColorSpace::PreconvertedRGBA => {
            let pixels = sample_data.as_chunks::<4>().0;
            if pixels.iter().any(|px| px[3] != 255) {
                alpha = Some(pixels.iter().map(|px| px[3]).collect());
            }
            pixels.iter().flat_map(|px| [px[0], px[1], px[2]]).collect()
        }
        // CIE-based spaces: convert through CIE pipeline to sRGB
        ImageColorSpace::CIEBasedABC { params } => rgb_samples(npixels, |i| {
            DeviceColor::from_cie_abc(sample(i * 3), sample(i * 3 + 1), sample(i * 3 + 2), params)
        }),
        ImageColorSpace::CIEBasedA { params } => {
            rgb_samples(npixels, |i| DeviceColor::from_cie_a(sample(i), params))
        }
        ImageColorSpace::Lab { range, .. } => rgb_samples(npixels, |i| {
            let l = sample(i * 3) * 100.0;
            let a = sample(i * 3 + 1) * (range[1] - range[0]) + range[0];
            let b = sample(i * 3 + 2) * (range[3] - range[2]) + range[2];
            DeviceColor::from_lab(l, a, b, range)
        }),
        // Every other space is written as it is.
        _ => Cow::Borrowed(sample_data),
    };

    StoredSamples {
        samples: StreamData::new(&samples, true),
        smask: alpha.map(|alpha| StreamData::new(&alpha, true)),
    }
}

/// 8-bit RGB samples of `npixels` pixels, each the colour `color` gives.
fn rgb_samples(npixels: usize, color: impl Fn(usize) -> DeviceColor) -> Cow<'static, [u8]> {
    let byte = |v: f64| (v * 255.0).round().clamp(0.0, 255.0) as u8;
    let mut rgb = Vec::with_capacity(npixels * 3);
    for i in 0..npixels {
        let c = color(i);
        rgb.extend([byte(c.r), byte(c.g), byte(c.b)]);
    }
    Cow::Owned(rgb)
}

/// The XObject of a display list image whose samples [`store_samples`]
/// stored.
pub fn image_xobject(stored: Arc<StoredSamples>, params: &ImageParams) -> ImageXObject {
    let (pdf_color_space, icc_profile) = pdf_color_space(&params.color_space);
    let mut xobj = ImageXObject {
        stored,
        width: params.width,
        height: params.height,
        pdf_color_space,
        bits_per_component: 8,
        is_imagemask: false,
        mask_color: None,
        mask_spot_color: None,
        color_key_mask: params.mask_color.clone(),
        icc_profile,
    };
    match &params.color_space {
        ImageColorSpace::Mask {
            color, spot_color, ..
        } => {
            xobj.bits_per_component = 1;
            xobj.is_imagemask = true;
            xobj.mask_color = Some(color.clone());
            xobj.mask_spot_color = spot_color.clone();
            xobj.color_key_mask = None;
        }
        ImageColorSpace::PreconvertedRGBA => xobj.color_key_mask = None,
        _ => {}
    }
    xobj
}

/// The color space of the samples [`store_samples`] stores for an image in
/// `cs`, and the ICC profile it needs.
fn pdf_color_space(cs: &ImageColorSpace) -> (PdfColorSpace, Option<IccProfileData>) {
    let space = match cs {
        ImageColorSpace::DeviceRGB
        | ImageColorSpace::CIEBasedABC { .. }
        | ImageColorSpace::CIEBasedA { .. }
        | ImageColorSpace::Lab { .. }
        | ImageColorSpace::PreconvertedRGBA => PdfColorSpace::DeviceRGB,
        ImageColorSpace::DeviceCMYK => PdfColorSpace::DeviceCMYK,
        ImageColorSpace::ICCBased {
            n, profile_data, ..
        } => {
            let profile = IccProfileData {
                data: profile_data.clone(),
                n: *n,
            };
            return (PdfColorSpace::ICCBased { n: *n }, Some(profile));
        }
        ImageColorSpace::Indexed {
            base,
            hival,
            lookup,
        } => {
            let (base, icc_profile) = pdf_color_space(base);
            let space = PdfColorSpace::Indexed {
                base: Box::new(base),
                hival: *hival,
                lookup: lookup.clone(),
            };
            return (space, icc_profile);
        }
        ImageColorSpace::Separation {
            name,
            alt_space,
            tint_table,
        } => PdfColorSpace::Separation {
            name: name.clone(),
            alt: Box::new(image_cs_to_pdf_cs(alt_space)),
            tint_table: tint_table.clone(),
        },
        ImageColorSpace::DeviceN {
            names,
            alt_space,
            tint_table,
        } => PdfColorSpace::DeviceN {
            names: names.clone(),
            alt: Box::new(image_cs_to_pdf_cs(alt_space)),
            tint_table: tint_table.clone(),
        },
        _ => PdfColorSpace::DeviceGray,
    };
    (space, None)
}

/// Map an ImageColorSpace to the corresponding PdfColorSpace (for alt-space usage).
fn image_cs_to_pdf_cs(cs: &ImageColorSpace) -> PdfColorSpace {
    match cs {
        ImageColorSpace::DeviceGray => PdfColorSpace::DeviceGray,
        ImageColorSpace::DeviceRGB => PdfColorSpace::DeviceRGB,
        ImageColorSpace::DeviceCMYK => PdfColorSpace::DeviceCMYK,
        _ => PdfColorSpace::DeviceRGB, // fallback
    }
}
