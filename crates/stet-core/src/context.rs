// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Execution context: stacks, storage, operator table, and state.

use std::io::Write;

use crate::device::OutputDevice;
use crate::dict::DictKey;
use crate::display_list::{DisplayList, GroupParams, SoftMaskParams};
use crate::dual_array_store::DualArrayStore;
use crate::dual_dict_store::DualDictStore;
use crate::dual_string_store::DualStringStore;
use crate::error::PsError;
use crate::file_store::{FileStore, FilterKind};
use crate::graphics_state::{GraphicsState, Matrix, PathSegment, PatternData, PsPath};
use crate::name::NameTable;
use crate::object::{EntityId, NameId, ObjFlags, PsObject, PsValue, SaveLevel};
use crate::save_stack::{SaveRecord, SaveStack, StoreType};
use crate::stack::Stack;

/// Operator table entry: function pointer + name.
pub struct OpEntry {
    pub func: fn(&mut Context) -> Result<(), PsError>,
    pub name: NameId,
}

/// Pre-interned `NameId`s for frequently-used names in hot paths.
#[non_exhaustive]
pub struct NameCache {
    pub n_def: NameId,
    pub n_true: NameId,
    pub n_false: NameId,
    pub n_null: NameId,
    pub n_mark: NameId,
    // Font-related names
    pub n_font_name: NameId,
    pub n_font_type: NameId,
    pub n_font_matrix: NameId,
    pub n_font_bbox: NameId,
    pub n_encoding: NameId,
    pub n_char_strings: NameId,
    pub n_private: NameId,
    pub n_weight_vector: NameId,
    pub n_fid: NameId,
    pub n_paint_type: NameId,
    pub n_subrs: NameId,
    pub n_len_iv: NameId,
    pub n_notdef: NameId,
    pub n_metrics: NameId,
    pub n_font_directory: NameId,
    // Resource system names
    pub n_find_resource: NameId,
    pub n_define_resource: NameId,
    pub n_undef_resource: NameId,
    pub n_resource_status: NameId,
    pub n_resource_for_all: NameId,
    pub n_category: NameId,
    pub n_instance_type: NameId,
    pub n_resource_dir: NameId,
    pub n_resource_ext: NameId,
    // Type 3 font names
    pub n_build_char: NameId,
    pub n_build_glyph: NameId,
    // PaintType 2 / WMode support
    pub n_stroke_width: NameId,
    pub n_wmode: NameId,
}

/// Loop state for `for`, `repeat`, `loop`, and `forall`.
pub struct LoopState {
    pub loop_type: LoopType,
    pub proc_entity: EntityId,
    pub proc_start: u32,
    pub proc_len: u32,

    // for/repeat state
    pub counter: f64,
    pub increment: f64,
    pub limit: f64,
    pub use_int: bool,

    // forall state
    pub source: PsObject,
    pub index: u32,
    /// Snapshot of dict keys for dict forall (avoids re-collecting every iteration).
    pub dict_keys: Option<Vec<DictKey>>,

    // pathforall state
    pub path_segments: Option<Vec<PathSegment>>,
    pub path_procs: Option<[PsObject; 4]>, // [move, line, curve, close]
    pub path_ictm: Option<Matrix>,
}

/// Type of loop iteration.
pub enum LoopType {
    For,
    Repeat,
    Loop,
    Forall,
    PathForall,
}

/// Function pointer type for synchronous procedure execution.
/// Set by the engine crate to enable inline PS procedure calls from operators.
pub type ExecSyncFn = fn(&mut Context, PsObject) -> Result<(), PsError>;

/// Key for [`Context::cie_decode_cache`].
///
/// The two leading words are a 128-bit structural fingerprint of the decode
/// procedure (including whatever the dict stack currently binds its
/// executable names to); the remainder is the sample count and the endpoints
/// of the sampled range, as raw bits so the key stays hashable.
pub type CieDecodeKey = (u64, u64, u32, u64, u64);

/// A `gstate` object's state before a write in the save level `save_id`.
struct GstateBackup {
    save_id: u32,
    index: usize,
    state: GraphicsState,
}

pub struct Context {
    // Stacks
    pub o_stack: Stack,
    pub e_stack: Stack,
    pub d_stack: Vec<EntityId>,

    // Storage
    pub strings: DualStringStore,
    pub arrays: DualArrayStore,
    pub dicts: DualDictStore,
    pub names: NameTable,
    pub files: FileStore,

    // Loop state storage (indexed by EntityId)
    pub loops: Vec<LoopState>,

    // Operator table
    pub operators: Vec<OpEntry>,

    // Well-known dict IDs
    pub systemdict: EntityId,
    pub globaldict: EntityId,
    pub userdict: EntityId,
    pub errordict: EntityId,
    pub dollar_error: EntityId,

    // State
    /// State of `rand`'s generator (1..2^31-2), returned by `rrand`.
    pub rand_state: u64,
    /// Current source line number (1-based), updated during scanning.
    pub current_source_line: u32,
    /// Packing mode for array/procedure creation (setpacking/currentpacking).
    pub packing_mode: bool,
    /// Echo mode for %lineedit/%statementedit (PLRM echo operator).
    pub echo: bool,

    // Pre-interned names
    pub name_cache: NameCache,

    // Output: writer for print/= operators (allows capture in tests)
    pub stdout: Box<dyn Write>,

    // VM save/restore
    pub save_stack: SaveStack,
    /// Save stack depth when the current job started (for startjob condition 3).
    pub job_start_save_depth: usize,

    // VM allocation mode: true = global, false = local
    pub vm_alloc_mode: bool,

    /// Binary object format (0-4). Default 0.
    pub object_format: i32,

    // Error dispatch state
    pub current_operator: Option<NameId>,
    /// Whether `nulldevice` was installed at any point during this job.
    ///
    /// Sticky for the job, and deliberately not cleared by a `grestore` that
    /// puts a real device back: it records intent, not current state. A
    /// program that asked for the null device said it wants no output, so
    /// marks it leaves unemitted at end of job are expected rather than a
    /// dropped page worth reporting. The PS test suite is the motivating
    /// case — its files paint into `gsave nulldevice ... grestore` to
    /// exercise operators, never call `showpage`, and must not be nagged
    /// about it.
    pub null_device_used: bool,
    pub in_error_handler: bool,
    /// True during init script execution — relaxes access checks.
    pub initializing: bool,
    /// When true, PS programs can change HWResolution via setpagedevice.
    /// Set by WASM frontend; CLI leaves false to keep DPI under user control.
    pub allow_ps_resolution: bool,

    /// Process exit code requested by the running PS program via the
    /// `.quitwithcode` operator. `None` means "use the default" (0 on
    /// success). The CLI reads this on `PsError::Quit` and propagates
    /// to `std::process::exit`.
    pub exit_code: Option<i32>,

    // Graphics state
    pub gstate: GraphicsState,
    /// The rendering intent a fresh graphics state starts with — at
    /// startup, after `setpagedevice` and at the end of a job — in place of
    /// RelativeColorimetric. `setrenderingintent` still changes it. Set it
    /// with [`Context::set_default_rendering_intent`], which also applies it
    /// to the current graphics state.
    pub default_rendering_intent: stet_graphics::rendering_intent::RenderingIntent,
    pub gstate_stack: Vec<crate::graphics_state::GstateEntry>,
    /// Storage for gstate objects (PsValue::Gstate indexes into this).
    /// Replace an object's state through [`Context::set_gstate_object`], or
    /// `restore` cannot revert the write.
    pub gstate_store: Vec<GraphicsState>,
    pub device: Option<Box<dyn OutputDevice>>,
    pub display_list: DisplayList,
    /// Stack of active transparency-group capture frames. While non-empty,
    /// paint operators emit into the topmost frame's display list instead
    /// of `display_list`. `endtransparencygroup` pops the top frame and
    /// emits a [`stet_graphics::display_list::DisplayElement::Group`] into
    /// the next-innermost target. See `op_begintransparencygroup` /
    /// `op_endtransparencygroup` in `stet-ops::transparency_ops`.
    pub group_stack: Vec<GroupFrame>,
    /// [`Self::group_depth`] recorded at each `save`. `restore` consults
    /// this to refuse a revert that would unwind across an unbalanced
    /// `begintransparencygroup` / `endtransparencygroup` pair.
    pub save_group_depths: rustc_hash::FxHashMap<u32, usize>,
    /// The capture of a pattern cell or form in progress, innermost: see
    /// [`Self::capture_marks`].
    mark_capture: Option<MarkCapture>,
    /// For each live save, oldest first, its id and the length of
    /// `gstate_stack` when it was made: what `restore` cuts the stack back
    /// to. The entries below a live save's own are never changed while it
    /// lives (`grestore` and `grestoreall` stop at a save's entry), so the
    /// length is all `restore` needs, where copying the stack made each of
    /// N nested saves cost O(N).
    save_gstate_depths: Vec<(u32, usize)>,
    /// Registry of OCGs (PDF Optional Content Groups) declared via the
    /// `defineocg` operator. Keyed by the interned `NameId` of the
    /// human-readable layer name from the OCG dict's `/Name` entry.
    /// `beginoptionalcontent` looks up an OCG by name to obtain the
    /// `ocg_id` and `default_visible` it embeds into the emitted
    /// [`stet_graphics::display_list::OcgVisibility::Single`].
    pub ocg_registry: rustc_hash::FxHashMap<NameId, OcgRecord>,
    /// Monotonic counter feeding [`OcgRecord::ocg_id`]. Each call to
    /// `defineocg` increments this; ids never recycle.
    pub next_ocg_id: u32,
    /// Document-level structural data — outline, annotations, metadata,
    /// page boxes, etc. — parallel IR to [`display_list`](Self::display_list).
    /// PostScript `pdfmark` operators populate this; the PDF output device
    /// drains it at end-of-job; non-PDF devices ignore it. Document-global:
    /// `save` / `restore` do not roll this back. See
    /// [`stet_graphics::document_structure`].
    pub doc_structure: stet_graphics::document_structure::DocumentStructure,
    /// When `Some`, each showpage clones the display list here before consuming it.
    /// Used by the WASM frontend to retain display lists for viewport re-rendering.
    /// Each entry is (DisplayList, dpi) where dpi is from the pagedevice HWResolution.
    pub capture_display_lists: Option<Vec<(DisplayList, f64)>>,
    /// When `Some`, each showpage sends a clone of the display list through this channel.
    /// Used by the CLI viewer for incremental display list delivery.
    /// Tuple: `(DisplayList, dpi, page_width, page_height,
    /// effective_cmyk_bytes, cmyk_proofing)`. PostScript pages always pass
    /// `None`/`false` (no PDF/X concept); PDF pages may set these from the
    /// document's OutputIntent context.
    // A named struct here is a breaking change to a public field.
    #[expect(clippy::type_complexity)]
    pub display_list_sender: Option<
        std::sync::mpsc::Sender<(
            DisplayList,
            f64,
            u32,
            u32,
            Option<std::sync::Arc<Vec<u8>>>,
            bool,
        )>,
    >,
    pub page_width: u32,
    pub page_height: u32,
    pub output_path: Option<String>,
    /// Explicit `-o` / `--output` template, when the user supplied one.
    ///
    /// Takes precedence over the name derived from the input file in
    /// [`Self::output_path`]. Held parsed so that a malformed template is
    /// rejected at the command line rather than at the first `showpage`.
    pub output_template: Option<crate::output_template::OutputTemplate>,
    /// Count of pages actually written so far, as opposed to the logical page
    /// number, which advances even for pages excluded by [`Self::page_filter`].
    /// A no-token `--output` template is only valid while this is 1.
    pub pages_emitted: u32,
    /// Executions of `showpage` and `copypage` since the page device was
    /// installed: the count `BeginPage` and `EndPage` receive (PLRM 3e
    /// §6.2.6). The page device's `PageCount` counts pages produced; this
    /// advances whatever `EndPage` returns, so the two part when an
    /// `EndPage` declines a page.
    pub showpage_count: i32,
    /// The page device's `PageCount`: pages the device has produced since it
    /// was installed, which `currentpagedevice` reports (PLRM 3e §6.2.6).
    ///
    /// Device state, not VM: Ghostscript's count survives a `restore` that
    /// reinstates an earlier page device dictionary, and so does this. It was
    /// held in the dictionary, which `setpagedevice` therefore had to put in
    /// global VM — out of `restore`'s reach, but also out of reclamation's.
    pub page_count: i32,
    /// The colour the last erase left on the page, when it is not white: a
    /// page-sized fill of gray 1 through a transfer function that maps it to
    /// something else (PLRM 3e, `erasepage`). `showpage`'s erase sets it,
    /// and the page carries it as its first element once it is sent; it is
    /// kept off the display list until then, so a page with no marks still
    /// reads as empty to the checks that ask.
    pub page_erase_fill: Option<crate::display_list::DisplayElement>,
    /// Page filter: if set, only render pages in this set (1-based).
    pub page_filter: Option<std::collections::HashSet<i32>>,
    /// Factory closure for creating raster devices (registered by CLI).
    #[expect(clippy::type_complexity)]
    pub device_factory: Option<Box<dyn Fn(u32, u32) -> Box<dyn OutputDevice>>>,

    // Font system
    pub font_directory: EntityId,
    pub font_resource_path: Option<String>,
    pub next_fid: i32,

