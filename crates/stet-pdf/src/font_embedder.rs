// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Type 1 font embedding for PDF output.
//!
//! Reconstructs Type 1 font programs from PostScript font dicts and embeds
//! them as PDF font resources with proper Widths, FontDescriptor, and ToUnicode.
//!
//! The font dicts are the interpreter's copies of them ([`FontData`]), taken
//! as the text was shown: by the end of the job a `restore` may have
//! reclaimed the font itself.

use std::collections::{HashMap, HashSet};
use std::io::Write as IoWrite;
use std::sync::Arc;

use stet_core::dict::DictKey;
use stet_core::font_snapshot::{Frozen, FrozenDict};
use stet_core::object::NameId;
use stet_fonts::encoding::STANDARD_ENCODING;
use stet_fonts::geometry::Matrix;
use stet_fonts::truetype;
use stet_fonts::type2_charstring;

use crate::font_data::{FontData, glyph_at, strings};
use crate::font_tracker::FontUsage;
use crate::pdf_objects::PdfObj;
use crate::pdf_writer::PdfWriter;
use crate::unicode_mapping;

/// eexec encryption constants (per Adobe Type 1 spec).
const EEXEC_R: u16 = 55665;
const EEXEC_C1: u16 = 52845;
const EEXEC_C2: u16 = 22719;

/// Encrypt data using Adobe eexec encryption.
fn eexec_encrypt(plaintext: &[u8]) -> Vec<u8> {
    // 4-byte random prefix (all zeros)
    let prefix = [0u8; 4];
    let mut r: u16 = EEXEC_R;
    let mut result = Vec::with_capacity(plaintext.len() + 4);

    for &plain_byte in prefix.iter().chain(plaintext.iter()) {
        let cipher_byte = plain_byte ^ (r >> 8) as u8;
        result.push(cipher_byte);
        r = (cipher_byte as u16)
            .wrapping_add(r)
            .wrapping_mul(EEXEC_C1)
            .wrapping_add(EEXEC_C2);
    }
    result
}

/// Charstring encryption/decryption constants.
const CS_R: u16 = 4330;

/// Decrypt a Type 1 charstring.
fn decrypt_charstring(data: &[u8], len_iv: usize) -> Vec<u8> {
    let mut r: u16 = CS_R;
    let mut result = Vec::with_capacity(data.len());
    for &cipher in data {
        let plain = cipher ^ (r >> 8) as u8;
        result.push(plain);
        r = (cipher as u16)
            .wrapping_add(r)
            .wrapping_mul(EEXEC_C1)
            .wrapping_add(EEXEC_C2);
    }
    if result.len() > len_iv {
        result[len_iv..].to_vec()
    } else {
        Vec::new()
    }
}

/// Encrypt a charstring using the Type 1 charstring cipher (R=4330).
/// Prepends `len_iv` zero bytes as the random prefix.
fn charstring_encrypt(plaintext: &[u8], len_iv: usize) -> Vec<u8> {
    let prefix = vec![0u8; len_iv];
    let mut r: u16 = CS_R;
    let mut result = Vec::with_capacity(plaintext.len() + len_iv);

    for &plain_byte in prefix.iter().chain(plaintext.iter()) {
        let cipher_byte = plain_byte ^ (r >> 8) as u8;
        result.push(cipher_byte);
        r = (cipher_byte as u16)
            .wrapping_add(r)
            .wrapping_mul(EEXEC_C1)
            .wrapping_add(EEXEC_C2);
    }
    result
}

/// Deepest subroutine nesting the scans below follow, as the Type 1
/// interpreter allows ("Adobe Type 1 Font Format" §6.4).
const MAX_SUBR_DEPTH: u32 = 10;

/// What one glyph's scan may still read of
/// [`MAX_CHARSTRING_BYTES`](stet_fonts::charstring::MAX_CHARSTRING_BYTES),
/// each subroutine counted every time it is entered, as the interpreter
/// that draws the glyph counts them. Depth alone does not bound a scan: a
/// subroutine entered several times at each of ten levels is entered that
/// many to the tenth power times.
struct ScanBudget(usize);

impl ScanBudget {
    fn new() -> Self {
        Self(stet_fonts::charstring::MAX_CHARSTRING_BYTES)
    }

    /// Take `bytes` from what is left; false, leaving nothing, when there
    /// is not that much.
    fn spend(&mut self, bytes: usize) -> bool {
        match self.0.checked_sub(bytes) {
            Some(left) => {
                self.0 = left;
                true
            }
            None => {
                self.0 = 0;
                false
            }
        }
    }
}

/// Find all Subr indices transitively referenced by a charstring, simulating
/// the stack across `callsubr` boundaries so that dynamically-determined indices
/// (e.g. hint-replacement wrappers: `<N> 4 callsubr` where Subr 4 does
/// `1 3 callothersubr pop callsubr`) are correctly detected.
///
/// False when the scan ran past its [`ScanBudget`], so `found` may lack
/// some of them.
fn find_subr_refs_deep(decrypted: &[u8], subrs: &[Vec<u8>], found: &mut HashSet<usize>) -> bool {
    let mut stack: Vec<f64> = Vec::new();
    let mut ps_stack: Vec<f64> = Vec::new();
    let mut budget = ScanBudget::new();
    budget.spend(decrypted.len())
        && scan_charstring(
            decrypted,
            subrs,
            found,
            &mut stack,
            &mut ps_stack,
            0,
            &mut budget,
        )
}

/// Recursive charstring scanner with stack simulation. `depth` limits recursion
/// to prevent infinite loops in mutually-recursive Subrs, and `budget` the
/// work the Subrs it enters may take.
///
/// Always re-enters a Subr even if already found, because the caller's stack
/// may provide different dynamically-determined Subr indices each time (e.g.
/// hint-replacement wrapper called as `<N> 4 callsubr`).
///
/// False when it ran past `budget`, and stopped.
fn scan_charstring(
    data: &[u8],
    subrs: &[Vec<u8>],
    found: &mut HashSet<usize>,
    stack: &mut Vec<f64>,
    ps_stack: &mut Vec<f64>,
    depth: u32,
    budget: &mut ScanBudget,
) -> bool {
    if depth > MAX_SUBR_DEPTH {
        return true;
    }
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        i += 1;
        match b {
            12 => {
                if i < data.len() {
                    let b2 = data[i];
                    i += 1;
                    match b2 {
                        12 => {
                            // div: pop 2, push quotient
                            if stack.len() >= 2 {
                                let divisor = stack.pop().unwrap();
                                let dividend = stack.pop().unwrap();
                                if divisor != 0.0 {
                                    stack.push(dividend / divisor);
                                }
                            }
                        }
                        16 => {
                            // callothersubr: pop subr_num, pop n_args, pop n_args values
                            // Args are pushed to PS stack for retrieval by pop (12,17)
                            if stack.len() >= 2 {
                                let _subr_num = stack.pop().unwrap();
                                let n = stack.pop().unwrap() as usize;
                                let n = n.min(stack.len());
                                for _ in 0..n {
                                    ps_stack.push(stack.pop().unwrap());
                                }
                            }
                        }
                        17 => {
                            // pop: retrieve value from PS stack
                            if let Some(v) = ps_stack.pop() {
                                stack.push(v);
                            }
                        }
                        _ => stack.clear(),
                    }
                }
            }
            11 => return true,   // return from Subr
            14 => return true,   // endchar
            13 => stack.clear(), // hsbw
            10 => {
                // callsubr: pop index, record it, then inline the Subr to
                // discover any stack-dependent callsubr references within it.
                if let Some(idx) = stack.pop() {
                    let idx = idx as i64;
                    if idx >= 0 {
                        let idx = idx as usize;
                        if idx < subrs.len() {
                            found.insert(idx);
                            if !budget.spend(subrs[idx].len())
                                || !scan_charstring(
                                    &subrs[idx],
                                    subrs,
                                    found,
                                    stack,
                                    ps_stack,
                                    depth + 1,
                                    budget,
                                )
                            {
                                return false;
                            }
                        }
                    }
                }
            }
            // Number encoding
            32..=246 => stack.push((b as i32 - 139) as f64),
            247..=250 => {
                if i < data.len() {
                    let b2 = data[i] as i32;
                    i += 1;
                    stack.push(((b as i32 - 247) * 256 + b2 + 108) as f64);
                }
            }
            251..=254 => {
                if i < data.len() {
                    let b2 = data[i] as i32;
                    i += 1;
                    stack.push((-(b as i32 - 251) * 256 - b2 - 108) as f64);
                }
            }
            255 => {
                if i + 3 < data.len() {
                    let val = i32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
                    i += 4;
                    stack.push(val as f64);
                }
            }
            _ => stack.clear(),
        }
    }
    true
}

/// Compute the set of Subr indices transitively referenced by the given charstrings.
/// Uses stack simulation across `callsubr` boundaries to detect dynamically-determined
/// Subr indices (e.g. hint-replacement wrappers).
///
/// Every Subr, when a glyph's scan runs past its [`ScanBudget`]: the ones
/// it names cannot all be known, and a Subr kept that no glyph needs costs
/// only its bytes, where one dropped that a glyph needs breaks the glyph.
fn compute_used_subrs(glyph_charstrings: &[Vec<u8>], subrs: &[Vec<u8>]) -> HashSet<usize> {
    let mut needed: HashSet<usize> = HashSet::new();
    for cs in glyph_charstrings {
        if !find_subr_refs_deep(cs, subrs, &mut needed) {
            return (0..subrs.len()).collect();
        }
    }
    needed
}

/// Find seac dependencies in a decrypted charstring.
/// Returns glyph names (from StandardEncoding) referenced by seac opcodes.
fn find_seac_deps(decrypted: &[u8]) -> Vec<String> {
    let mut deps = Vec::new();
    let mut stack: Vec<f64> = Vec::new();
    let mut i = 0;
    while i < decrypted.len() {
        let b = decrypted[i];
        i += 1;
        match b {
            12 => {
                if i < decrypted.len() {
                    let b2 = decrypted[i];
                    i += 1;
                    if b2 == 6 {
                        // seac: asb adx ady bchar achar
                        if stack.len() >= 5 {
                            let achar = stack[stack.len() - 1] as u8;
                            let bchar = stack[stack.len() - 2] as u8;
                            let bname = STANDARD_ENCODING[bchar as usize];
                            let aname = STANDARD_ENCODING[achar as usize];
                            if !bname.is_empty() && bname != ".notdef" {
                                deps.push(bname.to_string());
                            }
                            if !aname.is_empty() && aname != ".notdef" {
                                deps.push(aname.to_string());
                            }
                        }
                    }
                    stack.clear();
                }
            }
            11 | 14 => return deps, // return / endchar
            13 => stack.clear(),    // hsbw
            10 => {
                stack.pop();
            } // callsubr
            // Number encoding (same as extract_charstring_width)
            32..=246 => stack.push((b as i32 - 139) as f64),
            247..=250 => {
                if i < decrypted.len() {
                    let b2 = decrypted[i] as i32;
                    i += 1;
                    stack.push(((b as i32 - 247) * 256 + b2 + 108) as f64);
                }
            }
            251..=254 => {
                if i < decrypted.len() {
                    let b2 = decrypted[i] as i32;
                    i += 1;
                    stack.push((-(b as i32 - 251) * 256 - b2 - 108) as f64);
                }
            }
            255 => {
                if i + 3 < decrypted.len() {
                    let val = i32::from_be_bytes([
                        decrypted[i],
                        decrypted[i + 1],
                        decrypted[i + 2],
                        decrypted[i + 3],
                    ]);
                    i += 4;
                    stack.push(val as f64);
                }
            }
            _ => stack.clear(),
        }
    }
    deps
}

