// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Type 0 fonts whose descendants are Type 0 fonts (PLRM 5.10.3).
//!
//! stet gave a nested Type 0 font each character code as a string of its
//! own, so a nested font that maps two bytes raised `rangecheck`, a font an
//! escape selected in a nested font lasted one character, an escape could
//! not select in the font above, and the matrices of the fonts between the
//! root and the base font were joined one by one at each show in place of
//! being carried down when the fonts are made.
//!
//! Except where a test says otherwise, the characters and matrices are the
//! ones Ghostscript gives.

use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
use stet::{DisplayElement, Interpreter};
use stet_fonts::geometry::PathSegment;

/// - `/A` … `/H`: Type 3 fonts 1000 units wide whose every glyph prints the
///   font's name and the character code.
/// - `name fmaptype [descendants] << extras >> matrix comp`: a Type 0 font
///   whose font number `n` is descendant `n` modulo their number.
/// - `font string chars`: the string's characters, or the error.
const PRELUDE: &str = r#"
/pr { print } bind def
[/A /B /C /D /E /F /G /H] {
  /T exch def
  << /FontType 3 /Tag T /FontMatrix [.001 0 0 .001 0 0] /FontBBox [0 0 1000 1000]
     /Encoding 256 array 0 1 255 { 1 index exch /.notdef put } for
     /BuildChar { exch /Tag get =string cvs pr =string cvs pr ( ) pr
       1000 0 setcharwidth 0 0 1000 1000 rectfill } >> T exch definefont pop
} forall
/I [1 0 0 1 0 0] def
/comp { 10 dict begin
  /M exch def /X exch def /FD exch def /FT exch def /N exch def
  /FD [ FD { findfont } forall ] def
  N << /FontType 0 /FMapType FT /FontMatrix M /FDepVector FD
       /Encoding [ 0 1 255 { FD length mod } for ] X { } forall >>
  end definefont pop } bind def
/err { stopped { clear $error /errorname get =string cvs (!) pr pr } if (; ) pr } def
/chars { 2 dict begin /S exch def /F exch def
  { F findfont setfont S stringwidth pop pop } err end } def
/N2 2 [/A /B] << >> I comp
/N4 4 [/C /D] << >> I comp
/N5 5 [/E /F] << >> I comp
/N6 6 [/G /H] << /SubsVector <010100> >> I comp
/matrix. { /FontMatrix get { 1000 mul round cvi =string cvs pr ( ) pr } forall (| ) pr } def
"#;

