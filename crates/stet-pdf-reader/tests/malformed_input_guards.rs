// Regression tests for hostile or malformed PDF input.
//
// Three families, all found by the same audit: unbounded recursion, unbounded
// arithmetic on file-supplied integers, and unbounded allocation from
// file-supplied counts.
//
// Several of these abort the process when they regress rather than failing
// cleanly: a stack overflow is a `SIGSEGV`-backed abort, and an oversized
// `Vec` reservation aborts on allocation failure. Neither can be contained by
// `catch_unwind`, so a regression takes the whole test binary down instead of
// reporting one failed test. That is the intended signal.
//
// The bar is uniform: parsing and rendering must *return*, in bounded time,
// with or without an error. Except where a test asserts otherwise, nothing
// here asserts what gets drawn.

use stet_pdf_reader::PdfDocument;

/// Assemble a PDF from `(object number, body)` pairs with a correct xref.
fn build_pdf(objs: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = std::collections::BTreeMap::new();
    for (num, body) in objs {
        offsets.insert(*num, out.len());
        out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    let max = offsets.keys().copied().max().unwrap_or(0) + 1;
    out.extend_from_slice(format!("xref\n0 {max}\n0000000000 65535 f \n").as_bytes());
    for i in 1..max {
        let off = offsets.get(&i).copied().unwrap_or(0);
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<</Size {max}/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    out
}

fn stream_obj(body: &[u8]) -> Vec<u8> {
    let mut v = format!("<</Length {}>>\nstream\n", body.len()).into_bytes();
    v.extend_from_slice(body);
    v.extend_from_slice(b"endstream");
    v
}

/// A one-page document whose page dictionary is spliced in from `page_extra`,
/// carrying `contents` as its content stream plus any extra objects.
fn one_page_doc(page_extra: &[u8], contents: &[u8], extra: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut objs: Vec<(u32, Vec<u8>)> = vec![
        (1, b"<</Type/Catalog/Pages 2 0 R>>".to_vec()),
        (2, b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec()),
        (3, {
            let mut d = b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R".to_vec();
            d.extend_from_slice(page_extra);
            d.extend_from_slice(b">>");
            d
        }),
        (4, stream_obj(contents)),
    ];
    objs.extend_from_slice(extra);
    build_pdf(&objs)
}

/// Load, then walk every page. Returns without asserting on success: a
/// hostile file is allowed to fail, it just is not allowed to abort.
fn load_and_render(data: &[u8]) {
    if let Ok(doc) = PdfDocument::from_bytes(data) {
        for page in 0..doc.page_count() {
            let _ = doc.render_page(page, 72.0);
        }
    }
}

/// Deeply nested arrays in an object body — the shape from the `lopdf`
/// advisory RUSTSEC-2026-0187 and hayro #1347.
#[test]
fn deeply_nested_arrays_do_not_overflow_the_stack() {
    const DEPTH: usize = 200_000;
    let mut junk = b"[".repeat(DEPTH);
    junk.extend_from_slice(&b"]".repeat(DEPTH));

    let mut catalog = b"<</Type/Catalog/Pages 2 0 R/Junk ".to_vec();
    catalog.extend_from_slice(&junk);
    catalog.extend_from_slice(b">>");

    load_and_render(&build_pdf(&[
        (1, catalog),
        (2, b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec()),
        (
            3,
            b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]>>".to_vec(),
        ),
    ]));
}

/// The same, built from dictionaries rather than arrays — `parse_dict_body`
/// and `parse_object_from_token` are mutually recursive, so both directions
/// need the cap.
#[test]
fn deeply_nested_dictionaries_do_not_overflow_the_stack() {
    const DEPTH: usize = 200_000;
    let mut junk = b"<</A ".repeat(DEPTH);
    junk.extend_from_slice(b"0");
    junk.extend_from_slice(&b">>".repeat(DEPTH));

    let mut catalog = b"<</Type/Catalog/Pages 2 0 R/Junk ".to_vec();
    catalog.extend_from_slice(&junk);
    catalog.extend_from_slice(b">>");

    load_and_render(&build_pdf(&[
        (1, catalog),
        (2, b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec()),
        (
            3,
            b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]>>".to_vec(),
        ),
    ]));
}

/// Content streams use a separate operand parser (`parse_inline_array`) that
/// needed its own cap.
#[test]
fn deeply_nested_content_stream_array_does_not_overflow_the_stack() {
    const DEPTH: usize = 200_000;
    let mut cs = b"[".repeat(DEPTH);
    cs.extend_from_slice(&b"]".repeat(DEPTH));
    cs.extend_from_slice(b" TJ\n");

    load_and_render(&one_page_doc(b"", &cs, &[]));
}

/// Type 4 (PostScript calculator) functions recurse once per `{` body.
#[test]
fn deeply_nested_calculator_function_does_not_overflow_the_stack() {
    const DEPTH: usize = 200_000;
    let mut code = b"{".to_vec();
    code.extend_from_slice(&b"{".repeat(DEPTH));
    code.extend_from_slice(&b"}".repeat(DEPTH));
    code.extend_from_slice(b" }");

    load_and_render(&one_page_doc(
        b"/Resources<</Shading<</S1 5 0 R>>>>",
        b"/S1 sh\n",
        &[
            (
                5,
                b"<</ShadingType 2/ColorSpace/DeviceGray/Coords[0 0 100 100]/Function 6 0 R>>"
                    .to_vec(),
            ),
            (6, {
                let mut v = format!(
                    "<</FunctionType 4/Domain[0 1]/Range[0 1]/Length {}>>\nstream\n",
                    code.len()
                )
                .into_bytes();
                v.extend_from_slice(&code);
                v.extend_from_slice(b"\nendstream");
                v
            }),
        ],
    ));
}

/// A page showing text in a composite font whose `/Encoding` is the CMap
/// stream `encoding` and whose `/ToUnicode` is the CMap stream `to_unicode`.
fn type0_font_doc(encoding: &[u8], to_unicode: &[u8]) -> Vec<u8> {
    one_page_doc(
        b"/Resources<</Font<</F1 5 0 R>>>>",
        b"BT /F1 12 Tf 10 50 Td <00410042> Tj ET\n",
        &[
            (
                5,
                b"<</Type/Font/Subtype/Type0/BaseFont/X/Encoding 7 0 R\
                  /DescendantFonts[6 0 R]/ToUnicode 8 0 R>>"
                    .to_vec(),
            ),
            (
                6,
                b"<</Type/Font/Subtype/CIDFontType2/BaseFont/X\
                  /CIDSystemInfo<</Registry(Adobe)/Ordering(Identity)/Supplement 0>>\
                  /FontDescriptor 9 0 R/DW 1000>>"
                    .to_vec(),
            ),
            (7, stream_obj(encoding)),
            (8, stream_obj(to_unicode)),
            (
                9,
                b"<</Type/FontDescriptor/FontName/X/Flags 4/FontBBox[0 0 1000 1000]\
                  /ItalicAngle 0/Ascent 800/Descent -200/CapHeight 700/StemV 80>>"
                    .to_vec(),
            ),
        ],
    )
}

const IDENTITY_CMAP: &[u8] = b"1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
    1 begincidrange\n<0000> <FFFF> 0\nendcidrange\n";

/// CMap streams are read as text, lossily, so a byte that is not UTF-8
/// becomes a three-byte replacement character. A hex string holding some
/// was then cut at a fixed byte offset, inside a character: a panic in
/// every build. Found by the fuzzer in a `/ToUnicode` stream.
#[test]
fn non_utf8_bytes_in_a_tounicode_hex_string_do_not_panic() {
    for dst in [&b"\xff\xff\xff"[..], b"0\xff\xff", b"00\xe9\xe9", b"\xff"] {
        let mut cmap = b"1 beginbfchar\n<0041> <".to_vec();
        cmap.extend_from_slice(dst);
        cmap.extend_from_slice(b">\nendbfchar\n1 beginbfrange\n<0042> <0043> <");
        cmap.extend_from_slice(dst);
        cmap.extend_from_slice(b">\nendbfrange\n1 beginbfrange\n<0044> <0045> [<");
        cmap.extend_from_slice(dst);
        cmap.extend_from_slice(b">]\nendbfrange\n");
        load_and_render(&type0_font_doc(IDENTITY_CMAP, &cmap));
    }
}

/// The same cut, two bytes at a time, in an embedded encoding CMap.
#[test]
fn non_utf8_bytes_in_an_encoding_cmap_hex_string_do_not_panic() {
    for hex in [&b"\xff"[..], b"0\xff", b"00\xff\xff", b"\xe9\xe9\xe9"] {
        // One range to a line: the parser reads the ranges from the
        // lines after the one ending in `begincodespacerange`.
        let mut cmap = b"1 begincodespacerange\n<".to_vec();
        cmap.extend_from_slice(hex);
        cmap.extend_from_slice(b"> <");
        cmap.extend_from_slice(hex);
        cmap.extend_from_slice(b">\nendcodespacerange\n1 begincidrange\n<");
        cmap.extend_from_slice(hex);
        cmap.extend_from_slice(b"> <");
        cmap.extend_from_slice(hex);
        cmap.extend_from_slice(b"> 0\nendcidrange\n1 begincidchar\n<");
        cmap.extend_from_slice(hex);
        cmap.extend_from_slice(b"> 5\nendcidchar\n");
        load_and_render(&type0_font_doc(&cmap, b""));
    }
}

/// A page whose one shading takes its colours from function object 6.
fn shading_with_function(function: Vec<u8>) -> Vec<u8> {
    one_page_doc(
        b"/Resources<</Shading<</S1 5 0 R>>>>",
        b"/S1 sh\n",
        &[
            (
                5,
                b"<</ShadingType 2/ColorSpace/DeviceGray/Coords[0 0 100 100]/Function 6 0 R>>"
                    .to_vec(),
            ),
            (6, function),
        ],
    )
}

/// A Type 0 (sampled) function with the given dictionary entries and 16
/// bytes of sample data.
fn sampled_fn(entries: &str) -> Vec<u8> {
    let mut v = format!("<</FunctionType 0 {entries}/Length 16>>\nstream\n").into_bytes();
    v.extend_from_slice(&[0x00, 0xff, 0x80, 0x40].repeat(4));
    v.extend_from_slice(b"\nendstream");
    v
}

/// A sampled function's table size is the product of its `/Size` entries
/// times its outputs, all file-supplied. Three entries of 65,535 asked for
/// 2.2e15 bytes in one reservation and aborted the process; one entry of
/// two billion, or `-1` read as unsigned, filled memory instead.
#[test]
fn sampled_function_table_is_bounded_by_its_data() {
    for entries in [
        "/Domain[0 1 0 1 0 1]/Range[0 1]/Size[65535 65535 65535]/BitsPerSample 8",
        "/Domain[0 1]/Range[0 1]/Size[2000000000]/BitsPerSample 8",
        "/Domain[0 1]/Range[0 1]/Size[-1]/BitsPerSample 8",
        "/Domain[0 1]/Range[0 1]/Size[4294967295]/BitsPerSample 1",
    ] {
        load_and_render(&shading_with_function(sampled_fn(entries)));
    }
}

