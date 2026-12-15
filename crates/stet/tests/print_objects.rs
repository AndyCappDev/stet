// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! `==` prints an object as a program would write it (PLRM), so a number,
//! name, string, or array of them can be read back as the same object.
//!
//! It wrote backslashes and parentheses in a string as they were, broke
//! long strings across lines, could put a line break after a name's `/`,
//! and put a backspace character before an array's closing bracket.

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
    String::from_utf8(bytes).expect("== prints ASCII")
}

/// How a string holding only `byte` is written.
fn literal(byte: u8) -> String {
    match byte {
        b'(' | b')' | b'\\' => format!("(\\{})", byte as char),
        8 => "(\\b)".into(),
        9 => "(\\t)".into(),
        10 => "(\\n)".into(),
        12 => "(\\f)".into(),
        13 => "(\\r)".into(),
        32..=126 => format!("({})", byte as char),
        _ => format!("(\\{byte:03o})"),
    }
}

#[test]
fn every_character_of_a_string() {
    let expected: String = (0..=255).map(|b| literal(b) + "\n").collect();
    let each = "0 1 255 { 1 string dup 0 4 -1 roll put";
    assert_eq!(printed(&format!("{each} == }} for")), expected);
    // `pstack` prints each object as `==` does.
    assert_eq!(printed(&format!("{each} pstack pop }} for")), expected);
}

#[test]
fn each_kind_of_object() {
    for (object, expected) in [
        ("(a\\(b\\\\)", "(a\\(b\\\\)"),
        ("()", "()"),
        ("(x) noaccess", "-string-"),
        ("[1 2] noaccess", "-array-"),
        ("3 packedarray noaccess", "-packedarray-"),
        ("/foo", "/foo"),
        ("/foo cvx", "foo"),
        ("-7", "-7"),
        ("1.5", "1.5"),
        ("true", "true"),
        ("null", "null"),
        ("mark", "-mark-"),
        ("/add load", "--add--"),
        ("[]", "[]"),
        ("{}", "{}"),
        ("[[]]", "[[]]"),
        ("[(\\)) /n {a (\\() {}} 2]", "[(\\)) /n {a (\\() {}} 2]"),
    ] {
        let object = format!("1 2 3 {object}");
        assert_eq!(printed(&format!("{object} ==")), format!("{expected}\n"));
        assert_eq!(printed(&format!("{object} ==only")), expected);
    }
}

/// Long objects are broken across lines only where white space ends an
/// object anyway.
#[test]
fn long_objects_read_back() {
    for object in [
        "300 string 0 1 299 { 2 copy 65 put pop } for",
        "300 string",
        "300 string 0 1 299 { 2 copy 65 put pop } for cvn",
        "[ 0 1 99 { 10 string cvs cvn } for ]",
        "[ 0 1 99 { 10 string cvs } for ]",
        "[ 0 1 99 {} for (a\\(b\\\\) 300 string 1.5 null [ 1 (c d) ] ]",
    ] {
        let first = printed(&format!("{object} =="));
        assert_eq!(printed(&format!("{first} ==")), first, "{object}");
        let same_length = format!("{object} length {first} length eq ==");
        assert_eq!(printed(&same_length), "true\n", "{object}");
    }
    let numbers = printed("[ 0 1 99 {} for ] ==");
    assert!(numbers.lines().count() > 1);
    assert!(numbers.lines().all(|l| l.len() <= 121), "{numbers}");
}

#[test]
fn a_programs_own_names_do_not_change_it() {
    assert_eq!(
        printed("/NL 5 def /rmargin (x) def /cp 9 def /buf 1 def [1 (a)] =="),
        "[1 (a)]\n"
    );
}
