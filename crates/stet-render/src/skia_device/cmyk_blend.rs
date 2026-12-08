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
use stet_graphics::device::{ColorStop, IccColor, PatternFillParams};
use stet_graphics::display_list::{GroupColorSpace, GroupParams};
use stet_graphics::icc::ProfileHash;

const CMYK_CMY: u8 = CMYK_C | CMYK_M | CMYK_Y;

/// Whether a page composites through the two CMYK passes: its page group
/// is DeviceCMYK and something on it is transparent. A page with nothing
/// transparent composites nothing, and Ghostscript ignores its page group.
pub(super) fn takes_cmyk_path(list: &DisplayList) -> bool {
    std::env::var_os("STET_CMYK_BLEND").is_some()
        && list.page_group_color_space() == GroupColorSpace::DeviceCMYK
        && has_transparency(list)
}

/// Make `cache` ready for [`split`] on a page that [`takes_cmyk_path`]:
/// the sRGB → CMYK reverse transform for plain RGB paints, and every
/// ICC profile a paint, an image or a shading names, so each converts
/// through its profile into the output intent's CMYK. A renderer's
/// cache otherwise holds only the image and shading profiles it draws
/// with, and none inside a pattern tile; an ICC-based colour reaches it
/// already converted to RGB, with its source kept beside.
pub(super) fn prepare_cache(list: &DisplayList, cache: &mut IccCache) {
    if !takes_cmyk_path(list) {
        return;
    }
    cache.prepare_reverse_cmyk();
    register_profiles(list, cache);
}

fn register_profiles(list: &DisplayList, cache: &mut IccCache) {
    use DisplayElement as E;
    fn register(cache: &mut IccCache, n: u32, hash: &ProfileHash, data: &[u8]) {
        if !cache.has_profile(hash) {
            cache.register_profile_with_n(data, Some(n));
        }
    }
    for e in list.elements() {
        let icc = match e {
            E::Fill { params, .. } => params.icc_color.as_ref(),
            E::Stroke { params, .. } => params.icc_color.as_ref(),
            _ => None,
        };
        if let Some(c) = icc {
            let cs = &c.color_space;
            register(cache, cs.n, &cs.profile_hash, &cs.profile_data);
        }
        let shading = match e {
            E::AxialShading { params } => Some(&params.color_space),
            E::RadialShading { params } => Some(&params.color_space),
            E::MeshShading { params } => Some(&params.color_space),
            E::PatchShading { params } => Some(&params.color_space),
            _ => None,
        };
        if let Some(ShadingColorSpace::ICCBased {
            n,
            profile_hash,
            profile_data,
        }) = shading
        {
            register(cache, *n, profile_hash, profile_data);
        }
        if let E::Image { params, .. } = e {
            let mut cs = &params.color_space;
            loop {
                match cs {
                    ImageColorSpace::ICCBased {
                        n,
                        profile_hash,
                        profile_data,
                    } => {
                        register(cache, *n, profile_hash, profile_data);
                        break;
                    }
                    ImageColorSpace::Indexed { base, .. } => cs = base,
                    ImageColorSpace::Separation { alt_space, .. }
                    | ImageColorSpace::DeviceN { alt_space, .. } => cs = alt_space,
                    _ => break,
                }
            }
        }
        match e {
            E::Group { elements, .. } | E::OcgGroup { elements, .. } => {
                register_profiles(elements, cache)
            }
            E::SoftMasked { content, mask, .. } => {
                register_profiles(content, cache);
                register_profiles(mask, cache);
            }
            E::PatternFill { params } => register_profiles(&params.tile, cache),
            _ => {}
        }
    }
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
        alternate: HashMap::new(),
    };
    let (cmy, k) = s.list(list)?;
    Some(Planes { cmy, k })
}

struct Splitter<'a> {
    icc: &'a IccCache,
    /// sRGB → CMYK, memoised per 8-bit colour for images.
    reverse: HashMap<[u8; 3], [u8; 4]>,
    /// An ICC-based CMYK alternate's ink → the output intent's, memoised
    /// per profile, intent and 8-bit ink for images.
    alternate: HashMap<(ProfileHash, u8, [u8; 4]), [u8; 4]>,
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

/// A colour as its ICC-based source states it, when it has one.
#[derive(Clone, Copy)]
struct Source<'a> {
    hash: &'a ProfileHash,
    n: u32,
    components: &'a [f64],
    /// Rendering intent, encoded as the param structs encode it.
    intent: u8,
}

impl<'a> Source<'a> {
    fn of_icc(icc: Option<&'a IccColor>, intent: u8) -> Option<Self> {
        icc.map(|c| Source {
            hash: &c.color_space.profile_hash,
            n: c.color_space.n,
            components: &c.components,
            intent,
        })
    }

