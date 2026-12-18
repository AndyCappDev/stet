// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! VM operators: save, restore, vmstatus, setglobal, currentglobal, gcheck, vmreclaim.

use stet_core::context::Context;
use stet_core::dict::DictKey;
use stet_core::error::PsError;
use stet_core::object::{EntityId, ObjFlags, PsObject, PsValue, SaveLevel};

/// `save`: — → save (snapshot VM state)
pub fn op_save(ctx: &mut Context) -> Result<(), PsError> {
    let save_obj = ctx.vm_save();
    if let PsValue::Save(SaveLevel(id)) = save_obj.value {
        ctx.save_group_depths.insert(id, ctx.group_depth());
    }
    ctx.o_stack.push(save_obj)?;
    Ok(())
}

/// `restore`: save → — (revert VM to saved state)
///
/// Checks its operand, then hands the restore to [`op_restore_now`] through
/// the execution stack rather than doing it here. PLRM 3e: `restore` raises
/// `invalidrestore` if the execution stack holds a composite newer than the
/// save, and that includes the procedure `restore` was called from. But an
/// operator called from inside a procedure runs while that procedure's
/// cursor is off every stack (the eval loop holds it while it dispatches), so
/// a check made here would miss it, and the restore would free a procedure
/// that is still running. Pushing onto the execution stack makes the eval loop
/// put the caller's cursor back underneath first, but only if the procedure
/// has elements left. So a procedure whose last element is `restore` has
/// finished, and may be freed, as in Ghostscript.
pub fn op_restore(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    if !matches!(ctx.o_stack.peek(0)?.value, PsValue::Save(_)) {
        return Err(PsError::TypeCheck);
    }
    match ctx.restore_op {
        Some(op) => ctx.e_stack.push(PsObject::operator(op)),
        // Only an operator table built without `build_system_dict`
        // lacks it; nothing can be running a procedure there.
        None => op_restore_now(ctx),
    }
}

/// The work of `restore`, run from the execution stack (see [`op_restore`]).
pub fn op_restore_now(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let save_obj = ctx.o_stack.peek(0)?;
    let save_id = match save_obj.value {
        PsValue::Save(SaveLevel(id)) => id,
        _ => return Err(PsError::TypeCheck),
    };

    // Pop the save object before scanning stacks
    ctx.o_stack.pop()?;

    // INVALIDRESTORE if the transparency-group nesting at save time
    // doesn't match now: a `restore` may not unwind across a
    // begintransparencygroup that hasn't been closed (or close one that
    // wasn't open at save time).
    if let Some(&saved_depth) = ctx.save_group_depths.get(&save_id)
        && ctx.group_depth() != saved_depth
    {
        let _ = ctx.o_stack.push(save_obj);
        return Err(PsError::InvalidRestore);
    }

    // INVALIDRESTORE: scan stacks for local composites newer than the save being restored.
    // Per PLRM 3.7.3.2: "If any of those objects is composite and its value is in local VM
    // that is newer than the snapshot being restored, an invalidrestore error occurs."
    if let Err(e) = check_invalidrestore(ctx, save_id) {
        // Push save object back — PLRM says stacks are not altered on error
        let _ = ctx.o_stack.push(save_obj);
        return Err(e);
    }

    match restore_checked(ctx, save_id, Context::vm_restore) {
        Ok(()) => Ok(()),
        Err(RestoreError::Refused(e)) => {
            let _ = ctx.o_stack.push(save_obj);
            Err(e)
        }
        Err(RestoreError::Failed(e)) => Err(e),
    }
}

/// Why [`restore_checked`] did not finish.
enum RestoreError {
    /// Refused before the VM changed: the save is still valid.
    Refused(PsError),
    /// Failed in or after restoring the VM.
    Failed(PsError),
}

