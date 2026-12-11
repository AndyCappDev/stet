// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! The `B2A` table of stet's own CMYK profile, computed from its `A2B0`.
//!
//! The profile (`CGATS001Compat-v2-micro`, CC0) was published with an
//! `A2B0` table alone, CMYK → Lab, for showing CMYK. A page whose group is
//! DeviceCMYK composites its RGB paints as the ink they convert to, which
//! needs the other direction, so stet adds a `B2A0` table that inverts the
//! `A2B0`, with `B2A1` and `B2A2` naming the same data. [`regenerate`]
//! writes it into the three copies of the profile; the other tests check
//! the table that ships.
//!
//! Inverting a 4 → 3 table leaves one ink free for each colour, and the
//! black is the one chosen. For a colour the table reaches, the range of K
//! that reaches it is found, and K is placed in that range by
//! [`black_weight`] of the colour's L\*: none above L\* 70, more through
//! the shadows, fitted so that a neutral takes the black Ghostscript's
//! `default_cmyk.icc` gives it (its `B2A1`). A saturated colour has a
//! narrow range and takes little black. A colour the table cannot reach
//! takes the ink of the closest one it can, by ΔE\*ab. No total-ink limit
//! applies: the profile shows 400% as L\* 0, so RGB black converts to
//! `1 1 1 0.97` and shows as black.
//!
//! The grid has 25 nodes a side. L\* is even. a\* and b\* put 20 of their
//! 24 steps over −64 … 96, which holds the profile's gamut, with a node at
//! 0, so that neutrals lie on grid lines and paper white is no ink. The
//! input curves map the PCS onto those nodes.

use super::*;

/// The CMYK profile as the `stet` crate embeds it; the reader and the WASM
/// viewer embed copies.
const SHIPPED: &[u8] = include_bytes!("../../../../stet/resources/default_cmyk.icc");

/// Nodes on each side of the grid.
const GRID: usize = 25;

/// A stretch of an axis: from, to, and the grid steps between.
type Segment = (f64, f64, usize);

/// The L\* axis in segments, `GRID − 1` steps in all.
const L_AXIS: &[Segment] = &[(0.0, 100.0, 24)];

/// The a\* and b\* axes in segments, `GRID − 1` steps in all.
const AB_AXIS: &[Segment] = &[(-128.0, -64.0, 2), (-64.0, 96.0, 20), (96.0, 128.0, 2)];

/// Entries in each input curve. The PCS encodes L\* 100 as `0xFF00`,
/// which falls on entry 1024 of 1029, so the L\* curve reaches its last
/// node there exactly.
const INPUT_ENTRIES: usize = 1029;

/// Within the range of K that reaches a colour, where K is placed, by the
/// colour's L\*: points between which it runs linearly.
const BLACK_CURVE: [(f64, f64); 13] = [
    (0.0, 0.80),
    (20.0, 0.82),
    (25.0, 0.74),
    (30.0, 0.61),
    (35.0, 0.51),
    (40.0, 0.40),
    (45.0, 0.31),
    (50.0, 0.22),
    (55.0, 0.14),
    (60.0, 0.07),
    (65.0, 0.02),
    (70.0, 0.0),
    (100.0, 0.0),
];

/// A colour within this ΔE\*ab of another is taken as reaching it.
const REACHED: f64 = 0.02;

fn delta_e(a: [f64; 3], b: [f64; 3]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Where K goes in the range that reaches a colour of lightness `l`.
fn black_weight(l: f64) -> f64 {
    let curve = &BLACK_CURVE;
    if l <= curve[0].0 {
        return curve[0].1;
    }
    for pair in curve.windows(2) {
        let ((l0, w0), (l1, w1)) = (pair[0], pair[1]);
        if l <= l1 {
            return w0 + (l - l0) / (l1 - l0) * (w1 - w0);
        }
    }
    curve[curve.len() - 1].1
}

/// The value of node `j` on `axis`.
fn node(axis: &[Segment], j: usize) -> f64 {
    let mut first = 0;
    for &(from, to, steps) in axis {
        if j <= first + steps {
            return from + (j - first) as f64 / steps as f64 * (to - from);
        }
        first += steps;
    }
    axis[axis.len() - 1].1
}

/// `v` → its place on `axis`, 0 at the first node and 1 at the last.
fn place(axis: &[Segment], v: f64) -> f64 {
    let mut first = 0;
    for &(from, to, steps) in axis {
        if v <= to {
            let along = ((v - from) / (to - from)).clamp(0.0, 1.0);
            return (first as f64 + along * steps as f64) / (GRID - 1) as f64;
        }
        first += steps;
    }
    1.0
}

/// Solves for ink over a CMYK → Lab table.
struct Inverse<'a> {
    a2b: &'a LcmsLut,
    /// Inks on a 9-step grid with their Lab, where searches start.
    seeds: Vec<([f64; 4], [f64; 3])>,
}

