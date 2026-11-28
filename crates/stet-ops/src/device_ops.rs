// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Page device operators: setpagedevice, currentpagedevice, nulldevice,
//! and internal continuation operators for showpage/copypage protocol.

use stet_core::context::Context;
use stet_core::dict::DictKey;
use stet_core::error::PsError;
use stet_core::object::{EntityId, ObjFlags, PsObject, PsValue};
use stet_core::output_template::{ExpandError, OutputTemplate};
use stet_fonts::geometry::{Matrix, PathSegment};

// ---------- Page device dict helpers ----------

/// Read a `[x y]` numeric pair from the page device dict.
pub fn get_pd_f64_pair(ctx: &Context, key: &[u8]) -> Result<(f64, f64), PsError> {
    let pd = ctx.gstate.page_device.ok_or(PsError::Undefined)?;
    let name_id = ctx.names.find(key).ok_or(PsError::Undefined)?;
    let obj = ctx
        .dicts
        .get(pd, &DictKey::Name(name_id))
        .ok_or(PsError::Undefined)?;
    match obj.value {
        PsValue::Array { entity, start, len } | PsValue::PackedArray { entity, start, len }
            if len >= 2 =>
        {
            let elems = ctx.arrays.get(entity, start, len);
            let x = elems[0].as_f64().ok_or(PsError::TypeCheck)?;
            let y = elems[1].as_f64().ok_or(PsError::TypeCheck)?;
            Ok((x, y))
        }
        _ => Err(PsError::TypeCheck),
    }
}

/// Store a `[v1 v2]` array into the page device dict.
pub fn set_pd_array(ctx: &mut Context, key: &[u8], values: &[f64]) {
    if let Some(pd) = ctx.gstate.page_device {
        let name_id = ctx.names.intern(key);
        let items: Vec<PsObject> = values.iter().map(|&v| PsObject::real(v)).collect();
        // Allocate in the page device's own VM, not the ambient `currentglobal`:
        // a local array stored into a global page device would be a PLRM 3.7.2
        // violation, pointing at storage a later `restore` releases.
        let pd_global = pd.is_global();
        let entity = crate::vm_ops::alloc_array_from_in(ctx, &items, pd_global);
        let mut arr = PsObject::array(entity, items.len() as u32);
        if pd_global {
            arr.flags = ObjFlags::new(ObjFlags::ACCESS_UNLIMITED, false, true, true);
        }
        ctx.cow_check_dict(pd);
        ctx.dicts.put(pd, DictKey::Name(name_id), arr);
    }
}

/// Check if a key exists in the page device dict.
pub fn has_pd_key(ctx: &Context, key: &[u8]) -> bool {
    if let Some(pd) = ctx.gstate.page_device
        && let Some(name_id) = ctx.names.find(key)
    {
        return ctx.dicts.known(pd, &DictKey::Name(name_id));
    }
    false
}

/// Check if the current page device is a null device.
pub fn is_null_device(ctx: &Context) -> bool {
    ctx.null_device_active()
}

/// Read an integer from the page device dict.
pub fn get_pd_int(ctx: &Context, key: &[u8]) -> Result<i32, PsError> {
    let pd = ctx.gstate.page_device.ok_or(PsError::Undefined)?;
    let name_id = ctx.names.find(key).ok_or(PsError::Undefined)?;
    let obj = ctx
        .dicts
        .get(pd, &DictKey::Name(name_id))
        .ok_or(PsError::Undefined)?;
    match obj.value {
        PsValue::Int(v) => i32::try_from(v).map_err(|_| PsError::RangeCheck),
        _ => Err(PsError::TypeCheck),
    }
}

/// Set an integer in the page device dict.
pub fn set_pd_int(ctx: &mut Context, key: &[u8], val: i32) {
    if let Some(pd) = ctx.gstate.page_device {
        let name_id = ctx.names.intern(key);
        ctx.cow_check_dict(pd);
        ctx.dicts
            .put(pd, DictKey::Name(name_id), PsObject::int(val));
    }
}

/// Read a procedure/value from the page device dict.
pub fn get_pd_value(ctx: &Context, key: &[u8]) -> Option<PsObject> {
    let pd = ctx.gstate.page_device?;
    let name_id = ctx.names.find(key)?;
    ctx.dicts.get(pd, &DictKey::Name(name_id))
}

// ---------- setpagedevice ----------

/// Clamp a file-declared page size to something physically meaningful:
/// at most [`Context::max_page_size_points`] a side.
///
/// That bounds the untrusted half of the page-size calculation only. Render
/// resolution is deliberately **not** capped: pixel dimensions are
/// `points * dpi / 72`, and while the points come from the file, the DPI is
/// the caller's explicit request. A 1200 dpi prepress proof of a large-format
/// page is a legitimate gigapixel render, and refusing it would be worse than
/// the denial of service it prevents. Bounding the points alone still rejects
/// `<< /PageSize [2000000 2000000] >> setpagedevice` — 27,777 inches is not a
/// page at any resolution.
///
/// Non-finite and non-positive values fall back to US Letter rather than
/// propagating: a NaN width would otherwise reach the renderer as a zero or
/// garbage pixel count. `setpagedevice` refuses such a size; this guards
/// any other way one reaches the page device, such as a device resource.
fn clamp_page_size(ctx: &Context, width: f64, height: f64) -> (f64, f64) {
    // A limit that is not greater than zero (NaN included) would empty or
    // unclamp every page: the field is public, so fall back to the default.
    let limit = if ctx.max_page_size_points > 0.0 {
        ctx.max_page_size_points
    } else {
        stet_core::context::DEFAULT_MAX_PAGE_SIZE_POINTS
    };
    let clamp_one = |v: f64, fallback: f64| {
        if !v.is_finite() || v <= 0.0 {
            fallback
        } else {
            v.min(limit)
        }
    };
    let w = clamp_one(width, 612.0);
    let h = clamp_one(height, 792.0);
    if w != width || h != height {
        eprintln!(
            "Warning: PageSize [{width} {height}] is outside the supported range; \
             using [{w} {h}] (limit {limit} pt per side)"
        );
    }
    (w, h)
}