    // Resource system
    pub global_resources: EntityId,
    pub local_resources: EntityId,
    pub category_registry: EntityId,
    pub resource_base_path: Option<String>,

    /// How much of the host's file system PostScript's file operators
    /// reach: see [`crate::file_access`]. [`Self::permit`] sets it to
    /// `Safer`.
    pub file_access: crate::file_access::FileAccess,
    /// What a program may read, write and control under
    /// [`FileAccess::Safer`](crate::file_access::FileAccess::Safer).
    pub file_permits: crate::file_access::FilePermits,

    // Parameter system
    pub user_params: EntityId,
    pub system_params: EntityId,

    /// Backing dict for the `internaldict` operator.
    ///
    /// Created during bootstrap rather than on first use. `Context` holds the
    /// `EntityId` for the whole life of the interpreter, so the dict has to
    /// outlive every `restore`; creating it lazily inside a save bracket would
    /// leave this handle pointing at storage that `restore` reclaims. Entries
    /// written into it after a `save` are still reverted normally, by the
    /// dict's own copy-on-write.
    pub internaldict: EntityId,

    // ICC color profile cache
    pub icc_cache: crate::icc::IccCache,

    // Synchronous procedure execution (set by engine crate)
    pub exec_sync_fn: Option<ExecSyncFn>,

    /// The internal operator `restore` hands its work to, set when the
    /// operators are registered.
    ///
    /// `restore` checks its operand, then pushes this onto the execution
    /// stack instead of restoring at once. An operator called from inside a
    /// procedure runs with that procedure's cursor off every stack, so a
    /// check made there cannot see the procedure that called it. Pushing
    /// makes the eval loop put the caller's cursor back underneath, if the
    /// procedure has anything left to run, before the check runs.
    pub restore_op: Option<crate::object::OpCode>,

    // Character width set by setcachedevice/setcharwidth during BuildChar execution
    pub char_width: Option<(f64, f64)>,
    // Mode 1 metrics from setcachedevice2: ((w1x, w1y), (vx, vy))
    pub char_width_mode1: Option<((f64, f64), (f64, f64))>,
    /// Glyph bounding box `[llx, lly, urx, ury]` from `setcachedevice` /
    /// `setcachedevice2` during BuildChar execution; `None` after
    /// `setcharwidth`, which declares none.
    pub char_bbox: Option<[f64; 4]>,

    // Glyph path cache: per-font charstring interpretation results
    pub glyph_caches: rustc_hash::FxHashMap<EntityId, crate::glyph_cache::GlyphCache>,
    /// Each CMap's codespace and CID mappings, by CMap dictionary, read the
    /// first time text is shown with it (see [`crate::cmap`]).
    pub cmap_tables: rustc_hash::FxHashMap<EntityId, std::sync::Arc<crate::cmap::CmapTables>>,
    /// The Type 0 font `glyphshow` shows a CID through, by CIDFont: the
    /// CIDFont composed with Identity-H (Identity-V for WMode 1), once.
    pub cid_glyphshow_fonts: rustc_hash::FxHashMap<EntityId, PsObject>,
    /// The font `cshow` makes current while its procedure runs for a
    /// character of a Type 0 font: the selected descendant scaled by the
    /// Type 0 font's matrix (PLRM, `cshow`), by (Type 0 font, font number).
    /// Kept so each call reuses one font, and its glyph cache.
    pub cshow_fonts: rustc_hash::FxHashMap<(EntityId, usize), PsObject>,
    /// The Type 0 font the text of a CMap-keyed Type 0 font's CIDs names
    /// in the display list when they come from a descendant other than its
    /// first, by (Type 0 font, font number): that CIDFont composed with an
    /// Identity CMap, since a device takes a Type 0 font's glyphs from its
    /// first descendant.
    pub cid_text_fonts: rustc_hash::FxHashMap<(EntityId, usize), PsObject>,
    /// The metrics show operators gave CIDFont glyphs through the font's
    /// `Metrics`, `Metrics2` or `CDevProc` (PLRM 5.9.2), by CIDFont and CID. An output
    /// device that writes the font rather than its outlines — PDF output —
    /// needs them, since only the interpreter can run a `CDevProc`; it reads
    /// them from [`Self::font_snapshots`], which copies them with the font.
    /// Not VM state, but keyed by entity, so `restore` drops the entries of
    /// CIDFonts it reclaims.
    pub cid_glyph_metrics: rustc_hash::FxHashMap<(EntityId, u32), CidGlyphMetrics>,
    /// Copies of the fonts text was shown with, kept while the output device
    /// asks for them ([`OutputDevice::keeps_text_fonts`]): PDF output reads
    /// fonts at the end of the job, after `restore` may have reclaimed or
    /// reverted them. `restore` freezes the fonts shown since the last one
    /// before changing anything. See [`crate::font_snapshot`].
    pub font_snapshots: crate::font_snapshot::FontSnapshots,
    // Type 3 cache mode: set by setcachedevice/setcharwidth during BuildChar
    pub char_cache_mode: Option<crate::glyph_cache::Type3CacheMode>,

    /// The CID a `show` with a CIDFont current shows, whatever its string
    /// holds, since a byte can't name a CID. Set while a `cshow` procedure
    /// runs for a character that selected a CID, and while a Type 3
    /// descendant builds the character a CMap selected a CID in it for
    /// (PLRM 5.11.4: a `show` of a CIDFont in its procedure shows that
    /// CID).
    pub cshow_pending_cid: Option<i32>,
    /// The whole character code [`Self::cshow_pending_cid`] was selected
    /// with. The procedure sees only the code's last byte, but text
    /// extraction records the code a glyph was shown with — and for a
    /// `Uni…` CMap the code is the text.
    pub cshow_pending_code: Option<u32>,
    /// Type 3 glyphs built for a CID, by (font, CID), as
    /// [`GlyphCache::by_charcode`](crate::glyph_cache::GlyphCache::by_charcode)
    /// keeps them by code: a Type 1 CIDFont's, whose procedure is given the
    /// CID, and a Type 3 descendant's built for a CID a CMap selected in it,
    /// which depend on the CID rather than on the code's last byte the
    /// procedure is given.
    pub type3_cid_glyphs:
        rustc_hash::FxHashMap<(EntityId, i32), crate::glyph_cache::CachedType3Glyph>,
    /// Whether the glyph procedure running sets its glyph vertically: in
    /// writing mode 1, `setcachedevice2` moves the glyph's origin to its
    /// vertical origin v, so that what the procedure paints afterwards is
    /// placed as PLRM 5.4 places a vertical glyph.
    pub glyph_vertical: bool,
    /// The character codes of a Type 0 font's string, for the glyphs its
    /// base-font descendant is about to show for them: text extraction
    /// records the code a glyph was shown with, which for a composite font
    /// is the string's, not the byte the descendant draws. Taken from the
    /// front, one per glyph recorded.
    pub composite_codes: std::collections::VecDeque<u32>,

    /// Set while a Type 3 glyph procedure runs under `charpath`.
    ///
    /// PLRM: `charpath` "obtains the path for the glyph outlines that would
    /// result if string were shown"; for a Type 3 font that means running the
    /// glyph procedure without painting. While this is `Some`, `fill`,
    /// `eofill` and `stroke` contribute the path they were given here instead
    /// of marking the page — in particular `stroke` contributes the path as
    /// constructed, since `charpath`'s own boolean operand, not the glyph
    /// procedure, decides whether the result gets stroked.
    pub charpath_capture: Option<PsPath>,

    // Pattern/form support
    /// Storage for pattern instances created by `makepattern`.
    pub pattern_store: Vec<PatternData>,
    /// Cache of form display lists keyed by dict EntityId.
    pub form_cache: rustc_hash::FxHashMap<EntityId, DisplayList>,

    /// Memo of sampled CIE decode tables, keyed by a structural fingerprint
    /// of the decode procedure together with the sampled range.
    ///
    /// Sampling one table runs the procedure 256 times, and a CIE colour
    /// space installs up to six of them, so a file that re-installs the same
    /// space per page (what `pdftops` emits for every ICCBased space) pays
    /// thousands of `exec_sync` calls per page. Worse, decode procedures
    /// routinely contain inline array literals, and every evaluation
    /// allocates a fresh array in the non-reclaiming array arena — turning
    /// the repeated sampling into unbounded memory growth.
    ///
    /// Memoising is sound because the PLRM already requires a CIE decode
    /// procedure to be a pure function of its single input: sampling it at
    /// 256 points and interpolating (which this code has always done) is the
    /// same assumption. See `stet_ops::color_ops::eval_decode_table_range`.
    pub cie_decode_cache: rustc_hash::FxHashMap<CieDecodeKey, Vec<f64>>,

    // Timing
    pub start_time: Option<std::time::Instant>,

    // Name resolution cache: invalidated on begin/end/def
    pub dict_version: u64,
    /// Name resolution cache indexed by NameId. Each entry is (dict_version, resolved_object).
    /// Public for inline cache checks in the eval loop's hot path.
    pub name_resolve_cache: Vec<(u64, PsObject)>,

    /// When set, the eval loop aborts with `PsError::Quit` on the next iteration.
    /// Used by the interactive viewer to cancel an in-flight parse when the
    /// user drops a new file.
    pub interrupt_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,

    /// Current re-entrancy depth of `exec_sync`.
    ///
    /// `exec_sync` runs a nested eval loop in a fresh native stack frame, and
    /// roughly 47 call sites reach it — tint transforms, Type 3 `BuildChar`,
    /// image data procedures, and most operators that need a procedure's
    /// result before they can continue. Several of those are re-entrant from
    /// PostScript: a `/Separation` colour space whose tint transform sets that
    /// same colour space recurses until the native stack is gone, which is an
    /// abort rather than a catchable error, from about 200 bytes of input.
    ///
    /// Tracked on the context rather than threaded as a parameter because the
    /// call sites are spread across four crates and the value is genuinely
    /// interpreter state, not an argument.
    pub exec_sync_depth: u32,

    /// Whether procedures the PLRM requires to be pure functions are being
    /// run inside a save the interpreter restores after them, to free what
    /// they allocated (`stet_ops::vm_ops::reclaiming_pure_calls`). Such a
    /// run nested inside another — a tint transform that sets a colour
    /// space, whose own tint transform is sampled in turn — uses the outer
    /// save: its restore frees what the inner runs allocated too.
    pub in_pure_calls: bool,

    /// The `exec_sync` calls in progress, for `restore`'s `invalidrestore`
    /// check (see [`crate::sync_frames`]). Maintained by the engine's
    /// `exec_sync` alongside [`exec_sync_depth`](Self::exec_sync_depth).
    pub sync_frames: crate::sync_frames::SyncFrames,

    /// Ceiling on local VM, in bytes.
    ///
    /// PLRM 3.7.1 gives this as the device-dependent `MaxLocalVM` user
    /// parameter. This field is the host's side of it — the CLI's `--max-vm`
    /// sets it — and is a ceiling in the strict sense: a program may ask for
    /// less through `setuserparams`, and for more again, but never for more
    /// than this. [`Self::vm_limit`] is the limit in force. Were the program
    /// able to raise it, `--max-vm 16` would bound only the programs that did
    /// not mind being bounded.
    ///
    /// The default is generous rather than absent. A large allocation that
    /// fails is not a catchable error — Rust's allocator aborts the process —
    /// so `500000000 array` asking for 16 GB took stet down rather than
    /// raising `VMerror`. Refusing before allocating turns that into an
    /// ordinary PostScript error. 8 GiB is far past any real job: this bounds
    /// *PostScript* VM — strings, arrays, dictionaries — which is a separate
    /// pool from the band and image buffers the renderer works in, and those
    /// are where a large prepress job actually spends memory.
    pub max_local_vm: usize,

    /// Largest page side a file may declare, in points; a larger `PageSize`
    /// is clamped to it.
    ///
    /// The default, 14400 pt (200 inches), is the largest `/MediaBox` extent
    /// in Adobe's PDF 1.7 implementation limits. A host that does not
    /// rasterise pages at the file's size, or that bounds memory by other
    /// means, may raise it: Illustrator artboards reach 16383 pt (227 inches)
    /// and its large canvas ten times that, and their EPS files declare that
    /// bounding box. The points come from the file; the render resolution is
    /// the caller's and is not capped (see `stet_ops::device_ops`).
    /// `f64::INFINITY` lifts the limit; a value that is not greater than zero
    /// (NaN included) counts as [`DEFAULT_MAX_PAGE_SIZE_POINTS`].
    pub max_page_size_points: f64,
    /// Whether `image` keeps a JPEG image as its JPEG data instead of its
    /// samples, for a display-list consumer that writes JPEG out as it is
    /// (see `ImageParams::jpeg`). Off by default.
    pub keep_jpeg: bool,

    /// The program's own `MaxLocalVM`, from `setuserparams`; `None` until it
    /// sets one. Kept apart from [`Self::max_local_vm`] rather than written
    /// over it, so the host's ceiling survives whatever the program asks for
    /// and a host that changes its ceiling mid-session is obeyed at once.
    program_max_vm: Option<usize>,