/// Restore to `save_id`, whose `invalidrestore` checks have passed, with
/// `restore_vm` doing the VM's part: switch page devices if the save's
/// graphics state has another, restore the VM and the graphics state, and
/// bring the display list's clip back into line.
fn restore_checked(
    ctx: &mut Context,
    save_id: u32,
    restore_vm: fn(&mut Context, u32) -> Result<(), PsError>,
) -> Result<(), RestoreError> {
    // The page device the save's graphics state holds: if it is another
    // one, the current page device's EndPage runs now, before the restore
    // may reclaim it.
    let incoming = ctx
        .save_stack
        .levels_ref()
        .iter()
        .find(|l| l.save_id == save_id)
        .and_then(|l| l.gstate.page_device);
    let how = crate::device_ops::begin_reinstate(ctx, incoming).map_err(RestoreError::Refused)?;
    // EndPage, if `begin_reinstate` ran one, is PostScript, and may have
    // left something in use the restore would reclaim. Its operands are
    // discarded (`device_ops::end_page_result`), but a dictionary it left on
    // the dictionary stack, say, is not, so check again, as Ghostscript does.
    if how == crate::device_ops::Reactivation::FromPage {
        check_invalidrestore(ctx, save_id).map_err(RestoreError::Refused)?;
    }

    // Capture clip version before restore so we can emit InitClip+Clip if it changed
    let old_clip_version = ctx.gstate.clip_path_version;

    restore_vm(ctx, save_id).map_err(RestoreError::Failed)?;
    ctx.save_group_depths.remove(&save_id);
    // Drop any later save records (their saves were invalidated by this
    // restore — vm_restore handles the actual save_stack truncation).
    ctx.save_group_depths.retain(|&id, _| id < save_id);

    // Caches keyed by EntityId (glyph_caches, form_cache) are purged inside
    // vm_restore, which has to do it before it truncates the entity tables --
    // afterwards those entities no longer exist to be queried.

    // Restore device clip in the display list (vm_restore restores the gstate
    // including clip_path, but doesn't update the display list)
    crate::graphics_state_ops::restore_device_clip(ctx, old_clip_version);

    crate::device_ops::finish_reinstate(ctx, how).map_err(RestoreError::Failed)
}

/// Run `calls`, which calls procedures the PLRM requires to be pure
/// functions, then free everything they allocated in local VM.
///
/// stet has no garbage collector, so what a procedure allocates is freed
/// only by a `restore`, and the interpreter may call such a procedure
/// thousands of times at once: a tint transform is sampled into a table,
/// 83,521 times for four colorants. One that begins `8 array 4 array`, as
/// `pdftops` writes them, left 12 array slots each time, and a page that set
/// such a space 41 times ran out of VM. PLRM 3e §4.8.4 says a tint
/// transform "is called by the `setcolor` and `image` operators at
/// unpredictable times" and so "must operate as a pure function without
/// side effects": whatever it allocates is garbage once its results are
/// taken.
///
/// So `calls` runs inside a save the interpreter makes, restored after.
/// For a procedure that keeps to the rule, the restore only frees what it
/// allocated; for one that does not, it also undoes what it wrote into
/// older objects, the graphics state it changed and the `save`s it left
/// open, as a `save` and `restore` around the call would. `calls` must
/// leave the operand stack as it found it: whatever the procedures left
/// above that depth is discarded, an object made since the save that one
/// moved below it is replaced by `null`, and the dictionary stack is put
/// back, so that nothing the restore frees stays in use.
///
/// Called while such a run is already in progress — a tint transform that
/// sets a colour space, whose own tint transform is sampled in turn — it
/// runs `calls` in the outer run's save, whose restore frees what it
/// allocated too. A save and restore at every level of that recursion
/// would cost as much again as the calls, which already multiply with
/// each level until the nesting limit stops them.
pub(crate) fn reclaiming_pure_calls<R>(
    ctx: &mut Context,
    calls: impl FnOnce(&mut Context) -> R,
) -> R {
    if ctx.in_pure_calls {
        return calls(ctx);
    }
    let depth = ctx.o_stack.len();
    let d_stack = ctx.d_stack.clone();
    let save_id = match ctx.vm_save().value {
        PsValue::Save(SaveLevel(id)) => id,
        _ => unreachable!("vm_save returns a save object"),
    };
    ctx.in_pure_calls = true;
    let result = calls(ctx);
    ctx.in_pure_calls = false;
    discard_newer(ctx, depth, &d_stack, save_id);
    if let Err(RestoreError::Refused(_)) =
        restore_checked(ctx, save_id, Context::vm_restore_after_pure_calls)
    {
        // A procedure set a page device, and the outgoing device's
        // `EndPage` failed or left something new in use. Restore the VM
        // anyway: the save cannot be left open, and with the stacks put
        // back nothing the restore frees is reachable.
        discard_newer(ctx, depth, &d_stack, save_id);
        let old_clip_version = ctx.gstate.clip_path_version;
        if ctx.vm_restore_after_pure_calls(save_id).is_ok() {
            crate::graphics_state_ops::restore_device_clip(ctx, old_clip_version);
        }
    }
    result
}

