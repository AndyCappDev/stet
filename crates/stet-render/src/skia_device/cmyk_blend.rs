// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Compositing a DeviceCMYK page group in CMYK.
//!
//! A page whose transparency group is DeviceCMYK composites in CMYK (ISO
//! 32000-1 §11.3.4, §11.6.7). Normal compositing, opacity, groups, soft
//! masks and every separable blend mode work per channel, and in a
//! subtractive space the blend functions see each component's complement
//! (§11.3.5). So the renderer composites CMYK exactly as it composites RGB
//! if the channels it is given are complements of the inks: the page is
//! drawn twice, once with every paint coloured `(1−C, 1−M, 1−Y)` and once
//! with `(1−K, 1−K, 1−K)`, and the two results are merged per pixel into
//! ink, which is shown through the CMYK profile as a DeviceCMYK image is.
//!
//! Under the non-separable modes the K pass paints only grays over grays,
//! on which the renderer's Hue, Saturation and Color stages keep the
//! backdrop's gray and Luminosity takes the source's: the K rules of
//! §11.3.5.3. So both passes use each element's own blend mode.
//!
//! A soft mask's content keeps its real colours: its luminosity depends on
//! colour, not on channels.

use super::*;
use stet_graphics::device::{CMYK_ALL, CMYK_C, CMYK_K, CMYK_M, CMYK_Y};
use stet_graphics::device::{ColorStop, PatternFillParams};
use stet_graphics::display_list::{GroupColorSpace, GroupParams};

const CMYK_CMY: u8 = CMYK_C | CMYK_M | CMYK_Y;

/// Whether a page composites through the two CMYK passes: its page group
/// is DeviceCMYK and something on it is transparent. A page with nothing
/// transparent composites nothing, and Ghostscript ignores its page group.
pub(super) fn takes_cmyk_path(list: &DisplayList) -> bool {
    std::env::var_os("STET_CMYK_BLEND").is_some()
        && list.page_group_color_space() == GroupColorSpace::DeviceCMYK
        && has_transparency(list)
}

fn has_transparency(list: &DisplayList) -> bool {
    list.elements().iter().any(|e| match e {
        DisplayElement::Fill { params, .. } => params.alpha < 1.0 || params.blend_mode != 0,
        DisplayElement::Stroke { params, .. } => params.alpha < 1.0 || params.blend_mode != 0,
        DisplayElement::Image { params, .. } => params.alpha < 1.0 || params.blend_mode != 0,
        DisplayElement::AxialShading { params } => params.alpha < 1.0 || params.blend_mode != 0,
        DisplayElement::RadialShading { params } => params.alpha < 1.0 || params.blend_mode != 0,
        DisplayElement::MeshShading { params } => params.alpha < 1.0 || params.blend_mode != 0,
        DisplayElement::PatchShading { params } => params.alpha < 1.0 || params.blend_mode != 0,
        DisplayElement::Group { .. } | DisplayElement::SoftMasked { .. } => true,
        DisplayElement::OcgGroup { elements, .. } => has_transparency(elements),
        DisplayElement::PatternFill { params } => has_transparency(&params.tile),
        _ => false,
    })
}

/// The two complement passes of a page.
pub(super) struct Planes {
    /// Every paint coloured `(1−C, 1−M, 1−Y)`.
    pub cmy: DisplayList,
    /// Every paint coloured `(1−K, 1−K, 1−K)`.
    pub k: DisplayList,
}

/// Split a page into its two passes, or `None` when something on it can't
/// be represented, which leaves the whole page on the RGB path.
pub(super) fn split(list: &DisplayList, icc: &IccCache) -> Option<Planes> {
    let mut s = Splitter {
        icc,
        reverse: HashMap::new(),
    };
    let (cmy, k) = s.list(list)?;
    Some(Planes { cmy, k })
}

