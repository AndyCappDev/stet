// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Resource operators: findresource, defineresource, undefineresource,
//! resourcestatus, resourceforall, and helper operators.

use stet_core::context::Context;
use stet_core::dict::DictKey;
use stet_core::error::PsError;
use stet_core::object::{EntityId, NameId, PsObject, PsValue};

/// The implementation dictionary of `category`, or `undefined` if there is no
/// such category.
///
/// Every resource operator reports an unknown category this way, after trying
/// `category /Category findresource` (PLRM 3e §3.9.2); `undefinedresource` is
/// for a known category without the instance asked for. stet keeps no
/// category definitions in resource files, so that lookup is the registry.
fn category_impl(ctx: &Context, cat_name: NameId) -> Result<EntityId, PsError> {
    match ctx
        .dicts
        .get(ctx.category_registry, &DictKey::Name(cat_name))
    {
        Some(PsObject {
            value: PsValue::Dict(e),
            ..
        }) => Ok(e),
        _ => Err(PsError::Undefined),
    }
}

/// `findresource`: key category → instance
///
/// Look up a resource. For category `/Category`, look directly in the category
/// registry. For other categories, dispatch to the category's FindResource
/// procedure.
pub fn op_findresource(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let cat_obj = ctx.o_stack.peek(0)?;
    let key_obj = ctx.o_stack.peek(1)?;

    let cat_name = match cat_obj.value {
        PsValue::Name(id) => id,
        _ => return Err(PsError::TypeCheck),
    };

    let category_name_id = ctx.name_cache.n_category;

    // Special case: /Category findresource → look up directly in category_registry
    if cat_name == category_name_id {
        let key = ctx.make_dict_key(&key_obj)?;
        // On failure the operands stay, as for any operator (PLRM 3.11.1): prologs probe with
        // `{/Name /Category findresource} stopped {pop pop ...}`.
        let val = ctx
            .dicts
            .get(ctx.category_registry, &key)
            .ok_or(PsError::UndefinedResource)?;
        ctx.o_stack.pop()?; // category
        ctx.o_stack.pop()?; // key
        ctx.o_stack.push(val)?;
        Ok(())
    } else {
        let impl_entity = category_impl(ctx, cat_name)?;

        // Look up FindResource in the impl dict
        let find_key = DictKey::Name(ctx.name_cache.n_find_resource);
        let find_proc = ctx.dicts.get(impl_entity, &find_key);

        match find_proc {
            Some(proc) if proc.is_array_type() && proc.flags.is_executable() => {
                // PS procedure: pop category, push impl dict on d_stack, dispatch.
                // Push DictEnd first so it executes after the procedure finishes,
                // cleaning up the impl dict from the d_stack.
                ctx.o_stack.pop()?;
                ctx.d_stack.push(impl_entity);
                ctx.invalidate_name_cache();
                ctx.e_stack.push(PsObject::dict_end(impl_entity))?;
                ctx.e_stack.push(proc)?;
                Ok(())
            }
            _ => {
                // Operator or no procedure: direct lookup (avoids infinite recursion)
                findresource_direct(ctx, cat_name)
            }
        }
    }
}

/// Direct resource lookup (no PS dispatch) — searches local then global resource dicts.
fn findresource_direct(ctx: &mut Context, cat_name: NameId) -> Result<(), PsError> {
    let key_obj = ctx.o_stack.peek(1)?;
    let key = ctx.make_dict_key(&key_obj)?;
    let cat_key = DictKey::Name(cat_name);

    // Search local resources
    if !ctx.vm_alloc_mode
        && let Some(local_cat_dict_obj) = ctx.dicts.get(ctx.local_resources, &cat_key)
        && let PsValue::Dict(local_cat) = local_cat_dict_obj.value
        && let Some(val) = ctx.dicts.get(local_cat, &key)
    {
        ctx.o_stack.pop()?; // category
        ctx.o_stack.pop()?; // key
        ctx.o_stack.push(val)?;
        return Ok(());
    }

    // Search global resources
    if let Some(global_cat_dict_obj) = ctx.dicts.get(ctx.global_resources, &cat_key)
        && let PsValue::Dict(global_cat) = global_cat_dict_obj.value
        && let Some(val) = ctx.dicts.get(global_cat, &key)
    {
        ctx.o_stack.pop()?; // category
        ctx.o_stack.pop()?; // key
        ctx.o_stack.push(val)?;
        return Ok(());
    }

    // Not found: key and category stay on the stack, as for any operator that fails.
    Err(PsError::UndefinedResource)
}