/// Build a Type 1 font file (three-section binary) for PDF embedding.
///
/// Returns (font_file_data, length1, length2, length3) where:
/// - length1 = cleartext section length
/// - length2 = eexec encrypted section length
/// - length3 = footer length (always 522)
#[expect(clippy::too_many_arguments)]
fn build_type1_font_file(
    fonts: &FontData,
    font: &FrozenDict,
    usage: &FontUsage,
    charstrings: &[&FrozenDict],
    encodings: &[Option<&[Frozen]>],
    private: Option<&FrozenDict>,
    len_iv: usize,
    subrs: &[Vec<u8>],
) -> Option<(Vec<u8>, usize, usize, usize)> {
    let font_name_str = String::from_utf8_lossy(&usage.font_name);

    // Always use standard Type 1 FontMatrix [0.001 0 0 0.001 0 0] for
    // embedded fonts — the embedded font program must use the standard
    // 1000-unit coordinate system regardless of the original font's matrix.
    let font_matrix = [0.001, 0.0, 0.0, 0.001, 0.0, 0.0];

    // Get FontBBox
    let bbox = get_font_bbox(fonts, font);

    // Determine which glyphs to include (subset) — merge from all encodings
    let glyph_set =
        compute_glyph_subset_multi(fonts, charstrings, encodings, &usage.used_codes, len_iv);

    // Build encoding array (256 entries) — merge from all encodings
    let encoding = build_encoding_array_multi(fonts, encodings);

    // === Section 1: Cleartext ===
    let mut cleartext = Vec::new();

    // Header
    writeln!(cleartext, "%!PS-AdobeFont-1.0: {}", font_name_str).unwrap();
    writeln!(cleartext, "15 dict begin").unwrap();
    writeln!(cleartext, "/FontName /{} def", font_name_str).unwrap();
    writeln!(cleartext, "/FontType 1 def").unwrap();
    write!(cleartext, "/FontMatrix [").unwrap();
    for (i, &v) in font_matrix.iter().enumerate() {
        if i > 0 {
            write!(cleartext, " ").unwrap();
        }
        write!(cleartext, "{}", format_float(v)).unwrap();
    }
    writeln!(cleartext, "] readonly def").unwrap();
    writeln!(
        cleartext,
        "/FontBBox [{} {} {} {}] readonly def",
        bbox[0] as i32, bbox[1] as i32, bbox[2] as i32, bbox[3] as i32
    )
    .unwrap();

    write_multiple_master_entries(&mut cleartext, fonts, font);

    // Encoding array
    writeln!(cleartext, "/Encoding 256 array").unwrap();
    writeln!(cleartext, "0 1 255 {{1 index exch /.notdef put}} for").unwrap();
    for (code, name) in encoding.iter().enumerate() {
        if *name != ".notdef" {
            writeln!(cleartext, "dup {} /{} put", code, name).unwrap();
        }
    }
    writeln!(cleartext, "readonly def").unwrap();
    writeln!(cleartext, "currentdict end").unwrap();
    // "currentfile eexec\n" — newline after eexec, no trailing space
    cleartext.extend_from_slice(b"currentfile eexec\n");
    let length1 = cleartext.len();

    // === Section 2: Private dict (to be eexec encrypted) ===
    // Build plaintext that will be eexec-encrypted.
    let mut lines: Vec<Vec<u8>> = Vec::new();

    lines.push(b"dup".to_vec());
    lines.push(b"/Private 17 dict dup begin".to_vec());
    lines.push(b"/RD {string currentfile exch readstring pop} executeonly def".to_vec());
    lines.push(b"/ND {noaccess def} executeonly def".to_vec());
    lines.push(b"/NP {noaccess put} executeonly def".to_vec());
    lines.push(format!("/lenIV {} def", len_iv).into_bytes());
    lines.push(b"/MinFeature {16 16} def".to_vec());
    lines.push(b"/password 5839 def".to_vec());

    // Copy Private dict hint values if available
    if let Some(pe) = private {
        emit_private_hint_lines(&mut lines, fonts, pe);
    }

    // Subrs array (subsetted: unused Subrs replaced with `return` stubs)
    if !subrs.is_empty() {
        // Collect decrypted charstrings for included glyphs to find Subr references
        let mut glyph_charstrings: Vec<Vec<u8>> = Vec::new();
        for glyph_name in &glyph_set {
            if let Some(cs_bytes) = get_raw_charstring_bytes(fonts, charstrings, glyph_name) {
                glyph_charstrings.push(decrypt_charstring(&cs_bytes, len_iv));
            }
        }
        let used_subrs = compute_used_subrs(&glyph_charstrings, subrs);

        // Trim array to max referenced index + 1
        let trimmed_len = used_subrs.iter().copied().max().map(|m| m + 1).unwrap_or(0);

        if trimmed_len > 0 {
            let return_stub = charstring_encrypt(&[11], len_iv);
            lines.push(format!("/Subrs {} array", trimmed_len).into_bytes());
            #[expect(clippy::needless_range_loop)]
            for i in 0..trimmed_len {
                let encrypted = if used_subrs.contains(&i) {
                    charstring_encrypt(&subrs[i], len_iv)
                } else {
                    return_stub.clone()
                };
                let mut entry = format!("dup {} {} RD ", i, encrypted.len()).into_bytes();
                entry.extend_from_slice(&encrypted);
                entry.extend_from_slice(b"NP");
                lines.push(entry);
            }
            lines.push(b"ND".to_vec());
        }
    }

    // CharStrings dict (subset)
    // "2 index" brings the font dict to the stack for the later put operations
    lines.push(format!("2 index /CharStrings {} dict dup begin", glyph_set.len()).into_bytes());

    // Always emit .notdef first (required for reliable binary eexec parsing)
    if let Some(cs_bytes) = get_charstring_bytes(fonts, charstrings, ".notdef") {
        let mut entry = format!("/.notdef {} RD ", cs_bytes.len()).into_bytes();
        entry.extend_from_slice(&cs_bytes);
        entry.extend_from_slice(b"ND");
        lines.push(entry);
    }

    for glyph_name in &glyph_set {
        if glyph_name == ".notdef" {
            continue;
        }
        if let Some(cs_bytes) = get_charstring_bytes(fonts, charstrings, glyph_name) {
            let mut entry = format!("/{} {} RD ", glyph_name, cs_bytes.len()).into_bytes();
            entry.extend_from_slice(&cs_bytes);
            entry.extend_from_slice(b"ND");
            lines.push(entry);
        }
    }

    lines.push(b"end".to_vec());
    lines.push(b"end".to_vec());
    lines.push(b"readonly put".to_vec());
    lines.push(b"noaccess put".to_vec());
    lines.push(b"dup /FontName get exch definefont pop".to_vec());
    lines.push(b"mark currentfile closefile".to_vec());

    // Join with newlines (no trailing newline)
    let private: Vec<u8> = lines.join(&b'\n');
    let encrypted = eexec_encrypt(&private);
    let length2 = encrypted.len();

    // === Section 3: Footer ===
    // 512 ASCII '0' chars + newline + cleartomark + newline
    let mut footer = Vec::new();
    footer.extend_from_slice(&[b'0'; 512]);
    footer.extend_from_slice(b"\ncleartomark\n");
    let length3 = footer.len();

    // Wrap in PFB format (binary segment markers).
    // PDF /FontFile streams accept both PFA and PFB; PFB is more reliable
    // with PDF viewers.
    let mut result = Vec::with_capacity(cleartext.len() + encrypted.len() + footer.len() + 20);
    // Segment 1: ASCII header
    result.push(0x80);
    result.push(0x01);
    result.extend_from_slice(&(cleartext.len() as u32).to_le_bytes());
    result.extend_from_slice(&cleartext);
    // Segment 2: Binary eexec
    result.push(0x80);
    result.push(0x02);
    result.extend_from_slice(&(encrypted.len() as u32).to_le_bytes());
    result.extend_from_slice(&encrypted);
    // Segment 3: ASCII trailer
    if !footer.is_empty() {
        result.push(0x80);
        result.push(0x01);
        result.extend_from_slice(&(footer.len() as u32).to_le_bytes());
        result.extend_from_slice(&footer);
    }
    // EOF marker
    result.push(0x80);
    result.push(0x03);

    Some((result, length1, length2, length3))
}

/// Compute the subset of glyphs needed: used glyphs + .notdef + seac dependencies,
/// merging the glyph names of every encoding.
fn compute_glyph_subset_multi(
    fonts: &FontData,
    charstrings: &[&FrozenDict],
    encodings: &[Option<&[Frozen]>],
    used_codes: &HashSet<u16>,
    len_iv: usize,
) -> Vec<String> {
    let mut needed: HashSet<String> = HashSet::new();
    needed.insert(".notdef".to_string());

    // Map used codes to glyph names via all encodings
    for enc in encodings.iter().flatten() {
        for &code in used_codes {
            if code > 255 {
                continue;
            }
            if let Some(id) = glyph_at(enc, code) {
                let name = String::from_utf8_lossy(fonts.name(id)).to_string();
                if name != ".notdef" {
                    needed.insert(name);
                }
            }
        }
    }

    // Find seac dependencies (iterate until stable)
    let mut pending: Vec<String> = needed.iter().cloned().collect();
    while let Some(glyph_name) = pending.pop() {
        if let Some(cs_bytes) = get_raw_charstring_bytes(fonts, charstrings, &glyph_name) {
            let decrypted = decrypt_charstring(&cs_bytes, len_iv);
            for dep in find_seac_deps(&decrypted) {
                if needed.insert(dep.clone()) {
                    pending.push(dep);
                }
            }
        }
    }

    let mut result: Vec<String> = needed.into_iter().collect();
    result.sort();
    result
}

/// Get raw (encrypted) charstring bytes for a glyph by name.
/// Searches multiple CharStrings dicts (dvips creates re-encoded subsets).
fn get_raw_charstring_bytes(
    fonts: &FontData,
    charstrings: &[&FrozenDict],
    glyph_name: &str,
) -> Option<Vec<u8>> {
    let name_id = fonts.find(glyph_name.as_bytes())?;
    charstrings
        .iter()
        .find_map(|cs| charstring(cs, name_id))
        .map(<[u8]>::to_vec)
}

/// Get charstring bytes for embedding (already encrypted from the PS font).
fn get_charstring_bytes(
    fonts: &FontData,
    charstrings: &[&FrozenDict],
    glyph_name: &str,
) -> Option<Vec<u8>> {
    get_raw_charstring_bytes(fonts, charstrings, glyph_name)
}

/// The charstring a CharStrings dict holds for `glyph`, if it holds a string.
fn charstring(charstrings: &FrozenDict, glyph: NameId) -> Option<&[u8]> {
    match charstrings.get_name(glyph)? {
        Frozen::String(bytes) => Some(bytes),
        _ => None,
    }
}

/// A font dict's `Encoding` array.
fn encoding_of<'d>(fonts: &FontData, font: &'d FrozenDict) -> Option<&'d [Frozen]> {
    fonts.get(font, b"Encoding").and_then(Frozen::as_array)
}

/// A dict's value under `key`, if it is a dict.
fn dict_of<'d>(fonts: &FontData, dict: &'d FrozenDict, key: &[u8]) -> Option<&'d Arc<FrozenDict>> {
    fonts.get(dict, key).and_then(Frozen::as_dict)
}

/// Build a merged encoding array from multiple encodings.
fn build_encoding_array_multi(fonts: &FontData, encodings: &[Option<&[Frozen]>]) -> Vec<String> {
    let mut encoding = vec![".notdef".to_string(); 256];
    for enc in encodings.iter().flatten() {
        for code in 0..256u16 {
            if encoding[usize::from(code)] != ".notdef" {
                continue; // already filled from a previous encoding
            }
            if let Some(id) = glyph_at(enc, code) {
                let name = String::from_utf8_lossy(fonts.name(id)).to_string();
                if name != ".notdef" {
                    encoding[usize::from(code)] = name;
                }
            }
        }
    }
    encoding
}

/// Emit Private dict hint values as lines (for joining with \n).
/// Write what makes a multiple master font one: the weight of each master
/// design, the description of the design axes, and each master's bounding
/// box.
///
/// The charstrings of such a font are embedded as they are, each carrying
/// every master's coordinates, so whoever reads the font needs the weights
/// to blend them by. The other two change no outline, but readers decide
/// by them whether the font is a multiple master at all: Ghostscript
/// ignores the weights of a font with no `/Blend` bounding boxes and draws
/// the first master alone, and it and poppler draw nothing for one with
/// `/Blend` and no axes.
fn write_multiple_master_entries(cleartext: &mut Vec<u8>, fonts: &FontData, font: &FrozenDict) {
    let Some(weights) = fonts
        .get(font, b"WeightVector")
        .and_then(|w| postscript_value(fonts, w))
    else {
        return;
    };
    let axes: Vec<(&str, String)> = fonts
        .get(font, b"FontInfo")
        .and_then(Frozen::as_dict)
        .map(|info| {
            ["BlendDesignPositions", "BlendDesignMap", "BlendAxisTypes"]
                .into_iter()
                .filter_map(|key| {
                    let value = fonts.get(info, key.as_bytes())?;
                    Some((key, postscript_value(fonts, value)?))
                })
                .collect()
        })
        .unwrap_or_default();
    if !axes.is_empty() {
        writeln!(cleartext, "/FontInfo {} dict dup begin", axes.len()).unwrap();
        for (key, value) in &axes {
            writeln!(cleartext, "/{key} {value} def").unwrap();
        }
        writeln!(cleartext, "end readonly def").unwrap();
    }
    writeln!(cleartext, "/WeightVector {weights} def").unwrap();
    if let Some(bboxes) = fonts
        .get(font, b"Blend")
        .and_then(Frozen::as_dict)
        .and_then(|blend| fonts.get(blend, b"FontBBox"))
        .and_then(|b| postscript_value(fonts, b))
    {
        writeln!(cleartext, "/Blend 1 dict dup begin").unwrap();
        writeln!(cleartext, "/FontBBox {bboxes} def").unwrap();
        writeln!(cleartext, "end def").unwrap();
    }
}

/// A number, a name, or an array of them to any depth, as PostScript.
/// `None` for anything else.
fn postscript_value(fonts: &FontData, value: &Frozen) -> Option<String> {
    match value {
        Frozen::Int(i) => Some(i.to_string()),
        Frozen::Real(r) => Some(format_float(*r)),
        Frozen::Name(id) => Some(format!("/{}", String::from_utf8_lossy(fonts.name(*id)))),
        Frozen::Array(elems) | Frozen::PackedArray(elems) => {
            let parts: Option<Vec<String>> =
                elems.iter().map(|e| postscript_value(fonts, e)).collect();
            Some(format!("[{}]", parts?.join(" ")))
        }
        _ => None,
    }
}

