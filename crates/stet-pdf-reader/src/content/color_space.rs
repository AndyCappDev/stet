// stet-pdf-reader
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Color space resolution from PDF page resources.

use std::sync::Arc;

use crate::error::PdfError;
use crate::objects::{PdfDict, PdfObj};
use crate::resolver::Resolver;
use crate::resources::function::PdfFunction;

use super::graphics_state::{ColorSpaceRef, DEFAULT_RENDERING_INTENT};
use stet_graphics::color::{CieAParams, CieAbcParams, DeviceColor};
use stet_graphics::device::{ImageColorSpace, TintLookupTable};
use stet_graphics::icc::{IccCache, ProfileHash};

/// Resolved color space with enough info to convert color values.
#[derive(Clone, Debug)]
pub enum ResolvedColorSpace {
    DeviceGray,
    DeviceRGB,
    DeviceCMYK,
    ICCBased {
        n: u32,
        /// Raw ICC profile bytes (None if extraction failed).
        profile_data: Option<Arc<Vec<u8>>>,
        /// Alternate color space from stream dict (used when ICC transform fails).
        alternate: Option<Box<ResolvedColorSpace>>,
        /// Pre-computed ICC profile hash (avoids re-hashing per color conversion).
        profile_hash: Option<stet_graphics::icc::ProfileHash>,
    },
    Indexed {
        base: Box<ResolvedColorSpace>,
        hival: u32,
        lookup: Vec<u8>,
    },
    Separation {
        name: Vec<u8>,
        alt: Box<ResolvedColorSpace>,
        tint_fn: Option<PdfFunction>,
    },
    DeviceN {
        names: Vec<Vec<u8>>,
        alt: Box<ResolvedColorSpace>,
        tint_fn: Option<PdfFunction>,
    },
    CalGray {
        params: CieAParams,
    },
    CalRGB {
        params: CieAbcParams,
    },
    Lab {
        white_point: [f64; 3],
        range: [f64; 4], // [a_min, a_max, b_min, b_max]
    },
    Pattern,
}

impl ResolvedColorSpace {
    /// True if this is a Separation color space with the special "None" colorant.
    /// Per PDF spec 4.5.5, "None" produces no visible marks on the page.
    pub fn is_none_colorant(&self) -> bool {
        matches!(self, Self::Separation { name, .. } if name == b"None")
    }

    /// Number of color components.
    pub fn num_components(&self) -> usize {
        match self {
            Self::DeviceGray => 1,
            Self::DeviceRGB => 3,
            Self::DeviceCMYK => 4,
            Self::ICCBased { n, .. } => *n as usize,
            Self::Indexed { .. } => 1,
            Self::Separation { .. } => 1,
            Self::DeviceN { names, .. } => names.len(),
            Self::CalGray { .. } => 1,
            Self::CalRGB { .. } => 3,
            Self::Lab { .. } => 3,
            Self::Pattern => 0,
        }
    }
}

/// Compute the CMYK painted_channels bitmask for overprint simulation.
///
/// Returns which CMYK process color channels are affected by painting in this color space:
/// - DeviceCMYK: all 4 channels (OPM filtering happens at render time)
/// - Separation: the single named channel (Cyan/Magenta/Yellow/Black/All/None)
/// - DeviceN: union of named channels
/// - ICCBased with 4 components: treated as DeviceCMYK
/// - Other (Gray/RGB/CalGray/CalRGB/Lab/Pattern): 0 (no CMYK overprint)
pub fn painted_channels_for_cs(cs: &ResolvedColorSpace) -> u8 {
    use stet_graphics::device::{CMYK_ALL, cmyk_channel_for_name, painted_channels_for_colorants};
    match cs {
        ResolvedColorSpace::DeviceCMYK => CMYK_ALL,
        ResolvedColorSpace::ICCBased { n: 4, .. } => CMYK_ALL,
        ResolvedColorSpace::Separation { name, .. } => cmyk_channel_for_name(name),
        ResolvedColorSpace::DeviceN { names, .. } => painted_channels_for_colorants(names),
        ResolvedColorSpace::Indexed { base, .. } => painted_channels_for_cs(base),
        _ => 0,
    }
}

/// Resolve a color space name or array from resources.
pub fn resolve_color_space(
    cs_ref: &ColorSpaceRef,
    resources: &PdfDict,
    resolver: &Resolver,
) -> Result<ResolvedColorSpace, PdfError> {
    match cs_ref {
        ColorSpaceRef::DeviceGray => Ok(ResolvedColorSpace::DeviceGray),
        ColorSpaceRef::DeviceRGB => Ok(ResolvedColorSpace::DeviceRGB),
        ColorSpaceRef::DeviceCMYK => Ok(ResolvedColorSpace::DeviceCMYK),
        ColorSpaceRef::Named(name) => resolve_named_color_space(name, resources, resolver),
    }
}

/// Resolve a named color space from the ColorSpace resource dict.
fn resolve_named_color_space(
    name: &[u8],
    resources: &PdfDict,
    resolver: &Resolver,
) -> Result<ResolvedColorSpace, PdfError> {
    // Check simple device names first
    match name {
        b"DeviceGray" | b"G" => return Ok(ResolvedColorSpace::DeviceGray),
        b"DeviceRGB" | b"RGB" => return Ok(ResolvedColorSpace::DeviceRGB),
        b"DeviceCMYK" | b"CMYK" => return Ok(ResolvedColorSpace::DeviceCMYK),
        b"Pattern" => return Ok(ResolvedColorSpace::Pattern),
        _ => {}
    }

    // Look up in resources ColorSpace dict (may be an indirect reference)
    let cs_dict = resources.get(b"ColorSpace").and_then(|obj| match obj {
        PdfObj::Dict(_) => Some(obj.as_dict().unwrap().clone()),
        PdfObj::Ref(n, g) => resolver.resolve(*n, *g).ok()?.as_dict().cloned(),
        _ => None,
    });
    let cs_obj = cs_dict.as_ref().and_then(|d| d.get(name)).ok_or_else(|| {
        PdfError::Other(format!(
            "color space /{} not found in resources",
            String::from_utf8_lossy(name)
        ))
    })?;

    resolve_color_space_obj(cs_obj, resolver)
}

/// Maximum recursion depth for color space resolution. Guards against PDFs
/// with self-referential color space definitions (e.g., an Indexed space
/// whose base points back to itself via an indirect reference — seen in
/// Acrobat Distiller 4.0 output).
const MAX_CS_DEPTH: u32 = 16;

/// Resolve a color space from a PdfObj (name or array).
pub fn resolve_color_space_obj(
    obj: &PdfObj,
    resolver: &Resolver,
) -> Result<ResolvedColorSpace, PdfError> {
    resolve_color_space_obj_depth(obj, resolver, 0)
}

