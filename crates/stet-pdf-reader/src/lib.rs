// stet-pdf-reader
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! PDF parser, page navigator, and content stream interpreter.
//!
//! `stet-pdf-reader` is a self-contained PDF reader: it opens a PDF, walks
//! its object graph, and interprets each page's content stream into a
//! `stet_graphics::display_list::DisplayList` that any downstream consumer
//! (rasterizer, PDF writer, custom output device) can render.
//!
//! The crate intentionally has **no dependency on `stet-core`** — it uses
//! only `stet-fonts` (font parsing) and `stet-graphics` (display list and
//! ICC types), so it can be used as a standalone PDF parser/renderer
//! without pulling in the PostScript interpreter.
//!
//! # Quick start
//!
//! ```no_run
//! use stet_pdf_reader::PdfDocument;
//!
//! let data = std::fs::read("document.pdf")?;
//! let doc = PdfDocument::from_bytes(&data)?;
//!
//! for page in 0..doc.page_count() {
//!     let display_list = doc.render_page(page, 150.0)?;
//!     // …consume the display list (rasterize, convert, inspect, etc.)
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! With the default `render` feature enabled, [`PdfDocument::render_page_to_rgba`]
//! skips the display-list-handling boilerplate and produces RGBA pixels
//! directly via `stet-render`.
//!
//! # Encrypted PDFs
//!
//! `from_bytes` / `from_bytes_with_icc` try the empty password. If the
//! file uses a non-empty user password they return
//! [`PdfError::PasswordRequired`]; the caller can then prompt the user
//! and retry with [`PdfDocument::from_bytes_with_password`], which takes
//! either the user password or the owner password:
//!
//! ```no_run
//! use stet_pdf_reader::{PdfDocument, PdfError};
//! use stet_graphics::icc::IccCache;
//!
//! let data = std::fs::read("encrypted.pdf")?;
//! let doc = match PdfDocument::from_bytes(&data) {
//!     Ok(doc) => doc,
//!     Err(PdfError::PasswordRequired) => {
//!         let pw = prompt_user_for_password();
//!         PdfDocument::from_bytes_with_password(&data, IccCache::new(), pw.as_bytes())?
//!     }
//!     Err(e) => return Err(e.into()),
//! };
//! # fn prompt_user_for_password() -> String { String::new() }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! RC4 (40/128-bit), AES-128, and AES-256 (R=5/6) are all supported.
//!
//! A password is bytes: pass what the user typed, as UTF-8. RC4 and
//! AES-128 files hold the password in PDFDocEncoding, so the bytes are
//! tried as given and then, if they are UTF-8 with anything beyond ASCII,
//! in that encoding. For AES-256 they are taken as UTF-8 and prepared with SASLprep
//! (RFC 4013) first, as ISO 32000-2 requires — so a password typed with a
//! full-width letter or a decomposed accent matches the one the file was
//! made with — and the bytes as given are tried after that. SASLprep is the
//! default-on `saslprep` feature; a build without it skips the preparation.
//!
//! # Structural API
//!
//! In addition to rendering, [`PdfDocument`] exposes typed, read-only
//! access to a document's structural content — for indexers,
//! accessibility tools, link extractors, format converters, and other
//! consumers that want to *inspect* a PDF rather than display it.
//!
//! Every accessor parses lazily on first call and caches its result;
//! a document the caller only renders pays nothing for the structural
//! API surface.
//!
//! ```no_run
//! use stet_pdf_reader::PdfDocument;
//!
//! let data = std::fs::read("document.pdf")?;
//! let doc = PdfDocument::from_bytes(&data)?;
//!
//! // Document metadata (Info dict + XMP).
//! let m = doc.metadata();
//! println!("Title:    {:?}", m.title);
//! println!("Author:   {:?}", m.author);
//! println!("Producer: {:?}", m.producer);
//!
//! // Outline / bookmarks.
//! for item in doc.outline() {
//!     println!("- {} ({} children)", item.title, item.children.len());
//! }
//!
//! // Annotations on page 1.
//! for annot in doc.page_annotations(0)? {
//!     println!("{:?} at {:?}", annot.kind, annot.rect);
//! }
//!
//! // AcroForm field tree.
//! if let Some(form) = doc.form() {
//!     for field in &form.fields {
//!         println!("{}: {:?}", field.name, field.value);
//!     }
//! }
//!
//! // Embedded file attachments.
//! for (name, file) in doc.embedded_files() {
//!     let bytes = doc.embedded_file_bytes(name)?;
//!     println!("{name} ({} bytes, {:?})", bytes.len(), file.mime_type);
//! }
//!
//! // Optional Content (layers).
//! for layer in doc.layers() {
//!     println!("layer {} {:?} default_visible={}",
//!         layer.ocg_id, layer.name, layer.default_visible);
//! }
//!
//! // Recoverable parse problems (cycles, dropped entries, etc.).
//! for w in doc.parse_warnings().iter() {
//!     eprintln!("[{:?}] {:?}: {}", w.severity, w.phase, w.message);
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Full accessor list, each cached after first call:
//!
//! - [`metadata`](PdfDocument::metadata) — Info dict + XMP
//! - [`viewer_preferences`](PdfDocument::viewer_preferences) — display hints
//! - [`outline`](PdfDocument::outline) — bookmark tree
//! - [`destinations`](PdfDocument::destinations) +
//!   [`resolve_named_destination`](PdfDocument::resolve_named_destination) —
//!   named-destination table
//! - [`page_annotations`](PdfDocument::page_annotations) — per-page typed annotations
//! - [`form`](PdfDocument::form) — AcroForm field tree
//! - [`page_boxes`](PdfDocument::page_boxes) — all 5 page boxes + presentation hints
//! - [`embedded_files`](PdfDocument::embedded_files) +
//!   [`embedded_file_bytes`](PdfDocument::embedded_file_bytes) — file attachments
//! - [`layers`](PdfDocument::layers) + [`layer`](PdfDocument::layer) —
//!   Optional Content Group (layer) metadata
//! - [`configurations`](PdfDocument::configurations) +
//!   [`default_configuration`](PdfDocument::default_configuration) +
//!   [`layer_tree`](PdfDocument::layer_tree) — layer hierarchy and
//!   alternate configurations
//! - [`layer_set_for`](PdfDocument::layer_set_for) — intent-driven
//!   `LayerSet` that applies the document's `/AS` automatic-state
//!   rules; pair with
//!   [`render_page_to_rgba_with_layers`](PdfDocument::render_page_to_rgba_with_layers)
//!   for view / print / export rendering
//! - [`parse_warnings`](PdfDocument::parse_warnings) — diagnostics
//!
//! Walkers that recurse over potentially-cyclic structures
//! (outline tree, name trees, form-field tree) bound traversal with a
//! visited-set and a depth cap; truncations are surfaced via
//! [`parse_warnings`](PdfDocument::parse_warnings) so a missing branch
//! is never silent.
//!
//! For a longer-form reference with one focused example per accessor,
//! see the [PDF Reader API
//! guide](https://github.com/AndyCappDev/stet/blob/main/docs/PDF-READER-API.md)
//! in the repository. The Optional Content / layer surface
//! ([`Layer`], [`Configuration`], [`LayerSet`], [`OcgVisibility`],
//! [`RenderIntent`]) has its own reference at
//! [`docs/PDF-LAYERS.md`](https://github.com/AndyCappDev/stet/blob/main/docs/PDF-LAYERS.md).
//!
//! # Acknowledgements
//!
//! JPEG 2000, JBIG2, and CCITT-Fax stream decoding use the
//! [`hayro-jpeg2000`](https://crates.io/crates/hayro-jpeg2000),
//! [`hayro-jbig2`](https://crates.io/crates/hayro-jbig2), and
//! [`hayro-ccitt`](https://crates.io/crates/hayro-ccitt) crates from the
//! [hayro](https://github.com/LaurenzV/hayro) PDF renderer by Laurenz
//! Stampfl. Big thanks to the hayro project for factoring those decoders
//! out as reusable crates — `stet-pdf-reader` would not cover the full
//! PDF stream-filter surface without them.

#![forbid(unsafe_code)]
// A library does not write to the terminal of the application that links
// it: diagnostics go to `parse_warnings()`. Tests may print.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

pub mod annotations;
pub mod content;
pub mod crypto;
pub mod destination;
pub mod diagnostics;
pub mod embedded_files;
pub mod error;
pub mod filters;
pub mod form_fields;
pub mod layers;
pub mod lexer;
pub mod metadata;
pub mod name_tree;
pub mod objects;
pub mod outline;
pub mod page_boxes;
pub mod page_tree;
pub mod resolver;
pub mod resources;
pub mod viewer_prefs;
pub mod xref;

pub use annotations::{
    Annotation, AnnotationClass, AnnotationColor, AnnotationDate, AnnotationFilter,
    AnnotationFlags, AnnotationKind, AnnotationKindData, Border, CaretAnnotation,
    FileAttachmentAnnotation, FreeTextAnnotation, InkAnnotation, LineAnnotation, LinkAnnotation,
    MarkupAnnotation, PolygonAnnotation, PopupAnnotation, ShapeAnnotation, StampAnnotation,
    TextAnnotation,
};
pub use content::MAX_SAVED_STATES;
pub use destination::{Action, Destination, ViewSpec};
pub use diagnostics::{LocationHint, ParsePhase, ParseWarning, Severity, WarningSink};
pub use embedded_files::{AfRelationship, EmbeddedFile};
pub use error::{ContentLimit, PdfError};
pub use form_fields::{
    ButtonField, ButtonType, ChoiceField, ChoiceOption, FieldFlags, FieldKind, FieldValue,
    FormCatalog, FormField, SigFlags, SignatureField, TextField,
};
pub use layers::{
    AutoStateEvent, AutoStateRule, BaseState, Configuration, CreatorInfo, ExportUsage,
    LanguageUsage, Layer, LayerIntent, LayerSet, LayerTree, LayerTreeNode, LayerUsage, ListMode,
    MembershipPolicy, OcgVisibility, PageElementSubtype, PrintUsage, RenderIntent, UsageState,
    UserUsage, ViewUsage, VisibilityExpr, ZoomUsage,
};
pub use metadata::{DocumentMetadata, PdfDate, TrappedFlag};
pub use objects::{PdfDict, PdfObj};
pub use outline::{OutlineItem, OutlineStyle};
pub use page_boxes::{PageArea, PageBoxes};
pub use page_tree::PageInfo;
pub use resolver::PdfBytes;
pub use stet_fonts::host::{deny_host_access, host_access_allowed};
/// The level for [`PdfDocument::set_text_extraction`], from `stet-graphics`.
pub use stet_graphics::device::TextExtraction;
pub use stet_graphics::rendering_intent::RenderingIntent;
#[cfg(feature = "render")]
pub use stet_render::PageBackground;
pub use viewer_prefs::{
    Duplex, PageLayout, PageMode, PrintScaling, ReadingDirection, ViewerPreferences,
};

use content::ContentInterpreter;
use resolver::Resolver;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use stet_fonts::geometry::Matrix;
use stet_graphics::display_list::DisplayList;
use stet_graphics::document_structure::OutputIntentRecord;
use stet_graphics::icc::IccCache;

/// The colour cache a document opened without one starts from: default
/// options, with the system's CMYK profile, or stet's own when the system
/// has none it can use. Without one, CMYK would be converted with the PLRM
/// formulas, and a document would come out in other colours on a machine
/// with no profile installed than on one with Ghostscript's.
///
/// Finding and preparing that profile takes about 30 ms, which used to be
/// paid by every `from_bytes` and `from_owned` and was most of the cost of
/// opening a small document. It is done once per process and each document
/// takes a copy, which is its own from then on: nothing one document
/// registers or converts reaches another. A profile installed or replaced
/// while the process runs is not noticed; a caller that needs that builds
/// its own cache and passes it to a `_with_icc` constructor.
fn default_icc_cache() -> IccCache {
    static TEMPLATE: std::sync::OnceLock<IccCache> = std::sync::OnceLock::new();
    TEMPLATE
        .get_or_init(|| {
            let mut cache = IccCache::new();
            cache.search_system_cmyk_profile();
            ensure_cmyk_profile(&mut cache);
            cache
        })
        .clone()
}

/// stet's own CMYK profile, for a document that may read no file from the
/// machine: CGATS001Compat-v2-micro, public domain (see
/// `LICENSE-CMYK-PROFILE`), built from the CGATS TR 001 (SWOP) data, with
/// the B2A table stet adds to convert colour into it.
const OWN_CMYK_PROFILE: &[u8] = include_bytes!("default_cmyk.icc");

/// [`default_icc_cache`] for a document that may read no file from the
/// machine: stet's own CMYK profile in place of the system's. Prepared
/// once per process in the same way.
fn own_icc_cache() -> IccCache {
    static TEMPLATE: std::sync::OnceLock<IccCache> = std::sync::OnceLock::new();
    TEMPLATE
        .get_or_init(|| {
            let mut cache = IccCache::new();
            ensure_cmyk_profile(&mut cache);
            cache
        })
        .clone()
}

/// Give `cache` stet's own CMYK profile if it has none.
fn ensure_cmyk_profile(cache: &mut IccCache) {
    if cache.default_cmyk_hash().is_none() {
        cache.load_cmyk_profile_bytes(OWN_CMYK_PROFILE);
    }
}

/// Where a document's color cache reports what it cannot use: into
/// `pending`, for [`PdfDocument::note_icc_diagnostics`] to move into the
/// document's warnings.
fn icc_diagnostic_sink(
    pending: &Arc<std::sync::Mutex<Vec<String>>>,
) -> stet_graphics::icc::IccDiagnosticSink {
    let pending = Arc::clone(pending);
    Arc::new(move |message: &str| {
        if let Ok(mut pending) = pending.lock()
            && pending.len() < MAX_PENDING_ICC_DIAGNOSTICS
            && !pending.iter().any(|m: &String| m == message)
        {
            pending.push(message.to_owned());
        }
    })
}

/// The most messages from a document's colour cache held between two
/// readings of them. They are read at the end of every page, so this is
/// reached only by a page with that many distinct failures.
const MAX_PENDING_ICC_DIAGNOSTICS: usize = 256;

/// Font data provider: maps a font file name (e.g. "NimbusSans-Regular") to raw .t1 bytes.
///
/// Used for environments without filesystem access (WASM) where fonts are embedded.
pub type FontProvider = Arc<dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync>;

/// How much of an image's resolution a rendered page carries: the setting
/// for [`PdfDocument::set_image_resolution`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ImageResolution {
    /// Every image at the resolution it is stored at. The display list is
    /// then independent of the resolution it was built for: it can be
    /// zoomed into, rendered again larger, or written to another format,
    /// and no image is any worse for it. The default.
    #[default]
    Full,
    /// An image may be decoded at less than its stored resolution when the
    /// page draws it smaller than that, never at less than the size it is
    /// drawn at the `dpi` given to
    /// [`render_page`](PdfDocument::render_page). The display list is then
    /// good for rasterising at that resolution or below, and not for
    /// enlarging.
    ///
    /// It applies where decoding less is less work, not a resize after the
    /// fact: today, JPEG 2000 images, whose codestream holds the image at
    /// successive halvings. A 212-megapixel one drawn on a page 3,000
    /// pixels wide decodes in an eighth of the time and a fourteenth of
    /// the memory. The picture stays within a quarter of a device pixel of
    /// where the full image would put it.
    Rendered,
}

/// A parsed PDF document.
pub struct PdfDocument<'a> {
    resolver: Resolver<'a>,
    pages: Vec<PageInfo>,
    /// The document's color cache: the caller's, or, for a document
    /// opened without one, made from [`default_icc_cache`] or
    /// [`own_icc_cache`] when it is first needed. See [`Self::icc`].
    icc_cache: OnceCell<IccCache>,
    /// The color cache is one the reader makes, and nothing has changed
    /// it since: [`Self::set_host_files`] may then make it again.
    icc_cache_is_default: bool,
    /// Whether the reader may read files from the machine it runs on:
    /// installed fonts, CMap files, color profiles. On by default. See
    /// [`PdfDocument::set_host_files`].
    host_files: bool,
    /// What `icc_cache`, and the copies of it pages are read with, have
    /// reported and [`Self::note_icc_diagnostics`] has not yet moved into
    /// the document's warnings.
    icc_diagnostics: Arc<std::sync::Mutex<Vec<String>>>,
    font_provider: Option<FontProvider>,
    /// When false (default), PDF overprint flags (OP/op) are suppressed —
    /// skips the expensive CMYK buffer simulation that most viewers omit.
    overprint: bool,
    /// How much text rendered display lists record as `TextRun` elements.
    /// Off by default. See [`PdfDocument::set_text_extraction`].
    text_extraction: TextExtraction,
    /// The area of each page rendered as the page. The crop box by
    /// default. See [`PdfDocument::set_page_area`].
    page_area: PageArea,
    /// The rendering intent each page starts with. RelativeColorimetric by
    /// default. See [`PdfDocument::set_default_rendering_intent`].
    default_rendering_intent: RenderingIntent,
    /// Whether rendered pages include annotation appearances. On by
    /// default. See [`PdfDocument::set_render_annotations`].
    render_annotations: bool,
    /// Whether rendered pages carry images at full resolution. See
    /// [`PdfDocument::set_image_resolution`].
    image_resolution: ImageResolution,
    /// Most bytes of content a page may interpret, if a limit is set. See
    /// [`PdfDocument::set_max_content_bytes`].
    max_content_bytes: Option<u64>,
    /// Which annotations are drawn when any are. See
    /// [`PdfDocument::set_annotation_filter`].
    annotation_filter: AnnotationFilter,
    /// Object numbers of Optional Content Groups that are OFF by default.
    /// Parsed from the catalog's /OCProperties /D /OFF array.
    ocg_off: HashSet<u32>,
    /// Decompressed ICC profile bytes from the first /OutputIntents entry's
    /// /DestOutputProfile stream, if present. Used to match the document's
    /// intended CMYK rendering (ISO Coated v2, SWOP, etc.) at render time.
    output_intent_icc: Option<Vec<u8>>,
    /// Document metadata (Info dict + XMP), parsed lazily on first access.
    metadata_cache: OnceCell<DocumentMetadata>,
    /// Viewer preferences, parsed lazily on first access.
    viewer_prefs_cache: OnceCell<ViewerPreferences>,
    /// Outline tree, parsed lazily on first access.
    outline_cache: OnceCell<Vec<OutlineItem>>,
    /// Named destinations (legacy /Dests + /Names /Dests name tree),
    /// parsed lazily on first access.
    destinations_cache: OnceCell<HashMap<String, Destination>>,
    /// Per-page annotation lists. Each `OnceCell` parses on first
    /// access for that page only — large documents don't pay for
    /// pages a caller never visits.
    page_annotations_cache: Vec<OnceCell<Vec<Annotation>>>,
    /// AcroForm catalog, parsed lazily on first access. Outer
    /// `OnceCell` caches the parse; inner `Option` reflects
    /// presence/absence of `/AcroForm`.
    form_cache: OnceCell<Option<FormCatalog>>,
    /// Embedded files (file attachments), parsed lazily on first
    /// access from the catalog's `/Names /EmbeddedFiles` name tree.
    embedded_files_cache: OnceCell<HashMap<String, EmbeddedFile>>,
    /// Optional Content Groups (layers), parsed lazily on first
    /// access from the catalog's `/OCProperties /OCGs`.
    layers_cache: OnceCell<Vec<Layer>>,
    /// Layer configurations (default `/D` plus alternates from
    /// `/Configs`), parsed lazily on first access.
    configurations_cache: OnceCell<Vec<Configuration>>,
}

