// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Relational, boolean, and bitwise operators: eq, ne, gt, ge, lt, le,
//! and, or, xor, not, bitshift.

use stet_core::context::Context;
use stet_core::error::PsError;
use stet_core::object::{PsObject, PsValue};

/// Compare two objects for equality (cross-type numeric comparison).
pub(crate) fn objects_equal(ctx: &Context, a: &PsObject, b: &PsObject) -> bool {
    match (&a.value, &b.value) {
        // Numeric cross-type comparison
        (PsValue::Int(av), PsValue::Int(bv)) => av == bv,
        (PsValue::Real(av), PsValue::Real(bv)) => av == bv,
        (PsValue::Int(av), PsValue::Real(bv)) => (*av as f64) == *bv,
        (PsValue::Real(av), PsValue::Int(bv)) => *av == (*bv as f64),

        // Bool
        (PsValue::Bool(a), PsValue::Bool(b)) => a == b,

        // Name (by NameId)
        (PsValue::Name(a), PsValue::Name(b)) => a == b,

        // String — compare bytes
        (
            PsValue::String {
                entity: ea,
                start: sa,
                len: la,
            },
            PsValue::String {
                entity: eb,
                start: sb,
                len: lb,
            },
        ) => {
            if la != lb {
                return false;
            }
            ctx.strings.get(*ea, *sa, *la) == ctx.strings.get(*eb, *sb, *lb)
        }

        // Name vs String — compare bytes
        (PsValue::Name(name_id), PsValue::String { entity, start, len })
        | (PsValue::String { entity, start, len }, PsValue::Name(name_id)) => {
            let name_bytes = ctx.names.get_bytes(*name_id);
            let str_bytes = ctx.strings.get(*entity, *start, *len);
            name_bytes == str_bytes
        }

        // Null
        (PsValue::Null, PsValue::Null) => true,

        // Mark (both regular and dict marks are equal to each other)
        (PsValue::Mark | PsValue::DictMark, PsValue::Mark | PsValue::DictMark) => true,

        // Operator
        (PsValue::Operator(a), PsValue::Operator(b)) => a == b,

        // File — same entity
        (PsValue::File(a), PsValue::File(b)) => a == b,

        // Dict — same entity
        (PsValue::Dict(a), PsValue::Dict(b)) => a == b,

        // Gstate — same object
        (PsValue::Gstate(a), PsValue::Gstate(b)) => a == b,

        // Array — same entity, start, len (identity comparison)
        (
            PsValue::Array {
                entity: ea,
                start: sa,
                len: la,
            },
            PsValue::Array {
                entity: eb,
                start: sb,
                len: lb,
            },
        ) => ea == eb && sa == sb && la == lb,

        // PackedArray — same entity, start, len (identity comparison, as for
        // Array: PLRM `eq` makes composites other than strings equal only when
        // they share the same value)
        (
            PsValue::PackedArray {
                entity: ea,
                start: sa,
                len: la,
            },
            PsValue::PackedArray {
                entity: eb,
                start: sb,
                len: lb,
            },
        ) => ea == eb && sa == sb && la == lb,

        _ => false,
    }
}

/// Compare two objects for ordering. Returns `None` if not comparable.
fn objects_compare(
    ctx: &Context,
    a: &PsObject,
    b: &PsObject,
) -> Result<std::cmp::Ordering, PsError> {
    match (&a.value, &b.value) {
        (PsValue::Int(av), PsValue::Int(bv)) => Ok(av.cmp(bv)),
        (PsValue::Real(av), PsValue::Real(bv)) => {
            av.partial_cmp(bv).ok_or(PsError::UndefinedResult)
        }
        (PsValue::Int(av), PsValue::Real(bv)) => {
            (*av as f64).partial_cmp(bv).ok_or(PsError::UndefinedResult)
        }
        (PsValue::Real(av), PsValue::Int(bv)) => av
            .partial_cmp(&(*bv as f64))
            .ok_or(PsError::UndefinedResult),
        (
            PsValue::String {
                entity: ea,
                start: sa,
                len: la,
            },
            PsValue::String {
                entity: eb,
                start: sb,
                len: lb,
            },
        ) => {
            // Access check: both strings must be readable
            a.flags.require_read()?;
            b.flags.require_read()?;
            let bytes_a = ctx.strings.get(*ea, *sa, *la);
            let bytes_b = ctx.strings.get(*eb, *sb, *lb);
            Ok(bytes_a.cmp(bytes_b))
        }
        _ => Err(PsError::TypeCheck),
    }
}