fn emit_private_hint_lines(lines: &mut Vec<Vec<u8>>, fonts: &FontData, pe: &FrozenDict) {
    // Numeric hint keys
    let numeric_keys = [
        "BlueFuzz",
        "BlueScale",
        "BlueShift",
        "ForceBold",
        "LanguageGroup",
        "ExpansionFactor",
    ];
    for key in &numeric_keys {
        if let Some(obj) = fonts.get(pe, key.as_bytes()) {
            if let Some(v) = obj.as_f64() {
                lines.push(format!("/{} {} def", key, format_float(v)).into_bytes());
            } else if let Frozen::Bool(b) = obj {
                lines.push(format!("/{} {} def", key, b).into_bytes());
            }
        }
    }

    // Array hint keys
    let array_keys = [
        "BlueValues",
        "OtherBlues",
        "FamilyBlues",
        "FamilyOtherBlues",
        "StdHW",
        "StdVW",
        "StemSnapH",
        "StemSnapV",
    ];
    for key in &array_keys {
        if let Some(elems) = fonts.get(pe, key.as_bytes()).and_then(Frozen::as_array) {
            let mut s = format!("/{} [", key);
            for (i, elem) in elems.iter().enumerate() {
                if i > 0 {
                    s.push(' ');
                }
                if let Some(v) = elem.as_f64() {
                    s.push_str(&format_float(v));
                }
            }
            s.push_str("] def");
            lines.push(s.into_bytes());
        }
    }
}

/// Format a float value concisely.
fn format_float(v: f64) -> String {
    if v == v.floor() && v.abs() < 1e9 {
        format!("{}", v as i64)
    } else {
        format!("{:.6}", v)
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

/// Extract width from a decrypted Type 1 charstring.
/// Parses until hsbw (opcode 13) or sbw (12,7) to get the advance width.
fn extract_charstring_width(decrypted: &[u8], subrs: &[Vec<u8>]) -> Option<f64> {
    let mut budget = ScanBudget::new();
    if !budget.spend(decrypted.len()) {
        return None;
    }
    width_in(decrypted, subrs, 0, &mut budget)
}

/// [`extract_charstring_width`] for a charstring or a Subr it calls,
/// `depth` calls down, following no Subr past [`MAX_SUBR_DEPTH`] or
/// `budget`.
fn width_in(
    decrypted: &[u8],
    subrs: &[Vec<u8>],
    depth: u32,
    budget: &mut ScanBudget,
) -> Option<f64> {
    if depth > MAX_SUBR_DEPTH {
        return None;
    }
    let mut stack: Vec<f64> = Vec::new();
    let mut i = 0;
    while i < decrypted.len() {
        let b = decrypted[i];
        i += 1;
        match b {
            13 => {
                // hsbw: sbx wx → width is top of stack
                return stack.last().copied();
            }
            12 => {
                if i < decrypted.len() {
                    let b2 = decrypted[i];
                    i += 1;
                    match b2 {
                        7 => {
                            // sbw: sbx sby wx wy → width is stack[-2]
                            if stack.len() >= 2 {
                                return Some(stack[stack.len() - 2]);
                            }
                        }
                        12
                            // div: num1 num2 → num1/num2
                            if stack.len() >= 2 => {
                                let b_val = stack.pop().unwrap();
                                let a_val = stack.pop().unwrap();
                                stack.push(if b_val != 0.0 { a_val / b_val } else { 0.0 });
                            }
                        _ => {} // Other escape ops — don't clear stack
                    }
                }
            }
            10 => {
                // callsubr: index on stack → follow into subr
                if let Some(idx) = stack.pop() {
                    let idx = idx as usize;
                    if idx < subrs.len() {
                        if !budget.spend(subrs[idx].len()) {
                            return None;
                        }
                        if let Some(w) = width_in(&subrs[idx], subrs, depth + 1, budget) {
                            return Some(w);
                        }
                    }
                }
            }
            11 | 14 => {
                // return / endchar — stop
                return None;
            }
            // Number encoding
            32..=246 => stack.push((b as i32 - 139) as f64),
            247..=250 => {
                if i < decrypted.len() {
                    let b2 = decrypted[i] as i32;
                    i += 1;
                    stack.push(((b as i32 - 247) * 256 + b2 + 108) as f64);
                }
            }
            251..=254 => {
                if i < decrypted.len() {
                    let b2 = decrypted[i] as i32;
                    i += 1;
                    stack.push((-(b as i32 - 251) * 256 - b2 - 108) as f64);
                }
            }
            255 if i + 3 < decrypted.len() => {
                let val = i32::from_be_bytes([
                    decrypted[i],
                    decrypted[i + 1],
                    decrypted[i + 2],
                    decrypted[i + 3],
                ]);
                i += 4;
                stack.push(val as f64);
            }
            _ => {
                // Other opcodes before hsbw/sbw — ignore (don't clear stack,
                // as CM fonts use div and other ops to compute width arguments)
            }
        }
    }
    None
}

/// Build a PDF font resource for a tracked font and return its object reference.
///
/// Returns `None` for Type 3 fonts (not embeddable), if the font dict is
/// invalid, or if the interpreter kept no copy of it.
pub fn build_font_resource(
    writer: &mut PdfWriter,
    usage: &FontUsage,
    fonts: &FontData,
) -> Option<u32> {
    let result = match usage.font_type {
        1 => build_type1_font(writer, usage, fonts),
        2 => build_type2_font(writer, usage, fonts),
        3 => None, // Type 3 can't be embedded
        0 | 42 => build_cid_font(writer, usage, fonts),
        _ => None,
    };
    if result.is_none() {
        eprintln!(
            "[font_embedder] FAILED type={} name={} font={:?} codes={}",
            usage.font_type,
            String::from_utf8_lossy(&usage.font_name),
            usage.font,
            usage.used_codes.len()
        );
    }
    result
}

/// Where a Type 1 resource's glyphs are read from: the CharStrings of
/// every instance of the font, since dvips re-encoded instances each hold a
/// subset, and the first instance's Private dict.
struct Type1Glyphs<'d> {
    /// Every instance's CharStrings, the most complete first.
    charstrings: Vec<&'d FrozenDict>,
    private: Option<&'d FrozenDict>,
    len_iv: usize,
    /// The Private dict's Subrs, decrypted.
    subrs: Vec<Vec<u8>>,
}

impl<'d> Type1Glyphs<'d> {
    fn new(usage: &'d FontUsage, fonts: &FontData) -> Self {
        let mut charstrings: Vec<&FrozenDict> = Vec::new();
        for instance in &usage.program_fonts {
            if let Some(cs) = dict_of(fonts, instance, b"CharStrings")
                && !charstrings.iter().any(|c| std::ptr::eq(*c, &**cs))
            {
                charstrings.push(cs);
            }
        }
        charstrings.sort_by_key(|cs| std::cmp::Reverse(cs.len()));
        let private = usage
            .all_fonts
            .iter()
            .find_map(|instance| dict_of(fonts, instance, b"Private"))
            .map(|p| &**p);
        let len_iv = private
            .and_then(|pe| fonts.get(pe, b"lenIV"))
            .and_then(Frozen::as_i32)
            .unwrap_or(4) as usize;
        let subrs = get_decrypted_subrs(fonts, private, len_iv);
        Self {
            charstrings,
            private,
            len_iv,
            subrs,
        }
    }

    /// Whether the font has a glyph named `name`.
    fn has(&self, name: NameId) -> bool {
        let mut all = self.charstrings.iter();
        all.any(|cs| charstring(cs, name).is_some())
    }
}

/// What a code of a Type 1 or Type 2 resource shows.
enum Shown {
    /// The glyph of this name.
    Glyph(NameId),
    /// `.notdef`: the encoding says so, ends before the code, or names a
    /// glyph the font lacks.
    Notdef,
    /// Nothing, and the text does not advance: the encoding has something
    /// other than a name there.
    Nothing,
}

/// What `code` shows, as `show` finds it: the glyph the first of `encodings`
/// to name one — dvips re-encoded instances each encode a subset — puts
/// there. `has` tells whether the font has a glyph of a name.
fn shown(
    fonts: &FontData,
    encodings: &[Option<&[Frozen]>],
    code: u16,
    has: impl Fn(NameId) -> bool,
) -> Shown {
    let at_code = || encodings.iter().flatten().map(|e| e.get(usize::from(code)));
    let names = || at_code().flatten().filter_map(Frozen::as_name);
    if let Some(name) = names().find(|&n| fonts.name(n) != b".notdef" && has(n)) {
        Shown::Glyph(name)
    } else if at_code().any(|o| o.is_none_or(|o| o.as_name().is_some())) {
        Shown::Notdef
    } else {
        Shown::Nothing
    }
}

/// The widths of a Type 1 resource's `codes`, each of the glyph it
/// [shows](shown), looked up in any instance's CharStrings. A code no text
/// uses has none unless it names a glyph.
fn type1_widths(
    glyphs: &Type1Glyphs,
    usage: &FontUsage,
    fonts: &FontData,
    codes: impl IntoIterator<Item = u16>,
) -> HashMap<u16, i32> {
    let encodings = encodings_of(fonts, usage);
    let width = |name| {
        let mut all = glyphs.charstrings.iter();
        let bytes = all.find_map(|cs| charstring(cs, name))?;
        let decrypted = decrypt_charstring(bytes, glyphs.len_iv);
        extract_charstring_width(&decrypted, &glyphs.subrs).map(|w| w as i32)
    };
    code_widths(fonts, &encodings, usage, codes, |n| glyphs.has(n), width)
}

/// The width `width` gives the glyph each of `codes` [shows](shown): for a
/// code no text uses, only if it names a glyph.
fn code_widths(
    fonts: &FontData,
    encodings: &[Option<&[Frozen]>],
    usage: &FontUsage,
    codes: impl IntoIterator<Item = u16>,
    has: impl Fn(NameId) -> bool,
    width: impl Fn(NameId) -> Option<i32>,
) -> HashMap<u16, i32> {
    let notdef = fonts.find(b".notdef").and_then(&width);
    codes
        .into_iter()
        .filter(|&code| code <= 255)
        .filter_map(|code| {
            let width = match shown(fonts, encodings, code, &has) {
                Shown::Glyph(name) => width(name)?,
                _ if !usage.used_codes.contains(&code) => return None,
                Shown::Notdef => notdef?,
                Shown::Nothing => 0,
            };
            Some((code, width))
        })
        .collect()
}

/// The encoding of every instance a resource draws with.
fn encodings_of<'d>(fonts: &FontData, usage: &'d FontUsage) -> Vec<Option<&'d [Frozen]>> {
    let instances = usage.all_fonts.iter();
    instances.map(|font| encoding_of(fonts, font)).collect()
}

/// The glyph index a Type 42 resource draws each of `codes` with, found as
/// `show` finds it: the glyph name an instance's Encoding gives the code, and
/// the index its CharStrings gives that name. A code with no name, or a name
/// with no entry, has `.notdef`'s, which is glyph 0 unless CharStrings says
/// otherwise.
fn type42_gids(
    fonts: &FontData,
    usage: &FontUsage,
    codes: impl IntoIterator<Item = u16>,
) -> HashMap<u16, u16> {
    let instances: Vec<(&[Frozen], &FrozenDict)> = usage
        .all_fonts
        .iter()
        .filter_map(|font| {
            let encoding = encoding_of(fonts, font)?;
            Some((encoding, &**dict_of(fonts, font, b"CharStrings")?))
        })
        .collect();
    let gid_of = |char_strings: &FrozenDict, name| {
        let gid = char_strings.get_name(name).and_then(Frozen::as_i32)?;
        u16::try_from(gid).ok()
    };
    let notdef_name = fonts.find(b".notdef");
    let notdef = instances
        .iter()
        .find_map(|(_, char_strings)| gid_of(char_strings, notdef_name?))
        .unwrap_or(0);
    codes
        .into_iter()
        .map(|code| {
            let gid = instances.iter().find_map(|(encoding, char_strings)| {
                let name = glyph_at(encoding, code).filter(|&name| Some(name) != notdef_name)?;
                gid_of(char_strings, name)
            });
            (code, gid.unwrap_or(notdef))
        })
        .collect()
}

/// The widths of a Type 42 font's codes, given the glyph index of each: the
/// glyph's `hmtx` advance.
fn type42_widths(font_data: &[u8], gids: &HashMap<u16, u16>) -> HashMap<u16, i32> {
    let scale = 1000.0 / truetype::get_units_per_em(font_data) as f64;
    gids.iter()
        .filter_map(|(&code, &gid)| {
            let advance = truetype::get_advance_width(font_data, gid)?;
            Some((code, (advance as f64 * scale).round() as i32))
        })
        .collect()
}