/// `setpagedevice`: dict → —
///
/// Merges the request dictionary into the current page device dictionary.
/// If this is the first call or the OutputDevice changes, loads the device
/// definition from `resources/OutputDevice/{name}.ps`.
pub fn op_setpagedevice(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let req_obj = ctx.o_stack.peek(0)?;
    let req_entity = match req_obj.value {
        PsValue::Dict(e) => e,
        _ => return Err(PsError::TypeCheck),
    };
    ctx.o_stack.pop()?;

    // The outgoing device's EndPage, with reason 2 (PLRM 3e §6.2.6). Every
    // setpagedevice deactivates the current device, as in Ghostscript,
    // including one that only changes a parameter.
    deactivate_page_device(ctx)?;

    // PLRM: when current device is not a page device (e.g. after nulldevice),
    // or when switching to a different output device, create a new device
    // dictionary from scratch before merging request params.
    let is_page_name = ctx.names.intern(b".IsPageDevice");
    let od_name = ctx.names.intern(b"OutputDevice");

    // Check if current page device has .IsPageDevice
    let cur_has_is_page = ctx
        .gstate
        .page_device
        .is_some_and(|pd| ctx.dicts.get(pd, &DictKey::Name(is_page_name)).is_some());

    let mut need_full_reload = !cur_has_is_page;

    // Back from the null device to the output device it replaced: the same
    // physical device, so its counts carry on, as in Ghostscript.
    let returning_from_null = is_null_device(ctx) && {
        let prev_od = ctx.names.intern(b".PrevOutputDevice");
        let prev = ctx
            .gstate
            .page_device
            .and_then(|pd| ctx.dicts.get(pd, &DictKey::Name(prev_od)));
        match ctx.dicts.get(req_entity, &DictKey::Name(od_name)) {
            None => true,
            Some(req) => prev.is_some_and(|p| p.value == req.value),
        }
    };

    // Also reload when switching to a different output device
    if !need_full_reload {
        let req_od = ctx.dicts.get(req_entity, &DictKey::Name(od_name));
        let cur_od = ctx
            .gstate
            .page_device
            .and_then(|pd| ctx.dicts.get(pd, &DictKey::Name(od_name)));
        if let (Some(req), Some(cur)) = (req_od, cur_od)
            && req.value != cur.value
        {
            need_full_reload = true;
        }
    }

    // The dictionary the request merges into: the current page device, or
    // the device resource when the request starts a new device.
    let base = if need_full_reload {
        load_output_device(ctx, req_entity)
    } else {
        ctx.gstate.page_device
    };

    // A request that fails leaves the page device as it was (PLRM 6.2.7):
    // its parameters, the page and the graphics state. Ghostscript has
    // called EndPage by then, so the check comes after deactivation. The
    // request goes back on the stack for the error.
    let verdict = match check_request(ctx, req_entity, base) {
        Ok(verdict) => verdict,
        Err(e) => {
            ctx.o_stack.push(req_obj)?;
            return Err(e);
        }
    };
    let base_pd = alloc_page_device(ctx);
    copy_dict(ctx, verdict.base, base_pd);
    merge_request_dict(ctx, req_entity, base_pd, &verdict);

    ctx.gstate.page_device = Some(base_pd);
    // A new device starts counting showpages and pages afresh; a parameter
    // change keeps both, and so does a return from the null device.
    if need_full_reload && !returning_from_null {
        ctx.showpage_count = 0;
        ctx.page_count = 0;
    }

    let (media_w, media_h, dpi_x, dpi_y) = configure_device(ctx);
    set_pd_array(ctx, b"MediaSize", &[media_w as f64, media_h as f64]);
    // Whatever the null device was given goes nowhere, here as anywhere.
    ctx.discard_null_marks();

    // Compute CTM from HWResolution
    let scale_x = dpi_x / 72.0;
    let scale_y = dpi_y / 72.0;
    let ctm = Matrix::new(scale_x, 0.0, 0.0, -scale_y, 0.0, media_h as f64);
    ctx.gstate.ctm = ctm;
    ctx.gstate.default_ctm = ctm;

    // PLRM setpagedevice: "reinitializes everything in the graphics state
    // except the font parameter, including parameters not affected by
    // initgraphics". The page device and CTM were just computed.
    let page_device = ctx.gstate.page_device;
    let default_ctm = ctx.gstate.default_ctm;
    let saved_ctm = ctx.gstate.ctm;
    let current_font = ctx.gstate.current_font;
    let clip_path_version = ctx.gstate.clip_path_version;
    ctx.gstate = ctx.initial_gstate();
    ctx.gstate.page_device = page_device;
    ctx.gstate.current_font = current_font;
    // Advanced, not reset: `grestore` compares versions to decide whether
    // the device clip needs re-emitting.
    ctx.gstate.clip_path_version = clip_path_version + 1;
    ctx.gstate.ctm = saved_ctm;
    ctx.gstate.default_ctm = default_ctm;

    // Init clip on device, and erase the page: whatever was painted before
    // setpagedevice does not carry onto the new device's first page.
    if let Some(ref mut device) = ctx.device {
        device.init_clip();
        device.erase_page();
    }
    ctx.display_list.clear();
    // Erased with the graphics state just reinitialized, transfer function
    // included (PLRM `setpagedevice`), so it is white.
    ctx.page_erase_fill = None;

    // Push Install and BeginPage procs on e_stack for execution.
    // e_stack is LIFO: last pushed runs first.
    // We want execution order: Install first, then BeginPage (with the showpage count on o_stack).
    // So push order is: BeginPage setup (bottom), Install (top).
    let install_obj = get_pd_value(ctx, b"Install").filter(runs);
    let begin_obj = get_pd_value(ctx, b"BeginPage").filter(runs);

    // e_stack is LIFO: last pushed runs first.
    // Desired execution order: Install, then push the count, then BeginPage,
    // then the PolicyReport for any unmet requests.
    // So push order (bottom→top): PolicyReport, its dict, BeginPage, count
    // literal, Install.
    push_policy_report(ctx, &verdict.unmet)?;
    if let Some(begin_obj) = begin_obj {
        ctx.e_stack.push(begin_obj)?;
        // A literal int on e_stack gets pushed to o_stack by the eval loop
        ctx.e_stack.push(PsObject::int(ctx.showpage_count))?;
    }

    if let Some(install_obj) = install_obj {
        ctx.e_stack.push(install_obj)?;
    }

    Ok(())
}

/// `currentpagedevice`: — → dict
///
/// Returns a read-only copy of the current page device dictionary, with the
/// device's `PageCount`.
pub fn op_currentpagedevice(ctx: &mut Context) -> Result<(), PsError> {
    if let Some(pd) = ctx.gstate.page_device {
        // Create a read-only copy, in local VM for the reason the page
        // device itself is there (`alloc_page_device`).
        let copy = alloc_page_device(ctx);
        copy_dict(ctx, pd, copy);
        // The count is the device's, not the dict's (`Context::page_count`).
        let page_count = DictKey::Name(ctx.names.intern(b"PageCount"));
        if ctx.dicts.known(copy, &page_count) {
            ctx.dicts
                .put(copy, page_count, PsObject::int(ctx.page_count));
        }
        ctx.dicts.set_access(copy, ObjFlags::ACCESS_READ_ONLY);
        let mut obj = PsObject::dict(copy);
        obj.flags = ObjFlags::new(ObjFlags::ACCESS_READ_ONLY, false, false, false);
        ctx.o_stack.push(obj)?;
    } else {
        // No page device: push empty dict
        let entity = crate::vm_ops::alloc_dict(ctx, 0, b"pagedevice");
        ctx.o_stack.push(PsObject::dict(entity))?;
    }
    Ok(())
}

/// `nulldevice`: — → — (install a null rendering device)
pub fn op_nulldevice(ctx: &mut Context) -> Result<(), PsError> {
    // The program has asked for no output; remember it for the job so the
    // end-of-job dropped-page diagnostic stays quiet (see the field's docs).
    ctx.null_device_used = true;

    // Save current OutputDevice name for recovery
    let prev_device_name = get_pd_value(ctx, b"OutputDevice");

    // Create new page_device dict with .NullDevice true
    let pd = crate::vm_ops::alloc_dict(ctx, 10, b"nulldevice");
    let null_dev_name = ctx.names.intern(b".NullDevice");
    ctx.dicts
        .put(pd, DictKey::Name(null_dev_name), PsObject::bool(true));

    if let Some(prev) = prev_device_name {
        let prev_name = ctx.names.intern(b".PrevOutputDevice");
        ctx.dicts.put(pd, DictKey::Name(prev_name), prev);
    }

    // Store dummy PageSize for clippath fallback
    let ps_name = ctx.names.intern(b"PageSize");
    let items = [PsObject::real(0.0), PsObject::real(0.0)];
    let arr_entity = crate::vm_ops::alloc_array_from(ctx, &items);
    let arr_obj = crate::vm_ops::make_array_obj(ctx, arr_entity, 2);
    ctx.dicts.put(pd, DictKey::Name(ps_name), arr_obj);

    // The output device stays: the null device is this graphics state's,
    // and reinstating a graphics state with a page device brings that back
    // (PLRM Example 6.2). Meanwhile marks go nowhere
    // (`Context::current_display_list_mut`) and no page is sent.
    ctx.gstate.page_device = Some(pd);

    // Set CTM and default CTM to identity matrix
    ctx.gstate.ctm = Matrix::identity();
    ctx.gstate.default_ctm = Matrix::identity();

    // Set clipping to degenerate path (single MoveTo)
    ctx.gstate.set_clip({
        let mut p = stet_fonts::geometry::PsPath::new();
        p.segments.push(PathSegment::MoveTo(0.0, 0.0));
        p
    });

    // Clear current path and current point
    ctx.gstate.path.clear();
    ctx.gstate.current_point = None;

    Ok(())
}