/// Put the operand and dictionary stacks back as [`reclaiming_pure_calls`]
/// found them, so that restoring `save_id` frees nothing still on one: cut
/// the operand stack to `depth`, replace any object below that made since
/// the save with `null`, and put back the dictionary stack `d_stack`.
fn discard_newer(ctx: &mut Context, depth: usize, d_stack: &[EntityId], save_id: u32) {
    ctx.o_stack.truncate(depth);
    let gstate_store_floor = ctx
        .save_stack
        .levels_ref()
        .iter()
        .find(|l| l.save_id == save_id)
        .map_or(usize::MAX, |l| l.gstate_store_len);
    for i in 0..ctx.o_stack.len() {
        let obj = ctx.o_stack.as_slice()[i];
        if is_newer_local(ctx, &obj, save_id) || is_newer_gstate(&obj, gstate_store_floor) {
            ctx.o_stack.as_mut_slice()[i] = PsObject::null();
        }
    }
    if ctx.d_stack != d_stack {
        ctx.d_stack = d_stack.to_vec();
    }
}

/// Check if any stack contains local composite objects newer than the save being restored.
fn check_invalidrestore(ctx: &Context, save_id: u32) -> Result<(), PsError> {
    // `gstate` objects index `Context::gstate_store`, which `restore` rewinds
    // to its length at save time. Anything at or above that index is a
    // composite created after the save, so a surviving reference to one is
    // exactly the case PLRM 3.7.3.2 describes — and it matters more than most,
    // because the snapshot behind it names fonts, colour spaces, and the page
    // device by raw entity id.
    let gstate_store_floor = ctx
        .save_stack
        .levels_ref()
        .iter()
        .find(|l| l.save_id == save_id)
        .map(|l| l.gstate_store_len)
        .unwrap_or(usize::MAX);

    // Check operand stack
    for obj in ctx.o_stack.as_slice() {
        if is_newer_local(ctx, obj, save_id) || is_newer_gstate(obj, gstate_store_floor) {
            return Err(PsError::InvalidRestore);
        }
    }
    // Check execution stack, including the procedures that cursors are
    // running and what loops hold (see `Context::exec_entry_refs`).
    for obj in ctx.e_stack.as_slice() {
        let mut newer = false;
        ctx.exec_entry_refs(obj, |r| {
            newer |= is_newer_local(ctx, &r, save_id) || is_newer_gstate(&r, gstate_store_floor);
        });
        if newer {
            return Err(PsError::InvalidRestore);
        }
    }
    // A callback in progress that began while the save was live: its
    // caller holds objects on no stack, which the restore could reclaim
    // (see `stet_core::sync_frames`).
    if ctx.sync_frames.crossed_by(save_id) {
        return Err(PsError::InvalidRestore);
    }
    // Check dict stack (skip systemdict and globaldict at bottom)
    for &dict_entity in ctx.d_stack.iter().skip(2) {
        if !dict_entity.is_global()
            && ctx.dicts.entity_meta(dict_entity).created_after_save >= save_id
        {
            return Err(PsError::InvalidRestore);
        }
    }
    Ok(())
}

/// Check if a single object is a local composite created after the given save.
fn is_newer_local(ctx: &Context, obj: &PsObject, save_id: u32) -> bool {
    match obj.value {
        PsValue::Save(SaveLevel(sid)) => sid >= save_id,
        PsValue::Dict(e) if !e.is_global() => {
            ctx.dicts.entity_meta(e).created_after_save >= save_id
        }
        PsValue::Array { entity, .. } | PsValue::PackedArray { entity, .. }
            if !entity.is_global() =>
        {
            ctx.arrays.entity_meta(entity).created_after_save >= save_id
        }
        PsValue::String { entity, .. } if !entity.is_global() => {
            ctx.strings.entity_meta(entity).created_after_save >= save_id
        }
        PsValue::File(entity) if !entity.is_global() => {
            ctx.files.created_after_save(entity) >= save_id
        }
        _ => false,
    }
}

/// Check if `obj` is a `gstate` object created after the save being restored.
///
/// Kept separate from [`is_newer_local`] because the lifetime test is an index
/// against `gstate_store` rather than an `EntityMeta` lookup.
fn is_newer_gstate(obj: &PsObject, gstate_store_floor: usize) -> bool {
    matches!(obj.value, PsValue::Gstate(idx) if idx as usize >= gstate_store_floor)
}