struct Splitter<'a> {
    icc: &'a IccCache,
    /// sRGB → CMYK, memoised per 8-bit colour for images.
    reverse: HashMap<[u8; 3], [u8; 4]>,
}

/// A paint's colour in each pass.
fn pass_colors(cmyk: [f64; 4]) -> (DeviceColor, DeviceColor) {
    let [c, m, y, k] = cmyk.map(|v| v.clamp(0.0, 1.0));
    (
        DeviceColor::from_rgb(1.0 - c, 1.0 - m, 1.0 - y),
        DeviceColor::from_rgb(1.0 - k, 1.0 - k, 1.0 - k),
    )
}

fn is_gray(c: &DeviceColor) -> bool {
    c.native_cmyk.is_none() && c.r == c.g && c.g == c.b
}

impl Splitter<'_> {
    /// A paint's ink in the blending space, as Ghostscript converts it:
    /// CMYK paints keep their ink, DeviceGray goes to K alone, and other
    /// colours convert through the profile.
    fn cmyk_of(&self, c: &DeviceColor) -> Option<[f64; 4]> {
        if let Some((c, m, y, k)) = c.native_cmyk {
            return Some([c, m, y, k]);
        }
        if is_gray(c) {
            return Some([0.0, 0.0, 0.0, 1.0 - c.r]);
        }
        self.icc.convert_rgb_to_cmyk_readonly(c.r, c.g, c.b)
    }

    fn colors(&self, c: &DeviceColor) -> Option<(DeviceColor, DeviceColor)> {
        Some(pass_colors(self.cmyk_of(c)?))
    }

    fn list(&mut self, list: &DisplayList) -> Option<(DisplayList, DisplayList)> {
        let mut cmy = DisplayList::new();
        let mut k = DisplayList::new();
        for e in list.elements() {
            let Some((a, b)) = self.element(e) else {
                if std::env::var_os("STET_CMYK_BLEND_WHY").is_some() {
                    eprintln!("cmyk_blend: falls back at {}", describe(e));
                }
                return None;
            };
            if let Some(a) = a {
                cmy.push(a);
            }
            if let Some(b) = b {
                k.push(b);
            }
        }
        Some((cmy, k))
    }

    fn element(
        &mut self,
        e: &DisplayElement,
    ) -> Option<(Option<DisplayElement>, Option<DisplayElement>)> {
        use DisplayElement as E;
        let both = |e: E| Some((Some(e.clone()), Some(e)));
        match e {
            E::Clip { .. } | E::InitClip | E::ErasePage | E::Text { .. } | E::TextRun { .. } => {
                both(e.clone())
            }
            E::Fill { path, params } => {
                if params.transfer.has_functions() {
                    return None;
                }
                let (in_cmy, in_k) = overprint_passes(
                    params.overprint,
                    params.blend_mode,
                    params.painted_channels,
                    params.is_device_cmyk,
                    params.overprint_mode,
                    &params.color,
                )?;
                let (cc, kc) = self.colors(&params.color)?;
                let mk = |color: DeviceColor| E::Fill {
                    path: path.clone(),
                    params: FillParams {
                        color,
                        overprint: false,
                        painted_channels: 0,
                        is_device_cmyk: false,
                        spot_color: None,
                        icc_color: None,
                        ..params.clone()
                    },
                };
                Some((in_cmy.then(|| mk(cc)), in_k.then(|| mk(kc))))
            }
            E::Stroke { path, params } => {
                if params.transfer.has_functions() {
                    return None;
                }
                let (in_cmy, in_k) = overprint_passes(
                    params.overprint,
                    params.blend_mode,
                    params.painted_channels,
                    params.is_device_cmyk,
                    params.overprint_mode,
                    &params.color,
                )?;
                let (cc, kc) = self.colors(&params.color)?;
                let mk = |color: DeviceColor| E::Stroke {
                    path: path.clone(),
                    params: StrokeParams {
                        color,
                        overprint: false,
                        painted_channels: 0,
                        is_device_cmyk: false,
                        spot_color: None,
                        icc_color: None,
                        ..params.clone()
                    },
                };
                Some((in_cmy.then(|| mk(cc)), in_k.then(|| mk(kc))))
            }
            E::Image {
                sample_data,
                params,
            } => self.image(sample_data, params),
            E::AxialShading { params } => {
                if params.overprint || params.transfer.has_functions() {
                    return None;
                }
                let (a, b) = self.stops(&params.color_stops)?;
                let mk = |stops| E::AxialShading {
                    params: AxialShadingParams {
                        color_stops: stops,
                        color_space: ShadingColorSpace::DeviceRGB,
                        spot_tint_blend: false,
                        ..params.clone()
                    },
                };
                Some((Some(mk(a)), Some(mk(b))))
            }
            E::RadialShading { params } => {
                if params.overprint || params.transfer.has_functions() {
                    return None;
                }
                let (a, b) = self.stops(&params.color_stops)?;
                let mk = |stops| E::RadialShading {
                    params: RadialShadingParams {
                        color_stops: stops,
                        color_space: ShadingColorSpace::DeviceRGB,
                        spot_tint_blend: false,
                        ..params.clone()
                    },
                };
                Some((Some(mk(a)), Some(mk(b))))
            }
            E::MeshShading { params } => {
                if params.overprint || params.transfer.has_functions() {
                    return None;
                }
                let mut a = params.clone();
                let mut b = params.clone();
                a.color_space = ShadingColorSpace::DeviceRGB;
                b.color_space = ShadingColorSpace::DeviceRGB;
                for (i, t) in params.triangles.iter().enumerate() {
                    for (j, v) in [&t.v0, &t.v1, &t.v2].into_iter().enumerate() {
                        let (cc, kc) = self.colors(&v.color)?;
                        let at = |p: &mut MeshShadingParams, c: DeviceColor| {
                            let t = &mut p.triangles[i];
                            let v = match j {
                                0 => &mut t.v0,
                                1 => &mut t.v1,
                                _ => &mut t.v2,
                            };
                            v.color = c;
                        };
                        at(&mut a, cc);
                        at(&mut b, kc);
                    }
                }
                if let Some(lut) = &params.color_lut {
                    let (la, lb) = self.lut(lut)?;
                    a.color_lut = Some(la);
                    b.color_lut = Some(lb);
                }
                Some((
                    Some(E::MeshShading { params: a }),
                    Some(E::MeshShading { params: b }),
                ))
            }
            E::PatchShading { params } => {
                if params.overprint || params.transfer.has_functions() {
                    return None;
                }
                let mut a = params.clone();
                let mut b = params.clone();
                a.color_space = ShadingColorSpace::DeviceRGB;
                b.color_space = ShadingColorSpace::DeviceRGB;
                for (i, p) in params.patches.iter().enumerate() {
                    for (j, c) in p.colors.iter().enumerate() {
                        let (cc, kc) = self.colors(c)?;
                        a.patches[i].colors[j] = cc;
                        b.patches[i].colors[j] = kc;
                    }
                }
                if let Some(lut) = &params.color_lut {
                    let (la, lb) = self.lut(lut)?;
                    a.color_lut = Some(la);
                    b.color_lut = Some(lb);
                }
                Some((
                    Some(E::PatchShading { params: a }),
                    Some(E::PatchShading { params: b }),
                ))
            }
            E::PatternFill { params } => {
                let (ta, tb) = self.list(&params.tile)?;
                let under = match &params.underlying_color {
                    Some(c) => {
                        let (a, b) = self.colors(c)?;
                        (Some(a), Some(b))
                    }
                    None => (None, None),
                };
                let mk = |tile: DisplayList, under: Option<DeviceColor>| E::PatternFill {
                    params: Box::new(PatternFillParams {
                        tile,
                        underlying_color: under,
                        ..(**params).clone()
                    }),
                };
                Some((Some(mk(ta, under.0)), Some(mk(tb, under.1))))
            }
            E::Group { elements, params } => {
                let (a, b) = self.list(elements)?;
                let p = GroupParams {
                    color_space: GroupColorSpace::Inherited,
                    ..params.clone()
                };
                Some((
                    Some(E::Group {
                        elements: a,
                        params: p.clone(),
                    }),
                    Some(E::Group {
                        elements: b,
                        params: p,
                    }),
                ))
            }
            E::OcgGroup {
                elements,
                visibility,
            } => {
                let (a, b) = self.list(elements)?;
                Some((
                    Some(E::OcgGroup {
                        elements: a,
                        visibility: visibility.clone(),
                    }),
                    Some(E::OcgGroup {
                        elements: b,
                        visibility: visibility.clone(),
                    }),
                ))
            }
            E::SoftMasked {
                mask,
                content,
                params,
                mask_cache,
            } => {
                let (a, b) = self.list(content)?;
                let mk = |content| E::SoftMasked {
                    mask: mask.clone(),
                    content,
                    params: params.clone(),
                    mask_cache: Arc::clone(mask_cache),
                };
                Some((Some(mk(a)), Some(mk(b))))
            }
            _ => None,
        }
    }

    #[expect(clippy::type_complexity)]
    fn stops(&self, stops: &Arc<[ColorStop]>) -> Option<(Arc<[ColorStop]>, Arc<[ColorStop]>)> {
        let mut a = Vec::with_capacity(stops.len());
        let mut b = Vec::with_capacity(stops.len());
        for s in stops.iter() {
            let (cc, kc) = self.colors(&s.color)?;
            a.push(ColorStop {
                color: cc,
                ..s.clone()
            });
            b.push(ColorStop {
                color: kc,
                ..s.clone()
            });
        }
        Some((a.into(), b.into()))
    }

    #[expect(clippy::type_complexity)]
    fn lut(&self, lut: &[DeviceColor]) -> Option<(Arc<Vec<DeviceColor>>, Arc<Vec<DeviceColor>>)> {
        let mut a = Vec::with_capacity(lut.len());
        let mut b = Vec::with_capacity(lut.len());
        for c in lut {
            let (cc, kc) = self.colors(c)?;
            a.push(cc);
            b.push(kc);
        }
        Some((Arc::new(a), Arc::new(b)))
    }

    fn image(
        &mut self,
        sample_data: &Arc<Vec<u8>>,
        params: &ImageParams,
    ) -> Option<(Option<DisplayElement>, Option<DisplayElement>)> {
        use DisplayElement as E;
        if params.transfer.has_functions() {
            return None;
        }
        // An image mask paints one colour.
        if let ImageColorSpace::Mask {
            color, polarity, ..
        } = &params.color_space
        {
            let (in_cmy, in_k) = overprint_passes(
                params.overprint,
                params.blend_mode,
                params.painted_channels,
                false,
                params.overprint_mode,
                color,
            )?;
            let (cc, kc) = self.colors(color)?;
            let mk = |color: DeviceColor| E::Image {
                sample_data: Arc::clone(sample_data),
                params: ImageParams {
                    color_space: ImageColorSpace::Mask {
                        color,
                        polarity: *polarity,
                        spot_color: None,
                    },
                    overprint: false,
                    painted_channels: 0,
                    ..params.clone()
                },
            };
            return Some((in_cmy.then(|| mk(cc)), in_k.then(|| mk(kc))));
        }
        if params.overprint || params.bits_per_component != 8 {
            return None;
        }
        let samples = params.samples(sample_data)?;
        let w = params.width as usize;
        let h = params.height as usize;
        let n = w.checked_mul(h)?;
        // Shown colour and the colour key's coverage, as the RGB path has them.
        let shown = image_samples_to_rgba(sample_data, params, Some(self.icc));
        if shown.len() < n * 4 {
            return None;
        }
        let gray = matches!(params.color_space, ImageColorSpace::DeviceGray);
        let mut a = vec![0u8; n * 4];
        let mut b = vec![0u8; n * 4];
        for row in 0..h {
            for col in 0..w {
                let i = row * w + col;
                let alpha = shown[i * 4 + 3];
                if alpha == 0 {
                    continue;
                }
                let ink: [u8; 4] = if gray {
                    [0, 0, 0, 255 - samples.get(i).copied()?]
                } else if let Some((c, m, y, k)) =
                    sample_pixel_cmyk(&samples, &params.color_space, w, row, col)
                {
                    [c, m, y, k].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
                } else {
                    // Premultiplied, but opaque wherever it shows.
                    let rgb = [shown[i * 4], shown[i * 4 + 1], shown[i * 4 + 2]];
                    match self.reverse.get(&rgb) {
                        Some(v) => *v,
                        None => {
                            let cmyk = self.icc.convert_rgb_to_cmyk_readonly(
                                rgb[0] as f64 / 255.0,
                                rgb[1] as f64 / 255.0,
                                rgb[2] as f64 / 255.0,
                            )?;
                            let v = cmyk.map(|v| (v * 255.0).round() as u8);
                            self.reverse.insert(rgb, v);
                            v
                        }
                    }
                };
                a[i * 4] = 255 - ink[0];
                a[i * 4 + 1] = 255 - ink[1];
                a[i * 4 + 2] = 255 - ink[2];
                a[i * 4 + 3] = 255;
                b[i * 4] = 255 - ink[3];
                b[i * 4 + 1] = 255 - ink[3];
                b[i * 4 + 2] = 255 - ink[3];
                b[i * 4 + 3] = 255;
            }
        }
        let mk = |data: Vec<u8>| E::Image {
            sample_data: Arc::new(data),
            params: ImageParams {
                color_space: ImageColorSpace::PreconvertedRGBA,
                bits_per_component: 8,
                mask_color: None,
                overprint: false,
                painted_channels: 0,
                jpeg: None,
                ..params.clone()
            },
        };
        Some((Some(mk(a)), Some(mk(b))))
    }
}

