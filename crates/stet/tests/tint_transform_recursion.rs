// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A Separation space whose tint transform sets that same space, and then
//! the colour.
//!
//! Each round trip is another nested procedure call from an operator, and
//! roughly 200 bytes of input aborted the process on a native stack
//! overflow before calls were limited in depth. Then it never finished:
//! `setcolorspace` sets the initial colour, which runs the transform, which
//! sets the space and the colour again, two calls at every level. When the
//! initial colour fails `setcolorspace` carries on, and so it carried on
//! past each failure at the limit, 2^100 calls in all. It now passes the
//! limit on.
//!
//! These run with the PostScript error handlers loaded. Without them, as in
//! `stet-engine`'s tests, an error is printed and the procedure carries on,
//! so no error reaches `setcolorspace` at all: the recursion there ended
//! only when what sampling left on the operand stack had filled it.

use stet::Interpreter;
use stet_core::object::PsValue;

/// `/CS`, the space, with its transform counting its calls in
/// `globaldict`.
const SPACE: &str = "\
    true setglobal globaldict /n 0 put false setglobal\n\
    /tintproc { } def\n\
    /CS [ /Separation /Spot /DeviceGray\n\
          { globaldict /n 2 copy get 1 add put tintproc } ] def\n\
    /tintproc { 0.5 CS setcolorspace 0.5 setcolor } def\n";

fn interpreter() -> Interpreter {
    Interpreter::builder().suppress_output().build()
}

#[test]
fn self_referential_tint_transform_stops_at_the_limit() {
    let mut interp = interpreter();
    let ctx = interp.context();
    let source =
        format!("{SPACE}{{ CS setcolorspace }} stopped $error /errorname get globaldict /n get\n");
    stet_engine::eval::parse_and_exec(ctx, source.as_bytes()).unwrap();
    let calls = ctx.o_stack.pop().unwrap().as_i64();
    let name = match ctx.o_stack.pop().unwrap().value {
        PsValue::Name(id) => ctx.names.get_bytes(id).to_vec(),
        other => panic!("expected the error's name, got {other:?}"),
    };
    let stopped = ctx.o_stack.pop().unwrap();
    assert!(matches!(stopped.value, PsValue::Bool(true)));
    assert_eq!(name, b"execstackoverflow");
    assert!(calls.is_some_and(|n| n <= 100), "{calls:?} calls");
}