/// Build a Type 1 font resource.
fn build_type1_font(writer: &mut PdfWriter, usage: &FontUsage, fonts: &FontData) -> Option<u32> {
    let font = usage.root.as_deref()?;
    let font_name_str = String::from_utf8_lossy(&usage.font_name);

    let glyphs = Type1Glyphs::new(usage, fonts);

    // Determine FirstChar/LastChar from used codes
    let mut first_char: u16 = 255;
    let mut last_char: u16 = 0;
    for &code in &usage.used_codes {
        if code <= 255 {
            first_char = first_char.min(code);
            last_char = last_char.max(code);
        }
    }
    if first_char > last_char {
        first_char = 0;
        last_char = 0;
    }

    // Widths for every code in FirstChar..LastChar, not just the used ones:
    // a viewer may read any of them.
    let widths = type1_widths(&glyphs, usage, fonts, first_char..=last_char);

    // Build Widths array
    let widths_array: Vec<PdfObj> = (first_char..=last_char)
        .map(|code| PdfObj::Int(*widths.get(&code).unwrap_or(&0) as i64))
        .collect();

    // Build ToUnicode CMap — merge encoding arrays from all font instances
    // (dvips creates multiple re-encoded instances of the same base font)
    let all_encodings: Vec<Option<&[Frozen]>> = encodings_of(fonts, usage);
    let tounicode_map = build_tounicode_map_multi(fonts, &all_encodings, &usage.used_codes);
    let tounicode_ref = if !tounicode_map.is_empty() {
        let cmap_data = generate_tounicode_cmap(&tounicode_map, &font_name_str);
        Some(writer.add_stream(Vec::new(), &cmap_data, true))
    } else {
        None
    };

    // Build Type 1 font file (embedded font program)
    let font_file_ref = if !usage.is_standard_14 {
        if !glyphs.charstrings.is_empty() {
            build_type1_font_file(
                fonts,
                font,
                usage,
                &glyphs.charstrings,
                &all_encodings,
                glyphs.private,
                glyphs.len_iv,
                &glyphs.subrs,
            )
            .map(|(data, len1, len2, len3)| {
                let entries = vec![
                    (b"Length1".to_vec(), PdfObj::Int(len1 as i64)),
                    (b"Length2".to_vec(), PdfObj::Int(len2 as i64)),
                    (b"Length3".to_vec(), PdfObj::Int(len3 as i64)),
                ];
                writer.add_stream(entries, &data, true)
            })
        } else {
            None
        }
    } else {
        None
    };

    // Build FontDescriptor
    let bbox = get_font_bbox(fonts, font);
    let flags = compute_font_flags(font);
    let descriptor_ref =
        build_font_descriptor(writer, &usage.font_name, &bbox, flags, font_file_ref, None);

    // Build Encoding with Differences array merged from all font instances.
    // A name the font lacks stays: the embedded font has no glyph for it
    // either, and a reader may take the text's meaning from it.
    let encoding_obj =
        build_encoding_differences(fonts, &all_encodings, usage, first_char..=last_char, |_| {
            true
        });

    // Build Font dict
    let mut font_entries: Vec<(Vec<u8>, PdfObj)> = vec![
        (b"Type".to_vec(), PdfObj::name("Font")),
        (b"Subtype".to_vec(), PdfObj::name("Type1")),
        (b"BaseFont".to_vec(), PdfObj::Name(usage.font_name.clone())),
        (b"FirstChar".to_vec(), PdfObj::Int(first_char as i64)),
        (b"LastChar".to_vec(), PdfObj::Int(last_char as i64)),
        (b"Widths".to_vec(), PdfObj::Array(widths_array)),
        (b"FontDescriptor".to_vec(), PdfObj::Ref(descriptor_ref)),
    ];

    if let Some(enc) = encoding_obj {
        font_entries.push((b"Encoding".to_vec(), enc));
    }

    if let Some(tu_ref) = tounicode_ref {
        font_entries.push((b"ToUnicode".to_vec(), PdfObj::Ref(tu_ref)));
    }

    Some(writer.add_object(&PdfObj::Dict(font_entries)))
}

/// Build a Type 2 (CFF) font resource with widths extracted from Type 2 charstrings.
fn build_type2_font(writer: &mut PdfWriter, usage: &FontUsage, fonts: &FontData) -> Option<u32> {
    let font = usage.root.as_deref()?;
    let font_name_str = String::from_utf8_lossy(&usage.font_name);

    // Every instance's encoding: the resource draws with them all.
    let encodings: Vec<Option<&[Frozen]>> = encodings_of(fonts, usage);

    // Determine FirstChar/LastChar from used codes
    let mut first_char: u16 = 255;
    let mut last_char: u16 = 0;
    for &code in &usage.used_codes {
        if code <= 255 {
            first_char = first_char.min(code);
            last_char = last_char.max(code);
        }
    }
    if first_char > last_char {
        first_char = 0;
        last_char = 0;
    }

    // Widths for every code in FirstChar..LastChar, not just the used ones.
    let widths = type2_widths(fonts, font, usage, first_char..=last_char);

    // Build Widths array
    let widths_array: Vec<PdfObj> = (first_char..=last_char)
        .map(|code| PdfObj::Int(*widths.get(&code).unwrap_or(&0) as i64))
        .collect();

    // Build ToUnicode CMap
    let tounicode_map = build_tounicode_map_multi(fonts, &encodings, &usage.used_codes);
    let tounicode_ref = if !tounicode_map.is_empty() {
        let cmap_data = generate_tounicode_cmap(&tounicode_map, &font_name_str);
        Some(writer.add_stream(Vec::new(), &cmap_data, true))
    } else {
        None
    };

    // Build Encoding with Differences. A name the font lacks is refused: the
    // font file is the whole CFF, and a reader may fall back on its built-in
    // encoding, which is another one.
    let charstrings = dict_of(fonts, font, b"CharStrings");
    let encoding_obj =
        build_encoding_differences(fonts, &encodings, usage, first_char..=last_char, |name| {
            charstrings.is_some_and(|cs| charstring(cs, name).is_some())
        });

    // Embed raw CFF binary as FontFile3 with Subtype Type1C
    let font_file3_ref = fonts
        .get(font, b"_CFFData")
        .and_then(Frozen::as_string)
        .map(|cff_bytes| {
            let entries = vec![(b"Subtype".to_vec(), PdfObj::name("Type1C"))];
            writer.add_stream(entries, cff_bytes, true)
        });

    // Build FontDescriptor
    let bbox = get_font_bbox(fonts, font);
    let flags = compute_font_flags(font);
    let descriptor_ref =
        build_font_descriptor(writer, &usage.font_name, &bbox, flags, None, font_file3_ref);

    // Build Font dict
    let mut font_entries: Vec<(Vec<u8>, PdfObj)> = vec![
        (b"Type".to_vec(), PdfObj::name("Font")),
        (b"Subtype".to_vec(), PdfObj::name("Type1")),
        (b"BaseFont".to_vec(), PdfObj::Name(usage.font_name.clone())),
        (b"FirstChar".to_vec(), PdfObj::Int(first_char as i64)),
        (b"LastChar".to_vec(), PdfObj::Int(last_char as i64)),
        (b"Widths".to_vec(), PdfObj::Array(widths_array)),
        (b"FontDescriptor".to_vec(), PdfObj::Ref(descriptor_ref)),
    ];

    if let Some(enc) = encoding_obj {
        font_entries.push((b"Encoding".to_vec(), enc));
    }

    if let Some(tu_ref) = tounicode_ref {
        font_entries.push((b"ToUnicode".to_vec(), PdfObj::Ref(tu_ref)));
    }

    Some(writer.add_object(&PdfObj::Dict(font_entries)))
}

/// Get pre-decrypted Subrs from Private dict.
fn get_decrypted_subrs(
    fonts: &FontData,
    private: Option<&FrozenDict>,
    len_iv: usize,
) -> Vec<Vec<u8>> {
    let Some(elems) = private
        .and_then(|pe| fonts.get(pe, b"Subrs"))
        .and_then(Frozen::as_array)
    else {
        return Vec::new();
    };
    elems
        .iter()
        .map(|o| match o {
            Frozen::String(raw) => decrypt_charstring(raw, len_iv),
            _ => Vec::new(),
        })
        .collect()
}

/// Build a merged ToUnicode map from multiple encoding entities.
///
/// dvips creates multiple re-encoded font instances from the same base font,
/// each with a different encoding subset. This merges glyph name→Unicode
/// mappings from all encoding arrays to produce a complete ToUnicode map.
pub fn build_tounicode_map_multi(
    fonts: &FontData,
    encodings: &[Option<&[Frozen]>],
    used_codes: &HashSet<u16>,
) -> HashMap<u16, u16> {
    let mut map = HashMap::new();
    for enc in encodings.iter().flatten() {
        for &code in used_codes {
            if code > 255 || map.contains_key(&code) {
                continue;
            }
            if let Some(id) = glyph_at(enc, code) {
                let name_bytes = fonts.name(id);
                if let Ok(name_str) = std::str::from_utf8(name_bytes)
                    && name_str != ".notdef"
                    && let Some(unicode) = unicode_mapping::glyph_name_to_unicode(name_str)
                {
                    map.insert(code, unicode);
                }
            }
        }
    }
    map
}

/// Generate a ToUnicode CMap stream.
pub fn generate_tounicode_cmap(map: &HashMap<u16, u16>, font_name: &str) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = Vec::new();

    lines.push(b"/CIDInit /ProcSet findresource begin".to_vec());
    lines.push(b"12 dict begin".to_vec());
    lines.push(b"begincmap".to_vec());
    lines.push(b"/CIDSystemInfo <<".to_vec());
    lines.push(b"  /Registry (Adobe)".to_vec());
    lines.push(b"  /Ordering (UCS)".to_vec());
    lines.push(b"  /Supplement 0".to_vec());
    lines.push(b">> def".to_vec());
    lines.push(format!("/CMapName /{}-UCS def", font_name).into_bytes());
    lines.push(b"/CMapType 2 def".to_vec());
    lines.push(b"1 begincodespacerange".to_vec());
    lines.push(b"<00> <FF>".to_vec());
    lines.push(b"endcodespacerange".to_vec());

    let mut sorted: Vec<_> = map.iter().collect();
    sorted.sort_by_key(|&(&code, _)| code);

    // Emit in batches of 100
    for chunk in sorted.chunks(100) {
        lines.push(format!("{} beginbfchar", chunk.len()).into_bytes());
        for &(&code, &unicode) in chunk {
            lines.push(format!("<{:02X}> <{:04X}>", code, unicode).into_bytes());
        }
        lines.push(b"endbfchar".to_vec());
    }

    lines.push(b"endcmap".to_vec());
    lines.push(b"CMapName currentdict /CMap defineresource pop".to_vec());
    lines.push(b"end".to_vec());
    lines.push(b"end".to_vec());

    lines.join(&b'\n')
}

/// Build an encoding-aware ToUnicode CMap for a font that failed full embedding.
///
/// Extracts the font's `/Encoding` array, maps glyph names → Unicode via AGL,
/// and generates a proper ToUnicode CMap stream. This provides correct text
/// extraction for non-ASCII characters even when font embedding fails.
pub fn build_tounicode_for_fallback(
    writer: &mut PdfWriter,
    usage: &FontUsage,
    fonts: &FontData,
) -> Option<u32> {
    let all_encodings: Vec<Option<&[Frozen]>> = encodings_of(fonts, usage);
    let tounicode_map = build_tounicode_map_multi(fonts, &all_encodings, &usage.used_codes);
    if tounicode_map.is_empty() {
        return None;
    }
    let font_name_str = String::from_utf8_lossy(&usage.font_name);
    let cmap_data = generate_tounicode_cmap(&tounicode_map, &font_name_str);
    Some(writer.add_stream(Vec::new(), &cmap_data, true))
}

/// Build a PDF Encoding dict giving each code of a resource the glyph it
/// [shows](shown), from every instance's encoding: dvips creates multiple
/// re-encoded font instances from the same base font, each with only the
/// glyphs needed for that instance.
///
/// A code text uses that has no name, or one `has` refuses, is written as
/// `.notdef`: one left out has the glyph of the font's built-in encoding, or
/// of the standard one when the font is not embedded.
fn build_encoding_differences(
    fonts: &FontData,
    encodings: &[Option<&[Frozen]>],
    usage: &FontUsage,
    codes: std::ops::RangeInclusive<u16>,
    has: impl Fn(NameId) -> bool,
) -> Option<PdfObj> {
    // Build Differences array: [code1 /name1 /name2 ... codeN /nameN ...]
    // Consecutive glyph names after a code number increment the code automatically.
    let mut differences: Vec<PdfObj> = Vec::new();
    let mut need_code = true; // whether we need to emit the next code number

    for code in codes {
        let name = match shown(fonts, encodings, code, &has) {
            Shown::Glyph(name) => Some(fonts.name(name)),
            _ if usage.used_codes.contains(&code) => Some(&b".notdef"[..]),
            _ => None,
        };
        let Some(name) = name else {
            need_code = true;
            continue;
        };
        if need_code {
            differences.push(PdfObj::Int(code as i64));
            need_code = false;
        }
        differences.push(PdfObj::Name(name.to_vec()));
    }

    if differences.is_empty() {
        return None;
    }

    Some(PdfObj::Dict(vec![
        (b"Type".to_vec(), PdfObj::name("Encoding")),
        (b"Differences".to_vec(), PdfObj::Array(differences)),
    ]))
}

/// Read FontBBox from font dict.
fn get_font_bbox(fonts: &FontData, font: &FrozenDict) -> [f64; 4] {
    if let Some(elems) = fonts.get(font, b"FontBBox").and_then(Frozen::as_array)
        && elems.len() >= 4
    {
        return [
            elems[0].as_f64().unwrap_or(0.0),
            elems[1].as_f64().unwrap_or(0.0),
            elems[2].as_f64().unwrap_or(0.0),
            elems[3].as_f64().unwrap_or(0.0),
        ];
    }
    [0.0, 0.0, 1000.0, 1000.0]
}

/// Compute PDF font flags.
fn compute_font_flags(_font: &FrozenDict) -> u32 {
    // Bit 2: Serif (assume serif for now)
    // Bit 6: Nonsymbolic
    0x0020 // Nonsymbolic
}

