# Display List Reference

The display list is the central data structure in stet. Both the PostScript
interpreter and the PDF reader produce display lists, and every output
format — PNG, PDF, viewport render, or custom — consumes them.

A `DisplayList` is a flat `Vec<DisplayElement>` representing one page of
output. Elements are in painter's order (back to front). All coordinates
are in **device space** — paths have already been transformed through the
CTM at the DPI specified during interpretation.

Every element in the `Vec` takes the size of the largest variant, so the
large and uncommon payloads are boxed: `Text` and `PatternFill` hold a
`Box` of their params, and a clip's stroke parameters are an
`Option<Box<StrokeParams>>`. That keeps an element at 496 bytes, sized by
`Stroke`, rather than 752; a page of a million fills is about 250 MB
smaller for it. Build one with `Box::new(params)`; reading needs no change:
field access goes through the box, and a `&Box<T>` coerces to `&T` where
one is expected.

## Element Types

### Fill

```rust
Fill { path: PsPath, params: FillParams }
```

A filled path. The path is in device coordinates (already transformed
through the CTM). `FillParams` carries:

| Field | Type | Description |
|-------|------|-------------|
| `color` | `DeviceColor` | Fill color (RGB + optional native CMYK) |
| `fill_rule` | `FillRule` | `NonZeroWinding` or `EvenOdd` |
| `ctm` | `Matrix` | CTM at paint time (identity for device-space paths) |
| `overprint` | `bool` | Overprint flag |
| `overprint_mode` | `i32` | OPM (0 or 1) |
| `opm_paired` | `bool` | True when `/OPM` and `/op`/`/OP` were set in the same ExtGState — enables strict OPM-1 zero-preserve |
| `painted_channels` | `u8` | CMYK channel bitmask for overprint |
| `is_device_cmyk` | `bool` | True when color space is DeviceCMYK/ICCBased(4) |
| `spot_color` | `Option<SpotColor>` | Separation/DeviceN color (if applicable) |
| `rendering_intent` | `u8` | 0=RelativeColorimetric, 1=Absolute, 2=Perceptual, 3=Saturation |
| `transfer` | `TransferState` | Transfer function in force, applied by the renderer to the final RGB (see "Print Production State") |
| `halftone` | `HalftoneState` | Halftone screen parameters |
| `bg_ucr` | `BgUcrState` | Black generation / undercolor removal tables |
| `is_text_glyph` | `bool` | True when this fill is a glyph from a show operator. Its `Text` element names the glyph, except one `glyphshow` shows that has no code in its font, when the output device keeps no font copies. A `.notdef` without a code, drawn for a device that does, is false |
| `alpha` | `f64` | Fill opacity (0.0–1.0) |
| `blend_mode` | `u8` | PDF blend mode |

### Stroke

```rust
Stroke { path: PsPath, params: StrokeParams }
```

A stroked path. `StrokeParams` carries the same colour/overprint/transfer/
halftone/BG-UCR state as `FillParams` (including `opm_paired`, `spot_color`,
`rendering_intent`, `alpha`, `blend_mode`), plus line style:

| Field | Type | Description |
|-------|------|-------------|
| `line_width` | `f64` | Stroke width in device units |
| `line_cap` | `LineCap` | `Butt`, `Round`, or `Square` |
| `line_join` | `LineJoin` | `Miter`, `Round`, or `Bevel` |
| `miter_limit` | `f64` | Miter join cutoff ratio |
| `dash_pattern` | `DashPattern` | Dash array + offset |
| `stroke_adjust` | `bool` | Snap thin strokes to pixel centers |

### Image

```rust
Image { sample_data: Arc<Vec<u8>>, params: ImageParams }
```

A raster image. `sample_data` is an `Arc<Vec<u8>>` of raw pixel samples in
the **native color space** — CMYK images are CMYK bytes, not pre-converted
to RGB. The `Arc` lets cloned display lists (viewer zoom, WASM viewport)
share the sample buffer without copying.

| Field | Type | Description |
|-------|------|-------------|
| `width` | `u32` | Image width in samples |
| `height` | `u32` | Image height in samples |
| `color_space` | `ImageColorSpace` | Native color space (see below) |
| `bits_per_component` | `u8` | 8, or 16 for `DeviceGray` and `DeviceRGB` (see "Sample depth") |
| `ctm` | `Matrix` | Image-to-device transform |
| `image_matrix` | `Matrix` | Sample-to-image transform |
| `interpolate` | `bool` | Bilinear interpolation hint |
| `mask_color` | `Option<Vec<u8>>` | Colour key: pixels whose samples match are not painted (see "Sample depth") |
| `alpha` | `f64` | Image opacity |
| `blend_mode` | `u8` | PDF blend mode |
| `overprint` | `bool` | Overprint flag |
| `overprint_mode` | `i32` | OPM (0 or 1) |
| `opm_paired` | `bool` | Strict OPM-1 flag (see `FillParams`) |
| `painted_channels` | `u8` | CMYK channel bitmask for overprint |
| `is_device_cmyk` | `bool` | True for a stencil mask (`ImageColorSpace::Mask`) whose fill colour is DeviceCMYK/ICCBased(4): it paints the current colour, so OPM 1 applies as to a fill. False for every other image, whose sampled colours OPM 1 leaves alone |
| `alpha_is_shape` | `bool` | Alpha-is-shape (PDF `AIS`) |
| `rendering_intent` | `u8` | Intent for converting the image's colours (see "Rendering intent") |
| `transfer` | `TransferState` | Transfer function in force, applied after conversion to RGB (see "Print Production State") |
| `jpeg` | `Option<Arc<Vec<u8>>>` | The image as JPEG data, with `sample_data` empty (see "Kept JPEG data"); `None` otherwise |