/// `vmstatus`: — → level used max (report VM memory state)
pub fn op_vmstatus(ctx: &mut Context) -> Result<(), PsError> {
    let level = ctx.save_stack.depth() as i32;
    // Approximate used memory from store data sizes
    let used = (ctx.strings.data().len() + ctx.arrays.entity_count() * 16) as i32;
    let max_mem = 1_000_000i32; // 1MB nominal max
    ctx.o_stack.push(PsObject::int(level))?;
    ctx.o_stack.push(PsObject::int(used))?;
    ctx.o_stack.push(PsObject::int(max_mem))?;
    Ok(())
}

/// `setglobal`: bool → — (set VM allocation mode)
pub fn op_setglobal(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let obj = ctx.o_stack.peek(0)?;
    let global = match obj.value {
        PsValue::Bool(v) => v,
        _ => return Err(PsError::TypeCheck),
    };
    ctx.o_stack.pop()?;
    ctx.vm_alloc_mode = global;
    Ok(())
}

/// `currentglobal`: — → bool (get current VM allocation mode)
pub fn op_currentglobal(ctx: &mut Context) -> Result<(), PsError> {
    ctx.o_stack.push(PsObject::bool(ctx.vm_alloc_mode))?;
    Ok(())
}

/// `gcheck`: any → bool (check if object is in global VM)
pub fn op_gcheck(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let obj = ctx.o_stack.peek(0)?;
    let is_global = match obj.value {
        // Composite types: check entity tag bit
        PsValue::String { entity, .. } => entity.is_global(),
        PsValue::Array { entity, .. } | PsValue::PackedArray { entity, .. } => entity.is_global(),
        PsValue::Dict(entity) => entity.is_global(),
        PsValue::File(entity) => entity.is_global(),
        // Simple types are not in VM — always global per PLRM
        _ => true,
    };
    ctx.o_stack.pop()?;
    ctx.o_stack.push(PsObject::bool(is_global))?;
    Ok(())
}

/// `vmreclaim`: int → — (request garbage collection — no-op for Phase 2)
pub fn op_vmreclaim(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let obj = ctx.o_stack.peek(0)?;
    match obj.value {
        PsValue::Int(i) => {
            // Valid values: -2, -1, 0, 1, 2
            if !(-2..=2).contains(&i) {
                return Err(PsError::RangeCheck);
            }
            ctx.o_stack.pop()?;
            Ok(()) // No-op (no GC in stet)
        }
        _ => Err(PsError::TypeCheck),
    }
}

/// Helper: allocate a string in the current VM mode (global or local).
pub fn alloc_string(ctx: &mut Context, bytes: &[u8]) -> stet_core::object::EntityId {
    let global = ctx.vm_alloc_mode;
    alloc_string_in(ctx, bytes, global)
}

/// Helper: allocate a string in an explicitly chosen VM.
///
/// Use this instead of [`alloc_string`] when the string is about to be stored
/// into a container whose VM is already fixed. See [`alloc_array_from_in`] for
/// why following the ambient `currentglobal` is wrong in that case.
pub fn alloc_string_in(
    ctx: &mut Context,
    bytes: &[u8],
    global: bool,
) -> stet_core::object::EntityId {
    let save_level = ctx.save_stack.current_level();
    let created = ctx.save_stack.last_save_id();
    let entity = ctx
        .strings
        .allocate_with(bytes.len(), save_level, global, created);
    ctx.strings
        .get_mut(entity, 0, bytes.len() as u32)
        .copy_from_slice(bytes);
    entity
}

/// Helper: allocate a zero-filled string in the current VM mode.
pub fn alloc_string_empty(ctx: &mut Context, len: usize) -> stet_core::object::EntityId {
    let save_level = ctx.save_stack.current_level();
    let global = ctx.vm_alloc_mode;
    let created = ctx.save_stack.last_save_id();
    ctx.strings.allocate_with(len, save_level, global, created)
}

/// Helper: allocate an array in the current VM mode.
pub fn alloc_array(ctx: &mut Context, len: usize) -> stet_core::object::EntityId {
    let global = ctx.vm_alloc_mode;
    alloc_array_in(ctx, len, global)
}

/// Helper: allocate a null-filled array in an explicitly chosen VM.
///
/// Use this instead of [`alloc_array`] when the array is about to be stored
/// into a container whose VM is already fixed. See [`alloc_array_from_in`].
pub fn alloc_array_in(ctx: &mut Context, len: usize, global: bool) -> stet_core::object::EntityId {
    let save_level = ctx.save_stack.current_level();
    let created = ctx.save_stack.last_save_id();
    ctx.arrays.allocate_with(len, save_level, global, created)
}