/// Build a PDF FontDescriptor object.
/// Build a PDF FontDescriptor object.
///
/// `font_file_ref`: object ref for /FontFile (Type 1 embedding)
/// `font_file3_ref`: object ref for /FontFile3 (CFF embedding)
fn build_font_descriptor(
    writer: &mut PdfWriter,
    font_name: &[u8],
    bbox: &[f64; 4],
    flags: u32,
    font_file_ref: Option<u32>,
    font_file3_ref: Option<u32>,
) -> u32 {
    let mut entries = vec![
        (b"Type".to_vec(), PdfObj::name("FontDescriptor")),
        (b"FontName".to_vec(), PdfObj::Name(font_name.to_vec())),
        (b"Flags".to_vec(), PdfObj::Int(flags as i64)),
        (
            b"FontBBox".to_vec(),
            PdfObj::Array(bbox.iter().map(|&v| PdfObj::Real(v)).collect()),
        ),
        // Approximate values — good enough for most fonts
        (b"Ascent".to_vec(), PdfObj::Real(bbox[3].max(800.0))),
        (b"Descent".to_vec(), PdfObj::Real(bbox[1].min(-200.0))),
        (b"StemV".to_vec(), PdfObj::Int(80)),
        (b"ItalicAngle".to_vec(), PdfObj::Int(0)),
        (b"CapHeight".to_vec(), PdfObj::Int(700)),
    ];

    if let Some(ff_ref) = font_file_ref {
        entries.push((b"FontFile".to_vec(), PdfObj::Ref(ff_ref)));
    }
    if let Some(ff3_ref) = font_file3_ref {
        entries.push((b"FontFile3".to_vec(), PdfObj::Ref(ff3_ref)));
    }

    writer.add_object(&PdfObj::Dict(entries))
}

// ============================================================
// TrueType font subsetting
// ============================================================

/// Extract component GIDs from a composite glyf entry.
///
/// Walks the component records in a composite glyph (numberOfContours < 0),
/// collecting referenced glyph indices. Only extracts direct references —
/// use `compute_used_gids` for transitive closure.
fn find_composite_glyph_deps(glyf_data: &[u8]) -> Vec<u16> {
    let mut deps = Vec::new();
    if glyf_data.len() < 10 {
        return deps;
    }
    let num_contours = truetype::read_i16(glyf_data, 0);
    if num_contours >= 0 {
        return deps; // simple glyph, no deps
    }
    let mut offset = 10; // skip header
    loop {
        if offset + 4 > glyf_data.len() {
            break;
        }
        let flags = truetype::read_u16(glyf_data, offset);
        let glyph_index = truetype::read_u16(glyf_data, offset + 2);
        deps.push(glyph_index);
        offset += 4;

        // Skip arguments
        if flags & 0x0001 != 0 {
            offset += 4; // ARG_1_AND_2_ARE_WORDS
        } else {
            offset += 2;
        }
        // Skip transform
        if flags & 0x0008 != 0 {
            offset += 2; // WE_HAVE_A_SCALE
        } else if flags & 0x0040 != 0 {
            offset += 4; // WE_HAVE_AN_X_AND_Y_SCALE
        } else if flags & 0x0080 != 0 {
            offset += 8; // WE_HAVE_A_TWO_BY_TWO
        }
        if flags & 0x0020 == 0 {
            break; // MORE_COMPONENTS flag not set
        }
    }
    deps
}

/// Compute the full set of used GIDs including transitive composite dependencies.
///
/// Takes a seed set of directly-used GIDs, adds GID 0 (.notdef), and transitively
/// resolves all composite glyph component references.
fn compute_used_gids(font_data: &[u8], seed_gids: &HashSet<u16>) -> HashSet<u16> {
    let mut used = seed_gids.clone();
    used.insert(0); // always include .notdef
    let mut worklist: Vec<u16> = used.iter().copied().collect();

    while let Some(gid) = worklist.pop() {
        if let Some(glyf_bytes) = truetype::get_glyf_data(font_data, gid) {
            for dep_gid in find_composite_glyph_deps(&glyf_bytes) {
                if used.insert(dep_gid) {
                    worklist.push(dep_gid);
                }
            }
        }
    }
    used
}

/// Subset a TrueType font by zeroing out unused glyf entries.
///
/// Preserves GID numbering — unused glyphs become zero-length entries in loca.
/// `None` for a font with no glyf or loca table, which has nothing to subset.
fn subset_truetype(font_data: &[u8], used_gids: &HashSet<u16>) -> Option<Vec<u8>> {
    truetype::find_table(font_data, b"glyf")?;
    truetype::find_table(font_data, b"loca")?;
    with_glyphs(font_data, |gid| {
        used_gids
            .contains(&gid)
            .then(|| truetype::get_glyf_data(font_data, gid))
            .flatten()
    })
}

/// `font_data` with the glyph descriptions `glyph` gives each glyph index,
/// in new glyf and loca tables. Every other table is kept, except that
/// head.indexToLocFormat is set to 1, for the long offsets loca has.
fn with_glyphs(font_data: &[u8], glyph: impl Fn(u16) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    let num_glyphs = truetype::table_data(font_data, b"maxp")
        .filter(|maxp| maxp.len() >= 6)
        .map(|maxp| truetype::read_u16(maxp, 4))
        .filter(|&n| n > 0)?;

    let mut glyf: Vec<u8> = Vec::new();
    let mut loca: Vec<u8> = Vec::with_capacity((usize::from(num_glyphs) + 1) * 4);
    for gid in 0..num_glyphs {
        // A glyph without a description starts where the next one does.
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
        if let Some(bytes) = glyph(gid) {
            glyf.extend_from_slice(&bytes);
            // Pad to 2-byte alignment
            if !glyf.len().is_multiple_of(2) {
                glyf.push(0);
            }
        }
    }
    loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());

    let mut tables: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"glyf", glyf), (b"loca", loca)];
    if let Some(head) = truetype::table_data(font_data, b"head").filter(|head| head.len() >= 52) {
        let mut head = head.to_vec();
        head[50..52].copy_from_slice(&1u16.to_be_bytes());
        tables.push((b"head", head));
    }
    Some(with_tables(font_data, tables))
}

/// `font_data` with `tables` in place of its own of the same tags, or added
/// to them, less the `gdir` table that marks a PostScript font as keeping
/// its glyphs in `GlyphDirectory`.
fn with_tables(font_data: &[u8], tables: Vec<(&[u8; 4], Vec<u8>)>) -> Vec<u8> {
    let num_tables = match font_data.len() {
        0..6 => 0,
        _ => truetype::read_u16(font_data, 4) as usize,
    };
    let mut all: Vec<(&[u8], Vec<u8>)> = Vec::new();
    for entry in font_data
        .get(12..)
        .unwrap_or_default()
        .as_chunks::<16>()
        .0
        .iter()
        .take(num_tables)
    {
        let tag = &entry[..4];
        if tag == b"gdir" || tables.iter().any(|(new, _)| tag == *new) {
            continue;
        }
        let offset = truetype::read_u32(entry, 8) as usize;
        let length = truetype::read_u32(entry, 12) as usize;
        if let Some(data) = font_data.get(offset..offset.saturating_add(length)) {
            all.push((tag, data.to_vec()));
        }
    }
    all.extend(tables.into_iter().map(|(tag, data)| (&tag[..], data)));
    all.sort_by_key(|(tag, _)| *tag);
    assemble_truetype(&all)
}

// ============================================================
// CID / TrueType font embedding (Type 0, Type 42)
// ============================================================

/// Reconstruct a valid TrueType font by adding glyf/loca tables
/// built from the PostScript GlyphDirectory.
///
/// A font downloaded glyph by glyph, as CUPS and PScript5 write them, keeps
/// its glyph descriptions in GlyphDirectory, a dict keyed by glyph index.
/// Its sfnts hold only header and metric tables, or have no glyf/loca for
/// the glyphs added since. `directories` are those of every instance of the
/// font, since each may hold only the glyphs shown until then.
fn reconstruct_truetype(raw_sfnts: &[u8], directories: &[&FrozenDict]) -> Option<Vec<u8>> {
    if directories.is_empty() {
        return None;
    }
    with_glyphs(raw_sfnts, |gid| {
        directories
            .iter()
            .find_map(|directory| match directory.get(&DictKey::Int(gid.into())) {
                Some(Frozen::String(bytes)) if !bytes.is_empty() => Some(bytes.to_vec()),
                _ => None,
            })
            .or_else(|| truetype::get_glyf_data(raw_sfnts, gid))
    })
}

/// Assemble a TrueType font binary from a list of (tag, data) pairs.
///
/// Builds the offset table, table directory, and concatenated table data
/// with proper alignment and TrueType checksums.
fn assemble_truetype(tables: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
    let num_tables = tables.len();
    let entry_selector = if num_tables > 0 {
        (num_tables as f64).log2().floor() as u16
    } else {
        0
    };
    let search_range = (1u16 << entry_selector) * 16;
    let range_shift = (num_tables as u16) * 16 - search_range;

    let header_size = 12 + num_tables * 16;
    let mut current_offset = header_size;

    // Plan table layout with 4-byte padding
    let mut table_entries: Vec<(&[u8], &[u8], usize, usize)> = Vec::new();
    for (tag, data) in tables {
        let padded_len = (data.len() + 3) & !3;
        table_entries.push((tag, data.as_slice(), current_offset, padded_len));
        current_offset += padded_len;
    }

    let mut result = Vec::with_capacity(current_offset);

    // Offset table (sfVersion 1.0)
    result.extend_from_slice(&0x00010000u32.to_be_bytes());
    result.extend_from_slice(&(num_tables as u16).to_be_bytes());
    result.extend_from_slice(&search_range.to_be_bytes());
    result.extend_from_slice(&entry_selector.to_be_bytes());
    result.extend_from_slice(&range_shift.to_be_bytes());

    // Table directory entries
    for &(tag, data, offset, _padded_len) in &table_entries {
        let checksum = calc_table_checksum(data);
        result.extend_from_slice(tag);
        result.extend_from_slice(&checksum.to_be_bytes());
        result.extend_from_slice(&(offset as u32).to_be_bytes());
        result.extend_from_slice(&(data.len() as u32).to_be_bytes());
    }

    // Table data with 4-byte padding
    for &(_tag, data, _offset, padded_len) in &table_entries {
        result.extend_from_slice(data);
        let padding = padded_len - data.len();
        result.extend(std::iter::repeat_n(0u8, padding));
    }

    result
}

/// Calculate TrueType table checksum (sum of uint32 values).
fn calc_table_checksum(data: &[u8]) -> u32 {
    let mut total: u32 = 0;
    let mut i = 0;
    while i + 4 <= data.len() {
        total = total.wrapping_add(u32::from_be_bytes([
            data[i],
            data[i + 1],
            data[i + 2],
            data[i + 3],
        ]));
        i += 4;
    }
    // Handle remaining bytes (pad with zeros)
    if i < data.len() {
        let mut last = [0u8; 4];
        for (j, &b) in data[i..].iter().enumerate() {
            last[j] = b;
        }
        total = total.wrapping_add(u32::from_be_bytes(last));
    }
    total
}

