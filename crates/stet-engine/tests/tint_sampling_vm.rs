// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Sampling a tint transform into a table frees what the transform
//! allocated.
//!
//! The first paint or image in a Separation or DeviceN space runs its tint
//! transform at every point of a grid — 256 times for one colorant, 83,521
//! for four — and stet has no garbage collector. `pdftops` writes tint
//! transforms that begin `2 array 1 array`, so each sampling left thousands
//! of arrays behind, and a page that set a four-colorant space 41 times ran
//! out of VM. PLRM 3e requires a tint transform to be a pure function, so
//! the sampling runs inside a save the interpreter restores.
//!
//! The rest of these tests are the transforms that break that rule: what
//! they leave on the stacks, write into older objects or leave open must
//! not survive the restore in a form that names what it freed. Debug builds
//! audit for such references after every restore, so a test here that
//! leaves one panics. They watch the first `image` in a space, which only
//! samples: `setcolorspace` calls the transform once, outside the save, to
//! set the initial colour as `setcolor` does, and what that call does
//! stays.

use stet_core::context::Context;
use stet_core::device::SpotColorSpace;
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

fn top_int(ctx: &mut Context) -> i64 {
    match ctx.o_stack.pop().expect("operand expected").value {
        PsValue::Int(v) => v,
        other => panic!("expected an integer, got {other:?}"),
    }
}

fn top_bool(ctx: &mut Context) -> bool {
    match ctx.o_stack.pop().expect("operand expected").value {
        PsValue::Bool(v) => v,
        other => panic!("expected a boolean, got {other:?}"),
    }
}

/// Local array slots and entities in use.
fn arrays(ctx: &Context) -> (usize, usize) {
    (
        ctx.arrays.local.allocated_objects(),
        ctx.arrays.local.entities.len(),
    )
}

/// Local array slots and entities `src` leaves in use.
fn left_by(ctx: &mut Context, src: &str) -> (usize, usize) {
    let before = arrays(ctx);
    run(ctx, src);
    let after = arrays(ctx);
    (after.0 - before.0, after.1 - before.1)
}

/// The tint table of the last fill: its first and last samples.
fn table_ends(ctx: &Context) -> (Vec<f32>, Vec<f32>) {
    let table = ctx
        .current_display_list()
        .elements()
        .iter()
        .rev()
        .find_map(|element| match element {
            DisplayElement::Fill { params, .. } => params.spot_color.as_ref(),
            _ => None,
        })
        .map(|spot| match &spot.color_space {
            SpotColorSpace::Separation { tint_table, .. }
            | SpotColorSpace::DeviceN { tint_table, .. } => tint_table.clone(),
            _ => panic!("unexpected spot colour space"),
        })
        .expect("the fill has a tint table");
    let n = table.num_outputs as usize;
    (
        table.data[..n].to_vec(),
        table.data[table.data.len() - n..].to_vec(),
    )
}

/// A Separation space over DeviceCMYK whose tint transform runs `body`
/// before returning `0 0 0 tint`, defined as `/cs`, and `/img`, which shows a 4×1
/// image in the current space.
fn separation(body: &str) -> String {
    format!(
        "/cs [/Separation /Spot /DeviceCMYK {{ {body} 0 0 0 4 -1 roll }}] def\n\
         /d << /ImageType 1 /Width 4 /Height 1 /BitsPerComponent 8 /Decode [0 1]\n\
               /ImageMatrix [4 0 0 1 0 0] /DataSource <00407FFF> >> def\n\
         /img {{ d image }} def\n"
    )
}

#[test]
fn painting_frees_what_the_tint_transform_allocates() {
    let mut c = ctx();
    run(&mut c, &separation("2 array 1 array pop pop"));
    run(
        &mut c,
        "/once { cs setcolorspace 0 0 1 1 rectfill } def once\n\
         /many { 50 { once } repeat } def\n",
    );
    let before = arrays(&c);

    run(&mut c, "many\n");

    // What is left is the call that sets the initial colour, 3 slots in 2
    // arrays a time; the 256 samples left 256 times that.
    let after = arrays(&c);
    assert_eq!(
        (after.0 - before.0, after.1 - before.1),
        (50 * 3, 50 * 2),
        "sampling left arrays behind"
    );
    assert_eq!(
        table_ends(&c),
        (vec![0.0; 4], vec![0.0, 0.0, 0.0, 1.0]),
        "the table is the transform's"
    );
}

#[test]
fn a_devicen_space_frees_what_its_tint_transform_allocates() {
    let mut c = ctx();
    run(
        &mut c,
        "/cs [/DeviceN [/A /B] /DeviceCMYK { 4 array pop 0 0 4 2 roll }] def\n\
         /once { cs setcolorspace 0 0 1 1 rectfill } def once\n\
         /many { 5 { once } repeat } def\n",
    );
    let before = arrays(&c);
    run(&mut c, "many\n");
    // The initial colour's call, one 4-slot array a time, against 1,089
    // samples.
    let after = arrays(&c);
    assert_eq!(
        (after.0 - before.0, after.1 - before.1),
        (5 * 4, 5),
        "sampling left arrays behind"
    );
    assert_eq!(
        table_ends(&c),
        (vec![0.0; 4], vec![0.0, 0.0, 1.0, 1.0]),
        "the table is the transform's"
    );
}

