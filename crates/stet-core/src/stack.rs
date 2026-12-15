// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! PostScript operand and execution stacks.

use crate::error::PsError;
use crate::object::PsObject;

/// A bounded stack of `PsObject` values.
pub struct Stack {
    data: Vec<PsObject>,
    max_size: usize,
    /// The depth a push may reach: `max_size`, or more while the reserve is
    /// open.
    limit: usize,
    /// The error a push past the limit raises.
    overflow: PsError,
}

/// How far past its limit the execution stack may grow while the error
/// handler for its overflow runs. The handler is itself PostScript and needs
/// the execution stack to run; it takes about a dozen entries.
pub const EXEC_STACK_RESERVE: usize = 50;

impl Stack {
    /// A stack of at most `max_size` objects, which raises `stackoverflow`
    /// when a push would exceed it.
    pub fn new(max_size: usize) -> Self {
        Self::with_overflow(max_size, PsError::StackOverflow)
    }

    /// A stack of at most `max_size` objects, which raises `overflow` when a
    /// push would exceed it.
    pub fn with_overflow(max_size: usize, overflow: PsError) -> Self {
        Self {
            data: Vec::with_capacity(max_size.min(256)),
            max_size,
            limit: max_size,
            overflow,
        }
    }

    /// Push an object, returning the stack's overflow error if full.
    #[inline]
    pub fn push(&mut self, obj: PsObject) -> Result<(), PsError> {
        if self.data.len() >= self.limit {
            return Err(self.overflow.clone());
        }
        self.data.push(obj);
        Ok(())
    }

    /// Insert an object at a specific index from the bottom.
    ///
    /// Used by the ExecArray inner loop to insert a continuation cursor
    /// below items that an operator just pushed to e_stack.
    pub fn insert_at(&mut self, index: usize, obj: PsObject) -> Result<(), PsError> {
        if self.data.len() >= self.limit {
            return Err(self.overflow.clone());
        }
        self.data.insert(index, obj);
        Ok(())
    }

    /// Pop the top object, returning `StackUnderflow` if empty.
    #[inline]
    pub fn pop(&mut self) -> Result<PsObject, PsError> {
        self.data.pop().ok_or(PsError::StackUnderflow)
    }

    /// Try to pop — returns `None` if empty (no error).
    #[inline]
    pub fn try_pop(&mut self) -> Option<PsObject> {
        self.data.pop()
    }

    /// Peek at an object relative to top. 0 = top, 1 = second from top, etc.
    #[inline]
    pub fn peek(&self, from_top: usize) -> Result<PsObject, PsError> {
        if from_top >= self.data.len() {
            return Err(PsError::StackUnderflow);
        }
        Ok(self.data[self.data.len() - 1 - from_top])
    }

    /// Mutable peek at an object relative to top.
    pub fn peek_mut(&mut self, from_top: usize) -> Result<&mut PsObject, PsError> {
        let len = self.data.len();
        if from_top >= len {
            return Err(PsError::StackUnderflow);
        }
        Ok(&mut self.data[len - 1 - from_top])
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn clear(&mut self) {
        self.data.clear();
        self.limit = self.max_size;
    }

    /// Update the maximum stack size.
    pub fn set_max_size(&mut self, max_size: usize) {
        self.max_size = max_size;
        self.limit = max_size;
    }

    /// Let the stack grow `extra` objects past its maximum, for the error
    /// handler of its overflow to run in. Returns false, and changes
    /// nothing, if the reserve is already open: the handler has used it up.
    pub fn open_reserve(&mut self, extra: usize) -> bool {
        if self.limit > self.max_size {
            return false;
        }
        self.limit = self.max_size.saturating_add(extra);
        true
    }

    /// Close the reserve once the stack is back within its maximum.
    pub fn close_reserve_if_within(&mut self) {
        if self.data.len() < self.max_size {
            self.limit = self.max_size;
        }
    }

    pub fn as_slice(&self) -> &[PsObject] {
        &self.data
    }

    pub fn as_mut_slice(&mut self) -> &mut [PsObject] {
        &mut self.data
    }

    pub fn truncate(&mut self, len: usize) {
        self.data.truncate(len);
        self.close_reserve_if_within();
    }

    /// Swap the top two elements (for `exch`).
    pub fn swap_top_two(&mut self) -> Result<(), PsError> {
        let len = self.data.len();
        if len < 2 {
            return Err(PsError::StackUnderflow);
        }
        self.data.swap(len - 1, len - 2);
        Ok(())
    }

    /// Max capacity of this stack.
    pub fn max_size(&self) -> usize {
        self.max_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_push_pop() {
        let mut s = Stack::new(10);
        s.push(PsObject::int(1)).unwrap();
        s.push(PsObject::int(2)).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s.pop().unwrap().as_i32(), Some(2));
        assert_eq!(s.pop().unwrap().as_i32(), Some(1));
        assert!(s.is_empty());
    }

    #[test]
    fn test_overflow() {
        let mut s = Stack::new(2);
        s.push(PsObject::int(1)).unwrap();
        s.push(PsObject::int(2)).unwrap();
        assert_eq!(s.push(PsObject::int(3)), Err(PsError::StackOverflow));
    }

    #[test]
    fn test_overflow_error_and_reserve() {
        let mut s = Stack::with_overflow(2, PsError::ExecStackOverflow);
        s.push(PsObject::int(1)).unwrap();
        s.push(PsObject::int(2)).unwrap();
        assert_eq!(s.push(PsObject::int(3)), Err(PsError::ExecStackOverflow));
        assert!(s.open_reserve(1));
        assert!(!s.open_reserve(1));
        s.push(PsObject::int(3)).unwrap();
        assert_eq!(s.push(PsObject::int(4)), Err(PsError::ExecStackOverflow));
        // Still past the maximum: the reserve stays open.
        s.pop().unwrap();
        s.close_reserve_if_within();
        s.push(PsObject::int(3)).unwrap();
        s.truncate(1);
        assert!(s.open_reserve(1));
    }

    #[test]
    fn test_underflow() {
        let mut s = Stack::new(10);
        assert_eq!(s.pop(), Err(PsError::StackUnderflow));
    }

    #[test]
    fn test_peek() {
        let mut s = Stack::new(10);
        s.push(PsObject::int(10)).unwrap();
        s.push(PsObject::int(20)).unwrap();
        s.push(PsObject::int(30)).unwrap();
        assert_eq!(s.peek(0).unwrap().as_i32(), Some(30));
        assert_eq!(s.peek(1).unwrap().as_i32(), Some(20));
        assert_eq!(s.peek(2).unwrap().as_i32(), Some(10));
        assert_eq!(s.peek(3), Err(PsError::StackUnderflow));
    }

    #[test]
    fn test_swap_top_two() {
        let mut s = Stack::new(10);
        s.push(PsObject::int(1)).unwrap();
        s.push(PsObject::int(2)).unwrap();
        s.swap_top_two().unwrap();
        assert_eq!(s.peek(0).unwrap().as_i32(), Some(1));
        assert_eq!(s.peek(1).unwrap().as_i32(), Some(2));
    }
}