/// Build a CID (Type 0 / Type 42) font resource for PDF.
///
/// Creates the PDF Type 0 → CIDFontType2 → FontFile2 hierarchy
/// with an Identity CMap and a ToUnicode CMap.
fn build_cid_font(writer: &mut PdfWriter, usage: &FontUsage, fonts: &FontData) -> Option<u32> {
    let font = usage.root.as_ref()?;

    // Navigate to CIDFont descendant: FDepVector[0]
    let cidfont = match get_cidfont_descendant(fonts, font) {
        Some(e) => e,
        None => {
            // Type 42 fonts have sfnts directly on the font dict (not Type 0 wrapper)
            return build_type42_font(writer, usage, fonts);
        }
    };

    // CIDFontType 0: Type 1 charstrings in GlyphData, or CFF.
    if concatenate_sfnts(fonts, cidfont).is_none() && crate::cid_type0::handles(fonts, cidfont) {
        return crate::cid_type0::build(writer, usage, fonts, cidfont);
    }

    let CidTrueType {
        font_data,
        rebuilt: needs_reconstruction,
        cid_map,
        cid_to_gid,
    } = CidTrueType::new(fonts, cidfont, &usage.used_codes)?;
    let units_per_em = truetype::get_units_per_em(&font_data);
    let scale = 1000.0 / units_per_em as f64;

    let max_cid = usage.used_codes.iter().copied().max().unwrap_or(0);

    // Build /W array (compact widths)
    let widths = truetype_cid_widths(fonts, cidfont, &font_data, &usage.used_codes, &cid_to_gid);
    let w_array = build_w_array(&widths);

    // Default width (CID 0 / GID 0)
    let default_width = truetype::get_advance_width(&font_data, 0)
        .map(|w| (w as f64 * scale).round() as i64)
        .unwrap_or(1000);

    // CIDToGIDMap: for reconstructed fonts use /Identity name (CID=GID),
    // for normal fonts build a binary stream mapping CID→GID via cmap.
    let cid_to_gid_value = if needs_reconstruction && cid_map.is_none() {
        PdfObj::name("Identity")
    } else {
        let cid_to_gid_data = build_cid_to_gid_stream(&cid_to_gid, max_cid);
        PdfObj::Ref(writer.add_stream(Vec::new(), &cid_to_gid_data, true))
    };

    // Subset TrueType font: zero out unused glyf entries to reduce size
    let seed_gids: HashSet<u16> = usage
        .used_codes
        .iter()
        .filter_map(|&cid| cid_to_gid.get(&cid).copied())
        .collect();
    let used_gids = compute_used_gids(&font_data, &seed_gids);
    let font_data = subset_truetype(&font_data, &used_gids).unwrap_or(font_data);

    // Embed TrueType binary as FontFile2
    let font_file_entries = vec![(b"Length1".to_vec(), PdfObj::Int(font_data.len() as i64))];
    let font_file2_ref = writer.add_stream(font_file_entries, &font_data, true);

    // Font metrics from TrueType tables
    let bbox = get_truetype_bbox(&font_data, scale);
    let (ascent, descent) = get_truetype_ascent_descent(&font_data, scale);

    // Build FontDescriptor with FontFile2
    let descriptor_ref = {
        let mut entries = vec![
            (b"Type".to_vec(), PdfObj::name("FontDescriptor")),
            (b"FontName".to_vec(), PdfObj::Name(usage.font_name.clone())),
            (b"Flags".to_vec(), PdfObj::Int(0x0004)), // Symbolic
            (
                b"FontBBox".to_vec(),
                PdfObj::Array(bbox.iter().map(|&v| PdfObj::Real(v)).collect()),
            ),
            (b"Ascent".to_vec(), PdfObj::Real(ascent)),
            (b"Descent".to_vec(), PdfObj::Real(descent)),
            (b"StemV".to_vec(), PdfObj::Int(80)),
            (b"ItalicAngle".to_vec(), PdfObj::Int(0)),
            (b"CapHeight".to_vec(), PdfObj::Int(700)),
            (b"FontFile2".to_vec(), PdfObj::Ref(font_file2_ref)),
        ];
        // CIDFontType2 fonts with CIDToGIDMap need Symbolic flag
        // (not Nonsymbolic) per PDF spec
        let _ = &mut entries;
        writer.add_object(&PdfObj::Dict(entries))
    };

    // CIDSystemInfo
    let cid_system_info = PdfObj::Dict(vec![
        (b"Registry".to_vec(), PdfObj::LitString(b"Adobe".to_vec())),
        (
            b"Ordering".to_vec(),
            PdfObj::LitString(b"Identity".to_vec()),
        ),
        (b"Supplement".to_vec(), PdfObj::Int(0)),
    ]);

    // Build CIDFont dict (the descendant)
    let mut cid_font_entries: Vec<(Vec<u8>, PdfObj)> = vec![
        (b"Type".to_vec(), PdfObj::name("Font")),
        (b"Subtype".to_vec(), PdfObj::name("CIDFontType2")),
        (b"BaseFont".to_vec(), PdfObj::Name(usage.font_name.clone())),
        (b"CIDSystemInfo".to_vec(), cid_system_info),
        (b"FontDescriptor".to_vec(), PdfObj::Ref(descriptor_ref)),
        (b"DW".to_vec(), PdfObj::Int(default_width)),
        (b"CIDToGIDMap".to_vec(), cid_to_gid_value),
    ];
    if !w_array.is_empty() {
        cid_font_entries.push((b"W".to_vec(), PdfObj::Array(w_array)));
    }
    if usage.wmode == 1 {
        let w2 = w2_array(fonts, cidfont, &usage.used_codes, &TRUETYPE_GLYPH_TO_TEXT);
        if !w2.is_empty() {
            cid_font_entries.push((b"W2".to_vec(), PdfObj::Array(w2)));
        }
    }
    let cid_font_ref = writer.add_object(&PdfObj::Dict(cid_font_entries));

    // Build ToUnicode CMap for 2-byte CID codes
    let tounicode_map = build_cid_tounicode(&font_data, &usage.used_codes, &cid_to_gid);
    let tounicode_ref = if !tounicode_map.is_empty() {
        let font_name_str = String::from_utf8_lossy(&usage.font_name);
        let cmap_data = generate_cid_tounicode_cmap(&tounicode_map, &font_name_str);
        Some(writer.add_stream(Vec::new(), &cmap_data, true))
    } else {
        None
    };

    // Build Type 0 wrapper font
    let mut type0_entries: Vec<(Vec<u8>, PdfObj)> = vec![
        (b"Type".to_vec(), PdfObj::name("Font")),
        (b"Subtype".to_vec(), PdfObj::name("Type0")),
        (b"BaseFont".to_vec(), PdfObj::Name(usage.font_name.clone())),
        (b"Encoding".to_vec(), identity_cmap(usage)),
        (
            b"DescendantFonts".to_vec(),
            PdfObj::Array(vec![PdfObj::Ref(cid_font_ref)]),
        ),
    ];
    if let Some(tu_ref) = tounicode_ref {
        type0_entries.push((b"ToUnicode".to_vec(), PdfObj::Ref(tu_ref)));
    }

    Some(writer.add_object(&PdfObj::Dict(type0_entries)))
}

/// The CMap of a Type 0 font resource: the content stream shows 2-byte
/// CIDs, in the resource's writing mode.
pub(crate) fn identity_cmap(usage: &FontUsage) -> PdfObj {
    PdfObj::name(if usage.wmode == 1 {
        "Identity-V"
    } else {
        "Identity-H"
    })
}

/// `/W2` for `cidfont` shown in writing mode 1: each used CID's vertical
/// metrics as the interpreter set it, from the font's `Metrics2` or
/// `CDevProc` (see [`FontData::cid_metrics`]), in the thousandths of
/// text space PDF counts in. `glyph_to_text` maps the CIDFont's glyph
/// space to text space.
///
/// A CID set with its mode-0 metrics — `Metrics2` lacks it and there is no
/// `CDevProc` — gets v zero, so it is drawn from its position; the
/// interpreter places each glyph of such a show on its own, so the advance
/// PDF gives it does not matter.
pub(crate) fn w2_array(
    fonts: &FontData,
    cidfont: &Arc<FrozenDict>,
    used: &HashSet<u16>,
    glyph_to_text: &Matrix,
) -> Vec<PdfObj> {
    let text = |x: f64, y: f64| {
        let (x, y) = glyph_to_text.transform_delta(x, y);
        ((x * 1000.0).round() as i64, (y * 1000.0).round() as i64)
    };
    let mut cids: Vec<u16> = used.iter().copied().collect();
    cids.sort_unstable();
    let mut out = Vec::new();
    let mut run: Vec<PdfObj> = Vec::new();
    let mut run_start = 0;
    let mut prev: Option<u16> = None;
    for cid in cids {
        let Some(m) = fonts.cid_metrics(cidfont, cid) else {
            continue;
        };
        let (w1y, vx, vy) = match m.vertical {
            Some((w1, v)) => {
                let (vx, vy) = text(v[0], v[1]);
                (text(w1[0], w1[1]).1, vx, vy)
            }
            None => (-1000, 0, 0),
        };
        if prev.is_none_or(|p| p + 1 != cid) {
            if !run.is_empty() {
                out.push(PdfObj::Int(i64::from(run_start)));
                out.push(PdfObj::Array(std::mem::take(&mut run)));
            }
            run_start = cid;
        }
        run.extend([PdfObj::Int(w1y), PdfObj::Int(vx), PdfObj::Int(vy)]);
        prev = Some(cid);
    }
    if !run.is_empty() {
        out.push(PdfObj::Int(i64::from(run_start)));
        out.push(PdfObj::Array(run));
    }
    out
}

/// `cid`'s width as the interpreter shows it, in thousandths of text space,
/// when the CIDFont's `Metrics`, `Metrics2` or `CDevProc` set its metrics:
/// the first and last may change the width. `glyph_to_text` is as for [`w2_array`].
pub(crate) fn shown_width(
    fonts: &FontData,
    cidfont: &Arc<FrozenDict>,
    cid: u16,
    glyph_to_text: &Matrix,
) -> Option<i32> {
    let m = fonts.cid_metrics(cidfont, cid)?;
    let (w, _) = glyph_to_text.transform_delta(m.w0[0], m.w0[1]);
    Some((w * 1000.0).round() as i32)
}