impl PdfDocument<'static> {
    /// Parse a PDF from bytes the document then owns.
    ///
    /// [`from_bytes`](Self::from_bytes) borrows the file, so the document
    /// cannot outlive the buffer and the two have to be kept side by side.
    /// This one takes the buffer — a `Vec<u8>`, a `Box<[u8]>` or an
    /// `Arc<[u8]>`, none of them copied — and returns a document with no
    /// borrow in it, which can go in a struct, a cache or another thread
    /// on its own:
    ///
    /// ```no_run
    /// use stet_pdf_reader::PdfDocument;
    ///
    /// struct OpenFile {
    ///     doc: PdfDocument<'static>,
    /// }
    ///
    /// let doc = PdfDocument::from_owned(std::fs::read("file.pdf")?)?;
    /// let open = OpenFile { doc };
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// The bytes are gone if this fails. A caller that may try again — on
    /// [`PdfError::PasswordRequired`], with a password — should pass an
    /// `Arc<[u8]>` and keep a clone of it, which costs nothing.
    ///
    /// Everything else is as [`from_bytes`](Self::from_bytes), including
    /// the search for a system CMYK profile.
    pub fn from_owned(data: impl Into<PdfBytes>) -> Result<Self, PdfError> {
        Self::open(resolver::Source::Owned(data.into()), None, b"")
    }

    /// [`from_owned`](Self::from_owned) with a pre-loaded ICC cache, as
    /// [`from_bytes_with_icc`](Self::from_bytes_with_icc).
    pub fn from_owned_with_icc(
        data: impl Into<PdfBytes>,
        icc_cache: IccCache,
    ) -> Result<Self, PdfError> {
        Self::open(resolver::Source::Owned(data.into()), Some(icc_cache), b"")
    }

    /// [`from_owned`](Self::from_owned) with a password, as
    /// [`from_bytes_with_password`](Self::from_bytes_with_password).
    pub fn from_owned_with_password(
        data: impl Into<PdfBytes>,
        icc_cache: IccCache,
        password: &[u8],
    ) -> Result<Self, PdfError> {
        Self::open(
            resolver::Source::Owned(data.into()),
            Some(icc_cache),
            password,
        )
    }
}

impl<'a> PdfDocument<'a> {
    /// Parse a PDF from bytes.
    pub fn from_bytes(data: &'a [u8]) -> Result<Self, PdfError> {
        Self::from_bytes_inner(data, None, b"")
    }

    /// Parse a PDF from bytes, using a pre-loaded ICC cache.
    ///
    /// Use this when the caller already has an `IccCache` with the system
    /// CMYK profile loaded (e.g., from the PostScript interpreter context).
    pub fn from_bytes_with_icc(data: &'a [u8], icc_cache: IccCache) -> Result<Self, PdfError> {
        Self::from_bytes_inner(data, Some(icc_cache), b"")
    }

    /// Parse a PDF from bytes using a user-supplied password.
    ///
    /// `password` may be the file's user password or its owner password;
    /// either opens the document, and the reader does not report which it
    /// was. Returns `PdfError::PasswordRequired` if it is neither; callers
    /// can retry by calling this again with a different password.
    pub fn from_bytes_with_password(
        data: &'a [u8],
        icc_cache: IccCache,
        password: &[u8],
    ) -> Result<Self, PdfError> {
        Self::from_bytes_inner(data, Some(icc_cache), password)
    }

    fn from_bytes_inner(
        data: &'a [u8],
        icc_cache: Option<IccCache>,
        password: &[u8],
    ) -> Result<Self, PdfError> {
        Self::open(resolver::Source::Borrowed(data), icc_cache, password)
    }

    /// Open a document over bytes that are lent or owned, with the
    /// caller's color cache or, given none, the reader's own when it is
    /// first needed.
    fn open(
        source: resolver::Source<'a>,
        icc_cache: Option<IccCache>,
        password: &[u8],
    ) -> Result<Self, PdfError> {
        // The cache is this document's from here on, and what it cannot
        // use is the document's to report: its diagnostics go to
        // `parse_warnings` with the reader's own, whatever sink it came
        // with. They are collected here, because the cache reports from
        // whichever thread is converting, and moved across by
        // `note_icc_diagnostics`.
        let icc_diagnostics = Arc::new(std::sync::Mutex::new(Vec::new()));
        let icc_cache_is_default = icc_cache.is_none();
        let icc_cache = match icc_cache {
            Some(mut cache) => {
                cache.set_diagnostic_sink(Some(icc_diagnostic_sink(&icc_diagnostics)));
                OnceCell::from(cache)
            }
            None => OnceCell::new(),
        };
        let data: &[u8] = &source;
        // Validate header — PDF spec allows up to 1024 bytes before %PDF-
        if !has_pdf_header(data) {
            return Err(PdfError::NotAPdf);
        }

        let xref = xref::parse_xref(data)?;

        // Handle encryption. /Encrypt null means no encryption (some
        // generators emit this).
        let encryption = if let Some(encrypt_ref) = xref.trailer.get(b"Encrypt") {
            if matches!(encrypt_ref, crate::objects::PdfObj::Null) {
                None
            } else {
                // Temporary resolver (without encryption) to dereference
                // the Encrypt dict itself.
                let temp_resolver = Resolver::new(data, &xref);
                let encrypt_obj = temp_resolver.deref(encrypt_ref)?;
                let encrypt_dict = encrypt_obj
                    .as_dict()
                    .ok_or_else(|| PdfError::Other("Encrypt is not a dict".into()))?;

                let file_id = xref
                    .trailer
                    .get_array(b"ID")
                    .and_then(|arr| arr.first()?.as_str().map(|s| s.to_vec()))
                    .unwrap_or_default();

                Some(crypto::EncryptionState::try_open_with_password(
                    encrypt_dict,
                    &xref.trailer,
                    &file_id,
                    password,
                )?)
            }
        } else {
            None
        };

        let xref_rebuilt = xref.rebuilt_by_scan();
        let resolver = Resolver::from_source(source, xref, encryption);
        if xref_rebuilt {
            resolver.warnings().record(
                ParsePhase::CrossReference,
                None,
                Severity::Info,
                "the cross-reference table is missing or damaged; \
                 it was rebuilt by scanning the file for objects",
            );
        }
        let (pages, box_notes) = page_tree::collect_pages_noted(&resolver)?;
        for (page, message) in box_notes {
            resolver.warnings().record(
                ParsePhase::PageBoxes { page },
                Some(LocationHint::Page(page)),
                Severity::Warning,
                message,
            );
        }
        let ocg_off = parse_ocg_off(&resolver);
        let output_intent_icc = parse_output_intent_icc(&resolver);

        let page_annotations_cache = (0..pages.len()).map(|_| OnceCell::new()).collect();
        let mut doc = Self {
            resolver,
            pages,
            icc_cache,
            icc_cache_is_default,
            host_files: true,
            icc_diagnostics,
            font_provider: None,
            overprint: true,
            render_annotations: true,
            annotation_filter: AnnotationFilter::default(),
            image_resolution: ImageResolution::Full,
            max_content_bytes: None,
            text_extraction: TextExtraction::Off,
            page_area: PageArea::CropBox,
            default_rendering_intent: RenderingIntent::RelativeColorimetric,
            ocg_off,
            output_intent_icc,
            metadata_cache: OnceCell::new(),
            viewer_prefs_cache: OnceCell::new(),
            outline_cache: OnceCell::new(),
            destinations_cache: OnceCell::new(),
            page_annotations_cache,
            form_cache: OnceCell::new(),
            embedded_files_cache: OnceCell::new(),
            layers_cache: OnceCell::new(),
            configurations_cache: OnceCell::new(),
        };
        if !stet_fonts::host::host_access_allowed() {
            doc.set_host_files(false);
        }
        Ok(doc)
    }

    /// Enable or disable PDF overprint simulation.
    ///
    /// Enabled by default. When disabled, OP/op flags in graphics state dicts
    /// are ignored, avoiding CMYK buffer tracking.
    pub fn set_overprint(&mut self, enabled: bool) {
        self.overprint = enabled;
    }

    /// Draw annotation appearances on rendered pages, or not.
    ///
    /// Enabled by default: [`render_page`](Self::render_page) draws each
    /// annotation's appearance — form-field values, stamps, highlights and
    /// other markups — over the page content, as a viewer shows the page.
    /// Disabled, pages carry the content alone. For an application that
    /// draws annotations itself, as editable objects, so the baked-in
    /// appearances would show twice; read them with
    /// [`page_annotations`](Self::page_annotations). Text inside the
    /// appearances is then not extracted either.
    ///
    /// This is the master switch. To draw some annotations and not others
    /// — form fields but not review comments, or what prints rather than
    /// what shows on screen — leave it on and use
    /// [`set_annotation_filter`](Self::set_annotation_filter).
    pub fn set_render_annotations(&mut self, enabled: bool) {
        self.render_annotations = enabled;
    }

    /// Whether annotation appearances are drawn: see
    /// [`set_render_annotations`](Self::set_render_annotations).
    pub fn render_annotations(&self) -> bool {
        self.render_annotations
    }

    /// Choose whether [`render_page`](Self::render_page) keeps every image
    /// at full resolution.
    ///
    /// [`ImageResolution::Full`], the default, does, and its display lists
    /// are independent of resolution. Choose
    /// [`ImageResolution::Rendered`] when a list will be rasterised at the
    /// `dpi` it was built for and then dropped: a very large image drawn
    /// small then costs what it is drawn at, not what it is stored at.
    ///
    /// [`render_page_to_rgba`](Self::render_page_to_rgba) and its variants
    /// rasterise at once and never hand the list out, so they decode for
    /// the rendered size whatever is set here.
    pub fn set_image_resolution(&mut self, resolution: ImageResolution) {
        self.image_resolution = resolution;
    }

    /// The setting made by
    /// [`set_image_resolution`](Self::set_image_resolution).
    pub fn image_resolution(&self) -> ImageResolution {
        self.image_resolution
    }

    /// Refuse to decode any image of more than `limit` samples (width
    /// times height), or lift that with `None`.
    ///
    /// Nothing is refused by default beyond the limits every image is held
    /// to (100,000 samples a side, four billion in all), which are sized
    /// for prepress and for a machine that can hold such an image. An
    /// application that knows its own memory can set something lower.
    ///
    /// It matters most for JPEG 2000. That decoder needs about 39 bytes
    /// of memory for each sample an image's header declares, however small
    /// the stream: a legitimate 212-megapixel image costs 8.5 GB to decode
    /// in full, and a hostile 25 KB one declaring 60,000 x 60,000 asks for
    /// more than 100 GB. Nothing in such a file marks it out from a real
    /// one, so the only bound is one set from outside.
    ///
    /// The size counted is the one decoded. For a JPEG 2000 image that is
    /// the size in its own header, and with
    /// [`ImageResolution::Rendered`] — which
    /// [`render_page_to_rgba`](Self::render_page_to_rgba) always uses —
    /// the reduced size it is decoded at: a very large image drawn small
    /// is still drawn. For every other image, mask and soft mask it is the
    /// `/Width` times `/Height` in its dictionary.
    ///
    /// An image over the limit is left out of the page, with a
    /// [`ParsePhase::ImageLeftOut`] warning in
    /// [`parse_warnings`](Self::parse_warnings) for that page, which
    /// carries the image's size as the file stores it.
    pub fn set_max_image_pixels(&mut self, limit: Option<u64>) {
        self.resolver
            .set_max_image_pixels(limit.unwrap_or(stet_graphics::image_limits::MAX_IMAGE_PIXELS));
    }

    /// The limit set by
    /// [`set_max_image_pixels`](Self::set_max_image_pixels), if one is.
    pub fn max_image_pixels(&self) -> Option<u64> {
        let limit = self.resolver.max_image_pixels();
        (limit < stet_graphics::image_limits::MAX_IMAGE_PIXELS).then_some(limit)
    }

    /// Stop any page that interprets more than `limit` bytes of content,
    /// or lift that with `None`.
    ///
    /// Nothing is stopped by default: a page's content streams are held
    /// only to the limit every stream is (512 MiB decoded, more when its
    /// dictionary says so), and what its forms, patterns and glyph
    /// procedures run to only to the bound on nested work, because a
    /// heavy page of vector art legitimately reaches a hundred megabytes.
    /// An application that reads files it did not write can set something
    /// lower, so that what a page costs to read is bounded by what it
    /// allows, however small the file: a few kilobytes of Flate can
    /// decode to hundreds of megabytes of operators.
    ///
    /// What is counted is the decoded bytes of the page's content streams,
    /// joined, then of every form, pattern cell, soft-mask group, Type 3
    /// glyph procedure and annotation appearance the page runs, each time
    /// it runs: a form drawn ten times counts ten times. Every one of
    /// them but a glyph procedure is decoded no further than what is
    /// left, so the limit bounds the memory decoding takes as well as the
    /// time interpreting does. A Type 3 font's glyph procedures are
    /// decoded in full when the font is loaded, held only to the limit
    /// every stream is, and count toward this one each time they run.
    ///
    /// A page that passes it is not drawn: [`render_page`](Self::render_page)
    /// returns [`PdfError::ContentLimit`] with
    /// [`ContentLimit::ContentBytes`], and nothing is added to
    /// [`parse_warnings`](Self::parse_warnings) for it. The other pages are
    /// read as before.
    pub fn set_max_content_bytes(&mut self, limit: Option<u64>) {
        self.max_content_bytes = limit;
    }

    /// The limit set by
    /// [`set_max_content_bytes`](Self::set_max_content_bytes), if one is.
    pub fn max_content_bytes(&self) -> Option<u64> {
        self.max_content_bytes
    }

    /// Choose which annotations rendered pages draw, by purpose and by
    /// class.
    ///
    /// The default is [`AnnotationFilter::default`]: every class, for
    /// viewing, so an annotation flagged `Hidden` or `NoView` is left out.
    /// See [`AnnotationFilter`] for printing and for selecting classes. It
    /// has no effect while
    /// [`set_render_annotations`](Self::set_render_annotations) is off.
    ///
    /// Text inside an appearance that is not drawn is not extracted, and
    /// [`page_annotations`](Self::page_annotations) lists every annotation
    /// whatever is set here; [`AnnotationFilter::draws`] says which of them
    /// a render includes.
    pub fn set_annotation_filter(&mut self, filter: AnnotationFilter) {
        self.annotation_filter = filter;
    }

    /// The filter set by
    /// [`set_annotation_filter`](Self::set_annotation_filter).
    pub fn annotation_filter(&self) -> AnnotationFilter {
        self.annotation_filter
    }

    /// Record the text each page shows, for extraction, at `level`.
    ///
    /// Display lists from [`render_page`](Self::render_page) then also carry
    /// [`DisplayElement::TextRun`](stet_graphics::display_list::DisplayElement::TextRun)
    /// elements: the text the text-showing operators (`Tj`, `TJ`, `'`, `"`)
    /// display, in Unicode — a run for each stretch of text along one
    /// baseline in one font, with word breaks marked where words are set
    /// apart — and, at [`TextExtraction::Glyphs`], the device-space
    /// position of every glyph. They paint
    /// nothing, so rendering is unchanged. Disabled by default, which keeps
    /// display lists free of them — worth keeping off for documents that
    /// are only drawn.
    ///
    /// Runs nest like the content that shows them — inside a layer's
    /// `OcgGroup`, a transparency group, a soft-masked scope — and include
    /// text in forms and annotation appearances, and invisible text
    /// (flagged). Inside an `/ActualText` marked-content span the span's
    /// text is used, carried by its first glyph (the outermost span wins,
    /// and a span with no glyphs is lost). Otherwise a glyph's text comes
    /// from the font's `/ToUnicode` CMap,
    /// else its glyph name through the Adobe Glyph List (or, as in Poppler,
    /// a number the name spells, for dvips's `a80`-style bitmap fonts),
    /// else its CID through an Adobe CJK collection; with none of those
    /// its text is empty. Text drawn inside a Type 3 glyph
    /// procedure, a tiling pattern cell or a soft-mask group is not the
    /// document's and is not recorded.
    pub fn set_text_extraction(&mut self, level: TextExtraction) {
        self.text_extraction = level;
    }

    /// The level set by [`set_text_extraction`](Self::set_text_extraction).
    pub fn text_extraction(&self) -> TextExtraction {
        self.text_extraction
    }

    /// Render `area` of each page as the page, instead of its crop box.
    ///
    /// [`page_size`](Self::page_size), [`render_page`](Self::render_page)
    /// and the `render_page_to_rgba*` methods then treat the area as the
    /// page: its size is the page size, and `/Rotate` applies to it. For a
    /// PDF placed in a layout, render the box the layout cropped it to, such
    /// as [`PageArea::ArtBox`] or [`PageArea::TrimBox`]; for one region of
    /// a large page, a [`PageArea::Rect`] in the page's user space. Only the
    /// area's pixels are rasterised; the page's content is still
    /// interpreted in full.
    ///
    /// [`PageArea::CropBox`] by default. See [`PageArea`] for how an absent
    /// box resolves and how areas are clipped. An area that does not
    /// overlap a page's MediaBox makes rendering that page fail with
    /// [`PdfError::EmptyPageArea`].
    pub fn set_page_area(&mut self, area: PageArea) {
        self.page_area = area;
    }

    /// The area set by [`set_page_area`](Self::set_page_area).
    pub fn page_area(&self) -> PageArea {
        self.page_area
    }

    /// The rendering intent each page starts with, in place of
    /// RelativeColorimetric. The document's own choices still apply over
    /// it: an `ri` operator, an ExtGState `/RI` or an image's `/Intent`.
    ///
    /// The intent selects which of a CMYK profile's tables converts CMYK
    /// colour; most press profiles' perceptual tables differ from their
    /// colorimetric ones. In a PDF/X document it governs conversions into
    /// the output intent, not how that intent's CMYK is shown.
    pub fn set_default_rendering_intent(&mut self, intent: RenderingIntent) {
        self.default_rendering_intent = intent;
    }

    /// The intent set by
    /// [`set_default_rendering_intent`](Self::set_default_rendering_intent).
    pub fn default_rendering_intent(&self) -> RenderingIntent {
        self.default_rendering_intent
    }

    /// The rectangle the current [`PageArea`] resolves to on `page`, as
    /// `[llx, lly, urx, ury]` in default user space (unrotated points).
    pub fn page_area_rect(&self, page: usize) -> Result<[f64; 4], PdfError> {
        let info = self
            .pages
            .get(page)
            .ok_or(PdfError::PageOutOfRange(page, self.pages.len()))?;
        page_boxes::resolve_page_area(&self.resolver, info, page, self.page_area)
    }

    /// [`page_area_rect`](Self::page_area_rect), widened outward to whole
    /// device pixels of a render of the crop box (the default page area) at
    /// `dpi`, and clipped to the MediaBox as every page area is.
    ///
    /// An area whose edges fall between device pixels is rasterised at its
    /// own sub-pixel phase, so its antialiasing differs from the same area
    /// cropped out of a render of the whole page. Setting the returned
    /// rectangle as a [`PageArea::Rect`] renders it on the page's own pixel
    /// grid: the result equals the matching pixels of a crop-box render at
    /// `dpi`. The output can be up to one pixel larger on each side than the
    /// area asked for. An area reaching outside the crop box — a bleed, the
    /// MediaBox — keeps that reach, on the same grid; where it meets the
    /// MediaBox it stops there, on the grid or not.
    pub fn page_area_rect_on_pixel_grid(
        &self,
        page: usize,
        dpi: f64,
    ) -> Result<[f64; 4], PdfError> {
        let info = self
            .pages
            .get(page)
            .ok_or(PdfError::PageOutOfRange(page, self.pages.len()))?;
        let area = page_boxes::resolve_page_area(&self.resolver, info, page, self.page_area)?;
        let snapped = page_boxes::snap_area_to_pixel_grid(
            area,
            info.crop_box,
            info.media_box,
            info.rotate,
            dpi / 72.0,
        );
        if snapped[2] > snapped[0] && snapped[3] > snapped[1] {
            Ok(snapped)
        } else {
            Err(PdfError::EmptyPageArea { page })
        }
    }

    /// Set a font data provider for environments without filesystem access.
    pub fn set_font_provider(&mut self, provider: FontProvider) {
        self.font_provider = Some(provider);
        // What a font resolves to depends on the provider.
        self.resolver.fonts.borrow_mut().clear();
    }