/// Helper: allocate an array from initial elements in the current VM mode.
pub fn alloc_array_from(ctx: &mut Context, items: &[PsObject]) -> stet_core::object::EntityId {
    let global = ctx.vm_alloc_mode;
    alloc_array_from_in(ctx, items, global)
}

/// Helper: allocate an array from initial elements in an explicitly chosen VM.
///
/// Use this instead of [`alloc_array_from`] when the array is about to be
/// stored into a container whose VM is already fixed. Allocating per the
/// ambient `currentglobal` and then storing into a global container violates
/// PLRM 3.7.2 — the global container ends up referencing local VM, which
/// `restore` may release out from under it.
pub fn alloc_array_from_in(
    ctx: &mut Context,
    items: &[PsObject],
    global: bool,
) -> stet_core::object::EntityId {
    let save_level = ctx.save_stack.current_level();
    let created = ctx.save_stack.last_save_id();
    let entity = ctx
        .arrays
        .allocate_with(items.len(), save_level, global, created);
    let dest = ctx.arrays.get_mut(entity, 0, items.len() as u32);
    dest.copy_from_slice(items);
    entity
}

/// Helper: allocate a dict in the current VM mode.
/// Depth ceiling for [`promote_to_global`]. Beyond it the value is left alone,
/// which is no worse than the shallow copy this replaces.
const PROMOTE_MAX_DEPTH: usize = 64;

/// Copy `obj` into global VM, deep-copying every local composite it reaches.
///
/// PLRM 3.7.2 forbids a composite in global VM from referencing local VM,
/// because local VM is what `restore` reclaims: the global object outlives the
/// restore and is left pointing at storage that no longer exists. Promoting a
/// value into global VM therefore has to promote everything reachable from it,
/// not just its top level.
///
/// `seen` maps an already-promoted local composite to its global counterpart,
/// which both terminates cycles (a dict may contain itself) and preserves
/// sharing, so two references to one object stay one object after promotion.
pub fn promote_to_global(
    ctx: &mut Context,
    obj: PsObject,
    seen: &mut std::collections::HashMap<(EntityId, u32, u32), PsObject>,
    depth: usize,
) -> PsObject {
    if depth > PROMOTE_MAX_DEPTH {
        return obj;
    }
    let flags = obj.flags;
    match obj.value {
        PsValue::String { entity, start, len } if !entity.is_global() => {
            let key = (entity, start, len);
            if let Some(done) = seen.get(&key) {
                return *done;
            }
            let bytes = ctx.strings.get(entity, start, len).to_vec();
            let new_entity =
                ctx.strings
                    .allocate_from_with(&bytes, ctx.save_stack.current_level(), true, 0);
            let promoted = PsObject {
                value: PsValue::String {
                    entity: new_entity,
                    start: 0,
                    len,
                },
                flags,
            };
            seen.insert(key, promoted);
            promoted
        }
        PsValue::Array { entity, start, len } | PsValue::PackedArray { entity, start, len }
            if !entity.is_global() =>
        {
            let key = (entity, start, len);
            if let Some(done) = seen.get(&key) {
                return *done;
            }
            let new_entity =
                ctx.arrays
                    .allocate_with(len as usize, ctx.save_stack.current_level(), true, 0);
            let promoted = PsObject {
                value: PsValue::Array {
                    entity: new_entity,
                    start: 0,
                    len,
                },
                flags,
            };
            // Record before descending so a cycle back to this array resolves.
            seen.insert(key, promoted);
            for i in 0..len {
                let elem = ctx.arrays.get_element(entity, start + i);
                let promoted_elem = promote_to_global(ctx, elem, seen, depth + 1);
                ctx.arrays.set_element(new_entity, i, promoted_elem);
            }
            promoted
        }
        PsValue::Dict(entity) if !entity.is_global() => {
            let key = (entity, 0, 0);
            if let Some(done) = seen.get(&key) {
                return *done;
            }
            let max_length = ctx.dicts.max_length(entity);
            let name = ctx.dicts.get_name(entity).to_vec();
            let new_entity =
                ctx.dicts
                    .allocate_with(max_length, &name, ctx.save_stack.current_level(), true, 0);
            let promoted = PsObject {
                value: PsValue::Dict(new_entity),
                flags,
            };
            seen.insert(key, promoted);
            let entries: Vec<(DictKey, PsObject)> = ctx
                .dicts
                .entry(entity)
                .entries
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            for (k, v) in entries {
                let promoted_val = promote_to_global(ctx, v, seen, depth + 1);
                ctx.dicts.put(new_entity, k, promoted_val);
            }
            promoted
        }
        // Already global, or a simple type that lives in no VM.
        _ => obj,
    }
}