/// The glyph index each of `cids` shows, from a Type 2 CIDFont's `CIDMap`,
/// or `None` when the font has none.
///
/// `CIDMap` is a table of `GDBytes`-wide glyph indices in a string or an
/// array of strings (PLRM Table 5.17); an integer (added to the CID) and a
/// CID → glyph index dictionary are accepted too, as Ghostscript does. A CID
/// the map does not define shows CID 0's glyph, as in the interpreter.
fn cid_map_gids(
    fonts: &FontData,
    cidfont: &FrozenDict,
    cids: &HashSet<u16>,
) -> Option<HashMap<u16, u16>> {
    let int = |key: &[u8]| fonts.get(cidfont, key).and_then(Frozen::as_i64);
    let cid_map = fonts.get(cidfont, b"CIDMap")?;
    let cid_count = int(b"CIDCount").and_then(|n| usize::try_from(n).ok());
    let gd_bytes = int(b"GDBytes")
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(2);
    let strings: Vec<&[u8]> = match cid_map {
        Frozen::String(s) => vec![&s[..]],
        Frozen::Array(a) | Frozen::PackedArray(a) => a
            .iter()
            .filter_map(|e| match e {
                Frozen::String(s) => Some(&s[..]),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let lookup = |cid: u16| -> Option<u16> {
        if cid_count.is_some_and(|n| usize::from(cid) >= n) {
            return None;
        }
        match cid_map {
            Frozen::String(_) | Frozen::Array(_) | Frozen::PackedArray(_) => {
                truetype::cid_map_glyph_index(strings.iter().copied(), gd_bytes, usize::from(cid))
            }
            Frozen::Int(n) => i64::from(cid)
                .checked_add(*n)
                .and_then(|g| u16::try_from(g).ok()),
            Frozen::Dict(d) => d
                .get(&DictKey::Int(i64::from(cid)))
                .and_then(Frozen::as_i64)
                .and_then(|g| u16::try_from(g).ok()),
            _ => Some(cid),
        }
    };
    let notdef = lookup(0).unwrap_or(0);
    Some(
        cids.iter()
            .map(|&cid| (cid, lookup(cid).unwrap_or(notdef)))
            .collect(),
    )
}

/// Navigate from a Type 0 font dict to its CIDFont descendant (FDepVector[0]).
pub(crate) fn get_cidfont_descendant<'d>(
    fonts: &FontData,
    font: &'d FrozenDict,
) -> Option<&'d Arc<FrozenDict>> {
    fonts
        .get(font, b"FDepVector")
        .and_then(Frozen::as_array)?
        .first()
        .and_then(Frozen::as_dict)
}

/// A dict's `FontMatrix`.
pub(crate) fn matrix(fonts: &FontData, dict: &FrozenDict) -> Option<Matrix> {
    let (Frozen::Array(m) | Frozen::PackedArray(m)) = fonts.get(dict, b"FontMatrix")? else {
        return None;
    };
    match m.iter().map(Frozen::as_f64).collect::<Option<Vec<_>>>()?[..] {
        [a, b, c, d, tx, ty] => Some(Matrix::new(a, b, c, d, tx, ty)),
        _ => None,
    }
}

/// Concatenate sfnts array from a CIDFont/Type42 dict into raw TrueType data.
fn concatenate_sfnts(fonts: &FontData, dict: &FrozenDict) -> Option<Vec<u8>> {
    let sfnts = fonts.get(dict, b"sfnts").and_then(Frozen::as_array)?;
    let strings: Vec<&[u8]> = sfnts
        .iter()
        .filter_map(|e| match e {
            Frozen::String(s) => Some(&s[..]),
            _ => None,
        })
        .collect();

    if strings.is_empty() {
        return None;
    }
    Some(truetype::concatenate_sfnts(&strings))
}

/// Build CID → GID mapping from TrueType cmap table.
///
/// Parses cmap format 4 (BMP) and format 12 (full Unicode) subtables
/// to build a reverse mapping from Unicode code point (used as CID) to GID.
fn build_cid_to_gid_from_cmap(font_data: &[u8]) -> HashMap<u16, u16> {
    let mut map = HashMap::new();

    let Some((cmap_off, _cmap_len)) = truetype::find_table(font_data, b"cmap") else {
        return map;
    };

    if cmap_off + 4 > font_data.len() {
        return map;
    }
    let num_subtables = truetype::read_u16(font_data, cmap_off + 2) as usize;

    for i in 0..num_subtables {
        let rec_off = cmap_off + 4 + i * 8;
        if rec_off + 8 > font_data.len() {
            break;
        }
        let platform_id = truetype::read_u16(font_data, rec_off);
        let encoding_id = truetype::read_u16(font_data, rec_off + 2);
        let subtable_offset = truetype::read_u32(font_data, rec_off + 4) as usize;

        // We want Unicode subtables: (0, *) or (3, 1) or (3, 10)
        let is_unicode =
            platform_id == 0 || (platform_id == 3 && (encoding_id == 1 || encoding_id == 10));
        if !is_unicode {
            continue;
        }

        let st_off = cmap_off + subtable_offset;
        if st_off + 2 > font_data.len() {
            continue;
        }
        let format = truetype::read_u16(font_data, st_off);

        match format {
            4 => parse_cmap_format4(font_data, st_off, &mut map),
            12 => parse_cmap_format12(font_data, st_off, &mut map),
            _ => {}
        }
    }

    map
}

/// Parse cmap format 4 (segment mapping to delta values).
fn parse_cmap_format4(font_data: &[u8], offset: usize, map: &mut HashMap<u16, u16>) {
    if offset + 14 > font_data.len() {
        return;
    }
    let seg_count = truetype::read_u16(font_data, offset + 6) as usize / 2;
    let end_codes_off = offset + 14;
    let start_codes_off = end_codes_off + seg_count * 2 + 2; // +2 for reservedPad
    let id_delta_off = start_codes_off + seg_count * 2;
    let id_range_off = id_delta_off + seg_count * 2;

    for seg in 0..seg_count {
        if end_codes_off + seg * 2 + 2 > font_data.len()
            || start_codes_off + seg * 2 + 2 > font_data.len()
            || id_delta_off + seg * 2 + 2 > font_data.len()
            || id_range_off + seg * 2 + 2 > font_data.len()
        {
            break;
        }
        let end_code = truetype::read_u16(font_data, end_codes_off + seg * 2);
        let start_code = truetype::read_u16(font_data, start_codes_off + seg * 2);
        let id_delta = truetype::read_i16(font_data, id_delta_off + seg * 2) as i32;
        let id_range_offset = truetype::read_u16(font_data, id_range_off + seg * 2) as usize;

        if start_code == 0xFFFF {
            break;
        }

        for code in start_code..=end_code {
            let gid = if id_range_offset == 0 {
                ((code as i32 + id_delta) & 0xFFFF) as u16
            } else {
                let glyph_idx_off = id_range_off
                    + seg * 2
                    + id_range_offset
                    + (code as usize - start_code as usize) * 2;
                if glyph_idx_off + 2 <= font_data.len() {
                    let gid_raw = truetype::read_u16(font_data, glyph_idx_off);
                    if gid_raw != 0 {
                        ((gid_raw as i32 + id_delta) & 0xFFFF) as u16
                    } else {
                        0
                    }
                } else {
                    0
                }
            };
            if gid != 0 {
                map.insert(code, gid);
            }
        }
    }
}

/// Parse cmap format 12 (segmented coverage, 32-bit).
fn parse_cmap_format12(font_data: &[u8], offset: usize, map: &mut HashMap<u16, u16>) {
    if offset + 16 > font_data.len() {
        return;
    }
    let n_groups = truetype::read_u32(font_data, offset + 12) as usize;
    let groups_off = offset + 16;

    for i in 0..n_groups {
        let g_off = groups_off + i * 12;
        if g_off + 12 > font_data.len() {
            break;
        }
        let start_char = truetype::read_u32(font_data, g_off);
        let end_char = truetype::read_u32(font_data, g_off + 4);
        let start_gid = truetype::read_u32(font_data, g_off + 8);

        for code in start_char..=end_char.min(0xFFFF) {
            let gid = start_gid + (code - start_char);
            if gid != 0 && gid <= 0xFFFF {
                map.insert(code as u16, gid as u16);
            }
        }
    }
}

/// A TrueType CIDFont's widths for `used_codes`, in thousandths of text
/// space: its `hmtx` advances, or what a `CDevProc` made of them.
/// A CIDFontType 2 font's TrueType data and CID-to-glyph map, as the
/// embedded font has them — so the widths the content stream kerns with are
/// the widths of the font it embeds.
struct CidTrueType {
    /// The `sfnts` data, rebuilt from `GlyphDirectory` when it has no
    /// `glyf`/`loca` (CUPS writes them so).
    font_data: Vec<u8>,
    /// Whether `font_data` lacked `glyf`/`loca`.
    rebuilt: bool,
    /// The CIDFont's own CIDMap, when it has one.
    cid_map: Option<HashMap<u16, u16>>,
    /// CID to glyph index: the CIDMap; else identity for a rebuilt font;
    /// else through the TrueType `cmap`.
    cid_to_gid: HashMap<u16, u16>,
}

impl CidTrueType {
    fn new(fonts: &FontData, cidfont: &FrozenDict, cids: &HashSet<u16>) -> Option<Self> {
        let raw_font_data = concatenate_sfnts(fonts, cidfont)?;
        let rebuilt = truetype::find_table(&raw_font_data, b"glyf").is_none()
            || truetype::find_table(&raw_font_data, b"loca").is_none();
        let font_data = if rebuilt {
            let directory = dict_of(fonts, cidfont, b"GlyphDirectory").map(|d| &**d);
            reconstruct_truetype(&raw_font_data, directory.as_slice()).unwrap_or(raw_font_data)
        } else {
            raw_font_data
        };
        // From the CIDFont's CIDMap, which is where a Type 2 CIDFont keeps
        // it (PLRM Table 5.17). A font without one maps CIDs as stet always
        // did — identically for fonts rebuilt from GlyphDirectory, through
        // the TrueType cmap otherwise.
        let cid_map = cid_map_gids(fonts, cidfont, cids);
        let cid_to_gid = if let Some(map) = &cid_map {
            map.clone()
        } else if rebuilt {
            cids.iter().map(|&cid| (cid, cid)).collect()
        } else {
            build_cid_to_gid_from_cmap(&font_data)
        };
        Some(Self {
            font_data,
            rebuilt,
            cid_map,
            cid_to_gid,
        })
    }
}

fn truetype_cid_widths(
    fonts: &FontData,
    cidfont: &Arc<FrozenDict>,
    font_data: &[u8],
    used_codes: &HashSet<u16>,
    cid_to_gid: &HashMap<u16, u16>,
) -> HashMap<u16, i32> {
    let scale = 1000.0 / f64::from(truetype::get_units_per_em(font_data));
    used_codes
        .iter()
        .filter_map(|&cid| {
            let width =
                shown_width(fonts, cidfont, cid, &TRUETYPE_GLYPH_TO_TEXT).or_else(|| {
                    let gid = cid_to_gid.get(&cid).copied().unwrap_or(cid);
                    truetype::get_advance_width(font_data, gid)
                        .map(|aw| (f64::from(aw) * scale).round() as i32)
                })?;
            Some((cid, width))
        })
        .collect()
}

/// A TrueType CIDFont's glyph space, the em, to text space: the font is
/// embedded, and the widths above measured, with the identity for its
/// `FontMatrix`.
const TRUETYPE_GLYPH_TO_TEXT: Matrix = Matrix {
    a: 1.0,
    b: 0.0,
    c: 0.0,
    d: 1.0,
    tx: 0.0,
    ty: 0.0,
};

/// Build the PDF /W array for CID font widths.
///
/// Format: [cid1 [w1 w2 w3 ...] cid2 [w4 w5 ...] ...]
/// Groups consecutive CIDs.
fn build_w_array(widths: &HashMap<u16, i32>) -> Vec<PdfObj> {
    let mut cid_widths: Vec<(u16, i64)> = widths
        .iter()
        .map(|(&cid, &w)| (cid, i64::from(w)))
        .collect();
    cid_widths.sort_by_key(|&(cid, _)| cid);

    // Group into consecutive runs
    let mut result: Vec<PdfObj> = Vec::new();
    let mut i = 0;
    while i < cid_widths.len() {
        let start_cid = cid_widths[i].0;
        let mut widths = vec![PdfObj::Int(cid_widths[i].1)];
        let mut j = i + 1;
        while j < cid_widths.len() && cid_widths[j].0 == cid_widths[j - 1].0 + 1 {
            widths.push(PdfObj::Int(cid_widths[j].1));
            j += 1;
        }
        result.push(PdfObj::Int(start_cid as i64));
        result.push(PdfObj::Array(widths));
        i = j;
    }

    result
}

/// Build CIDToGIDMap binary stream.
/// 2 bytes (big-endian) per CID, mapping CID → GID.
fn build_cid_to_gid_stream(cid_to_gid: &HashMap<u16, u16>, max_cid: u16) -> Vec<u8> {
    let len = (max_cid as usize + 1) * 2;
    let mut data = vec![0u8; len];
    for (&cid, &gid) in cid_to_gid {
        if (cid as usize) <= max_cid as usize {
            let off = cid as usize * 2;
            data[off] = (gid >> 8) as u8;
            data[off + 1] = (gid & 0xFF) as u8;
        }
    }
    data
}

/// Build CID → Unicode mapping for ToUnicode CMap.
///
/// For TrueType CID fonts where CID ≈ Unicode code point (via cmap table),
/// we can reverse the cmap to get CID → Unicode.
fn build_cid_tounicode(
    font_data: &[u8],
    used_codes: &HashSet<u16>,
    cid_to_gid: &HashMap<u16, u16>,
) -> HashMap<u16, u16> {
    // Build reverse map: GID → Unicode from cmap
    let mut gid_to_unicode: HashMap<u16, u16> = HashMap::new();

    if let Some((cmap_off, _)) = truetype::find_table(font_data, b"cmap")
        && cmap_off + 4 <= font_data.len()
    {
        let num_subtables = truetype::read_u16(font_data, cmap_off + 2) as usize;
        for i in 0..num_subtables {
            let rec_off = cmap_off + 4 + i * 8;
            if rec_off + 8 > font_data.len() {
                break;
            }
            let platform_id = truetype::read_u16(font_data, rec_off);
            let encoding_id = truetype::read_u16(font_data, rec_off + 2);
            let st_offset = truetype::read_u32(font_data, rec_off + 4) as usize;

            let is_unicode =
                platform_id == 0 || (platform_id == 3 && (encoding_id == 1 || encoding_id == 10));
            if !is_unicode {
                continue;
            }

            let st_off = cmap_off + st_offset;
            if st_off + 2 > font_data.len() {
                continue;
            }
            // Parse the cmap subtable to build unicode→gid, then reverse it
            let mut unicode_to_gid = HashMap::new();
            let format = truetype::read_u16(font_data, st_off);
            match format {
                4 => parse_cmap_format4(font_data, st_off, &mut unicode_to_gid),
                12 => parse_cmap_format12(font_data, st_off, &mut unicode_to_gid),
                _ => {}
            }
            for (unicode, gid) in unicode_to_gid {
                gid_to_unicode.entry(gid).or_insert(unicode);
            }
            break; // Use first Unicode subtable
        }
    }

    // For each used CID, find Unicode via CID → GID → Unicode
    let mut map = HashMap::new();
    for &cid in used_codes {
        let gid = cid_to_gid.get(&cid).copied().unwrap_or(cid);
        if let Some(&unicode) = gid_to_unicode.get(&gid) {
            map.insert(cid, unicode);
        } else if cid > 0 && cid < 0xFFFE {
            // Fallback: assume CID = Unicode (common for Identity-H CMaps)
            map.insert(cid, cid);
        }
    }
    map
}

/// Generate a ToUnicode CMap for CID fonts (2-byte codespace).
fn generate_cid_tounicode_cmap(map: &HashMap<u16, u16>, font_name: &str) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = Vec::new();

    lines.push(b"/CIDInit /ProcSet findresource begin".to_vec());
    lines.push(b"12 dict begin".to_vec());
    lines.push(b"begincmap".to_vec());
    lines.push(b"/CIDSystemInfo <<".to_vec());
    lines.push(b"  /Registry (Adobe)".to_vec());
    lines.push(b"  /Ordering (UCS)".to_vec());
    lines.push(b"  /Supplement 0".to_vec());
    lines.push(b">> def".to_vec());
    lines.push(format!("/CMapName /{}-UCS def", font_name).into_bytes());
    lines.push(b"/CMapType 2 def".to_vec());
    lines.push(b"1 begincodespacerange".to_vec());
    lines.push(b"<0000> <FFFF>".to_vec());
    lines.push(b"endcodespacerange".to_vec());

    let mut sorted: Vec<_> = map.iter().collect();
    sorted.sort_by_key(|&(&code, _)| code);

    for chunk in sorted.chunks(100) {
        lines.push(format!("{} beginbfchar", chunk.len()).into_bytes());
        for &(&cid, &unicode) in chunk {
            lines.push(format!("<{:04X}> <{:04X}>", cid, unicode).into_bytes());
        }
        lines.push(b"endbfchar".to_vec());
    }

    lines.push(b"endcmap".to_vec());
    lines.push(b"CMapName currentdict /CMap defineresource pop".to_vec());
    lines.push(b"end".to_vec());
    lines.push(b"end".to_vec());

    lines.join(&b'\n')
}

/// Get font bounding box from TrueType head table, scaled to 1000-unit space.
fn get_truetype_bbox(font_data: &[u8], scale: f64) -> [f64; 4] {
    if let Some((head_off, _)) = truetype::find_table(font_data, b"head")
        && head_off + 44 <= font_data.len()
    {
        let x_min = truetype::read_i16(font_data, head_off + 36) as f64 * scale;
        let y_min = truetype::read_i16(font_data, head_off + 38) as f64 * scale;
        let x_max = truetype::read_i16(font_data, head_off + 40) as f64 * scale;
        let y_max = truetype::read_i16(font_data, head_off + 42) as f64 * scale;
        return [x_min, y_min, x_max, y_max];
    }
    [0.0, -200.0, 1000.0, 800.0]
}

/// Get ascent and descent from TrueType hhea or OS/2 table, scaled to 1000-unit space.
fn get_truetype_ascent_descent(font_data: &[u8], scale: f64) -> (f64, f64) {
    // Try hhea table first
    if let Some((hhea_off, _)) = truetype::find_table(font_data, b"hhea")
        && hhea_off + 8 <= font_data.len()
    {
        let ascent = truetype::read_i16(font_data, hhea_off + 4) as f64 * scale;
        let descent = truetype::read_i16(font_data, hhea_off + 6) as f64 * scale;
        return (ascent, descent);
    }
    (800.0, -200.0)
}

/// The `cmap` of a symbolic TrueType font that draws each code with the
/// glyph index `gids` gives it.
///
/// Two subtables say the same, as Ghostscript writes them, for readers that
/// look for either (ISO 32000-1 9.6.6.4): Macintosh Roman (1, 0), keyed by the
/// code, and Microsoft Symbol (3, 0), keyed by 0xF000 plus the code.
fn symbolic_cmap(gids: &HashMap<u16, u16>) -> Vec<u8> {
    let first = gids.keys().copied().min().unwrap_or(0);
    let last = gids.keys().copied().max().unwrap_or(0);
    let glyphs = (first..=last).map(|code| gids.get(&code).copied().unwrap_or(0));
    let count = last - first + 1;

    // Format 6: a trimmed table, from `first`.
    let roman_length = 10 + 2 * count;
    let mut words: Vec<u16> = vec![0, 2]; // version, subtables
    words.extend([1, 0, 0, 20]); // (1, 0), and the 32-bit offset of its subtable
    words.extend([3, 0, 0, 20 + roman_length]); // (3, 0)
    words.extend([6, roman_length, 0, first, count]);
    words.extend(glyphs.clone());

    // Format 4: one segment of codes, and the one that ends the table.
    words.extend([4, 32 + 2 * count, 0]);
    words.extend([4, 4, 1, 0]); // 2 × segments, and what a binary search needs
    words.extend([0xF000 + last, 0xFFFF, 0]); // end codes, padding
    words.extend([0xF000 + first, 0xFFFF]); // start codes
    words.extend([0, 1]); // deltas
    words.extend([4, 0]); // bytes from each of these to the segment's glyphs
    words.extend(glyphs);
    words.into_iter().flat_map(u16::to_be_bytes).collect()
}

