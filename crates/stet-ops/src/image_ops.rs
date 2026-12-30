// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Image operators: image, imagemask, colorimage.

use std::sync::Arc;

use stet_core::context::Context;
use stet_core::dict::DictKey;
use stet_core::error::PsError;
use stet_core::graphics_state::ColorSpace;
use stet_core::object::{PsObject, PsValue};
use stet_fonts::geometry::{Matrix, PathSegment, PsPath};
use stet_graphics::color::{DeviceColor, FillRule};
use stet_graphics::device::{ImageColorSpace, ImageParams, TintLookupTable};
use stet_graphics::display_list::{DisplayElement, DisplayList, SoftMaskParams, SoftMaskSubtype};
use stet_graphics::icc::intent_from_byte;
use stet_graphics::image_limits::{validate_image_dimension, validate_image_size};
use stet_graphics::image_samples::{ColorKey, to_8bit};

// ---------- image operator ----------

/// Validate the width and height of a PostScript image.
///
/// `image`, `imagemask`, and `colorimage` all take their dimensions straight
/// off the operand stack, and every buffer size below is derived from them.
/// Only the lower bound used to be checked, so
/// `2000000000 2000000000 8 [...] { <00> } image` — sixty bytes of
/// PostScript — asked for a 4 x 10^18 byte allocation and aborted the
/// process. `imagemask` and `colorimage` had the same shape.
///
/// The bounds are shared with the PDF image path via
/// [`stet_graphics::image_limits`] so the two cannot drift; see that module
/// for how they are calibrated against prepress output sizes.
///
/// A non-positive dimension is a `rangecheck` per PLRM; exceeding an
/// implementation ceiling is a `limitcheck`.
fn check_image_dimensions(width: i32, height: i32) -> Result<(), PsError> {
    let (Some(w), Some(h)) = (
        validate_image_dimension(Some(i64::from(width))),
        validate_image_dimension(Some(i64::from(height))),
    ) else {
        return Err(PsError::RangeCheck);
    };
    if validate_image_size(w, h).is_none() {
        return Err(PsError::LimitCheck);
    }
    Ok(())
}

/// `image` — 5-operand form: width height bps matrix datasrc image → —
/// Dict form: dict image → —
pub fn op_image(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }

    let top = ctx.o_stack.peek(0)?;
    if matches!(top.value, PsValue::Dict(_)) {
        return image_dict_form(ctx);
    }

    // 5-operand form
    if ctx.o_stack.len() < 5 {
        return Err(PsError::StackUnderflow);
    }
    let src_obj = ctx.o_stack.peek(0)?;
    let mat_obj = ctx.o_stack.peek(1)?;
    let bps_obj = ctx.o_stack.peek(2)?;
    let h_obj = ctx.o_stack.peek(3)?;
    let w_obj = ctx.o_stack.peek(4)?;

    let width = w_obj.as_i32().ok_or(PsError::TypeCheck)?;
    let height = h_obj.as_i32().ok_or(PsError::TypeCheck)?;
    let bps = bps_obj.as_i32().ok_or(PsError::TypeCheck)?;
    check_image_dimensions(width, height)?;
    if !matches!(bps, 1 | 2 | 4 | 8 | 12 | 16) {
        return Err(PsError::RangeCheck);
    }
    let image_matrix = extract_matrix(ctx, mat_obj)?;

    // Per PLRM: the 5-operand form of `image` always renders grayscale
    // (1 component per sample), regardless of the current color space.
    // Multi-component images use the dict form or `colorimage`.
    let ncomp = 1u32;

    // Calculate bytes needed
    let bits_per_row = width as usize * ncomp as usize * bps as usize;
    let bytes_per_row = bits_per_row.div_ceil(8);
    let total_bytes = bytes_per_row * height as usize;

    // Check if data source is a procedure
    if is_procedure(&src_obj) {
        let procedure = src_obj;

        // Pop all 5 operands
        ctx.o_stack.pop()?; // src
        ctx.o_stack.pop()?; // matrix
        ctx.o_stack.pop()?; // bps
        ctx.o_stack.pop()?; // height
        ctx.o_stack.pop()?; // width

        let data = collect_proc_data(ctx, procedure, total_bytes)?;
        let samples = unpack_samples(data, width as u32, height as u32, bps as u32, ncomp);
        draw_image_to_device(
            ctx,
            samples,
            width as u32,
            height as u32,
            ImageColorSpace::DeviceGray,
            &image_matrix,
            None,
        );
        return Ok(());
    }

    // Pop all 5 operands before reading data
    ctx.o_stack.pop()?; // src
    ctx.o_stack.pop()?; // matrix
    ctx.o_stack.pop()?; // bps
    ctx.o_stack.pop()?; // height
    ctx.o_stack.pop()?; // width

    // Read data from source
    let data = read_image_data(ctx, src_obj, total_bytes)?;

    // Unpack to 8-bit
    let samples = unpack_samples(data, width as u32, height as u32, bps as u32, ncomp);

    // Draw with DeviceGray (5-operand form is always grayscale)
    draw_image_to_device(
        ctx,
        samples,
        width as u32,
        height as u32,
        ImageColorSpace::DeviceGray,
        &image_matrix,
        None,
    );
    Ok(())
}

/// Dict form of image: dict → —
fn image_dict_form(ctx: &mut Context) -> Result<(), PsError> {
    let dict_obj = ctx.o_stack.peek(0)?;
    let dict_entity = match dict_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::TypeCheck),
    };

    // ImageType is required — TypeCheck if missing or non-integer
    let image_type_obj = dict_get_obj(ctx, dict_entity, b"ImageType").ok_or(PsError::TypeCheck)?;
    let image_type = image_type_obj.as_i32().ok_or(PsError::TypeCheck)?;
    match image_type {
        1 | 4 => {} // Type 1 and Type 4 share most logic; Type 4 adds MaskColor
        3 => return image_type3_form(ctx, dict_entity),
        _ => return Err(PsError::RangeCheck),
    }

    // Extract required dict keys with strict type validation
    let width_obj = dict_get_obj(ctx, dict_entity, b"Width").ok_or(PsError::TypeCheck)?;
    let width = width_obj.as_i32().ok_or(PsError::TypeCheck)?;
    let height_obj = dict_get_obj(ctx, dict_entity, b"Height").ok_or(PsError::TypeCheck)?;
    let height = height_obj.as_i32().ok_or(PsError::TypeCheck)?;
    check_image_dimensions(width, height)?;
    let width = width as u32;
    let height = height as u32;
    let bps = dict_get_int(ctx, dict_entity, b"BitsPerComponent").ok_or(PsError::Undefined)? as u32;
    let image_matrix =
        dict_get_matrix(ctx, dict_entity, b"ImageMatrix").ok_or(PsError::Undefined)?;

    if !matches!(bps, 1 | 2 | 4 | 8 | 12 | 16) {
        return Err(PsError::RangeCheck);
    }

    // Get DataSource
    let data_source = dict_get_obj(ctx, dict_entity, b"DataSource").ok_or(PsError::Undefined)?;

    // Get Decode array
    let decode = dict_get_decode(ctx, dict_entity).unwrap_or_default();

    // Determine ncomp from decode array or color space
    let ncomp = if decode.len() >= 2 {
        (decode.len() / 2) as u32
    } else {
        match ctx.gstate.color_space {
            ColorSpace::DeviceGray | ColorSpace::Indexed { .. } | ColorSpace::CIEBasedA { .. } => 1,
            ColorSpace::DeviceRGB
            | ColorSpace::CIEBasedABC { .. }
            | ColorSpace::CIEBasedDEF { .. } => 3,
            ColorSpace::DeviceCMYK | ColorSpace::CIEBasedDEFG { .. } => 4,
            ColorSpace::ICCBased { n, .. } => n,
            ColorSpace::Separation { .. } => 1,
            ColorSpace::DeviceN { num_colorants, .. } => num_colorants,
            // PLRM 4.10.5: a Pattern space cannot be the current space for an
            // image. Ghostscript raises rangecheck here; so do we.
            ColorSpace::Pattern { .. } => return Err(PsError::RangeCheck),
        }
    };

    // Fill default decode if empty: an index's is 0 to 2^bps - 1, so that
    // each sample is its index (PLRM 3e §4.10.5).
    let indexed_hival = match ctx.gstate.color_space {
        ColorSpace::Indexed { hival, .. } => Some(hival),
        _ => None,
    };
    let decode = if decode.is_empty() {
        default_decode(ncomp, bps, indexed_hival.is_some())
    } else {
        decode
    };

    // Check for MultipleDataSources
    let multi = dict_get_obj(ctx, dict_entity, b"MultipleDataSources")
        .and_then(|o| match o.value {
            PsValue::Bool(b) => Some(b),
            _ => None,
        })
        .unwrap_or(false);

    // Calculate bytes needed
    let bits_per_row = width as usize * ncomp as usize * bps as usize;
    let bytes_per_row = bits_per_row.div_ceil(8);
    let total_bytes = bytes_per_row * height as usize;

    ctx.o_stack.pop()?; // dict

    // A JPEG image kept as its JPEG data, for a display list whose consumer
    // writes JPEG out as it is (`Context::keep_jpeg`). Its samples are never
    // decoded; a JPEG that a reader might show otherwise is decoded here, as
    // the filter would have.
    let mut from_jpeg = None;
    if ctx.keep_jpeg
        && image_type == 1
        && !multi
        && bps == 8
        && is_identity_decode(&decode, ncomp)
        && matches!(
            ctx.gstate.color_space,
            ColorSpace::DeviceGray | ColorSpace::DeviceRGB
        )
        && let PsValue::File(entity) = data_source.value
    {
        ctx.pump_proc_sources(entity)?;
        if let Some(read) = ctx.files.take_dct_data(entity) {
            let (mut jpeg, color_transform) = read.map_err(|_| PsError::IOError)?;
            // As the filter does: a JPEG in PostScript often comes without
            // its end-of-image marker.
            if !jpeg.ends_with(&[0xFF, 0xD9]) {
                jpeg.extend_from_slice(&[0xFF, 0xD9]);
            }
            if color_transform.is_none()
                && stet_graphics::jpeg::plain(&jpeg, width, height, ncomp as u8)
            {
                let color_space = if ncomp == 1 {
                    ImageColorSpace::DeviceGray
                } else {
                    ImageColorSpace::DeviceRGB
                };
                let mut params = image_params(ctx, width, height, color_space, &image_matrix, None);
                params.jpeg = Some(Arc::new(jpeg));
                ctx.current_display_list_mut().push(DisplayElement::Image {
                    sample_data: Arc::new(Vec::new()),
                    params,
                });
                return Ok(());
            }
            let mut samples = match stet_graphics::jpeg::decode_start(&jpeg, total_bytes) {
                Some(samples) => samples,
                None => stet_graphics::jpeg::decode(&jpeg).map_err(|_| PsError::IOError)?,
            };
            samples.truncate(total_bytes);
            from_jpeg = Some(samples);
        }
    }

    // Read data from source(s)
    let data = if let Some(samples) = from_jpeg {
        samples
    } else if multi {
        // MultipleDataSources: DataSource is an array of ncomp data sources.
        // Read each component separately (round-robin for procedures), then interleave.
        read_multi_source_data(ctx, data_source, ncomp, width, height, bps)?
    } else if is_procedure(&data_source) {
        collect_proc_data(ctx, data_source, total_bytes)?
    } else {
        read_image_data(ctx, data_source, total_bytes)?
    };

    let indexed = indexed_hival.is_some();
    // An index goes through its Decode in `indexed_image_indices`.
    let needs_decode = !indexed && !is_identity_decode(&decode, ncomp);

    // ImageType 4: MaskColor names samples as encoded, before reduction to
    // 8 bits or Decode (PLRM 4.10.6), so the key is tested on them here.
    // Up to 8 bits and with no Decode, every sample keeps a distinct 8-bit
    // value and the renderer can test the samples it is given against the
    // key's ranges, reduced alike: an index as it is, any other sample as
    // `unpack_samples` expands it. Otherwise the image is converted now and
    // the masked pixels cleared.
    let key = if image_type == 4 {
        dict_get_mask_color(ctx, dict_entity, ncomp).and_then(|values| {
            let values: Vec<i64> = values.into_iter().map(i64::from).collect();
            ColorKey::new(&values, ncomp as usize, bps)
        })
    } else {
        None
    };
    let key_alpha = key.as_ref().and_then(|k| k.alpha(&data, width, height));
    // The renderer tests the samples it is given, so an index's key holds
    // only while each sample is its index.
    let samples_are_indices = !indexed || decode == default_decode(1, bps, true);
    let render_key = match &key {
        Some(k) if key_alpha.is_some() && bps <= 8 && !needs_decode && samples_are_indices => {
            Some(k.ranges_8bit(|v| if indexed { v as u8 } else { to_8bit(v, bps) }))
        }
        _ => None,
    };

    // An index per sample in an Indexed space, else samples unpacked to
    // 8 bits.
    let indices =
        indexed_hival.map(|hival| indexed_image_indices(&data, width, height, bps, &decode, hival));
    let samples = match &indices {
        Some(_) => Vec::new(),
        None => unpack_samples(data, width, height, bps, ncomp),
    };

    if let Some(alpha) = key_alpha.as_ref().filter(|_| render_key.is_none()) {
        let mut rgba = match &indices {
            Some(indices) => indexed_rgba(ctx, indices),
            None => samples_to_rgba(ctx, &samples, width, height, ncomp, &decode),
        };
        clear_masked_pixels(&mut rgba, alpha);
        draw_image_to_device(
            ctx,
            rgba,
            width,
            height,
            ImageColorSpace::PreconvertedRGBA,
            &image_matrix,
            None,
        );
    } else if let Some(img_cs) = capture_image_color_space(ctx) {
        let (final_samples, img_cs) = match (indices, img_cs) {
            // A palette of more than 256 entries has indices the 8-bit
            // pipeline cannot carry: the image is drawn in the base space.
            (Some(indices), ImageColorSpace::Indexed { base, lookup, .. })
                if indexed_hival.is_some_and(|h| h > 255) =>
            {
                let m = base.num_components() as usize;
                let samples = indices
                    .iter()
                    .flat_map(|&i| {
                        let at = i as usize * m;
                        (0..m).map(move |c| at + c)
                    })
                    .map(|j| lookup.get(j).copied().unwrap_or(0))
                    .collect();
                (samples, *base)
            }
            (Some(indices), img_cs) => (indices.iter().map(|&i| i as u8).collect(), img_cs),
            // Apply decode to samples if non-identity
            (None, img_cs) if needs_decode => (apply_decode(&samples, ncomp, &decode), img_cs),
            (None, img_cs) => (samples, img_cs),
        };
        draw_image_to_device(
            ctx,
            final_samples,
            width,
            height,
            img_cs,
            &image_matrix,
            render_key,
        );
    } else {
        // CIE DEF/DEFG, Separation, DeviceN: convert to RGB at op time
        let mut rgba = match &indices {
            Some(indices) => indexed_rgba(ctx, indices),
            None => samples_to_rgba(ctx, &samples, width, height, ncomp, &decode),
        };
        if let Some(alpha) = &key_alpha {
            clear_masked_pixels(&mut rgba, alpha);
            draw_image_to_device(
                ctx,
                rgba,
                width,
                height,
                ImageColorSpace::PreconvertedRGBA,
                &image_matrix,
                None,
            );
        } else {
            let rgb = rgba_to_rgb(&rgba);
            draw_image_to_device(
                ctx,
                rgb,
                width,
                height,
                ImageColorSpace::DeviceRGB,
                &image_matrix,
                None,
            );
        }
    }
    Ok(())
}