/// `defineresource`: key instance category → instance
///
/// Register a resource instance. For category `/Category`, register in the
/// category registry. For other categories, dispatch to the category's
/// DefineResource procedure.
pub fn op_defineresource(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 3 {
        return Err(PsError::StackUnderflow);
    }
    let cat_obj = ctx.o_stack.peek(0)?;
    let _instance_obj = ctx.o_stack.peek(1)?;
    let key_obj = ctx.o_stack.peek(2)?;

    let cat_name = match cat_obj.value {
        PsValue::Name(id) => id,
        _ => return Err(PsError::TypeCheck),
    };
    let category_name_id = ctx.name_cache.n_category;
    // Before the key below is replaced on the stack, so a failure leaves the
    // operands as they were.
    let impl_entity = if cat_name == category_name_id {
        None
    } else {
        Some(category_impl(ctx, cat_name)?)
    };

    // Handle dict-as-key (common in dvips Type 3 bitmap fonts: "fontdict dup definefont").
    // Extract /FontName or /FID from the dict, or generate a unique name.
    // Replace the key on the operand stack so PS category procedures see a name.
    if let PsValue::Dict(dict_entity) = key_obj.value {
        let font_name_key = DictKey::Name(ctx.name_cache.n_font_name);
        let fid_key = DictKey::Name(ctx.name_cache.n_fid);
        let replacement = if let Some(name_obj) = ctx.dicts.get(dict_entity, &font_name_key) {
            name_obj
        } else if let Some(fid_obj) = ctx.dicts.get(dict_entity, &fid_key) {
            fid_obj
        } else {
            // Generate a unique name from the entity id
            let unique = format!("Font_{}", dict_entity.0);
            let name_id = ctx.names.intern(unique.as_bytes());
            let name_obj = PsObject::name_lit(name_id);
            // Store in the font dict for future reference
            ctx.dicts.put(dict_entity, font_name_key, name_obj);
            name_obj
        };
        // Replace key on operand stack (position 2 from top)
        *ctx.o_stack.peek_mut(2)? = replacement;
    }

    // Re-read key after possible replacement
    let key_obj = ctx.o_stack.peek(2)?;

    // Special case: /Category defineresource → register in category_registry
    let Some(impl_entity) = impl_entity else {
        let instance = ctx.o_stack.peek(1)?;
        let key = ctx.make_dict_key(&key_obj)?;
        ctx.o_stack.pop()?; // category
        ctx.o_stack.pop()?; // instance
        ctx.o_stack.pop()?; // key
        // Update the /Category key in the impl dict to match the registered name.
        // PS code often copies Generic's impl dict (which has /Category /Generic)
        // without updating /Category. FindResource uses Category to look up the
        // right resource dict, so it must match the actual category name.
        if let PsValue::Dict(impl_entity) = instance.value {
            let cat_key_name = ctx.names.intern(b"Category");
            ctx.dicts
                .put(impl_entity, DictKey::Name(cat_key_name), key_obj);
        }
        ctx.dicts.put(ctx.category_registry, key, instance);
        ctx.o_stack.push(instance)?;
        return Ok(());
    };

    // A CIDFont gets the entries defineresource inserts (PLRM 3e Table 5.12
    // and §5.11.1), whatever the category's DefineResource does with it.
    if ctx.names.find(b"CIDFont") == Some(cat_name)
        && let PsValue::Dict(cidfont) = ctx.o_stack.peek(1)?.value
    {
        crate::cid_ops::complete_cidfont(ctx, cidfont);
    }
    // `definefont`, which is `/Font defineresource`, inserts a CIDFont's
    // FontType too (PLRM 3e Table 5.12).
    if ctx.names.find(b"Font") == Some(cat_name)
        && let PsValue::Dict(font) = ctx.o_stack.peek(1)?.value
    {
        crate::cid_ops::insert_cidfont_type(ctx, font);
        crate::char_mapping::complete_type0(ctx, font)?;
    }

    // Look up DefineResource in impl dict
    let def_key = DictKey::Name(ctx.name_cache.n_define_resource);
    let def_proc = ctx.dicts.get(impl_entity, &def_key);

    match def_proc {
        Some(proc) if proc.is_array_type() && proc.flags.is_executable() => {
            // PS procedure: pop category, push impl dict on d_stack, dispatch
            ctx.o_stack.pop()?;
            ctx.d_stack.push(impl_entity);
            ctx.invalidate_name_cache();
            ctx.e_stack.push(PsObject::dict_end(impl_entity))?;
            ctx.e_stack.push(proc)?;
            Ok(())
        }
        _ => {
            // Operator or no procedure: direct registration (avoids infinite recursion)
            defineresource_direct(ctx, cat_name)
        }
    }
}