// ---------- flushpage ----------

/// `flushpage`: — → — (render current page without any state changes)
///
/// Forces immediate rendering of the current page contents to the output
/// device without erasing the page, advancing the page count, or
/// reinitializing the graphics state. Does not call EndPage/BeginPage.
pub fn op_flushpage(ctx: &mut Context) -> Result<(), PsError> {
    if is_null_device(ctx) {
        return Ok(());
    }

    // In viewer mode, send a clone of the display list through the channel
    // without clearing it (unlike showpage's take_display_list).
    if let Some(ref sender) = ctx.display_list_sender {
        let dpi = ctx.current_page_dpi();
        let (w, h) = ctx
            .device
            .as_ref()
            .map(|d| d.page_size())
            .unwrap_or((ctx.page_width, ctx.page_height));
        let _ = sender.send((ctx.display_list.clone(), dpi, w, h, None, false));
        return Ok(());
    }

    // Non-viewer mode: replay directly to device without consuming the list
    if let Some(ref mut device) = ctx.device {
        stet_core::device::replay_to_device(&ctx.display_list, device.as_mut());
    }

    Ok(())
}

// ---------- copypage ----------

/// `copypage`: — → — (transmit the current page)
///
/// In LanguageLevel 3, `copypage` is `showpage` without the `initgraphics`
/// (PLRM 3e, `copypage`): it passes `EndPage` reason code 0 "as if the call
/// were coming from `showpage`", erases the page once it is transmitted, and
/// calls `BeginPage` last. Ghostscript behaves the same. The LanguageLevel 2
/// behaviour — reason 1, the page kept for the next — is gone from the
/// language stet implements.
pub fn op_copypage(ctx: &mut Context) -> Result<(), PsError> {
    if !ctx.group_stack.is_empty() {
        return Err(PsError::RangeCheck);
    }
    if crate::device_ops::is_null_device(ctx) {
        ctx.discard_null_marks();
        return Ok(());
    }

    if let Some(end_page) = end_page_proc(ctx) {
        // Reason 0, as for showpage.
        return push_end_page(ctx, end_page, 0, b".copypage_continue");
    }

    // No EndPage procedure: transmit and erase directly.
    transmit_page_without_end_page(ctx);
    Ok(())
}

/// `showpage` and `copypage` without an `EndPage` procedure: transmit the
/// page, then erase it.
pub(crate) fn transmit_page_without_end_page(ctx: &mut Context) {
    ctx.showpage_count += 1;
    lay_down_erase_fill(ctx);
    if ctx.device.is_some() {
        if ctx.output_path.is_some() {
            let list = ctx.take_display_list();
            let device = ctx.device.as_mut().unwrap();
            let path = ctx.output_path.as_ref().unwrap();
            if let Err(e) = device.replay_and_show(list, path) {
                eprintln!("showpage error: {}", e);
            }
        } else {
            let device = ctx.device.as_mut().unwrap();
            stet_core::device::replay_to_device(&ctx.display_list, device.as_mut());
            ctx.display_list.clear();
        }
    } else {
        ctx.display_list.clear();
    }
    erase_sent_page(ctx);
}

/// Put the colour the last erase left (if not white) under the page's marks,
/// as the page is about to be sent.
fn lay_down_erase_fill(ctx: &mut Context) {
    if let Some(fill) = ctx.page_erase_fill.take() {
        let marks = std::mem::take(&mut ctx.display_list);
        let mut page = stet_core::display_list::DisplayList::new();
        page.set_page_group_color_space(marks.page_group_color_space());
        page.push(fill);
        for element in marks.into_elements() {
            page.push(element);
        }
        ctx.display_list = page;
    }
}

/// After a page is sent: erase it, which paints gray 1 through the transfer
/// function in force (PLRM `erasepage`). The colour waits in
/// `page_erase_fill` until the next page is sent.
fn erase_sent_page(ctx: &mut Context) {
    if let Some(ref mut device) = ctx.device {
        device.erase_page();
    }
    ctx.page_erase_fill = crate::paint_ops::erase_fill(ctx);
}

/// The page device's `EndPage`, if it has one: whatever it holds, which
/// runs as `exec` would run it. One that is not a procedure leaves itself
/// on the stack as its result, which is not a boolean, so `showpage` fails
/// with `typecheck`, as in Ghostscript, instead of the page going out as if
/// the device had no `EndPage`.
pub(crate) fn end_page_proc(ctx: &Context) -> Option<PsObject> {
    ctx.gstate.page_device?;
    get_pd_value(ctx, b"EndPage")
}

/// Run `end_page` from the execution stack with the showpage count and
/// `reason`, then the internal operator `continuation` with its result.
///
/// The continuation needs the operand stack's depth from before EndPage's
/// operands, to discard what EndPage leaves (see [`end_page_result`]). It
/// goes on the execution stack as a literal integer, under `end_page`, so the
/// eval loop pushes it onto the operand stack after EndPage returns, where the
/// continuation pops it. An error in EndPage unwinds it with the rest.
pub(crate) fn push_end_page(
    ctx: &mut Context,
    end_page: PsObject,
    reason: i32,
    continuation: &[u8],
) -> Result<(), PsError> {
    let continue_name = ctx.names.intern(continuation);
    let continue_op = ctx
        .dict_load(&DictKey::Name(continue_name))
        .ok_or(PsError::Undefined)?;
    let depth = ctx.o_stack.len();
    ctx.o_stack.push(PsObject::int(ctx.showpage_count))?;
    ctx.o_stack.push(PsObject::int(reason))?;
    ctx.e_stack.push(continue_op)?;
    ctx.e_stack.push(PsObject::int(depth as i64))?;
    ctx.e_stack.push(end_page)?;
    Ok(())
}

/// Take what an `EndPage` procedure returned, and discard anything else it
/// left on the operand stack: everything above `depth`, the operand stack's
/// depth before EndPage's two operands were pushed.
///
/// The result is the top of the stack, which must be a boolean
/// (`typecheck`), as PLRM 6.2.6 has it and Ghostscript checks; the stack is
/// left as EndPage left it for the error. The rest of what EndPage left
/// goes, as in Ghostscript, for every caller (`showpage`, `copypage`,
/// `setpagedevice`, `restore`, the end of a job). For `restore` that is
/// required as well as compatible: the restore may reclaim an object EndPage
/// made, so leaving it on the stack would leave a dangling reference.
fn end_page_result(ctx: &mut Context, depth: usize) -> Result<bool, PsError> {
    let PsValue::Bool(transmit) = ctx.o_stack.peek(0)?.value else {
        return Err(PsError::TypeCheck);
    };
    ctx.o_stack.truncate(depth);
    Ok(transmit)
}

// ---------- showpage continuation ----------

/// `.showpage_continue`: internal operator run after `showpage`'s `EndPage`
/// procedure, with its result on the operand stack.
pub fn op_showpage_continue(ctx: &mut Context) -> Result<(), PsError> {
    finish_page(ctx, false)
}

/// `.copypage_continue`: internal operator run after `copypage`'s `EndPage`
/// procedure, with its result on the operand stack.
pub fn op_copypage_continue(ctx: &mut Context) -> Result<(), PsError> {
    finish_page(ctx, true)
}