#### Kept JPEG data

With `InterpreterBuilder::keep_jpeg_data()`, the PostScript interpreter
puts a JPEG image into the list as its JPEG bytes in `params.jpeg`, with
an empty `sample_data`, instead of decoding it. That is for a consumer
that writes images out as they are, such as an SVG or PDF writer, so that
a page of photographs never holds them decoded. It only does this where
any JPEG reader shows the bytes as stet decodes them: an 8-bit
`DeviceGray` or `DeviceRGB` image with the default `Decode`, a JPEG of the
image's size and component count stored as YCbCr (for three components),
with no Exif rotation and no ICC profile. Any other JPEG is decoded as
usual. The PDF reader never keeps JPEG data.

A renderer that reads `sample_data` directly must decode such an image
first. `params.samples(&sample_data)` gives the samples, decoding the JPEG
when there is one, and `None` when it doesn't decode to the image's size.
`DisplayList::decode_kept_jpeg()` does the same for a whole list, nested
lists included. stet's own renderer and PDF writer call `samples()`.

#### Sample depth

`sample_data` holds one byte per sample, whatever depth the source image
had: stet's PostScript and PDF front ends expand samples of fewer than 8
bits and reduce deeper ones to the nearest 8-bit value before the image
reaches the display list, and set `bits_per_component` to 8. The one other layout a renderer is
asked to read is `bits_per_component: 16` with `DeviceGray` or
`DeviceRGB`: two bytes per sample, high byte first. stet's renderer paints
such a sample with its high byte. Every other colour space is one byte per
sample at any `bits_per_component`; `Mask` is one bit per pixel, each row
padded to a byte.

`mask_color` holds 8-bit values: one per component (the pixel is keyed out
when every component equals its value) or a low/high pair per component
(when every component is in its range). A 16-bit sample is tested by its
high byte, the value it is painted with. The front ends pass a key here
only when testing the 8-bit samples is exact; otherwise they clear the
keyed pixels themselves and emit the image as `PreconvertedRGBA`.

#### Image Color Spaces

`ImageColorSpace` preserves the original color space from the PostScript
program or PDF:

| Variant | Description |
|---------|-------------|
| `DeviceGray` | 1 component per sample |
| `DeviceRGB` | 3 components per sample |
| `DeviceCMYK` | 4 components per sample |
| `ICCBased { n, profile_hash, profile_data }` | N components with embedded ICC profile bytes |
| `Indexed { base, hival, lookup }` | Palette-indexed color |
| `Separation { name, alt_space, tint_table }` | Named spot ink with tint transform |
| `DeviceN { names, alt_space, tint_table }` | Multi-ink with tint transform |
| `CIEBasedABC { params }` | CIE-based 3-component (CalRGB) |
| `CIEBasedA { params }` | CIE-based 1-component (CalGray) |
| `Lab { white_point, range }` | CIE L\*a\*b\* 3-component |
| `Mask { color, polarity }` | 1-bit stencil mask with paint color |
| `PreconvertedRGBA` | Already RGBA (from JPEG 2000 decoder) |

### Text

```rust
Text { params: Box<TextParams> }
```

A text run from a PostScript show operator. Used by the PDF output device
to emit actual PDF text operators (preserving searchability); ignored by
the rasterizer (which renders text via Fill elements with glyph outlines).

