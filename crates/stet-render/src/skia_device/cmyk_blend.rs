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
//!
//! Overprint (ISO 32000-1 §11.7.4) writes some plates and leaves the
//! others. A paint that writes K and not C, M or Y is left out of the CMY
//! pass, and one that writes none of K out of the K pass. One that writes
//! some of C, M and Y keeps those plates in its `painted_channels` on the
//! CMY pass, and the renderer draws it there with the rest masked off
//! ([`RenderContext::write_mask`]): a channel left out keeps its ink while
//! the paint composites alpha.
//!
//! Overprint mode 1 applies to the current colour alone (§11.7.4.5): to
//! fills, strokes and stencil masks in DeviceCMYK, not to the sampled or
//! computed colours of images and shadings. An overprinting image or
//! shading writes every process plate, zero samples included, or the
//! plates its Separation or DeviceN colorants name, as Ghostscript does.
//! The shading renderers write every channel, so a shading masked on a
//! pass is drawn on a layer of its own and composited through the mask.
//!
//! On a page where something overprints, each spot colorant the page
//! paints is a plate of its own, as on press:
//! three to a further pass, in the channels of which a paint has the
//! complements of its tints. A Separation or DeviceN colour paints its
//! colorants by name, so a spot knocks out or, overprinting, keeps the
//! process plates, and a process paint does the same to the spots. Spots
//! blend like process plates, except under the non-separable modes, where
//! they take Normal (§11.7.4.2). The merge adds each spot's process
//! equivalent at its tint to the process ink, as Ghostscript does; the
//! equivalent comes from the colorant's tint transform. On a page with no
//! overprint a spot paint is its alternate's colour, as Ghostscript shows
//! it there too: a DeviceN of several spots then shows the mix its tint
//! transform gives, which adding the inks would not.

use super::*;
use stet_graphics::device::{CMYK_ALL, CMYK_C, CMYK_K, CMYK_M, CMYK_Y};
use stet_graphics::device::{
    ColorStop, IccColor, PatternFillParams, SimpleColorSpace, SpotColor, SpotColorSpace,
    SpotTintFunction, TintLookupTable,
};
use stet_graphics::display_list::{GroupColorSpace, GroupParams};
use stet_graphics::icc::ProfileHash;

const CMYK_CMY: u8 = CMYK_C | CMYK_M | CMYK_Y;

/// Whether a page composites through the CMYK passes: its page group
/// is DeviceCMYK and something on it is transparent. A page with nothing
/// transparent composites nothing, and Ghostscript ignores its page group.
fn takes_cmyk_path(list: &DisplayList) -> bool {
    list.page_group_color_space() == GroupColorSpace::DeviceCMYK && has_transparency(list)
}

/// A page that composites in CMYK, split into its passes, with the colour
/// cache they are drawn and merged with.
pub(super) struct CmykPage {
    /// The page's passes.
    pub planes: Planes,
    /// The cache the page was split with: the caller's, made ready for
    /// [`split`] by [`prepare_cache`].
    pub icc: IccCache,
}

impl CmykPage {
    /// The page `list` split into its passes, or `None` when it does not
    /// take the path or something on it can't be represented, which
    /// leaves the whole page on the RGB path. `icc` is the cache the page
    /// renders with; it is copied, not changed.
    ///
    /// Every entry point that renders a page starts here, so each draws a
    /// page the same way whichever one the caller took.
    pub(super) fn new(list: &DisplayList, icc: Option<&IccCache>) -> Option<Self> {
        if !takes_cmyk_path(list) {
            return None;
        }
        let mut icc = icc.cloned().unwrap_or_default();
        prepare_cache(list, &mut icc);
        let planes = split(list, &icc)?;
        Some(Self { planes, icc })
    }

    /// The passes in the order [`merge`] takes them (CMY, K, then the spot
    /// passes), each with whether it writes through a write mask
    /// ([`ListRole::Pass`]): every pass but K, which has one
    /// plate.
    pub(super) fn passes(&self) -> impl Iterator<Item = (&DisplayList, bool)> {
        [(&self.planes.cmy, true), (&self.planes.k, false)]
            .into_iter()
            .chain(self.planes.spots.iter().map(|s| (s, true)))
    }
}

/// Make `cache` ready for [`split`]: the sRGB → CMYK reverse transform for
/// plain RGB paints, and every ICC profile a paint, an image or a shading
/// names, so each converts through its profile into the output intent's
/// CMYK. A renderer's cache otherwise holds only the image and shading
/// profiles it draws with, and none inside a pattern tile; an ICC-based
/// colour reaches it already converted to RGB, with its source kept
/// beside.
fn prepare_cache(list: &DisplayList, cache: &mut IccCache) {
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

/// The most spot colorants a page may paint and take the path: with C, M,
/// Y and K, one bit each of a [`Plates`] set.
const MAX_SPOTS: usize = 60;

/// A set of plates: bit `i` is plate `i`, where C, M, Y and K are plates
/// 0 to 3 (so a `CMYK_*` mask is the same set) and the page's spot
/// colorants follow in the order the page first names them.
type Plates = u64;

/// The complement passes of a page.
pub(super) struct Planes {
    /// Every paint coloured `(1−C, 1−M, 1−Y)`.
    pub cmy: DisplayList,
    /// Every paint coloured `(1−K, 1−K, 1−K)`.
    pub k: DisplayList,
    /// Every paint coloured with the complements of its tints of three
    /// spot colorants at a time; the last pass may hold fewer.
    pub spots: Vec<DisplayList>,
    /// Each spot colorant's ink in C, M, Y and K at each 8-bit tint, which
    /// [`merge`] adds to the process inks.
    pub equivalents: Vec<[[u8; 4]; 256]>,
}

/// Split a page into its passes, or `None` when something on it can't be
/// represented, which leaves the whole page on the RGB path.
pub(super) fn split(list: &DisplayList, icc: &IccCache) -> Option<Planes> {
    let mut s = Splitter {
        icc,
        reverse: HashMap::new(),
        alternate: HashMap::new(),
        plates: overprints(list),
        spots: HashMap::new(),
        equivalents: Vec::new(),
    };
    if s.plates && s.collect_spots(list).is_none() {
        if std::env::var_os("STET_CMYK_BLEND_WHY").is_some() {
            eprintln!(
                "cmyk_blend: falls back at a spot colorant it can't give a plate ({} named)",
                s.spots.len()
            );
        }
        return None;
    }
    let mut passes = s.list(list)?.into_iter();
    let cmy = passes.next()?;
    let k = passes.next()?;
    Some(Planes {
        cmy,
        k,
        spots: passes.collect(),
        equivalents: s.equivalents,
    })
}

struct Splitter<'a> {
    icc: &'a IccCache,
    /// sRGB → CMYK, memoised per 8-bit colour for images.
    reverse: HashMap<[u8; 3], [u8; 4]>,
    /// An ICC-based CMYK alternate's ink → the output intent's, memoised
    /// per profile, intent and 8-bit ink for images.
    alternate: HashMap<(ProfileHash, u8, [u8; 4]), [u8; 4]>,
    /// Whether spot colorants get plates of their own: on a page where
    /// something overprints, as Ghostscript decides. Elsewhere a spot paint
    /// shows as its alternate's colour, which for a DeviceN is the mix its
    /// tint transform gives, not its inks added.
    plates: bool,
    /// The page's spot colorants, each with its plate.
    spots: HashMap<Vec<u8>, usize>,
    /// Each spot plate's process ink at each 8-bit tint, in plate order.
    equivalents: Vec<[[u8; 4]; 256]>,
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

/// What a paint's overprint settings say about the plates it writes.
#[derive(Clone, Copy)]
struct Overprint {
    overprint: bool,
    blend_mode: u8,
    painted_channels: u8,
    is_device_cmyk: bool,
    overprint_mode: i32,
    /// Whether a DeviceCMYK paint of all zeros, overprinting under
    /// overprint mode 1, knocks out what is under it rather than leaving
    /// it. It does for a fill or a stroke whose `/OPM` was not set in the
    /// same ExtGState as its `/op` or `/OP`
    /// ([`FillParams::opm_paired`]), as on the RGB path: 2495.pdf page 5
    /// draws an icon's white lines that way.
    zero_knocks_out: bool,
}

impl Overprint {
    /// Whether the paint writes only the plates it names. Overprint is
    /// simulated only under Normal, as on the RGB path.
    fn applies(&self) -> bool {
        self.overprint && self.blend_mode == 0
    }
}

/// A paint as the passes see it: its ink on every plate, and the plates it
/// writes.
struct Paint {
    ink: Vec<f64>,
    painted: Plates,
}

/// Where a colorant name puts its tint.
enum Target {
    Plate(usize),
    /// `All`: every plate.
    All,
    /// `None`: nowhere.
    Nowhere,
}

/// A spot colorant's alternate space, as far as converting its tints into
/// the output intent's ink needs.
#[derive(Clone, Copy)]
enum Alternate<'a> {
    Cmyk,
    /// CMYK in an ICC profile that is not the output intent's.
    IccCmyk(&'a ProfileHash),
    /// Gray or RGB in an ICC profile.
    Icc(&'a ProfileHash, u32),
    Gray,
    Rgb,
}

impl Alternate<'_> {
    fn simple(cs: &SimpleColorSpace) -> Alternate<'static> {
        match cs {
            SimpleColorSpace::DeviceCMYK => Alternate::Cmyk,
            SimpleColorSpace::DeviceRGB => Alternate::Rgb,
            SimpleColorSpace::DeviceGray => Alternate::Gray,
        }
    }

    fn image<'a>(cs: &'a ImageColorSpace, icc: &IccCache) -> Option<Alternate<'a>> {
        Some(match cs {
            ImageColorSpace::DeviceCMYK => Alternate::Cmyk,
            ImageColorSpace::DeviceRGB => Alternate::Rgb,
            ImageColorSpace::DeviceGray => Alternate::Gray,
            ImageColorSpace::ICCBased {
                n: 4, profile_hash, ..
            } => {
                if icc.default_cmyk_hash() == Some(profile_hash) || !icc.proofing_enabled() {
                    Alternate::Cmyk
                } else {
                    Alternate::IccCmyk(profile_hash)
                }
            }
            ImageColorSpace::ICCBased {
                n: n @ (1 | 3),
                profile_hash,
                ..
            } => {
                if icc.proofing_enabled() {
                    Alternate::Icc(profile_hash, *n)
                } else if *n == 1 {
                    Alternate::Gray
                } else {
                    Alternate::Rgb
                }
            }
            _ => return None,
        })
    }
}

/// The names a spot colour space paints.
fn spot_names(cs: &SpotColorSpace) -> Option<&[Vec<u8>]> {
    match cs {
        SpotColorSpace::Separation { name, .. } => Some(std::slice::from_ref(name)),
        SpotColorSpace::DeviceN { names, .. } => Some(names),
        _ => None,
    }
}

fn shading_names(cs: &ShadingColorSpace) -> Option<&[Vec<u8>]> {
    match cs {
        ShadingColorSpace::Separation { name, .. } => Some(std::slice::from_ref(name)),
        ShadingColorSpace::DeviceN { names, .. } => Some(names),
        _ => None,
    }
}