fn resolve_color_space_obj_depth(
    obj: &PdfObj,
    resolver: &Resolver,
    depth: u32,
) -> Result<ResolvedColorSpace, PdfError> {
    if depth >= MAX_CS_DEPTH {
        return Err(PdfError::Other(
            "color space recursion limit exceeded".into(),
        ));
    }
    let obj = resolver.deref(obj)?;
    match &obj {
        PdfObj::Name(name) => match name.as_slice() {
            b"DeviceGray" | b"G" => Ok(ResolvedColorSpace::DeviceGray),
            b"DeviceRGB" | b"RGB" => Ok(ResolvedColorSpace::DeviceRGB),
            b"DeviceCMYK" | b"CMYK" => Ok(ResolvedColorSpace::DeviceCMYK),
            b"Pattern" => Ok(ResolvedColorSpace::Pattern),
            _ => Err(PdfError::Other(format!(
                "unknown color space name: /{}",
                String::from_utf8_lossy(name)
            ))),
        },
        PdfObj::Array(arr) if !arr.is_empty() => {
            // Deref array[0] in case it's an indirect reference to a name
            // (e.g., [7 0 R] where obj 7 = /Pattern).
            let first = resolver.deref(&arr[0])?;
            let cs_name = first
                .as_name()
                .ok_or_else(|| PdfError::Other("color space array[0] is not a name".into()))?;
            match cs_name {
                b"DeviceGray" => Ok(ResolvedColorSpace::DeviceGray),
                b"DeviceRGB" => Ok(ResolvedColorSpace::DeviceRGB),
                b"DeviceCMYK" => Ok(ResolvedColorSpace::DeviceCMYK),
                b"ICCBased" => resolve_icc_based(&arr[1..], resolver, depth + 1),
                b"Indexed" | b"I" => resolve_indexed(&arr[1..], resolver, depth + 1),
                b"Separation" => resolve_separation(&arr[1..], resolver, depth + 1),
                b"DeviceN" => resolve_devicen(&arr[1..], resolver, depth + 1),
                b"CalGray" => resolve_cal_gray(&arr[1..], resolver),
                b"CalRGB" => resolve_cal_rgb(&arr[1..], resolver),
                b"Lab" => resolve_lab(&arr[1..], resolver),
                b"Pattern" => Ok(ResolvedColorSpace::Pattern),
                _ => Err(PdfError::Other(format!(
                    "unsupported color space: /{}",
                    String::from_utf8_lossy(cs_name)
                ))),
            }
        }
        _ => Err(PdfError::Other(format!(
            "cannot resolve color space from: {obj:?}"
        ))),
    }
}

fn resolve_icc_based(
    args: &[PdfObj],
    resolver: &Resolver,
    depth: u32,
) -> Result<ResolvedColorSpace, PdfError> {
    if args.is_empty() {
        return Err(PdfError::Other("ICCBased missing stream ref".into()));
    }
    let stream_obj = resolver.deref(&args[0])?;
    let dict = stream_obj
        .as_dict()
        .ok_or_else(|| PdfError::Other("ICCBased stream is not a dict/stream".into()))?;
    let n = dict
        .get_int(b"N")
        .ok_or_else(|| PdfError::Other("ICCBased missing /N".into()))? as u32;

    // The profile's bytes and their hash, which every later colour conversion
    // is keyed by. A profile held in an indirect object is read once for the
    // document (the reference also carries the object number the stream is
    // decrypted with).
    let read = || {
        let data = resolver
            .stream_data_from_obj(&args[0])
            .ok()
            .filter(|d| !d.is_empty())?;
        let hash = IccCache::hash_profile(&data);
        Some((Arc::new(data), hash))
    };
    let profile = match &args[0] {
        PdfObj::Ref(num, generation) => {
            let key = (*num, *generation);
            let known = resolver.icc_profiles.borrow().get(&key).cloned();
            known.unwrap_or_else(|| {
                let profile = read();
                resolver
                    .icc_profiles
                    .borrow_mut()
                    .insert(key, profile.clone());
                profile
            })
        }
        _ => read(),
    };
    let (profile_data, profile_hash) = profile.unzip();

    // Parse /Alternate color space (used as fallback when ICC transform fails)
    let alternate = dict
        .get(b"Alternate")
        .and_then(|obj| resolve_color_space_obj_depth(obj, resolver, depth).ok())
        .or_else(|| icc_alternate_from_header(profile_data.as_deref(), n))
        .map(Box::new);

    Ok(ResolvedColorSpace::ICCBased {
        n,
        profile_data,
        alternate,
        profile_hash,
    })
}

/// Infer an alternate color space from the ICC profile header when /Alternate is absent.
/// Reads the data color space signature at offset 16-19 in the ICC header.
fn icc_alternate_from_header(data: Option<&Vec<u8>>, _n: u32) -> Option<ResolvedColorSpace> {
    let data = data?;
    if data.len() < 20 {
        return None;
    }
    match &data[16..20] {
        b"Lab " => Some(ResolvedColorSpace::Lab {
            // Default D50 white point, full a*/b* range
            white_point: [0.9505, 1.0, 1.089],
            range: [-128.0, 127.0, -128.0, 127.0],
        }),
        _ => None, // RGB/CMYK/Gray already handled correctly by n-based fallback
    }
}

fn resolve_indexed(
    args: &[PdfObj],
    resolver: &Resolver,
    depth: u32,
) -> Result<ResolvedColorSpace, PdfError> {
    if args.len() < 3 {
        return Err(PdfError::Other("Indexed color space needs 3 args".into()));
    }
    let base = resolve_color_space_obj_depth(&args[0], resolver, depth)?;
    let hival = args[1]
        .as_int()
        .ok_or_else(|| PdfError::Other("Indexed hival not int".into()))? as u32;

    let lookup_obj = resolver.deref(&args[2])?;
    let lookup = match &lookup_obj {
        PdfObj::Str(s) => s.clone(),
        PdfObj::Stream { .. } => resolver.stream_data_from_obj(&args[2])?,
        PdfObj::Dict(_) => {
            // Dict without Stream variant — try reading stream data directly
            resolver.stream_data_from_obj(&args[2])?
        }
        PdfObj::Null => {
            // Malformed PDF: null lookup table. Use empty data (all indices → black).
            Vec::new()
        }
        _ => {
            return Err(PdfError::Other(
                "Indexed lookup not string or stream".into(),
            ));
        }
    };

    Ok(ResolvedColorSpace::Indexed {
        base: Box::new(base),
        hival,
        lookup,
    })
}

