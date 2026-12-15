// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Type 1 charstring interpreter.
//!
//! Decrypts and executes Type 1 charstring opcodes to produce path segments
//! and glyph width information.

use crate::encoding::STANDARD_ENCODING;
use crate::geometry::{PathSegment, PsPath};

/// The most charstring bytes one glyph may run, each subroutine counted
/// every time it is called, in a Type 1 or a Type 2 charstring.
///
/// Subroutine calls nest at most ten deep, but that alone does not bound
/// the work: a chain of subroutines each calling the next several times
/// runs the last that many to the ninth power times, and a font of a few
/// hundred bytes can keep a glyph running for hours. A glyph that runs
/// past this is an error, as a call nested too deep is.
///
/// A Type 2 charstring is at most 65,535 bytes (Adobe TN#5177, Appendix
/// B), and subroutines only share pieces of glyphs that were each within
/// that, so a real glyph runs about that much at most. This is sixteen
/// times as much. The most any glyph ran in the PDF and PostScript test
/// corpora, about 2,200 files, was 29,750 bytes.
pub const MAX_CHARSTRING_BYTES: usize = 1 << 20;

/// Result of executing a charstring: the glyph path and advance width.
pub struct CharstringResult {
    pub path: PsPath,
    pub width_x: f64,
    pub width_y: f64,
    pub lsb_x: f64,
    pub lsb_y: f64,
    /// Deprecated seac (Standard Encoding Accented Character) from endchar with 4 args.
    /// Contains (adx, ady, bchar, achar) — Standard Encoding codes for base and accent.
    pub seac: Option<(f64, f64, u8, u8)>,
}

/// Decrypt a charstring using the Type 1 charstring cipher (R=4330).
/// Skips the first `len_iv` random bytes.
pub fn decrypt_charstring(data: &[u8], len_iv: usize) -> Vec<u8> {
    // len_iv == usize::MAX is a sentinel for /lenIV -1 (no encryption).
    // Return raw bytes without decryption or prefix stripping.
    if len_iv == usize::MAX {
        return data.to_vec();
    }
    let c1: u32 = 52845;
    let c2: u32 = 22719;
    let mut r: u32 = 4330;
    let mut result = Vec::with_capacity(data.len().saturating_sub(len_iv));
    for (i, &cipher) in data.iter().enumerate() {
        let plain = (cipher as u32 ^ (r >> 8)) as u8;
        if i >= len_iv {
            result.push(plain);
        }
        r = ((cipher as u32 + r) * c1 + c2) & 0xFFFF;
    }
    result
}

/// Charstring lookup function for seac composite character support.
/// Maps glyph name (bytes) to encrypted charstring bytes.
pub type CharstringLookup<'a> = dyn Fn(&str) -> Option<Vec<u8>> + 'a;

/// Execute a Type 1 charstring and produce path segments + width.
///
/// If `width_only` is true, path operations are skipped — only width is extracted.
/// If `cs_lookup` is provided, seac (composite characters) can look up component charstrings.
///
/// A malformed glyph is drawn as Ghostscript draws it. An operator with too
/// few operands is ignored. A call to a subroutine the font does not have
/// leaves the glyph with no outline but the width it set. A charstring
/// that ends without `endchar`, or a number cut short, ends the glyph
/// there. The error is kept for a glyph that runs past
/// [`MAX_CHARSTRING_BYTES`] or nests subroutines too deeply, as this and
/// the other `execute_charstring` functions do.
pub fn execute_charstring(
    charstring: &[u8],
    subrs: &[Vec<u8>],
    len_iv: usize,
    width_only: bool,
) -> Result<CharstringResult, String> {
    execute_charstring_ex(charstring, subrs, len_iv, width_only, None)
}

/// Execute a Type 1 charstring with optional charstring lookup for seac support.
pub fn execute_charstring_ex(
    charstring: &[u8],
    subrs: &[Vec<u8>],
    len_iv: usize,
    width_only: bool,
    cs_lookup: Option<&CharstringLookup<'_>>,
) -> Result<CharstringResult, String> {
    execute_charstring_mm(charstring, subrs, len_iv, width_only, cs_lookup, None)
}

/// Execute a Type 1 charstring with Multiple Master weight vector support.
pub fn execute_charstring_mm(
    charstring: &[u8],
    subrs: &[Vec<u8>],
    len_iv: usize,
    width_only: bool,
    cs_lookup: Option<&CharstringLookup<'_>>,
    weight_vector: Option<&[f64]>,
) -> Result<CharstringResult, String> {
    let decrypted = decrypt_charstring(charstring, len_iv);
    let mut interp = CharstringInterp::new(subrs, len_iv, width_only, cs_lookup);
    interp.weight_vector = weight_vector.map(|wv| wv.to_vec());
    interp.execute(&decrypted)?;
    Ok(interp.into_result())
}

/// Execute a charstring for seac (accent composition), applying an offset.
pub fn execute_charstring_with_offset(
    charstring: &[u8],
    subrs: &[Vec<u8>],
    len_iv: usize,
    offset_x: f64,
    offset_y: f64,
) -> Result<CharstringResult, String> {
    execute_charstring_with_offset_mm(charstring, subrs, len_iv, offset_x, offset_y, None)
}