/// The names an image's Separation or DeviceN space paints, directly or
/// under Indexed.
fn image_names(cs: &ImageColorSpace) -> Option<&[Vec<u8>]> {
    match cs {
        ImageColorSpace::Separation { name, .. } => Some(std::slice::from_ref(name)),
        ImageColorSpace::DeviceN { names, .. } => Some(names),
        ImageColorSpace::Indexed { base, .. } => image_names(base),
        _ => None,
    }
}

/// Whether a colour space names only `None`, which paints nothing.
fn names_none(names: Option<&[Vec<u8>]>) -> bool {
    names.is_some_and(|names| names.iter().all(|n| n.as_slice() == b"None"))
}

/// Whether a colorant is a spot ink: not a process plate, `All` or `None`.
fn is_spot(name: &[u8]) -> bool {
    !matches!(
        name,
        b"Cyan" | b"Magenta" | b"Yellow" | b"Black" | b"All" | b"None"
    )
}

/// Blend mode numbers of Hue, Saturation, Color and Luminosity.
const NON_SEPARABLE: std::ops::RangeInclusive<u8> = 12..=15;

impl Splitter<'_> {
    /// How many spot colorants the page paints.
    fn spot_count(&self) -> usize {
        self.equivalents.len()
    }

    /// How many plates there are: C, M, Y, K and the spots.
    fn plate_count(&self) -> usize {
        4 + self.spot_count()
    }

    /// Every plate.
    fn all_plates(&self) -> Plates {
        u64::MAX >> (64 - self.plate_count())
    }

    /// How many passes the page renders: CMY, K, and one per three spots.
    fn pass_count(&self) -> usize {
        2 + self.spot_count().div_ceil(3)
    }

    /// The plate each of pass `p`'s channels carries: K's on all three,
    /// and none on a spot pass's channels past the last spot.
    fn pass_plates(&self, p: usize) -> [Option<usize>; 3] {
        match p {
            0 => [Some(0), Some(1), Some(2)],
            1 => [Some(3); 3],
            _ => {
                let first = 4 + 3 * (p - 2);
                [0, 1, 2].map(|i| Some(first + i).filter(|&plate| plate < self.plate_count()))
            }
        }
    }

    /// A paint's colour in pass `p`: the complement of its ink on each of
    /// the pass's plates.
    fn pass_color(&self, ink: &[f64], p: usize) -> DeviceColor {
        let [r, g, b] = self
            .pass_plates(p)
            .map(|plate| 1.0 - plate.map_or(0.0, |i| ink[i].clamp(0.0, 1.0)));
        DeviceColor::from_rgb(r, g, b)
    }

    /// The `painted_channels` a paint writing `painted` carries in pass
    /// `p`, which the renderer makes its write mask there: the channels
    /// whose plates it writes, or none when it writes all three. `None`
    /// when it writes none of the pass's plates and is left out of it.
    fn pass_mask(&self, painted: Plates, p: usize) -> Option<u8> {
        if p == 1 {
            return (painted & Plates::from(CMYK_K) != 0).then_some(0);
        }
        let mut mask = 0;
        let mut writes = false;
        for (channel, plate) in self.pass_plates(p).into_iter().enumerate() {
            let bit = 1 << channel;
            match plate {
                Some(plate) if painted >> plate & 1 != 0 => {
                    mask |= bit;
                    writes = true;
                }
                Some(_) => {}
                // No plate: what the channel holds is never read.
                None => mask |= bit,
            }
        }
        writes.then_some(if mask == CMYK_CMY { 0 } else { mask })
    }

    /// A paint's blend mode in pass `p`. A spot colorant blends with
    /// Normal under the non-separable modes (ISO 32000-1 §11.7.4.2), which
    /// would otherwise mix three unrelated spots as if they were RGB.
    fn pass_blend(&self, blend_mode: u8, p: usize) -> u8 {
        if p >= 2 && NON_SEPARABLE.contains(&blend_mode) {
            0
        } else {
            blend_mode
        }
    }

    /// One element per pass, each `None` where `f` leaves it out.
    fn each_pass(
        &self,
        f: impl Fn(usize) -> Option<DisplayElement>,
    ) -> Option<Vec<Option<DisplayElement>>> {
        Some((0..self.pass_count()).map(f).collect())
    }

    /// Where a colorant name puts its tint; `None` for a spot the page's
    /// plates don't include, which [`collect_spots`](Self::collect_spots)
    /// rules out.
    fn target(&self, name: &[u8]) -> Option<Target> {
        Some(match name {
            b"Cyan" => Target::Plate(0),
            b"Magenta" => Target::Plate(1),
            b"Yellow" => Target::Plate(2),
            b"Black" => Target::Plate(3),
            b"All" => Target::All,
            b"None" => Target::Nowhere,
            _ => Target::Plate(*self.spots.get(name)?),
        })
    }

    /// The ink of a Separation's or DeviceN's colorants, each on its own
    /// plate, and the plates they name.
    fn named_ink(&self, names: &[Vec<u8>], tints: &[f64]) -> Option<(Vec<f64>, Plates)> {
        if tints.len() < names.len() {
            return None;
        }
        let mut ink = vec![0.0; self.plate_count()];
        let mut named = 0;
        for (name, &t) in names.iter().zip(tints) {
            let t = t.clamp(0.0, 1.0);
            match self.target(name)? {
                Target::Plate(i) => {
                    ink[i] = t;
                    named |= 1 << i;
                }
                Target::All => {
                    ink.fill(t);
                    named = self.all_plates();
                }
                Target::Nowhere => {}
            }
        }
        Some((ink, named))
    }

    /// A process paint's ink on every plate: none on the spots.
    fn process_ink(&self, c: &DeviceColor, source: Option<Source<'_>>) -> Option<Vec<f64>> {
        let mut ink = self.ink(c, source)?.to_vec();
        ink.resize(self.plate_count(), 0.0);
        Some(ink)
    }

    /// A paint's ink and the plates it writes. A Separation or DeviceN
    /// colour paints its colorants by name; anything else its colour's
    /// process ink. Without overprint a paint writes every plate, knocking
    /// out what it doesn't name; with it, only the plates it names
    /// (§11.7.4). A colour that names only `None` writes nothing.
    fn paint(
        &self,
        color: &DeviceColor,
        spot: Option<&SpotColor>,
        source: Option<Source<'_>>,
        op: Overprint,
    ) -> Option<Paint> {
        if names_none(spot.and_then(|s| spot_names(&s.color_space))) {
            return Some(Paint {
                ink: vec![0.0; self.plate_count()],
                painted: 0,
            });
        }
        if let Some(spot) = spot.filter(|_| self.plates) {
            let names = spot_names(&spot.color_space)?;
            let (ink, named) = self.named_ink(names, &spot.tint_values)?;
            let painted = if named == 0 {
                0
            } else if op.applies() {
                named
            } else {
                self.all_plates()
            };
            return Some(Paint { ink, painted });
        }
        let ink = self.process_ink(color, source)?;
        let painted = if op.applies() {
            Plates::from(process_overprint(op, color)?)
        } else {
            self.all_plates()
        };
        Some(Paint { ink, painted })
    }

    /// The plates an image or a shading writes. Overprint mode 1 applies
    /// to neither, its colours being sampled or computed (ISO 32000-1
    /// §11.7.4.5), so with overprint a Separation or DeviceN one writes
    /// the plates it names, zero tints included, and any other the four
    /// process plates, as Ghostscript has it. Without overprint either
    /// writes every plate; naming only `None`, none.
    fn sampled_painted(&self, names: Option<&[Vec<u8>]>, overprint: bool) -> Option<Plates> {
        if names_none(names) {
            return Some(0);
        }
        if !overprint {
            return Some(self.all_plates());
        }
        Some(match names.filter(|_| self.plates) {
            Some(names) => names.iter().try_fold(0, |plates, name| {
                Some(match self.target(name)? {
                    Target::Plate(i) => plates | 1 << i,
                    Target::All => self.all_plates(),
                    Target::Nowhere => plates,
                })
            })?,
            None => Plates::from(CMYK_ALL),
        })
    }

    /// A shading colour's ink: by colorant name in a Separation or DeviceN
    /// shading, whose `tints` are the colorants' values, otherwise the
    /// colour's process ink, `components` being its source components.
    fn shading_ink(
        &self,
        color: &DeviceColor,
        components: &[f64],
        tints: &[f64],
        space: &ShadingColorSpace,
        intent: u8,
    ) -> Option<Vec<f64>> {
        match shading_names(space).filter(|_| self.plates) {
            Some(names) => Some(self.named_ink(names, tints)?.0),
            None => self.process_ink(color, Source::of_shading(space, components, intent)),
        }
    }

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

    /// Give every spot colorant the page paints a plate, and work out its
    /// process ink at each tint from the first colour space that names
    /// it. A soft mask's own content is not split, so its colorants need
    /// none. `None` for a colorant whose alternate can't be converted, or
    /// for more than [`MAX_SPOTS`].
    fn collect_spots(&mut self, list: &DisplayList) -> Option<()> {
        use DisplayElement as E;
        for e in list.elements() {
            match e {
                E::Fill { params, .. } => {
                    self.spot_color_plates(params.spot_color.as_ref(), params.rendering_intent)?
                }
                E::Stroke { params, .. } => {
                    self.spot_color_plates(params.spot_color.as_ref(), params.rendering_intent)?
                }
                E::Image { params, .. } => {
                    self.image_plates(&params.color_space, params.rendering_intent)?
                }
                E::AxialShading { params } => self.shading_plates(&params.color_space)?,
                E::RadialShading { params } => self.shading_plates(&params.color_space)?,
                E::MeshShading { params } => self.shading_plates(&params.color_space)?,
                E::PatchShading { params } => self.shading_plates(&params.color_space)?,
                E::Group { elements, .. } | E::OcgGroup { elements, .. } => {
                    self.collect_spots(elements)?
                }
                E::SoftMasked { content, .. } => self.collect_spots(content)?,
                E::PatternFill { params } => self.collect_spots(&params.tile)?,
                _ => {}
            }
        }
        Some(())
    }

    /// Give a plate to each new spot in `names`, its process ink at each
    /// tint from `alternate(i, t)`: the alternate space's components with
    /// colorant `i` at tint `t` and the others at zero.
    fn add_spots(
        &mut self,
        names: &[Vec<u8>],
        alternate: Alternate<'_>,
        intent: u8,
        eval: impl Fn(usize, f32, &mut [f32]),
    ) -> Option<()> {
        for (i, name) in names.iter().enumerate() {
            if !is_spot(name) || self.spots.contains_key(name) {
                continue;
            }
            if self.spot_count() == MAX_SPOTS {
                return None;
            }
            let mut table = [[0u8; 4]; 256];
            let mut out = [0f32; 4];
            for (tint, entry) in table.iter_mut().enumerate() {
                out.fill(0.0);
                eval(i, tint as f32 / 255.0, &mut out);
                *entry = self.alternate_to_ink(alternate, intent, &out)?;
            }
            self.spots.insert(name.clone(), 4 + self.spot_count());
            self.equivalents.push(table);
        }
        Some(())
    }

    /// Alternate-space components as the output intent's 8-bit ink.
    fn alternate_to_ink(
        &mut self,
        alternate: Alternate<'_>,
        intent: u8,
        v: &[f32; 4],
    ) -> Option<[u8; 4]> {
        let byte = |x: f64| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
        let f = v.map(f64::from);
        Some(match alternate {
            Alternate::Cmyk => f.map(byte),
            Alternate::IccCmyk(hash) => {
                let hash = *hash;
                self.alternate_ink(&hash, intent, f.map(byte))?
            }
            Alternate::Gray => [0, 0, 0, byte(1.0 - f[0])],
            Alternate::Rgb => self
                .icc
                .convert_rgb_to_cmyk_readonly(f[0], f[1], f[2])?
                .map(byte),
            Alternate::Icc(hash, n) => self
                .icc
                .convert_to_oi_cmyk(
                    hash,
                    &f[..n as usize],
                    stet_graphics::icc::intent_from_byte(intent),
                )?
                .map(byte),
        })
    }

    fn spot_color_plates(&mut self, spot: Option<&SpotColor>, intent: u8) -> Option<()> {
        let Some(spot) = spot else { return Some(()) };
        let (names, alt, table) = match &spot.color_space {
            SpotColorSpace::Separation {
                name,
                alt,
                tint_table,
            } => (std::slice::from_ref(name), alt, tint_table),
            SpotColorSpace::DeviceN {
                names,
                alt,
                tint_table,
            } => (&names[..], alt, tint_table),
            _ => return Some(()),
        };
        let table = Arc::clone(table);
        self.add_spots(names, Alternate::simple(alt), intent, |i, t, out| {
            lookup_one(&table, i, t, out)
        })
    }

    fn image_plates(&mut self, cs: &ImageColorSpace, intent: u8) -> Option<()> {
        match cs {
            ImageColorSpace::Separation {
                name,
                alt_space,
                tint_table,
            } => {
                let alt = Alternate::image(alt_space, self.icc)?;
                self.add_spots(std::slice::from_ref(name), alt, intent, |i, t, out| {
                    lookup_one(tint_table, i, t, out)
                })
            }
            ImageColorSpace::DeviceN {
                names,
                alt_space,
                tint_table,
            } => {
                let alt = Alternate::image(alt_space, self.icc)?;
                self.add_spots(names, alt, intent, |i, t, out| {
                    lookup_one(tint_table, i, t, out)
                })
            }
            ImageColorSpace::Indexed { base, .. } => self.image_plates(base, intent),
            ImageColorSpace::Mask { spot_color, .. } => {
                self.spot_color_plates(spot_color.as_ref(), intent)
            }
            _ => Some(()),
        }
    }

    fn shading_plates(&mut self, cs: &ShadingColorSpace) -> Option<()> {
        let (names, alt, f) = match cs {
            ShadingColorSpace::Separation {
                name,
                alternate,
                tint_function,
            } => (std::slice::from_ref(name), alternate, tint_function),
            ShadingColorSpace::DeviceN {
                names,
                alternate,
                tint_function,
            } => (&names[..], alternate, tint_function),
            _ => return Some(()),
        };
        // The reader samples a shading's tint transform into CMYK.
        if *alt != SimpleColorSpace::DeviceCMYK {
            return None;
        }
        self.add_spots(names, Alternate::Cmyk, 0, |i, t, out| {
            sample_one(f, i, t, out)
        })
    }

    /// Split each element of `list` into its passes, one list per pass.
    fn list(&mut self, list: &DisplayList) -> Option<Vec<DisplayList>> {
        let mut passes: Vec<DisplayList> =
            (0..self.pass_count()).map(|_| DisplayList::new()).collect();
        for e in list.elements() {
            let Some(split) = self.element(e) else {
                if std::env::var_os("STET_CMYK_BLEND_WHY").is_some() {
                    eprintln!("cmyk_blend: falls back at {}", describe(e));
                }
                return None;
            };
            for (pass, e) in passes.iter_mut().zip(split) {
                if let Some(e) = e {
                    pass.push(e);
                }
            }
        }
        Some(passes)
    }

    /// An element as each pass draws it, `None` in a pass it writes no
    /// plate of.
    fn element(&mut self, e: &DisplayElement) -> Option<Vec<Option<DisplayElement>>> {
        use DisplayElement as E;
        match e {
            E::Clip { .. } | E::InitClip | E::ErasePage | E::Text { .. } | E::TextRun { .. } => {
                self.each_pass(|_| Some(e.clone()))
            }
            E::Fill { path, params } => {
                if params.transfer.has_functions() {
                    return None;
                }
                let paint = self.paint(
                    &params.color,
                    params.spot_color.as_ref(),
                    Source::of_icc(params.icc_color.as_ref(), params.rendering_intent),
                    Overprint {
                        overprint: params.overprint,
                        blend_mode: params.blend_mode,
                        painted_channels: params.painted_channels,
                        is_device_cmyk: params.is_device_cmyk,
                        overprint_mode: params.overprint_mode,
                        zero_knocks_out: !params.opm_paired,
                    },
                )?;
                self.each_pass(|p| {
                    Some(E::Fill {
                        path: path.clone(),
                        params: FillParams {
                            color: self.pass_color(&paint.ink, p),
                            overprint: false,
                            painted_channels: self.pass_mask(paint.painted, p)?,
                            blend_mode: self.pass_blend(params.blend_mode, p),
                            is_device_cmyk: false,
                            spot_color: None,
                            icc_color: None,
                            ..params.clone()
                        },
                    })
                })
            }
            E::Stroke { path, params } => {
                if params.transfer.has_functions() {
                    return None;
                }
                let paint = self.paint(
                    &params.color,
                    params.spot_color.as_ref(),
                    Source::of_icc(params.icc_color.as_ref(), params.rendering_intent),
                    Overprint {
                        overprint: params.overprint,
                        blend_mode: params.blend_mode,
                        painted_channels: params.painted_channels,
                        is_device_cmyk: params.is_device_cmyk,
                        overprint_mode: params.overprint_mode,
                        zero_knocks_out: !params.opm_paired,
                    },
                )?;
                self.each_pass(|p| {
                    Some(E::Stroke {
                        path: path.clone(),
                        params: StrokeParams {
                            color: self.pass_color(&paint.ink, p),
                            overprint: false,
                            painted_channels: self.pass_mask(paint.painted, p)?,
                            blend_mode: self.pass_blend(params.blend_mode, p),
                            is_device_cmyk: false,
                            spot_color: None,
                            icc_color: None,
                            ..params.clone()
                        },
                    })
                })
            }
            E::Image {
                sample_data,
                params,
            } => self.image(sample_data, params),
            E::AxialShading { params } => {
                if params.transfer.has_functions() {
                    return None;
                }
                let painted = self.sampled_painted(
                    shading_names(&params.color_space),
                    params.overprint && params.blend_mode == 0,
                )?;
                let stops = self.stops(
                    &params.color_stops,
                    &params.color_space,
                    params.rendering_intent,
                )?;
                self.each_pass(|p| {
                    Some(E::AxialShading {
                        params: AxialShadingParams {
                            color_stops: Arc::clone(&stops[p]),
                            color_space: ShadingColorSpace::DeviceRGB,
                            spot_tint_blend: false,
                            overprint: false,
                            painted_channels: self.pass_mask(painted, p)?,
                            blend_mode: self.pass_blend(params.blend_mode, p),
                            ..params.clone()
                        },
                    })
                })
            }
            E::RadialShading { params } => {
                if params.transfer.has_functions() {
                    return None;
                }
                let painted = self.sampled_painted(
                    shading_names(&params.color_space),
                    params.overprint && params.blend_mode == 0,
                )?;
                let stops = self.stops(
                    &params.color_stops,
                    &params.color_space,
                    params.rendering_intent,
                )?;
                self.each_pass(|p| {
                    Some(E::RadialShading {
                        params: RadialShadingParams {
                            color_stops: Arc::clone(&stops[p]),
                            color_space: ShadingColorSpace::DeviceRGB,
                            spot_tint_blend: false,
                            overprint: false,
                            painted_channels: self.pass_mask(painted, p)?,
                            blend_mode: self.pass_blend(params.blend_mode, p),
                            ..params.clone()
                        },
                    })
                })
            }
            E::MeshShading { params } => {
                if params.transfer.has_functions() {
                    return None;
                }
                let painted = self.sampled_painted(
                    shading_names(&params.color_space),
                    params.overprint && params.blend_mode == 0,
                )?;
                let mut passes: Vec<MeshShadingParams> = (0..self.pass_count())
                    .map(|p| MeshShadingParams {
                        color_space: ShadingColorSpace::DeviceRGB,
                        blend_mode: self.pass_blend(params.blend_mode, p),
                        ..params.clone()
                    })
                    .collect();
                for (i, t) in params.triangles.iter().enumerate() {
                    for (j, v) in [&t.v0, &t.v1, &t.v2].into_iter().enumerate() {
                        let ink = self.shading_ink(
                            &v.color,
                            &v.raw_components,
                            &v.raw_components,
                            &params.color_space,
                            params.rendering_intent,
                        )?;
                        for (p, pass) in passes.iter_mut().enumerate() {
                            let t = &mut pass.triangles[i];
                            let v = match j {
                                0 => &mut t.v0,
                                1 => &mut t.v1,
                                _ => &mut t.v2,
                            };
                            v.color = self.pass_color(&ink, p);
                        }
                    }
                }
                if let Some(lut) = &params.color_lut {
                    let luts = self.lut(
                        lut,
                        params.color_lut_components.as_deref().map(|v| &v[..]),
                        &params.color_space,
                        params.rendering_intent,
                    )?;
                    for (pass, lut) in passes.iter_mut().zip(luts) {
                        pass.color_lut = Some(lut);
                    }
                }
                Some(
                    passes
                        .into_iter()
                        .enumerate()
                        .map(|(p, params)| {
                            Some(E::MeshShading {
                                params: MeshShadingParams {
                                    overprint: false,
                                    painted_channels: self.pass_mask(painted, p)?,
                                    ..params
                                },
                            })
                        })
                        .collect(),
                )
            }
            E::PatchShading { params } => {
                if params.transfer.has_functions() {
                    return None;
                }
                let painted = self.sampled_painted(
                    shading_names(&params.color_space),
                    params.overprint && params.blend_mode == 0,
                )?;
                let mut passes: Vec<PatchShadingParams> = (0..self.pass_count())
                    .map(|p| PatchShadingParams {
                        color_space: ShadingColorSpace::DeviceRGB,
                        blend_mode: self.pass_blend(params.blend_mode, p),
                        ..params.clone()
                    })
                    .collect();
                for (i, patch) in params.patches.iter().enumerate() {
                    for (j, c) in patch.colors.iter().enumerate() {
                        let raw = &patch.raw_colors[j];
                        let ink = self.shading_ink(
                            c,
                            raw,
                            raw,
                            &params.color_space,
                            params.rendering_intent,
                        )?;
                        for (p, pass) in passes.iter_mut().enumerate() {
                            pass.patches[i].colors[j] = self.pass_color(&ink, p);
                        }
                    }
                }
                if let Some(lut) = &params.color_lut {
                    let luts = self.lut(
                        lut,
                        params.color_lut_components.as_deref().map(|v| &v[..]),
                        &params.color_space,
                        params.rendering_intent,
                    )?;
                    for (pass, lut) in passes.iter_mut().zip(luts) {
                        pass.color_lut = Some(lut);
                    }
                }
                Some(
                    passes
                        .into_iter()
                        .enumerate()
                        .map(|(p, params)| {
                            Some(E::PatchShading {
                                params: PatchShadingParams {
                                    overprint: false,
                                    painted_channels: self.pass_mask(painted, p)?,
                                    ..params
                                },
                            })
                        })
                        .collect(),
                )
            }
            E::PatternFill { params } => {
                let tiles = self.list(&params.tile)?;
                let under = match &params.underlying_color {
                    Some(c) => Some(self.process_ink(c, None)?),
                    None => None,
                };
                Some(
                    tiles
                        .into_iter()
                        .enumerate()
                        .map(|(p, tile)| {
                            Some(E::PatternFill {
                                params: Box::new(PatternFillParams {
                                    tile,
                                    underlying_color: under
                                        .as_ref()
                                        .map(|ink| self.pass_color(ink, p)),
                                    ..(**params).clone()
                                }),
                            })
                        })
                        .collect(),
                )
            }
            E::Group { elements, params } => {
                let p = GroupParams {
                    color_space: GroupColorSpace::Inherited,
                    ..params.clone()
                };
                Some(
                    self.list(elements)?
                        .into_iter()
                        .enumerate()
                        .map(|(pass, elements)| {
                            Some(E::Group {
                                elements,
                                params: GroupParams {
                                    blend_mode: self.pass_blend(p.blend_mode, pass),
                                    ..p.clone()
                                },
                            })
                        })
                        .collect(),
                )
            }
            E::OcgGroup {
                elements,
                visibility,
            } => Some(
                self.list(elements)?
                    .into_iter()
                    .map(|elements| {
                        Some(E::OcgGroup {
                            elements,
                            visibility: visibility.clone(),
                        })
                    })
                    .collect(),
            ),
            E::SoftMasked {
                mask,
                content,
                params,
                mask_cache,
            } => Some(
                self.list(content)?
                    .into_iter()
                    .map(|content| {
                        Some(E::SoftMasked {
                            mask: mask.clone(),
                            content,
                            params: params.clone(),
                            mask_cache: Arc::clone(mask_cache),
                        })
                    })
                    .collect(),
            ),
            _ => None,
        }
    }

    /// A shading's stops as each pass draws them.
    fn stops(
        &self,
        stops: &Arc<[ColorStop]>,
        space: &ShadingColorSpace,
        intent: u8,
    ) -> Option<Vec<Arc<[ColorStop]>>> {
        let mut passes: Vec<Vec<ColorStop>> = (0..self.pass_count())
            .map(|_| Vec::with_capacity(stops.len()))
            .collect();
        for s in stops.iter() {
            // A Separation or DeviceN stop keeps its tints beside the
            // alternate's CMYK.
            let ink = self.shading_ink(
                &s.color,
                &s.raw_components,
                &s.source_components,
                space,
                intent,
            )?;
            for (p, pass) in passes.iter_mut().enumerate() {
                pass.push(ColorStop {
                    color: self.pass_color(&ink, p),
                    ..s.clone()
                });
            }
        }
        Some(passes.into_iter().map(Into::into).collect())
    }

    /// A shading's colour table as each pass draws it.
    fn lut(
        &self,
        lut: &[DeviceColor],
        components: Option<&[Vec<f64>]>,
        space: &ShadingColorSpace,
        intent: u8,
    ) -> Option<Vec<Arc<Vec<DeviceColor>>>> {
        let mut passes: Vec<Vec<DeviceColor>> = (0..self.pass_count())
            .map(|_| Vec::with_capacity(lut.len()))
            .collect();
        for (i, c) in lut.iter().enumerate() {
            let comps = components
                .and_then(|v| v.get(i))
                .map_or(&[][..], |v| &v[..]);
            let ink = self.shading_ink(c, comps, comps, space, intent)?;
            for (p, pass) in passes.iter_mut().enumerate() {
                pass.push(self.pass_color(&ink, p));
            }
        }
        Some(passes.into_iter().map(Arc::new).collect())
    }

    fn image(
        &mut self,
        sample_data: &Arc<Vec<u8>>,
        params: &ImageParams,
    ) -> Option<Vec<Option<DisplayElement>>> {
        use DisplayElement as E;
        if params.transfer.has_functions() {
            return None;
        }
        // An image mask paints one colour.
        if let ImageColorSpace::Mask {
            color,
            polarity,
            spot_color,
        } = &params.color_space
        {
            let paint = self.paint(
                color,
                spot_color.as_ref(),
                None,
                Overprint {
                    overprint: params.overprint,
                    blend_mode: params.blend_mode,
                    painted_channels: params.painted_channels,
                    is_device_cmyk: params.is_device_cmyk,
                    overprint_mode: params.overprint_mode,
                    // An image mask's zeros leave what is under them, as
                    // on the RGB path.
                    zero_knocks_out: false,
                },
            )?;
            return self.each_pass(|p| {
                Some(E::Image {
                    sample_data: Arc::clone(sample_data),
                    params: ImageParams {
                        color_space: ImageColorSpace::Mask {
                            color: self.pass_color(&paint.ink, p),
                            polarity: *polarity,
                            spot_color: None,
                        },
                        overprint: false,
                        painted_channels: self.pass_mask(paint.painted, p)?,
                        blend_mode: self.pass_blend(params.blend_mode, p),
                        ..params.clone()
                    },
                })
            });
        }
        if params.bits_per_component != 8 {
            return None;
        }
        let painted = self.sampled_painted(
            image_names(&params.color_space),
            params.overprint && params.blend_mode == 0,
        )?;
        // Each pass's write mask, `None` for a pass the image leaves alone.
        let masks: Vec<Option<u8>> = (0..self.pass_count())
            .map(|p| self.pass_mask(painted, p))
            .collect();
        if masks.iter().all(Option::is_none) {
            return Some(masks.iter().map(|_| None).collect());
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
        // A Separation's or DeviceN's colorants each go on their plate.
        let named = self.image_targets(&params.color_space)?;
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
        let pass_count = self.pass_count();
        let pass_plates: Vec<[Option<usize>; 3]> =
            (0..pass_count).map(|p| self.pass_plates(p)).collect();
        let mut passes: Vec<Option<Vec<u8>>> =
            masks.iter().map(|m| m.map(|_| vec![0u8; n * 4])).collect();
        let mut ink = vec![0u8; self.plate_count()];
        for row in 0..h {
            for col in 0..w {
                let i = row * w + col;
                if shown[i * 4 + 3] == 0 {
                    continue;
                }
                ink.fill(0);
                if let Some((targets, tints)) = &named {
                    let tints = tints.at(&samples, i)?;
                    for (target, &t) in targets.iter().zip(tints) {
                        match target {
                            Target::Plate(p) => ink[*p] = t,
                            Target::All => ink.fill(t),
                            Target::Nowhere => {}
                        }
                    }
                } else {
                    let process: [u8; 4] = if let Some(ink) = &oi_ink {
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
                    ink[..4].copy_from_slice(&process);
                }
                for (pass, plates) in passes.iter_mut().zip(&pass_plates) {
                    let Some(pass) = pass else { continue };
                    let px = &mut pass[i * 4..i * 4 + 4];
                    for (v, plate) in px.iter_mut().zip(plates) {
                        *v = 255 - plate.map_or(0, |p| ink[p]);
                    }
                    px[3] = 255;
                }
            }
        }
        Some(
            passes
                .into_iter()
                .enumerate()
                .map(|(p, data)| {
                    Some(E::Image {
                        sample_data: Arc::new(data?),
                        params: ImageParams {
                            color_space: ImageColorSpace::PreconvertedRGBA,
                            bits_per_component: 8,
                            mask_color: None,
                            overprint: false,
                            painted_channels: masks[p]?,
                            jpeg: None,
                            blend_mode: self.pass_blend(params.blend_mode, p),
                            ..params.clone()
                        },
                    })
                })
                .collect(),
        )
    }

    /// Where a Separation or DeviceN image's colorants go, and where its
    /// tints are, directly or through an Indexed palette; `None` inside
    /// for any other image.
    fn image_targets<'s>(
        &self,
        cs: &'s ImageColorSpace,
    ) -> Option<Option<(Vec<Target>, ImageTints<'s>)>> {
        if !self.plates {
            return Some(None);
        }
        let (names, palette) = match cs {
            ImageColorSpace::Separation { name, .. } => (std::slice::from_ref(name), None),
            ImageColorSpace::DeviceN { names, .. } => (&names[..], None),
            ImageColorSpace::Indexed {
                base,
                hival,
                lookup,
            } => match base.as_ref() {
                ImageColorSpace::Separation { name, .. } => {
                    (std::slice::from_ref(name), Some((lookup, *hival)))
                }
                ImageColorSpace::DeviceN { names, .. } => (&names[..], Some((lookup, *hival))),
                _ => return Some(None),
            },
            _ => return Some(None),
        };
        let targets = names
            .iter()
            .map(|n| self.target(n))
            .collect::<Option<Vec<_>>>()?;
        let tints = ImageTints {
            count: names.len(),
            palette: palette.map(|(lookup, hival)| (&lookup[..], hival as usize)),
        };
        Some(Some((targets, tints)))
    }
}