/// Direct resource registration (no PS dispatch).
fn defineresource_direct(ctx: &mut Context, cat_name: NameId) -> Result<(), PsError> {
    let instance = ctx.o_stack.peek(1)?;
    let key_obj = ctx.o_stack.peek(2)?;
    let key = ctx.make_dict_key(&key_obj)?;
    let cat_key = DictKey::Name(cat_name);

    ctx.o_stack.pop()?; // category
    ctx.o_stack.pop()?; // instance (will be re-pushed)
    ctx.o_stack.pop()?; // key

    // Determine which resource dict to use based on VM mode
    let res_dict = if ctx.vm_alloc_mode {
        ctx.global_resources
    } else {
        ctx.local_resources
    };

    // LocalResources and GlobalResources are built during bootstrap, so this
    // is a write to a dictionary older than the current save. Copy-on-write it
    // first or `restore` will not revert the entry — and once restore reclaims
    // local VM, that surviving entry points at released storage.
    ctx.cow_check_dict(res_dict);

    // Ensure category dict exists in the resource dict
    let existing_cat = match ctx.dicts.get(res_dict, &cat_key) {
        Some(obj) => match obj.value {
            PsValue::Dict(e) => Some(e),
            _ => None,
        },
        None => None,
    };
    let cat_dict = match existing_cat {
        Some(e) => e,
        None => {
            // Allocate via alloc_dict so the category dict records the save
            // level and VM mode actually in effect. Bare `dicts.allocate`
            // hardcodes save level 0 / local, which mis-stamps its lifetime:
            // it reports as older than every save while still being reclaimed
            // by one, which is precisely the combination that hides the bug.
            let d = crate::vm_ops::alloc_dict(ctx, 20, b"resource_cat");
            ctx.dicts.put(res_dict, cat_key, PsObject::dict(d));
            d
        }
    };

    // The category dict may itself predate this save, for the same reason.
    ctx.cow_check_dict(cat_dict);
    ctx.dicts.put(cat_dict, key, instance);
    ctx.o_stack.push(instance)?;
    Ok(())
}

/// `undefineresource`: key category → —
pub fn op_undefineresource(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let cat_obj = ctx.o_stack.peek(0)?;
    let key_obj = ctx.o_stack.peek(1)?;

    let cat_name = match cat_obj.value {
        PsValue::Name(id) => id,
        _ => return Err(PsError::TypeCheck),
    };

    // `/Name /Category undefineresource` removes a category.
    if cat_name == ctx.name_cache.n_category {
        let key = ctx.make_dict_key(&key_obj)?;
        ctx.o_stack.pop()?;
        ctx.o_stack.pop()?;
        ctx.dicts.remove(ctx.category_registry, &key);
        return Ok(());
    }
    let impl_entity = category_impl(ctx, cat_name)?;

    // Look up UndefineResource in impl dict
    let undef_key = DictKey::Name(ctx.name_cache.n_undef_resource);
    let undef_proc = ctx.dicts.get(impl_entity, &undef_key);

    match undef_proc {
        Some(proc) if proc.is_array_type() && proc.flags.is_executable() => {
            ctx.o_stack.pop()?; // category
            ctx.d_stack.push(impl_entity);
            ctx.invalidate_name_cache();
            ctx.e_stack.push(PsObject::dict_end(impl_entity))?;
            ctx.e_stack.push(proc)?;
            Ok(())
        }
        _ => {
            // Direct: remove from resource dicts
            let key = ctx.make_dict_key(&key_obj)?;
            ctx.o_stack.pop()?;
            ctx.o_stack.pop()?;

            // Remove from local
            if let Some(local_cat_obj) =
                ctx.dicts.get(ctx.local_resources, &DictKey::Name(cat_name))
                && let PsValue::Dict(local_cat) = local_cat_obj.value
            {
                ctx.dicts.remove(local_cat, &key);
            }
            // Remove from global
            if let Some(global_cat_obj) = ctx
                .dicts
                .get(ctx.global_resources, &DictKey::Name(cat_name))
                && let PsValue::Dict(global_cat) = global_cat_obj.value
            {
                ctx.dicts.remove(global_cat, &key);
            }
            Ok(())
        }
    }
}