/// The rest of `showpage` or `copypage` once `EndPage` has returned
/// (PLRM 3e §6.2.6).
///
/// `true`: transmit the page, count it in `PageCount`, and erase it.
/// `false`: neither transmit nor erase — the page carries over, which is
/// how an `EndPage` accumulates several pages on one sheet. Either way
/// `showpage` then performs `initgraphics`, `copypage` does not, and both
/// call `BeginPage` last with the number of executions so far.
fn finish_page(ctx: &mut Context, copypage: bool) -> Result<(), PsError> {
    // The depth `push_end_page` left for us, on top of EndPage's result.
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let depth = match ctx.o_stack.peek(0)?.value {
        PsValue::Int(d) => usize::try_from(d).map_err(|_| PsError::RangeCheck)?,
        _ => return Err(PsError::TypeCheck),
    };
    ctx.o_stack.pop()?;
    let transmit = end_page_result(ctx, depth)?;
    ctx.showpage_count += 1;

    if transmit {
        transmit_page(ctx, if copypage { "copypage" } else { "showpage" })?;
        erase_sent_page(ctx);
    }

    if !copypage {
        reinitialize_graphics(ctx);
    }

    // Note: gstate_stack is NOT cleared by showpage (per PLRM). Programs
    // like dvi_ps rely on gsave/grestore around showpage to preserve
    // coordinate system setup across page boundaries.

    if let Some(begin_obj) = get_pd_value(ctx, b"BeginPage").filter(runs) {
        ctx.o_stack.push(PsObject::int(ctx.showpage_count))?;
        ctx.e_stack.push(begin_obj)?;
    }

    Ok(())
}

/// Transmit the current page, which `EndPage` has accepted: count it in
/// `PageCount`, which numbers the pages produced, and hand the display list
/// to the device unless `--pages` leaves it out.
fn transmit_page(ctx: &mut Context, operator: &str) -> Result<(), PsError> {
    ctx.page_count += 1;
    let page_count = ctx.page_count;

    // pdfmark: track completed-page count so /ANN pdfmarks issued without an
    // explicit /Page key can resolve to "the page being assembled right now"
    // via `current_page + 1`. After N pages we are mid-assembly of page N+1;
    // the operator uses that computation, not raw `current_page`.
    ctx.doc_structure.current_page = page_count as u32;

    let in_filter = ctx
        .page_filter
        .as_ref()
        .is_none_or(|f| f.contains(&page_count));
    lay_down_erase_fill(ctx);
    if in_filter {
        let list = ctx.take_display_list();
        let path = resolve_page_output(ctx, page_count)?;
        if let Some(ref mut device) = ctx.device
            && let Err(e) = device.replay_and_show(list, &path)
        {
            eprintln!("{operator} error: {e}");
        }
    } else {
        ctx.display_list.clear();
    }
    Ok(())
}

/// `showpage`'s `initgraphics`, with the CTM taken from the page device.
fn reinitialize_graphics(ctx: &mut Context) {
    ctx.gstate.init_graphics();
    let page_device = ctx.gstate.page_device;
    let default_ctm = ctx.gstate.default_ctm;

    if page_device.is_some() && !is_null_device(ctx) {
        if let Ok((_pw, ph)) = get_pd_f64_pair(ctx, b"PageSize")
            && let Ok((dpi_x, dpi_y)) = get_pd_f64_pair(ctx, b"HWResolution")
        {
            let scale_x = dpi_x / 72.0;
            let scale_y = dpi_y / 72.0;
            let media_h = (ph * scale_y).round() as u32;
            let ctm = Matrix::new(scale_x, 0.0, 0.0, -scale_y, 0.0, media_h as f64);
            ctx.gstate.ctm = ctm;
            ctx.gstate.default_ctm = ctm;
        }
    } else {
        ctx.gstate.ctm = default_ctm;
        ctx.gstate.default_ctm = default_ctm;
    }

    if let Some(ref mut device) = ctx.device {
        device.init_clip();
    }
}

// ---------- device deactivation ----------

/// Set the output device up for the current page device: its `PageSize`
/// and `HWResolution` give the page in device pixels. The device takes the
/// new size if it keeps itself — the PDF device holds every page of the job,
/// which a new device would lose — or a new one comes from the factory.
/// Returns the media size in pixels and the resolution.
fn configure_device(ctx: &mut Context) -> (u32, u32, f64, f64) {
    let (pw, ph) = get_pd_f64_pair(ctx, b"PageSize").unwrap_or((612.0, 792.0));
    let (pw, ph) = clamp_page_size(ctx, pw, ph);
    let (dpi_x, dpi_y) = get_pd_f64_pair(ctx, b"HWResolution").unwrap_or((72.0, 72.0));
    let media_w = (pw * dpi_x / 72.0).round() as u32;
    let media_h = (ph * dpi_y / 72.0).round() as u32;

    // Update page_width/page_height for fallback code
    ctx.page_width = pw as u32;
    ctx.page_height = ph as u32;

    let media = (media_w, media_h);
    let kept = ctx
        .device
        .as_mut()
        .is_some_and(|device| device.resize_page(media, (pw, ph)));
    if !kept && let Some(factory) = ctx.device_factory.take() {
        let mut device = factory(media_w, media_h);
        device.resize_page(media, (pw, ph));
        ctx.device = Some(device);
        ctx.device_factory = Some(factory);
    }
    (media_w, media_h, dpi_x, dpi_y)
}

/// What reinstating a graphics state does to the device, decided by
/// [`begin_reinstate`] and finished by [`finish_reinstate`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Reactivation {
    /// The same page device, or the null device: nothing.
    None,
    /// From the null device (or none) to a page device: the device takes
    /// its parameters, and nothing else happens (PLRM Example 6.2).
    FromNull,
    /// From one page device to another (PLRM Example 6.1): the outgoing
    /// one's `EndPage` has run; the page is erased and the incoming one's
    /// `BeginPage` runs.
    FromPage,
}

/// Whether `pd` is the null device's page device dictionary.
fn is_null_page_device(ctx: &Context, pd: EntityId) -> bool {
    ctx.names.find(b".NullDevice").is_some_and(|key| {
        ctx.dicts
            .get(pd, &DictKey::Name(key))
            .is_some_and(|o| matches!(o.value, PsValue::Bool(true)))
    })
}

/// Before `grestore`, `grestoreall`, `restore` or `setgstate` reinstates a
/// graphics state whose page device is `incoming`: the device being
/// deactivated, if it is a page device, runs its `EndPage` with reason 2
/// while it is still current (PLRM 3e §6.2.6). Call this before changing
/// the graphics state — for `restore`, before the VM is restored, which may
/// reclaim the outgoing page device — and pass the result to
/// [`finish_reinstate`] after.
///
/// A device is the page device dictionary `setpagedevice` made, so the
/// same dictionary is the same device: reinstating the graphics state
/// ps2write captures after each `setpagedevice` switches nothing.
pub(crate) fn begin_reinstate(
    ctx: &mut Context,
    incoming: Option<EntityId>,
) -> Result<Reactivation, PsError> {
    let outgoing = ctx.gstate.page_device;
    let Some(incoming) = incoming else {
        return Ok(Reactivation::None);
    };
    if outgoing == Some(incoming) || is_null_page_device(ctx, incoming) {
        return Ok(Reactivation::None);
    }
    if outgoing.is_none_or(|pd| is_null_page_device(ctx, pd)) {
        return Ok(Reactivation::FromNull);
    }
    deactivate_page_device(ctx)?;
    Ok(Reactivation::FromPage)
}