/// Where a Separation or DeviceN image's tints are.
struct ImageTints<'a> {
    /// Colorants per sample.
    count: usize,
    /// An Indexed image's palette and highest index.
    palette: Option<(&'a [u8], usize)>,
}

impl ImageTints<'_> {
    /// The 8-bit tints of pixel `i`.
    fn at<'s>(&'s self, samples: &'s [u8], i: usize) -> Option<&'s [u8]> {
        match self.palette {
            Some((lookup, hival)) => {
                let idx = (*samples.get(i)? as usize).min(hival);
                lookup.get(idx * self.count..(idx + 1) * self.count)
            }
            None => samples.get(i * self.count..(i + 1) * self.count),
        }
    }
}

/// A tint table's output with input `i` at `t` and the rest at zero.
fn lookup_one(table: &TintLookupTable, i: usize, t: f32, out: &mut [f32]) {
    if table.num_inputs == 1 {
        table.lookup_1d(t, out);
        return;
    }
    let mut inputs = vec![0.0; table.num_inputs as usize];
    if let Some(v) = inputs.get_mut(i) {
        *v = t;
    }
    table.lookup_nd(&inputs, out);
}

/// A shading's sampled CMYK tint transform with input `i` at `t` and the
/// rest at zero. The grid's first input varies slowest.
fn sample_one(f: &SpotTintFunction, i: usize, t: f32, out: &mut [f32]) {
    let n = f.samples_per_dim;
    let d = f.input_dim;
    if n < 2 || i >= d {
        return;
    }
    let stride = n.pow((d - 1 - i) as u32);
    let x = t.clamp(0.0, 1.0) as f64 * (n - 1) as f64;
    let j = (x as usize).min(n - 2);
    let frac = x - j as f64;
    let at = |j: usize, c: usize| {
        f.cmyk_samples
            .get(j * stride * 4 + c)
            .copied()
            .unwrap_or(0.0)
    };
    for (c, v) in out.iter_mut().take(4).enumerate() {
        *v = (at(j, c) * (1.0 - frac) + at(j + 1, c) * frac) as f32;
    }
}