/// `resourcestatus`: key category → status size true | false
pub fn op_resourcestatus(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 2 {
        return Err(PsError::StackUnderflow);
    }
    let cat_obj = ctx.o_stack.peek(0)?;
    let key_obj = ctx.o_stack.peek(1)?;

    let cat_name = match cat_obj.value {
        PsValue::Name(id) => id,
        _ => return Err(PsError::TypeCheck),
    };

    // The categories themselves: built in, size unknown, as Ghostscript
    // reports them.
    if cat_name == ctx.name_cache.n_category {
        let key = ctx.make_dict_key(&key_obj)?;
        ctx.o_stack.pop()?;
        ctx.o_stack.pop()?;
        if ctx.dicts.known(ctx.category_registry, &key) {
            ctx.o_stack.push(PsObject::int(0))?;
            ctx.o_stack.push(PsObject::int(-1))?;
            ctx.o_stack.push(PsObject::bool(true))?;
        } else {
            ctx.o_stack.push(PsObject::bool(false))?;
        }
        return Ok(());
    }
    let impl_entity = category_impl(ctx, cat_name)?;

    // Check if the category has a ResourceStatus procedure
    if let Some(proc) = ctx.dicts.get(
        impl_entity,
        &DictKey::Name(ctx.name_cache.n_resource_status),
    ) && proc.is_array_type()
        && proc.flags.is_executable()
    {
        ctx.o_stack.pop()?; // category
        ctx.d_stack.push(impl_entity);
        ctx.invalidate_name_cache();
        ctx.e_stack.push(PsObject::dict_end(impl_entity))?;
        ctx.e_stack.push(proc)?;
        return Ok(());
    }

    // Direct check: search resource dicts
    let key = ctx.make_dict_key(&key_obj)?;
    ctx.o_stack.pop()?; // category
    ctx.o_stack.pop()?; // key

    let found = resource_exists(ctx, cat_name, &key);
    if found {
        ctx.o_stack.push(PsObject::int(1))?; // status
        ctx.o_stack.push(PsObject::int(15000))?; // estimated size
        ctx.o_stack.push(PsObject::bool(true))?;
    } else {
        ctx.o_stack.push(PsObject::bool(false))?;
    }
    Ok(())
}

/// Check if a resource exists in local or global dicts.
fn resource_exists(ctx: &Context, cat_name: NameId, key: &DictKey) -> bool {
    let cat_key = DictKey::Name(cat_name);

    if let Some(local_cat_obj) = ctx.dicts.get(ctx.local_resources, &cat_key)
        && let PsValue::Dict(local_cat) = local_cat_obj.value
        && ctx.dicts.known(local_cat, key)
    {
        return true;
    }
    if let Some(global_cat_obj) = ctx.dicts.get(ctx.global_resources, &cat_key)
        && let PsValue::Dict(global_cat) = global_cat_obj.value
        && ctx.dicts.known(global_cat, key)
    {
        return true;
    }
    false
}