    /// Wall-clock deadline for interpretation, if one was set.
    ///
    /// PostScript is Turing-complete, so no static analysis bounds how long a
    /// program runs — `{} loop` is three characters. Anything that feeds it
    /// untrusted input needs a deadline, and a deadline is also the only thing
    /// that bounds a program which makes progress but never terminates, where
    /// the recursion and allocation guards elsewhere do not apply: a
    /// `/Separation` tint transform that re-enters its own colour space hits
    /// the `exec_sync` depth cap, unwinds, and retries forever.
    ///
    /// `None` — the default — means no limit, preserving the behaviour the
    /// REPL and CLI have always had. Set it with [`Context::set_timeout`].
    pub deadline: Option<std::time::Instant>,

    /// Iterations remaining before the eval loop next consults the clock.
    ///
    /// `Instant::now` is far too expensive to call on every iteration of the
    /// interpreter's hot loop. Counting down a `u32` and checking the clock
    /// only when it reaches zero costs one decrement and one
    /// perfectly-predicted branch, which does not show up in corpus timings.
    steps_to_deadline_check: u32,

    /// The state each `gstate` object held before its first write in a save
    /// level, for `restore` to put back: [`Context::set_gstate_object`].
    /// In order of the saves, oldest first.
    gstate_backups: Vec<GstateBackup>,

    /// `.NullDevice`, the key that marks the null device's page device
    /// dictionary: [`Context::null_device_active`].
    null_device_key: NameId,

    /// The marks made while the null device is current, which go nowhere
    /// (PLRM `nulldevice`): kept off the page, so that reinstating the page
    /// device does not bring them onto it. Emptied by
    /// [`Context::discard_null_marks`].
    null_marks: DisplayList,

    /// When true, each successful `showpage` / `copypage` sets `interrupt_flag`
    /// after capturing the display list, so the eval loop yields back to the
    /// caller one page at a time. The caller clears the flag and re-enters
    /// `eval` to drive the next page. Used by the WASM viewer to stream
    /// multi-page PostScript documents: page 1 renders while pages 2..N are
    /// still pending interpretation. Requires `interrupt_flag` to be set.
    pub yield_after_showpage: bool,

    /// How much of the text the show operators show they record as
    /// [`DisplayElement::TextRun`](stet_graphics::display_list::DisplayElement::TextRun)s,
    /// for text extraction: none, runs, or runs with every glyph.
    ///
    /// Off by default, and with it off, display lists are exactly what they
    /// would be without the feature: no memory cost and no rendering
    /// change. Not VM state, so `save`/`restore` leave it alone.
    pub text_extraction: stet_graphics::device::TextExtraction,
    /// The recording a show operator has open while `text_extraction` is on;
    /// `None` outside show operators and while recording is suspended.
    pub text_capture: Option<TextCapture>,
    /// Nesting depth of content whose text is not the document's — a Type 3
    /// font's `BuildChar` / `BuildGlyph`, where the glyph being built is
    /// the text. No show records while it is non-zero.
    pub text_suspended: u32,
    /// The run a show operator last added to the display list, which a
    /// later glyph carrying on from where it ended reopens: runs span show
    /// operators.
    pub text_last_run: Option<FlushedTextRun>,
}

/// A CIDFont glyph's metrics as shown, in the font's glyph space — the
/// space its `FontMatrix` maps to font space: 1000 units to the em in most
/// CIDFontType 0 fonts, the em itself in a TrueType one. See
/// [`Context::cid_glyph_metrics`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CidGlyphMetrics {
    /// The writing-mode-0 width w0.
    pub w0: [f64; 2],
    /// The writing-mode-1 width w1 and the vector v from origin 0 to
    /// origin 1 (PLRM 5.4), or `None` when the glyph has only its mode-0
    /// metrics and is set with them in either mode.
    pub vertical: Option<([f64; 2], [f64; 2])>,
}

/// A show operator's text recording: see [`Context::text_capture`].
#[derive(Debug, Default)]
pub struct TextCapture {
    /// The run being built, if a glyph has been shown yet.
    pub run: Option<OpenTextRun>,
}

/// A [`TextRunParams`](stet_graphics::device::TextRunParams) being built,
/// with what decides whether the next glyph can join it.
#[derive(Debug)]
pub struct OpenTextRun {
    /// The run so far.
    pub params: stet_graphics::device::TextRunParams,
    /// The font dictionary whose glyphs the run holds; a glyph from another
    /// (a composite font's descendant) starts a new run.
    pub font: EntityId,
    /// Glyph space → device space, linear part: a glyph whose differs
    /// starts a new run, since a run has one `glyph_to_device`.
    pub linear: [f64; 4],
    /// The font is ZapfDingbats, whose glyph names have their own list.
    pub zapf_dingbats: bool,
    /// The font's numeric glyph names are hexadecimal.
    pub hex_glyph_names: bool,
    /// A Type 3 font with no usable `FontBBox`: the run's ascent and
    /// descent cover its glyphs' `setcachedevice` boxes instead.
    pub extent_from_glyphs: bool,
    /// Whether `params`' ascent and descent come from a glyph's box yet,
    /// rather than the defaults.
    pub glyph_box_seen: bool,
    /// The glyph just recorded followed a word's gap; the next text
    /// appended, if it does not start or follow a space, is a new word.
    pub pending_word_break: bool,
}

/// A run added to the display list, whose recording state is kept so a
/// later glyph can reopen it: see [`Context::text_last_run`].
#[derive(Debug)]
pub struct FlushedTextRun {
    /// Its index in the display list it was added to.
    pub index: usize,
    /// The run's `end`, text length and glyph count, which the element at
    /// `index` must still have for it to be this run — the list in use
    /// may since have changed (a transparency group, a form, a new page).
    pub end: (f64, f64),
    pub text_len: usize,
    pub glyph_count: usize,
    /// The run's recording state; its `params` are in the display list.
    pub run: OpenTextRun,
}

/// One frame on `Context::group_stack`. Captures paint operators emitted
/// between a `begin*` and a matching close. The active capture target is
/// always [`Self::display_list`]; what happens to it on close depends on
/// [`Self::kind`].
pub struct GroupFrame {
    /// Paint operators emitted while this frame is on top of
    /// `group_stack`. The semantics on close depend on `kind`.
    pub display_list: DisplayList,
    /// What this frame represents — transparency group, soft-mask
    /// builder, or post-`endsoftmask` masked-content scope.
    pub kind: GroupKind,
    /// `gstate.clip_path_version` snapshot taken when the frame opened.
    /// Reserved for future use (e.g. detecting clip changes that
    /// crossed the boundary).
    pub saved_clip_path_version: u32,
    /// `gstate_stack.len()` at the moment the frame opened. Used by
    /// `gsave` / `grestore` and `restore` to refuse pops that would
    /// orphan this frame.
    pub saved_gsave_depth: usize,
}

/// A capture in progress: see [`Context::capture_marks`].
#[derive(Clone, Copy, Debug)]
struct MarkCapture {
    /// The graphics state's page device when the capture began.
    page_device: Option<EntityId>,
    /// [`Context::group_depth`] when the capture began: the groups it, and
    /// any capture enclosing it, set aside.
    groups_set_aside: usize,
}

/// What a [`GroupFrame`] is capturing, determining what gets emitted
/// when it closes.
pub enum GroupKind {
    /// Opened by `begintransparencygroup`. On close, the captured
    /// `display_list` becomes the children of a
    /// `DisplayElement::Group` with these `params`.
    ///
    /// `composite_at_begin` is set by Ghostscript's
    /// `.begintransparencygroup`, which composites the group with the fill
    /// opacity and blend mode current when it began: they are in `params`
    /// from the start and stay. Otherwise they are read from the gstate when
    /// the group ends, as PDF's `q … Q` around `Do` needs.
    Transparency {
        params: GroupParams,
        composite_at_begin: bool,
    },
    /// Opened by `beginsoftmask`. While active, paint ops emit into the
    /// frame's `display_list` to build the mask form. `endsoftmask`
    /// transmutes the frame to [`Self::Masked`] without popping.
    SoftMask { params: SoftMaskParams },
    /// Implicitly opened by `endsoftmask`. While active, paint ops emit
    /// into `display_list` as the *content* the mask attenuates. On
    /// `clearsoftmask` the frame pops and emits a
    /// `DisplayElement::SoftMasked` carrying `mask`, the captured
    /// content, and `params`.
    Masked {
        mask: DisplayList,
        params: SoftMaskParams,
    },
    /// Opened by `beginoptionalcontent`. On close, the captured
    /// `display_list` becomes the children of a
    /// `DisplayElement::OcgGroup` whose visibility is
    /// `OcgVisibility::Single { ocg_id, default_visible }`.
    OptionalContent { ocg_id: u32, default_visible: bool },
}

/// One entry in `Context::ocg_registry`. `defineocg` allocates these
/// and indexes them by the OCG's interned `NameId` so
/// `beginoptionalcontent` can resolve a name back to its `ocg_id` and
/// the `default_visible` flag the producer set.
#[derive(Clone, Debug)]
pub struct OcgRecord {
    /// Monotonic id assigned by `defineocg`. Embedded into
    /// `OcgVisibility::Single` on the display list.
    pub ocg_id: u32,
    /// Initial visibility, used by the renderer when no `LayerSet`
    /// override exists for this OCG.
    pub default_visible: bool,
}

/// The end-of-data mark of a filter that decodes text, for
/// [`Context::drain_proc_source`].
#[derive(Clone, Copy)]
enum TextEnd {
    /// `>`, which ends `ASCIIHexDecode` data.
    Hex,
    /// `~>`, which ends `ASCII85Decode` data.
    Ascii85,
}

impl TextEnd {
    /// Whether the mark is in `data` at or after `from`.
    fn is_in(self, data: &[u8], from: usize) -> bool {
        let tail = &data[from.min(data.len())..];
        match self {
            TextEnd::Hex => tail.contains(&b'>'),
            TextEnd::Ascii85 => tail.windows(2).any(|pair| pair == b"~>"),
        }
    }
}

/// Does `data` contain a complete zlib/deflate stream?
///
/// Used to stop draining a procedure data source that feeds `FlateDecode` and
/// cycles rather than ever returning the empty end-of-data string.
fn is_flate_stream_complete(data: &[u8]) -> bool {
    let mut decomp = flate2::Decompress::new(true);
    let mut out = [0u8; 8192];
    let mut pos = 0;
    loop {
        if pos >= data.len() {
            return false;
        }
        match decomp.decompress(&data[pos..], &mut out, flate2::FlushDecompress::None) {
            Ok(flate2::Status::StreamEnd) => return true,
            Ok(_) => {
                let new_pos = decomp.total_in() as usize;
                if new_pos == pos {
                    return false;
                }
                pos = new_pos;
            }
            Err(_) => return false,
        }
    }
}

/// How many eval-loop iterations pass between wall-clock checks.
///
/// Small enough that a deadline is honoured within microseconds, large enough
/// that the `Instant::now` cost is amortised into nothing.
const DEADLINE_CHECK_INTERVAL: u32 = 4096;

/// Default value of [`Context::max_local_vm`]: 8 GiB, where that fits.
///
/// See that field for why there is a default at all rather than no limit.
///
/// **Computed rather than written as a `usize` literal**, because
/// `8 * 1024 * 1024 * 1024` does not fit a 32-bit `usize` and const evaluation
/// rejects it outright — `stet-core` failed to compile for
/// `wasm32-unknown-unknown` until this was expressed in `u64`.
///
/// On a 32-bit target the entire address space is 4 GiB, so an 8 GiB ceiling
/// would be no ceiling at all. `usize::MAX / 4` is a quarter of that space,
/// derived from the target rather than picked, and leaves the rest for the
/// renderer's band and image buffers, the module, and the stack.
const DEFAULT_MAX_LOCAL_VM: usize = {
    const WANTED: u64 = 8 * 1024 * 1024 * 1024;
    if WANTED <= usize::MAX as u64 {
        WANTED as usize
    } else {
        usize::MAX / 4
    }
};

/// Default for [`Context::max_page_size_points`]: 200 inches, the largest
/// `/MediaBox` extent in Adobe's PDF 1.7 implementation limits (Table C.1).
pub const DEFAULT_MAX_PAGE_SIZE_POINTS: f64 = 14_400.0;

impl Context {
    /// Permit a program `access` to `path` (a folder and what is inside it,
    /// or one file), and restrict it to what is permitted:
    /// [`file_access`](Self::file_access) becomes `Safer`. See
    /// [`FilePermits::add`](crate::file_access::FilePermits::add) for the
    /// error.
    pub fn permit(
        &mut self,
        access: crate::file_access::Access,
        path: impl AsRef<std::path::Path>,
    ) -> std::io::Result<()> {
        self.file_permits.add(access, path)?;
        self.file_access = crate::file_access::FileAccess::Safer;
        Ok(())
    }