/// Which passes an overprinting paint is drawn in, from the plates it
/// paints: `None` when its painted set splits C, M and Y, which two passes
/// can't represent.
fn overprint_passes(
    overprint: bool,
    blend_mode: u8,
    painted_channels: u8,
    is_device_cmyk: bool,
    overprint_mode: i32,
    color: &DeviceColor,
) -> Option<(bool, bool)> {
    // Overprint is simulated only under Normal, as on the RGB path.
    if !overprint || blend_mode != 0 {
        return Some((true, true));
    }
    let set = if is_device_cmyk {
        let named = if painted_channels != 0 {
            painted_channels
        } else {
            CMYK_ALL
        };
        if overprint_mode == 1 {
            // A zero component leaves its plate alone (§11.7.4.5).
            let (c, m, y, k) = color.native_cmyk.unwrap_or((0.0, 0.0, 0.0, 0.0));
            named
                & [(c, CMYK_C), (m, CMYK_M), (y, CMYK_Y), (k, CMYK_K)]
                    .iter()
                    .filter(|(v, _)| *v > 0.0)
                    .fold(0, |s, (_, bit)| s | bit)
        } else {
            named
        }
    } else if painted_channels != 0 {
        painted_channels
    } else if color.native_cmyk.is_some() && color.process_cmyk.is_some() {
        // A spot colour: simulated on the RGB path only.
        return None;
    } else if is_gray(color) {
        CMYK_K
    } else {
        CMYK_ALL
    };
    let cmy = set & CMYK_CMY;
    if cmy != 0 && cmy != CMYK_CMY {
        return None;
    }
    Some((cmy != 0, set & CMYK_K != 0))
}