    /// Let the reader read files from the machine it runs on, or read
    /// none but the document.
    ///
    /// On by default. A font the document names but does not carry is
    /// then looked for among the fonts installed on the machine, which
    /// are listed the first time and the list kept in
    /// `~/.cache/stet/system_fonts.json`. A CMap it names and does not
    /// carry is looked for in `STET_CMAP_DIR`, `~/.local/share/stet/CMap`
    /// and the folders poppler and Ghostscript keep theirs in. And a
    /// document opened without a color cache, by
    /// [`from_bytes`](Self::from_bytes) or
    /// [`from_owned`](PdfDocument::from_owned), takes the system's CMYK
    /// profile from the ColorSync folders, `/usr/share/color/icc` or
    /// Windows' spool color folder, or stet's own when it finds none.
    ///
    /// Off, none of that is read, nor any other file: for an application
    /// reading files it did not write, on a machine whose fonts and
    /// settings are not the document's business. A font not carried is
    /// drawn with stet's own fonts, the URW base 35, and its text is read
    /// as the document encodes it. That holds for a composite font too,
    /// though only the characters those Latin fonts have glyphs for are
    /// drawn. A predefined CMap not carried is reported as not found, as
    /// it is when no folder has it, and no name from the document becomes
    /// a path. A document opened without a color cache takes stet's own
    /// CMYK profile, and so does a cache given with no CMYK profile in it;
    /// a cache given with one is used as it is.
    ///
    /// A program that reads only files it did not write can call
    /// [`deny_host_access`] once instead, before the first document: every
    /// document opened after it is switched off from the start, and none
    /// can be switched on again.
    ///
    /// **Turn it off before anything else is asked of the document**: before
    /// any page is read (every `render_page…` call, and every call that
    /// extracts text, reads one), and before
    /// [`icc_cache`](Self::icc_cache) or
    /// [`apply_output_intent_as_default_cmyk`](Self::apply_output_intent_as_default_cmyk).
    /// Opening a document reads nothing from the machine, so a document
    /// switched off straight after [`from_bytes`](Self::from_bytes) or
    /// [`from_owned`](PdfDocument::from_owned) never reads a file but its
    /// own. Switched off later, what has been read is not read again and
    /// stops counting: the fonts resolved so far are resolved again, and a
    /// color cache the reader made is made again with stet's profile,
    /// unless `apply_output_intent_as_default_cmyk` has put the document's
    /// own OutputIntent profile in it. But the files were read, and that
    /// cannot be undone. stet's profile, once put in a cache given, stays
    /// there.
    pub fn set_host_files(&mut self, enabled: bool) {
        let enabled = enabled && stet_fonts::host::host_access_allowed();
        if enabled == self.host_files {
            return;
        }
        self.host_files = enabled;
        self.resolver.set_host_files(enabled);
        // What a font resolves to depends on what may be read.
        self.resolver.fonts.borrow_mut().clear();
        if self.icc_cache_is_default {
            self.icc_cache = OnceCell::new();
        } else if !enabled && let Some(cache) = self.icc_cache.get_mut() {
            ensure_cmyk_profile(cache);
        }
    }

    /// Whether the reader may read files from the machine: see
    /// [`set_host_files`](Self::set_host_files). False once the process
    /// has called [`deny_host_access`].
    pub fn host_files(&self) -> bool {
        self.host_files && stet_fonts::host::host_access_allowed()
    }

    /// Leave out the text in a font whose CMap is missing, or read it as
    /// well as the reader can.
    ///
    /// Off by default. A composite font whose encoding is a predefined
    /// CMap, such as `GBK-EUC-H`, that the document does not embed and the
    /// reader does not find is reported as [`ParsePhase::MissingCMap`], and
    /// its codes are then taken two bytes at a time: drawn with the glyphs
    /// those codes give, and read through the document's own `/ToUnicode`
    /// where it has one. Where that CMap gives some codes one byte, as
    /// `GBK-EUC-H` does to ASCII, that is a guess, and the glyphs and text
    /// may be wrong.
    ///
    /// On, nothing in that font is drawn or extracted, so no guessed text
    /// reaches the page or its text, and the warning says so. The text
    /// position is still advanced as if every code were two bytes, so the
    /// text that follows is placed right when the font's codes are all two
    /// bytes; each code advances it by the font's width for it (`/DW` and
    /// `/W`). Shown in a text rendering mode that clips (4 to 7), the text
    /// still makes `ET` set a clip, one that lets nothing through. The text
    /// of the page's other fonts is drawn and read as before. Two cases keep
    /// their text, since their codes do not depend on the missing CMap: a
    /// UCS-2 CMap such as `UniGB-UCS2-H`, whose codes are Unicode, two
    /// bytes each; and a CMap the document embeds whose `usecmap` base is
    /// not found, which still reads the codes it maps itself. A font left
    /// out this way that the document does not embed either is reported
    /// as [`ParsePhase::MissingFont`] as well, with no substitute drawn.
    ///
    /// With [`set_host_files(false)`](Self::set_host_files) no CMap file is
    /// read, so every predefined CMap the document does not embed counts
    /// as missing. With both on, all CJK text in a predefined CMap other
    /// than a UCS-2 one is left out, even on a machine that has the CMaps
    /// installed. `Identity-H`, `Identity-V` and a CMap the document embeds
    /// need no file and keep their text.
    ///
    /// Set it before any page is read. Changed later, the fonts resolved so
    /// far are resolved again.
    pub fn set_leave_out_text_without_cmap(&mut self, enabled: bool) {
        if enabled == self.resolver.leave_out_text_without_cmap() {
            return;
        }
        self.resolver.set_leave_out_text_without_cmap(enabled);
        // What a font resolves to depends on it.
        self.resolver.fonts.borrow_mut().clear();
    }

    /// Whether the text in a font whose CMap is missing is left out: see
    /// [`set_leave_out_text_without_cmap`](Self::set_leave_out_text_without_cmap).
    pub fn leave_out_text_without_cmap(&self) -> bool {
        self.resolver.leave_out_text_without_cmap()
    }

    /// Number of pages in the document.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Page dimensions in points (width, height), accounting for rotation.
    ///
    /// The size of the [`PageArea`] set with
    /// [`set_page_area`](Self::set_page_area): the crop box by default.
    pub fn page_size(&self, page: usize) -> Result<(f64, f64), PdfError> {
        let info = self
            .pages
            .get(page)
            .ok_or(PdfError::PageOutOfRange(page, self.pages.len()))?;
        let [llx, lly, urx, ury] =
            page_boxes::resolve_page_area(&self.resolver, info, page, self.page_area)?;
        let (w, h) = ((urx - llx).abs(), (ury - lly).abs());
        match info.rotate.rem_euclid(360) {
            90 | 270 => Ok((h, w)),
            _ => Ok((w, h)),
        }
    }

    /// Get page info (MediaBox, CropBox, rotation, resources).
    pub fn page_info(&self, page: usize) -> Result<&PageInfo, PdfError> {
        self.pages
            .get(page)
            .ok_or(PdfError::PageOutOfRange(page, self.pages.len()))
    }

    /// Get the decompressed content stream bytes for a page.
    /// If the page has multiple content streams, they are concatenated
    /// with a newline separator.
    pub fn page_contents(&self, page: usize) -> Result<Vec<u8>, PdfError> {
        self.page_contents_within(page, None)
    }

    /// [`page_contents`](Self::page_contents), no longer than `limit`
    /// bytes when one is given: past it, decoding stops and the result is
    /// [`ContentLimit::ContentBytes`].
    fn page_contents_within(&self, page: usize, limit: Option<u64>) -> Result<Vec<u8>, PdfError> {
        let info = self
            .pages
            .get(page)
            .ok_or(PdfError::PageOutOfRange(page, self.pages.len()))?;

        if info.contents.is_empty() {
            return Ok(Vec::new());
        }

        let mut result = Vec::new();
        for (i, &(obj_num, gen_num)) in info.contents.iter().enumerate() {
            let separator = usize::from(i > 0 && !result.is_empty());
            let allowance = limit.map(|max| {
                usize::try_from(max.saturating_sub((result.len() + separator) as u64))
                    .unwrap_or(usize::MAX)
            });
            // Skip content stream refs that fail (e.g., dict without stream body
            // in malformed PDFs). Continue with remaining streams.
            let read = self
                .resolver
                .stream_data_within(obj_num, gen_num, allowance);
            if read.is_ok()
                && self
                    .resolver
                    .stream_cut_short(&PdfObj::Ref(obj_num, gen_num))
            {
                self.resolver.warn_content_on(
                    Some(page),
                    Severity::Warning,
                    format!(
                        "content stream {obj_num} {gen_num} is cut short by the end of the file; \
                         what it holds past that is missing"
                    ),
                );
            }
            match read {
                Ok(data) if result.is_empty() => result = data,
                Ok(data) => {
                    if separator == 1 {
                        result.push(b'\n');
                    }
                    result.extend_from_slice(&data);
                }
                Err(PdfError::ContentLimit(_)) => {
                    return Err(PdfError::ContentLimit(ContentLimit::ContentBytes(
                        limit.unwrap_or_default(),
                    )));
                }
                Err(e) => self.resolver.warn_content_on(
                    Some(page),
                    Severity::Error,
                    format!("content stream {obj_num} {gen_num} could not be read: {e}"),
                ),
            }
        }

        Ok(result)
    }

    /// Render a page to a DisplayList at the given DPI.
    ///
    /// The display list uses device-space coordinates (paths pre-transformed
    /// through the initial CTM). The initial CTM applies DPI scaling, Y-flip,
    /// `/Rotate`, and the offset of the [`PageArea`] set with
    /// [`set_page_area`](Self::set_page_area) — the crop box by default.
    pub fn render_page(&self, page: usize, dpi: f64) -> Result<DisplayList, PdfError> {
        self.build_display_list(page, dpi, self.image_resolution)
    }