    /// The rule the file operators apply to host files: see
    /// [`crate::file_access`].
    pub fn host_policy(&self) -> crate::file_access::HostPolicy<'_> {
        crate::file_access::HostPolicy::new(
            self.file_access,
            &self.file_permits,
            self.resource_base_path.as_deref(),
        )
    }

    /// Stop interpreting once `limit` has elapsed from now.
    ///
    /// Raises [`PsError::Timeout`] from the eval loop when the deadline
    /// passes. Pass `None` to interpret without a limit, which is the default.
    ///
    /// The deadline is absolute, set at the moment of this call: it bounds the
    /// whole job, not each operator, so re-arm it per job rather than once for
    /// a long-lived context.
    pub fn set_timeout(&mut self, limit: Option<std::time::Duration>) {
        self.deadline = limit.map(|d| std::time::Instant::now() + d);
        self.steps_to_deadline_check = DEADLINE_CHECK_INTERVAL;
    }

    /// Bytes of local VM currently held by the arena stores.
    ///
    /// Read from the stores rather than tracked in a counter, so it cannot
    /// drift: `restore` truncates the stores directly, and a counter would
    /// have to be decremented in lockstep at every such site to stay honest.
    ///
    /// Measures reserved capacity, not length — see
    /// [`crate::string_store::StringStore::data_capacity`] for why.
    pub fn vm_bytes(&self) -> usize {
        // Local *and* global. PLRM's MaxLocalVM covers local VM only, but a
        // ceiling that ignored global would be trivially sidestepped with
        // `true setglobal`, so stet applies it to total PostScript VM. That
        // is stricter than the spec requires, never looser.
        let strings = self
            .strings
            .local
            .data_capacity()
            .saturating_add(self.strings.global.data_capacity());
        let slots = self
            .arrays
            .local
            .data_capacity()
            .saturating_add(self.arrays.global.data_capacity());
        let arrays = slots.saturating_mul(std::mem::size_of::<PsObject>());
        strings.saturating_add(arrays)
    }

    /// The VM limit in force, in bytes: the program's `MaxLocalVM` request
    /// where it has made one, held to the host's [`Self::max_local_vm`].
    pub fn vm_limit(&self) -> usize {
        match self.program_max_vm {
            Some(requested) => requested.min(self.max_local_vm),
            None => self.max_local_vm,
        }
    }

    /// Record the program's `MaxLocalVM` request, as `setuserparams` does.
    ///
    /// A request above [`Self::max_local_vm`] is kept but has no effect
    /// beyond it — see [`Self::vm_limit`]. `None` withdraws the request.
    pub fn set_program_vm_limit(&mut self, requested: Option<usize>) {
        self.program_max_vm = requested;
    }

    /// Refuse an allocation of `bytes` that would exceed [`Self::vm_limit`].
    ///
    /// Call this *before* allocating, from any operator whose allocation size
    /// comes from the operand stack. Checking beforehand is the whole point:
    /// an allocation that fails aborts the process, so there is no error to
    /// catch afterwards.
    ///
    /// Catches accumulation as well as single requests — `{ 1000000 string
    /// pop } loop` never asks for more than a megabyte at a time, and only
    /// the running total reveals it.
    pub fn check_vm_alloc(&self, bytes: usize) -> Result<(), PsError> {
        let held = self.vm_bytes();
        // The arena stores are `Vec`s and grow geometrically, so one that has
        // filled its capacity asks the allocator for roughly *twice* what it
        // currently holds, not for the few bytes being added. Bounding only
        // `held + bytes` therefore lets a request of `2 * held` through: with
        // an 8 GiB ceiling, `{ 1000000 string pop } loop` sailed past a
        // check at 7.6 GiB held and then aborted on a single 16 GB request.
        //
        // So the ceiling bounds what may be *asked of the allocator*, which is
        // the number that decides whether the process survives. The practical
        // consequence is that steady growth stops at about half the nominal
        // value; a single large request is bounded by the full one.
        let worst_case = held.saturating_add(bytes).max(held.saturating_mul(2));
        if worst_case > self.vm_limit() {
            return Err(PsError::VMError);
        }
        Ok(())
    }

    /// Check the deadline, cheaply.
    ///
    /// Call once per eval-loop iteration. Almost every call decrements a
    /// counter and returns; only one call in `DEADLINE_CHECK_INTERVAL`
    /// consults the clock.
    ///
    /// Once the deadline has passed, every call fails. An operator that
    /// runs a procedure and carries on when it fails — `setcolorspace`
    /// setting the initial colour, a tint table being sampled — would
    /// otherwise take the one failure for the procedure's and go on: a tint
    /// transform that sets its own space then ran on for good past
    /// `--timeout`.
    #[inline]
    pub fn check_deadline(&mut self) -> Result<(), PsError> {
        // Test the deadline before touching the counter. With no timeout set —
        // the default, and what the REPL and every trusted-input job use —
        // this is a single well-predicted branch on an already-hot field, and
        // the read-modify-write below never happens. Decrementing
        // unconditionally instead cost about 3% on a tight arithmetic loop,
        // which is the wrong trade for a feature most callers do not enable.
        if self.deadline.is_none() {
            return Ok(());
        }
        self.steps_to_deadline_check -= 1;
        if self.steps_to_deadline_check == 0 {
            self.steps_to_deadline_check = DEADLINE_CHECK_INTERVAL;
            if let Some(deadline) = self.deadline
                && std::time::Instant::now() >= deadline
            {
                self.steps_to_deadline_check = 1;
                return Err(PsError::Timeout);
            }
        }
        Ok(())
    }

    /// `$error /newerror`: whether a job that ended in [`PsError::Stop`]
    /// ended on an error rather than on `quit`.
    ///
    /// `quit` is PostScript (`sysdict.ps`): it clears `newerror` and calls
    /// `stop`, so a job that quits ends in the same `Stop` as one that
    /// errors, and only this tells them apart. `true` when `$error` has no
    /// `newerror`, so a `stop` nothing explains still counts as an error.
    pub fn newerror(&self) -> bool {
        let Some(name) = self.names.find(b"newerror") else {
            return true;
        };
        self.dicts
            .get(self.dollar_error, &DictKey::Name(name))
            .is_none_or(|obj| matches!(obj.value, PsValue::Bool(true)))
    }

    /// `$error /errorname`: the name of the last PostScript error (`undefined`,
    /// `VMerror`, ...), or `None` when no error was recorded. A job that ends
    /// in [`PsError::Stop`] after an error handled in PostScript says what the
    /// error was only here.
    pub fn error_name(&self) -> Option<String> {
        let key = self.names.find(b"errorname")?;
        let obj = self.dicts.get(self.dollar_error, &DictKey::Name(key))?;
        match obj.value {
            PsValue::Name(id) => {
                Some(String::from_utf8_lossy(self.names.get_bytes(id)).into_owned())
            }
            _ => None,
        }
    }

    /// `$error /command`: the operator or name the last error happened in,
    /// as text (`moveto`, `/Foo`), or `None` when none was recorded.
    pub fn error_command(&self) -> Option<String> {
        let key = self.names.find(b"command")?;
        let obj = self.dicts.get(self.dollar_error, &DictKey::Name(key))?;
        match obj.value {
            PsValue::Name(id) => {
                Some(String::from_utf8_lossy(self.names.get_bytes(id)).into_owned())
            }
            PsValue::Operator(op) => self
                .operators
                .get(op.0 as usize)
                .map(|o| String::from_utf8_lossy(self.names.get_bytes(o.name)).into_owned()),
            _ => None,
        }
    }

    /// Execute a PostScript procedure synchronously and return.
    ///
    /// A `restore` inside the procedure of a save made before the call
    /// raises `invalidrestore`, since the caller may still hold objects that
    /// save would reclaim (see [`crate::sync_frames`]).
    pub fn exec_sync(&mut self, proc_obj: PsObject) -> Result<(), PsError> {
        let f = self.exec_sync_fn.expect("exec_sync not initialized");
        f(self, proc_obj)
    }

    /// Run any not-yet-executed procedure data source underneath `entity`,
    /// replacing it with the bytes it produces.
    ///
    /// A filter's data source may be a procedure (PLRM 3.8.4), which the
    /// filter is supposed to call for more data as the consumer reads. Running
    /// it when `filter` is *called* instead is observably wrong: the procedure
    /// runs against whatever is on the operand stack at that moment. `pdftops`
    /// builds an inline image as
    ///
    /// ```postscript
    /// << /ImageType 1 ... /DataSource { pdfImStr } /LZWDecode filter >> imagemask
    /// ```
    ///
    /// so `filter` is reached while the enclosing `<< ... >>` is still on the
    /// stack, and `pdfImStr` — which reads its `array index` state off the
    /// stack — would pick up the half-built dictionary instead.
    ///
    /// So the procedure is run here, from the read path, when the consumer's
    /// operands are the ones in place. **Every entry point that reads from a
    /// file must call this first**; see
    /// [`FileHandle::PendingProc`](crate::file_store::FileHandle::PendingProc).
    ///
    /// The drain is one-shot rather than incremental: the procedure is run to
    /// completion and the result installed as a plain byte source. That keeps
    /// the filters themselves unchanged — none of them has to cope with a
    /// source that is temporarily dry — while still running the procedure at
    /// the right moment, which is what the bug above is about.
    pub fn pump_proc_sources(&mut self, entity: EntityId) -> Result<(), PsError> {
        // A chain can hold more than one procedure source, so loop until the
        // walk reports none left. `pending_proc_source` short-circuits on a
        // counter, so this costs one integer compare on the overwhelmingly
        // common path where no procedure source exists at all.
        while let Some((src, proc, flate_above)) = self.files.pending_proc_source(entity) {
            let text_end = match self.files.filter_reading(entity, src) {
                Some(FilterKind::ASCIIHexDecode) => Some(TextEnd::Hex),
                Some(FilterKind::ASCII85Decode { .. }) => Some(TextEnd::Ascii85),
                _ => None,
            };
            let data = self.drain_proc_source(proc, flate_above, text_end)?;
            self.files.install_proc_data(src, data);
        }
        Ok(())
    }

    /// Call a procedure data source until it signals end of data.
    ///
    /// Per PLRM the procedure pushes a string each call and an empty string
    /// means end of data. `flate_above` additionally stops once the collected
    /// bytes form a complete deflate stream: a procedure feeding `FlateDecode`
    /// may cycle indefinitely rather than ever returning the empty string.
    ///
    /// `text_end` stops it once the collected bytes hold the end-of-data
    /// mark of the `ASCIIHexDecode` or `ASCII85Decode` filter reading them.
    /// The filter reads no further than its mark, so a procedure run on
    /// demand would not be called again; one that reads the program's own
    /// file a line at a time — Illustrator's `rdcmntline`, which feeds a
    /// gradient mesh from comment lines — never returns the empty string
    /// before the end of the file, and draining it took the rest of the
    /// program as data: everything after the first mesh was not run.
    ///
    /// KNOWN LIMITATION: not every procedure signals end of data at all.
    /// `pdftops` emits paging readers of the form
    ///
    /// ```postscript
    /// { dup 65535 ge { pop 1 add 0 } if 2 index 2 index get 1 index get exch 1 add exch }
    /// ```
    ///
    /// which walk an array of blocks and simply run off the end — they rely on
    /// the *consumer* to stop asking once the image has all its rows, and a
    /// full drain has no such stopping point. Running the procedure truly on
    /// demand, one call per refill, is what those need. That requires
    /// `refill_filter` to be able to re-enter the interpreter, and every
    /// `refill_*` to tell "source temporarily dry" apart from EOF so it does
    /// not latch `eof` on the first short read.
    fn drain_proc_source(
        &mut self,
        procedure: PsObject,
        flate_above: bool,
        text_end: Option<TextEnd>,
    ) -> Result<Vec<u8>, PsError> {
        /// Cap on what one procedure data source may produce (64 MB).
        const MAX_PROC_BYTES: usize = 64 * 1024 * 1024;

        let mut data = Vec::new();
        loop {
            let depth_before = self.o_stack.len();
            self.exec_sync(procedure)?;

            if self.o_stack.len() <= depth_before {
                break;
            }
            let result = self.o_stack.peek(0)?;
            match result.value {
                PsValue::String { entity, start, len } => {
                    let bytes = self.strings.get(entity, start, len).to_vec();
                    self.o_stack.pop()?;
                    if bytes.is_empty() {
                        break; // end of data per PLRM
                    }
                    // The mark may straddle two strings, so look from a
                    // little before where this one starts.
                    let from = data.len().saturating_sub(1);
                    data.extend_from_slice(&bytes);
                    if flate_above && is_flate_stream_complete(&data) {
                        break;
                    }
                    if text_end.is_some_and(|end| end.is_in(&data, from)) {
                        break;
                    }
                    if data.len() >= MAX_PROC_BYTES {
                        break;
                    }
                }
                // Anything other than a string is treated as end of data.
                _ => break,
            }
        }
        Ok(data)
    }

    /// A graphics state as the interpreter starts one: PLRM's initial
    /// values, with [`default_rendering_intent`](Self::default_rendering_intent).
    pub fn initial_gstate(&self) -> GraphicsState {
        let mut gstate = GraphicsState::new();
        gstate.rendering_intent = self.default_rendering_intent.byte();
        gstate
    }

    /// Set [`default_rendering_intent`](Self::default_rendering_intent) and
    /// make it the current graphics state's intent. Call it before running
    /// a program: the current colour is not converted again.
    pub fn set_default_rendering_intent(
        &mut self,
        intent: stet_graphics::rendering_intent::RenderingIntent,
    ) {
        self.default_rendering_intent = intent;
        self.gstate.rendering_intent = intent.byte();
    }

    /// Create a new context with empty stacks and stores.
    /// Call `build_system_dict` afterward to populate operators.
    pub fn new() -> Self {
        let mut names = NameTable::new();
        let null_device_key = names.intern(b".NullDevice");

        let name_cache = NameCache {
            n_def: names.intern(b"def"),
            n_true: names.intern(b"true"),
            n_false: names.intern(b"false"),
            n_null: names.intern(b"null"),
            n_mark: names.intern(b"mark"),
            n_font_name: names.intern(b"FontName"),
            n_font_type: names.intern(b"FontType"),
            n_font_matrix: names.intern(b"FontMatrix"),
            n_font_bbox: names.intern(b"FontBBox"),
            n_encoding: names.intern(b"Encoding"),
            n_char_strings: names.intern(b"CharStrings"),
            n_private: names.intern(b"Private"),
            n_weight_vector: names.intern(b"WeightVector"),
            n_fid: names.intern(b"FID"),
            n_paint_type: names.intern(b"PaintType"),
            n_subrs: names.intern(b"Subrs"),
            n_len_iv: names.intern(b"lenIV"),
            n_notdef: names.intern(b".notdef"),
            n_metrics: names.intern(b"Metrics"),
            n_font_directory: names.intern(b"FontDirectory"),
            // Resource system
            n_find_resource: names.intern(b"FindResource"),
            n_define_resource: names.intern(b"DefineResource"),
            n_undef_resource: names.intern(b"UndefineResource"),
            n_resource_status: names.intern(b"ResourceStatus"),
            n_resource_for_all: names.intern(b"ResourceForAll"),
            n_category: names.intern(b"Category"),
            n_instance_type: names.intern(b"InstanceType"),
            n_resource_dir: names.intern(b"ResourceDir"),
            n_resource_ext: names.intern(b"ResourceExtension"),
            n_build_char: names.intern(b"BuildChar"),
            n_build_glyph: names.intern(b"BuildGlyph"),
            n_stroke_width: names.intern(b"StrokeWidth"),
            n_wmode: names.intern(b"WMode"),
        };

        let mut strings = DualStringStore::new();
        let mut dicts = DualDictStore::new();

        // Only systemdict is pre-allocated in Rust — it's needed to register native
        // operators. All other well-known dicts (globaldict, userdict, errordict, $error,
        // FontDirectory) are created by the init scripts in sysdict.ps.
        //
        // `allocate_at_level_zero` is correct here and only here: no `save` can be
        // outstanding during bootstrap, so `save_level = 0` / `created_after_save = 0`
        // is the truth rather than a mis-stamp, and these entities sit below every
        // future save's high-water mark. Everywhere else, use the VM-aware helpers in
        // `stet_ops::vm_ops`.
        let systemdict = dicts.allocate_with(400, b"systemdict", 0, true, 0);
        let globaldict = dicts.allocate_with(100, b"globaldict", 0, true, 0);
        let userdict = dicts.allocate_at_level_zero(200, b"userdict");
        let errordict = dicts.allocate_at_level_zero(50, b"errordict");
        let dollar_error = dicts.allocate_at_level_zero(20, b"$error");
        let font_directory = dicts.allocate_at_level_zero(50, b"FontDirectory");

        // Resource system dicts (global VM)
        let global_resources = dicts.allocate_with(20, b"GlobalResources", 0, true, 0);
        let local_resources = dicts.allocate_at_level_zero(20, b"LocalResources");
        let internaldict = dicts.allocate_at_level_zero(50, b"internaldict");
        let category_registry = dicts.allocate_with(30, b"CategoryRegistry", 0, true, 0);

        // Parameter dicts — pre-populate user_params with recognized keys.
        // setuserparams only updates existing keys; unknown keys are
        // ignored per PLRM.
        let user_params = dicts.allocate_at_level_zero(25, b"UserParams");
        for key_name in [
            "MaxDictStack",
            "MaxExecStack",
            "MaxOpStack",
            "MaxFontItem",
            "MaxFormItem",
            "MaxPatternItem",
            "MaxUPathItem",
            "MaxScreenItem",
            "MaxSuperScreen",
            "MinFontCompress",
            "MaxLocalVM",
            "VMReclaim",
            "VMThreshold",
            "UCacheBLimit",
        ] {
            dicts.put(
                user_params,
                DictKey::Name(names.intern(key_name.as_bytes())),
                PsObject::int(0),
            );
        }
        dicts.put(
            user_params,
            DictKey::Name(names.intern(b"JobName")),
            PsObject::string(strings.allocate_from_at_level_zero(b""), 0),
        );
        dicts.put(
            user_params,
            DictKey::Name(names.intern(b"ExecutionHistory")),
            PsObject::bool(false),
        );
        dicts.put(
            user_params,
            DictKey::Name(names.intern(b"ExecutionHistorySize")),
            PsObject::int(20),
        );
        dicts.put(
            user_params,
            DictKey::Name(names.intern(b"IdiomRecognition")),
            PsObject::bool(true),
        );
        dicts.put(
            user_params,
            DictKey::Name(names.intern(b"AccurateScreens")),
            PsObject::bool(false),
        );
        dicts.put(
            user_params,
            DictKey::Name(names.intern(b"HalftoneMode")),
            PsObject::int(0),
        );

        let system_params = dicts.allocate_at_level_zero(30, b"SystemParams");
        // Cache size limits (PLRM Table C.2 - system parameters)
        for (key, val) in [
            ("MaxFontCache", 67108864),
            ("MaxFormCache", 131072),
            ("MaxPatternCache", 131072),
            ("MaxUPathCache", 131072),
            ("MaxScreenStorage", 524288),
            ("MaxDisplayList", 2097152),
            ("MaxDisplayAndSourceList", 4194304),
            ("MaxSourceList", 2097152),
            ("MaxImageBuffer", 524288),
            ("MaxOutlineCache", 65536),
            ("MaxStoredScreenCache", 0),
            // Read-only current cache usage counters
            ("CurFontCache", 0),
            ("CurFormCache", 0),
            ("CurPatternCache", 0),
            ("CurUPathCache", 0),
            ("CurScreenStorage", 0),
            ("CurSourceList", 0),
            ("CurStoredScreenCache", 0),
            ("CurOutlineCache", 0),
            ("PageCount", 0),
            ("Revision", 1),
        ] {
            dicts.put(
                system_params,
                DictKey::Name(names.intern(key.as_bytes())),
                PsObject::int(val),
            );
        }
        let printer_name = b"stet";
        let printer_str = strings.allocate_from_at_level_zero(printer_name);
        dicts.put(
            system_params,
            DictKey::Name(names.intern(b"PrinterName")),
            PsObject::string(printer_str, printer_name.len() as u32),
        );
        // PLRM: RealFormat names the internal real representation.
        let real_format = b"IEEE";
        let realfmt_str = strings.allocate_from_at_level_zero(real_format);
        dicts.put(
            system_params,
            DictKey::Name(names.intern(b"RealFormat")),
            PsObject::string(realfmt_str, real_format.len() as u32),
        );
        let pw_str = strings.allocate_from_at_level_zero(b"0");
        dicts.put(
            system_params,
            DictKey::Name(names.intern(b"SystemParamsPassword")),
            PsObject::string(pw_str, 1),
        );
        let pw_str2 = strings.allocate_from_at_level_zero(b"0");
        dicts.put(
            system_params,
            DictKey::Name(names.intern(b"StartJobPassword")),
            PsObject::string(pw_str2, 1),
        );
        dicts.put(
            system_params,
            DictKey::Name(names.intern(b"LicenseID")),
            PsObject::int(0),
        );

        // Put self-referencing entries
        let sd_obj = PsObject::dict(systemdict);
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"systemdict")),
            sd_obj,
        );

        let ud_obj = PsObject::dict(userdict);
        dicts.put(systemdict, DictKey::Name(names.intern(b"userdict")), ud_obj);

        let gd_obj = PsObject::dict(globaldict);
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"globaldict")),
            gd_obj,
        );

        let ed_obj = PsObject::dict(errordict);
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"errordict")),
            ed_obj,
        );

        let de_obj = PsObject::dict(dollar_error);
        dicts.put(systemdict, DictKey::Name(names.intern(b"$error")), de_obj);

        let fd_obj = PsObject::dict(font_directory);
        dicts.put(
            systemdict,
            DictKey::Name(name_cache.n_font_directory),
            fd_obj,
        );

        // Register constants in systemdict
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"true")),
            PsObject::bool(true),
        );
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"false")),
            PsObject::bool(false),
        );
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"null")),
            PsObject::null(),
        );

        // mark — literal mark object
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"mark")),
            PsObject::mark(),
        );

        // [ is an alias for mark
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"[")),
            PsObject::mark(),
        );

        // << is a dict mark (distinct from [ mark so ] doesn't match it)
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"<<")),
            PsObject::dict_mark(),
        );

        // version and languagelevel
        dicts.put(
            systemdict,
            DictKey::Name(names.intern(b"languagelevel")),
            PsObject::int(3),
        );

        // Dictionary stack: systemdict, globaldict, userdict
        let d_stack = vec![systemdict, globaldict, userdict];

        Self {
            o_stack: Stack::new(500),
            e_stack: Stack::with_overflow(250, PsError::ExecStackOverflow),
            d_stack,
            strings,
            arrays: DualArrayStore::new(),
            dicts,
            names,
            files: FileStore::new(),
            loops: Vec::new(),
            operators: Vec::new(),
            systemdict,
            globaldict,
            userdict,
            errordict,
            dollar_error,
            rand_state: 1,
            current_source_line: 1,
            packing_mode: false,
            echo: false,
            name_cache,
            stdout: Box::new(std::io::stdout()),
            save_stack: SaveStack::new(),
            job_start_save_depth: 0,
            vm_alloc_mode: false,
            object_format: 0,
            current_operator: None,
            null_device_used: false,
            in_error_handler: false,
            initializing: true,
            allow_ps_resolution: false,
            exit_code: None,
            gstate: GraphicsState::new(),
            default_rendering_intent: Default::default(),
            gstate_stack: Vec::new(),
            gstate_store: Vec::new(),
            device: None,
            display_list: DisplayList::new(),
            group_stack: Vec::new(),
            save_group_depths: rustc_hash::FxHashMap::default(),
            mark_capture: None,
            save_gstate_depths: Vec::new(),
            ocg_registry: rustc_hash::FxHashMap::default(),
            next_ocg_id: 0,
            doc_structure: stet_graphics::document_structure::DocumentStructure::new(),
            capture_display_lists: None,
            display_list_sender: None,
            page_width: 612,
            page_height: 792,
            output_path: None,
            output_template: None,
            pages_emitted: 0,
            showpage_count: 0,
            page_count: 0,
            page_erase_fill: None,
            page_filter: None,
            device_factory: None,
            font_directory,
            font_resource_path: None,
            next_fid: 0,
            global_resources,
            local_resources,
            category_registry,
            resource_base_path: None,
            file_access: crate::file_access::FileAccess::Full,
            file_permits: crate::file_access::FilePermits::new(),
            user_params,
            system_params,
            internaldict,
            icc_cache: crate::icc::IccCache::new(),
            exec_sync_fn: None,
            restore_op: None,
            char_width: None,
            char_bbox: None,
            char_width_mode1: None,
            glyph_caches: rustc_hash::FxHashMap::default(),
            cmap_tables: rustc_hash::FxHashMap::default(),
            cid_glyphshow_fonts: rustc_hash::FxHashMap::default(),
            cshow_fonts: rustc_hash::FxHashMap::default(),
            cid_text_fonts: rustc_hash::FxHashMap::default(),
            cid_glyph_metrics: rustc_hash::FxHashMap::default(),
            font_snapshots: crate::font_snapshot::FontSnapshots::default(),
            char_cache_mode: None,
            cshow_pending_cid: None,
            type3_cid_glyphs: rustc_hash::FxHashMap::default(),
            glyph_vertical: false,
            composite_codes: std::collections::VecDeque::new(),
            cshow_pending_code: None,
            charpath_capture: None,
            pattern_store: Vec::new(),
            form_cache: rustc_hash::FxHashMap::default(),
            cie_decode_cache: rustc_hash::FxHashMap::default(),
            #[cfg(not(target_arch = "wasm32"))]
            start_time: Some(std::time::Instant::now()),
            #[cfg(target_arch = "wasm32")]
            start_time: None,
            dict_version: 0,
            name_resolve_cache: Vec::new(),
            interrupt_flag: None,
            exec_sync_depth: 0,
            in_pure_calls: false,
            sync_frames: crate::sync_frames::SyncFrames::new(),
            max_local_vm: DEFAULT_MAX_LOCAL_VM,
            max_page_size_points: DEFAULT_MAX_PAGE_SIZE_POINTS,
            keep_jpeg: false,
            program_max_vm: None,
            deadline: None,
            steps_to_deadline_check: DEADLINE_CHECK_INTERVAL,
            gstate_backups: Vec::new(),
            null_device_key,
            null_marks: DisplayList::new(),
            yield_after_showpage: false,
            text_extraction: stet_graphics::device::TextExtraction::Off,
            text_capture: None,
            text_suspended: 0,
            text_last_run: None,
        }
    }

    /// Create a context that captures stdout to a buffer (for testing).
    pub fn new_with_output(output: Box<dyn Write>) -> Self {
        let mut ctx = Self::new();
        ctx.stdout = output;
        ctx
    }

    // --- Dictionary stack operations ---

    /// Look up a name in the dictionary stack (top to bottom).
    #[inline]
    pub fn dict_load(&mut self, key: &DictKey) -> Option<PsObject> {
        // Fast path: check name resolution cache
        if let DictKey::Name(name_id) = key {
            let idx = name_id.0 as usize;
            if idx < self.name_resolve_cache.len() {
                let (ver, obj) = self.name_resolve_cache[idx];
                if ver == self.dict_version {
                    return Some(obj);
                }
            }
        }

        // Slow path: search dict stack
        for &dict_id in self.d_stack.iter().rev() {
            if let Some(val) = self.dicts.get(dict_id, key) {
                // Cache the result for Name keys
                if let DictKey::Name(name_id) = key {
                    let idx = name_id.0 as usize;
                    if idx >= self.name_resolve_cache.len() {
                        self.name_resolve_cache
                            .resize(idx + 64, (u64::MAX, PsObject::null()));
                    }
                    self.name_resolve_cache[idx] = (self.dict_version, val);
                }
                return Some(val);
            }
        }
        None
    }

    /// Invalidate the name resolution cache (call on begin/end/def).
    #[inline]
    pub fn invalidate_name_cache(&mut self) {
        self.dict_version = self.dict_version.wrapping_add(1);
    }

    /// Look up and return `(dict_entity, value)` pair.
    pub fn dict_where(&self, key: &DictKey) -> Option<(EntityId, PsObject)> {
        for &dict_id in self.d_stack.iter().rev() {
            if let Some(val) = self.dicts.get(dict_id, key) {
                return Some((dict_id, val));
            }
        }
        None
    }

    /// Store in current dict (top of d_stack).
    pub fn dict_def(&mut self, key: DictKey, value: PsObject) -> Result<(), PsError> {
        let current = *self.d_stack.last().ok_or(PsError::DictStackUnderflow)?;
        self.cow_check_dict(current);
        self.invalidate_name_cache();
        self.dicts.put(current, key, value);
        Ok(())
    }

    /// Store in first dict that contains key, or current dict if not found.
    pub fn dict_store(&mut self, key: DictKey, value: PsObject) -> Result<(), PsError> {
        self.invalidate_name_cache();
        for &dict_id in self.d_stack.iter().rev() {
            if self.dicts.known(dict_id, &key) {
                self.cow_check_dict(dict_id);
                self.dicts.put(dict_id, key, value);
                return Ok(());
            }
        }
        // Not found — store in current dict
        self.dict_def(key, value)
    }

    /// Convert a `PsObject` to a `DictKey`.
    pub fn make_dict_key(&mut self, obj: &PsObject) -> Result<DictKey, PsError> {
        match obj.value {
            PsValue::Name(id) => Ok(DictKey::Name(id)),
            PsValue::Int(v) => Ok(DictKey::Int(v)),
            PsValue::Real(v) => Ok(DictKey::Real(v.to_bits())),
            PsValue::Bool(v) => Ok(DictKey::Bool(v)),
            PsValue::String { entity, start, len } => {
                // Intern string as name — PostScript treats string and name
                // keys as equivalent in dict lookups.
                let bytes = self.strings.get(entity, start, len).to_vec();
                let name_id = self.names.intern(&bytes);
                Ok(DictKey::Name(name_id))
            }
            PsValue::Operator(op) => Ok(DictKey::Operator(op.0)),
            PsValue::Array { entity, start, len } | PsValue::PackedArray { entity, start, len } => {
                Ok(DictKey::Identity(entity.0, start, len))
            }
            PsValue::Dict(entity) => Ok(DictKey::Identity(entity.0, 0, 0)),
            PsValue::Null => Err(PsError::TypeCheck),
            _ => Err(PsError::TypeCheck),
        }
    }

    /// Allocate a new loop state, returning its EntityId.
    ///
    /// The states of loops that have ended are dropped from time to time (each
    /// time the store reaches a power of two from 1,024 up), so a program that
    /// runs a loop per call of a procedure called millions of times, such as
    /// ImageMagick's image data procedure with its `for` per pixel, does not
    /// keep every one of them.
    pub fn alloc_loop(&mut self, state: LoopState) -> EntityId {
        let n = self.loops.len();
        if n >= 1024 && n.is_power_of_two() {
            self.drop_ended_loops();
        }
        let id = EntityId(self.loops.len() as u32);
        self.loops.push(state);
        id
    }

    /// Drop the states of loops that have ended.
    ///
    /// A loop's state is reached only through its mark on the execution stack
    /// (`execstack` shows a mark as a string). A mark is pushed when its loop
    /// is allocated, and pushed back only right after it was popped, so the
    /// marks on the stack have rising ids from the bottom up and every state
    /// above the topmost mark's belongs to a loop that has ended.
    fn drop_ended_loops(&mut self) {
        let live = self
            .e_stack
            .as_slice()
            .iter()
            .rev()
            .find_map(|o| match o.value {
                PsValue::Loop(e) => Some(e.0 as usize + 1),
                _ => None,
            })
            .unwrap_or(0);
        self.loops.truncate(live);
    }

    /// Get a loop state by EntityId.
    pub fn get_loop(&self, entity: EntityId) -> &LoopState {
        &self.loops[entity.0 as usize]
    }

    /// Get a mutable loop state by EntityId.
    pub fn get_loop_mut(&mut self, entity: EntityId) -> &mut LoopState {
        &mut self.loops[entity.0 as usize]
    }

    /// Call `f` with each object an execution-stack entry keeps in use.
    ///
    /// Most entries are simply themselves. Two are not, because they stand
    /// for state kept outside the stack:
    ///
    /// - a procedure cursor ([`PsValue::ExecArray`]) is the procedure it is
    ///   running, reported as that array;
    /// - a loop mark ([`PsValue::Loop`]) is what its [`LoopState`] holds: the
    ///   loop's procedure, the object `forall` is walking, and the four
    ///   procedures of `pathforall`.
    ///
    /// PLRM 3e: `restore` raises `invalidrestore` if a stack holds a local
    /// composite newer than the save, and on Ghostscript these are all on the
    /// execution stack. So `restore`'s check and the debug sweep for dangling
    /// references both go through this one walk, and cannot disagree about
    /// what is in use.
    pub fn exec_entry_refs(&self, obj: &PsObject, mut f: impl FnMut(PsObject)) {
        match obj.value {
            PsValue::ExecArray {
                entity, start, len, ..
            } => f(PsObject {
                value: PsValue::Array { entity, start, len },
                flags: obj.flags,
            }),
            PsValue::Loop(id) => {
                let state = self.get_loop(id);
                if let Some(procs) = state.path_procs {
                    // `pathforall` keeps its procedures here; its
                    // `proc_entity` is a placeholder.
                    procs.into_iter().for_each(&mut f);
                } else {
                    f(PsObject {
                        value: PsValue::Array {
                            entity: state.proc_entity,
                            start: state.proc_start,
                            len: state.proc_len,
                        },
                        flags: ObjFlags::literal_composite(),
                    });
                }
                f(state.source);
            }
            _ => f(*obj),
        }
    }

    /// Return the display list paint operators should currently append to.
    ///
    /// While the null device is current, a list of marks that go nowhere
    /// ([`Self::null_device_active`]), unless it is the device a capture
    /// began under ([`Self::capture_marks`]). While a transparency group is
    /// active (`group_stack` non-empty), the topmost frame's display list.
    /// Otherwise the page-level `display_list`, which during a capture is
    /// the capture's. Every paint-emitting operator must route through this
    /// helper to keep group capture, pattern and form capture, and the null
    /// device correct.
    #[inline]
    pub fn current_display_list_mut(&mut self) -> &mut DisplayList {
        if self.marks_discarded() {
            &mut self.null_marks
        } else if let Some(frame) = self.group_stack.last_mut() {
            &mut frame.display_list
        } else {
            &mut self.display_list
        }
    }

    /// Read-only counterpart to [`Self::current_display_list_mut`].
    #[inline]
    pub fn current_display_list(&self) -> &DisplayList {
        if self.marks_discarded() {
            &self.null_marks
        } else if let Some(frame) = self.group_stack.last() {
            &frame.display_list
        } else {
            &self.display_list
        }
    }

    /// Whether marks made now go nowhere: the null device is current, and
    /// is not the one a capture in progress began under. A pattern cell or
    /// form made under the null device is still drawn where it is used.
    #[inline]
    fn marks_discarded(&self) -> bool {
        self.null_device_active()
            && self
                .mark_capture
                .is_none_or(|c| c.page_device != self.gstate.page_device)
    }

    /// The transparency-group nesting depth, counting the groups a capture
    /// in progress has set aside ([`Self::capture_marks`]), so that a
    /// `save` and a `restore` on either side of a capture agree.
    pub fn group_depth(&self) -> usize {
        self.group_stack.len() + self.mark_capture.map_or(0, |c| c.groups_set_aside)
    }

    /// Run `paint` with its marks captured in a list of their own, for a
    /// pattern cell or a form: what PLRM calls the "special device"
    /// `makepattern` gives a PaintProc. Returns the captured marks with
    /// `paint`'s result.
    ///
    /// The marks are the cell's or form's alone, wherever the capture is
    /// made. An open transparency group is set aside, so they do not go
    /// into it, and `paint` can neither close it nor `grestore` past its
    /// floor; a group `paint` opens and leaves open is dropped with its
    /// marks. The null device current at the start is not this capture's,
    /// so a pattern or form first painted under it is not left empty for
    /// the rest of the job; a `nulldevice` that `paint` runs is honoured. A
    /// Type 3 `charpath` in progress does not take `paint`'s paths either.
    pub fn capture_marks<R>(&mut self, paint: impl FnOnce(&mut Self) -> R) -> (DisplayList, R) {
        let enclosing = self.mark_capture.replace(MarkCapture {
            page_device: self.gstate.page_device,
            groups_set_aside: self.group_depth(),
        });
        let page = std::mem::take(&mut self.display_list);
        let groups = std::mem::take(&mut self.group_stack);
        let charpath = self.charpath_capture.take();

        let result = paint(self);

        self.charpath_capture = charpath;
        self.group_stack = groups;
        self.mark_capture = enclosing;
        (std::mem::replace(&mut self.display_list, page), result)
    }

    /// Whether the null device is current: the graphics state's page device
    /// is the one `nulldevice` installs, which produces no output. Follows
    /// the graphics state, so `grestore`, `restore` and `setgstate` leave it
    /// as they reinstate a page device.
    #[inline]
    pub fn null_device_active(&self) -> bool {
        self.gstate.page_device.is_some_and(|pd| {
            self.dicts
                .get(pd, &DictKey::Name(self.null_device_key))
                .is_some_and(|o| matches!(o.value, PsValue::Bool(true)))
        })
    }

    /// Drop the marks made under the null device. Call where a page would
    /// be sent, and when the null device stops being current.
    pub fn discard_null_marks(&mut self) {
        self.null_marks.clear();
    }

    /// Take the display list, optionally capturing a clone for viewport re-rendering.
    ///
    /// This replaces `std::mem::take(&mut ctx.display_list)` at showpage/copypage
    /// call sites. When `capture_display_lists` is active, a clone is saved
    /// along with the current page DPI from the pagedevice HWResolution.
    pub fn take_display_list(&mut self) -> DisplayList {
        // When nothing else reads the list, the capture takes the list itself
        // rather than a copy, and the device gets an empty one.
        let move_into_capture = self.capture_display_lists.is_some()
            && self.display_list_sender.is_none()
            && self
                .device
                .as_ref()
                .is_some_and(|d| !d.reads_display_list());
        if self.capture_display_lists.is_some() {
            let dpi = self.current_page_dpi();
            let list = if move_into_capture {
                let mut list = std::mem::take(&mut self.display_list);
                list.shrink_to_fit();
                list
            } else {
                self.display_list.clone()
            };
            if let Some(ref mut captures) = self.capture_display_lists {
                captures.push((list, dpi));
            }
        }
        if let Some(ref sender) = self.display_list_sender {
            let dpi = self.current_page_dpi();
            // Use the device's actual page size (device pixels), not
            // self.page_width/page_height which are point values.
            let (w, h) = self
                .device
                .as_ref()
                .map(|d| d.page_size())
                .unwrap_or((self.page_width, self.page_height));
            // PS interpreter output: no PDF-specific CMYK profile in play, so
            // the viewer uses its CLI-level default. PDF/X proofing is a
            // PDF-only concept; PostScript always sends `false`.
            let _ = sender.send((self.display_list.clone(), dpi, w, h, None, false));
        }
        // Page-boundary yield: once the display list for this page has been
        // captured (above), signal the eval loop to return so the caller can
        // hand the page off to a renderer before interpreting the next one.
        if self.yield_after_showpage
            && let Some(ref flag) = self.interrupt_flag
        {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        std::mem::take(&mut self.display_list)
    }

    /// Read the current page DPI from the pagedevice HWResolution, defaulting to 72.
    pub fn current_page_dpi(&self) -> f64 {
        use crate::dict::DictKey;
        if let Some(pd) = self.gstate.page_device
            && let Some(name_id) = self.names.find(b"HWResolution")
            && let Some(obj) = self.dicts.get(pd, &DictKey::Name(name_id))
            && let PsValue::Array { entity, .. } = obj.value
        {
            let first = self.arrays.get_element(entity, 0);
            return match first.value {
                PsValue::Real(r) => r,
                PsValue::Int(i) => i as f64,
                _ => 72.0,
            };
        }
        72.0
    }

    // --- VM save/restore ---

    /// Perform a `save`: snapshot the current VM state.
    /// Returns a Save PsObject.
    /// Current high-water marks of local VM, for reclamation on restore.
    fn vm_marks(&self) -> crate::save_stack::VmMarks {
        crate::save_stack::VmMarks {
            string_data: self.strings.local.data_len(),
            string_entities: self.strings.local.entities.len(),
            array_data: self.arrays.local.allocated_objects(),
            array_entities: self.arrays.local.entities.len(),
            dict_slots: self.dicts.local.dict_slots(),
            dict_entities: self.dicts.local.entities.len(),
            files: self.files.len(),
        }
    }

    pub fn vm_save(&mut self) -> PsObject {
        let d_depth = self.d_stack.len();
        let gstate_snapshot = self.gstate.clone();
        let marks = self.vm_marks();
        let (_level, save_id) = self.save_stack.save(crate::save_stack::SaveSnapshot {
            d_stack_depth: d_depth,
            packing_mode: self.packing_mode,
            vm_alloc_mode: self.vm_alloc_mode,
            object_format: self.object_format,
            gstate: gstate_snapshot,
            gstate_stack: Vec::new(),
            gstate_store_len: self.gstate_store.len(),
            marks,
        });

        self.save_gstate_depths
            .push((save_id, self.gstate_stack.len()));

        // Implicit gsave: push current gstate marked as save-created (per PLRM).
        // grestoreall stops at this entry; grestore skips it.
        self.gstate_stack.push(crate::graphics_state::GstateEntry {
            state: self.gstate.clone(),
            saved_by_save: true,
        });

        PsObject {
            value: PsValue::Save(SaveLevel(save_id)),
            flags: crate::object::ObjFlags::literal(),
        }
    }

    /// Perform a `restore`: revert VM to the given save state.
    pub fn vm_restore(&mut self, save_id: u32) -> Result<(), PsError> {
        // Validate save_id
        if !self.save_stack.is_valid(save_id) {
            return Err(PsError::InvalidRestore);
        }

        // Copy the fonts shown since the last restore before this one changes
        // them: it may reclaim them, or revert glyphs added to them.
        self.freeze_shown_fonts();
        self.restore_levels(save_id)
    }

    /// [`Self::vm_restore`] for a save the interpreter made itself, around
    /// procedures it calls many times that the PLRM requires to be pure
    /// functions, to free what they allocated.
    ///
    /// It copies the fonts shown so far only if the restore can change one:
    /// if something older than the save was written to, which the restore
    /// reverts, or a font shown since the save is newer than it, which the
    /// restore reclaims. A restore that does neither leaves every font as
    /// it was, and copying them anyway would close their instances early:
    /// text shown after it opens a new one, and PDF output ends its text
    /// object where the instance changes, so a line of text set either side
    /// of a colour space was split in two.
    pub fn vm_restore_after_pure_calls(&mut self, save_id: u32) -> Result<(), PsError> {
        if !self.save_stack.is_valid(save_id) {
            return Err(PsError::InvalidRestore);
        }
        if self.restore_can_change_fonts(save_id) {
            self.freeze_shown_fonts();
        }
        self.restore_levels(save_id)
    }

    /// Copy the fonts shown since the last restore out of the VM
    /// ([`FontSnapshots::freeze_live`](crate::font_snapshot::FontSnapshots::freeze_live)).
    fn freeze_shown_fonts(&mut self) {
        let mut font_snapshots = std::mem::take(&mut self.font_snapshots);
        font_snapshots.freeze_live(self);
        self.font_snapshots = font_snapshots;
    }

    /// Whether restoring to `save_id` can change a font that has been shown:
    /// whether anything older than the save has been written to since, or a
    /// font shown since the last restore is a local dictionary made after
    /// the save.
    fn restore_can_change_fonts(&self, save_id: u32) -> bool {
        let levels = self.save_stack.levels_ref();
        let Some(target) = levels.iter().find(|l| l.save_id == save_id) else {
            return true;
        };
        levels
            .iter()
            .filter(|l| l.save_id >= save_id)
            .any(|l| !l.records.is_empty())
            || self
                .font_snapshots
                .shows_local_font_from(target.marks.dict_entities)
    }

    /// The work of [`Self::vm_restore`] once the fonts are copied.
    fn restore_levels(&mut self, save_id: u32) -> Result<(), PsError> {
        // Per PLRM: "restore can reset VM to the state represented by any
        // save object that is still valid, not necessarily the one produced
        // by the most recent save."  Pop the target level AND all newer
        // levels, undoing COW records from newest to target.
        let levels = self
            .save_stack
            .restore_to(save_id)
            .ok_or(PsError::InvalidRestore)?;

        // Undo COW records from newest level to oldest (reverse order).
        // Each level's records are also processed in reverse.
        // After swapping offsets, reset save_level to 0 so future COW
        // checks at the same save level don't incorrectly skip the backup.
        for level in levels.iter().rev() {
            for record in level.records.iter().rev() {
                match record.store_type {
                    StoreType::String => {
                        self.strings.swap_offsets(record.src, record.copy);
                        self.strings.entity_meta_mut(record.src).save_level = 0;
                    }
                    StoreType::Array => {
                        self.arrays.swap_offsets(record.src, record.copy);
                        self.arrays.entity_meta_mut(record.src).save_level = 0;
                    }
                    StoreType::Dict => {
                        self.dicts.swap_offsets(record.src, record.copy);
                        self.dicts.entity_meta_mut(record.src).save_level = 0;
                    }
                }
            }
        }

        // Restore context parameters from the TARGET save level (first in vec)
        let target = &levels[0];
        self.packing_mode = target.packing_mode;
        self.vm_alloc_mode = target.vm_alloc_mode;
        self.object_format = target.object_format;

        // Restore the graphics state from the target level, and cut the
        // stack back to where it was before the save pushed its own entry:
        // PLRM's `grestoreall`, then removing the save's entry.
        self.gstate = target.gstate.clone();
        if let Some(i) = self
            .save_gstate_depths
            .iter()
            .position(|&(id, _)| id == save_id)
        {
            self.gstate_stack.truncate(self.save_gstate_depths[i].1);
            self.save_gstate_depths.truncate(i);
        }

        // Put back the gstate objects written since the save. The backups of
        // every level being restored are the newest ones; undoing them newest
        // first leaves each object as the oldest backup has it — its state at
        // the save.
        while let Some(backup) = self.gstate_backups.pop_if(|b| b.save_id >= save_id) {
            self.gstate_store[backup.index] = backup.state;
        }

        // Reclaim gstate objects created after the save. `check_invalidrestore`
        // has already refused the restore if any of them is still reachable, so
        // truncating here can only drop slots nothing can name.
        self.gstate_store.truncate(target.gstate_store_len);

        // The dictionary stack is left as it is: "restore does not alter the
        // contents of the operand, dictionary, or execution stack" (PLRM
        // `restore`). A dictionary on it newer than the save has already
        // made `check_invalidrestore` refuse the restore, so what remains is
        // older and survives it.

        // Reclaim everything the restored levels allocated in local VM.
        //
        // Safe by the same PLRM 3.7.3.2 rule `check_invalidrestore` enforces:
        // nothing reachable may still refer to a composite created after the
        // save. The COW swaps above are what make it hold for pre-save objects
        // that were mutated -- `cow_copy` leaves the surviving data at its
        // original offset, below the mark, and parks the discarded mutated copy
        // above it. Global VM is untouched by save/restore, so only local
        // stores are truncated.
        let marks = target.marks;

        // EntityIds become reusable the moment the tables shrink, so anything
        // keyed by one has to be dropped first -- otherwise a future entity
        // reusing the index would hit a stale entry belonging to a dead object.
        // The caches below are keyed by dict entities.
        let dict_mark = marks.dict_entities;
        let live_dict = |e: &EntityId| e.is_global() || e.raw_index() < dict_mark;
        self.glyph_caches.retain(|entity, _| live_dict(entity));
        self.type3_cid_glyphs
            .retain(|(entity, _), _| live_dict(entity));
        self.cmap_tables.retain(|entity, _| live_dict(entity));
        self.cid_glyphshow_fonts.retain(|cidfont, font| {
            live_dict(cidfont) && matches!(font.value, PsValue::Dict(e) if live_dict(&e))
        });
        self.cshow_fonts.retain(|(root, _), font| {
            live_dict(root) && matches!(font.value, PsValue::Dict(e) if live_dict(&e))
        });
        self.cid_text_fonts.retain(|(root, _), font| {
            live_dict(root) && matches!(font.value, PsValue::Dict(e) if live_dict(&e))
        });
        self.form_cache.retain(|entity, _| live_dict(entity));
        self.cid_glyph_metrics
            .retain(|(cidfont, _), _| live_dict(cidfont));

        self.strings
            .local
            .truncate_to(marks.string_data, marks.string_entities);
        self.arrays
            .local
            .truncate_to(marks.array_data, marks.array_entities);
        self.dicts
            .local
            .truncate_to(marks.dict_slots, marks.dict_entities);

        self.invalidate_name_cache();
        self.close_restored_proc_sources();
        self.files.reclaim(marks.files);
        self.debug_assert_no_dangling_refs();
        Ok(())
    }

    /// Place a file the `FileStore` just made in VM: global or local by
    /// `currentglobal`, stamped with the current save, as the allocation
    /// helpers do for the other composites. Returns its id, which carries the
    /// VM as the other stores' ids do — what `gcheck`, the PLRM 3.7.2 checks
    /// and `restore` read.
    ///
    /// Every file object stet hands to PostScript goes through here. A file
    /// that skipped it would be local and unstamped, so the `restore` of an
    /// enclosing save would close it.
    pub fn adopt_file(&mut self, entity: EntityId) -> EntityId {
        self.adopt_file_in(entity, self.vm_alloc_mode)
    }

    /// [`Self::adopt_file`] into an explicitly chosen VM — for a filter,
    /// which is local whatever `currentglobal` says when its source is: a
    /// global filter would refer to a local file (PLRM 3.7.2), and
    /// Ghostscript makes it local too.
    pub fn adopt_file_in(&mut self, entity: EntityId, global: bool) -> EntityId {
        let save_id = self.save_stack.last_save_id();
        self.files.adopt(entity, global, save_id)
    }

    /// Close any procedure data source whose procedure the restore just
    /// reclaimed.
    ///
    /// `filter` may be handed a procedure and the resulting file read only
    /// later; if a `restore` falls in between, the procedure's array is gone.
    /// PLRM 3.7.3 has `restore` close files opened since the `save`, which is
    /// precisely the right outcome — a subsequent read reports end-of-file
    /// rather than following a retired entity id.
    fn close_restored_proc_sources(&mut self) {
        for (entity, proc) in self.files.pending_proc_handles() {
            if !self.entity_is_live(&proc) {
                self.files.close_pending_proc(entity);
            }
        }
    }

    /// Does `obj`'s composite still exist, or did a `restore` retire it?
    fn entity_is_live(&self, obj: &PsObject) -> bool {
        match obj.value {
            PsValue::Array { entity, .. } | PsValue::PackedArray { entity, .. } => {
                let len = if entity.is_global() {
                    self.arrays.global.entities.len()
                } else {
                    self.arrays.local.entities.len()
                };
                entity.raw_index() < len
            }
            _ => true,
        }
    }

    /// Panic if anything that survived a `restore` names storage the restore
    /// released.
    ///
    /// Reclaiming local VM means retiring entity ids, and an id that outlives
    /// its storage is a use-after-free that surfaces as a panic deep in an
    /// unrelated operator. `check_invalidrestore` is supposed to prevent it by
    /// raising `invalidrestore` first, but it only scans the operand,
    /// execution, and dictionary stacks — the graphics state, `gstate_store`,
    /// and the entity-keyed caches are not covered. This turns the gap from an
    /// argument into something every debug-build test run checks.
    ///
    /// Debug builds only: the sweep is O(size of VM), far too expensive for
    /// release. Run the PS suite or a corpus sweep under a debug build when
    /// touching anything that holds an `EntityId` across a `restore` — the
    /// release build compiles this out entirely.
    #[inline]
    fn debug_assert_no_dangling_refs(&self) {
        #[cfg(debug_assertions)]
        {
            let dangling = crate::vm_audit::audit_dangling_refs(self);
            assert!(
                dangling.is_empty(),
                "restore left {} dangling reference(s):\n  {}",
                dangling.len(),
                dangling
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join("\n  ")
            );
        }
    }

    // --- COW check methods ---

    /// Check if a string entity needs COW before mutation.
    /// If yes, creates a backup copy and records it.
    pub fn cow_check_string(&mut self, entity: EntityId) {
        let current_level = self.save_stack.current_level();
        if current_level == 0 {
            return; // No save active
        }

        if entity.is_global() {
            return; // Global entities skip local COW
        }
        let meta = self.strings.entity_meta(entity);
        if meta.save_level >= current_level {
            return; // Already copied at this level
        }

        // Perform COW copy
        let copy_id = self.strings.cow_copy(entity);
        self.strings.entity_meta_mut(entity).save_level = current_level;

        self.save_stack.add_record(SaveRecord {
            src: entity,
            copy: copy_id,
            store_type: StoreType::String,
        });
    }

    /// Check if an array entity needs COW before mutation.
    pub fn cow_check_array(&mut self, entity: EntityId) {
        let current_level = self.save_stack.current_level();
        if current_level == 0 {
            return;
        }

        if entity.is_global() {
            return;
        }
        let meta = self.arrays.entity_meta(entity);
        if meta.save_level >= current_level {
            return;
        }

        let copy_id = self.arrays.cow_copy(entity);
        self.arrays.entity_meta_mut(entity).save_level = current_level;

        self.save_stack.add_record(SaveRecord {
            src: entity,
            copy: copy_id,
            store_type: StoreType::Array,
        });
    }

    /// Check if a dict entity needs COW before mutation.
    /// Store into a dictionary, copy-on-writing it first.
    ///
    /// Prefer this over a bare `ctx.dicts.put` for any write into a dictionary
    /// the current operation did not itself allocate — `FontDirectory`, the
    /// resource dictionaries, `userdict`, a caller-supplied dict. Writing
    /// straight through bypasses save/restore: if the dictionary predates the
    /// current `save`, no backup is taken and `restore` will not revert the
    /// entry. That leaves the dictionary holding a value the restore released.
    ///
    /// [`cow_check_dict`](Self::cow_check_dict) is cheap and idempotent — it
    /// returns immediately at save level 0, for global entities, and for
    /// dictionaries already copied at this level — so there is no reason to
    /// skip it when in doubt.
    pub fn dict_put_cow(&mut self, entity: EntityId, key: DictKey, value: PsObject) {
        self.cow_check_dict(entity);
        self.dicts.put(entity, key, value);
    }

    pub fn cow_check_dict(&mut self, entity: EntityId) {
        let current_level = self.save_stack.current_level();
        if current_level == 0 {
            return;
        }

        if entity.is_global() {
            return;
        }
        let meta = self.dicts.entity_meta(entity);
        if meta.save_level >= current_level {
            return;
        }

        let copy_id = self.dicts.cow_copy(entity);
        self.dicts.entity_meta_mut(entity).save_level = current_level;

        self.save_stack.add_record(SaveRecord {
            src: entity,
            copy: copy_id,
            store_type: StoreType::Dict,
        });
    }

    /// Replace the state of the `gstate` object at `index` (`currentgstate`,
    /// `copy`), first backing up what it held if it predates the current
    /// `save`, so that `restore` reverts the write (PLRM 3.7.3) — what
    /// [`cow_check_dict`](Self::cow_check_dict) does for a dictionary. A
    /// `gstate` made since the save needs none: `restore` reclaims it.
    pub fn set_gstate_object(&mut self, index: usize, state: GraphicsState) {
        if let Some(level) = self.save_stack.levels_ref().last()
            && index < level.gstate_store_len
            && !self
                .gstate_backups
                .iter()
                .rev()
                .take_while(|b| b.save_id == level.save_id)
                .any(|b| b.index == index)
        {
            self.gstate_backups.push(GstateBackup {
                save_id: level.save_id,
                index,
                state: self.gstate_store[index].clone(),
            });
        }
        self.gstate_store[index] = state;
    }

    // --- Token conversion ---

    /// Convert a tokenizer token into a PsObject.
    pub fn token_to_object(&mut self, token: crate::tokenizer::Token) -> Result<PsObject, PsError> {
        use crate::tokenizer::Token;
        match token {
            Token::Int(v) => Ok(PsObject::int(v)),
            Token::Real(v) => Ok(PsObject::real(v)),
            Token::String(bytes) => {
                let save_level = self.save_stack.current_level();
                let global = self.vm_alloc_mode;
                let created = self.save_stack.last_save_id();
                let entity = self
                    .strings
                    .allocate_with(bytes.len(), save_level, global, created);
                self.strings
                    .get_mut(entity, 0, bytes.len() as u32)
                    .copy_from_slice(&bytes);
                let mut obj = PsObject::string(entity, bytes.len() as u32);
                if global {
                    obj.flags = ObjFlags::new(ObjFlags::ACCESS_UNLIMITED, false, true, true);
                }
                Ok(obj)
            }
            Token::Name(bytes, is_exec) => {
                let id = self.names.intern(&bytes);
                if is_exec {
                    Ok(PsObject::name_exec(id))
                } else {
                    Ok(PsObject::name_lit(id))
                }
            }
            Token::LiteralName(bytes) => {
                let id = self.names.intern(&bytes);
                Ok(PsObject::name_lit(id))
            }
            Token::ImmediateName(bytes) => {
                let id = self.names.intern(&bytes);
                let key = DictKey::Name(id);
                self.dict_load(&key).ok_or(PsError::Undefined)
            }
            Token::ArrayBegin => {
                let id = self.names.intern(b"[");
                Ok(PsObject::name_exec(id))
            }
            Token::ArrayEnd => {
                let id = self.names.intern(b"]");
                Ok(PsObject::name_exec(id))
            }
            Token::DictBegin => {
                let id = self.names.intern(b"<<");
                Ok(PsObject::name_exec(id))
            }
            Token::DictEnd => {
                let id = self.names.intern(b">>");
                Ok(PsObject::name_exec(id))
            }
            Token::ProcBegin | Token::ProcEnd | Token::Eof | Token::BinaryTokenByte(_) => {
                Err(PsError::SyntaxError)
            }
        }
    }

    /// Reset local VM stores (for job boundary cleanup).
    /// Full implementation deferred until job server loop is built.
    pub fn reset_local_vm(&mut self) {
        self.strings.reset_local();
        self.arrays.reset_local();
        self.dicts.reset_local();
    }
}

impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deadline_that_has_passed_fails_every_check() {
        let mut ctx = Context::new();
        ctx.set_timeout(Some(std::time::Duration::ZERO));
        let first = (1..=DEADLINE_CHECK_INTERVAL)
            .find(|_| ctx.check_deadline().is_err())
            .expect("the deadline is noticed within one interval");
        assert_eq!(first, DEADLINE_CHECK_INTERVAL);
        for _ in 0..10 {
            assert_eq!(ctx.check_deadline(), Err(PsError::Timeout));
        }
        ctx.set_timeout(None);
        assert_eq!(ctx.check_deadline(), Ok(()));
    }

    #[test]
    fn test_context_creation() {
        let ctx = Context::new();
        assert!(ctx.o_stack.is_empty());
        assert!(ctx.e_stack.is_empty());
        assert_eq!(ctx.d_stack.len(), 3); // systemdict, globaldict, userdict
    }

    #[test]
    fn test_dict_def_and_load() {
        let mut ctx = Context::new();
        let key = DictKey::Name(ctx.names.intern(b"foo"));
        ctx.dict_def(key.clone(), PsObject::int(42)).unwrap();

        let val = ctx.dict_load(&key).unwrap();
        assert_eq!(val.as_i32(), Some(42));
    }

    #[test]
    fn test_dict_where() {
        let mut ctx = Context::new();
        let key = DictKey::Name(ctx.names.intern(b"true"));
        let result = ctx.dict_where(&key);
        assert!(result.is_some());
        let (dict_id, val) = result.unwrap();
        assert_eq!(dict_id, ctx.systemdict);
        assert!(matches!(val.value, PsValue::Bool(true)));
    }

    #[test]
    fn test_dict_store_existing() {
        let mut ctx = Context::new();
        let key = DictKey::Name(ctx.names.intern(b"myvar"));

        // Define in userdict
        ctx.dict_def(key.clone(), PsObject::int(1)).unwrap();

        // Store should update the existing entry in userdict
        ctx.dict_store(key.clone(), PsObject::int(2)).unwrap();

        let val = ctx.dict_load(&key).unwrap();
        assert_eq!(val.as_i32(), Some(2));
    }

    /// `save` records the gstate stack's length rather than a copy, and
    /// `restore` cuts the stack back to it: the save's own entry and
    /// everything above go, and what was below stays, at every level of a
    /// nest restored out of order.
    #[test]
    fn restore_cuts_the_gstate_stack_back_to_its_save() {
        fn gsave(ctx: &mut Context, width: f64) {
            ctx.gstate.line_width = width;
            ctx.gstate_stack.push(crate::graphics_state::GstateEntry {
                state: ctx.gstate.clone(),
                saved_by_save: false,
            });
        }
        fn id(save: PsObject) -> u32 {
            match save.value {
                PsValue::Save(SaveLevel(id)) => id,
                _ => panic!("expected a save"),
            }
        }
        let widths = |ctx: &Context| -> Vec<f64> {
            ctx.gstate_stack
                .iter()
                .map(|e| e.state.line_width)
                .collect()
        };

        let mut ctx = Context::new();
        gsave(&mut ctx, 1.0);
        let outer = id(ctx.vm_save());
        gsave(&mut ctx, 2.0);
        let middle = id(ctx.vm_save());
        gsave(&mut ctx, 3.0);
        let _inner = id(ctx.vm_save());
        gsave(&mut ctx, 4.0);
        assert_eq!(ctx.gstate_stack.len(), 7);
        assert!(
            ctx.save_stack
                .levels_ref()
                .iter()
                .all(|l| l.gstate_stack.is_empty()),
            "a save copied the gstate stack"
        );

        // Restoring the middle save also ends the inner one. Left: the first
        // gsave, the outer save's own entry, and the second gsave.
        ctx.vm_restore(middle).unwrap();
        assert_eq!(widths(&ctx), [1.0, 1.0, 2.0]);
        assert_eq!(ctx.gstate.line_width, 2.0);

        gsave(&mut ctx, 5.0);
        ctx.vm_restore(outer).unwrap();
        assert_eq!(widths(&ctx), [1.0]);
        assert_eq!(ctx.gstate.line_width, 1.0);
        assert!(ctx.save_gstate_depths.is_empty());
    }

    #[test]
    fn test_save_restore_basic() {
        let mut ctx = Context::new();
        let key = DictKey::Name(ctx.names.intern(b"testvar"));

        // Define before save
        ctx.dict_def(key.clone(), PsObject::int(1)).unwrap();

        // Save
        let save_obj = ctx.vm_save();
        let save_id = match save_obj.value {
            PsValue::Save(SaveLevel(id)) => id,
            _ => panic!("Expected Save"),
        };

        // Modify after save
        ctx.dict_def(key.clone(), PsObject::int(2)).unwrap();
        assert_eq!(ctx.dict_load(&key).unwrap().as_i32(), Some(2));

        // Restore
        ctx.vm_restore(save_id).unwrap();
        assert_eq!(ctx.dict_load(&key).unwrap().as_i32(), Some(1));
    }

    #[test]
    fn test_save_restore_string() {
        let mut ctx = Context::new();

        let entity = ctx.strings.allocate_from_at_level_zero(b"hello");

        // Save
        let save_obj = ctx.vm_save();
        let save_id = match save_obj.value {
            PsValue::Save(SaveLevel(id)) => id,
            _ => panic!("Expected Save"),
        };

        // Modify after save
        ctx.cow_check_string(entity);
        ctx.strings.put_byte(entity, 0, b'H');
        assert_eq!(ctx.strings.get(entity, 0, 5), b"Hello");

        // Restore
        ctx.vm_restore(save_id).unwrap();
        assert_eq!(ctx.strings.get(entity, 0, 5), b"hello");
    }

    #[test]
    fn test_save_restore_array() {
        let mut ctx = Context::new();

        let items = [PsObject::int(1), PsObject::int(2), PsObject::int(3)];
        let entity = ctx.arrays.allocate_from_at_level_zero(&items);

        let save_obj = ctx.vm_save();
        let save_id = match save_obj.value {
            PsValue::Save(SaveLevel(id)) => id,
            _ => panic!("Expected Save"),
        };

        ctx.cow_check_array(entity);
        ctx.arrays.set_element(entity, 1, PsObject::int(99));
        assert_eq!(ctx.arrays.get_element(entity, 1).as_i32(), Some(99));

        ctx.vm_restore(save_id).unwrap();
        assert_eq!(ctx.arrays.get_element(entity, 1).as_i32(), Some(2));
    }

    #[test]
    fn test_invalid_restore() {
        let mut ctx = Context::new();
        // Restore without save
        assert_eq!(ctx.vm_restore(999), Err(PsError::InvalidRestore));
    }

    /// The debug-build guard has to actually fire, or it is decoration.
    ///
    /// Planted in `userdict` rather than in one of the entity-keyed caches:
    /// `userdict` predates the save, so it survives the restore, and writing
    /// to it without copy-on-write leaves the reference behind with no backup
    /// to revert. That is the shape of the bug class fixed in 04ddc25, and it
    /// is a path no amount of cache purging can cover.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "dangling reference")]
    fn vm_restore_rejects_a_dangling_reference() {
        let mut ctx = Context::new();
        let save_obj = ctx.vm_save();
        let save_id = match save_obj.value {
            PsValue::Save(SaveLevel(id)) => id,
            _ => panic!("Expected Save"),
        };
        let retired = EntityId(ctx.dicts.local.entities.len() as u32);
        let key = DictKey::Name(ctx.names.intern(b"stale"));
        ctx.dicts.put(ctx.userdict, key, PsObject::dict(retired));
        let _ = ctx.vm_restore(save_id);
    }

    /// `gstate` objects index `gstate_store`, which `restore` now rewinds to
    /// its length at save time.
    #[test]
    fn restore_rewinds_gstate_store() {
        let mut ctx = Context::new();
        ctx.gstate_store.push(ctx.gstate.clone());
        let save_obj = ctx.vm_save();
        let save_id = match save_obj.value {
            PsValue::Save(SaveLevel(id)) => id,
            _ => panic!("Expected Save"),
        };
        ctx.gstate_store.push(ctx.gstate.clone());
        assert_eq!(ctx.gstate_store.len(), 2);
        ctx.vm_restore(save_id).unwrap();
        assert_eq!(ctx.gstate_store.len(), 1);
    }
}