fn resolve_separation(
    args: &[PdfObj],
    resolver: &Resolver,
    depth: u32,
) -> Result<ResolvedColorSpace, PdfError> {
    if args.len() < 2 {
        return Err(PdfError::Other("Separation needs at least 2 args".into()));
    }
    let name = args[0]
        .as_name()
        .ok_or_else(|| PdfError::Other("Separation name not a name".into()))?
        .to_vec();
    let alt = resolve_color_space_obj_depth(&args[1], resolver, depth)
        .or_else(|_| fallback_alternate(args, resolver))?;
    let tint_fn = if args.len() >= 3 {
        PdfFunction::parse(&args[2], resolver).ok()
    } else {
        None
    };
    Ok(ResolvedColorSpace::Separation {
        name,
        alt: Box::new(alt),
        tint_fn,
    })
}

fn resolve_devicen(
    args: &[PdfObj],
    resolver: &Resolver,
    depth: u32,
) -> Result<ResolvedColorSpace, PdfError> {
    // DeviceN array: [names alternateSpace tintTransform]
    if args.len() < 2 {
        return Err(PdfError::Other("DeviceN needs at least 2 args".into()));
    }
    let names_obj = resolver.deref(&args[0])?;
    let names = match &names_obj {
        PdfObj::Array(arr) => arr
            .iter()
            .filter_map(|o| o.as_name().map(|n| n.to_vec()))
            .collect(),
        _ => return Err(PdfError::Other("DeviceN names not an array".into())),
    };
    let alt = resolve_color_space_obj_depth(&args[1], resolver, depth)
        .or_else(|_| fallback_alternate(args, resolver))?;
    let tint_fn = if args.len() >= 3 {
        PdfFunction::parse(&args[2], resolver).ok()
    } else {
        None
    };
    Ok(ResolvedColorSpace::DeviceN {
        names,
        alt: Box::new(alt),
        tint_fn,
    })
}

/// Fallback alternate color space for broken Separation/DeviceN definitions
/// where the alternate space name is invalid (e.g., same as the colorant name).
///
/// Uses DeviceGray as a safe default — the tint function won't be used since
/// it targets a different number of components, so the Separation evaluator
/// falls back to a simple gray: tint 0 = white, tint 1 = black.
fn fallback_alternate(
    _args: &[PdfObj],
    _resolver: &Resolver,
) -> Result<ResolvedColorSpace, PdfError> {
    Ok(ResolvedColorSpace::DeviceGray)
}

fn resolve_cal_gray(args: &[PdfObj], resolver: &Resolver) -> Result<ResolvedColorSpace, PdfError> {
    let dict = if !args.is_empty() {
        let obj = resolver.deref(&args[0])?;
        obj.as_dict().cloned()
    } else {
        None
    };
    let dict = dict.as_ref();

    let white_point = parse_triple(dict, b"WhitePoint").unwrap_or([0.9505, 1.0, 1.089]);
    let gamma = dict.and_then(|d| d.get_f64(b"Gamma")).unwrap_or(1.0);

    // CalGray maps to CIEBasedA:
    // DecodeA = x^gamma, MatrixA = WhitePoint (so gray=1 → white point XYZ)
    let decode_a = if (gamma - 1.0).abs() > 1e-6 {
        Some((0..256).map(|i| (i as f64 / 255.0).powf(gamma)).collect())
    } else {
        None
    };

    let params = CieAParams {
        white_point,
        matrix_a: white_point, // full intensity = white point
        decode_a,
        // MatrixA produces LMN values that can exceed 1.0 (e.g. D65 Z=1.089).
        // Set RangeLMN upper bounds to the white point so values aren't clamped.
        range_lmn: [
            0.0,
            white_point[0].max(1.0),
            0.0,
            white_point[1].max(1.0),
            0.0,
            white_point[2].max(1.0),
        ],
        ..Default::default()
    };

    Ok(ResolvedColorSpace::CalGray { params })
}

fn resolve_cal_rgb(args: &[PdfObj], resolver: &Resolver) -> Result<ResolvedColorSpace, PdfError> {
    let dict = if !args.is_empty() {
        let obj = resolver.deref(&args[0])?;
        obj.as_dict().cloned()
    } else {
        None
    };
    let dict = dict.as_ref();

    let white_point = parse_triple(dict, b"WhitePoint").unwrap_or([0.9505, 1.0, 1.089]);
    let gamma = parse_triple(dict, b"Gamma").unwrap_or([1.0, 1.0, 1.0]);

    // Matrix is a 9-element array [Xa Ya Za Xb Yb Zb Xc Yc Zc]
    // PDF spec: column i is [Xi Yi Zi] — same as CIEBasedABC column-major convention
    let matrix = dict
        .and_then(|d| d.get_array(b"Matrix"))
        .map(|arr| {
            let v: Vec<f64> = arr.iter().filter_map(|o| o.as_f64()).collect();
            if v.len() >= 9 {
                [v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8]]
            } else {
                [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
            }
        })
        .unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);

    let decode_abc = if gamma.iter().any(|&g| (g - 1.0).abs() > 1e-6) {
        Some([
            (0..256)
                .map(|i| (i as f64 / 255.0).powf(gamma[0]))
                .collect(),
            (0..256)
                .map(|i| (i as f64 / 255.0).powf(gamma[1]))
                .collect(),
            (0..256)
                .map(|i| (i as f64 / 255.0).powf(gamma[2]))
                .collect(),
        ])
    } else {
        None
    };

    let params = CieAbcParams {
        white_point,
        matrix_abc: matrix,
        decode_abc,
        // MatrixABC produces XYZ values that can exceed 1.0 (e.g. D65 Z=1.089).
        // Set RangeLMN upper bounds to the white point so values aren't clamped.
        range_lmn: [
            0.0,
            white_point[0].max(1.0),
            0.0,
            white_point[1].max(1.0),
            0.0,
            white_point[2].max(1.0),
        ],
        ..Default::default()
    };

    Ok(ResolvedColorSpace::CalRGB { params })
}

fn resolve_lab(args: &[PdfObj], resolver: &Resolver) -> Result<ResolvedColorSpace, PdfError> {
    let dict = if !args.is_empty() {
        let obj = resolver.deref(&args[0])?;
        obj.as_dict().cloned()
    } else {
        None
    };
    let dict = dict.as_ref();

    let white_point = parse_triple(dict, b"WhitePoint").unwrap_or([0.9505, 1.0, 1.089]);
    let range = dict
        .and_then(|d| d.get_array(b"Range"))
        .map(|arr| {
            let v: Vec<f64> = arr.iter().filter_map(|o| o.as_f64()).collect();
            if v.len() >= 4 {
                [v[0], v[1], v[2], v[3]]
            } else {
                [-100.0, 100.0, -100.0, 100.0]
            }
        })
        .unwrap_or([-100.0, 100.0, -100.0, 100.0]);

    Ok(ResolvedColorSpace::Lab { white_point, range })
}