impl<'a> Inverse<'a> {
    fn new(a2b: &'a LcmsLut) -> Self {
        let steps = 9;
        let mut seeds = Vec::with_capacity(steps * steps * steps * steps);
        for k in 0..steps {
            for y in 0..steps {
                for m in 0..steps {
                    for c in 0..steps {
                        let ink = [c, m, y, k].map(|v| v as f64 / (steps - 1) as f64);
                        seeds.push((ink, a2b.ink_to_lab(ink)));
                    }
                }
            }
        }
        Inverse { a2b, seeds }
    }

    /// The residuals of `ink` against `target`, with the pull of K towards
    /// `k_pull` at `weight` as a fourth when K is free, and their sum of
    /// squares.
    fn residuals(
        &self,
        target: [f64; 3],
        ink: [f64; 4],
        free: usize,
        pull: (f64, f64),
    ) -> ([f64; 4], f64) {
        let lab = self.a2b.ink_to_lab(ink);
        let mut r = [
            lab[0] - target[0],
            lab[1] - target[1],
            lab[2] - target[2],
            0.0,
        ];
        if free == 4 {
            r[3] = pull.1.sqrt() * (ink[3] - pull.0);
        }
        (r, r.iter().map(|v| v * v).sum())
    }

    /// The ink nearest `target` from `start`, varying its first `free`
    /// inks within 0 … 1: Levenberg–Marquardt, with each step projected
    /// into the box and an ink held at a bound it is pushed against. With
    /// K free, `pull` = (K, weight) draws K towards that K. Returns the ink
    /// and its sum of squared residuals.
    fn solve(
        &self,
        target: [f64; 3],
        mut ink: [f64; 4],
        free: usize,
        pull: (f64, f64),
    ) -> ([f64; 4], f64) {
        let (mut r, mut cost) = self.residuals(target, ink, free, pull);
        let mut damping = 1e-3;
        for _ in 0..80 {
            let mut jacobian = [[0.0f64; 4]; 4];
            for i in 0..free {
                let h = if ink[i] > 0.5 { -1e-4 } else { 1e-4 };
                let mut moved = ink;
                moved[i] += h;
                let (rh, _) = self.residuals(target, moved, free, pull);
                for (row, (a, b)) in jacobian.iter_mut().zip(rh.iter().zip(&r)) {
                    row[i] = (a - b) / h;
                }
            }
            let mut gradient = [0.0f64; 4];
            for (i, g) in gradient.iter_mut().enumerate().take(free) {
                *g = (0..4).map(|s| jacobian[s][i] * r[s]).sum();
            }
            let mut varied = [0usize; 4];
            let mut n = 0;
            for i in 0..free {
                let held =
                    (ink[i] <= 0.0 && gradient[i] > 0.0) || (ink[i] >= 1.0 && gradient[i] < 0.0);
                if !held {
                    varied[n] = i;
                    n += 1;
                }
            }
            if n == 0 {
                break;
            }
            let mut stepped = false;
            for _ in 0..10 {
                // (JᵀJ + λ diag JᵀJ) δ = −Jᵀr over the varied inks.
                let mut system = [[0.0f64; 5]; 4];
                for p in 0..n {
                    for q in 0..n {
                        system[p][q] = (0..4)
                            .map(|s| jacobian[s][varied[p]] * jacobian[s][varied[q]])
                            .sum();
                    }
                    system[p][p] = system[p][p] * (1.0 + damping) + 1e-12;
                    system[p][n] = -gradient[varied[p]];
                }
                let delta = solve_linear(&mut system, n);
                let mut next = ink;
                for p in 0..n {
                    next[varied[p]] = (ink[varied[p]] + delta[p]).clamp(0.0, 1.0);
                }
                let (rn, cn) = self.residuals(target, next, free, pull);
                if cn < cost {
                    let moved: f64 = (0..4).map(|i| (next[i] - ink[i]).abs()).sum();
                    ink = next;
                    r = rn;
                    cost = cn;
                    damping = (damping / 3.0).max(1e-9);
                    stepped = moved > 1e-9;
                    break;
                }
                damping *= 4.0;
            }
            if !stepped {
                break;
            }
        }
        (ink, cost)
    }