| Field | Type | Description |
|-------|------|-------------|
| `text` | `Vec<u8>` | Character bytes (or 2-byte CIDs for Type 0) |
| `start_x`, `start_y` | `f64` | Device-space position |
| `font_entity` | `u32` | The interpreter's id for the font dictionary. Valid only while the font lives: a `restore` can reclaim it and a later font reuse the id |
| `font_snapshot` | `Option<u32>` | The font as it stood when shown: an index into the interpreter's font copies (`Context::font_snapshots`, see `stet_core::font_snapshot`), kept while the output device asks for them (`OutputDevice::keeps_text_fonts`, PDF output). `text` is in the codes of this copy's `Encoding`, which are not the font's own for a glyph `glyphshow` shows that has no code there. `None` otherwise |
| `font_name` | `Vec<u8>` | Font name bytes (e.g., `b"Times-Roman"`) |
| `font_type` | `i32` | 0 (composite), 1 (Type 1), 2 (CFF), 3 (Type 3), 42 (TrueType) |
| `font_size` | `f64` | Effective device-space font size |
| `color` | `DeviceColor` | Text color |
| `ctm` | `[f64; 6]` | CTM at render time |
| `font_matrix` | `[f64; 6]` | Font matrix, glyph space to user space: linear part scaled to point units (a 1-unit em), translation in user space. For a Type 0 font, its own — the CIDFont's applies before it |
| `paint_type` | `i32` | 0 = filled, 2 = stroked |
| `stroke_width` | `f64` | Device-space stroke width for PaintType 2 |
| `spot_color` | `Option<SpotColor>` | Separation/DeviceN text color |
| `rendering_intent` | `u8` | 0=RelativeColorimetric, 1=Absolute, 2=Perceptual, 3=Saturation |
| `transfer` | `TransferState` | Transfer function in force, applied by the renderer to the final RGB (see "Print Production State") |
| `halftone` | `HalftoneState` | Halftone screen parameters |
| `bg_ucr` | `BgUcrState` | Black generation / undercolor removal tables |
| `fill_opacity` | `f64` | Fill opacity (0.0–1.0, default 1.0) — PDF `CA` |
| `stroke_opacity` | `f64` | Stroke opacity (0.0–1.0, default 1.0) — PDF `ca` |
| `blend_mode` | `u8` | Blend mode (0 = Normal, 1 = Multiply, …, 15 = Luminosity), default 0 |
| `alpha_is_shape` | `bool` | Alpha-is-shape (PDF `AIS`), default false |
| `text_knockout` | `bool` | Text knockout (PDF `TK`), default true |

### TextRun

```rust
TextRun { params: TextRunParams }
```

A stretch of shown text, in Unicode, with the position of every glyph —
for text extraction, search and selection. Unlike `Text`, it
carries no font for re-emission, and **both** producers can record it: the
PostScript interpreter (`Context::text_extraction`, or
`InterpreterBuilder::text_extraction` on the `stet` facade) and the PDF
reader (`PdfDocument::set_text_extraction`). Both take a
`TextExtraction` level:

| Level | Records |
|-------|---------|
| `Off` (default) | Nothing: no `TextRun`, display lists unchanged |
| `Runs` | Runs with their text, font, extent and word breaks; `glyphs` empty. The same runs as `Glyphs`, in about half the memory |
| `Glyphs` | Runs with every glyph's position, advance, code and text source |

It paints nothing and has no paint extent: renderers and the PDF writer
skip it, and the glyphs are drawn by the `Fill` / `Stroke` elements beside
it. It nests like the content it describes, so a run inside a layer sits
inside that layer's `OcgGroup` — walk the list with the `LayerSet` you
render with to extract only visible layers' text.

**What a run holds.** Consecutive glyphs of one font at one size,
orientation and (PDF) visibility that carry on along one baseline —
whether one show operator displayed them or several did, so a producer
that shows a glyph at a time still gives one run per stretch of text. A
glyph that leaves the baseline (a new line, a superscript) or jumps back by
more than the font's height starts a new run. The rule is
`TextRunParams::step_to` in `stet_graphics::text`, with its constants
(`WORD_GAP`, `BASELINE_TOLERANCE`, `BACKWARD_LIMIT`) as fractions of the
font's height, `ascent - descent`; both producers apply it. Where a glyph
follows a gap of at least `WORD_GAP` (a tenth of the height) with no space
shown on either side — TeX sets words apart by distance, not by space
characters — `word_breaks` marks the byte offset in `text`, which itself
stays exactly as shown. Inside a PDF `/ActualText` span, whose text the
author gave, no breaks are marked.

A run is added to the display list when its show operator finishes, after
the glyphs it draws; a later glyph that carries it on takes it back
(`DisplayList::remove`) and adds it again after its own. Runs are
therefore in the order their last glyphs were shown.

The PDF reader records the text of the text-showing operators (`Tj`, `TJ`,
`'`, `"`), and none for text drawn inside a
Type 3 glyph procedure, a tiling pattern cell or a soft-mask group — that
text is part of a glyph, a paint or a mask, not of the document. Inside an
`/ActualText` span the span's text replaces its glyphs': the first glyph
shown in the span carries all of it and the rest carry empty ranges, all
with source `ActualText`. The outermost span wins, forms drawn inside a
span are covered by it, and a span that shows no glyph — ActualText on a
drawn figure — has nowhere to put its text and is dropped. Glyph space is
1000 units per em for every font but Type 3, whose glyph space is its own
`/FontMatrix`'s.