fn parse_triple(dict: Option<&PdfDict>, key: &[u8]) -> Option<[f64; 3]> {
    dict?.get_array(key).and_then(|arr| {
        let v: Vec<f64> = arr.iter().filter_map(|o| o.as_f64()).collect();
        if v.len() >= 3 {
            Some([v[0], v[1], v[2]])
        } else {
            None
        }
    })
}

/// Convert color components to DeviceColor based on resolved color space.
pub fn components_to_device_color(cs: &ResolvedColorSpace, components: &[f64]) -> DeviceColor {
    components_to_device_color_icc(cs, components, None)
}

/// Convert color components to DeviceColor, with optional ICC profile
/// support. Equivalent to
/// [`components_to_device_color_icc_with_intent`] with the reader's
/// default intent (`DEFAULT_RENDERING_INTENT`) — preserved for callers
/// (shading rasterization, recursive base/alt colour spaces) where the
/// gstate intent isn't readily threadable.
pub fn components_to_device_color_icc(
    cs: &ResolvedColorSpace,
    components: &[f64],
    icc_cache: Option<&mut IccCache>,
) -> DeviceColor {
    components_to_device_color_icc_with_intent(cs, components, icc_cache, DEFAULT_RENDERING_INTENT)
}

/// Convert color components to DeviceColor with an explicit ICC
/// rendering intent. The `intent` byte uses the display-list encoding
/// ([`stet_graphics::rendering_intent`]: 0=RelCol, 1=AbsCol, 2=Perceptual,
/// 3=Saturation), the same as
/// [`crate::content::graphics_state::PdfGraphicsState::rendering_intent`].
/// Used by the main content interpreter so PDF/X rendering picks the per-intent ICC chain
/// stored on `IccCache` (built in step 2 of the GWG 16.1 plan); for
/// `intent == DEFAULT_RENDERING_INTENT` this is byte-for-byte identical to
/// [`components_to_device_color_icc`].
pub fn components_to_device_color_icc_with_intent(
    cs: &ResolvedColorSpace,
    components: &[f64],
    mut icc_cache: Option<&mut IccCache>,
    intent: u8,
) -> DeviceColor {
    match cs {
        ResolvedColorSpace::DeviceGray => {
            let g = components.first().copied().unwrap_or(0.0);
            DeviceColor::from_gray(g)
        }
        ResolvedColorSpace::DeviceRGB => {
            let r = components.first().copied().unwrap_or(0.0);
            let g = components.get(1).copied().unwrap_or(0.0);
            let b = components.get(2).copied().unwrap_or(0.0);
            DeviceColor::from_rgb(r, g, b)
        }
        ResolvedColorSpace::DeviceCMYK => {
            let c = components.first().copied().unwrap_or(0.0);
            let m = components.get(1).copied().unwrap_or(0.0);
            let y = components.get(2).copied().unwrap_or(0.0);
            let k = components.get(3).copied().unwrap_or(0.0);
            if let Some(cache) = icc_cache {
                let intent = stet_graphics::icc::intent_from_byte(intent);
                DeviceColor::from_cmyk_icc_with_intent(c, m, y, k, intent, cache)
            } else {
                DeviceColor::from_cmyk(c, m, y, k)
            }
        }
        ResolvedColorSpace::ICCBased {
            n,
            profile_data,
            alternate,
            profile_hash,
        } => {
            // Try ICC profile conversion first, using pre-computed hash to avoid
            // re-hashing the profile data on every color conversion.
            let hash = profile_hash.or_else(|| {
                icc_cache.as_deref_mut().and_then(|cache| {
                    profile_data
                        .as_deref()
                        .and_then(|d| cache.register_profile_with_n(d, Some(*n)))
                })
            });
            if let Some(cache) = icc_cache.as_deref_mut()
                && let Some(hash) = hash
            {
                // Ensure the profile is registered (first time only)
                if !cache.has_profile(&hash)
                    && let Some(data) = profile_data
                {
                    cache.register_profile_with_n(data, Some(*n));
                }
                let intent_enum = stet_graphics::icc::intent_from_byte(intent);
                if let Some((r, g, b)) =
                    cache.convert_color_with_intent(&hash, components, intent_enum)
                {
                    // For 4-component (CMYK) ICC profiles, preserve the
                    // source CMYK values in native_cmyk for overprint simulation.
                    //
                    // Even in a PDF/X document these are the source's numbers,
                    // not the OutputIntent ink the proofing chain converts them
                    // to, unlike RGB below. The Ghent Workgroup's tests blend
                    // ICCBased CMYK as DeviceCMYK numbers: GWG 16.4's
                    // Luminosity X is FOGRA39 `1 .49 0 0` over a DeviceCMYK
                    // magenta whose luminosity it matches only unconverted.
                    // Recording the converted ink (`.9962 .4801 0 0` into ISO
                    // Coated v2 300%) shows a 6-level X, as Ghostscript does
                    // with `-dUsePDFX3Profile`.
                    if *n == 4 {
                        let c = components.first().copied().unwrap_or(0.0);
                        let m = components.get(1).copied().unwrap_or(0.0);
                        let y = components.get(2).copied().unwrap_or(0.0);
                        let k = components.get(3).copied().unwrap_or(0.0);
                        return DeviceColor {
                            r,
                            g,
                            b,
                            native_cmyk: Some((c, m, y, k)),
                            process_cmyk: None,
                        };
                    }
                    // For 3-component (RGB) ICC profiles in a PDF/X
                    // proofing context, also stash the chain's
                    // intermediate OutputIntent CMYK as `native_cmyk`.
                    // The renderer's `cmyk_group_blend` gate
                    // (`group_content_is_native_cmyk`) requires every
                    // fill / stroke in a `/CS DeviceCMYK` group to carry
                    // a `native_cmyk` value before it'll switch the
                    // group's blend math from sRGB to CMYK; without this
                    // GWG 16.1's ICCBasedRGB swatches blend in sRGB and
                    // their separable-mode X markers stay visible.
                    if *n == 3
                        && let Some(cmyk) = cache.convert_to_oi_cmyk(&hash, components, intent_enum)
                    {
                        return DeviceColor {
                            r,
                            g,
                            b,
                            native_cmyk: Some((cmyk[0], cmyk[1], cmyk[2], cmyk[3])),
                            process_cmyk: None,
                        };
                    }
                    return DeviceColor::from_rgb(r, g, b);
                }
            }
            // Fall back to alternate color space if available (handles Lab, XYZ, etc.)
            if let Some(alt) = alternate {
                return components_to_device_color_icc_with_intent(
                    alt, components, icc_cache, intent,
                );
            }
            // Last resort: device space based on component count
            match n {
                1 => {
                    let g = components.first().copied().unwrap_or(0.0);
                    DeviceColor::from_gray(g)
                }
                3 => {
                    let r = components.first().copied().unwrap_or(0.0);
                    let g = components.get(1).copied().unwrap_or(0.0);
                    let b = components.get(2).copied().unwrap_or(0.0);
                    DeviceColor::from_rgb(r, g, b)
                }
                4 => {
                    let c = components.first().copied().unwrap_or(0.0);
                    let m = components.get(1).copied().unwrap_or(0.0);
                    let y = components.get(2).copied().unwrap_or(0.0);
                    let k = components.get(3).copied().unwrap_or(0.0);
                    DeviceColor::from_cmyk(c, m, y, k)
                }
                _ => DeviceColor::black(),
            }
        }
        ResolvedColorSpace::Indexed {
            base,
            hival,
            lookup,
        } => {
            let raw = components.first().copied().unwrap_or(0.0).round();
            let idx = (raw as i64).clamp(0, *hival as i64) as usize;
            let n = base.num_components();
            let offset = idx * n;
            let mut base_components = Vec::with_capacity(n);
            for i in 0..n {
                let byte = lookup.get(offset + i).copied().unwrap_or(0);
                base_components.push(byte as f64 / 255.0);
            }
            components_to_device_color_icc_with_intent(base, &base_components, icc_cache, intent)
        }
        ResolvedColorSpace::Separation {
            alt, tint_fn, name, ..
        } => {
            // The special colorant name "None" produces no visible marks (PDF spec 4.5.5).
            // Return white here; callers should also set alpha=0 for true transparency.
            if name == b"None" {
                return DeviceColor::from_gray(1.0);
            }
            let tint = components.first().copied().unwrap_or(0.0);
            let mut color = if let Some(func) = tint_fn {
                let alt_components = func.evaluate(&[tint]);
                components_to_device_color_icc_with_intent(alt, &alt_components, icc_cache, intent)
            } else {
                // Fallback without tint function
                match alt.as_ref() {
                    ResolvedColorSpace::DeviceGray => DeviceColor::from_gray(1.0 - tint),
                    ResolvedColorSpace::DeviceCMYK => DeviceColor::from_cmyk(0.0, 0.0, 0.0, tint),
                    _ => DeviceColor::from_gray(1.0 - tint),
                }
            };
            // For CMYK process colorants (Cyan/Magenta/Yellow/Black, and
            // All, which is every one of them), ensure native_cmyk is set
            // even when the alternate space is non-CMYK (e.g. ICCBased RGB
            // or DeviceGray). Without this, overprint simulation uses
            // the (1-r, 1-g, 1-b, 0) fallback which puts Black ink into C+M+Y
            // instead of K, making Separation /Black strokes invisible when
            // painted_channels = CMYK_K.
            if color.native_cmyk.is_none() {
                use stet_graphics::device::{
                    CMYK_ALL, CMYK_C, CMYK_K, CMYK_M, CMYK_Y, cmyk_channel_for_name,
                };
                let ch = cmyk_channel_for_name(name);
                if ch != 0 {
                    let (c, m, y, k) = match ch {
                        CMYK_C => (tint, 0.0, 0.0, 0.0),
                        CMYK_M => (0.0, tint, 0.0, 0.0),
                        CMYK_Y => (0.0, 0.0, tint, 0.0),
                        CMYK_K => (0.0, 0.0, 0.0, tint),
                        CMYK_ALL => (tint, tint, tint, tint),
                        _ => (0.0, 0.0, 0.0, 0.0),
                    };
                    color.native_cmyk = Some((c, m, y, k));
                }
            }
            // Process-only contribution: for a process colorant the tint maps
            // directly to that process channel; for a pure spot the process
            // contribution is zero (the alt-CMYK is spot-derived and must not
            // leak into the process-CMYK tracker).
            color.process_cmyk = stet_graphics::device::separation_process_cmyk(name, tint);
            color
        }
        ResolvedColorSpace::DeviceN {
            names,
            alt,
            tint_fn,
            ..
        } => {
            let mut color = if let Some(func) = tint_fn {
                let alt_components = func.evaluate(components);
                components_to_device_color_icc_with_intent(alt, &alt_components, icc_cache, intent)
            } else {
                // Fallback: use first component as gray
                let v = components.first().copied().unwrap_or(0.0);
                DeviceColor::from_gray(1.0 - v)
            };
            color.process_cmyk = stet_graphics::device::devicen_process_cmyk(names, components);
            color
        }
        ResolvedColorSpace::CalGray { params } => {
            let a = components.first().copied().unwrap_or(0.0);
            DeviceColor::from_cie_a(a, params)
        }
        ResolvedColorSpace::CalRGB { params } => {
            let a = components.first().copied().unwrap_or(0.0);
            let b = components.get(1).copied().unwrap_or(0.0);
            let c = components.get(2).copied().unwrap_or(0.0);
            DeviceColor::from_cie_abc(a, b, c, params)
        }
        ResolvedColorSpace::Lab { white_point, range } => {
            let mut color = lab_to_device_color(components, white_point, range);
            // Populate `native_cmyk` from the OI's `Lab → CMYK` direct sampler
            // when proofing is enabled. The sRGB pixmap value still comes from
            // the perceptual `from_lab → from_xyz` path (Lab is perceptually
            // uniform — the displayed colour shouldn't change), but band
            // renderers reading the parallel CMYK buffer for a CMYK-group
            // composite-back now see Acrobat's ACE-style Lab → OI CMYK rather
            // than the sRGB-derived approximation. GWG 22.1's ColorBurn form
            // over a Lab BG is the canonical surfacing case.
            if let Some(cache) = icc_cache.as_deref() {
                let intent_enum = stet_graphics::icc::intent_from_byte(intent);
                let l_star = components.first().copied().unwrap_or(0.0);
                let a_star = components.get(1).copied().unwrap_or(0.0);
                let b_star = components.get(2).copied().unwrap_or(0.0);
                if let Some(cmyk) =
                    cache.convert_lab_to_oi_cmyk(l_star, a_star, b_star, intent_enum)
                {
                    color.native_cmyk = Some((cmyk[0], cmyk[1], cmyk[2], cmyk[3]));
                }
            }
            color
        }
        ResolvedColorSpace::Pattern => DeviceColor::black(),
    }
}