/// `/Size` with no entry for an input, a zero entry, or an axis of a single
/// sample: each indexed out of bounds or subtracted below zero.
#[test]
fn sampled_function_with_degenerate_size_does_not_panic() {
    for entries in [
        "/Domain[0 1]/Range[0 1]/Size[]/BitsPerSample 8",
        "/Domain[0 1]/Range[0 1]/Size[0]/BitsPerSample 8",
        "/Domain[0 1]/Range[0 1]/Size[1]/BitsPerSample 8",
        "/Domain[0 1 0 1]/Range[0 1]/Size[4]/BitsPerSample 8",
        "/Domain[0 1 0 1]/Range[0 1]/Size[1 1]/BitsPerSample 8",
        "/Domain[0 1 0 1]/Range[0 1]/Size[2 2]/Encode[0 1]/BitsPerSample 8",
        "/Domain[]/Range[0 1]/Size[4]/BitsPerSample 8",
    ] {
        load_and_render(&shading_with_function(sampled_fn(entries)));
    }
}

/// `BitsPerSample` is a shift count: 64 overflows it, and zero or a negative
/// value divides every sample by zero.
#[test]
fn sampled_function_with_bad_bits_per_sample_does_not_panic() {
    for bps in ["64", "0", "-8", "3", "4294967304"] {
        load_and_render(&shading_with_function(sampled_fn(&format!(
            "/Domain[0 1]/Range[0 1]/Size[4]/BitsPerSample {bps}"
        ))));
    }
}

/// Evaluating a sampled function reads 2^m samples for m inputs, and its
/// table has at least 2^m entries: 28 inputs took 2 GB, 70 overflowed the
/// shift that counts the corners.
#[test]
fn sampled_function_with_too_many_inputs_is_refused() {
    for inputs in [28, 70] {
        load_and_render(&shading_with_function(sampled_fn(&format!(
            "/Domain[{}]/Range[0 1]/Size[{}]/BitsPerSample 8",
            "0 1 ".repeat(inputs),
            "2 ".repeat(inputs)
        ))));
    }
}

/// A calculator function has no loops, but `n copy` doubles the operand
/// stack, so 40 of them asked for 2^40 operands.
#[test]
fn calculator_function_cannot_grow_its_stack_without_limit() {
    let mut code = String::from("{ dup ");
    for k in 1..40 {
        code.push_str(&format!("{} copy ", 1u64 << k));
    }
    code.push('}');
    let mut v = format!(
        "<</FunctionType 4/Domain[0 1]/Range[0 1]/Length {}>>\nstream\n",
        code.len()
    )
    .into_bytes();
    v.extend_from_slice(code.as_bytes());
    v.extend_from_slice(b"\nendstream");
    load_and_render(&shading_with_function(v));
}

/// `idiv` and `mod` truncate their operands to integers first, so a divisor
/// of one half is a division by zero.
#[test]
fn calculator_function_dividing_by_a_fraction_does_not_panic() {
    for code in ["{ 0.5 idiv }", "{ 0.5 mod }", "{ 200 bitshift }", "{ pop }"] {
        let mut v = format!(
            "<</FunctionType 4/Domain[0 1]/Range[0 1 0 1]/Length {}>>\nstream\n",
            code.len()
        )
        .into_bytes();
        v.extend_from_slice(code.as_bytes());
        v.extend_from_slice(b"\nendstream");
        load_and_render(&shading_with_function(v));
    }
}

fn stitching_fn(functions: &[u8]) -> Vec<u8> {
    let mut v = b"<</FunctionType 3/Domain[0 1]/Range[0 1]/Functions".to_vec();
    v.extend_from_slice(functions);
    v.extend_from_slice(b"/Bounds[]/Encode[0 1]>>");
    v
}

fn shading_page(extra: Vec<(u32, Vec<u8>)>) -> Vec<u8> {
    let mut objs = vec![(
        5,
        b"<</ShadingType 2/ColorSpace/DeviceGray/Coords[0 0 100 100]/Function 6 0 R>>".to_vec(),
    )];
    objs.extend(extra);
    one_page_doc(b"/Resources<</Shading<</S1 5 0 R>>>>", b"/S1 sh\n", &objs)
}

/// A Type 3 stitching function listing itself in `/Functions`. This one is
/// worse than a depth bug: the recursion is infinite, so no file size is
/// needed and a depth cap alone would not be a correct fix — it needs cycle
/// detection.
#[test]
fn self_referential_stitching_function_does_not_overflow_the_stack() {
    load_and_render(&shading_page(vec![(6, stitching_fn(b"[6 0 R]"))]));
}

/// The same cycle spread over two objects, which a bare self-reference check
/// would miss.
#[test]
fn stitching_function_ring_does_not_overflow_the_stack() {
    load_and_render(&shading_page(vec![
        (6, stitching_fn(b"[7 0 R]")),
        (7, stitching_fn(b"[6 0 R]")),
    ]));
}

/// The cycle guard tracks the *current path*, not every object ever seen, so
/// naming one function twice in a single `/Functions` array stays legal.
/// Without the pop-on-exit this would be rejected as a false cycle.
#[test]
fn stitching_function_may_reference_one_child_twice() {
    let data = shading_page(vec![
        (
            6,
            b"<</FunctionType 3/Domain[0 1]/Range[0 1]/Functions[7 0 R 7 0 R]\
              /Bounds[0.5]/Encode[0 1 0 1]>>"
                .to_vec(),
        ),
        (
            7,
            b"<</FunctionType 2/Domain[0 1]/C0[0]/C1[1]/N 1>>".to_vec(),
        ),
    ]);

    let doc = PdfDocument::from_bytes(&data).expect("document should parse");
    let list = doc.render_page(0, 72.0).expect("page should render");
    assert!(
        !list.is_empty(),
        "a stitching function naming the same child twice is legal and must still draw"
    );
}

/// A Type 3 font whose CharProc shows its own glyph.
#[test]
fn self_referential_type3_glyph_does_not_overflow_the_stack() {
    let glyph = b"10 0 0 0 10 10 d1\nBT /F1 1 Tf (A) Tj ET\n";
    load_and_render(&one_page_doc(
        b"/Resources<</Font<</F1 5 0 R>>>>",
        b"BT /F1 12 Tf 10 50 Td (A) Tj ET\n",
        &[
            (
                5,
                b"<</Type/Font/Subtype/Type3/FontBBox[0 0 10 10]\
                  /FontMatrix[0.001 0 0 0.001 0 0]/CharProcs<</A 6 0 R>>\
                  /Encoding<</Type/Encoding/Differences[65/A]>>/FirstChar 65/LastChar 65\
                  /Widths[10]/Resources<</Font<</F1 5 0 R>>>>>>"
                    .to_vec(),
            ),
            (6, stream_obj(glyph)),
        ],
    ));
}

/// Two Type 3 fonts whose glyphs show each other.
#[test]
fn type3_glyph_ring_does_not_overflow_the_stack() {
    let t3 = |charproc: u32| -> Vec<u8> {
        format!(
            "<</Type/Font/Subtype/Type3/FontBBox[0 0 10 10]\
             /FontMatrix[0.001 0 0 0.001 0 0]/CharProcs<</A {charproc} 0 R>>\
             /Encoding<</Type/Encoding/Differences[65/A]>>/FirstChar 65/LastChar 65\
             /Widths[10]/Resources<</Font<</F1 5 0 R/F2 7 0 R>>>>>>"
        )
        .into_bytes()
    };
    load_and_render(&one_page_doc(
        b"/Resources<</Font<</F1 5 0 R/F2 7 0 R>>>>",
        b"BT /F1 12 Tf 10 50 Td (A) Tj ET\n",
        &[
            (5, t3(6)),
            (6, stream_obj(b"10 0 0 0 10 10 d1\nBT /F2 1 Tf (A) Tj ET\n")),
            (7, t3(8)),
            (8, stream_obj(b"10 0 0 0 10 10 d1\nBT /F1 1 Tf (A) Tj ET\n")),
        ],
    ));
}

/// A soft-mask group whose form re-selects the ExtGState that names it. The
/// mask form is interpreted directly rather than through the Form XObject
/// path, so it does not inherit that path's guard.
#[test]
fn self_referential_soft_mask_does_not_overflow_the_stack() {
    load_and_render(&one_page_doc(
        b"/Resources<</ExtGState<</G1 5 0 R>>/XObject<</X1 7 0 R>>>>",
        b"/G1 gs 0 0 100 100 re f\n",
        &[
            (
                5,
                b"<</Type/ExtGState/SMask<</S/Luminosity/G 7 0 R>>>>".to_vec(),
            ),
            (7, {
                let body = b"/G1 gs 0 0 100 100 re f\n";
                let mut v = format!(
                    "<</Type/XObject/Subtype/Form/BBox[0 0 100 100]\
                     /Group<</S/Transparency/CS/DeviceGray>>\
                     /Resources<</ExtGState<</G1 5 0 R>>>>/Length {}>>\nstream\n",
                    body.len()
                )
                .into_bytes();
                v.extend_from_slice(body);
                v.extend_from_slice(b"endstream");
                v
            }),
        ],
    ));
}

// === Image-dictionary integer validation ===================================
//
// `/Width`, `/Height`, and `/BitsPerComponent` are arbitrary file-supplied
// integers that every downstream buffer size and loop bound derives from.
// Before validation landed, `width * height` was computed in `u32` and
// wrapped: `65537 * 65536` is `2^32 + 65536`, so the product came back as
// 65536 — a buffer far smaller than the loops that fill it. In debug builds
// that is an "attempt to multiply with overflow" panic; in release it is a
// silently undersized allocation. Separately, the loop counts alone were a
// denial of service: these files spent 9-19 seconds in release.

/// Render a page and report whether any image element reached the display
/// list. An oversized image must be *dropped*, not drawn from a buffer whose
/// size disagrees with the loops that fill it.
fn renders_an_image(data: &[u8]) -> bool {
    use stet_graphics::display_list::DisplayElement;
    let Ok(doc) = PdfDocument::from_bytes(data) else {
        return false;
    };
    let Ok(list) = doc.render_page(0, 72.0) else {
        return false;
    };
    list.elements()
        .iter()
        .any(|e| matches!(e, DisplayElement::Image { .. }))
}

fn image_doc(width: &str, height: &str, bpc: &str, cs: &[u8]) -> Vec<u8> {
    // A tiny Flate payload — far smaller than the declared dimensions, which
    // is the point: the declared size drives allocation, not the actual data.
    let payload: &[u8] = &[
        0x78, 0x9c, 0x63, 0x60, 0x18, 0x05, 0xa3, 0x60, 0x14, 0x8c, 0x02, 0x08, 0x00, 0x00, 0x04,
        0x00, 0x00, 0x01,
    ];
    let mut xobj = format!(
        "<</Type/XObject/Subtype/Image/Width {width}/Height {height}\
         /BitsPerComponent {bpc}/ColorSpace "
    )
    .into_bytes();
    xobj.extend_from_slice(cs);
    xobj.extend_from_slice(
        format!("/Filter/FlateDecode/Length {}>>\nstream\n", payload.len()).as_bytes(),
    );
    xobj.extend_from_slice(payload);
    xobj.extend_from_slice(b"\nendstream");

    one_page_doc(
        b"/Resources<</XObject<</Im1 5 0 R>>>>",
        b"q 100 0 0 100 0 0 cm /Im1 Do Q\n",
        &[(5, xobj)],
    )
}

/// `width * height` overflowing `u32` to a *nonzero* remainder — the case
/// that yields an undersized buffer rather than an empty one.
#[test]
fn image_dimensions_that_overflow_u32_are_rejected() {
    assert!(
        !renders_an_image(&image_doc("65537", "65536", "8", b"/DeviceGray")),
        "65537 x 65536 overflows u32 to 65536; the image must be dropped"
    );
}