/// Execute a charstring for seac with MM weight vector support.
pub fn execute_charstring_with_offset_mm(
    charstring: &[u8],
    subrs: &[Vec<u8>],
    len_iv: usize,
    offset_x: f64,
    offset_y: f64,
    weight_vector: Option<&[f64]>,
) -> Result<CharstringResult, String> {
    let decrypted = decrypt_charstring(charstring, len_iv);
    let mut interp = CharstringInterp::new(subrs, len_iv, false, None);
    interp.x = offset_x;
    interp.y = offset_y;
    interp.weight_vector = weight_vector.map(|wv| wv.to_vec());
    interp.execute(&decrypted)?;
    Ok(interp.into_result())
}

/// Internal charstring interpreter state.
struct CharstringInterp<'a> {
    stack: Vec<f64>,
    path: PsPath,
    x: f64,
    y: f64,
    width_x: f64,
    width_y: f64,
    lsb_x: f64,
    lsb_y: f64,
    subrs: &'a [Vec<u8>],
    len_iv: usize,
    width_only: bool,
    done: bool,
    // Flex support (OtherSubrs 0-3)
    flex_active: bool,
    flex_points: Vec<(f64, f64)>,
    // OtherSubrs return stack (for pop operator)
    ps_stack: Vec<f64>,
    // Charstring lookup for seac composite character support
    cs_lookup: Option<&'a CharstringLookup<'a>>,
    // Multiple Master weight vector for blend OtherSubrs (14-17)
    weight_vector: Option<Vec<f64>>,
    // seac accent offset: when executing the accent component of a seac,
    // hsbw/sbw adds this offset to the sidebearing instead of resetting
    // the current point to zero.
    seac_accent_offset: Option<(f64, f64)>,
    /// Bytes of charstring run so far, each subroutine counted every time
    /// it is called: see [`MAX_CHARSTRING_BYTES`].
    bytes_run: usize,
    /// The glyph called a subroutine the font does not have: it is drawn
    /// with no outline ([`Self::fail`]).
    failed: bool,
}

impl<'a> CharstringInterp<'a> {
    fn new(
        subrs: &'a [Vec<u8>],
        len_iv: usize,
        width_only: bool,
        cs_lookup: Option<&'a CharstringLookup<'a>>,
    ) -> Self {
        Self {
            stack: Vec::with_capacity(48),
            path: PsPath::new(),
            x: 0.0,
            y: 0.0,
            width_x: 0.0,
            width_y: 0.0,
            lsb_x: 0.0,
            lsb_y: 0.0,
            subrs,
            len_iv,
            width_only,
            done: false,
            flex_active: false,
            flex_points: Vec::new(),
            ps_stack: Vec::new(),
            cs_lookup,
            weight_vector: None,
            seac_accent_offset: None,
            bytes_run: 0,
            failed: false,
        }
    }

    /// An operator found fewer operands than it takes. It is ignored and
    /// the operands there are dropped, and the glyph goes on: Ghostscript
    /// draws such a glyph, and the Type 2 interpreter
    /// ([`crate::type2_charstring`]) does the same.
    fn too_few_operands(&mut self) {
        self.stack.clear();
    }

    /// End the glyph, which is then drawn with no outline but keeps the
    /// width it has set, as Ghostscript draws a glyph whose charstring
    /// calls a subroutine the font does not have.
    fn fail(&mut self) {
        self.failed = true;
        self.done = true;
    }

    /// What the glyph built: its outline, or none when it failed.
    fn into_result(self) -> CharstringResult {
        CharstringResult {
            path: if self.failed {
                PsPath::new()
            } else {
                self.path
            },
            width_x: self.width_x,
            width_y: self.width_y,
            lsb_x: self.lsb_x,
            lsb_y: self.lsb_y,
            seac: None,
        }
    }

    /// Start a subpath at the current point when a drawing operator has none
    /// to continue: at the start of the glyph, or after `closepath`.
    ///
    /// Type 1 does not require an `rmoveto` there. `hsbw` sets the current
    /// point to the side bearing, and `closepath` — "unlike the closepath
    /// command in the PostScript language" (Adobe Type 1 Font Format §6.4)
    /// — leaves the current point where it was. A path whose first segment
    /// is a line or curve has no start, and the renderer drew it from the
    /// device origin: charstrings converted from CFF by pdftops rely on it.
    fn open_subpath(&mut self) {
        if self.width_only || self.flex_active {
            return;
        }
        if matches!(
            self.path.segments.last(),
            None | Some(PathSegment::ClosePath)
        ) {
            self.path.segments.push(PathSegment::MoveTo(self.x, self.y));
        }
    }

    fn execute(&mut self, data: &[u8]) -> Result<(), String> {
        self.charge(data.len())?;
        self.execute_inner(data, 0)
    }

    /// Count `bytes` of charstring toward [`MAX_CHARSTRING_BYTES`], before
    /// they are decrypted and run. A subroutine is counted whole, as it is
    /// stored, each time it is called: it is decrypted in full however soon
    /// it returns, and however much of it `lenIV` skips.
    fn charge(&mut self, bytes: usize) -> Result<(), String> {
        self.bytes_run = self.bytes_run.saturating_add(bytes);
        if self.bytes_run > MAX_CHARSTRING_BYTES {
            return Err("Charstring runs too long".to_string());
        }
        Ok(())
    }