/// Add the keys of `dict` to `names`, as the strings `resourceforall` hands its
/// procedure, skipping those already there.
fn add_instance_names(ctx: &Context, dict: EntityId, names: &mut Vec<Vec<u8>>) {
    for key in ctx.dicts.keys(dict) {
        let bytes = match key {
            DictKey::Name(nid) => ctx.names.get_bytes(*nid).to_vec(),
            DictKey::String(b) => b.clone(),
            // FontType, FunctionType and the other integer-keyed implicit
            // categories, as `cvs` writes them.
            DictKey::Int(i) => i.to_string().into_bytes(),
            _ => continue,
        };
        if !names.contains(&bytes) {
            names.push(bytes);
        }
    }
}

/// `resourceforall`: template proc scratch category → —
///
/// Native implementation that enumerates resource names without pushing
/// category impl dicts onto d_stack (avoids dict stack pollution in callbacks).
pub fn op_resourceforall(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.len() < 4 {
        return Err(PsError::StackUnderflow);
    }
    // Validate types: category (name), scratch (string), proc (exec array), template (string)
    let cat_obj = ctx.o_stack.peek(0)?;
    let scratch_obj = ctx.o_stack.peek(1)?;
    let proc_obj = ctx.o_stack.peek(2)?;
    let template_obj = ctx.o_stack.peek(3)?;

    let cat_name = match cat_obj.value {
        PsValue::Name(id) => id,
        _ => return Err(PsError::TypeCheck),
    };
    let (scratch_entity, scratch_start, scratch_len) = match scratch_obj.value {
        PsValue::String { entity, start, len } => (entity, start, len),
        _ => return Err(PsError::TypeCheck),
    };
    if !proc_obj.is_array_type() || !proc_obj.flags.is_executable() {
        return Err(PsError::TypeCheck);
    }
    let template_bytes = match template_obj.value {
        PsValue::String { entity, start, len } => ctx.strings.get(entity, start, len).to_vec(),
        _ => return Err(PsError::TypeCheck),
    };
    let impl_entity = if cat_name == ctx.name_cache.n_category {
        None
    } else {
        Some(category_impl(ctx, cat_name)?)
    };

    // Pop all 4 operands
    let _cat = ctx.o_stack.pop()?;
    let _scratch = ctx.o_stack.pop()?;
    let proc = ctx.o_stack.pop()?;
    let _template = ctx.o_stack.pop()?;

    let cat_key = DictKey::Name(cat_name);

    // The names of the instances, as resourceforall hands them to `proc`.
    let mut names: Vec<Vec<u8>> = Vec::new();

    match impl_entity {
        // The categories themselves.
        None => add_instance_names(ctx, ctx.category_registry, &mut names),
        Some(impl_entity) => {
            // Global resources
            if let Some(dict_obj) = ctx.dicts.get(ctx.global_resources, &cat_key)
                && let PsValue::Dict(res_dict) = dict_obj.value
            {
                add_instance_names(ctx, res_dict, &mut names);
            }

            // Local resources (only when in local VM mode)
            if !ctx.vm_alloc_mode
                && let Some(dict_obj) = ctx.dicts.get(ctx.local_resources, &cat_key)
                && let PsValue::Dict(res_dict) = dict_obj.value
            {
                add_instance_names(ctx, res_dict, &mut names);
            }

            // An implicit category's instances are the capabilities listed
            // in its implementation dict (`createimplicitcategory`).
            if let Some(inst_obj) = ctx
                .dicts
                .get(impl_entity, &DictKey::Name(ctx.names.intern(b"Instances")))
                && let PsValue::Dict(instances) = inst_obj.value
            {
                add_instance_names(ctx, instances, &mut names);
            }

            // Also check FontDirectory for Font category
            if ctx.names.find(b"Font") == Some(cat_name)
                && let Some(font_dir_obj) = ctx.dicts.get(
                    ctx.systemdict,
                    &DictKey::Name(ctx.names.intern(b"FontDirectory")),
                )
                && let PsValue::Dict(font_dir) = font_dir_obj.value
            {
                add_instance_names(ctx, font_dir, &mut names);
            }
        }
    }

    // Filter by template pattern and sort
    let mut matching_names: Vec<Vec<u8>> = names
        .into_iter()
        .filter(|bytes| crate::template::matches(&template_bytes, bytes))
        .collect();
    matching_names.sort();

    // Execute callback for each matching name.
    // Write name into scratch string and push substring onto o_stack.
    for name_bytes in &matching_names {
        let copy_len = name_bytes.len().min(scratch_len as usize);
        // The scratch string is the program's, and may be older than a
        // `save`: back it up first, or `restore` keeps the last name written.
        ctx.cow_check_string(scratch_entity);
        let scratch_slice = ctx
            .strings
            .get_mut(scratch_entity, scratch_start, scratch_len);
        scratch_slice[..copy_len].copy_from_slice(&name_bytes[..copy_len]);

        // Push a substring view of the scratch string (just the written portion)
        let str_obj = PsObject {
            value: PsValue::String {
                entity: scratch_entity,
                start: scratch_start,
                len: copy_len as u32,
            },
            flags: stet_core::object::ObjFlags::literal(),
        };
        ctx.o_stack.push(str_obj)?;

        // `exit` in the procedure ends the enumeration, as in a loop.
        // `stop`, and any error, belongs to whatever encloses the operator:
        // swallowing it here dropped the error, `invalidrestore` included,
        // and the enclosing `stopped` saw a normal return.
        match ctx.exec_sync(proc) {
            Ok(()) => {}
            Err(PsError::Exit) => break,
            Err(e) => return Err(e),
        }
    }

    Ok(())
}