    /// The ink with K = `k` nearest `target`, and its ΔE: the best of
    /// solves from `start` and from the eight seeds nearest `target` in
    /// the seed slices either side of `k`. The `A2B0` folds in the
    /// shadows, so a single start can stop short.
    fn at_k(&self, target: [f64; 3], k: f64, start: Option<[f64; 4]>) -> ([f64; 4], f64) {
        let (below, above) = ((k * 8.0).floor() / 8.0, (k * 8.0).ceil() / 8.0);
        let mut near: Vec<&([f64; 4], [f64; 3])> = self
            .seeds
            .iter()
            .filter(|(ink, _)| ink[3] == below || ink[3] == above)
            .collect();
        near.sort_by(|a, b| delta_e(a.1, target).total_cmp(&delta_e(b.1, target)));
        let mut best = ([0.0; 4], f64::INFINITY);
        for mut ink in start.into_iter().chain(near.iter().take(8).map(|s| s.0)) {
            ink[3] = k;
            let (ink, cost) = self.solve(target, ink, 3, (0.0, 0.0));
            if cost.sqrt() < best.1 {
                best = (ink, cost.sqrt());
            }
            if best.1 < REACHED / 2.0 {
                break;
            }
        }
        best
    }

    /// An ink with K = `k` reaching `target`, if there is one.
    fn reach(&self, target: [f64; 3], k: f64, start: [f64; 4]) -> Option<[f64; 4]> {
        let (ink, de) = self.at_k(target, k, Some(start));
        (de < REACHED).then_some(ink)
    }

    /// The ink the inverse gives `target`.
    fn ink(&self, target: [f64; 3]) -> [f64; 4] {
        // The closest colour the table reaches, through any K: start from
        // the seed nearest it with K near the middle.
        let seed = self
            .seeds
            .iter()
            .min_by(|a, b| {
                let cost = |s: &([f64; 4], [f64; 3])| {
                    delta_e(s.1, target).powi(2) + 400.0 * (s.0[3] - 0.5).powi(2)
                };
                cost(a).total_cmp(&cost(b))
            })
            .map_or([0.0; 4], |s| s.0);
        let (closest, _) = self.solve(target, seed, 4, (0.5, 1e-4));
        let lab = self.a2b.ink_to_lab(closest);
        // The range of K that reaches it, by bisection either side of the
        // K just found.
        let k_min = if self.reach(lab, 0.0, closest).is_some() {
            0.0
        } else {
            let (mut fails, mut reaches) = (0.0, closest[3]);
            for _ in 0..14 {
                let k = 0.5 * (fails + reaches);
                if self.reach(lab, k, closest).is_some() {
                    reaches = k;
                } else {
                    fails = k;
                }
            }
            reaches
        };
        let k_max = if self.reach(lab, 1.0, closest).is_some() {
            1.0
        } else {
            let (mut reaches, mut fails) = (closest[3], 1.0);
            for _ in 0..14 {
                let k = 0.5 * (reaches + fails);
                if self.reach(lab, k, closest).is_some() {
                    reaches = k;
                } else {
                    fails = k;
                }
            }
            reaches
        };
        let k = k_min + black_weight(lab[0]) * (k_max - k_min);
        self.reach(lab, k, closest).unwrap_or(closest)
    }
}

/// Solve the `n` × `n` system whose augmented matrix is `m` (column `n`
/// the right-hand side), by elimination with partial pivoting.
fn solve_linear(m: &mut [[f64; 5]; 4], n: usize) -> [f64; 4] {
    for col in 0..n {
        let pivot = (col..n)
            .max_by(|&a, &b| m[a][col].abs().total_cmp(&m[b][col].abs()))
            .unwrap_or(col);
        m.swap(col, pivot);
        let pivot_row = m[col];
        for row in &mut m[col + 1..n] {
            let f = row[col] / pivot_row[col];
            for (v, p) in row[col..=n].iter_mut().zip(&pivot_row[col..=n]) {
                *v -= f * p;
            }
        }
    }
    let mut x = [0.0; 4];
    for row in (0..n).rev() {
        let rest: f64 = (row + 1..n).map(|c| m[row][c] * x[c]).sum();
        x[row] = (m[row][n] - rest) / m[row][row];
    }
    x
}

