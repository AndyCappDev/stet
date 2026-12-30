# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Breaking

- **`stet_core::graphics_state::ColorSpace::Separation` and `DeviceN`
  have a new field, `tint_tables`**, and **`GraphicsState` no longer has
  `cached_tint_table`**. A space's tint transform is now sampled into a
  table when a paint or image first needs one, and the table is kept
  with the space (see Changed). Code that builds either variant, or
  matches one without `..`, needs the field: `TintTables::new()` for a
  newly set space.

### Changed

- **Separation and DeviceN spaces are sampled only when something is
  drawn in them.** A space's tint table is its tint transform run at
  every point of a grid — 256 times for one colorant, 83,521 for four.
  `setcolorspace` built one for every space set, whether or not anything
  was drawn in it, and each image in the space built its own again. The
  table is now built by the first paint or image in the space, and
  shared by every copy of the space: those `gsave` and `save` make, and
  an Indexed space over it. Of two `pdftops` conversions, one now draws
  in 76 s where it took 125, and the other in 532 s where it took 657.
  A table converted to RGB from a CIE-based alternate is converted under
  the rendering intent in force when it is drawn with, as an image's
  already was, where a fill's was converted under the one in force at
  `setcolorspace`.

### Fixed

- **A tint transform that sets its own colour space no longer runs
  forever, and `--timeout` stops it.** `setcolorspace` runs a
  Separation or DeviceN space's transform to set the initial colour, and
  carries on with black when the transform fails, as Ghostscript does.
  It carried on too when the failure was the limit on nested calls, so a
  transform that set its own space and then the colour, 200 bytes of
  PostScript, ran both at every level down to that limit: 2^100 calls.
  It now raises `execstackoverflow` there. Such a loop also took the
  `--timeout` deadline, reported once, for the transform's own failure
  and went on; a deadline that has passed now fails everything run after
  it.
- **A Type 1 glyph with a malformed charstring is drawn as Ghostscript
  draws it.** An operator with fewer operands than it takes stopped
  `show`, `stringwidth`, `charpath` and the other show operators with
  `invalidfont`; it is now passed over and the rest of the glyph drawn.
  A glyph calling a subroutine the font does not have also stopped them;
  it now draws nothing and keeps the width it set; one calling a
  negative subroutine number ran subroutine 0 instead, which drew stray
  marks beside the text of a poppler `pdftops` conversion. `xshow`, `yshow` and
  `xyshow` left either glyph out without a word, and now draw it as the
  others do. The PDF reader, which runs the same charstrings, draws them
  the same way. A glyph that runs past the interpreter's limits, which
  no real font comes near, is `invalidfont` in every show operator,
  where `xshow`, and `stringwidth` and `charpath` in a CIDFont, left it
  out. `charpath` in a CIDFont with no glyph for a CID, not even CID 0,
  now moves by the font's `DW`, as `show` does, where it did not move.
- **PDF output draws a CIDFont's malformed Type 1 glyphs as the page
  render does.** A PostScript CIDFont with Type 1 charstrings is
  embedded as CFF, and the conversion dropped any glyph it could not
  run cleanly, so the PDF showed CID 0 in its place. It now converts the
  same glyph the page draws: an operator short of operands, a reserved
  operator, `div` by zero, a flex with too few points or a charstring
  cut off mid-number no longer loses the glyph, and a call to a missing
  subroutine keeps the glyph's width with no outline. A `seac` in a
  CIDFont draws nothing, as in Ghostscript, where the PDF showed CID 0:
  a `pdftops` conversion of a Source Han Sans document had a CID 0 mark
  on every page. `setcurrentpoint` away from the current point now
  continues the path from where it was, as Ghostscript and the page
  render do, where the PDF started a new subpath.
- **A page that sets Separation and DeviceN colour spaces no longer runs
  out of memory.** Setting such a space, and drawing an image in one,
  runs its tint transform at every point of a table — 256 times for one
  colorant, 83,521 for four — and stet frees memory only at `restore`,
  so whatever the transform allocated stayed. `pdftops` writes tint
  transforms that begin `2 array 1 array`, and two of its conversions
  stopped with `VMerror` at 2.4 and 2.5 GB whatever the output device:
  one page set a four-colorant space 41 times. The PLRM requires a tint
  transform to be a pure function, so the table is now built inside a
  save that is restored once it is done; that page now draws in 350 MB,
  and the other document's 25 pages in 800 MB. A transform that leaves
  things on the operand or dictionary stack, or writes into other
  objects, has that undone with the rest, where values it left on the
  stack piled up there, one set for each point of the table.

## [0.13.0] — 2026-12-15

### Added

- **`stet-tiny-skia` paints can leave colour channels unwritten.**
  `Paint` and `PixmapPaint` have a `write_mask` of red, green and blue;
  a channel left out stays the same distance below alpha as it was, so
  when channels hold ink as their complement it keeps the ink already
  there, while the paint still adds its coverage. This holds under
  every blend mode and with anti-aliasing. The default writes all three, so drawing is unchanged.
  Code that builds either struct field by field needs the new field or
  `..Default::default()`.
- **`ImageParams` says whether a stencil mask paints a CMYK colour.**
  The new `is_device_cmyk` field is true for an `ImageColorSpace::Mask`
  image whose fill colour is DeviceCMYK or ICCBased CMYK, as
  `FillParams::is_device_cmyk` is for a fill: a mask paints the current
  colour, so overprint mode 1 applies to it, and to no other image. The
  PDF reader sets it; the PostScript interpreter, which does not carry
  overprint on images, leaves it false. Code that builds `ImageParams`
  field by field needs the new field.
- **`DisplayList::retain_mut`** changes or removes a list's elements in
  place, as `Vec::retain_mut` does.

### Changed

- **PDF output takes far less memory.** The pages of a document are kept
  until the job ends, and their images were kept uncompressed, twice: a
  16-page document of large scans took 10.8 GB and now takes 1.2 GB. The
  images are now compressed as each page is done, and the outlines of
  glyphs, which the PDF has as text, are not kept.
- **Images read through filters take less memory, on every output
  device.** A filter that an image had read to its last byte kept its
  decoder and buffers until a `restore`: a document of 42,000 small
  `FlateDecode` images took 2.0 GB and now takes 250 MB. A JPEG whose
  header says it has far more rows than the image, as some encoders
  write it, is no longer decoded past the rows the image has: one page
  took 2.7 GB and now takes 430 MB.
- **PDF output writes repeated data once.** An image, colour profile or
  function used on several pages was in the file once for each use. Uses
  now share one copy: a document whose pages repeat their images went
  from 187 MB to 22 MB, and one with an ICC profile on every image from
  73 MB to 13 MB.
- **`stet-render`'s `PreparedDisplayList` is no longer `UnwindSafe` or
  `RefUnwindSafe`.** It keeps the passes of a page that composites in
  CMYK once the first render has split them, with the `IccCache` they
  were converted with, and `IccCache` holds colour transforms behind
  `Arc<dyn …>`, which are neither. Code that moves a prepared list into
  `std::panic::catch_unwind` needs `AssertUnwindSafe`.

### Fixed

- **`stet-render` from crates.io draws as stet's own builds do.** It
  depends on `stet-tiny-skia`, our copy of the rasteriser, which was
  last published as 0.11.4 in April. The copy's changes since then,
  made in 0.8.7, never reached crates.io: a path that overlaps itself had
  edges heavier than the shape's, an even-odd cut-out could leave a line
  along the edge it shares with its shape, and pixmaps were drawn
  through the slower general path. `stet-tiny-skia` 0.12.0 carries them,
  with this release's blend fixes below. The prebuilt binaries and
  builds from this repository always built the copy from source and
  were unaffected.

- **The CLI says why a job failed when the PostScript error handler
  could not.** A job stopped by `--timeout` printed only `Job N FAILED`;
  it now prints `Job N FAILED (timeout)`. The same holds for any other
  error that bypasses the handler. Errors the handler reports are
  unchanged.
- **An overflow of the operand, dictionary or execution stack can be
  caught by `stopped`**, like any other error. It ended the job, without
  an error message, since the error handler had no room to run. As the
  PLRM has it, `stackoverflow` now leaves an array of the operand stack's
  contents in its place, and `dictstackoverflow` pushes an array of the
  dictionary stack and resets it to `systemdict`, `globaldict` and
  `userdict`. An execution stack overflow was reported as
  `stackoverflow`, and an error with more than 20 dictionaries or 500
  operands on the stacks raised a second error in the handler.
- **`n copy` with fewer than `n` objects raises `stackunderflow`**, as in
  Ghostscript, not `stackoverflow`. A `copy` with no room for its copies
  leaves the stack as it was.
- **What `==` prints reads back as the same object.** Backslashes and
  parentheses in a string were written as they are, so `(x\\y\(z\))` came
  out as `(x\y(z))`. Lines were broken inside long strings and after the `/`
  of a name, and a backspace character came before the closing bracket of
  an array. A null is now `null`, a name may be longer than 256 characters,
  and no space follows the object, as in Ghostscript. `==only` and `pstack`
  do the same.
- **PDF output keeps the glyphs `glyphshow` shows.** They were missing
  from every page that also had text from `show`, as were the glyphs a
  CMap picks by name in a base font. They are now text, which can be
  selected and searched, whether or not the font's `Encoding` names them.
- **PDF output keeps every glyph of a CFF font that a job re-encodes in
  parts.** The codes of all but the first encoding were lost.
- **A PDF font embedded as a PostScript CIDFont program draws all its
  glyphs.** Those of the font's default width, which `/W` need not list,
  were missing; a font with `/lenIV -1` was garbled, as were the glyphs of
  every `FDArray` font but the first.
- **A malformed CIDFont no longer takes gigabytes of memory.** A table
  that has thousands of subroutines cover the same bytes was copied as
  it stood.
- **PDF output embeds Type 1 fonts whose glyphs are not encrypted**
  (`/lenIV -1`). They were written garbled, and readers drew nothing or
  another font.
- **PDF output shows `.notdef` where PostScript does.** A character the
  font's `Encoding` has no glyph for, often a space, did not advance in a
  Type 1 font, so the text after it moved left. In a CFF font, or one that
  is not embedded, a reader could draw a letter in its place.
- **A font's `Encoding` may have fewer than 256 elements.** A code past
  its end crashed the interpreter, or showed a glyph from whatever array
  came next; it now shows `.notdef`, as in Ghostscript. An `Encoding`
  made with `getinterval` is read from its own first element.
- **A font's `Metrics` is read as the PLRM defines it** (5.9.2). A
  two-number entry is the left side bearing and the width, and a
  four-number one the two as vectors; stet took the side bearing for the
  width in the first, and moved no glyph to a new side bearing. TrueType
  fonts and CIDFonts use their `Metrics` too, as Ghostscript's `eps2write`
  expects of the TrueType fonts it writes. The keys are character names
  (CIDs in a CIDFont): an entry under a character code no longer counts.
  An entry of any other form raises `typecheck` or `rangecheck`.
- **PDF output keeps the spacing a `Metrics` gives.** Text was spaced by
  the font's own widths.
- **`<< /a 1 /a 2 >>` gives `a` its first value**, as the PLRM's
  definition of `>>` does; stet kept the last.
- **Composite fonts nest.** A Type 0 font may have Type 0 fonts among its
  descendants (PLRM 5.10.3), five deep; one that was its own descendant
  crashed the interpreter. stet gave the nested font one byte
  at a time, so one that takes two raised `rangecheck`, and an escape could
  neither select a font for longer than a character in a nested font nor
  reach the font above it. `definefont`, `makefont`, `scalefont` and
  `selectfont` now carry a font's matrix into the Type 0 fonts below it, so
  `cshow` hands its procedure the base font at the size shown. A CMap's
  `bfchar` code may select in a nested font too. `definefont` and
  `composefont` refuse, with `invalidfont`, the fonts the PLRM bars as
  descendants — FMapType 7 and 8 under any font, and 3 under any but 3 and
  7 — and `definefont` inserts the `EscChar`, `ShiftIn` and `ShiftOut` a
  font needs.
- **`widthshow` in composite fonts of FMapType 4 and 5** compares with the
  font number times 128, plus the code (PLRM, `widthshow`); it took 256, as
  for the other types.
- **A composite font's matrix may move its base fonts.** The translation in
  a Type 0 font's `FontMatrix` was applied to CIDFonts and dropped for base
  fonts.
- **CID text in PDF output comes from the CIDFont that was shown** when a
  composite font's `Encoding` does not start with 0: the PDF named the
  first font of `FDepVector`.
- **Type 42 text in PDF output is readable.** PostScript finds a TrueType
  glyph through the font's `CharStrings` and never reads the TrueType
  `cmap` table, which pdftops, for one, leaves out. stet embedded the font
  as it was, and readers, with no way from a character to its glyph, drew
  boxes. The embedded font now has a `cmap` made from `CharStrings`, so it
  draws what the page draws, `.notdef` and its width included, whatever the
  glyphs are called. A Type 42 font that keeps its outlines in
  `GlyphDirectory`, as PScript5 writes them, is embedded with them; its
  text was missing.
- **`makefont` applies its matrix after the font's own.** It applied it
  before, so a translation all but vanished — `[10 0 0 10 3 5] makefont`
  moved the glyphs by 0.003 and 0.005 points, not 3 and 5 — and a font
  whose matrix slants, turns or stretches its glyphs came out the wrong
  shape under a second matrix that does. `selectfont` with a matrix did
  the same, and `scalefont` did not scale an earlier translation.
- **A CMap's `usematrix` transforms its font.** `beginusematrix` and
  `endusematrix` give a matrix for one of the fonts a CMap selects (PLRM
  5.11.4), which `composefont` now applies to that font as `makefont`
  would, its advance widths with it; stet kept the matrix and did nothing
  with it. `usecmap` carries a CMap's matrices to the one built on it.
- **PDF output places text by the whole font matrix.** Text turned by 90
  degrees by its font's matrix, as `[0 12 -12 0 0 0] makefont` does, was
  left out of the PDF, and a font matrix's translation was ignored. Fonts
  made from one CIDFont with different matrices all drew with the first
  one's. `TextParams::font_matrix` now has its translation in user space,
  where it was multiplied by 1000 for Type 1, 2 and 3 fonts, and
  `TextParams::font_size` is no longer 0 for turned text or negative for
  mirrored text. An outlined font (`PaintType` 2) turned by its matrix is
  stroked at its `StrokeWidth`, not at zero, and what follows outlined
  text in a PDF is no longer outlined with it, nor stroked at its width.
- **A Type 0 CIDFont without subroutines draws when it says so with
  zeros.** `/SubrCount 0` with `/SDBytes 0` raised `invalidfont`.
- **`glyphshow` by name on TrueType fonts, and `.notdef` for a missing
  glyph.** `glyphshow` raised `invalidfont` for every Type 42 font, whose
  `CharStrings` hold glyph indices rather than charstrings, and
  `undefined` for a name the font has no glyph for, where the PLRM has it
  show `.notdef`. Every show operator, `stringwidth` and `charpath` now
  do the same for a code whose `Encoding` name the font lacks: they drew
  nothing there and did not advance. `glyphshow` now applies a font's
  `Metrics`, as `show` does, and a Type 42 font's `stringwidth` and
  `charpath` read a `GlyphDirectory` (PScript5's way of embedding
  TrueType), as its `show` did; they measured and outlined the glyph in
  the `sfnts` data instead.
- **CID-keyed fonts whose glyphs are built by procedure.** A Type 1
  CIDFont, the CID-keyed counterpart of a Type 3 font, builds each glyph
  with its `BuildGlyph` procedure, given the CID (PLRM 5.11.3); stet
  raised `invalidfont` for every one. Every show operator, `stringwidth`,
  `charpath`, `cshow` and `glyphshow` now take them, glyphs set with
  `setcachedevice` are built once, and in vertical writing a glyph with
  `setcachedevice2` metrics advances by w1 and is drawn from its vertical
  origin. A Type 3 font that a CMap selects a CID in is given the code's
  last byte, and a CIDFont its procedure shows shows that CID, as the
  PLRM describes for fonts that stand in for base fonts in a composite
  font; stet gave it `.notdef`. A CIDFont is now given the `FontType`
  `defineresource` and `definefont` insert (PLRM Table 5.12): 9, 10 or 11
  for CIDFontType 0, 1 or 2, replacing a Type 2 CIDFont's 42; it had
  none. And `rootfont`, in the procedure of a composite font's
  descendant, is the composite font rather than the descendant.
- **A Type 3 glyph is drawn again at its size, and in its clip.**
  A glyph built with `setcachedevice` is kept and drawn again from its
  marks, which are in device space, and stet drew them again under any
  transformation: a glyph shown at one size and then again after
  `2 2 scale` came out at the first size. It is now built again under a
  transformation it was not built under. A glyph that clips to a region
  of its own, as every Type 3 font `pdftops` writes does, is drawn each
  time it is shown: the clip stayed where the glyph was first drawn, and
  the copies drawn after it were clipped away. Drawn again, a glyph is
  now clipped by the clip in force then, not the one it was first drawn
  inside. And a Type 3 glyph whose procedure shows another Type 3 font
  advanced by nothing: the other font's glyph cleared the width the
  procedure had set.
- **Text in Type 0 fonts with FMapType 2 to 8 draws through every kind
  of descendant font.** These composite fonts pick a descendant for each
  character by a byte mapping (PLRM 5.10.1), and stet drew only Type 1
  descendants: a TrueType (Type 42) or Type 3 descendant drew nothing
  and moved the current point nowhere. `pdftops` writes a PDF's TrueType
  text as FMapType 2 fonts over Type 42 descendants, so its pages came
  out without that text — 382 of the PostScript files we test with take
  this path. `stringwidth` gave every such character the same width,
  `charpath` added no outline, and `cshow` raised `typecheck`, whatever
  the descendant. These fonts now go through the path FMapType 9 fonts
  take, so every show operator, `stringwidth`, `charpath` and `cshow`
  works with a Type 1, Type 3, Type 42 or CIDFont descendant. The font
  number now goes through the font's `Encoding` to its descendant, as
  the PLRM describes, and `widthshow` keys on it. FMapType 6
  (`SubsVector`), which stet did not decode at all, is supported. A
  string that ends inside a code, or with an escape byte, and a font
  number past the end of `Encoding`, are a `rangecheck`, as in
  Ghostscript. Text extraction records each glyph with the code the
  string spells, as the `code` field documents, for FMapType 9 fonts
  over base fonts too, which recorded the descendant's byte.
- **A Type 3 glyph drawn by `charpath` can be shown and outlined
  again.** During `charpath` the glyph's procedure paints into the
  path, so the glyph it builds has no marks, and stet cached it anyway:
  every later `show` of that character drew nothing and every later
  `charpath` added no outline. `charpath` now runs the procedure every
  time, as Ghostscript does, and caches nothing.
- **Transparency on a PDF page whose group is DeviceCMYK composites in
  CMYK**, as Acrobat and Ghostscript do. Such a page names CMYK as the
  space it blends in, and stet blended it in RGB, so a colour at partial
  opacity, a blend mode, a group or a soft mask came out in colours CMYK
  compositing does not make: a blue at 22% opacity over white was
  (203, 220, 236) where Ghostscript gives (198, 205, 231), as stet now
  does, and areas over photos differed by up to 30 levels. The page is
  now drawn in passes that each hold some plates' ink — C, M and Y, then
  K, then three spot colours at a time on a page that overprints — and
  merged into ink shown through the CMYK profile as a DeviceCMYK image
  is. Every blend mode, group, knockout group and soft mask composites in
  CMYK, and overprint, overprint mode 1 and spot colours are simulated as
  Ghostscript's `-dOverprint=/simulate` does. A page with nothing
  transparent on it is drawn as before. This applies to every way of
  rendering a page: the CLI, the viewer, the library and the WASM
  viewer alike.

  An RGB paint takes its ink from the CMYK profile's B2A table, which
  converts colour into CMYK. stet's own profile, used where no other CMYK
  profile is installed, was published without one, so stet adds one,
  computed from the table the profile shows CMYK with: an RGB colour
  converts to ink that shows as that colour wherever the profile can
  print it, to within 0.4 ΔE on average. Black comes in below L\* 70, as
  in Ghostscript's profile, and RGB black converts to all four inks,
  which the profile shows as black. With stet's own profile, GWG 22.1's
  output-intent indicator, a black square until now, also shows as it
  does in Ghostscript.

  An `rg` colour on such a page now keeps the ink it is shown with, as
  ICCBased RGB and Lab colours under an output intent already did, so
  it is converted into CMYK once rather than twice. Converting a PDF to
  PDF writes that colour as the CMYK it composites as; it wrote the
  colour as shown, already converted once, in RGB.

- **A PDF image mask drawn more than once takes the colour of each
  drawing.** The reader keeps an image it has decoded for reuse, and for
  a stencil mask it kept the fill of the first drawing too: a mask drawn
  again after `k` or `scn` showed the first colour, one drawn again with
  a pattern or shading fill showed a flat colour, and one drawn again
  in overprint mode 1 with no ink painted anyway. The Ghent Workgroup's
  GWG 2.0 patch draws one mask in a spot colour and then in CMYK.