/// After the graphics state is reinstated: set the device up for the
/// reinstated page device, which brings its parameters with it; and, after
/// a switch between page devices, erase the page and run the incoming
/// `BeginPage` with the count of `showpage`s so far.
pub(crate) fn finish_reinstate(ctx: &mut Context, how: Reactivation) -> Result<(), PsError> {
    if how == Reactivation::None {
        return Ok(());
    }
    ctx.discard_null_marks();
    configure_device(ctx);
    if how == Reactivation::FromPage {
        ctx.display_list.clear();
        erase_sent_page(ctx);
        if let Some(begin_obj) = get_pd_value(ctx, b"BeginPage").filter(runs) {
            ctx.e_stack.push(begin_obj)?;
            // A literal int on e_stack gets pushed to o_stack by the eval loop
            ctx.e_stack.push(PsObject::int(ctx.showpage_count))?;
        }
    }
    Ok(())
}

/// Deactivate the page device (PLRM 3e §6.2.6): call its `EndPage` with
/// reason code 2, and transmit the page if it returns `true` — an `EndPage`
/// that gathers several pages on one sheet flushes the last, partial sheet
/// this way. The standard procedures return `false`, discarding a page no
/// `showpage` ended.
///
/// Called by `setpagedevice` before it replaces the device, and at the end
/// of a job. The page is left in place either way; `setpagedevice` erases it,
/// and at the end of a job nothing follows. Returns whether the page was
/// transmitted.
pub fn deactivate_page_device(ctx: &mut Context) -> Result<bool, PsError> {
    if is_null_device(ctx) || !has_pd_key(ctx, b".IsPageDevice") {
        return Ok(false);
    }
    let Some(end_page) = end_page_proc(ctx) else {
        return Ok(false);
    };
    let depth = ctx.o_stack.len();
    ctx.o_stack.push(PsObject::int(ctx.showpage_count))?;
    ctx.o_stack.push(PsObject::int(2))?;
    ctx.exec_sync(end_page)?;
    let transmit = end_page_result(ctx, depth)?;
    if transmit {
        transmit_page(ctx, "end of page device")?;
    }
    Ok(transmit)
}

// ---------- Internal helpers ----------

/// Copy all entries from one dict to another.
fn copy_dict(ctx: &mut Context, src: EntityId, dst: EntityId) {
    let entries: Vec<(DictKey, PsObject)> = ctx
        .dicts
        .entry(src)
        .entries
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    for (key, value) in entries {
        ctx.dicts.put(dst, key, value);
    }
}

/// The device resource for a request that starts a new device: the
/// request's `OutputDevice`, else the device the null device replaced, else
/// `viewer`, found with `findresource`. `None` if there is no such resource.
fn load_output_device(ctx: &mut Context, req: EntityId) -> Option<EntityId> {
    let od_name = ctx.names.intern(b"OutputDevice");
    let prev_od_name = ctx.names.intern(b".PrevOutputDevice");
    let fallback = PsObject::name_lit(ctx.names.intern(b"viewer"));
    let name_obj = ctx
        .dicts
        .get(req, &DictKey::Name(od_name))
        .or_else(|| {
            ctx.gstate
                .page_device
                .and_then(|pd| ctx.dicts.get(pd, &DictKey::Name(prev_od_name)))
        })
        .unwrap_or(fallback);
    let fr_name = ctx.names.intern(b"findresource");
    let cat_name_id = ctx.names.intern(b"OutputDevice");
    let proc_elements = [
        name_obj,
        PsObject::name_lit(cat_name_id),
        PsObject::name_exec(fr_name),
    ];
    let proc_entity = crate::vm_ops::alloc_array_from(ctx, &proc_elements);
    let proc_obj = PsObject::procedure(proc_entity, proc_elements.len() as u32);
    // Whatever `findresource` leaves when it fails (its key and category)
    // is dropped: the program's stack is as it was.
    let depth = ctx.o_stack.len();
    let found = ctx.exec_sync(proc_obj).is_ok() && ctx.o_stack.len() > depth;
    let dev_entity = if found {
        ctx.o_stack.pop().ok().and_then(|obj| match obj.value {
            PsValue::Dict(e) => Some(e),
            _ => None,
        })
    } else {
        None
    };
    ctx.o_stack.truncate(depth);
    dev_entity
}

/// Allocate a page device dictionary, or a copy of one, in local VM.
///
/// Local, whatever `currentglobal` says, for two reasons. A page device made
/// inside a `save` is then reclaimed by its `restore`, which reinstates the
/// graphics state, and with it the page device, from before the `save`;
/// stet has no garbage collector, so one in global VM would stay for the
/// life of the process. And a local dict may hold the request's values
/// whichever VM they are in, where a global one could not hold local ones
/// (PLRM 3.7.2). `PageCount`, which must survive a `restore`, is kept in
/// [`Context::page_count`] rather than here.
fn alloc_page_device(ctx: &mut Context) -> EntityId {
    crate::vm_ops::alloc_dict_in(ctx, 50, b"pagedevice", false)
}

/// The page device parameters whose requests merge into the current value
/// instead of replacing it: `Policies`, whose changes "are cumulative"
/// (PLRM 6.2.7), and, as in Ghostscript, `InputAttributes` and
/// `OutputAttributes`. pdftops output sends `<< /PageSize 6 >>` as its
/// `Policies`, which replacing would leave with no `PolicyNotFound`.
const MERGED_PARAMS: [&[u8]; 3] = [b"Policies", b"InputAttributes", b"OutputAttributes"];

/// The parameters a device takes whether or not its dictionary has them, as
/// in Ghostscript: the media selection requests, which a device with one
/// medium of any size satisfies, and `SeparationColorNames` and
/// `OutputDevice`.
const ALWAYS_KNOWN_PARAMS: [&[u8]; 13] = [
    b"PageSize",
    b"MediaColor",
    b"MediaWeight",
    b"MediaType",
    b"InsertSheet",
    b"ManualFeed",
    b"LeadingEdge",
    b"MediaClass",
    b"MediaPosition",
    b"Orientation",
    b"OutputType",
    b"SeparationColorNames",
    b"OutputDevice",
];

/// The parameters a request for which is ignored silently, under any
/// policy, as Ghostscript's raster devices ignore one: `BitsPerPixel` and
/// `Colors` follow from the colour model, and `PageCount` counts the pages
/// the device has produced.
const IGNORED_PARAMS: [&[u8]; 3] = [b"BitsPerPixel", b"Colors", b"PageCount"];

/// The parameters that describe the device, and that a request cannot
/// change: what it renders in and what it is. A request for the value the
/// device has is met; any other is a request the device cannot satisfy,
/// which goes to its policy, as in Ghostscript, where png16m reports
/// `/ProcessColorModel /DeviceGray` to `PolicyReport` under policy 1 and
/// refuses it under policy 0. Taking the requested value would misdescribe
/// the device: a job that asks for `/ProcessColorModel /DeviceGray` would
/// read back that it is on a gray device (`statusdict /processcolors`) and
/// paint its images in gray.
const FIXED_PARAMS: [&[u8]; 9] = [
    b"ColorModel",
    b"ProcessColorModel",
    b"Separations",
    b"RedValues",
    b"GreenValues",
    b"BlueValues",
    b"OutputDeviceName",
    b"MediaSize",
    b".IsPageDevice",
];

/// The dictionary `dict` holds under `key`: `Ok(None)` if it has none, and
/// `typecheck` if it holds something else.
fn dict_entry(ctx: &Context, dict: EntityId, key: &[u8]) -> Result<Option<EntityId>, PsError> {
    let Some(name) = ctx.names.find(key) else {
        return Ok(None);
    };
    match ctx.dicts.get(dict, &DictKey::Name(name)) {
        None => Ok(None),
        Some(obj) => match obj.value {
            PsValue::Dict(e) => Ok(Some(e)),
            _ => Err(PsError::TypeCheck),
        },
    }
}

/// The value `dict` holds under the name `key`, if any.
fn dict_entry_named(ctx: &Context, dict: EntityId, key: &[u8]) -> Option<PsObject> {
    ctx.dicts.get(dict, &DictKey::Name(ctx.names.find(key)?))
}