/// The process plates an overprinting process paint writes, as a
/// `CMYK_*` set; `None` for a spot colour that reached here without its
/// colorants. Overprint mode 1 applies to DeviceCMYK alone (§11.7.4.5): a
/// colour in any other space, DeviceGray included, writes all four process
/// plates, and only the spot plates keep their ink (GWG 3.0's "50% gray
/// over CMYK" and "over spot").
fn process_overprint(op: Overprint, color: &DeviceColor) -> Option<u8> {
    // In a CMYK page group the reader gives a DeviceGray colour as the
    // DeviceCMYK `0 0 0 1−g` painting K alone, which keeps a spot under it
    // on the RGB path; here the spot has its own plate.
    if op.is_device_cmyk && op.painted_channels == CMYK_K {
        return Some(CMYK_ALL);
    }
    Some(if op.is_device_cmyk {
        let named = if op.painted_channels != 0 {
            op.painted_channels
        } else {
            CMYK_ALL
        };
        if op.overprint_mode == 1 {
            // A zero component leaves its plate alone (§11.7.4.5).
            let (c, m, y, k) = color.native_cmyk.unwrap_or((0.0, 0.0, 0.0, 0.0));
            let nonzero = named
                & [(c, CMYK_C), (m, CMYK_M), (y, CMYK_Y), (k, CMYK_K)]
                    .iter()
                    .filter(|(v, _)| *v > 0.0)
                    .fold(0, |s, (_, bit)| s | bit);
            if nonzero == 0 && op.zero_knocks_out {
                named
            } else {
                nonzero
            }
        } else {
            named
        }
    } else if op.painted_channels != 0 {
        op.painted_channels
    } else if color.native_cmyk.is_some() && color.process_cmyk.is_some() {
        return None;
    } else {
        CMYK_ALL
    })
}