    /// [`render_page`](Self::render_page), giving up once `cancelled` is
    /// set: for a viewer whose user has scrolled past the page, or a
    /// service with a deadline to keep.
    ///
    /// Returns `Ok(None)` when the page was abandoned, and the complete
    /// display list otherwise — never a partial one. Setting the flag is
    /// a request to stop that cannot be withdrawn: once it has been seen
    /// set the page is abandoned even if it is cleared again, so use a
    /// fresh flag (or clear it between calls) for the next page.
    ///
    /// The flag is read before each token of the page's content and of
    /// every form, pattern, glyph procedure and annotation appearance it
    /// draws, so the call returns as soon as the operator being carried
    /// out finishes. That is the limit of how promptly: one operator is
    /// not interrupted, and decoding a single very large image is one
    /// operator. To bound that as well, see
    /// [`set_max_image_pixels`](Self::set_max_image_pixels). What had been
    /// built is freed before the call returns, which on a page of millions
    /// of elements takes a noticeable fraction of a second.
    ///
    /// An abandoned page adds nothing to
    /// [`parse_warnings`](Self::parse_warnings) for the content it did not
    /// reach. Rasterising the list has its own flag: see
    /// `stet_render::RegionRender::render_parallel_cancellable`.
    ///
    /// ```no_run
    /// # use std::sync::atomic::{AtomicBool, Ordering};
    /// # use stet_pdf_reader::PdfDocument;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let doc = PdfDocument::from_owned(std::fs::read("document.pdf")?)?;
    /// let cancelled = AtomicBool::new(false);
    /// std::thread::scope(|scope| {
    ///     scope.spawn(|| {
    ///         std::thread::sleep(std::time::Duration::from_secs(20));
    ///         cancelled.store(true, Ordering::Relaxed);
    ///     });
    ///     match doc.render_page_cancellable(0, 150.0, &cancelled) {
    ///         Ok(Some(list)) => println!("{} elements", list.elements().len()),
    ///         Ok(None) => println!("gave up"),
    ///         Err(e) => println!("{e}"),
    ///     }
    /// });
    /// # Ok(())
    /// # }
    /// ```
    pub fn render_page_cancellable(
        &self,
        page: usize,
        dpi: f64,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<DisplayList>, PdfError> {
        self.build_display_list_until(page, dpi, self.image_resolution, Some(cancelled))
    }

    /// [`render_page`](Self::render_page), with the image resolution said
    /// by the caller: the paths that rasterise at once pass
    /// [`ImageResolution::Rendered`].
    fn build_display_list(
        &self,
        page: usize,
        dpi: f64,
        image_resolution: ImageResolution,
    ) -> Result<DisplayList, PdfError> {
        // With no flag to watch the page is always carried through.
        Ok(self
            .build_display_list_until(page, dpi, image_resolution, None)?
            .unwrap_or_default())
    }

    /// [`build_display_list`](Self::build_display_list), abandoned with
    /// `Ok(None)` once `cancel` is set.
    fn build_display_list_until(
        &self,
        page: usize,
        dpi: f64,
        image_resolution: ImageResolution,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Option<DisplayList>, PdfError> {
        let cancel_requested =
            || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed));
        let info = self
            .pages
            .get(page)
            .ok_or(PdfError::PageOutOfRange(page, self.pages.len()))?;
        // Content warnings raised from here on belong to this page.
        let _rendering = self.resolver.rendering_page(page);

        let [llx, lly, urx, ury] =
            page_boxes::resolve_page_area(&self.resolver, info, page, self.page_area)?;
        let (page_w, page_h) = ((urx - llx).abs(), (ury - lly).abs());

        // Build initial CTM: scale by dpi/72, Y-flip (PDF Y-up → device Y-down),
        // and offset by CropBox origin.
        let scale = dpi / 72.0;
        let ctm = match info.rotate.rem_euclid(360) {
            90 => {
                // Rotate 90° CW + Y-flip: (x,y) → (y*s, x*s)
                Matrix::new(0.0, scale, scale, 0.0, 0.0, 0.0).concat(&Matrix::translate(-llx, -lly))
            }
            180 => {
                // Rotate 180° + Y-flip = just X-flip
                Matrix::new(-scale, 0.0, 0.0, scale, page_w * scale, 0.0)
                    .concat(&Matrix::translate(-llx, -lly))
            }
            270 => {
                // Rotate 270° CW + Y-flip: (x,y) → ((page_h-y)*s, (page_w-x)*s)
                Matrix::new(0.0, -scale, -scale, 0.0, page_h * scale, page_w * scale)
                    .concat(&Matrix::translate(-llx, -lly))
            }
            _ => {
                // No rotation: scale + Y-flip + CropBox offset
                // PDF (0,0) at bottom-left → device (0, page_h*scale) at top-left
                Matrix::new(scale, 0.0, 0.0, -scale, -llx * scale, ury * scale)
            }
        };

        // Get page content stream
        if cancel_requested() {
            return Ok(None);
        }
        let content_data = self.page_contents_within(page, self.max_content_bytes)?;

        // Interpret content stream
        let mut interpreter = ContentInterpreter::new(
            &self.resolver,
            info.resources.clone(),
            ctm,
            self.icc(),
            self.font_provider.clone(),
            self.overprint,
            &self.ocg_off,
        );

        // Check if the page composites in CMYK — if so, RGB colors need
        // round-tripping through CMYK to match compositing in CMYK space
        // (mutes saturated out-of-gamut RGB colors).
        //
        // A page group of `/DeviceCMYK` does. PDF/X-4 files often omit the
        // page group's `/CS` but declare a CMYK destination via
        // /OutputIntents; treat those as having an implicit DeviceCMYK
        // group, so DeviceGray content (e.g. JBIG2 images marked
        // /ColorSpace /DeviceGray) is K-only-promoted to match DeviceCMYK
        // [0,0,0,K] fills painted alongside it (GWG 17.3 JBIG2 compression
        // test). A page group that names an RGB or gray space composites
        // in that space, output intent or not: Ghostscript blends such a
        // page in RGB.
        //
        // An `/ICCBased` CMYK page group is not taken as DeviceCMYK here:
        // it should round-trip colours through its own profile, not the
        // DeviceCMYK one, and doing so muted the greens of
        // `pdf_samples/5952.pdf` that Ghostscript keeps.
        use stet_graphics::display_list::GroupColorSpace;
        let page_dict_obj = self.resolver.resolve(info.obj_num, 0).ok();
        let page_dict = page_dict_obj.as_ref().and_then(|o| o.as_dict());
        // `/CS` may be an indirect reference to the name
        // (`pdf_samples/0000769.pdf`).
        let explicit_cmyk_group = page_dict
            .and_then(|d| d.get(b"Group"))
            .and_then(|g| self.resolver.deref(g).ok())
            .and_then(|g| g.as_dict()?.get(b"CS").cloned())
            .and_then(|cs| self.resolver.deref(&cs).ok())
            .is_some_and(|cs| cs.as_name() == Some(&b"DeviceCMYK"[..]));
        let page_group_cs = page_dict.map_or(GroupColorSpace::Inherited, |d| {
            interpreter.group_color_space(d)
        });
        let page_group_is_cmyk = match page_group_cs {
            GroupColorSpace::DeviceRGB | GroupColorSpace::DeviceGray => false,
            _ => explicit_cmyk_group || self.output_intent_icc.is_some(),
        };
        if page_group_is_cmyk {
            interpreter.set_page_group_cmyk();
        }
        // Stricter PDF/X compositing rules (DeviceGray-to-K promotion) only
        // apply when the document declares an output intent — those documents
        // opt into the output profile's paper white. Plain `/Group /CS
        // /DeviceCMYK` without an output intent (e.g. 3000_5.pdf, 2495.pdf)
        // is just a DeviceCMYK transparency group and must keep DeviceGray
        // rendering at exact RGB(g, g, g) so a `0.5 g` paint stays the
        // expected mid-gray instead of picking up the system profile's paper
        // white. The complementary `in_smask_form` guard inside the
        // interpreter handles the SMask-source exception that PDF/X documents
        // need (parse-time suppression mirroring `suspend_default_cmyk`).
        if self.output_intent_icc.is_some() {
            interpreter.set_pdfx_cmyk_intent();
        }
        interpreter.set_text_extraction(self.text_extraction);
        interpreter.set_annotation_filter(self.annotation_filter);
        interpreter.set_image_resolution(image_resolution);
        let corners = [(llx, lly), (urx, lly), (urx, ury), (llx, ury)]
            .map(|(x, y)| ctm.transform_point(x, y));
        interpreter.set_page_bounds([
            corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min),
            corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min),
            corners
                .iter()
                .map(|c| c.0)
                .fold(f64::NEG_INFINITY, f64::max),
            corners
                .iter()
                .map(|c| c.1)
                .fold(f64::NEG_INFINITY, f64::max),
        ]);
        interpreter.set_initial_rendering_intent(self.default_rendering_intent);
        if let Some(cancel) = cancel {
            interpreter.set_cancel_flag(cancel);
        }
        if let Some(limit) = self.max_content_bytes {
            interpreter.set_max_content_bytes(limit, content_data.len() as u64);
        }

        // Render page content
        if let Err(e) = interpreter.interpret_stream_public(&content_data) {
            self.resolver
                .warn_content(Severity::Error, format!("content stream error: {e}"));
        }
        // Unwind any unbalanced q's left by the content stream.
        interpreter.unwind_gstate_stack();

        // Render annotation appearance streams (form field values, stamps, etc.)
        if self.render_annotations && !info.annots.is_empty() {
            interpreter.reset_clip_for_annotations();
            for &(n, g) in &info.annots {
                if interpreter.was_cancelled() || interpreter.content_limit().is_some() {
                    break;
                }
                let _ = interpreter.render_annotation(n, g);
            }
        }

        // Still within the page, so that these are reported for it.
        self.note_icc_diagnostics(Some(page));
        if let Some(limit) = interpreter.content_limit() {
            return Err(PdfError::ContentLimit(limit));
        }
        if interpreter.was_cancelled() {
            return Ok(None);
        }
        let mut dl = interpreter.into_display_list();
        if page_group_is_cmyk {
            dl.set_page_group_color_space(stet_graphics::display_list::GroupColorSpace::DeviceCMYK);
        }
        Ok(Some(dl))
    }

    /// Render a page to RGBA pixel data at the given DPI.
    ///
    /// Returns (pixel_data, width, height). Pixel data is RGBA, 4 bytes per pixel.
    #[cfg(feature = "render")]
    pub fn render_page_to_rgba(
        &self,
        page: usize,
        dpi: f64,
    ) -> Result<(Vec<u8>, u32, u32), PdfError> {
        self.render_page_to_rgba_with_layers(page, dpi, &LayerSet::new())
    }

    /// Like [`render_page_to_rgba`](Self::render_page_to_rgba) but
    /// consults the supplied [`LayerSet`] when evaluating each
    /// `OcgGroup`'s visibility.
    ///
    /// Pass an empty `LayerSet::new()` (or use the plain
    /// `render_page_to_rgba`) to fall back to each layer's
    /// `default_visible` baked from the document's default
    /// configuration. Use [`layers::layer_set_from_document`] or
    /// [`layers::layer_set_from_configuration`] to build a populated
    /// set, then mutate it with `set` / `clear` before passing it
    /// here.
    #[cfg(feature = "render")]
    pub fn render_page_to_rgba_with_layers(
        &self,
        page: usize,
        dpi: f64,
        layer_set: &LayerSet,
    ) -> Result<(Vec<u8>, u32, u32), PdfError> {
        self.render_page_to_rgba_with_background(page, dpi, layer_set, PageBackground::White)
    }

    /// Like [`render_page_to_rgba_with_layers`](Self::render_page_to_rgba_with_layers)
    /// but can leave the page transparent.
    ///
    /// With [`PageBackground::Transparent`], every pixel no mark covers is
    /// left at alpha 0 instead of white paper, and the pixel data is straight
    /// (non-premultiplied) RGBA — for a PDF placed over other content, such
    /// as artwork in a page layout. [`PageBackground::White`] renders exactly
    /// as `render_page_to_rgba_with_layers` does.
    #[cfg(feature = "render")]
    pub fn render_page_to_rgba_with_background(
        &self,
        page: usize,
        dpi: f64,
        layer_set: &LayerSet,
        background: PageBackground,
    ) -> Result<(Vec<u8>, u32, u32), PdfError> {
        let (page_w, page_h) = self.page_size(page)?;
        let scale = dpi / 72.0;
        let pixel_w = (page_w * scale).round() as u32;
        let pixel_h = (page_h * scale).round() as u32;

        // The list is rasterised here, at this resolution, and dropped: no
        // image need be decoded beyond the size it is drawn at.
        let display_list = self.build_display_list(page, dpi, ImageResolution::Rendered)?;

        let rgba = stet_render::render_to_rgba_with_background(
            &display_list,
            pixel_w,
            pixel_h,
            dpi,
            Some(self.icc()),
            false,
            layer_set,
            background,
        );
        self.note_icc_diagnostics(Some(page));

        Ok((rgba, pixel_w, pixel_h))
    }

    /// Move what the document's colour cache has reported into the
    /// document's warnings, as [`ParsePhase::Content`] for `page`, or for no
    /// page when the profile at fault is the document's and not a page's.
    fn note_icc_diagnostics(&self, page: Option<usize>) {
        let pending = match self.icc_diagnostics.lock() {
            Ok(mut pending) => std::mem::take(&mut *pending),
            Err(_) => return,
        };
        for message in pending {
            self.resolver.warn_content_on(
                page,
                Severity::Warning,
                format!("ICC profile: {message}"),
            );
        }
    }

    /// Access the ICC color profile cache.
    ///
    /// For a document opened without one, the reader's own: with the
    /// system's CMYK profile, or stet's when the system has none or
    /// [`set_host_files`](Self::set_host_files) is off.
    pub fn icc_cache(&self) -> &IccCache {
        self.icc()
    }

    /// The document's color cache, made when it is first needed for a
    /// document opened without one. The system's CMYK profile is looked
    /// for only then, so that a document told not to read the machine's
    /// files before its first page never does.
    fn icc(&self) -> &IccCache {
        self.icc_cache.get_or_init(|| {
            let mut cache = if self.host_files() {
                default_icc_cache()
            } else {
                own_icc_cache()
            };
            cache.set_diagnostic_sink(Some(icc_diagnostic_sink(&self.icc_diagnostics)));
            cache
        })
    }

    /// Decompressed ICC profile bytes from the PDF's OutputIntent, if any.
    /// PDF/X files declare their intended CMYK rendering space here (e.g.
    /// ISO Coated v2 300% (ECI)); using it at render time matches the
    /// document author's colour expectations, which system-default profiles
    /// (GS `default_cmyk.icc`, FOGRA39) often approximate only coarsely.
    pub fn output_intent_icc(&self) -> Option<&[u8]> {
        self.output_intent_icc.as_deref()
    }

    /// Register the PDF's OutputIntent ICC profile as the default CMYK profile
    /// in this document's ICC cache, replacing whatever was loaded from
    /// `search_system_cmyk_profile`. Returns `true` when the profile was
    /// present and registered.
    pub fn apply_output_intent_as_default_cmyk(&mut self) -> bool {
        if self.output_intent_icc.is_none() {
            return false;
        }
        // The cache is changed, so it is the document's from now on, and
        // the reader does not make it again.
        self.icc();
        self.icc_cache_is_default = false;
        let (Some(bytes), Some(icc_cache)) =
            (self.output_intent_icc.as_deref(), self.icc_cache.get_mut())
        else {
            return false;
        };
        // Compute the profile hash and install it as the default CMYK BEFORE
        // registering, so the proofing-chain logic in `register_profile` sees
        // this profile as the OutputIntent (and skips chaining it through
        // itself). Then enable proofing for any later ICCBased profiles —
        // they will be color-managed through this OutputIntent so their
        // colours converge with DeviceCMYK paints at the final
        // `OutputIntent → sRGB` stage.
        let hash = stet_graphics::icc::IccCache::hash_profile(bytes);
        icc_cache.set_system_cmyk(bytes, hash);
        icc_cache.set_proofing_enabled(true);
        if icc_cache.register_profile(bytes).is_none() {
            // Registration failed — undo the partial install so the cache
            // doesn't claim a profile it can't actually use.
            icc_cache.set_proofing_enabled(false);
            return false;
        }
        // Pre-warm the sRGB → CMYK reverse transform so band renderers, which
        // hold an `&IccCache`, can call `convert_rgb_to_cmyk_readonly` from the
        // parallel CMYK buffer's non-CMYK painter path. Without this the
        // readonly call returns `None` and the renderer falls back to the
        // PLRM `(1-r, 1-g, 1-b, 0)` formula — which produces CMYK with no
        // K and asymmetric C/M/Y, so a Lab/sRGB neutral gray no longer round-
        // trips to a neutral gray when a downstream CMYK-group blend (e.g.
        // GWG 22.1's ColorBurn form over a Lab BG) reads from the buffer.
        // The viewer's `build_icc_cache_for_list` already calls this; doing
        // it here keeps the PNG path and the viewer in lockstep.
        icc_cache.prepare_reverse_cmyk();
        // Also pre-build the `Lab → OI CMYK` samplers so Lab fills can take
        // a direct ACE-style path through the OI's B2A LUTs, instead of going
        // through Lab → sRGB → ICC reverse (which drifts under CMYK-group
        // blends — same GWG 22.1 ColorBurn pattern as above).
        icc_cache.prepare_lab_to_oi_cmyk();
        true
    }

    /// Parse every entry in `/Catalog /OutputIntents` into round-tripable
    /// records. Unlike [`output_intent_icc`](Self::output_intent_icc), which
    /// is a renderer optimization that only captures CMYK profile bytes,
    /// this preserves all output intents (any color space) with their full
    /// metadata so the PDF writer can emit a faithful `/OutputIntents`
    /// chain in the output catalog.
    pub fn output_intents(&self) -> Vec<OutputIntentRecord> {
        parse_output_intents_full(&self.resolver)
    }

    /// Access the resolver for arbitrary object lookups.
    pub fn resolver(&self) -> &Resolver<'a> {
        &self.resolver
    }

    /// Access page info list.
    pub fn pages(&self) -> &[PageInfo] {
        &self.pages
    }

    /// Document metadata: the trailer's `/Info` dict (title, author,
    /// dates, etc.) and the catalog's `/Metadata` XMP stream.
    ///
    /// Parsed lazily on first call and cached. All fields are optional;
    /// a document without an `/Info` dict still returns a value with
    /// every field empty.
    pub fn metadata(&self) -> &DocumentMetadata {
        self.metadata_cache
            .get_or_init(|| metadata::parse_document_metadata(&self.resolver))
    }

    /// Viewer preferences: how the document hints it should be displayed
    /// (page layout, page mode, hide-toolbar, fit-window, print
    /// preferences, etc.).
    ///
    /// Parsed lazily on first call and cached. Fields default per the
    /// PDF spec when the corresponding entries are absent.
    pub fn viewer_preferences(&self) -> &ViewerPreferences {
        self.viewer_prefs_cache
            .get_or_init(|| viewer_prefs::parse_viewer_preferences(&self.resolver))
    }

    /// Document outline (bookmarks) as a tree of [`OutlineItem`]s.
    ///
    /// Returns an empty slice if the document has no outline. Parsed
    /// lazily on first call and cached. Cycles, broken `/First`/`/Next`
    /// chains, and pathological depth are tolerated by hard caps;
    /// each truncation pushes a warning visible through
    /// [`parse_warnings`](Self::parse_warnings).
    pub fn outline(&self) -> &[OutlineItem] {
        self.outline_cache.get_or_init(|| {
            outline::parse_outline_tree(&self.resolver, &self.pages, self.resolver.warnings())
        })
    }

    /// All named destinations in the document, merged from both
    /// `/Catalog /Dests` (legacy) and `/Catalog /Names /Dests` (name
    /// tree). Legacy entries take precedence on key conflict per
    /// ISO 32000-2 §12.3.2.3.
    ///
    /// Parsed lazily on first call and cached. Returns an empty map
    /// when neither source is present.
    pub fn destinations(&self) -> &HashMap<String, Destination> {
        self.destinations_cache
            .get_or_init(|| destination::parse_named_destinations(&self.resolver, &self.pages))
    }

    /// Resolve a named destination by name to its explicit
    /// destination.
    ///
    /// Looks up the document's full name table (legacy + name tree).
    /// If the looked-up entry is itself another named destination
    /// (legal but unusual), the chain is **not** followed — the
    /// caller receives the raw `NamedDest`. This avoids cycles
    /// without bookkeeping.
    pub fn resolve_named_destination(&self, name: &str) -> Option<Destination> {
        self.destinations().get(name).cloned()
    }

    /// Annotations attached to `page` (0-based).
    ///
    /// Returns an empty slice when the page has no annotations.
    /// Parsed lazily on first call **per page** and cached, so a
    /// 1000-page document with annotations only on a handful of
    /// pages doesn't pay to parse the rest.
    ///
    /// Returns `Err(PdfError::PageOutOfRange)` if `page >= page_count()`.
    pub fn page_annotations(&self, page: usize) -> Result<&[Annotation], PdfError> {
        if page >= self.pages.len() {
            return Err(PdfError::PageOutOfRange(page, self.pages.len()));
        }
        let cell = &self.page_annotations_cache[page];
        let annots = cell.get_or_init(|| {
            annotations::parse_page_annotations(
                &self.resolver,
                &self.pages,
                page,
                self.resolver.warnings(),
            )
        });
        Ok(annots.as_slice())
    }

    /// AcroForm — interactive form catalog with field tree, default
    /// appearance, calculation order, and signature flags.
    ///
    /// Returns `None` when the document has no `/AcroForm` (most PDFs
    /// don't). Parsed lazily on first call and cached.
    ///
    /// Each terminal [`FormField`] carries the object numbers of its
    /// widget annotations
    /// ([`FormField::widget_obj_nums`](crate::FormField)); cross-link
    /// with [`page_annotations`](Self::page_annotations) to fetch
    /// renderable widget data.
    pub fn form(&self) -> Option<&FormCatalog> {
        self.form_cache
            .get_or_init(|| form_fields::parse_acroform(&self.resolver, self.resolver.warnings()))
            .as_ref()
    }

    /// The non-fatal problems found in the document so far.
    ///
    /// Two kinds arrive here. The structural accessors report outline
    /// cycles, dropped annotations (missing `/Rect`), form-field tree
    /// truncations and the like, when each is first called. Rendering
    /// reports what went wrong in a page's content — a content stream
    /// error, a font that would not load, an image decoded only in part —
    /// as [`ParsePhase::Content`] with the page as its location, when the
    /// page is first rendered. Neither repeats: a cached accessor and a
    /// page rendered again add nothing. An ICC profile that could not be
    /// used — one that does not parse, or is in a colour space the reader
    /// does not convert from — is reported the same way, for the page that
    /// uses it. The reader prints nothing to stderr; this list is where
    /// its diagnostics go.
    ///
    /// Returns a borrow of the underlying slice — drop the returned
    /// `Ref` before calling an accessor or rendering a page. A warning
    /// raised while the borrow is held is not recorded.
    pub fn parse_warnings(&self) -> std::cell::Ref<'_, [ParseWarning]> {
        // Anything the colour cache reported outside a page: the output
        // intent's profile, or a conversion made by the caller.
        self.note_icc_diagnostics(None);
        self.resolver.warnings().borrow_slice()
    }

    /// Page geometry for a page (0-based) — all five PDF page boxes
    /// (MediaBox, CropBox, BleedBox, TrimBox, ArtBox) plus rotation,
    /// user unit, and presentation hints.
    ///
    /// Returns `Err(PdfError::PageOutOfRange)` if `page >= page_count()`.
    pub fn page_boxes(&self, page: usize) -> Result<PageBoxes, PdfError> {
        page_boxes::parse_page_boxes(&self.resolver, &self.pages, page)
            .ok_or(PdfError::PageOutOfRange(page, self.pages.len()))
    }

    /// All file attachments declared in the catalog's
    /// `/Names /EmbeddedFiles` name tree, keyed by attachment name.
    ///
    /// Parsed lazily on first call and cached. Returns an empty map
    /// when the document has no embedded files. Use
    /// [`embedded_file_bytes`](Self::embedded_file_bytes) to read the
    /// underlying bytes of an attachment on demand.
    pub fn embedded_files(&self) -> &HashMap<String, EmbeddedFile> {
        self.embedded_files_cache
            .get_or_init(|| embedded_files::parse_embedded_files(&self.resolver))
    }

    /// Read the decompressed bytes of a named embedded file.
    ///
    /// Returns `Err(PdfError::Other(...))` if the name is unknown.
    pub fn embedded_file_bytes(&self, name: &str) -> Result<Vec<u8>, PdfError> {
        let ef = self
            .embedded_files()
            .get(name)
            .ok_or_else(|| PdfError::Other(format!("embedded file not found: {name}")))?;
        embedded_files::decode_embedded_file_stream(
            &self.resolver,
            ef.stream_obj_num,
            ef.stream_gen_num,
        )
    }

    /// All Optional Content Groups (layers) declared by the document.
    ///
    /// Each [`Layer`] carries the OCG's display name, intent, lock
    /// state, full `/Usage` sub-dict, and its initial visibility under
    /// the default configuration. The hierarchy (`/Order`), alternate
    /// configurations, and runtime visibility overrides land in later
    /// phases of the layers API.
    ///
    /// Returns an empty slice when the document has no `/OCProperties`.
    /// Parsed lazily on first call and cached.
    pub fn layers(&self) -> &[Layer] {
        self.layers_cache
            .get_or_init(|| {
                layers::metadata::parse_layers(&self.resolver, self.resolver.warnings())
            })
            .as_slice()
    }

    /// Look up a single layer by its OCG object number.
    ///
    /// Useful when the caller already has an `ocg_id` from a display
    /// list `OcgGroup` element and wants the layer's metadata.
    pub fn layer(&self, ocg_id: u32) -> Option<&Layer> {
        self.layers().iter().find(|l| l.ocg_id == ocg_id)
    }

    /// All layer configurations declared by the document.
    ///
    /// Index 0 is always the default configuration (`/OCProperties /D`);
    /// indices 1..N are the entries of `/OCProperties /Configs` in the
    /// order they appear. Returns an empty slice when the document has
    /// no `/OCProperties`.
    ///
    /// Parsed lazily on first call and cached.
    pub fn configurations(&self) -> &[Configuration] {
        self.configurations_cache
            .get_or_init(|| {
                layers::configuration::parse_configurations(
                    &self.resolver,
                    self.resolver.warnings(),
                )
            })
            .as_slice()
    }

    /// The default configuration (`/OCProperties /D`).
    ///
    /// Returns `None` when the document has no `/OCProperties` at all.
    pub fn default_configuration(&self) -> Option<&Configuration> {
        self.configurations().first()
    }

    /// Look up a configuration by index — `0` for the default, `1..N`
    /// for alternates in the order they appear in `/Configs`.
    pub fn configuration(&self, index: usize) -> Option<&Configuration> {
        self.configurations().get(index)
    }

    /// The default configuration's `/Order` hierarchy.
    ///
    /// Convenience for layer-panel UIs that want the tree without
    /// traversing through [`default_configuration`](Self::default_configuration).
    /// Returns an empty tree when the document has no `/OCProperties`
    /// or no `/Order` on the default config.
    pub fn layer_tree(&self) -> LayerTree {
        self.default_configuration()
            .map(|c| c.order.clone())
            .unwrap_or_default()
    }

    /// Build a [`LayerSet`] for rendering under a specific
    /// [`RenderIntent`].
    ///
    /// Starts from the document's default configuration (every layer
    /// at its `default_visible` state) and applies every `/AS`
    /// automatic-state rule whose `/Event` matches the requested
    /// intent. Pass the result to
    /// [`render_page_to_rgba_with_layers`](Self::render_page_to_rgba_with_layers)
    /// (or any other consumer of `LayerSet`) to honour
    /// "print-only" / "view-only" / "export-only" layer hints in the
    /// document.
    pub fn layer_set_for(&self, intent: RenderIntent) -> LayerSet {
        layers::layer_set_for(self, intent)
    }
}

/// Parse the default OFF set from the catalog's OCProperties.
/// Returns a set of object numbers for OCGs that are OFF by default.
/// OCGs not listed in either /ON or /OFF are considered ON (PDF spec default).
fn parse_ocg_off(resolver: &Resolver) -> HashSet<u32> {
    let mut off = HashSet::new();

    // Get catalog — try trailer /Root first, fall back to scanning if it
    // doesn't look like a catalog (corrupt incremental updates can swap
    // /Root and /Info, leaving Root pointing at the Info dict).
    let mut catalog_owned;
    let catalog_dict = if let Some(root_ref) = resolver.trailer().get_ref(b"Root") {
        if let Ok(c) = resolver.resolve(root_ref.0, root_ref.1) {
            catalog_owned = c;
            match catalog_owned.as_dict() {
                Some(d) if d.get(b"OCProperties").is_some() => d,
                _ => match find_catalog(resolver) {
                    Some(c) => {
                        catalog_owned = c;
                        catalog_owned.as_dict().unwrap()
                    }
                    None => return off,
                },
            }
        } else {
            return off;
        }
    } else {
        return off;
    };

    // Get OCProperties -> D (default configuration) -> OFF array
    let oc_props = match catalog_dict.get(b"OCProperties") {
        Some(obj) => match resolver.deref(obj) {
            Ok(o) => o,
            Err(_) => return off,
        },
        None => return off,
    };
    let oc_dict = match oc_props.as_dict() {
        Some(d) => d,
        None => return off,
    };
    let d_obj = match oc_dict.get(b"D") {
        Some(obj) => match resolver.deref(obj) {
            Ok(o) => o,
            Err(_) => return off,
        },
        None => return off,
    };
    let d_dict = match d_obj.as_dict() {
        Some(d) => d,
        None => return off,
    };

    // Collect object numbers from /OFF array (may be an indirect reference)
    if let Some(off_obj) = d_dict.get(b"OFF") {
        let off_resolved = resolver.deref(off_obj).unwrap_or_else(|_| off_obj.clone());
        if let Some(off_arr) = off_resolved.as_array() {
            for obj in off_arr {
                if let Some((num, _gen)) = obj.as_ref() {
                    off.insert(num);
                }
            }
        }
    }

    off
}

/// Extract the decompressed ICC profile bytes from the first PDF/X
/// OutputIntent whose `/DestOutputProfile` is a CMYK ICC stream.
///
/// PDF/X files declare their intended CMYK rendering profile (e.g. "ISO
/// Coated v2 300% (ECI)") via `/Catalog/OutputIntents` with an embedded
/// `/DestOutputProfile` stream. Using that profile at render time matches
/// the author's colour expectations; the system-default profiles used as
/// fallback (GS `default_cmyk.icc`, FOGRA39) only approximate it.
fn parse_output_intent_icc(resolver: &Resolver) -> Option<Vec<u8>> {
    let mut catalog_owned;
    let catalog_dict = if let Some(root_ref) = resolver.trailer().get_ref(b"Root") {
        if let Ok(c) = resolver.resolve(root_ref.0, root_ref.1) {
            catalog_owned = c;
            match catalog_owned.as_dict() {
                Some(d) if d.get(b"OutputIntents").is_some() => d,
                _ => {
                    catalog_owned = find_catalog(resolver)?;
                    catalog_owned.as_dict()?
                }
            }
        } else {
            catalog_owned = find_catalog(resolver)?;
            catalog_owned.as_dict()?
        }
    } else {
        catalog_owned = find_catalog(resolver)?;
        catalog_owned.as_dict()?
    };

    let intents_obj = resolver.deref(catalog_dict.get(b"OutputIntents")?).ok()?;
    let intents_arr = intents_obj.as_array()?;
    for entry in intents_arr {
        let intent = match resolver.deref(entry) {
            Ok(o) => o,
            Err(_) => continue,
        };
        let Some(intent_dict) = intent.as_dict() else {
            continue;
        };
        let Some(profile_obj) = intent_dict.get(b"DestOutputProfile") else {
            continue;
        };
        let Ok(bytes) = resolver.stream_data_from_obj(profile_obj) else {
            continue;
        };
        // ICC header: color space at offset 16, 'acsp' magic at offset 36.
        if bytes.len() >= 40 && &bytes[36..40] == b"acsp" && &bytes[16..20] == b"CMYK" {
            return Some(bytes);
        }
    }
    None
}