The PostScript interpreter records the text of every show operator
(`show`, `ashow`, `widthshow`, `awidthshow`, `kshow`, `xshow`, `yshow`,
`xyshow`, and `glyphshow`'s single glyph) — a composite font's glyphs
running per descendant font — and none for text drawn inside a Type 3
font's `BuildChar` / `BuildGlyph` or a pattern cell's `PaintProc`. A
`show` inside a `kshow` procedure carries on the kshow's run when it
continues its baseline. `cshow` records nothing itself: the shows its procedure makes do,
with the whole character code `cshow` selected. The `xshow` family moves
glyphs by its displacements, but each glyph's `advance` is still its own
width. Glyph space is the font's own — 1000 units per em for Type 1 and
CFF fonts, font units for TrueType-based ones, the `FontMatrix`'s for Type
3 — with `ascent` and `descent` from the font's `FontBBox` (a TrueType
font's `hhea` table), else 0.8 / -0.2 of a 1000-unit em; half the em
either side for vertical writing. A Type 3 font with an empty `FontBBox`
(dvips writes `[0 0 0 0]`) has a glyph space of its own that no default
fits, so its runs cover their glyphs' `setcachedevice` boxes instead. Text comes from glyph names, or for a
CIDFont from a `Uni…` CMap's codes or the CID through Adobe's CJK
collections: PostScript has no ToUnicode.

| Field | Type | Description |
|-------|------|-------------|
| `text` | `String` | Every glyph's text, concatenated in the order shown |
| `glyphs` | `Vec<ShownGlyph>` | One entry per glyph, in content order |
| `glyph_to_device` | `Matrix` | Glyph space → device space for the run's first glyph (font matrix, size, horizontal scaling, rise, text matrix, CTM); its linear part holds for every glyph |
| `ascent` | `f64` | Font ascent in glyph space (≈ 800 for a 1000-unit font) |
| `descent` | `f64` | Font descent in glyph space (≈ -200 for a 1000-unit font) |
| `font_name` | `String` | PDF `/BaseFont` or PostScript `/FontName`; empty if none |
| `invisible` | `bool` | Shown but not painted (PDF render modes 3 and 7, e.g. OCR layers) |
| `vertical` | `bool` | Vertical writing: origins are vertical origins (top centre of the glyph), advances point down the column, and `ascent` / `descent` (±half the em) bound the glyph across the column |
| `start` | `(f64, f64)` | Device-space origin of the first glyph |
| `end` | `(f64, f64)` | Device-space point where the last glyph ends (its origin plus its advance) |
| `word_breaks` | `Vec<u32>` | Ascending byte offsets in `text` where a word's gap separated two glyphs with no space shown; insert a space at each to read words |

`ShownGlyph`:

| Field | Type | Description |
|-------|------|-------------|
| `text_range` | `Range<u32>` | Byte range of this glyph's text in `text`; empty when no Unicode was found (no fallback encoding is assumed) |
| `origin` | `(f64, f64)` | Device-space glyph origin |
| `advance` | `(f64, f64)` | Device-space advance vector (vertical for vertical writing) |
| `code` | `u32` | The character code shown; 0 for PostScript `glyphshow`, which shows by name |
| `source` | `UnicodeSource` | `ToUnicode`, `GlyphName`, `CidOrdering`, `ActualText` or `Unmapped` (`#[non_exhaustive]`). `GlyphName` includes Poppler's reading of dvips-style numeric names (`a80` → code 80, `P`) |

A glyph's box is the parallelogram spanned by its `advance` and by
`glyph_to_device`'s linear part applied to `(0, descent)` and
`(0, ascent)` — `(descent, 0)` and `(ascent, 0)` for a vertical run —
placed at its `origin`, so rotated and skewed text gets a rotated or
skewed box:

```rust
use stet_graphics::device::TextRunParams;

fn glyph_boxes(run: &TextRunParams) -> impl Iterator<Item = [(f64, f64); 4]> + '_ {
    let extent = |e: f64| if run.vertical { (e, 0.0) } else { (0.0, e) };
    let (ux, uy) = extent(run.ascent);
    let (dx, dy) = extent(run.descent);
    let up = run.glyph_to_device.transform_delta(ux, uy);
    let down = run.glyph_to_device.transform_delta(dx, dy);
    run.glyphs.iter().map(move |g| {
        let (ox, oy) = g.origin;
        let (ax, ay) = g.advance;
        [
            (ox + down.0, oy + down.1),
            (ox + ax + down.0, oy + ay + down.1),
            (ox + ax + up.0, oy + ay + up.1),
            (ox + up.0, oy + up.1),
        ]
    })
}
```

**Words and lines.** `stet_graphics::text` (re-exported by the `stet`
facade) assembles runs for a consumer. `text_runs(list, &layers)` collects
a page's runs in content order, through groups and soft-masked content and
the layers `layers` shows (`LayerSet::new()` shows the document's
defaults), skipping soft masks. `text_lines(runs)` joins runs into
`TextLine`s — a run joins the line before it when it is written the same
way and starts within `LINE_TOLERANCE` (half the font's height) of that
line's baseline, so superscripts stay in their line — and splits them into
`TextWord`s at shown spaces, at `word_breaks`, and at gaps of `WORD_GAP`
between runs. A line's `text` is its words joined by single spaces; each
word has its byte range in it. Lines have a device-space `bbox` at both
extraction levels; words have one only at `Glyphs`. The text is identical
at `Runs` and `Glyphs`.

```rust
use stet_graphics::layer_set::LayerSet;
use stet_graphics::text::{text_lines, text_runs};

let page_text: Vec<String> = text_lines(text_runs(&list, &LayerSet::new()))
    .into_iter()
    .map(|line| line.text)
    .collect();
```

The assembly is deliberately simple and deterministic: it keeps content
order, sorts nothing, and does not detect columns, tables or reading
order. Invisible runs are included; filter on `invisible` before
assembling to keep only visible text.

### Clip / InitClip

```rust
Clip { path: PsPath, params: ClipParams }
InitClip
```

`Clip` intersects the current clip region with a path. `InitClip` resets
the clip to the full page. These are control elements — they have no
visual output but affect all subsequent paint elements.

When `ClipParams.stroke_params` (an `Option<Box<StrokeParams>>`) is
`Some`, the clip path is a stroke
centerline rather than a fill path. The renderer expands it to a stroke
outline before rasterizing the clip mask. Used for shading pattern strokes.

### ErasePage

```rust
ErasePage
```

Clears everything painted on the page so far, back to the paper (the
page group's transparent backdrop, put on paper when the page is
finished). Emitted by the `erasepage` operator.

PLRM `erasepage` paints the page with gray 1, which a transfer function
can map to something other than white. When the transfer function in
force does, the interpreter follows the erase with a page-sized `Fill` of
gray 1 carrying that function, so a renderer that applies transfer
functions draws the erase colour. The same fill heads the next page after
`showpage` or `copypage` erases under such a function. A renderer that
ignores transfer functions sees a white fill, which is what the erase
would have looked like anyway.

### Shadings

```rust
AxialShading { params: AxialShadingParams }     // Type 2: linear gradient
RadialShading { params: RadialShadingParams }   // Type 3: radial gradient
MeshShading { params: MeshShadingParams }       // Types 4/5: triangle mesh
PatchShading { params: PatchShadingParams }     // Types 6/7: Coons/tensor patch
```

All shading types carry their native `ShadingColorSpace` (DeviceGray,
DeviceRGB, DeviceCMYK, or ICCBased with embedded profile data). Gradient
color stops are pre-sampled from PostScript functions. An axial or radial
shading's `color_stops` is an `Arc<[ColorStop]>`: the PDF reader samples a
shading object once per page and every use of it shares the stops, so a
gradient drawn thousands of times holds one copy. Build one from a
`Vec<ColorStop>` with `.into()`. Mesh and patch data includes per-vertex
colors and coordinates in device space.

A mesh or patch shading whose colours come from a single-input function
(PDF `/Function`) carries `color_lut`, the function sampled at 256 inputs
over `[0, 1]` and converted to `DeviceColor`. Each vertex's
`raw_components[0]` (a patch corner's `raw_colors[i][0]`) is then the
function's input, normalised to `[0, 1]`, not a colour: a renderer
interpolates the input and looks the colour up, so the function's curve
holds between vertices. `color_lut_components` holds the same samples as
components of the shading's `color_space`, before conversion — a gray
shading's gray, a spot shading's tints — for a writer that emits the
function again, as stet's PDF output does. It is `None` when the colour
space stands in for one stet does not carry; a writer then has only the
converted colours.

Each also carries `transfer`, the transfer function in force, which the
renderer applies to each colour the shading evaluates (see "Print
Production State"), and `rendering_intent` (see "Rendering intent"
below), the intent its colours were converted with. A renderer that converts a
shading's CMYK again at render time — for overprint, spot-tint blending
or patch subdivision — should use it, so those pixels match the
pre-converted ones.

### PatternFill

```rust
PatternFill { params: Box<PatternFillParams> }
```

A path filled or stroked with a tiling pattern. Contains a pre-rendered
display list for a single tile plus the tiling parameters (step size,
bounding box, pattern matrix). Supports both colored (PaintType 1) and
uncolored (PaintType 2) patterns.

| Field | Type | Description |
|-------|------|-------------|
| `path` | `PsPath` | Path to fill (or stroke centreline when `stroke_params` is `Some`) |
| `fill_rule` | `FillRule` | `NonZeroWinding` or `EvenOdd` |
| `tile` | `DisplayList` | Pre-rendered display list for a single tile |
| `pattern_matrix` | `Matrix` | Pattern-space → device-space transform |
| `bbox` | `[f64; 4]` | Tile bbox in pattern space |
| `xstep`, `ystep` | `f64` | Horizontal/vertical step between tile origins |
| `paint_type` | `i32` | 1 = colored, 2 = uncolored |
| `tiling_type` | `i32` | 1 = constant spacing (a device may round the step to whole pixels), 2 = no distortion (the exact step), 3 = faster tiling. Always 1, 2 or 3. The rasteriser ignores it; a vector writer reads it to know whether the step is exact |
| `underlying_color` | `Option<DeviceColor>` | Fill color for uncolored patterns |
| `pattern_id` | `u32` | Unique ID for PDF dedup |
| `device_space_tile` | `bool` | `true` when tile element CTMs already bake in the pattern matrix |
| `flip_tile_y` | `bool` | `true` when the tile was authored Y-flipped (negative `d` in pattern matrix) |
| `stroke_params` | `Option<StrokeParams>` | When `Some`, `path` is a user-space stroke centreline |
| `overprint_mode` | `i32` | PDF OPM (0 or 1) |

When `stroke_params` is `Some`, the `path` is a user-space stroke centerline
and the renderer expands it to a fill outline using `PathStroker::stroke()`
with the full stroke parameters (width, cap, join, miter, dash). This is
used for pattern-stroked paths in PDF.

When `overprint_mode` is 1 and the tile contains CMYK images, zero-CMYK
pixels (0,0,0,0) are rendered with alpha=0 (transparent) instead of opaque
white, implementing the "no ink = don't paint" semantics required by the
PDF overprint specification.

### Group (PDF only)

```rust
Group { elements: DisplayList, params: GroupParams }
```

A PDF transparency group. Children are rendered offscreen and composited
onto the parent with the specified blend mode and opacity. Supports
isolated and knockout semantics. Produced by the PDF reader; the
PostScript interpreter does not generate these.

| Field | Type | Description |
|-------|------|-------------|
| `bbox` | `[f64; 4]` | Device-space bbox (`[x_min, y_min, x_max, y_max]`) |
| `isolated` | `bool` | When `true`, composite against a transparent backdrop |
| `knockout` | `bool` | When `true`, children composite against the initial backdrop, not siblings |
| `blend_mode` | `u8` | Blend mode for compositing onto the parent |
| `alpha` | `f64` | Group opacity (0.0–1.0) |
| `color_space` | `GroupColorSpace` | `Inherited` / `DeviceGray` / `DeviceRGB` / `DeviceCMYK` — the `/CS` entry on the `/Group` dict; drives whether renderers must track CMYK alongside sRGB for correct blend-mode math |

### OcgGroup (PDF only)

```rust
OcgGroup { elements: DisplayList, visibility: OcgVisibility }

pub enum OcgVisibility {
    Single { ocg_id: u32, default_visible: bool },
    Membership { ocg_ids: Vec<u32>, policy: MembershipPolicy, default_visible: bool },
    Expression { expr: VisibilityExpr, default_visible: bool },
}

pub enum MembershipPolicy { AllOn, AnyOn, AllOff, AnyOff }

pub enum VisibilityExpr {
    And(Vec<VisibilityExpr>),
    Or(Vec<VisibilityExpr>),
    Not(Box<VisibilityExpr>),
    Layer(u32),
}
```

A PDF Optional Content Group (layer). Children are rendered only when the
group's [`OcgVisibility`] predicate evaluates to `true` against the active
[`LayerSet`]. The renderer holds a `LayerSet` on `SkiaDevice` (or accepts
one through `render_to_rgba_with_layers`); each variant's `default_visible`
is the fallback used when the `LayerSet` has no explicit override for the
relevant OCGs. Produced by the PDF reader for `/OC BDC` marked content
blocks and XObjects with `/OC` entries.

All three variants are emitted: simple `/OC BDC` references produce
`Single`, OCMDs with `/P` policies produce `Membership`, and OCMDs
with `/VE` boolean expressions produce `Expression`. Each leaf OCG
in `Membership` or `Expression` can be individually toggled through
the `LayerSet`. See [`docs/PDF-LAYERS.md`](PDF-LAYERS.md) for the
runtime visibility evaluator.

The renderer's clip-op carve-out still applies: `Clip` and `InitClip`
elements inside an `OcgGroup` always execute even when the group's
visibility evaluates to false, so subsequent top-level elements inherit
the correct clip state.

[`OcgVisibility`]: https://docs.rs/stet-graphics/latest/stet_graphics/display_list/enum.OcgVisibility.html
[`LayerSet`]: https://docs.rs/stet-graphics/latest/stet_graphics/layer_set/struct.LayerSet.html

### SoftMasked (PDF only)

```rust
SoftMasked {
    mask: DisplayList,
    content: DisplayList,
    params: SoftMaskParams,
    mask_cache: Arc<Mutex<Option<Option<MaskRaster>>>>,
}
```

Content masked by a soft mask form. The mask display list is rendered to
grayscale (luminosity or alpha), then multiplied with the content's alpha
channel. Produced by the PDF reader only.

`mask_cache` holds the rasterized mask across bands and zoom levels: `None`
= not yet rasterized; `Some(None)` = rasterized and produced no visible
mask (memoized); `Some(Some(raster))` = populated. The raster is
invalidated when the render scale changes.

`SoftMaskParams`:

| Field | Type | Description |
|-------|------|-------------|
| `subtype` | `SoftMaskSubtype` | `Alpha` or `Luminosity` |
| `bbox` | `[f64; 4]` | Device-space bbox |
| `backdrop_color` | `Option<[f64; 3]>` | Backdrop RGB for luminosity masks (`None` = black) |
| `transfer_invert` | `bool` | Invert mask values (from `/TR {1 exch sub}`) |
| `has_nested_mask_scope` | `bool` | The mask form itself contained `gs`-set SMasks; renderer composites semi-transparent mask pixels onto the backdrop before extracting luminosity |
| `parent_clip_bbox` | `Option<[f64; 4]>` | Parent gstate's clip bbox at emit time — used as an upper bound on the cached raster size so unbounded shadings inside a sentinel clip can't blow out mask allocation |

## Page-Level Group Color Space

`DisplayList` also carries a page-level `GroupColorSpace`, settable via
`set_page_group_color_space()` and read via `page_group_color_space()`.
The PDF reader populates this when a page dictionary declares a `/Group /CS`
entry. Per PDF §11.6.7, the page group's colour space is the one in which
any contained transparency compositing must be performed. The rasterizer
uses this as a signal to maintain a parallel CMYK buffer alongside the
sRGB pixmap so blend-mode math (especially the inversion-sensitive
separable modes and the non-separable HSL modes) operates in the spec-
correct space.

## Path Representation

Paths in the display list use `PsPath`, a simple vector of `PathSegment`
values. All coordinates are in device space (already transformed through
the CTM at the reference DPI).

```rust
pub struct PsPath {
    pub segments: Vec<PathSegment>,
}

pub enum PathSegment {
    MoveTo(f64, f64),              // Start a new subpath
    LineTo(f64, f64),              // Straight line to point
    CurveTo {                      // Cubic Bezier curve
        x1: f64, y1: f64,         //   first control point
        x2: f64, y2: f64,         //   second control point
        x3: f64, y3: f64,         //   endpoint
    },
    ClosePath,                     // Close subpath (line back to last MoveTo)
}
```

A path is a sequence of subpaths. Each subpath starts with `MoveTo` and
consists of `LineTo` and `CurveTo` segments, optionally ending with
`ClosePath`. Quadratic curves (from TrueType fonts) are promoted to
cubics during construction.

Fill, Stroke, and Clip elements all carry a `PsPath`. The same path
type is used throughout — there is no distinction between fill paths and
stroke paths at the data level.

## Color Representation

`DeviceColor` is the universal color type in the display list:

```rust
pub struct DeviceColor {
    pub r: f64,           // sRGB red (or gray level)
    pub g: f64,           // sRGB green
    pub b: f64,           // sRGB blue
    pub native_cmyk: Option<(f64, f64, f64, f64)>,  // lossless CMYK roundtrip
}
```

Every color has an RGB representation (for rasterization). CMYK colors
additionally carry their native CMYK components in `native_cmyk` so the
PDF output device can emit `DeviceCMYK` without lossy RGB→CMYK conversion.

For Separation and DeviceN colors, the `spot_color` field on paint params
carries the ink name(s), tint value(s), and a pre-sampled tint transform
table. This lets the PDF device write Separation/DeviceN color spaces
while the rasterizer approximates them via the alternative color space.

## Print Production State

Each paint element (Fill, Stroke) carries the full print production state
at the time it was created:

- **Transfer functions** (`TransferState`): Pre-sampled 256-entry lookup
  tables, one function for all components (`gray`, from `settransfer` or a
  single `/TR` function) or one per component (`color`, `[R, G, B, Gray]`,
  from `setcolortransfer` or a four-function `/TR` array). Identity
  functions are `None`. Fills, strokes, text, images and all four shadings
  carry one. The front ends carry the function beside the colour and never
  apply it themselves.

  A transfer function adjusts the *device's* components just before
  output (PLRM 7.3; ISO 32000-1 §10.5), so the renderer applies it to the
  final RGB of each paint: a fill's colour, an image's pixels after
  conversion (on un-premultiplied colour), each colour a shading
  evaluates. `TransferState::rgb_tables` gives the function for each of R,
  G and B. The CMYK a paint records for overprint simulation is ink, and
  stays untransformed; the RGB an overprinting paint resolves from it takes
  the paint's function.

  Only fully opaque paints take their function (ISO 32000-1 §11.7.5.2):
  alpha 1 and the Normal blend mode, not the content of a `SoftMasked`,
  and inside no `Group` drawn with alpha below 1 or another blend mode.
  Elsewhere the page default, identity, applies, and a soft mask's own
  mask is rendered with none. (A transparent paint over an opaque one
  leaves the opaque one's function beneath it, where the spec would revert
  that region to the default, as Ghostscript does.) The PDF writer emits
  each function as `/TR2`, and `/TR2 /Identity` when it returns to
  identity.

- **Halftone screens** (`HalftoneState`): Screen frequency, angle, and
  spot function for gray and/or per-channel halftoning.

- **Black generation / UCR** (`BgUcrState`): Pre-sampled tables for
  black generation and undercolor removal functions.

- **Overprint** (`overprint`, `overprint_mode`, `painted_channels`):
  Overprint flag, OPM mode, and a bitmask of which CMYK channels are
  painted. The rasterizer uses this for overprint simulation; the PDF
  device emits `/OP`/`/op`/`/OPM` ExtGState entries.

- **Rendering intent** (`rendering_intent`): Which ICC rendering intent
  applies, as a `u8` with one encoding across every param struct:
  0=RelativeColorimetric, 1=AbsoluteColorimetric, 2=Perceptual,
  3=Saturation. RelativeColorimetric is the initial intent in both
  PostScript and PDF. Use the constants, the `RenderingIntent` enum and
  the `from_name` / `name` helpers in `stet_graphics::rendering_intent`
  rather than bare numbers, and `stet_graphics::icc::intent_from_byte` to
  decode for ICC conversion. CMYK sources honour it: `IccCache` reads the
  profile's `A2B1` for relative colorimetric, `A2B0` for perceptual and
  `A2B2` for saturation. The exception is a PDF/X output intent's CMYK,
  which is the output rather than a source: it is always shown relative
  colorimetric, and the intent governs conversions into it. (Before 0.8.2 the PDF reader wrote its own numbering here —
  0=Perceptual, 1=RelativeColorimetric — so display lists built from PDF
  input disagreed with this table.)

This data is carried per-element, not as a separate state stack, because
the display list is flat and may be rendered out of order (banded
rendering, viewport culling). Each element is self-contained.

## Coordinate System

All paths and coordinates in the display list are in **device space** at
the DPI specified during interpretation. The PostScript CTM (which maps
user space to device space) has already been applied.

- Origin is top-left (Y increases downward)
- Units are device pixels at the reference DPI
- The `ctm` field on paint params is typically identity for paths that
  have already been transformed, or carries a residual transform for
  images and shadings

For best fidelity, choose a reference DPI that matches your final output
resolution. See the [Viewer Guide](VIEWER-GUIDE.md#dpi-and-display-quality)
for details.

## Consuming Display Lists

### Iterate elements directly

```rust
for element in display_list.elements() {
    match element {
        DisplayElement::Fill { path, params } => { /* ... */ }
        DisplayElement::Stroke { path, params } => { /* ... */ }
        DisplayElement::Image { sample_data, params } => { /* ... */ }
        // ...
        _ => {}
    }
}
```

### Rasterize to RGBA

```rust
let rgba = stet_render::render_to_rgba(&list, width, height, dpi, None, false);
```

### Viewport rendering

```rust
let prepared = stet_render::prepare_display_list(&list);
let rgba = stet_render::render_region_prepared(
    &list, &prepared,
    vp_x, vp_y, vp_w, vp_h,
    pixel_w, pixel_h,
    dpi, None, None, false,
);
```

### Inspect structure

```rust
println!("{} elements", list.len());
for (i, elem) in list.elements().iter().enumerate() {
    match elem {
        DisplayElement::Fill { .. } => println!("[{}] Fill", i),
        DisplayElement::Stroke { .. } => println!("[{}] Stroke", i),
        DisplayElement::Image { params, .. } =>
            println!("[{}] Image {}x{} {:?}", i, params.width, params.height, params.color_space),
        DisplayElement::Text { params } =>
            println!("[{}] Text '{}' at ({:.0},{:.0})", i,
                String::from_utf8_lossy(&params.text), params.start_x, params.start_y),
        DisplayElement::TextRun { params } =>
            println!("[{}] TextRun {:?} ({} glyphs)", i, params.text, params.glyphs.len()),
        DisplayElement::Clip { .. } => println!("[{}] Clip", i),
        DisplayElement::InitClip => println!("[{}] InitClip", i),
        DisplayElement::ErasePage => println!("[{}] ErasePage", i),
        _ => println!("[{}] {:?}", i, std::mem::discriminant(elem)),
    }
}
```

## Stability

The display list IR is intended to be a stable extension point: adding a
new variant or a new field is meant to be additive, not breaking, for
third-party renderers that consume `DisplayList`.

### Match surfaces (`#[non_exhaustive]`)

The following enums are marked `#[non_exhaustive]`. New variants may be
added without notice; cross-crate `match` expressions **must include a
wildcard arm**:

- `DisplayElement` — the load-bearing element enum
- `ImageColorSpace` — image color spaces
- `ShadingColorSpace` — shading color spaces
- `SpotColorSpace` — Separation / DeviceN color spaces
- `UnicodeSource` — where a `TextRun` glyph's text came from

```rust
match elem {
    DisplayElement::Fill { .. } => { /* ... */ }
    DisplayElement::Stroke { .. } => { /* ... */ }
    // ... handle the variants you care about ...
    _ => {} // <- required: future variants land here
}
```

### Param structs (open, but extension-tolerant)

The param structs (`FillParams`, `StrokeParams`, `ImageParams`,
`ClipParams`, `TextParams`, `TextRunParams`, `ShownGlyph`, `ColorStop`,
the four shading param structs) are **not** `#[non_exhaustive]` — they are produced by code
across multiple stet crates (interpreter, PDF reader, renderer), and
`#[non_exhaustive]` would block all cross-crate construction including
`..Default::default()` updates.

Instead, these structs follow the convention that **new fields may be
added without a major version bump**. To remain forward-compatible:

- Read fields directly: `params.color`, `params.alpha`. Field access
  doesn't break when fields are added.
- Pattern-match with `..` to ignore unmatched fields:
  ```rust
  let FillParams { color, alpha, .. } = params;
  ```
- Don't construct these structs from outside the `stet-graphics` crate
  if you can avoid it; if you must, accept that adding fields is a
  source-breaking change for that construction site (but only that
  site — read paths still compile).

Each marked struct also implements `Default`, so you can use the
functional-update pattern within a single crate:
```rust
let p = FillParams { color, alpha: 0.5, ..FillParams::default() };
```

### Construction surfaces (open)

User-constructed types stay open (no `#[non_exhaustive]`):

- `Matrix`, `PsPath`, `PathSegment` — geometry primitives
- `DeviceColor` — color representation
- `LayerSet`, `Configuration`, `OcgVisibility` — user-driven layer
  policy types

These are explicitly intended to be built by external code; marking
them would force a builder API on every caller.