/// Build a simple TrueType font resource for a Type 42 font.
///
/// A Type 42 font picks its glyphs by name through CharStrings, whose names
/// need not mean anything to a PDF reader. PostScript never reads a `cmap`
/// table, so its sfnts often have none, or one that says something else. So
/// the font is written as a symbolic one, without an `Encoding`, whose codes
/// lead straight to their glyphs through a `cmap` of our own.
fn build_type42_font(writer: &mut PdfWriter, usage: &FontUsage, fonts: &FontData) -> Option<u32> {
    let font = usage.root.as_deref()?;
    let font_name_str = String::from_utf8_lossy(&usage.font_name);

    // The glyphs are in GlyphDirectory if the font has one, else in sfnts.
    let font_data = concatenate_sfnts(fonts, font)?;
    let directories: Vec<&FrozenDict> = usage
        .program_fonts
        .iter()
        .filter_map(|instance| dict_of(fonts, instance, b"GlyphDirectory"))
        .map(|directory| &**directory)
        .collect();
    let font_data = reconstruct_truetype(&font_data, &directories).unwrap_or(font_data);
    let scale = 1000.0 / truetype::get_units_per_em(&font_data) as f64;

    let codes = || usage.used_codes.iter().copied().filter(|&code| code <= 255);
    let first_char = codes().min().unwrap_or(0);
    let last_char = codes().max().unwrap_or(0);

    // Widths for every code in FirstChar..LastChar, not just the used ones.
    let widths = type42_widths(
        &font_data,
        &type42_gids(fonts, usage, first_char..=last_char),
    );
    let widths_array: Vec<PdfObj> = (first_char..=last_char)
        .map(|code| PdfObj::Int(*widths.get(&code).unwrap_or(&0) as i64))
        .collect();

    // Build ToUnicode CMap
    let encodings: Vec<Option<&[Frozen]>> = encodings_of(fonts, usage);
    let tounicode_map = build_tounicode_map_multi(fonts, &encodings, &usage.used_codes);
    let tounicode_ref = if !tounicode_map.is_empty() {
        let cmap_data = generate_tounicode_cmap(&tounicode_map, &font_name_str);
        Some(writer.add_stream(Vec::new(), &cmap_data, true))
    } else {
        None
    };

    // Keep the glyphs the text uses, and lead its codes to them.
    let gids = type42_gids(fonts, usage, codes());
    let used_gids = compute_used_gids(&font_data, &gids.values().copied().collect());
    let font_data = subset_truetype(&font_data, &used_gids).unwrap_or(font_data);
    let font_data = with_tables(&font_data, vec![(b"cmap", symbolic_cmap(&gids))]);

    // Embed TrueType binary as FontFile2
    let font_file_entries = vec![(b"Length1".to_vec(), PdfObj::Int(font_data.len() as i64))];
    let font_file2_ref = writer.add_stream(font_file_entries, &font_data, true);

    // Font metrics
    let bbox = get_truetype_bbox(&font_data, scale);
    let (ascent, descent) = get_truetype_ascent_descent(&font_data, scale);

    // Build FontDescriptor with FontFile2
    let descriptor_ref = {
        let entries = vec![
            (b"Type".to_vec(), PdfObj::name("FontDescriptor")),
            (b"FontName".to_vec(), PdfObj::Name(usage.font_name.clone())),
            (b"Flags".to_vec(), PdfObj::Int(0x0004)), // Symbolic
            (
                b"FontBBox".to_vec(),
                PdfObj::Array(bbox.iter().map(|&v| PdfObj::Real(v)).collect()),
            ),
            (b"Ascent".to_vec(), PdfObj::Real(ascent)),
            (b"Descent".to_vec(), PdfObj::Real(descent)),
            (b"StemV".to_vec(), PdfObj::Int(80)),
            (b"ItalicAngle".to_vec(), PdfObj::Int(0)),
            (b"CapHeight".to_vec(), PdfObj::Int(700)),
            (b"FontFile2".to_vec(), PdfObj::Ref(font_file2_ref)),
        ];
        writer.add_object(&PdfObj::Dict(entries))
    };

    // Build Font dict with TrueType subtype
    let mut font_entries: Vec<(Vec<u8>, PdfObj)> = vec![
        (b"Type".to_vec(), PdfObj::name("Font")),
        (b"Subtype".to_vec(), PdfObj::name("TrueType")),
        (b"BaseFont".to_vec(), PdfObj::Name(usage.font_name.clone())),
        (b"FirstChar".to_vec(), PdfObj::Int(first_char as i64)),
        (b"LastChar".to_vec(), PdfObj::Int(last_char as i64)),
        (b"Widths".to_vec(), PdfObj::Array(widths_array)),
        (b"FontDescriptor".to_vec(), PdfObj::Ref(descriptor_ref)),
    ];

    if let Some(tu_ref) = tounicode_ref {
        font_entries.push((b"ToUnicode".to_vec(), PdfObj::Ref(tu_ref)));
    }

    Some(writer.add_object(&PdfObj::Dict(font_entries)))
}

/// The widths of the codes (or CIDs) a resource's text uses, in
/// thousandths of text space — the widths `TJ` kerns are computed from.
///
/// They come from the functions that write the font's `/Widths` (or a
/// CIDFont's `/W`), dispatched as [`build_font_resource`] dispatches: a
/// viewer advances by those widths, and a kern computed from any other
/// would move the text after it. Call it once every page's text is
/// tracked, so that the resource is the one that will be embedded.
///
/// For a CIDFont, also the `FontMatrix` it is embedded with, which is not
/// always the one an instance of it has ([`FontUsage::placements`]).
pub fn glyph_widths(usage: &FontUsage, fonts: &FontData) -> (HashMap<u16, i32>, Option<Matrix>) {
    let Some(font) = usage.root.as_ref() else {
        return (HashMap::new(), None);
    };
    let codes = usage.used_codes.iter().copied();
    let widths = match usage.font_type {
        1 => type1_widths(&Type1Glyphs::new(usage, fonts), usage, fonts, codes),
        2 => type2_widths(fonts, font, usage, codes),
        0 | 42 => match get_cidfont_descendant(fonts, font) {
            Some(cidfont) => {
                if concatenate_sfnts(fonts, cidfont).is_none()
                    && crate::cid_type0::handles(fonts, cidfont)
                {
                    return match crate::cid_type0::measure(usage, fonts, cidfont) {
                        Some((widths, matrix)) => (widths, Some(matrix)),
                        None => (HashMap::new(), None),
                    };
                }
                let Some(tt) = CidTrueType::new(fonts, cidfont, &usage.used_codes) else {
                    return (HashMap::new(), None);
                };
                let widths = truetype_cid_widths(
                    fonts,
                    cidfont,
                    &tt.font_data,
                    &usage.used_codes,
                    &tt.cid_to_gid,
                );
                return (widths, Some(TRUETYPE_GLYPH_TO_TEXT));
            }
            None => concatenate_sfnts(fonts, font)
                .map(|data| type42_widths(&data, &type42_gids(fonts, usage, codes)))
                .unwrap_or_default(),
        },
        _ => HashMap::new(),
    };
    (widths, None)
}

/// The widths of a Type 2 (CFF) resource's `codes`, each of the glyph it
/// [shows](shown), by its Type 2 charstring. A code no text uses has none
/// unless it names a glyph.
fn type2_widths(
    fonts: &FontData,
    font: &FrozenDict,
    usage: &FontUsage,
    codes: impl IntoIterator<Item = u16>,
) -> HashMap<u16, i32> {
    let charstrings = dict_of(fonts, font, b"CharStrings");
    let private = dict_of(fonts, font, b"Private");

    let mut default_width_x = 0.0;
    let mut nominal_width_x = 0.0;
    if let Some(pe) = private {
        if let Some(v) = fonts.get(pe, b"defaultWidthX").and_then(Frozen::as_f64) {
            default_width_x = v;
        }
        if let Some(v) = fonts.get(pe, b"nominalWidthX").and_then(Frozen::as_f64) {
            nominal_width_x = v;
        }
    }

    let local_subrs: Vec<Vec<u8>> = private
        .and_then(|pe| fonts.get(pe, b"Subrs"))
        .and_then(Frozen::as_array)
        .map(strings)
        .unwrap_or_default();

    let global_subrs: Vec<Vec<u8>> = fonts
        .get(font, b"_cff_global_subrs")
        .and_then(Frozen::as_array)
        .map(strings)
        .unwrap_or_default();

    let Some(charstrings) = charstrings else {
        return HashMap::new();
    };
    let width = |name| {
        type2_charstring::execute_type2_charstring(
            charstring(charstrings, name)?,
            &local_subrs,
            &global_subrs,
            default_width_x,
            nominal_width_x,
            false,
        )
        .ok()
        .map(|glyph| glyph.width_x as i32)
    };
    let has = |name| charstring(charstrings, name).is_some();
    code_widths(fonts, &encodings_of(fonts, usage), usage, codes, has, width)
}

#[cfg(test)]
mod subr_scan_tests {
    use super::*;

    /// Subr 0 of `subrs_calling_themselves`: `0 callsubr`, `times` times,
    /// then `return`. Type 1 encodes 0 as the byte 139.
    fn calling_itself(times: usize) -> Vec<Vec<u8>> {
        let mut subr = [139u8, 10].repeat(times);
        subr.push(11);
        vec![subr]
    }

    /// Before the width scan had a depth limit, a Subr that calls itself
    /// recursed until the stack was gone, which aborts the process.
    #[test]
    fn a_width_scan_through_a_subr_calling_itself_ends() {
        let glyph = [139u8, 10, 139, 139, 13, 14]; // 0 callsubr, 0 0 hsbw, endchar
        assert_eq!(
            extract_charstring_width(&glyph, &calling_itself(1)),
            Some(0.0)
        );
    }

    /// A Subr that calls itself twenty times, ten deep, is 20^10 calls:
    /// the width scan gives up, rather than running them.
    #[test]
    fn a_width_scan_through_a_subr_fan_out_is_bounded() {
        let glyph = [139u8, 10, 139, 139, 13, 14];
        let start = std::time::Instant::now();
        let _ = extract_charstring_width(&glyph, &calling_itself(20));
        assert!(start.elapsed().as_secs() < 5, "took {:?}", start.elapsed());
    }

    /// The scan for the Subrs a subset keeps gives up on the same glyph,
    /// and then keeps every Subr, since it cannot know which are needed.
    #[test]
    fn a_subr_scan_through_a_fan_out_keeps_every_subr() {
        let mut subrs = calling_itself(20);
        subrs.push(vec![11]);
        let glyph = vec![139u8, 139, 13, 139, 10, 14];
        let start = std::time::Instant::now();
        let used = compute_used_subrs(&[glyph], &subrs);
        assert!(start.elapsed().as_secs() < 5, "took {:?}", start.elapsed());
        assert_eq!(used, HashSet::from([0, 1]));
    }

    /// An ordinary glyph's scan still finds only the Subrs it calls.
    #[test]
    fn a_subr_scan_finds_the_subrs_called() {
        let subrs = vec![vec![11u8], vec![139 + 2, 10, 11], vec![11]];
        let glyph = vec![139u8, 139, 13, 139 + 1, 10, 14]; // 1 callsubr
        assert_eq!(compute_used_subrs(&[glyph], &subrs), HashSet::from([1, 2]));
    }
}

#[cfg(test)]
mod symbolic_cmap_tests {
    use super::*;

    /// The codes `cmap` maps, read through its subtable number `keep` alone.
    fn read(cmap: &[u8], keep: usize) -> HashMap<u32, u16> {
        let mut cmap = cmap.to_vec();
        // A platform no reader knows hides the other subtable.
        let other = 4 + 8 * (1 - keep);
        cmap[other..other + 2].copy_from_slice(&9u16.to_be_bytes());
        let font = assemble_truetype(&[(b"cmap", cmap)]);
        let (map, unicode) = truetype::parse_cmap_with_info(&font);
        assert!(!unicode);
        map
    }

    /// Both subtables lead each code to its glyph, one by the code and one
    /// by 0xF000 plus the code, and leave out the codes between.
    #[test]
    fn both_subtables_map_every_code() {
        for codes in [
            vec![(65u16, 300u16), (66, 2), (70, 65535)],
            vec![(0, 1), (255, 2)],
            vec![(7, 9)],
        ] {
            let cmap = symbolic_cmap(&codes.iter().copied().collect());
            let expect = |base: u32| -> HashMap<u32, u16> {
                codes
                    .iter()
                    .map(|&(c, g)| (base + u32::from(c), g))
                    .collect()
            };
            assert_eq!(read(&cmap, 0), expect(0));
            assert_eq!(read(&cmap, 1), expect(0xF000));
        }
    }
}