fn push_u16(out: &mut Vec<u8>, v: f64) {
    out.extend_from_slice(&((v.clamp(0.0, 1.0) * 65535.0).round() as u16).to_be_bytes());
}

/// The `lut16Type` B2A table inverting `a2b`, its nodes on `l_axis` and
/// `ab_axis`.
fn b2a_tag(a2b: &LcmsLut, l_axis: &[Segment], ab_axis: &[Segment]) -> Vec<u8> {
    let inverse = Inverse::new(a2b);
    let mut tag = Vec::new();
    tag.extend_from_slice(b"mft2\0\0\0\0");
    tag.extend_from_slice(&[3, 4, GRID as u8, 0]);
    // The identity matrix, as a Lab PCS requires.
    for i in 0..9 {
        let v: i32 = if i % 4 == 0 { 0x10000 } else { 0 };
        tag.extend_from_slice(&v.to_be_bytes());
    }
    tag.extend_from_slice(&(INPUT_ENTRIES as u16).to_be_bytes());
    tag.extend_from_slice(&2u16.to_be_bytes());
    for channel in 0..3 {
        for j in 0..INPUT_ENTRIES {
            // The legacy encoding: L*/100 and (a* + 128)/255 at 0xFF00.
            let v = j as f64 / (INPUT_ENTRIES - 1) as f64 * 65535.0 / 65280.0;
            let at = if channel == 0 {
                place(l_axis, 100.0 * v)
            } else {
                place(ab_axis, v * 255.0 - 128.0)
            };
            push_u16(&mut tag, at);
        }
    }
    for l in 0..GRID {
        for a in 0..GRID {
            for b in 0..GRID {
                let lab = [node(l_axis, l), node(ab_axis, a), node(ab_axis, b)];
                for v in inverse.ink(lab) {
                    push_u16(&mut tag, v);
                }
            }
        }
    }
    for _ in 0..4 {
        push_u16(&mut tag, 0.0);
        push_u16(&mut tag, 1.0);
    }
    tag
}

/// `icc` with `b2a` as its `B2A0`, `B2A1` and `B2A2`, replacing any it has.
/// The other tags keep their bytes, and the header its fields but the size
/// and the profile ID, which is cleared as "not computed".
fn with_b2a(icc: &[u8], b2a: &[u8]) -> Vec<u8> {
    let be32 =
        |o: usize| u32::from_be_bytes(icc[o..o + 4].try_into().expect("four bytes")) as usize;
    let mut tags: Vec<([u8; 4], Vec<u8>)> = (0..be32(128))
        .map(|i| {
            let entry = 132 + 12 * i;
            let (offset, len) = (be32(entry + 4), be32(entry + 8));
            (
                icc[entry..entry + 4].try_into().expect("a signature"),
                icc[offset..offset + len].to_vec(),
            )
        })
        .filter(|(sig, _)| !matches!(sig, b"B2A0" | b"B2A1" | b"B2A2"))
        .collect();
    tags.push((*b"B2A0", b2a.to_vec()));
    let shared = [*b"B2A1", *b"B2A2"];
    let entries = tags.len() + shared.len();
    let mut out = icc[..128].to_vec();
    out[84..100].fill(0);
    out.extend_from_slice(&(entries as u32).to_be_bytes());
    let data_start = 128 + 4 + 12 * entries;
    let mut data = Vec::new();
    let mut b2a_at = 0;
    for (sig, bytes) in &tags {
        while data.len() % 4 != 0 {
            data.push(0);
        }
        let offset = data_start + data.len();
        if sig == b"B2A0" {
            b2a_at = offset;
        }
        out.extend_from_slice(sig);
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        data.extend_from_slice(bytes);
    }
    for sig in shared {
        out.extend_from_slice(&sig);
        out.extend_from_slice(&(b2a_at as u32).to_be_bytes());
        out.extend_from_slice(&(b2a.len() as u32).to_be_bytes());
    }
    out.extend_from_slice(&data);
    let size = out.len() as u32;
    out[0..4].copy_from_slice(&size.to_be_bytes());
    out
}