/// `globalresourcedict`: category → dict true | false
///
/// Look up a category's resource dict in global_resources.
pub fn op_globalresourcedict(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let cat_obj = ctx.o_stack.peek(0)?;
    let cat_name = match cat_obj.value {
        PsValue::Name(id) => id,
        _ => return Err(PsError::TypeCheck),
    };

    ctx.o_stack.pop()?;

    let cat_key = DictKey::Name(cat_name);
    if let Some(dict_obj) = ctx.dicts.get(ctx.global_resources, &cat_key)
        && matches!(dict_obj.value, PsValue::Dict(_))
    {
        ctx.o_stack.push(dict_obj)?;
        ctx.o_stack.push(PsObject::bool(true))?;
        return Ok(());
    }

    // Not found — create one and return it
    let d = ctx.dicts.allocate_with(20, b"global_res_cat", 0, true, 0);
    ctx.dicts
        .put(ctx.global_resources, cat_key, PsObject::dict(d));
    ctx.o_stack.push(PsObject::dict(d))?;
    ctx.o_stack.push(PsObject::bool(true))?;
    Ok(())
}

/// `localresourcedict`: category → dict true | false
///
/// Look up a category's resource dict in local_resources.
pub fn op_localresourcedict(ctx: &mut Context) -> Result<(), PsError> {
    if ctx.o_stack.is_empty() {
        return Err(PsError::StackUnderflow);
    }
    let cat_obj = ctx.o_stack.peek(0)?;
    let cat_name = match cat_obj.value {
        PsValue::Name(id) => id,
        _ => return Err(PsError::TypeCheck),
    };

    ctx.o_stack.pop()?;

    let cat_key = DictKey::Name(cat_name);
    if let Some(dict_obj) = ctx.dicts.get(ctx.local_resources, &cat_key)
        && matches!(dict_obj.value, PsValue::Dict(_))
    {
        ctx.o_stack.push(dict_obj)?;
        ctx.o_stack.push(PsObject::bool(true))?;
        return Ok(());
    }

    // Not found — create one and return it.
    //
    // The category dict is local regardless of the ambient `currentglobal`,
    // since it is going into LocalResources. It has to record the save level
    // actually in effect, and LocalResources itself predates the save, so it
    // needs copy-on-write before the write lands — otherwise `restore` leaves
    // the entry in place, pointing at a category dict it has just released.
    let local_resources = ctx.local_resources;
    let d = crate::vm_ops::alloc_dict_in(ctx, 20, b"local_res_cat", false);
    ctx.cow_check_dict(local_resources);
    ctx.dicts.put(local_resources, cat_key, PsObject::dict(d));
    ctx.o_stack.push(PsObject::dict(d))?;
    ctx.o_stack.push(PsObject::bool(true))?;
    Ok(())
}