/// The `Policies` in force for a request: its own, merged over those of the
/// dictionary it merges into.
#[derive(Clone, Copy)]
struct Policies {
    requested: Option<EntityId>,
    current: Option<EntityId>,
}

impl Policies {
    /// The policy for `key`: the request's entry, else the current one.
    fn get(&self, ctx: &Context, key: &DictKey) -> Option<PsObject> {
        self.requested
            .and_then(|p| ctx.dicts.get(p, key))
            .or_else(|| self.current.and_then(|p| ctx.dicts.get(p, key)))
    }

    /// The policy named `key`.
    fn get_named(&self, ctx: &Context, key: &[u8]) -> Option<PsObject> {
        self.get(ctx, &DictKey::Name(ctx.names.find(key)?))
    }

    /// The policy for a request for `key` the device cannot satisfy: its own
    /// entry, else `PolicyNotFound`, else 1, to ignore it.
    fn for_unmet(&self, ctx: &Context, key: &DictKey) -> PsObject {
        self.get(ctx, key)
            .or_else(|| self.get_named(ctx, b"PolicyNotFound"))
            .unwrap_or_else(|| PsObject::int(1))
    }
}

/// What [`check_request`] decided about a request it accepts.
struct Verdict {
    /// The dictionary the request merges into.
    base: EntityId,
    /// The requests the device cannot satisfy and ignores, each with its
    /// policy, for the `PolicyReport`.
    unmet: Vec<(DictKey, PsObject)>,
    /// The requests ignored silently: the page device keeps its value.
    kept: Vec<DictKey>,
}

/// What [`check_request`] makes of one request.
enum Judgement {
    /// The page device takes the requested value.
    Take,
    /// The device cannot satisfy the request: its policy decides.
    Unmet,
    /// The page device keeps its own value, and nothing is reported.
    Keep,
}

/// The name a request key spells, if it is a name.
fn key_name<'a>(ctx: &'a Context, key: &DictKey) -> Option<&'a [u8]> {
    match key {
        DictKey::Name(id) => Some(ctx.names.get_bytes(*id)),
        _ => None,
    }
}

/// The elements of `obj`, if it is an array, packed or not.
fn array_elements<'a>(ctx: &'a Context, obj: &PsObject) -> Option<&'a [PsObject]> {
    match obj.value {
        PsValue::Array { entity, start, len } | PsValue::PackedArray { entity, start, len } => {
            Some(ctx.arrays.get(entity, start, len))
        }
        _ => None,
    }
}

/// Whether `obj` is an array of `n` numbers, each one `ok`.
fn is_numbers(ctx: &Context, obj: &PsObject, n: usize, ok: impl Fn(f64) -> bool) -> bool {
    array_elements(ctx, obj)
        .is_some_and(|elems| elems.len() == n && elems.iter().all(|e| e.as_f64().is_some_and(&ok)))
}

/// Whether `obj` is a page size a device can take: two positive, finite
/// numbers.
fn is_page_size(ctx: &Context, obj: &PsObject) -> bool {
    is_numbers(ctx, obj, 2, |v| v > 0.0 && v.is_finite())
}

/// The errors a request raises whatever the policies, as Ghostscript raises
/// them: a value of the wrong type is `typecheck`, one out of range is
/// `rangecheck`.
fn check_value(ctx: &Context, name: &[u8], value: &PsObject) -> Result<(), PsError> {
    match name {
        // Not an array: `typecheck`. One of another length is ignored, as
        // in Ghostscript (`Keep` in `judge`).
        b"PageSize" if array_elements(ctx, value).is_none() => Err(PsError::TypeCheck),
        b"Orientation" => match value.value {
            PsValue::Null | PsValue::Int(0..=3) => Ok(()),
            PsValue::Int(_) => Err(PsError::RangeCheck),
            _ => Err(PsError::TypeCheck),
        },
        // Two numbers, the offset in device x and y; Ghostscript reads the
        // first two of a longer array.
        b"PageOffset" => {
            let elems = array_elements(ctx, value).ok_or(PsError::TypeCheck)?;
            if elems.len() < 2 {
                Err(PsError::RangeCheck)
            } else if elems[..2].iter().all(|e| e.as_f64().is_some()) {
                Ok(())
            } else {
                Err(PsError::TypeCheck)
            }
        }
        b"MediaPosition" => match value.value {
            PsValue::Null | PsValue::Int(0..) => Ok(()),
            PsValue::Int(_) | PsValue::Real(_) => Err(PsError::RangeCheck),
            _ => Err(PsError::TypeCheck),
        },
        // An integer out of range is a request the device cannot satisfy
        // (`judge`); Ghostscript raises `undefined` for any other type.
        b"LeadingEdge" => match value.value {
            PsValue::Null | PsValue::Int(_) => Ok(()),
            _ => Err(PsError::TypeCheck),
        },
        b"Install" => match value.value {
            PsValue::Array { .. } | PsValue::PackedArray { .. } | PsValue::Name(_)
                if value.flags.is_executable() =>
            {
                Ok(())
            }
            PsValue::Operator(_) => Ok(()),
            _ => Err(PsError::TypeCheck),
        },
        _ => Ok(()),
    }
}

/// Judge the request for `key`, of `value`, against `base`, the dictionary
/// it merges into. A request for a parameter `base` does not have, other
/// than those every device takes, is unmet; so is a value the device cannot
/// take for one it has, as Ghostscript's png16m judges them.
fn judge(ctx: &Context, base: EntityId, key: &DictKey, value: &PsObject) -> Judgement {
    let current = ctx.dicts.get(base, key);
    let Some(name) = key_name(ctx, key) else {
        return if current.is_some() {
            Judgement::Take
        } else {
            Judgement::Unmet
        };
    };
    if MERGED_PARAMS.contains(&name) {
        return Judgement::Take;
    }
    if current.is_none() && !ALWAYS_KNOWN_PARAMS.contains(&name) {
        return Judgement::Unmet;
    }
    if IGNORED_PARAMS.contains(&name) {
        return Judgement::Keep;
    }
    if FIXED_PARAMS.contains(&name) {
        let same = current.is_some_and(|c| crate::relational_ops::objects_equal(ctx, &c, value));
        return if same {
            Judgement::Take
        } else {
            Judgement::Unmet
        };
    }
    let ok = match name {
        // A size that is not a pair is ignored, as in Ghostscript. One that
        // is not two positive numbers is unmet. One over the limit is taken
        // and clamped when the page is set up ([`clamp_page_size`]), as if
        // the device had the nearest medium; Ghostscript's png16m, with
        // media up to 524287 points, refuses it under policy 0.
        b"PageSize" => {
            return if !array_elements(ctx, value).is_some_and(|e| e.len() == 2) {
                Judgement::Keep
            } else if is_page_size(ctx, value) {
                Judgement::Take
            } else {
                Judgement::Unmet
            };
        }
        b"NumCopies" => matches!(value.value, PsValue::Null | PsValue::Int(0..)),
        b"Margins" => is_numbers(ctx, value, 2, |_| true),
        b"HWResolution" => is_numbers(ctx, value, 2, |v| v > 0.0 && v.is_finite()),
        b"UseCIEColor" => matches!(value.value, PsValue::Bool(_)),
        b"LeadingEdge" => matches!(value.value, PsValue::Null | PsValue::Int(0..=3)),
        b"SeparationColorNames" => array_elements(ctx, value).is_some_and(|elems| {
            elems
                .iter()
                .all(|e| matches!(e.value, PsValue::Name(_) | PsValue::String { .. }))
        }),
        _ => true,
    };
    if ok {
        Judgement::Take
    } else {
        Judgement::Unmet
    }
}