pub fn alloc_dict(
    ctx: &mut Context,
    max_length: usize,
    name: &[u8],
) -> stet_core::object::EntityId {
    let global = ctx.vm_alloc_mode;
    alloc_dict_in(ctx, max_length, name, global)
}

/// Helper: allocate a dict in an explicitly chosen VM.
///
/// Use this instead of [`alloc_dict`] when the dict is about to be stored into
/// a container whose VM is already fixed, so the ambient `currentglobal` is the
/// wrong thing to follow.
///
/// Prefer either of these over `ctx.dicts.allocate`, which hardcodes save level
/// 0 and `created_after_save` 0. A dict stamped that way claims to predate
/// every `save` while still being released by one, which defeats both the
/// `invalidrestore` check and the lifetime reasoning in
/// [`stet_core::vm_audit`].
pub fn alloc_dict_in(
    ctx: &mut Context,
    max_length: usize,
    name: &[u8],
    global: bool,
) -> stet_core::object::EntityId {
    let save_level = ctx.save_stack.current_level();
    let created = ctx.save_stack.last_save_id();
    ctx.dicts
        .allocate_with(max_length, name, save_level, global, created)
}

/// Helper: create a PsObject array with the global flag set appropriately.
pub fn make_array_obj(ctx: &Context, entity: stet_core::object::EntityId, len: u32) -> PsObject {
    let mut obj = PsObject::array(entity, len);
    if ctx.vm_alloc_mode {
        obj.flags = ObjFlags::new(ObjFlags::ACCESS_UNLIMITED, false, true, true);
    }
    obj
}

/// Helper: create a PsObject string with the global flag set appropriately.
pub fn make_string_obj(ctx: &Context, entity: stet_core::object::EntityId, len: u32) -> PsObject {
    let mut obj = PsObject::string(entity, len);
    if ctx.vm_alloc_mode {
        obj.flags = ObjFlags::new(ObjFlags::ACCESS_UNLIMITED, false, true, true);
    }
    obj
}