/// Merge the passes' premultiplied pixels into `out` (RGBA, as
/// [`finish_page_pixels`] leaves it). Each pass composited its
/// complements over nothing, so where it has `(P, a)` the ink is `a − P`:
/// the complement composited over the paper's zero ink. Each spot's ink
/// then adds its process equivalent at that tint to C, M, Y and K, up to
/// full ink, as Ghostscript composites spots it simulates.
pub(super) fn merge(
    cmy: &[u8],
    k: &[u8],
    spots: &[&[u8]],
    equivalents: &[[[u8; 4]; 256]],
    out: &mut [u8],
    icc: Option<&IccCache>,
    page_background: PageBackground,
) {
    let n = out.len() / 4;
    let transparent = page_background.is_transparent();
    let mut ink = vec![0u8; n * 4];
    let mut alpha = vec![255u8; if transparent { n } else { 0 }];
    for i in 0..n {
        let (v, a) = pixel_ink(cmy, k, spots, equivalents, i, transparent);
        if transparent {
            alpha[i] = a;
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

/// Whether anything on the page overprints, inside groups, soft-masked
/// content and pattern tiles too. Overprint is simulated only under
/// Normal.
fn overprints(list: &DisplayList) -> bool {
    use DisplayElement as E;
    list.elements().iter().any(|e| match e {
        E::Fill { params, .. } => params.overprint && params.blend_mode == 0,
        E::Stroke { params, .. } => params.overprint && params.blend_mode == 0,
        E::Image { params, .. } => params.overprint && params.blend_mode == 0,
        E::AxialShading { params } => params.overprint && params.blend_mode == 0,
        E::RadialShading { params } => params.overprint && params.blend_mode == 0,
        E::MeshShading { params } => params.overprint && params.blend_mode == 0,
        E::PatchShading { params } => params.overprint && params.blend_mode == 0,
        E::Group { elements, .. } | E::OcgGroup { elements, .. } => overprints(elements),
        E::SoftMasked { content, .. } => overprints(content),
        E::PatternFill { params } => overprints(&params.tile),
        _ => false,
    })
}

/// Pixel `i`'s C, M, Y and K ink from the passes, and its coverage.
fn pixel_ink(
    cmy: &[u8],
    k: &[u8],
    spots: &[&[u8]],
    equivalents: &[[[u8; 4]; 256]],
    i: usize,
    transparent: bool,
) -> ([u8; 4], u8) {
    let p = &cmy[i * 4..i * 4 + 4];
    let q = &k[i * 4..i * 4 + 4];
    // Where there is no paper, the ink shows at the coverage of any pass,
    // and each plate's is that coverage's share.
    let a = if transparent {
        spots
            .iter()
            .fold(p[3].max(q[3]), |a, s| a.max(s[i * 4 + 3]))
    } else {
        255
    };
    let unpremultiply = |x: u8| {
        if a > 0 && a < 255 {
            ((x as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8
        } else {
            x
        }
    };
    let mut v = [
        p[3].saturating_sub(p[0]),
        p[3].saturating_sub(p[1]),
        p[3].saturating_sub(p[2]),
        q[3].saturating_sub(q[0]),
    ]
    .map(unpremultiply);
    for (s, table) in equivalents.iter().enumerate() {
        let px = &spots[s / 3][i * 4..i * 4 + 4];
        let tint = unpremultiply(px[3].saturating_sub(px[s % 3]));
        for (v, add) in v.iter_mut().zip(table[tint as usize]) {
            *v = v.saturating_add(add);
        }
    }
    (v, a)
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

#[cfg(test)]
mod tests {
    use super::*;
    use stet_graphics::device::TintLookupTable;

    const SIZE: u32 = 20;

    fn square() -> PsPath {
        let mut path = PsPath::new();
        let s = SIZE as f64;
        path.segments.push(PathSegment::MoveTo(0.0, 0.0));
        path.segments.push(PathSegment::LineTo(s, 0.0));
        path.segments.push(PathSegment::LineTo(s, s));
        path.segments.push(PathSegment::LineTo(0.0, s));
        path.segments.push(PathSegment::ClosePath);
        path
    }

    /// A DeviceCMYK fill of the whole page.
    fn cmyk(c: f64, m: f64, y: f64, k: f64, overprint: bool, opm: i32) -> DisplayElement {
        DisplayElement::Fill {
            path: square(),
            params: FillParams {
                color: DeviceColor::from_cmyk(c, m, y, k),
                is_device_cmyk: true,
                painted_channels: CMYK_ALL,
                overprint,
                overprint_mode: opm,
                opm_paired: true,
                ..FillParams::default()
            },
        }
    }

    /// A Separation fill of the whole page in `name`, whose tint
    /// transform runs from no ink to `alt` along `shape` (sampled at 0,
    /// ½ and 1, so ½ gives `shape[1]` of `alt`).
    fn sep_shaped(
        name: &str,
        alt: [f32; 4],
        shape: [f32; 3],
        tint: f64,
        overprint: bool,
        blend_mode: u8,
        alpha: f64,
    ) -> DisplayElement {
        let data = shape.iter().flat_map(|s| alt.map(|v| v * s)).collect();
        let tint_table = Arc::new(TintLookupTable {
            num_inputs: 1,
            num_outputs: 4,
            samples_per_dim: 3,
            data,
        });
        let f = |i: usize| alt[i] as f64 * tint;
        let mut color = DeviceColor::from_cmyk(f(0), f(1), f(2), f(3));
        color.process_cmyk = Some((0.0, 0.0, 0.0, 0.0));
        DisplayElement::Fill {
            path: square(),
            params: FillParams {
                color,
                spot_color: Some(SpotColor {
                    tint_values: vec![tint],
                    color_space: SpotColorSpace::Separation {
                        name: name.as_bytes().to_vec(),
                        alt: SimpleColorSpace::DeviceCMYK,
                        tint_table,
                    },
                }),
                overprint,
                overprint_mode: 1,
                blend_mode,
                alpha,
                ..FillParams::default()
            },
        }
    }

    /// Spot A of the Ghostscript probe: `.4 .6 0 0` at full tint.
    const SPOT_A: [f32; 4] = [0.4, 0.6, 0.0, 0.0];
    /// Spot B: `0 .3 .5 0`.
    const SPOT_B: [f32; 4] = [0.0, 0.3, 0.5, 0.0];
    const LINEAR: [f32; 3] = [0.0, 0.5, 1.0];

    fn sep(name: &str, alt: [f32; 4], tint: f64, overprint: bool) -> DisplayElement {
        sep_shaped(name, alt, LINEAR, tint, overprint, 0, 1.0)
    }

    /// A DeviceCMYK fill with a blend mode and opacity.
    fn cmyk_blended(c: f64, m: f64, y: f64, k: f64, blend_mode: u8, alpha: f64) -> DisplayElement {
        let DisplayElement::Fill { path, params } = cmyk(c, m, y, k, false, 0) else {
            unreachable!()
        };
        DisplayElement::Fill {
            path,
            params: FillParams {
                blend_mode,
                alpha,
                ..params
            },
        }
    }

    /// The C, M, Y and K ink in the middle of a page split and merged,
    /// before the profile.
    fn page_ink(elements: Vec<DisplayElement>) -> [u8; 4] {
        let icc = IccCache::new();
        let planes = split(&list(elements), &icc).expect("the page splits");
        let layers = LayerSet::new();
        let render = |pass: &DisplayList, plane: bool| {
            let role = ListRole::Pass { cmy_plane: plane };
            let prep = BandPrep::with_role(pass, 72.0, &icc, &layers, role);
            prep.render_band(SIZE, SIZE, SIZE, 0, 72.0, Some(&icc), false, &layers)
        };
        let cmy = render(&planes.cmy, true);
        let k = render(&planes.k, false);
        let spots: Vec<Pixmap> = planes.spots.iter().map(|s| render(s, true)).collect();
        let spots: Vec<&[u8]> = spots.iter().map(|p| p.data()).collect();
        let i = ((SIZE / 2) * SIZE + SIZE / 2) as usize;
        let (ink, _) = pixel_ink(cmy.data(), k.data(), &spots, &planes.equivalents, i, false);
        ink
    }

    /// An overprinting paint that writes no plate (OPM 1, all zero), which
    /// makes the page one that simulates overprint, and so gives its spots
    /// plates, as on the Ghostscript probe page.
    fn overprinting() -> DisplayElement {
        cmyk(0.0, 0.0, 0.0, 0.0, true, 1)
    }

    fn assert_ink(got: [u8; 4], want: [u8; 4], what: &str) {
        assert!(
            got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 1),
            "{what}: got {got:?}, Ghostscript {want:?}"
        );
    }

    fn list(elements: Vec<DisplayElement>) -> DisplayList {
        let mut list = DisplayList::new();
        for e in elements {
            list.push(e);
        }
        list
    }

    /// The C, M and Y ink at the middle of a pass rendered as the CMY pass
    /// (`cmy_plane`) or as an ordinary list.
    fn cmy_ink(pass: &DisplayList, icc: &IccCache, cmy_plane: bool) -> [u8; 3] {
        let layers = LayerSet::new();
        let role = if cmy_plane {
            ListRole::Pass { cmy_plane }
        } else {
            ListRole::Page
        };
        let prep = BandPrep::with_role(pass, 72.0, icc, &layers, role);
        let pixmap = prep.render_band(SIZE, SIZE, SIZE, 0, 72.0, Some(icc), false, &layers);
        let i = ((SIZE / 2) * SIZE + SIZE / 2) as usize * 4;
        let p = &pixmap.data()[i..i + 4];
        [p[3] - p[0], p[3] - p[1], p[3] - p[2]]
    }

    /// OPM 1 leaves a zero component's plate alone: `0 .5 0 0 k` over
    /// cyan writes magenta and keeps the cyan, which the CMY pass does
    /// through the paint's write mask.
    #[test]
    fn an_overprint_writes_only_its_plates() {
        let icc = IccCache::new();
        let page = list(vec![
            cmyk(0.8, 0.0, 0.0, 0.0, false, 0),
            cmyk(0.0, 0.5, 0.0, 0.0, true, 1),
        ]);
        let planes = split(&page, &icc).expect("the page splits");
        let [_, DisplayElement::Fill { params, .. }] = planes.cmy.elements() else {
            panic!("both fills are in the CMY pass");
        };
        assert_eq!(params.painted_channels, CMYK_M);
        assert_eq!(planes.k.elements().len(), 1, "the magenta paints no K");

        let [c, m, y] = cmy_ink(&planes.cmy, &icc, true);
        assert!(c.abs_diff(204) <= 1, "cyan kept: {c}");
        assert!(m.abs_diff(128) <= 1, "magenta painted: {m}");
        assert_eq!(y, 0);

        // Outside the CMY pass the plates mean nothing, and every channel
        // is written.
        let [c, ..] = cmy_ink(&planes.cmy, &icc, false);
        assert_eq!(c, 0, "an ordinary list writes the cyan channel");
    }

    /// A paint that writes all of C, M and Y needs no mask.
    #[test]
    fn a_paint_writing_every_plate_carries_no_mask() {
        let icc = IccCache::new();
        let page = list(vec![
            cmyk(0.8, 0.0, 0.0, 0.0, false, 0),
            cmyk(0.1, 0.5, 0.2, 0.0, true, 1),
        ]);
        let planes = split(&page, &icc).expect("the page splits");
        let [_, DisplayElement::Fill { params, .. }] = planes.cmy.elements() else {
            panic!("both fills are in the CMY pass");
        };
        assert_eq!(params.painted_channels, 0);
    }

    /// Each spot is a plate of its own, and the merge adds its process
    /// equivalent to the process ink. The inks are those Ghostscript
    /// gives with `-dOverprint=/simulate` on the same paints (`tiff32nc`).
    #[test]
    fn a_spot_keeps_its_own_plate() {
        let cyan = || cmyk(0.5, 0.0, 0.0, 0.0, false, 0);
        assert_ink(
            page_ink(vec![cyan(), sep("A", SPOT_A, 1.0, true)]),
            [229, 153, 0, 0],
            "a spot overprinting cyan adds to it",
        );
        assert_ink(
            page_ink(vec![overprinting(), cyan(), sep("A", SPOT_A, 1.0, false)]),
            [102, 153, 0, 0],
            "a spot without overprint knocks the cyan out",
        );
        assert_ink(
            page_ink(vec![
                sep("A", SPOT_A, 1.0, false),
                cmyk(0.0, 0.0, 0.5, 0.0, true, 1),
            ]),
            [102, 153, 128, 0],
            "a process overprint keeps the spot",
        );
        assert_ink(
            page_ink(vec![
                sep("A", SPOT_A, 0.5, false),
                sep("B", SPOT_B, 0.5, true),
            ]),
            [51, 115, 64, 0],
            "two spots overprinting add",
        );
    }

    /// Spots blend per plate under the separable modes, and with Normal
    /// under the non-separable ones. (The pages overprint, so their spots
    /// have plates.)
    #[test]
    fn a_spot_blends_on_its_plate() {
        assert_ink(
            page_ink(vec![
                overprinting(),
                sep("A", SPOT_A, 0.5, false),
                sep_shaped("A", SPOT_A, LINEAR, 0.5, false, 1, 1.0),
            ]),
            [76, 115, 0, 0],
            "Multiply of two half tints is three quarters",
        );
        assert_ink(
            page_ink(vec![
                overprinting(),
                sep("A", SPOT_A, 1.0, false),
                cmyk_blended(0.5, 0.0, 0.0, 0.0, 1, 1.0),
            ]),
            [229, 153, 0, 0],
            "Multiply of cyan keeps the spot under it",
        );
        assert_ink(
            page_ink(vec![
                overprinting(),
                sep("B", SPOT_B, 1.0, false),
                sep_shaped("A", SPOT_A, LINEAR, 0.5, false, 15, 1.0),
            ]),
            [51, 77, 0, 0],
            "Luminosity is Normal on the spot plates",
        );
        assert_ink(
            page_ink(vec![
                overprinting(),
                cmyk(0.5, 0.0, 0.0, 0.0, false, 0),
                sep_shaped("A", SPOT_A, LINEAR, 1.0, false, 0, 0.5),
            ]),
            [115, 77, 0, 0],
            "a half-opaque spot over cyan",
        );
    }

    /// A spot's process equivalent follows its tint transform, where
    /// Ghostscript scales the full tint's (decided 2026-12-08): a spot
    /// looks the same whether or not its page composites in CMYK.
    #[test]
    fn a_spot_converts_through_its_tint_transform() {
        assert_ink(
            page_ink(vec![
                overprinting(),
                sep_shaped("C", SPOT_A, [0.0, 0.25, 1.0], 0.5, false, 0, 1.0),
            ]),
            [26, 38, 0, 0],
            "a squared tint transform at a half",
        );
    }

    /// On a page where nothing overprints a spot has no plate: it is its
    /// alternate's colour, blended in CMYK, as Ghostscript shows it. So a
    /// Multiply of two half tints of `.4 .6 0 0` is the alternates'
    /// Multiply, not three quarters of the spot.
    #[test]
    fn without_overprint_a_spot_is_its_alternate() {
        let icc = IccCache::new();
        let page = list(vec![
            sep("A", SPOT_A, 0.5, false),
            sep_shaped("A", SPOT_A, LINEAR, 0.5, false, 1, 1.0),
        ]);
        let planes = split(&page, &icc).expect("the page splits");
        assert!(planes.spots.is_empty());
        assert!(planes.equivalents.is_empty());
        assert_ink(
            page_ink(page.elements().to_vec()),
            [92, 130, 0, 0],
            "1 − .8², 1 − .7²",
        );
    }

    /// Spots fill passes three at a time, in the order the page names them.
    #[test]
    fn a_fourth_spot_starts_a_second_pass() {
        let icc = IccCache::new();
        let page = list(vec![
            sep("A", SPOT_A, 1.0, false),
            sep("B", SPOT_B, 1.0, false),
            sep("C", SPOT_A, 1.0, false),
            sep("D", SPOT_B, 0.5, true),
        ]);
        let planes = split(&page, &icc).expect("the page splits");
        assert_eq!(planes.spots.len(), 2);
        assert_eq!(planes.equivalents.len(), 4);
        // The overprinting D writes only its own plate, the first of the
        // second spot pass, and none of the first. That pass has no plate
        // in its other channels, so D needs no mask there.
        assert_eq!(planes.spots[0].elements().len(), 3);
        let [.., DisplayElement::Fill { params, .. }] = planes.spots[1].elements() else {
            panic!("D is in the second spot pass");
        };
        assert_eq!(params.painted_channels, 0);
        assert_eq!(planes.spots[1].elements().len(), 4);
        assert_ink(
            page_ink(page.elements().to_vec()),
            [102, 191, 64, 0],
            "C over B over A, with D's half tint added",
        );
    }

    /// An overprinting DeviceGray paint writes all four process plates
    /// (overprint mode 1 is DeviceCMYK's alone) and leaves a spot's: GWG
    /// 3.0's "50% gray over CMYK" hides its cross, "over spot" keeps the
    /// spot.
    #[test]
    fn an_overprinting_gray_writes_every_process_plate() {
        // As the reader gives `.5 g` in a CMYK page group.
        let gray = || DisplayElement::Fill {
            path: square(),
            params: FillParams {
                color: DeviceColor::from_cmyk(0.0, 0.0, 0.0, 0.5),
                is_device_cmyk: true,
                painted_channels: CMYK_K,
                overprint: true,
                overprint_mode: 1,
                ..FillParams::default()
            },
        };
        assert_ink(
            page_ink(vec![cmyk(0.5, 0.0, 1.0, 0.5, false, 0), gray()]),
            [0, 0, 0, 128],
            "gray over CMYK",
        );
        assert_ink(
            page_ink(vec![sep("A", SPOT_A, 1.0, false), gray()]),
            [102, 153, 0, 128],
            "gray over a spot",
        );
    }

    /// `None` paints nothing, and `All` paints every plate, spots too.
    #[test]
    fn none_paints_nothing_and_all_paints_every_plate() {
        assert_ink(
            page_ink(vec![
                cmyk(0.5, 0.0, 0.0, 0.0, false, 0),
                sep("None", SPOT_A, 1.0, false),
            ]),
            [128, 0, 0, 0],
            "None leaves the cyan",
        );
        assert_ink(
            page_ink(vec![
                overprinting(),
                sep("A", SPOT_A, 0.5, false),
                sep("All", [1.0; 4], 0.2, false),
            ]),
            [51 + 20, 51 + 31, 51, 51],
            "All at .2 on the process plates and on spot A",
        );
    }

    /// An image of one sample over the whole page.
    fn image(
        color_space: ImageColorSpace,
        bits_per_component: u8,
        sample: Vec<u8>,
        overprint: bool,
        overprint_mode: i32,
        is_device_cmyk: bool,
    ) -> DisplayElement {
        let s = SIZE as f64;
        DisplayElement::Image {
            sample_data: Arc::new(sample),
            params: ImageParams {
                width: 1,
                height: 1,
                color_space,
                bits_per_component,
                ctm: Matrix::new(s, 0.0, 0.0, s, 0.0, 0.0),
                image_matrix: Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 1.0),
                interpolate: false,
                mask_color: None,
                alpha: 1.0,
                blend_mode: 0,
                overprint,
                overprint_mode,
                opm_paired: false,
                painted_channels: CMYK_ALL,
                is_device_cmyk,
                alpha_is_shape: false,
                rendering_intent: 0,
                transfer: Default::default(),
                jpeg: None,
            },
        }
    }

    /// A DeviceCMYK image of one sample, `cmyk`.
    fn cmyk_image(cmyk: [f64; 4], overprint: bool, overprint_mode: i32) -> DisplayElement {
        let sample = cmyk.map(|v| (v * 255.0).round() as u8).to_vec();
        image(
            ImageColorSpace::DeviceCMYK,
            8,
            sample,
            overprint,
            overprint_mode,
            false,
        )
    }

    /// An axial shading of one colour over the whole page.
    fn axial(space: ShadingColorSpace, stop: ColorStop, overprint: bool) -> DisplayElement {
        DisplayElement::AxialShading {
            params: AxialShadingParams {
                x0: 0.0,
                y0: 0.0,
                x1: SIZE as f64,
                y1: 0.0,
                color_stops: vec![
                    stop.clone(),
                    ColorStop {
                        position: 1.0,
                        ..stop
                    },
                ]
                .into(),
                extend_start: true,
                extend_end: true,
                ctm: Matrix::identity(),
                bbox: None,
                color_space: space,
                overprint,
                overprint_mode: 1,
                painted_channels: 0,
                alpha: 1.0,
                blend_mode: 0,
                alpha_is_shape: false,
                spot_tint_blend: false,
                rendering_intent: 0,
                transfer: Default::default(),
            },
        }
    }

    /// A DeviceCMYK axial shading of one colour.
    fn cmyk_axial(cmyk: [f64; 4], overprint: bool) -> DisplayElement {
        let [c, m, y, k] = cmyk;
        let stop = ColorStop {
            position: 0.0,
            color: DeviceColor::from_cmyk(c, m, y, k),
            raw_components: cmyk.to_vec(),
            source_components: Vec::new(),
        };
        axial(ShadingColorSpace::DeviceCMYK, stop, overprint)
    }

    /// An axial shading of spot `name` at one tint, its tint transform
    /// running linearly from no ink to `alt`.
    fn sep_axial(name: &str, alt: [f32; 4], tint: f64, overprint: bool) -> DisplayElement {
        let alt = alt.map(f64::from);
        let at = alt.map(|v| v * tint);
        let stop = ColorStop {
            position: 0.0,
            color: DeviceColor::from_cmyk(at[0], at[1], at[2], at[3]),
            raw_components: at.to_vec(),
            source_components: vec![tint],
        };
        let space = ShadingColorSpace::Separation {
            name: name.as_bytes().to_vec(),
            alternate: SimpleColorSpace::DeviceCMYK,
            tint_function: SpotTintFunction {
                input_dim: 1,
                samples_per_dim: 2,
                cmyk_samples: Arc::new([[0.0; 4], alt].concat()),
            },
        };
        axial(space, stop, overprint)
    }

    /// Overprint mode 1 leaves sampled colour alone: an overprinting
    /// DeviceCMYK image writes all four process plates, zero samples
    /// included, and keeps a spot under it (Ghostscript's probe, and ISO
    /// 32000-1 §11.7.4.5).
    #[test]
    fn an_overprinting_image_writes_the_process_plates() {
        assert_ink(
            page_ink(vec![
                cmyk(0.0, 0.0, 0.5, 0.0, false, 0),
                cmyk_image([0.5, 0.0, 0.0, 0.0], true, 1),
            ]),
            [128, 0, 0, 0],
            "cyan image over yellow, OPM 1",
        );
        assert_ink(
            page_ink(vec![
                sep("A", SPOT_A, 1.0, false),
                cmyk_image([0.5, 0.0, 0.0, 0.0], true, 1),
            ]),
            [128 + 102, 153, 0, 0],
            "cyan image over spot A",
        );
        assert_ink(
            page_ink(vec![
                cmyk(0.0, 0.0, 0.5, 0.0, false, 0),
                sep("A", SPOT_A, 1.0, true),
                cmyk_image([0.0; 4], true, 1),
            ]),
            [102, 153, 0, 0],
            "a zero image clears the yellow and keeps spot A",
        );
    }

    /// A stencil mask paints the current colour, so a CMYK one follows
    /// overprint mode 1 as a fill does.
    #[test]
    fn a_cmyk_image_mask_follows_overprint_mode() {
        let mask = |opm| {
            image(
                ImageColorSpace::Mask {
                    color: DeviceColor::from_cmyk(0.5, 0.0, 0.0, 0.0),
                    polarity: false,
                    spot_color: None,
                },
                1,
                vec![0],
                true,
                opm,
                true,
            )
        };
        assert_ink(
            page_ink(vec![cmyk(0.0, 0.0, 0.5, 0.0, false, 0), mask(1)]),
            [128, 0, 128, 0],
            "cyan mask over yellow, OPM 1",
        );
        assert_ink(
            page_ink(vec![cmyk(0.0, 0.0, 0.5, 0.0, false, 0), mask(0)]),
            [128, 0, 0, 0],
            "cyan mask over yellow, OPM 0",
        );
    }

    /// An overprinting spot shading writes its own plate alone and leaves
    /// the process passes out; a process one writes all four process
    /// plates whatever its overprint mode, and keeps a spot.
    #[test]
    fn an_overprinting_shading_writes_the_plates_it_names() {
        let icc = IccCache::new();
        let page = || {
            vec![
                cmyk(0.5, 0.0, 0.0, 0.0, false, 0),
                sep("A", SPOT_A, 1.0, true),
                sep_axial("B", SPOT_B, 1.0, true),
            ]
        };
        let planes = split(&list(page()), &icc).expect("the page splits");
        assert_eq!(planes.cmy.elements().len(), 1, "no shading on the CMY pass");
        assert_eq!(planes.k.elements().len(), 1, "no shading on the K pass");
        let [_, _, DisplayElement::AxialShading { params }] = planes.spots[0].elements() else {
            panic!("the shading is on the spots' pass");
        };
        // Spot A is the pass's first channel, B its second, and the third
        // carries no plate.
        assert_eq!(params.painted_channels, CMYK_M | CMYK_Y, "it leaves spot A");

        assert_ink(
            page_ink(page()),
            [128 + 102, 153 + 77, 128, 0],
            "spot B shading over spot A over cyan",
        );
        assert_ink(
            page_ink(vec![
                overprinting(),
                cmyk(0.5, 0.0, 0.0, 0.0, false, 0),
                sep_axial("B", SPOT_B, 1.0, false),
            ]),
            [0, 77, 128, 0],
            "spot B shading knocking out cyan",
        );
        assert_ink(
            page_ink(vec![
                cmyk(0.0, 0.0, 0.5, 0.0, false, 0),
                cmyk_axial([0.5, 0.0, 0.0, 0.0], true),
            ]),
            [128, 0, 0, 0],
            "cyan shading over yellow, OPM 1",
        );
        assert_ink(
            page_ink(vec![
                sep("A", SPOT_A, 1.0, true),
                cmyk_axial([0.0, 0.0, 0.5, 0.0], true),
            ]),
            [102, 153, 128, 0],
            "yellow shading over spot A",
        );
    }

    // ISO 32000-1 §11.3 computed in CMYK. Normal compositing and the
    // separable blend functions act on each plate alone, so the expected
    // inks below are worked per plate in ink, where a blend function
    // `B(cb, cs)` applies to the complements (§11.3.5).

    /// A 0–1 ink as the 8-bit plates hold it.
    fn ink8(ink: [f64; 4]) -> [u8; 4] {
        ink.map(|v| (v * 255.0).round() as u8)
    }

    /// `got` within `tolerance` levels of every plate of `want`.
    fn assert_ink_near(got: [u8; 4], want: [f64; 4], tolerance: u8, what: &str) {
        let want = ink8(want);
        assert!(
            got.iter()
                .zip(want)
                .all(|(g, w)| g.abs_diff(w) <= tolerance),
            "{what}: got {got:?}, the formula gives {want:?}"
        );
    }

    /// `backdrop` with `source` over it at opacity `alpha`, in ink.
    fn over(backdrop: [f64; 4], source: [f64; 4], alpha: f64) -> [f64; 4] {
        std::array::from_fn(|i| alpha * source[i] + (1.0 - alpha) * backdrop[i])
    }

    fn fill(ink: [f64; 4]) -> DisplayElement {
        let [c, m, y, k] = ink;
        cmyk(c, m, y, k, false, 0)
    }

    fn fill_with(ink: [f64; 4], blend_mode: u8, alpha: f64) -> DisplayElement {
        let [c, m, y, k] = ink;
        cmyk_blended(c, m, y, k, blend_mode, alpha)
    }

    fn group(
        elements: Vec<DisplayElement>,
        isolated: bool,
        knockout: bool,
        alpha: f64,
    ) -> DisplayElement {
        let s = SIZE as f64;
        DisplayElement::Group {
            elements: list(elements),
            params: GroupParams {
                bbox: [0.0, 0.0, s, s],
                isolated,
                knockout,
                blend_mode: 0,
                alpha,
                color_space: GroupColorSpace::Inherited,
            },
        }
    }

    /// The inks of the compositing tests, a different mix in each plate.
    const PAGE: [f64; 4] = [0.0, 0.6, 0.2, 0.1];
    const INK_A: [f64; 4] = [0.5, 0.0, 0.4, 0.0];
    const INK_B: [f64; 4] = [0.2, 0.3, 0.0, 0.5];

    /// PDF blend modes by number.
    const MULTIPLY: u8 = 1;
    const SCREEN: u8 = 2;
    const DARKEN: u8 = 4;
    const HUE: u8 = 12;
    const SATURATION: u8 = 13;
    const COLOR: u8 = 14;
    const LUMINOSITY: u8 = 15;

    /// A page takes the path when its group is DeviceCMYK and something
    /// on it is transparent, and only then.
    #[test]
    fn a_cmyk_page_group_with_transparency_takes_the_path() {
        let page = |cs, elements| {
            let mut page = list(elements);
            page.set_page_group_color_space(cs);
            takes_cmyk_path(&page)
        };
        let cmyk = GroupColorSpace::DeviceCMYK;
        assert!(page(cmyk, vec![fill_with(INK_A, 0, 0.5)]), "alpha");
        assert!(
            page(cmyk, vec![fill_with(INK_A, MULTIPLY, 1.0)]),
            "a blend mode"
        );
        assert!(
            page(cmyk, vec![group(vec![fill(INK_A)], true, false, 0.5)]),
            "a group's alpha"
        );
        assert!(!page(cmyk, vec![fill(INK_A)]), "nothing transparent");
        assert!(
            !page(GroupColorSpace::DeviceRGB, vec![fill_with(INK_A, 0, 0.5)]),
            "an RGB page group"
        );
        assert!(
            !page(GroupColorSpace::Inherited, vec![fill_with(INK_A, 0, 0.5)]),
            "no page group"
        );
    }

    /// A DeviceCMYK paint's plates are its ink.
    #[test]
    fn a_cmyk_fill_is_its_ink() {
        assert_ink_near(
            page_ink(vec![fill([0.2, 0.4, 0.6, 0.8])]),
            [0.2, 0.4, 0.6, 0.8],
            0,
            "fill",
        );
    }

    /// Opacity mixes inks, over paper and over another ink (the `3934`
    /// panel).
    #[test]
    fn opacity_mixes_the_inks() {
        assert_ink_near(
            page_ink(vec![fill_with(INK_B, 0, 0.22)]),
            over([0.0; 4], INK_B, 0.22),
            1,
            "over paper",
        );
        assert_ink_near(
            page_ink(vec![fill(PAGE), fill_with(INK_B, 0, 0.22)]),
            over(PAGE, INK_B, 0.22),
            1,
            "over a fill",
        );
    }

    /// The separable modes blend complements: Multiply adds ink as
    /// `1 − (1 − b)(1 − s)`, Screen keeps only what both have, Darken
    /// takes the more ink.
    #[test]
    fn the_separable_modes_blend_the_complements() {
        let each =
            |f: fn(f64, f64) -> f64| -> [f64; 4] { std::array::from_fn(|i| f(PAGE[i], INK_B[i])) };
        for (mode, name, want) in [
            (
                MULTIPLY,
                "Multiply",
                each(|b, s| 1.0 - (1.0 - b) * (1.0 - s)),
            ),
            (SCREEN, "Screen", each(|b, s| b * s)),
            (DARKEN, "Darken", each(f64::max)),
        ] {
            assert_ink_near(
                page_ink(vec![fill(PAGE), fill_with(INK_B, mode, 1.0)]),
                want,
                1,
                name,
            );
            // At half opacity, half the blend over the backdrop.
            assert_ink_near(
                page_ink(vec![fill(PAGE), fill_with(INK_B, mode, 0.5)]),
                over(PAGE, want, 0.5),
                2,
                &format!("{name} at half opacity"),
            );
        }
    }

    /// Under Hue, Saturation and Color the K plate is the backdrop's,
    /// under Luminosity the source's (§11.3.5.3). Where the backdrop is
    /// partly transparent the source shows through it, and where there is
    /// none the source is all there is. Each at the plate's extremes,
    /// where `clip_color`'s branches sit, and between.
    #[test]
    fn k_under_the_non_separable_modes() {
        let k = |v: f64| [0.0, 0.0, 0.0, v];
        for (mode, name) in [
            (HUE, "Hue"),
            (SATURATION, "Saturation"),
            (COLOR, "Color"),
            (LUMINOSITY, "Luminosity"),
        ] {
            for (kb, ks) in [(1.0, 0.0), (0.0, 1.0), (0.8, 0.3)] {
                let blended = if mode == LUMINOSITY { ks } else { kb };
                let source = fill_with(k(ks), mode, 1.0);
                // No backdrop: the source.
                assert_ink_near(
                    page_ink(vec![source.clone()]),
                    k(ks),
                    1,
                    &format!("{name}, K {ks} over nothing"),
                );
                // A backdrop at half opacity: half the source, half the blend.
                assert_ink_near(
                    page_ink(vec![fill_with(k(kb), 0, 0.5), source.clone()]),
                    k(0.5 * ks + 0.5 * blended),
                    2,
                    &format!("{name}, K {ks} over half K {kb}"),
                );
                assert_ink_near(
                    page_ink(vec![fill(k(kb)), source]),
                    k(blended),
                    1,
                    &format!("{name}, K {ks} over K {kb}"),
                );
            }
        }
    }

    /// Under the non-separable modes C, M and Y blend as RGB would, on
    /// their complements (§11.3.5.3). Luminosity here, with the colours
    /// chosen so `ClipColor` has to bring the result back into range.
    #[test]
    fn luminosity_blends_the_complements_of_cmy_as_rgb() {
        fn lum(c: [f64; 3]) -> f64 {
            0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
        }
        fn clip_color(c: [f64; 3]) -> [f64; 3] {
            let l = lum(c);
            let n = c.iter().copied().fold(f64::INFINITY, f64::min);
            let x = c.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let mut c = c;
            if n < 0.0 {
                c = c.map(|v| l + (v - l) * l / (l - n));
            }
            if x > 1.0 {
                c = c.map(|v| l + (v - l) * (1.0 - l) / (x - l));
            }
            c
        }
        let backdrop = [0.2, 0.7, 0.1, 0.1];
        let source = [0.6, 0.1, 0.3, 0.4];
        let complement = |v: [f64; 4]| [1.0 - v[0], 1.0 - v[1], 1.0 - v[2]];
        let (cb, cs) = (complement(backdrop), complement(source));
        let d = lum(cs) - lum(cb);
        let blended = clip_color(cb.map(|v| v + d));
        assert!(
            blended.iter().any(|&v| v > 0.999),
            "the test colours reach ClipColor"
        );
        let want = [
            1.0 - blended[0],
            1.0 - blended[1],
            1.0 - blended[2],
            source[3],
        ];
        assert_ink_near(
            page_ink(vec![fill(backdrop), fill_with(source, LUMINOSITY, 1.0)]),
            want,
            2,
            "Luminosity",
        );
    }

    /// An isolated group composites as a whole: inside it a Multiply
    /// meets only the group's own ink, and the group then goes over the
    /// page at the group's opacity. A non-isolated one's Multiply meets
    /// the page.
    #[test]
    fn groups_composite_in_cmyk() {
        let multiply = |b: [f64; 4], s: [f64; 4]| -> [f64; 4] {
            std::array::from_fn(|i| 1.0 - (1.0 - b[i]) * (1.0 - s[i]))
        };
        assert_ink_near(
            page_ink(vec![
                fill(PAGE),
                group(
                    vec![fill(INK_A), fill_with(INK_B, MULTIPLY, 1.0)],
                    true,
                    false,
                    0.5,
                ),
            ]),
            over(PAGE, multiply(INK_A, INK_B), 0.5),
            2,
            "isolated group at half opacity",
        );
        assert_ink_near(
            page_ink(vec![
                fill(PAGE),
                group(vec![fill_with(INK_B, MULTIPLY, 1.0)], true, false, 1.0),
            ]),
            INK_B,
            1,
            "a Multiply in an isolated group meets nothing",
        );
        assert_ink_near(
            page_ink(vec![
                fill(PAGE),
                group(vec![fill_with(INK_B, MULTIPLY, 1.0)], false, false, 1.0),
            ]),
            multiply(PAGE, INK_B),
            1,
            "a Multiply in a non-isolated group meets the page",
        );
    }

    /// In a knockout group each paint replaces the ones before it in the
    /// group, so the second half-opaque fill goes over the page alone.
    #[test]
    fn a_knockout_group_knocks_out_in_cmyk() {
        let content = || vec![fill_with(INK_A, 0, 0.5), fill_with(INK_B, 0, 0.5)];
        assert_ink_near(
            page_ink(vec![fill(PAGE), group(content(), false, true, 1.0)]),
            over(PAGE, INK_B, 0.5),
            2,
            "knockout",
        );
        assert_ink_near(
            page_ink(vec![fill(PAGE), group(content(), false, false, 1.0)]),
            over(over(PAGE, INK_A, 0.5), INK_B, 0.5),
            2,
            "the same group without knockout",
        );
    }

    /// A luminosity soft mask keeps its colours: only the masked content
    /// is split. The mask here is green, which as complements would be
    /// magenta, of another luminosity; full black through it is as much
    /// K as the RGB path draws coverage.
    #[test]
    fn a_soft_mask_keeps_its_colours() {
        let s = SIZE as f64;
        let masked = || {
            let mut mask = DisplayList::new();
            mask.push(DisplayElement::Fill {
                path: square(),
                params: FillParams {
                    color: DeviceColor::from_rgb(0.0, 1.0, 0.0),
                    ..FillParams::default()
                },
            });
            DisplayElement::SoftMasked {
                mask,
                content: list(vec![fill([0.0, 0.0, 0.0, 1.0])]),
                params: stet_graphics::display_list::SoftMaskParams {
                    subtype: stet_graphics::display_list::SoftMaskSubtype::Luminosity,
                    bbox: [0.0, 0.0, s, s],
                    backdrop_color: None,
                    transfer_invert: false,
                    has_nested_mask_scope: false,
                    parent_clip_bbox: None,
                },
                mask_cache: Arc::new(std::sync::Mutex::new(None)),
            }
        };
        let icc = IccCache::new();
        let layers = LayerSet::new();
        let page = list(vec![masked()]);
        let prep = BandPrep::new(&page, 72.0, &icc, &layers);
        let rgb = prep.render_band(SIZE, SIZE, SIZE, 0, 72.0, Some(&icc), false, &layers);
        let coverage = rgb.data()[((SIZE / 2) * SIZE + SIZE / 2) as usize * 4 + 3];
        assert!(
            (100..250).contains(&coverage),
            "green is neither black nor white as a mask: {coverage}"
        );
        let got = page_ink(vec![masked()]);
        assert_eq!(got[..3], [0, 0, 0], "black text, no CMY");
        assert!(
            got[3].abs_diff(coverage) <= 1,
            "K {} through the mask, the RGB path's coverage {coverage}",
            got[3]
        );
    }

    /// Overprinting black, as InDesign sets black text, replaces K and
    /// keeps the C, M and Y under it.
    #[test]
    fn overprinting_black_keeps_the_ink_under_it() {
        assert_ink_near(
            page_ink(vec![fill(PAGE), cmyk(0.0, 0.0, 0.0, 1.0, true, 1)]),
            [PAGE[0], PAGE[1], PAGE[2], 1.0],
            0,
            "black over the page",
        );
    }

    /// White overprinting under overprint mode 1 leaves the ink under it
    /// when its ExtGState set `/OPM` with `/op`, and knocks it out when
    /// the mode was inherited from an earlier one, as on the RGB path:
    /// 2495.pdf page 5 draws an icon's white lines that way.
    #[test]
    fn overprinting_white_knocks_out_unless_its_mode_came_with_it() {
        let white = |opm_paired| {
            let DisplayElement::Fill { path, params } = cmyk(0.0, 0.0, 0.0, 0.0, true, 1) else {
                unreachable!("cmyk is a fill")
            };
            DisplayElement::Fill {
                path,
                params: FillParams {
                    opm_paired,
                    ..params
                },
            }
        };
        assert_ink_near(
            page_ink(vec![fill(PAGE), white(true)]),
            PAGE,
            1,
            "white with its mode",
        );
        assert_ink_near(
            page_ink(vec![fill(PAGE), white(false)]),
            [0.0; 4],
            1,
            "white under an inherited mode",
        );
    }

    /// An image's samples are its ink, mixed by its opacity.
    #[test]
    fn a_cmyk_image_mixes_its_samples() {
        let DisplayElement::Image {
            sample_data,
            params,
        } = cmyk_image(INK_B, false, 0)
        else {
            unreachable!()
        };
        let half = DisplayElement::Image {
            sample_data,
            params: ImageParams {
                alpha: 0.5,
                ..params
            },
        };
        assert_ink_near(
            page_ink(vec![fill(PAGE), half]),
            over(PAGE, ink8(INK_B).map(|v| v as f64 / 255.0), 0.5),
            2,
            "image at half opacity",
        );
    }

    /// A CMYK shading's stops are inks, and it runs between them in ink.
    #[test]
    fn a_cmyk_shading_runs_between_its_inks() {
        let stop = |position: f64, ink: [f64; 4]| {
            let [c, m, y, k] = ink;
            ColorStop {
                position,
                color: DeviceColor::from_cmyk(c, m, y, k),
                raw_components: ink.to_vec(),
                source_components: Vec::new(),
            }
        };
        let DisplayElement::AxialShading { params } =
            axial(ShadingColorSpace::DeviceCMYK, stop(0.0, INK_A), false)
        else {
            unreachable!()
        };
        let shading = DisplayElement::AxialShading {
            params: AxialShadingParams {
                color_stops: vec![stop(0.0, INK_A), stop(1.0, INK_B)].into(),
                alpha: 0.5,
                ..params
            },
        };
        // The middle pixel's centre, half a pixel past halfway.
        let t = (SIZE as f64 / 2.0 + 0.5) / SIZE as f64;
        let at = std::array::from_fn(|i| INK_A[i] + t * (INK_B[i] - INK_A[i]));
        assert_ink_near(
            page_ink(vec![fill(PAGE), shading]),
            over(PAGE, at, 0.5),
            2,
            "shading at half opacity",
        );
    }
}
