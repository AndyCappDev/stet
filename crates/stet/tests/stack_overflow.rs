// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! An overflow of the operand, dictionary or execution stack is an error a
//! program can catch with `stopped`, like any other (PLRM).
//!
//! Each ended the job instead: the error handler, which is PostScript, had
//! no room on the stack that was full. The PLRM has the interpreter make
//! that room for the first two before it invokes the handler, and the
//! execution stack may now grow a little past its limit until the
//! handler's `stop` unwinds it. An execution stack overflow was also
//! reported as `stackoverflow`.

use std::cell::RefCell;
use std::rc::Rc;

use stet::Interpreter;

/// A writer that keeps what the interpreter prints.
struct Shared(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `body` and returns what it prints.
fn printed(body: &str) -> String {
    let out = Rc::new(RefCell::new(Vec::new()));
    let mut interp = Interpreter::builder().build();
    interp.context().stdout = Box::new(Shared(out.clone()));
    stet_engine::eval::parse_and_exec(interp.context(), body.as_bytes()).expect("runs");
    let bytes = out.borrow().clone();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Prints whether `proc` stopped, the error, and what is left on the
/// operand stack.
const REPORT: &str = "stopped =only ( ) print $error /errorname get =only ( ) print";

#[test]
fn operand_stack_overflow() {
    // PLRM: the operand stack is replaced by an array of its contents.
    assert_eq!(
        printed(&format!(
            "{{ 1 {{ 7 }} loop }} {REPORT} count =only ( ) print \
             dup length 400 gt =only ( ) print dup 0 get =only ( ) print dup length 1 sub get ="
        )),
        "true stackoverflow 1 true 1 7\n"
    );
}

#[test]
fn dictionary_stack_overflow() {
    // PLRM: an array of the dictionary stack is pushed and the stack is
    // reset to its permanent entries.
    assert_eq!(
        printed(&format!(
            "{{ {{ 1 dict begin }} loop }} {REPORT} countdictstack =only ( ) print \
             dup length =only ( ) print 0 get systemdict eq ="
        )),
        "true dictstackoverflow 3 250 true\n"
    );
    assert_eq!(
        printed(&format!(
            "/f {{ 1 dict begin f }} def {{ f }} {REPORT} countdictstack ="
        )),
        "true dictstackoverflow 3\n"
    );
}

#[test]
fn execution_stack_overflow() {
    assert_eq!(
        printed(&format!(
            "/f {{ f 1 }} def {{ f }} {REPORT} count =only ( ) print countexecstack 9 lt ="
        )),
        "true execstackoverflow 0 true\n"
    );
    assert_eq!(
        printed(&format!("/f {{ [ f ] }} def {{ f }} {REPORT} (|) =")),
        "true execstackoverflow |\n"
    );
    // The handler has its room again for the next overflow.
    assert_eq!(
        printed(&format!(
            "/f {{ f 1 }} def 3 {{ {{ f }} {REPORT} (|) print }} repeat (\\n) print"
        )),
        "true execstackoverflow |".repeat(3) + "\n"
    );
}

/// In a procedure an operator calls back, such as a Type 3 `BuildChar`.
#[test]
fn execution_stack_overflow_in_a_callback() {
    assert_eq!(
        printed(&format!(
            "/Times-Roman findfont 10 dict copy dup /BuildChar {{ pop pop /f {{ f 1 }} def f }} put \
             dup /FontType 3 put dup /FontMatrix [1 0 0 1 0 0] put dup /FontBBox [0 0 1 1] put \
             /X exch definefont setfont 0 0 moveto {{ (a) show }} {REPORT} (|) ="
        )),
        "true execstackoverflow |\n"
    );
}

/// The error handler keeps snapshots of the stacks, whatever their depth.
#[test]
fn errors_with_deep_stacks() {
    assert_eq!(
        printed(&format!(
            "30 {{ 1 dict begin }} repeat {{ 1 0 div }} {REPORT} \
             $error /dstack get length =only ( ) print 30 {{ end }} repeat countdictstack ="
        )),
        "true undefinedresult 33 3\n"
    );
    assert_eq!(
        printed(&format!(
            "<< /MaxOpStack 1000 >> setuserparams 700 {{ 0 }} repeat {{ 1 0 div }} {REPORT} \
             $error /ostack get length =only ( ) print count ="
        )),
        "true undefinedresult 702 702\n"
    );
}