/// Check a `setpagedevice` request against `base`, the dictionary it merges
/// into, before anything changes. `base` is `None` when there is no device
/// resource to start from: for a request that names an `OutputDevice`, that
/// is `undefined`, as in Ghostscript; one that names none, where there are no
/// resources at all, as for a bare [`Context`], is taken as it is.
///
/// Each merged parameter must be a dictionary (`typecheck`). Of the policies
/// in force after the merge, `PolicyNotFound` must be an integer
/// (`typecheck`) from 0 to 7 (`rangecheck`), and `PageSize` an integer
/// (`typecheck`): Ghostscript checks both on every `setpagedevice`, and
/// accepts any integer for `PageSize`. Then each value of the wrong type or
/// out of range raises its error ([`check_value`]).
///
/// A request the device cannot satisfy ([`judge`]) goes to its policy, its
/// own entry in `Policies`, else `PolicyNotFound`: for a parameter the device
/// does not have, "even if the requested value is false" (PLRM 6.2.7), and
/// for a value it cannot take. 1 ignores it, and the page device keeps its
/// value, or has no entry; 7, for `PageSize` only, imposes it, and the size
/// is a `rangecheck`, or a `typecheck` if it is not numbers; anything else is
/// a `configurationerror`, with the key and value in `$error /errorinfo`, as
/// in Ghostscript, which has no operator to interact with.
fn check_request(
    ctx: &mut Context,
    req: EntityId,
    base: Option<EntityId>,
) -> Result<Verdict, PsError> {
    for key in MERGED_PARAMS {
        dict_entry(ctx, req, key)?;
    }
    let policies = Policies {
        requested: dict_entry(ctx, req, b"Policies")?,
        // The base's own Policies, which only setpagedevice changes, through
        // this check, and the device resources give as a dictionary.
        current: base.and_then(|b| dict_entry(ctx, b, b"Policies").ok().flatten()),
    };
    if let Some(policy) = policies.get_named(ctx, b"PolicyNotFound") {
        match policy.value {
            PsValue::Int(0..=7) => {}
            PsValue::Int(_) => return Err(PsError::RangeCheck),
            _ => return Err(PsError::TypeCheck),
        }
    }
    if let Some(policy) = policies.get_named(ctx, b"PageSize")
        && !matches!(policy.value, PsValue::Int(_))
    {
        return Err(PsError::TypeCheck);
    }
    let entries: Vec<(DictKey, PsObject)> = ctx
        .dicts
        .entry(req)
        .entries
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    for (key, value) in &entries {
        if let Some(name) = key_name(ctx, key) {
            check_value(ctx, name, value)?;
        }
    }
    let Some(base) = base else {
        if dict_entry_named(ctx, req, b"OutputDevice").is_some() {
            return Err(PsError::Undefined);
        }
        return Ok(Verdict {
            base: req,
            unmet: Vec::new(),
            kept: Vec::new(),
        });
    };
    let mut verdict = Verdict {
        base,
        unmet: Vec::new(),
        kept: Vec::new(),
    };
    for (key, value) in entries {
        match judge(ctx, base, &key, &value) {
            Judgement::Take => {}
            Judgement::Keep => verdict.kept.push(key),
            Judgement::Unmet => {
                let policy = policies.for_unmet(ctx, &key);
                match policy.value {
                    PsValue::Int(1) => verdict.unmet.push((key, policy)),
                    // Imposed, as Ghostscript does: the size reaches the
                    // device, which refuses it.
                    PsValue::Int(7) if key_name(ctx, &key) == Some(b"PageSize") => {
                        return Err(if is_numbers(ctx, &value, 2, |_| true) {
                            PsError::RangeCheck
                        } else {
                            PsError::TypeCheck
                        });
                    }
                    _ => {
                        set_errorinfo(ctx, &key, value);
                        return Err(PsError::ConfigurationError);
                    }
                }
            }
        }
    }
    Ok(verdict)
}

/// Put `[key value]` in `$error /errorinfo`, for a `configurationerror`
/// (PLRM 3.11). It stays until `handleerror` clears it.
fn set_errorinfo(ctx: &mut Context, key: &DictKey, value: PsObject) {
    let key_obj = crate::dict_ops::dict_key_to_object(ctx, key);
    let global = ctx.dollar_error.is_global();
    let info = crate::vm_ops::alloc_array_from_in(ctx, &[key_obj, value], global);
    let name = ctx.names.intern(b"errorinfo");
    ctx.dict_put_cow(
        ctx.dollar_error,
        DictKey::Name(name),
        PsObject::array(info, 2),
    );
}

/// Schedule the page device's `PolicyReport` with a dictionary of the
/// `unmet` requests and their policies (PLRM 6.2.7), to run after
/// `BeginPage`. Nothing is called when every request was met.
fn push_policy_report(ctx: &mut Context, unmet: &[(DictKey, PsObject)]) -> Result<(), PsError> {
    if unmet.is_empty() {
        return Ok(());
    }
    let Some(report_proc) = get_pd_value(ctx, b"Policies").and_then(|p| match p.value {
        PsValue::Dict(policies) => {
            let key = DictKey::Name(ctx.names.find(b"PolicyReport")?);
            ctx.dicts.get(policies, &key)
        }
        _ => None,
    }) else {
        return Ok(());
    };
    // Local, as Ghostscript makes it, and as the page device is.
    let report = crate::vm_ops::alloc_dict_in(ctx, unmet.len(), b"policyreport", false);
    for (key, policy) in unmet {
        ctx.dicts.put(report, key.clone(), *policy);
    }
    ctx.e_stack.push(report_proc)?;
    // A literal dict on e_stack gets pushed to o_stack by the eval loop.
    ctx.e_stack.push(PsObject::dict(report))?;
    Ok(())
}

/// The value the page device takes for a merged parameter: a new dictionary
/// with the entries of `pd`'s, then the request's over them. A new one, not
/// `pd`'s changed, since `pd` is a copy that shares it with the page device
/// it was copied from, and with the device resource.
fn merged_param(ctx: &mut Context, pd: EntityId, requested: EntityId, key: &[u8]) -> PsObject {
    let current = dict_entry(ctx, pd, key).ok().flatten();
    let len = current.map_or(0, |c| ctx.dicts.entry(c).entries.len())
        + ctx.dicts.entry(requested).entries.len();
    let merged = crate::vm_ops::alloc_dict_in(ctx, len.max(1), b"pagedevice", false);
    if let Some(current) = current {
        copy_dict(ctx, current, merged);
    }
    copy_dict(ctx, requested, merged);
    // Local whatever `currentglobal` says, as the page device is
    // (`alloc_page_device`), so the object says so too.
    PsObject::dict(merged)
}

/// Merge the request's entries into `pd`, a copy of the dictionary it
/// merges into, leaving out those [`check_request`] ignored, reported or not.
///
/// The [`MERGED_PARAMS`] merge into `pd`'s own. `HWResolution` keeps its
/// value too unless `allow_ps_resolution` is set (WASM mode): the
/// resolution is the caller's, not the program's.
fn merge_request_dict(ctx: &mut Context, req: EntityId, pd: EntityId, verdict: &Verdict) {
    let hw_res_name = if !ctx.allow_ps_resolution {
        ctx.names.find(b"HWResolution")
    } else {
        None
    };
    let merged_names: Vec<_> = MERGED_PARAMS
        .iter()
        .filter_map(|key| ctx.names.find(key).map(|id| (id, *key)))
        .collect();
    let entries: Vec<(DictKey, PsObject)> = ctx
        .dicts
        .entry(req)
        .entries
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    for (key, mut value) in entries {
        if verdict.unmet.iter().any(|(k, _)| *k == key) || verdict.kept.contains(&key) {
            continue;
        }
        if let DictKey::Name(id) = &key
            && hw_res_name == Some(*id)
        {
            continue;
        }
        if let DictKey::Name(id) = &key
            && let Some(&(_, name)) = merged_names.iter().find(|(m, _)| m == id)
            && let PsValue::Dict(requested) = value.value
        {
            value = merged_param(ctx, pd, requested, name);
        }
        ctx.cow_check_dict(pd);
        ctx.dicts.put(pd, key, value);
    }
}