/// Check the access `eq` and `ne` need: read access on every string operand.
///
/// Strings are the only objects compared by their contents, so they are the
/// only ones that must be readable — whatever the other operand is, as
/// Ghostscript does. Arrays, packed arrays, procedures and dictionaries are
/// compared by identity, which reads nothing, so their access is not checked:
/// `{…} executeonly dup eq` is `true`. That is the PLRM's "access attributes
/// are not considered in comparisons".
fn require_eq_access(a: &PsObject, b: &PsObject) -> Result<(), PsError> {
    for obj in [a, b] {
        if matches!(obj.value, PsValue::String { .. }) {
            obj.flags.require_read()?;
        }
    }
    Ok(())
}

/// `eq`: any1 any2 → bool
///
/// A string operand needs read access, whatever it is compared with; no
/// other operand does, since only strings are compared by their contents.
pub fn op_eq(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let b = ctx.o_stack.peek(0)?;
    let a = ctx.o_stack.peek(1)?;
    require_eq_access(&a, &b)?;
    let result = objects_equal(ctx, &a, &b);
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.o_stack.push(PsObject::bool(result))?;
    Ok(())
}

/// `ne`: any1 any2 → bool
///
/// A string operand needs read access, whatever it is compared with; no
/// other operand does, since only strings are compared by their contents.
pub fn op_ne(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let b = ctx.o_stack.peek(0)?;
    let a = ctx.o_stack.peek(1)?;
    require_eq_access(&a, &b)?;
    let result = !objects_equal(ctx, &a, &b);
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.o_stack.push(PsObject::bool(result))?;
    Ok(())
}

macro_rules! comparison_op {
    ($name:ident, $op:expr) => {
        pub fn $name(ctx: &mut Context) -> Result<(), PsError> {
            if ctx.o_stack.len() < 2 {
                return Err(PsError::StackUnderflow);
            }
            let b = ctx.o_stack.peek(0)?;
            let a = ctx.o_stack.peek(1)?;
            let ord = objects_compare(ctx, &a, &b)?;
            let result = $op(ord);
            ctx.o_stack.pop()?;
            ctx.o_stack.pop()?;
            ctx.o_stack.push(PsObject::bool(result))?;
            Ok(())
        }
    };
}

// gt: obj1 obj2 → bool
comparison_op!(op_gt, |ord: std::cmp::Ordering| ord
    == std::cmp::Ordering::Greater);
// ge: obj1 obj2 → bool
comparison_op!(op_ge, |ord: std::cmp::Ordering| ord
    != std::cmp::Ordering::Less);
// lt: obj1 obj2 → bool
comparison_op!(op_lt, |ord: std::cmp::Ordering| ord
    == std::cmp::Ordering::Less);
// le: obj1 obj2 → bool
comparison_op!(op_le, |ord: std::cmp::Ordering| ord
    != std::cmp::Ordering::Greater);

/// `and`: bool1 bool2 → bool; int1 int2 → int (bitwise)
pub fn op_and(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let b = ctx.o_stack.peek(0)?;
    let a = ctx.o_stack.peek(1)?;
    let result = match (a.value, b.value) {
        (PsValue::Bool(a), PsValue::Bool(b)) => PsObject::bool(a && b),
        (PsValue::Int(a), PsValue::Int(b)) => PsObject::int(a & b),
        _ => return Err(PsError::TypeCheck),
    };
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.o_stack.push(result)?;
    Ok(())
}

/// `or`: bool1 bool2 → bool; int1 int2 → int (bitwise)
pub fn op_or(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let b = ctx.o_stack.peek(0)?;
    let a = ctx.o_stack.peek(1)?;
    let result = match (a.value, b.value) {
        (PsValue::Bool(a), PsValue::Bool(b)) => PsObject::bool(a || b),
        (PsValue::Int(a), PsValue::Int(b)) => PsObject::int(a | b),
        _ => return Err(PsError::TypeCheck),
    };
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.o_stack.push(result)?;
    Ok(())
}

/// `xor`: bool1 bool2 → bool; int1 int2 → int (bitwise)
pub fn op_xor(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let b = ctx.o_stack.peek(0)?;
    let a = ctx.o_stack.peek(1)?;
    let result = match (a.value, b.value) {
        (PsValue::Bool(a), PsValue::Bool(b)) => PsObject::bool(a ^ b),
        (PsValue::Int(a), PsValue::Int(b)) => PsObject::int(a ^ b),
        _ => return Err(PsError::TypeCheck),
    };
    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.o_stack.push(result)?;
    Ok(())
}