/// Parse every entry in `/Catalog /OutputIntents` into
/// [`OutputIntentRecord`]s, preserving all the descriptive metadata and
/// any color space (Gray / RGB / CMYK / Lab) of the embedded ICC profile.
/// The PDF writer uses this to emit a faithful `/OutputIntents` chain
/// during PDF→PDF round-tripping.
fn parse_output_intents_full(resolver: &Resolver) -> Vec<OutputIntentRecord> {
    // Walk the same path as `parse_output_intent_icc` to find the
    // catalog dict containing /OutputIntents. Returns Vec::new() when no
    // intents are declared.
    let catalog_obj = match resolver.trailer().get_ref(b"Root") {
        Some(root_ref) => match resolver.resolve(root_ref.0, root_ref.1) {
            Ok(c)
                if c.as_dict()
                    .is_some_and(|d| d.get(b"OutputIntents").is_some()) =>
            {
                c
            }
            _ => match find_catalog(resolver) {
                Some(c) => c,
                None => return Vec::new(),
            },
        },
        None => match find_catalog(resolver) {
            Some(c) => c,
            None => return Vec::new(),
        },
    };
    let Some(catalog_dict) = catalog_obj.as_dict() else {
        return Vec::new();
    };
    let Some(intents_ref) = catalog_dict.get(b"OutputIntents") else {
        return Vec::new();
    };
    let Ok(intents_obj) = resolver.deref(intents_ref) else {
        return Vec::new();
    };
    let Some(intents_arr) = intents_obj.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in intents_arr {
        let intent = match resolver.deref(entry) {
            Ok(o) => o,
            Err(_) => continue,
        };
        let Some(intent_dict) = intent.as_dict() else {
            continue;
        };
        let subtype = intent_dict
            .get_name(b"S")
            .map(|n| n.to_vec())
            .unwrap_or_else(|| b"GTS_PDFX".to_vec());
        let (profile_bytes, n) = match intent_dict.get(b"DestOutputProfile") {
            Some(profile_obj) => match resolver.stream_data_from_obj(profile_obj) {
                Ok(bytes) if bytes.len() >= 40 && &bytes[36..40] == b"acsp" => {
                    let n = match &bytes[16..20] {
                        b"GRAY" => 1,
                        b"RGB " => 3,
                        b"CMYK" => 4,
                        b"Lab " => 3,
                        _ => 3,
                    };
                    (Some(std::sync::Arc::new(bytes)), n)
                }
                _ => (None, 0),
            },
            None => (None, 0),
        };
        let get_string = |key: &[u8]| -> Option<Vec<u8>> {
            intent_dict.get(key).and_then(|o| match resolver.deref(o) {
                Ok(PdfObj::Str(s)) => Some(s),
                _ => None,
            })
        };
        out.push(OutputIntentRecord {
            subtype,
            output_condition_identifier: get_string(b"OutputConditionIdentifier"),
            output_condition: get_string(b"OutputCondition"),
            registry_name: get_string(b"RegistryName"),
            info: get_string(b"Info"),
            dest_output_profile: profile_bytes,
            n,
        });
    }
    out
}

/// Scan all objects to find the real Catalog dict (has /Type /Catalog).
/// Used when the trailer's /Root points to the wrong object.
pub(crate) fn find_catalog(resolver: &Resolver) -> Option<PdfObj> {
    for obj_num in resolver.object_numbers() {
        if let Ok(obj) = resolver.resolve(obj_num, 0)
            && let Some(dict) = obj.as_dict()
            && dict.get_name(b"Type") == Some(b"Catalog")
            && dict.get(b"Pages").is_some()
        {
            return Some(obj);
        }
    }
    None
}