/// Convert a ResolvedColorSpace to ImageColorSpace for image rendering.
pub fn to_image_color_space(cs: &ResolvedColorSpace) -> ImageColorSpace {
    match cs {
        ResolvedColorSpace::DeviceGray => ImageColorSpace::DeviceGray,
        ResolvedColorSpace::DeviceRGB => ImageColorSpace::DeviceRGB,
        ResolvedColorSpace::DeviceCMYK => ImageColorSpace::DeviceCMYK,
        ResolvedColorSpace::ICCBased {
            n,
            profile_data,
            profile_hash,
            alternate,
        } => {
            // When an ICC profile is available, the rasterizer transforms
            // samples through it directly — keep ImageColorSpace::ICCBased so
            // that path runs.  Only fall back to the declared alternate (Lab /
            // CalRGB / CalGray / device) when no profile bytes are present.
            if let (Some(data), Some(hash)) = (profile_data, profile_hash) {
                return ImageColorSpace::ICCBased {
                    n: *n,
                    profile_hash: *hash,
                    profile_data: data.clone(),
                };
            }
            if let Some(alt) = alternate {
                match alt.as_ref() {
                    ResolvedColorSpace::Lab { .. }
                    | ResolvedColorSpace::CalRGB { .. }
                    | ResolvedColorSpace::CalGray { .. } => return to_image_color_space(alt),
                    _ => {}
                }
            }
            match n {
                1 => ImageColorSpace::DeviceGray,
                3 => ImageColorSpace::DeviceRGB,
                4 => ImageColorSpace::DeviceCMYK,
                _ => ImageColorSpace::DeviceRGB,
            }
        }
        ResolvedColorSpace::Indexed {
            base,
            hival,
            lookup,
        } => {
            // A palette over a DeviceN space too wide for a tint table is
            // put through the tint transform here, entry by entry: it has
            // at most 256 of them.
            if let Some((alt_cs, converted)) = tint_directly(base, lookup) {
                return ImageColorSpace::Indexed {
                    base: Box::new(alt_cs),
                    hival: *hival,
                    lookup: converted,
                };
            }
            ImageColorSpace::Indexed {
                base: Box::new(to_image_color_space(base)),
                hival: *hival,
                lookup: lookup.clone(),
            }
        }
        ResolvedColorSpace::Separation { name, alt, tint_fn } => {
            if let Some(func) = tint_fn {
                build_1d_tint_image_cs(func, alt, name.clone())
            } else {
                ImageColorSpace::DeviceGray
            }
        }
        ResolvedColorSpace::DeviceN {
            names,
            alt,
            tint_fn,
        } => {
            // With no tint transform, or more colourants than a table can
            // span, there is nothing to carry: image painting evaluates the
            // transform itself in that case (see `tint_directly`), and never
            // asks for this.
            tint_fn
                .as_ref()
                .and_then(|func| build_nd_tint_image_cs(func, alt, names.clone()))
                .unwrap_or(ImageColorSpace::DeviceGray)
        }
        ResolvedColorSpace::CalGray { params } => ImageColorSpace::CIEBasedA {
            params: std::sync::Arc::new(params.clone()),
        },
        ResolvedColorSpace::CalRGB { params } => ImageColorSpace::CIEBasedABC {
            params: std::sync::Arc::new(params.clone()),
        },
        ResolvedColorSpace::Lab { white_point, range } => ImageColorSpace::Lab {
            white_point: *white_point,
            range: *range,
        },
        ResolvedColorSpace::Pattern => ImageColorSpace::DeviceRGB,
    }
}