/// Merge the two passes' premultiplied pixels into `out` (RGBA, as
/// [`finish_page_pixels`] leaves it). Each pass composited its
/// complements over nothing, so where it has `(P, a)` the ink is `a − P`:
/// the complement composited over the paper's zero ink.
pub(super) fn merge(
    cmy: &[u8],
    k: &[u8],
    out: &mut [u8],
    icc: Option<&IccCache>,
    page_background: PageBackground,
) {
    let n = out.len() / 4;
    let transparent = page_background.is_transparent();
    let mut ink = vec![0u8; n * 4];
    let mut alpha = vec![255u8; if transparent { n } else { 0 }];
    for i in 0..n {
        let p = &cmy[i * 4..i * 4 + 4];
        let q = &k[i * 4..i * 4 + 4];
        let mut v = [
            p[3].saturating_sub(p[0]),
            p[3].saturating_sub(p[1]),
            p[3].saturating_sub(p[2]),
            q[3].saturating_sub(q[0]),
        ];
        if transparent {
            // No paper: show the ink at the coverage of either pass.
            let a = p[3].max(q[3]);
            alpha[i] = a;
            if a > 0 && a < 255 {
                v = v.map(|x| ((x as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8);
            }
        }
        ink[i * 4..i * 4 + 4].copy_from_slice(&v);
    }
    let rgb = icc.and_then(|c| {
        let hash = c.default_cmyk_hash()?;
        c.convert_image_8bit_with_intent(
            hash,
            &ink,
            n,
            stet_graphics::icc::IccRenderingIntent::RelativeColorimetric,
        )
    });
    for i in 0..n {
        let (r, g, b) = match &rgb {
            Some(rgb) => (rgb[i * 3], rgb[i * 3 + 1], rgb[i * 3 + 2]),
            None => {
                let f = |x: u8| x as f64 / 255.0;
                let (r, g, b) = cmyk_to_rgb_plrm(
                    f(ink[i * 4]),
                    f(ink[i * 4 + 1]),
                    f(ink[i * 4 + 2]),
                    f(ink[i * 4 + 3]),
                );
                let u = |x: f64| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
                (u(r), u(g), u(b))
            }
        };
        let a = if transparent { alpha[i] } else { 255 };
        out[i * 4..i * 4 + 4].copy_from_slice(&[r, g, b, a]);
    }
}

/// What an element is, for the fallback note.
fn describe(e: &DisplayElement) -> String {
    use DisplayElement as E;
    match e {
        E::Fill { params: p, .. } => format!(
            "Fill op={} opm={} painted={:#x} cmyk={} color={:?} tr={}",
            p.overprint,
            p.overprint_mode,
            p.painted_channels,
            p.is_device_cmyk,
            (p.color.native_cmyk, p.color.process_cmyk),
            p.transfer.has_functions()
        ),
        E::Stroke { params: p, .. } => format!(
            "Stroke op={} opm={} painted={:#x} cmyk={} color={:?}",
            p.overprint,
            p.overprint_mode,
            p.painted_channels,
            p.is_device_cmyk,
            (p.color.native_cmyk, p.color.process_cmyk)
        ),
        E::Image { params: p, .. } => format!(
            "Image op={} bpc={} cs={:?}",
            p.overprint,
            p.bits_per_component,
            std::mem::discriminant(&p.color_space)
        ),
        E::AxialShading { params: p } => format!("Axial op={}", p.overprint),
        E::RadialShading { params: p } => format!("Radial op={}", p.overprint),
        E::MeshShading { params: p } => format!("Mesh op={}", p.overprint),
        E::PatchShading { params: p } => format!("Patch op={}", p.overprint),
        E::Group { .. } => "Group (inner)".into(),
        E::SoftMasked { .. } => "SoftMasked (inner)".into(),
        E::OcgGroup { .. } => "OcgGroup (inner)".into(),
        E::PatternFill { .. } => "PatternFill (inner)".into(),
        _ => "other".into(),
    }
}