/// The same product landing exactly on `2^32`, i.e. wrapping to zero.
#[test]
fn image_dimensions_that_wrap_to_zero_are_rejected() {
    assert!(
        !renders_an_image(&image_doc("65536", "65536", "8", b"/DeviceGray")),
        "65536 x 65536 overflows u32 to 0; the image must be dropped"
    );
}

/// The Indexed path multiplies again when expanding palette indices.
#[test]
fn oversized_indexed_image_is_rejected() {
    assert!(
        !renders_an_image(&image_doc(
            "65537",
            "65536",
            "8",
            b"[/Indexed /DeviceRGB 1 <000000FFFFFF>]",
        )),
        "the Indexed expansion path must not receive an overflowing size"
    );
}

/// Sub-8 BPC reaches `expand_bits_to_bytes`, whose reservation is a
/// *three-way* product (`width * height * components`) and so overflows a
/// `u32` sooner than the two-way one.
#[test]
fn oversized_low_bpc_image_is_rejected() {
    assert!(
        !renders_an_image(&image_doc("65537", "65536", "4", b"/DeviceGray")),
        "the sub-8-bpc expansion path must not receive an overflowing size"
    );
}

/// `/Width` beyond `u32` used to be truncated by the `as u32` cast, turning
/// 4294967297 into a 1-pixel image rather than an error.
#[test]
fn image_dimension_beyond_u32_is_rejected_not_truncated() {
    assert!(
        !renders_an_image(&image_doc("4294967297", "4294967297", "8", b"/DeviceGray")),
        "4294967297 must be rejected, not truncated to a 1-pixel image"
    );
}

/// `/BitsPerComponent` reaches `1u32 << bpc`, which panics in debug builds
/// at 32 or more.
#[test]
fn out_of_range_bits_per_component_is_rejected() {
    assert!(
        !renders_an_image(&image_doc("8", "8", "99", b"/DeviceGray")),
        "/BitsPerComponent 99 reaches `1u32 << bpc` and must be rejected"
    );
}

/// Negative and zero dimensions must not become huge unsigned values.
#[test]
fn non_positive_image_dimensions_are_rejected() {
    assert!(!renders_an_image(&image_doc(
        "-1",
        "-1",
        "8",
        b"/DeviceGray"
    )));
    assert!(!renders_an_image(&image_doc("0", "0", "8", b"/DeviceGray")));
}

/// Prepress-scale images must be accepted.
///
/// The sample corpus tops out at 151M pixels, but that is a sample of
/// ordinary documents and is the wrong yardstick for a RIP: a 40x28 inch
/// press sheet at 600 dpi is 403M pixels, an A0 poster at 600 dpi is 558M,
/// and 60x40 inch grand format at 1200 dpi is 3.46G. An earlier cap of 400M
/// rejected all three. These are the sizes the bound has to clear.
#[test]
fn prepress_scale_image_dimensions_are_accepted() {
    for (label, w, h) in [
        ("40x28in press sheet @ 600dpi", 24_000, 16_800),
        ("A0 poster @ 600dpi", 19_800, 28_200),
        ("60x40in grand format @ 600dpi", 36_000, 24_000),
    ] {
        let data = image_doc(&w.to_string(), &h.to_string(), "8", b"/DeviceGray");
        // Not rendering these — allocating tens of gigabytes in a unit test is
        // not the point. What matters is that validation accepts the
        // dimensions rather than rejecting the image outright.
        assert!(
            PdfDocument::from_bytes(&data).is_ok(),
            "{label} ({w}x{h}) must not be rejected by the image size bounds"
        );
    }
}

/// The largest image in the sample corpus is 34862x4332 (`issue16263.pdf`).
/// The caps must stay clear of anything real, so a dimension pair of that
/// order has to survive validation — a regression here means the bound was
/// tightened into legitimate territory.
#[test]
fn corpus_scale_image_dimensions_are_accepted() {
    let data = image_doc("34862", "4332", "8", b"/DeviceGray");
    assert!(
        renders_an_image(&data),
        "a 34862x4332 image is within real-world range and must still draw"
    );
}

// === Filter predictor parameters ==========================================
//
// `/Columns`, `/Colors`, and `/BitsPerComponent` in `/DecodeParms` were cast
// straight to `usize` and multiplied. Zero made `row_bytes` zero, which
// reaches `slice::chunks(0)` — "chunk size must be non-zero", a panic in
// *release* builds too, not just debug. Negative values became astronomical
// under the cast and produced multi-exabyte allocation aborts.

fn predictor_doc(parms: &[u8]) -> Vec<u8> {
    // Flate-compressed payload; the predictor is applied after inflation.
    let payload: &[u8] = &[
        0x78, 0x9c, 0x63, 0x60, 0x18, 0x05, 0xa3, 0x60, 0x14, 0x8c, 0x02, 0x08, 0x00, 0x00, 0x04,
        0x00, 0x00, 0x01,
    ];
    let mut xobj = b"<</Type/XObject/Subtype/Image/Width 16/Height 16/BitsPerComponent 8\
                     /ColorSpace/DeviceGray/Filter/FlateDecode/DecodeParms"
        .to_vec();
    xobj.extend_from_slice(parms);
    xobj.extend_from_slice(format!("/Length {}>>\nstream\n", payload.len()).as_bytes());
    xobj.extend_from_slice(payload);
    xobj.extend_from_slice(b"\nendstream");

    one_page_doc(
        b"/Resources<</XObject<</Im1 5 0 R>>>>",
        b"q 100 0 0 100 0 0 cm /Im1 Do Q\n",
        &[(5, xobj)],
    )
}

/// Zero `/Columns`, `/Colors`, or `/BitsPerComponent` all drive `row_bytes`
/// to zero and reach `chunks(0)`. These panicked in release builds.
#[test]
fn zero_predictor_parameters_do_not_panic() {
    for parms in [
        &b"<</Predictor 2/Columns 0/Colors 1/BitsPerComponent 8>>"[..],
        &b"<</Predictor 2/Columns 8/Colors 0/BitsPerComponent 8>>"[..],
        &b"<</Predictor 2/Columns 8/Colors 1/BitsPerComponent 0>>"[..],
        &b"<</Predictor 12/Columns 0/Colors 1/BitsPerComponent 8>>"[..],
    ] {
        load_and_render(&predictor_doc(parms));
    }
}

/// Negative parameters become enormous under `as usize`. In release these
/// reached a 2.3-exabyte reservation and aborted the process.
#[test]
fn negative_predictor_parameters_do_not_allocate_wildly() {
    for parms in [
        &b"<</Predictor 2/Columns -1/Colors 1/BitsPerComponent 8>>"[..],
        &b"<</Predictor 2/Columns 8/Colors -1/BitsPerComponent 8>>"[..],
        &b"<</Predictor 2/Columns 8/Colors 1/BitsPerComponent -1>>"[..],
        &b"<</Predictor 15/Columns -1/Colors 1/BitsPerComponent 8>>"[..],
        &b"<</Predictor 15/Columns 8/Colors -1/BitsPerComponent 8>>"[..],
    ] {
        load_and_render(&predictor_doc(parms));
    }
}

/// Values large enough to overflow the row-size product.
#[test]
fn overflowing_predictor_parameters_do_not_panic() {
    for parms in [
        &b"<</Predictor 2/Columns 4294967296/Colors 1/BitsPerComponent 8>>"[..],
        &b"<</Predictor 15/Columns 9223372036854775807/Colors 1/BitsPerComponent 8>>"[..],
        &b"<</Predictor 2/Columns 9223372036854775807/Colors 9223372036854775807\
           /BitsPerComponent 8>>"[..],
    ] {
        load_and_render(&predictor_doc(parms));
    }
}

/// The ordinary parameters real files use must keep working — a regression
/// here means the bounds were tightened into legitimate territory. All 691
/// sample PDFs were checked against these bounds and none is rejected.
#[test]
fn ordinary_predictor_parameters_still_apply() {
    for parms in [
        &b"<</Predictor 12/Columns 16/Colors 1/BitsPerComponent 8>>"[..],
        &b"<</Predictor 2/Columns 16/Colors 3/BitsPerComponent 8>>"[..],
        &b"<</Predictor 15/Columns 16/Colors 4/BitsPerComponent 8>>"[..],
        &b"<</Predictor 2/Columns 16/Colors 1/BitsPerComponent 4>>"[..],
    ] {
        assert!(
            renders_an_image(&predictor_doc(parms)),
            "a well-formed /DecodeParms must still decode: {}",
            String::from_utf8_lossy(parms)
        );
    }
}

// === PS CIDFont header counts =============================================
//
// `/CIDCount`, `/SubrCount`, and the `/FDBytes` `/GDBytes` `/SDBytes` widths
// come from the embedded font program's own text header and drive every
// reservation in the CID-map parser. `/SubrCount` was reserved *before* the
// bounds check that would have rejected it, so a bogus count reached
// `Vec::with_capacity` and panicked with "capacity overflow" in release as
// well as debug. Separately, `FDBytes + GDBytes == 0` made the CID map size
// zero for any `/CIDCount`, so the length check passed and an 8 TB
// reservation followed from a 700-byte file.

fn ps_cidfont_doc(header: &[u8]) -> Vec<u8> {
    let mut font = b"%!PS-Adobe-3.0 Resource-CIDFont\n".to_vec();
    font.extend_from_slice(header);
    font.extend_from_slice(b"\n(Binary) 64 StartData\n");
    font.extend_from_slice(&[0u8; 64]);

    let mut fontfile =
        format!("<</Subtype/CIDFontType0C/Length {}>>\nstream\n", font.len()).into_bytes();
    fontfile.extend_from_slice(&font);
    fontfile.extend_from_slice(b"\nendstream");

    one_page_doc(
        b"/Resources<</Font<</F1 5 0 R>>>>",
        b"BT /F1 12 Tf 10 50 Td <0001> Tj ET\n",
        &[
            (
                5,
                b"<</Type/Font/Subtype/Type0/BaseFont/Test/Encoding/Identity-H\
                  /DescendantFonts[6 0 R]>>"
                    .to_vec(),
            ),
            (
                6,
                b"<</Type/Font/Subtype/CIDFontType0/BaseFont/Test/CIDSystemInfo\
                  <</Registry(Adobe)/Ordering(Identity)/Supplement 0>>\
                  /FontDescriptor 7 0 R/DW 1000>>"
                    .to_vec(),
            ),
            (
                7,
                b"<</Type/FontDescriptor/FontName/Test/Flags 4/ItalicAngle 0/Ascent 800\
                  /Descent -200/CapHeight 700/StemV 80/FontBBox[0 0 1000 1000]\
                  /FontFile3 8 0 R>>"
                    .to_vec(),
            ),
            (8, fontfile),
        ],
    )
}

/// `FDBytes + GDBytes == 0` leaves `/CIDCount` entirely unbounded: the CID
/// map size is zero whatever the count, so the "binary data too short" check
/// passes and the reservation that follows asks for terabytes.
#[test]
fn ps_cidfont_zero_entry_size_does_not_allocate_wildly() {
    load_and_render(&ps_cidfont_doc(
        b"/CIDCount 1000000000000 /FDBytes 0 /GDBytes 0 /Private /SDBytes 4 /SubrCount 0 \
          /SubrMapOffset 0",
    ));
}