/// Register an ICC profile and return its hash (for use in color conversions).
pub fn register_icc_profile(
    cs: &ResolvedColorSpace,
    icc_cache: &mut IccCache,
) -> Option<ProfileHash> {
    match cs {
        ResolvedColorSpace::ICCBased {
            n,
            profile_data,
            profile_hash,
            ..
        } => {
            // Registering hashes the whole profile, so a profile the cache
            // already holds is answered from the hash worked out with it.
            if let Some(hash) = profile_hash
                && icc_cache.has_profile(hash)
            {
                return Some(*hash);
            }
            let data = profile_data.as_ref()?;
            icc_cache.register_profile_with_n(data, Some(*n))
        }
        _ => None,
    }
}

fn lab_to_device_color(
    components: &[f64],
    _white_point: &[f64; 3],
    range: &[f64; 4],
) -> DeviceColor {
    let l_star = components.first().copied().unwrap_or(0.0);
    let a_star = components.get(1).copied().unwrap_or(0.0);
    let b_star = components.get(2).copied().unwrap_or(0.0);
    DeviceColor::from_lab(l_star, a_star, b_star, range)
}

/// Check if a color space requires CIE→RGB conversion (Lab, CalRGB, CalGray).
/// The tint table stores pre-converted RGB values for these spaces.
fn is_cie_space(cs: &ResolvedColorSpace) -> bool {
    match cs {
        ResolvedColorSpace::Lab { .. }
        | ResolvedColorSpace::CalRGB { .. }
        | ResolvedColorSpace::CalGray { .. } => true,
        // ICCBased profiles that wrap a CIE alternate (e.g. Lab) need CIE conversion too
        ResolvedColorSpace::ICCBased {
            alternate: Some(alt),
            ..
        } => is_cie_space(alt),
        _ => false,
    }
}

/// Convert tint function output through a CIE alternate space to RGB,
/// pushing 3 f32 values (r, g, b) into `data`.
fn push_cie_converted(alt: &ResolvedColorSpace, out: &[f64], data: &mut Vec<f32>) {
    let color = components_to_device_color_icc(alt, out, None);
    data.push(color.r as f32);
    data.push(color.g as f32);
    data.push(color.b as f32);
}

/// Collapse the tint table's alt color space to a device-only ImageColorSpace.
/// The tint table stores the raw tint-function output components; at rasterize
/// time `alt_comps_to_rgb` interprets them.  That function only knows Device*
/// variants, so any ICCBased alt must be flattened to the matching device
/// space (which matches the old parse-time behaviour).
fn tint_alt_device_cs(alt: &ResolvedColorSpace) -> ImageColorSpace {
    match alt {
        ResolvedColorSpace::ICCBased { n, .. } => match n {
            1 => ImageColorSpace::DeviceGray,
            4 => ImageColorSpace::DeviceCMYK,
            _ => ImageColorSpace::DeviceRGB,
        },
        _ => to_image_color_space(alt),
    }
}