/// What a program prints.
#[derive(Clone, Default)]
struct Output(Rc<RefCell<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What `body` prints after [`PRELUDE`].
fn printed(body: &str) -> String {
    let out = Output::default();
    let mut interp = Interpreter::builder().build();
    interp.context().stdout = Box::new(out.clone());
    interp
        .exec(format!("{PRELUDE}\n{body}\nflush").as_bytes())
        .expect("runs");
    let printed = String::from_utf8_lossy(&out.0.borrow()).into_owned();
    printed.trim_end().to_string()
}

/// "If the descendant of a nonmodal Type 0 font is itself a nonmodal Type 0
/// font, the second part (character code) of the value extracted from the
/// show string is used in place of the first byte that would be extracted by
/// the descendant font's mapping algorithm."
#[test]
fn a_nonmodal_parents_character_code_is_the_childs_first_byte() {
    for (font, string, expected) in [
        ("2 [/N2 /C]", "000141 000042", "B65 A66 ;"),
        ("2 [/N2 /C]", "0143 000041", "C67 A65 ;"),
        ("2 [/N4]", "0041 00C1", "C65 D65 ;"),
        ("2 [/N5]", "000041 000081 000102", "E65 F1 E2 ;"),
        ("2 [/N6]", "000041 000141", "G65 H65 ;"),
        // Whatever the number of bits it has: 1/7 gives seven.
        ("4 [/N2 /N2]", "0141 8142", "B65 B66 ;"),
        ("5 [/N2]", "000141 008142", "B65 B66 ;"),
        ("4 [/N4 /N4]", "41 C1", "C65 C65 ;"),
        // A string that ends inside a nested code.
        ("2 [/N2 /C]", "0001", "!rangecheck;"),
    ] {
        let body = format!("/P {font} << >> I comp /P <{string}> chars");
        assert_eq!(printed(&body), expected, "{font} <{string}>");
    }
}

#[test]
fn fonts_nest_three_deep_and_under_subs_vectors() {
    assert_eq!(
        printed(
            "/P 2 [/N2 /C] << >> I comp /Q 2 [/P] << >> I comp /Q <00000141> chars \
             /R 6 [/A /N2] << /SubsVector <010100> >> I comp /R <0041 010041 010143> chars"
        ),
        "B65 ; A65 A65 B67 ;"
    );
}

/// "If the parent of a nonmodal font is a modal font, the modal font's
/// escape or shift code is recognized only when it appears as the first
/// byte of a multiple-byte mapping sequence for the nonmodal font."
#[test]
fn escapes_and_shifts_are_seen_only_at_the_start_of_a_code() {
    assert_eq!(
        printed(
            "/P 3 [/N2 /N4] << >> I comp \
             /P <0041 FF01 41 C1 FF00 0142 00FF> chars \
             /S 8 [/N2 /N4] << >> I comp \
             /S <0041 0E 41 C1 0F 0142 000E> chars"
        ),
        "A65 C65 D65 B66 A255 ; A65 C65 D65 B66 A14 ;"
    );
}

/// An escape selects in the nearest modal font above the font last
/// selected, where it lasts; one escape more, in the font above that.
#[test]
fn escapes_select_in_nested_escape_fonts_and_ascend_from_them() {
    let fonts = "/E1 3 [/A /B] << >> I comp /E2 3 [/C /D] << >> I comp \
                 /Q 3 [/E1 /E2 /G] << >> I comp /S 7 [/E1 /E2 /G /H] << >> I comp";
    for (font, string, expected) in [
        ("Q", "4142", "A65 A66 ;"),
        // Font 1 of the root, which starts in its own font 0.
        ("Q", "FF01 4142", "C65 C66 ;"),
        // The first escape of a string is the root's, the second then E2's.
        ("Q", "FF01 FF01 4142", "D65 D66 ;"),
        // After a byte, E1 has selected A, and the escape is E1's.
        ("Q", "41 FF01 4142", "A65 B65 B66 ;"),
        // Escape-escape is the root's, whose font 2 is a base font, so the
        // escape after it is the root's too.
        ("Q", "41 FFFF02 41 FF01 42", "A65 G65 C66 ;"),
        ("Q", "41 FFFF01 FF01 41", "A65 D65 ;"),
        ("Q", "41 FFFF01 FFFF02 41", "A65 G65 ;"),
        ("Q", "41 FF01", "A65 ;"),
        // An FMapType 7 root.
        (
            "S",
            "41 FFFF01 42 FF01 43 FF00 44 FFFF02 45 FF00 46",
            "A65 C66 D67 C68 G69 A70 ;",
        ),
    ] {
        let body = format!("{fonts} /{font} <{string}> chars");
        assert_eq!(printed(&body), expected, "{font} <{string}>");
    }
}

/// The root has no font above it: escape-escape there selects its font 0,
/// and passes the second escape to it. That is what PLRM 5.10.3 says;
/// Ghostscript takes it for font number 255. With an FMapType 3 font at
/// font 0 the escape passed down is that font's own.
#[test]
fn escape_escape_in_the_root_is_passed_to_font_0() {
    assert_eq!(
        printed(
            "/E1 3 [/A /B] << >> I comp /Q 3 [/E1 /C] << >> I comp \
             /E1 <42 FF01 42 FFFF 43> chars /Q <FF01 41 FFFF01 42> chars \
             /N 3 [/N2 /C] << >> I comp /N <FF01 41 FFFF 41> chars"
        ),
        "A66 B66 A255 A67 ; C65 B66 ; C65 B65 ;"
    );
}

/// "The `EscChar` entry of the root font overrides the `EscChar` entry of
/// descendant escape-mapped fonts."
#[test]
fn the_roots_escape_overrides_its_descendants() {
    assert_eq!(
        printed(
            "/E1 3 [/A /B] << >> I comp /E2 3 [/C /D] << /EscChar 16#1B >> I comp \
             /P 3 [/E1 /E2] << >> I comp /P <FF01 1B 41 FF01 1B> chars \
             /Q 3 [/E1 /E2] << /EscChar 16#1B >> I comp /Q <41 1B01 42 FF 1B1B01 44> chars"
        ),
        "C27 C65 D27 ; A65 B66 B255 C68 ;"
    );
}

/// `definefont` refuses the descendants PLRM 5.10.3 does, as `composefont`
/// does: FMapType 7 and 8 anywhere, and 3 under any but 3 and 7.
#[test]
fn definefont_refuses_modal_fonts_under_others() {
    for parent in 2..=8 {
        for child in 2..=8 {
            let allowed = match child {
                3 => matches!(parent, 3 | 7),
                7 | 8 => false,
                _ => true,
            };
            let got = printed(&format!(
                "/Ch {child} [/A] << /SubsVector <00> >> I comp \
                 {{ /Pa {parent} [/Ch] << /SubsVector <00> >> I comp }} err"
            ));
            let expected = if allowed { ";" } else { "!invalidfont;" };
            assert_eq!(got, expected, "{child} under {parent}");
        }
    }
}

/// "Nested to a maximum depth of five levels."
#[test]
fn six_levels_are_an_invalidfont() {
    let mut fonts = String::from("/L0 /A findfont definefont pop /K0 /A findfont definefont pop ");
    for n in 1..=6 {
        let below = n - 1;
        fonts += &format!("/L{n} 4 [/L{below}] << >> I comp /K{n} 3 [/K{below}] << >> I comp ");
    }
    assert_eq!(
        printed(&format!(
            "{fonts} /L5 <41> chars /K5 <41> chars /L6 <41> chars /K6 <41> chars"
        )),
        "A65 ; A65 ; !invalidfont; !invalidfont;"
    );
}

/// A font a program has put in its own `FDepVector` ends the same way, in
/// `makefont` and in a show.
#[test]
fn a_font_that_is_its_own_descendant_ends() {
    assert_eq!(
        printed(
            "/v [/A findfont] def \
             /Y << /FontType 0 /FMapType 4 /FontMatrix I /Encoding [0] /FDepVector v >> definefont pop \
             v 0 /Y findfont put \
             /Y <41> chars { /Y findfont 2 scalefont pop } err"
        ),
        "!invalidfont; !invalidfont;"
    );
}

/// `definefont` carries a matrix that is not the identity into each Type 0
/// descendant, and `makefont`, `scalefont` and `selectfont` carry theirs all
/// the way down, but neither into base fonts.
#[test]
fn matrices_are_carried_into_type_0_descendants() {
    let fonts = "/In 2 [/A /B] << >> [3 0 0 3 0 0] comp \
                 /Mid 2 [/In /A] << >> [2 0 0 2 0 0] comp \
                 /Out 2 [/Mid /B] << >> [1 0 0 1 5 7] comp \
                 /tree { { dup matrix. dup /FDepVector known { /FDepVector get 0 get } { exit } ifelse } \
                   loop pop } def ";
    for (font, expected) in [
        ("/In findfont", "3000 0 0 3000 0 0 | 1 0 0 1 0 0 |"),
        (
            "/Mid findfont",
            "2000 0 0 2000 0 0 | 6000 0 0 6000 0 0 | 1 0 0 1 0 0 |",
        ),
        (
            "/Out findfont",
            "1000 0 0 1000 5000 7000 | 2000 0 0 2000 5000 7000 | \
             6000 0 0 6000 5000 7000 | 1 0 0 1 0 0 |",
        ),
        (
            "/Mid findfont [1 0 0 4 0 0] makefont",
            "2000 0 0 8000 0 0 | 6000 0 0 24000 0 0 | 1 0 0 1 0 0 |",
        ),
        (
            "/Mid findfont 10 scalefont",
            "20000 0 0 20000 0 0 | 60000 0 0 60000 0 0 | 1 0 0 1 0 0 |",
        ),
        (
            "/Mid 10 selectfont currentfont",
            "20000 0 0 20000 0 0 | 60000 0 0 60000 0 0 | 1 0 0 1 0 0 |",
        ),
    ] {
        assert_eq!(printed(&format!("{fonts} {font} tree")), expected, "{font}");
    }
    // The fonts they were made from are as they were.
    assert_eq!(
        printed(&format!(
            "{fonts} /Mid findfont 10 scalefont pop /Mid findfont tree /In findfont tree"
        )),
        "2000 0 0 2000 0 0 | 6000 0 0 6000 0 0 | 1 0 0 1 0 0 | 3000 0 0 3000 0 0 | 1 0 0 1 0 0 |"
    );
    // An identity matrix leaves the descendants themselves.
    assert_eq!(
        printed(&format!(
            "{fonts} /Z 2 [/In] << >> I comp \
             /Z findfont /FDepVector get 0 get /In findfont eq {{ (same) pr }} if"
        )),
        "same"
    );
}

/// A font listed twice is copied once, so the copies a deep font takes are
/// as many as its fonts, not as the ways down to them: 256⁴ here.
#[test]
fn makefont_copies_each_descendant_once() {
    assert_eq!(
        printed(
            "/wide { /f exch findfont def /n exch def \
               n << /FontType 0 /FMapType 4 /FontMatrix I /Encoding [0 1] \
                    /FDepVector [ 256 { f } repeat ] >> definefont pop } def \
             /W1 /A wide /W2 /W1 wide /W3 /W2 wide /W4 /W3 wide /W5 /W4 wide \
             /W5 findfont 2 scalefont matrix."
        ),
        "2000 0 0 2000 0 0 |"
    );
}

/// The fonts `definefont` makes for a font go in that font's VM, whatever VM
/// is current: a global font may not hold local ones, and a local font's
/// descendants may hold local values.
#[test]
fn the_fonts_definefont_makes_are_in_the_fonts_own_vm() {
    for vm in ["true", "false"] {
        assert_eq!(
            printed(&format!(
                "{vm} setglobal \
                 /base << /FontType 3 /FontMatrix [1 0 0 1 0 0] /FontBBox [0 0 1 1] \
                   /Encoding [/.notdef] /BuildChar {{ }} >> def \
                 /in << /FontType 0 /FMapType 4 /FontMatrix [2 0 0 2 0 0] /Encoding [0] \
                   /FDepVector [base] >> def \
                 /out << /FontType 0 /FMapType 4 /FontMatrix [3 0 0 3 0 0] /Encoding [0] \
                   /FDepVector [in] >> def \
                 false setglobal /O out definefont \
                 /FDepVector get dup gcheck =string cvs pr ( ) pr \
                 0 get dup gcheck =string cvs pr ( ) pr \
                 /FontMatrix get dup gcheck =string cvs pr ( ) pr 0 get =string cvs pr"
            )),
            format!("{vm} {vm} {vm} 6.0"),
        );
    }
}

/// `definefont` inserts the escape and shift codes a font's mapping needs
/// (PLRM Table 5.8).
#[test]
fn definefont_inserts_the_escape_and_shift_codes() {
    assert_eq!(
        printed(
            "/show. { findfont exch get =string cvs pr ( ) pr } def \
             /E 3 [/A] << >> I comp /EscChar /E show. \
             /E 7 [/A] << >> I comp /EscChar /E show. \
             /E 8 [/A] << >> I comp /ShiftIn /E show. /ShiftOut /E show. \
             /E 2 [/A] << >> I comp /E findfont /EscChar known =string cvs pr"
        ),
        "255 255 15 14 false"
    );
}

/// Under a CMap the code a mapping gives is the nested font's whole code:
/// "no additional bytes will be consumed from the show string" (PLRM
/// 5.11.5). Ghostscript gives the nested font the code's last byte and
/// takes the rest from the string.
#[test]
fn a_cmaps_code_is_mapped_by_the_nested_font() {
    let cmap = "/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
                /CMapName /CM def /CMapType 1 def \
                1 begincodespacerange <00> <FF> endcodespacerange \
                0 usefont 2 beginbfchar <41> <0141> <42> <0042> endbfchar \
                1 usefont 2 beginbfchar <61> <C1> <62> <41> endbfchar \
                endcmap CMapName currentdict /CMap defineresource pop end end \
                /C9 /CM [/N2 findfont /N4 findfont] composefont pop ";
    assert_eq!(
        printed(&format!("{cmap} /C9 <41426162> chars")),
        "B65 A66 D65 C65 ;"
    );
    // The CMap-keyed font nested in its turn: the parent's character code is
    // its first byte.
    assert_eq!(
        printed(&format!(
            "{cmap} /P 3 [/A /C9] << >> I comp /P <41 FF01 61 41 FF00 41> chars \
             /R 2 [/A /C9] << >> I comp /R <0161 0041 0142> chars"
        )),
        "A65 D65 B65 A65 ; D65 A65 A66 ;"
    );
}

/// Bytes too few for a nested CMap's codes end the string, as they do in a
/// CMap-keyed font that is not nested.
#[test]
fn bytes_too_few_for_a_nested_cmap_end_the_string() {
    assert_eq!(
        printed(
            "/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
             /CMapName /CM def /CMapType 1 def \
             1 begincodespacerange <0000> <FFFF> endcodespacerange \
             1 beginbfchar <0141> <41> endbfchar \
             endcmap CMapName currentdict /CMap defineresource pop end end \
             /C9 /CM [/B findfont] composefont pop /C9 <014101> chars \
             /P 3 [/A /C9] << >> I comp /P <41 FF01 014101> chars \
             /S 2 [/A /C9] << >> I comp /S <010141 0141> chars"
        ),
        "B65 ; A65 B65 ; B65 ;"
    );
}

/// `widthshow` compares with the font number and code in "the immediate
/// parent of the selected base font", put together by its FMapType: f · 128
/// + c for 4 and 5, f · 256 + c for the rest (PLRM).
#[test]
fn widthshow_keys_on_the_immediate_parent() {
    let ws = "/P 2 [/A /N2 /N4 /N5] << >> I comp \
              /ws { /c exch def /S exch def findfont setfont 0 0 moveto 100 0 c S widthshow \
                currentpoint pop 50 gt { (yes ) } { (no ) } ifelse pr } def \
              /A { } def ";
    for (call, hit) in [
        ("/P <010141> 16#0141 ws", true),
        ("/P <010141> 16#010141 ws", false),
        ("/P <02C1> 16#C1 ws", true),
        ("/P <02C1> 16#0141 ws", false),
        ("/N4 <C1> 16#C1 ws", true),
        ("/N4 <C1> 16#0141 ws", false),
        ("/N5 <0081> 16#81 ws", true),
        ("/P <0041> 16#41 ws", true),
    ] {
        let got = printed(&format!("{ws} {call}"));
        let expected = if hit { "yes" } else { "no" };
        assert!(got.ends_with(expected), "{call}: {got}");
    }
}

/// `cshow` gives its procedure each character of the base fonts, its width,
/// and the base font with the matrix of its immediate parent, which holds
/// all the others'; `rootfont` is the font shown.
#[test]
fn cshow_gives_the_base_font_at_the_whole_fonts_size() {
    assert_eq!(
        printed(
            "/In 2 [/A /B] << >> [3 0 0 3 0 0] comp /Mid 2 [/In /C] << >> [2 0 0 2 0 0] comp \
             /Mid findfont setfont \
             { (<) pr pop cvi =string cvs pr ( ) pr =string cvs pr ( ) pr \
               currentfont /Tag get =string cvs pr \
               currentfont /FontMatrix get 0 get 1000 mul round cvi =string cvs pr \
               rootfont /Mid findfont eq { (>) pr } if } <000142 0143> cshow"
        ),
        "B66 <6 66 B6>C67 <2 67 C2>"
    );
}

/// The device bounding boxes of the fills `body` draws after [`PRELUDE`] on
/// a 400 × 200 page at 72 dpi.
fn fills(body: &str) -> Vec<[i32; 4]> {
    let ps =
        format!("%!PS\n<< /PageSize [400 200] >> setpagedevice\n{PRELUDE}\n{body}\nshowpage\n");
    let mut interp = Interpreter::builder().suppress_output().build();
    let pages = interp
        .render_to_display_list(ps.as_bytes(), 72.0)
        .expect("renders");
    pages[0]
        .display_list
        .elements()
        .iter()
        .filter_map(|e| match e {
            DisplayElement::Fill { path, .. } => {
                let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
                for s in &path.segments {
                    if let PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) = *s {
                        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                    }
                }
                Some(b.map(|v| v.round() as i32))
            }
            _ => None,
        })
        .collect()
}