/// The shipped profile's `A2B0` and, when it has one, `B2A0`.
fn shipped_tables() -> (ColorProfile, LcmsLut, Option<LcmsLut>) {
    let profile = ColorProfile::new_from_slice(SHIPPED).expect("the profile parses");
    let a2b = a2b_table(&profile, RenderingIntent::Perceptual)
        .and_then(|t| LcmsLut::to_pcs(t, SHIPPED, 4))
        .expect("the profile has an A2B0 stet reads");
    let b2a = b2a_table(&profile, RenderingIntent::RelativeColorimetric)
        .and_then(|t| LcmsLut::from_pcs(t, SHIPPED, 4));
    (profile, a2b, b2a)
}

/// Recompute the `B2A` table and write it into the three copies of the
/// profile. Run after changing anything in this file:
/// `cargo test --release -p stet-graphics --lib regenerate -- --ignored`.
#[test]
#[ignore = "rewrites the embedded CMYK profile"]
fn regenerate() {
    let (_, a2b, _) = shipped_tables();
    let profile = with_b2a(SHIPPED, &b2a_tag(&a2b, L_AXIS, AB_AXIS));
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for copy in [
        "stet/resources/default_cmyk.icc",
        "stet-pdf-reader/src/default_cmyk.icc",
        "stet-wasm/src/default_cmyk.icc",
    ] {
        std::fs::write(root.join(copy), &profile).expect("the copy is written");
    }
}

/// The reader and the WASM viewer embed the profile the `stet` crate does.
#[test]
fn the_copies_are_the_same_profile() {
    assert_eq!(
        include_bytes!("../../../../stet-pdf-reader/src/default_cmyk.icc"),
        SHIPPED
    );
    assert_eq!(
        include_bytes!("../../../../stet-wasm/src/default_cmyk.icc"),
        SHIPPED
    );
}

/// The B2A tags share one table, and lcms2's choice for every intent
/// finds it.
#[test]
fn every_intent_reads_the_table() {
    let (profile, _, _) = shipped_tables();
    for intent in [
        RenderingIntent::Perceptual,
        RenderingIntent::RelativeColorimetric,
        RenderingIntent::Saturation,
        RenderingIntent::AbsoluteColorimetric,
    ] {
        assert!(b2a_table(&profile, intent).is_some(), "{intent:?}");
    }
    let tag_count = u32::from_be_bytes(SHIPPED[128..132].try_into().unwrap()) as usize;
    let offsets: Vec<&[u8]> = (0..tag_count)
        .map(|i| &SHIPPED[132 + 12 * i..144 + 12 * i])
        .filter(|e| e[..3] == *b"B2A")
        .map(|e| &e[4..12])
        .collect();
    assert_eq!(offsets.len(), 3);
    assert!(offsets.iter().all(|o| *o == offsets[0]), "one table");
}

/// The worst and the mean ΔE\*ab of `inks` shown, converted back through
/// the inverse and shown again, with the ink of the worst.
fn round_trips(inks: impl Iterator<Item = [f64; 4]>) -> (f64, f64, [f64; 4]) {
    let (_, a2b, b2a) = shipped_tables();
    let b2a = b2a.expect("the profile has a B2A table stet reads");
    let (mut sum, mut count, mut worst) = (0.0, 0, (0.0, [0.0; 4]));
    for ink in inks {
        let lab = a2b.ink_to_lab(ink);
        let de = delta_e(a2b.ink_to_lab(b2a.lab_to_ink(lab)), lab);
        sum += de;
        count += 1;
        if de > worst.0 {
            worst = (de, ink);
        }
    }
    (worst.0, sum / count as f64, worst.1)
}

/// Every ink in `levels` on each of C, M and Y, and in `k_levels` on K.
fn inks(levels: &'static [f64], k_levels: &'static [f64]) -> impl Iterator<Item = [f64; 4]> {
    k_levels.iter().flat_map(move |&k| {
        levels.iter().flat_map(move |&y| {
            levels
                .iter()
                .flat_map(move |&m| levels.iter().map(move |&c| [c, m, y, k]))
        })
    })
}