/// Build a 1D TintLookupTable for Separation image color space.
fn build_1d_tint_image_cs(
    func: &PdfFunction,
    alt: &ResolvedColorSpace,
    name: Vec<u8>,
) -> ImageColorSpace {
    let cie = is_cie_space(alt);
    let (alt_cs, n_out) = if cie {
        (ImageColorSpace::DeviceRGB, 3)
    } else {
        (tint_alt_device_cs(alt), alt.num_components())
    };
    let samples = 256u32;
    let mut data = Vec::with_capacity(samples as usize * n_out);
    for i in 0..samples {
        let t = i as f64 / 255.0;
        let out = func.evaluate(&[t]);
        if cie {
            push_cie_converted(alt, &out, &mut data);
        } else {
            for j in 0..n_out {
                data.push(out.get(j).copied().unwrap_or(0.0) as f32);
            }
        }
    }
    let table = TintLookupTable {
        num_inputs: 1,
        num_outputs: n_out as u32,
        samples_per_dim: samples,
        data,
    };
    ImageColorSpace::Separation {
        name,
        alt_space: Box::new(alt_cs),
        tint_table: Arc::new(table),
    }
}

/// The samples per dimension this reader would like in a tint table of
/// `n_inputs` inputs. Fewer for wider spaces: the table has
/// `spd ^ n_inputs` entries.
fn preferred_tint_samples(n_inputs: usize) -> u32 {
    match n_inputs {
        1 => 256,
        2 => 64,
        3 => 17,
        _ => 9,
    }
}

/// The samples per dimension a tint table of `n_inputs` inputs gets, or
/// `None` when the space is too wide for one.
fn tint_table_samples(n_inputs: usize) -> Option<u32> {
    let n = u32::try_from(n_inputs).ok()?;
    TintLookupTable::grid_samples(n, preferred_tint_samples(n_inputs))
}

/// Whether `cs` is a DeviceN space with a tint transform and too many
/// colourants for a [`TintLookupTable`]. Samples in such a space are put
/// through the transform directly, by [`tint_directly`].
pub fn devicen_without_table(cs: &ResolvedColorSpace) -> bool {
    matches!(
        cs,
        ResolvedColorSpace::DeviceN { names, tint_fn: Some(_), .. }
            if tint_table_samples(names.len()).is_none()
    )
}