/// A `/SubrCount` that is reserved before it is validated.
#[test]
fn ps_cidfont_oversized_subr_count_does_not_allocate_wildly() {
    load_and_render(&ps_cidfont_doc(
        b"/CIDCount 1 /FDBytes 0 /GDBytes 1 /Private /SDBytes 0 \
          /SubrCount 18446744073709551615 /SubrMapOffset 0",
    ));
    load_and_render(&ps_cidfont_doc(
        b"/CIDCount 1 /FDBytes 0 /GDBytes 1 /Private /SDBytes 18446744073709551615 \
          /SubrCount 18446744073709551615 /SubrMapOffset 18446744073709551615",
    ));
}

/// Counts and widths large enough to overflow the size products.
#[test]
fn ps_cidfont_overflowing_counts_do_not_panic() {
    load_and_render(&ps_cidfont_doc(
        b"/CIDCount 18446744073709551615 /FDBytes 0 /GDBytes 0 /Private /SDBytes 4 \
          /SubrCount 0 /SubrMapOffset 0",
    ));
    load_and_render(&ps_cidfont_doc(
        b"/CIDCount 2 /FDBytes 18446744073709551615 /GDBytes 18446744073709551615 \
          /Private /SDBytes 4 /SubrCount 0 /SubrMapOffset 0",
    ));
    load_and_render(&ps_cidfont_doc(
        b"/CIDCount 9223372036854775807 /FDBytes 1 /GDBytes 1 /Private /SDBytes 4 \
          /SubrCount 0 /SubrMapOffset 0",
    ));
}

// === Form XObject that fails to parse part-way ============================
//
// An error from parsing a form's content (an unterminated string inside an
// array, here) used to return from the form handler before it restored
// anything, and the operator dispatcher then discarded the error. The rest
// of the page drew under the form's CTM and resources; a transparency-group
// form also left its group list in place of the page's and its nesting
// level counted, so twenty of them stopped every later form from drawing.

/// A form XObject object whose content stops parsing part-way.
fn broken_form(group: bool) -> Vec<u8> {
    let content = b"q 3 0 0 3 0 0 cm 0 0 1 1 re f [ (unterminated";
    let mut v = format!(
        "<</Type/XObject/Subtype/Form/BBox[0 0 50 50]{}/Length {}>>\nstream\n",
        if group {
            "/Group<</S/Transparency>>"
        } else {
            ""
        },
        content.len()
    )
    .into_bytes();
    v.extend_from_slice(content);
    v.extend_from_slice(b"\nendstream");
    v
}

/// Device-space bounding box of the last top-level fill in page 0.
fn last_fill_bbox(pdf: &[u8]) -> Option<(f64, f64, f64, f64)> {
    use stet_fonts::geometry::PathSegment;
    use stet_graphics::display_list::DisplayElement;
    let doc = PdfDocument::from_bytes(pdf).expect("fixture parses");
    let list = doc.render_page(0, 72.0).expect("fixture renders");
    list.elements().iter().rev().find_map(|e| {
        let DisplayElement::Fill { path, .. } = e else {
            return None;
        };
        let pts: Vec<(f64, f64)> = path
            .segments
            .iter()
            .filter_map(|s| match s {
                PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => Some((*x, *y)),
                _ => None,
            })
            .collect();
        let xs = pts.iter().map(|p| p.0);
        let ys = pts.iter().map(|p| p.1);
        Some((
            xs.clone().fold(f64::INFINITY, f64::min),
            ys.clone().fold(f64::INFINITY, f64::min),
            xs.fold(f64::NEG_INFINITY, f64::max),
            ys.fold(f64::NEG_INFINITY, f64::max),
        ))
    })
}

#[test]
fn a_form_that_fails_to_parse_leaves_the_page_state_alone() {
    for group in [false, true] {
        let pdf = one_page_doc(
            b"/Resources<</XObject<</Fm1 5 0 R>>>>",
            b"q 2 0 0 2 10 10 cm /Fm1 Do Q 20 20 10 10 re f",
            &[(5, broken_form(group))],
        );
        // The rectangle after the form is drawn in page space: x 20..30,
        // and y 70..80 once flipped on the 100-point page.
        assert_eq!(
            last_fill_bbox(&pdf),
            Some((20.0, 70.0, 30.0, 80.0)),
            "group form: {group}"
        );
    }
}

#[test]
fn broken_group_forms_do_not_use_up_the_nesting_limit() {
    // More broken group forms than MAX_CONTENT_NESTING, then a sound form.
    let mut contents = b"/Bad Do\n".repeat(25);
    contents.extend_from_slice(b"/Good Do");
    let pdf = one_page_doc(
        b"/Resources<</XObject<</Bad 5 0 R/Good 6 0 R>>>>",
        &contents,
        &[
            (5, broken_form(true)),
            (
                6,
                b"<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Length 16>>\n\
                  stream\n20 20 10 10 re f\nendstream"
                    .to_vec(),
            ),
        ],
    );
    assert_eq!(last_fill_bbox(&pdf), Some((20.0, 70.0, 30.0, 80.0)));
}

/// A file cut off after the `startxref` keyword and before its value — the
/// shape of pdf.js's `issue6069.pdf`. The cross-reference table is intact
/// just above, so the document must open as if the offset had been there.
#[test]
fn a_file_cut_off_after_the_startxref_keyword_still_opens() {
    let whole = one_page_doc(b"", b"20 20 10 10 re f", &[]);
    let keyword = b"startxref";
    let at = whole
        .windows(keyword.len())
        .rposition(|w| w == keyword)
        .expect("build_pdf writes startxref");

    // With and without the newline after the keyword, and with a value
    // that is not a number at all.
    for tail in [&b""[..], b"\n", b"\nabc\n%%EOF\n"] {
        let mut cut = whole[..at + keyword.len()].to_vec();
        cut.extend_from_slice(tail);
        let doc = PdfDocument::from_bytes(&cut)
            .unwrap_or_else(|e| panic!("tail {:?}: {e}", String::from_utf8_lossy(tail)));
        assert_eq!(doc.page_count(), 1);
        assert!(!doc.render_page(0, 72.0).unwrap().is_empty());
    }
}

/// The same truncation with no cross-reference table to fall back on: the
/// objects are found by scanning the file.
#[test]
fn a_valueless_startxref_with_no_xref_table_is_rebuilt_by_scanning() {
    let whole = one_page_doc(b"", b"20 20 10 10 re f", &[]);
    let table = whole
        .windows(6)
        .position(|w| w == b"\nxref\n")
        .expect("build_pdf writes an xref table");
    let mut cut = whole[..table + 1].to_vec();
    cut.extend_from_slice(b"trailer\n<</Size 5/Root 1 0 R>>\nstartxref\n");
    let doc = PdfDocument::from_bytes(&cut).expect("opens by scanning");
    assert_eq!(doc.page_count(), 1);
}

/// `[/DeviceN [c0 … c(n-1)] /DeviceCMYK <tint>]` as object 6, with a tint
/// transform (object 7) that keeps its first input as cyan.
fn wide_devicen(n: usize) -> Vec<(u32, Vec<u8>)> {
    let names: String = (0..n).map(|i| format!("/c{i} ")).collect();
    let tint = format!("{{ {}0 0 0 }}", "pop ".repeat(n - 1));
    let domain = "0 1 ".repeat(n);
    vec![
        (
            6,
            format!("[/DeviceN [{names}] /DeviceCMYK 7 0 R]").into_bytes(),
        ),
        (
            7,
            format!(
                "<</FunctionType 4/Domain[{domain}]/Range[0 1 0 1 0 1 0 1]/Length {}>>\n\
                 stream\n{tint}\nendstream",
                tint.len()
            )
            .into_bytes(),
        ),
    ]
}

/// A tint table has `samples ^ colourants` entries, and the colourant count
/// is the file's to choose. pdf.js's `postscript_type4_many_outputs.pdf` —
/// an axial shading in a nine-colourant DeviceN space, 1.1 KB on disk —
/// took 4.2 GB to open. A regression here does not fail: it exhausts memory.
#[test]
fn a_shading_in_a_wide_devicen_space_builds_no_giant_tint_table() {
    for n in [9usize, 32] {
        let mut extra = wide_devicen(n);
        let ramp = format!("{{ {}}}", "dup ".repeat(n - 1));
        extra.push((
            8,
            b"<</ShadingType 2/ColorSpace 6 0 R/Coords[0 0 100 0]/Function 9 0 R>>".to_vec(),
        ));
        extra.push((
            9,
            format!(
                "<</FunctionType 4/Domain[0 1]/Range[{}]/Length {}>>\nstream\n{ramp}\nendstream",
                "0 1 ".repeat(n),
                ramp.len()
            )
            .into_bytes(),
        ));
        let pdf = one_page_doc(b"/Resources<</Shading<</Sh 8 0 R>>>>", b"/Sh sh", &extra);
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert!(
            !doc.render_page(0, 72.0).unwrap().is_empty(),
            "{n} colourants"
        );
    }
}

