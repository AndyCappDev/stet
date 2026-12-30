// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A Separation or DeviceN space's tint table is built when a paint or an
//! image first needs it, and shared by every copy of the space.
//!
//! The table is the tint transform run at every point of a grid — 256 times
//! for one colorant, 83,521 for four. `setcolorspace` used to build one
//! for every space set, and an image built its own again. A poppler
//! `pdftops` conversion set a four-colorant space 492 times, at 1.3 s a
//! table, and never painted in a tenth of them.
//!
//! The transforms here count their calls in `globaldict`, which the save
//! the sampling runs in does not restore.

use std::sync::Arc;
use stet_core::context::Context;
use stet_core::device::{ImageColorSpace, SpotColorSpace, TintLookupTable};
use stet_core::display_list::DisplayElement;
use stet_core::object::PsValue;

fn ctx() -> Context {
    let mut ctx = Context::new();
    stet_ops::build_system_dict(&mut ctx);
    ctx.exec_sync_fn = Some(stet_engine::eval::exec_sync);
    ctx
}

fn run(ctx: &mut Context, src: &str) {
    stet_engine::eval::parse_and_exec(ctx, src.as_bytes())
        .unwrap_or_else(|e| panic!("PS execution failed: {e:?}\nsource:\n{src}"));
}

/// How many times the transforms have run.
fn calls(ctx: &mut Context) -> i64 {
    run(ctx, "globaldict /n get\n");
    match ctx.o_stack.pop().expect("operand expected").value {
        PsValue::Int(v) => v,
        other => panic!("expected an integer, got {other:?}"),
    }
}

/// `/cs`, a Separation space over `alt` whose transform counts its calls
/// and runs `body`; `/img`, a 4×1 image in the current space; `/box`, a
/// filled square.
fn setup(alt: &str, body: &str) -> String {
    format!(
        "true setglobal globaldict /n 0 put false setglobal\n\
         /cs [/Separation /Spot {alt} {{ globaldict /n 2 copy get 1 add put {body} }}] def\n\
         /d << /ImageType 1 /Width 4 /Height 1 /BitsPerComponent 8 /Decode [0 1]\n\
               /ImageMatrix [4 0 0 1 0 0] /DataSource <00407FFF> >> def\n\
         /img {{ d image }} def\n\
         /box {{ 0 0 1 1 rectfill }} def\n"
    )
}

/// `setup` over DeviceCMYK, the tint as cyan.
fn cmyk_separation() -> String {
    setup("/DeviceCMYK", "0 0 0")
}

/// The tint table of every element that carries one, in order.
fn tables(ctx: &Context) -> Vec<Arc<TintLookupTable>> {
    ctx.current_display_list()
        .elements()
        .iter()
        .filter_map(|element| match element {
            DisplayElement::Fill { params, .. } => {
                params
                    .spot_color
                    .as_ref()
                    .map(|spot| match &spot.color_space {
                        SpotColorSpace::Separation { tint_table, .. }
                        | SpotColorSpace::DeviceN { tint_table, .. } => tint_table.clone(),
                        _ => panic!("unexpected spot colour space"),
                    })
            }
            DisplayElement::Image { params, .. } => match &params.color_space {
                ImageColorSpace::Separation { tint_table, .. }
                | ImageColorSpace::DeviceN { tint_table, .. } => Some(tint_table.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[test]
fn setting_a_space_builds_no_table() {
    let mut c = ctx();
    run(&mut c, &cmyk_separation());
    run(&mut c, "cs setcolorspace cs setcolorspace\n");
    // Each sets its initial colour, as `setcolor` would.
    assert_eq!(calls(&mut c), 2);
}

#[test]
fn the_first_paint_builds_the_table_and_the_rest_reuse_it() {
    let mut c = ctx();
    run(&mut c, &cmyk_separation());
    run(&mut c, "cs setcolorspace box 0.5 setcolor box box\n");
    // The initial colour, 256 samples, and `setcolor`.
    assert_eq!(calls(&mut c), 1 + 256 + 1);
    let tables = tables(&c);
    assert_eq!(tables.len(), 3);
    assert!(tables.iter().all(|t| Arc::ptr_eq(t, &tables[0])));
    assert_eq!(
        &tables[0].data[tables[0].data.len() - 4..],
        [1.0, 0.0, 0.0, 0.0]
    );
}

#[test]
fn copies_of_a_space_share_its_table() {
    let mut c = ctx();
    run(&mut c, &cmyk_separation());
    run(
        &mut c,
        "cs setcolorspace gsave box grestore box\n\
         save box restore box\n\
         gsave gsave box grestore grestore box\n",
    );
    assert_eq!(calls(&mut c), 1 + 256);
    let tables = tables(&c);
    assert_eq!(tables.len(), 6);
    assert!(tables.iter().all(|t| Arc::ptr_eq(t, &tables[0])));
}

#[test]
fn an_image_and_a_paint_share_the_table() {
    let mut c = ctx();
    run(&mut c, &cmyk_separation());
    run(&mut c, "cs setcolorspace img box img\n");
    assert_eq!(calls(&mut c), 1 + 256);
    let tables = tables(&c);
    assert_eq!(tables.len(), 3);
    assert!(tables.iter().all(|t| Arc::ptr_eq(t, &tables[0])));
}

#[test]
fn each_space_set_gets_its_own_table() {
    let mut c = ctx();
    run(&mut c, &cmyk_separation());
    run(&mut c, "cs setcolorspace box cs setcolorspace box\n");
    assert_eq!(calls(&mut c), 2 * (1 + 256));
    let tables = tables(&c);
    assert!(!Arc::ptr_eq(&tables[0], &tables[1]));
}

#[test]
fn an_indexed_space_shares_its_bases_table() {
    let mut c = ctx();
    run(&mut c, &cmyk_separation());
    run(
        &mut c,
        "[/Indexed cs 1 <00FF>] setcolorspace\n\
         /d << /ImageType 1 /Width 2 /Height 1 /BitsPerComponent 8 /Decode [0 255]\n\
               /ImageMatrix [2 0 0 1 0 0] /DataSource <0001> >> def\n\
         img img\n",
    );
    // Palette entry 0, the initial colour; then the base's samples once.
    assert_eq!(calls(&mut c), 1 + 256);
}

#[test]
fn a_transform_that_paints_in_its_own_space_finishes() {
    let mut c = ctx();
    // Asking for the table from inside the transform that is building it
    // would build it again, inside itself, without end.
    run(&mut c, &setup("/DeviceCMYK", "box 0 0 0"));
    run(&mut c, "cs setcolorspace box\n");
    // The initial colour's call paints, and that builds the table.
    assert_eq!(calls(&mut c), 1 + 256);
    let tables = tables(&c);
    assert!(
        !tables.is_empty(),
        "the paint outside the transform has the table"
    );
}

#[test]
fn a_table_converted_from_a_cie_alternate_follows_the_intent() {
    let mut c = ctx();
    run(
        &mut c,
        &setup(
            "[/CIEBasedABC << /WhitePoint [0.9505 1 1.089] >>]",
            "dup dup",
        ),
    );
    run(
        &mut c,
        "/ri currentrenderingintent def cs setcolorspace box\n\
         /Saturation setrenderingintent box\n\
         ri setrenderingintent box\n",
    );
    // `setrenderingintent` converts the current colour again, without
    // running the transform; a table is sampled once for each intent.
    assert_eq!(calls(&mut c), 1 + 2 * 256);
    let tables = tables(&c);
    assert!(!Arc::ptr_eq(&tables[0], &tables[1]));
    assert!(Arc::ptr_eq(&tables[0], &tables[2]));
}