/// Put 8-bit samples in a table-less DeviceN space (see
/// [`devicen_without_table`]) through its tint transform, one pixel at a
/// time. Returns the space the result is in and its 8-bit samples; `None`
/// for any other colour space.
///
/// Exact, where a table interpolates, and bounded by the number of samples
/// where a table is bounded by `spd ^ colourants`.
pub fn tint_directly(
    cs: &ResolvedColorSpace,
    samples: &[u8],
) -> Option<(ImageColorSpace, Vec<u8>)> {
    if !devicen_without_table(cs) {
        return None;
    }
    let ResolvedColorSpace::DeviceN {
        names,
        alt,
        tint_fn: Some(func),
    } = cs
    else {
        return None;
    };
    let ni = names.len();
    let cie = is_cie_space(alt);
    let (alt_cs, n_out) = if cie {
        (ImageColorSpace::DeviceRGB, 3)
    } else {
        (tint_alt_device_cs(alt), alt.num_components())
    };
    let mut inputs = vec![0.0f64; ni];
    let mut comps: Vec<f32> = Vec::with_capacity(n_out);
    let mut out = Vec::with_capacity(samples.len() / ni * n_out);
    for pixel in samples.chunks_exact(ni) {
        for (inp, &b) in inputs.iter_mut().zip(pixel) {
            *inp = b as f64 / 255.0;
        }
        let tinted = func.evaluate(&inputs);
        comps.clear();
        if cie {
            push_cie_converted(alt, &tinted, &mut comps);
        } else {
            comps.extend((0..n_out).map(|j| tinted.get(j).copied().unwrap_or(0.0) as f32));
        }
        out.extend(
            comps
                .iter()
                .map(|c| (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8),
        );
    }
    Some((alt_cs, out))
}

/// Build an N-D TintLookupTable for DeviceN image color space. `None` when
/// the space has more colourants than a table can span.
fn build_nd_tint_image_cs(
    func: &PdfFunction,
    alt: &ResolvedColorSpace,
    names: Vec<Vec<u8>>,
) -> Option<ImageColorSpace> {
    let n_inputs = names.len();
    let spd = tint_table_samples(n_inputs)?;
    let cie = is_cie_space(alt);
    let (alt_cs, n_out) = if cie {
        (ImageColorSpace::DeviceRGB, 3)
    } else {
        (tint_alt_device_cs(alt), alt.num_components())
    };
    // Total table entries = spd^n_inputs × n_out; `tint_table_samples`
    // balances quality against memory and keeps the total within a ceiling.
    // Images with ≥2 inputs and a Gray or RGB alternate bypass the table
    // via direct per-pixel function evaluation (see mod.rs).
    let total: usize = (spd as usize).pow(n_inputs as u32);
    let mut data = Vec::with_capacity(total * n_out);
    let mut inputs = vec![0.0f64; n_inputs];
    for idx in 0..total {
        // Convert linear index to multi-dimensional coordinates
        let mut rem = idx;
        for d in (0..n_inputs).rev() {
            inputs[d] = (rem % spd as usize) as f64 / (spd - 1) as f64;
            rem /= spd as usize;
        }
        let out = func.evaluate(&inputs);
        if cie {
            push_cie_converted(alt, &out, &mut data);
        } else {
            for j in 0..n_out {
                data.push(out.get(j).copied().unwrap_or(0.0) as f32);
            }
        }
    }
    let table = TintLookupTable {
        num_inputs: n_inputs as u32,
        num_outputs: n_out as u32,
        samples_per_dim: spd,
        data,
    };
    Some(ImageColorSpace::DeviceN {
        names,
        alt_space: Box::new(alt_cs),
        tint_table: Arc::new(table),
    })
}

/// Build a round-tripable [`IccColor`](stet_graphics::device::IccColor)
/// for the current fill/stroke when the resolved color space is an
/// `ICCBased` profile with an embedded ICC stream. Returns `None` for
/// device color spaces, Separation/DeviceN, CIE-only spaces, or ICCBased
/// entries whose profile bytes are missing (extraction failure at parse
/// time).
pub fn build_icc_color(
    cs: &ResolvedColorSpace,
    components: &[f64],
) -> Option<stet_graphics::device::IccColor> {
    use stet_graphics::device::{IccColor, IccColorSpace};
    match cs {
        ResolvedColorSpace::ICCBased {
            n,
            profile_data: Some(data),
            profile_hash: Some(hash),
            ..
        } => Some(IccColor {
            components: components.to_vec(),
            color_space: IccColorSpace {
                n: *n,
                profile_data: Arc::clone(data),
                profile_hash: *hash,
            },
        }),
        _ => None,
    }
}

/// Pick a `SimpleColorSpace` to use as the round-trip alternate space for a
/// Separation/DeviceN paint. The alt's number of components determines the
/// tint table's output width.
fn simple_alt_for_spot(
    alt: &ResolvedColorSpace,
) -> (stet_graphics::device::SimpleColorSpace, usize) {
    use stet_graphics::device::SimpleColorSpace;
    if is_cie_space(alt) {
        return (SimpleColorSpace::DeviceRGB, 3);
    }
    match alt {
        ResolvedColorSpace::DeviceGray => (SimpleColorSpace::DeviceGray, 1),
        ResolvedColorSpace::DeviceRGB => (SimpleColorSpace::DeviceRGB, 3),
        ResolvedColorSpace::DeviceCMYK => (SimpleColorSpace::DeviceCMYK, 4),
        ResolvedColorSpace::ICCBased { n, .. } => match *n {
            1 => (SimpleColorSpace::DeviceGray, 1),
            4 => (SimpleColorSpace::DeviceCMYK, 4),
            _ => (SimpleColorSpace::DeviceRGB, 3),
        },
        _ => (SimpleColorSpace::DeviceRGB, 3),
    }
}

/// Sample a tint function into a `TintLookupTable` whose outputs match the
/// requested `SimpleColorSpace`. CIE alternate spaces produce RGB samples
/// via `push_cie_converted`; device alternates pass tint outputs through
/// directly. `None` when the space has more colourants than a table can
/// span.
fn sample_tint_table(
    func: &PdfFunction,
    n_inputs: usize,
    alt: &ResolvedColorSpace,
    n_out: usize,
) -> Option<TintLookupTable> {
    let cie = is_cie_space(alt);
    let spd = tint_table_samples(n_inputs)?;
    let total: usize = (spd as usize).pow(n_inputs as u32);
    let mut data = Vec::with_capacity(total * n_out);
    let mut inputs = vec![0.0f64; n_inputs];
    for idx in 0..total {
        let mut rem = idx;
        for d in (0..n_inputs).rev() {
            inputs[d] = (rem % spd as usize) as f64 / (spd - 1) as f64;
            rem /= spd as usize;
        }
        let out = func.evaluate(&inputs);
        if cie {
            push_cie_converted(alt, &out, &mut data);
        } else {
            for j in 0..n_out {
                data.push(out.get(j).copied().unwrap_or(0.0) as f32);
            }
        }
    }
    Some(TintLookupTable {
        num_inputs: n_inputs as u32,
        num_outputs: n_out as u32,
        samples_per_dim: spd,
        data,
    })
}

/// Cache key for a spot/DeviceN tint table. Identifies the colorspace by
/// its canonical name(s); within a page the same name always resolves to
/// the same tint function, so a single sampled table can serve every paint.
fn spot_tint_cache_key(cs: &ResolvedColorSpace) -> Option<Vec<u8>> {
    match cs {
        ResolvedColorSpace::Separation { name, .. } => {
            let mut k = b"S:".to_vec();
            k.extend(name);
            Some(k)
        }
        ResolvedColorSpace::DeviceN { names, .. } => {
            let mut k = b"N:".to_vec();
            for (i, n) in names.iter().enumerate() {
                if i > 0 {
                    k.push(b'|');
                }
                k.extend(n);
            }
            Some(k)
        }
        _ => None,
    }
}

/// Build a `SpotColor` for a Separation/DeviceN paint, capturing both the
/// tint values from the current `sc`/`scn` operands and a pre-sampled tint
/// table so the PDF writer can round-trip the color space faithfully.
/// Returns `None` for non-spot color spaces or when the tint function is
/// missing.
///
/// `cache` is consulted before sampling — every spot paint with the same
/// colorspace name shares one `Arc<TintLookupTable>`, so a page that paints
/// the same Separation color hundreds of times does not re-evaluate the
/// tint function each time.
pub fn build_spot_color(
    cs: &ResolvedColorSpace,
    tint_values: &[f64],
    cache: &mut std::collections::HashMap<Vec<u8>, Arc<stet_graphics::device::TintLookupTable>>,
) -> Option<stet_graphics::device::SpotColor> {
    use stet_graphics::device::{SpotColor, SpotColorSpace};
    let key = spot_tint_cache_key(cs)?;
    match cs {
        ResolvedColorSpace::Separation { name, alt, tint_fn } => {
            let table = if let Some(t) = cache.get(&key) {
                Arc::clone(t)
            } else {
                let func = tint_fn.as_ref()?;
                let (_, n_out) = simple_alt_for_spot(alt);
                let t = Arc::new(sample_tint_table(func, 1, alt, n_out)?);
                cache.insert(key, Arc::clone(&t));
                t
            };
            let (simple_alt, _) = simple_alt_for_spot(alt);
            Some(SpotColor {
                tint_values: tint_values.to_vec(),
                color_space: SpotColorSpace::Separation {
                    name: name.clone(),
                    alt: simple_alt,
                    tint_table: table,
                },
            })
        }
        ResolvedColorSpace::DeviceN {
            names,
            alt,
            tint_fn,
        } => {
            let table = if let Some(t) = cache.get(&key) {
                Arc::clone(t)
            } else {
                let func = tint_fn.as_ref()?;
                let (_, n_out) = simple_alt_for_spot(alt);
                let t = Arc::new(sample_tint_table(func, names.len(), alt, n_out)?);
                cache.insert(key, Arc::clone(&t));
                t
            };
            let (simple_alt, _) = simple_alt_for_spot(alt);
            Some(SpotColor {
                tint_values: tint_values.to_vec(),
                color_space: SpotColorSpace::DeviceN {
                    names: names.clone(),
                    alt: simple_alt,
                    tint_table: table,
                },
            })
        }
        _ => None,
    }
}

/// Convert tinting function output components (f64, 0..1) to (R, G, B) bytes
/// through the given alternative color space.
pub fn alt_comps_to_rgb_f64(comps: &[f64], alt: &ResolvedColorSpace) -> (u8, u8, u8) {
    match alt {
        ResolvedColorSpace::DeviceGray => {
            let g = (comps.first().copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            (g, g, g)
        }
        ResolvedColorSpace::DeviceRGB => {
            let r = (comps.first().copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            let g = (comps.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            let b = (comps.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            (r, g, b)
        }
        ResolvedColorSpace::DeviceCMYK => {
            let c = comps.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let m = comps.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let y = comps.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let k = comps.get(3).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let r = ((1.0 - (c + k).min(1.0)) * 255.0 + 0.5) as u8;
            let g = ((1.0 - (m + k).min(1.0)) * 255.0 + 0.5) as u8;
            let b = ((1.0 - (y + k).min(1.0)) * 255.0 + 0.5) as u8;
            (r, g, b)
        }
        _ => (0, 0, 0),
    }
}