    fn execute_inner(&mut self, data: &[u8], depth: usize) -> Result<(), String> {
        if depth > 10 {
            return Err("Charstring subroutine depth exceeded".to_string());
        }

        let mut pos = 0;
        while pos < data.len() && !self.done {
            let b = data[pos];
            pos += 1;

            match b {
                // Commands (0–31)
                0 => {} // reserved, ignore
                1 => {
                    // hstem: y dy — ignore (hint), pop 2 args
                    if self.stack.len() >= 2 {
                        self.stack.pop();
                        self.stack.pop();
                    }
                }
                2 => {} // reserved
                3 => {
                    // vstem: x dx — ignore (hint), pop 2 args
                    if self.stack.len() >= 2 {
                        self.stack.pop();
                        self.stack.pop();
                    }
                }
                4 => {
                    // vmoveto: dy
                    if self.stack.is_empty() {
                        self.too_few_operands();
                        continue;
                    }
                    let dy = self.stack.pop().unwrap();
                    self.y += dy;
                    if !self.width_only && !self.flex_active {
                        self.path.segments.push(PathSegment::MoveTo(self.x, self.y));
                    }
                    // During flex, moveto just updates current point — OtherSubrs 2 handles flex_points
                }
                5 => {
                    // rlineto: dx dy
                    if self.stack.len() < 2 {
                        self.too_few_operands();
                        continue;
                    }
                    self.open_subpath();
                    let dy = self.stack.pop().unwrap();
                    let dx = self.stack.pop().unwrap();
                    self.x += dx;
                    self.y += dy;
                    if !self.width_only {
                        self.path.segments.push(PathSegment::LineTo(self.x, self.y));
                    }
                }
                6 => {
                    // hlineto: dx
                    if self.stack.is_empty() {
                        self.too_few_operands();
                        continue;
                    }
                    self.open_subpath();
                    let dx = self.stack.pop().unwrap();
                    self.x += dx;
                    if !self.width_only {
                        self.path.segments.push(PathSegment::LineTo(self.x, self.y));
                    }
                }
                7 => {
                    // vlineto: dy
                    if self.stack.is_empty() {
                        self.too_few_operands();
                        continue;
                    }
                    self.open_subpath();
                    let dy = self.stack.pop().unwrap();
                    self.y += dy;
                    if !self.width_only {
                        self.path.segments.push(PathSegment::LineTo(self.x, self.y));
                    }
                }
                8 => {
                    // rrcurveto: dx1 dy1 dx2 dy2 dx3 dy3
                    if self.stack.len() < 6 {
                        self.too_few_operands();
                        continue;
                    }
                    self.open_subpath();
                    let dy3 = self.stack.pop().unwrap();
                    let dx3 = self.stack.pop().unwrap();
                    let dy2 = self.stack.pop().unwrap();
                    let dx2 = self.stack.pop().unwrap();
                    let dy1 = self.stack.pop().unwrap();
                    let dx1 = self.stack.pop().unwrap();
                    let x1 = self.x + dx1;
                    let y1 = self.y + dy1;
                    let x2 = x1 + dx2;
                    let y2 = y1 + dy2;
                    let x3 = x2 + dx3;
                    let y3 = y2 + dy3;
                    if !self.width_only {
                        self.path.segments.push(PathSegment::CurveTo {
                            x1,
                            y1,
                            x2,
                            y2,
                            x3,
                            y3,
                        });
                    }
                    self.x = x3;
                    self.y = y3;
                }
                9 => {
                    // closepath
                    if !self.width_only {
                        self.path.segments.push(PathSegment::ClosePath);
                    }
                }
                10 => {
                    // callsubr: index
                    if self.stack.is_empty() {
                        self.too_few_operands();
                        continue;
                    }
                    let idx = self.stack.pop().unwrap();
                    if idx < 0.0 || idx as usize >= self.subrs.len() {
                        self.fail();
                        return Ok(());
                    }
                    let idx = idx as usize;
                    self.charge(self.subrs[idx].len())?;
                    let subr_data = decrypt_charstring(&self.subrs[idx], self.len_iv);
                    self.execute_inner(&subr_data, depth + 1)?;
                }
                11 => {
                    // return — return from subroutine
                    return Ok(());
                }
                12 => {
                    // Two-byte escape
                    if pos >= data.len() {
                        break;
                    }
                    let b2 = data[pos];
                    pos += 1;
                    self.execute_escape(b2, depth)?;
                }
                13 => {
                    // hsbw: sbx wx
                    // Sets sidebearing and width. Does NOT emit a MoveTo —
                    // the first real moveto in the glyph body will do that.
                    if self.stack.len() < 2 {
                        self.too_few_operands();
                        continue;
                    }
                    let wx = self.stack.pop().unwrap();
                    let sbx = self.stack.pop().unwrap();
                    self.lsb_x = sbx;
                    self.lsb_y = 0.0;
                    self.width_x = wx;
                    self.width_y = 0.0;
                    if let Some((ox, oy)) = self.seac_accent_offset {
                        // seac accent: offset from accent's sidebearing origin
                        self.x = sbx + ox;
                        self.y = oy;
                    } else {
                        self.x = sbx;
                        self.y = 0.0;
                    }
                }
                14 => {
                    // endchar — signal completion
                    if !self.width_only && !self.path.is_empty() {
                        // Implicit closepath if path is open
                    }
                    self.done = true;
                    return Ok(());
                }
                15..=20 => {} // reserved
                21 => {
                    // rmoveto: dx dy
                    if self.stack.len() < 2 {
                        self.too_few_operands();
                        continue;
                    }
                    let dy = self.stack.pop().unwrap();
                    let dx = self.stack.pop().unwrap();
                    self.x += dx;
                    self.y += dy;
                    if !self.width_only && !self.flex_active {
                        self.path.segments.push(PathSegment::MoveTo(self.x, self.y));
                    }
                    // During flex, moveto just updates current point — OtherSubrs 2 handles flex_points
                }
                22 => {
                    // hmoveto: dx
                    if self.stack.is_empty() {
                        self.too_few_operands();
                        continue;
                    }
                    let dx = self.stack.pop().unwrap();
                    self.x += dx;
                    if !self.width_only && !self.flex_active {
                        self.path.segments.push(PathSegment::MoveTo(self.x, self.y));
                    }
                    // During flex, moveto just updates current point — OtherSubrs 2 handles flex_points
                }
                23..=29 => {} // reserved
                30 => {
                    // vhcurveto: dy1 dx2 dy2 dx3
                    if self.stack.len() < 4 {
                        self.too_few_operands();
                        continue;
                    }
                    self.open_subpath();
                    let dx3 = self.stack.pop().unwrap();
                    let dy2 = self.stack.pop().unwrap();
                    let dx2 = self.stack.pop().unwrap();
                    let dy1 = self.stack.pop().unwrap();
                    let x1 = self.x;
                    let y1 = self.y + dy1;
                    let x2 = x1 + dx2;
                    let y2 = y1 + dy2;
                    let x3 = x2 + dx3;
                    let y3 = y2;
                    if !self.width_only {
                        self.path.segments.push(PathSegment::CurveTo {
                            x1,
                            y1,
                            x2,
                            y2,
                            x3,
                            y3,
                        });
                    }
                    self.x = x3;
                    self.y = y3;
                }
                31 => {
                    // hvcurveto: dx1 dx2 dy2 dy3
                    if self.stack.len() < 4 {
                        self.too_few_operands();
                        continue;
                    }
                    self.open_subpath();
                    let dy3 = self.stack.pop().unwrap();
                    let dy2 = self.stack.pop().unwrap();
                    let dx2 = self.stack.pop().unwrap();
                    let dx1 = self.stack.pop().unwrap();
                    let x1 = self.x + dx1;
                    let y1 = self.y;
                    let x2 = x1 + dx2;
                    let y2 = y1 + dy2;
                    let x3 = x2;
                    let y3 = y2 + dy3;
                    if !self.width_only {
                        self.path.segments.push(PathSegment::CurveTo {
                            x1,
                            y1,
                            x2,
                            y2,
                            x3,
                            y3,
                        });
                    }
                    self.x = x3;
                    self.y = y3;
                }
                // Number encoding
                32..=246 => {
                    // Single-byte integer: value = b - 139
                    self.stack.push(b as f64 - 139.0);
                }
                247..=250 => {
                    // Two-byte positive: ((b - 247) * 256 + next) + 108
                    if pos >= data.len() {
                        break;
                    }
                    let b2 = data[pos];
                    pos += 1;
                    let val = ((b as i32 - 247) * 256 + b2 as i32) + 108;
                    self.stack.push(val as f64);
                }
                251..=254 => {
                    // Two-byte negative: -((b - 251) * 256 + next) - 108
                    if pos >= data.len() {
                        break;
                    }
                    let b2 = data[pos];
                    pos += 1;
                    let val = -((b as i32 - 251) * 256 + b2 as i32) - 108;
                    self.stack.push(val as f64);
                }
                255 => {
                    // Five-byte signed 32-bit integer
                    if pos + 4 > data.len() {
                        break;
                    }
                    let val = i32::from_be_bytes([
                        data[pos],
                        data[pos + 1],
                        data[pos + 2],
                        data[pos + 3],
                    ]);
                    pos += 4;
                    self.stack.push(val as f64);
                }
            }
        }
        Ok(())
    }