/// The colour a fill in a wide DeviceN space is painted with comes from the
/// tint transform itself, so it is right at any width; only the sampled
/// table kept for writing the spot colour back out is given up.
#[test]
fn a_fill_in_a_wide_devicen_space_keeps_its_colour() {
    use stet_graphics::device::SpotColorSpace;
    use stet_graphics::display_list::DisplayElement;
    for n in [8usize, 9, 32] {
        let contents = format!("/CS cs 1 {}scn 20 20 10 10 re f", "0 ".repeat(n - 1));
        let pdf = one_page_doc(
            b"/Resources<</ColorSpace<</CS 6 0 R>>>>",
            contents.as_bytes(),
            &wide_devicen(n),
        );
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let list = doc.render_page(0, 72.0).unwrap();
        let params = list
            .elements()
            .iter()
            .find_map(|e| match e {
                DisplayElement::Fill { params, .. } => Some(params),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{n} colourants: no fill"));
        // Cyan: red well below green and blue.
        let c = &params.color;
        assert!(c.r < 0.4 && c.b > 0.6 && c.g > 0.4, "{n} colourants: {c:?}");
        match (&params.spot_color, n) {
            (Some(spot), 8) => {
                let SpotColorSpace::DeviceN { tint_table, .. } = &spot.color_space else {
                    panic!("not DeviceN");
                };
                // 9 samples a side would be 43 million grid points.
                assert_eq!(tint_table.samples_per_dim, 6);
                assert_eq!(tint_table.data.len(), 6usize.pow(8) * 4);
            }
            (None, 8) => panic!("8 colourants fit a table"),
            (spot, _) => assert!(spot.is_none(), "{n} colourants carry no table"),
        }
    }
}

/// An image in a DeviceN space too wide for a table is put through the tint
/// transform pixel by pixel and carried in the alternate space.
#[test]
fn an_image_in_a_wide_devicen_space_is_tinted_directly() {
    use stet_graphics::device::ImageColorSpace;
    use stet_graphics::display_list::DisplayElement;
    let n = 9usize;
    // Two pixels: full first colourant, then no ink at all.
    let mut samples = vec![0u8; 2 * n];
    samples[0] = 255;
    let mut image = format!(
        "<</Type/XObject/Subtype/Image/Width 2/Height 1/BitsPerComponent 8\
         /ColorSpace 6 0 R/Length {}>>\nstream\n",
        samples.len()
    )
    .into_bytes();
    image.extend_from_slice(&samples);
    image.extend_from_slice(b"\nendstream");
    let mut extra = wide_devicen(n);
    extra.push((8, image));
    let pdf = one_page_doc(
        b"/Resources<</XObject<</Im 8 0 R>>>>",
        b"100 0 0 100 0 0 cm /Im Do",
        &extra,
    );
    let doc = PdfDocument::from_bytes(&pdf).unwrap();
    let list = doc.render_page(0, 72.0).unwrap();
    let (data, params) = list
        .elements()
        .iter()
        .find_map(|e| match e {
            DisplayElement::Image {
                sample_data,
                params,
            } => Some((sample_data, params)),
            _ => None,
        })
        .expect("an image");
    assert!(
        matches!(params.color_space, ImageColorSpace::DeviceCMYK),
        "{:?}",
        params.color_space
    );
    assert_eq!(data.as_slice(), [255, 0, 0, 0, 0, 0, 0, 0]);
}

/// The same space under an Indexed palette: the palette is converted, the
/// image keeps its indices.
#[test]
fn a_palette_over_a_wide_devicen_space_is_converted() {
    use stet_graphics::device::ImageColorSpace;
    use stet_graphics::display_list::DisplayElement;
    let n = 9usize;
    let mut palette = String::new();
    for entry in [[0u8; 9], [255, 0, 0, 0, 0, 0, 0, 0, 0]] {
        for b in entry {
            palette.push_str(&format!("{b:02x}"));
        }
    }
    let mut extra = wide_devicen(n);
    extra.push((
        8,
        format!(
            "<</Type/XObject/Subtype/Image/Width 2/Height 1/BitsPerComponent 8\
             /ColorSpace[/Indexed 6 0 R 1 <{palette}>]/Length 2>>\nstream\n\x00\x01\nendstream"
        )
        .into_bytes(),
    ));
    let pdf = one_page_doc(
        b"/Resources<</XObject<</Im 8 0 R>>>>",
        b"100 0 0 100 0 0 cm /Im Do",
        &extra,
    );
    let doc = PdfDocument::from_bytes(&pdf).unwrap();
    let list = doc.render_page(0, 72.0).unwrap();
    let cs = list
        .elements()
        .iter()
        .find_map(|e| match e {
            DisplayElement::Image { params, .. } => Some(&params.color_space),
            _ => None,
        })
        .expect("an image");
    let ImageColorSpace::Indexed { base, lookup, .. } = cs else {
        panic!("{cs:?}");
    };
    assert!(matches!(**base, ImageColorSpace::DeviceCMYK), "{base:?}");
    assert_eq!(lookup.as_slice(), [0, 0, 0, 0, 255, 0, 0, 0]);
}

/// How many fills page 0 draws, groups and layers included.
fn count_fills(pdf: &[u8]) -> usize {
    use stet_graphics::display_list::{DisplayElement, DisplayList};
    fn count(list: &DisplayList) -> usize {
        list.elements()
            .iter()
            .map(|e| match e {
                DisplayElement::Fill { .. } => 1,
                DisplayElement::Group { elements, .. }
                | DisplayElement::OcgGroup { elements, .. } => count(elements),
                _ => 0,
            })
            .sum()
    }
    let doc = PdfDocument::from_bytes(pdf).expect("fixture parses");
    count(&doc.render_page(0, 72.0).expect("fixture renders"))
}

fn form(resources: &str, content: &str) -> Vec<u8> {
    format!(
        "<</Type/XObject/Subtype/Form/BBox[0 0 100 100]{resources}/Length {}>>\n\
         stream\n{content}\nendstream",
        content.len()
    )
    .into_bytes()
}

/// A form that draws itself eight times. The depth cap alone allows 8^20
/// executions of it; before re-entry was refused this ran until it was
/// killed. Its own rectangle is still drawn, once.
#[test]
fn a_form_drawing_itself_many_times_is_entered_once() {
    let content = format!("20 20 10 10 re f {}", "/F Do ".repeat(8));
    let pdf = one_page_doc(
        b"/Resources<</XObject<</F 5 0 R>>>>",
        b"/F Do",
        &[(5, form("/Resources<</XObject<</F 5 0 R>>>>", &content))],
    );
    assert_eq!(count_fills(&pdf), 1);
}

/// The same through a ring: A draws B eight times, B draws A eight times.
#[test]
fn a_ring_of_forms_is_entered_once_each() {
    let res = "/Resources<</XObject<</A 5 0 R/B 6 0 R>>>>";
    let pdf = one_page_doc(
        b"/Resources<</XObject<</A 5 0 R>>>>",
        b"/A Do",
        &[
            (
                5,
                form(res, &format!("20 20 10 10 re f {}", "/B Do ".repeat(8))),
            ),
            (
                6,
                form(res, &format!("40 40 10 10 re f {}", "/A Do ".repeat(8))),
            ),
        ],
    );
    // A once, then B from each of A's eight uses.
    assert_eq!(count_fills(&pdf), 9);
}

/// Refusing re-entry must not refuse reuse: a form drawn twice in a row,
/// or from two different parents, is drawn each time.
#[test]
fn a_form_used_repeatedly_is_drawn_each_time() {
    let leaf = "/Resources<</XObject<</L 7 0 R>>>>";
    let pdf = one_page_doc(
        b"/Resources<</XObject<</A 5 0 R/B 6 0 R/L 7 0 R>>>>",
        b"/L Do /L Do /A Do /B Do /A Do",
        &[
            (5, form(leaf, "/L Do /L Do")),
            (6, form(leaf, "/L Do")),
            (7, form("", "20 20 10 10 re f")),
        ],
    );
    assert_eq!(count_fills(&pdf), 2 + 2 + 1 + 2);
}

/// A tiling pattern whose cell paints with the same pattern, eight times.
#[test]
fn a_tiling_pattern_painting_with_itself_returns() {
    let content = "/Pattern cs /P scn 0 0 5 5 re f ".repeat(8);
    let pattern = format!(
        "<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 10 10]\
         /XStep 10/YStep 10/Resources<</Pattern<</P 5 0 R>>>>/Length {}>>\n\
         stream\n{content}\nendstream",
        content.len()
    );
    let pdf = one_page_doc(
        b"/Resources<</Pattern<</P 5 0 R>>>>",
        b"/Pattern cs /P scn 0 0 100 100 re f",
        &[(5, pattern.into_bytes())],
    );
    load_and_render(&pdf);
}

/// A Type 3 glyph that shows eight copies of itself.
#[test]
fn a_type3_glyph_showing_itself_many_times_returns() {
    let glyph = format!("10 0 d0 BT /T 1 Tf {}ET", "(a) Tj ".repeat(8));
    let pdf = one_page_doc(
        b"/Resources<</Font<</T 5 0 R>>>>",
        b"BT /T 10 Tf (a) Tj ET",
        &[
            (
                5,
                b"<</Type/Font/Subtype/Type3/FontBBox[0 0 10 10]/FontMatrix[0.1 0 0 0.1 0 0]\
                  /CharProcs<</a 6 0 R>>/Encoding<</Type/Encoding/Differences[97/a]>>\
                  /FirstChar 97/LastChar 97/Widths[10]/Resources<</Font<</T 5 0 R>>>>>>"
                    .to_vec(),
            ),
            (6, stream_obj(glyph.as_bytes())),
        ],
    );
    load_and_render(&pdf);
}

/// Nineteen forms, each drawing the next twice: no cycle, nothing malformed,
/// and half a million executions of the last one. Refusing re-entry does
/// not help here; the page's budget for nested content does. A regression
/// exhausts memory rather than failing.
#[test]
fn a_chain_of_forms_that_doubles_at_each_level_is_cut_short() {
    let depth = 19u32;
    let mut objs = Vec::new();
    for i in 0..depth {
        let num = 5 + i;
        objs.push(if i + 1 < depth {
            form(
                &format!("/Resources<</XObject<</N {} 0 R>>>>", num + 1),
                "/N Do /N Do",
            )
        } else {
            form("", "20 20 10 10 re f")
        });
    }
    let extra: Vec<(u32, Vec<u8>)> = (5..).zip(objs).collect();
    let pdf = one_page_doc(b"/Resources<</XObject<</N 5 0 R>>>>", b"/N Do", &extra);
    let fills = count_fills(&pdf);
    // Left alone it would draw 2^18 rectangles. What it draws is bounded,
    // and it does draw: the budget is spent, not refused up front.
    assert!(fills > 0 && fills < 100_000, "{fills} fills");
}

/// A page well inside the budget is untouched by it: a form stepped and
/// repeated 2,000 times, each showing a nested form.
#[test]
fn heavy_ordinary_reuse_is_drawn_in_full() {
    let content = "/A Do ".repeat(2000);
    let pdf = one_page_doc(
        b"/Resources<</XObject<</A 5 0 R>>>>",
        content.as_bytes(),
        &[
            (5, form("/Resources<</XObject<</L 6 0 R>>>>", "/L Do /L Do")),
            (6, form("", "20 20 10 10 re f")),
        ],
    );
    assert_eq!(count_fills(&pdf), 4000);
}

/// An image premultiplied against a `/Matte` colour is divided back out by
/// its soft mask, pixel by pixel. A soft mask whose stream ends early has
/// fewer samples than the image has pixels, and the loop indexed past them
/// — a panic on a real file, `0001957.pdf` of a public PDF corpus.
#[test]
fn a_matte_image_with_a_truncated_soft_mask_does_not_panic() {
    let rgb = [200u8; 4 * 4 * 3];
    let mut image = format!(
        "<</Type/XObject/Subtype/Image/Width 4/Height 4/BitsPerComponent 8\
         /ColorSpace/DeviceRGB/SMask 6 0 R/Length {}>>\nstream\n",
        rgb.len()
    )
    .into_bytes();
    image.extend_from_slice(&rgb);
    image.extend_from_slice(b"\nendstream");
    // Sixteen mask samples declared, three present, all partly transparent
    // so the division is reached.
    let mask = b"<</Type/XObject/Subtype/Image/Width 4/Height 4/BitsPerComponent 8\
                 /ColorSpace/DeviceGray/Matte[0 0 0]/Length 3>>\nstream\n\x80\x80\x80\nendstream"
        .to_vec();
    let pdf = one_page_doc(
        b"/Resources<</XObject<</Im 5 0 R>>>>",
        b"100 0 0 100 0 0 cm /Im Do",
        &[(5, image), (6, mask)],
    );
    let doc = PdfDocument::from_bytes(&pdf).unwrap();
    assert!(!doc.render_page(0, 72.0).unwrap().is_empty());
}

/// A JPEG 2000 image is as large as its codestream says, whatever the
/// `/Width` and `/Height` beside it say, and the decoder allocates for the
/// codestream. A real 512 x 384 image with its header rewritten to claim
/// 2^31 x 2^31 samples asked for 1.8e16 bytes and aborted the process; the
/// image dictionary still said 512 x 384, so the check on that passed.
#[cfg(feature = "jpx")]
#[test]
fn jpeg2000_codestream_claiming_an_absurd_size_is_refused() {
    use stet_pdf_reader::{ImageResolution, ParsePhase};

    let fixture: &[u8] = include_bytes!("data/jpx/photo-512x384.jp2");
    let siz = fixture
        .windows(4)
        .position(|w| w == [0xff, 0x4f, 0xff, 0x51])
        .expect("codestream")
        + 2;
    let ihdr = fixture.windows(4).position(|w| w == b"ihdr").expect("ihdr");

    for (width, height) in [(1u32 << 31, 1u32 << 31), (200_000, 200_000), (u32::MAX, 1)] {
        let mut jp2 = fixture.to_vec();
        // SIZ: Xsiz, Ysiz at +6, the tile size XTsiz, YTsiz at +22.
        jp2[siz + 6..siz + 10].copy_from_slice(&width.to_be_bytes());
        jp2[siz + 10..siz + 14].copy_from_slice(&height.to_be_bytes());
        jp2[siz + 22..siz + 26].copy_from_slice(&width.to_be_bytes());
        jp2[siz + 26..siz + 30].copy_from_slice(&height.to_be_bytes());
        jp2[ihdr + 4..ihdr + 8].copy_from_slice(&height.to_be_bytes());
        jp2[ihdr + 8..ihdr + 12].copy_from_slice(&width.to_be_bytes());

        let mut image = format!(
            "<</Type/XObject/Subtype/Image/Width 512/Height 384/ColorSpace/DeviceRGB\
             /BitsPerComponent 8/Filter/JPXDecode/Length {}>>\nstream\n",
            jp2.len()
        )
        .into_bytes();
        image.extend_from_slice(&jp2);
        image.extend_from_slice(b"\nendstream");
        let data = one_page_doc(
            b"/Resources<</XObject<</I 5 0 R>>>>",
            b"100 0 0 100 0 0 cm /I Do\n",
            &[(5, image)],
        );

        // At the stored resolution, and at the reduced one a rasterising
        // caller asks for: both read the header first. A reduced decode is
        // of a smaller image, so only a size still absurd after the
        // codestream's five halvings is refused there.
        let mut resolutions = vec![ImageResolution::Full];
        if width >> 5 > 100_000 {
            resolutions.push(ImageResolution::Rendered);
        }
        for resolution in resolutions {
            let mut doc = PdfDocument::from_bytes(&data).unwrap();
            doc.set_image_resolution(resolution);
            let _ = doc.render_page(0, 72.0);
            assert!(
                doc.parse_warnings()
                    .iter()
                    .any(|w| w.phase == ParsePhase::ImageUnreadable
                        && w.message.contains("too large")),
                "{width} x {height}: {:?}",
                doc.parse_warnings()
            );
        }
    }
}

/// Inside the built-in limits a JPEG 2000 header can still ask for far
/// more than a machine has: 60,000 x 60,000 samples is under four billion,
/// and this decoder wants about 39 bytes for each, from a 25 KB stream.
/// Nothing in the file tells it from a real one, so the bound is the
/// application's: with a ceiling set, the image is refused before anything
/// is allocated. (Without one this test would need 140 GB.)
#[cfg(feature = "jpx")]
#[test]
fn jpeg2000_within_the_built_in_limits_is_held_to_the_applications_ceiling() {
    use stet_pdf_reader::ParsePhase;

    let fixture: &[u8] = include_bytes!("data/jpx/photo-512x384.jp2");
    let siz = fixture
        .windows(4)
        .position(|w| w == [0xff, 0x4f, 0xff, 0x51])
        .expect("codestream")
        + 2;
    let ihdr = fixture.windows(4).position(|w| w == b"ihdr").expect("ihdr");
    let mut jp2 = fixture.to_vec();
    let side = 60_000u32.to_be_bytes();
    for at in [siz + 6, siz + 10, siz + 22, siz + 26, ihdr + 4, ihdr + 8] {
        jp2[at..at + 4].copy_from_slice(&side);
    }

    let mut image = format!(
        "<</Type/XObject/Subtype/Image/Width 512/Height 384/ColorSpace/DeviceRGB\
         /BitsPerComponent 8/Filter/JPXDecode/Length {}>>\nstream\n",
        jp2.len()
    )
    .into_bytes();
    image.extend_from_slice(&jp2);
    image.extend_from_slice(b"\nendstream");
    let data = one_page_doc(
        b"/Resources<</XObject<</I 5 0 R>>>>",
        b"100 0 0 100 0 0 cm /I Do\n",
        &[(5, image)],
    );

    let mut doc = PdfDocument::from_bytes(&data).unwrap();
    doc.set_max_image_pixels(Some(250_000_000));
    let _ = doc.render_page(0, 72.0);
    assert!(
        doc.parse_warnings().iter().any(|w| w.phase
            == ParsePhase::ImageLeftOut {
                width: 512,
                height: 384
            }
            && w.message.contains("60000 x 60000")
            && w.message.contains("limit of 250000000")),
        "{:?}",
        doc.parse_warnings()
    );
}

// === Found by the 2026-10-08 fuzz campaign ================================

/// An OpenType container whose table directory lists one `CFF ` table at
/// `offset`, `length` bytes long, in a file that ends with the directory.
fn otto_with_cff_table(offset: u32, length: u32) -> Vec<u8> {
    let mut font = b"OTTO".to_vec();
    font.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // one table
    font.extend_from_slice(b"CFF ");
    font.extend_from_slice(&[0; 4]); // checksum
    font.extend_from_slice(&offset.to_be_bytes());
    font.extend_from_slice(&length.to_be_bytes());
    font
}

fn font_file3(subtype: &str, font: &[u8]) -> Vec<u8> {
    let mut v = format!("<</Subtype/{subtype}/Length {}>>\nstream\n", font.len()).into_bytes();
    v.extend_from_slice(font);
    v.extend_from_slice(b"\nendstream");
    v
}

const DESCRIPTOR: &[u8] = b"<</Type/FontDescriptor/FontName/X/Flags 4/FontBBox[0 0 1000 1000]\
    /ItalicAngle 0/Ascent 800/Descent -200/CapHeight 700/StemV 80/FontFile3 7 0 R>>";

/// A font's embedded program names its tables by offset and length, and
/// the reader took the `CFF ` table as `data[offset..offset + length]`
/// in five places without asking whether the file was that long. A table
/// that starts or ends past the end of the data was a panic in every
/// build. Three fuzzer inputs reached two of the sites; the tests below
/// cover simple and composite fonts, each with a table that starts past
/// the end and one that only ends past it.
#[test]
fn a_cff_table_past_the_end_of_a_simple_font_does_not_panic() {
    for (offset, length) in [(10_922, 4), (28, 23_440), (u32::MAX, u32::MAX)] {
        for subtype in ["OpenType", "Type1C"] {
            load_and_render(&one_page_doc(
                b"/Resources<</Font<</F1 5 0 R>>>>",
                b"BT /F1 12 Tf 10 50 Td (AB) Tj ET\n",
                &[
                    (
                        5,
                        b"<</Type/Font/Subtype/Type1/BaseFont/X/FirstChar 65/LastChar 66\
                          /Widths[500 500]/FontDescriptor 6 0 R>>"
                            .to_vec(),
                    ),
                    (6, DESCRIPTOR.to_vec()),
                    (7, font_file3(subtype, &otto_with_cff_table(offset, length))),
                ],
            ));
        }
    }
}

#[test]
fn a_cff_table_past_the_end_of_a_composite_font_does_not_panic() {
    for (offset, length) in [(10_922, 4), (28, 23_440), (u32::MAX, u32::MAX)] {
        for (cid_subtype, file_subtype) in [
            ("CIDFontType0", "OpenType"),
            ("CIDFontType0", "CIDFontType0C"),
            ("CIDFontType2", "OpenType"),
        ] {
            let cid_font = format!(
                "<</Type/Font/Subtype/{cid_subtype}/BaseFont/X\
                 /CIDSystemInfo<</Registry(Adobe)/Ordering(Identity)/Supplement 0>>\
                 /FontDescriptor 6 0 R/DW 1000/CIDToGIDMap/Identity>>"
            );
            load_and_render(&one_page_doc(
                b"/Resources<</Font<</F1 5 0 R>>>>",
                b"BT /F1 12 Tf 10 50 Td <00410042> Tj ET\n",
                &[
                    (
                        5,
                        b"<</Type/Font/Subtype/Type0/BaseFont/X/Encoding/Identity-H\
                          /DescendantFonts[8 0 R]>>"
                            .to_vec(),
                    ),
                    (6, DESCRIPTOR.to_vec()),
                    (
                        7,
                        font_file3(file_subtype, &otto_with_cff_table(offset, length)),
                    ),
                    (8, cid_font.into_bytes()),
                ],
            ));
        }
    }
}

/// A page painting a mesh shading (Types 4 to 7) whose dictionary carries
/// `entries` and whose stream is `data`.
fn mesh_shading_doc(shading_type: u8, entries: &str, data: &[u8]) -> Vec<u8> {
    let mut shading = format!(
        "<</ShadingType {shading_type}/ColorSpace/DeviceRGB {entries}/Length {}>>\nstream\n",
        data.len()
    )
    .into_bytes();
    shading.extend_from_slice(data);
    shading.extend_from_slice(b"\nendstream");
    one_page_doc(
        b"/Resources<</Shading<</S 5 0 R>>>>",
        b"/S sh\n",
        &[(5, shading)],
    )
}

/// The mesh parsers read `Decode[0]` to `Decode[3]` for the coordinate
/// ranges before reading anything else, so an empty or short `/Decode`
/// was a panic in every build (four fuzzer inputs).
#[test]
fn mesh_shading_with_a_short_decode_array_does_not_panic() {
    for shading_type in 4..=7 {
        for decode in ["", "/Decode[]", "/Decode[0 1 0]"] {
            load_and_render(&mesh_shading_doc(
                shading_type,
                &format!(
                    "/BitsPerCoordinate 8/BitsPerComponent 8/BitsPerFlag 8\
                     /VerticesPerRow 2 {decode}"
                ),
                &[0x40; 64],
            ));
        }
    }
}

/// A vertex whose coordinates and components are all zero bits wide takes
/// no data, so the data never ran out and the mesh grew until memory did.
/// A width over 32 bits cannot be read at all, and a negative one arrives
/// as a very large number.
#[test]
fn mesh_shading_with_unreadable_bit_widths_is_refused() {
    use stet_pdf_reader::ParsePhase;
    for shading_type in 4..=7 {
        for (bpc, bpco, bpfl) in [(0, 0, 0), (0, 8, 8), (8, 0, 8), (64, 8, 8), (-8, 8, 8)] {
            let data = mesh_shading_doc(
                shading_type,
                &format!(
                    "/BitsPerCoordinate {bpc}/BitsPerComponent {bpco}/BitsPerFlag {bpfl}\
                     /VerticesPerRow 2/Decode[0 100 0 100 0 1 0 1 0 1]"
                ),
                &[0x40; 64],
            );
            let doc = PdfDocument::from_bytes(&data).unwrap();
            let _ = doc.render_page(0, 72.0);
            assert!(
                doc.parse_warnings()
                    .iter()
                    .any(|w| w.phase == ParsePhase::Content
                        && w.message.contains("mesh shading cannot be read")),
                "type {shading_type}, widths {bpc} {bpco} {bpfl}: {:?}",
                doc.parse_warnings()
            );
        }
    }
}

/// A flag of zero width is not an error for a lattice (Type 5), which has
/// no flags.
#[test]
fn lattice_mesh_ignores_bits_per_flag() {
    use stet_graphics::display_list::DisplayElement;
    // A 2 x 2 lattice: x, y, r, g, b for each vertex.
    let mut data = Vec::new();
    for (x, y) in [(10u8, 10u8), (90, 10), (10, 90), (90, 90)] {
        data.extend_from_slice(&[x, y, 255, 0, 0]);
    }
    let pdf = mesh_shading_doc(
        5,
        "/BitsPerCoordinate 8/BitsPerComponent 8/BitsPerFlag 0/VerticesPerRow 2\
         /Decode[0 255 0 255 0 1 0 1 0 1]",
        &data,
    );
    let doc = PdfDocument::from_bytes(&pdf).unwrap();
    let list = doc.render_page(0, 72.0).unwrap();
    assert!(
        doc.parse_warnings().is_empty(),
        "{:?}",
        doc.parse_warnings()
    );
    assert!(
        list.elements()
            .iter()
            .any(|e| matches!(e, DisplayElement::MeshShading { .. }))
    );
}

/// An image smaller than its soft mask is enlarged to the mask's size, and
/// the enlargement read every sample the image's dimensions promise. An
/// image whose data stops short of them was read past its end: a panic in
/// every build (three fuzzer inputs).
#[test]
fn enlarging_an_image_with_short_data_to_its_mask_does_not_panic() {
    for (short, colour_space, components) in [
        (3usize, "/DeviceGray", 1usize),
        (15, "/DeviceGray", 1),
        (47, "/DeviceRGB", 3),
        (0, "/DeviceRGB", 3),
    ] {
        assert!(short < 16 * components);
        let image_data = vec![0x80u8; short];
        let mut image = format!(
            "<</Type/XObject/Subtype/Image/Width 4/Height 4/BitsPerComponent 8\
             /ColorSpace{colour_space}/SMask 6 0 R/Length {}>>\nstream\n",
            image_data.len()
        )
        .into_bytes();
        image.extend_from_slice(&image_data);
        image.extend_from_slice(b"\nendstream");

        let mask_data = vec![0xffu8; 64];
        let mut mask = b"<</Type/XObject/Subtype/Image/Width 8/Height 8/BitsPerComponent 8\
                         /ColorSpace/DeviceGray/Length 64>>\nstream\n"
            .to_vec();
        mask.extend_from_slice(&mask_data);
        mask.extend_from_slice(b"\nendstream");

        load_and_render(&one_page_doc(
            b"/Resources<</XObject<</I 5 0 R>>>>",
            b"100 0 0 100 0 0 cm /I Do\n",
            &[(5, image), (6, mask)],
        ));
    }
}

/// A font object that cannot be resolved is replaced by a substitute, and
/// the substitute was remembered under the font's resource name only. A
/// name finds nothing when another resource dictionary gives it to a
/// different object, which is what nested Type 3 glyph procedures do, so
/// the broken font was resolved again, and the substitute read again, for
/// every glyph shown: a 7 KB file took fifteen seconds (three fuzzer
/// inputs). Here fourteen Type 3 fonts each show two glyphs of the next,
/// and the last names a font with no glyph procedures at all.
#[test]
fn an_unresolvable_font_is_resolved_once() {
    const LEVELS: u32 = 14;
    let mut extra: Vec<(u32, Vec<u8>)> = Vec::new();
    for level in 0..LEVELS {
        let font = 5 + level * 2;
        let charproc = font + 1;
        let next_font = font + 2;
        extra.push((
            font,
            format!(
                "<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]\
                 /FontMatrix[0.001 0 0 0.001 0 0]/FirstChar 97/LastChar 97/Widths[600]\
                 /Encoding<</Type/Encoding/Differences[97/a]>>\
                 /CharProcs<</a {charproc} 0 R>>\
                 /Resources<</Font<</F {next_font} 0 R>>>>>>"
            )
            .into_bytes(),
        ));
        extra.push((
            charproc,
            stream_obj(b"600 0 d0 0 0 100 100 re f BT /F 1 Tf (aa) Tj ET\n"),
        ));
    }
    // The font the last level names: a Type 3 font without `/CharProcs`.
    extra.push((
        5 + LEVELS * 2,
        b"<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]\
          /FontMatrix[0.001 0 0 0.001 0 0]/FirstChar 97/LastChar 97/Widths[600]>>"
            .to_vec(),
    ));
    let data = one_page_doc(
        b"/Resources<</Font<</F 5 0 R>>>>",
        b"BT /F 10 Tf 10 50 Td (a) Tj ET\n",
        &extra,
    );

    let start = std::time::Instant::now();
    load_and_render(&data);
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_secs() < 10,
        "took {elapsed:?}: the broken font is being resolved for every glyph"
    );
}

/// The cross-reference stream may place thousands of objects in one object
/// stream. When that stream could not be read, each of those objects
/// decoded it again to find that out, and a damaged file with a costly
/// stream spent eleven seconds opening (one fuzzer input, whose stream was
/// a JPEG). Here 20,000 objects sit in a stream that inflates to 8 MB and
/// then proves to have no `/N`.
#[test]
fn an_unreadable_object_stream_is_decoded_once() {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    const IN_STREAM: u32 = 20_000;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&vec![b' '; 8 << 20]).unwrap();
    let packed = encoder.finish().unwrap();

    let mut pdf = b"%PDF-1.7\n".to_vec();
    let objstm_at = pdf.len();
    pdf.extend_from_slice(
        format!(
            "1 0 obj\n<</Type/ObjStm/First 0/Filter/FlateDecode/Length {}>>\nstream\n",
            packed.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&packed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");

    // Entries of one type byte, four of offset or stream number, two of
    // generation or index.
    let size = IN_STREAM + 3;
    let xref_at = pdf.len();
    let mut entries = Vec::new();
    entries.extend_from_slice(&[0, 0, 0, 0, 0, 0xff, 0xff]);
    entries.push(1);
    entries.extend_from_slice(&(objstm_at as u32).to_be_bytes());
    entries.extend_from_slice(&[0, 0]);
    entries.push(1);
    entries.extend_from_slice(&(xref_at as u32).to_be_bytes());
    entries.extend_from_slice(&[0, 0]);
    for index in 0..IN_STREAM {
        entries.push(2);
        entries.extend_from_slice(&1u32.to_be_bytes());
        entries.extend_from_slice(&(index as u16).to_be_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "2 0 obj\n<</Type/XRef/Size {size}/W[1 4 2]/Root 3 0 R/Length {}>>\nstream\n",
            entries.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&entries);
    pdf.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{xref_at}\n%%EOF\n").as_bytes());

    let start = std::time::Instant::now();
    load_and_render(&pdf);
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_secs() < 10,
        "took {elapsed:?}: the object stream is being decoded for every object in it"
    );
}

/// The page's budget for nested content counted how many nested streams
/// ran and not how long each was, so a long stream run many times went
/// almost uncharged: 70 KB run 23,000 times took 23 seconds on 6% of the
/// budget (two fuzzer inputs). The charge now grows with the stream's
/// length. Here a megabyte of white space sits ten forms deep and the page
/// asks for it 500 times, which the budget stops well short of.
#[test]
fn nested_content_is_charged_by_its_length() {
    use stet_pdf_reader::ParsePhase;
    const DEPTH: u32 = 10;
    let form = |body: &[u8], resources: &str| {
        let mut v = format!(
            "<</Type/XObject/Subtype/Form/BBox[0 0 100 100]{resources}/Length {}>>\nstream\n",
            body.len()
        )
        .into_bytes();
        v.extend_from_slice(body);
        v.extend_from_slice(b"\nendstream");
        v
    };
    let mut extra: Vec<(u32, Vec<u8>)> = Vec::new();
    for level in 0..DEPTH {
        let this = 5 + level;
        let resources = format!("/Resources<</XObject<</X {} 0 R>>>>", this + 1);
        extra.push((this, form(b"/X Do\n", &resources)));
    }
    extra.push((5 + DEPTH, form(&vec![b' '; 1 << 20], "")));
    let data = one_page_doc(
        b"/Resources<</XObject<</X 5 0 R>>>>",
        "/X Do\n".repeat(500).as_bytes(),
        &extra,
    );

    let doc = PdfDocument::from_bytes(&data).unwrap();
    let _ = doc.render_page(0, 72.0);
    assert!(
        doc.parse_warnings()
            .iter()
            .any(|w| w.phase == ParsePhase::Content && w.message.contains("more nested content")),
        "{:?}",
        doc.parse_warnings()
    );
}

/// The neighbour that must not change: many small nested streams cost what
/// they always did, one unit per level each.
#[test]
fn small_nested_content_costs_what_it_did() {
    let mut form = b"<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Length 14>>\nstream\n".to_vec();
    form.extend_from_slice(b"0 0 10 10 re f\nendstream");
    let data = one_page_doc(
        b"/Resources<</XObject<</X 5 0 R>>>>",
        "/X Do\n".repeat(50_000).as_bytes(),
        &[(5, form)],
    );
    let doc = PdfDocument::from_bytes(&data).unwrap();
    let _ = doc.render_page(0, 72.0);
    assert!(
        doc.parse_warnings().is_empty(),
        "{:?}",
        doc.parse_warnings()
    );
}

/// An embedded CFF font whose glyph calls a chain of ten subroutines, each
/// calling the next twenty times. Calls nest at most ten deep, and only
/// that was limited, so this 1 KB file held the page for longer than anyone
/// would wait: 20^9 calls. The glyph is now left undrawn once it has run as
/// much as any real glyph needs, many times over.
#[test]
fn an_embedded_font_whose_glyph_fans_out_is_bounded() {
    use stet_fonts::cff_writer::{CidFont, FontDict, Glyph, write_cid_font};
    // `i + 32, 29` is `callgsubr i`: `i + 32` is `i - 107`, and the bias
    // of a short list of subroutines is 107.
    let mut subrs: Vec<Vec<u8>> = (1..10u8)
        .map(|next| {
            let mut subr = [next + 32, 29].repeat(20);
            subr.push(11);
            subr
        })
        .collect();
    subrs.push(vec![11]);
    let mut font = CidFont::new("FanOut", "Adobe", "Identity", 0);
    font.cid_count = 2;
    font.font_bbox = [0.0, 0.0, 1000.0, 1000.0];
    font.global_subrs = subrs;
    font.font_dicts = vec![FontDict::default()];
    font.glyphs = vec![
        Glyph::new(0, 0, vec![14]),
        Glyph::new(1, 0, vec![32, 29, 14]),
    ];
    let cff = write_cid_font(&font).unwrap();

    let mut file =
        format!("<</Subtype/CIDFontType0C/Length {}>>\nstream\n", cff.len()).into_bytes();
    file.extend_from_slice(&cff);
    file.extend_from_slice(b"\nendstream");
    let doc = one_page_doc(
        b"/Resources<</Font<</F1 5 0 R>>>>",
        b"BT /F1 24 Tf 10 40 Td <0001> Tj ET",
        &[
            (
                5,
                b"<</Type/Font/Subtype/Type0/BaseFont/FanOut/Encoding/Identity-H\
                  /DescendantFonts[6 0 R]>>"
                    .to_vec(),
            ),
            (
                6,
                b"<</Type/Font/Subtype/CIDFontType0/BaseFont/FanOut\
                  /CIDSystemInfo<</Registry(Adobe)/Ordering(Identity)/Supplement 0>>\
                  /FontDescriptor 7 0 R/DW 1000>>"
                    .to_vec(),
            ),
            (
                7,
                b"<</Type/FontDescriptor/FontName/FanOut/Flags 4/FontBBox[0 0 1000 1000]\
                  /ItalicAngle 0/Ascent 900/Descent -200/CapHeight 700/StemV 80\
                  /FontFile3 8 0 R>>"
                    .to_vec(),
            ),
            (8, file),
        ],
    );
    let start = std::time::Instant::now();
    load_and_render(&doc);
    assert!(start.elapsed().as_secs() < 10, "took {:?}", start.elapsed());
}

/// A document whose objects 1 (the catalog, pointing at pages node 2) and
/// `plain` are written out in the file, and whose object stream, object 7,
/// holds `stored` (object number and body, in order) under `objstm_extra`.
/// Its cross-reference stream gives each of `compressed` (object number and
/// index) as in object stream 7 at that index.
fn object_stream_pdf(
    plain: &[(u32, Vec<u8>)],
    stored: &[(u64, &[u8])],
    objstm_extra: &str,
    compressed: &[(u32, u64)],
) -> Vec<u8> {
    let mut header = String::new();
    let mut bodies = Vec::new();
    for (num, body) in stored {
        header.push_str(&format!("{num} {} ", bodies.len()));
        bodies.extend_from_slice(body);
        bodies.push(b' ');
    }
    let extra = format!("/First {} {objstm_extra}", header.len());
    object_stream_pdf_raw(plain, &header, &bodies, &extra, compressed, None)
}

/// [`object_stream_pdf`] with the object stream's header, the bodies after
/// it, and every entry of its dictionary but `/Type` and `/Length` given.
///
/// With `leading`, the cross-reference stream starts with a subsection of
/// three entries numbered from it, ahead of the real one.
fn object_stream_pdf_raw(
    plain: &[(u32, Vec<u8>)],
    header: &str,
    bodies: &[u8],
    objstm_dict: &str,
    compressed: &[(u32, u64)],
    leading: Option<i64>,
) -> Vec<u8> {
    const OBJSTM: u32 = 7;
    let mut data = header.as_bytes().to_vec();
    data.extend_from_slice(bodies);

    let mut out = b"%PDF-1.7\n".to_vec();
    let mut in_file = std::collections::BTreeMap::new();
    let mut write = |out: &mut Vec<u8>, num: u32, body: &[u8]| {
        in_file.insert(num, out.len());
        out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };
    write(&mut out, 1, b"<</Type/Catalog/Pages 2 0 R>>");
    for (num, body) in plain {
        write(&mut out, *num, body);
    }
    let mut objstm = format!(
        "<</Type/ObjStm {objstm_dict}/Length {}>>\nstream\n",
        data.len()
    )
    .into_bytes();
    objstm.extend_from_slice(&data);
    objstm.extend_from_slice(b"\nendstream");
    write(&mut out, OBJSTM, &objstm);

    let xref_num = compressed
        .iter()
        .map(|&(n, _)| n)
        .chain(in_file.keys().copied())
        .max()
        .unwrap()
        + 1;
    let xref_offset = out.len();
    let mut rows = Vec::new();
    let mut index = String::new();
    if let Some(first) = leading {
        for _ in 0..3 {
            rows.push(1u8);
            rows.extend_from_slice(&9u64.to_be_bytes());
            rows.extend_from_slice(&0u64.to_be_bytes());
        }
        index = format!("/Index[{first} 3 0 {}]", xref_num + 1);
    }
    for num in 0..=xref_num {
        let (kind, field2, field3) = if num == xref_num {
            (1u8, xref_offset as u64, 0u64)
        } else if let Some(&off) = in_file.get(&num) {
            (1, off as u64, 0)
        } else if let Some(&(_, index)) = compressed.iter().find(|&&(n, _)| n == num) {
            (2, u64::from(OBJSTM), index)
        } else {
            (0, 0, 0)
        };
        rows.push(kind);
        rows.extend_from_slice(&field2.to_be_bytes());
        rows.extend_from_slice(&field3.to_be_bytes());
    }
    out.extend_from_slice(
        format!(
            "{xref_num} 0 obj\n<</Type/XRef/Size {}{index}/W[1 8 8]/Root 1 0 R/Length {}>>\nstream\n",
            xref_num + 1,
            rows.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(&rows);
    out.extend_from_slice(
        format!("\nendstream\nendobj\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes(),
    );
    out
}

/// The one page, object 3, written out in the file.
fn plain_page() -> Vec<(u32, Vec<u8>)> {
    vec![(
        3,
        b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]>>".to_vec(),
    )]
}

/// A cross-reference entry names an object in an object stream by its
/// index there, but the object found at that index is one only if its
/// number is the one asked for. Here a thousand more kids of the root
/// pages node are each given index 0, where the root itself is: read by
/// index alone, each kid is the root again, and opening walks the whole
/// tree once for each of them (6 s for this 2 KB file, 47 s for twice the
/// kids).
#[test]
fn an_object_stream_entry_does_not_stand_in_for_another_object() {
    let kids: Vec<u32> = (1000..2000).collect();
    let refs: String = kids.iter().map(|k| format!(" {k} 0 R")).collect();
    let root = format!("<</Type/Pages/Kids[3 0 R{refs}]/Count 1>>");
    let mut compressed = vec![(2, 0)];
    compressed.extend(kids.iter().map(|&k| (k, 0)));
    let pdf = object_stream_pdf(&plain_page(), &[(2, root.as_bytes())], "/N 1", &compressed);

    let start = std::time::Instant::now();
    let doc = PdfDocument::from_bytes(&pdf).unwrap();
    let elapsed = start.elapsed();
    assert!(elapsed.as_secs() < 2, "took {elapsed:?}");
    // The kids are not in the object stream, so none of them is a page
    // node; what stands in for them is up to the page tree.
    assert!(doc.page_count() >= 1, "{}", doc.page_count());
    assert_eq!(doc.render_page(0, 72.0).unwrap().elements().len(), 0);
}

/// A pages node with no pages, for an object looked up at the wrong index
/// to find.
const NO_PAGES: &[u8] = b"<</Type/Pages/Kids[]/Count 0>>";

/// An object at an index past 65,535 is read: the index cut to 16 bits
/// would name the object at index 0, a pages node with no pages.
#[test]
fn an_object_stream_index_past_65535_is_read() {
    let mut stored: Vec<(u64, &[u8])> = vec![(100, NO_PAGES)];
    stored.extend((101..100 + 65_536).map(|n| (n, &b"0"[..])));
    stored.push((2, b"<</Type/Pages/Kids[3 0 R]/Count 1>>"));
    let n = stored.len();
    let pdf = object_stream_pdf(&plain_page(), &stored, &format!("/N {n}"), &[(2, 65_536)]);
    let doc = PdfDocument::from_bytes(&pdf).unwrap();
    assert_eq!(doc.page_count(), 1);
}

/// An object whose cross-reference entry gives the wrong index is still
/// found, by its number, in the object stream the entry names.
#[test]
fn an_object_at_another_index_of_its_object_stream_is_found() {
    let stored: [(u64, &[u8]); 2] = [(5, NO_PAGES), (2, b"<</Type/Pages/Kids[3 0 R]/Count 1>>")];
    let pdf = object_stream_pdf(&plain_page(), &stored, "/N 2", &[(2, 0), (5, 0)]);
    let doc = PdfDocument::from_bytes(&pdf).unwrap();
    assert_eq!(doc.page_count(), 1);
}

/// An object number in an object stream's header that does not fit is not
/// read as the number it wraps to: 4,294,967,298 is not object 2. Here it
/// is a pages node giving its page a 500 by 500 MediaBox, which the page
/// would inherit were it read as object 2; read for what it is, object 2
/// is not there, and the page is found by scanning the file.
#[test]
fn an_object_stream_number_that_does_not_fit_is_not_another_object() {
    let page = vec![(3, b"<</Type/Page/Parent 2 0 R>>".to_vec())];
    let stored: [(u64, &[u8]); 1] = [(
        4_294_967_298,
        b"<</Type/Pages/Kids[3 0 R]/Count 1/MediaBox[0 0 500 500]>>",
    )];
    let pdf = object_stream_pdf(&page, &stored, "/N 1", &[(2, 0)]);
    let sizes: Vec<_> = PdfDocument::from_bytes(&pdf)
        .map(|doc| {
            (0..doc.page_count())
                .map(|i| doc.page_size(i).ok())
                .collect()
        })
        .unwrap_or_default();
    assert!(!sizes.contains(&Some((500.0, 500.0))), "{sizes:?}");
}

/// An object stream's `/N`, huge or negative, reserves nothing: the header
/// is read for as many objects as it holds.
#[test]
fn an_object_stream_count_reserves_nothing() {
    for n in ["1000000000000000", "-1", "9223372036854775807"] {
        let stored: [(u64, &[u8]); 1] = [(2, b"<</Type/Pages/Kids[3 0 R]/Count 1>>")];
        let pdf = object_stream_pdf(&plain_page(), &stored, &format!("/N {n}"), &[(2, 0)]);
        load_and_render(&pdf);
    }
}

/// An object stream's `/First` or an offset in its header, huge or
/// negative, does not overflow the arithmetic that finds an object.
#[test]
fn an_object_stream_offset_that_overflows_is_refused() {
    let pages: &[u8] = b"<</Type/Pages/Kids[3 0 R]/Count 1>>";
    let cases = [
        ("2 0 ", "/N 1 /First 18446744073709551615"),
        ("2 0 ", "/N 1 /First -1"),
        ("2 0 ", "/N 1 /First 9223372036854775807"),
        ("2 18446744073709551615 ", "/N 1 /First 23"),
        ("2 9223372036854775807 ", "/N 1 /First 22"),
        ("2 -5 ", "/N 1 /First 5"),
    ];
    for (header, dict) in cases {
        let pdf = object_stream_pdf_raw(&plain_page(), header, pages, dict, &[(2, 0)], None);
        load_and_render(&pdf);
    }
}

/// A cross-reference subsection whose object numbers run past the last
/// one there can be, or start below 0, gives those entries no object
/// rather than wrapping (or, with overflow checks, panicking).
#[test]
fn a_cross_reference_subsection_past_the_last_object_number_is_ignored() {
    let body = one_page_doc(b"", b"", &[]);
    for first in ["4294967295", "-1"] {
        // A subsection ahead of the real one, in the same table, so no
        // offset moves.
        let extra = format!("xref\n{first} 3\n{}", "0000000009 00000 n \n".repeat(3));
        let pdf = String::from_utf8_lossy(&body).replacen("xref\n", &extra, 1);
        let doc = PdfDocument::from_bytes(pdf.as_bytes()).unwrap();
        assert_eq!(doc.page_count(), 1, "first object {first}");
    }
}

/// The same for a cross-reference stream's `/Index`.
#[test]
fn a_cross_reference_stream_index_past_the_last_object_number_is_ignored() {
    let pages: &[u8] = b"<</Type/Pages/Kids[3 0 R]/Count 1>>";
    for first in [4_294_967_295, -1] {
        let mut header = String::new();
        header.push_str("2 0 ");
        let pdf = object_stream_pdf_raw(
            &plain_page(),
            &header,
            pages,
            &format!("/N 1 /First {}", header.len()),
            &[(2, 0)],
            Some(first),
        );
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert_eq!(doc.page_count(), 1, "first object {first}");
    }
}

/// A Lab colour space whose `/Range` is reversed. The a*/b* clamp took its
/// bounds from the file with `f64::clamp`, which panics on a reversed pair,
/// so one fill in this space took the process down. A fill and an image
/// reach it by different paths: the reader converts the fill, the renderer
/// the image's samples.
#[test]
fn a_reversed_lab_range_does_not_panic() {
    let page = b"/Resources<</ColorSpace<</CS0[/Lab<</WhitePoint[0.9505 1 1.089]\
                 /Range[100 -100 -100 100]>>]>>>>";
    let contents = b"/CS0 cs 50 10 10 sc 0 0 50 50 re f\n\
                     q 50 0 0 50 0 0 cm BI /W 1 /H 1 /CS /CS0 /BPC 8 ID \x80\x10\x10 EI Q";
    let pdf = one_page_doc(page, contents, &[]);
    let doc = PdfDocument::from_bytes(&pdf).unwrap();
    let _ = doc.render_page(0, 72.0);
}