/// Type 3 masked image: outer dict has InterleaveType, DataDict, MaskDict.
fn image_type3_form(
    ctx: &mut Context,
    outer_dict: stet_core::object::EntityId,
) -> Result<(), PsError> {
    // Extract outer dict keys
    let interleave_type =
        dict_get_int(ctx, outer_dict, b"InterleaveType").ok_or(PsError::TypeCheck)?;
    if !matches!(interleave_type, 1..=3) {
        return Err(PsError::RangeCheck);
    }

    let data_dict_obj = dict_get_obj(ctx, outer_dict, b"DataDict").ok_or(PsError::TypeCheck)?;
    let mask_dict_obj = dict_get_obj(ctx, outer_dict, b"MaskDict").ok_or(PsError::TypeCheck)?;

    let data_dict = match data_dict_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::TypeCheck),
    };
    let mask_dict = match mask_dict_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::TypeCheck),
    };

    // Extract DataDict parameters
    let img_w = dict_get_int(ctx, data_dict, b"Width").ok_or(PsError::Undefined)? as u32;
    let img_h = dict_get_int(ctx, data_dict, b"Height").ok_or(PsError::Undefined)? as u32;
    let img_bps =
        dict_get_int(ctx, data_dict, b"BitsPerComponent").ok_or(PsError::Undefined)? as u32;
    let img_matrix = dict_get_matrix(ctx, data_dict, b"ImageMatrix").ok_or(PsError::Undefined)?;
    let img_decode = dict_get_decode(ctx, data_dict).unwrap_or_default();
    let img_data_source = dict_get_obj(ctx, data_dict, b"DataSource");
    let img_multi = dict_get_obj(ctx, data_dict, b"MultipleDataSources")
        .and_then(|o| match o.value {
            PsValue::Bool(b) => Some(b),
            _ => None,
        })
        .unwrap_or(false);

    // Extract MaskDict parameters
    let mask_w = dict_get_int(ctx, mask_dict, b"Width").ok_or(PsError::Undefined)? as u32;
    let mask_h = dict_get_int(ctx, mask_dict, b"Height").ok_or(PsError::Undefined)? as u32;
    let mask_bps = dict_get_int(ctx, mask_dict, b"BitsPerComponent").unwrap_or(1) as u32;
    let mask_decode = dict_get_decode(ctx, mask_dict).unwrap_or_else(|| vec![0.0, 1.0]);
    let mask_data_source = dict_get_obj(ctx, mask_dict, b"DataSource");

    // Mask polarity from Decode (PLRM: decoded value 0 = paint, 1 = mask out):
    // [0 1] → raw 0 paints (polarity=true), [1 0] → raw 1 paints (polarity=false)
    let mask_polarity = mask_decode.first().copied().unwrap_or(0.0) < 0.5;

    // Determine ncomp from image Decode array or color space
    let ncomp = if img_decode.len() >= 2 {
        (img_decode.len() / 2) as u32
    } else {
        match ctx.gstate.color_space {
            ColorSpace::DeviceGray | ColorSpace::Indexed { .. } | ColorSpace::CIEBasedA { .. } => 1,
            ColorSpace::DeviceRGB
            | ColorSpace::CIEBasedABC { .. }
            | ColorSpace::CIEBasedDEF { .. } => 3,
            ColorSpace::DeviceCMYK | ColorSpace::CIEBasedDEFG { .. } => 4,
            ColorSpace::ICCBased { n, .. } => n,
            ColorSpace::Separation { .. } => 1,
            ColorSpace::DeviceN { num_colorants, .. } => num_colorants,
            // PLRM 4.10.5: a Pattern space cannot be the current space for an
            // image. Ghostscript raises rangecheck here; so do we.
            ColorSpace::Pattern { .. } => return Err(PsError::RangeCheck),
        }
    };

    let indexed_hival = match ctx.gstate.color_space {
        ColorSpace::Indexed { hival, .. } => Some(hival),
        _ => None,
    };
    let img_decode = if img_decode.is_empty() {
        default_decode(ncomp, img_bps, indexed_hival.is_some())
    } else {
        img_decode
    };

    // Pop the outer dict from operand stack
    ctx.o_stack.pop()?;

    // Read image and mask data based on InterleaveType
    let (img_data, mask_data) = match interleave_type {
        1 => read_type3_interleave1(
            ctx,
            img_data_source.ok_or(PsError::Undefined)?,
            img_multi,
            img_w,
            img_h,
            img_bps,
            ncomp,
        )?,
        2 => read_type3_interleave2(
            ctx,
            img_data_source.ok_or(PsError::Undefined)?,
            img_w,
            img_h,
            img_bps,
            ncomp,
            mask_w,
            mask_h,
        )?,
        3 => read_type3_interleave3(
            ctx,
            img_data_source.ok_or(PsError::Undefined)?,
            img_multi,
            mask_data_source.ok_or(PsError::Undefined)?,
            img_w,
            img_h,
            img_bps,
            ncomp,
            mask_w,
            mask_h,
            mask_bps,
        )?,
        _ => unreachable!(),
    };

    // Type 3 masked images: convert to RGBA at op time (stencil mask
    // needs alpha compositing, and these images are relatively rare)
    let mut rgba = match indexed_hival {
        Some(hival) => {
            let indices =
                indexed_image_indices(&img_data, img_w, img_h, img_bps, &img_decode, hival);
            indexed_rgba(ctx, &indices)
        }
        None => {
            let samples = unpack_samples(img_data, img_w, img_h, img_bps, ncomp);
            samples_to_rgba(ctx, &samples, img_w, img_h, ncomp, &img_decode)
        }
    };

    // Apply stencil mask to alpha channel
    apply_stencil_mask(
        &mut rgba,
        img_w,
        img_h,
        &mask_data,
        mask_w,
        mask_h,
        mask_bps,
        mask_polarity,
    );

    draw_image_to_device(
        ctx,
        rgba,
        img_w,
        img_h,
        ImageColorSpace::PreconvertedRGBA,
        &img_matrix,
        None,
    );
    Ok(())
}

/// InterleaveType 1: mask and image samples interleaved per pixel.
/// Data layout: [Mask, C1, C2, ..., Mask, C1, C2, ...] per pixel.
/// Mask uses same BPS as image. Single DataSource in DataDict.
fn read_type3_interleave1(
    ctx: &mut Context,
    data_source: PsObject,
    multi: bool,
    img_w: u32,
    img_h: u32,
    img_bps: u32,
    ncomp: u32,
) -> Result<(Vec<u8>, Vec<u8>), PsError> {
    let total_comp = 1 + ncomp; // mask + image components
    let bits_per_row = img_w as usize * total_comp as usize * img_bps as usize;
    let bytes_per_row = bits_per_row.div_ceil(8);
    let total_bytes = bytes_per_row * img_h as usize;

    let raw = if multi {
        read_multi_source_data(ctx, data_source, total_comp, img_w, img_h, img_bps)?
    } else if is_procedure(&data_source) {
        collect_proc_data(ctx, data_source, total_bytes)?
    } else {
        read_image_data(ctx, data_source, total_bytes)?
    };

    // Separate mask and image data
    if img_bps == 8 {
        // Simple byte-level separation
        let pixel_count = (img_w * img_h) as usize;
        let mut img_data = Vec::with_capacity(pixel_count * ncomp as usize);
        let mut mask_data = Vec::with_capacity(pixel_count);

        for row in 0..img_h as usize {
            let row_start = row * bytes_per_row;
            for col in 0..img_w as usize {
                let pixel_start = row_start + col * total_comp as usize;
                // First sample is mask
                mask_data.push(*raw.get(pixel_start).unwrap_or(&0));
                // Remaining samples are image components
                for c in 0..ncomp as usize {
                    img_data.push(*raw.get(pixel_start + 1 + c).unwrap_or(&0));
                }
            }
        }
        Ok((img_data, mask_data))
    } else {
        // Sub-byte or 12-bit: extract at bit level
        let img_bits_per_row = img_w as usize * ncomp as usize * img_bps as usize;
        let img_bytes_per_row = img_bits_per_row.div_ceil(8);
        let mask_bits_per_row = img_w as usize * img_bps as usize;
        let mask_bytes_per_row = mask_bits_per_row.div_ceil(8);

        let mut img_data = vec![0u8; img_bytes_per_row * img_h as usize];
        let mut mask_data = vec![0u8; mask_bytes_per_row * img_h as usize];

        for row in 0..img_h as usize {
            let src_row_start = row * bytes_per_row;
            let mut src_bit = 0usize;
            let mut img_bit = 0usize;
            let mut mask_bit = 0usize;

            for _col in 0..img_w as usize {
                // Extract mask sample
                let mask_val = extract_bits(&raw, src_row_start, src_bit, img_bps as usize);
                set_bits(
                    &mut mask_data,
                    row * mask_bytes_per_row,
                    mask_bit,
                    img_bps as usize,
                    mask_val,
                );
                src_bit += img_bps as usize;
                mask_bit += img_bps as usize;

                // Extract image samples
                for _ in 0..ncomp {
                    let val = extract_bits(&raw, src_row_start, src_bit, img_bps as usize);
                    set_bits(
                        &mut img_data,
                        row * img_bytes_per_row,
                        img_bit,
                        img_bps as usize,
                        val,
                    );
                    src_bit += img_bps as usize;
                    img_bit += img_bps as usize;
                }
            }
        }
        Ok((img_data, mask_data))
    }
}