    /// Handle a two-byte (escape) operator.
    ///
    /// `depth` is the caller's subroutine nesting level, threaded through so
    /// the `seac` handler can keep counting rather than restarting at zero.
    fn execute_escape(&mut self, b2: u8, depth: usize) -> Result<(), String> {
        match b2 {
            0 => {
                // dotsection — ignore (hint), no args
            }
            1 => {
                // vstem3: x0 dx0 x1 dx1 x2 dx2 — ignore (hint), pop 6 args
                for _ in 0..6.min(self.stack.len()) {
                    self.stack.pop();
                }
            }
            2 => {
                // hstem3: y0 dy0 y1 dy1 y2 dy2 — ignore (hint), pop 6 args
                for _ in 0..6.min(self.stack.len()) {
                    self.stack.pop();
                }
            }
            6 => {
                // seac: asb adx ady bchar achar
                // Builds a composite glyph from base + accent characters
                if self.stack.len() < 5 {
                    self.too_few_operands();
                    return Ok(());
                }
                let achar = self.stack.pop().unwrap() as u8;
                let bchar = self.stack.pop().unwrap() as u8;
                let ady = self.stack.pop().unwrap();
                let adx = self.stack.pop().unwrap();
                let asb = self.stack.pop().unwrap();

                // Look up base and accent glyph names in StandardEncoding
                let bname = STANDARD_ENCODING[bchar as usize];
                let aname = STANDARD_ENCODING[achar as usize];

                // Extract charstring data from lookup before executing (borrow checker)
                let bchar_data = self.cs_lookup.as_ref().and_then(|f| f(bname));
                let achar_data = self.cs_lookup.as_ref().and_then(|f| f(aname));

                if let Some(bchar_data) = bchar_data {
                    let saved_width_x = self.width_x;
                    let saved_width_y = self.width_y;
                    let saved_lsb = (self.lsb_x, self.lsb_y);
                    let saved_x = self.x;
                    let saved_y = self.y;

                    // Execute base character charstring.
                    //
                    // `execute_inner`, not `execute`: the latter restarts the
                    // counter at 0, so the depth guard above never fires and a
                    // seac naming its own glyph recurses until the native stack
                    // is gone — an abort rather than a panic.
                    self.charge(bchar_data.len())?;
                    let decrypted = decrypt_charstring(&bchar_data, self.len_iv);
                    self.x = 0.0;
                    self.y = 0.0;
                    self.done = false;
                    self.execute_inner(&decrypted, depth + 1)?;
                    if self.failed {
                        // No outline, but the composite's own width.
                        self.width_x = saved_width_x;
                        self.width_y = saved_width_y;
                        (self.lsb_x, self.lsb_y) = saved_lsb;
                        return Ok(());
                    }
                    let base_lsb = self.lsb_x;
                    self.done = false;

                    // Execute accent character charstring with offset.
                    // Per the Type 1 spec, the accent's origin (0,0) is placed
                    // at (adx - asb + base_lsb, ady) in the composite's
                    // coordinate system.  hsbw/sbw adds this translation to
                    // the accent's sidebearing so all path elements shift.
                    if let Some(achar_data) = achar_data {
                        self.charge(achar_data.len())?;
                        let decrypted = decrypt_charstring(&achar_data, self.len_iv);
                        self.seac_accent_offset = Some((adx - asb + base_lsb, ady));
                        // Threaded, for the same reason as the base above.
                        self.execute_inner(&decrypted, depth + 1)?;
                        self.seac_accent_offset = None;
                    }

                    // Restore original metrics (from the composite's hsbw/sbw)
                    self.width_x = saved_width_x;
                    self.width_y = saved_width_y;
                    (self.lsb_x, self.lsb_y) = saved_lsb;
                    self.x = saved_x;
                    self.y = saved_y;
                }
                // If no lookup available, seac produces no path (graceful degradation)
            }
            7 => {
                // sbw: sbx sby wx wy
                // Sets sidebearing and width. Does NOT emit a MoveTo —
                // the first real moveto in the glyph body will do that.
                if self.stack.len() < 4 {
                    self.too_few_operands();
                    return Ok(());
                }
                let wy = self.stack.pop().unwrap();
                let wx = self.stack.pop().unwrap();
                let sby = self.stack.pop().unwrap();
                let sbx = self.stack.pop().unwrap();
                self.lsb_x = sbx;
                self.lsb_y = sby;
                self.width_x = wx;
                self.width_y = wy;
                if let Some((ox, oy)) = self.seac_accent_offset {
                    self.x = sbx + ox;
                    self.y = sby + oy;
                } else {
                    self.x = sbx;
                    self.y = sby;
                }
            }
            12 => {
                // div: num1 num2 → num1/num2
                if self.stack.len() < 2 {
                    self.too_few_operands();
                    return Ok(());
                }
                let b = self.stack.pop().unwrap();
                let a = self.stack.pop().unwrap();
                if b == 0.0 {
                    self.stack.push(0.0);
                } else {
                    self.stack.push(a / b);
                }
            }
            16 => {
                // callothersubr: args... n subr#
                if self.stack.len() < 2 {
                    self.too_few_operands();
                    return Ok(());
                }
                let subr_num = self.stack.pop().unwrap() as i32;
                let n_args = self.stack.pop().unwrap() as usize;

                if self.stack.len() < n_args {
                    self.too_few_operands();
                    return Ok(());
                }

                // Pop arguments from charstring stack
                let mut args: Vec<f64> = Vec::with_capacity(n_args);
                for _ in 0..n_args {
                    args.push(self.stack.pop().unwrap());
                }
                args.reverse(); // Args were popped in reverse order

                match subr_num {
                    0 => {
                        // EndFlex: construct two bezier curves from flex points
                        // args[0] = flex_depth (unused — we always draw curves)
                        if self.flex_points.len() >= 7 {
                            let _p0 = self.flex_points[0]; // reference point
                            let p1 = self.flex_points[1];
                            let p2 = self.flex_points[2];
                            let p3 = self.flex_points[3];
                            let p4 = self.flex_points[4];
                            let p5 = self.flex_points[5];
                            let p6 = self.flex_points[6];

                            if !self.width_only {
                                // First curve: from current (should be p0) to p3
                                self.path.segments.push(PathSegment::CurveTo {
                                    x1: p1.0,
                                    y1: p1.1,
                                    x2: p2.0,
                                    y2: p2.1,
                                    x3: p3.0,
                                    y3: p3.1,
                                });
                                // Second curve: from p3 to p6
                                self.path.segments.push(PathSegment::CurveTo {
                                    x1: p4.0,
                                    y1: p4.1,
                                    x2: p5.0,
                                    y2: p5.1,
                                    x3: p6.0,
                                    y3: p6.1,
                                });
                            }
                            self.x = p6.0;
                            self.y = p6.1;
                        }

                        self.flex_active = false;
                        self.flex_points.clear();

                        // Push y then x onto ps_stack so pop+pop+setcurrentpoint
                        // gets the correct order (x on top, popped first into
                        // charstring stack, then y).
                        self.ps_stack.push(self.y);
                        self.ps_stack.push(self.x);
                    }
                    1 => {
                        // StartFlex: begin accumulating flex points
                        // Do NOT pre-push current point — OtherSubrs 2 (AddFlex)
                        // handles all point accumulation.
                        self.flex_active = true;
                        self.flex_points.clear();
                    }
                    2 => {
                        // AddFlex: add current point to flex list
                        self.flex_points.push((self.x, self.y));
                        // Push y then x onto ps_stack for the subsequent pop+pop
                        // in the standard flex subroutine.
                        self.ps_stack.push(self.y);
                        self.ps_stack.push(self.x);
                    }
                    3 => {
                        // Hint replacement — push 3 onto ps_stack for pop
                        self.ps_stack.push(3.0);
                    }
                    14..=18 => {
                        // Multiple Master blend OtherSubrs:
                        // OtherSubr 14 = blend 1 value, 15 = 2, 16 = 3, 17 = 4, 18 = 6
                        let num_results = match subr_num {
                            14 => 1,
                            15 => 2,
                            16 => 3,
                            17 => 4,
                            18 => 6,
                            _ => unreachable!(),
                        };
                        if let Some(ref wv) = self.weight_vector {
                            let nm = wv.len(); // number of masters
                            let nd = nm - 1; // number of deltas per result
                            // Layout after pop+reverse:
                            //   [base0, base1, ..., baseN-1,
                            //    d0_w1, d0_w2, ..., d0_wN-1,
                            //    d1_w1, d1_w2, ..., d1_wN-1, ...]
                            // result[r] = base[r] + w[1]*d[r][0] + w[2]*d[r][1] + ... + w[nm-1]*d[r][nd-1]
                            //
                            // Push results in REVERSE order so pop retrieves result0
                            // first (matching the PS OtherSubr code's stack layout).
                            let mut results = Vec::with_capacity(num_results);
                            for r in 0..num_results {
                                let base_val = if r < args.len() { args[r] } else { 0.0 };
                                let mut blended = base_val;
                                for j in 0..nd {
                                    let delta_idx = num_results + r * nd + j;
                                    let weight_idx = j + 1;
                                    if delta_idx < args.len() && weight_idx < wv.len() {
                                        blended += wv[weight_idx] * args[delta_idx];
                                    }
                                }
                                results.push(blended);
                            }
                            for r in results.into_iter().rev() {
                                self.ps_stack.push(r);
                            }
                        } else {
                            // No weight vector — use base values only
                            for r in 0..num_results {
                                self.ps_stack
                                    .push(if r < args.len() { args[r] } else { 0.0 });
                            }
                        }
                    }
                    _ => {
                        // Unknown OtherSubr — push args onto ps_stack
                        for &a in &args {
                            self.ps_stack.push(a);
                        }
                    }
                }
            }
            17 => {
                // pop: move value from OtherSubrs stack to charstring stack
                if let Some(val) = self.ps_stack.pop() {
                    self.stack.push(val);
                } else {
                    self.stack.push(0.0);
                }
            }
            33 => {
                // setcurrentpoint: x y
                if self.stack.len() < 2 {
                    self.too_few_operands();
                    return Ok(());
                }
                let y = self.stack.pop().unwrap();
                let x = self.stack.pop().unwrap();
                self.x = x;
                self.y = y;
            }
            _ => {
                // Unknown escape — ignore
            }
        }
        Ok(())
    }
}