- **Japanese text in Adobe Illustrator EPS files is drawn.** Illustrator
  embeds a CID font's glyphs one by one in `GlyphDirectory`, adding
  more as the document needs them, and stet looked for glyphs only in
  the font's binary data, so the text vanished without an error, in
  horizontal and vertical writing, and in PNG and PDF output alike. A
  CIDFontType 0 font now takes its glyphs from `GlyphDirectory` when it
  has one, including glyphs added after the font was first used, and
  its subroutines from a `Subrs` array as well as from the binary data.
  `defineresource` also now gives such a font the `FontMatrix` the PLRM
  requires when it has none, `[.001 0 0 .001 0 0]`, scaling each of its
  `FDArray` fonts' matrices by 1000 to match, as Ghostscript does;
  without that the glyphs came out a thousandth of their size.
  Reported by @gitmaru0 (#50).
- **A transparency group drawn with a blend mode is blended once.** A
  PDF that sets a blend mode and then draws a group form, which is how
  Illustrator and InDesign write a Multiply or Screen object, had the
  blend mode applied twice: once to the group's content inside it and
  again to the finished group. The PDF specification starts a group's
  blend mode at Normal, as stet already did for its opacity and soft
  mask. A Multiply group of cyan over magenta came out with a blue of
  72 where it should be 131, as Ghostscript gives.
- **A PDF page whose transparency group is RGB blends in RGB.** A page
  group of `/DeviceRGB` (or another RGB or gray space) blended in CMYK
  whenever the document had a CMYK output intent; Ghostscript blends it
  in RGB, and stet now does too. A page group without a colour space in
  such a document still blends in CMYK. A page group whose `/CS` is an
  indirect reference to `/DeviceCMYK` is now recognised as CMYK; it was
  treated as having none. Reported by @hettich (#51).
- **White blended onto white stays white.** Black specks appeared along
  the anti-aliased edges of a white object blended onto white in Color
  Dodge, Hue or Saturation, as the Ghent Workgroup's blend-mode test
  patches draw them, inside a group. Taking a non-isolated group's
  content back out of its backdrop could round a colour a level past its
  opacity; Color Dodge read that as a source brighter than white, and
  Hue and Saturation divided zero by zero, and each painted black. Both
  the rounding and the two blend computations are fixed.
- **Hue, Saturation, Color and Luminosity follow the spec's ClipColor.**
  When blending pushed a channel below zero, the vendored rasteriser
  clamped that channel alone instead of pulling all three toward the
  luminosity, because it tested the wrong extreme. Luminosity of a dark
  source over a saturated backdrop showed it most: black over orange came
  out dark red instead of black, and now matches Ghostscript.
- **`/All` with a gray or RGB alternate paints every ink.** The
  Separation colorant `All` stands for every colorant at the tint, but
  when its alternate space was not CMYK stet gave it no ink at all.
  Simulated overprint and CMYK blending use that ink, so registration
  marks and text in `All` could vanish there, while the rest of the page
  drew them.
- **Overlay and Hard Light no longer panic a debug build.** Rendering
  either blend mode in a debug build of stet, or of a program linking
  it, could stop with "attempt to multiply with overflow" in the
  vendored rasteriser. A release build was not affected.

## [0.12.0] — 2026-11-28

### Fixed

- **The prebuilt binaries no longer carry two dependency versions
  crates.io has yanked.** The viewer was built with `async-executor`
  1.14.0, whose 1.14.1 fixes a use-after-free when a waker fires as an
  executor is dropped (reached through the viewer's Linux accessibility
  support), and with `clipboard-win` 5.4.1 (the Windows clipboard). They
  had been pinned in `Cargo.lock` since 0.8.0 and are now 1.14.1 and
  5.4.3. The musl binary has no viewer and was unaffected, and crates
  built from crates.io resolve their own versions.
- **`defineuserobject` after a `restore` no longer panics.**
  `defineuserobject` and `undefineuserobject` changed the `UserObjects`
  array, and userdict's entry for it, without recording the change for
  `restore`, so a `restore` freed an array grown inside the `save` while
  userdict still pointed to it, and the next `defineuserobject` crashed.
  dvips output that includes NeXT EPS figures does this on every page.
  Both writes are now undone by `restore`, as the PLRM requires. An index
  of 2³² or more no longer wraps around to a low slot: `defineuserobject`
  raises `limitcheck`, and `undefineuserobject` and `execuserobject` raise
  `rangecheck`. An index too large for memory raises `VMerror` instead of
  trying to allocate the array. Reported by @adamwilmer (#45).
- **`currentfile` returns a literal file, as the PLRM specifies.** It
  returned the file as it sits on the execution stack, executable. The
  Windows PostScript driver (PScript5) builds image data procedures as
  `[currentfile s /readhexstring cvx /pop cvx] cvx`, so with an
  executable file in the array, `image` ran the rest of the program
  instead of reading its data, and such files could crash at the next
  `restore`. Reported by @adamwilmer (#46).
- **`stop` and errors inside a `resourceforall` or `filenameforall`
  procedure reach the enclosing `stopped`, and `exit` ends the
  enumeration.** The two had been swapped: `stop`, and with it any error
  the procedure raised, quietly ended the enumeration as if it had
  finished, while `exit` escaped to an enclosing loop or raised
  `invalidexit`. Both now behave as in Ghostscript.
- **A `restore` that would free something still in use raises
  `invalidrestore` instead of crashing.** `/sv save def { sv restore 1
  pop } exec` restored while the procedure that called it was still
  running, and the interpreter crashed reading its next element. So did a
  `restore` inside a loop's procedure (`repeat`, `for`, `loop`, `forall`
  and its array, string or dictionary, `pathforall`), and inside a
  procedure an operator calls and then carries on from: an `image` data
  procedure, `kshow` and `cshow`, a Type 3 `BuildChar`, a transfer, spot
  or tint function, a form's or pattern's `PaintProc`, and the procedures
  of `resourceforall` and `filenameforall`. Each is now `invalidrestore`,
  as on Ghostscript, even when everything the program passed in is older
  than the save: Ghostscript keeps each operator's own working state on
  its execution stack, newer than any enclosing save. The one difference
  is a form whose dictionary predates the save, where Ghostscript lets the
  restore through and `execform` then leaves a graphics state the program
  never set; stet refuses it. A `restore` that is the last thing its
  procedure does is still legal, as there. Reported by @adamwilmer (#46).
- **What an `EndPage` procedure leaves on the operand stack besides its
  answer is discarded**, at `showpage`, `copypage`, `setpagedevice`, a
  `restore` that switches page devices, and the end of a job, as in
  Ghostscript. It used to stay, under the program's next operand. At a
  `restore` that also fixes a crash: the restore could reclaim an object
  EndPage had just left there. And a `restore` whose EndPage leaves a
  newer dictionary on the dictionary stack now raises `invalidrestore`,
  where stet silently popped it. Part of #46.
- **`restore` reverts what `cvs`, `cvrs`, `join`, `resourceforall` and
  `filenameforall` wrote into a string older than the `save`.** They wrote
  without the backup every other string write keeps, so the restore left
  their output in place. Found with #46.
- **A Type 3 glyph procedure's graphics state stays its own.** An error
  in BuildChar or BuildGlyph left the glyph's coordinate system (and
  everything else the procedure had set) in place after `show`, `xshow`,
  `charpath` and the other show operators, and a `gsave` the procedure
  forgot to match surfaced at the program's next `grestore`. Both are now
  undone, error or not, as in Ghostscript. `execform` likewise no longer
  leaves the form's matrix and clip behind when its PaintProc fails, and
  a `gsave` left unmatched by a pattern's PaintProc no longer surfaces
  after `makepattern`. Found with #46.
- **A pattern made, or a form first drawn, inside a transparency group or
  under `nulldevice` is no longer empty.** `makepattern` and `execform`
  captured the procedure's marks from the page, but marks go to an open
  transparency group, or nowhere under the null device. The pattern
  painted nothing wherever it was used, the form drew nothing for the rest
  of the job (`execform` keeps its first drawing), and inside a group the
  pattern's cell was drawn once into the group, at the page's top left. A
  pattern's procedure now draws as on a device of its own, as the PLRM
  specifies and as in Ghostscript, and a form's first drawing is kept
  whatever is current. The pattern's procedure now also has a graphics
  state stack of its own, so one `grestore` too many no longer pops a
  `gsave` of the program's. Found with #46.
- **`restore` leaves the dictionary stack as it is.** It popped every
  dictionary pushed since the `save`, so a dictionary older than the
  save, begun after it, was gone afterwards and the program's next `end`
  or name lookup went to the wrong dictionary. The PLRM says `restore`
  does not alter the dictionary stack, and Ghostscript leaves it alone; a
  dictionary on it newer than the save still makes `restore` raise
  `invalidrestore`. Found with #46.
- **Nested `save`s no longer cost memory in proportion to their depth.**
  Each `save` copied the whole graphics state stack, which every `save`
  deepens by one, so N outstanding saves held about N²/2 copies of the
  graphics state: 800 took 490 MB, and 10,000 could not finish. A `save`
  now records only the stack's length, about 5 KB each at any depth: 800
  take 17 MB, and 100,000 take 490 MB. Found with #46.
- **`ReusableStreamDecode` applies the `/Filter` and `/DecodeParms` of
  its parameter dictionary.** It ignored them and buffered its source
  undecoded, to the source's end: over `currentfile`, that swallowed the
  rest of the program, which never ran, and the job still reported
  success. Aspose.Words writes every image this way (`currentfile <<
  /Filter [/ASCII85Decode /DCTDecode] >> /ReusableStreamDecode filter`),
  so such documents lost everything from the first image on. The stream
  now holds what the last filter decodes, read to its end of data, and
  the program carries on after it; the errors for a bad `/Filter` or
  `/DecodeParms` are Ghostscript's. A reusable stream also stays open at
  its end as the PLRM specifies, so `resetfile` and `setfileposition`
  read it again where they failed, and `bytesavailable` there is 0, not
  -1. Reported by @adamwilmer (#47).
- **A `notdefrange` maps every code in its range to its one CID**, as
  Adobe TN 5014 and Ghostscript have it. stet counted up from it, like a
  `cidrange`, so every code after the first in such a range drew a
  later CID's glyph instead of the one the CMap names.
- **`composefont` over a base font draws its text.** A CMap-keyed Type 0
  font whose CMap maps codes with `bfchar` or `bfrange` to character codes
  or glyph names in a base font, such as Helvetica, drew nothing and
  advanced 1000 units a code: stet took every descendant for a CIDFont,
  read only the CMap's CID mappings, and used one `usefont` for the whole
  CMap. Each mapping now selects the descendant its `usefont` names, and a
  base font shows the code or glyph name it is given, in `show` and its
  spacing variants, `xshow`, `yshow`, `xyshow`, `cshow`, `stringwidth`
  and `charpath`, through the composite font's matrix; PDF output draws
  a CIDFont at any font number, where it drew only the first descendant's
  glyphs. `widthshow` takes any integer with a composite font and
  compares it as PLRM 5.11 gives it. A code also takes its length from a
  mapping when no mapping of the codespace's length holds it, as
  Ghostscript reads it: Aspose.Words writes a two-byte codespace over
  one-byte codes. Reported by @adamwilmer (#48).
- **`cshow` gives its procedure each glyph's width.** It pushed `0 0` for
  every character, whatever the font. With a composite font the procedure
  now also runs with the selected descendant, at the composite font's
  size, as the current font, and `rootfont` gives the composite font, as
  the PLRM specifies.
- **`kshow` refuses a composite font or a CIDFont** with `invalidfont`, as
  the PLRM specifies, instead of showing the string a byte at a time.
- **Adobe Photoshop EPS files paint their images in colour.** They ask
  `statusdict /processcolors` whether the device prints colour, and
  stet did not define it, so they painted every image from its gray
  composite. `processcolors` now gives the number of colours the device
  paints in: 3, and 1 after `nulldevice`, as in Ghostscript.
  `setpagedevice` also keeps the device's own `ProcessColorModel`: it
  recorded any model a job asked for, though the device went on
  painting in RGB, so `currentpagedevice` reported a model the device
  did not use. Reported by @gitmaru0 (#49).
- **The `stet` command converts CMYK with stet's own CMYK profile when
  none is installed.** It looked for a system profile (Ghostscript's or
  colord's) and, finding none, converted CMYK with the PLRM formulas, so
  the same file came out in other colours on a machine without
  Ghostscript: pure cyan was (0, 255, 255) where Ghostscript paints
  (0, 174, 239). It now uses the CMYK profile stet carries
  (`CGATS001Compat-v2-micro`, SWOP), as the `stet` library always does.
  `--no-icc` still selects the formulas (#49).
- **`stet-pdf-reader` gives a document opened without a colour cache
  stet's own CMYK profile when the machine has none.** `from_bytes` and
  `from_owned` looked for the system's and, finding none, left CMYK to
  the PLRM formulas, so a document's CMYK came out in other colours on
  such a machine: pure red was (255, 0, 0), where with a profile it is
  (237, 28, 36). The reader already used its own profile with
  `set_host_files` off; it now does so with it on, too, when the search
  finds nothing it can use.
- **`setpagedevice` merges a request's `Policies` into the device's.**
  PLRM 6.2.7 says changes to `Policies` "are cumulative", and stet
  replaced the whole dictionary with the request's. Each device was
  starting with an empty one in any case. Devices now start with
  Ghostscript's policies (`PolicyNotFound 1`, `PageSize 0` and a
  `PolicyReport` that does nothing). `InputAttributes` and
  `OutputAttributes` merge the same way, as in Ghostscript.
  - **Bad values raise errors:** a value for any of the three that isn't
    a dictionary gives `typecheck`; a `PolicyNotFound` that isn't an
    integer from 0 to 7 gives `typecheck` or `rangecheck`; and a
    `PageSize` policy that isn't an integer gives `typecheck`.
  - **A request that fails leaves the page device, the page and the
    graphics state as they were.** Its `EndPage` still runs, with reason
    2, as in Ghostscript.
- **`setpagedevice` applies the `Policies` to requests the device cannot
  satisfy.** It stored every request, so `<< /Duplex true >>` read back
  as a duplex device, `<< /NumCopies -1 >>` was taken as it was, and a
  `PolicyNotFound` of 0 had no effect. As in PLRM 6.2.7 and Ghostscript,
  such a request is one for a parameter the device does not have, or for
  a value it cannot take: a `NumCopies` that is not a count, `Margins` or
  `HWResolution` that are not two numbers, a `UseCIEColor` that is not a
  boolean, or a colour model other than the one the device renders in
  (`ProcessColorModel`, `ColorModel`, `Separations`, the
  `Red`/`Green`/`BlueValues`).
  - **The default policy, 1, ignores such a request**: the page device
    keeps its value, or has no entry for a parameter it does not have.
    The `PolicyReport` procedure is called, after `BeginPage`, with a
    dictionary of the keys it ignored and their policies.
  - **Any other policy is a `configurationerror`**, which leaves the
    page device as it was. `$error /errorinfo` holds the key and value,
    and `handleerror` prints them (`ErrorInfo: Duplex true`) and clears
    them. `$error` now has `errorinfo`, null until then.
  - **The media requests are always taken** (`MediaType`,
    `MediaPosition`, `Orientation` and the rest), as are
    `SeparationColorNames` and `ImagingBBox`, which every device now
    has, as in Ghostscript. Neither is applied: there is one medium, of
    any size, and the whole page is imaged.
  - **`BitsPerPixel`, `Colors` and `PageCount` keep the device's values
    silently**, under any policy, as in Ghostscript.
- **`setpagedevice` raises the errors Ghostscript raises for a malformed
  value**, and leaves the page device as it was. It stored the value.
  - **`typecheck`** for a value of the wrong type: an `Orientation`,
    `MediaPosition` or `LeadingEdge` that is not an integer or null, a
    `PageOffset` that is not an array of numbers, a `PageSize` that is not
    an array, or an `Install` that is not executable.
  - **`rangecheck`** for one out of range: an `Orientation` other than 0
    to 3, a negative or non-integer `MediaPosition`, or a `PageOffset`
    shorter than two.
  - **`undefined`** for an `OutputDevice` there is no device for. The
    page device used to become the request alone, so a later
    `currentpagedevice /PageSize get` failed.
  - **A `PageSize` that is not a pair is ignored**, the size kept, as in
    Ghostscript.
- **A `PageSize` that is not two positive numbers goes to the `PageSize`
  policy**, as in Ghostscript. It was taken, with a warning, and a side
  that was not positive came out the length of US Letter's. Under the default policy, 0, such a request is a
  `configurationerror`; 1 keeps the previous size and reports it; 7
  imposes it, which is a `rangecheck`, or a `typecheck` for a size that
  is not numbers. A size over the limit is still taken, and the page
  clamped to the limit with a warning, where Ghostscript refuses it.
- **`EndPage` must return a boolean.** `showpage`, `copypage`, and
  `setpagedevice` and `restore` when they deactivate the device, raise
  `typecheck` otherwise, as in Ghostscript, and the page does not go
  out. A result that was not a boolean counted as `true`, and an
  `EndPage` that was not a procedure, or was an empty one, was skipped
  as if the device had none, so the page went out anyway.
- **`Install` and `BeginPage` run when they are an operator or a name**,
  as in Ghostscript, as well as a procedure. Only a procedure ran.

## [0.11.0] — 2026-11-18

### Breaking

- **`stet_core::context::GroupKind::Transparency` has a new field,
  `composite_at_begin`**: set for a group opened with Ghostscript's
  `.begintransparencygroup`, whose opacity and blend mode are recorded
  when it begins (see Added). Code that builds the variant or matches it
  without `..` needs the field. Contributed by @nielsbosma (#32).
- **`stet_graphics::device::ImageParams` has a new public field, `jpeg`**,
  an image's JPEG data when the interpreter keeps it (see Added). Code
  that builds `ImageParams` with a full struct literal needs the field
  (`jpeg: None`), or `..Default::default()`. Contributed by
  @nielsbosma (#42).
- **`stet_core::file_store::FileStore::get_embedded_file` returns
  `Option<EmbeddedFile>`**, not `Option<&'static [u8]>`, so that it can
  hand back files a host program supplies at run time (see Added).
  `EmbeddedFile` dereferences to `[u8]`: a caller that reads the bytes
  passes `&data` where it passed `data`, and one that kept the `'static`
  slice holds the `EmbeddedFile` instead. Contributed by
  @nielsbosma (#34).

### Added

- **The largest page a PostScript or EPS file may declare can be
  raised.** Pages are clamped to 14400 pt (200 inches) a side, which cut
  off real large-format artwork: an Illustrator EPS of a 204-inch banner
  lost its last 4 inches. `InterpreterBuilder::max_page_size(points)`,
  `Context::max_page_size_points` and the CLI's `--max-page-size <PT>`
  set the limit; `f64::INFINITY` (`inf` on the command line) removes it.
  The default is unchanged. Contributed by @nielsbosma (#36).
- **`InterpreterBuilder::default_page_size(width, height)` sets the page a
  PostScript job starts on** when the program asks for none; the default
  stays Letter. It is a default rather than an override, unlike the CLI's
  `--page`: a program's own `setpagedevice` still changes the page, and an
  EPS file still gets its bounding box. `render_to_display_list`, `render`
  and `render_to_pdf` all use it. Contributed by @nielsbosma (#44).
- **Ghostscript's transparency-group form, `dict llx lly urx ury
  .begintransparencygroup`,** and its `.pushpdf14devicefilter` /
  `.poppdf14devicefilter` brackets, which do nothing in stet. A group
  opened with `.begintransparencygroup` is composited with the opacity
  and blend mode current when it began, as in Ghostscript, so its
  `examples/transparency_example.ps` now renders as `gs
  -dALLOWPSTRANSPARENCY` does instead of stopping at
  `.pushpdf14devicefilter`. `begintransparencygroup` is unchanged.
  Contributed by @nielsbosma (#32).
- **`InterpreterBuilder::keep_jpeg_data()` keeps JPEG images in display
  lists as their JPEG data**, not their samples, for a consumer that
  writes images out as they are, such as an SVG writer. A page of
  photographs then never holds them decoded: an EPS of 3,320 photographs
  that ran out of memory decoded (3.5 GB of samples) peaks at 522 MB. It
  applies only where every JPEG reader shows the data as stet decodes it;
  anything else is decoded as before. `render()`, `render_to_pdf()` and
  `image_samples_to_rgba` decode kept images, and
  `DisplayList::decode_kept_jpeg()` decodes a whole list. Off by default.
  Contributed by @nielsbosma (#42).
- **A program embedding stet can supply resource files stet does not
  ship,** such as CJK CMaps and CIDFonts, with
  `FileStore::set_embedded_provider`. `findresource`, `resourcestatus`
  and `file` find them as they find stet's own resources, and under
  `--safer` or a `FileAccess` policy a supplied file is treated as
  built-in only when it is opened by its exact name. Contributed by
  @nielsbosma (#34).
- **CJK fonts a file names but the machine lacks can be drawn with a
  substitute for their character collection,** as Ghostscript's
  `cidfmap` does. `.CIDFontSubstitutes` maps a collection (`/Japan1`,
  `/GB1`, `/CNS1`, `/Korea1`) to the CIDFont to use in place of one that
  is missing; it is empty by default, so nothing changes until a program
  registers a substitute. `findfont` of a `CIDFontName-CMapName` name
  such as `Ryumin-Light-90ms-RKSJ-H` composes the font from the CIDFont,
  or its substitute, and the CMap. `/Font` and `/CIDFont`
  `resourcestatus` report such fonts as available to load (status 2),
  which Ghostscript's CJK test files check before every glyph.
  Contributed by @nielsbosma (#34).

### Fixed

- **Type 0 fonts with the escape, 1/7, 9/7, double-escape and shift
  mappings (`FMapType` 3, 4, 5, 7 and 8) choose their fonts as the PLRM
  says.** The font number now selects a font through the font's
  `Encoding`, an escape or shift byte switches fonts for the rest of the
  string, and those bytes are not drawn as characters. `show` and
  `xyshow` match Ghostscript for every mapping. `cshow` gives its
  procedure the decoded character code, one per character, rather than
  one entry per byte. Contributed by @nielsbosma (#29).
- **A page built without the `render` feature reports its own size.**
  `render_to_display_list` in a `default-features = false` build gave
  every page Letter's dimensions, whatever an EPS bounding box or a
  program's `setpagedevice` had made it. Contributed by @nielsbosma (#44).
- **A `pdfmark` called without a test for it no longer stops the job when
  the output is not PDF.** Rendering to PNG, the viewer or WASM leaves
  `pdfmark` undefined, so prologues that test `/pdfmark where` take their
  printer branch. A file that calls it without a test, as files written
  for Distiller or Ghostscript do, used to stop with `undefined`. The call
  now pops its operands down to the mark and records nothing, as
  Ghostscript does on a device that ignores pdfmarks. `where` and `known`
  still report `pdfmark` as undefined. Contributed by @nielsbosma (#27).
- **`[ pdfmark`, with no type tag, raises `stackunderflow`** as in
  Ghostscript, not `typecheck`; this applies to PDF output too. Errors
  from an unguarded call are reported as `pdfmark`. Contributed by
  @nielsbosma (#27).
- **CID-keyed text reads each code at the length the CMap's codespace
  gives it** (Adobe TN 5014). Codes were read at the width of the first
  codespace range, so in `90ms-RKSJ-H`, whose first range is one byte
  wide, every two-byte Shift-JIS character came apart into two codes and
  drew two `.notdef` glyphs. `show`, `cshow`, `xshow`, `xyshow`,
  `widthshow` and text extraction all see the same codes. Contributed by
  @nielsbosma (#33).
- **A CMap keeps every block of mappings, and uses the CMap it names
  with `usecmap`.** Each `endcidrange`, `endcidchar` or `endnotdef…`
  block replaced the ones before it, so a CMap kept only its last block
  of at most 100 entries, and a `usecmap` parent was never read. A code
  now takes its CID from the nearest CMap in the chain that maps it, so
  `UniJISPro-UTF8-V` gives its own vertical forms rather than its
  parent's horizontal ones; `notdefchar` and `notdefrange` are used too.
  Contributed by @nielsbosma (#33, #34).
- **`glyphshow` with an integer shows that CID when the current font is
  a CIDFont**, as the PLRM says, instead of raising `typecheck`.
  Contributed by @nielsbosma (#33).
- **`resourcestatus` gives status 2 for a resource that is not loaded
  but whose file is there** (PLRM 3.9). Categories built on the Generic
  implementation answered `false`. Contributed by @nielsbosma (#33).
- **`filenameforall` gives back names spelled as the template spells
  them.** On Windows, `(fonts/*.pfb)` listed `fonts\a.pfb`, a name the
  program never wrote, and on every system `./` and doubled separators
  were dropped. Each name now keeps the template's own text, with only
  its wildcard components replaced, as in Ghostscript. Reported by
  @nielsbosma.
- **`filenameforall` and `resourceforall` templates follow the PLRM:**
  `\` makes the next character literal (`(x\\*y)` matches only `x*y`),
  and `[` is an ordinary character rather than the start of a character
  class. On Windows `\` separates path components in a `filenameforall`
  template, as `/` does.
- **`filenameforall` raises `rangecheck` when a name does not fit the
  scratch string**, as the PLRM and Ghostscript do, rather than passing a
  truncated name that may be some other file's; and `invalidaccess` for a
  template it cannot read or a scratch string it cannot write.

## [0.10.0] — 2026-11-09

### Breaking

- **A tiling pattern's `TilingType` reaches the display list and the
  PDF output.** `PatternFillParams` and `stet_pdf_reader`'s
  `TilingPattern` have a new `tiling_type` field, set from a PostScript
  pattern and from a PDF pattern's `/TilingType`: 1 lets a device round
  the step to whole pixels, 2 asks for the exact step. PostScript converted to PDF wrote `/TilingType 1` for every
  pattern and now keeps the pattern's own. Rendering is unchanged, since
  the rasteriser does not read it; a vector writer can. A PDF value
  outside 1 to 3 is read as 1. Code that builds either struct itself
  needs to set the new field. Contributed by @nielsbosma (#38).
- **`stet_core::file_store::FilterKind::SubFileDecode` has two new
  public fields, `matched` and `found`**, the filter's progress through
  its end-of-data marker (see Fixed). Code that builds the variant with a
  struct literal needs them; `FilterKind::sub_file_decode` builds one
  without naming them. Contributed by @nielsbosma (#26).
- **`stet_core::file_store::FileHandle::StringSource`'s `data` is an
  `Arc<Vec<u8>>`**, so the scanner can hold a source's bytes while it
  allocates (see Fixed); `FileStore::shared_remaining` hands out that
  share. Code matching the variant reads the bytes through the `Arc`
  unchanged. Contributed by @nielsbosma (#20).
- **`stet_graphics::color::CieDefParams` and `CieDefgParams` have new
  public fields:** `range_hij` and `decode_def`, and `range_hijk` and
  `decode_defg` — the `/RangeHIJ(K)` and `/DecodeDEF(G)` stages of their
  colour spaces (see Fixed). Code that builds either with a struct literal
  needs the fields. Both are now `#[non_exhaustive]`, as this entry
  promised when the fields were added, so a later field is not a breaking
  change: build one from `Default` (identity ranges and decoding, no table)
  and set its fields.
- **An axial or radial shading's colour stops are shared, so a page that
  draws the same gradient many times holds it once.**
  `AxialShadingParams::color_stops` and `RadialShadingParams::color_stops`
  are `Arc<[ColorStop]>` rather than `Vec<ColorStop>`, and the PDF reader
  hands every use of a shading the stops it sampled the first time, where
  it copied them for each. Page 16 of a Keynote export drawing 4,524
  gradients peaks at 224 MB rather than 1,068 MB and renders in 0.6 s
  rather than 1.0 s, unchanged in output. Code that builds either struct
  makes the field from a `Vec<ColorStop>` with `.into()`; code reading it
  is unchanged.
- **A display-list element takes 496 bytes rather than 752.** Every element
  is the size of the largest kind, and the largest were the rare ones, so
  `DisplayElement::Text` and `DisplayElement::PatternFill` now hold a
  `Box` of their params, and `ClipParams::stroke_params` is an
  `Option<Box<StrokeParams>>`. A page of a million fills holds about
  250 MB less. Code that builds one of these wraps the params in
  `Box::new`; code reading them is unchanged.
- **`stet_core::graphics_state::PatternData` is `#[non_exhaustive]`.** It
  gained `shading_background` in 0.8.5, a break accepted then with the
  marker deferred to a breaking release. Build one from the new `Default`
  (a coloured tiling pattern with an empty tile) and set its fields.
- **`stet_core::context::Context::rand_seed` is gone**, replaced by
  `rand_state` when `rand` became Ghostscript's generator (see Changed).
- **`stet_ops::misc_ops::op_break` is gone**, with the `break` operator
  it implemented (see Fixed).
- **Three deprecated items are removed** (see Removed):
  `stet_viewer::run_viewer`, `stet_pdf_reader::content::cid_unicode`, and
  `stet_graphics::icc::intent_from_pdf_byte`.

### Added

- **`deny_host_access()` keeps documents away from the computer stet runs
  on.** By default PostScript can read, write, delete and rename files,
  as in Ghostscript with `-dNOSAFER`. A program rendering documents it did
  not write calls `stet::deny_host_access()` (also in `stet_pdf_reader`
  and `stet_fonts::host`) once, before the first document. For the rest of
  the process, `file`, `run`, `deletefile` and `renamefile` raise
  `invalidfileaccess`, `status` and `filenameforall` see only embedded
  resources, `%stdin` reads as empty and a `%stdout` or `%stderr` file
  discards what is written to it. No installed font, CMap file or system
  color profile is read, by the PostScript interpreter or the PDF reader.
  It cannot be undone. In the PDF reader it switches every document's
  `set_host_files` off, and `host_files()` reports it. Contributed by
  @nielsbosma (#21).
- **`FileAccess::Safer` restricts one interpreter's file access the way
  Ghostscript's `-dSAFER` does, without changing how pages render.**
  `Interpreter::builder().safer()` (or `.file_access(FileAccess::Safer)`)
  lets programs read only stet's resource folder, the installed fonts stet
  has found, and what `Interpreter::permit_read`, `permit_write`,
  `permit_control` and `permit_all` allow, each a folder and what is
  inside it or one file, like Ghostscript's `--permit-file-read`,
  `--permit-file-write`, `--permit-file-control` and `--permit-file-all`.
  Any permit turns `Safer` on. Anything else is `invalidfileaccess`,
  whether or not it exists, and `status` and `filenameforall` do not see
  it. Symbolic links and `..` are resolved before a path is judged.
  `renamefile` needs control on both names and write on the new one.
  Unlike `deny_host_access()`, fonts, CMaps and colour profiles stet finds
  itself are read as before, and `%stdin`, `%stdout` and `%stderr` work.
  `stet_core::file_access` holds the rule; `Context` carries it as
  `file_access` and `file_permits`, with `Context::permit`.
- **`--safer`, `--permit-read`, `--permit-write`, `--permit-control` and
  `--permit-all` on the command line**, for `stet` and `stet text`: the
  same restriction, with Ghostscript's `-dSAFER` and `--permit-file-…`
  meaning. Each permit takes a folder or one file, may be repeated, and
  implies `--safer`; one naming a folder that does not exist stops the
  command with an error. stet's own output (`-o`) is unaffected.
- **`keep_partial_pages()` keeps what a job painted before an error.**
  With `Interpreter::builder().keep_partial_pages()`, `render`,
  `render_to_display_list` and `render_to_pdf` return the pages shown
  before the error plus the one being painted when it happened, instead of
  failing, and `Interpreter::last_error()` says what the error was. A job
  stopped by its timeout ends the same way, with what it painted. Off by
  default. Contributed by @nielsbosma (#22).
- **`stet_render::render_region_with_background` renders a region
  without the white paper.** With `PageBackground::Transparent` the
  unpainted area stays clear and the result is straight-alpha RGBA, as for
  a whole page from `render_to_rgba_with_background`; with `White` it is
  `render_region`, whose output is unchanged. `image_samples_to_rgba`
  gives a display-list image's samples as premultiplied RGBA, colour
  converted and its colour key applied, for a consumer that takes images
  out of a display list. Contributed by @nielsbosma (#23).

### Changed

- **`render_to_display_list` no longer holds each page twice.** The
  page's display list goes to the caller, not a copy of it, so a page
  with millions of marks needs far less memory: `mandelbrot.ps`, with
  1,098,304 `rectfill`s, peaked at 1.6 GB rather than 2.7 GB. The browser
  build keeps its pages the same way. A custom `OutputDevice` can take
  part through the new `reads_display_list()`, which defaults to `true`;
  a device that answers `false` is handed an empty list when display lists
  are being captured. `DisplayList::shrink_to_fit` is also new.
  Contributed by @nielsbosma (#37).
- **`rand` gives Ghostscript's sequence, so a program drawing with it
  draws what Ghostscript draws.** It is now Park and Miller's "minimal
  standard" generator (multiplier 16807, modulus 2³¹−1), the one Adobe
  documents and Ghostscript implements, starting from 1. `srand` brings
  its seed into range as Ghostscript does, and `rrand` returns the
  generator's current state, so handing it back to `srand` resumes the
  sequence; it returned the last seed before. Any page drawn with
  `rand` comes out differently from earlier versions of stet.
  `stet_core::context::Context::rand_seed` is gone; `rand_state` holds
  the state. Contributed by @nielsbosma (#30).
- **A failed render names its PostScript error.** `render`,
  `render_to_display_list` and `render_to_pdf` reported any error a
  program raised as `PostScript error: stop`. They now give its name and
  the command that raised it, such as `PostScript error: undefined in
  nosuchoperator`. Code that matched the text `stop` needs updating.
  Contributed by @nielsbosma (#22).
- **`stet-fonts`, `stet-graphics`, `stet-pdf-reader` and `stet` are
  `#![forbid(unsafe_code)]`.** None contained any; the attribute keeps it
  that way.
- **`LICENSE-URW-FONTS` now cites URW++'s authorisation of the OFL for
  the embedded fonts, where it gave stet's reading of the grant.** The
  files are URW++'s 2017 revisions of its Version 2.0 set and a 2020
  correction, which Artifex publishes under the AGPL option alone; the
  licence file took URW++'s 2017 grant of the OFL to cover them. It now
  records that URW++'s managing director approved the OFL in February
  2016, before Version 2.0 was released, and cites Adam Twardoch's public
  record of the authorisation, an archived copy of URW++'s own repository,
  and Twardoch's archive, which offers the same files byte for byte under
  all three licences. The READMEs, which stated the OFL licensing without
  its basis, now point to it. The fonts are unchanged.
- **JPEG decoding moved into `stet-graphics` as `stet_graphics::jpeg`**
  (`decode`, `jpeg_dimensions`, `patch_jpeg_sof_height`), so the
  PostScript `DCTDecode` filter and the PDF reader share it (see Fixed).
  `stet_pdf_reader::filters::jpeg_dimensions` and `patch_jpeg_sof_height`
  remain, re-exported. Decoding a JPEG on several threads is now the
  `stet-graphics` feature `parallel`, which `stet-pdf-reader`'s `parallel`
  turns on: a reader built without `parallel` no longer starts threads for
  JPEGs, and `stet-core` no longer depends on `jpeg-decoder` itself.

### Removed

- **Three items deprecated since 0.8.2 and 0.8.4:**
  - `stet_viewer::run_viewer`; use `run_viewer_with_options`, which also
    takes the black-point compensation mode.
  - `stet_pdf_reader::content::cid_unicode` and its `cid_to_unicode` and
    `unicode_to_cid`, which forwarded to `stet_fonts::cid_unicode`.
  - `stet_graphics::icc::intent_from_pdf_byte`; display lists carry the
    `stet_graphics::rendering_intent` encoding, read with `intent_from_byte`.

### Fixed

- **`42 /FontType resourcestatus` reports that stet draws TrueType fonts.**
  The `FontType` category listed only types 0 to 3, so a document asking
  whether Type 42 fonts are supported was told no. Finale's PostScript
  embeds each font both ways and keeps the Type 1 copy then, where
  Ghostscript keeps the TrueType one. It now lists 2 (CFF), 9 and 11
  (CIDFontType 0 and 2) and 42 as well.
- **An unknown resource category is an `undefined` error.** `findresource`,
  `defineresource` and `undefineresource` raised `undefinedresource` for a
  category that does not exist, and `resourcestatus` and `resourceforall`
  raised nothing, answering `false` and listing nothing. The PLRM (§3.9.2)
  and Ghostscript give `undefined` for all five, keeping `undefinedresource`
  for a known category without the instance asked for, and the operands now
  stay on the stack as they do. `Category` itself now behaves as a category:
  `/Category /Category findresource` finds it, `resourcestatus` and
  `resourceforall` report the categories, and `undefineresource` removes
  one. `resourceforall` lists the instances of an implicit category such as
  `Filter` or `FontType`, which it listed none of before. The PLRM's
  standard categories that were missing are defined: `FunctionType` (0, 2,
  3), `ShadingType` (1–7), and `IODevice`, `TrappingType`, `InkParams` and
  `TrapParams`, which have no instances, so a program probing them gets
  `false` rather than an error.
- **A loop run inside a procedure called many times no longer exhausts
  memory.** The state of every `for`, `repeat`, `loop`, `forall` and
  `pathforall` was kept until the job ended. ImageMagick writes a colour
  image as `{ DirectClassPacket } false 3 colorimage`, a procedure called
  once per pixel that runs a `for` each time, so an A3 page at 400 dpi
  made 31 million loops, about 10 GB of state, and ran out of memory. The
  states of loops that have ended are now dropped as the store grows: a
  1000 × 1000 image of that shape peaks at 25 MB rather than 324 MB, and
  the A3 page at 457 MB. Contributed by @nielsbosma (#43).
- **A `CCITTFaxDecode` filter's data ends with the image.** Like
  `DCTDecode`, the filter read its whole source before decoding, so a fax
  image read straight from `currentfile` swallowed the rest of the
  program and the page was never output. It now reads in growing chunks
  until the image ends, at its end-of-block code or after its last row,
  and leaves what follows, as Ghostscript does. PostScript and the PDF
  reader now decode fax images with the same code, in a new
  `stet_graphics::ccitt` module (hayro-ccitt, then the `fax` crate when
  hayro rejects the data), so a fax image gives the same samples in both.
  PostScript used only the `fax` crate before, which dropped the last
  rows of an image with neither `Rows` nor an end-of-block code: the
  glyphs of Type 3 fonts in Ghostscript's ps2write output lost up to six
  rows each, and several pdftops pages with fax images that were mostly
  wrong now match Ghostscript closely. A two-dimensional Group 3 image's
  end-of-block code is read whole, where hayro-ccitt stopped after its
  first EOL.
- **A `DCTDecode` filter's data ends at the JPEG's end-of-image
  marker.** The filter read its whole source before decoding, so a JPEG
  read straight from `currentfile`, as an EPS can inline one, swallowed
  the rest of the program, and the page was never output. It now reads
  the JPEG through its end marker, skipping marker segments by their
  length, and leaves what follows, as Ghostscript does.
- **An Indexed space may have up to 4096 entries, and an image in one
  takes its indices through its `Decode`.** `setcolorspace` refused a
  palette past 256 entries with `rangecheck`, though PLRM 3e §4.8.4
  allows `hival` up to 4095 for 12-bit images. An image's `Decode` was
  ignored, and a 12- or 16-bit index was cut to its high 8 bits, so index
  5 of a 16-bit image drew entry 0. Each sample is now decoded to an
  index, rounded and clipped as `setcolor` takes one; an image over a
  palette of more than 256 entries is drawn in the palette's base space.
- **An Indexed colour over a CIE-based, ICCBased, Separation or DeviceN
  base is drawn in that base.** Only a DeviceGray, DeviceRGB or
  DeviceCMYK base was looked up: over any other a fill came out black,
  an image drew the palette's bytes as RGB, and a mesh shading drew the
  index as a gray. A lookup procedure's results were also clipped to
  0-1, so a Lab palette, which PLRM 3e §4.8.4 says to give as a
  procedure, lost its values. Fills, the initial colour, images and mesh
  shadings now take each entry through the base space, running its tint
  transform where it has one, and PDF output keeps a palette over a spot
  colour or an ICC profile in that space.
- **A spot colour whose alternate space is CIE-based is drawn in that
  space.** The tint transform's results were taken by their number
  alone, as one gray, three RGB or four CMYK values clamped to 0-1.
  pdftops writes an InDesign spot colour as a Separation over a
  CIEBasedABC space set up as Lab, so a green (L* 52, a* -67, b* 34)
  became RGB (1, 0, 1): every green spot colour on such a page came out
  magenta. Fills, images and PDF output now convert through the
  alternate space, and a fill in a Separation or DeviceN colour over an
  ICCBased space goes through its profile.
- **Mesh shadings (Types 4 to 7) with a `Function` are drawn.** Each
  vertex of such a shading carries a parametric value t, and the function
  gives its colour. stet read t as colour components and drew nothing
  where Ghostscript draws the gradient. The shading now gets a colour
  table over t, as the PDF reader gives one, so a function with several
  stops is drawn through all of them, not only at the vertices, and PDF
  output keeps the function.
- **A shading's `Function` may be an array of functions**, one
  per colour component, as PLRM 3e §4.9.3 allows. stet ran the array as
  a procedure and stopped with `stackunderflow`. This applies to every
  shading type.
- **Mesh shadings (Types 4 to 7) read from a string or file give each
  vertex the colour its colour space gives it.** stet took the colour
  from the number of components alone: one component became a gray, so a
  full Separation or DeviceN tint drew white, and four went through a
  rough CMYK formula rather than the CMYK profile fills and the other
  shadings use. Each vertex now goes through the tint transform and the
  colour space, as a fill does. Illustrator's gradient meshes, in a
  Separation space read through a filter, drew white where Ghostscript
  draws them in their spot colour. An array `DataSource` in DeviceCMYK or
  an ICC space also changes: one ICCBased mesh that drew blue to red now
  draws cyan to yellow, as Ghostscript does. Contributed by @nielsbosma
  (#41).
- **ASCII85Decode, ASCIIHexDecode and RunLengthDecode take their
  end-of-data marker when the data fills their buffer exactly.** Each
  decodes 4096 bytes at a time. When a program's data came to a multiple
  of that and it read exactly that much, the filter never read again, so
  the marker (`~>`, `>` or the byte 128) stayed in the file. The
  interpreter then read it as program text and stopped with `undefined`
  or `syntaxerror`, and every page after was lost. Illustrator's images
  and GIMP's EPS, which opens a new filter for each row, hit this. After
  a full buffer, each filter now looks for its marker, as Ghostscript
  does. Contributed by @nielsbosma (#40), for ASCII85Decode.
- **Reading from `%stdin` or a pipe no longer loses a byte after a token
  or a line.** The scanner reads one byte past a token to find its end,
  and `readline` one past a CR to see whether an LF follows. Each then
  puts that byte back, which worked for a disk file by seeking back, but
  `%stdin` cannot seek and seeking a pipe fails, so the byte was
  dropped. `abc/def` read from standard input scanned as `abc` and `def`
  instead of `abc` and `/def`, and `readline` gave `(d)` for `cd` after a
  lone CR. Bytes put back on a disk file or `%stdin` are now kept and
  read again first, and `fileposition` and `bytesavailable` count them.
- **`break` is no longer defined, so Illustrator 3 to 5.5 EPS files
  finish.** Their pattern prolog, Adobe_pattern_AI3, leaves a loop by
  calling `break` inside `stopped`, relying on it being undefined, as it
  is on Adobe's printers and in Ghostscript. stet defined it as a
  debugging no-op, so the loop never ended and the file ran until the
  time limit. The debugging hook is now `.break`: it still does nothing,
  and a native debugger can stop on `stet_ops::misc_ops::op_dot_break`
  where a program calls it. Contributed by @nielsbosma (#39).
- **Text in a PDF font that isn't embedded is no longer lost when the
  machine's copy of the stand-in font is OpenType.** The PDF reader
  draws such a font, Helvetica say, with a Nimbus font, and looks for it
  among the installed fonts before its own. The URW fonts are often
  installed as both Type 1 and OpenType, and which file the reader found
  depended on the order the machine listed its font folders in. Given
  the OpenType one, it could not read it as Type 1 and drew none of the
  text, warning only that a FontFile was missing. It now passes over a
  font it cannot read and takes the next source, ending with its own
  copy. The same holds for a font a `FontProvider` supplies.
- **`closepath` does nothing when the path is empty or the current
  subpath is already closed**, as the PLRM says and as in Ghostscript.
  stet added a close either way. Rendered pages didn't change, but the
  path did: `pathforall` reported the extra closes, `pathbbox` of an
  empty path returned a box instead of raising `nocurrentpoint`, and
  SVG output dropped every shape whose path began with a stray close,
  925 of 1,515 in one sign-making EPS. Contributed by @nielsbosma (#35).
- **A segment appended straight after `closepath` begins a new subpath
  with a `moveto`**, at the closed subpath's start, as the PLRM says and
  as Ghostscript records it. This covers `lineto`, `rlineto`, `curveto`,
  `rcurveto`, `arc`, `arcn`, `arcto` and `arct`. stet ran the new
  segments on from the closed subpath, so `pathforall` and `upath`
  returned a subpath with no `moveto`, `reversepath` joined the two into
  one open subpath and lost the close, and `strokepath` outlined them as
  one subpath.
- **`arcto` and `arct` raise `undefinedresult` when a tangent line has no
  direction**, because the current point, or the second point, lies on
  the corner. Ghostscript raises the same error, citing Adobe's
  conformance tests. stet drew a straight line to the corner instead.
  The operands and the current path are left as they were. No file in
  our 6,239-file PostScript corpus reaches this case.
- **A line end inside a PostScript string literal is one newline,
  whether it is a CR, an LF or a CR LF**, as PLRM 3.2.2 has it and as in
  Ghostscript. stet kept both bytes of a CR LF and left a lone CR as it
  was, so in a file saved with Windows line ends each multi-line string
  grew by a byte per line, and a program that walks a string character
  by character went wrong. Both scanners are fixed, the one reading a
  file and the one `token` and `cvx exec` use on a string. Contributed
  by @nielsbosma (#31).
- **A `findresource` that fails leaves its key and category on the
  operand stack**, as the PLRM has every failing operator do, and as
  Ghostscript does. stet left only the key (nothing for `/Category`), so
  the common probe `{ /OCProcSet /ProcSet findresource } stopped { pop
  pop … }`, which Intergraph's map plots and other prologs use, stopped
  at `stackunderflow`. A program that popped one object after a failed
  `findresource` now needs to pop two, as it already does under
  Ghostscript. `findencoding` still leaves just the key, as in
  Ghostscript, and now reports the error as its own. Contributed by
  @nielsbosma (#28).
- **`setpagedevice` with an `/OutputDevice` stet has no resource for no
  longer leaves stray objects on the operand stack.** It falls back to
  the request alone, as before.
- **`SubFileDecode` finds its end-of-data marker wherever it falls.**
  The filter reads its source 4096 bytes at a time and forgot a partial
  match between reads, so a marker that crossed that boundary was missed
  and the filter read to the end of its source. A marker straight after a
  false start, such as `%  &&end` inside `%%  &&end`, was also missed.
  Illustrator EPS files skip their XMP packet with
  `currentfile 0 (%  &&end XMP packet marker&&) /SubFileDecode filter
  flushfile`, and when either case hit, the rest of the file was
  skipped and the page came out blank, with no error. A partial marker at
  the end of the source is now passed through as data, and with
  `EODCount` above 0 the count carries across reads. Contributed by
  @nielsbosma (#26).
- **`findcolorrendering` returns a name and a boolean, as the PLRM
  defines it, and the `/ColorRendering /ProcSet` resource exists.**
  `intent findcolorrendering` gives the name `intent.device.halftone` and
  `true` when a ColorRendering resource has that name, and otherwise the
  ProcSet's `GetSubstituteCRD` result (`/DefaultColorRendering`, now
  embedded) and `false`. It returned a CRD dictionary before, or raised
  `undefinedresource`. EPS files from Illustrator and CorelDRAW, whose
  prologs replace `GetSubstituteCRD` in that ProcSet, stopped at
  `undefinedresource` before drawing anything; they now render. stet
  still does not convert colours through a CRD, so rendering is otherwise
  unchanged. Contributed by @nielsbosma (#24).
- **A TrueType or OpenType font added to an on-disk `resources/Font`
  folder loads.** `findfont` found it there but then looked for the file
  in the working directory, so the font was reported not found and
  substituted. `.t1` fonts in the same folder were not affected. It is
  now found where `status` and `run` find a file.

- **A resource or font name no longer reaches a file outside its folder.**
  A resource not yet loaded is looked for in `resources/<Category>/<key>`,
  and a font in `resources/Font/<name>`, so a key such as
  `(../../x) cvn` ran a file beside the folder. A name holding `/` or `\`
  is now not looked for on disk: `findresource` raises
  `undefinedresource` and `findfont` substitutes, as for any resource or
  font not found. `.loadfont` refuses such a name too, and
  `.loadbinaryfontfile` reads from disk only a file directly in
  `resources/Font/`. Real font and resource names never hold a separator.
  PostScript can open files with `file` and `run` anyway, so this closes
  nothing today. It matters for the restricted mode planned next, which
  refuses those but keeps font lookups.

- **Print drivers' Level 1 tray and duplex calls work.** A job calling
  `0 statusdict /setpapertray get exec`, as Oracle Toolkit's output does,
  stopped at `undefined`: statusdict had only `setjobtimeout` and
  `lettertray`. It now has `setpapertray`, `setduplexmode` and `settumble`,
  whose settings `papertray`, `duplexmode` and `tumble` read back, and
  `manualfeed`. The tray selectors `lettertray`, `legaltray`, `11x17tray`,
  `ledgertray`, `a3tray`, `a4tray`, `a5tray`, `b4tray` and `b5tray` set the
  page size of their tray's paper, as Ghostscript's do; `lettertray`
  previously did nothing. Contributed by @nielsbosma (#25).
- **Executing a string no longer reads freed memory.** The scanner read
  an executable string (`(...) cvx exec`) in place, in the byte store all
  strings share, while scanning a token can allocate in that store and
  move it. A procedure in such a string holding enough string literals
  read the rest of itself from freed memory: a valid 2 MB file
  segfaulted. The scanner now reads a copied window of the string.
  Contributed by @nielsbosma (#20).
- **A CMYK JPEG in PostScript decodes to the samples it stores.** The
  `DCTDecode` filter returned them inverted, so an image `pdftops` wrote
  from a CMYK JPEG came out as its negative — a white page black — where
  the PDF reader and Ghostscript read it right. The filter now decodes
  through the PDF reader's decoder, which also brings it that decoder's
  handling of Adobe RGB and YCCK markers, 2-component JPEGs, heights given
  in a DNL marker, and truncated streams. `DCTEncode` stored CMYK inverted
  to match, so a CMYK JPEG it wrote read back inverted in Ghostscript; it
  now stores the samples it is given.
- **A colour space or function with a reversed range no longer crashes
  the process.** A PostScript CIE-based colour space whose `/RangeABC`,
  `/RangeLMN` or `/RangeA` runs high to low, a shading function's reversed
  `/Domain` or `/Range`, and a PDF Lab colour space's reversed `/Range`
  each panicked when a colour was converted, taking down any program
  embedding the interpreter or the PDF reader. A reversed range is now
  taken as the span it covers, through a new
  `stet_graphics::color::clamp_to_range`, which clips to a range given in
  either order.
- **CIEBasedDEFG colour spaces paint the colours their table gives.** The
  PLRM lays the table out as m1 arrays, each of m2 strings; stet read m1
  strings, found arrays, and painted every colour in such a space the
  same: black, or a deep blue for the Lab-based tables `pdftops` writes
  for every CMYK ICC profile it converts to PostScript, where whole pages
  came out blue. The table is now interpolated between its entries, as
  Ghostscript does, rather than read at the nearest one.
- **CIEBasedDEF and CIEBasedDEFG apply `/DecodeDEF(G)` and
  `/RangeHIJ(K)`,** which stet ignored, so a space that set either was
  looked up at the wrong place in its table.
- **A CIEBasedDEF or CIEBasedDEFG table that does not match its
  dimensions is an error,** as in Ghostscript: `rangecheck` for a
  dimension below 2 or an array or string too short for it, `typecheck`
  for an element of the wrong type. Before, a short table read past its
  end, and a misshapen one was taken as all black. A table of more than
  2²² entries is a `limitcheck`: arrays can alias, so a few kilobytes of
  PostScript could claim a table of any size, and real ones stay below
  1.2 million.
- **Spot colours set with `setcustomcolor` are painted in their colour.**
  It did nothing, so the shape took whatever colour was set before it,
  usually black or white. Worse, Adobe's procsets define a working
  `setcustomcolor` only when none exists, so stet's empty one also
  displaced theirs: Illustrator EPS files lost every spot colour (a
  PANTONE 185 C logo came out black). A CMYK custom colour now paints its
  components scaled by the tint and an RGB one moves from white towards
  its colour, as Adobe TN 5044 describes. The colour's name is not kept,
  so the spot is painted as process colour. A tint outside 0 to 1 is
  clamped and a `null` tint, which older Adobe procsets pass, does
  nothing. Contributed by @nielsbosma (#19).
- **A Separation or DeviceN colour space paints at full tint until
  `setcolor` says otherwise.** The PLRM makes 1.0 the initial value of
  every tint, so a fill straight after `setcolorspace` is the spot colour at
  full strength; stet painted it black.
- **`currentcolor` returns the colour as `setcolor` was given it, in the
  current colour space.** In a Separation or DeviceN space it returned the
  alternate-space colour the tints were converted to, in an Indexed space
  the looked-up colour rather than the index, and in a CIE-based space the
  converted colour rather than its inputs. It now returns the tints, the
  index as an integer, and the CIE inputs clipped to the space's range, as
  Ghostscript does, so a program that saves the colour with `currentcolor`
  and puts it back with `setcolor` gets the same colour.
- **`currentcolorspace` returns the array `setcolorspace` was given.** For
  a Separation or DeviceN space it returned just `[/Separation]` or
  `[/DeviceN]`, losing the colorant, alternate space and tint transform, so
  the result could not be passed back to `setcolorspace`. A space nested in
  an Indexed one came back as its family name alone. `setcolor` in an
  ICCBased space without a profile also changed the space to DeviceGray or
  DeviceRGB; it stays ICCBased.
- **With `UseCIEColor` on, `setgray`, `setrgbcolor`, `setcmykcolor` and
  `sethsbcolor` paint through the `DefaultGray`, `DefaultRGB` or
  `DefaultCMYK` space.** They select their device space implicitly, so the
  PLRM remaps them as it does `setcolorspace`, but stet set the device
  colour directly and only `setcolor` was converted. `currentgray`,
  `currentrgbcolor`, `currentcmykcolor` and `currenthsbcolor` report the
  device colour the program set, not what the default space made of it,
  and `setcolor` in a remapped device space clips as that device space
  does, as in Ghostscript. A remapped DeviceCMYK starts at `0 0 0 1`
  through `DefaultCMYK`, rather than at the default space's own initial
  colour, no ink.
- **An ICCBased colour space with a profile starts with every component
  at 0, clipped to its `/Range`.** For a CMYK profile that is no ink, white;
  stet started it at `0 0 0 1`, the initial colour of DeviceCMYK, and
  painted black. `setcolor` in such a space also clips the components to
  `/Range` before converting them, as Ghostscript does. A space whose
  profile cannot be used stands for the device space, as in Ghostscript,
  and still starts black.
- **`setcolorspace` takes a packed array, and packed arrays anywhere inside
  a colour space.** It raised `typecheck` for one, so a program run with
  `true setpacking` could not set a colour space it built with
  `packedarray`, and procedures written while packing was on — the decode
  procedures of a CIE-based space — were ignored. `currentcolorspace` hands
  the packed array back.
- **`eq` and `ne` compare arrays, procedures and packed arrays by
  identity, whatever their access.** Comparing an `executeonly` procedure
  or a `noaccess` array raised `invalidaccess`, though only a string, whose
  contents are compared, needs to be readable, as in Ghostscript. Two
  separate packed arrays with the same contents compared equal; the PLRM
  makes them unequal, as arrays are.

## [0.9.0] — 2026-10-28

### Breaking

- **`stet_pdf_reader::xref::XrefTable::entries` yields `(u32, &XrefEntry)`
  pairs, lowest object number first, where it returned
  `&[Option<XrefEntry>]`.** The slice had a slot for every object number up
  to the highest the file gives, so its size was set by a number read from
  the file; see the fix below. Object numbers without an entry are no
  longer visited. `get`, `len` and `is_empty` are unchanged: `len` is
  still one more than the highest object number, not the count of
  entries, as is `Resolver::xref_len`. Code indexing the slice by object
  number should call `get`.
- **Seven public structs are `#[non_exhaustive]`, as earlier releases
  said they would be:** `stet_core`'s `GraphicsState`, `FileEntry`,
  `FilterState`, `VmMarks`, `NameCache` and `CachedType3Glyph`, and
  `stet_pdf_reader`'s `PdfGraphicsState`. Each gained a field in a patch
  release (0.8.2, 0.8.3, 0.8.4 and 0.8.7), which broke a struct literal
  outside its crate; now none can be written there, so a field added
  later breaks nothing. Read their fields as before, or match them with
  `..`. `CachedType3Glyph::new` makes one.

### Added

- **`ParsePhase::ObjectMemoryLimit` and `PdfError::ObjectMemoryLimit`:
  objects not read for the memory they would take.** See "Fixed" below.
- **`Resolver::object_numbers`: each object number the cross-reference
  table gives a place for, lowest first.** Counting up to
  `Resolver::xref_len` is not a way to visit the objects: one entry can
  name object 4,294,967,294.

- **`PdfDocument::set_host_files`: read no file but the document.** Off,
  the PDF reader reads nothing from the machine it runs on, for an
  application reading files it did not write. A font the document does not
  carry is drawn with stet's own fonts instead of one installed on the
  machine, the machine's fonts are never listed and
  `~/.cache/stet/system_fonts.json` is not written. A composite font
  keeps its codes and widths and its text is read, though only the
  characters stet's Latin fonts have are drawn. No CMap file is read from
  `STET_CMAP_DIR`, `~/.local/share/stet/CMap` or the poppler and
  Ghostscript folders, so a predefined CMap the document does not carry is
  reported as not found. CMYK is drawn with stet's own profile, which
  `stet-pdf-reader` now embeds, in place of the system's from the
  ColorSync folders, `/usr/share/color/icc` or the Windows spool color
  folder. On by default, and nothing changes then. See
  `docs/PDF-READER-API.md`, "Reading no file from the machine".

- **What the PDF reader repaired or left out is reported by its kind.**
  Four new `ParsePhase` variants let an application tell these apart in
  `parse_warnings` without reading messages. `ImageLeftOut { width,
  height }` is an image over the `set_max_image_pixels` ceiling, for the
  page it is on, with its size as the file stores it rather than the
  reduced size a JPEG 2000 image is measured at. `MissingFont` is a font
  that is not embedded and is not one of the standard 14, drawn with a
  substitute, named in the message; this was not reported at all. `MissingCMap` is a predefined
  CMap that is neither embedded nor found; the text in its font is still
  drawn and read as before, and the message still names the CMap and says
  how to install CMaps. `CrossReference`, at `Severity::Info`, is a
  cross-reference table rebuilt by scanning the file, which was silent.
  A page lists at most 64 warnings of each of the new kinds. An image
  left out is also the new error `PdfError::ImageOverLimit`. See
  `docs/PDF-READER-API.md`, "Images left out, fonts and CMaps missing".
- **A page list found by scanning the file is a `PageTree` warning.**
  When the page tree cannot be followed, the pages are found by scanning
  for page objects, which may miss some or include ones an update
  replaced; that was silent. Opening lists at most 64 page tree warnings,
  then one saying the rest are not listed.
- **An image that cannot be read is reported by its kind, and the rest
  of its page is drawn.** An image XObject whose data cannot be decoded
  (a JPEG cut short) or whose dictionary cannot be used was a `Content`
  warning naming the `Do` operator, with nothing to tell it from content
  the page lost. It is now `ParsePhase::ImageUnreadable`, for the page it
  is on, and its message says what failed; the image is left out as
  before. An inline image that cannot be read is still a `Content`
  warning. See `docs/PDF-READER-API.md`, "Images left out, fonts and
  CMaps missing".
- **Past 1,024 saved graphics states, a page's `q` is skipped, and the
  page draws on.** Nothing bounded how many graphics states a page could
  save: a 51 KB file whose Flate content stream decodes to 50 MB of `q`
  took 17.7 s and 16.9 GB to read. The states stet saves around a form,
  pattern, glyph procedure or soft mask count toward `MAX_SAVED_STATES`
  (1,024), and are always saved, so the page's state is restored after
  them. Past the limit, a page's own `q` is skipped. Skipped `q` are
  counted, so the `Q` that matches one restores nothing rather than an
  earlier state. The page is drawn on, and gets one warning of the new
  kind `ParsePhase::SavedStateLimit`, which `stet inspect` lists as
  `saved-state limit` and `stet` prints when it renders the page. A page
  that leaves more than 1,024 `q` unclosed is still drawn. ISO 32000-1
  gives 28 as a typical limit. See
  `docs/PDF-READER-API.md`, "A ceiling on page content".
- **`PdfDocument::set_max_content_bytes`: a ceiling on a page's
  content.** It counts the decoded bytes of content one page interprets,
  a form each time it is drawn, and decodes no stream but a glyph
  procedure further than what is left of it, a raw-deflate retry of a
  stream with a damaged zlib header included. Off by default, since a
  heavy page of vector art reaches a hundred megabytes. A page over it
  is not drawn, wherever the limit is reached on it: `render_page`
  returns the new `PdfError::ContentLimit`, carrying a `ContentLimit`
  that names the limit, and adds no parse warning for it, so a caller
  tells it apart from a damaged page by kind. The other pages read as
  before. See `docs/PDF-READER-API.md`, "A ceiling on page content".
- **`PdfDocument::set_leave_out_text_without_cmap`: leave out the text
  of a font whose CMap is missing.** On, nothing is drawn or extracted
  in a composite font whose predefined CMap is neither embedded nor
  found, where its codes would otherwise be read two bytes at a time, a
  guess when the CMap gives some codes one byte. The text position is
  still advanced as if every code were two bytes, so the text that
  follows is placed right when the font's codes are all two bytes, and
  text in a text rendering mode that clips still makes `ET` set a clip,
  one that lets nothing through. A UCS-2 CMap keeps its text, and so
  does a CMap the document embeds whose `usecmap` base is missing. The
  `MissingCMap` message then says the text is left out, and the
  `MissingFont` message for such a font names it and says its text is
  left out, not that a substitute is drawn. Off by default, and nothing
  changes then. See `docs/PDF-READER-API.md`, "Leaving out text whose
  CMap is missing".

### Changed

- **A page the page tree names that cannot be read is a blank page in
  its place.** Opening such a file failed with that object's error; an
  object that is not a dictionary was passed over in silence. A blank
  page now stands in for it, with the MediaBox it inherits or US Letter,
  and a `PageTree` warning names the page as `LocationHint::Page`. A
  branch of the tree that cannot be read is as many blank pages as its
  parent's `/Count` leaves for it, with one warning naming them all, or
  one blank page when that cannot be told or when the count is more
  pages than one for every 4 bytes of the file. Every page counts against
  that bound, the ones that can be read too: past it, a kid that cannot
  be read has no blank page, and its warning says so, and the pages the
  tree names are left out from there to the end, with one warning, so
  that no page kept changes its number. A page dictionary written in the
  `/Kids` array itself, which is no object of the file, counts the same
  way; a million of them took a 44 KB file to 715 MB. A kid `0 0 R` is
  no page at all, however many times it is listed and even where the
  file gives object 0 an entry in use, as object 0 can never be a page.
  When
  page tree warnings are cut short, the last one no longer says more
  pages may be left out. `page_count()` counts these pages, so for these
  files it and the numbers of the pages after them change. See
  `docs/PDF-READER-API.md`, "Warnings from opening the document".

- **A document opened with `from_bytes` or `from_owned` looks for the
  system's CMYK profile when it first needs its colors, not as it is
  opened.** The profile is the same and is still found once per process;
  opening costs that much less and the first page that much more.

- **An image over `set_max_image_pixels` is an `ImageLeftOut` warning,
  where it was a `Content` warning.** A caller that looks for it under
  `ParsePhase::Content` no longer finds it there.
- **A predefined CMap that is not found is a `MissingCMap` warning, where
  it was a `Content` warning.** The message is the same. A caller that
  looks for it under `ParsePhase::Content` no longer finds it there.
- **An image refused for its size is `PdfError::ImageOverLimit`, where it
  was `PdfError::Other`.** The message is the same.
- **An image XObject that cannot be read is an `ImageUnreadable` warning,
  where it was a `Content` warning.** That includes a JPEG 2000 image
  refused because its codestream claims an absurd size. An inline image
  that cannot be read is still a `Content` warning. A caller that looks for
  these under `ParsePhase::Content` no longer finds them there.
- **A font that is not embedded and cannot be stood in for is reported
  only as `MissingFont`.** It also gave a `Content` warning naming the
  font resource and the error; that warning is no longer given.
- **Past 1,024 graphics states saved at once, a page's `q` saves
  nothing.** Every `q` saved the state and its `Q` restored it, however
  many were open. Now a page's `q` past `MAX_SAVED_STATES` is skipped,
  and the `Q` that matches it restores nothing, so a page that changes
  the state inside those levels and relies on `Q` to undo it is drawn
  differently. Such a page has a `SavedStateLimit` warning. A page
  within the limit draws as before.

### Fixed

- **A cross-reference entry with a huge object number costs what any
  other entry does.** The PDF reader kept the cross-reference table as one
  slot per object number up to the highest, so one entry numbered
  4,294,967,295 asked for about 69 GB and took the process, and on a
  machine with swap much else, down with it. Only the entries the file
  gives are kept now.
- **The objects read from a file take at most 256 bytes of memory for
  each byte of it, and never less than 16 MiB.** A few kilobytes of
  compressed object stream decode to megabytes of object text, and each
  two bytes of that can be a 40-byte object: a 44 KB file of a million
  page dictionaries took 441 MB to open, and one of a million integers
  2.4 KB took 81 MB. Every object read is now charged what it holds, and
  an object stream its decoded text, against an allowance set by the
  file's length; an object that would pass it is not read, as if it were
  missing, with one `ParsePhase::ObjectMemoryLimit` warning naming it.
  Such files now take at most a few tens of megabytes. No real file comes
  near the allowance: with every object read, none of 717 test files
  holds more than 5.5 bytes for each of its bytes. Parsed arrays and
  dictionaries also no longer keep room for entries they do not hold,
  which made a one-entry dictionary 324 bytes where it needs about 100,
  and a Flate stream's decoded buffer no longer grows past the most it
  may hold, which made decoding up to three times as costly as that at
  its peak. `stet` prints the new warning, and `stet inspect` lists it as
  `object memory limit`.
- **The operands waiting for an operator take at most 16 MiB.** A
  content stream's operands were held until an operator took them,
  however many there were, so 98 KB of Flate decoding to fifty million
  numbers with no operator took 1.7 GB to render, and the same numbers as
  one array 4 GB. Past 16 MiB the operands waiting are dropped, and an
  array or dictionary too large on its own is read past, with one
  `Content` warning for the page; the content after them is drawn as
  before. An inline image's dictionary has as much again, its entries past
  that left out, and is no longer searched one entry at a time for each
  key it adds: 200,000 keys took 19 seconds to read. The most any operator
  takes on any page of 717 test files is 14.7 KB, and rendering is
  otherwise unchanged.
- **An object numbered 100,000 or more is found when the file is
  scanned for objects.** When the cross-reference table is missing or
  damaged, or leaves objects out, the reader scans the file for them, and
  passed over any numbered 100,000 or more; a page among them became a
  blank page. They are found now.
- **An object in an object stream is the one the stream lists under its
  number.** A cross-reference entry gives an object's index in its object
  stream, and the object at that index was taken whatever number the
  stream gave it, so an entry could stand in for another object; a small
  file made that way could take minutes to open. The index is now only
  where the reader looks first, as in MuPDF. An index past 65,535 is read
  too, where before it named another object.
- **An object stream's `/N` and `/First` reserve nothing.** A huge `/N`
  reserved memory for that many objects and could abort the process, and
  a negative `/N` or `/First` panicked. The stream's header is read for
  as many objects as it holds, a negative value makes the stream
  unreadable, and an offset that would overflow is refused.
- **A number in a PDF too large for what it counts is not read as a
  smaller one.** A reference whose object number or generation does not
  fit is a reference to the null object, as ISO 32000-1 §7.3.10 says; a
  cross-reference subsection or `/Index` range that starts below 0 or runs
  past the last object number gives those entries no object; and so does
  an object number in an object stream's header that does not fit. Each
  was cut to its low bits before, and could be read as another object.
- **A predefined CMap is looked for only under a name a CMap can have.**
  The PDF reader takes the CMap name a document gives as a file name in
  the folders CMaps are kept in. It is now used only if it is made of
  letters, digits, `-` and `_`, as CMap names are, and anything else is
  treated as not found. Before, a crafted name could make the reader open
  a file outside those folders.
- **A content stream cut short by the end of the file says so.** A
  truncated file's last content stream, of a page or of a form, was read
  as far as the file went with nothing to say that the rest was missing.
  It is now a `Content` warning for the page.
- **An embedded font program or CMap that cannot be read is a `Content`
  warning.** A substitute font, or two-byte codes, were used in their
  place without a word.
- **A Type 1 or CFF glyph stops once it has run 1 MiB of charstring.**
  Subroutine calls were limited only in how deep they nest, so a small
  font whose subroutines call one another many times over could keep a
  glyph running for hours, in PDF and PostScript input alike. A glyph now
  runs at most `stet_fonts::charstring::MAX_CHARSTRING_BYTES`, counting a
  subroutine each time it is called; past that it is left undrawn, as a
  glyph nested too deep is. That is sixteen times the largest charstring
  Type 2 allows, and no glyph in our test files comes near it. Found by
  the weekly fuzzing run.
- **Writing a PostScript font into a PDF follows its subroutines within
  the same limits.** Finding a glyph's width followed subroutine calls
  with no depth limit, so a subroutine that called itself exhausted the
  stack, and the scan for the subroutines a subset keeps had only the
  depth limit. When that scan gives up, every subroutine is kept.
- **Unbalanced `q` and `Q` in a form, pattern, soft mask or Type 3 glyph
  no longer change the page's graphics state.** An extra `Q` restored a
  state the page had saved, so what the page drew next lost its
  transformation, colour or clip, and the page's own `Q` came up short.
  A `q` left open in a pattern or soft mask also kept the page from
  restoring what it had saved. `q` and `Q` balance within each content
  stream (ISO 32000-1 §8.4.2): a `Q` with no `q` of its own stream to
  match now restores nothing, and a `q` left open is closed when its
  stream ends.

## [0.8.7] — 2026-10-14

### Fixed

- **A fill whose path encloses no area is drawn as a thin line, at any
  angle.** A path that runs out along a line and back along it — a bare
  `moveto lineto fill`, a rectangle of no height, a curve retraced —
  encloses nothing, and only the level and upright ones were drawn at
  all. PostScript and PDF paint the pixels such a path passes through
  (PLRM 7.5.1), and Ghostscript's `zeroline.ps` now shows its fans of
  lines. Each line is drawn once, as thin as a stroke of no width: the
  level and upright ones used to be drawn out and back, which made the
  rules of a PDF table drawn this way as heavy as its border. A path of
  several pieces has only its pieces of no area drawn as lines, lines
  laid over each other are drawn once, and the outline of a glyph is
  left alone. The lines now also overprint as the fill would have.
- **Where a path overlaps itself, its edge is no heavier than the edge
  of the shape.** The fill rule was applied to the total of what every
  edge covered of a pixel, which is wrong wherever two edges share one.
  Under the even-odd rule a hole that shared an edge with its shape left
  a faint line along it — the stray line beside the L-shape in
  Ghostscript's `zeroline.ps`. Under the non-zero rule the shared edge
  came out fully dark where it should be partly covered, and the outline
  of a stroke overlaps itself at every join, so closely spaced strokes
  could merge at a corner and a thin rule drawn as overlapping pieces
  came out heavy. The rule is now applied to the edges in order, row by
  row. Most pages with strokes change by a few pixels, nearly always
  towards less ink.
- **Text in a multiple master font is drawn, where it came out as
  scribbles.** The glyphs of such a font carry every master design, to be
  blended by the font's `/WeightVector`, and the PostScript interpreter
  never passed the weights on. Acrobat's substitute font AdobeSansMM is
  one, and `pdftops` writes it into the PostScript of any PDF that used
  it. PDF input was not affected. To hold the name it is looked up by,
  `NameCache` in `stet_core::context` has a new public field, so code
  that builds one with a struct literal no longer compiles. Reading its
  fields is unaffected.
- **Accented letters are drawn by every text operator.** A Type 1 glyph
  made of a letter and an accent (`seac`) names its two parts, and only
  `show` and its nearest relatives looked them up: `xshow`, `yshow` and
  `xyshow` — which is what `pdftops` positions all its text with —
  `glyphshow`, `charpath` and the fonts of a composite font drew nothing
  for such a glyph, and a `stringwidth` beforehand left `show` with
  nothing to draw either.
- **PDF output embeds a multiple master font as one.** It was written as
  an ordinary Type 1 font, so its text was scribbles or missing in every
  reader. The embedded font now carries its weights, its design axes and
  its masters' bounding boxes, which between them are what Ghostscript,
  poppler and stet need to blend it.
- **A PostScript job starts in `DeviceGray`.** Every output device, and
  the library's own page setup, put the graphics state in `DeviceRGB`
  when the device was installed. So on the first page of a job, and on
  the first page after each `setpagedevice`, `currentcolorspace` gave
  `DeviceRGB` and `0.5 setcolor` with no colour space set before it
  raised `stackunderflow`. `showpage` put `DeviceGray` back, so later
  pages were right. The initial colour space is now `DeviceGray` on
  every device, as PLRM Table 4.1 gives it and as Ghostscript has it.
- **A pattern tile larger than the page is drawn only where it shows.**
  A tile that holds a shading, a transparency group or a soft mask is
  drawn once into a buffer of its own and stamped wherever it falls.
  PowerPoint writes a gradient fill as a single such tile several times
  the size of the slide, and every band of the page drew the whole of
  it. When the parts of the tiles that show come to less than one tile,
  each part is now drawn on its own. A slide of this kind at 150 dpi
  went from 5.6 s to 0.25 s on one thread, and on 24 threads from
  1.6 GB of memory to 49 MB; at 600 dpi from 20 s and 4.9 GB to 0.8 s
  and 250 MB. The tile's buffer also stopped at 8,192 pixels, so what a
  larger tile held beyond that was left unpainted; it is now drawn.
- **A soft mask's content is drawn only where the mask can show it, and
  a group with nothing to paint is skipped.** InDesign gives a feathered
  or glowing object a form whose `/BBox` is far larger than the page, so
  the bounds it declares bound nothing, and it leaves behind groups that
  hold only a clip. A page of a hundred such objects drew a hundred
  gradients the size of the page, each to show a small part, and
  composited dozens of empty page-sized groups. The content is now kept
  to the mask's own extent wherever the mask is nought outside it, and
  an empty group costs nothing. One such page at 150 dpi went from 7.2 s
  to 0.95 s on one thread and from 1.4 s to 0.45 s on 24. Pixels at
  the very edge of a mask can differ slightly on a page drawn with
  overprint, where the hidden part of the content used to be recorded
  as if it had been painted.
- **Separation and DeviceN images convert faster.** Every pixel of such
  an image went through its tint transform's table on its own: sixteen
  table entries blended for a four-colorant pixel. A one-colorant image
  now works out its 256 answers once, an image of up to four colorants
  keeps the answers for the sample values it has lately seen, and the
  table lookup itself passes over the entries that carry no weight. A
  page with a 3,806 × 5,349 four-colorant photograph at 150 dpi went
  from 3.2 s to 1.5 s on one thread. Output is unchanged.
- **A blend drawn as lines side by side is no longer striped.** Older
  programs drew a blend as a few hundred stroked lines of slowly changing
  colour, each overlapping the last. Painted one after another with
  smooth edges, each line was laid over a pixel as though its neighbours
  might lie anywhere in it, so a pixel two lines covered between them
  still showed some of the page. Below about 600 dpi, where the lines
  are finer than the pixels, every row showed it by a different amount
  and the blend came out in light and dark stripes, lighter overall than
  its colours. A run of such lines — the same pen, nearly the same
  colour, each a step across from the last and no farther than its own
  width — now covers the page as its outline does. A line alone, and
  lines that are apart, transparent, or of unlike colours, are painted
  as before.
- **Where a gradient mesh patch folds over itself, the part on top is the
  one the spec puts there.** A Coons or tensor-product patch (shading
  types 6 and 7) that curls back across itself shows the part with the
  larger v, and of parts with equal v the one with the larger u. Its
  control points are named with u first, so the first side of the data
  runs along v, and stet took that side for u: the folds of a patch were
  drawn the other way round, the back of a curled sheet in front of it.
  The order is now the spec's, decided pixel by pixel where a patch folds
  rather than a triangle at a time, so where the two layers lie close
  together the edge between them is a line, not a row of teeth. stet now
  draws these folds as Ghostscript and cairo do.
- **A gradient mesh has a smooth edge.** A mesh shading — free-form,
  lattice, Coons or tensor-product (types 4 to 7) — coloured each pixel
  whose centre one of its triangles held, so its outline came out in
  steps where everything else on the page is smoothed. The pixels along
  its edge are now painted at the part of them the mesh covers, as a fill
  of its outline is, and the edge of a patch is its curved sides
  themselves rather than the chords its triangles are cut along. Where
  two meshes meet, as in a gradient drawn as many meshes side by side,
  both stay hard along the line they share: each covering part of the
  pixels there, painted one after the other they would leave the page
  showing between them. With `--no-aa` every mesh edge is hard, as
  before. A page of many patches takes about 5% longer on one thread.
- **Pages built from layers of gradients and transparency draw faster.**
  Several costs came out of them, none changing a pixel. A radial
  gradient worked out a CMYK value through the colour profile for every
  pixel, though only a page drawn with overprint reads it. It searched
  its colour stops from the first for every pixel, where a gradient
  sampled from a function has dozens and neighbouring pixels fall between
  the same two. It solved its equation, a square root and four divisions,
  one pixel at a time; a row is now solved together, in the same
  arithmetic. A transparency group was blended back onto the page through
  the rasteriser's general pipeline, a stage at a time; it is now blended
  a row at a time in one loop, rows that are all transparent are passed
  over, and rows that are all opaque are copied. And content under a soft
  mask was laid over its backdrop one pixel at a time, which is now a row
  at a time as well. The row loops run eight numbers to an instruction on
  a processor with AVX2 and four elsewhere. A slide of ten full-page
  gradients at 300 dpi went from 1.5 s to 0.7 s on one thread, and an
  InDesign page of several hundred groups from 0.97 s to 0.69 s.
- **A function-based shading in a PDF is worked out only where it can
  show, and on several threads.** Such a shading (type 1) is sampled
  into an image before the page is drawn, one sample per device pixel,
  and every sample runs its function. The whole of its domain was
  sampled, though a shading is drawn inside its clip and on the page. A
  colour wheel drawn as a large square cut to a ring sampled four
  million points to show a fifth of them. The samples now stop at the
  page and at every clip in force when the shading is drawn. That page
  went from 1.9 s to 0.4 s at 300 dpi on one thread, with every pixel
  unchanged. At 600 dpi it went from 2.6 s to 1.5 s, and it is sharper
  there: the image stopped at 2,048 samples across the whole domain, and
  that limit now applies to the part that shows. The samples are also
  worked out on several threads, under the new `parallel` feature of
  `stet-pdf-reader`, on by default: on 24 threads the colour wheel takes
  0.18 s, and a shading pattern that fills most of a page went from
  1.3 s to 0.55 s. On one thread nothing changes.
- **A function-based shading is cut to its `BBox`.** The bounding box of
  a shading clips it wherever it is painted (PLRM 3, 4.9.3; ISO 32000-1,
  8.7.4.5.1), and both the PostScript and the PDF interpreter dropped it
  for a function-based shading (type 1), the one type that is sampled
  into an image: the whole domain was painted, with `shfill` and `sh` and
  in a shading pattern. The other shading types already kept to theirs.
  In a PDF nothing outside the box is sampled either.

## [0.8.6] — 2026-10-12

### Added

- **`PdfDocument::render_page_cancellable`: give up on a page that is
  still being read.** It is `render_page` with an `AtomicBool` to watch,
  for a viewer whose user has scrolled past the page or a service with a
  deadline. Once the flag is set the call returns `Ok(None)` as soon as
  the operator being carried out finishes — the flag is read before every
  token of the page's content and of each form, pattern, glyph procedure
  and annotation appearance it draws. The result is the whole display
  list or nothing, an abandoned page adds no warnings, and the document
  can go on to read the same page again. One operator is not interrupted,
  so a single very large image still decodes to its end;
  `set_max_image_pixels` bounds that. Rasterising already had a flag
  (`RegionRender::render_parallel_cancellable`), so both halves of
  drawing a page can now be stopped. See `docs/PDF-READER-API.md`,
  "Giving up on a page".

### Changed

- **The edge of a clipped shape is smooth.** A shape filled with a
  gradient or an image is painted through a clip of its outline, and clips
  were cut to whole pixels, so such shapes had stepped edges beside the
  smooth ones of ordinary fills. A clip's edge is now anti-aliased unless
  another clip runs along it from the other side: regions that are tiled
  together — the pieces of a mesh, the strips of a blend — still meet
  hard, with none of the page showing between them. Edges that run along
  the pixel grid stay hard too, as a clipping rectangle's always were;
  that keeps a table rule drawn through a clip of its own outline at its
  full weight. Rendering with anti-aliasing off (`--no-aa`, `no_aa`) is
  unchanged. Roughly one page in seven has such an edge and renders
  differently. A mesh or patch shading clipped to its own outline fills
  that edge: its colour is carried to the edge pixels whose centres lie
  just outside it, which were otherwise left thin and light.

- **Artwork a transparency flattener has cut into pieces has smooth edges
  too.** A flattened page is made of pieces that tile: each letter of a
  heading an image clipped to the glyph, the background an image clipped
  to everything but the letters. Such edges were the ones kept hard, so
  flattened text was stepped beside smooth artwork. Where two clipped
  pieces meet, the one painted later is now anti-aliased over the colour
  of the one painted first, which keeps its hard edge underneath, so no
  page shows between them. An edge stays hard on both sides where that
  cannot be done safely: the later piece is translucent, blended,
  overprinted or masked, more than one thing is painted through it along
  the edge, nothing is known to be painted behind the edge, or something
  painted later still shows there.

- **A PDF page with thousands of images is read in a fraction of the
  time and memory.** Two costs grew with the number of images on a page.
  Every image in an ICCBased colour space decoded its profile's stream,
  hashed it and kept a copy of its own, though a document normally names
  one profile object from all of them; the profile is now read once per
  document and shared. And every `Do` copied the page's whole `/XObject`
  dictionary to look up one name, so reading was quadratic in the number
  of XObjects; it now copies the one entry (the same for `/Font`,
  `/ExtGState`, `/Shading`, `/Pattern`, `/ColorSpace` and `/Properties`
  lookups). On a one-page InDesign flyer with 5,224 images sharing a
  650 KB CMYK profile, rendering at 150 dpi went from 5.6 s to 1.4 s and
  peak memory from 3.3 GB to 270 MB. Output is unchanged.

- **Pages of many small images, and images that are scaled down, are
  rasterised faster.** On a page that tracks CMYK for overprint, each
  image looked at every pixel of the band to find the ones it covered,
  so a page of thousands of small images spent nearly all its time
  there; an image now visits only the pixels it can reach. The same page
  as above went from 0.46 s to 0.08 s of rasterising at 150 dpi. And the
  filter that scales an image down to the output resolution worked out
  each output column's span and weights again for every row; it now
  works them out once per image, which more than halves the time spent
  preparing a page whose images are larger than they are printed. Output
  is unchanged in both cases.

- **A PDF content stream is read about a third faster.** Reading a page
  allocated for nearly every token. An operator was copied out of the
  stream to be looked up; it is now looked up where it stands. A number
  was checked as UTF-8 and handed to the general parser; an integer of up
  to 18 digits or a real of up to 15 is now read directly, to the same
  value. An operator with a fixed number of operands gathered them into a
  vector; and each operand that was a number built, and threw away, the
  error message it would have needed had it not been one. A colour set in
  a named colour space resolved that space from the PDF's objects every
  time; it is now resolved once per resource dictionary. Saving the
  graphics state for `q` allocated a copy of each clip path, name and
  colour it holds, and `Q` freed them; a `q` now saves into a state a `Q`
  has finished with, reusing its buffers. And every `Q` compared the font
  name before and after even when no font was set, which for two empty
  names is far slower than it sounds: the C library's comparison reads
  through the dangling pointer of an empty vector, and the processor has
  to suppress the fault. On a 278 MB content stream of 4.4 million
  strokes, reading went from 5.3 s to 2.5 s. Output is unchanged.

- **Pages built from many clipped gradients and small transparency
  groups are rasterised several times faster.** Two costs, both paid per
  band of the page. A radial shading worked out the gradient for every
  pixel of its area — the whole page when it has no `/BBox` — and only
  then asked whether the clip let the pixel through; the clip is now
  asked first, and a row the clip masks out entirely is not visited. And
  a transparency group nested in another was rendered for every band,
  including the bands it does not reach, where it was given an offscreen
  the size of the band and composited back to no effect; a band now
  passes over a nested group outside it, as it already did a page-level
  one. On a Keynote slide with 1,644 radial shadings and 185 nested
  groups, rendering the page to PNG at 150 dpi went from 2.9 s to
  0.7 s, and its rasterising on one thread from 7.1 s to 0.2 s. Output
  is unchanged.

- **A viewport of a page with thousands of clips is rendered three to
  four times faster.** `render_region` and its relatives — what a viewer
  calls to draw part of a page at a zoom — rasterised every clip path of
  the page to a mask and intersected it with the clip so far, for every
  band. Rendering a whole page at its own resolution had a shortcut for a
  clip path outside the band; a viewport at any other zoom or offset did
  not. A clip path that lies wholly outside the band is now seen to from
  its bounds at any zoom, offset and CTM, nothing further is rasterised
  once the clip lets nothing through, and two masks are intersected eight
  samples at a time where they are all 0 or all 255, as a clip mask
  nearly always is. On a Keynote slide with 19,479 clips, a full-page
  viewport at 150 dpi went from 3.9 s to 1.2 s on one thread, which is
  how the WebAssembly viewer renders. Output is unchanged.

- **Setting a clip costs what the clip covers, not what the page does, and
  a clip set before is not worked out again.** A rasterised clip was a
  mask the size of the band, and each clip path copied one out of the
  cache, cleared another and multiplied the two together sample by sample
  — so a page that sets the same page and frame clips before each of
  thousands of small things did the same band-sized intersection
  thousands of times. A clip mask now records the rectangle outside which
  it lets nothing through, and is cleared, copied and intersected only
  within it; a mask in the cache is shared with the clip in force rather
  than copied; and an intersection asked for a second time is kept, as a
  clip path rasterised a second time already was. The same Keynote slide,
  the same viewport: 1.2 s to 0.27 s on one thread. Output is unchanged.

- **A band of a viewport converts and resamples only the part of an
  image that it shows.** A viewer draws a view in bands, and every band
  an image crossed converted the whole image to RGB and scaled the whole
  of it, to draw a strip: the work of the page once per band. That is
  every image inside a transparency group or under a soft mask, which the
  viewport image cache leaves out, and the scaling of every image that
  is in it. A band now works out which rows and columns of the image fall
  on it — a few rows of an upright image, a few columns of one on its
  side — and converts and resamples those alone, into an image of the
  same size and place so that it is drawn exactly as the whole would be.
  An InDesign page of photographs under soft masks, drawn in thirteen
  bands at 150 dpi on one thread, went from 2.3 s to 0.73 s, and a
  zoomed-in part of it from 2.3 s to 0.28 s; across 175 sample files the
  banded viewport time halved. Output is unchanged.

- **Opening a PDF prints nothing.** `IccCache::search_system_cmyk_profile`
  — which `PdfDocument::from_bytes` and `from_owned` call — wrote
  `[ICC] Loaded system CMYK profile` to stderr every time it found one,
  so an application embedding the reader had that line on its stderr for
  every document it opened. The library no longer says it; the `stet`
  command does, as before. Whether a profile was found is
  `IccCache::default_cmyk_hash` being `Some`.
- **An ICC profile that cannot be used is reported, not printed.** A
  profile that would not parse, was in a colour space stet does not
  convert from, or that no transform could be built from, and an image
  conversion that failed, each wrote a line to stderr from inside
  `stet-graphics`. `IccCache` now writes nothing; it reports to a sink the
  caller sets with the new `IccCache::set_diagnostic_sink`, and to nobody
  by default. The PDF reader sets one on every document, so these arrive
  in `parse_warnings` as `ParsePhase::Content` warnings for the page that
  uses the profile (`ICC profile: Failed to parse profile: …`). The `stet`
  command still prints them: for a PostScript job as before
  (`[ICC] Failed to parse profile: …`), and for a PDF with the document's
  other warnings (`warning: ICC profile: Failed to parse profile: …`). The
  cache the renderer builds for itself from a display list has no sink, so
  a failure met only there is no longer printed.

- **Pages are rendered in bands of 128 rows at every resolution.** Bands
  used to be sized to fill 2 MB, which below about 160 dpi meant few of
  them or one: a Letter page had seven at 144 dpi and was not banded at
  all at 72, so most threads had nothing to do at the resolutions a
  viewer draws at. Over the first pages of 41 documents the median render
  went from 9.6 ms to about 5 ms at 72 dpi, and from 8.2 ms to 6.0 ms at
  144 dpi on 24 threads; at 144 dpi on 8 threads it is unchanged, and on
  one thread about 2% slower. Pages wider than 1365 pixels — Letter
  above 160 dpi — already used 128 rows and are untouched. **Pixels change**: a page is not quite
  independent of where its bands fall, so about half of those pages
  differ from before, most by one or two levels in a handful of pixels
  and a few by more in single pixels of a fine pattern or along the edge
  of a shading. The height does not depend on the number of threads, so a
  page still renders the same on every machine.

### Fixed

- **A gradient mesh no longer shows specks of what is under it.** The
  patches of a mesh are each drawn as triangles of their own, and where
  two patches did not divide a shared edge alike a pixel could fall
  between them and be painted by neither: a white or grey speck inside
  the mesh, in a different place at every zoom. Illustrator's gradient
  meshes showed it most. Such a pixel is now painted from the nearest
  triangle. The outline of a mesh is unchanged, and a gap a pixel or
  more wide is left as drawn.

- **A program ending `showpage restore` is no longer told its last page
  was dropped.** The warning for marks painted after the last `showpage`
  counted everything recorded since it, and `restore`, `grestore` and
  `initclip` each record the clip they leave. So the commonest ending in
  PostScript — and every EPS that calls `showpage` itself, rendered
  through the library — reported "painted 1 object(s) and then ended
  without a matching `showpage`, so that page was dropped" for a page
  that had just been output. The warning now counts what was painted,
  and `ExecWarningKind::DroppedFinalPage::objects` is that count.
- **An EPS that calls `setpagedevice` and not `showpage` shows its page.**
  It came out blank from `Interpreter::render` and `render_to_pdf`, from
  the browser build, and from the `stet` command when the bounding box
  did not start at the origin. The page was ended after the `grestore`
  that closes the wrapper stet puts around an EPS, and that `grestore`
  takes the EPS's page device, and what was painted on it, away. The
  page is now ended first.
- **A number or name ended by CR LF takes both characters** (issue #7).
  The scanner took the carriage return and left the line feed in the
  file, so a program that then read from `currentfile` — `readline`,
  `readstring`, in-line image data — started one character early; with
  `readline` that is an empty first line. PLRM 3.2.2 makes the pair one
  newline. Fixed in the scanner for files, the one for filtered files,
  and `token` on a string, which now leaves what follows the pair.
- **A literal or immediately evaluated name takes the white space that
  ends it**, as an executable name and a number do. PLRM says "a name or
  a number" of both `token` and `currentfile`, and Ghostscript does it;
  stet left the character behind after `/name` and `//name`. So
  `(/ab X) token` left `( X)` and now leaves `(X)`, and after
  `currentfile token` had read a literal name, `readline` returned an
  empty line or one beginning with a space. A delimiter that ends a name
  is still left for the token it begins.
- **The program goes on after a mesh whose data a procedure reads from
  comment lines.** Illustrator stores a gradient mesh's data in `%` lines
  after the shading, read a line at a time by a procedure behind
  `ASCII85Decode`. With CR LF line endings the empty line above ended
  the data at once and every mesh painted nothing, without an error. And
  with any line endings, stet called the procedure until it returned an
  empty string, which such a procedure does only at the end of the file:
  the rest of the program was taken as data and nothing after the first
  mesh was run. A procedure feeding `ASCIIHexDecode` or `ASCII85Decode`
  is now asked for data only up to the filter's end-of-data mark.
- **A tiling pattern whose cell is not at its tile's origin is painted.**
  The renderer drew the tiles whose origins lay within a step of the shape
  being filled. A pattern's cell is its `/BBox`, which can sit anywhere: a
  chart whose fills used a `/BBox` of `[144 472 429 540]` with a 68-unit
  step has its cell seven steps from the origin, and those fills came out
  blank. Every tile whose cell reaches the shape is now drawn, which also
  covers cells larger than the step.
- **A pattern tile is no longer drawn a pixel out on one side of a band
  seam.** A tile made of anything but plain fills, strokes and images is
  drawn once and stamped; the stamp's position was truncated towards the
  band's own top-left corner, so a tile crossing two bands could sit one
  pixel differently in each. It is now placed on the page's pixel grid.
- **Pattern fills cost what the shape covers, not what the page does.**
  Each one drew its tiles into a buffer the size of the band and painted
  the whole buffer through the shape. The buffer is now the rows the shape
  reaches. A page of ten thousand small pattern-filled shapes at 72 dpi
  went from 0.94 s to 0.17 s on one thread and from 190 ms to 43 ms on 24.
  Because a tile's position is rounded in single precision relative to
  that buffer, a pattern fill can differ from before by a level or two
  along its edges, and occasionally by a row or pixel of the tile's own
  detail.
- **A font is resolved once for a document, not once for every page.**
  Each page read the font program and built the encoding, widths and
  character maps of every font it used, however many pages before it had
  done the same. `PdfDocument` now keeps resolved fonts, up to 64 MB of
  font data with the least recently used going first, and
  `set_font_provider` discards them. Over 607 pages of 131 documents,
  reading every page a second time took 17% less; a ten-page document
  whose time was nearly all fonts went from 117 ms to 6 ms. Display
  lists, pixels and warnings are unchanged: a page that takes a font an
  earlier page resolved reports the warnings resolving it raised as its
  own, and a font that failed to resolve is tried again by each page.
- **Bands no longer wait on each other to build paths.** The renderer
  grew each path it built a few points at a time, and with every band
  doing that for every glyph the threads spent their time queued in the
  allocator: on a page of text in 25 bands, 31 s of system time against
  16 s of work over 200 renders, and 0.3 s once each path is sized before
  it is filled. That was what made more, smaller bands slower instead of
  faster. Pages render byte for byte as before.
- **Pages set in embedded TrueType fonts are several times faster to
  read.** Every glyph outline set up the font's hinting afresh, which
  runs the font's `fpgm` and `prep` programs: far more work than drawing
  the glyph. It is now set up once per font. On office documents set in
  an embedded Calibri, the first page went from 370–640 ms to 100–140 ms
  end to end; the pages come out byte for byte the same. This is the PDF
  reader only — the PostScript interpreter's Type 42 path was not
  affected. To hold what is set up, `TrueTypePdfFont` and
  `CidTrueTypePdfFont` in `stet_pdf_reader::content::font` have a new
  private field, so code that builds either with a struct literal no
  longer compiles. Reading their fields is unaffected.
- **Text is faster to read: a glyph's outline is drawn once per page.**
  The PDF reader asked the font for an outline — a hinting program or a
  charstring to run — every time a glyph was shown, and a page of prose
  shows a few dozen glyphs thousands of times. It now keeps each font's
  outlines for the rest of the page. Building the display list for the
  first page of six office documents went from 11–19 ms to 6–12 ms; the
  lists are the same.
- **Painting through a clipping rectangle no longer builds a mask per
  element.** With a rectangular clip smaller than the page — how word
  processors write every page — the renderer allocated and filled a
  surface-sized mask of the rectangle for every element it painted, so
  once per glyph. The mask is made once and kept while the clip stands.
  With the outline change above, the first page of six office documents
  at 144 dpi went from 18–32 ms to 13–26 ms, and from 29–56 ms to
  25–40 ms on one thread. Pages render byte for byte as before.
- **Opening a second PDF no longer pays for the system CMYK profile
  again.** `PdfDocument::from_bytes` and `from_owned` searched for the
  profile, read it and built its transforms on every call: about 30 ms,
  which was most of the cost of opening a small document. That is done
  once per process and each document takes its own copy. Opening after
  the first went from 32 ms to 0.6 ms on a typical file. A document's
  cache is still its own — nothing one registers reaches another — and a
  profile installed while the process runs is not noticed; pass a cache
  to a `_with_icc` constructor for that.

## [0.8.5] — 2026-10-09

### Added

- **`PdfDocument::set_max_image_pixels`: an application's own ceiling on
  image size.** stet holds every image to limits sized for prepress
  (100,000 samples a side, four billion in all) and to nothing lower,
  because the right figure depends on the machine. That leaves JPEG 2000
  exposed: its decoder needs about 39 bytes of memory per sample the
  image's header declares, whatever the size of the stream, so a
  legitimate 212-megapixel scan costs 8.5 GB and a hostile 25 KB stream
  declaring 60,000 × 60,000 asks for over 100 GB — and nothing in the
  file tells the two apart. With a ceiling set, an image over it is left
  out of the page with a warning naming its size. The size counted is the
  one decoded: for JPEG 2000 the size in the stream's own header, or the
  reduced size under `ImageResolution::Rendered`, so a very large image
  drawn small is still drawn; for every other image, mask and soft mask,
  the size in its dictionary. Off by default. Also new:
  `DecodeBudget::with_image_pixels`. See `docs/PDF-READER-API.md`, "A
  ceiling on image size".

- **`--box-snap`, and `PdfDocument::page_area_rect_on_pixel_grid`** in
  `stet-pdf-reader`: a `--box` area whose edges fall between device pixels
  is rasterised at its own sub-pixel phase, so it antialiases differently
  from the same area cropped out of a full-page render — 20 % of the pixels
  of a 751 × 666 crop of a textbook spread at 150 dpi differed, by up to 200
  levels. `--box-snap` widens the area outward to whole pixels of the crop
  box's pixel grid at the chosen resolution, so it renders the page's own
  pixels; the output can be up to one pixel larger per side. An area
  outside the crop box, a bleed for one, keeps its reach. `--device png`
  only, and not with `--width`/`--height`. Contributed by @jungseohaan
  (#5).

- **`PdfDocument::set_image_resolution`, and `ImageResolution`.** A
  display list keeps every image at its stored resolution, so it can be
  zoomed into or written to another format; that is
  `ImageResolution::Full`, the default, and it is unchanged. A caller that
  builds a list with `render_page` only to rasterise it at that resolution
  can now say so with `ImageResolution::Rendered`, and get what
  `render_page_to_rgba` does on its own (see "Changed"). See
  `docs/PDF-READER-API.md`, "Display lists and resolution".

- **`PdfDocument::from_owned`: a document that owns its bytes.**
  `from_bytes` borrows the file, so a `PdfDocument<'a>` cannot outlive the
  buffer, and an application that keeps documents open — a viewer, a
  server with a cache — had to store each buffer beside its document or
  resort to a self-referential struct. `from_owned`, `from_owned_with_icc`
  and `from_owned_with_password` take the buffer and return a
  `PdfDocument<'static>`. They accept a `Vec<u8>`, a `Box<[u8]>` or an
  `Arc<[u8]>` (through the new `PdfBytes`) and copy none of them; an `Arc`
  stays shared, so a caller can keep its handle and try again with a
  password. The `from_bytes` constructors are unchanged.

- **`PdfDocument::set_annotation_filter`: draw some annotations and not
  others.** `set_render_annotations` is all or nothing, which does not
  suit an editor that draws review comments itself, as objects the user
  can move, but wants form fields left in the page. An `AnnotationFilter`
  selects by class — `AnnotationClass::Markup`, `Widget`, `Link`, `Other`,
  from the new `AnnotationKind::class()` — and by what the render is for:
  `RenderIntent::View` leaves out `Hidden` and `NoView` annotations,
  `RenderIntent::Print` draws only those with the `Print` flag.
  `AnnotationFilter::draws(&annotation)` is the renderer's own test, for a
  caller that draws the rest. The default is every class, for viewing;
  `set_render_annotations(false)` still turns them all off. See
  `docs/PDF-READER-API.md`, "Drawing some annotations and not others".

- **`stet_render::RegionRender`: a region of a page rendered with a layer
  set.** `render_region_prepared` and its parallel variants take twelve to
  fifteen positional arguments and no `LayerSet`, so a viewer that draws a
  page in tiles could not show or hide layers without interpreting the
  page again. `RegionRender::new(list, prepared, viewport, w, h, dpi)`
  takes the options by name — `.icc()`, `.image_cache()`, `.no_aa()`,
  `.layer_set()` — and renders with `.render()`, `.render_parallel()`,
  `.render_parallel_with_progress()`, `.render_parallel_cancellable()` or
  `.render_band()`. With no layer set it gives the pixels the existing
  functions give, and those are unchanged. One `PreparedDisplayList` and
  one `ImageCache` serve a page under every layer set: the precomputed
  bounds used to leave out a layer hidden by default, which an override
  could then not bring back in a tile that the layer alone touched. Also
  re-exported from the `stet` facade.

- **`stet-wasm`: `set_max_vm(interp, bytes)`** caps PostScript VM in the
  browser, as `--max-vm` does on the command line. The default there is
  1 GiB, a quarter of the address space, which is more than most pages
  embedding the viewer want to grant one document.
- **Licence note for the embedded CMYK profile.** `default_cmyk.icc` has
  been the public-domain (CC0) `CGATS001Compat-v2-micro` profile since
  before 0.1.0, but only its filename — Ghostscript's — said anything about
  where it came from, and a reader could take it for Ghostscript's
  AGPL-licensed profile. `LICENSE-CMYK-PROFILE` in the `stet` and
  `stet-wasm` crates now records its source and terms, and the prebuilt
  archives' `THIRD-PARTY-NOTICES.txt` carries it.

### Changed

- **`stet_core::graphics_state::PatternData` has a new public field,
  `shading_background`**: the `Background` colour of a shading pattern
  (see Fixed). Code that builds a `PatternData` with a struct literal
  needs the field.
- **`stet_core::graphics_state::GraphicsState` has two new public fields,
  `clip_chain` and `clip_chain_stack`** (see Fixed, "A restored clip
  forgot all but its last region"), with a new `ClipChain` type and the
  methods `intersect_clip`, `set_clip` and `reset_clip` to change the
  clip through. Code that builds a `GraphicsState` with a struct literal
  needs the two fields; `GraphicsState::new()` and `..` updates are
  unaffected. As with `overprint_mode` in 0.8.3, the struct becomes
  `#[non_exhaustive]` in 0.9.0. Code that sets `clip_path` directly still
  works: a state with a path and an empty chain is restored from the path.

- **`stet` exits 1 when a job fails.** A PostScript job stopped by an
  error, a timeout or a memory limit was reported on standard error as
  `Job N FAILED` while the process exited 0, so a script, a `make` rule
  or a CI step took a failed conversion for a good one. The status is now
  1 if any job failed — the remaining files are still processed, as
  before, and the closing line counts the failures (`Processed 3 jobs, 1
  failed`). A status a program asks for with `.quitwithcode` still wins,
  `quit` is still a success, and the interactive viewer is unaffected.
  Anything that ran `stet` over PostScript known to raise errors and
  relied on a zero status needs to allow for the new one.

- **A page that draws one gradient thousands of times renders in a tenth
  of the time and a third of the memory.** Some producers build a gradient
  out of thin clipped strips, each a separate `sh` of the same shading:
  pdf.js `bug1721218_reduced.pdf` draws 41 shadings 3,531 times on one
  letter page, and took 12.6 s and 2.6 GB at 72 dpi. It now takes 1.2 s
  and 1.0 GB, and the output is byte for byte the same, as it is for the
  first two pages of all 692 PDFs in the test set. Three things were
  wrong. The renderer visited every pixel of a shading's bounding box —
  the whole page, when it has no `/BBox` — before asking the clip whether
  to paint it; it now finds the stretch of each row the clip lets through
  first. Its cache of rasterised clip masks had no limit and held one for
  each of the page's thousands of clips; it is now bounded at 32 MB. And
  the reader parsed and sampled a shading's function afresh for every use;
  the colour stops are now kept for the page.

- **A very large JPEG 2000 image drawn small is decoded small.** Where a
  page is rasterised at once — `render_page_to_rgba` and its variants, and
  `stet --device png` for PDF input — a JPEG 2000 image the page draws at
  half its stored size or less is decoded at a lower resolution level of
  its codestream rather than in full and then scaled down. A 212-megapixel
  scan (pdf.js `issue19517.pdf`) rendered 3,152 pixels wide went from
  8.6 GB and 8 s to 0.6 GB and 1.1 s. The level is chosen to be at least
  the size drawn and to keep the picture within a quarter of a device
  pixel of where the full image would put it; a soft mask is averaged down
  to match. Pixels of such pages differ slightly from before: the
  wavelet's own smaller image is not the same filter as averaging blocks
  of the large one. Images with a `/Mask`, palette images, images inside
  tiling patterns or Type 3 glyphs and images in encrypted files are
  decoded in full as before, and so is everything in a display list from
  `render_page`, the viewer and PDF output, which stay independent of
  resolution.

- **`Resolver::data()` returns `&[u8]` borrowed from the resolver**, where
  it returned `&'a [u8]` borrowed from the file. A resolver may now own
  its bytes, so the longer lifetime can no longer be promised. Code that
  uses the slice while it holds the resolver is unaffected; code that kept
  the slice after letting the resolver go needs to keep the resolver, or
  its own reference to the file.

- **What the reader skips, it now reports.** `stet-pdf-reader` carries on
  past most of what is wrong with a page, which is right, but several of
  the things it carried on past left no trace: the page simply had
  something missing. These are now in `PdfDocument::parse_warnings()`:
  - **An operator that fails.** It is skipped and the stream goes on, as
    before, with a `ParsePhase::Content` warning naming it: `operator Do:
    object 12 0 not found`, `operator Do: decompression error: …`,
    `operator sh: sampled function has 18 inputs (1 to 16 supported)`,
    `operator c: need 6 operands, have 4`. So an image that will not
    decode and a shading whose function is refused both say so.
  - **A form, pattern, glyph procedure or soft-mask group whose stream
    ends in an error**, and **a page content stream that cannot be
    decoded** when the page has others that can.
  - **A page tree that loses pages**, under the new `ParsePhase::PageTree`:
    nested more than 256 levels deep, or a node listed twice. Such a
    document could open with no pages and no explanation.

  A page keeps at most 64 distinct content warnings, then one saying the
  list is cut short, and a message repeated by every operator in a stream
  costs a hash lookup. Nothing is drawn differently. **The `stet` command
  line prints these**, so a file that rendered silently with something
  missing now says what: of 1,681 test PDFs, 29 gain `warning:` lines (at
  most 28 each), most of them paths and text operators with the wrong
  number of operands.

- **`stet-pdf-reader` no longer prints to stderr.** A content stream
  error, a font or soft mask that would not load, a missing predefined
  CMap, a page cut short by the nesting budget and a CCITT image that
  needed a fallback were each written straight to the terminal of
  whatever application linked the library. They are now recorded in
  `PdfDocument::parse_warnings()` under the new `ParsePhase::Content`,
  with the page as the warning's location, when the page is first
  rendered; rendering it again adds nothing. Two of them were silenced
  after their first occurrence in the whole process, so a second document
  with the same fault said nothing; each document now has its own record.
  The `stet` command line prints them itself, so its output is unchanged
  apart from the wording of the two CCITT messages. Also new:
  `Resolver::warnings()` and `WarningSink::record_once`. A lint keeps
  the library from printing again.

- **An annotation flagged `NoView` is no longer drawn.** The flag means
  "do not display on screen"; it marks print-only content such as a
  watermark that should appear on paper alone. stet honoured `Hidden` and
  ignored `NoView`, so such an annotation showed in every render. A render
  is now for viewing unless told otherwise, and
  `set_annotation_filter(AnnotationFilter::new(RenderIntent::Print))` gives
  the print reading, in which these annotations are drawn.

- **The minimum supported Rust version is now 1.92** (was 1.88). The JBIG2,
  CCITT and JPEG 2000 decoders stet uses — `hayro-jbig2`, `hayro-ccitt` and
  `hayro-jpeg2000` — were two to three releases behind, held there by the
  old floor: their current versions need 1.92. They are now 0.3.1, 0.4.0
  and 0.4.1. A JBIG2 image is also packed to one bit per pixel as it is
  decoded, where it used to pass through a one-byte-per-pixel copy first.
  The 212-megapixel JPEG 2000 page of pdf.js's `issue19517.pdf` peaks at
  8.6 GB where it took 11 GB; that is still far too much, and is not
  finished work.

### Fixed

- **A gradient mesh from Illustrator raised `typecheck` in `shfill`.** A
  mesh or patch shading (ShadingType 4 to 7) may take its `DataSource`
  from a file as well as a string or an array (PLRM 3, 4.9.3), and
  Illustrator writes a gradient mesh that way: the vertex data follows
  the dictionary in the program, behind a filter on `currentfile`. stet
  accepted only the string and the array. A file is now read to its end,
  from where it stands, and painted as the same bytes in a string would
  be. Reported by @vivozi (#6), with a reproducer and the place in the
  source. Two more of the same kind, found beside it:
  - **A sampled (Type 0) function** may likewise take its samples from a
    positionable file; a `ReusableStreamDecode` filter, the way in-line
    data becomes one, was a `typecheck` there too. The samples are read
    from position 0, as the manual says, wherever the file was left.
  - **`setfileposition` raised `ioerror` for a `ReusableStreamDecode`
    filter**, the one filter that exists to be positioned. A program that
    paints one reusable stream twice repositions it in between, and could
    not.

- **Four ways a damaged PDF could stop the process**, found by fuzzing
  `stet-pdf-reader` and present in every build:
  - **An embedded OpenType font whose `CFF ` table lies past the end of
    the font** panicked: the table was sliced at its declared offset and
    length without checking either. It is now read as far as the data
    goes. New: `stet_fonts::truetype::table_data`.
  - **A mesh shading (Types 4 to 7) with a short or missing `/Decode`**
    panicked, and one whose coordinates and colour components were
    declared zero bits wide never finished reading, taking memory until
    none was left. A layout that cannot describe a vertex is now refused,
    with a warning from the reader and `rangecheck` from `shfill`. New:
    `stet_graphics::mesh_shading::mesh_layout_is_readable`.
  - **An image smaller than its soft mask, with less data than its
    dimensions promise,** panicked while being enlarged to the mask's
    size. The missing samples are read as zero.
  - **A TrueType glyph whose contours end out of order** could claim all
    of its points again for every contour, so a 256 KB file asked for
    3.7 GB. Such a contour is now empty, and a composite glyph is held to
    the 65,535 points the format allows in total.

- **Three ways a small damaged PDF could take a very long time**, found
  by fuzzing `stet-pdf-reader`:
  - **A font that cannot be resolved, used inside nested Type 3 glyphs,**
    was resolved again, and its substitute read again, for every glyph
    shown: a 7 KB file took fifteen seconds. The substitute is now
    remembered for the font object and not only for its resource name.
  - **An object stream that cannot be read** was decoded again for every
    object the cross-reference table placed in it, so opening a file with
    a costly broken stream took eleven seconds. It is now tried once.
  - **The limit on a page's nested content counted streams, not their
    length.** A long form or glyph procedure run thousands of times went
    almost uncharged — 23 seconds on 6% of the allowance, and a quarter
    of an hour had it all been spent. The charge now grows with the
    stream's length beyond 4 KB, which bounds a page at about 4 GB of
    nested content; shorter streams, which is every Type 3 glyph and
    small form, cost what they did. No page of the 2,690 PDFs the limit
    was first measured on reaches it.

- **A tiling pattern painted under a soft mask ignored the mask.** In
  `stet-pdf-reader`, a soft mask set with `gs` covers what the stream
  paints from then on, which the reader tracks as a scope over its
  display list. A tiling pattern's cell is interpreted into a display
  list of its own, and the scope was left open across that: it was closed
  inside the cell, around the cell's own contents, and the fill or stroke
  that used the pattern was painted whole. A page that set a mask and
  then filled with a tiling pattern — a patterned shape with a feathered
  edge, text punched out of a texture — showed the pattern across the
  whole shape, and the pattern's cell could lose part of its own content
  for every later use. A Type 3 glyph procedure that sets a soft mask of
  its own had the same fault, dropping the mask from everything painted
  before the glyph. The cell and the glyph procedure are now interpreted
  with no scope open, and the page's scope carries on after them. Shading
  patterns were not affected.

- **A restored clip forgot all but its last region.** The clip is the
  intersection of every region set since `initclip`, but the interpreter
  kept only the most recent one. Nothing went wrong while clips only
  narrowed; once a `grestore`, `restore`, `setgstate` or `cliprestore`
  brought an earlier clip back, it came back as its last region alone, so
  a page that clipped twice and then ran any nested `gsave … clip …
  grestore` painted outside the first clip from then on. An `eoclip` also
  came back as a non-zero winding clip, filling its holes. Every region is
  now kept, with its rule, and the restored clip is rebuilt from all of
  them. Successive rectangles are kept as the one rectangle they share,
  which `clippath` now returns in place of the last rectangle set.

- **A PostScript shading pattern painted nothing, and a tiling pattern
  painted fills only.** A pattern is a paint, used by whatever `fill`,
  `stroke` and `show` mark (PLRM 3, 4.9). A shading pattern
  (`PatternType 2`) was accepted by `makepattern` and `setpattern` and
  then drew nothing at all, for any shading type; a tiling pattern was
  honoured by `fill`, `eofill` and `rectfill`, while a stroke, text or a
  stencil mask set in it came out in a solid colour. Now, for both kinds:
  - **Fills, strokes (`stroke`, `rectstroke`) and text are painted with
    the pattern.** A patterned stroke is painted as the area the stroke
    covers and patterned text as its outlines, so every output device sees
    an ordinary pattern fill; in PDF output such text is therefore
    outlines rather than text.
  - **A shading pattern** stays where `makepattern` placed it, whatever
    the current matrix when it is used, paints its shading's `Background`
    across what it fills, and reads a mesh's `DataSource` from the start
    of a positionable file each time one is made.
  - **`imagemask` is painted with the pattern** too, where it had used a
    solid colour: the pattern shows through the mask's painted samples.
  - **`makepattern` no longer disturbs the graphics state.** `PaintProc`
    ran in the program's own state, so the colour, line width and path it
    set stayed set afterwards and the current path was lost; and a cell
    made while another pattern was current was painted with that pattern,
    which turned an uncoloured pattern's cell into stripes of the wrong
    colour. It now runs between an implicit `gsave` and `grestore`, with
    no pattern current.

- **A JPEG 2000 image whose own header claims an absurd size aborted the
  process.** `stet-pdf-reader` checks an image's `/Width` and `/Height`,
  but a JPEG 2000 stream carries its own, and those are the ones the
  decoder allocates for. A real 25 KB image with its header rewritten to
  2³¹ × 2³¹ samples, in a dictionary still saying 512 × 384, asked for
  1.8 × 10¹⁶ bytes: an allocation failure, which no caller can catch. The
  size in the stream is now held to the limits every other image is
  (100,000 samples a side, 4 × 10⁹ in all), and an image over them is
  refused with a warning. Found while measuring where the memory goes on a
  212-megapixel JPEG 2000 page.

- **A CMap with a byte that is not UTF-8 inside a hex string panicked.**
  `stet-pdf-reader` reads CMap streams as text, so such a byte becomes a
  three-byte replacement character, and two places then cut the hex string
  at a fixed byte offset — inside the character. A `/ToUnicode` stream with
  `<0041> <ÿÿÿ>` did it, and so did an embedded encoding CMap with a
  codespace range of `<ÿ>`; both are a panic in a release build, on opening
  the page. Found by the fuzzer. Such a string is now not a hex string, and
  the entry is skipped.

- **A PDF function could abort the process, panic, or take all the memory
  there is.** Functions colour every shading and convert every spot colour,
  and `stet-pdf-reader` took their dictionaries at their word. Found by the
  fuzzer, then by reading the rest of the file; each of these is a PDF
  under 1 KB:
  - A sampled (Type 0) function whose `/Size` is `[65535 65535 65535]`
    asked for its whole table in one reservation, 2.2 × 10¹⁵ bytes, and the
    allocator **aborted the process** — which no caller can catch. One
    entry of two billion, or `-1`, filled memory instead. The table now
    holds the samples the stream contains; one the stream does not reach
    reads as zero, as it did before.
  - `/Size []` panicked on an index; an entry of `0`, or of `1` with two or
    more inputs, and a `/BitsPerSample` of 64, overflowed (a panic in a
    debug build). `/Size` entries must now be positive, one per input, and
    `/BitsPerSample` one of the eight values the format allows; a function
    that fails either is refused, and what it would have coloured is not
    drawn.
  - A sampled function with more than 16 inputs is refused, as poppler
    refuses it: evaluating one point reads 2^m samples. One of the pdf.js
    test files, `axial_shading_many_inputs.pdf`, has 18; it drew a black
    page and now draws nothing, as poppler and Ghostscript do.
  - A calculator (Type 4) function has no loops, but `2 copy 4 copy 8 copy
    …` doubles its operand stack with each pair of tokens: forty of them
    took 4 GB. The stack now stops at 100 operands, the figure in the
    standard, which poppler and pdf.js also use.
  - `idiv` and `mod` by a number between −1 and 1 divided by zero and
    **panicked in a release build**, since both work on truncated
    integers; they give 0, as division by zero already did. `bitshift` by
    64 or more, and a function leaving fewer results than it has outputs,
    no longer overflow.

  Every valid file renders as before: two pages of each of 1,681 PDFs are
  byte-identical, bar the one above.

- **A PostScript program could raise `--max-vm`.** `MaxLocalVM` is a user
  parameter, and `<< /MaxLocalVM 2000000000 >> setuserparams` replaced
  whatever ceiling the command line had set — so `--max-vm 16` bounded only
  a program that left it alone. The host's ceiling now holds: a program may
  lower its limit and raise it again, but not past what the host allows,
  and `currentuserparams` reports the limit in force rather than the
  request. The built-in 8 GiB default is a ceiling in the same sense; pass
  `--max-vm` to allow more. Library users get the same guarantee from
  `Context::max_local_vm`, and `Context::vm_limit()` returns the limit in
  force.
- **A TrueType or OpenType font among the embedded resources never
  loaded.** `resources/Font/` may hold `.ttf` and `.otf` files beside the
  Type 1 ones, but they were read from disk even where the resources are
  embedded in the binary and there is no disk — a WebAssembly build. None
  of the 35 bundled fonts is affected, being Type 1; this matters to a
  build that embeds fonts of its own.
- **A large image drawn small no longer costs its full size in memory, and
  an image with a soft mask no longer costs it once per band.** Rendering
  converted every image to RGBA at full size before scaling it down, and
  an image inside a soft mask or a transparency group — every PDF image
  with an `/SMask` is one — was converted again by each band that touched
  it, with bands running in parallel. A 4500×6442 image with a soft mask,
  rendered 800 pixels wide, peaked at 1,075 MB on 24 threads; it now peaks
  at about 156 MB on any number, most of which is the decoded image
  itself. Four changes, none of which alters a pixel:
  - images inside soft masks and transparency groups are converted once
    per page, like images outside them;
  - an image that is scaled down is converted a strip of rows at a time,
    straight into the scaling filter, and never held at full size;
  - a page's images are converted in parallel;
  - an image drawn several times on a page — a logo, a texture — is
    converted once for all the placements that come out as the same
    pixels. That image drawn nine times renders in a quarter of the time
    on 24 threads and a tenth of it on one.

  One cost: converted images inside groups and soft masks are now held
  until the page is finished, so a single-threaded render of a page with
  many of them that are *not* drawn small can peak higher than before.

- **A colour key on a 16-bit image cleared the wrong pixels.** The
  renderer looked up each pixel's key one byte per sample, so with
  `bits_per_component: 16` it tested low bytes and neighbouring pixels'
  samples. It now tests each sample's high byte, the value the pixel is
  painted with. stet's own PostScript and PDF front ends never produce
  such an image (they reduce samples to 8 bits first), so only a display
  list built elsewhere was affected. `docs/DISPLAY-LIST.md` now says what
  sample layouts and keys a renderer is given ("Sample depth"); it listed
  depths of 1, 2 and 4 bits that no display list carries.

- **A PDF image declaring 9 to 15 bits per component rendered as noise.**
  PDF allows 1, 2, 4, 8 and 16; the reader unpacked the first three and
  reduced 16-bit samples, but handed any depth in between on as packed
  bytes, which were then read as 8-bit samples. Such an image, or soft
  mask, is now unpacked bit by bit and reduced to the nearest 8-bit
  value, as the other depths are, and a colour key or `/Decode` on it
  applies as it does to them. Ghostscript draws nothing for these files
  and poppler keeps the low 8 bits of each sample.
- **A PDF cut off just after its `startxref` keyword did not open.** The
  reader took the keyword as a promise of an offset and failed with
  "expected integer" when none followed, though a missing keyword was
  already handled. Such a file now opens the same way: from the
  cross-reference table when one is there, otherwise by scanning for its
  objects. Found with `issue6069.pdf` from the pdf.js test set.
- **A PDF page with a zero-size MediaBox crashed the PNG writer.** A page
  declaring `/MediaBox [0 0 0 0]` rendered to a 0 × 0 image, and `stet
  --device png` panicked writing it. A MediaBox that encloses no area is
  now treated as a missing one always was, and replaced by US Letter; a
  CropBox with nothing left inside the MediaBox — empty, or lying wholly
  outside it — is replaced by the MediaBox. Each replacement is reported
  by `PdfDocument::parse_warnings`, as `ParsePhase::PageBoxes`. The
  command line also reports a page too small to have any pixels at the
  chosen resolution as an error and exits 1, where it would have
  panicked. Found with `boundingBox_invalid.pdf` from the pdf.js test set.
- **A DeviceN colour space with many colourants could exhaust memory, in
  PDF and in PostScript.** A tint transform is sampled into a table of
  `samples ^ colourants` entries, and the colourant count is the file's to
  choose. A 1.1 KB PDF with an axial shading in a nine-colourant space took
  4.2 GB to open; eight colourants cost 540 to 690 MB for each such space;
  and in PostScript `setcolorspace` ran the tint transform procedure once
  per entry, 387 million times for nine colourants. Every such table now
  shares one ceiling, `TintLookupTable::MAX_GRID_POINTS`, sized by
  `TintLookupTable::grid_samples`. Up to seven colourants nothing changes.
  Eight get six samples a side where they had nine (eight, in a shading).
  Beyond eight there is no table: colours are computed from the tint
  transform itself, which is exact — a fill or stroke as before, an image
  pixel by pixel, an Indexed palette entry by entry — and what is given up
  is the spot identity of that colour in `--device pdf` output, which is
  written in the alternate space. `TintLookupTable::lookup_1d` and
  `lookup_nd` also return zeros for a table they cannot interpolate, where
  `lookup_nd` indexed out of bounds for more than eight inputs. Found with
  `postscript_type4_many_outputs.pdf` from the pdf.js test set.
- **A small PDF could ask for an unbounded amount of nested content.**
  Form XObjects, tiling patterns, Type 3 glyphs, soft-mask groups and
  annotation appearances may nest twenty deep, and nothing limited how many
  ran: a form drawing itself eight times, or a Type 3 glyph showing three
  copies of itself, ran until the process was killed, and so did nineteen
  ordinary forms each drawing the next twice. Two things bound it now. A
  stream that is already being interpreted is not entered again — a form
  cannot draw itself, so there is nothing to draw — which makes every
  self-referencing file finish at once. And each page has a budget for
  nested content, charged by depth, 115 times what the busiest of 33,567
  real pages used; a page that spends it draws what it had drawn, warns,
  and stops. The files that used to be killed now take up to a second and
  1.2 GB, which is the display list of what they did draw.
  Reuse is unaffected: a form or glyph used any number of times in a row is
  drawn each time.
- **An AES-256 PDF did not open when its password needed Unicode
  preparation.** PDF 2.0 has the writer run a password through SASLprep
  (RFC 4013) before hashing it: compatibility forms are folded, characters
  such as the soft hyphen are dropped. stet hashed the bytes as typed, so
  a password entered with a full-width letter, a decomposed accent or a
  non-breaking space was refused although it was the right one. The reader
  now prepares the password and tries that first, then the bytes as given
  for files whose writer skipped the step; both are cut to the 127 bytes
  the algorithm reads. The preparation is the new `saslprep` feature of
  `stet-pdf-reader`, on by default; it brings in the `stringprep` crate and
  its Unicode tables (about 170 KB in the `stet` binary), and a build
  without it behaves as before. RC4 and AES-128 files are unaffected.

- **A PDF's owner password did not open it.** An encrypted PDF has two
  passwords, and either one decrypts the file. stet tried the password it
  was given only as the user password, so `--password` with the owner
  password, or `PdfDocument::from_bytes_with_password` with it, was refused
  as wrong at every revision of the Standard security handler. It is now
  tried as each, user first: for RC4 and AES-128 files by decrypting `/O`
  to recover the user password, for AES-256 files against the owner hash
  and the key wrapped in `/OE`.

- **A password with an accented letter did not open an RC4 or AES-128
  PDF.** Those security handlers store the password in PDFDocEncoding —
  Latin-1 for accented letters, its own codes for a few characters such as
  the euro sign — and a caller passes what the user typed, which is UTF-8.
  The two agree only for ASCII, so `--password æøå` was refused on a file
  whose password is exactly that. The bytes as given are still tried
  first; when they are UTF-8 with something beyond ASCII, the
  PDFDocEncoding form is tried after them, for the user and the owner
  password alike. AES-256 files, which store UTF-8, already worked.

- **An encrypted PDF stating an impossible key length panicked.** The
  `/Length` in an `/Encrypt` dictionary was used as the key size without a
  check: zero divided by zero in RC4, and anything over 128 bits read past
  the end of a digest. The value is now held to the 40 to 128 bits the RC4
  and AES-128 handlers define, so such a file is refused as needing a
  password, or opens if its key works at the nearest valid length.

- **A `/Matte` image whose soft mask was cut short panicked.** An image
  premultiplied against a matte colour is divided back out by its soft
  mask; when the mask's stream ended early the loop read past its last
  sample. Pixels with no mask sample are now left as they are. Found in a
  public PDF corpus.

## [0.8.4] — 2026-10-04

### Added

- **`rendering_intent` on the shading parameter structs**
  (`AxialShadingParams`, `RadialShadingParams`, `MeshShadingParams`,
  `PatchShadingParams`): the intent the shading's colours were converted
  with, for renderers that convert them again. Code that builds these
  structs with a struct literal must add the field (or use
  `..Default::default()`); as with `GraphicsState.overprint_mode` in
  0.8.3, the policy is that outside code reads these structs rather than
  writes them.
- **`color_lut_components` on `MeshShadingParams` and
  `PatchShadingParams`**: the shading's function sampled at the
  `color_lut` inputs as components of the shading's own colour space —
  gray, spot tints, CMYK — before conversion, for writers that emit the
  function again. Struct literals must add it (or use
  `..Default::default()`), under the same policy.
- **CMYK conversions that take a rendering intent:**
  `IccCache::convert_cmyk_with_intent`, `convert_cmyk_readonly_with_intent`
  and `DeviceColor::from_cmyk_icc_with_intent` in `stet-graphics`.
  `convert_color_readonly_with_intent`, `convert_color_with_intent` and
  `convert_image_8bit_with_intent` now honour the intent for CMYK profiles;
  the intent-less conversions are relative colorimetric, as before.
- **`--default-intent relative|perceptual|saturation|absolute`**: the
  rendering intent pages start with, for PostScript and PDF input, in
  place of relative colorimetric. A document that selects an intent — an
  `ri` operator, an ExtGState `/RI`, an image's `/Intent`,
  `setrenderingintent` — still gets it; this is a default, not an
  override. With most press profiles the intent picks a different CMYK
  table, so `--default-intent perceptual` gives the colours lcms2-based
  tools such as ImageMagick produce by default. In the library:
  `PdfDocument::set_default_rendering_intent` in `stet-pdf-reader`,
  `InterpreterBuilder::default_rendering_intent` in `stet`, and
  `Context::set_default_rendering_intent` / `Context::initial_gstate` in
  `stet-core`, taking the new `RenderingIntent` enum
  (`stet_graphics::rendering_intent`, re-exported by both).
- **`GraphicsState.icc_components`** in `stet-core`: the components of
  the current colour in an ICCBased space, kept so `setrenderingintent`
  can convert them again. Adding it breaks struct literals of
  `GraphicsState`, under the same reader-not-writer policy.
- **`FileEntry.global`, `FileEntry.created_after_save`,
  `FilterState.owns_source` and `VmMarks.files`** in `stet-core`: a file
  now belongs to local or global VM, so `restore` can close and reclaim
  the local files a save level opened, and a filter knows whether closing
  it closes its source. These are interpreter internals that happen to be
  public; adding the fields breaks struct literals of the four types,
  under the same reader-not-writer policy.
- **`SkiaDevice::set_bpc_mode` and `build_icc_cache_for_list_with_bpc`**
  in `stet-render`: the black-point compensation mode for colours the
  renderer converts, which `build_icc_cache_for_list` leaves at the
  default.
- **`Context::newerror`** in `stet-core`: whether a job that ended in
  `PsError::Stop` ended on an error or on `quit`, which also stops.
- **`ViewerOptions` and `run_viewer_with_options`** in `stet-viewer`:
  the viewer's settings as a struct, with the new `bpc_mode` among them —
  the black-point compensation of the colour cache the display lists were
  built with, which the viewer must convert images and overprint with too.
- **Render a page box, or a region, of a PDF page as the page:** `--box`
  on the command line and `PdfDocument::set_page_area` in
  `stet-pdf-reader`. `--box art` (or `media`, `crop`, `bleed`, `trim`)
  renders that box; `--box llx,lly,urx,ury` renders a rectangle in PDF
  points in the page's unrotated space. The area becomes the page — its
  size is the output size, `/Rotate` applies to it, and `--width`,
  `--height` and `--transparent` work on it — and only its pixels are
  rasterised, so cropping placed artwork from a large page no longer means
  rendering the whole page. A box the page does not declare is its crop
  box, and areas are clipped to the MediaBox rather than the crop box, so
  a bleed renders. For PDF input, with `--device png` or `--device pdf`.
  `PageArea`, `PdfDocument::page_area_rect` and
  `PdfError::EmptyPageArea` (an area that misses the page) are new.
- **`stet_graphics::image_samples`**: `to_8bit`, the nearest 8-bit value
  of a sample of any depth, and `ColorKey`, a colour-key mask tested on
  samples as encoded — what both front ends now use.
- **`transfer` on `ImageParams` and the shading parameter structs**
  (`AxialShadingParams`, `RadialShadingParams`, `MeshShadingParams`,
  `PatchShadingParams`): the transfer function in force, as `FillParams`
  and `StrokeParams` already carry it, and `TransferState::rgb_tables`,
  `apply_rgb`, `rgb_luts`, `apply_to_rgba` and `transfer_lookup` in
  `stet-graphics` to apply one. The renderer now applies the field (see
  Fixed); a third-party renderer should apply it to the final RGB of fully
  opaque paints. Struct literals must add the field, under the same
  reader-not-writer policy as `rendering_intent`.
- **`PdfDevice::in_memory`** in `stet-pdf`: a PDF device whose document is
  taken as bytes (`take_pdf_bytes_with_context`) rather than written to a
  file at the end of the job. It derives no output path from page names,
  and writes a `/Title` only when a pdfmark gives one.
- **Font copies for devices that read fonts after the page is sent**:
  `OutputDevice::keeps_text_fonts` and `Context::font_snapshots` in
  `stet-core` (module `font_snapshot`), `TextParams::font_snapshot` in
  `stet-graphics`. While the device asks, the interpreter copies each font
  text is shown with before any `restore` can reclaim it or revert glyphs
  added to it, and marks the `Text` element with its copy. The font's
  `font_entity` is valid only while the font lives.
- **`stet_ops::remove_pdf_authoring_ops`**: takes `pdfmark`,
  `setdistillerparams` and `currentdistillerparams` back out of
  `systemdict`, for a context that runs screen jobs after PDF ones.
  `register_pdf_authoring_ops` may now be called again; it adds nothing to
  the operator table the second time.
- **`OutputDevice::resize_page`** in `stet-core`: `setpagedevice` offers
  a new page size to the current device before replacing it with one from
  the device factory. A device that holds the job's pages until the end
  takes the size and returns true; the default, false, keeps the old
  behaviour. A new device from the factory is told its size the same way.
- **`PdfDevice::set_page_size_in_points`** in `stet-pdf`: the next page's
  size in points, for a display list drawn at exactly that size, as
  `stet_pdf_reader` renders a page. `set_page_size` takes whole device
  pixels, which rounds a page such as A4.
- **`Context::set_gstate_object`** in `stet-core`: replace a `gstate`
  object's state so that `restore` can revert it, backing up what the
  object held if it predates the current `save`. Write `gstate_store`
  through it, as dictionaries are written through `dict_put_cow`.

### Deprecated

- **`stet_viewer::run_viewer`**, for `run_viewer_with_options`. It has no
  way to take the black-point compensation mode, so it keeps the default;
  it will be removed in 0.9.0.

### Fixed

- **CMYK colours, images and shadings in PDF honour the rendering
  intent.** stet converted every CMYK source — DeviceCMYK and ICCBased
  alike — through its profile's relative colorimetric table whatever the
  document asked for, so `/Perceptual ri`, an ExtGState `/RI` or an
  image's `/Intent` changed nothing — and most press profiles (ISO
  Coated v2, FOGRA39, Japan Color 2001, SWOP) have perceptual tables that
  differ. Each intent now reads the table lcms2, and so Ghostscript, uses:
  `A2B1` for relative colorimetric, `A2B0` for perceptual, `A2B2` for
  saturation, with black-point compensation as lcms2 applies it
  (perceptual and saturation always; a profile with no `A2B2` gives
  saturation its `A2B0`, uncompensated). Absolute colorimetric renders as
  relative colorimetric, as before. Content that states no intent is
  relative colorimetric, as before. Each extra table is built the first
  time a page uses it. An `ri` after `k`/`K` applies to the colour
  already set, as it does after `sc`/`scn`. Overprint follows the intent
  of the element painting; transparency groups composited in CMYK stay
  relative colorimetric.

  This applies where the CMYK profile is a *source*: `--cmyk-profile`, the
  system profile, or an ICCBased CMYK colour. **In a PDF/X document the
  output intent's CMYK is the output**, so DeviceCMYK, and anything
  converted into the output intent, is shown the same way whatever the
  intent; there the intent governs the conversion into the output
  intent (ICCBased and Lab colours), as before. The Ghent Workgroup's
  output-intent tests (GWG 13.0, 22.1) depend on that.
- **CMYK colours, images and shadings in PostScript honour
  `setrenderingintent`** the same way. PostScript has no output intent, so
  the CMYK profile is always a source: `setcmykcolor`, colours in ICCBased,
  Indexed, Separation and DeviceN spaces that convert through a CMYK
  profile, shadings and images now take the current intent, and
  `setrenderingintent` converts the current colour again, as `ri` does in
  PDF and as Ghostscript does.
- **ICCBased CMYK colours in a PDF/X document ignored the rendering
  intent.** In a document with an output intent, an ICCBased CMYK colour,
  image or shading — FOGRA39 content in an ISO Coated v2 document, say —
  is converted into the output intent and shown through it, and that
  conversion is where the intent applies. stet made it with moxcms's
  perceptual transform whatever the content asked for, including at the
  default, relative colorimetric. It now reads the intent's tables on both
  sides as lcms2 does without black-point compensation — within 0.06 of
  255 ink levels on the press profiles in the corpus — so relative
  colorimetric content moves by 3–12 levels on average and up to 69, and
  saturation by about 30. A profile stet cannot read itself (one with an
  XYZ PCS) goes through moxcms's transform for the intent, about one ink
  level from lcms2. `IccCache::convert_color` and `convert_image_8bit`,
  which take no intent, now convert RGB and CMYK sources in a proofing
  chain relative colorimetric rather than perceptual. Overprint and CMYK
  blending still use an ICCBased CMYK colour's own numbers, as GWG 16.4
  expects.
- **ICCBased Gray colours in a PDF/X document ignored the rendering intent
  and black-point compensation.** moxcms could build the conversion into
  the output intent only as absolute colorimetric, so that is what every
  Gray colour got. Gray now converts as lcms2 does:
  - by its intent;
  - with black-point compensation when `--bpc` is on, the default, from
    the gray's black to the output intent's black, as lcms2 detects it
    for a destination (`cmsDetectDestinationBlackPoint`, which stet now
    implements);
  - into an ICC v4 output intent, compensated under perceptual and
    saturation whatever `--bpc` says, as lcms2 does.

  The Ghent Workgroup's 16-bit gray image test (GWG 18.3) made its
  reference that way. Its X, which showed at 3.4 sRGB levels on average and
  up to 36, is now at the 1-level noise of a test that compares an image
  with itself. With `--bpc off` it shows at about 6, which is lcms2's
  answer without compensation. Gray profiles with a LUT or a Lab PCS keep
  the old conversion; every Gray profile under an output intent in the
  test corpus is the usual tone-curve kind.
- **ICCBased RGB colours with a pure-gamma profile went wrong in a PDF/X
  document wherever a channel was zero.** Converting an RGB colour into
  the output intent runs it through its profile's tone curves. When a
  curve is a single gamma, as in Apple RGB, ColorMatch RGB or any other
  γ 1.8 profile, stet evaluated it with moxcms's approximate power
  function, which returns garbage at 0. Pure red or a saturated green then
  collapsed, up to 240 ink levels from lcms2 (42 on average) on the γ 1.8
  profiles GWG 13.0 embeds; no page in the test corpus happens to paint
  such a colour. Tone curves now evaluate as lcms2 does: a pure gamma
  exactly, a table with lcms2's 16-bit interpolation, and parametric
  curves by lcms2's own formulas. The table change moves a few hundred
  pixels of sRGB and eciRGB content in the corpus by one level.

  RGB profiles built on tables also follow lcms2 now: the table comes from
  the intent's tag, else `A2B0`, else the tone curves and matrix (rather
  than any table the profile has), and it is interpolated tetrahedrally
  rather than trilinearly. ICC v2 `lut8Type` tables are read too.
- **`--bpc` now reaches ICCBased RGB and CMYK colours, and Lab, in a PDF/X
  document.** Converting them into the output intent ignored black-point
  compensation, so `--bpc on`, the default, meant one thing for Gray and
  another for everything else. Ghostscript and Acrobat both compensate
  this conversion by default. It now compensates as lcms2 does: from the
  source's black, as lcms2 detects it, to the output intent's.
  - **Relative colorimetric RGB gets lighter, more open shadows:** about 6
    sRGB levels on average and up to 40, compressed into the press's
    range instead of clipped at its ink limit. This is the default intent,
    so it covers most PDF/X files made from RGB artwork. Tagged CMYK moves
    by 1.6–9 levels on average.
  - **Perceptual barely moves:** into an ICC v2 output intent lcms2 drops
    a compensation that small. Into an ICC v4 output intent it compensates
    perceptual and saturation whatever the flag, and so does stet.
  - **The Ghent Workgroup's X marks fade:** GWG 17.2's, which showed at 6
    levels, is gone, and GWG 16.1's are fainter. Every region the change
    moves comes closer to Ghostscript's output.
  - **What moves:** what is shown, the ink recorded for CMYK blending, and
    a Lab colour's ink (only its ink: Lab is shown without the output
    intent).
  - **Gray:** it now also skips a compensation too small for lcms2 to
    apply.
  - **Not compensated:** a CMYK profile stet cannot read itself (one with
    an XYZ PCS), which still goes through moxcms.
  - **`--bpc off`** keeps the previous output.
- **ICC v4 profiles built on `lutAToBType`/`lutBToAType` tables now convert
  into a PDF/X output intent as lcms2 does, with black-point
  compensation.** This covers such a profile as the source, such as the
  Ghent suite's estprofile.icc, and as the output intent. stet used to
  hand these tables to moxcms, and three things went wrong:
  - **Accuracy:** moxcms was up to 19 ink levels from lcms2 without
    compensation and 31 with it.
  - **Compensation:** none was applied.
  - **Black point:** a v4 press profile's relative colorimetric black
    point fell back to 400% ink.

  stet now evaluates the tables itself, within 0.12 of 255 ink levels of
  lcms2 on estprofile, including that black point. The black point is
  also what CMYK display through such a profile compensates from.

  moxcms 0.8.1 misreads a set of curves in these tables that holds an
  identity (empty) curve before another: every curve after it comes back
  as identity. stet reads them from the profile's bytes. Only GWG 20.5's
  image moves in the test corpus, by up to 5 levels, toward Ghostscript.
- **CMYK shown through an ICC v4 or 8-bit (`lut8Type`) profile now matches
  lcms2.** This covers such a profile as `--cmyk-profile`, as a PDF/X
  output intent, or as ICCBased CMYK. stet used to bake its display
  tables from moxcms, which was:
  - up to 3.5 levels from lcms2 (0.9 on average) through the Ghent
    suite's v4 estprofile.icc;
  - up to 14.7 levels (2.0 on average, 41% of colours more than 2 off)
    through an 8-bit profile built from FOGRA39;
  - wrong altogether on some v4 tables, 150 levels off on average on one
    of stet's test profiles;
  - unable to build a transform from a v4 table whose grid differs per
    input, so the profile's CMYK fell back to the uncalibrated PostScript
    formula.

  stet now bakes these tables through the evaluator its proofing chain
  already uses, within half a level of lcms2: the same as `lut16Type`
  profiles, which are unchanged. Nothing in the test corpus moves.
- **CMYK shown through a profile with an XYZ PCS now matches lcms2.**
  Such profiles include Ghostscript's own `ps_cmyk.icc` and
  `gray_to_k.icc`. stet read only Lab-PCS tables itself and left these to
  moxcms, which was up to 17 levels from lcms2 through `ps_cmyk.icc` and
  4.4 through the ICCBased CMYK in the test corpus's `5403.pdf`. They are
  now within half a level, black-point compensation included:
  - a black point that needs the profile's `B2A0` now uses it;
  - a three-input table's matrix is now applied, as lcms2 applies it.

  `5403.pdf` moves by up to 3 levels, toward Ghostscript.
- **Profiles with an XYZ PCS now convert into a PDF/X output intent as
  lcms2 does, and serve as one.** This covers CMYK, RGB (camera and
  scanner profiles are usually XYZ-based) and Gray sources, and Lab. They
  used to go through moxcms, with no black-point compensation.
- **Matrix RGB colours (sRGB, Adobe RGB and the like) in a PDF/X document
  convert into the output intent as lcms2 does.** stet took their XYZ to
  Lab with a D50 white 0.0003 off lcms2's in Z, which tinted every colour
  by a few hundredths of a b\*. In the test corpus, two pages of the PDFX
  output test and one GWG transparency page move by up to 4 levels, on
  0.1% of pixels at most.
- **An RGB profile with only some of its A2B tables, and no colorant
  matrix, is no longer compensated under an intent it has no table for.**
  This is common in camera profiles, which carry `A2B0` alone. lcms2
  treats such an intent as unsupported and its black as zero; stet took
  `A2B0`'s darkest colour instead.
- **RGB composited in CMYK, and RGB colour in a DeviceCMYK page group,
  convert to CMYK as lcms2 does.** Both take the colour stet displays back
  to the CMYK profile: the renderer's CMYK buffer, which CMYK blend modes,
  non-isolated CMYK groups and overprint simulation read, for a paint with
  no CMYK of its own; and a PDF page whose transparency group is
  DeviceCMYK, where an `rg` colour goes to CMYK and back. moxcms did it,
  with no black-point compensation, so with `--bpc` on (the default)
  black landed on 400% ink rather than the profile's black, and it was up
  to 150 ink levels wrong through ICC v4 and XYZ-PCS profiles. It now
  inverts stet's display into the profile's `B2A1`, compensated as `--bpc`
  says, within 0.1 ink levels of lcms2, and the page group shows that ink
  as DeviceCMYK is shown. In the test corpus, three PDFs with a DeviceCMYK
  page group move by up to 14 levels, their flat colours now Ghostscript's.
- **ICCBased RGB colours and images whose profile has A2B tables honour
  the rendering intent and black-point compensation, and display as lcms2
  does.** Scanner, camera and RGB printer profiles carry a table per
  intent. stet used the perceptual table whatever the document asked
  for, though PDF's default is relative colorimetric, and compensated
  nothing. It went through moxcms, which also misreads some ICC v4
  tables: up to 92 levels off. These profiles now go through stet's own
  evaluators, within a quarter of a level of lcms2, and each image pixel
  is exactly the colour of its value. Matrix-shaper profiles (sRGB,
  Adobe RGB, Display P3) are unchanged. In the test corpus, one scanner
  image in `2142.pdf` moves by a level.
- **16- and 12-bit image samples are rounded to 8 bits, not truncated.**
  stet carries 8 bits per sample and cut deeper ones to their high bits,
  so every 16-bit image, in PDF and PostScript, and every 12-bit
  PostScript image came out up to a level dark before conversion, up to 3
  after a CMYK profile. They now take the nearest 8-bit value, within a
  level of Ghostscript, which converts them at full precision. 16-bit PDF
  soft masks are rounded too. Indexed images keep their indices. In the
  test corpus, `issue6289.pdf` and three pages of the two PDFX output
  tests move, by up to 2 levels.
- **Colour-key masks mask the samples the file names.** A PDF image's
  `/Mask` array and PostScript ImageType 4's `MaskColor` give ranges of
  samples as encoded: at the image's own bit depth, before `/Decode`.
  stet tested them on the samples after expansion to 8 bits and
  `/Decode`, and:
  - masked the wrong pixels, or none, on a 1-, 2- or 4-bit image or one
    with a `/Decode`: a 4-bit key of 15 missed samples of 15, which stet
    held as 255;
  - kept the low byte of each value of a 16-bit PDF key, so
    `[32768 33023]` became `[0 255]` and masked every pixel;
  - scaled a PostScript key on an Indexed image as if its indices were
    colours;
  - wrapped a value past the depth: a key of 300 masked 44.

  Keys are now tested on the encoded samples. A PDF key also holds on a
  multi-input DeviceN image, under a transfer function, and on a gray
  image painted as K under a CMYK output intent, each of which changed
  the samples it was tested on. In the test corpus, page 4 of
  `image-qa.pdf` moves: its DeviceN images now cut out what Ghostscript
  does.
- **An image with a stencil `/Mask` painted its masked pixels under a
  transfer function.** The function was applied to the masked pixels
  too, so an inverting `/TR` painted them white.
- **Inline images are painted as image XObjects are.** They went through
  a second, thinner pipeline. It ignored `/Decode`, so an inverted
  inline image (`/D [1 0]`) painted inverted, and it also ignored
  `/Interpolate` and transfer functions. It approximated multi-input
  DeviceN through a sampled table, and painted all four inks for a
  K-only Indexed CMYK image under overprint. Both forms now share one
  pipeline. No inline image in the test corpus uses any of these, and
  nothing in it moves.
- **Multi-input DeviceN images honour `/Decode` and depths other than 8
  bits.** They were evaluated from the raw stream, read as 8-bit
  samples, before expansion and `/Decode`.
- **PostScript transfer functions are rendered.** `settransfer` and
  `setcolortransfer` were recorded for PDF output and otherwise ignored, so
  fills, images and shadings painted as if no function were set.
  `pmaster.ps` and `birthday.ps`, which set a tone curve, came out up to
  30 levels from Ghostscript; the pixels more than 8 levels from it fall
  from 5% to 1% and from 28% to 3.5%.
- **PDF transfer functions apply to images in every colour space, and to
  shadings.** The reader applied `/TR` to the samples of images with three
  or more components — right for DeviceRGB, wrong for ICCBased RGB and for
  CMYK, whose cyan, magenta and yellow took the red, green and blue
  functions — and to no Gray, Separation, Indexed or two-component image,
  nor to any shading. The renderer now applies the function to the final
  RGB of every paint, after colour management, as Ghostscript does. An
  image XObject drawn twice no longer keeps the function in force the
  first time.
- **Transfer functions apply only to fully opaque paints** (ISO 32000-1
  §11.7.5.2): not to a paint with alpha below 1, a blend mode other than
  Normal, or a soft mask, nor inside a transparency group drawn so, nor
  inside a soft mask's own mask. stet applied them to every paint, as
  poppler does; Ghostscript follows the spec except for the group rule.
- **PDF output no longer applies a document's transfer function twice.**
  The reader baked `/TR` into fill colours and also passed it on, so
  `--device pdf` from a PDF wrote both. Output now carries the function
  once, as `/TR2`, for images and shadings as well as fills and strokes,
  and resets it to `/Identity` when the function returns to identity —
  before, everything painted after it stayed under it.
- **Cached Type 3 glyphs take the transfer function in force where they
  are shown**, as they take its colour, rather than the one in force when
  the glyph was first built.
- **An image inside a PDF layer could be drawn as another image on the
  page.** The renderer's per-page image caches were indexed by position in
  the page's top-level list, and an image inside an optional-content group
  looked itself up by its position within the group, so it took whichever
  top-level image shared that position (CLI, viewer and WASM). The caches
  now nest like the layers. Images inside layers are also converted once
  per page rather than once per band: a 3000×3000 CMYK image in a layer at
  300 dpi went from 2.3 s and 1.5 GB to 1.3 s and 240 MB, the same as
  outside one. Images in layers that are hidden are no longer converted.
- **Small PostScript pages render as larger ones do.** The CLI's PNG
  output drew a page small enough to need no banding (Letter below about
  80 dpi, or a small EPS) onto what the previous page left behind, unlike
  every other page and unlike the library. Over a blank page, blend modes
  blended with white paper rather than a transparent page (ISO 32000-1
  §11.4.7: red under `/Difference` came out cyan); a page sent with
  `copypage` showed under the next one, which LanguageLevel 3 erases; and
  `flushpage` painted the page twice, doubling translucent paint. These
  pages now render banded, from a clear page. Anti-aliased edges on them
  can shift by a level or two, as on larger pages.
- **An EPS that calls `showpage` renders as one page in the library.**
  `Interpreter::render` and `render_to_display_list` add a `showpage` when
  an EPS leaves one out, and decided by asking the device whether it had
  received a page; the device renders in the background, so it often had
  not, and the EPS came back with a second, blank page — every time, once
  the page was large enough to band (a 600 pt EPS at 300 dpi). They now
  ask whether the EPS's `showpage` ran.
- **`copypage` follows LanguageLevel 3**: it passes `EndPage` reason code
  0, as `showpage` does, counts as a `showpage` execution, and calls
  `BeginPage` afterwards. It was passing the LanguageLevel 2 code, 1, and
  skipping `BeginPage`.
- **A page `EndPage` declines carries over.** When a job's `EndPage`
  returns false, the page is neither sent nor erased (PLRM 6.2.6), so the
  next page is drawn on top of it — how n-up imposition gathers pages. It
  was erased. `PageCount` now counts pages produced, as in Ghostscript, and
  numbers the output files; the count `BeginPage` and `EndPage` receive
  still counts every `showpage`.
- **`EndPage` runs with reason code 2 when the page device is
  deactivated**: at the end of a job and when `setpagedevice` replaces it.
  An `EndPage` that answers true there sends the page no `showpage` ended,
  such as the last, partly filled sheet of an n-up job. `setpagedevice`
  also erases marks made before it, as the PLRM and Ghostscript do; they
  used to carry onto the next page.
- **`--device pdf` no longer leaves an integer on the operand stack at
  every page.** Its `EndPage` consumed the reason code but not the count.
- **Erasing the page paints gray 1 through the transfer function**, as the
  PLRM defines `erasepage` and Ghostscript does: under an inverting
  function the page is erased to black. That covers `erasepage` and the
  erase `showpage` and `copypage` perform, so a job that sets an inverting
  function once (film negatives) gets black paper from page 2 on, as in
  Ghostscript; page 1 was erased before the function was set.
  `setpagedevice` reinitializes the transfer function before it erases, so
  its erase stays white. Pages whose transfer function leaves white white
  are unchanged.
- **The library renders each PostScript page once.** `Interpreter::render`
  and `render_to_display_list` interpreted onto a `SkiaDevice` that
  rasterised every page into a sink that threw the pixels away, only to
  learn the page's size, and then `render` rasterised the page again. The
  device installed while interpreting now records the size and nothing
  else: `render` takes about 40% less time per page at 300 dpi
  (0.25 s → 0.14 s on `tiger.ps`, `escher.ps`, `grade.ps`, `colorcir.ps`),
  with the same pixels. The WASM build did the same and is fixed the same
  way.
- **`Interpreter::render_to_pdf` returns the PDF and touches nothing
  else.** It finished the job as the command line does, writing the
  document to `output.pdf` in the working directory — overwriting any file
  of that name — and printing `PDF written: output.pdf` to stderr, then
  built the document a second time for the bytes it returned, whose
  `/Title` was "output" after that file. It now builds the document once,
  in memory, with no `/Title` unless a `/DOCINFO` pdfmark sets one.
- **An `Interpreter` used for PDF output no longer shows `pdfmark` to
  later screen renders, or fails after ~21 700 PDF renders.** Each
  `render_to_pdf` call registered `pdfmark` and the distiller-parameter
  operators afresh and left them in `systemdict`. A later `render` saw
  `systemdict /pdfmark known` as true, so a prologue that asks took its
  Distiller branch on screen too — FrameMaker's, for one, then paints its
  colours as RGB instead of CMYK. And the operator table grew by three per
  call until its 16-bit operator numbers wrapped, after 21 723 calls, and
  `pdfmark` ran another operator. They are now registered once and are in
  `systemdict` for PDF jobs only.
- **`setpagedevice` no longer keeps every page device for the life of the
  process.** It copied each page device dictionary into global VM, which
  `restore` does not reclaim, so each call left about 8 KB behind — from
  the command line too, and in every `render` call of an `Interpreter`,
  whose own device setup also ran outside the job's `save`. Page devices
  now live in local VM and go with the `restore` that ends their job, and
  the library sets up its device inside the job.
- **`PageCount` counts the pages a `restore` reaches back past.** After
  `save … setpagedevice … showpage restore`, `currentpagedevice` reported
  the count from before the page, since the count lived in the page device
  dictionary the `restore` reinstated. It is now the device's count, as in
  Ghostscript.
- **A file is closed when reading or executing it reaches its end**, as
  PLRM 3e `file` says and Ghostscript does. Only `closefile` closed one, so
  a file kept what it held for the life of the process: every job the
  library ran, which it copies into memory (an 864 KB job rendered 50 times
  kept 43 MB), every file `run` reads in whole, every font file loaded from
  disk, and the descriptor of every file read to the end. `read`,
  `readstring`, `readhexstring`, `readline`, `token` and executing a file
  now close it at end of file, and `status` then answers false — so
  `setfileposition` on a file read to its end is an `ioerror`, as in
  Ghostscript. A filter that reads its source to the end leaves the source
  open, as Ghostscript does, except ReusableStreamDecode, which reads it
  eagerly and closes it. `readstring` on a closed file answers `() false`
  rather than `ioerror`, like `read`.
- **`restore` closes the files made since its `save`**, as PLRM 3e `file`
  says, and reclaims them, so the file table no longer grows with every
  file a job opens — three for each library render call, and every file and
  filter a command-line job opened. A file not read to its end, such as a
  real file's descriptor or a filter's buffers, was kept until the process
  exited. Writes are flushed, as `closefile` would.
- **File objects are in local or global VM**, like other composites, by
  `currentglobal` when they are made. `gcheck` answered true for every file,
  while `def`, `put` and the other stores refused every file as local; now
  a global file can be stored in global VM and a local one cannot (PLRM
  3.7.2), and a `restore` that a local file made since its `save` would
  outlive on a stack is an `invalidrestore`. A filter over a local source is
  local even under `true setglobal`, and the standard files are global, as
  in Ghostscript. The job's own file is local (Ghostscript's is global), so
  `currentfile gcheck` answers false.
- **PDF output is reproducible.** The same job gives the same PDF, apart
  from its `/CreationDate`: a page's `/Font` resources were listed in an
  order that changed from run to run, and are now in their own order (`F0`,
  `F1`, …).
- **PDF output joins a line's strings into `TJ` runs in every size of a
  font and on every page.** Only a font's first instance joined — the same
  face at a second size placed each string with its own `Tm` and `Tj` — and
  only for the characters the font's first page used. Across 160 corpus
  files, PS → PDF now writes 94% fewer `Tm` operators (241,429 → 15,708),
  which keeps a line's text together for whatever extracts it and shrinks
  the content streams. The kerns between a run's strings now come from the
  same code as the font's `/Widths` (or `/W`), which a viewer advances by;
  they were computed from a copy that had drifted from it for re-encoded
  Type 1 instances, Type 42 codes without a glyph, and CIDFontType 2 fonts
  rebuilt from `GlyphDirectory`, where a kern could move the text after it.
- **A transparency group without a `/BBox` is bounded by the page.**
  `begintransparencygroup` with no `/BBox`, and no clip set, took the page
  size in points as its device-space bounds, so above 72 dpi the group drew
  only in the device's top-left corner — at 300 dpi, the first 24% of the
  page across and down — in every output. It now takes the page as
  `clippath` does.
- **PostScript → PDF writes the text inside transparency groups, soft
  masks, layers and pattern tiles.** Only a page's top-level text had its
  fonts tracked. Text inside a group, soft mask or layer in a font used
  nowhere else vanished from the PDF; characters used only there were
  missing from the font's `/Widths`, so viewers drew them on top of one
  another; and a page whose only text was in a group drew it twice — as
  glyph outlines and as text in a font its resources did not name. A
  pattern tile's fonts were tracked after the fonts were embedded, so a
  font used only in a tile was named but never written: pdftops output
  that fills glyphs with a pattern of text came out with the glyphs empty.
- **PostScript → PDF keeps every page of a job that calls `setpagedevice`
  more than once.** Each call replaced the PDF device, and with it every
  page so far, so only the pages after the last call reached the PDF.
  Ghostscript's `ps2write` calls `setpagedevice` before every page, and
  documents whose page sizes change call it between them: in a 120-file
  corpus sample, 6 PDFs were short — 4 of 12 `ps2write` files, one
  `pdftops` document 3 pages of 264. `Interpreter::render_to_pdf` lost
  them the same way. An EPS also lost the TrimBox of its bounding box if
  its program called `setpagedevice`.
- **PDF output writes each page's exact size.** The MediaBox was the page
  rounded to the device's pixels, so at the command line's 300 dpi an A4
  `[595 842]` page came out 594.96 × 841.92, and an EPS 556.56 square
  instead of its 556.49 `%%HiResBoundingBox`; only page sizes that are
  whole pixels, such as letter, were exact. PDF → PDF rounded each page to
  whole points instead — 595.276 × 841.89 became 595 × 842 — and moved its
  content by the difference. Content placement from PostScript is
  unchanged.
- **`restore` reverts `currentgstate`, and no longer leaves a `gstate`
  naming what it reclaimed.** `currentgstate` into a `gstate` made before a
  `save` kept the state from inside the save after the `restore`, with the
  fonts, colour spaces and page device the restore had reclaimed;
  reinstating it could panic the interpreter (`g setgstate
  currentpagedevice` after a `setpagedevice` inside the save). PLRM 3.7.3:
  `restore` undoes changes to such an object, as Ghostscript does.
- **`gstate` objects work with `copy`, `eq`, `==` and `pstack`.**
  `gstate1 gstate2 copy` raised `typecheck`; it now copies the state, which
  `restore` reverts like a `currentgstate`. A `gstate` was not `eq` to
  itself, `==` raised `undefined`, and `pstack` printed `--nostringval--`;
  they print `-gstate-`, as in Ghostscript.
- **The page device comes back with the graphics state, and `nulldevice`
  no longer ends the job's output.** PLRM 3e §6.1 makes the device part of
  the graphics state; stet restored only the page device dictionary.
  - `grestore`, `grestoreall`, `restore` and `setgstate` now reactivate the
    page device of the state they reinstate, with its page size: after
    `gsave … setpagedevice … grestore` the next page came out at the inner
    device's size, its marks off the page. Switching between two page
    devices runs the outgoing `EndPage` (reason 2) and the incoming
    `BeginPage` and erases the page; switching to or from the null device
    runs neither and leaves the page alone (PLRM Examples 6.1, 6.2). The
    calls match Ghostscript's, which differs in one case: reinstating
    another page device from under the null device, Ghostscript keeps
    printing at the old page size while reporting the new one; stet takes
    the new one.
  - `nulldevice` replaced the output device for the rest of the job, so
    after `gsave nulldevice … grestore` no page was written — PNG output
    lost every later page, PDF output wrote nothing. Marks made under the
    null device, such as a string `show`n to measure it, now go nowhere
    rather than onto the page.
  - `setpagedevice` back from the null device keeps counting pages, as in
    Ghostscript; it started again from 0.
- **PDF output keeps the function of a mesh or patch shading.** For a
  Type 4–7 shading whose colours come from a `/Function`, the writer wrote
  each vertex's function input as its colour and dropped the function. A
  gray or spot shading came out as a ramp of that input — a flat 0.8 gray
  as black to white, a soft mask that should pass everything as a radial
  ball — and in any other colour space the function's curve between
  vertices was lost, the colours written converted to RGB. The shading now
  names its function again, sampled in its own colour space, so a spot
  shading keeps its tints.
- **PDF output writes what a pattern tile contains.** A tile's resources
  were written from a partial copy of the page's, so a pattern whose cell
  held a transparency group, a soft mask, a layer or another pattern named
  resources it did not have: the group and the nested pattern drew
  nothing, the soft mask's content drew unmasked, an uncoloured nested
  pattern had no colour space, and the layer was missing from the
  document's layers. PDF → PDF lost the whole page of one corpus file,
  and charts and nested patterns in others; PostScript that nests
  patterns, as Ghostscript's `eps2write` does for nested PDF patterns,
  lost the inner one. Each form (group or soft-mask mask) now names its
  resources too, rather than relying on the PDF 1.1 rule that a form
  without them takes the page's, which inside a tile is not where they
  are.
- **A clip restored inside a group no longer unbalances the PDF.** The
  group's form continued the clip scope the page had open, so a clip set
  and restored inside it closed the page's `q` from inside the form;
  viewers reported "Restoring state when no valid states to pop".
- **A pattern painted inside a transparency group or soft mask is placed
  correctly in PDF output.** A pattern's matrix maps to the space of the
  content stream painting it — for a form, the form's — but every pattern
  was given the page's: in PostScript → PDF at 300 dpi a pattern filled
  inside a group came out at about a quarter of its size, and at 72 dpi
  flipped and shifted. A pattern used both on the page and inside a form is
  now written once for each, since viewers disagree on one object shared
  between the two (Ghostscript keeps its first placement, poppler places
  it per stream).
- **A soft mask inside a pattern tile renders wherever the tile lands.**
  A tile's contents are moved into device space by their transform, their
  paths left in pattern space, and the soft mask's raster was bounded by
  the raw paths — built where the cell sits in pattern space, not where it
  is drawn — so it masked everything out. A tile whose device origin was
  at x = 0 rendered nothing; elsewhere it happened to take another route
  and rendered. PostScript and PDF alike.
- **An uncoloured pattern's tile sets no colour in PDF output.** A
  PaintType 2 pattern takes its colour from where it is used, and its
  content may not set one (ISO 32000-1 § 8.7.3.3), but stet wrote each
  mark's captured colour into the tile — usually black. Ghostscript
  ignores it; poppler obeys it, so the pattern painted black, or in
  whatever colour the PostScript last set, rather than the colour it was
  filled with.
- **PostScript → PDF no longer crashes on fonts a `restore` reclaimed**
  (`--device pdf` and `Interpreter::render_to_pdf`). PDF output builds the
  document at the end of the job and read each font out of the
  interpreter's memory then, but a font defined inside a `save … restore`
  is gone by that point: much of Ghostscript's `eps2write` and `ps2write`
  output defines its fonts inside each page's `save`, and an EPS figure
  placed on a page brings its fonts inside its own. The job panicked, about
  2% of a PostScript corpus sample, in 0.8.x releases. A glyph a page added
  to a font inside its `save` (PLRM 3e §5.9.2) was silently missing from the
  PDF. The interpreter now copies each font as text is shown with it,
  before a `restore` can change it, and PDF output embeds the copies.
- **An EPS that calls `showpage` renders as one page** on the command line
  and in the library's PDF output. Both added a `showpage` of their own
  regardless, writing a blank second page (the `ps_samples` files
  `golfer.ps`, `printerarea.ps`, `testprinter.ps` and `tiger.ps` did).
- **Relative colorimetric CMYK rendered lighter than Ghostscript and
  Acrobat** with black-point compensation on, the default. Compensation
  maps the profile's black to sRGB black, and stet took that black to be
  400% ink. lcms2 — inside Ghostscript — takes an output profile's
  *ink-limited* black for relative colorimetric: Lab L\*=0 through the
  profile's perceptual `B2A0` table and back through `A2B1`, the darkest
  colour the press is allowed to make. That is lighter than 400% ink, so
  stet compensated too little: K=100 through Ghostscript's
  `default_cmyk.icc` — the CLI's system profile where Ghostscript is
  installed — came out RGB(44, 41, 42) where Acrobat and Ghostscript give
  (35, 31, 32), which stet now matches. On a 17⁴ grid of CMYK values stet
  is now 0.25–0.32 levels from lcms2 on average through ISO Coated v2 300%,
  FOGRA39, SWOP v2 and Japan Color 2001 (was 0.7–5.9, up to 24), and
  K=100 matches Ghostscript exactly through each. **Most CMYK content
  through a press profile renders a little darker**, in PostScript and
  PDF, including PDF/X documents through their output intent; profiles
  of input class, such as the library's embedded default, and profiles
  whose `B2A0` reaches 400% ink are unchanged. lcms2's other black-point
  rules come with it: an ICC v4 profile's perceptual and saturation
  intents compensate from the fixed v4 perceptual black, and an output
  profile with no perceptual table is not compensated under relative
  colorimetric.
- **`--bpc` did not reach PostScript images.** The PNG device converts
  DeviceCMYK images and overprinted colours as it renders, through a
  colour cache it builds for itself with the default options, so
  `--bpc off` changed fills and left images beside them compensated.
- **Inline images ignored the rendering intent**, always using relative
  colorimetric; they now take the current intent, or their own `/Intent`.
- **Images with an explicit `/Mask` skipped their ICC profile.** An
  ICCBased image with a stencil `/Mask` showed its raw samples (RGB) or
  went through the default CMYK profile instead of its own (CMYK); both
  now convert through their profile, with the image's intent.
- **CMYK profiles with ICC v4 `mAB` or 8-bit `lut8Type` tables** were
  converted through their perceptual table even for relative
  colorimetric, the default intent. They now use the colorimetric table,
  like every other profile, so their colours change.
- **Black-point compensation for CMYK is applied before the sRGB gamut
  clip**, as lcms2 does, rather than after. Colours outside sRGB, such as
  saturated cyans, move by up to 2 levels.
- **`PageBoxes` documented the wrong defaults.** It said an absent
  BleedBox, TrimBox or ArtBox falls back to the MediaBox; the PDF
  specification makes it the crop box. The values `page_boxes` returns
  are unchanged.
- **The viewer ignored `--bpc off` and `--no-icc` for images.** It
  converts DeviceCMYK and ICCBased images, and overprinted colours, as it
  renders, through a cache built with the default black-point
  compensation, so those images stayed compensated beside fills that were
  not — up to ~20 levels darker for K=100 through Ghostscript's default
  CMYK profile.
- **`Interpreter::render` ignored a reconfigured `context().icc_cache` for
  images.** It converted DeviceCMYK images and overprint through the
  embedded CMYK profile with the default black-point compensation, so a
  caller who set their own profile or compensation got images unlike the
  fills beside them. It now converts them as the context does. The default
  configuration renders the same as before.
- **A PostScript program ending in `quit` failed in the `stet` library.**
  `Interpreter::render`, `render_to_display_list`, `render_to_pdf` and
  `exec` returned "PostScript error: stop" and discarded the job's pages,
  because `quit` stops the job the way an error does. They now treat it as
  the clean end of the job, as the CLI always has; a real error is still
  an error.

## [0.8.3] — 2026-10-01

### Added

- **Transparent page backgrounds: `--transparent` for `--device png`,
  and `PageBackground` in the library.** Pages normally render onto white
  paper; with the option, every pixel no mark covers is left at alpha 0 and
  the output is straight-alpha RGBA, so artwork (EPS, AI, PDF) can be
  placed over other content with its unpainted areas clear. PostScript and
  PDF input both honour it, on every page. In the library,
  `InterpreterBuilder::page_background(PageBackground::Transparent)` makes
  `Interpreter::render` return clear pages, and `stet-render` adds
  `render_to_rgba_with_background` and `SkiaDevice::set_page_background`,
  and `stet-pdf-reader` adds `PdfDocument::render_page_to_rgba_with_background`
  (with `PageBackground` re-exported); `render_to_rgba`,
  `render_to_rgba_with_layers` and `render_page_to_rgba` keep their
  signatures and white paper. Contributed by @jungseohaan (#4).
- **`stet-fonts` writes CFF and converts Type 1 charstrings to Type 2.**
  `cff_writer` serialises a CID-keyed CFF font (and `read_cid_font` /
  `CidFont::subset` read and subset one); `type1_to_type2` converts a
  Type 1 charstring to Type 2, keeping stem hints, hint replacement (as
  `hintmask`) and flex; `cid_type0` reads the glyph data of a CIDFontType 0
  font with Type 1 charstrings. They are what PDF output of those fonts is
  built on.
- **`setoverprintmode` and `currentoverprintmode`,** the PostScript
  spelling of PDF's `/OPM`. They are Adobe extensions outside the PLRM,
  which Ghostscript also provides. With `true setoverprintmode` and
  overprint on, a DeviceCMYK paint leaves the plates whose component is 0
  untouched, so `0 1 0 0 setcmykcolor` over cyan gives blue rather than
  magenta, and `0 0 0 0 setcmykcolor` paints nothing, as in Ghostscript.
  pdftops output tests for the operator before calling it, so until now
  every `/OPM 1` in a PDF converted to PostScript was silently treated as
  mode 0. Converting PostScript to PDF now carries the mode into `/OPM`.
  As with `setoverprint`, images do not overprint yet.

### Changed

- **`stet_core::graphics_state::GraphicsState` has a new field,
  `overprint_mode`,** which `setoverprintmode` sets (see Added). Code that
  builds a `GraphicsState` with a struct literal no longer compiles; use
  `GraphicsState::new()` and set the fields you need. Reading the struct is
  unaffected. It is the interpreter's graphics state, public only because
  its module is, and will be marked `#[non_exhaustive]` in a later release
  like `PdfGraphicsState`.
- **The embedded URW++ base 35 fonts are distributed under the SIL Open
  Font License 1.1** instead of the GNU AGPL v3 with a font exception. In
  2017 URW++ licensed the Version 2.0 fonts under a choice of AGPL, LPPL
  1.3c or OFL 1.1; stet takes the OFL option. The fonts are unchanged. A
  program that links `stet`, `stet-pdf-reader` or `stet-wasm` no longer
  carries AGPL-licensed data: the OFL allows bundling the fonts with any
  software, commercial included, as long as they are not sold on their own
  and their licence goes with them. `LICENSE-URW-FONTS` in each of those
  crates, and `THIRD-PARTY-NOTICES.txt` in the release archives, carry the
  OFL text and the basis for it.

### Fixed

- **A bare `stet` now opens the viewer when a page is shown.** With no
  input file, stet starts the PostScript REPL as before, and the first
  `showpage` opens the viewer on the page drawn. `--help` and both READMEs
  described this behaviour, but a bare `stet` selected the `png` device,
  so `showpage` in the REPL wrote nothing and opened no window. A session
  that never shows a page still opens no window. Builds without the
  viewer are unchanged.
- **`-o` without `--device` now writes a PNG in viewer builds.** The
  `--help` examples `stet -o out.png --pages 1 doc.pdf` and
  `stet -o 'p-%03d.png' doc.pdf` failed with "--output does not apply to
  --device viewer", naming a device the command never asked for. `-o`
  now selects `png` unless a device is given, as headless builds
  already did.
- **The REPL banner shows the real version.** It printed
  `stet Version 0.1.0 (2026-02-25)` whatever the release, and
  `revisionstring` and `revisiondate` in `systemdict` held the same stale
  values, and the integer `revision` was always `1`. They now carry the
  release version and date; `revision` is the version with two digits
  each for minor and patch, so 0.8.2 is `802`.
- **`setoverprint` now works for spot colours in PostScript.** A
  Separation or DeviceN colour painted with overprint on knocked out the
  process colours beneath it, where PDF input with the same content
  overprinted correctly. Now only the colorants the colour space names are
  painted: a spot over cyan keeps the cyan, and `/Separation /Magenta` or
  a DeviceN of `[/Yellow …]` leaves the other process plates alone. This
  covers fills, strokes and text; images and `imagemask` do not overprint
  yet. DeviceCMYK still paints all four plates unless `setoverprintmode`
  selects mode 1 (see Added). Two related bugs went with it: a cached Type 3 glyph kept
  the overprint setting from when it was first drawn, and PostScript
  overprint turned off entirely on pages small enough to render in one
  piece, so the same file could overprint at 300 dpi and not at 72.

- **Text in CIDFontType 0 fonts built with `StartData` is drawn.** These
  CID fonts carry Type 1 charstrings reached through a CID map, and pdftops
  writes every CFF-based CID font this way, Chinese, Japanese and Korean
  text and subset OpenType fonts included. stet read the glyph data only to
  skip it, so `show` raised `invalidfont` and the text vanished: 161 files
  in the test corpus lost some or all of theirs. `show`, `stringwidth`,
  `charpath` and `xshow`/`yshow`/`xyshow` now draw them, in both writing
  modes, with each `FDArray` font's own `FontMatrix`, `lenIV` and
  subroutines. A CID the font has no glyph for shows CID 0, as the CIDFont
  specification requires, instead of an empty advance.

  Converting such PostScript to PDF embeds the fonts, subset to the CIDs
  used, as CFF (`/CIDFontType0C`, the only CIDFont program PDF has for
  them): each Type 1 charstring is converted to Type 2 with its hints,
  hint replacement and flex kept. CFF CID fonts loaded through
  `FontSetInit` are embedded the same way. Both used to fall back to an
  unembedded simple font, which garbled the text.
- **TrueType CID fonts find their glyphs through `CIDMap`.** A Type 2
  CIDFont maps each CID to a TrueType glyph through its `CIDMap` table
  (PLRM Table 5.17), which pdftops writes for every CID-keyed TrueType
  font it converts. stet used the CID itself as the glyph index, correct
  only when the map is the identity, so text in subset fonts came out as
  gibberish (22 files in the test corpus). PDF output did worse: it looked
  CIDs up in the font's TrueType `cmap` table, which these fonts do not
  have, so every glyph became `.notdef`. Both now read `CIDMap` in its
  string and array forms, and in the integer and dictionary forms
  Ghostscript also accepts; a CID the map does not define shows CID 0's
  glyph.
- **Vertical CID text follows the PLRM, and PDF output keeps it
  vertical.** A glyph gets its vertical (writing mode 1) metrics from the
  CIDFont's `Metrics2` or `CDevProc` (PLRM 5.9.2), which stet now
  supports; `CDevProc` may change widths in horizontal text too. A font
  with neither has one set of metrics, and the PLRM ignores the writing
  mode for it: its text runs horizontally, as in Ghostscript. stet instead
  gave every CIDFont default vertical metrics, and read `DW2`, which is a
  PDF key, not a PostScript one; pdftops' conversions of vertical text,
  whose fonts carry no vertical metrics, now render as Ghostscript renders
  them. PDF output wrote every CID font with a horizontal CMap, so
  vertical text ran across the page; it now uses `Identity-V` with `/W2`
  holding the metrics the interpreter used, and a CIDFont shown in both
  directions becomes one PDF font per direction.
- **Loading a CFF FontSet leaves the dictionary stack as it was, and
  defines the FontSet.** A FontSet file begins the `FontSetInit` ProcSet
  and has no `end` after its binary data (Adobe TN 5176, Appendix E), so
  `StartData` must end it, as Ghostscript's does; stet's left the ProcSet
  on the dictionary stack for the rest of the job. `StartData` also
  discarded the FontSet's name: it now defines the fonts as that FontSet
  resource, and `/NimbusRoman-Regular-CFF /FontSet findresource` finds
  stet's own FontSet, whose file named it differently.
- **Text in PDF output keeps its spacing.** Strings on one line are
  joined into a `TJ` run spaced by the glyph widths, which were looked up
  byte by byte instead of by 2-byte CID: when the page also used the CIDs
  matching those bytes (CID `0x0105` read as CIDs 1 and 5), the next
  string landed in the wrong place. `ashow` and `widthshow` spacing on CID
  text was dropped altogether. And in any font, each kern in a run was
  rounded to a thousandth of an em, so a line of separately placed glyphs,
  as pdftops writes, drifted by a fraction of a point by its end. All
  three now match the interpreter.
- **`definefont` no longer replaces the font a copy was made from.** It
  filed each font in `FontDirectory` under its `/FontName` rather than
  under the key it was defined with, which the PLRM requires. A re-encoded
  copy keeps its original's `FontName`, so defining one — pdftops does it
  for every font a page uses, `/F1_0` from `/Helvetica` — silently
  replaced the original, and a later `/Helvetica findfont` returned the
  copy with its encoding.
- **PDF output keeps each encoding of a font.** Two instances of one font
  with different encodings — pdftops writes ZapfDingbats re-encoded beside
  the standard one — shared one PDF font resource, whose encoding was
  merged code by code, first come first served, so the second instance
  drew the first one's glyphs. Each such instance now gets its own
  resource; instances whose encodings agree, like dvips's re-encoded
  copies, still share one, and the font program keeps every instance's
  glyphs.
- **Subset CFF CID fonts draw the right glyphs.** A CID-keyed CFF font
  loaded through `FontSetInit` had its glyphs looked up as if each CID
  were the glyph's index in the font, which holds only for a complete
  font; in a subset one, as producers embed them, text drew the wrong
  glyphs or none.
- **Type 1 glyphs that draw without an explicit `rmoveto` no longer
  sprout lines from the page corner.** The Type 1 format lets a glyph
  start drawing at the point `hsbw` sets, and `closepath`, unlike
  PostScript's, leaves the current point in place, so a following line
  needs no `rmoveto` either. stet began such a path with a line and no
  move, which the renderer drew from the device origin. This affects Type
  1 fonts in PostScript and in PDF alike; pdftops' conversions of CFF
  fonts rely on it.

- **Separation and DeviceN colorant names given as strings are now
  recognised.** The PLRM lets a colorant be a name or a string, and
  pdftops writes every one as a string (`(Black)`, `(PANTONE 273 C)`,
  `(All)`), but stet read any string as an empty name. Under overprint,
  process colorants were then taken for spots, so `(Black)` or `(Magenta)`
  knocked out the other plates, and a DeviceN backdrop of `(Black)` plus a
  spot lost its black. The GWG 3.0 gray-overprint test page converted with
  pdftops now matches Ghostscript. PDF output carries the real spot names
  rather than empty ones. A colorant that is neither a name nor a string is
  now a `typecheck`, as in Ghostscript, instead of being accepted silently.

- **`initgraphics` and `showpage` no longer reset the whole graphics
  state.** The PLRM has `initgraphics` reset the transformation matrix,
  path, clip, colour and line settings only, and leave everything else
  alone: stroke adjustment, the font, and all the device-dependent
  parameters (overprint, flatness, smoothness, transfer, halftone, black
  generation and undercolor removal). stet reset all of them, and since
  `showpage` performs an `initgraphics`, a program that set overprint or a
  transfer function once lost it from the second page on. Ghostscript
  keeps them. Two smaller fixes go with it: `setpagedevice` now keeps the
  current font, as the PLRM requires, and a clip set after `initgraphics`
  inside a `gsave` is now undone by `grestore`, which could previously
  leave the inner clip in force.

- **`stet-cli`'s crates.io page no longer shows a failing docs.rs badge.**
  docs.rs documents libraries only, and `stet-cli` is a binary, so its
  build has failed for every release. The badge is gone and the
  crate's Documentation link now leads to the command-line usage.

## [0.8.2] — 2026-09-24

### Added

- **`DisplayElement::TextRun`, a display-list element for text
  extraction,** with `TextRunParams`, `ShownGlyph` and `UnicodeSource` in
  `stet_graphics::device` (re-exported by the `stet` facade). A run is a
  stretch of shown text in one font along one baseline, however many show
  operations displayed it, in Unicode, with each glyph's device-space
  origin and advance, its character code, and where its text came from;
  `glyph_to_device`, `ascent` and `descent` give each glyph's box, rotated
  or skewed like the text, `start` and `end` span the run, `vertical` marks
  vertical writing, and `word_breaks` marks where words were set apart by
  distance rather than by a space character, as TeX sets them. The rule
  that cuts runs and finds word gaps is `TextRunParams::step_to`, in the
  new `stet_graphics::text` module, which both producers share. It paints
  nothing, and every renderer and the PDF writer skip it. Both producers
  take a `TextExtraction` level, `Off` by default —
  `InterpreterBuilder::text_extraction` (or `Context::text_extraction`) for
  PostScript and `PdfDocument::set_text_extraction` for PDF. With it off,
  display lists are unchanged; `Glyphs` records runs with every glyph, and
  `Runs` the same runs with `glyphs` left empty, in about half the memory,
  for callers that want a page's text and lines but not each glyph's
  place. Both record runs (below). Renderers that match on
  `DisplayElement` already have the wildcard arm the enum's
  `#[non_exhaustive]` requires.
- **Text extraction from PDF.** With `PdfDocument::set_text_extraction`,
  the text-showing operators (`Tj`, `TJ`, `'`, `"`) record `TextRun`s
  beside the glyphs they draw — in forms, annotation appearances, layers and
  transparency groups, nested like the content, so a viewer extracts only
  visible layers' text with the `LayerSet` it renders with. Text inside an
  `/ActualText` marked-content span is the span's text — the author's
  statement of what ligatures, symbols or drawn characters say, or, when
  empty, that a glyph such as a line-end hyphen says nothing: the span's
  first glyph carries it all and the rest none, the outermost span wins,
  and forms drawn inside the span are covered by it. Outside a span, a
  glyph's text comes from the font's `/ToUnicode` CMap, else its glyph
  name through the Adobe Glyph List, else — for CJK fonts on Adobe's Japan1, CNS1, GB1 and
  Korea1 collections, or with a `Uni…` encoding CMap — its CID or code;
  failing all of those it is left empty. One rule is a heuristic, taken
  from Poppler so TeX documents made with dvips extract: a glyph name
  outside the AGL that spells a number (`a80`, `g65`) is read as that
  character code in Latin-1. Invisible text
  (render modes 3 and 7, as OCR layers use) is recorded and flagged. Text
  that is not the document's is not recorded: text drawn inside a Type 3
  glyph procedure (the glyph is the text), in a tiling pattern cell, or in
  a soft-mask group.
- **Text extraction from PostScript.** With
  `InterpreterBuilder::text_extraction`, every show operator — `show`,
  `ashow`, `widthshow`, `awidthshow`, `kshow`, `xshow`, `yshow`, `xyshow`
  and `glyphshow` — records `TextRun`s for Type 1, CFF, Type 42
  and Type 3 fonts, and for composite fonts: CID-keyed (CFF and
  TrueType, horizontal and vertical) and FMapType, a new run starting
  wherever the descendant font changes. Text comes from each glyph's name
  through the Adobe Glyph List (with the same dvips numeric-name rule as
  PDF); for a CIDFont, from the character code when the CMap is a `Uni…`
  one, else from the CID through Adobe's Japan1, CNS1, GB1 or Korea1
  table. PostScript has no ToUnicode, so a font whose glyph names mean
  nothing gives empty text. Glyph space is the font's own, with ascent and
  descent from its `FontBBox` (a TrueType font's `hhea` table; for a
  Type 3 font with an empty `FontBBox`, as dvips writes, its glyphs'
  `setcachedevice` boxes). Text drawn inside a
  Type 3 `BuildChar` / `BuildGlyph` or a pattern cell is not recorded; a
  `show` inside a `kshow` procedure carries on the kshow's run, and one
  inside a `cshow` procedure records the whole character
  code `cshow` selected (its procedure sees only the last byte). Forms
  record once and are placed wherever `execform` draws them. A
  `glyphshow` glyph, shown by name, records code 0.
- **`stet text <file>`**, a CLI subcommand that prints the text a PDF,
  PostScript or EPS file shows, a line at a time in the order the file
  draws it, each page ending with a form feed. TeX's placed words come out
  separated, invisible OCR text is included, and layers hidden by default
  are left out. `--json` prints JSON with each line's position in points
  from the page's top-left corner, and `--word-boxes` adds each word's;
  `-o` / `--output` writes every selected page to one file instead of
  stdout, and `--pages` and `--password` work as for rendering.
- **Assembling extracted text into words and lines**, in
  `stet_graphics::text` and re-exported by the `stet` facade (with
  `LayerSet`). `text_runs` collects a page's `TextRun`s in content order,
  skipping layers a `LayerSet` hides; `text_lines` joins them into lines —
  superscripts and changes of font stay in their line and word — and
  splits the lines into words at shown spaces and at gaps, which is how
  TeX output ("PaperTitle", drawn as two placed words) reads as "Paper
  Title". It gives the same text at both extraction levels, with line
  boxes at both and word boxes when glyphs were recorded. It is
  deliberately simple: content order is kept, and columns, tables and
  reading order are not detected.
- **`PdfDocument::set_render_annotations(bool)`**, to render pages without
  their annotations' appearances — for an application that draws
  annotations itself as editable objects, where the baked-in appearances
  would show twice. On by default; `page_annotations` still reads them.
- **`DisplayList::remove`**, to take an element out of a display list.
- **`Debug` for `DisplayList` and `DisplayElement`** (and the param structs
  that lacked it: `PatternFillParams`, `GroupParams`, `SoftMaskParams`), so
  a display list can be printed or compared as text.
- **Unicode tables for text extraction in `stet-fonts`**, the groundwork for
  extracting text from both PostScript and PDF input:
  - `stet_fonts::to_unicode::ToUnicodeMap` parses a PDF `/ToUnicode` CMap
    without losing text: surrogate pairs decode to one supplementary-plane
    character, multi-character destinations stay whole (`<00660069>` is
    `fi`, not U+FB01), and codes up to four bytes stay distinct. The PDF
    reader's rendering-side parser, which keeps one BMP code point per code
    for glyph selection, is unchanged.
  - `stet_fonts::agl::glyph_name_to_text` resolves a glyph name to text by
    the Adobe Glyph List specification's full algorithm over the complete
    AGL (4,281 names, against the 542 plus letters the renderer's table
    carries) — `a.sc` → `a`, `f_f_i` → `ffi`, `uni00660069` → `fi`,
    `u1D400` → 𝐀, `afii10017` → А — and returns nothing for names that
    carry no text, such as `g123`. `zapf_dingbats_glyph_name_to_text` does
    the same for the ZapfDingbats font (`a20` → ✔). The lists are Adobe's
    files, embedded unmodified with their BSD-3-Clause notice
    (`crates/stet-fonts/LICENSE-ADOBE-AGL`). `glyph_name_to_unicode`, which
    glyph selection uses, is unchanged.
  - `stet_fonts::cid_unicode`, the CID ↔ Unicode tables for Adobe-Japan1,
    CNS1, GB1 and Korea1, moved here from `stet-pdf-reader` so the
    PostScript interpreter can use them too, with a new `cid_to_text` that
    gives the text Adobe assigns each CID — every CID in the collection,
    including supplementary-plane characters and variation sequences.

### Changed

- **`stet_pdf_reader::content::graphics_state::PdfGraphicsState` has two new
  fields, `fill_color_source` and `stroke_color_source`,** which the reader
  uses to re-convert colours when the rendering intent changes before
  painting (see Fixed). Code that builds a `PdfGraphicsState` with a struct
  literal no longer compiles; use `PdfGraphicsState::new(ctm)` and set the
  fields you need. Reading the struct is unaffected. This is interpreter
  state that is public only because its module is; a later release will mark
  it `#[non_exhaustive]` so outside code cannot construct it directly.
- **`stet_core::glyph_cache::CachedType3Glyph` has a new field, `bbox`,**
  the glyph's `setcachedevice` box, which text extraction needs for Type 3
  fonts with an empty `FontBBox` (see "Text extraction from PostScript"
  under Added). Code that builds a `CachedType3Glyph` with a struct literal no longer compiles; add
  `bbox: None`. It is the interpreter's glyph-cache entry, public only
  because its module is, and will be marked `#[non_exhaustive]` in a later
  release like `PdfGraphicsState`.

### Deprecated

- **`stet_pdf_reader::content::cid_unicode::{cid_to_unicode,
  unicode_to_cid}`.** The tables moved to `stet_fonts::cid_unicode`; the old
  functions forward there and give the same results.
- **`stet_graphics::icc::intent_from_pdf_byte`.** It decoded the PDF
  reader's former private intent numbering, which display lists no longer
  carry. Use `stet_graphics::icc::intent_from_byte`, which decodes the
  documented encoding, and the constants in the new
  `stet_graphics::rendering_intent` module.

### Removed

- **`stet-wasm`: the `set_page_callback()` / `clear_page_callback()` JS
  exports.** These registered a callback for streaming rendered bands out of
  WASM memory. The only sink that ever invoked it, `MemorySink`, stopped
  being constructed when the browser viewer moved to on-demand viewport
  rasterization — the change that fixed a 4.6 GB OOM on a 139-page document
  at 300 DPI. Registering a callback has been a silent no-op ever since, so
  the exports and the dead sink are removed rather than left looking
  functional. Nothing in the bundled frontend called them.

### Fixed

- **An error inside a `cshow` procedure no longer changes the next glyph
  shown.** With a CID-keyed font, `cshow` hands its procedure the
  character's code and sets aside the CID it selected for a `show` inside
  the procedure to draw. A procedure that failed — caught by `stopped` —
  left that CID set aside, so the next `show` anywhere drew it in place of
  its own first glyph.
- **PostScript vertical CJK text (WMode 1) is drawn where PLRM puts it.**
  A vertical glyph's outline is drawn from its origin 0, the current point
  less its position vector v (half its width across, 880 units up by
  default); stet drew it from the current point, so every vertical glyph
  sat half a character right and most of a character high. That held for
  `show`, the `xshow` family and `charpath`. Separately, a TrueType
  CIDFont's default vertical advance and position vector — defined in
  1000-unit text space — were applied in the font's own units, so a font
  with 2048 units per em advanced less than half an em per glyph, in
  `show`, `charpath` and `stringwidth` alike. The PDF reader was already
  right.
- **A PDF form XObject whose content fails to parse part-way no longer
  corrupts the rest of the page.** An error such as an unterminated string
  inside an array made the reader return from the form before restoring
  what it had saved, so everything after it on the page drew under the
  form's transformation and resources — misplaced, or in a fallback font.
  A form with a transparency group also left its group in place of the
  page's display list and its nesting level counted, so after twenty such
  forms no further form, pattern or Type 3 glyph was drawn. The form now
  keeps what it drew before the error and the page carries on as it was.
- **Text in a PostScript CMYK transparency group no longer changes how the
  group blends.** A non-isolated `/CS /DeviceCMYK` group with Difference,
  Exclusion or a non-separable blend mode composites in CMYK when all it
  paints is CMYK. The check treated the text element that `show` records
  as non-CMYK content, so one line of text anywhere in the group switched
  the whole group to sRGB blending and changed the colour of everything in
  it. PDF input was unaffected.
- **Forms drawn with `execform` keep their transparency groups, soft masks
  and layers.** `execform` caches a form's output and replays it at each
  use, and the replay discarded groups, soft masks and layers as if only
  PDF input could produce them; stet's PostScript transparency operators
  (`begintransparencygroup`, `beginsoftmask`, `beginoptionalcontent`) make
  them too, so a form built with them drew nothing. Their bounding boxes are
  fixed in device space when they are made, which a replay from form space
  cannot correct, so such a form is now executed afresh at each use instead
  of being replayed.
- **PDF output keeps every glyph of a Type 3 font that wraps another
  font.** When a Type 3 glyph procedure draws its glyph with `show` (effect
  fonts that outline or shadow a real font do), the glyph cache replayed
  each later use of a glyph without moving the text it had recorded. PDF
  output draws that text rather than the glyph outlines, so every repeat of
  a character landed on its first occurrence: `AAAA` came out as one `A`.
  Raster output was unaffected.
- **The `stet` facade no longer leaves released objects on its stacks at the
  end of a job.** A program that ended with composite objects on the operand
  stack, dictionaries it created still on the dictionary stack, or an
  unfinished loop — all common in real PostScript — had them discarded only
  after the `restore` that released them. Release builds recovered, but in a
  debug build the dangling-reference audit panicked, so a library user's
  test suite failed on such a program. `render`, `render_to_display_list`,
  `render_to_pdf` and `exec` now discard the job's stacks first, as the CLI
  always has. The WASM viewer had the same order and is fixed too.
- **The licences of third-party material stet ships are now shipped with
  it.** The `stet`, `stet-pdf-reader` and `stet-wasm` crates embed the
  URW++ base 35 fonts, which are under the GNU AGPL v3 with a font
  exception, not stet's Apache-2.0 OR MIT; each crate now carries that
  licence as `LICENSE-URW-FONTS`. The prebuilt release archives, which
  shipped only stet's own licence files, now include
  `THIRD-PARTY-NOTICES.txt`: the font licence, Adobe's terms for the CMap
  and glyph-list data in `stet-fonts`, and the licence of every Rust crate
  linked into that binary, generated per target by `cargo about`
  (`scripts/gen-third-party-notices.sh`). CI fails a change that adds a
  dependency under a licence not accepted in `about.toml`.
- **CJK text drawn with a substitute font picks the right glyphs.** When a
  PDF uses a CJK CID font it does not embed, the reader maps each CID to
  Unicode to find a glyph in the substitute font. The table it used was
  built by inverting Adobe's Unicode → CID CMaps, which kept an arbitrary
  one of the code points that share a CID and dropped every CID that no
  Unicode encoding reaches, or that lies outside the Basic Multilingual
  Plane. Visible effects:
  - Some common ideographs came out as the Kangxi radical sharing their CID
    (Japan1 CID 3284, 日, as ⽇ U+2F47), which substitute fonts often lack.
  - Proportional, half-width and other variant glyphs, and characters such
    as 𠮷, drew nothing — about 6,600 CIDs in Adobe-Japan1 alone.

  The tables are now generated reproducibly
  (`scripts/gen_cid_unicode_tables.py`) from Adobe's CID → Unicode CMaps
  for text and its Unicode → CID CMaps for glyph selection, with Adobe's
  BSD-3-Clause notice alongside in `crates/stet-fonts/LICENSE-ADOBE-CMAP`.
  The PDF reader's width lookup for UCS2-encoded fonts, which maps Unicode
  back to a CID, also found no CID for such characters and now does.
- **Rendering intents are no longer scrambled between the PDF reader and
  everything downstream of it.** The display list's `rendering_intent` byte
  is documented as 0=RelativeColorimetric, 1=Absolute, 2=Perceptual,
  3=Saturation, but the PDF reader wrote its own numbering (0=Perceptual,
  1=RelativeColorimetric, 2=Saturation, 3=Absolute) and the rasterizer
  decoded with the reader's. Visible effects:
  - `--device pdf` on PDF input rewrote every explicit intent as a different
    one: `/RelativeColorimetric` became `/AbsoluteColorimetric`,
    `/Saturation` became `/Perceptual`, and so on.
  - PostScript images in ICC-based colour spaces were converted with the
    wrong intent; the PostScript default, RelativeColorimetric, was applied
    as Perceptual.
  - Third-party renderers that followed `docs/DISPLAY-LIST.md` misread every
    display list built from PDF input.

  All producers and consumers now share `stet_graphics::rendering_intent`.
  `stet_pdf_reader::content::color_space::components_to_device_color_icc_with_intent`
  and `PdfGraphicsState::rendering_intent` use the same encoding.
- **The rendering intent in effect when a shape is painted now applies**, as
  the PDF specification requires, rather than the one in effect when its
  colour was set. A content stream that sets a colour and then selects an
  intent (`60 0 0 sc /Perceptual ri … f`) was converted with the earlier
  intent. Shadings painted with `sh` ignored the intent entirely, and shading
  patterns used the intent current when the pattern was selected. Only
  documents with an output intent are affected; the GWG 22.1 output-intent
  test is built this way.
- **PDF content that selects no rendering intent now uses
  RelativeColorimetric**, the initial value the PDF specification gives,
  instead of Perceptual; so does an unrecognised intent name. This changes
  rendered colour only for RGB, gray and Lab ICC-based colour in documents
  with an output intent, where stet builds a separate conversion chain per
  intent; other colour is converted as before. PDF-to-PDF rewrites no
  longer add a rendering intent the source never selected.
- **PostScript images now honour `setrenderingintent`.** Sampled images and
  rasterized shadings carried a fixed intent whatever the graphics state
  said.

## [0.8.1] — 2026-08-31

A malformed-font crash fix. Font data arrives embedded in a PDF or a
PostScript program, so it is attacker-controlled in the same way any PDF
object is, and the affected code shipped in every release to date.

### Fixed

- **A malformed CFF font no longer panics the process.** The Private DICT
  operator carries `[size, offset]`, and both were bounds-checked with
  `offset + size <= data.len()`. CFF permits a real-number operand wherever an
  integer is expected, and `f64 as usize` saturates rather than wrapping, so a
  font declaring a size of `1e49` reached that check as `usize::MAX` and
  overflowed the add before it could reject anything. **Shipped release builds
  are affected**, not only overflow-checked ones: with checks off the add wraps
  to just below the offset, the `<= data.len()` bound then *passes*, and the
  slice panics instead. Three sibling sites had the same shape: the per-FD
  Private DICT of a CID-keyed font, and both local-Subr offsets, which are
  added to their Private DICT offset. DICT operands destined for an offset or
  length are now rejected up front unless they are finite, non-negative, and
  inside what a CFF offset can address.

  Font data is attacker-controlled in the same way any PDF object is — it
  arrives embedded in a PDF or in a PostScript program — so this was reachable
  from an untrusted input. Found by the weekly fuzz job.

### Changed

- Crate descriptions and keywords across all eleven published crates now name
  what distinguishes stet — pure Rust, no C dependencies, prepress-grade CMYK
  and spot colour — rather than restating the crate name. `stet-pdf-reader`
  was previously described as "PDF parser and renderer", five words that fit
  every PDF crate on the registry.
- The `stet` facade no longer describes itself as a "PDF rendering engine". It
  depends on `stet-render` and `stet-pdf` (PDF *output*) and carries
  `stet-pdf-reader` as a dev-dependency only, so it cannot read a PDF; the old
  wording promised the one thing the crate does not do. PDF reading is
  `stet-pdf-reader`.

## [0.8.0] — 2026-08-30

The release you can download. Every release before this one shipped source
only, so trying stet meant installing a Rust toolchain and compiling a
workspace including a GUI stack — a barrier for exactly the people most
likely to want it, who are replacing a Ghostscript call in a pipeline. This
one attaches prebuilt binaries for Linux, macOS and Windows, and adds the
`-o` flag such a pipeline needs to say where output goes.

### Added

- **Prebuilt binaries on every release.** Linux (static musl and glibc+viewer),
  macOS (Apple Silicon and Intel) and Windows, with a `SHA256SUMS` file.

  The **static musl build is the one most people want**: no glibc version
  requirement, no runtime libraries, no GUI, and nothing to install alongside
  it — all 56 resources are embedded in the binary. The glibc build adds the
  interactive viewer and needs glibc 2.35 or newer.

  The binaries are unsigned, and the release notes say so rather than letting
  you find out: macOS Gatekeeper quarantines browser downloads (install with
  `curl` instead), and Windows SmartScreen warns about an unknown publisher.

- **`-o` / `--output` for the CLI.** Output no longer has to land next to the
  input. The path is a *template*: a `%d` in it is replaced by the page number
  and `%0Nd` zero-pads (`p-%03d.png` gives `p-001.png`), while a path without
  a token names a single file, written exactly as given with no extension
  mangling. This is the shape `gs -sOutputFile=` uses, so an existing
  shell-out pipeline can point at stet without restructuring.

  Naming is decided by the template rather than by the page count, which is
  what makes PostScript and PDF input behave identically — a PostScript page
  count is not knowable in advance, since pages appear as `showpage` runs.
  Where Ghostscript resolves that by opening the literal path once and
  streaming every page into it (leaving several concatenated images in one
  file, exit 0, no warning), stet **stops with an error on the second page**,
  names a `%03d` form to use, and leaves page 1 intact. For PDF input the page
  count is known up front, so the same mistake is refused before anything is
  rendered.

  `-o` takes one input file, and is rejected for `--device viewer` and
  `--device null`, which write no file. `--device pdf` collects every page
  into one file, so a `%d` token there is an error rather than being ignored.
  Writing to stdout (`-o -`) is not implemented and says so.

  Default naming without `-o` is unchanged: `in-0001.png` for PostScript,
  `doc.png` / `doc-001.png` for PDF.

### Fixed

- **`stet-cli` did not build with `--no-default-features`.** The `viewer`
  feature was not genuinely optional: `render_dropped_pdf` names viewer
  channel types in its signature but carried no `#[cfg]`, so a headless build
  failed to compile even though both of its callers sit inside the
  viewer-gated `run_viewer_mode`. This is the configuration a server, CI or
  container install wants, and the one a static musl binary requires.

- **A headless build's `--help` advertised a viewer it does not have.** It
  listed `--device viewer` — which exits with "viewer not available" — and
  claimed a bare `stet` launches the viewer, when it starts the REPL. Both
  lines are now conditional on the feature.

- **A job that requested a non-zero exit status was reported as having
  completed.** `.quitwithcode 1` and the new `--output` failure both end the
  job through `quit`, which printed "completed (quit)" regardless of the code
  requested. A non-zero code now prints "FAILED". The process exit status was
  already correct.

## [0.7.0] — 2026-08-30

A dependency-hygiene release. A PDF-only consumer no longer compiles the
PostScript interpreter, a mesh-shading memory fault that scaled with core
count is fixed, and `--device null` works for the scripting use it is
documented for.

### Breaking

One change, affecting only consumers who already opt out of `stet-render`'s
default features. This is why the bump is minor rather than patch.

- **`stet-render` with `default-features = false` no longer provides
  `SkiaDevice` or its `OutputDevice` implementation.** They now sit behind the
  new default-on `ps-device` feature. At 0.6.0, opting out of defaults dropped
  only `parallel`; it now drops the device as well, so a consumer who declared
  `stet-render = { version = "0.6", default-features = false }` to get a
  single-threaded build will fail to compile against 0.7. Add the features you
  want by name:

  ```toml
  stet-render = { version = "0.7", default-features = false, features = ["ps-device"] }
  ```

  Nothing changes for consumers on default features, which is the overwhelming
  majority: `default = ["parallel", "ps-device"]`.

### Changed

- **`stet-pdf-reader` no longer links the PostScript interpreter.** Its
  default features pulled `stet-render`, which depended unconditionally on
  `stet-core` for a single trait, so a PDF-only consumer compiled the whole
  PostScript VM — contradicting the README's "PDF-only users don't pay for the
  VM". `stet-render` now gates `SkiaDevice` and its `OutputDevice`
  implementation behind a new default-on `ps-device` feature, and the reader
  takes the crate without it. `stet-pdf-reader`'s dependency closure is now
  `stet-fonts`, `stet-graphics`, `stet-render` and the two tiny-skia forks,
  with PDF → RGBA rendering and parallelism unchanged.

  Consumers on default features are unaffected; see Breaking above for the
  one case that is not.

### Fixed

- **`--device null` aborted PostScript programs that query the page device.**
  The flag is documented for "test / scripting use", but it installed the PLRM
  `nulldevice` *operator* rather than a page device. That resets the CTM to
  identity and leaves no page-device parameters, so `currentpagedevice
  /OutputDevice get` raised `undefined` and `initmatrix` had no device matrix
  to restore — stet's own PostScript test suite aborted partway through under
  the flag meant for running it. `--device null` now installs a real page
  device (a new `OutputDevice/null.ps` resource) that reports itself as
  `/null`, carries a page size and resolution like any other device, and still
  produces no output: nothing is rasterized and `/EndPage` never transmits a
  page. The suite now passes identically on `png`, `pdf` and `null`, and CI
  runs it on `null` as well so this cannot regress unnoticed.

- **Mesh-shaded PDFs could exhaust memory and fail to render, worse the more
  cores the machine had.** `render_patch_shading` triangulated every patch of
  a shading regardless of which band was being drawn, and bands render
  concurrently — one per thread — so the same triangle list was built once per
  core. Cost scaled with core count rather than with the file. A prepress PDF
  with a page-spanning Coons mesh at 300 dpi peaked at 2.1 GB on one thread and
  31.4 GB on sixteen, and on a 24-core machine with less than ~50 GB of RAM it
  did not render at all. Patches and triangles that cannot reach the band being
  drawn are now skipped before they are built. The same file now renders in
  0.94 s at 2.2 GB on 24 threads, and CPU time at 16 threads fell from 99.1 s
  to 5.8 s — the surplus was duplicated work, so throughput improves alongside
  memory. Rendered output is byte-identical.

## [0.6.0] — 2026-08-27

A hardening release. The public Rust API is strictly additive — nothing was
removed and no signature changed — but the interpreter and the PDF reader now
refuse a number of inputs they previously accepted, which is why this is a
minor bump rather than a patch.

### Breaking

Nothing here breaks compilation. Every item changes what happens to a *file*,
so audit these if you render input you do not control the shape of. All were
previously ways to abort the process, produce silently wrong output, or run
without bound; each is documented in full under Security below.

- **Numeric overflow now raises `undefinedresult`.** `1e308 1e308 mul`
  returned `inf` and `inf 0 mul` then returned `NaN`; both now error, per PLRM
  and matching Ghostscript at its own boundary. A literal `1e999` no longer
  scans as `inf` — it declines to be a number and becomes an undefined name.
  A program that relied on either value will now stop.
- **Non-finite path coordinates raise `undefinedresult`.** Reachable through a
  CTM composed past the representable range. Previously drew arbitrary output.
- **`VMerror` now halts execution.** `errordict` registered the handler under
  a name that could never match, so the interpreter printed the error and
  carried on past the failed allocation. Programs that appeared to survive an
  allocation failure will now stop at it.
- **PostScript VM is capped at 8 GiB by default** (`--max-vm`,
  `setuserparams /MaxLocalVM`). Jobs above it raise `VMerror` instead of
  growing until the OS intervenes. Separate from the renderer's image and band
  buffers, so this does not cap rendering resolution.
- **Page size is bounded at 14400 pt** (200 in) for PostScript input.
  Resolution is deliberately *not* capped — 1200 dpi at 11x17 and larger is
  ordinary prepress.
- **Image dimensions are bounded** to 100,000 per side and 4e9 pixels total,
  on both the PostScript and PDF paths, with `/BitsPerComponent` limited to
  1..=16. Sized for prepress, not for the sample corpus: a 60x40 inch page at
  1200 dpi is 3.46 Gpx and is accepted.
- **Decompressed streams are bounded** at 512 MiB, raised to whatever an image
  raster or an embedded file declares for itself. A chain of decompression
  filters no longer multiplies without limit.
- **`i64::MIN -1 idiv`** (and `mod`) raise `undefinedresult` instead of
  panicking in release.

All 691 sample PDFs render byte-identically across every change above, the
6268-file PostScript corpus has the same 31 failures with an identical failing
set, and both visual suites pass.

### Fixed

- **`stet-core` failed to compile for `wasm32-unknown-unknown`.** The 8 GiB VM
  default is not a large `usize` on a 32-bit target but a const-evaluation
  error. The default is now computed in `u64`, falling back to `usize::MAX / 4`
  where 8 GiB does not fit.
- **`currentuserparams` reported `MaxLocalVM` as 0**, telling a program there
  was no limit moments before it hit one.

### Added

- `--timeout <SECONDS>` and `--max-vm <MB>` CLI options.
- `Context::set_timeout`, `Context::check_deadline`, `Context::check_vm_alloc`,
  `Context::vm_bytes`.
- `stet_graphics::image_limits` — `MAX_IMAGE_DIMENSION`, `MAX_IMAGE_PIXELS`,
  `MAX_BITS_PER_COMPONENT`, and validators, shared by the PostScript and PDF
  paths so two prepress-calibrated numbers cannot drift apart.
- `stet_pdf_reader::filters::{DecodeBudget, decode_stream_bounded,
  MAX_DECODED_STREAM_BYTES}`. `decode_stream` is unchanged.
- `PdfError::NestingTooDeep`. `PdfError` is `#[non_exhaustive]`, so this is
  not a breaking change.
- `stet-pdf-reader`'s `parse_object_at_depth`,
  `parse_object_from_token_at_depth`, `parse_dict_body_at_depth`, and
  `MAX_OBJECT_DEPTH`. The existing depth-0 entry points are unchanged.
- `scripts/check-cli-docs.sh`, wired into CI and `.githooks/pre-push`: every
  CLI option must appear in `--help` and in both READMEs. The crates.io page
  had been listing ten of nineteen options.
- `crates/stet-cli/examples/profile_images.rs` and `profile_alloc.rs` —
  per-stage memory attribution for the render path.
- Five `cargo-fuzz` targets in `fuzz/`, with seeded corpora and a CI smoke gate.
- `[profile.hardened]` — release codegen with overflow checks left on.

### Security

Five unbounded-recursion vectors in the PDF reader let a small crafted file
abort the process with a native stack overflow. A stack overflow is not a
panic, so none of these could be contained by `catch_unwind` — any program
rendering untrusted PDFs was exposed to an uncatchable denial of service.
This is the same vulnerability class as RUSTSEC-2026-0187 in `lopdf`.

Three were depth-based, and are now capped:

- **Nested arrays and dictionaries in an object body** (`lexer.rs`).
  `parse_object_from_token` and `parse_dict_body` are mutually recursive with
  no bound, so `[[[[…` or `<</A<</A…` in any object exhausted the stack. Both
  now thread a depth counter and stop at `MAX_OBJECT_DEPTH` (256), returning
  the new `PdfError::NestingTooDeep`. The existing `parse_object`,
  `parse_object_from_token`, and `parse_dict_body` signatures are unchanged
  and enter at depth 0; `parse_object_at_depth`,
  `parse_object_from_token_at_depth`, and `parse_dict_body_at_depth` are new.
- **Nested arrays in a content stream** (`content/mod.rs`). Content-stream
  operands go through a separate parser, `parse_inline_array`, which needed
  its own cap; it shares `MAX_OBJECT_DEPTH`.
- **Nested procedures in a Type 4 (PostScript calculator) function**
  (`resources/function.rs`). `parse_token_sequence` recurses once per `{`
  body; now capped at `MAX_CALC_DEPTH` (64).

Two were cycle-based, which no depth cap alone can fix — the recursion is
infinite, so file size is irrelevant (both reproduce in under 1 KB):

- **A Type 3 stitching function that reaches itself through `/Functions`**
  (`resources/function.rs`), directly or through a ring of siblings.
  `PdfFunction::parse` now carries a set of the object numbers on the current
  path and raises `PdfError::CircularReference` on re-entry. It is a path set,
  not a seen-set — entries are popped on the way out, so the legitimate shape
  `/Functions [7 0 R 7 0 R]` still parses and renders.
- **A Type 3 CharProc that shows its own glyph** (`content/mod.rs`), directly
  or through a pair of fonts naming each other. This path incremented the
  interpreter's `depth` field but never tested it: the only check lived in
  `handle_form_xobject`. Type 3 glyphs and soft-mask groups — which likewise
  re-enter `interpret_stream` without passing through the Form XObject path —
  now check it too. The bound, `MAX_CONTENT_NESTING`, is 20, the value the
  Form XObject and pattern guards already used, so nothing that renders today
  changes.

Added `PdfError::NestingTooDeep`. `PdfError` is `#[non_exhaustive]`, so this
is not a breaking change.

Separately, image dictionary integers are now validated before use.

- **`/Width` and `/Height` were cast with `as u32` and then multiplied in
  `u32`.** The product overflowed: 65537 x 65536 is `2^32 + 65536`, so
  `width * height` came back as 65536 and the buffer allocated from it was far
  smaller than the loops that filled it — an "attempt to multiply with
  overflow" panic in debug builds, a silently undersized allocation in
  release. The truncating cast was wrong on its own too: `/Width 4294967297`
  became a 1-pixel image rather than an error.
- **The loop counts alone were a denial of service.** Even where the
  arithmetic survived, an 800-byte file declaring a 65537 x 65536 image spent
  9-19 seconds in release. It now completes in 0.1 s.
- Both are fixed by validating at the four points where an image dictionary is
  read (image XObject, inline image, `/SMask`, `/Mask`): dimensions must be
  positive and at most `MAX_IMAGE_DIMENSION` (100,000), and their product at
  most `MAX_IMAGE_PIXELS` (4,000,000,000). The ceiling is sized for prepress
  rather than for the sample corpus: a 40x28 inch press sheet at 600 dpi is
  403M pixels, an A0 poster at 600 dpi 558M, and 60x40 inch grand format at
  1200 dpi 3.46G, all of which a RIP must accept. It stays under 2^32 because
  a dozen sites compute `width * height` in `u32`; anything multiplying
  further by a component count uses saturating `usize`.
- **`/BitsPerComponent` is validated too**, to 1..=16. It reaches
  `1u32 << bpc` in `expand_bits_to_bytes`, which panics in debug builds at 32
  or more. That function now also reserves its three-way
  `width * height * components` product in `usize`, which overflows a `u32`
  sooner than the two-way one does.

Filter and font parameters are now validated the same way.

- **`/Columns`, `/Colors`, and `/BitsPerComponent` in `/DecodeParms`** were
  cast straight to `usize` and multiplied. A zero in any of them drove
  `row_bytes` to zero and reached `slice::chunks(0)` — "chunk size must be
  non-zero", which panics in **release** builds, not only debug. A negative
  became astronomical under the cast and aborted the process on a 2.3-exabyte
  reservation. Both are now range-checked with the row-size products computed
  via `checked_mul`; a malformed `/DecodeParms` leaves the stream unchanged
  rather than failing it, which is what the caller would have had if
  `/Predictor` were absent.
- **PS CIDFont header counts** (`/CIDCount`, `/SubrCount`, `/FDBytes`,
  `/GDBytes`, `/SDBytes`). `/SubrCount` was passed to `Vec::with_capacity`
  *before* the bounds check that would have rejected it, so a bogus count
  panicked with "capacity overflow" in release as well as debug. Separately,
  `FDBytes + GDBytes == 0` made the CID map size zero for any `/CIDCount`, so
  the "binary data too short" check passed and an 8 TB reservation followed
  from a 700-byte file. Counts are now bounded against the binary segment
  actually present rather than against a fixed ceiling, the byte-widths are
  capped at 8, and the reservation happens after the check.

Neither bound rejects anything real: all 691 sample PDFs were re-rendered with
the predictor fallback instrumented, and none takes it.

The font parsers in `stet-fonts` got the same treatment. Font programs arrive
embedded in both PDF and PostScript input, so these are attacker controlled in
the same way a PDF object is.

- **TrueType composite glyph recursion** — a component naming its own glyph,
  directly or through a ring, recursed until the stack was gone. Now capped at
  depth 8 with a path set of glyph ids, popped on exit so a font that
  legitimately reuses one accent twice still renders both copies. A depth cap
  alone is not sufficient here: a composite naming many components, each itself
  such a composite, repeats no id on any path, and the work is
  `fan_out ^ depth` — 64 components at depth 8 is 2.8e14 expansions from a
  400-byte glyph. A shared expansion budget (4096) bounds the total work.
- **Type 1 `seac`** re-entered through `execute()`, which restarts the
  subroutine depth counter at 0, so the existing depth-10 guard never fired on
  a `seac` naming its own glyph. The depth is now threaded through.
- **`/Subrs N`** reserved `N` entries before reading any of them;
  `/Subrs 999999999` panicked with "capacity overflow" (≈24 GB in release).
  Clamped to the bytes remaining after the marker, since each entry needs at
  least a `dup i n RD ` introducer.
- **cmap format 12** walked `for code in start..=end` over raw u32 — 4.3
  billion iterations for a full-range group — and computed
  `start_gid + (code - start_char)` as an unchecked u32 add. The span is now
  clamped to 0xFFFF (past which no glyph id can land in the 16-bit range
  anyway, so nothing mappable is lost) and the add is checked.
- **Type 2 `callsubr` / `callgsubr`** computed `idx + bias` as an unchecked
  i32 add. The number encodings top out at 32767, but Type 2 implements `add`,
  `sub`, `mul`, and `div`, so a charstring can multiply past `i32::MAX`, where
  the `as i32` cast saturates and the bias add overflows. Now `checked_add`.
- **`read_u16` / `read_i16` / `read_u32`** are now internally bounds-checked,
  returning 0 past the end of the slice. No caller changes: the ~40 call sites
  already pre-check (confirmed by probing every truncation of a synthetic font
  and 408 mutations of its offset and count fields, with zero panics), but the
  invariant was manual and unenforced.

All 691 sample PDFs render byte-identically before and after these font
changes.

Decompressed stream size is now bounded, closing a decompression-bomb vector.
`decode_stream` applied its filter chain with no ceiling on the output, so the
amplification was unbounded *and* multiplicative: a single Deflate pass tops
out near 1032:1 on a run of zeros, but a 707-byte file carrying
`/Filter [/FlateDecode /FlateDecode /FlateDecode]` measured a 2058 MB peak RSS
here, and aborted with `memory allocation of N bytes failed` — a core dump, not
a catchable error — as soon as the address space could not satisfy it. Rust
aborts on allocation failure, so like the recursion vectors above this had to
be prevented rather than handled.

- **The whole chain now shares one budget**, rather than each filter starting
  fresh, which is what stops nesting from multiplying. `FlateDecode`,
  `LZWDecode`, and `RunLengthDecode` check it from inside their decode loops —
  checking the finished buffer would mean the allocation the ceiling exists to
  prevent has already happened — and each stage's result is checked afterwards
  as well, covering the image codecs that size their own output.
- **A budget overrun is an error, never a truncation.** `decode_flate`
  recovers from a genuinely truncated stream by retrying it as raw deflate and
  keeping the longer result; without care an overrun would have taken that
  path and come back as a silently truncated success.
- **The ceiling is raised by what the stream declares about itself.** The
  general allowance, `MAX_DECODED_STREAM_BYTES`, is 512 MiB, which covers
  content streams, object and cross-reference streams, font programs, ICC
  profiles, and sampled-function tables with roughly 4x headroom over the
  largest of those. A dictionary that declares an image raster (`/Width`,
  `/Height`, `/BitsPerComponent`, `/ColorSpace`) or an attachment length
  (`/Params /Size`) gets that instead, so a 60x40 inch grand-format image at
  1200 dpi — a legitimate 13.8 GB stream — is unaffected. The declared value
  only ever raises the bound, never lowers it, so a stream that declares
  nothing, or declares something small, keeps the full general allowance.

New public API: `DecodeBudget`, `decode_stream_bounded`, and
`MAX_DECODED_STREAM_BYTES` in `stet_pdf_reader::filters`. `decode_stream` is
unchanged and now decodes under the general ceiling.

All 691 sample PDFs render byte-identically before and after this change.

The 8 GiB PostScript VM default broke the `wasm32-unknown-unknown` build.
`8 * 1024 * 1024 * 1024` does not fit a 32-bit `usize`, and const evaluation
rejects it outright, so `stet-core` failed to compile for that target at all —
`error[E0080]: attempt to compute 8388608_usize * 1024_usize, which would
overflow`. The default is now computed in `u64` and falls back to
`usize::MAX / 4` where 8 GiB does not fit: on a 32-bit target the whole
address space is 4 GiB, so an 8 GiB ceiling would be no ceiling at all, and a
quarter of the space leaves the rest for the renderer's buffers, the module,
and the stack. The 64-bit value is unchanged.

`VMerror` was raised under a name nothing could catch. `errordict` registered
the handler as `/VMError` while `PsError::VMError` displays as `VMerror` —
PLRM's spelling, used 35 times there, and Ghostscript's. The lookup missed, so
the interpreter printed the error and **continued past the failed
allocation**, leaving the program running as though it had succeeded. That was
harmless while the variant had no producer and became reachable the moment
`--max-vm` started raising it. Now `stopped` catches it and `$error
/errorname` reports `/VMerror`.

`currentuserparams` reported `MaxLocalVM` as 0. The ceiling can be set three
ways — the built-in default, `--max-vm`, and `setuserparams` — and only the
last writes the dict the query copied, so a program asking for the limit was
told there was none moments before hitting one. It now reports the value
actually in force.

Non-finite numbers and integer-overflow traps in the PostScript interpreter.
The backlog listed this as cosmetic — "garbage output rather than a panic" —
which was wrong in both directions: one case was a release-mode crash, and the
rest were a PLRM conformance gap rather than a cosmetic one.

- **`-9223372036854775808 -1 idiv` panicked in release.** `i64::MIN / -1` is
  the one pair that overflows, and integer division overflow is a trap in
  Rust's semantics rather than something `overflow-checks` enables, so this
  aborted an optimised build from 30 bytes of PostScript. `idiv` and `mod` now
  use `checked_div` / `checked_rem` and raise `undefinedresult`.
- **Real overflow produced `inf` instead of an error.** PLRM: "A numeric
  computation would produce a meaningless result or one that cannot be
  represented as a number. Possible causes include numeric overflow or
  underflow, division by 0…" — and every arithmetic operator that can return a
  real lists `undefinedresult` among its errors. `1e308 1e308 mul` yielded
  `inf`, and `inf 0 mul` then yielded `NaN`. `add`, `sub`, `mul`, `div`, and
  `exp` now raise `undefinedresult` when the result is not finite, matching
  Ghostscript, which does the same at its own (single-precision) boundary.
  stet's boundary is `f64`'s, as with the `i64` integer width: PLRM Appendix B
  lists real limits under "Typical Limits" as properties of the host
  architecture, not as conformance requirements.
- **A literal `1e999` scanned straight to `inf`**, introducing a non-finite
  value with no arithmetic at all — `"1e999".parse::<f64>()` succeeds. The
  scanner now declines such a token, which falls through to the name scanner
  exactly as `1e999x` already did, so a program using one gets `undefined`
  rather than a value. Ghostscript raises `limitcheck` here and stet
  deliberately does not: that was tried first and it broke a 35 MB corpus file
  that renders correctly, whose hex image data contains byte runs such as
  `5657564e574` — syntactically a real with a 580-digit exponent, scanned and
  discarded harmlessly as a name.
- **Path construction rejects non-finite device coordinates.** With the two
  sources above closed, a `NaN` could still arrive through a CTM composed past
  the representable range (`1e300 1e300 scale` twice). `moveto`, `rmoveto`,
  `lineto`, `rlineto`, `curveto`, `rcurveto`, `arc`, `arcn`, `arcto`, and
  `arct` now raise `undefinedresult` instead, which is the error PLRM assigns
  to graphics operators under an unusable CTM. The check is on the path rather
  than on the matrix operators because composing a wild CTM is not itself an
  error — a program may `scale` extravagantly, draw nothing, and `grestore`.
  This also closes a latent hang: `arc` normalises with
  `while stop < start { stop += 360.0 }`, which never terminates for a `stop`
  of negative infinity.

A `NaN` reaching geometry never crashed — it makes every comparison against it
false, so bounds, banding, and winding quietly take the wrong branch. Silent
wrong output was the real exposure.

All 691 sample PDFs render byte-identically. The 6268-file PostScript corpus
has the same 31 failures before and after, with no file newly failing; all 86
`ps_samples` and the `unit_tests/` suite pass unchanged.

### Added

- **A ceiling on PostScript VM**, via `Context::max_local_vm`,
  `setuserparams /MaxLocalVM`, and the CLI's `--max-vm <MB>`. Exceeding it
  raises `PsError::VMError`, which previously had no producer.
  **The default is 8 GiB rather than unlimited**: a failed allocation aborts
  the process, so there is no error to catch afterwards and an opt-in limit
  would leave the abort reachable by default. `500000000 array` requested
  16 GB and took stet down; it now raises `VMerror`. This bounds PostScript VM
  — strings, arrays, dictionaries — which is a separate pool from the
  renderer's band and image buffers.

  The check measures reserved capacity rather than length, and bounds what may
  be *requested* rather than what is held: the arena stores grow geometrically,
  so one sitting at capacity asks the allocator for roughly twice that. Steady
  growth therefore stops at about half the nominal ceiling; a single large
  request is bounded by the full one. It also counts global VM, unlike PLRM's
  local-only `MaxLocalVM`, since a local-only ceiling is sidestepped with
  `true setglobal`.

- **`--timeout <SECONDS>`** and `Context::set_timeout` — a wall-clock deadline
  for interpretation, raising `PsError::Timeout`. PostScript is
  Turing-complete, so nothing static bounds how long a program runs, and a
  deadline is the only thing that stops one which makes progress but never
  terminates. **There is no limit by default**, preserving existing REPL and
  CLI behaviour; set one when the input is untrusted. The check counts down a
  `u32` and consults the clock every 4096 iterations, and short-circuits when
  no deadline is set, so the default path measures as free (-0.42% on a tight
  4M-iteration arithmetic loop).

### Added

- **Fuzzing (`fuzz/`)** — five `cargo-fuzz` targets covering the parsers that
  consume untrusted input: `fuzz_pdf_parse` (open + render + the structural
  API), `fuzz_font_truetype`, `fuzz_font_cff`, `fuzz_font_type1`, and
  `fuzz_ps_tokenizer`. `fuzz/seed-corpus.sh` seeds them from the in-tree
  samples (703 PDFs, 6410 PostScript inputs, 35 Type 1 faces) and
  `fuzz/run.sh` runs them with settings suited to a sanitizer build. The crate
  is excluded from the workspace, like `stet-wasm`, because cargo-fuzz needs
  nightly and stet is stable-only with a pinned MSRV. A weekly scheduled
  workflow (`.github/workflows/fuzz.yml`) runs 300s per target; it is not on
  the push path, where it gated nothing and dominated the run. See
  `fuzz/README.md`.

### Added

- **`[profile.hardened]`** — release codegen with `overflow-checks` and
  `debug-assertions` left on, for finding silent arithmetic wraps at release
  speed. Build with `cargo build --profile hardened`. It is a testing profile,
  not a shipping one: published binaries stay on `release`, since a trapped
  overflow is a panic and that is not what a renderer should do to a user over
  a malformed file. Gated in CI by a new `Overflow checks` job. The vendored
  `stet-tiny-skia` forks are excluded per-package — their SIMD-lane emulation
  is modular arithmetic by definition, matching the hardware instructions the
  aarch64 paths use.

### Fixed

- **The PostScript `image`, `imagemask`, and `colorimage` operators had no
  upper bound on their dimensions.** Only the lower bound was checked, so
  sixty bytes of PostScript could request a 4 x 10^18 byte allocation, which
  aborts the process rather than failing catchably. All three now validate
  against the shared prepress-scale limits: a non-positive dimension raises
  `rangecheck` and one past the ceiling raises `limitcheck`, per PLRM.
  A 24000 x 16800 press sheet (403M pixels) still draws normally.
- **Image size limits moved to `stet_graphics::image_limits`,** shared by the
  PostScript operators and the PDF image handler. The two crates cannot see
  each other, and duplicating a prepress-calibrated ceiling would let the two
  copies drift.
- **`setpagedevice` with a degenerate `/PageSize` panicked the renderer.**
  `<< /PageSize [-1 -1] >>` reached `Pixmap::new(0, 0)`, which returns `None`,
  through an `.expect()`. The allocation is now non-panicking, and
  `setpagedevice` clamps a file-declared page to 14400 pt per side (200 in,
  the Adobe PDF 1.7 `/MediaBox` implementation limit), falling back to US
  Letter for a non-finite or non-positive value. **Render resolution is
  deliberately not capped** — pixel dimensions are `points * dpi / 72`, and
  while the points come from the file, the DPI is the caller's explicit
  request; a 1200 dpi proof of a large-format page is a legitimate gigapixel
  render.
- **Two native-stack recursion vectors in the interpreter.** A `/Separation`
  colour space whose tint transform sets that same colour space re-entered
  `exec_sync` without bound — about 200 bytes of PostScript aborted the
  process. `exec_sync` is now capped at depth 100 via `Context::exec_sync_depth`,
  raising `PsError::ExecStackOverflow`. Separately, `parse_procedure` and
  `stream_parse_procedure` had no `{`-nesting cap, so 200000 nested braces
  (a 400 KB file) aborted; both now stop at `MAX_PROC_DEPTH` (100), matching
  the existing `MAX_BOS_DEPTH`.
- **Four unchecked `u16` range ends in the CFF parser** (charset formats 1 and
  2, CID-map formats 1 and 2). `for sid in first..=first + n_left` overflows
  when a range starts near 0xFFFF — a panic under overflow checks, a wrapped
  range otherwise. Found by `cargo fuzz` within 60s of a cold start. The same
  pass fixed `n_glyphs - 1` in both format 0 readers, which underflows `usize`
  for a font declaring zero glyphs.

- **Octal escapes in PDF literal strings** (`\ddd`) accumulated into a `u8`,
  so a three-digit escape above `\377` overflowed the accumulator. The
  rendered byte was already correct — PDF 32000-1 7.3.4.2 specifies that
  high-order overflow is ignored, which is what the release build's silent
  wrap produced — but the arithmetic was wrong and panicked under overflow
  checks. Found by sweeping the sample corpus under the new `hardened`
  profile (`pdf_samples/142.pdf`).
- Shading color-stop sampling now sorts with `f64::total_cmp` instead of
  `partial_cmp().unwrap()`, and clamps its own sample count so the divisor in
  `i / (n - 1)` cannot be zero. No crafted file was found that reaches either
  path — the discontinuity filter excludes NaN and callers already clamp the
  count — so this is hardening against a future caller, not a live fix.

## [0.5.0] — 2026-08-25

Minor release. PostScript integers are now 64-bit, which fixes the standard
LCG idiom that programs use for pseudo-randomness and is the reason this is a
breaking release rather than a patch. Three Type 3 font defects and a
`clippath` coordinate-space bug are also fixed, and the CLI gains `--page`.

### Breaking

Downstream Rust code that reads PostScript integers needs attention; nothing
in the PostScript language surface changed incompatibly.

- **`PsValue::Int` now carries `i64` instead of `i32`.** A
  `match obj.value { PsValue::Int(v) => … }` binds an `i64`, so any use site
  that needs an `i32` no longer compiles. `DictKey::Int` and `Token::Int`
  widened with it, as did `Context::rand_seed`.
- **`PsObject::as_i32()` now range-checks.** It returns `None` for a value
  outside `i32`, where before it always returned `Some` for an integer. This
  is the one change with no compiler error behind it — audit call sites that
  treat `None` as "not an integer". Use the new `as_i64()` for the full
  range; keep `as_i32()` where the value is genuinely bounded (array and
  string indices, character codes), since a too-large value should fail those
  callers' range checks rather than wrap into a valid-looking index.
- **`PsObject::int()` takes `impl Into<i64>`.** Calls are unaffected; only
  code coercing it to a `fn(i32) -> PsObject` pointer breaks.

### Fixed

- **Type 3 fonts supplying only `BuildGlyph` raised `invalidfont`.** The show
  path required `BuildChar` unconditionally and pushed the character code.
  PLRM 5.7 lists `BuildGlyph` as preferred and makes `BuildChar` required only
  "for LanguageLevel 1 or if `BuildGlyph` is absent", so such a font is
  well-formed and must be handed the character *name* from `Encoding`.
  Ghostscript renders these; stet refused them. `xshow`/`yshow`/`xyshow` had
  the identical defect.
- **`stringwidth` raised `invalidfont` on every Type 3 font**, `BuildChar`
  ones included. It branched for font types 2, 0 and 42 and then fell through
  to the Type 1 path, which looks for `CharStrings` — a Type 3 font has none.
  There is no width table to consult: the width is whatever the build
  procedure hands `setcachedevice`/`setcharwidth`, so the procedure now runs
  inside a `gsave`/`grestore` with its marks drained, and measuring paints
  nothing.
- **`glyphshow` raised `invalidfont` on every Type 3 font.** It read
  `FontType` but never branched on 3, going straight to the `CharStrings`
  lookup. Per the PLRM it now invokes `BuildGlyph` with the name directly —
  bypassing `Encoding`, which is what lets `glyphshow` reach glyphs no
  character code maps to — or, with only `BuildChar`, reverse-searches
  `Encoding` for the name and pushes the array index, retrying with
  `/.notdef` and raising `invalidfont` only when neither is encoded.
- **PostScript integers are now 64-bit**, matching Ghostscript, which fixes the
  standard LCG idiom PostScript programs use for pseudo-randomness:
  `/seed seed 1103515245 mul 12345 add 2147483648 mod def`. On 32-bit integers
  the product overflowed, promoted to a real, and `mod` — which is
  integer-only — raised `typecheck`. Widening only the real fallback would not
  have fixed it: the product needs 55 bits and a real carries 53, so the seed
  would have come out one too high and every later draw would have diverged
  silently from what other interpreters produce. PLRM Appendix B's 32-bit
  range is listed under "Typical Limits" for interpreters "running on 32-bit
  machines" which "do not necessarily apply to all PostScript
  implementations", so this is not a conformance change. Overflow past the
  64-bit range still promotes to a real. `bitshift` is correspondingly 64-bit
  wide, and `cvi` accepts the wider range.
- **`clippath` returned the page in device space instead of current user
  space**, so a program that had transformed its coordinate system got a clip
  rectangle dragged along with the transform. The `clippath fill` idiom for
  painting a background then filled an offset region and left part of the page
  bare — visible in the tiger EPS, whose grey backdrop was displaced by its
  `%%BoundingBox` origin. The default clip is a fixed region of the device, so
  it is now derived with the default CTM; `pathbbox` and `fill` map it back
  through the current CTM, which is what puts it in user space for the caller.
  Ghostscript's values now match exactly under translate, scale and rotate.
- **`cvi` on a long integer-valued string was off by one.** The string scanner
  returned `f64`, so `(22358003463039195) cvi` came back as `...196` after the
  round trip through a 53-bit mantissa. Integer literals now stay integral.

### Added

- **The CLI reports a page that was painted but never shown.** A program that
  paints marks and then ends without a matching `showpage` leaves them on a
  page the device is never asked to emit, and the page is discarded. That is
  correct — it is what the PLRM specifies and what Ghostscript's file devices
  do — but it was indistinguishable from a broken renderer: no file appeared
  and nothing said why. The warning distinguishes a program that produced no
  output at all from one that lost only its trailing page.
- **`Interpreter::warnings()`** surfaces the same diagnostic to library
  callers, where the silence was worse: `render()` returned `Ok(vec![])`, an
  empty page list that reads as a legitimate result. New public types
  `ExecWarning` and `ExecWarningKind` in `stet::diagnostics`; the CLI shares
  the detector, so the two cannot drift. Programs that install `nulldevice`
  are exempt — that is the PLRM-sanctioned way to ask for no output, so marks
  left unemitted are the point rather than a mistake.
- **`--page` sets the page size for PostScript/EPS input** — a named size
  (`letter`, `legal`, `tabloid`, `ledger`, `executive`, `a0`-`a6`, `b4`, `b5`)
  or `WIDTHxHEIGHT` in points, with an optional `-landscape` / `-portrait`
  suffix that swaps the dimensions. There was previously no way to render a
  plain `%!PS` program whose artwork is larger than the default page:
  `%%BoundingBox` sets the page only for EPS — for a non-EPS document DSC
  makes it a description of the artwork's extent, not a page-size request, so
  both stet and Ghostscript fall back to US Letter and clip. `--page`
  overrides an EPS `%%BoundingBox` when both apply, and is rejected for PDF
  input, whose pages carry their own size.
- `GlyphCache::by_type3_name`, a name-keyed Type 3 glyph cache. `glyphshow`
  can name a glyph that no character code maps to, which leaves nothing for
  the existing code-keyed cache to key on.

### WebAssembly

- **`stet-wasm` 0.2.0.** Its JavaScript API is unchanged, but the browser
  build inherits everything above, so rendering output moves: `clippath`
  backgrounds fill the page, Type 3 fonts that previously raised
  `invalidfont` render, and PostScript programs using the standard LCG for
  pseudo-randomness run instead of failing. A minor rather than a patch
  because the pixels change, not because anything you call does.

## [0.4.1] — 2026-08-15

Patch release. Two `currentsystemparams` values were wrong in every release
up to and including 0.4.0, and PDFs now record which build wrote them. No API
changes; no rendering changes.

### Fixed

- **`/PrinterName` returned `(stetIE)` instead of `(stet)`.** The string was
  allocated with the four bytes of `stet` but declared six bytes long, so
  reading it ran two bytes into the next allocation — which happened to be
  `/RealFormat`. Not memory-unsafe (the arena is a single buffer), but it put
  a neighbouring allocation's bytes into a value any PostScript program can
  read, and the value would have changed as soon as allocation order did.
- **`/RealFormat` returned `(IEE)` instead of `(IEEE)`** — a missing `E` in
  the literal, independent of the overrun above. The PLRM specifies this key
  as naming the internal real representation, and Ghostscript reports
  `(IEEE)`.

  Both lengths are now derived from the literal rather than written out
  twice, which is what allowed them to disagree. The other three
  allocate-then-declare sites in `Context::new` were audited and are correct.
  Regression coverage in `unit_tests/interpreter_param_tests.ps` asserts
  lengths as well as contents — the contents alone read plausibly, and it was
  the overrun that made them wrong.

### Changed

- **PDF `/Producer` now carries the version**, e.g. `stet 0.4.1`, where it
  previously wrote a bare `stet`. Every other producer does this —
  Ghostscript writes `GPL Ghostscript 10.05.1`, Distiller
  `Acrobat Distiller 20.0` — and it is the first thing checked when a
  prepress shop is chasing a rendering difference between two files. A
  `pdfmark` `/DOCINFO /Producer` override still takes precedence; this
  changes only the default. Note that this alters bytes in the `/Info` dict
  of every PDF stet writes, at every release.
- **Documented MSRV corrected to Rust 1.88.** The README badge had claimed
  1.85 since it was added — a number inferred from `edition = "2024"` and
  never compiled against. The real floor is 1.88: first-party code uses
  let-chains in 282 places across nine crates, `jpeg-encoder` declares 1.87,
  and `fearless_simd` declares 1.86. Nothing about what stet requires has
  changed; only the claim is now true. `rust-version = "1.88"` is declared in
  `[workspace.package]` and inherited by all eleven first-party crates, so
  cargo now reports a clear "requires rustc 1.88" instead of failing with a
  confusing edition parse error on an older toolchain.
- A pinned `MSRV 1.88` CI job builds the workspace on exactly that toolchain
  on every push, and `scripts/check-release-versions.sh` now ties the README
  badge, the README prose, and the CI job's pin to `rust-version` so the four
  cannot drift apart. The script also asserts every publishable crate
  declares an MSRV, so none can reach crates.io without one.
- **Switched to `resolver = "3"`** (MSRV-aware dependency resolution). Cargo
  now prefers dependency versions compatible with the declared
  `rust-version` rather than always taking the newest, so a routine
  `cargo update` can no longer silently break the floor. The lockfile was
  byte-identical on adoption, but this is already doing work: it holds back
  `hayro-jpeg2000` 0.4.0 (needs 1.92) and `moxcms` 0.9.0 (needs 1.89).

### Note for downstream users

Releases up to and including 0.4.0 published with no `rust-version` in their
manifests, so crates.io and docs.rs show no MSRV for them and cargo cannot
warn an old toolchain before it fails to compile. Published versions are
immutable; this release is the first to carry the metadata.

## [0.4.0] — 2026-08-14

Minor release focused on **memory and PostScript conformance**. `restore`
now reclaims local VM instead of only reverting values, several
long-standing PLRM 3.7.2/3.7.3 violations in the interpreter's own writes
are fixed, and a 6384-file PostScript corpus sweep drove the job-abort
count from 1158 to 147 — of which 116 fail identically in Ghostscript,
leaving 31 that are genuinely ours.

This is a `0.x` minor bump. No public API was removed; `Context` gained
fields, which is source-breaking only for code constructing one
literally (it has no public constructor other than `Context::new`).

### Highlights

- **`restore` reclaims local VM.** Allocations made above a `save`'s
  high-water mark are released rather than left resident. A
  save/restore loop that peaked at 2108 MB now peaks at 74 MB.
- **`restore` actually reverts what it is supposed to.** Several
  interpreter-internal writes bypassed copy-on-write, so `restore` had
  no backup to revert to: `defineresource`, `FontDirectory`, `reverse`,
  `execstack` and `dictstack`. This was a live PLRM 3.7.3 violation, not
  a theoretical one.
- **Global/local VM enforcement is no longer silently disabled.**
  `.error` did not restore `setglobal`, so any caught error left the
  interpreter in whatever VM mode the failing code had set.
- **Eleven interpreter defects found by a 6384-file corpus sweep**, each
  A/B'd against the previous sweep with no regressions: procedure data
  sources, the Pattern colour space, `bind` on nested procedures,
  array-form colour spaces, `cvi`/`cvr` string conversion, CIDFontType 0
  `StartData`, 16-bit image samples, EOI-less JPEG, `shareddict`/`scheck`,
  self-registering resource files, `rectclip`, `cshow`, and `charpath` on
  Type 3 fonts.

### Added

- `charpath` support for Type 3 fonts: the glyph procedure runs without
  marking the page and the paths it would have painted become part of
  the current path.
- The `Pattern` colour space — `setcolorspace`/`setcolor`/`currentcolor`
  with a pattern, including the uncoloured (PaintType 2) base-space form.
- `shareddict` and `scheck` in `systemdict`.
- 16 bits per component for `image` / `imagemask` / `colorimage`.
- `stet_core::vm_audit` and `--example audit_vm`: a machine check for
  dangling references and PLRM 3.7.2 global/local violations.
- PostScript corpus build and sweep tooling under `scripts/`.

### Fixed

- `restore` now releases local VM allocated above the save mark, and
  copy-on-writes the dictionaries and arrays it is required to revert.
- Every allocation is stamped with its save level and VM mode, so
  `restore` can tell a surviving reference from a dangling one and raise
  `invalidrestore` when PLRM requires it.
- `.error` restores the VM allocation mode; page-device arrays are
  allocated in the page device's own VM and deep-copied on promotion.
- `filter` accepts procedure data sources everywhere, runs them when the
  data is read rather than at `filter` time, and honours SubFileDecode's
  EOD semantics.
- `bind` marks nested procedures read-only per PLRM, and terminates on
  cyclic procedure graphs.
- `setcolorspace` accepts array-form base and alternate colour spaces.
- `cvi` and `cvr` convert strings through the scanner, as PLRM specifies.
- `CIDInit`'s `StartData` consumes its charstring blob instead of
  leaving it to be scanned as tokens.
- DCTDecode accepts a JPEG stream that ends before its EOI marker.
- Resource files that register themselves are loaded once, through a
  shared `.LoadResource`, so `composefont` can find a CMap on disk.
- `rectclip` takes every rectangle in a multi-rectangle argument, and
  accepts an empty array.
- `cshow` hands its procedure the character code, not the CID.
- CIE decode tables are memoised, and 8-bit image samples are no longer
  copied in `unpack_samples` — together these took the corpus from 24
  out-of-memory jobs to none.

## [0.3.0] — 2026-08-12

Minor release adding **PDF→PDF round-trip** through the PDF output
device. A PDF parsed by `stet-pdf-reader` into the display list can now
be re-emitted as PDF with its prepress semantics preserved — spot
(Separation/DeviceN) colors, ICCBased spaces, overprint, soft masks,
transparency groups, optional-content layers, and `/OutputIntents` all
survive the round-trip rather than collapsing to flat process color.

This is a `0.x` minor bump. The document-structure IR moved from
`stet-core` into `stet-graphics` (still re-exported by `stet-core`), so
code that reaches those types through `stet-core` is unaffected.

### Highlights

- **PDF→PDF round-trip** — `--device pdf` on a PDF input now routes
  through `PdfDocument` → `PdfDevice`, so a PDF can be read to the
  display list and written back out as PDF (previously only PS/EPS
  input reached `PdfDevice`).
- **Prepress color preserved** — Separation/DeviceN spot colors (and
  their base spaces, with DeviceGray promotion), ICCBased fill/stroke
  spaces, and ICCBased bases inside Indexed image spaces all round-trip;
  `/Catalog /OutputIntents` is carried through so the CMYK-driving ICC
  profile is retained.
- **Overprint preserved** — `/OP`/`/op` forced on the first paint of
  each content stream, `/OPM` carried through the display list, and
  overprint state emitted for Image and Shading paints.
- **Transparency & layers emitted from the display list** —
  `DisplayElement::Group` as a Form XObject, `SoftMasked` with per-paint
  alpha/blend, and `DisplayElement::OcgGroup` with `/OCProperties`
  optional-content groups.

### Added

- PDF output: Separation/DeviceN spot color + base round-trip,
  Separation/DeviceN shadings and spot imagemasks, and CMYK imagemask
  fill preservation.
- PDF output: ICCBased fill/stroke color-space round-trip and ICCBased
  base preservation inside Indexed image color spaces.
- PDF output: `/Catalog /OutputIntents` round-trip through PDF→PDF.
- PDF output: `Group` → Form XObject, `SoftMasked` + per-paint
  alpha/blend, `OcgGroup` → `/OCProperties`, per-paint alpha on the
  Image and Shading writer arms, overprint state on Image/Shading, and
  `/OPM` round-trip.

### Changed

- Document-structure IR lifted from `stet-core` into `stet-graphics`
  (re-exported by `stet-core`).
- PDF writer: graphics-state tracker restored across `q`/`Q`
  boundaries; replayed clips collapsed so a round-trip no longer grows
  the display list; implicit page-box clip skipped on PDF→PDF.
- `stet-pdf-reader`: spot tint-transform table cached per content
  stream.
- README: added a Commercial Support section.

### Fixed

- Removed a dead `emit_fill_color_rgb` helper, superseded by the
  DeviceColor-aware imagemask fill path (cleared a `dead_code` warning).

### Crates published at 0.3.0

`stet`, `stet-cli`, `stet-fonts`, `stet-graphics`, `stet-core`,
`stet-ops`, `stet-engine`, `stet-render`, `stet-viewer`,
`stet-pdf-reader`, `stet-pdf`. The vendored `stet-tiny-skia` /
`stet-tiny-skia-path` forks remain at `0.11.4`. `stet-wasm` remains at
`0.1.1` (excluded from crates.io, independent cadence).

## [0.2.1] — 2026-05-09

Patch release focused on PDF/X CMYK rendering correctness against the
[Ghent PDF Output Suite](https://gwg.org/pdf-output-suite/) (GWG)
test corpus. Fixes a family of bugs where ICCBased / Lab / DeviceN
fills, images, and transparency groups didn't round-trip through the
document's `/OutputIntents` profile correctly, producing visible "X"
markers in calibration swatches that should render uniform.

This is an **additive, non-breaking** release. Cargo will auto-bump
`stet = "0.2"` to `0.2.1`; downstream code does not need to change.
New public API on `stet-graphics::IccCache` and a new
`rendering_intent: u8` field on `stet-graphics::ImageParams` are
documented under "Added" below.

### Highlights

- **GWG 13.3** — ICCBased RGB paints with `/OP true` no longer route
  into the custom-spot overprint path; per PDF 1.7 §11.7.4.5 they
  paint as if `/OP` were false.
- **GWG 16.1** — per-intent PDF/X proofing chain (`source A2B → PCS
  → OI B2A → CMYK`) is built for every registered ICCBased RGB
  profile, threaded through `op_ri` / ExtGState `/RI`.
- **GWG 16.4** — transparency groups with no `/CS` (inherit) now
  resolve correctly to the parent's CMYK compositing space when
  the parent is a `/CS DeviceCMYK` group.
- **GWG 17.2** — ICCBased images now go through the proofing chain
  via `convert_image_8bit_with_intent` (was bypassing the
  OutputIntent roundtrip and rendering via direct source→sRGB).
- **GWG 22.1** — Lab fills populate `DeviceColor::native_cmyk` via a
  direct `Lab → PCS → OI B2A → CMYK` chain (matches Adobe ACE),
  and the OutputIntent install path pre-warms the sRGB→CMYK
  reverse transform so the parallel CMYK buffer never falls back
  to the PLRM `(1−r, 1−g, 1−b, 0)` formula.
- **WASM viewer** — `open_pdf` now applies the document's
  OutputIntent before storing the cached state, so PDF/X documents
  render in the browser the same way they do in the CLI.

### Added — public API (additive, non-breaking)

`stet-graphics`:

- `IccCache::convert_to_oi_cmyk(hash, components, intent)` — run an
  RGB ICC color through the proofing chain at the given intent and
  return the intermediate OutputIntent CMYK.
- `IccCache::convert_lab_to_oi_cmyk(l, a, b, intent)` — direct
  `Lab → OI CMYK` via the OI's per-intent B2A LUT.
- `IccCache::convert_image_8bit_with_intent(hash, samples,
  pixel_count, intent)` — bulk image conversion with explicit
  rendering intent.
- `IccCache::convert_color_with_intent` and
  `convert_color_readonly_with_intent` — per-intent single-color
  conversion.
- `IccCache::prepare_lab_to_oi_cmyk()` — pre-build per-intent
  Lab→OI samplers; pair with `prepare_reverse_cmyk()`.
- `IccCache::intent_from_pdf_byte(b: u8)` — map PDF rendering-intent
  bytes (`0..3`) to `IccRenderingIntent`.
- `pub use moxcms::RenderingIntent as IccRenderingIntent`.
- `pub struct LabToCmykSampler` (in `icc::perceptual`) with
  `pub fn sample_pdf_lab(l, a, b)`.
- New field `ImageParams::rendering_intent: u8`. Default is `0`
  (Perceptual). Per the documented "be a reader, not a writer"
  policy for param structs (CLAUDE.md), this is additive and not
  treated as a SemVer break.

`stet-pdf-reader`:

- `PdfDocument::apply_output_intent_as_default_cmyk()` now also
  pre-warms the sRGB→CMYK reverse and per-intent Lab→OI samplers
  in addition to its previous behaviour. No signature change.
- Image XObjects with `/Intent` now propagate the per-image
  rendering intent into `ImageParams.rendering_intent`, overriding
  the gstate `/RI` per ISO 32000 §11.3.4.

`stet-render`:

- `build_icc_cache_for_list` now also pre-warms the per-intent
  Lab→OI samplers when proofing is enabled.

### Fixed

- DeviceGray painted in a PDF/X DeviceCMYK page group now routes
  through the K plate (matches DeviceCMYK 0/0/0/(1−g) byte-for-byte).
- DeviceN images with a non-CMYK alternate space go through the
  overprint path so process plates aren't disturbed.
- Paired `/OP true /op true` ExtGStates are now treated as a
  "strict overprint" signal (matches Adobe Illustrator's emit).
- The custom-spot overprint dispatch and the parallel CMYK buffer's
  `is_custom_spot` heuristic both now require
  `process_cmyk.is_some()` so proofing-chain ICCBased RGB stays out.

### Crates published at 0.2.1

`stet`, `stet-cli`, `stet-fonts`, `stet-graphics`, `stet-core`,
`stet-ops`, `stet-engine`, `stet-render`, `stet-viewer`,
`stet-pdf-reader`, `stet-pdf`. The vendored `stet-tiny-skia` /
`stet-tiny-skia-path` forks remain at `0.11.4`. `stet-wasm` is
excluded from crates.io and bumped to `0.1.1` independently.

## [0.2.0] — 2026-05-01

This release lands a substantial expansion of the `stet-pdf-reader`
structural API, the PDF imaging-extension operators (transparency,
soft masks, optional content), and the `pdfmark` PostScript-to-PDF
authoring bridge. Several public match-surface enums are now
`#[non_exhaustive]` to lock in additive evolution — the breaking
changes are deliberate and documented per-crate below.

### ⚠ Breaking changes

This is a **breaking release**. Cargo treats the `0.1 → 0.2` bump as
incompatible (per the SemVer rules for `0.x`), so existing users
pinned at `stet = "0.1"` won't be auto-upgraded.

The breaking surface is concentrated in two places:

1. **`#[non_exhaustive]` markers** were added to ~40 public
   match-surface enums across `stet-graphics`, `stet-core`, and
   `stet-pdf-reader`. Any downstream `match` over `DisplayElement`,
   `PsError`, `Destination`, `AnnotationKind`, the various pdfmark
   record enums, etc. now requires a `_ => { ... }` wildcard arm.
   See the "Changed — public API breaking changes" subsection below
   for the complete list.

2. **`stet-pdf` no longer emits PDF/X-3 OutputIntents.** PDF output
   is now plain PDF 1.7. `PdfDevice::set_output_profile()` is
   `#[deprecated]` as a no-op; existing call sites compile but stop
   producing the (previously broken) PDF/X-3 conformance label.

For a typical downstream renderer that pattern-matches on
`DisplayElement`, the migration is one wildcard arm per `match`
site:

```diff
 match element {
     DisplayElement::Fill { .. } => { /* … */ }
     DisplayElement::Stroke { .. } => { /* … */ }
     DisplayElement::Image { .. } => { /* … */ }
+    _ => { /* fall through; new variants in 0.2.x are additive */ }
 }
```

The `#[non_exhaustive]` ratchet is intentional: it makes future
variant additions non-breaking, so 0.2.x → 0.3.x will be smaller.

### Added — `stet-pdf-reader` structural API

A read-only structural-content API for PDF inspection and tooling.
Every accessor parses lazily on first call and caches its result.

- `metadata()` — `/Info` dict (title, author, dates, …) and the
  catalog's `/Metadata` XMP stream.
- `viewer_preferences()` — page layout, page mode, print preferences,
  and reading direction hints.
- `outline()` — bookmark tree as `OutlineItem`s with
  destination/action resolution.
- `destinations()`, `resolve_named_destination(name)` — named
  destination table merged from `/Catalog /Dests` (legacy) and the
  `/Names /Dests` name tree.
- `page_annotations(page)` — typed `Annotation` list with
  destination/action resolution.
- `form()`, `form_fields()` — AcroForm field tree (text, choice,
  button, signature) with widget cross-references.
- `page_boxes(page)` — MediaBox / CropBox / BleedBox / TrimBox /
  ArtBox.
- `embedded_files()`, `embedded_file_bytes(name)` — `/EmbeddedFiles`
  name-tree walker.
- `layers()`, `layer(ocg_id)`, `configurations()`,
  `default_configuration()`, `layer_tree()`, `layer_set_for(intent)`
  — Optional Content Group (OCG) metadata, hierarchy, render-intent
  rules, and a runtime `LayerSet` for visibility overrides.
- `parse_warnings()` — diagnostic sink for non-fatal parse issues
  (broken outlines, bad name trees, malformed `/VE` expressions, …).
- New `stet inspect <file.pdf>` CLI subcommand surfaces the structural
  API at the command line.

See `docs/PDF-READER-API.md` and `docs/PDF-LAYERS.md` for full
references.

### Added — PDF imaging extensions

Display-list-level support for the PDF transparency and optional-content
imaging models, layered on top of the PostScript interpreter.

- **Alpha and blend modes**: `setblendmode`, `setfillalpha`,
  `setstrokealpha`, `setalphaisshape`. All 16 PDF blend modes.
- **Transparency groups**: `begintransparencygroup` /
  `endtransparencygroup` with `Knockout`, `Isolated`, and group
  colour space (`DeviceGray` / `DeviceRGB` / `DeviceCMYK` / ICC).
- **Soft masks**: `begintransparencymaskgroup` /
  `endtransparencymaskgroup` with `Alpha` and `Luminosity` subtypes,
  transfer functions, and backdrop-colour handling.
- **Optional Content (OCG)**: `setocg` / `endocg` operators wrap
  display-list content in `OcgGroup` elements with
  `OcgVisibility::Single` / `Membership` / `Expression` predicates.
  `LayerSet` (in `stet-graphics`) is the consumer's per-render override
  map; `render_page_to_rgba_with_layers` honours it.
- **Filters**: `JBIG2Decode` and `JPXDecode` for embedded image
  streams.

See `docs/PDF-EXTENSIONS.md` for the full reference and
`docs/PDF-LAYERS.md` for the runtime layer-visibility model.

### Added — `pdfmark` PostScript-to-PDF authoring

`pdfmark` operator dispatch in `stet-ops` (gated behind
`register_pdf_authoring_ops` so it's only visible to systemdict on the
PDF output path) plus matching emitters in `stet-pdf`. Five phases of
authoring support:

- `/DOCINFO` — document info dictionary (title, author, subject,
  keywords, creator, producer, dates, trapped).
- `/OUT` — outline (bookmark) tree authoring with destination /
  action targets.
- `/ANN` — Link, Text, FreeText annotations.
- `/DEST`, `/PAGE`, `/PAGES` — named destinations and per-page-box
  overrides.
- `/VIEWERPREFERENCES`, `/Metadata` — viewer preferences and
  document-level XMP metadata.
- `/Widget` and `/FORM` — AcroForm widget annotations and field-tree
  emission.
- `/EMBED`, JavaScript / Named actions, page-level `/AA` triggers.

See `docs/PDFMARK-AUTHORING.md` for the full reference.

### Added — colour management

- **Hand-rolled colorimetric A2B1 CLUT sampler**
  (`stet-graphics::icc::perceptual`). moxcms 0.8's `create_transform`
  pipeline over-saturates CMYK→sRGB output relative to lcms2 / Acrobat
  / Ghostscript on midtone colours; this module bypasses it for v2
  `lut16Type` CMYK profiles and matches lcms2 RelCol output to ±1 RGB
  level on a 17⁴ sweep against ISO Coated v2 300% (ECI). Out-of-gamut
  colours clip to the sRGB boundary (matching lcms2 / GS) so pure
  process primaries remain saturated. BPC is calibrated against the
  sampler's own (1, 1, 1, 1) output so K-heavy CMYK lands at the
  correct darkness. Profiles whose tables are mAB / mft1 fall back
  to the moxcms-driven bake.
- Soft-mask CMYK-domain blend gate widened to accept Group-wrapped
  flat CMYK fills (GWG 16.11 "Gradient Feather"). The GWG 16.10
  outer-glow protection still rejects on the inner Fill's blend-mode
  check.

### Changed — public API breaking changes

These match-surface enums are now `#[non_exhaustive]` so adding
variants is non-breaking for any consumer that includes a `_ =>` arm.
Existing consumers must add wildcard arms (or update their match
expressions) to keep building.

- `stet-graphics`: `DisplayElement`, `ImageColorSpace`,
  `ShadingColorSpace`, `SpotColorSpace`, `LineCap`, `LineJoin`,
  `FillRule`.
- `stet-core`: `PsError`, `FilterKind`, `RleState`.
- `stet-core::pdfmark`: `PdfMarkRecord`, `AnnotationSubtype`,
  `AnnotationTarget`, `OutlineDestination`, `OutlineAction`,
  `GoToTarget`, `ViewSpec`, `FieldType`, `FieldValue`, `DocDate`,
  `TrappedState`, `TzSign`, `LinkHighlight`, `TextAnnotationIcon`,
  `PageOverrideScope`.
- `stet-pdf-reader`: `PdfError`, `Destination`, `ViewSpec`, `Action`,
  `AnnotationDate`, `AnnotationKind`, `AnnotationColor`,
  `AnnotationKindData`, `FieldKind`, `ButtonType`, `FieldValue`,
  `TrappedFlag`, `PageLayout`, `PageMode`, `ReadingDirection`,
  `PrintScaling`, `Duplex`, `AfRelationship`, `ParsePhase`,
  `LocationHint`, `Severity`, `RenderIntent`, `LayerIntent`,
  `UsageState`, `PageElementSubtype`, `LayerTreeNode`, `BaseState`,
  `ListMode`, `AutoStateEvent`.

Param **structs** (`FillParams`, `StrokeParams`, `ImageParams`, the
pdfmark record structs, `Annotation`, `FormField`, `Layer`, etc.) are
**not** marked `#[non_exhaustive]` — adding fields lands additively
and consumers should pattern-match with `..` for forward
compatibility.

A `scripts/check-non-exhaustive.sh` audit runs in the local pre-push
hook; new public enums in the listed files must either carry the
marker or be allow-listed with a one-line justification. See the
"Stable extension points" section of CLAUDE.md and the per-doc
"Stability" sections of `docs/DISPLAY-LIST.md`,
`docs/PDF-READER-API.md`, and `docs/PDFMARK-AUTHORING.md`.

### Changed — other

- **`stet-pdf`**: removed the PDF/X-3 OutputIntent emission. The writer
  was emitting soft-mask transparency (prohibited by PDF/X-3) while
  labelling output as `PDF/X-3:2003` — a conformance conflict any
  preflight tool would flag. PDF output is now plain PDF 1.7 with no
  PDF/X conformance claim. A correct PDF/X-4 implementation is
  planned.
- **`stet-pdf`**: `PdfDevice::set_output_profile()` is `#[deprecated]`
  as a no-op. Retained for forward API compatibility with the planned
  PDF/X-4 work.
- **`stet-cli`**: `--width` / `--height` flags for PDF input override
  the page's MediaBox at render time.

### Added — documentation

- `docs/PDF-READER-API.md` — full reference for the structural API.
- `docs/PDF-LAYERS.md` — full reference for the OCG / layer API.
- `docs/PDF-EXTENSIONS.md` — full reference for the imaging extension
  operators and the JBIG2 / JPX filters.
- `docs/PDFMARK-AUTHORING.md` — full reference for the pdfmark
  authoring bridge.
- New **Rendering Correctness** section in the root README covering
  seam-free rendering on adjacent clipped regions and full overprint
  simulation.

## [0.1.2] — 2026-04-20

Backfilled 2026-08-27. This release was tagged and published but never written
up, which `scripts/check-tags.sh` caught when it began requiring a CHANGELOG
entry for every `vX.Y.Z` tag. Only `stet` and `stet-cli` were bumped; the
workspace version stayed at 0.1.0, which is why no other crate carries a 0.1.2.

### Fixed

- **`stet-cli` 0.1.0 and 0.1.1 shipped without embedded-resource
  registration** and were yanked from crates.io. The `stet` binary fell back
  to a PNG-writing rasterizer whenever a PostScript file was opened in the
  interactive viewer. 0.1.2 is self-contained; users of the earlier versions
  needed `cargo install stet-cli --force`. The `stet` library crate, used via
  `Interpreter`, was never affected.
- The root `resources/` tree was retired in favour of crate-local trees, then
  partially restored when `stet-cli` turned out to still read it at runtime;
  `stet-wasm` was pointed at the crate-local tree in the same pass.

There was no `v0.1.1` tag.

## [0.1.0] — 2026-04-18

Initial public release.

### PostScript interpreter

- Level 3 interpreter with ~320 operators covering stack, math, type,
  dict, array, string, control, file, graphics state, path construction,
  painting, clipping, colour, font, show, image, halftone/transfer,
  pattern/device, resource, and param categories.
- Arena + entity-indirection memory model with full save/restore (COW).
- Dual VM (local/global) with unified stores and `vm_alloc_mode`.
- Name interning via `NameTable`; dict version cache for O(1) name
  resolution on the hot path.
- Full Type 1, CFF/Type 2, Type 3, TrueType, and Type 42 (CID) font
  support with URW substitutions for the 35 standard PostScript fonts.
- Eexec, ASCIIHex, ASCII85, RLE, Flate, LZW, DCT, SubFile, and their
  encode counterparts as streaming filters.
- CIE-based colour spaces (A/ABC/DEF/DEFG) and ICC-based via moxcms.
- Smooth shading types 1–7 (function, axial, radial, triangle meshes,
  Coons/tensor patches) with native PS function evaluation.

### PDF reader (`stet-pdf-reader`)

- Self-contained PDF parser: xref (including xref streams), decryption
  (RC4/AES), object-stream decompression, page tree, resource
  resolution.
- Content-stream interpreter producing the same `DisplayList` type the
  PostScript interpreter produces — **no dependency on `stet-core`**.
- Transparency groups, soft masks (alpha & luminosity), tiling
  patterns, shadings 1–7.
- All standard stream filters including Flate (with PNG predictors),
  LZW, DCT (two backends), CCITT, JBIG2, JPEG 2000, ASCII85, ASCIIHex.
- Optional Content Groups (OCG) captured in the display list for future
  layer toggling.
- PDF OutputIntent profile honoured by default for PDF/X documents.
- CJK CMap loading (poppler-data / `STET_CMAP_DIR`).

### Rendering (`stet-render`)

- tiny-skia–based rasterizer (vendored as `stet-tiny-skia`) producing
  RGBA output.
- Banded rendering sized to L2 cache; rayon-parallel band processing.
- Clip fast path with rect detection, mask caching, and spare mask
  recycling.
- Viewport rendering: render any rectangular region of a display list
  at any zoom without re-interpreting the source.
- ICC-aware CMYK path with black-point compensation and per-pixel
  consistency checks for transparency-group blending.
- Overprint simulation (OPM 0/1), including strict OPM-1 "preserve
  zero components" semantics.
- Hairline and stroke-adjust handling for thin lines.

### PDF output (`stet-pdf`)

- Display list → PDF with embedded fonts (Type 1, TrueType, CFF),
  image compression, shadings, and transparency groups.
- Preserves native CMYK and spot colour spaces (Separation, DeviceN)
  without lossy RGB round-tripping.
- Pre-sampled transfer, halftone, and black-generation/UCR tables
  carried per paint element.
- Print-workflow quality output suitable for pre-press.

### Viewer & frontends

- `stet-viewer`: egui desktop viewer with pan/zoom, minimap,
  multi-page navigation, and drag-and-drop.
- On-demand viewport rendering: zoom/pan without re-interpretation.
- WASM frontend (`stet-wasm`, excluded from the main workspace):
  browser-side PDF viewer with viewport rendering and SIMD-enabled
  tiny-skia.

### Public library API (`stet` facade)

- `Interpreter::new()` / `Interpreter::builder()` for batteries-included
  PostScript rendering.
- `render()` → RGBA pages, `render_to_display_list()` → display lists,
  `render_to_pdf()` → PDF bytes, `exec()` → side-effects only.
- All 53 resources (fonts, encodings, CMaps, ICC profile) embedded in
  the binary via `include_bytes!`.
- Example programs: `render_ps`, `render_pdf`, `display_list`.

### Workspace

- 13 crates under Apache-2.0 OR MIT, plus two vendored tiny-skia forks
  (`stet-tiny-skia`, `stet-tiny-skia-path`) under BSD-3-Clause.
- `stet-pdf-reader` is intentionally independent of `stet-core` — it
  can be used as a standalone PDF parser/renderer without pulling in
  the PostScript VM.

[0.5.0]: https://github.com/AndyCappDev/stet/compare/v0.4.1...v0.5.0
[0.2.0]: https://github.com/AndyCappDev/stet/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/AndyCappDev/stet/releases/tag/v0.1.0