/// InterleaveType 2: data interleaved by row blocks.
/// Block structure: [mask rows][image rows] repeated.
/// Mask is always 1 BPS.
#[expect(clippy::too_many_arguments)]
fn read_type3_interleave2(
    ctx: &mut Context,
    data_source: PsObject,
    img_w: u32,
    img_h: u32,
    img_bps: u32,
    ncomp: u32,
    mask_w: u32,
    mask_h: u32,
) -> Result<(Vec<u8>, Vec<u8>), PsError> {
    let mask_bytes_per_row = (mask_w as usize).div_ceil(8); // 1 bps
    let img_bits_per_row = img_w as usize * ncomp as usize * img_bps as usize;
    let img_bytes_per_row = img_bits_per_row.div_ceil(8);

    // Determine block structure from height ratio
    let (mask_rows_per_block, img_rows_per_block, num_blocks) = if img_h >= mask_h {
        let ratio = img_h.checked_div(mask_h).unwrap_or(1);
        (1usize, ratio as usize, mask_h as usize)
    } else {
        let ratio = mask_h.checked_div(img_h).unwrap_or(1);
        (ratio as usize, 1usize, img_h as usize)
    };

    let bytes_per_block =
        mask_rows_per_block * mask_bytes_per_row + img_rows_per_block * img_bytes_per_row;
    let total_bytes = bytes_per_block * num_blocks;

    let raw = if is_procedure(&data_source) {
        collect_proc_data(ctx, data_source, total_bytes)?
    } else {
        read_image_data(ctx, data_source, total_bytes)?
    };

    // Separate mask and image rows
    let mut mask_data = Vec::with_capacity(mask_bytes_per_row * mask_h as usize);
    let mut img_data = Vec::with_capacity(img_bytes_per_row * img_h as usize);

    let mut offset = 0;
    for _ in 0..num_blocks {
        for _ in 0..mask_rows_per_block {
            let end = (offset + mask_bytes_per_row).min(raw.len());
            if offset < raw.len() {
                mask_data.extend_from_slice(&raw[offset..end]);
            }
            offset += mask_bytes_per_row;
        }
        for _ in 0..img_rows_per_block {
            let end = (offset + img_bytes_per_row).min(raw.len());
            if offset < raw.len() {
                img_data.extend_from_slice(&raw[offset..end]);
            }
            offset += img_bytes_per_row;
        }
    }

    Ok((img_data, mask_data))
}

/// InterleaveType 3: separate data sources for image and mask.
#[expect(clippy::too_many_arguments)]
fn read_type3_interleave3(
    ctx: &mut Context,
    img_data_source: PsObject,
    img_multi: bool,
    mask_data_source: PsObject,
    img_w: u32,
    img_h: u32,
    img_bps: u32,
    ncomp: u32,
    mask_w: u32,
    mask_h: u32,
    mask_bps: u32,
) -> Result<(Vec<u8>, Vec<u8>), PsError> {
    // Read image data
    let img_bits_per_row = img_w as usize * ncomp as usize * img_bps as usize;
    let img_bytes_per_row = img_bits_per_row.div_ceil(8);
    let img_total = img_bytes_per_row * img_h as usize;

    let img_data = if img_multi {
        read_multi_source_data(ctx, img_data_source, ncomp, img_w, img_h, img_bps)?
    } else if is_procedure(&img_data_source) {
        collect_proc_data(ctx, img_data_source, img_total)?
    } else {
        read_image_data(ctx, img_data_source, img_total)?
    };

    // Read mask data
    let mask_bits_per_row = mask_w as usize * mask_bps as usize;
    let mask_bytes_per_row = mask_bits_per_row.div_ceil(8);
    let mask_total = mask_bytes_per_row * mask_h as usize;

    let mask_data = if is_procedure(&mask_data_source) {
        collect_proc_data(ctx, mask_data_source, mask_total)?
    } else {
        read_image_data(ctx, mask_data_source, mask_total)?
    };

    Ok((img_data, mask_data))
}

/// Apply a stencil mask to RGBA data, setting alpha=0 where mask says "don't paint".
#[expect(clippy::too_many_arguments)]
fn apply_stencil_mask(
    rgba: &mut [u8],
    img_w: u32,
    img_h: u32,
    mask_data: &[u8],
    mask_w: u32,
    mask_h: u32,
    mask_bps: u32,
    polarity: bool, // true: zero=paint (Decode [0,1]), false: nonzero=paint (Decode [1,0])
) {
    let mask_samples_per_row = mask_w as usize;
    let mask_bits_per_row = mask_samples_per_row * mask_bps as usize;
    let mask_bytes_per_row = mask_bits_per_row.div_ceil(8);

    for y in 0..img_h as usize {
        // Map image row to mask row (scale if dimensions differ)
        let mask_y = if mask_h == img_h {
            y
        } else {
            (y * mask_h as usize) / img_h as usize
        };

        for x in 0..img_w as usize {
            let mask_x = if mask_w == img_w {
                x
            } else {
                (x * mask_w as usize) / img_w as usize
            };

            // Extract mask sample value
            let sample = if mask_bps == 1 {
                let byte_idx = mask_y * mask_bytes_per_row + mask_x / 8;
                let bit_offset = 7 - (mask_x % 8);
                let byte_val = mask_data.get(byte_idx).copied().unwrap_or(0);
                (byte_val >> bit_offset) & 1
            } else if mask_bps == 8 {
                let idx = mask_y * mask_w as usize + mask_x;
                mask_data.get(idx).copied().unwrap_or(0)
            } else {
                // General case for other BPS
                extract_bits(
                    mask_data,
                    mask_y * mask_bytes_per_row,
                    mask_x * mask_bps as usize,
                    mask_bps as usize,
                ) as u8
            };

            // Determine if this pixel should paint (PLRM: decoded 0 = paint)
            // polarity=true (Decode [0,1]): raw 0 paints; polarity=false (Decode [1,0]): raw 1 paints
            let paint = if polarity { sample == 0 } else { sample != 0 };

            if !paint {
                let pi = (y * img_w as usize + x) * 4;
                if pi + 3 < rgba.len() {
                    // Zero all channels for valid premultiplied alpha
                    rgba[pi] = 0;
                    rgba[pi + 1] = 0;
                    rgba[pi + 2] = 0;
                    rgba[pi + 3] = 0;
                }
            }
        }
    }
}

/// Extract bits from a byte buffer at a specific bit position.
fn extract_bits(data: &[u8], byte_offset: usize, bit_pos: usize, num_bits: usize) -> u16 {
    let abs_bit = byte_offset * 8 + bit_pos;
    let byte_idx = abs_bit / 8;
    let bit_offset = abs_bit % 8;

    if byte_idx >= data.len() {
        return 0;
    }

    if num_bits <= 8 - bit_offset {
        // Fits within one byte
        let shift = 8 - bit_offset - num_bits;
        let mask = ((1u16 << num_bits) - 1) as u8;
        ((data[byte_idx] >> shift) & mask) as u16
    } else {
        // Spans two bytes
        let hi = data[byte_idx] as u16;
        let lo = data.get(byte_idx + 1).copied().unwrap_or(0) as u16;
        let combined = (hi << 8) | lo;
        let shift = 16 - bit_offset - num_bits;
        let mask = (1u16 << num_bits) - 1;
        (combined >> shift) & mask
    }
}

/// Set bits in a byte buffer at a specific bit position.
fn set_bits(data: &mut [u8], byte_offset: usize, bit_pos: usize, num_bits: usize, value: u16) {
    let abs_bit = byte_offset * 8 + bit_pos;
    let byte_idx = abs_bit / 8;
    let bit_offset = abs_bit % 8;

    if byte_idx >= data.len() {
        return;
    }

    if num_bits <= 8 - bit_offset {
        let shift = 8 - bit_offset - num_bits;
        let mask = ((1u16 << num_bits) - 1) as u8;
        data[byte_idx] &= !(mask << shift);
        data[byte_idx] |= (value as u8 & mask) << shift;
    } else if byte_idx + 1 < data.len() {
        let shift = 16 - bit_offset - num_bits;
        let mask = (1u16 << num_bits) - 1;
        let combined = ((data[byte_idx] as u16) << 8) | data[byte_idx + 1] as u16;
        let cleared = combined & !(mask << shift);
        let result = cleared | ((value & mask) << shift);
        data[byte_idx] = (result >> 8) as u8;
        data[byte_idx + 1] = result as u8;
    }
}

// ---------- imagemask operator ----------

/// `imagemask` — 5-operand form: width height polarity matrix datasrc imagemask → —
/// Dict form: dict imagemask → —
pub fn op_imagemask(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }

    let top = ctx.o_stack.peek(0)?;
    if matches!(top.value, PsValue::Dict(_)) {
        return imagemask_dict_form(ctx);
    }

    // 5-operand form
    if ctx.o_stack.len() < 5 {
        return Err(PsError::StackUnderflow);
    }
    let src_obj = ctx.o_stack.peek(0)?;
    let mat_obj = ctx.o_stack.peek(1)?;
    let pol_obj = ctx.o_stack.peek(2)?;
    let h_obj = ctx.o_stack.peek(3)?;
    let w_obj = ctx.o_stack.peek(4)?;

    let width = w_obj.as_i32().ok_or(PsError::TypeCheck)?;
    let height = h_obj.as_i32().ok_or(PsError::TypeCheck)?;
    let polarity = match pol_obj.value {
        PsValue::Bool(b) => b,
        _ => return Err(PsError::TypeCheck),
    };
    check_image_dimensions(width, height)?;
    let image_matrix = extract_matrix(ctx, mat_obj)?;

    // Calculate bytes needed: 1 bit per pixel, row-aligned
    let bits_per_row = width as usize;
    let bytes_per_row = bits_per_row.div_ceil(8);
    let total_bytes = bytes_per_row * height as usize;

    // Check if data source is a procedure (executable array)
    if is_procedure(&src_obj) {
        let procedure = src_obj;
        let color = ctx.gstate.color.clone();

        // Pop all 5 operands
        ctx.o_stack.pop()?; // src
        ctx.o_stack.pop()?; // matrix
        ctx.o_stack.pop()?; // polarity
        ctx.o_stack.pop()?; // height
        ctx.o_stack.pop()?; // width

        let data = collect_proc_data(ctx, procedure, total_bytes)?;
        draw_image_mask(
            ctx,
            data,
            width as u32,
            height as u32,
            color,
            polarity,
            &image_matrix,
        );
        return Ok(());
    }

    let data = read_image_data(ctx, src_obj, total_bytes)?;

    ctx.o_stack.pop()?; // src
    ctx.o_stack.pop()?; // matrix
    ctx.o_stack.pop()?; // polarity
    ctx.o_stack.pop()?; // height
    ctx.o_stack.pop()?; // width

    let color = ctx.gstate.color.clone();
    draw_image_mask(
        ctx,
        data,
        width as u32,
        height as u32,
        color,
        polarity,
        &image_matrix,
    );
    Ok(())
}

/// Dict form of imagemask
fn imagemask_dict_form(ctx: &mut Context) -> Result<(), PsError> {
    let dict_obj = ctx.o_stack.peek(0)?;
    let dict_entity = match dict_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::TypeCheck),
    };

    let width = dict_get_int(ctx, dict_entity, b"Width").ok_or(PsError::Undefined)? as u32;
    let height = dict_get_int(ctx, dict_entity, b"Height").ok_or(PsError::Undefined)? as u32;
    let image_matrix =
        dict_get_matrix(ctx, dict_entity, b"ImageMatrix").ok_or(PsError::Undefined)?;
    let data_source = dict_get_obj(ctx, dict_entity, b"DataSource").ok_or(PsError::Undefined)?;

    // Decode determines polarity: [1 0] → true, [0 1] → false
    let decode = dict_get_decode(ctx, dict_entity).unwrap_or_else(|| vec![0.0, 1.0]);
    let polarity = decode.first().copied().unwrap_or(0.0) > 0.5;

    let bits_per_row = width as usize;
    let bytes_per_row = bits_per_row.div_ceil(8);
    let total_bytes = bytes_per_row * height as usize;

    // Pop the dict before reading, as `op_image` already does. A procedure
    // data source runs while the data is read and must see the operand stack
    // the program set up for it, not this operator's own operand still sitting
    // on top of it.
    ctx.o_stack.pop()?; // dict

    let data = read_image_data(ctx, data_source, total_bytes)?;

    let color = ctx.gstate.color.clone();
    draw_image_mask(ctx, data, width, height, color, polarity, &image_matrix);
    Ok(())
}