#[test]
fn image_frees_what_the_tint_transform_allocates() {
    let mut c = ctx();
    run(&mut c, &separation("2 array 1 array pop pop"));
    // A space is sampled once, by the first image in it, so each image
    // here is in a space just set.
    run(
        &mut c,
        "cs setcolorspace img\n\
         /set { 20 { cs setcolorspace } repeat } def\n\
         /set_and_draw { 20 { cs setcolorspace img } repeat } def\n",
    );
    let set = left_by(&mut c, "set\n");
    let set_and_draw = left_by(&mut c, "set_and_draw\n");
    assert_eq!(set_and_draw, set, "sampling for image left arrays behind");
}

#[test]
fn what_a_tint_transform_leaves_on_the_stack_is_discarded() {
    let mut c = ctx();
    // An array under each result: the table takes the four results.
    run(&mut c, &separation("3 array exch"));
    run(&mut c, "cs setcolorspace clear (below) img count\n");
    assert_eq!(top_int(&mut c), 1, "only the program's operand is left");
}

#[test]
fn a_new_object_moved_under_the_program_operands_becomes_null() {
    let mut c = ctx();
    // Each call rolls a new array to the bottom of the whole stack.
    run(&mut c, &separation("1 array count 1 roll"));
    run(&mut c, "cs setcolorspace clear /a /b img count\n");
    assert_eq!(top_int(&mut c), 2, "the stack keeps its depth");
    for obj in c.o_stack.as_slice() {
        assert!(
            matches!(obj.value, PsValue::Null | PsValue::Name(_)),
            "an object the restore freed is still on the stack: {obj:?}"
        );
    }
}

#[test]
fn a_dictionary_a_tint_transform_leaves_begun_is_ended() {
    let mut c = ctx();
    run(&mut c, &separation("1 dict begin"));
    run(
        &mut c,
        "cs setcolorspace countdictstack img countdictstack eq\n",
    );
    assert!(top_bool(&mut c), "the dictionary stack is as it was");
}

#[test]
fn a_save_a_tint_transform_leaves_open_is_restored() {
    let mut c = ctx();
    run(&mut c, &separation("save pop"));
    run(
        &mut c,
        "cs setcolorspace vmstatus pop pop img vmstatus pop pop eq\n",
    );
    assert!(top_bool(&mut c), "the save level is as it was");
}

#[test]
fn what_a_tint_transform_writes_into_older_objects_is_undone() {
    let mut c = ctx();
    run(&mut c, &separation("userdict /seen 2 array put"));
    run(
        &mut c,
        "cs setcolorspace userdict /seen undef img userdict /seen known\n",
    );
    assert!(!top_bool(&mut c), "the write is undone with the rest");
}

#[test]
fn a_tint_transform_that_fails_leaves_nothing_behind() {
    let mut c = ctx();
    run(
        &mut c,
        "/cs [/Separation /Spot /DeviceCMYK { 2 array pop no_such_name }] def\n\
         /d << /ImageType 1 /Width 4 /Height 1 /BitsPerComponent 8 /Decode [0 1]\n\
               /ImageMatrix [4 0 0 1 0 0] /DataSource <00407FFF> >> def\n\
         /set { cs { setcolorspace } stopped pop clear } def\n\
         /img { mark { d image } stopped pop cleartomark } def\n\
         set img\n\
         /sets { 20 { set } repeat } def\n\
         /sets_and_draws { 20 { set img } repeat } def\n",
    );
    let set = left_by(&mut c, "sets\n");
    let set_and_draw = left_by(&mut c, "sets_and_draws count\n");
    assert_eq!(top_int(&mut c), 0, "the stack is as it was");
    assert_eq!(set_and_draw, set, "sampling left arrays behind");
}

#[test]
fn a_space_set_inside_a_tint_transform_is_freed_with_it() {
    let mut c = ctx();
    run(
        &mut c,
        "/inner [/Separation /In /DeviceCMYK { 2 array pop 0 0 0 4 -1 roll }] def\n",
    );
    // Each of the 256 samples sets `inner` and paints in it, which samples
    // `inner`, whose own 256 samples allocate.
    run(
        &mut c,
        &separation("inner setcolorspace 0 0 1 1 rectfill 3 array pop"),
    );
    run(
        &mut c,
        "cs setcolorspace img\n\
         /set { 3 { cs setcolorspace } repeat } def\n\
         /set_and_draw { 3 { cs setcolorspace img } repeat } def\n",
    );
    let set = left_by(&mut c, "set\n");
    let set_and_draw = left_by(&mut c, "set_and_draw count\n");
    assert_eq!(top_int(&mut c), 0, "the stack is as it was");
    assert_eq!(set_and_draw, set, "sampling left arrays behind");
}