// Fix: p0 is used in the flex code above but the compiler may not see it.
// The flex code references p0 via flex_points[0] directly.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decrypt_charstring_basic() {
        // Encrypt some data with R=4330, then decrypt and verify
        let plain = b"\x8b\x0e"; // push 0 (0x8b = 139-139=0), endchar (0x0e = 14)
        let c1: u32 = 52845;
        let c2: u32 = 22719;
        let mut r: u32 = 4330;

        // Prepend 4 random bytes (zeros)
        let mut to_encrypt = vec![0u8; 4];
        to_encrypt.extend_from_slice(plain);

        let mut encrypted = Vec::new();
        for &p in &to_encrypt {
            let c = (p as u32 ^ (r >> 8)) as u8;
            encrypted.push(c);
            r = ((c as u32 + r) * c1 + c2) & 0xFFFF;
        }

        let decrypted = decrypt_charstring(&encrypted, 4);
        assert_eq!(decrypted, plain);
    }

    #[test]
    fn test_number_encoding_single_byte() {
        // Test that single-byte numbers are decoded correctly
        // byte 139 = 0, byte 140 = 1, byte 246 = 107, byte 32 = -107
        // Use hsbw to consume 2 values, then endchar
        let code = vec![
            139, // push 0 (sbx)
            140, // push 1 (wx)
            13,  // hsbw
            14,  // endchar
        ];
        let mut interp = CharstringInterp::new(&[], 4, true, None);
        interp.execute_inner(&code, 0).unwrap();
        assert!((interp.width_x - 1.0).abs() < 0.01);
    }

    #[test]
    fn test_hsbw_sets_width() {
        // hsbw: sbx=0 wx=600
        // For 600: value = ((b-247)*256 + b2) + 108
        // 600 - 108 = 492; 492 / 256 = 1 rem 236 → b=248, b2=236
        let data = vec![
            139, // push 0 (sbx)
            248, 236, // push 600 (wx)
            13,  // hsbw
            14,  // endchar
        ];
        let mut interp = CharstringInterp::new(&[], 4, true, None);
        interp.execute_inner(&data, 0).unwrap();
        assert!((interp.width_x - 600.0).abs() < 0.01);
        assert!((interp.lsb_x - 0.0).abs() < 0.01);
    }

    /// A line with no `rmoveto` before it starts from the current point:
    /// the side bearing after `hsbw`, and after `closepath` the point
    /// `closepath` left (Type 1 `closepath` does not move it). Without the
    /// implicit moveto the renderer drew these paths from the device origin.
    #[test]
    fn drawing_without_rmoveto_starts_a_subpath_at_the_current_point() {
        let data = vec![
            139 + 20, // push 20 (sbx)
            248,
            236, // push 600 (wx)
            13,  // hsbw: current point (20, 0)
            139 + 50,
            139,
            5, // rlineto (50, 0) → (70, 0)
            139,
            139 + 50,
            5, // rlineto (0, 50) → (70, 50)
            9, // closepath: current point stays (70, 50)
            139 + 10,
            139,
            5,  // rlineto (10, 0) → (80, 50)
            14, // endchar
        ];
        let mut interp = CharstringInterp::new(&[], 4, false, None);
        interp.execute_inner(&data, 0).unwrap();
        let segs = &interp.path.segments;
        assert!(
            matches!(segs[0], PathSegment::MoveTo(x, y) if x == 20.0 && y == 0.0),
            "{segs:?}"
        );
        assert!(matches!(segs[1], PathSegment::LineTo(x, y) if x == 70.0 && y == 0.0));
        assert!(matches!(segs[2], PathSegment::LineTo(x, y) if x == 70.0 && y == 50.0));
        assert!(matches!(segs[3], PathSegment::ClosePath));
        assert!(
            matches!(segs[4], PathSegment::MoveTo(x, y) if x == 70.0 && y == 50.0),
            "{segs:?}"
        );
        assert!(matches!(segs[5], PathSegment::LineTo(x, y) if x == 80.0 && y == 50.0));
    }

    #[test]
    fn test_rmoveto_rlineto() {
        let data = vec![
            139, // push 0 (sbx)
            248,
            236, // push 600 (wx)
            13,  // hsbw
            // rmoveto: dx=100, dy=200
            139 + 100, // push 100
            139 + 107, // push 107 (max single byte)
            21,        // rmoveto
            // rlineto: dx=50, dy=50
            139 + 50, // push 50
            139 + 50, // push 50
            5,        // rlineto
            9,        // closepath
            14,       // endchar
        ];
        let mut interp = CharstringInterp::new(&[], 4, false, None);
        interp.execute_inner(&data, 0).unwrap();

        // hsbw(0, 600): sets x=0, y=0 but does NOT emit MoveTo
        // rmoveto(100, 107): x=100, y=107, emits MoveTo(100,107)
        // rlineto(50, 50): x=150, y=157, emits LineTo(150,157)
        // closepath
        assert_eq!(interp.path.segments.len(), 3); // moveto(rmoveto), lineto, closepath
        match &interp.path.segments[1] {
            PathSegment::LineTo(x, y) => {
                assert!((x - 150.0).abs() < 0.01);
                assert!((y - 157.0).abs() < 0.01);
            }
            _ => panic!("Expected LineTo"),
        }
    }

    #[test]
    fn test_execute_real_charstring() {
        // Load a real font and execute the 'space' charstring
        let Some(font_dir) = crate::test_support::font_dir() else {
            return;
        };
        let font_path = font_dir.join("NimbusSans-Regular.t1");

        let data = std::fs::read(&font_path).unwrap();
        let font = crate::type1_parser::parse_type1(&data).unwrap();

        // Execute 'space' charstring — should have a width but no path
        let space_cs = font.charstrings.get("space").expect("'space' charstring");
        let result = execute_charstring(space_cs, &font.subrs, font.len_iv, false).unwrap();
        assert!(result.width_x > 0.0, "space should have positive width");

        // Execute 'A' charstring — should have paths
        let a_cs = font.charstrings.get("A").expect("'A' charstring");
        let result = execute_charstring(a_cs, &font.subrs, font.len_iv, false).unwrap();
        assert!(result.width_x > 0.0, "A should have positive width");
        assert!(!result.path.is_empty(), "A should have path segments");

        // Width-only mode should produce same width but empty path
        let result_wo = execute_charstring(a_cs, &font.subrs, font.len_iv, true).unwrap();
        assert!((result_wo.width_x - result.width_x).abs() < 0.01);
        assert!(result_wo.path.is_empty());
    }

    #[test]
    fn test_execute_multiple_glyphs() {
        let Some(font_dir) = crate::test_support::font_dir() else {
            return;
        };
        let font_path = font_dir.join("NimbusSans-Regular.t1");

        let data = std::fs::read(&font_path).unwrap();
        let font = crate::type1_parser::parse_type1(&data).unwrap();

        // Execute several common glyphs
        for glyph_name in &["A", "B", "a", "b", "zero", "one", "period", "comma"] {
            if let Some(cs) = font.charstrings.get(*glyph_name) {
                let result = execute_charstring(cs, &font.subrs, font.len_iv, false).unwrap();
                assert!(
                    result.width_x > 0.0,
                    "'{}' should have positive width",
                    glyph_name
                );
                assert!(
                    !result.path.is_empty(),
                    "'{}' should have path segments",
                    glyph_name
                );
            }
        }
    }

    /// `hsbw 0 500`, then a box 400 wide from the origin: the box's
    /// segments with `bad` spliced in after its first edge.
    fn box_with(bad: &[u8]) -> Vec<u8> {
        let mut cs = vec![
            0x8b, 0xf8, 0x88, 0x0d, 0x8b, 0x8b, 0x15, 0xf8, 0x24, 0x8b, 0x05,
        ];
        cs.extend_from_slice(bad);
        cs.extend_from_slice(&[0x8b, 0xf8, 0x24, 0x05, 0xfc, 0x24, 0x8b, 0x05, 0x09, 0x0e]);
        cs
    }

    fn lines(result: &CharstringResult) -> usize {
        result
            .path
            .segments
            .iter()
            .filter(|s| matches!(s, PathSegment::LineTo(..)))
            .count()
    }

    #[test]
    fn an_operator_with_too_few_operands_is_ignored() {
        // `rlineto` with none, `rlineto` with one (dropped, not left for the
        // next operator), and `rrcurveto` with two.
        for bad in [&[0x05][..], &[0xf8, 0x24, 0x05], &[0x8b, 0x8b, 0x08]] {
            let result = execute_charstring(&box_with(bad), &[], usize::MAX, false).unwrap();
            assert_eq!(lines(&result), 3, "{bad:02x?}");
            assert_eq!(result.width_x, 500.0);
        }
    }

    #[test]
    fn a_missing_subroutine_leaves_the_width_and_no_outline() {
        // `callsubr 5` with no subroutines, and `callsubr -1` with one: a
        // negative index was cast to 0 and ran subroutine 0, which drew
        // stray marks in a pdftops conversion in the corpus.
        let subrs = [vec![0x0b]];
        for (bad, subrs) in [(&[0x90, 0x0a][..], &[][..]), (&[0x8a, 0x0a], &subrs[..])] {
            let result = execute_charstring(&box_with(bad), subrs, usize::MAX, false).unwrap();
            assert!(result.path.is_empty(), "{bad:02x?}");
            assert_eq!(result.width_x, 500.0);
        }
    }

    #[test]
    fn a_seac_whose_base_fails_keeps_the_composite_width() {
        // `hsbw 0 600`, then `seac 0 0 0 65 66`: base A calls a subroutine
        // there is none of.
        let composite = [
            0x8b, 0xf8, 0xec, 0x0d, 0x8b, 0x8b, 0x8b, 0xcc, 0xcd, 0x0c, 0x06,
        ];
        let lookup = |name: &str| match name {
            "A" => Some(vec![0x8b, 0xf8, 0x88, 0x0d, 0x90, 0x0a, 0x0e]),
            "B" => Some(box_with(&[])),
            _ => None,
        };
        let result =
            execute_charstring_ex(&composite, &[], usize::MAX, false, Some(&lookup)).unwrap();
        assert!(result.path.is_empty());
        assert_eq!(result.width_x, 600.0);
    }

    #[test]
    fn a_runaway_glyph_is_still_an_error() {
        // Subroutine 0 calls itself.
        let subrs = vec![vec![0x8b, 0x0a]];
        let cs = [0x8b, 0xf8, 0x88, 0x0d, 0x8b, 0x0a, 0x0e];
        assert!(execute_charstring(&cs, &subrs, usize::MAX, false).is_err());
    }
}