/// Paint a stencil mask: the current colour through the mask's painted
/// samples, or the current pattern when one is set.
///
/// A pattern is painted across the image's parallelogram and shown through
/// the mask, the mask's painted samples white and the rest black in a
/// luminosity soft mask.
fn draw_image_mask(
    ctx: &mut Context,
    data: Vec<u8>,
    width: u32,
    height: u32,
    color: DeviceColor,
    polarity: bool,
    image_matrix: &Matrix,
) {
    let quad = match ctx.gstate.current_pattern {
        Some(_) => image_device_quad(ctx, width, height, image_matrix),
        None => None,
    };
    let Some(quad) = quad else {
        let cs = ImageColorSpace::Mask {
            color,
            polarity,
            spot_color: None,
        };
        draw_image_to_device(ctx, data, width, height, cs, image_matrix, None);
        return;
    };

    let row_bytes = (width as usize).div_ceil(8);
    let mut gray = vec![0u8; width as usize * height as usize];
    for (y, row) in gray.chunks_exact_mut(width as usize).enumerate() {
        let Some(bits) = data.get(y * row_bytes..) else {
            break;
        };
        for (x, sample) in row.iter_mut().enumerate() {
            let bit = bits.get(x / 8).is_some_and(|b| b >> (7 - x % 8) & 1 == 1);
            if bit == polarity {
                *sample = 255;
            }
        }
    }
    let mut mask = DisplayList::new();
    mask.push(DisplayElement::Image {
        sample_data: std::sync::Arc::new(gray),
        params: ImageParams {
            jpeg: None,
            width,
            height,
            color_space: ImageColorSpace::DeviceGray,
            bits_per_component: 8,
            ctm: ctx.gstate.ctm,
            image_matrix: *image_matrix,
            interpolate: false,
            mask_color: None,
            alpha: 1.0,
            blend_mode: 0,
            overprint: false,
            overprint_mode: 0,
            opm_paired: false,
            painted_channels: 0,
            is_device_cmyk: false,
            alpha_is_shape: false,
            rendering_intent: ctx.gstate.rendering_intent,
            transfer: Default::default(),
        },
    });

    let mut path = PsPath::new();
    path.segments
        .push(PathSegment::MoveTo(quad[0].0, quad[0].1));
    for &(x, y) in &quad[1..] {
        path.segments.push(PathSegment::LineTo(x, y));
    }
    path.segments.push(PathSegment::ClosePath);
    let bbox = [
        quad.iter().map(|p| p.0).fold(f64::INFINITY, f64::min),
        quad.iter().map(|p| p.1).fold(f64::INFINITY, f64::min),
        quad.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max),
        quad.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max),
    ];

    let start = ctx.current_display_list_mut().len();
    crate::paint_ops::push_fill_element(ctx, path, FillRule::NonZeroWinding);
    let content = ctx.current_display_list_mut().split_off(start);

    let parent_clip_bbox = ctx
        .gstate
        .clip_path
        .as_ref()
        .and_then(crate::transparency_ops::path_device_bbox);
    ctx.current_display_list_mut()
        .push(DisplayElement::SoftMasked {
            mask,
            content,
            params: SoftMaskParams {
                subtype: SoftMaskSubtype::Luminosity,
                bbox,
                backdrop_color: None,
                transfer_invert: false,
                has_nested_mask_scope: false,
                parent_clip_bbox,
            },
            mask_cache: std::sync::Arc::new(std::sync::Mutex::new(None)),
        });
}

/// The corners of an image in device space, in order round its edge, or
/// `None` when its matrix cannot be inverted.
fn image_device_quad(
    ctx: &Context,
    width: u32,
    height: u32,
    image_matrix: &Matrix,
) -> Option<[(f64, f64); 4]> {
    let to_user = image_matrix.invert()?;
    let (w, h) = (width as f64, height as f64);
    Some([(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)].map(|(x, y)| {
        let (ux, uy) = to_user.transform_point(x, y);
        ctx.gstate.ctm.transform_point(ux, uy)
    }))
}

// ---------- colorimage operator ----------

/// `colorimage`: w h bps matrix datasrc multi ncomp colorimage → —
pub fn op_colorimage(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }

    let ncomp_obj = ctx.o_stack.peek(0)?;
    let multi_obj = ctx.o_stack.peek(1)?;

    let ncomp = ncomp_obj.as_i32().ok_or(PsError::TypeCheck)?;
    let multi = match multi_obj.value {
        PsValue::Bool(b) => b,
        _ => return Err(PsError::TypeCheck),
    };

    if !matches!(ncomp, 1 | 3 | 4) {
        return Err(PsError::RangeCheck);
    }

    // Determine how many data sources
    let num_sources = if multi { ncomp as usize } else { 1 };
    // Stack: w h bps matrix [datasrc...] multi ncomp
    // Actually: w h bps matrix datasrc multi ncomp  (for single src)
    //   or:     w h bps matrix src1 src2 src3 multi ncomp  (for multi=true)
    // Total stack items: w, h, bps, matrix = 4, plus src(s), plus multi, ncomp = 2
    let total_needed = 4 + num_sources + 2;
    if ctx.o_stack.len() < total_needed {
        return Err(PsError::StackUnderflow);
    }

    // Peek remaining arguments
    let mat_idx = 2 + num_sources; // from top: ncomp, multi, src(s)..., matrix
    let bps_idx = mat_idx + 1;
    let h_idx = bps_idx + 1;
    let w_idx = h_idx + 1;

    let mat_obj = ctx.o_stack.peek(mat_idx)?;
    let bps_obj = ctx.o_stack.peek(bps_idx)?;
    let h_obj = ctx.o_stack.peek(h_idx)?;
    let w_obj = ctx.o_stack.peek(w_idx)?;

    let width = w_obj.as_i32().ok_or(PsError::TypeCheck)?;
    let height = h_obj.as_i32().ok_or(PsError::TypeCheck)?;
    let bps = bps_obj.as_i32().ok_or(PsError::TypeCheck)?;
    check_image_dimensions(width, height)?;
    if !matches!(bps, 1 | 2 | 4 | 8 | 12 | 16) {
        return Err(PsError::RangeCheck);
    }
    let image_matrix = extract_matrix(ctx, mat_obj)?;

    // Read data
    let bits_per_row = width as usize * ncomp as usize * bps as usize;
    let bytes_per_row = bits_per_row.div_ceil(8);
    let total_bytes = bytes_per_row * height as usize;

    let data = if multi && num_sources > 1 {
        // Multiple data sources — check if any are procedures
        let first_src = ctx.o_stack.peek(2 + (num_sources - 1))?;
        if is_procedure(&first_src) {
            // Procedure data sources — call each synchronously
            let bits_per_comp_row = width as usize * bps as usize;
            let bytes_per_comp_row = bits_per_comp_row.div_ceil(8);
            let total_comp_bytes = bytes_per_comp_row * height as usize;

            // Collect all procedure objects (from bottom to top on stack)
            let mut procedures = Vec::new();
            for i in 0..num_sources {
                procedures.push(ctx.o_stack.peek(2 + (num_sources - 1 - i))?);
            }

            // Pop all operands
            for _ in 0..(w_idx + 1) {
                ctx.o_stack.pop()?;
            }

            // Read row-by-row: for each scanline, call each procedure once.
            // The data sources typically share a single currentfile, so they
            // must be called in interleaved order (R-row, G-row, B-row, repeat).
            let mut comp_data: Vec<Vec<u8>> = (0..num_sources)
                .map(|_| Vec::with_capacity(total_comp_bytes))
                .collect();
            for _row in 0..height {
                for (c, proc_obj) in procedures.iter().enumerate() {
                    ctx.exec_sync(*proc_obj)?;
                    if let Ok(result) = ctx.o_stack.peek(0) {
                        if let PsValue::String { entity, start, len } = result.value {
                            let bytes = ctx.strings.get(entity, start, len).to_vec();
                            ctx.o_stack.pop()?;
                            comp_data[c].extend_from_slice(&bytes);
                        } else {
                            ctx.o_stack.pop()?;
                        }
                    }
                }
            }
            let data = interleave_components(
                &comp_data,
                width as u32,
                height as u32,
                bps as u32,
                ncomp as u32,
            );

            let samples =
                unpack_samples(data, width as u32, height as u32, bps as u32, ncomp as u32);
            let cs = colorimage_color_space(ncomp);
            draw_image_to_device(
                ctx,
                samples,
                width as u32,
                height as u32,
                cs,
                &image_matrix,
                None,
            );
            return Ok(());
        }

        // Non-procedure multiple data sources — read each, then interleave
        let bits_per_comp_row = width as usize * bps as usize;
        let bytes_per_comp_row = bits_per_comp_row.div_ceil(8);
        let total_comp_bytes = bytes_per_comp_row * height as usize;

        let mut comp_data = Vec::new();
        for i in 0..num_sources {
            let src_obj = ctx.o_stack.peek(2 + (num_sources - 1 - i))?;
            let d = read_image_data(ctx, src_obj, total_comp_bytes)?;
            comp_data.push(d);
        }
        interleave_components(
            &comp_data,
            width as u32,
            height as u32,
            bps as u32,
            ncomp as u32,
        )
    } else {
        // Single source
        let src_obj = ctx.o_stack.peek(2)?;
        if is_procedure(&src_obj) {
            let procedure = src_obj;
            // Pop all operands before calling procedure
            for _ in 0..(w_idx + 1) {
                ctx.o_stack.pop()?;
            }
            let data = collect_proc_data(ctx, procedure, total_bytes)?;
            let samples =
                unpack_samples(data, width as u32, height as u32, bps as u32, ncomp as u32);
            let cs = colorimage_color_space(ncomp);
            draw_image_to_device(
                ctx,
                samples,
                width as u32,
                height as u32,
                cs,
                &image_matrix,
                None,
            );
            return Ok(());
        }
        read_image_data(ctx, src_obj, total_bytes)?
    };

    // Pop all
    for _ in 0..(w_idx + 1) {
        ctx.o_stack.pop()?;
    }

    let samples = unpack_samples(data, width as u32, height as u32, bps as u32, ncomp as u32);
    let cs = colorimage_color_space(ncomp);
    draw_image_to_device(
        ctx,
        samples,
        width as u32,
        height as u32,
        cs,
        &image_matrix,
        None,
    );
    Ok(())
}

/// Map colorimage ncomp to ImageColorSpace.
fn colorimage_color_space(ncomp: i32) -> ImageColorSpace {
    match ncomp {
        1 => ImageColorSpace::DeviceGray,
        3 => ImageColorSpace::DeviceRGB,
        4 => ImageColorSpace::DeviceCMYK,
        _ => ImageColorSpace::DeviceRGB,
    }
}

// ---------- Helper functions ----------

/// Extract a 6-element matrix from a PsObject (array).
fn extract_matrix(ctx: &Context, obj: PsObject) -> Result<Matrix, PsError> {
    match obj.value {
        PsValue::Array { entity, start, len } => {
            if len < 6 {
                return Err(PsError::RangeCheck);
            }
            let mut vals = [0.0f64; 6];
            for (i, val) in vals.iter_mut().enumerate() {
                let elem = ctx.arrays.get_element(entity, start + i as u32);
                *val = elem.as_f64().ok_or(PsError::TypeCheck)?;
            }
            Ok(Matrix::new(
                vals[0], vals[1], vals[2], vals[3], vals[4], vals[5],
            ))
        }
        _ => Err(PsError::TypeCheck),
    }
}

/// Read image data from a source object (string, file, or procedure).
fn read_image_data(
    ctx: &mut Context,
    src: PsObject,
    bytes_needed: usize,
) -> Result<Vec<u8>, PsError> {
    match src.value {
        PsValue::String { entity, start, len } => {
            if (len as usize) < bytes_needed {
                return Err(PsError::IOError);
            }
            let data = ctx.strings.get(entity, start, len).to_vec();
            Ok(data)
        }
        PsValue::File(entity) => {
            // A filter whose data source is a procedure only runs that
            // procedure now, with the image operator's operands in place.
            ctx.pump_proc_sources(entity)?;
            ctx.files.expect_read(entity, bytes_needed);
            let mut buf = vec![0u8; bytes_needed];
            let n = ctx
                .files
                .read_into(entity, &mut buf)
                .map_err(|_| PsError::IOError)?;
            buf.truncate(n);
            Ok(buf)
        }
        _ => {
            if is_procedure(&src) {
                collect_proc_data(ctx, src, bytes_needed)
            } else {
                Err(PsError::TypeCheck)
            }
        }
    }
}