/// Check for `%PDF-` header within the first 1024 bytes.
/// The PDF spec (§7.5.2) allows data before the header.
fn has_pdf_header(data: &[u8]) -> bool {
    let search_range = data.len().min(1024);
    data[..search_range].windows(5).any(|w| w == b"%PDF-")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cache with no CMYK profile, as the system search leaves it on a
    /// machine that has none, is given stet's own.
    #[test]
    fn a_cache_with_no_cmyk_profile_gets_stets_own() {
        let mut cache = IccCache::new();
        ensure_cmyk_profile(&mut cache);
        assert_eq!(
            cache.default_cmyk_hash(),
            Some(&IccCache::hash_profile(OWN_CMYK_PROFILE))
        );
    }

    #[test]
    fn not_a_pdf() {
        let result = PdfDocument::from_bytes(b"not a pdf");
        assert!(matches!(result, Err(PdfError::NotAPdf)));
    }

    #[test]
    fn parse_minimal_pdf() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert_eq!(doc.page_count(), 1);

        let (w, h) = doc.page_size(0).unwrap();
        assert_eq!(w, 612.0);
        assert_eq!(h, 792.0);
    }

    #[test]
    fn page_out_of_range() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert!(matches!(
            doc.page_size(5),
            Err(PdfError::PageOutOfRange(5, 1))
        ));
    }

    #[test]
    fn page_contents_empty() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let contents = doc.page_contents(0).unwrap();
        // Our minimal PDF has no content stream
        assert!(contents.is_empty());
    }

    #[test]
    #[ignore]
    fn dump_display_list() {
        use stet_fonts::geometry::PsPath;
        use stet_graphics::display_list::{DisplayElement, DisplayList};

        fn path_bbox(path: &PsPath) -> String {
            use stet_fonts::geometry::PathSegment;
            let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for seg in &path.segments {
                let pts: Vec<(f64, f64)> = match seg {
                    PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => vec![(*x, *y)],
                    PathSegment::CurveTo {
                        x1,
                        y1,
                        x2,
                        y2,
                        x3,
                        y3,
                    } => vec![(*x1, *y1), (*x2, *y2), (*x3, *y3)],
                    PathSegment::ClosePath => vec![],
                };
                for (px, py) in pts {
                    x0 = x0.min(px);
                    y0 = y0.min(py);
                    x1 = x1.max(px);
                    y1 = y1.max(py);
                }
            }
            format!("bbox=({:.0},{:.0},{:.0},{:.0})", x0, y0, x1, y1)
        }

        fn dump(list: &DisplayList, depth: usize) {
            let indent = "  ".repeat(depth);
            for (i, elem) in list.elements().iter().enumerate() {
                match elem {
                    DisplayElement::Fill { path, params } => {
                        let c = &params.color;
                        let cmyk_str = if let Some((c2, m, y, k)) = params.color.native_cmyk {
                            format!(" cmyk=({:.2},{:.2},{:.2},{:.2})", c2, m, y, k)
                        } else {
                            String::new()
                        };
                        eprintln!(
                            "{indent}[{i}] Fill rgb=({:.2},{:.2},{:.2}){} op={} opm={} ch=0x{:x} a={:.2} {}",
                            c.r,
                            c.g,
                            c.b,
                            cmyk_str,
                            params.overprint,
                            params.overprint_mode,
                            params.painted_channels,
                            params.alpha,
                            path_bbox(path)
                        );
                    }
                    DisplayElement::Stroke { path, params } => {
                        let c = &params.color;
                        eprintln!(
                            "{indent}[{i}] Stroke rgb=({:.2},{:.2},{:.2}) {}",
                            c.r,
                            c.g,
                            c.b,
                            path_bbox(path)
                        );
                    }
                    DisplayElement::Clip { path, .. } => {
                        eprintln!("{indent}[{i}] Clip {}", path_bbox(path))
                    }
                    DisplayElement::InitClip => eprintln!("{indent}[{i}] InitClip"),
                    DisplayElement::Image { params, .. } => {
                        eprintln!("{indent}[{i}] Image {}x{}", params.width, params.height);
                    }
                    DisplayElement::ErasePage => eprintln!("{indent}[{i}] ErasePage"),
                    DisplayElement::AxialShading { params } => {
                        eprintln!(
                            "{indent}[{i}] AxialShading cs={:?} stops={}",
                            params.color_space,
                            params.color_stops.len()
                        );
                    }
                    DisplayElement::RadialShading { params } => {
                        eprintln!(
                            "{indent}[{i}] RadialShading cs={:?} stops={} ext=({},{}) c0=({:.1},{:.1}) r0={:.1} c1=({:.1},{:.1}) r1={:.1} bbox={:?} op={} ch=0x{:x}",
                            params.color_space,
                            params.color_stops.len(),
                            params.extend_start,
                            params.extend_end,
                            params.x0,
                            params.y0,
                            params.r0,
                            params.x1,
                            params.y1,
                            params.r1,
                            params.bbox,
                            params.overprint,
                            params.painted_channels
                        );
                        // Print first and last stop
                        if let Some(first) = params.color_stops.first() {
                            eprintln!(
                                "{indent}  stop[0]: pos={:.3} rgb=({:.3},{:.3},{:.3}) raw={:?}",
                                first.position,
                                first.color.r,
                                first.color.g,
                                first.color.b,
                                first.raw_components
                            );
                        }
                        if let Some(last) = params.color_stops.last() {
                            eprintln!(
                                "{indent}  stop[{}]: pos={:.3} rgb=({:.3},{:.3},{:.3}) raw={:?}",
                                params.color_stops.len() - 1,
                                last.position,
                                last.color.r,
                                last.color.g,
                                last.color.b,
                                last.raw_components
                            );
                        }
                        // Print mid stop
                        let mid = params.color_stops.len() / 2;
                        if mid > 0 && mid < params.color_stops.len() - 1 {
                            let s = &params.color_stops[mid];
                            eprintln!(
                                "{indent}  stop[{mid}]: pos={:.3} rgb=({:.3},{:.3},{:.3}) raw={:?}",
                                s.position, s.color.r, s.color.g, s.color.b, s.raw_components
                            );
                        }
                    }
                    DisplayElement::MeshShading { .. } => eprintln!("{indent}[{i}] MeshShading"),
                    DisplayElement::PatchShading { .. } => eprintln!("{indent}[{i}] PatchShading"),
                    DisplayElement::PatternFill { .. } => eprintln!("{indent}[{i}] PatternFill"),
                    DisplayElement::Text { .. } => eprintln!("{indent}[{i}] Text"),
                    DisplayElement::TextRun { params } => eprintln!(
                        "{indent}[{i}] TextRun {:?} ({} glyphs)",
                        params.text,
                        params.glyphs.len()
                    ),
                    DisplayElement::Group { elements, params } => {
                        eprintln!(
                            "{indent}[{i}] Group iso={} ko={} blend={} a={:.2} bbox=({:.0},{:.0},{:.0},{:.0}) children={}",
                            params.isolated,
                            params.knockout,
                            params.blend_mode,
                            params.alpha,
                            params.bbox[0],
                            params.bbox[1],
                            params.bbox[2],
                            params.bbox[3],
                            elements.len()
                        );
                        dump(elements, depth + 1);
                    }
                    DisplayElement::SoftMasked {
                        mask,
                        content,
                        params,
                        ..
                    } => {
                        eprintln!(
                            "{indent}[{i}] SoftMasked {:?} mask={} content={}",
                            params.subtype,
                            mask.len(),
                            content.len()
                        );
                        eprintln!("{indent}  MASK:");
                        dump(mask, depth + 2);
                        eprintln!("{indent}  CONTENT:");
                        dump(content, depth + 2);
                    }
                    DisplayElement::OcgGroup {
                        elements,
                        visibility,
                    } => {
                        eprintln!(
                            "{indent}[{i}] OcgGroup vis={:?} children={}",
                            visibility,
                            elements.len()
                        );
                        dump(elements, depth + 1);
                    }
                    _ => {}
                }
            }
        }

        let data = std::fs::read("../../pdf_samples/PDFX-ready_Output-Test_X4.pdf").unwrap();
        let doc = PdfDocument::from_bytes(&data).unwrap();
        let dl = doc.render_page(0, 72.0).unwrap();
        eprintln!("=== Display list: {} top-level elements ===", dl.len());
        dump(&dl, 0);
    }

    /// Build a minimal PDF with a 3-node outline tree: a parent
    /// "Chapter 1" with two children "Section 1.1" and "Section 1.2".
    /// Used to exercise the outline walker end-to-end.
    fn build_pdf_with_outline() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog (with /Outlines ref)
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>\nendobj\n",
        );
        // 2: Pages
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // 3: Page
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        // 4: Outlines (root): /First and /Last both point to obj 5
        push_obj(
            &mut pdf,
            b"4 0 obj\n<< /Type /Outlines /First 5 0 R /Last 5 0 R /Count 3 >>\nendobj\n",
        );
        // 5: Outline "Chapter 1" (open, two children)
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /Title (Chapter 1) /Parent 4 0 R /First 6 0 R /Last 7 0 R \
              /Count 2 /Dest [3 0 R /Fit] /F 2 >>\nendobj\n",
        );
        // 6: Outline "Section 1.1"
        push_obj(
            &mut pdf,
            b"6 0 obj\n<< /Title (Section 1.1) /Parent 5 0 R /Next 7 0 R \
              /Dest [3 0 R /XYZ 72 700 1.0] /C [0.2 0.3 0.4] >>\nendobj\n",
        );
        // 7: Outline "Section 1.2"
        push_obj(
            &mut pdf,
            b"7 0 obj\n<< /Title (Section 1.2) /Parent 5 0 R /Prev 6 0 R \
              /A << /S /URI /URI (https://example.com) >> /F 1 >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 8\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 8 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    /// Build a one-page PDF whose content stream is `content`, with an
    /// ExtGState `/GSsat` that sets `/RI /Saturation`.
    fn build_pdf_with_content(content: &[u8]) -> Vec<u8> {
        let objects: [Vec<u8>; 4] = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
              /Resources << /ExtGState << /GSsat << /RI /Saturation >> >> >> >>"
                .to_vec(),
            [
                format!("<< /Length {} >>\nstream\n", content.len()).as_bytes(),
                content,
                b"\nendstream",
            ]
            .concat(),
        ];
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend(body);
            pdf.extend(b"\nendobj\n");
        }
        let xref_offset = pdf.len();
        pdf.extend(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{off:010} 00000 n\r\n").as_bytes());
        }
        pdf.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\n", objects.len() + 1).as_bytes());
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        pdf
    }

    /// The reader must put the display list's documented intent encoding
    /// (`stet_graphics::rendering_intent`) into the params it emits. It once
    /// used a private numbering, so the PDF writer re-emitted every explicit
    /// intent as a different one and third-party renderers misread them.
    #[test]
    fn rendering_intents_use_the_display_list_encoding() {
        use stet_graphics::display_list::DisplayElement;
        use stet_graphics::rendering_intent as ri;
        let content = b"0 0 10 10 re f\n\
            /RelativeColorimetric ri 0 0 10 10 re f\n\
            /AbsoluteColorimetric ri 0 0 10 10 re f\n\
            /Perceptual ri 0 0 10 10 re f\n\
            /Saturation ri 0 0 10 10 re f\n\
            /NotAnIntent ri 0 0 10 10 re f\n\
            /RelativeColorimetric ri /GSsat gs 0 0 10 10 re f\n";
        let pdf = build_pdf_with_content(content);
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let dl = doc.render_page(0, 72.0).unwrap();
        let intents: Vec<u8> = dl
            .elements()
            .iter()
            .filter_map(|e| match e {
                DisplayElement::Fill { params, .. } => Some(params.rendering_intent),
                _ => None,
            })
            .collect();
        assert_eq!(
            intents,
            [
                ri::RELATIVE_COLORIMETRIC, // none selected: ISO 32000-1 Table 52
                ri::RELATIVE_COLORIMETRIC,
                ri::ABSOLUTE_COLORIMETRIC,
                ri::PERCEPTUAL,
                ri::SATURATION,
                ri::RELATIVE_COLORIMETRIC, // unknown name: ISO 32000-1 §8.6.5.8
                ri::SATURATION,            // ExtGState /RI
            ]
        );
    }

    #[test]
    fn outline_basic_tree() {
        let pdf = build_pdf_with_outline();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let outline = doc.outline();

        assert_eq!(outline.len(), 1, "expected one top-level entry");
        let chapter = &outline[0];
        assert_eq!(chapter.title, "Chapter 1");
        assert!(chapter.open, "Chapter 1 has /Count 2 (positive = open)");
        assert!(chapter.style.bold);
        assert!(!chapter.style.italic);
        assert_eq!(chapter.children.len(), 2);

        let s11 = &chapter.children[0];
        assert_eq!(s11.title, "Section 1.1");
        assert!(s11.action.is_none());
        match &s11.destination {
            Some(crate::Destination::PageView { page, view }) => {
                assert_eq!(*page, Some(0));
                assert!(matches!(view, crate::ViewSpec::Xyz { .. }));
            }
            other => panic!("expected PageView destination, got {other:?}"),
        }
        assert_eq!(s11.color, Some([0.2, 0.3, 0.4]));

        let s12 = &chapter.children[1];
        assert_eq!(s12.title, "Section 1.2");
        assert!(s12.style.italic && !s12.style.bold);
        match &s12.action {
            Some(crate::Action::Uri { uri, is_map }) => {
                assert_eq!(uri, "https://example.com");
                assert!(!is_map);
            }
            other => panic!("expected URI action, got {other:?}"),
        }
    }

    #[test]
    fn outline_caches_across_calls() {
        let pdf = build_pdf_with_outline();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let a = doc.outline();
        let b = doc.outline();
        assert!(std::ptr::eq(a, b), "outline() must be cached");
    }

    #[test]
    fn outline_empty_when_absent() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert!(doc.outline().is_empty());
    }

    /// Build a PDF with named destinations declared via the legacy
    /// `/Catalog /Dests` direct dict.
    fn build_pdf_with_legacy_dests() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog with /Dests pointing at obj 4
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Dests 4 0 R >>\nendobj\n",
        );
        // 2: Pages
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // 3: Page
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        // 4: Legacy /Dests dict
        push_obj(
            &mut pdf,
            b"4 0 obj\n<< /Intro [3 0 R /Fit] /Glossary [3 0 R /XYZ 100 700 1.0] >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 5\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 5 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    /// Build a PDF with named destinations declared via the modern
    /// `/Catalog /Names /Dests` name tree (flat leaf form).
    fn build_pdf_with_name_tree_dests() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog with /Names dict
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Names 4 0 R >>\nendobj\n",
        );
        // 2: Pages
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // 3: Page
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        // 4: /Names dict pointing at /Dests name-tree root
        push_obj(&mut pdf, b"4 0 obj\n<< /Dests 5 0 R >>\nendobj\n");
        // 5: Name-tree leaf with two entries (sorted)
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /Names [(Alpha) [3 0 R /Fit] (Beta) [3 0 R /XYZ 50 500 0]] >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 6\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 6 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    /// Build a PDF where the *same* destination name appears in both
    /// legacy /Dests and the name tree, with different targets — the
    /// legacy entry must win per spec.
    fn build_pdf_with_dest_conflict() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog with both /Dests and /Names
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Dests 4 0 R /Names 5 0 R >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        // 4: legacy /Dests — Conflict points at /Fit
        push_obj(&mut pdf, b"4 0 obj\n<< /Conflict [3 0 R /Fit] >>\nendobj\n");
        // 5: /Names with /Dests — Conflict points at /FitB (should be overridden)
        push_obj(&mut pdf, b"5 0 obj\n<< /Dests 6 0 R >>\nendobj\n");
        push_obj(
            &mut pdf,
            b"6 0 obj\n<< /Names [(Conflict) [3 0 R /FitB]] >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 7\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 7 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    #[test]
    fn destinations_legacy_dict() {
        let pdf = build_pdf_with_legacy_dests();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let dests = doc.destinations();
        assert_eq!(dests.len(), 2);
        match dests.get("Intro") {
            Some(crate::Destination::PageView { page, view }) => {
                assert_eq!(*page, Some(0));
                assert_eq!(*view, crate::ViewSpec::Fit);
            }
            other => panic!("expected PageView for Intro, got {other:?}"),
        }
        assert!(dests.contains_key("Glossary"));
    }

    #[test]
    fn destinations_name_tree() {
        let pdf = build_pdf_with_name_tree_dests();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let dests = doc.destinations();
        assert_eq!(dests.len(), 2);
        assert!(dests.contains_key("Alpha"));
        assert!(dests.contains_key("Beta"));
    }

    #[test]
    fn destinations_legacy_overrides_name_tree() {
        let pdf = build_pdf_with_dest_conflict();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let dests = doc.destinations();
        assert_eq!(dests.len(), 1);
        match dests.get("Conflict") {
            Some(crate::Destination::PageView { view, .. }) => {
                assert_eq!(
                    *view,
                    crate::ViewSpec::Fit,
                    "legacy /Dests must override /Names /Dests"
                );
            }
            other => panic!("expected PageView, got {other:?}"),
        }
    }

    #[test]
    fn destinations_caches_across_calls() {
        let pdf = build_pdf_with_legacy_dests();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let a = doc.destinations();
        let b = doc.destinations();
        assert!(std::ptr::eq(a, b), "destinations() must be cached");
    }

    /// Build a one-page PDF with five annotations exercising the most
    /// commonly used subtypes: Link (URI), Text (sticky note),
    /// Highlight (markup with /QuadPoints), Square (interior color),
    /// FreeText (default appearance + quadding).
    fn build_pdf_with_annotations() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        );
        // 2: Pages
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // 3: Page with /Annots referencing 4..8
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
              /Annots [4 0 R 5 0 R 6 0 R 7 0 R 8 0 R] >>\nendobj\n",
        );
        // 4: Link annotation with URI action
        push_obj(
            &mut pdf,
            b"4 0 obj\n<< /Type /Annot /Subtype /Link /Rect [72 720 540 740] \
              /Border [0 0 1] \
              /A << /S /URI /URI (https://example.com) >> >>\nendobj\n",
        );
        // 5: Text annotation (sticky note)
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /Type /Annot /Subtype /Text /Rect [100 600 120 620] \
              /Contents (A note) /Open true /Name /Comment /T (Scott) \
              /M (D:20260427120000Z) >>\nendobj\n",
        );
        // 6: Highlight markup
        push_obj(
            &mut pdf,
            b"6 0 obj\n<< /Type /Annot /Subtype /Highlight /Rect [72 500 300 520] \
              /QuadPoints [72 520 300 520 72 500 300 500] \
              /C [1.0 0.95 0.0] >>\nendobj\n",
        );
        // 7: Square shape with interior color
        push_obj(
            &mut pdf,
            b"7 0 obj\n<< /Type /Annot /Subtype /Square /Rect [200 400 300 450] \
              /IC [0.0 0.5 1.0] /C [0.0 0.0 0.0] /F 4 >>\nendobj\n",
        );
        // 8: FreeText
        push_obj(
            &mut pdf,
            b"8 0 obj\n<< /Type /Annot /Subtype /FreeText /Rect [72 300 300 350] \
              /Contents (Visible text) /DA (/Helv 10 Tf 0 g) /Q 1 \
              /IT /FreeTextCallout >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 9\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 9 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    #[test]
    fn page_annotations_basic_subtypes() {
        let pdf = build_pdf_with_annotations();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let annots = doc.page_annotations(0).unwrap();
        assert_eq!(annots.len(), 5);

        // Link
        let link = &annots[0];
        assert_eq!(link.kind, crate::AnnotationKind::Link);
        assert_eq!(link.rect, [72.0, 720.0, 540.0, 740.0]);
        match &link.kind_data {
            crate::AnnotationKindData::Link(l) => match &l.action {
                Some(crate::Action::Uri { uri, .. }) => {
                    assert_eq!(uri, "https://example.com");
                }
                other => panic!("expected Uri action, got {other:?}"),
            },
            other => panic!("expected Link kind data, got {other:?}"),
        }

        // Text
        let text = &annots[1];
        assert_eq!(text.kind, crate::AnnotationKind::Text);
        assert_eq!(text.contents.as_deref(), Some("A note"));
        assert_eq!(text.title.as_deref(), Some("Scott"));
        match &text.kind_data {
            crate::AnnotationKindData::Text(t) => {
                assert!(t.open);
                assert_eq!(t.icon.as_deref(), Some("Comment"));
            }
            _ => panic!("expected Text kind"),
        }
        // Modified date should parse.
        assert!(matches!(
            text.modified,
            Some(crate::AnnotationDate::Date(_))
        ));

        // Highlight
        let hl = &annots[2];
        assert_eq!(hl.kind, crate::AnnotationKind::Highlight);
        assert_eq!(
            hl.color,
            Some(crate::AnnotationColor::Rgb([1.0, 0.95, 0.0]))
        );
        match &hl.kind_data {
            crate::AnnotationKindData::Markup(m) => {
                assert_eq!(m.quad_points.len(), 1);
            }
            _ => panic!("expected Markup kind"),
        }

        // Square
        let sq = &annots[3];
        assert_eq!(sq.kind, crate::AnnotationKind::Square);
        assert!(sq.flags.print);
        match &sq.kind_data {
            crate::AnnotationKindData::Shape(s) => {
                assert_eq!(
                    s.interior_color,
                    Some(crate::AnnotationColor::Rgb([0.0, 0.5, 1.0]))
                );
            }
            _ => panic!("expected Shape kind"),
        }

        // FreeText
        let ft = &annots[4];
        assert_eq!(ft.kind, crate::AnnotationKind::FreeText);
        match &ft.kind_data {
            crate::AnnotationKindData::FreeText(f) => {
                assert_eq!(f.default_appearance.as_deref(), Some("/Helv 10 Tf 0 g"));
                assert_eq!(f.quadding, 1);
                assert_eq!(f.intent.as_deref(), Some("FreeTextCallout"));
            }
            _ => panic!("expected FreeText kind"),
        }
    }

    #[test]
    fn page_annotations_caches_per_page() {
        let pdf = build_pdf_with_annotations();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let a = doc.page_annotations(0).unwrap();
        let b = doc.page_annotations(0).unwrap();
        assert!(std::ptr::eq(a, b), "page_annotations(0) must be cached");
    }

    #[test]
    fn page_annotations_out_of_range() {
        let pdf = build_pdf_with_annotations();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert!(doc.page_annotations(99).is_err());
    }

    #[test]
    fn page_annotations_empty_when_absent() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let annots = doc.page_annotations(0).unwrap();
        assert!(annots.is_empty());
    }

    /// Build a one-page PDF with a small AcroForm: a text field, a
    /// checkbox, a 2-button radio group, a combo box, and a
    /// container "shipping" with two terminal text-field children
    /// "shipping.street" and "shipping.zip".
    fn build_pdf_with_form() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog with /AcroForm
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /AcroForm 4 0 R >>\nendobj\n",
        );
        // 2: Pages
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // 3: Page (with /Annots referencing widgets 5,6,9,10,12)
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
              /Annots [5 0 R 6 0 R 9 0 R 10 0 R 12 0 R 14 0 R 15 0 R] >>\nendobj\n",
        );
        // 4: AcroForm dict (top-level fields = text, checkbox, radio, combo, shipping container)
        push_obj(
            &mut pdf,
            b"4 0 obj\n<< /Fields [5 0 R 6 0 R 7 0 R 11 0 R 13 0 R] \
              /NeedAppearances true /SigFlags 1 \
              /CO [(name)] /DA (/Helv 12 Tf 0 g) /Q 0 >>\nendobj\n",
        );
        // 5: Text field "name" (also its own widget)
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /T (name) /TU (Full Name) /FT /Tx /Ff 0 \
              /MaxLen 50 /V (Scott) /DV () \
              /Subtype /Widget /Rect [72 720 300 740] /Type /Annot >>\nendobj\n",
        );
        // 6: Checkbox "agree" (own widget)
        push_obj(
            &mut pdf,
            b"6 0 obj\n<< /T (agree) /FT /Btn /Ff 0 /V /Yes \
              /Subtype /Widget /Rect [72 700 90 718] /Type /Annot >>\nendobj\n",
        );
        // 7: Radio group "color" — non-widget parent with /Kids
        push_obj(
            &mut pdf,
            b"7 0 obj\n<< /T (color) /FT /Btn /Ff 49152 /V /Red \
              /Kids [9 0 R 10 0 R] /Opt [(Red) (Blue)] >>\nendobj\n",
        );
        //   bit 15 (NoToggleToOff) | bit 16 (Radio) | bit 17 cleared = 0xC000 = 49152
        // 9: Radio widget Red (child)
        push_obj(
            &mut pdf,
            b"9 0 obj\n<< /Parent 7 0 R /Subtype /Widget /Type /Annot \
              /Rect [72 680 90 698] /AS /Red >>\nendobj\n",
        );
        // 10: Radio widget Blue (child)
        push_obj(
            &mut pdf,
            b"10 0 obj\n<< /Parent 7 0 R /Subtype /Widget /Type /Annot \
              /Rect [100 680 118 698] /AS /Off >>\nendobj\n",
        );
        // 11: Combo box "country" (own widget)
        push_obj(
            &mut pdf,
            b"11 0 obj\n<< /T (country) /FT /Ch /Ff 131072 /V (US) \
              /Opt [[(US) (United States)] [(GB) (United Kingdom)]] \
              /Subtype /Widget /Rect [72 660 200 678] /Type /Annot >>\nendobj\n",
        );
        //   bit 18 = Combo = 0x20000 = 131072
        // 13: Container "shipping" (no /FT, has /Kids)
        push_obj(
            &mut pdf,
            b"13 0 obj\n<< /T (shipping) /Kids [14 0 R 15 0 R] >>\nendobj\n",
        );
        // 14: Text field "shipping.street" (own widget)
        push_obj(
            &mut pdf,
            b"14 0 obj\n<< /T (street) /Parent 13 0 R /FT /Tx /V (123 Main) \
              /Subtype /Widget /Rect [72 640 300 658] /Type /Annot >>\nendobj\n",
        );
        // 15: Text field "shipping.zip" (own widget)
        push_obj(
            &mut pdf,
            b"15 0 obj\n<< /T (zip) /Parent 13 0 R /FT /Tx /V (12345) \
              /Subtype /Widget /Rect [72 620 200 638] /Type /Annot >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        // We have objects 1..=15 except 8 and 12. Use a simple "all
        // present" xref sized to 16 entries; missing slots get free
        // entries pointing nowhere, which the resolver tolerates.
        let real_offsets: Vec<usize> = offsets;
        // Build a map by inserting each real offset at its declared
        // object number index.
        let mut entries: Vec<Option<usize>> = vec![None; 16];
        // The offsets vector was pushed in declaration order; we
        // declared 1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 13, 14, 15.
        let declared = [1u32, 2, 3, 4, 5, 6, 7, 9, 10, 11, 13, 14, 15];
        for (i, &n) in declared.iter().enumerate() {
            entries[n as usize] = Some(real_offsets[i]);
        }
        pdf.extend(b"xref\n0 16\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for entry in entries.iter().skip(1) {
            match entry {
                Some(off) => pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes()),
                None => pdf.extend(b"0000000000 65535 f\r\n"),
            }
        }
        pdf.extend(b"trailer\n<< /Size 16 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    #[test]
    fn form_basic_field_tree() {
        let pdf = build_pdf_with_form();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let form = doc.form().expect("AcroForm should be present");

        assert!(form.need_appearances);
        assert!(form.sig_flags.signatures_exist);
        assert!(!form.sig_flags.append_only);
        assert_eq!(form.calculation_order, vec!["name".to_string()]);
        assert_eq!(form.default_appearance.as_deref(), Some("/Helv 12 Tf 0 g"));

        // Top-level fields: name, agree, color, country, shipping
        assert_eq!(form.fields.len(), 5);

        let name = &form.fields[0];
        assert_eq!(name.name, "name");
        assert_eq!(name.alternate_name.as_deref(), Some("Full Name"));
        match &name.kind {
            crate::FieldKind::Text(t) => {
                assert_eq!(t.max_length, Some(50));
                assert!(!t.multiline && !t.password);
            }
            _ => panic!("name should be a Text field"),
        }
        assert_eq!(name.value, crate::FieldValue::Text("Scott".to_string()));
        // Self-as-widget: name field is its own widget
        assert_eq!(name.widget_obj_nums.len(), 1);

        let agree = &form.fields[1];
        match &agree.kind {
            crate::FieldKind::Button(b) => {
                assert_eq!(b.button_type, crate::ButtonType::Checkbox);
            }
            _ => panic!("agree should be a Button"),
        }
        assert_eq!(agree.value, crate::FieldValue::Name("Yes".to_string()));

        let color = &form.fields[2];
        assert_eq!(color.name, "color");
        match &color.kind {
            crate::FieldKind::Button(b) => {
                assert_eq!(b.button_type, crate::ButtonType::Radio);
                assert!(b.no_toggle_to_off);
                assert_eq!(b.options, vec!["Red".to_string(), "Blue".to_string()]);
            }
            _ => panic!("color should be a Radio group"),
        }
        // Two widget children attached to the radio field
        assert_eq!(color.widget_obj_nums.len(), 2);
        assert!(
            color.children.is_empty(),
            "widget /Kids should not become children"
        );

        let country = &form.fields[3];
        match &country.kind {
            crate::FieldKind::Choice(c) => {
                assert!(c.combo);
                assert_eq!(c.options.len(), 2);
                assert_eq!(c.options[0].export, "US");
                assert_eq!(c.options[0].display, "United States");
            }
            _ => panic!("country should be a Choice"),
        }

        let shipping = &form.fields[4];
        assert_eq!(shipping.name, "shipping");
        assert!(matches!(shipping.kind, crate::FieldKind::Container));
        assert_eq!(shipping.children.len(), 2);
        assert_eq!(shipping.children[0].name, "shipping.street");
        assert_eq!(shipping.children[1].name, "shipping.zip");
        assert_eq!(
            shipping.children[0].value,
            crate::FieldValue::Text("123 Main".to_string())
        );
    }

    #[test]
    fn form_caches_across_calls() {
        let pdf = build_pdf_with_form();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let a = doc.form().unwrap();
        let b = doc.form().unwrap();
        assert!(std::ptr::eq(a, b), "form() must be cached");
    }

    #[test]
    fn form_absent_returns_none() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert!(doc.form().is_none());
    }

    /// Build a one-page PDF declaring all five page boxes plus a
    /// non-default UserUnit and a /Rotate of 90.
    fn build_pdf_with_page_boxes() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // Page with all 5 boxes distinct, /Rotate 90, /UserUnit 1.5,
        // /Dur 5, /Trans presence, /AA presence.
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R \
              /MediaBox [0 0 612 792] \
              /CropBox  [10 10 602 782] \
              /BleedBox [5 5 607 787] \
              /TrimBox  [20 20 592 772] \
              /ArtBox   [30 30 582 762] \
              /Rotate 90 /UserUnit 1.5 /Dur 5.0 \
              /Trans << /S /Wipe >> /AA << /O 5 0 R >> >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 4\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 4 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    #[test]
    fn page_boxes_full_set() {
        let pdf = build_pdf_with_page_boxes();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let pb = doc.page_boxes(0).unwrap();
        assert_eq!(pb.media_box, [0.0, 0.0, 612.0, 792.0]);
        assert_eq!(pb.crop_box, Some([10.0, 10.0, 602.0, 782.0]));
        assert_eq!(pb.bleed_box, Some([5.0, 5.0, 607.0, 787.0]));
        assert_eq!(pb.trim_box, Some([20.0, 20.0, 592.0, 772.0]));
        assert_eq!(pb.art_box, Some([30.0, 30.0, 582.0, 762.0]));
        assert_eq!(pb.rotate, 90);
        assert_eq!(pb.user_unit, 1.5);
        assert_eq!(pb.duration, Some(5.0));
        assert!(pb.has_transition);
        assert!(pb.has_additional_actions);
    }

    #[test]
    fn page_boxes_minimal_defaults() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let pb = doc.page_boxes(0).unwrap();
        assert_eq!(pb.media_box, [0.0, 0.0, 612.0, 792.0]);
        // No CropBox / BleedBox / TrimBox / ArtBox declared.
        assert!(pb.crop_box.is_none());
        assert!(pb.bleed_box.is_none());
        assert!(pb.trim_box.is_none());
        assert!(pb.art_box.is_none());
        assert_eq!(pb.rotate, 0);
        assert_eq!(pb.user_unit, 1.0);
        assert!(pb.duration.is_none());
        assert!(!pb.has_transition);
        assert!(!pb.has_additional_actions);
    }

    #[test]
    fn page_boxes_out_of_range() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert!(doc.page_boxes(99).is_err());
    }

    /// Build a PDF carrying one embedded file via the catalog's
    /// /Names /EmbeddedFiles name tree. The attached "data.csv" is
    /// stored uncompressed so we can round-trip its bytes through
    /// embedded_file_bytes.
    fn build_pdf_with_embedded_file() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog → Names dict at obj 4
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Names 4 0 R >>\nendobj\n",
        );
        // 2: Pages
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // 3: Page
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        // 4: /Names dict pointing at /EmbeddedFiles tree at obj 5
        push_obj(&mut pdf, b"4 0 obj\n<< /EmbeddedFiles 5 0 R >>\nendobj\n");
        // 5: name-tree leaf, single entry "data.csv" → filespec at obj 6
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /Names [(data.csv) 6 0 R] >>\nendobj\n",
        );
        // 6: filespec dict
        push_obj(
            &mut pdf,
            b"6 0 obj\n<< /Type /Filespec /F (data.csv) /UF (data.csv) \
              /Desc (Sample CSV) /AFRelationship /Data \
              /EF << /F 7 0 R /UF 7 0 R >> >>\nendobj\n",
        );
        // 7: embedded-file stream — uncompressed payload "id,name\n1,a\n"
        // (12 bytes). /Length 12.
        let payload = b"id,name\n1,a\n";
        let stream_header = b"7 0 obj\n<< /Type /EmbeddedFile /Subtype /text#2Fcsv \
            /Length 12 /Params << /Size 12 >> >>\nstream\n";
        offsets.push(pdf.len());
        pdf.extend(stream_header);
        pdf.extend(payload);
        pdf.extend(b"\nendstream\nendobj\n");

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 8\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 8 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    #[test]
    fn embedded_files_basic() {
        let pdf = build_pdf_with_embedded_file();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let map = doc.embedded_files();
        assert_eq!(map.len(), 1);

        let ef = map.get("data.csv").expect("data.csv missing");
        assert_eq!(ef.name, "data.csv");
        assert_eq!(ef.filename.as_deref(), Some("data.csv"));
        assert_eq!(ef.unicode_filename.as_deref(), Some("data.csv"));
        assert_eq!(ef.description.as_deref(), Some("Sample CSV"));
        assert_eq!(ef.relationship, Some(crate::AfRelationship::Data));
        assert_eq!(ef.mime_type.as_deref(), Some("text/csv"));
        assert_eq!(ef.size, Some(12));

        let bytes = doc.embedded_file_bytes("data.csv").unwrap();
        assert_eq!(&bytes[..], b"id,name\n1,a\n");
    }

    #[test]
    fn embedded_files_caches_across_calls() {
        let pdf = build_pdf_with_embedded_file();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let a = doc.embedded_files();
        let b = doc.embedded_files();
        assert!(std::ptr::eq(a, b), "embedded_files() must be cached");
    }

    /// Build a PDF whose outline tree has a cycle: outline node 5
    /// references itself as its own /Next sibling.
    fn build_pdf_with_cyclic_outline() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"4 0 obj\n<< /Type /Outlines /First 5 0 R /Last 5 0 R /Count 1 >>\nendobj\n",
        );
        // 5: cyclic — /Next points back at itself.
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /Title (Loop) /Parent 4 0 R /Next 5 0 R >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 6\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 6 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    #[test]
    fn warning_emitted_for_outline_cycle() {
        let pdf = build_pdf_with_cyclic_outline();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        // Trigger outline parse.
        let outline = doc.outline();
        // The single Loop entry parses; the cycle stops further siblings.
        assert_eq!(outline.len(), 1);
        let warnings = doc.parse_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| matches!(w.phase, crate::ParsePhase::Outline)
                    && w.severity == crate::Severity::Warning
                    && w.message.contains("cycle")),
            "expected outline cycle warning, got: {:?}",
            warnings.iter().collect::<Vec<_>>()
        );
    }

    /// Build a PDF where the page's /Annots array references an
    /// annotation dict that has /Subtype but no /Rect.
    fn build_pdf_with_rectless_annot() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
              /Annots [4 0 R] >>\nendobj\n",
        );
        // Annotation with /Subtype but missing /Rect.
        push_obj(
            &mut pdf,
            b"4 0 obj\n<< /Type /Annot /Subtype /Text /Contents (no rect) >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 5\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 5 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }

    #[test]
    fn warning_emitted_for_rectless_annotation() {
        let pdf = build_pdf_with_rectless_annot();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let annots = doc.page_annotations(0).unwrap();
        // The /Rect-less annotation is skipped.
        assert_eq!(annots.len(), 0);
        let warnings = doc.parse_warnings();
        assert!(
            warnings.iter().any(
                |w| matches!(w.phase, crate::ParsePhase::Annotations { page: 0 })
                    && w.message.contains("/Rect")
            ),
            "expected /Rect warning, got: {:?}",
            warnings.iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn parse_warnings_empty_for_clean_document() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        // Touch every accessor; nothing should warn for a clean doc.
        let _ = doc.metadata();
        let _ = doc.viewer_preferences();
        let _ = doc.outline();
        let _ = doc.destinations();
        let _ = doc.page_annotations(0).unwrap();
        let _ = doc.form();
        let _ = doc.embedded_files();
        let _ = doc.page_boxes(0).unwrap();
        let warnings = doc.parse_warnings();
        assert_eq!(
            warnings.len(),
            0,
            "got: {:?}",
            warnings.iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn embedded_files_empty_when_absent() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert!(doc.embedded_files().is_empty());
        assert!(doc.embedded_file_bytes("missing").is_err());
    }

    #[test]
    fn form_widgets_appear_in_page_annotations() {
        let pdf = build_pdf_with_form();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let form = doc.form().unwrap();
        let annots = doc.page_annotations(0).unwrap();

        // Every widget obj_num declared by a terminal field should
        // resolve to a Widget annotation on the page. Use the existing
        // PageInfo.annots ordering: pages are matched by obj_num.
        let widget_annot_subtypes: Vec<_> = annots
            .iter()
            .filter(|a| a.kind == crate::AnnotationKind::Widget)
            .collect();
        assert!(
            !widget_annot_subtypes.is_empty(),
            "expected widget annotations on page"
        );

        // The radio "color" field declares 2 widgets; assert both are
        // in the page's annotation set (we look up by inspecting the
        // page's annot ref obj_nums; PageInfo.annots is ordered, so
        // we just count).
        let color_field = form.fields.iter().find(|f| f.name == "color").unwrap();
        assert_eq!(color_field.widget_obj_nums.len(), 2);
    }

    #[test]
    fn resolve_named_destination_returns_dest() {
        let pdf = build_pdf_with_legacy_dests();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let d = doc.resolve_named_destination("Intro").unwrap();
        match d {
            crate::Destination::PageView { page, view } => {
                assert_eq!(page, Some(0));
                assert_eq!(view, crate::ViewSpec::Fit);
            }
            _ => panic!("expected PageView"),
        }
        assert!(doc.resolve_named_destination("MissingName").is_none());
    }

    /// Build a PDF with five OCGs that together exercise every Phase 1
    /// metadata path:
    ///
    /// - Object 5: minimal OCG with a PDFDocEncoding `/Name`.
    /// - Object 6: OCG whose name is UTF-16BE with BOM, with an array
    ///   `/Intent` of two values, locked, and full `/Usage` sub-dict
    ///   covering View/Print/Export/Zoom/Language/User/PageElement/CreatorInfo.
    /// - Object 7: OCG with single-name array `/Intent`
    ///   (`[/Design]`) — should collapse to `LayerIntent::Design`.
    /// - Object 8: OCG with `/Intent /Custom` — `LayerIntent::Other`.
    /// - Object 9: OCG default-OFF (listed in `/D /OFF`) and
    ///   `/CreatorInfo` directly on the OCG dict.
    fn build_pdf_with_layers() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.6\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog with /OCProperties
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /OCProperties << \
              /OCGs [5 0 R 6 0 R 7 0 R 8 0 R 9 0 R] \
              /D << /Order [5 0 R 6 0 R 7 0 R 8 0 R 9 0 R] \
                    /OFF [9 0 R] /Locked [6 0 R] >> \
              >> >>\nendobj\n",
        );
        // 2: Pages
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // 3: Page
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        // 4: (placeholder so OCG numbering matches the doc-comment)
        push_obj(&mut pdf, b"4 0 obj\nnull\nendobj\n");

        // 5: simplest OCG — only /Type and /Name (PDFDocEncoding ASCII).
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /Type /OCG /Name (Background) >>\nendobj\n",
        );

        // 6: OCG with UTF-16BE name (FE FF "T" "e" "s" "t") plus full
        // /Usage and array /Intent.
        let mut obj6 = Vec::new();
        obj6.extend(b"6 0 obj\n<< /Type /OCG ");
        obj6.extend(b"/Name <FEFF005400650073007400200394> ");
        // Array /Intent with two distinct names.
        obj6.extend(b"/Intent [/View /Design] ");
        // /Usage — every sub-dict.
        obj6.extend(b"/Usage << ");
        obj6.extend(b"/View << /ViewState /ON >> ");
        obj6.extend(b"/Print << /PrintState /OFF /Subtype /Watermark >> ");
        obj6.extend(b"/Export << /ExportState /ON >> ");
        obj6.extend(b"/Zoom << /min 0.5 /max 4.0 >> ");
        obj6.extend(b"/Language << /Lang (en-US) /Preferred /ON >> ");
        obj6.extend(b"/User << /Type /Ind /Name (alice) >> ");
        obj6.extend(b"/PageElement << /Subtype /HF >> ");
        obj6.extend(b"/CreatorInfo << /Creator (CADtool) /Subtype /Technical >> ");
        obj6.extend(b">> ");
        obj6.extend(b">>\nendobj\n");
        push_obj(&mut pdf, &obj6);

        // 7: single-element array /Intent → should collapse to Design.
        push_obj(
            &mut pdf,
            b"7 0 obj\n<< /Type /OCG /Name (DesignLayer) /Intent [/Design] >>\nendobj\n",
        );

        // 8: unknown intent name → LayerIntent::Other.
        push_obj(
            &mut pdf,
            b"8 0 obj\n<< /Type /OCG /Name (Custom) /Intent /Custom >>\nendobj\n",
        );

        // 9: default-OFF, /CreatorInfo on the OCG itself, /User array.
        push_obj(
            &mut pdf,
            b"9 0 obj\n<< /Type /OCG /Name (HiddenLayer) \
              /CreatorInfo << /Creator (Inkscape) /Subtype /Artwork >> \
              /Usage << /User << /Type /Org /Name [(group-a) (group-b)] >> >> \
              >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 10\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 10 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        pdf
    }

    #[test]
    fn layers_basic_enumeration() {
        let pdf = build_pdf_with_layers();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let layers = doc.layers();
        assert_eq!(layers.len(), 5, "expected 5 OCGs, got {}", layers.len());

        // Default-OFF set: only object 9 is in /D /OFF.
        assert!(
            layers
                .iter()
                .find(|l| l.ocg_id == 5)
                .unwrap()
                .default_visible
        );
        assert!(
            layers
                .iter()
                .find(|l| l.ocg_id == 6)
                .unwrap()
                .default_visible
        );
        assert!(
            !layers
                .iter()
                .find(|l| l.ocg_id == 9)
                .unwrap()
                .default_visible
        );

        // Locked set: only object 6 is in /D /Locked.
        assert!(layers.iter().find(|l| l.ocg_id == 6).unwrap().locked);
        assert!(!layers.iter().find(|l| l.ocg_id == 5).unwrap().locked);
        assert!(!layers.iter().find(|l| l.ocg_id == 9).unwrap().locked);
    }

    #[test]
    fn layers_name_decoding() {
        let pdf = build_pdf_with_layers();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();

        // Object 5: PDFDocEncoding ASCII → "Background".
        let bg = doc.layer(5).unwrap();
        assert_eq!(bg.name, "Background");

        // Object 6: UTF-16BE BOM + "Test " + GREEK CAPITAL LETTER DELTA (U+0394).
        let utf16 = doc.layer(6).unwrap();
        assert_eq!(utf16.name, "Test \u{0394}");
    }

    #[test]
    fn layers_intent_variants() {
        let pdf = build_pdf_with_layers();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();

        // No /Intent → default View.
        assert_eq!(doc.layer(5).unwrap().intent, LayerIntent::View);

        // Two-element array /Intent → Multiple.
        match &doc.layer(6).unwrap().intent {
            LayerIntent::Multiple(names) => {
                assert_eq!(names.len(), 2);
                assert_eq!(names[0], "View");
                assert_eq!(names[1], "Design");
            }
            other => panic!("expected Multiple, got {other:?}"),
        }

        // Single-element array /Intent → collapses to Design.
        assert_eq!(doc.layer(7).unwrap().intent, LayerIntent::Design);

        // Unknown name /Intent → Other.
        match &doc.layer(8).unwrap().intent {
            LayerIntent::Other(s) => assert_eq!(s, "Custom"),
            other => panic!("expected Other, got {other:?}"),
        }
    }

    #[test]
    fn layers_full_usage_dict() {
        let pdf = build_pdf_with_layers();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let l = doc.layer(6).unwrap();

        // /View
        let view = l.usage.view.expect("view sub-dict");
        assert_eq!(view.state, UsageState::On);

        // /Print with subtype
        let print = l.usage.print.as_ref().expect("print sub-dict");
        assert_eq!(print.state, UsageState::Off);
        assert_eq!(print.subtype.as_deref(), Some("Watermark"));

        // /Export
        let export = l.usage.export.expect("export sub-dict");
        assert_eq!(export.state, UsageState::On);

        // /Zoom
        let zoom = l.usage.zoom.expect("zoom sub-dict");
        assert_eq!(zoom.min, Some(0.5));
        assert_eq!(zoom.max, Some(4.0));

        // /Language
        let lang = l.usage.language.as_ref().expect("language sub-dict");
        assert_eq!(lang.lang, "en-US");
        assert!(lang.preferred);

        // /User (single string form)
        let user = l.usage.user.as_ref().expect("user sub-dict");
        assert_eq!(user.user_type.as_deref(), Some("Ind"));
        assert_eq!(user.names, vec!["alice".to_string()]);

        // /PageElement
        assert_eq!(l.usage.page_element, Some(PageElementSubtype::HeaderFooter));

        // /CreatorInfo nested under /Usage
        let ci = l.usage.creator_info.as_ref().expect("creator_info");
        assert_eq!(ci.creator, "CADtool");
        assert_eq!(ci.subtype.as_deref(), Some("Technical"));
    }

    #[test]
    fn layers_creator_info_on_ocg() {
        let pdf = build_pdf_with_layers();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let hidden = doc.layer(9).unwrap();

        // /CreatorInfo on the OCG itself.
        let ci = hidden.creator_info.as_ref().expect("creator_info");
        assert_eq!(ci.creator, "Inkscape");
        assert_eq!(ci.subtype.as_deref(), Some("Artwork"));

        // /User /Name as an array of strings.
        let user = hidden.usage.user.as_ref().expect("user sub-dict");
        assert_eq!(user.user_type.as_deref(), Some("Org"));
        assert_eq!(
            user.names,
            vec!["group-a".to_string(), "group-b".to_string()]
        );
    }

    #[test]
    fn layers_empty_when_no_oc_properties() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert!(doc.layers().is_empty());
        assert!(doc.layer(42).is_none());
    }

    #[test]
    fn layers_caches_across_calls() {
        let pdf = build_pdf_with_layers();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let first = doc.layers().as_ptr();
        let second = doc.layers().as_ptr();
        assert_eq!(first, second, "layers() should return a cached slice");
    }

    /// Build a PDF whose `/D` configuration exercises every Phase 2
    /// parsing path:
    ///
    /// - Five OCGs in `/OCGs` (objects 5..=9).
    /// - `/Order` mixes a flat layer ref, a string-labelled section,
    ///   a header-layer section, and a bare nested array.
    /// - `/BaseState /OFF` with explicit `/ON` overrides.
    /// - One `/AS` rule.
    /// - One `/RBGroups` group.
    /// - `/ListMode /VisiblePages`.
    /// - `/Configs` with one alternate configuration that has its
    ///   own `/Name`, `/Creator`, `/Intent /Design`, and a different
    ///   `/Order`.
    fn build_pdf_with_layer_hierarchy() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.6\n");

        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog with a rich /OCProperties.
        let mut cat = Vec::new();
        cat.extend(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /OCProperties << ");
        cat.extend(b"/OCGs [5 0 R 6 0 R 7 0 R 8 0 R 9 0 R] ");
        cat.extend(b"/D << /Name (Default) /Creator (TestApp) ");
        cat.extend(b"/BaseState /OFF /ON [5 0 R 7 0 R] /OFF [9 0 R] ");
        cat.extend(b"/Locked [6 0 R] ");
        cat.extend(b"/Intent /View ");
        cat.extend(b"/ListMode /VisiblePages ");
        // /Order: flat ref, string-labelled section with two leaves,
        // header-layer section (8 leads its own subarray), bare nested
        // array (anonymous section).
        cat.extend(b"/Order [5 0 R (Backgrounds) [6 0 R 7 0 R] 8 0 R [9 0 R] [5 0 R]] ");
        cat.extend(b"/RBGroups [[6 0 R 7 0 R]] ");
        cat.extend(b"/AS [<< /Event /Print /Category [/Print] /OCGs [9 0 R] >>] ");
        cat.extend(b">> ");
        cat.extend(b"/Configs [<< /Name (Alternate) /Creator (Other) ");
        cat.extend(b"/BaseState /ON /OFF [5 0 R] /Intent /Design ");
        cat.extend(b"/Order [6 0 R 7 0 R] >>] ");
        cat.extend(b">> >>\nendobj\n");
        push_obj(&mut pdf, &cat);

        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        // 4: filler so OCG numbering matches doc-comment.
        push_obj(&mut pdf, b"4 0 obj\nnull\nendobj\n");
        // 5..=9: minimal OCGs.
        for (n, name) in (5u32..=9).zip(["L5", "L6", "L7", "L8", "L9"]) {
            let body = format!("{n} 0 obj\n<< /Type /OCG /Name ({name}) >>\nendobj\n");
            push_obj(&mut pdf, body.as_bytes());
        }

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 10\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 10 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        pdf
    }

    #[test]
    fn configurations_default_and_alternate() {
        let pdf = build_pdf_with_layer_hierarchy();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let configs = doc.configurations();
        assert_eq!(configs.len(), 2, "default + one alternate");

        let d = doc.default_configuration().unwrap();
        assert_eq!(d.index, 0);
        assert_eq!(d.name.as_deref(), Some("Default"));
        assert_eq!(d.creator.as_deref(), Some("TestApp"));
        assert_eq!(d.base_state, BaseState::Off);
        assert_eq!(d.on, vec![5, 7]);
        assert_eq!(d.off, vec![9]);
        assert_eq!(d.locked, vec![6]);
        assert_eq!(d.list_mode, ListMode::VisiblePages);
        assert_eq!(d.intent, LayerIntent::View);

        let alt = doc.configuration(1).unwrap();
        assert_eq!(alt.index, 1);
        assert_eq!(alt.name.as_deref(), Some("Alternate"));
        assert_eq!(alt.creator.as_deref(), Some("Other"));
        assert_eq!(alt.base_state, BaseState::On);
        assert_eq!(alt.off, vec![5]);
        assert_eq!(alt.intent, LayerIntent::Design);
    }

    #[test]
    fn order_mixes_flat_labelled_header_and_anonymous_sections() {
        let pdf = build_pdf_with_layer_hierarchy();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let tree = doc.layer_tree();

        // /Order: 5 0 R, "Backgrounds" [6,7], 8 0 R [9], [5]
        // Phase 2 parser:
        //   nodes[0] = Layer(5)
        //   nodes[1] = Section{label="Backgrounds", header_layer=None, children=[Layer(6),Layer(7)]}
        //   nodes[2] = Section{header_layer=Some(8), children=[Layer(9)]}
        //   nodes[3] = Section{header_layer=None, label=None, children=[Layer(5)]}
        assert_eq!(tree.nodes.len(), 4, "expected 4 top-level nodes");

        match &tree.nodes[0] {
            LayerTreeNode::Layer(id) => assert_eq!(*id, 5),
            other => panic!("nodes[0]: expected Layer(5), got {other:?}"),
        }
        match &tree.nodes[1] {
            LayerTreeNode::Section {
                label,
                header_layer,
                children,
            } => {
                assert_eq!(label.as_deref(), Some("Backgrounds"));
                assert!(header_layer.is_none());
                assert_eq!(children.len(), 2);
                if let LayerTreeNode::Layer(id) = &children[0] {
                    assert_eq!(*id, 6);
                } else {
                    panic!("children[0] not a Layer");
                }
                if let LayerTreeNode::Layer(id) = &children[1] {
                    assert_eq!(*id, 7);
                } else {
                    panic!("children[1] not a Layer");
                }
            }
            other => panic!("nodes[1]: expected labelled Section, got {other:?}"),
        }
        match &tree.nodes[2] {
            LayerTreeNode::Section {
                label,
                header_layer,
                children,
            } => {
                assert!(label.is_none());
                assert_eq!(*header_layer, Some(8));
                assert_eq!(children.len(), 1);
                if let LayerTreeNode::Layer(id) = &children[0] {
                    assert_eq!(*id, 9);
                } else {
                    panic!("children[0] not a Layer");
                }
            }
            other => panic!("nodes[2]: expected header-layer Section, got {other:?}"),
        }
        match &tree.nodes[3] {
            LayerTreeNode::Section {
                label,
                header_layer,
                children,
            } => {
                assert!(label.is_none());
                assert!(header_layer.is_none());
                assert_eq!(children.len(), 1);
                if let LayerTreeNode::Layer(id) = &children[0] {
                    assert_eq!(*id, 5);
                } else {
                    panic!("children[0] not a Layer");
                }
            }
            other => panic!("nodes[3]: expected anonymous Section, got {other:?}"),
        }
    }

    #[test]
    fn auto_state_rules_parsed() {
        let pdf = build_pdf_with_layer_hierarchy();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let d = doc.default_configuration().unwrap();
        assert_eq!(d.auto_state.len(), 1);
        let rule = &d.auto_state[0];
        assert_eq!(rule.event, AutoStateEvent::Print);
        assert_eq!(rule.categories, vec!["Print".to_string()]);
        assert_eq!(rule.ocgs, vec![9]);
    }

    #[test]
    fn rb_groups_parsed() {
        let pdf = build_pdf_with_layer_hierarchy();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let d = doc.default_configuration().unwrap();
        assert_eq!(d.rb_groups, vec![vec![6, 7]]);
    }

    #[test]
    fn layer_tree_alternate_config_differs() {
        let pdf = build_pdf_with_layer_hierarchy();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let alt = doc.configuration(1).unwrap();
        // Alternate /Order is a flat list of two layers.
        assert_eq!(alt.order.nodes.len(), 2);
        assert!(matches!(alt.order.nodes[0], LayerTreeNode::Layer(6)));
        assert!(matches!(alt.order.nodes[1], LayerTreeNode::Layer(7)));
    }

    #[test]
    fn configurations_empty_when_no_oc_properties() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        assert!(doc.configurations().is_empty());
        assert!(doc.default_configuration().is_none());
        assert!(doc.configuration(0).is_none());
        assert!(doc.layer_tree().nodes.is_empty());
    }

    #[test]
    fn configurations_caches_across_calls() {
        let pdf = build_pdf_with_layer_hierarchy();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let first = doc.configurations().as_ptr();
        let second = doc.configurations().as_ptr();
        assert_eq!(first, second);
    }

    #[test]
    fn order_with_dangling_string_emits_warning() {
        // Build a tiny PDF whose /Order has a string with no following
        // array. The parser should drop the string and record a warning.
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.6\n");
        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /OCProperties << \
              /OCGs [4 0 R] /D << /Order [(Orphan) 4 0 R] >> >> >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"4 0 obj\n<< /Type /OCG /Name (Solo) >>\nendobj\n",
        );
        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 5\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 5 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let tree = doc.layer_tree();
        // Orphan string dropped; remaining ref becomes a Layer leaf.
        assert_eq!(tree.nodes.len(), 1);
        assert!(matches!(tree.nodes[0], LayerTreeNode::Layer(4)));

        let warnings = doc.parse_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| matches!(w.phase, ParsePhase::Layers) && w.message.contains("Orphan")),
            "expected a Layers warning about the orphan string, got {warnings:?}"
        );
    }

    /// Build a PDF whose page draws two filled rectangles, one wrapped
    /// in an `/OC BDC` block tied to OCG object 5 (default ON).
    /// Layer 6 references `MissingLayer` (no resource entry) so the
    /// content gets emitted unwrapped — provides a baseline rectangle
    /// that's always visible.
    #[cfg(feature = "render")]
    fn build_pdf_with_layered_content() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.6\n");
        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        // 1: Catalog with /OCProperties listing one OCG.
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /OCProperties << \
              /OCGs [5 0 R] /D << /Order [5 0 R] >> >> >>\nendobj\n",
        );
        // 2: Pages.
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // 3: Page referencing the OCG via /Resources /Properties.
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] \
              /Contents 4 0 R /Resources << /Properties << /OC1 5 0 R >> >> >>\nendobj\n",
        );
        // 4: Content stream — baseline red rect, then layer-wrapped blue rect.
        let stream = b"q 1 0 0 rg 0 0 50 50 re f Q\n\
                       /OC /OC1 BDC q 0 0 1 rg 50 50 50 50 re f Q EMC";
        let stream_obj = format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
            stream.len(),
            std::str::from_utf8(stream).unwrap()
        );
        push_obj(&mut pdf, stream_obj.as_bytes());
        // 5: OCG.
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /Type /OCG /Name (BlueLayer) >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 6\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 6 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        pdf
    }

    /// Sample the centre of the layered region (pixel 75,25 in a 100x100
    /// page) so we can detect whether the layer's content rendered.
    #[cfg(feature = "render")]
    fn sample_pixel(rgba: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * w as usize + x as usize) * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_default_layer_set_matches_implicit_render() {
        let pdf = build_pdf_with_layered_content();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();

        let (rgba_default, w, h) = doc.render_page_to_rgba(0, 72.0).unwrap();
        let (rgba_with_set, w2, h2) = doc
            .render_page_to_rgba_with_layers(0, 72.0, &LayerSet::new())
            .unwrap();

        assert_eq!(w, w2);
        assert_eq!(h, h2);
        assert_eq!(
            rgba_default, rgba_with_set,
            "empty LayerSet must render byte-identical to plain render_page_to_rgba"
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_transparent_background_leaves_unpainted_areas_clear() {
        let pdf = build_pdf_with_layered_content();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();

        let (white, w, h) = doc
            .render_page_to_rgba_with_background(0, 72.0, &LayerSet::new(), PageBackground::White)
            .unwrap();
        let (layers, _, _) = doc
            .render_page_to_rgba_with_layers(0, 72.0, &LayerSet::new())
            .unwrap();
        assert_eq!(white, layers, "White must render as the plain call does");

        let (clear, w2, h2) = doc
            .render_page_to_rgba_with_background(
                0,
                72.0,
                &LayerSet::new(),
                PageBackground::Transparent,
            )
            .unwrap();
        assert_eq!((w, h), (w2, h2));
        // Top-left and bottom-right quadrants are unpainted.
        assert_eq!(sample_pixel(&clear, w, 25, 25), [0, 0, 0, 0]);
        assert_eq!(sample_pixel(&clear, w, 75, 75), [0, 0, 0, 0]);
        // The red base rect and the blue layer rect stay opaque.
        assert_eq!(sample_pixel(&clear, w, 25, 75)[3], 255);
        assert_eq!(sample_pixel(&clear, w, 75, 25)[3], 255);

        // A hidden layer leaves its area clear, not white.
        let mut hidden = layers::layer_set_from_document(&doc);
        hidden.set(5, false);
        let (clear_off, _, _) = doc
            .render_page_to_rgba_with_background(0, 72.0, &hidden, PageBackground::Transparent)
            .unwrap();
        assert_eq!(sample_pixel(&clear_off, w, 75, 25), [0, 0, 0, 0]);
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_layer_off_hides_layer_content() {
        let pdf = build_pdf_with_layered_content();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();

        // Default render — blue rect at (75, 25) should be visible.
        // Page is in PDF Y-up coords; (50,50)-(100,100) maps to top-right
        // in device space (origin at top-left). So sample top-right.
        let (rgba_on, w, _h) = doc.render_page_to_rgba(0, 72.0).unwrap();
        let on_pixel = sample_pixel(&rgba_on, w, 75, 25);
        assert!(
            on_pixel[2] > 200 && on_pixel[0] < 50,
            "expected blue layer pixel, got rgba={:?}",
            on_pixel
        );

        // Toggle layer 5 OFF.
        let mut layers = layers::layer_set_from_document(&doc);
        layers.set(5, false);

        let (rgba_off, _w, _h) = doc
            .render_page_to_rgba_with_layers(0, 72.0, &layers)
            .unwrap();
        let off_pixel = sample_pixel(&rgba_off, w, 75, 25);
        assert!(
            off_pixel[0] >= 250 && off_pixel[1] >= 250 && off_pixel[2] >= 250,
            "expected layer-off pixel to be background white, got rgba={:?}",
            off_pixel
        );

        // Baseline red rect still rendered (independent of layer).
        let baseline = sample_pixel(&rgba_off, w, 25, 75);
        assert!(
            baseline[0] > 200 && baseline[1] < 50 && baseline[2] < 50,
            "baseline red rect should still render, got rgba={:?}",
            baseline
        );
    }

    #[test]
    fn layer_set_from_document_populates_defaults() {
        let pdf = build_pdf_with_layers();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let set = layers::layer_set_from_document(&doc);

        // Object 9 was default-OFF; rest are ON.
        assert_eq!(set.get(5), Some(true));
        assert_eq!(set.get(6), Some(true));
        assert_eq!(set.get(9), Some(false));
    }

    /// Build a PDF with one OCMD wrapping a content block.
    ///
    /// `policy` is one of `b"AllOn"` / `b"AnyOn"` / `b"AllOff"` /
    /// `b"AnyOff"`. The OCMD references OCGs 5 and 6 from /Properties
    /// /OC1. /OCProperties /D /OFF lists the OCGs supplied in `off`,
    /// so the OCMD's static evaluation matches the per-leaf defaults.
    fn build_pdf_with_ocmd(policy: &[u8], off: &[u32]) -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.6\n");
        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        let mut off_arr = String::from("[");
        for id in off {
            off_arr.push_str(&format!("{id} 0 R "));
        }
        off_arr.push(']');

        let cat = format!(
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R /OCProperties << \
              /OCGs [5 0 R 6 0 R] /D << /Order [5 0 R 6 0 R] /OFF {off_arr} >> >> >>\nendobj\n"
        );
        push_obj(&mut pdf, cat.as_bytes());
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        // Page references the OCMD via /Properties /OC1.
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] \
              /Contents 4 0 R /Resources << /Properties << /OC1 7 0 R >> >> >>\nendobj\n",
        );
        // Content: red baseline + blue OCMD-wrapped rect.
        let stream = b"q 1 0 0 rg 0 0 50 50 re f Q\n\
                       /OC /OC1 BDC q 0 0 1 rg 50 50 50 50 re f Q EMC";
        let stream_obj = format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
            stream.len(),
            std::str::from_utf8(stream).unwrap()
        );
        push_obj(&mut pdf, stream_obj.as_bytes());
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /Type /OCG /Name (LayerA) >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"6 0 obj\n<< /Type /OCG /Name (LayerB) >>\nendobj\n",
        );
        // OCMD over LayerA + LayerB with the requested policy.
        let ocmd = format!(
            "7 0 obj\n<< /Type /OCMD /OCGs [5 0 R 6 0 R] /P /{} >>\nendobj\n",
            std::str::from_utf8(policy).unwrap()
        );
        push_obj(&mut pdf, ocmd.as_bytes());

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 8\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off_v in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off_v).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 8 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        pdf
    }

    fn ocmd_visibility(pdf: &[u8]) -> OcgVisibility {
        let doc = PdfDocument::from_bytes(pdf).unwrap();
        let dl = doc.render_page(0, 72.0).unwrap();
        for elem in dl.elements() {
            if let stet_graphics::display_list::DisplayElement::OcgGroup { visibility, .. } = elem {
                return visibility.clone();
            }
        }
        panic!("expected an OcgGroup in display list")
    }

    #[test]
    fn ocmd_emits_membership_with_policy() {
        let v = ocmd_visibility(&build_pdf_with_ocmd(b"AllOn", &[]));
        match v {
            OcgVisibility::Membership {
                ocg_ids,
                policy,
                default_visible,
            } => {
                assert_eq!(ocg_ids, vec![5, 6]);
                assert_eq!(policy, MembershipPolicy::AllOn);
                // Both leaves on by default → AllOn → visible.
                assert!(default_visible);
            }
            other => panic!("expected Membership, got {other:?}"),
        }

        // AnyOff with both default ON → policy fails → invisible.
        let v = ocmd_visibility(&build_pdf_with_ocmd(b"AnyOff", &[]));
        match v {
            OcgVisibility::Membership {
                policy,
                default_visible,
                ..
            } => {
                assert_eq!(policy, MembershipPolicy::AnyOff);
                assert!(!default_visible);
            }
            other => panic!("expected Membership, got {other:?}"),
        }

        // AllOff with both default OFF → invisible would hold for AllOff → visible.
        let v = ocmd_visibility(&build_pdf_with_ocmd(b"AllOff", &[5, 6]));
        match v {
            OcgVisibility::Membership {
                policy,
                default_visible,
                ..
            } => {
                assert_eq!(policy, MembershipPolicy::AllOff);
                assert!(default_visible);
            }
            other => panic!("expected Membership, got {other:?}"),
        }
    }

    #[test]
    fn ocmd_membership_truth_table_via_layer_set() {
        // /AllOn over [5, 6] with both default ON.
        let pdf = build_pdf_with_ocmd(b"AllOn", &[]);
        let v = ocmd_visibility(&pdf);

        for a in [false, true] {
            for b in [false, true] {
                let mut s = LayerSet::new();
                s.set(5, a);
                s.set(6, b);
                let expected = a && b;
                assert_eq!(
                    s.evaluate(&v),
                    expected,
                    "AllOn(5={a}, 6={b}) expected {expected}"
                );
            }
        }
    }

    /// Build a PDF with an OCMD using a `/VE` expression
    /// `[/And [layer_5] [/Or [layer_6] [/Not [layer_7]]]]`.
    fn build_pdf_with_ve_expression() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.6\n");
        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /OCProperties << \
              /OCGs [5 0 R 6 0 R 7 0 R] /D << /Order [5 0 R 6 0 R 7 0 R] >> >> >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] \
              /Contents 4 0 R /Resources << /Properties << /OC1 8 0 R >> >> >>\nendobj\n",
        );
        let stream = b"/OC /OC1 BDC q 0 0 1 rg 0 0 100 100 re f Q EMC";
        let stream_obj = format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
            stream.len(),
            std::str::from_utf8(stream).unwrap()
        );
        push_obj(&mut pdf, stream_obj.as_bytes());
        push_obj(&mut pdf, b"5 0 obj\n<< /Type /OCG /Name (A) >>\nendobj\n");
        push_obj(&mut pdf, b"6 0 obj\n<< /Type /OCG /Name (B) >>\nendobj\n");
        push_obj(&mut pdf, b"7 0 obj\n<< /Type /OCG /Name (C) >>\nendobj\n");
        // OCMD with /VE = [/And [/Layer 5] [/Or [/Layer 6] [/Not [/Layer 7]]]]
        // PDF /VE leaves are bare OCG refs (e.g. `5 0 R`), not nested
        // arrays — only operators wrap their operands in arrays.
        push_obj(
            &mut pdf,
            b"8 0 obj\n<< /Type /OCMD /VE [/And 5 0 R [/Or 6 0 R [/Not 7 0 R]]] >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 9\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 9 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        pdf
    }

    #[test]
    fn ve_expression_parsed_into_visibility_expr() {
        let pdf = build_pdf_with_ve_expression();
        let v = ocmd_visibility(&pdf);
        match &v {
            OcgVisibility::Expression { expr, .. } => match expr {
                VisibilityExpr::And(args) => {
                    assert_eq!(args.len(), 2);
                    assert!(matches!(args[0], VisibilityExpr::Layer(5)));
                    match &args[1] {
                        VisibilityExpr::Or(or_args) => {
                            assert_eq!(or_args.len(), 2);
                            assert!(matches!(or_args[0], VisibilityExpr::Layer(6)));
                            match &or_args[1] {
                                VisibilityExpr::Not(inner) => {
                                    assert!(matches!(**inner, VisibilityExpr::Layer(7)));
                                }
                                other => panic!("expected Not, got {other:?}"),
                            }
                        }
                        other => panic!("expected Or, got {other:?}"),
                    }
                }
                other => panic!("expected And, got {other:?}"),
            },
            other => panic!("expected Expression, got {other:?}"),
        }

        // Truth table over (a, b, c) for a && (b || !c).
        for a in [false, true] {
            for b in [false, true] {
                for c in [false, true] {
                    let mut s = LayerSet::new();
                    s.set(5, a);
                    s.set(6, b);
                    s.set(7, c);
                    let expected = a && (b || !c);
                    assert_eq!(
                        s.evaluate(&v),
                        expected,
                        "(a={a}, b={b}, c={c}) expected {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn malformed_ve_falls_back_to_membership() {
        // /VE with an unknown leading operator name.
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.6\n");
        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };
        push_obj(
            &mut pdf,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /OCProperties << \
              /OCGs [5 0 R] /D << /Order [5 0 R] >> >> >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] \
              /Contents 4 0 R /Resources << /Properties << /OC1 6 0 R >> >> >>\nendobj\n",
        );
        let stream = b"/OC /OC1 BDC q 1 0 0 rg 0 0 100 100 re f Q EMC";
        let stream_obj = format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
            stream.len(),
            std::str::from_utf8(stream).unwrap()
        );
        push_obj(&mut pdf, stream_obj.as_bytes());
        push_obj(&mut pdf, b"5 0 obj\n<< /Type /OCG /Name (X) >>\nendobj\n");
        // /VE with /Not arity 2 — invalid → falls back to /OCGs membership.
        push_obj(
            &mut pdf,
            b"6 0 obj\n<< /Type /OCMD /VE [/Not 5 0 R 5 0 R] /OCGs [5 0 R] /P /AnyOn >>\nendobj\n",
        );
        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 7\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 7 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        let v = ocmd_visibility(&pdf);
        match v {
            OcgVisibility::Membership {
                ocg_ids, policy, ..
            } => {
                assert_eq!(ocg_ids, vec![5]);
                assert_eq!(policy, MembershipPolicy::AnyOn);
            }
            other => panic!("expected fallback to Membership, got {other:?}"),
        }
    }

    #[test]
    fn layer_set_from_configuration_applies_base_state() {
        let pdf = build_pdf_with_layer_hierarchy();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();

        // Default config: BaseState=Off, ON=[5,7], OFF=[9].
        let d = layers::layer_set_from_configuration(&doc, 0).unwrap();
        assert_eq!(d.get(5), Some(true));
        assert_eq!(d.get(6), Some(false));
        assert_eq!(d.get(7), Some(true));
        assert_eq!(d.get(8), Some(false));
        assert_eq!(d.get(9), Some(false));

        // Alternate config: BaseState=On, OFF=[5].
        let alt = layers::layer_set_from_configuration(&doc, 1).unwrap();
        assert_eq!(alt.get(5), Some(false));
        assert_eq!(alt.get(6), Some(true));
        assert_eq!(alt.get(7), Some(true));

        // Out-of-range index returns None.
        assert!(layers::layer_set_from_configuration(&doc, 99).is_none());
    }

    /// Build a PDF with three OCGs and a pair of `/AS` rules:
    ///
    /// - Layer 5 ("Watermark") has `/Usage /Print /PrintState /OFF`
    ///   and an `/AS` rule that turns it OFF on `/Print`.
    /// - Layer 6 ("ScreenOnly") has `/Usage /View /ViewState /ON` and
    ///   an `/AS` rule that turns it OFF on `/Print`.
    /// - Layer 7 ("Hint") has `/Usage /Export /ExportState /OFF` but
    ///   **no** matching `/AS` rule — should stay at default
    ///   regardless of intent.
    fn build_pdf_with_auto_state_rules() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.6\n");
        let mut offsets: Vec<usize> = Vec::new();
        let mut push_obj = |buf: &mut Vec<u8>, body: &[u8]| {
            offsets.push(buf.len());
            buf.extend(body);
        };

        let mut cat = Vec::new();
        cat.extend(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /OCProperties << ");
        cat.extend(b"/OCGs [5 0 R 6 0 R 7 0 R] /D << /Order [5 0 R 6 0 R 7 0 R] ");
        cat.extend(b"/AS [");
        // Rule 1: on Print, consult /Print category for Watermark + ScreenOnly.
        cat.extend(b"<< /Event /Print /Category [/Print] /OCGs [5 0 R 6 0 R] >> ");
        // Rule 2: on Export, consult /Export category for Watermark only.
        cat.extend(b"<< /Event /Export /Category [/Export] /OCGs [5 0 R] >>");
        cat.extend(b"] ");
        cat.extend(b">> >>\nendobj\n");
        push_obj(&mut pdf, &cat);
        push_obj(
            &mut pdf,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>\nendobj\n",
        );
        // 4: filler.
        push_obj(&mut pdf, b"4 0 obj\nnull\nendobj\n");
        // 5: Watermark — ON by default; /AS Print → OFF.
        push_obj(
            &mut pdf,
            b"5 0 obj\n<< /Type /OCG /Name (Watermark) \
              /Usage << /Print << /PrintState /OFF /Subtype /Watermark >> \
                       /Export << /ExportState /OFF >> \
                    >> >>\nendobj\n",
        );
        // 6: ScreenOnly — Usage /View ON, /Print would turn OFF.
        push_obj(
            &mut pdf,
            b"6 0 obj\n<< /Type /OCG /Name (ScreenOnly) \
              /Usage << /View << /ViewState /ON >> \
                       /Print << /PrintState /OFF >> \
                    >> >>\nendobj\n",
        );
        // 7: Hint — has /Export usage hint but no matching /AS rule.
        push_obj(
            &mut pdf,
            b"7 0 obj\n<< /Type /OCG /Name (Hint) \
              /Usage << /Export << /ExportState /OFF >> >> >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 8\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        for off in &offsets {
            pdf.extend(format!("{:010} 00000 n\r\n", off).as_bytes());
        }
        pdf.extend(b"trailer\n<< /Size 8 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        pdf
    }

    #[test]
    fn layer_set_for_view_keeps_defaults() {
        let pdf = build_pdf_with_auto_state_rules();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let set = doc.layer_set_for(RenderIntent::View);

        // No /AS rule fires for View; every layer stays at its default.
        assert_eq!(set.get(5), Some(true));
        assert_eq!(set.get(6), Some(true));
        assert_eq!(set.get(7), Some(true));
    }

    #[test]
    fn layer_set_for_print_applies_off_rules() {
        let pdf = build_pdf_with_auto_state_rules();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let set = doc.layer_set_for(RenderIntent::Print);

        // Rule 1 fired: Watermark and ScreenOnly turn OFF for print.
        assert_eq!(set.get(5), Some(false));
        assert_eq!(set.get(6), Some(false));
        // Hint has /Usage hint but no /AS rule → still default ON.
        assert_eq!(set.get(7), Some(true));
    }

    #[test]
    fn layer_set_for_export_only_touches_listed_ocgs() {
        let pdf = build_pdf_with_auto_state_rules();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let set = doc.layer_set_for(RenderIntent::Export);

        // Rule 2 fired: Watermark off for export.
        assert_eq!(set.get(5), Some(false));
        // ScreenOnly is not listed in any /Export rule → default.
        assert_eq!(set.get(6), Some(true));
        // Hint's /Usage is informational only without an /AS rule.
        assert_eq!(set.get(7), Some(true));
    }

    #[test]
    fn layer_set_for_with_no_oc_properties_returns_empty() {
        let pdf = build_minimal_pdf();
        let doc = PdfDocument::from_bytes(&pdf).unwrap();
        let set = doc.layer_set_for(RenderIntent::Print);
        assert!(set.is_empty());
    }

    /// Build a minimal valid PDF for testing.
    fn build_minimal_pdf() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend(b"%PDF-1.4\n");

        // Object 1: Catalog
        let obj1_offset = pdf.len();
        pdf.extend(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

        // Object 2: Pages
        let obj2_offset = pdf.len();
        pdf.extend(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

        // Object 3: Page
        let obj3_offset = pdf.len();
        pdf.extend(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n");

        // Xref
        let xref_offset = pdf.len();
        pdf.extend(b"xref\n0 4\n");
        pdf.extend(b"0000000000 65535 f\r\n");
        pdf.extend(format!("{:010} 00000 n\r\n", obj1_offset).as_bytes());
        pdf.extend(format!("{:010} 00000 n\r\n", obj2_offset).as_bytes());
        pdf.extend(format!("{:010} 00000 n\r\n", obj3_offset).as_bytes());
        pdf.extend(b"trailer\n<< /Size 4 /Root 1 0 R >>\n");
        pdf.extend(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());

        pdf
    }
}