/// Whether `setpagedevice` and `showpage` run an `Install` or `BeginPage`
/// of `obj`: anything executable, a procedure (packed or not), an operator
/// or a name, as in Ghostscript, which ignores a literal `BeginPage`. An
/// empty procedure, which would do nothing, is not run.
fn runs(obj: &PsObject) -> bool {
    obj.flags.is_executable()
        && !matches!(
            obj.value,
            PsValue::Array { len: 0, .. } | PsValue::PackedArray { len: 0, .. }
        )
}

/// Resolve where the page about to be written should go, and count it.
///
/// Shared by `showpage` and `copypage`, which differ in everything except
/// this. On success the page is recorded as emitted, so the next call sees a
/// higher index; on failure the job is aborted.
fn resolve_page_output(ctx: &mut Context, page_number: i32) -> Result<String, PsError> {
    let emitted_index = ctx.pages_emitted + 1;
    // A device that accumulates every page into one file (PDF) is served by a
    // single name however many pages arrive; only a page-per-file device can
    // collide with itself, so the others always look like the first page.
    let effective_index = if ctx.device.as_ref().is_none_or(|d| d.writes_file_per_page()) {
        emitted_index
    } else {
        1
    };
    match generate_output_path(
        ctx.output_template.as_ref(),
        ctx.output_path.as_deref(),
        page_number,
        effective_index,
    ) {
        Ok(path) => {
            ctx.pages_emitted = emitted_index;
            Ok(path)
        }
        Err(e) => {
            // A no-token `--output` on a job that turned out to be
            // multi-page. Page 1 is already on disk and stays there; abort
            // rather than overwrite it.
            //
            // This is a mistake in the command line, not in the PostScript
            // program, so it leaves through `exit_code` + `Quit` rather than
            // raising `ioerror` — the program did nothing wrong, and an
            // operand-stack dump would only bury the message that says how to
            // fix the invocation.
            eprintln!("Error: {}", e);
            ctx.exit_code = Some(1);
            Err(PsError::Quit)
        }
    }
}

/// Generate the output file path for a page about to be written.
///
/// With an explicit `-o` / `--output` template the template decides: a `%d`
/// conversion expands to `page_number`, and a template without one names a
/// single file, which is an error once `emitted_index` passes 1.
///
/// Without a template this keeps the historical PostScript convention —
/// `{basename}-{pagenum:04d}.png`, applied even to a single-page job — because
/// the visual suites and every existing script depend on those names.
fn generate_output_path(
    template: Option<&OutputTemplate>,
    base_path: Option<&str>,
    page_number: i32,
    emitted_index: u32,
) -> Result<String, ExpandError> {
    if let Some(template) = template {
        return template.expand(page_number, emitted_index);
    }
    Ok(match base_path {
        Some(path) => {
            // Strip extension, add page number
            let base = if let Some(pos) = path.rfind('.') {
                &path[..pos]
            } else {
                path
            };
            format!("{}-{:04}.png", base, page_number)
        }
        None => format!("output-{:04}.png", page_number),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stet_core::context::Context;

    fn setup() -> Context {
        let mut ctx = Context::new();
        crate::build_system_dict(&mut ctx);
        ctx
    }

    #[test]
    fn test_generate_output_path() {
        assert_eq!(
            generate_output_path(None, Some("test.png"), 1, 1).unwrap(),
            "test-0001.png"
        );
        assert_eq!(
            generate_output_path(None, Some("/tmp/foo.ps.png"), 3, 3).unwrap(),
            "/tmp/foo.ps-0003.png"
        );
        assert_eq!(
            generate_output_path(None, None, 1, 1).unwrap(),
            "output-0001.png"
        );
    }

    #[test]
    fn test_generate_output_path_with_template() {
        // An explicit template overrides the derived name entirely, and a
        // token expands even for a single-page job.
        let tok = OutputTemplate::parse("p-%03d.png").unwrap();
        assert_eq!(
            generate_output_path(Some(&tok), Some("ignored.png"), 1, 1).unwrap(),
            "p-001.png"
        );

        // No token: the first emitted page takes the literal path...
        let plain = OutputTemplate::parse("out.png").unwrap();
        assert_eq!(
            generate_output_path(Some(&plain), Some("ignored.png"), 1, 1).unwrap(),
            "out.png"
        );
        // ...and a second one is refused instead of overwriting it.
        assert!(generate_output_path(Some(&plain), None, 2, 2).is_err());
    }

    #[test]
    fn test_generate_output_path_template_ignores_filtered_pages() {
        // `--pages 5` renders one file; the logical number is 5 but it is the
        // first emitted page, so a no-token template is still valid.
        let plain = OutputTemplate::parse("out.png").unwrap();
        assert_eq!(
            generate_output_path(Some(&plain), None, 5, 1).unwrap(),
            "out.png"
        );
    }

    #[test]
    fn test_nulldevice_sets_identity_ctm() {
        let mut ctx = setup();
        ctx.gstate.ctm = Matrix::new(2.0, 0.0, 0.0, -2.0, 0.0, 100.0);
        op_nulldevice(&mut ctx).unwrap();
        assert!((ctx.gstate.ctm.a - 1.0).abs() < 1e-10);
        assert!((ctx.gstate.ctm.d - 1.0).abs() < 1e-10);
        assert!(is_null_device(&ctx));
    }

    #[test]
    fn test_nulldevice_degenerate_clip() {
        let mut ctx = setup();
        op_nulldevice(&mut ctx).unwrap();
        assert!(ctx.gstate.clip_path.is_some());
        let clip = ctx.gstate.clip_path.as_ref().unwrap();
        assert_eq!(clip.segments.len(), 1);
        assert!(matches!(clip.segments[0], PathSegment::MoveTo(0.0, 0.0)));
    }

    #[test]
    fn test_currentpagedevice_no_device() {
        let mut ctx = setup();
        op_currentpagedevice(&mut ctx).unwrap();
        assert_eq!(ctx.o_stack.len(), 1);
        let obj = ctx.o_stack.pop().unwrap();
        assert!(matches!(obj.value, PsValue::Dict(_)));
    }

    #[test]
    fn test_currentpagedevice_with_device() {
        let mut ctx = setup();
        // Set up a page device dict
        let pd = crate::vm_ops::alloc_dict(&mut ctx, 10, b"pd");
        let name_id = ctx.names.intern(b"PageSize");
        let items = [PsObject::real(612.0), PsObject::real(792.0)];
        let arr = ctx.arrays.allocate_from_at_level_zero(&items);
        ctx.dicts
            .put(pd, DictKey::Name(name_id), PsObject::array(arr, 2));
        ctx.gstate.page_device = Some(pd);

        op_currentpagedevice(&mut ctx).unwrap();
        let obj = ctx.o_stack.pop().unwrap();
        match obj.value {
            PsValue::Dict(e) => {
                // Should be a copy (different entity) and read-only
                assert_ne!(e, pd);
                assert!(obj.flags.access() == ObjFlags::ACCESS_READ_ONLY);
            }
            _ => panic!("expected dict"),
        }
    }

    #[test]
    fn test_is_null_device() {
        let mut ctx = setup();
        assert!(!is_null_device(&ctx));
        op_nulldevice(&mut ctx).unwrap();
        assert!(is_null_device(&ctx));
    }

    #[test]
    fn test_setpagedevice_typecheck() {
        let mut ctx = setup();
        ctx.o_stack.push(PsObject::int(42)).unwrap();
        assert_eq!(op_setpagedevice(&mut ctx), Err(PsError::TypeCheck));
    }
}