/// Read data from multiple data sources and interleave pixel-by-pixel.
///
/// When MultipleDataSources is true, DataSource is an array of N separate
/// sources (one per color component). For procedure sources, reads row-by-row
/// in round-robin order (proc0-row, proc1-row, ..., repeat) because procedures
/// typically share currentfile with interleaved row data.
fn read_multi_source_data(
    ctx: &mut Context,
    ds_array: PsObject,
    ncomp: u32,
    width: u32,
    height: u32,
    bps: u32,
) -> Result<Vec<u8>, PsError> {
    let (entity, start, len) = match ds_array.value {
        PsValue::Array { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };

    if len < ncomp {
        return Err(PsError::RangeCheck);
    }

    let bits_per_row = width as usize * bps as usize;
    let bytes_per_row = bits_per_row.div_ceil(8);
    let bytes_per_component = bytes_per_row * height as usize;

    // Collect source objects
    let mut sources: Vec<PsObject> = Vec::with_capacity(ncomp as usize);
    for i in 0..ncomp {
        sources.push(ctx.arrays.get_element(entity, start + i));
    }

    let all_procedures = sources.iter().all(is_procedure);

    let component_data = if all_procedures {
        // Round-robin reading: for each row, call each procedure once.
        // This is required because procedures typically share currentfile,
        // where data is interleaved (C-row, M-row, Y-row, K-row, ...).
        let mut comp_data: Vec<Vec<u8>> = (0..ncomp as usize)
            .map(|_| Vec::with_capacity(bytes_per_component))
            .collect();

        for _row in 0..height {
            for (c, proc_obj) in sources.iter().enumerate() {
                ctx.exec_sync(*proc_obj)?;
                if let Ok(result) = ctx.o_stack.peek(0) {
                    if let PsValue::String { entity, start, len } = result.value {
                        let bytes = ctx.strings.get(entity, start, len).to_vec();
                        ctx.o_stack.pop()?;
                        comp_data[c].extend_from_slice(&bytes);
                    } else {
                        ctx.o_stack.pop()?;
                    }
                }
            }
        }
        comp_data
    } else {
        // Non-procedure sources: read sequentially (each has independent data)
        let mut comp_data: Vec<Vec<u8>> = Vec::with_capacity(ncomp as usize);
        for src in &sources {
            let data = read_image_data(ctx, *src, bytes_per_component)?;
            comp_data.push(data);
        }
        comp_data
    };

    // Interleave components
    Ok(interleave_components(
        &component_data,
        width,
        height,
        bps,
        ncomp,
    ))
}

/// Unpack samples from raw data (1/2/4/8/12/16 bits) to 8-bit values.
/// Expand packed image samples to one byte per component.
///
/// Takes the raw buffer **by value** so the `bps == 8` case — by far the most
/// common — can hand it straight back instead of cloning it. Copying there
/// doubled peak memory for every 8-bit image, which is ruinous on large ones:
/// a 23800x33681 RGB scan (802 Mpx, 2293 MB of samples, as Ghostscript's
/// `ps2write` inlines it) held both buffers at once and peaked over 4.6 GB.
///
/// The narrower `bps` paths still build a second buffer, but there the output
/// is genuinely a different size from the input.
fn unpack_samples(raw: Vec<u8>, width: u32, height: u32, bps: u32, ncomp: u32) -> Vec<u8> {
    if bps == 8 {
        return raw;
    }

    let total_samples = (width as usize) * (height as usize) * (ncomp as usize);
    let mut result = Vec::with_capacity(total_samples);

    if bps == 16 {
        // 16-bit samples are two big-endian bytes, reduced to the nearest
        // 8-bit value, which is what the rest of the pipeline works in. An
        // Indexed image's samples are indices, read by
        // `indexed_image_indices` instead.
        for i in 0..total_samples {
            let byte = |j: usize| raw.get(j).copied().unwrap_or(0);
            result.push(to_8bit(
                u16::from_be_bytes([byte(i * 2), byte(i * 2 + 1)]),
                16,
            ));
        }
    } else if bps == 12 {
        // 12-bit samples: each sample is 1.5 bytes
        let bits_per_row = width as usize * ncomp as usize * 12;
        let bytes_per_row = bits_per_row.div_ceil(8);

        for row in 0..height as usize {
            let row_start = row * bytes_per_row;
            let mut bit_pos = 0usize;
            for _ in 0..(width as usize * ncomp as usize) {
                let byte_idx = row_start + bit_pos / 8;
                let bit_offset = bit_pos % 8;
                if byte_idx + 1 >= raw.len() {
                    result.push(0);
                    bit_pos += 12;
                    continue;
                }
                let sample = if bit_offset == 0 {
                    ((raw[byte_idx] as u16) << 4) | ((raw[byte_idx + 1] as u16) >> 4)
                } else {
                    // bit_offset == 4
                    ((raw[byte_idx] as u16 & 0x0F) << 8)
                        | raw.get(byte_idx + 1).copied().unwrap_or(0) as u16
                };
                // Reduce 12-bit to the nearest 8-bit value.
                result.push(to_8bit(sample, 12));
                bit_pos += 12;
            }
        }
    } else {
        // 1, 2, or 4 bits per sample
        let mask = ((1u16 << bps) - 1) as u8;
        let samples_per_byte = 8 / bps as usize;
        let samples_per_row = width as usize * ncomp as usize;
        let bytes_per_row = (samples_per_row * bps as usize).div_ceil(8);
        let max_val = mask as f64;

        for row in 0..height as usize {
            let row_start = row * bytes_per_row;
            for s in 0..samples_per_row {
                let byte_idx = row_start + s / samples_per_byte;
                let bit_offset = (samples_per_byte - 1 - (s % samples_per_byte)) * bps as usize;
                let byte_val = raw.get(byte_idx).copied().unwrap_or(0);
                let sample = (byte_val >> bit_offset) & mask;
                // Scale to 8-bit
                result.push((sample as f64 / max_val * 255.0).round() as u8);
            }
        }
    }

    result
}

/// An image's Decode when its dictionary gives none: 0 to 1 for each
/// component, or 0 to 2^bps - 1 for an index, so that each sample is its
/// index.
fn default_decode(ncomp: u32, bps: u32, indexed: bool) -> Vec<f64> {
    if indexed {
        vec![0.0, ((1u32 << bps) - 1) as f64]
    } else {
        (0..ncomp).flat_map(|_| [0.0, 1.0]).collect()
    }
}

/// The palette index of each sample of an image in an Indexed space
/// (PLRM 3e §4.10.5): the sample through `decode`, rounded and clipped
/// to 0 to `hival` as `setcolor` takes an index. One per pixel; a short
/// buffer gives index 0.
///
/// A 12- or 16-bit index was cut to its high 8 bits, so index 5 of a
/// 16-bit image was 0, and the Decode was not applied at all.
fn indexed_image_indices(
    raw: &[u8],
    width: u32,
    height: u32,
    bps: u32,
    decode: &[f64],
    hival: u32,
) -> Vec<u16> {
    let max = (1u32 << bps) - 1;
    let d0 = decode.first().copied().unwrap_or(0.0);
    let d1 = decode.get(1).copied().unwrap_or(max as f64);
    // Every possible sample's index, computed once.
    let table: Vec<u16> = (0..=max)
        .map(|v| {
            (d0 + v as f64 * (d1 - d0) / max as f64)
                .round()
                .clamp(0.0, hival as f64) as u16
        })
        .collect();
    let (width, height, bps) = (width as usize, height as usize, bps as usize);
    let row_bits = (width * bps).div_ceil(8) * 8;
    let sample = |bit: usize| -> usize {
        match bps {
            8 => raw.get(bit / 8).copied().unwrap_or(0) as usize,
            16 => {
                let at = bit / 8;
                let byte = |j: usize| raw.get(j).copied().unwrap_or(0) as usize;
                (byte(at) << 8) | byte(at + 1)
            }
            _ => (0..bps).fold(0, |v, k| {
                let b = bit + k;
                let byte = raw.get(b / 8).copied().unwrap_or(0);
                (v << 1) | ((byte >> (7 - b % 8)) & 1) as usize
            }),
        }
    };
    let mut indices = Vec::with_capacity(width * height);
    for row in 0..height {
        for x in 0..width {
            indices.push(table[sample(row * row_bits + x * bps)]);
        }
    }
    indices
}

/// RGBA for an image in the current Indexed space, one pixel per index.
fn indexed_rgba(ctx: &mut Context, indices: &[u16]) -> Vec<u8> {
    let space = ctx.gstate.color_space.clone();
    let palette = indexed_rgb_palette(ctx, &space);
    let to_byte = |v: f64| (v * 255.0).round().clamp(0.0, 255.0) as u8;
    let mut rgba = vec![255u8; indices.len() * 4];
    for (px, &i) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(indices) {
        let color = palette
            .get(i as usize)
            .cloned()
            .unwrap_or_else(DeviceColor::black);
        px[0] = to_byte(color.r);
        px[1] = to_byte(color.g);
        px[2] = to_byte(color.b);
    }
    rgba
}

/// Convert 8-bit samples to RGBA, applying decode array and color space conversion.
fn samples_to_rgba(
    ctx: &mut Context,
    samples: &[u8],
    width: u32,
    height: u32,
    ncomp: u32,
    decode: &[f64],
) -> Vec<u8> {
    let pixel_count = width as usize * height as usize;
    let mut rgba = vec![255u8; pixel_count * 4]; // Pre-fill alpha = 255
    let intent = intent_from_byte(ctx.gstate.rendering_intent);

    // Each sample is an index into the palette.
    if let ColorSpace::Indexed { .. } = ctx.gstate.color_space {
        let indices: Vec<u16> = (0..pixel_count)
            .map(|i| samples.get(i).copied().unwrap_or(0) as u16)
            .collect();
        return indexed_rgba(ctx, &indices);
    }

    // ICC-based bulk image conversion
    if let ColorSpace::ICCBased {
        profile_hash: Some(ref hash),
        ..
    } = ctx.gstate.color_space
    {
        let hash = *hash;
        // Apply decode to get 8-bit samples, then bulk-convert
        let decoded_samples = if is_identity_decode(decode, ncomp) {
            // Fast path: decode is identity [0 1 0 1 ...], use raw samples
            None
        } else {
            // Apply decode mapping
            let mut decoded = vec![0u8; pixel_count * ncomp as usize];
            for i in 0..pixel_count {
                for c in 0..ncomp as usize {
                    let raw =
                        samples.get(i * ncomp as usize + c).copied().unwrap_or(0) as f64 / 255.0;
                    let d_min = decode.get(c * 2).copied().unwrap_or(0.0);
                    let d_max = decode.get(c * 2 + 1).copied().unwrap_or(1.0);
                    let val = d_min + raw * (d_max - d_min);
                    decoded[i * ncomp as usize + c] = (val.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            Some(decoded)
        };
        let src = decoded_samples.as_deref().unwrap_or(samples);
        if let Some(rgb_data) =
            ctx.icc_cache
                .convert_image_8bit_with_intent(&hash, src, pixel_count, intent)
        {
            // Convert RGB to RGBA
            for i in 0..pixel_count {
                let pi = i * 4;
                let ri = i * 3;
                rgba[pi] = rgb_data[ri];
                rgba[pi + 1] = rgb_data[ri + 1];
                rgba[pi + 2] = rgb_data[ri + 2];
                // alpha stays 255
            }
            return rgba;
        }
    }

    // System CMYK profile bulk conversion for DeviceCMYK images
    if matches!(ctx.gstate.color_space, ColorSpace::DeviceCMYK)
        && ncomp == 4
        && let Some(hash) = ctx.icc_cache.default_cmyk_hash().copied()
    {
        let decoded_samples = if is_identity_decode(decode, ncomp) {
            None
        } else {
            let mut decoded = vec![0u8; pixel_count * 4];
            for i in 0..pixel_count {
                for c in 0..4usize {
                    let raw = samples.get(i * 4 + c).copied().unwrap_or(0) as f64 / 255.0;
                    let d_min = decode.get(c * 2).copied().unwrap_or(0.0);
                    let d_max = decode.get(c * 2 + 1).copied().unwrap_or(1.0);
                    let val = d_min + raw * (d_max - d_min);
                    decoded[i * 4 + c] = (val.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            Some(decoded)
        };
        let src = decoded_samples.as_deref().unwrap_or(samples);
        if let Some(rgb_data) =
            ctx.icc_cache
                .convert_image_8bit_with_intent(&hash, src, pixel_count, intent)
        {
            for i in 0..pixel_count {
                let pi = i * 4;
                let ri = i * 3;
                rgba[pi] = rgb_data[ri];
                rgba[pi + 1] = rgb_data[ri + 1];
                rgba[pi + 2] = rgb_data[ri + 2];
            }
            return rgba;
        }
    }

    // CIE-based image conversion: run each pixel through CIE pipeline
    let cie_color_space = ctx.gstate.color_space.clone();
    match &cie_color_space {
        ColorSpace::CIEBasedABC { params, .. } => {
            let params = params.clone();
            for i in 0..pixel_count {
                let si = i * 3;
                let pi = i * 4;
                let mut comp = [0.0f64; 3];
                for (c, comp_val) in comp.iter_mut().enumerate() {
                    let raw = samples.get(si + c).copied().unwrap_or(0) as f64 / 255.0;
                    let d_min = decode.get(c * 2).copied().unwrap_or(0.0);
                    let d_max = decode.get(c * 2 + 1).copied().unwrap_or(1.0);
                    *comp_val = (d_min + raw * (d_max - d_min)).clamp(0.0, 1.0);
                }
                let color = DeviceColor::from_cie_abc(comp[0], comp[1], comp[2], &params);
                rgba[pi] = (color.r * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 1] = (color.g * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 2] = (color.b * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            return rgba;
        }
        ColorSpace::CIEBasedA { params, .. } => {
            let params = params.clone();
            for i in 0..pixel_count {
                let pi = i * 4;
                let raw = samples.get(i).copied().unwrap_or(0) as f64 / 255.0;
                let d_min = decode.first().copied().unwrap_or(0.0);
                let d_max = decode.get(1).copied().unwrap_or(1.0);
                let val = (d_min + raw * (d_max - d_min)).clamp(0.0, 1.0);
                let color = DeviceColor::from_cie_a(val, &params);
                rgba[pi] = (color.r * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 1] = (color.g * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 2] = (color.b * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            return rgba;
        }
        ColorSpace::CIEBasedDEF { params, .. } => {
            let params = params.clone();
            for i in 0..pixel_count {
                let si = i * 3;
                let pi = i * 4;
                let mut comp = [0.0f64; 3];
                for (c, comp_val) in comp.iter_mut().enumerate() {
                    let raw = samples.get(si + c).copied().unwrap_or(0) as f64 / 255.0;
                    let d_min = decode.get(c * 2).copied().unwrap_or(0.0);
                    let d_max = decode.get(c * 2 + 1).copied().unwrap_or(1.0);
                    *comp_val = (d_min + raw * (d_max - d_min)).clamp(0.0, 1.0);
                }
                let color = DeviceColor::from_cie_def(comp[0], comp[1], comp[2], &params);
                rgba[pi] = (color.r * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 1] = (color.g * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 2] = (color.b * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            return rgba;
        }
        ColorSpace::CIEBasedDEFG { params, .. } => {
            let params = params.clone();
            for i in 0..pixel_count {
                let si = i * 4;
                let pi = i * 4;
                let mut comp = [0.0f64; 4];
                for (c, comp_val) in comp.iter_mut().enumerate() {
                    let raw = samples.get(si + c).copied().unwrap_or(0) as f64 / 255.0;
                    let d_min = decode.get(c * 2).copied().unwrap_or(0.0);
                    let d_max = decode.get(c * 2 + 1).copied().unwrap_or(1.0);
                    *comp_val = (d_min + raw * (d_max - d_min)).clamp(0.0, 1.0);
                }
                let color = DeviceColor::from_cie_defg(comp[0], comp[1], comp[2], comp[3], &params);
                rgba[pi] = (color.r * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 1] = (color.g * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 2] = (color.b * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            return rgba;
        }
        _ => {}
    }

    for i in 0..pixel_count {
        let si = i * ncomp as usize;
        let pi = i * 4;

        match ncomp {
            1 => {
                // Grayscale
                let raw = samples.get(si).copied().unwrap_or(0) as f64 / 255.0;
                let d_min = decode.first().copied().unwrap_or(0.0);
                let d_max = decode.get(1).copied().unwrap_or(1.0);
                let val = d_min + raw * (d_max - d_min);
                let v = (val.clamp(0.0, 1.0) * 255.0).round() as u8;
                rgba[pi] = v;
                rgba[pi + 1] = v;
                rgba[pi + 2] = v;
            }
            3 => {
                // RGB
                for c in 0..3 {
                    let raw = samples.get(si + c).copied().unwrap_or(0) as f64 / 255.0;
                    let d_min = decode.get(c * 2).copied().unwrap_or(0.0);
                    let d_max = decode.get(c * 2 + 1).copied().unwrap_or(1.0);
                    let val = d_min + raw * (d_max - d_min);
                    rgba[pi + c] = (val.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            4 => {
                // CMYK → RGB
                let mut cmyk = [0.0f64; 4];
                for (c, val) in cmyk.iter_mut().enumerate() {
                    let raw = samples.get(si + c).copied().unwrap_or(0) as f64 / 255.0;
                    let d_min = decode.get(c * 2).copied().unwrap_or(0.0);
                    let d_max = decode.get(c * 2 + 1).copied().unwrap_or(1.0);
                    *val = (d_min + raw * (d_max - d_min)).clamp(0.0, 1.0);
                }
                let color = DeviceColor::from_cmyk_icc_with_intent(
                    cmyk[0],
                    cmyk[1],
                    cmyk[2],
                    cmyk[3],
                    intent,
                    &mut ctx.icc_cache,
                );
                rgba[pi] = (color.r * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 1] = (color.g * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[pi + 2] = (color.b * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            _ => {}
        }
    }

    rgba
}

/// Clear the RGBA pixels whose `alpha` is 0: a colour key's masked pixels
/// ([`ColorKey::alpha`]).
fn clear_masked_pixels(rgba: &mut [u8], alpha: &[u8]) {
    for (px, &a) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(alpha) {
        if a == 0 {
            *px = [0; 4];
        }
    }
}

/// Apply decode array to 8-bit samples, returning decoded 8-bit samples.
fn apply_decode(samples: &[u8], ncomp: u32, decode: &[f64]) -> Vec<u8> {
    let mut result = vec![0u8; samples.len()];
    let nc = ncomp as usize;
    for (i, &raw) in samples.iter().enumerate() {
        let c = i % nc;
        let d_min = decode.get(c * 2).copied().unwrap_or(0.0);
        let d_max = decode.get(c * 2 + 1).copied().unwrap_or(1.0);
        let val = d_min + (raw as f64 / 255.0) * (d_max - d_min);
        result[i] = (val.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    result
}

/// Convert RGBA data to RGB (strip alpha channel).
fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let npixels = rgba.len() / 4;
    let mut rgb = Vec::with_capacity(npixels * 3);
    for px in rgba.as_chunks::<4>().0 {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    rgb
}

/// Check if a decode array is the identity mapping [0 1 0 1 ...].
fn is_identity_decode(decode: &[f64], ncomp: u32) -> bool {
    if decode.len() != (ncomp as usize * 2) {
        return decode.is_empty();
    }
    for c in 0..ncomp as usize {
        if (decode[c * 2] - 0.0).abs() > f64::EPSILON
            || (decode[c * 2 + 1] - 1.0).abs() > f64::EPSILON
        {
            return false;
        }
    }
    true
}

/// Interleave separate component data into a single buffer.
fn interleave_components(
    comp_data: &[Vec<u8>],
    width: u32,
    height: u32,
    bps: u32,
    ncomp: u32,
) -> Vec<u8> {
    if bps == 8 {
        // Simple byte interleave
        let pixel_count = width as usize * height as usize;
        let mut result = Vec::with_capacity(pixel_count * ncomp as usize);
        for i in 0..pixel_count {
            for comp in comp_data {
                result.push(comp.get(i).copied().unwrap_or(0));
            }
        }
        result
    } else {
        // Sub-byte or 12-bit: unpack each component's samples, interleave, repack
        let pixel_count = width as usize * height as usize;

        // Unpack each component to individual sample values
        let unpacked: Vec<Vec<u16>> = comp_data
            .iter()
            .map(|data| unpack_raw_samples(data, width, height, bps))
            .collect();

        // Interleave: pixel0_comp0, pixel0_comp1, ..., pixel1_comp0, ...
        let interleaved_samples = ncomp as usize * pixel_count;
        let mut interleaved = Vec::with_capacity(interleaved_samples);
        for i in 0..pixel_count {
            for comp in &unpacked {
                interleaved.push(comp.get(i).copied().unwrap_or(0));
            }
        }

        // Repack into bytes
        repack_samples(&interleaved, width, height, bps, ncomp)
    }
}

/// Unpack raw sample values (without scaling to 8-bit) from packed bytes.
fn unpack_raw_samples(raw: &[u8], width: u32, height: u32, bps: u32) -> Vec<u16> {
    let samples_per_row = width as usize;
    let total_samples = samples_per_row * height as usize;
    let mut result = Vec::with_capacity(total_samples);

    if bps == 12 {
        let bits_per_row = samples_per_row * 12;
        let bytes_per_row = bits_per_row.div_ceil(8);
        for row in 0..height as usize {
            let row_start = row * bytes_per_row;
            let mut bit_pos = 0usize;
            for _ in 0..samples_per_row {
                let byte_idx = row_start + bit_pos / 8;
                let bit_offset = bit_pos % 8;
                let sample = if byte_idx + 1 >= raw.len() {
                    0
                } else if bit_offset == 0 {
                    ((raw[byte_idx] as u16) << 4) | ((raw[byte_idx + 1] as u16) >> 4)
                } else {
                    ((raw[byte_idx] as u16 & 0x0F) << 8)
                        | raw.get(byte_idx + 1).copied().unwrap_or(0) as u16
                };
                result.push(sample);
                bit_pos += 12;
            }
        }
    } else {
        let mask = ((1u16 << bps) - 1) as u8;
        let samples_per_byte = 8 / bps as usize;
        let bytes_per_row = (samples_per_row * bps as usize).div_ceil(8);
        for row in 0..height as usize {
            let row_start = row * bytes_per_row;
            for s in 0..samples_per_row {
                let byte_idx = row_start + s / samples_per_byte;
                let bit_offset = (samples_per_byte - 1 - (s % samples_per_byte)) * bps as usize;
                let byte_val = raw.get(byte_idx).copied().unwrap_or(0);
                result.push(((byte_val >> bit_offset) & mask) as u16);
            }
        }
    }
    result
}

/// Repack interleaved sample values into packed bytes.
fn repack_samples(samples: &[u16], width: u32, height: u32, bps: u32, ncomp: u32) -> Vec<u8> {
    let samples_per_row = width as usize * ncomp as usize;

    if bps == 12 {
        let bits_per_row = samples_per_row * 12;
        let bytes_per_row = bits_per_row.div_ceil(8);
        let mut result = vec![0u8; bytes_per_row * height as usize];
        for row in 0..height as usize {
            let row_start = row * bytes_per_row;
            let mut bit_pos = 0usize;
            for s in 0..samples_per_row {
                let sample_idx = row * samples_per_row + s;
                let val = samples.get(sample_idx).copied().unwrap_or(0) & 0xFFF;
                let byte_idx = row_start + bit_pos / 8;
                let bit_offset = bit_pos % 8;
                if byte_idx < result.len() {
                    if bit_offset == 0 {
                        result[byte_idx] = (val >> 4) as u8;
                        if byte_idx + 1 < result.len() {
                            result[byte_idx + 1] = ((val & 0x0F) << 4) as u8;
                        }
                    } else {
                        result[byte_idx] |= (val >> 8) as u8;
                        if byte_idx + 1 < result.len() {
                            result[byte_idx + 1] = (val & 0xFF) as u8;
                        }
                    }
                }
                bit_pos += 12;
            }
        }
        result
    } else {
        let samples_per_byte = 8 / bps as usize;
        let bytes_per_row = (samples_per_row * bps as usize).div_ceil(8);
        let mut result = vec![0u8; bytes_per_row * height as usize];
        let mask = ((1u16 << bps) - 1) as u8;
        for row in 0..height as usize {
            let row_start = row * bytes_per_row;
            for s in 0..samples_per_row {
                let sample_idx = row * samples_per_row + s;
                let val = samples.get(sample_idx).copied().unwrap_or(0) as u8 & mask;
                let byte_idx = row_start + s / samples_per_byte;
                let bit_offset = (samples_per_byte - 1 - (s % samples_per_byte)) * bps as usize;
                if byte_idx < result.len() {
                    result[byte_idx] |= val << bit_offset;
                }
            }
        }
        result
    }
}

/// Record an image draw to the display list with raw sample data.
fn draw_image_to_device(
    ctx: &mut Context,
    sample_data: Vec<u8>,
    width: u32,
    height: u32,
    color_space: ImageColorSpace,
    image_matrix: &Matrix,
    mask_color: Option<Vec<u8>>,
) {
    let params = image_params(ctx, width, height, color_space, image_matrix, mask_color);
    ctx.current_display_list_mut().push(DisplayElement::Image {
        sample_data: std::sync::Arc::new(sample_data),
        params,
    });
}

/// The parameters of an image painted now, with the graphics state's.
fn image_params(
    ctx: &mut Context,
    width: u32,
    height: u32,
    color_space: ImageColorSpace,
    image_matrix: &Matrix,
    mask_color: Option<Vec<u8>>,
) -> ImageParams {
    ImageParams {
        jpeg: None,
        width,
        height,
        color_space,
        bits_per_component: 8,
        ctm: ctx.gstate.ctm,
        image_matrix: *image_matrix,
        interpolate: false,
        mask_color,
        alpha: ctx.gstate.fill_opacity,
        blend_mode: ctx.gstate.blend_mode,
        overprint: false,
        overprint_mode: 0,
        opm_paired: false,
        painted_channels: 0,
        is_device_cmyk: false,
        alpha_is_shape: ctx.gstate.alpha_is_shape,
        rendering_intent: ctx.gstate.rendering_intent,
        transfer: crate::paint_ops::capture_transfer_state(ctx),
    }
}

/// Capture the current color space as a VM-free `ImageColorSpace`.
///
/// For device spaces (Gray/RGB/CMYK), returns the direct variant.
/// For ICCBased, extracts profile bytes from the VM.
/// For Indexed, copies lookup table and recurses on base.
/// For CIE ABC/A, clones Arc params.
/// For CIE DEF/DEFG and Separation/DeviceN, returns None (caller pre-converts).
fn capture_image_color_space(ctx: &mut Context) -> Option<ImageColorSpace> {
    let cs = ctx.gstate.color_space.clone();
    capture_image_cs(ctx, cs)
}

/// [`capture_image_color_space`] for `cs`.
fn capture_image_cs(ctx: &mut Context, cs: ColorSpace) -> Option<ImageColorSpace> {
    match cs {
        ColorSpace::DeviceGray => Some(ImageColorSpace::DeviceGray),
        ColorSpace::DeviceRGB => Some(ImageColorSpace::DeviceRGB),
        ColorSpace::DeviceCMYK => Some(ImageColorSpace::DeviceCMYK),
        ColorSpace::ICCBased {
            dict_entity,
            n,
            profile_hash,
        } => {
            if let Some(hash) = profile_hash {
                // Extract profile bytes from dict DataSource
                let ds_key = ctx.names.find(b"DataSource")?;
                let ds_obj = ctx
                    .dicts
                    .get(dict_entity, &stet_core::dict::DictKey::Name(ds_key))?;
                let bytes = match ds_obj.value {
                    PsValue::String { entity, start, len } => {
                        ctx.strings.get(entity, start, len).to_vec()
                    }
                    _ => return None, // File sources already consumed
                };
                Some(ImageColorSpace::ICCBased {
                    n,
                    profile_hash: hash,
                    profile_data: Arc::new(bytes),
                })
            } else {
                // No profile — fall back to device equivalent
                match n {
                    1 => Some(ImageColorSpace::DeviceGray),
                    3 => Some(ImageColorSpace::DeviceRGB),
                    4 => Some(ImageColorSpace::DeviceCMYK),
                    _ => Some(ImageColorSpace::DeviceRGB),
                }
            }
        }
        indexed @ ColorSpace::Indexed { .. } => indexed_image_space(ctx, &indexed),
        ColorSpace::CIEBasedABC { params, .. } => Some(ImageColorSpace::CIEBasedABC {
            params: params.clone(),
        }),
        ColorSpace::CIEBasedA { params, .. } => Some(ImageColorSpace::CIEBasedA {
            params: params.clone(),
        }),
        ColorSpace::Separation {
            ref name,
            ref alt_space,
            ..
        } => {
            let tint_table = space_tint_table(ctx, &cs)?;
            Some(ImageColorSpace::Separation {
                name: name.clone(),
                alt_space: Box::new(alt_space_to_image_cs(alt_space)),
                tint_table,
            })
        }
        // More colorants than a table can span give no table, and the
        // caller falls back.
        ColorSpace::DeviceN {
            ref names,
            ref alt_space,
            ..
        } => {
            let tint_table = space_tint_table(ctx, &cs)?;
            Some(ImageColorSpace::DeviceN {
                names: names.clone(),
                alt_space: Box::new(alt_space_to_image_cs(alt_space)),
                tint_table,
            })
        }
        // CIE DEF/DEFG: pre-convert at op time
        _ => None,
    }
}

/// An Indexed image's colour space as the renderer and the PDF writer read
/// it: the palette's bytes over the base space when they are that space's
/// components, else the palette converted to RGB.
///
/// A lookup string's bytes divided by 255 are the base's components (PLRM
/// 3e §4.8.4), and the renderer reads 8-bit samples that way in a device
/// space, a Separation or DeviceN one, and an ICCBased one whose `Range`
/// is 0 to 1; such a base is kept, so PDF output keeps a spot colour's
/// palette in its Separation space. A lookup procedure has been sampled
/// into the bytes clipped to 0-1, which is what `setcolor` takes in those
/// spaces. A CIE-based base, or an ICCBased one with another `Range`,
/// takes components the bytes do not hold, so its palette is converted to
/// RGB through it, entry by entry as `setcolor` converts one. The base
/// was taken for DeviceRGB, and such a palette's bytes were drawn as RGB.
fn indexed_image_space(ctx: &mut Context, space: &ColorSpace) -> Option<ImageColorSpace> {
    let ColorSpace::Indexed {
        base,
        hival,
        lookup,
        ..
    } = space
    else {
        return None;
    };
    let kept = match base.as_ref() {
        ColorSpace::DeviceGray => Some(ImageColorSpace::DeviceGray),
        ColorSpace::DeviceRGB => Some(ImageColorSpace::DeviceRGB),
        ColorSpace::DeviceCMYK => Some(ImageColorSpace::DeviceCMYK),
        ColorSpace::ICCBased { dict_entity, n, .. }
            if crate::color_ops::icc_range(ctx, *dict_entity, *n)
                .chunks(2)
                .all(|r| r == [0.0, 1.0]) =>
        {
            capture_image_cs(ctx, (**base).clone())
        }
        ColorSpace::Separation { .. } | ColorSpace::DeviceN { .. } => {
            capture_image_cs(ctx, (**base).clone())
        }
        _ => None,
    };
    if let Some(base_cs) = kept {
        return Some(ImageColorSpace::Indexed {
            base: Box::new(base_cs),
            hival: *hival,
            lookup: lookup.clone(),
        });
    }
    let to_byte = |v: f64| (v * 255.0).round().clamp(0.0, 255.0) as u8;
    let lookup = indexed_rgb_palette(ctx, space)
        .iter()
        .flat_map(|c| [to_byte(c.r), to_byte(c.g), to_byte(c.b)])
        .collect();
    Some(ImageColorSpace::Indexed {
        base: Box::new(ImageColorSpace::DeviceRGB),
        hival: *hival,
        lookup,
    })
}

/// The device colour of each palette entry of an Indexed space, as
/// `setcolor` gives it ([`crate::color_ops::resolve_components_color`]);
/// black for an entry whose lookup procedure or tint transform fails.
fn indexed_rgb_palette(ctx: &mut Context, space: &ColorSpace) -> Vec<DeviceColor> {
    let ColorSpace::Indexed { hival, .. } = space else {
        return Vec::new();
    };
    (0..=*hival)
        .map(|i| {
            crate::color_ops::resolve_components_color(ctx, &[i as f64], space)
                .map(|(c, _)| c)
                .unwrap_or_else(|_| DeviceColor::black())
        })
        .collect()
}

/// The device space a Separation or DeviceN image's tint table is in; see
/// [`tint_table_space`].
fn alt_space_to_image_cs(cs: &ColorSpace) -> ImageColorSpace {
    match tint_table_space(cs) {
        TintTableSpace::Gray => ImageColorSpace::DeviceGray,
        TintTableSpace::Rgb | TintTableSpace::ConvertedRgb => ImageColorSpace::DeviceRGB,
        TintTableSpace::Cmyk => ImageColorSpace::DeviceCMYK,
    }
}

/// The device space a tint table is read in, by its alternate space.
pub(crate) enum TintTableSpace {
    Gray,
    Rgb,
    Cmyk,
    /// A CIE-based alternate: the table is converted to RGB when sampled.
    ConvertedRgb,
}

/// The renderer, the overprint simulation and the PDF writer read a tint
/// table as components of a device space. A device alternate is one; an
/// ICCBased one is read as the device space of its size, as the PDF reader
/// reads it, which keeps a CMYK alternate's values; a CIE-based one has
/// its table converted to RGB (see [`sample_device_tint_transform`]).
pub(crate) fn tint_table_space(alt: &ColorSpace) -> TintTableSpace {
    match alt {
        ColorSpace::DeviceGray => TintTableSpace::Gray,
        ColorSpace::DeviceRGB => TintTableSpace::Rgb,
        ColorSpace::DeviceCMYK => TintTableSpace::Cmyk,
        ColorSpace::ICCBased { n: 1, .. } => TintTableSpace::Gray,
        ColorSpace::ICCBased { n: 4, .. } => TintTableSpace::Cmyk,
        ColorSpace::ICCBased { .. } => TintTableSpace::Rgb,
        _ => TintTableSpace::ConvertedRgb,
    }
}

/// The tint table of the current colour space, when it is a Separation or
/// DeviceN space: [`space_tint_table`], without copying the space once the
/// table is built.
pub(crate) fn current_tint_table(ctx: &mut Context) -> Option<Arc<TintLookupTable>> {
    let (tables, key) = match &ctx.gstate.color_space {
        ColorSpace::Separation {
            alt_space,
            tint_tables,
            ..
        }
        | ColorSpace::DeviceN {
            alt_space,
            tint_tables,
            ..
        } => (tint_tables, tint_table_key(ctx, alt_space)),
        _ => return None,
    };
    if let Some(table) = tables.built(key) {
        return table;
    }
    let cs = ctx.gstate.color_space.clone();
    space_tint_table(ctx, &cs)
}

/// The tint transform of `cs`, a Separation or DeviceN space, sampled into
/// a table in a device space ([`sample_device_tint_transform`]): built the
/// first time a paint or an image needs it, and kept with the space for
/// every copy of it ([`TintTables`](stet_core::graphics_state::TintTables)).
///
/// `None` for another space, and when the transform gives no table.
pub(crate) fn space_tint_table(ctx: &mut Context, cs: &ColorSpace) -> Option<Arc<TintLookupTable>> {
    let (tables, tint_transform, num_inputs, alt_space, num_alt_components) = match cs {
        ColorSpace::Separation {
            alt_space,
            tint_transform,
            num_alt_components,
            tint_tables,
            ..
        } => (
            tint_tables,
            *tint_transform,
            1,
            alt_space,
            *num_alt_components,
        ),
        ColorSpace::DeviceN {
            num_colorants,
            alt_space,
            tint_transform,
            num_alt_components,
            tint_tables,
            ..
        } => (
            tint_tables,
            *tint_transform,
            *num_colorants,
            alt_space,
            *num_alt_components,
        ),
        _ => return None,
    };
    tables.get_or_build(tint_table_key(ctx, alt_space), || {
        sample_device_tint_transform(
            ctx,
            tint_transform,
            num_inputs,
            alt_space,
            num_alt_components,
        )
    })
}

/// Which of a space's tint tables [`sample_device_tint_transform`] would
/// build now: a table converted to RGB from a CIE-based alternate is
/// converted under the rendering intent, and there is one for each; any
/// other is the transform's own values, the same under every intent.
fn tint_table_key(ctx: &Context, alt_space: &ColorSpace) -> Option<u8> {
    matches!(tint_table_space(alt_space), TintTableSpace::ConvertedRgb)
        .then_some(ctx.gstate.rendering_intent)
}

/// [`sample_tint_transform`], with the table in a device space
/// ([`tint_table_space`]).
///
/// When the alternate is CIE-based, each sample is converted to RGB
/// through that space, as `setcolor` converts one colour, and the table
/// has three outputs. Left as they were, a Lab alternate's L* a* b* were
/// read as RGB, and a green spot colour came out magenta. The PDF reader
/// converts such a table the same way.
pub(crate) fn sample_device_tint_transform(
    ctx: &mut Context,
    tint_transform: PsObject,
    num_inputs: u32,
    alt_space: &ColorSpace,
    num_alt_components: u32,
) -> Option<stet_graphics::device::TintLookupTable> {
    let table = sample_tint_transform(ctx, tint_transform, num_inputs, num_alt_components)?;
    if !matches!(tint_table_space(alt_space), TintTableSpace::ConvertedRgb) {
        return Some(table);
    }
    let intent = stet_graphics::icc::intent_from_byte(ctx.gstate.rendering_intent);
    let n = num_alt_components.max(1) as usize;
    let mut data = Vec::with_capacity(table.data.len() / n * 3);
    let mut comps = vec![0.0f64; n];
    for sample in table.data.chunks(n) {
        for (c, &v) in comps.iter_mut().zip(sample) {
            *c = v as f64;
        }
        let color = crate::color_ops::components_to_device_color(
            &comps,
            alt_space,
            intent,
            &mut ctx.icc_cache,
        );
        data.extend([color.r as f32, color.g as f32, color.b as f32]);
    }
    Some(stet_graphics::device::TintLookupTable {
        num_outputs: 3,
        data,
        ..table
    })
}

/// Sample a tint transform into a lookup table by evaluating it at grid points.
///
/// `None` when the transform fails, or when `num_inputs` is more than a
/// table can span: the number of colorants is the program's to choose, and
/// the grid has `samples ^ num_inputs` points, each one a run of the tint
/// transform procedure. What those runs allocate is freed when the table is
/// done ([`reclaiming_pure_calls`](crate::vm_ops::reclaiming_pure_calls)).
pub(crate) fn sample_tint_transform(
    ctx: &mut Context,
    tint_transform: PsObject,
    num_inputs: u32,
    num_outputs: u32,
) -> Option<stet_graphics::device::TintLookupTable> {
    let preferred = match num_inputs {
        1 => 256u32,
        2 => 33,
        3 => 17,
        4 => 17,
        _ => 9,
    };
    let samples_per_dim =
        stet_graphics::device::TintLookupTable::grid_samples(num_inputs, preferred)?;
    let total_entries = (samples_per_dim as usize).pow(num_inputs);
    let data = crate::vm_ops::reclaiming_pure_calls(ctx, |ctx| {
        sample_grid(
            ctx,
            tint_transform,
            num_inputs,
            num_outputs,
            samples_per_dim,
            total_entries,
        )
    })?;

    Some(stet_graphics::device::TintLookupTable {
        num_inputs,
        num_outputs,
        samples_per_dim,
        data,
    })
}

/// The tint transform's outputs at each of `total_entries` points of a grid
/// with `samples_per_dim` samples a side, for [`sample_tint_transform`].
fn sample_grid(
    ctx: &mut Context,
    tint_transform: PsObject,
    num_inputs: u32,
    num_outputs: u32,
    samples_per_dim: u32,
    total_entries: usize,
) -> Option<Vec<f32>> {
    let mut data = Vec::with_capacity(total_entries * num_outputs as usize);
    for idx in 0..total_entries {
        // Convert linear index to per-dimension coordinates (row-major: dim 0 varies slowest)
        let mut coords = vec![0usize; num_inputs as usize];
        let mut rem = idx;
        for d in (0..num_inputs as usize).rev() {
            coords[d] = rem % samples_per_dim as usize;
            rem /= samples_per_dim as usize;
        }
        // Push input values in order (dim 0 first = bottom of stack)
        for &coord in &coords {
            let val = coord as f64 / (samples_per_dim - 1) as f64;
            if ctx.o_stack.push(PsObject::real(val)).is_err() {
                return None;
            }
        }

        // Execute the tint transform
        if ctx.exec_sync(tint_transform).is_err() {
            return None;
        }

        // Pop output values
        let mut outputs = vec![0.0f32; num_outputs as usize];
        for i in (0..num_outputs as usize).rev() {
            outputs[i] = ctx.o_stack.pop().ok()?.as_f64().unwrap_or(0.0) as f32;
        }
        data.extend_from_slice(&outputs);
    }
    Some(data)
}

// ---------- Procedure data source support ----------

/// Check if a PsObject is an executable procedure (array).
fn is_procedure(obj: &PsObject) -> bool {
    matches!(obj.value, PsValue::Array { .. }) && obj.flags.is_executable()
}

/// Collect data from a procedure data source by calling it synchronously.
/// Per PLRM, the procedure pushes a string each call; empty string = end of data.
fn collect_proc_data(
    ctx: &mut Context,
    procedure: PsObject,
    bytes_needed: usize,
) -> Result<Vec<u8>, PsError> {
    let mut data = Vec::with_capacity(bytes_needed);

    loop {
        ctx.exec_sync(procedure)?;

        if ctx.o_stack.is_empty() {
            break;
        }
        let result = ctx.o_stack.peek(0)?;
        match result.value {
            PsValue::String { entity, start, len } => {
                let bytes = ctx.strings.get(entity, start, len).to_vec();
                ctx.o_stack.pop()?;
                if bytes.is_empty() {
                    break;
                }
                data.extend_from_slice(&bytes);
                if data.len() >= bytes_needed {
                    break;
                }
            }
            _ => break,
        }
    }

    // Pad with zeros if short
    data.resize(bytes_needed, 0);
    Ok(data)
}

// ---------- Dict helper functions ----------

/// Look up an integer value in a dict by name.
fn dict_get_int(ctx: &Context, dict: stet_core::object::EntityId, name: &[u8]) -> Option<i32> {
    let id = ctx.names.find(name)?;
    let val = ctx.dicts.get(dict, &DictKey::Name(id))?;
    val.as_i32().or_else(|| val.as_f64().map(|f| f as i32))
}

/// Look up a matrix from an array in a dict by name.
fn dict_get_matrix(
    ctx: &Context,
    dict: stet_core::object::EntityId,
    name: &[u8],
) -> Option<Matrix> {
    let id = ctx.names.find(name)?;
    let val = ctx.dicts.get(dict, &DictKey::Name(id))?;
    match val.value {
        PsValue::Array { entity, start, len } if len >= 6 => {
            let mut vals = [0.0f64; 6];
            for (i, val) in vals.iter_mut().enumerate() {
                let elem = ctx.arrays.get_element(entity, start + i as u32);
                *val = elem.as_f64()?;
            }
            Some(Matrix::new(
                vals[0], vals[1], vals[2], vals[3], vals[4], vals[5],
            ))
        }
        _ => None,
    }
}

/// Look up any object in a dict by name.
fn dict_get_obj(ctx: &Context, dict: stet_core::object::EntityId, name: &[u8]) -> Option<PsObject> {
    let id = ctx.names.find(name)?;
    ctx.dicts.get(dict, &DictKey::Name(id))
}

/// Look up a decode array from a dict.
fn dict_get_decode(ctx: &Context, dict: stet_core::object::EntityId) -> Option<Vec<f64>> {
    let id = ctx.names.find(b"Decode")?;
    let val = ctx.dicts.get(dict, &DictKey::Name(id))?;
    match val.value {
        PsValue::Array { entity, start, len } => {
            let mut decode = Vec::with_capacity(len as usize);
            for i in 0..len {
                let elem = ctx.arrays.get_element(entity, start + i);
                decode.push(elem.as_f64()?);
            }
            Some(decode)
        }
        _ => None,
    }
}

/// Look up MaskColor array from a dict. Returns raw integer values.
/// Format: [c1 c2 ... cn] (exact match) or [min1 max1 min2 max2 ...] (range match).
fn dict_get_mask_color(
    ctx: &Context,
    dict: stet_core::object::EntityId,
    _ncomp: u32,
) -> Option<Vec<i32>> {
    let id = ctx.names.find(b"MaskColor")?;
    let val = ctx.dicts.get(dict, &DictKey::Name(id))?;
    match val.value {
        PsValue::Array { entity, start, len } => {
            let mut values = Vec::with_capacity(len as usize);
            for i in 0..len {
                let elem = ctx.arrays.get_element(entity, start + i);
                values.push(elem.as_i32()?);
            }
            Some(values)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unpack_8bit() {
        let data = vec![0, 128, 255];
        let result = unpack_samples(data, 3, 1, 8, 1);
        assert_eq!(result, vec![0, 128, 255]);
    }

    /// The 8-bit path must hand back the same allocation, not a copy.
    ///
    /// Copying here doubled peak memory for every 8-bit image. On a large one
    /// that is the difference between running and being OOM-killed: a
    /// 23800x33681 RGB scan is 2293 MB of samples, and holding the raw buffer
    /// and its clone together peaked over 4.6 GB.
    #[test]
    fn test_unpack_8bit_does_not_copy() {
        let data = vec![7u8; 4096];
        let original = data.as_ptr();
        let result = unpack_samples(data, 1024, 1, 8, 4);
        assert_eq!(
            result.as_ptr(),
            original,
            "8-bit samples should be moved through, not reallocated"
        );
    }

    #[test]
    fn test_unpack_1bit() {
        // 0b10110000 = 0xB0 → samples: 1,0,1,1,0,0,0,0
        let data = vec![0xB0];
        let result = unpack_samples(data, 4, 1, 1, 1);
        // 1 bit: 1→255, 0→0
        assert_eq!(result[0], 255); // bit 1
        assert_eq!(result[1], 0); // bit 0
        assert_eq!(result[2], 255); // bit 1
        assert_eq!(result[3], 255); // bit 1
    }

    #[test]
    fn test_unpack_4bit() {
        // 0xAC → high nibble 0xA=10, low nibble 0xC=12
        let data = vec![0xAC];
        let result = unpack_samples(data, 2, 1, 4, 1);
        // 10/15 * 255 = 170, 12/15 * 255 = 204
        assert_eq!(result[0], 170);
        assert_eq!(result[1], 204);
    }

    /// 16-bit samples are big-endian pairs; the pipeline works in 8 bits, so
    /// each is reduced to the nearest 8-bit value, `v / 257` rounded, not
    /// cut to its high byte. LanguageLevel 3 allows the depth and `pdftops`
    /// emits it for 16-bit-per-channel scans.
    #[test]
    fn test_unpack_16bit() {
        let data = vec![0x00, 0x00, 0x10, 0xFF, 0x81, 0x00, 0x81, 0x01, 0xFF, 0x01];
        let result = unpack_samples(data, 5, 1, 16, 1);
        assert_eq!(result, vec![0x00, 0x11, 0x80, 0x81, 0xFE]);
    }

    /// 12-bit samples, two to three bytes, reduce to the nearest 8-bit
    /// value: `v · 255 / 4095`. 0x10F is 16.88, where its high bits say 16.
    #[test]
    fn test_unpack_12bit() {
        let data = vec![0x10, 0xF1, 0x08];
        assert_eq!(unpack_samples(data, 2, 1, 12, 1), vec![17, 16]);
    }

    /// An index is the sample through the Decode, not a reduced sample: a
    /// 16-bit 5 is index 5, where cutting to the high byte gave 0.
    #[test]
    fn test_indexed_indices_16bit() {
        let data = vec![0x00, 0x05, 0x0F, 0xFF, 0xFF, 0xFF];
        assert_eq!(
            indexed_image_indices(&data, 3, 1, 16, &[0.0, 65535.0], 4095),
            vec![5, 4095, 4095]
        );
    }

    /// 12-bit indices across a byte boundary, each row starting on a byte.
    #[test]
    fn test_indexed_indices_12bit_rows() {
        // Row 0: 0x123; row 1: 0xABC, each padded to two bytes.
        let data = vec![0x12, 0x30, 0xAB, 0xC0];
        assert_eq!(
            indexed_image_indices(&data, 1, 2, 12, &[0.0, 4095.0], 4095),
            vec![0x123, 0xABC]
        );
    }

    /// The Decode maps a sample to an index, rounded and clipped to hival.
    #[test]
    fn test_indexed_indices_decode() {
        // 2-bit samples 0 1 2 3 over [5 0]: 5, 3.33, 1.67, 0.
        assert_eq!(
            indexed_image_indices(&[0x1B], 4, 1, 2, &[5.0, 0.0], 5),
            vec![5, 3, 2, 0]
        );
        // Past hival is clipped to it.
        assert_eq!(
            indexed_image_indices(&[0x00, 0xC8], 2, 1, 8, &[0.0, 255.0], 3),
            vec![0, 3]
        );
    }

    /// A short buffer pads with zero rather than panicking.
    #[test]
    fn test_unpack_16bit_truncated() {
        let data = vec![0x12, 0x34, 0x56];
        let result = unpack_samples(data, 2, 1, 16, 1);
        assert_eq!(result, vec![0x12, 0x56]);
    }

    #[test]
    fn test_samples_to_rgba_gray() {
        let mut ctx = stet_core::context::Context::new();
        let samples = vec![0, 128, 255];
        let decode = vec![0.0, 1.0];
        let rgba = samples_to_rgba(&mut ctx, &samples, 3, 1, 1, &decode);
        assert_eq!(rgba[0], 0); // R of pixel 0
        assert_eq!(rgba[4], 128); // R of pixel 1
        assert_eq!(rgba[8], 255); // R of pixel 2
        assert_eq!(rgba[3], 255); // A of pixel 0
    }

    #[test]
    fn test_samples_to_rgba_rgb() {
        let mut ctx = stet_core::context::Context::new();
        let samples = vec![255, 0, 0, 0, 255, 0]; // red, green
        let decode = vec![0.0, 1.0, 0.0, 1.0, 0.0, 1.0];
        let rgba = samples_to_rgba(&mut ctx, &samples, 2, 1, 3, &decode);
        assert_eq!(rgba[0], 255); // R
        assert_eq!(rgba[1], 0); // G
        assert_eq!(rgba[2], 0); // B
        assert_eq!(rgba[4], 0); // R
        assert_eq!(rgba[5], 255); // G
        assert_eq!(rgba[6], 0); // B
    }

    #[test]
    fn test_interleave_components() {
        let comp_r = vec![255, 0];
        let comp_g = vec![0, 255];
        let comp_b = vec![0, 0];
        let result = interleave_components(&[comp_r, comp_g, comp_b], 2, 1, 8, 3);
        assert_eq!(result, vec![255, 0, 0, 0, 255, 0]);
    }
}