/// Each way of showing sets each glyph once at the whole font's size, moved
/// by its translation, and moves by the glyph's width, the spacing or the
/// displacement.
#[test]
fn every_show_draws_nested_fonts() {
    // Glyphs 20 and 10 points wide, drawn 5 to the right and 10 up.
    let fonts = "/In 2 [/A /B] << >> [2 0 0 2 0 0] comp \
                 /Out 2 [/In /C] << >> [1 0 0 1 .5 1] comp \
                 /Out findfont 10 scalefont setfont 10 50 moveto ";
    let boxes = |xs: [i32; 2]| vec![[xs[0], 120, xs[0] + 20, 140], [xs[1], 130, xs[1] + 10, 140]];
    for (show, xs) in [
        ("<000141 0141> show", [15, 35]),
        ("3 0 <000141 0141> ashow", [15, 38]),
        ("7 0 16#0141 <000141 0141> widthshow", [15, 42]),
        ("<000141 0141> [40 0] xshow", [15, 55]),
        ("<000141 0141> false charpath fill", [15, 35]),
    ] {
        let got = fills(&format!("{fonts} {show}"));
        if show.ends_with("fill") {
            assert_eq!(got, [[15, 120, 45, 140]], "{show}");
        } else {
            assert_eq!(got, boxes(xs), "{show}");
        }
    }
}