/// Helper: create a PsObject dict with the global flag set appropriately.
pub fn make_dict_obj(ctx: &Context, entity: stet_core::object::EntityId) -> PsObject {
    let mut obj = PsObject::dict(entity);
    if ctx.vm_alloc_mode {
        obj.flags = ObjFlags::new(ObjFlags::ACCESS_UNLIMITED, false, true, true);
    }
    obj
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx() -> Context {
        Context::new()
    }

    /// Promotion must reach every local composite in the graph, not just the
    /// top level. A global dict left holding a local array is exactly the
    /// PLRM 3.7.2 violation this exists to prevent.
    #[test]
    fn test_promote_to_global_is_deep() {
        let mut ctx = test_ctx();

        let inner_arr = ctx
            .arrays
            .allocate_from_at_level_zero(&[PsObject::int(612), PsObject::int(792)]);
        let inner_dict = ctx.dicts.allocate_at_level_zero(4, b"inner");
        let s_entity = ctx.strings.allocate_from_at_level_zero(b"hello");
        let k_page = ctx.names.intern(b"PageSize");
        let k_sub = ctx.names.intern(b"Sub");
        let k_str = ctx.names.intern(b"Note");

        let outer = ctx.dicts.allocate_at_level_zero(8, b"pagedevice");
        ctx.dicts
            .put(outer, DictKey::Name(k_page), PsObject::array(inner_arr, 2));
        ctx.dicts
            .put(outer, DictKey::Name(k_sub), PsObject::dict(inner_dict));
        ctx.dicts
            .put(outer, DictKey::Name(k_str), PsObject::string(s_entity, 5));
        assert!(!outer.is_global(), "fixture should start local");

        let mut seen = std::collections::HashMap::new();
        let promoted = promote_to_global(&mut ctx, PsObject::dict(outer), &mut seen, 0);

        let new_dict = match promoted.value {
            PsValue::Dict(e) => e,
            other => panic!("expected a dict, got {other:?}"),
        };
        assert!(new_dict.is_global(), "the dict itself must be promoted");

        match ctx
            .dicts
            .get(new_dict, &DictKey::Name(k_page))
            .unwrap()
            .value
        {
            PsValue::Array { entity, len, .. } => {
                assert!(entity.is_global(), "nested array must be promoted");
                assert_eq!(len, 2);
                assert_eq!(ctx.arrays.get_element(entity, 0).as_f64(), Some(612.0));
                assert_eq!(ctx.arrays.get_element(entity, 1).as_f64(), Some(792.0));
            }
            other => panic!("expected an array, got {other:?}"),
        }
        match ctx
            .dicts
            .get(new_dict, &DictKey::Name(k_sub))
            .unwrap()
            .value
        {
            PsValue::Dict(e) => assert!(e.is_global(), "nested dict must be promoted"),
            other => panic!("expected a dict, got {other:?}"),
        }
        match ctx
            .dicts
            .get(new_dict, &DictKey::Name(k_str))
            .unwrap()
            .value
        {
            PsValue::String { entity, start, len } => {
                assert!(entity.is_global(), "nested string must be promoted");
                assert_eq!(ctx.strings.get(entity, start, len), b"hello");
            }
            other => panic!("expected a string, got {other:?}"),
        }
    }

    /// A dict that contains itself must not send the walk into a loop, and the
    /// promoted copy must be self-referential in the same way.
    #[test]
    fn test_promote_to_global_handles_cycles_and_sharing() {
        let mut ctx = test_ctx();
        let d = ctx.dicts.allocate_at_level_zero(4, b"cyclic");
        let k_self = ctx.names.intern(b"Self");
        ctx.dicts.put(d, DictKey::Name(k_self), PsObject::dict(d));

        // The same array reached by two keys must stay one array afterwards.
        let shared = ctx.arrays.allocate_from_at_level_zero(&[PsObject::int(1)]);
        let k_a = ctx.names.intern(b"A");
        let k_b = ctx.names.intern(b"B");
        ctx.dicts
            .put(d, DictKey::Name(k_a), PsObject::array(shared, 1));
        ctx.dicts
            .put(d, DictKey::Name(k_b), PsObject::array(shared, 1));

        let mut seen = std::collections::HashMap::new();
        let promoted = promote_to_global(&mut ctx, PsObject::dict(d), &mut seen, 0);
        let new_dict = match promoted.value {
            PsValue::Dict(e) => e,
            other => panic!("expected a dict, got {other:?}"),
        };

        match ctx
            .dicts
            .get(new_dict, &DictKey::Name(k_self))
            .unwrap()
            .value
        {
            PsValue::Dict(e) => assert_eq!(e, new_dict, "cycle must close on the promoted dict"),
            other => panic!("expected a dict, got {other:?}"),
        }
        let a = ctx.dicts.get(new_dict, &DictKey::Name(k_a)).unwrap().value;
        let b = ctx.dicts.get(new_dict, &DictKey::Name(k_b)).unwrap().value;
        match (a, b) {
            (PsValue::Array { entity: ea, .. }, PsValue::Array { entity: eb, .. }) => {
                assert!(ea.is_global());
                assert_eq!(ea, eb, "sharing must be preserved, not duplicated");
            }
            other => panic!("expected two arrays, got {other:?}"),
        }
    }

    /// Values already in global VM, and simple types, pass through untouched.
    #[test]
    fn test_promote_to_global_leaves_globals_and_simples_alone() {
        let mut ctx = test_ctx();
        let mut seen = std::collections::HashMap::new();

        let n = PsObject::int(42);
        assert_eq!(
            promote_to_global(&mut ctx, n, &mut seen, 0).value,
            PsValue::Int(42)
        );

        let g = ctx.dicts.allocate_with(4, b"g", 0, true, 0);
        let before = ctx.dicts.entity_count();
        let out = promote_to_global(&mut ctx, PsObject::dict(g), &mut seen, 0);
        assert_eq!(
            out.value,
            PsValue::Dict(g),
            "already-global dict is returned as is"
        );
        assert_eq!(
            ctx.dicts.entity_count(),
            before,
            "promoting a global value must not allocate"
        );
    }

    #[test]
    fn test_save_restore() {
        let mut ctx = test_ctx();
        op_save(&mut ctx).unwrap();
        assert_eq!(ctx.o_stack.len(), 1);
        let save_obj = ctx.o_stack.peek(0).unwrap();
        assert!(matches!(save_obj.value, PsValue::Save(_)));
        op_restore_now(&mut ctx).unwrap();
        assert!(ctx.o_stack.is_empty());
    }

    #[test]
    fn test_vmstatus() {
        let mut ctx = test_ctx();
        op_vmstatus(&mut ctx).unwrap();
        assert_eq!(ctx.o_stack.len(), 3);
        let max = ctx.o_stack.pop().unwrap();
        let _used = ctx.o_stack.pop().unwrap();
        let level = ctx.o_stack.pop().unwrap();
        assert!(max.as_i32().unwrap() > 0);
        assert_eq!(level.as_i32(), Some(0));
    }

    #[test]
    fn test_setglobal_currentglobal() {
        let mut ctx = test_ctx();
        assert!(!ctx.vm_alloc_mode);

        ctx.o_stack.push(PsObject::bool(true)).unwrap();
        op_setglobal(&mut ctx).unwrap();
        assert!(ctx.vm_alloc_mode);

        op_currentglobal(&mut ctx).unwrap();
        assert!(matches!(
            ctx.o_stack.pop().unwrap().value,
            PsValue::Bool(true)
        ));
    }

    #[test]
    fn test_gcheck_simple() {
        let mut ctx = test_ctx();
        // Simple objects are not in VM — gcheck always returns true per PLRM
        ctx.o_stack.push(PsObject::int(42)).unwrap();
        op_gcheck(&mut ctx).unwrap();
        assert!(matches!(
            ctx.o_stack.pop().unwrap().value,
            PsValue::Bool(true)
        ));
    }

    #[test]
    fn test_gcheck_global_array() {
        let mut ctx = test_ctx();
        ctx.vm_alloc_mode = true;
        let entity = alloc_array(&mut ctx, 3);
        let obj = make_array_obj(&ctx, entity, 3);
        ctx.o_stack.push(obj).unwrap();
        op_gcheck(&mut ctx).unwrap();
        assert!(matches!(
            ctx.o_stack.pop().unwrap().value,
            PsValue::Bool(true)
        ));
    }

    #[test]
    fn test_vmreclaim_noop() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::int(0)).unwrap();
        op_vmreclaim(&mut ctx).unwrap();
        assert!(ctx.o_stack.is_empty());
    }

    #[test]
    fn test_restore_typecheck() {
        let mut ctx = test_ctx();
        ctx.o_stack.push(PsObject::int(42)).unwrap();
        assert_eq!(op_restore_now(&mut ctx), Err(PsError::TypeCheck));
    }

    #[test]
    fn test_restore_invalid() {
        let mut ctx = test_ctx();
        // Push a save object with a bogus ID
        ctx.o_stack
            .push(PsObject {
                value: PsValue::Save(SaveLevel(999)),
                flags: stet_core::object::ObjFlags::literal(),
            })
            .unwrap();
        assert_eq!(op_restore_now(&mut ctx), Err(PsError::InvalidRestore));
    }

    #[test]
    fn test_nested_save_restore() {
        let mut ctx = test_ctx();
        op_save(&mut ctx).unwrap();
        let s1 = ctx.o_stack.pop().unwrap();
        op_save(&mut ctx).unwrap();
        let s2 = ctx.o_stack.pop().unwrap();

        // Must restore in order: s2 first, then s1
        ctx.o_stack.push(s2).unwrap();
        op_restore_now(&mut ctx).unwrap();
        ctx.o_stack.push(s1).unwrap();
        op_restore_now(&mut ctx).unwrap();
    }

    #[test]
    fn test_restore_skips_newer() {
        // Per PLRM: "restore can reset VM to the state represented by any
        // save object that is still valid, not necessarily the one produced
        // by the most recent save."
        let mut ctx = test_ctx();
        op_save(&mut ctx).unwrap();
        let s1 = ctx.o_stack.pop().unwrap();
        op_save(&mut ctx).unwrap();
        let s2 = ctx.o_stack.pop().unwrap();

        // Restoring s1 should succeed and also invalidate s2
        ctx.o_stack.push(s1).unwrap();
        assert_eq!(op_restore_now(&mut ctx), Ok(()));

        // s2 is now invalid — restoring it should fail
        ctx.o_stack.push(s2).unwrap();
        assert_eq!(op_restore_now(&mut ctx), Err(PsError::InvalidRestore));
    }

    #[test]
    fn test_vmstatus_after_save() {
        let mut ctx = test_ctx();
        op_save(&mut ctx).unwrap();
        ctx.o_stack.pop().unwrap(); // discard save obj
        op_vmstatus(&mut ctx).unwrap();
        let _max = ctx.o_stack.pop().unwrap();
        let _used = ctx.o_stack.pop().unwrap();
        let level = ctx.o_stack.pop().unwrap();
        assert_eq!(level.as_i32(), Some(1));
    }
}