    fn of_shading(cs: &'a ShadingColorSpace, components: &'a [f64], intent: u8) -> Option<Self> {
        match cs {
            ShadingColorSpace::ICCBased {
                n, profile_hash, ..
            } if components.len() == *n as usize => Some(Source {
                hash: profile_hash,
                n: *n,
                components,
                intent,
            }),
            _ => None,
        }
    }
}

impl Splitter<'_> {
    /// A paint's ink in the blending space, as Ghostscript converts it:
    /// an ICC-based colour through its profile into the output intent's
    /// CMYK, other CMYK paints keeping their ink, DeviceGray to K alone,
    /// and other colours through the profile.
    fn ink(&self, c: &DeviceColor, source: Option<Source<'_>>) -> Option<[f64; 4]> {
        // An ICCBased RGB colour's `native_cmyk` is already the output
        // intent's ink; an ICCBased CMYK or Gray one's is not.
        if let Some(src) = source
            && src.n != 3
            && self.icc.proofing_enabled()
        {
            if src.n == 4 && self.icc.default_cmyk_hash() == Some(src.hash) {
                let v = |i: usize| src.components.get(i).copied().unwrap_or(0.0);
                return Some([v(0), v(1), v(2), v(3)]);
            }
            let intent = stet_graphics::icc::intent_from_byte(src.intent);
            if let Some(ink) = self
                .icc
                .convert_to_oi_cmyk(src.hash, src.components, intent)
            {
                return Some(ink);
            }
        }
        if let Some((c, m, y, k)) = c.native_cmyk {
            return Some([c, m, y, k]);
        }
        if is_gray(c) {
            return Some([0.0, 0.0, 0.0, 1.0 - c.r]);
        }
        self.icc.convert_rgb_to_cmyk_readonly(c.r, c.g, c.b)
    }

    /// `count` samples of `comps` 8-bit components each, in the ICC
    /// profile `hash`, as output-intent CMYK ink, 4 bytes each: the
    /// samples themselves when the profile is the output intent's.
    fn to_oi<'s>(
        &self,
        hash: &ProfileHash,
        comps: u32,
        samples: &'s [u8],
        count: usize,
        intent: u8,
    ) -> Option<std::borrow::Cow<'s, [u8]>> {
        if comps == 4 && self.icc.default_cmyk_hash() == Some(hash) {
            return samples
                .get(..count.checked_mul(4)?)
                .map(std::borrow::Cow::Borrowed);
        }
        if !self.icc.proofing_enabled() {
            return None;
        }
        self.icc
            .convert_image_to_oi_cmyk(
                hash,
                samples,
                count,
                stet_graphics::icc::intent_from_byte(intent),
            )
            .map(std::borrow::Cow::Owned)
    }

    /// An 8-bit ink in the ICC-based CMYK profile `hash` as the output
    /// intent's.
    fn alternate_ink(&mut self, hash: &ProfileHash, intent: u8, ink: [u8; 4]) -> Option<[u8; 4]> {
        if let Some(v) = self.alternate.get(&(*hash, intent, ink)) {
            return Some(*v);
        }
        let v = self.icc.convert_image_to_oi_cmyk(
            hash,
            &ink,
            1,
            stet_graphics::icc::intent_from_byte(intent),
        )?;
        let v = [v[0], v[1], v[2], v[3]];
        self.alternate.insert((*hash, intent, ink), v);
        Some(v)
    }

    fn colors(
        &self,
        c: &DeviceColor,
        source: Option<Source<'_>>,
    ) -> Option<(DeviceColor, DeviceColor)> {
        Some(pass_colors(self.ink(c, source)?))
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
                let source = Source::of_icc(params.icc_color.as_ref(), params.rendering_intent);
                let (cc, kc) = self.colors(&params.color, source)?;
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
                let source = Source::of_icc(params.icc_color.as_ref(), params.rendering_intent);
                let (cc, kc) = self.colors(&params.color, source)?;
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
                let (a, b) = self.stops(
                    &params.color_stops,
                    &params.color_space,
                    params.rendering_intent,
                )?;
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
                let (a, b) = self.stops(
                    &params.color_stops,
                    &params.color_space,
                    params.rendering_intent,
                )?;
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
                        let source = Source::of_shading(
                            &params.color_space,
                            &v.raw_components,
                            params.rendering_intent,
                        );
                        let (cc, kc) = self.colors(&v.color, source)?;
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
                    let (la, lb) = self.lut(
                        lut,
                        params.color_lut_components.as_deref().map(|v| &v[..]),
                        &params.color_space,
                        params.rendering_intent,
                    )?;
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
                        let source = Source::of_shading(
                            &params.color_space,
                            &p.raw_colors[j],
                            params.rendering_intent,
                        );
                        let (cc, kc) = self.colors(c, source)?;
                        a.patches[i].colors[j] = cc;
                        b.patches[i].colors[j] = kc;
                    }
                }
                if let Some(lut) = &params.color_lut {
                    let (la, lb) = self.lut(
                        lut,
                        params.color_lut_components.as_deref().map(|v| &v[..]),
                        &params.color_space,
                        params.rendering_intent,
                    )?;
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
                        let (a, b) = self.colors(c, None)?;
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
    fn stops(
        &self,
        stops: &Arc<[ColorStop]>,
        space: &ShadingColorSpace,
        intent: u8,
    ) -> Option<(Arc<[ColorStop]>, Arc<[ColorStop]>)> {
        let mut a = Vec::with_capacity(stops.len());
        let mut b = Vec::with_capacity(stops.len());
        for s in stops.iter() {
            let source = Source::of_shading(space, &s.raw_components, intent);
            let (cc, kc) = self.colors(&s.color, source)?;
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
    fn lut(
        &self,
        lut: &[DeviceColor],
        components: Option<&[Vec<f64>]>,
        space: &ShadingColorSpace,
        intent: u8,
    ) -> Option<(Arc<Vec<DeviceColor>>, Arc<Vec<DeviceColor>>)> {
        let mut a = Vec::with_capacity(lut.len());
        let mut b = Vec::with_capacity(lut.len());
        for (i, c) in lut.iter().enumerate() {
            let source = components
                .and_then(|v| v.get(i))
                .and_then(|comps| Source::of_shading(space, comps, intent));
            let (cc, kc) = self.colors(c, source)?;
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
            let (cc, kc) = self.colors(color, None)?;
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
        // An ICC-based image converts through its profile into the output
        // intent's CMYK, as a colour does (`ink`); one in the output
        // intent's own profile is that ink already.
        // An Indexed image over an ICC base converts its palette so.
        let intent = params.rendering_intent;
        let oi_ink: Option<std::borrow::Cow<'_, [u8]>> = match &params.color_space {
            ImageColorSpace::ICCBased {
                n: comps,
                profile_hash,
                ..
            } => self.to_oi(profile_hash, *comps, &samples, n, intent),
            ImageColorSpace::Indexed {
                base,
                hival,
                lookup,
            } => match base.as_ref() {
                ImageColorSpace::ICCBased {
                    n: comps,
                    profile_hash,
                    ..
                } => {
                    let entries = *hival as usize + 1;
                    let palette = self.to_oi(profile_hash, *comps, lookup, entries, intent)?;
                    let mut ink = vec![0u8; n * 4];
                    for (i, px) in ink.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let idx = (*samples.get(i)? as usize).min(entries - 1);
                        px.copy_from_slice(palette.get(idx * 4..idx * 4 + 4)?);
                    }
                    Some(std::borrow::Cow::Owned(ink))
                }
                _ => None,
            },
            _ => None,
        };
        // The ICC-based CMYK profile `sample_pixel_cmyk`'s numbers are in,
        // when it is not the output intent's.
        let alternate = icc_cmyk_alternate(&params.color_space)
            .filter(|h| self.icc.default_cmyk_hash() != Some(h) && self.icc.proofing_enabled())
            .copied();
        if let Some(ink) = &oi_ink
            && ink.len() < n * 4
        {
            return None;
        }
        let mut a = vec![0u8; n * 4];
        let mut b = vec![0u8; n * 4];
        for row in 0..h {
            for col in 0..w {
                let i = row * w + col;
                let alpha = shown[i * 4 + 3];
                if alpha == 0 {
                    continue;
                }
                let ink: [u8; 4] = if let Some(ink) = &oi_ink {
                    [ink[i * 4], ink[i * 4 + 1], ink[i * 4 + 2], ink[i * 4 + 3]]
                } else if gray {
                    [0, 0, 0, 255 - samples.get(i).copied()?]
                } else if let Some((c, m, y, k)) =
                    sample_pixel_cmyk(&samples, &params.color_space, w, row, col)
                {
                    let v = [c, m, y, k].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
                    match &alternate {
                        Some(hash) => self.alternate_ink(hash, intent, v)?,
                        None => v,
                    }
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

/// The ICC-based CMYK profile [`sample_pixel_cmyk`] reads a pixel's
/// numbers in, for an image in `cs`: a Separation's or DeviceN's
/// alternate, directly or under Indexed. A direct ICCBased or Indexed
/// ICC base converts as a whole instead.
fn icc_cmyk_alternate(cs: &ImageColorSpace) -> Option<&ProfileHash> {
    match cs {
        ImageColorSpace::Separation { alt_space, .. }
        | ImageColorSpace::DeviceN { alt_space, .. } => match alt_space.as_ref() {
            ImageColorSpace::ICCBased {
                n: 4, profile_hash, ..
            } => Some(profile_hash),
            _ => None,
        },
        ImageColorSpace::Indexed { base, .. } => icc_cmyk_alternate(base),
        _ => None,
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