/// `not`: bool → bool; int → int (bitwise complement)
pub fn op_not(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let a = ctx.o_stack.peek(0)?;
    let result = match a.value {
        PsValue::Bool(v) => PsObject::bool(!v),
        PsValue::Int(v) => PsObject::int(!v),
        _ => return Err(PsError::TypeCheck),
    };
    ctx.o_stack.pop()?;
    ctx.o_stack.push(result)?;
    Ok(())
}

/// `bitshift`: int shift → int
pub fn op_bitshift(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let shift = ctx.o_stack.peek(0)?;
    let val = ctx.o_stack.peek(1)?;

    let shift_amount = match shift.value {
        PsValue::Int(v) => v,
        _ => return Err(PsError::TypeCheck),
    };
    let value = match val.value {
        PsValue::Int(v) => v,
        _ => return Err(PsError::TypeCheck),
    };

    // 64-bit wide, matching the integer type and Ghostscript: `1 40 bitshift`
    // is 2^40, not 0. PLRM: "bits shifted in are 0", hence the logical (not
    // arithmetic) right shift — the same spec paragraph notes the operation
    // "produces an arithmetically correct result only for positive values of
    // int1", so the negative case is explicitly undefined.
    let result = if shift_amount > 0 {
        if shift_amount >= 64 {
            0
        } else {
            value.wrapping_shl(shift_amount as u32)
        }
    } else if shift_amount < 0 {
        let abs_shift = shift_amount.unsigned_abs();
        if abs_shift >= 64 {
            0
        } else {
            ((value as u64) >> abs_shift) as i64
        }
    } else {
        value
    };

    ctx.o_stack.pop()?;
    ctx.o_stack.pop()?;
    ctx.o_stack.push(PsObject::int(result))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx() -> Context {
        Context::new()
    }

    #[test]
    fn test_eq_int() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::int(7)).unwrap();
        ctx.o_stack.push(PsObject::int(7)).unwrap();
        op_eq(&mut ctx).unwrap();
        assert!(matches!(
            ctx.o_stack.pop().unwrap().value,
            PsValue::Bool(true)
        ));
    }

    #[test]
    fn test_eq_cross_type() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::int(4)).unwrap();
        ctx.o_stack.push(PsObject::real(4.0)).unwrap();
        op_eq(&mut ctx).unwrap();
        assert!(matches!(
            ctx.o_stack.pop().unwrap().value,
            PsValue::Bool(true)
        ));
    }

    #[test]
    fn test_ne() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::int(3)).unwrap();
        ctx.o_stack.push(PsObject::int(4)).unwrap();
        op_ne(&mut ctx).unwrap();
        assert!(matches!(
            ctx.o_stack.pop().unwrap().value,
            PsValue::Bool(true)
        ));
    }

    /// An array holding `items`, with the given access.
    fn array_with_access(ctx: &mut Context, items: &[PsObject], access: u8) -> PsObject {
        let entity = crate::vm_ops::alloc_array_from(ctx, items);
        let mut obj = crate::vm_ops::make_array_obj(ctx, entity, items.len() as u32);
        obj.flags.set_access(access);
        obj
    }

    /// A packed array holding `items`.
    fn packed_array(ctx: &mut Context, items: &[PsObject]) -> PsObject {
        let entity = crate::vm_ops::alloc_array_from(ctx, items);
        let mut obj = crate::vm_ops::make_array_obj(ctx, entity, items.len() as u32);
        obj.value = PsValue::PackedArray {
            entity,
            start: 0,
            len: items.len() as u32,
        };
        obj
    }

    /// A string holding `bytes`, with the given access.
    fn string_with_access(ctx: &mut Context, bytes: &[u8], access: u8) -> PsObject {
        let entity = crate::vm_ops::alloc_string(ctx, bytes);
        let mut obj = crate::vm_ops::make_string_obj(ctx, entity, bytes.len() as u32);
        obj.flags.set_access(access);
        obj
    }

    fn pop_bool(ctx: &mut Context) -> bool {
        match ctx.o_stack.pop().unwrap().value {
            PsValue::Bool(b) => b,
            other => panic!("expected a boolean, got {other:?}"),
        }
    }

    #[test]
    fn test_eq_compares_unreadable_arrays_by_identity() {
        use stet_core::object::ObjFlags;
        let mut ctx = test_ctx();
        for access in [ObjFlags::ACCESS_NONE, ObjFlags::ACCESS_EXECUTE_ONLY] {
            let arr = array_with_access(&mut ctx, &[PsObject::int(1)], access);
            ctx.o_stack.push(arr).unwrap();
            ctx.o_stack.push(arr).unwrap();
            op_eq(&mut ctx).unwrap();
            assert!(pop_bool(&mut ctx));

            let other = array_with_access(&mut ctx, &[PsObject::int(1)], access);
            ctx.o_stack.push(arr).unwrap();
            ctx.o_stack.push(other).unwrap();
            op_ne(&mut ctx).unwrap();
            assert!(pop_bool(&mut ctx));
        }
    }

    #[test]
    fn test_eq_unreadable_string_is_invalidaccess() {
        use stet_core::object::ObjFlags;
        let mut ctx = test_ctx();
        let hidden = string_with_access(&mut ctx, b"abc", ObjFlags::ACCESS_NONE);
        let plain = string_with_access(&mut ctx, b"abc", ObjFlags::ACCESS_UNLIMITED);
        // Whatever the other operand is, and in either position.
        for (a, b) in [
            (hidden, plain),
            (plain, hidden),
            (hidden, PsObject::int(5)),
            (PsObject::int(5), hidden),
        ] {
            for op in [op_eq as fn(&mut Context) -> Result<(), PsError>, op_ne] {
                ctx.o_stack.push(a).unwrap();
                ctx.o_stack.push(b).unwrap();
                assert!(matches!(op(&mut ctx), Err(PsError::InvalidAccess)));
                // Operands are left in place.
                assert_eq!(ctx.o_stack.len(), 2);
                ctx.o_stack.pop().unwrap();
                ctx.o_stack.pop().unwrap();
            }
        }
    }

    #[test]
    fn test_eq_compares_packed_arrays_by_identity() {
        let mut ctx = test_ctx();
        let items = [PsObject::int(1), PsObject::int(2)];
        let a = packed_array(&mut ctx, &items);
        let b = packed_array(&mut ctx, &items);
        ctx.o_stack.push(a).unwrap();
        ctx.o_stack.push(b).unwrap();
        op_eq(&mut ctx).unwrap();
        assert!(!pop_bool(&mut ctx), "distinct packed arrays are unequal");
        ctx.o_stack.push(a).unwrap();
        ctx.o_stack.push(a).unwrap();
        op_eq(&mut ctx).unwrap();
        assert!(pop_bool(&mut ctx), "a packed array equals itself");
    }

    #[test]
    fn test_gt() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::int(5)).unwrap();
        ctx.o_stack.push(PsObject::int(3)).unwrap();
        op_gt(&mut ctx).unwrap();
        assert!(matches!(
            ctx.o_stack.pop().unwrap().value,
            PsValue::Bool(true)
        ));
    }

    #[test]
    fn test_and_bool() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::bool(true)).unwrap();
        ctx.o_stack.push(PsObject::bool(false)).unwrap();
        op_and(&mut ctx).unwrap();
        assert!(matches!(
            ctx.o_stack.pop().unwrap().value,
            PsValue::Bool(false)
        ));
    }

    #[test]
    fn test_and_int() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::int(0xFF)).unwrap();
        ctx.o_stack.push(PsObject::int(0x0F)).unwrap();
        op_and(&mut ctx).unwrap();
        assert_eq!(ctx.o_stack.pop().unwrap().as_i32(), Some(0x0F));
    }

    #[test]
    fn test_not_bool() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::bool(true)).unwrap();
        op_not(&mut ctx).unwrap();
        assert!(matches!(
            ctx.o_stack.pop().unwrap().value,
            PsValue::Bool(false)
        ));
    }

    #[test]
    fn test_bitshift() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::int(7)).unwrap();
        ctx.o_stack.push(PsObject::int(3)).unwrap();
        op_bitshift(&mut ctx).unwrap();
        assert_eq!(ctx.o_stack.pop().unwrap().as_i32(), Some(56)); // 7 << 3

        ctx.o_stack.push(PsObject::int(56)).unwrap();
        ctx.o_stack.push(PsObject::int(-3)).unwrap();
        op_bitshift(&mut ctx).unwrap();
        assert_eq!(ctx.o_stack.pop().unwrap().as_i32(), Some(7)); // 56 >> 3
    }
}