/// `categoryimpdict`: — → dict (return category registry)
pub fn op_categoryimpdict(ctx: &mut Context) -> Result<(), PsError> {
    ctx.o_stack.push(PsObject::dict(ctx.category_registry))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use stet_core::context::Context;

    fn test_ctx() -> Context {
        let mut ctx = Context::new();
        crate::build_system_dict(&mut ctx);
        ctx
    }

    #[test]
    fn test_defineresource_category() {
        let mut ctx = test_ctx();
        let cat_name = ctx.name_cache.n_category;
        let key_name = ctx.names.intern(b"TestCat");

        let impl_dict = ctx.dicts.allocate_at_level_zero(10, b"TestCat");
        ctx.o_stack.push(PsObject::name_lit(key_name)).unwrap();
        ctx.o_stack.push(PsObject::dict(impl_dict)).unwrap();
        ctx.o_stack.push(PsObject::name_lit(cat_name)).unwrap();
        op_defineresource(&mut ctx).unwrap();

        // Result should be the instance
        let result = ctx.o_stack.pop().unwrap();
        assert!(matches!(result.value, PsValue::Dict(_)));

        // Should be in category_registry
        assert!(
            ctx.dicts
                .known(ctx.category_registry, &DictKey::Name(key_name))
        );
    }

    #[test]
    fn test_findresource_category() {
        let mut ctx = test_ctx();
        let cat_name = ctx.name_cache.n_category;

        // First register a category
        let key_name = ctx.names.intern(b"TestCat");
        let impl_dict = ctx.dicts.allocate_at_level_zero(10, b"TestCat");
        ctx.dicts.put(
            ctx.category_registry,
            DictKey::Name(key_name),
            PsObject::dict(impl_dict),
        );

        // Now find it
        ctx.o_stack.push(PsObject::name_lit(key_name)).unwrap();
        ctx.o_stack.push(PsObject::name_lit(cat_name)).unwrap();
        op_findresource(&mut ctx).unwrap();

        let result = ctx.o_stack.pop().unwrap();
        assert!(matches!(result.value, PsValue::Dict(_)));
    }

    #[test]
    fn test_globalresourcedict() {
        let mut ctx = test_ctx();
        let font_name = ctx.names.intern(b"Font");

        ctx.o_stack.push(PsObject::name_lit(font_name)).unwrap();
        op_globalresourcedict(&mut ctx).unwrap();

        let flag = ctx.o_stack.pop().unwrap();
        assert!(matches!(flag.value, PsValue::Bool(true)));
        let dict = ctx.o_stack.pop().unwrap();
        assert!(matches!(dict.value, PsValue::Dict(_)));
    }

    #[test]
    fn test_localresourcedict() {
        let mut ctx = test_ctx();
        let font_name = ctx.names.intern(b"Font");

        ctx.o_stack.push(PsObject::name_lit(font_name)).unwrap();
        op_localresourcedict(&mut ctx).unwrap();

        let flag = ctx.o_stack.pop().unwrap();
        assert!(matches!(flag.value, PsValue::Bool(true)));
        let dict = ctx.o_stack.pop().unwrap();
        assert!(matches!(dict.value, PsValue::Dict(_)));
    }

    #[test]
    fn test_categoryimpdict() {
        let mut ctx = test_ctx();
        op_categoryimpdict(&mut ctx).unwrap();
        let result = ctx.o_stack.pop().unwrap();
        if let PsValue::Dict(e) = result.value {
            assert_eq!(e, ctx.category_registry);
        } else {
            panic!("Expected dict");
        }
    }

    #[test]
    fn test_resourcestatus_not_found() {
        let mut ctx = test_ctx();
        let font_name = ctx.names.intern(b"Font");

        // Register Font as a category with no ResourceStatus proc
        let font_cat = ctx.dicts.allocate_at_level_zero(10, b"FontCat");
        ctx.dicts.put(
            ctx.category_registry,
            DictKey::Name(font_name),
            PsObject::dict(font_cat),
        );

        let key = ctx.names.intern(b"NoSuchFont");
        ctx.o_stack.push(PsObject::name_lit(key)).unwrap();
        ctx.o_stack.push(PsObject::name_lit(font_name)).unwrap();
        op_resourcestatus(&mut ctx).unwrap();

        let result = ctx.o_stack.pop().unwrap();
        assert!(matches!(result.value, PsValue::Bool(false)));
    }
}