/// A colour inside the profile's gamut comes back to itself through the
/// inverse: an ink, shown, converted back and shown again.
#[test]
fn the_inverse_returns_the_colours_inside_the_gamut() {
    const LEVELS: &[f64] = &[0.15, 0.3, 0.45, 0.6, 0.75, 0.85];
    let (worst, mean, ink) = round_trips(inks(LEVELS, &LEVELS[..4]));
    assert!(mean < 0.25, "mean ΔE {mean:.2}");
    assert!(worst < 2.0, "ΔE {worst:.2} for ink {ink:?}");
}

/// A colour on the edge of the gamut comes back near itself. Nodes
/// outside the gamut take the ink of the closest colour on its edge, and
/// interpolating between them is less exact there.
#[test]
fn the_inverse_returns_the_edge_of_the_gamut_near_itself() {
    const LEVELS: &[f64] = &[0.0, 0.2, 0.4, 0.6, 0.8, 1.0];
    let (worst, mean, ink) = round_trips(inks(LEVELS, LEVELS));
    assert!(mean < 0.8, "mean ΔE {mean:.2}");
    assert!(worst < 8.0, "ΔE {worst:.2} for ink {ink:?}");
}

/// Paper white is no ink, black is all four, and a neutral converts to
/// ink that shows neutral, with black coming in below L* 70 as
/// Ghostscript's profile brings it in.
#[test]
fn neutrals() {
    let (_, a2b, b2a) = shipped_tables();
    let b2a = b2a.expect("the profile has a B2A table stet reads");
    // To the table's 16 bits: the input curves place the middle node at
    // 32768 / 65535.
    let white = b2a.lab_to_ink([100.0, 0.0, 0.0]);
    assert!(
        white.iter().all(|&v| v < 2.0 / 65535.0),
        "paper white {white:?}"
    );
    let black = b2a.lab_to_ink([0.0, 0.0, 0.0]);
    assert!(
        black[..3].iter().all(|&v| v > 0.999) && black[3] > 0.9,
        "black {black:?}"
    );
    assert!(a2b.ink_to_lab(black)[0] < 0.5, "black shows black");
    let mut last_k = 0.0;
    for l in (0..=100).rev().step_by(5) {
        let lab = [l as f64, 0.0, 0.0];
        let ink = b2a.lab_to_ink(lab);
        let shown = a2b.ink_to_lab(ink);
        // Below L* 20 the ink changes fastest between nodes.
        let within = if l < 20 { 1.5 } else { 0.5 };
        assert!(
            delta_e(shown, lab) < within,
            "L* {l}: ink {ink:?} shows {shown:?}"
        );
        if l > 70 {
            assert_eq!(ink[3], 0.0, "no black at L* {l}");
        }
        assert!(
            ink[3] >= last_k - 0.01,
            "black grows into the shadows: L* {l}, {ink:?}"
        );
        last_k = ink[3];
    }
}

/// A process ink and the overprint of two convert to themselves with no
/// black; a dark colour takes black.
#[test]
fn solid_inks_take_no_black() {
    let (_, a2b, b2a) = shipped_tables();
    let b2a = b2a.expect("the profile has a B2A table stet reads");
    for solid in [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 1.0, 1.0, 0.0],
        [1.0, 0.0, 1.0, 0.0],
        [1.0, 1.0, 0.0, 0.0],
    ] {
        let ink = b2a.lab_to_ink(a2b.ink_to_lab(solid));
        assert!(ink[3] < 0.02, "{solid:?} gives {ink:?}");
        assert!(
            ink.iter()
                .zip(solid)
                .all(|(got, want)| (got - want).abs() < 0.06),
            "{solid:?} gives {ink:?}"
        );
    }
    assert!(b2a.lab_to_ink([25.0, 10.0, 10.0])[3] > 0.5);
}

/// Converting into the profile needs no black-point compensation: the
/// inverse takes L* 0 to the ink the profile shows as L* 0, so lcms2 finds
/// the profile's black at zero.
#[test]
fn the_black_point_is_zero() {
    let (profile, _, _) = shipped_tables();
    assert!(
        crate::icc::black_point::chain_compensation(
            None,
            &profile,
            SHIPPED,
            RenderingIntent::RelativeColorimetric,
            true
        )
        .is_none()
    );
}
