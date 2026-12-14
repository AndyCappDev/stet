// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! File handle storage for PostScript file I/O.
//!
//! Files are identified by `EntityId` indices. Stdin (0), stdout (1), and
//! stderr (2) are pre-allocated at well-known positions.
//!
//! Phase 5 adds filter support: `FileHandle::Filter` wraps a `FilterState`
//! that decodes data from an underlying source file, and `FileHandle::StringSource`
//! provides a read-only byte stream from in-memory data.

use std::collections::HashMap;
use std::io::{self, BufReader, IsTerminal, Read, Seek, Write};
use std::sync::Arc;

use crate::file_access::{Access, HostPolicy};
use crate::object::{EntityId, PsObject};

/// State for a RunLengthDecode filter.
#[derive(Debug)]
#[non_exhaustive]
pub enum RleState {
    /// Waiting for a length byte.
    Init,
    /// Copying `remaining` literal bytes.
    Literal { remaining: u16 },
    /// Repeating `byte` for `remaining` times.
    Repeat { byte: u8, remaining: u16 },
    /// End of data (saw 128).
    Eod,
}

/// Which filter to apply.
#[non_exhaustive]
pub enum FilterKind {
    /// Hex digit pairs → bytes, EOD = `>`.
    ASCIIHexDecode,
    /// Base-85 groups → bytes, EOD = `~>`.
    ASCII85Decode {
        group: Vec<u8>,
    },
    RunLengthDecode {
        state: RleState,
    },
    FlateDecode {
        decompressor: flate2::Decompress,
        raw_buf: Vec<u8>,
        predictor: u8,
        columns: u32,
        colors: u32,
        bpc: u32,
        prev_row: Vec<u8>,
    },
    LZWDecode {
        decoder: weezl::decode::Decoder,
        raw_buf: Vec<u8>,
    },
    /// JPEG: lazily decoded on first read from source.
    DCTDecode {
        decoded: bool,
        color_transform: Option<bool>,
    },
    /// JBIG2 (bi-level raster): buffered, lazily decoded on first read.
    /// Output is row-packed 1-bit-per-pixel (8 pixels/byte, MSB first), with
    /// 0=black and 1=white per PDF DeviceGray convention.
    JBIG2Decode {
        decoded: bool,
        /// Optional /JBIG2Globals stream contents (shared globals segment
        /// referenced by the embedded image data). Decoded once and used
        /// as the `globals` argument to `hayro_jbig2::decode_embedded`.
        globals: Option<Vec<u8>>,
    },
    /// JPEG 2000 (JP2 / J2K): buffered, lazily decoded on first read.
    /// Output is interleaved pixel data; the caller declares the colour
    /// space via `setcolorspace` (the JPX-internal CS is informational).
    JPXDecode {
        decoded: bool,
    },
    SubFileDecode {
        eod_string: Vec<u8>,
        eod_count: i32,
        bytes_remaining: Option<i64>,
        /// Bytes of `eod_string` matched so far. Kept across refills, so a
        /// marker that straddles two refills is still found.
        matched: usize,
        /// Occurrences of `eod_string` found so far (for EODCount > 0).
        found: i32,
    },
    /// CCITT Group 3/4 fax decode (lazily decoded on first read).
    CCITTFaxDecode {
        /// Whether decoding has been performed yet.
        decoded: bool,
        /// K parameter: <0 = Group 4, =0 = Group 3 1-D, >0 = Group 3 2-D.
        k: i32,
        /// Image width in pixels.
        columns: u32,
        /// Image height (0 = unknown).
        rows: u32,
        /// Whether to expect EOL patterns.
        end_of_line: bool,
        /// Whether encoded lines are byte-aligned.
        encoded_byte_align: bool,
        /// Whether EOFB/RTC terminates data.
        end_of_block: bool,
        /// Pixel polarity: false = 0 is black (PS default).
        black_is1: bool,
    },
    /// eexec decryption filter (Type 1 font encryption).
    EexecDecode {
        /// Current cipher state (initial: 55665).
        r: u16,
        /// None = not yet detected, Some(true) = hex, Some(false) = binary.
        is_hex: Option<bool>,
        /// Number of plaintext bytes produced so far (first 4 are random, skip them).
        skip_count: u32,
        /// Leftover hex digit from previous refill (hex mode only).
        hex_leftover: Option<u8>,
    },
    // -- Encode filters (write direction) --
    /// Bytes → hex digit pairs, EOD = `>`.
    ASCIIHexEncode,
    /// Bytes → base-85 groups, EOD = `~>`.
    ASCII85Encode {
        /// Accumulates up to 4 bytes before encoding a group.
        buf: Vec<u8>,
        /// Column counter for line breaking (~80 chars).
        col: usize,
    },
    /// Bytes → run-length encoded data, EOD = byte 128.
    /// Encodes incrementally during writes (streaming).
    RunLengthEncode {
        /// Pending literal bytes not yet emitted (max 128).
        pending: Vec<u8>,
        /// Current repeat byte being tracked.
        run_byte: Option<u8>,
        /// Count of current repeat run.
        run_count: usize,
    },
    /// Bytes → zlib-compressed data (with optional predictor pre-processing).
    FlateEncode {
        compressor: flate2::Compress,
        predictor: u8,
        columns: u32,
        colors: u32,
        bpc: u32,
        /// Row width in bytes (columns * colors * bpc / 8).
        row_width: usize,
        /// Bytes per pixel for PNG Sub filter.
        bpp: usize,
        /// Buffer for accumulating input until a full row is available.
        encode_buf: Vec<u8>,
        /// Previous row for PNG predictor (unused for TIFF predictor 2).
        prev_row: Vec<u8>,
    },
    /// Bytes → LZW-compressed data.
    LZWEncode {
        encoder: weezl::encode::Encoder,
    },
    /// Identity encode filter (pass-through).
    NullEncode,
    /// JPEG encode: buffers all input, encodes on close.
    DCTEncode {
        buf: Vec<u8>,
        columns: u32,
        rows: u32,
        colors: u32,
        quality: u8,
        color_transform: bool,
    },
    /// A decode filter that has decoded all its data. What it decoded with is
    /// released here, because the file itself often stays open until a
    /// `restore`: `image` reads just the bytes it needs, and never meets the
    /// end of the file that would close it.
    Finished,
}

/// Decoded-data buffer state for a filter file.
#[non_exhaustive]
pub struct FilterState {
    pub kind: FilterKind,
    pub source: EntityId,
    pub output_buf: Vec<u8>,
    pub output_pos: usize,
    pub putback: Vec<u8>,
    pub eof: bool,
    /// Total bytes consumed by the caller (for fileposition).
    pub bytes_read: u64,
    /// Whether `source` belongs to this filter: a string source stet made
    /// for a string or procedure data source, which nothing else can reach.
    /// Closing the filter closes it too.
    pub owns_source: bool,
    /// How many bytes the reader needs, when it said so (see
    /// [`FileStore::expect_read`]); 0 otherwise.
    expected: usize,
    /// The JPEG of a `DCTDecode` filter that has decoded only the bytes
    /// expected, and their number: the rest are decoded if asked for.
    partly_decoded: Option<(Vec<u8>, usize)>,
}

impl FilterState {
    /// The next decoded byte, if the buffer holds one. Taking the last one
    /// of the filter's data releases the buffer.
    fn next_decoded(&mut self) -> Option<u8> {
        let b = *self.output_buf.get(self.output_pos)?;
        self.output_pos += 1;
        self.bytes_read += 1;
        if self.eof && self.output_pos == self.output_buf.len() {
            self.output_buf = Vec::new();
            self.output_pos = 0;
        }
        Some(b)
    }
}

/// The underlying handle for a file.
pub enum FileHandle {
    /// Real file on disk (buffered for efficient byte-at-a-time reads).
    Real(BufReader<std::fs::File>),
    /// Standard input (uses stdin).
    Stdin,
    /// Standard output (uses stdout).
    Stdout,
    /// Standard error (uses stderr).
    Stderr,
    /// File has been closed.
    Closed,
    /// Decode/encode filter wrapping another file.
    Filter(Box<FilterState>),
    /// In-memory byte source (for string-backed data).
    ///
    /// The bytes are shared so the scanner can hold them while it allocates
    /// through the `Context` that owns this store. An `Arc<Vec<u8>>` rather
    /// than an `Arc<[u8]>`, because wrapping a `Vec` moves it where
    /// converting one to `Arc<[u8]>` copies it, and a source can be a whole
    /// job.
    StringSource { data: Arc<Vec<u8>>, pos: usize },
    /// A procedure data source that has not been run yet (PLRM 3.8.4).
    ///
    /// This is a *transitional* state. The procedure has to be executed by the
    /// interpreter, which `FileStore` cannot reach, so the read path leaves it
    /// alone and `Context::pump_proc_sources` replaces the whole handle with a
    /// `StringSource` before any read reaches it. Every other part of the store
    /// therefore only ever sees `StringSource`.
    ///
    /// Reading one directly is a bug — a consumer that failed to pump first —
    /// and falls through to the "not readable" arm rather than quietly
    /// reporting end-of-file, so the mistake is visible instead of silently
    /// truncating the stream to nothing.
    PendingProc { proc: PsObject },
}

/// Encode a byte slice using PostScript RLE format.
///
/// Emit a literal run (prefix = len-1, then the bytes).
fn rle_emit_literals(pending: &[u8]) -> Vec<u8> {
    if pending.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(pending.len() + 1);
    out.push((pending.len() - 1) as u8);
    out.extend_from_slice(pending);
    out
}

/// Emit a repeat run (prefix = 257-count, then the byte).
fn rle_emit_repeat(byte: u8, count: usize) -> [u8; 2] {
    [(257 - count) as u8, byte]
}

/// Metadata and handle for one open file.
#[non_exhaustive]
pub struct FileEntry {
    pub handle: FileHandle,
    pub name: String,
    pub mode: String,
    /// Current line number (1-based), incremented as newlines are consumed.
    pub line_num: u32,
    /// Newlines consumed but not yet applied to `line_num`. Flushed at the
    /// start of the next token read so that `line` reports the line the
    /// current token is on, not the line after it.
    pub pending_newlines: u32,
    /// Whether the file object is in global VM, as its `EntityId` also says
    /// (see [`crate::context::Context::adopt_file`]). `restore` closes and
    /// reclaims local files only.
    pub global: bool,
    /// The save that was current when the file was made
    /// ([`SaveStack::last_save_id`](crate::save_stack::SaveStack::last_save_id)),
    /// as `EntityMeta::created_after_save` is for the other composites;
    /// 0 when no save was outstanding.
    pub created_after_save: u32,
    /// Bytes put back on a disk file or `%stdin`, read again before the
    /// file's own, last put back first (see [`FileStore::putback_bytes`]).
    /// A file held in memory moves its position back instead, and a filter
    /// keeps its own.
    pushback: Vec<u8>,
    /// Whether this is a reusable stream: see
    /// [`FileStore::create_reusable_stream`].
    reusable: bool,
}

/// Storage for all open PostScript files.
pub struct FileStore {
    files: Vec<FileEntry>,
    /// Number of `FileHandle::PendingProc` handles currently outstanding.
    ///
    /// `Context::pump_proc_sources` is called before every file read,
    /// including from the interpreter's token loop, so it needs an O(1) way to
    /// answer "nothing to do" — which is the case for essentially every read
    /// in every job.
    pending_procs: usize,
    /// Virtual filesystem: maps paths to embedded byte data.
    /// Used in WASM builds to serve resources without real filesystem access.
    embedded_files: HashMap<String, &'static [u8]>,
    /// Asked for an embedded file the map does not hold, with the normalized
    /// path (`resources/CMap/90ms-RKSJ-H`): a program embedding stet can
    /// supply resources on demand. See [`FileStore::set_embedded_provider`].
    embedded_provider: Option<EmbeddedProvider>,
}

/// Supplies embedded files on demand: the normalized path in, the file's
/// bytes out, or `None` when there is no such file. The bytes are shared, so
/// a provider can hand over a file it builds or reads at run time and keep
/// its own copy.
pub type EmbeddedProvider = Box<dyn Fn(&str) -> Option<Arc<[u8]>> + Send + Sync>;

/// An embedded file's bytes: built into the program, or supplied by the
/// [`EmbeddedProvider`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum EmbeddedFile {
    /// Registered with [`FileStore::add_embedded_file`].
    Static(&'static [u8]),
    /// Supplied by the provider set with [`FileStore::set_embedded_provider`].
    Shared(Arc<[u8]>),
}

impl std::ops::Deref for EmbeddedFile {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Static(data) => data,
            Self::Shared(data) => data,
        }
    }
}

/// Well-known file entity IDs. The standard files are in global VM, as in
/// Ghostscript: no `restore` closes them.
pub const FILE_STDIN: EntityId = EntityId::global(0);
pub const FILE_STDOUT: EntityId = EntityId::global(1);
pub const FILE_STDERR: EntityId = EntityId::global(2);

impl FileStore {
    /// Create a new FileStore with stdin/stdout/stderr pre-allocated.
    pub fn new() -> Self {
        let mut store = Self {
            files: Vec::new(),
            pending_procs: 0,
            embedded_files: HashMap::new(),
            embedded_provider: None,
        };
        // Pre-allocate standard streams at known positions
        store.files.push(FileEntry {
            handle: FileHandle::Stdin,
            name: "%stdin".to_string(),
            mode: "r".to_string(),
            line_num: 1,
            pending_newlines: 0,
            global: true,
            created_after_save: 0,
            pushback: Vec::new(),
            reusable: false,
        });
        store.files.push(FileEntry {
            handle: FileHandle::Stdout,
            name: "%stdout".to_string(),
            mode: "w".to_string(),
            line_num: 1,
            pending_newlines: 0,
            global: true,
            created_after_save: 0,
            pushback: Vec::new(),
            reusable: false,
        });
        store.files.push(FileEntry {
            handle: FileHandle::Stderr,
            name: "%stderr".to_string(),
            mode: "w".to_string(),
            line_num: 1,
            pending_newlines: 0,
            global: true,
            created_after_save: 0,
            pushback: Vec::new(),
            reusable: false,
        });
        store
    }

    /// Register an embedded file mapping (path → static byte data).
    pub fn add_embedded_file(&mut self, path: &str, data: &'static [u8]) {
        self.embedded_files.insert(path.to_string(), data);
    }

    /// Look up an embedded file by path. Returns the data if found.
    ///
    /// Normalizes the path by stripping leading `/` and collapsing `//` to `/`
    /// to handle paths like `/resources/Font//Helvetica.t1` built by PS code.
    pub fn get_embedded_file(&self, path: &str) -> Option<EmbeddedFile> {
        if let Some(data) = self.embedded_file_named(path) {
            return Some(data);
        }
        // Normalize: strip leading "/" and collapse "//" → "/"
        let normalized = path.trim_start_matches('/').replace("//", "/");
        if normalized == path {
            return None;
        }
        self.embedded_file_named(&normalized)
    }

    /// The embedded file `name` names exactly, built in or from the
    /// provider. The provider is asked only for a name in its normalized
    /// form: `open_with` decides by this lookup what is embedded, and a
    /// spelling with a leading `/` or a `//` is a host path for its policy.
    fn embedded_file_named(&self, name: &str) -> Option<EmbeddedFile> {
        if let Some(data) = self.embedded_files.get(name) {
            return Some(EmbeddedFile::Static(data));
        }
        if name.starts_with('/') || name.contains("//") {
            return None;
        }
        self.embedded_provider
            .as_ref()
            .and_then(|p| p(name))
            .map(EmbeddedFile::Shared)
    }

    /// Supply embedded files on demand: `provider` is asked for each path
    /// the embedded map does not hold (normalized: no leading `/`, no `//`),
    /// before the file system. A program embedding stet uses it for
    /// resources too many or too large to register up front, such as CMaps.
    /// The provider is asked again on each lookup, so it caches what it
    /// builds itself.
    pub fn set_embedded_provider(&mut self, provider: Option<EmbeddedProvider>) {
        self.embedded_provider = provider;
    }

    /// Open a file, returning its EntityId.
    ///
    /// For read mode, checks the embedded file map first (for WASM builds).
    /// A host file is opened unless
    /// [`deny_host_access`](stet_fonts::host::deny_host_access) was called;
    /// [`Self::open_with`] applies a [`HostPolicy`] as well.
    pub fn open(&mut self, name: &str, mode: &str) -> io::Result<EntityId> {
        self.open_with(name, mode, &HostPolicy::full())
    }

    /// [`Self::open`], opening a host file only where `policy` allows the
    /// access `mode` needs: reading for `r`, writing for `w` and `a`, both
    /// for `r+`. A refusal is [`io::ErrorKind::PermissionDenied`], whether
    /// or not the file exists. Special files and embedded resources are not
    /// host files.
    pub fn open_with(
        &mut self,
        name: &str,
        mode: &str,
        policy: &HostPolicy<'_>,
    ) -> io::Result<EntityId> {
        // Handle special names
        match name {
            "%stdin" => {
                if mode != "r" {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "%stdin is read-only",
                    ));
                }
                return Ok(FILE_STDIN);
            }
            "%stdout" => {
                if mode != "w" {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "%stdout is write-only",
                    ));
                }
                return Ok(FILE_STDOUT);
            }
            "%stderr" => {
                if mode != "w" {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "%stderr is write-only",
                    ));
                }
                return Ok(FILE_STDERR);
            }
            "%lineedit" | "%statementedit" => {
                if mode != "r" {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "read-only special file",
                    ));
                }
                if !stet_fonts::host::host_access_allowed() {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "EOF on stdin"));
                }
                // Read one line from stdin, strip trailing newline
                let mut line = String::new();
                let n = io::stdin().read_line(&mut line)?;
                if n == 0 {
                    // EOF — signal undefinedfilename (executive catches this and exits)
                    return Err(io::Error::new(io::ErrorKind::NotFound, "EOF on stdin"));
                }
                if line.ends_with('\n') {
                    line.pop();
                    if line.ends_with('\r') {
                        line.pop();
                    }
                }
                return Ok(self.create_string_source(line.into_bytes()));
            }
            _ => {}
        }

        // Check embedded files for read access. The name must match exactly,
        // a built-in file or one from the provider alike: any other spelling
        // is a host path, which the policy below decides on.
        if mode == "r"
            && let Some(data) = self.embedded_file_named(name)
        {
            let id = EntityId(self.files.len() as u32);
            self.files.push(FileEntry {
                handle: FileHandle::StringSource {
                    data: Arc::new(data.to_vec()),
                    pos: 0,
                },
                name: name.to_string(),
                mode: mode.to_string(),
                line_num: 1,
                pending_newlines: 0,
                global: false,
                created_after_save: 0,
                pushback: Vec::new(),
                reusable: false,
            });
            return Ok(id);
        }

        let path = std::path::Path::new(name);
        let allowed = match mode {
            "r" => policy.allows(path, Access::Read),
            "w" | "a" => policy.allows(path, Access::Write),
            "r+" => policy.allows(path, Access::Read) && policy.allows(path, Access::Write),
            // Not a mode: refused as one below.
            _ => true,
        };
        if !allowed {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "host access denied",
            ));
        }
        let file = match mode {
            "r" => std::fs::File::open(name)?,
            "w" => std::fs::File::create(name)?,
            "a" => std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(name)?,
            "r+" => std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(name)?,
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid mode")),
        };

        let id = EntityId(self.files.len() as u32);
        self.files.push(FileEntry {
            handle: FileHandle::Real(BufReader::new(file)),
            name: name.to_string(),
            mode: mode.to_string(),
            line_num: 1,
            pending_newlines: 0,
            global: false,
            created_after_save: 0,
            pushback: Vec::new(),
            reusable: false,
        });
        Ok(id)
    }

    /// Create a filter file that reads from `source` through `kind`.
    pub fn create_filter(&mut self, source: EntityId, kind: FilterKind) -> EntityId {
        let id = EntityId(self.files.len() as u32);
        self.files.push(FileEntry {
            handle: FileHandle::Filter(Box::new(FilterState {
                kind,
                source,
                output_buf: Vec::new(),
                output_pos: 0,
                putback: Vec::new(),
                eof: false,
                bytes_read: 0,
                owns_source: false,
                expected: 0,
                partly_decoded: None,
            })),
            name: "%filter".to_string(),
            mode: "r".to_string(),
            line_num: 1,
            pending_newlines: 0,
            global: false,
            created_after_save: 0,
            pushback: Vec::new(),
            reusable: false,
        });
        id
    }

    /// Create a filter file with pre-filled output buffer (for DCTDecode).
    pub fn create_filter_with_data(
        &mut self,
        source: EntityId,
        kind: FilterKind,
        data: Vec<u8>,
    ) -> EntityId {
        let id = EntityId(self.files.len() as u32);
        self.files.push(FileEntry {
            handle: FileHandle::Filter(Box::new(FilterState {
                kind,
                source,
                output_buf: data,
                output_pos: 0,
                putback: Vec::new(),
                eof: false,
                bytes_read: 0,
                owns_source: false,
                expected: 0,
                partly_decoded: None,
            })),
            name: "%filter".to_string(),
            mode: "r".to_string(),
            line_num: 1,
            pending_newlines: 0,
            global: false,
            created_after_save: 0,
            pushback: Vec::new(),
            reusable: false,
        });
        id
    }

    /// Create an encode filter that writes encoded data to `target`.
    pub fn create_encode_filter(&mut self, target: EntityId, kind: FilterKind) -> EntityId {
        let id = EntityId(self.files.len() as u32);
        self.files.push(FileEntry {
            handle: FileHandle::Filter(Box::new(FilterState {
                kind,
                source: target, // "source" is the write target for encode filters
                output_buf: Vec::new(),
                output_pos: 0,
                putback: Vec::new(),
                eof: false,
                bytes_read: 0,
                owns_source: false,
                expected: 0,
                partly_decoded: None,
            })),
            name: "%filter".to_string(),
            mode: "w".to_string(),
            line_num: 1,
            pending_newlines: 0,
            global: false,
            created_after_save: 0,
            pushback: Vec::new(),
            reusable: false,
        });
        id
    }

    /// Create a string-backed data source.
    pub fn create_string_source(&mut self, data: Vec<u8>) -> EntityId {
        let id = EntityId(self.files.len() as u32);
        self.files.push(FileEntry {
            handle: FileHandle::StringSource {
                data: Arc::new(data),
                pos: 0,
            },
            name: "%stringsource".to_string(),
            mode: "r".to_string(),
            line_num: 1,
            pending_newlines: 0,
            global: false,
            created_after_save: 0,
            pushback: Vec::new(),
            reusable: false,
        });
        id
    }

    /// Create a reusable stream (PLRM 3.13 "ReusableStreamDecode Filter")
    /// holding `data`: a file that can be positioned anywhere from 0 to its
    /// length and read many times. Reaching its end does not close it,
    /// `resetfile` takes it back to its start, and `bytesavailable` is its
    /// length less its position.
    pub fn create_reusable_stream(&mut self, data: Vec<u8>) -> EntityId {
        let id = self.create_string_source(data);
        let entry = &mut self.files[id.raw_index()];
        entry.name = "%reusablestream".to_string();
        entry.reusable = true;
        id
    }

    /// Whether `entity` is a reusable stream
    /// ([`Self::create_reusable_stream`]).
    pub fn is_reusable(&self, entity: EntityId) -> bool {
        self.files[entity.raw_index()].reusable
    }

    /// Create a not-yet-run procedure data source (PLRM 3.8.4).
    ///
    /// The procedure is executed by `Context::pump_proc_sources`, which
    /// replaces this handle with a `StringSource`. See
    /// [`FileHandle::PendingProc`].
    pub fn create_proc_source(&mut self, proc: PsObject) -> EntityId {
        let id = EntityId(self.files.len() as u32);
        self.pending_procs += 1;
        self.files.push(FileEntry {
            handle: FileHandle::PendingProc { proc },
            name: "%procsource".to_string(),
            mode: "r".to_string(),
            line_num: 1,
            pending_newlines: 0,
            global: false,
            created_after_save: 0,
            pushback: Vec::new(),
            reusable: false,
        });
        id
    }

    /// Find the first procedure data source underneath `entity` that has not
    /// been run yet, following the chain of filters down to their sources.
    ///
    /// Returns the source's entity, the procedure to run, and whether a
    /// `FlateDecode` filter sits anywhere above it — see
    /// `Context::pump_proc_sources` for what that flag is for.
    pub fn pending_proc_source(&self, entity: EntityId) -> Option<(EntityId, PsObject, bool)> {
        if self.pending_procs == 0 {
            return None;
        }
        let mut cur = entity;
        let mut saw_flate = false;
        // The chain is built by `filter`, one link per nested filter, so it is
        // short; the bound is only here so a malformed cycle cannot hang.
        for _ in 0..256 {
            match self.files.get(cur.raw_index()).map(|e| &e.handle) {
                Some(FileHandle::PendingProc { proc }) => {
                    return Some((cur, *proc, saw_flate));
                }
                Some(FileHandle::Filter(state)) => {
                    if matches!(state.kind, FilterKind::FlateDecode { .. }) {
                        saw_flate = true;
                    }
                    cur = state.source;
                }
                _ => return None,
            }
        }
        None
    }

    /// The filter that reads straight from `source`, found by following the
    /// chain of filters down from `entity`; `None` when `source` is `entity`
    /// itself or is not under it.
    ///
    /// For a procedure data source, this is the filter whose end-of-data
    /// mark says when the procedure has been asked for enough.
    pub fn filter_reading(&self, entity: EntityId, source: EntityId) -> Option<&FilterKind> {
        let mut cur = entity;
        for _ in 0..256 {
            match self.files.get(cur.raw_index()).map(|e| &e.handle) {
                Some(FileHandle::Filter(state)) if state.source == source => {
                    return Some(&state.kind);
                }
                Some(FileHandle::Filter(state)) => cur = state.source,
                _ => return None,
            }
        }
        None
    }

    /// Close a not-yet-run procedure data source whose procedure did not
    /// survive a `restore`.
    ///
    /// PLRM 3.7.3: `restore` closes any file opened since the matching `save`.
    /// A procedure source created inside the save is exactly that, and its
    /// procedure lives in the local VM the restore just reclaimed, so the
    /// handle has to go rather than be left pointing at a retired array.
    pub fn close_pending_proc(&mut self, entity: EntityId) {
        let entry = &mut self.files[entity.raw_index()];
        if matches!(entry.handle, FileHandle::PendingProc { .. }) {
            entry.handle = FileHandle::Closed;
            self.pending_procs = self.pending_procs.saturating_sub(1);
        }
    }

    /// Every not-yet-run procedure data source, as `(file entity, procedure)`.
    ///
    /// `PendingProc` is the only place `FileStore` holds a `PsObject`, so it is
    /// the only thing here the VM audit has to treat as a root: the procedure
    /// keeps an array alive that a `restore` would otherwise be free to retire.
    pub fn pending_proc_handles(&self) -> Vec<(EntityId, PsObject)> {
        if self.pending_procs == 0 {
            return Vec::new();
        }
        self.files
            .iter()
            .enumerate()
            .filter_map(|(i, e)| match e.handle {
                FileHandle::PendingProc { proc } => Some((self.id_of(i), proc)),
                _ => None,
            })
            .collect()
    }

    /// Replace a `PendingProc` handle with the bytes its procedure produced.
    pub fn install_proc_data(&mut self, entity: EntityId, data: Vec<u8>) {
        let entry = &mut self.files[entity.raw_index()];
        debug_assert!(
            matches!(entry.handle, FileHandle::PendingProc { .. }),
            "install_proc_data on a handle that is not a pending procedure source"
        );
        entry.handle = FileHandle::StringSource {
            data: Arc::new(data),
            pos: 0,
        };
        self.pending_procs = self.pending_procs.saturating_sub(1);
    }

    /// Everything an open in-memory file holds, from its first byte,
    /// whatever its position — or `None` for a file of another kind or a
    /// closed one. A `ReusableStreamDecode` filter is such a file; this is
    /// how a consumer defined to read "from file position 0" does so
    /// without moving it.
    pub fn memory_contents(&self, entity: EntityId) -> Option<&[u8]> {
        match &self.files.get(entity.raw_index())?.handle {
            FileHandle::StringSource { data, .. } => Some(&data[..]),
            _ => None,
        }
    }

    /// Get remaining unread bytes from a StringSource file as a slice.
    ///
    /// Returns a borrowed slice of the remaining bytes (from `pos` to end).
    /// For non-StringSource files, returns an empty slice.
    pub fn get_remaining_bytes(&self, entity: EntityId) -> &[u8] {
        let entry = &self.files[entity.raw_index()];
        match &entry.handle {
            FileHandle::StringSource { data, pos } => &data[*pos..],
            _ => &[],
        }
    }

    /// A StringSource file's bytes, shared, and its read position: what
    /// [`Self::get_remaining_bytes`] gives, without borrowing the store.
    pub fn shared_remaining(&self, entity: EntityId) -> Option<(Arc<Vec<u8>>, usize)> {
        match &self.files.get(entity.raw_index())?.handle {
            FileHandle::StringSource { data, pos } => Some((Arc::clone(data), *pos)),
            _ => None,
        }
    }

    /// Advance the read position of a StringSource file by `n` bytes.
    pub fn advance_position(&mut self, entity: EntityId, n: usize) {
        let entry = &mut self.files[entity.raw_index()];
        if let FileHandle::StringSource { pos, .. } = &mut entry.handle {
            *pos += n;
        }
    }

    /// Get the current line number (1-based) for a file.
    pub fn line_num(&self, entity: EntityId) -> u32 {
        self.files[entity.raw_index()].line_num
    }

    /// Record newlines as pending. They will be applied to `line_num` at the
    /// start of the next token read via `flush_pending_newlines`.
    pub fn add_pending_newlines(&mut self, entity: EntityId, count: u32) {
        self.files[entity.raw_index()].pending_newlines += count;
    }

    /// Apply any pending newlines to `line_num`. Call this at the start of
    /// each token read so the line number reflects the current token's line.
    pub fn flush_pending_newlines(&mut self, entity: EntityId) {
        let entry = &mut self.files[entity.raw_index()];
        entry.line_num += entry.pending_newlines;
        entry.pending_newlines = 0;
    }

    /// Close a file.
    pub fn close(&mut self, entity: EntityId) -> io::Result<()> {
        // Check if this is an encode filter that needs finalization
        let is_encode = matches!(
            &self.files[entity.raw_index()].handle,
            FileHandle::Filter(state) if state.kind.is_encode()
        );
        if is_encode {
            return self.close_encode_filter(entity);
        }

        let entry = &mut self.files[entity.raw_index()];
        match &entry.handle {
            FileHandle::Stdin | FileHandle::Stdout | FileHandle::Stderr => Ok(()),
            FileHandle::Closed => Ok(()),
            FileHandle::Filter(state) => {
                // Close the filter, and its source only if the filter owns it.
                let owned_source = state.owns_source.then_some(state.source);
                entry.handle = FileHandle::Closed;
                match owned_source {
                    Some(source) => self.close(source),
                    None => Ok(()),
                }
            }
            FileHandle::PendingProc { .. } => {
                self.close_pending_proc(entity);
                Ok(())
            }
            _ => {
                entry.handle = FileHandle::Closed;
                entry.pushback.clear();
                Ok(())
            }
        }
    }

    /// Close a file that reading has taken to its end, as PLRM 3e `file`
    /// says encountering end-of-file does — whether an operator such as
    /// `read` or the interpreter executing the file met it.
    ///
    /// Only an input file is closed; the standard files never are. Closing is
    /// what releases what the file holds: a string source's bytes, a filter's
    /// buffers, a real file's descriptor.
    pub fn close_at_eof(&mut self, entity: EntityId) {
        let entry = &self.files[entity.raw_index()];
        // A reusable stream stays open at its end, to be repositioned.
        if entry.mode.starts_with('r') && !entry.reusable {
            let _ = self.close(entity);
        }
    }

    /// Make `filter` the owner of its source, so closing it closes the
    /// source too (see [`FilterState::owns_source`]).
    pub fn set_owns_source(&mut self, filter: EntityId) {
        if let FileHandle::Filter(state) = &mut self.files[filter.raw_index()].handle {
            state.owns_source = true;
        }
    }

    /// Say that `entity` is about to be read for `bytes` bytes, so that a
    /// `DCTDecode` filter need not decode a JPEG far beyond them. It changes
    /// nothing in what the file gives, however much is read.
    pub fn expect_read(&mut self, entity: EntityId, bytes: usize) {
        if let FileHandle::Filter(state) = &mut self.files[entity.raw_index()].handle {
            state.expected = bytes;
        }
    }

    /// Read one byte from a file. Returns None on EOF.
    pub fn read_byte(&mut self, entity: EntityId) -> io::Result<Option<u8>> {
        let entry = &mut self.files[entity.raw_index()];
        if matches!(entry.handle, FileHandle::Real(_) | FileHandle::Stdin)
            && let Some(b) = entry.pushback.pop()
        {
            return Ok(Some(b));
        }
        match &mut entry.handle {
            FileHandle::Real(f) => {
                let mut buf = [0u8; 1];
                let n = f.read(&mut buf)?;
                if n == 0 { Ok(None) } else { Ok(Some(buf[0])) }
            }
            FileHandle::Stdin => {
                if !stet_fonts::host::host_access_allowed() || std::io::stdin().is_terminal() {
                    Ok(None) // EOF when stdin is a terminal
                } else {
                    let mut buf = [0u8; 1];
                    let n = io::stdin().read(&mut buf)?;
                    if n == 0 { Ok(None) } else { Ok(Some(buf[0])) }
                }
            }
            FileHandle::StringSource { data, pos } => {
                if *pos < data.len() {
                    let b = data[*pos];
                    *pos += 1;
                    Ok(Some(b))
                } else {
                    Ok(None)
                }
            }
            FileHandle::Filter(_) => {
                // Take the filter state out to avoid aliasing issues
                self.read_byte_filter(entity)
            }
            FileHandle::Closed => Ok(None), // Closed files return EOF
            _ => Err(io::Error::other("not readable")),
        }
    }

    /// Read a byte from a filter file (handles temporary swap to avoid &mut aliasing).
    fn read_byte_filter(&mut self, entity: EntityId) -> io::Result<Option<u8>> {
        let entry = &mut self.files[entity.raw_index()];
        let mut state = match std::mem::replace(&mut entry.handle, FileHandle::Closed) {
            FileHandle::Filter(s) => s,
            other => {
                entry.handle = other;
                return Err(io::Error::other("not a filter"));
            }
        };

        // 1. Return from putback buffer if non-empty
        if let Some(b) = state.putback.pop() {
            state.bytes_read += 1;
            self.files[entity.raw_index()].handle = FileHandle::Filter(state);
            return Ok(Some(b));
        }

        // 2. Return from output_buf if data available
        if let Some(b) = state.next_decoded() {
            self.files[entity.raw_index()].handle = FileHandle::Filter(state);
            return Ok(Some(b));
        }

        // 3. If already at EOF, done
        if state.eof {
            self.files[entity.raw_index()].handle = FileHandle::Filter(state);
            return Ok(None);
        }

        // 4. Refill from source
        self.refill_filter(&mut state)?;
        let b = state.next_decoded();
        self.files[entity.raw_index()].handle = FileHandle::Filter(state);
        Ok(b)
    }

    /// Read into a buffer. Returns number of bytes actually read.
    pub fn read_into(&mut self, entity: EntityId, buf: &mut [u8]) -> io::Result<usize> {
        let entry = &mut self.files[entity.raw_index()];
        if matches!(entry.handle, FileHandle::Real(_) | FileHandle::Stdin)
            && !entry.pushback.is_empty()
        {
            // What was put back comes first, last put back first; the rest
            // is read on the next call.
            let mut n = 0;
            while n < buf.len()
                && let Some(b) = entry.pushback.pop()
            {
                buf[n] = b;
                n += 1;
            }
            return Ok(n);
        }
        match &mut entry.handle {
            FileHandle::Real(f) => f.read(buf),
            FileHandle::Stdin => {
                // Return EOF immediately when stdin is a terminal (not a pipe)
                // to avoid blocking the interpreter during file execution.
                if !stet_fonts::host::host_access_allowed() || std::io::stdin().is_terminal() {
                    Ok(0)
                } else {
                    io::stdin().read(buf)
                }
            }
            FileHandle::StringSource { data, pos } => {
                let remaining = data.len() - *pos;
                let n = buf.len().min(remaining);
                buf[..n].copy_from_slice(&data[*pos..*pos + n]);
                *pos += n;
                Ok(n)
            }
            FileHandle::Filter(_) => {
                // Read byte-by-byte through the filter
                let mut count = 0;
                for slot in buf.iter_mut() {
                    match self.read_byte(entity)? {
                        Some(b) => {
                            *slot = b;
                            count += 1;
                        }
                        None => break,
                    }
                }
                Ok(count)
            }
            // As `read_byte`: reading a closed file meets end of file, so
            // `readstring` on a file already read to its end answers
            // `() false` rather than `ioerror`, as Ghostscript does.
            FileHandle::Closed => Ok(0),
            _ => Err(io::Error::other("not readable")),
        }
    }

    /// Write one byte to a file.
    pub fn write_byte(&mut self, entity: EntityId, byte: u8) -> io::Result<()> {
        self.write_from(entity, &[byte])
    }

    /// Write bytes from a buffer.
    pub fn write_from(&mut self, entity: EntityId, buf: &[u8]) -> io::Result<()> {
        // Check if this is an encode filter (needs swap-out pattern)
        let is_encode = matches!(
            &self.files[entity.raw_index()].handle,
            FileHandle::Filter(state) if state.kind.is_encode()
        );
        if is_encode {
            return self.encode_write(entity, buf);
        }
        let entry = &mut self.files[entity.raw_index()];
        match &mut entry.handle {
            FileHandle::Real(f) => f.get_mut().write_all(buf),
            FileHandle::Stdout | FileHandle::Stderr if !stet_fonts::host::host_access_allowed() => {
                Ok(())
            }
            FileHandle::Stdout => io::stdout().write_all(buf),
            FileHandle::Stderr => io::stderr().write_all(buf),
            FileHandle::Closed => Err(io::Error::other("file closed")),
            _ => Err(io::Error::other("not writable")),
        }
    }

    /// Write data through an encode filter using swap-out pattern.
    fn encode_write(&mut self, entity: EntityId, data: &[u8]) -> io::Result<()> {
        // Swap out filter state to avoid borrow conflicts
        let entry = &mut self.files[entity.raw_index()];
        let mut state = match std::mem::replace(&mut entry.handle, FileHandle::Closed) {
            FileHandle::Filter(s) => s,
            other => {
                entry.handle = other;
                return Err(io::Error::other("not an encode filter"));
            }
        };

        let target = state.source;
        let result = match &mut state.kind {
            FilterKind::ASCIIHexEncode => {
                // Each byte → 2 uppercase hex chars
                let mut hex = Vec::with_capacity(data.len() * 2);
                for &b in data {
                    hex.push(b"0123456789ABCDEF"[(b >> 4) as usize]);
                    hex.push(b"0123456789ABCDEF"[(b & 0xF) as usize]);
                }
                self.write_from(target, &hex)
            }
            FilterKind::ASCII85Encode { buf, col } => {
                let mut encoded = Vec::new();
                for &byte in data {
                    buf.push(byte);
                    if buf.len() == 4 {
                        let val = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
                        if val == 0 {
                            encoded.push(b'z');
                            *col += 1;
                        } else {
                            let mut chars = [0u8; 5];
                            let mut v = val;
                            for c in chars.iter_mut().rev() {
                                *c = (v % 85) as u8 + b'!';
                                v /= 85;
                            }
                            encoded.extend_from_slice(&chars);
                            *col += 5;
                        }
                        buf.clear();
                        if *col >= 75 {
                            encoded.push(b'\n');
                            *col = 0;
                        }
                    }
                }
                if encoded.is_empty() {
                    Ok(())
                } else {
                    self.write_from(target, &encoded)
                }
            }
            FilterKind::RunLengthEncode {
                pending,
                run_byte,
                run_count,
            } => {
                // Streaming RLE: emit runs incrementally as input arrives
                for &b in data {
                    if let Some(rb) = *run_byte {
                        if b == rb {
                            *run_count += 1;
                            if *run_count >= 128 {
                                // Max repeat run — flush
                                let lit = rle_emit_literals(pending);
                                if !lit.is_empty() {
                                    self.write_from(target, &lit)?;
                                    pending.clear();
                                }
                                let rep = rle_emit_repeat(rb, 128);
                                self.write_from(target, &rep)?;
                                *run_byte = None;
                                *run_count = 0;
                            }
                        } else {
                            // Different byte — decide what to do with accumulated run
                            if *run_count >= 3 {
                                // Emit pending literals, then the repeat run
                                let lit = rle_emit_literals(pending);
                                if !lit.is_empty() {
                                    self.write_from(target, &lit)?;
                                    pending.clear();
                                }
                                let rep = rle_emit_repeat(rb, *run_count);
                                self.write_from(target, &rep)?;
                            } else {
                                // Short run (1-2) — absorb into pending literals
                                for _ in 0..*run_count {
                                    pending.push(rb);
                                }
                                if pending.len() >= 128 {
                                    let lit = rle_emit_literals(pending);
                                    self.write_from(target, &lit)?;
                                    pending.clear();
                                }
                            }
                            *run_byte = Some(b);
                            *run_count = 1;
                        }
                    } else {
                        // No current run byte — start tracking
                        *run_byte = Some(b);
                        *run_count = 1;
                    }
                }
                Ok(())
            }
            FilterKind::FlateEncode {
                compressor,
                predictor,
                row_width,
                bpp,
                encode_buf,
                prev_row,
                ..
            } => {
                if *predictor <= 1 {
                    // No predictor — compress directly
                    flate_compress_data(compressor, data, |chunk| self.write_from(target, chunk))
                } else {
                    // Buffer input, process complete rows with predictor
                    encode_buf.extend_from_slice(data);
                    let rw = *row_width;
                    let pred = *predictor;
                    let bp = *bpp;
                    while encode_buf.len() >= rw {
                        let row: Vec<u8> = encode_buf.drain(..rw).collect();
                        let encoded = if pred >= 10 {
                            encode_png_row(&row, bp)
                        } else {
                            encode_tiff_row(&row, bp)
                        };
                        prev_row.copy_from_slice(&row);
                        flate_compress_data(compressor, &encoded, |chunk| {
                            self.write_from(target, chunk)
                        })?;
                    }
                    Ok(())
                }
            }
            FilterKind::LZWEncode { encoder } => {
                let mut out = vec![0u8; data.len() * 2 + 64];
                let result = encoder.encode_bytes(data, &mut out);
                if result.consumed_out > 0 {
                    self.write_from(target, &out[..result.consumed_out])?;
                }
                Ok(())
            }
            FilterKind::NullEncode => self.write_from(target, data),
            FilterKind::DCTEncode { buf, .. } => {
                // Buffering is inherent to JPEG — DCT transform, Huffman table
                // optimization, and quantization all require the full image.
                // Not convertible to streaming.
                buf.extend_from_slice(data);
                Ok(())
            }
            _ => Err(io::Error::other("not an encode filter")),
        };

        // Put state back
        self.files[entity.raw_index()].handle = FileHandle::Filter(state);
        result
    }

    /// Finalize and close an encode filter, flushing remaining data and EOD markers.
    fn close_encode_filter(&mut self, entity: EntityId) -> io::Result<()> {
        // Swap out filter state
        let entry = &mut self.files[entity.raw_index()];
        let mut state = match std::mem::replace(&mut entry.handle, FileHandle::Closed) {
            FileHandle::Filter(s) => s,
            other => {
                entry.handle = other;
                return Ok(());
            }
        };

        let target = state.source;
        match &mut state.kind {
            FilterKind::ASCIIHexEncode => {
                self.write_from(target, b">")?;
            }
            FilterKind::ASCII85Encode { buf, .. } => {
                // Flush remaining 1-3 bytes
                if !buf.is_empty() {
                    let n = buf.len();
                    // Pad to 4 bytes with zeros
                    while buf.len() < 4 {
                        buf.push(0);
                    }
                    let val = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
                    let mut chars = [0u8; 5];
                    let mut v = val;
                    for c in chars.iter_mut().rev() {
                        *c = (v % 85) as u8 + b'!';
                        v /= 85;
                    }
                    // Output n+1 chars (for n input bytes)
                    self.write_from(target, &chars[..n + 1])?;
                }
                self.write_from(target, b"~>")?;
            }
            FilterKind::RunLengthEncode {
                pending,
                run_byte,
                run_count,
            } => {
                // Flush remaining state
                if let Some(rb) = *run_byte {
                    if *run_count >= 3 {
                        let lit = rle_emit_literals(pending);
                        if !lit.is_empty() {
                            self.write_from(target, &lit)?;
                        }
                        let rep = rle_emit_repeat(rb, *run_count);
                        self.write_from(target, &rep)?;
                    } else {
                        for _ in 0..*run_count {
                            pending.push(rb);
                        }
                        let lit = rle_emit_literals(pending);
                        if !lit.is_empty() {
                            self.write_from(target, &lit)?;
                        }
                    }
                } else if !pending.is_empty() {
                    let lit = rle_emit_literals(pending);
                    self.write_from(target, &lit)?;
                }
                // EOD byte
                self.write_from(target, &[128])?;
            }
            FilterKind::FlateEncode {
                compressor,
                predictor,
                row_width,
                bpp,
                encode_buf,
                ..
            } => {
                // Flush any remaining partial row with predictor
                if *predictor > 1 && !encode_buf.is_empty() {
                    let rw = *row_width;
                    let pred = *predictor;
                    let bp = *bpp;
                    // Pad partial row to row_width with zeros
                    encode_buf.resize(rw, 0);
                    let row: Vec<u8> = std::mem::take(encode_buf);
                    let encoded = if pred >= 10 {
                        encode_png_row(&row, bp)
                    } else {
                        encode_tiff_row(&row, bp)
                    };
                    flate_compress_data(compressor, &encoded, |chunk| {
                        self.write_from(target, chunk)
                    })?;
                }
                // Flush with Finish
                let mut out = vec![0u8; 256];
                loop {
                    let before_out = compressor.total_out() as usize;
                    let status = compressor
                        .compress(&[], &mut out, flate2::FlushCompress::Finish)
                        .map_err(|e| io::Error::other(e.to_string()))?;
                    let produced = compressor.total_out() as usize - before_out;
                    if produced > 0 {
                        self.write_from(target, &out[..produced])?;
                    }
                    if matches!(status, flate2::Status::StreamEnd) {
                        break;
                    }
                }
            }
            FilterKind::LZWEncode { encoder } => {
                // Mark stream as ended, then flush remaining encoded data
                encoder.finish();
                let mut out = vec![0u8; 256];
                loop {
                    let result = encoder.encode_bytes(&[], &mut out);
                    if result.consumed_out > 0 {
                        self.write_from(target, &out[..result.consumed_out])?;
                    }
                    if result.consumed_out == 0 {
                        break;
                    }
                }
            }
            FilterKind::NullEncode => {}
            FilterKind::DCTEncode {
                buf,
                columns,
                rows,
                colors,
                quality,
                color_transform,
            } => {
                let w = *columns as u16;
                let h = *rows as u16;
                let nc = *colors as u8;
                let q = *quality;
                let _ct = *color_transform;

                // Determine color type for jpeg-encoder
                let color_type = match nc {
                    1 => jpeg_encoder::ColorType::Luma,
                    3 => jpeg_encoder::ColorType::Rgb,
                    4 => jpeg_encoder::ColorType::Cmyk,
                    _ => jpeg_encoder::ColorType::Rgb,
                };

                let expected_len = w as usize * h as usize * nc as usize;
                // Pad or truncate to expected size
                buf.resize(expected_len, 0);
                // `jpeg-encoder` stores CMYK inverted, as Adobe's encoders do,
                // but a JPEG's samples are what `DCTDecode` returns as stored
                // (`stet_graphics::jpeg::decode`), so the samples written must
                // be the ones stored, as Ghostscript writes them. Inverting
                // here cancels the encoder's inversion.
                if color_type == jpeg_encoder::ColorType::Cmyk {
                    for b in buf.iter_mut() {
                        *b = 255 - *b;
                    }
                }

                let mut jpeg_data = Vec::new();
                let encoder = jpeg_encoder::Encoder::new(&mut jpeg_data, q);
                encoder
                    .encode(buf, w, h, color_type)
                    .map_err(|e| io::Error::other(format!("JPEG encode error: {e}")))?;
                self.write_from(target, &jpeg_data)?;
            }
            _ => {}
        }

        // Close the target file (per PLRM, closing a filter closes its target)
        self.close(target)?;

        // entry.handle is already Closed from swap-out
        Ok(())
    }

    /// Read a line (up to newline or EOF). Returns (bytes_read, hit_newline).
    pub fn readline(&mut self, entity: EntityId, buf: &mut [u8]) -> io::Result<(usize, bool)> {
        let mut count = 0;
        let mut hit_newline = false;
        loop {
            if count >= buf.len() {
                break;
            }
            match self.read_byte(entity)? {
                None => break,
                Some(b'\n') => {
                    hit_newline = true;
                    break;
                }
                Some(b'\r') => {
                    hit_newline = true;
                    // Consume optional \n after \r (CR+LF is one line ending)
                    match self.read_byte(entity)? {
                        Some(b'\n') => {} // \r\n consumed as single line ending
                        Some(other) => self.putback_bytes(entity, &[other]),
                        None => {}
                    }
                    break;
                }
                Some(b) => {
                    buf[count] = b;
                    count += 1;
                }
            }
        }
        Ok((count, hit_newline))
    }

    /// Get file position.
    pub fn position(&mut self, entity: EntityId) -> io::Result<u64> {
        let entry = &mut self.files[entity.raw_index()];
        match &mut entry.handle {
            FileHandle::Real(f) => Ok(f
                .stream_position()?
                .saturating_sub(entry.pushback.len() as u64)),
            FileHandle::StringSource { pos, .. } => Ok(*pos as u64),
            FileHandle::Filter(state) => Ok(state.bytes_read),
            _ => Err(io::Error::other("not seekable")),
        }
    }

    /// Set file position.
    pub fn set_position(&mut self, entity: EntityId, pos: u64) -> io::Result<()> {
        let entry = &mut self.files[entity.raw_index()];
        match &mut entry.handle {
            FileHandle::Real(f) => {
                f.seek(io::SeekFrom::Start(pos))?;
                entry.pushback.clear();
                Ok(())
            }
            FileHandle::StringSource { data, pos: p } => {
                *p = (pos as usize).min(data.len());
                Ok(())
            }
            _ => Err(io::Error::other("not seekable")),
        }
    }

    /// Flush a file.
    pub fn flush(&mut self, entity: EntityId) -> io::Result<()> {
        let entry = &self.files[entity.raw_index()];
        match &entry.handle {
            FileHandle::Real(_) => {
                let entry = &mut self.files[entity.raw_index()];
                if entry.mode.starts_with('r') {
                    // Read file: consume remaining data and close (PLRM)
                    entry.handle = FileHandle::Closed;
                    entry.pushback.clear();
                } else if let FileHandle::Real(f) = &mut entry.handle {
                    f.get_mut().flush()?;
                }
            }
            FileHandle::Stdout => io::stdout().flush()?,
            FileHandle::Stderr => io::stderr().flush()?,
            FileHandle::Filter(_) => {
                // For read filters, flushfile consumes all remaining data
                // until EOF. This is critical for SubFileDecode — it advances
                // the underlying source past the filtered content.
                let mut buf = [0u8; 4096];
                loop {
                    match self.read_into(entity, &mut buf) {
                        Ok(0) => break,
                        Ok(_) => continue,
                        Err(_) => break,
                    }
                }
            }
            FileHandle::StringSource { .. } => {
                // For string sources, advance to EOF
                let entry = &mut self.files[entity.raw_index()];
                if let FileHandle::StringSource { data, pos } = &mut entry.handle {
                    *pos = data.len();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Check if a file entity is valid (not closed).
    pub fn is_open(&self, entity: EntityId) -> bool {
        if (entity.raw_index()) >= self.files.len() {
            return false;
        }
        !matches!(self.files[entity.raw_index()].handle, FileHandle::Closed)
    }

    /// Check if a file entity is readable (open, not stdout/stderr).
    pub fn is_readable(&self, entity: EntityId) -> bool {
        if (entity.raw_index()) >= self.files.len() {
            return false;
        }
        !matches!(
            self.files[entity.raw_index()].handle,
            FileHandle::Closed | FileHandle::Stdout | FileHandle::Stderr
        )
    }

    /// Read exactly N bytes from a file. Returns error on premature EOF.
    pub fn read_n_bytes(&mut self, entity: EntityId, n: usize) -> io::Result<Vec<u8>> {
        let mut result = Vec::with_capacity(n);
        for _ in 0..n {
            match self.read_byte(entity)? {
                Some(b) => result.push(b),
                None => return Err(io::Error::other("unexpected EOF")),
            }
        }
        Ok(result)
    }

    /// Put bytes back into a file so they'll be returned on the next read.
    /// For filters, uses the filter's putback buffer. For StringSource,
    /// decrements position.
    pub fn putback_bytes(&mut self, entity: EntityId, bytes: &[u8]) {
        let entry = &mut self.files[entity.raw_index()];
        match &mut entry.handle {
            FileHandle::Filter(state) => {
                // Push in reverse so they come out in the right order (LIFO)
                for &b in bytes.iter().rev() {
                    state.putback.push(b);
                }
            }
            FileHandle::StringSource { pos, .. } => {
                *pos = pos.saturating_sub(bytes.len());
            }
            // Kept rather than sought back over: seeking fails on a pipe or a
            // FIFO, and `%stdin` cannot seek at all, so the bytes were lost
            // there. Reading takes them before the file's own.
            FileHandle::Real(_) | FileHandle::Stdin => {
                entry.pushback.extend(bytes.iter().rev());
            }
            // Nothing is read from these, so nothing comes back to them.
            FileHandle::Stdout
            | FileHandle::Stderr
            | FileHandle::Closed
            | FileHandle::PendingProc { .. } => {}
        }
    }

    /// Check if a file entity is seekable: a disk file, or one held in
    /// memory, which is what a `ReusableStreamDecode` filter is. PLRM 3
    /// introduces that filter precisely to make in-line data positionable.
    pub fn is_seekable(&self, entity: EntityId) -> bool {
        matches!(
            self.files[entity.raw_index()].handle,
            FileHandle::Real(_) | FileHandle::StringSource { .. }
        )
    }

    /// Get bytes available for reading. Returns -1 for stdin/filters/unknown,
    /// closed files, write-only files, and files at EOF.
    /// For disk files opened for reading, returns remaining bytes.
    pub fn bytes_available(&mut self, entity: EntityId) -> i32 {
        let entry = &mut self.files[entity.raw_index()];
        // Write-only files return -1
        if entry.mode.starts_with('w') || entry.mode.starts_with('a') {
            return -1;
        }
        match &mut entry.handle {
            FileHandle::Real(f) => {
                if let Ok(cur) = f.stream_position() {
                    if let Ok(end) = f.seek(io::SeekFrom::End(0)) {
                        let _ = f.seek(io::SeekFrom::Start(cur));
                        let remaining = end.saturating_sub(cur) + entry.pushback.len() as u64;
                        if remaining == 0 {
                            -1 // at EOF
                        } else {
                            remaining.min(i32::MAX as u64) as i32
                        }
                    } else {
                        -1
                    }
                } else {
                    -1
                }
            }
            FileHandle::StringSource { data, pos } => {
                let remaining = data.len() - *pos;
                // A reusable stream's is its length less its position, 0 at
                // its end (PLRM 3.13), where other files say -1.
                if remaining == 0 && !entry.reusable {
                    -1
                } else {
                    remaining.min(i32::MAX as usize) as i32
                }
            }
            FileHandle::Closed => -1,
            _ => -1,
        }
    }

    /// Get the name of a file.
    pub fn name(&self, entity: EntityId) -> &str {
        &self.files[entity.raw_index()].name
    }

    /// Set the name of a file (e.g. to record the resolved path for `run`).
    pub fn set_name(&mut self, entity: EntityId, name: String) {
        self.files[entity.raw_index()].name = name;
    }

    /// Get the mode of a file.
    pub fn mode(&self, entity: EntityId) -> &str {
        &self.files[entity.raw_index()].mode
    }

    /// Number of files allocated.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Every open filter with the source it reads from or writes to, as
    /// `(filter, source)`, for the VM audit.
    pub fn open_filter_sources(&self) -> Vec<(EntityId, EntityId)> {
        self.files
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| match &entry.handle {
                FileHandle::Filter(state) => Some((self.id_of(i), state.source)),
                _ => None,
            })
            .collect()
    }

    /// The id of the file at `index`, tagged with its VM.
    pub fn id_of(&self, index: usize) -> EntityId {
        let index = index as u32;
        if self.files[index as usize].global {
            EntityId::global(index)
        } else {
            EntityId::local(index)
        }
    }

    /// Record the VM a new file object is in, and the save current when it
    /// was made, and return its id tagged with that VM. A source the filter
    /// owns goes with it. See
    /// [`Context::adopt_file`](crate::context::Context::adopt_file).
    pub fn adopt(&mut self, entity: EntityId, global: bool, save_id: u32) -> EntityId {
        // `(%stdout) (w) file` and its kin hand back the standard files,
        // which are global for good.
        if entity.raw_index() <= FILE_STDERR.raw_index() {
            return self.id_of(entity.raw_index());
        }
        let entry = &mut self.files[entity.raw_index()];
        entry.global = global;
        entry.created_after_save = save_id;
        if let FileHandle::Filter(state) = &entry.handle
            && state.owns_source
        {
            let source = state.source;
            self.adopt(source, global, save_id);
        }
        self.id_of(entity.raw_index())
    }

    /// The save that was current when `entity` was made; see
    /// [`FileEntry::created_after_save`].
    pub fn created_after_save(&self, entity: EntityId) -> u32 {
        self.files[entity.raw_index()].created_after_save
    }

    /// Close and reclaim the local files made since a `save` whose mark —
    /// the table's length then — is `mark` (PLRM 3e `file`: "A file is also
    /// closed by `restore` if the file object was created more recently than
    /// the `save` snapshot being restored").
    ///
    /// Closing flushes, as `closefile` does: an encode filter writes out what
    /// it holds. The newest close first, so a filter closes before the file
    /// it writes to or reads from. A global file made since the save survives
    /// — `restore` does not touch global VM. No global filter reads from a
    /// local file: a filter over a local source is local
    /// (`Context::adopt_file_in`).
    ///
    /// The table then shrinks back to `mark`, or to just above the highest
    /// surviving global file, below which the reclaimed local files stay as
    /// empty, closed slots. File ids above the new length become reusable,
    /// so nothing may still name one; `check_invalidrestore` and PLRM 3.7.2
    /// are what ensure that, as for the other stores.
    pub fn reclaim(&mut self, mark: usize) {
        let len = self.files.len();
        if mark >= len {
            return;
        }
        for i in (mark..len).rev() {
            if !self.files[i].global {
                let _ = self.close(EntityId::local(i as u32));
            }
        }
        let keep = (mark..len)
            .rev()
            .find(|&i| self.files[i].global)
            .map_or(mark, |i| i + 1);
        self.files.truncate(keep);
        for entry in &mut self.files[mark..] {
            if !entry.global {
                entry.name = String::new();
                entry.mode = String::new();
            }
        }
    }

    /// Whether no files are allocated.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Push a byte back onto a filter's putback buffer.
    pub fn putback_byte(&mut self, entity: EntityId, byte: u8) {
        let entry = &mut self.files[entity.raw_index()];
        if let FileHandle::Filter(ref mut state) = entry.handle {
            state.putback.push(byte);
        }
    }

    /// One JPEG from `source`, through its end-of-image marker (`FF D9`),
    /// leaving whatever follows unread: a `DCTDecode` filter's data ends
    /// there, as Ghostscript's does. Marker segments are skipped by their
    /// length, so an `FF D9` inside one (in an embedded thumbnail, say) does
    /// not end it, and in the entropy-coded data a stuffed `FF 00` and the
    /// restart markers are data. Without an end-of-image marker, everything
    /// up to the end of the source.
    ///
    /// Reading the whole source instead made a JPEG read straight from
    /// `currentfile` swallow the rest of the program, and its page with it.
    pub fn read_jpeg(&mut self, source: EntityId) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        while let Some(b) = self.read_byte(source)? {
            data.push(b);
            if b != 0xFF {
                continue;
            }
            // A marker, after any fill bytes.
            let mut marker = 0xFF;
            while marker == 0xFF {
                let Some(c) = self.read_byte(source)? else {
                    return Ok(data);
                };
                data.push(c);
                marker = c;
            }
            match marker {
                0xD9 => return Ok(data),
                // A stuffed FF in entropy-coded data, a restart marker, the
                // start of the image, or TEM: nothing follows them.
                0x00 | 0xD0..=0xD8 | 0x01 => {}
                // A segment, its length counting its own two bytes.
                _ => {
                    let mut len = 0usize;
                    for _ in 0..2 {
                        let Some(c) = self.read_byte(source)? else {
                            return Ok(data);
                        };
                        data.push(c);
                        len = (len << 8) | c as usize;
                    }
                    for _ in 0..len.saturating_sub(2) {
                        let Some(c) = self.read_byte(source)? else {
                            return Ok(data);
                        };
                        data.push(c);
                    }
                }
            }
        }
        Ok(data)
    }

    /// The JPEG data under a `DCTDecode` filter nothing has read from yet,
    /// read whole from the filter's source, with the filter's
    /// `ColorTransform`. For a consumer that keeps a JPEG image as it is
    /// instead of its samples: the filter is left at its end, as reading every
    /// sample would leave it. `None`, with nothing read, when `entity` is not
    /// such a filter.
    pub fn take_dct_data(
        &mut self,
        entity: EntityId,
    ) -> Option<io::Result<(Vec<u8>, Option<bool>)>> {
        let (source, color_transform) = match self.files.get(entity.raw_index()).map(|e| &e.handle)
        {
            Some(FileHandle::Filter(state))
                if state.bytes_read == 0
                    && state.output_buf.is_empty()
                    && state.putback.is_empty() =>
            {
                match state.kind {
                    FilterKind::DCTDecode {
                        decoded: false,
                        color_transform,
                    } => (state.source, color_transform),
                    _ => return None,
                }
            }
            _ => return None,
        };
        let data = match self.read_jpeg(source) {
            Ok(d) => d,
            Err(e) => return Some(Err(e)),
        };
        if let Some(FileHandle::Filter(state)) = self
            .files
            .get_mut(entity.raw_index())
            .map(|e| &mut e.handle)
        {
            state.kind = FilterKind::Finished;
            state.eof = true;
        }
        Some(Ok((data, color_transform)))
    }

    /// Read all remaining bytes from a source.
    pub fn read_all(&mut self, entity: EntityId) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        while let Some(b) = self.read_byte(entity)? {
            data.push(b);
        }
        Ok(data)
    }

    // ---- Filter refill logic ----

    /// Refill the filter's output buffer by reading from the source and decoding.
    fn refill_filter(&mut self, state: &mut FilterState) -> io::Result<()> {
        state.output_buf.clear();
        state.output_pos = 0;

        match &mut state.kind {
            FilterKind::ASCIIHexDecode => {
                self.refill_ascii_hex(state.source, &mut state.output_buf, &mut state.eof)?;
            }
            FilterKind::ASCII85Decode { .. } => {
                // Need to pass group around without aliasing
                let source = state.source;
                self.refill_ascii85(
                    source,
                    &mut state.kind,
                    &mut state.output_buf,
                    &mut state.eof,
                )?;
            }
            FilterKind::RunLengthDecode { .. } => {
                let source = state.source;
                self.refill_rle(
                    source,
                    &mut state.kind,
                    &mut state.output_buf,
                    &mut state.eof,
                )?;
            }
            FilterKind::FlateDecode { .. } => {
                let source = state.source;
                self.refill_flate(
                    source,
                    &mut state.kind,
                    &mut state.output_buf,
                    &mut state.eof,
                )?;
            }
            FilterKind::LZWDecode { .. } => {
                let source = state.source;
                self.refill_lzw(
                    source,
                    &mut state.kind,
                    &mut state.output_buf,
                    &mut state.eof,
                )?;
            }
            FilterKind::DCTDecode { decoded, .. } => {
                if !*decoded {
                    // Lazy decode: read the JPEG from the source, then decode
                    let (jpeg_data, read) = match state.partly_decoded.take() {
                        Some(partly) => partly,
                        None => {
                            let mut jpeg_data = self.read_jpeg(state.source)?;
                            // A JPEG stream inside PostScript or PDF routinely
                            // arrives without its end-of-image marker — the
                            // writer stops at the stream's length and leaves
                            // the two bytes off. Supplying one lets the
                            // decoder finish instead of running off the end of
                            // the entropy data, which is what every production
                            // decoder does and what a bare `decode()` will not.
                            if !jpeg_data.ends_with(&[0xFF, 0xD9]) {
                                jpeg_data.extend_from_slice(&[0xFF, 0xD9]);
                            }
                            (jpeg_data, 0)
                        }
                    };
                    if read == 0
                        && let Some(start) =
                            stet_graphics::jpeg::decode_start(&jpeg_data, state.expected)
                    {
                        state.partly_decoded = Some((jpeg_data, start.len()));
                        state.output_buf = start;
                        return Ok(());
                    }
                    // The PDF reader's decoder, so a JPEG gives the samples
                    // it gives there: a CMYK one as stored, not inverted.
                    state.output_buf = stet_graphics::jpeg::decode(&jpeg_data)
                        .map_err(|e| io::Error::other(format!("JPEG decode error: {e}")))?;
                    state.output_pos = read;
                }
                state.eof = true;
            }
            FilterKind::JBIG2Decode { decoded, .. } => {
                if !*decoded {
                    let source = state.source;
                    let raw = self.read_all(source)?;
                    // Snapshot globals before mutating state.kind.
                    let globals = match &state.kind {
                        FilterKind::JBIG2Decode { globals, .. } => globals.clone(),
                        _ => None,
                    };
                    // PDF DeviceGray bytes: 1 bit per pixel, MSB-first,
                    // 0=black, 1=white, each row padded to a byte boundary
                    // so the consumer can treat it as a standard 1-bpc
                    // raster.
                    let packed = decode_jbig2_packed(&raw, globals.as_deref())
                        .map_err(|e| io::Error::other(format!("JBIG2 decode error: {e}")))?;
                    state.output_buf = packed;
                }
                state.eof = true;
            }
            FilterKind::JPXDecode { decoded } => {
                if !*decoded {
                    let source = state.source;
                    let raw = self.read_all(source)?;
                    let image = hayro_jpeg2000::Image::new(
                        &raw,
                        &hayro_jpeg2000::DecodeSettings::default(),
                    )
                    .map_err(|e| io::Error::other(format!("JPXDecode error: {e}")))?;
                    let mut jpx = hayro_jpeg2000::DecoderContext::default();
                    let pixels = image
                        .decode(&mut jpx)
                        .map_err(|e| io::Error::other(format!("JPXDecode error: {e}")))?
                        .data_u8();
                    state.output_buf = pixels;
                }
                state.eof = true;
            }
            FilterKind::CCITTFaxDecode {
                decoded,
                k,
                columns,
                rows,
                encoded_byte_align,
                end_of_block,
                black_is1,
                ..
            } => {
                if !*decoded {
                    let params = stet_graphics::ccitt::CcittParams {
                        k: *k,
                        columns: *columns,
                        rows: *rows,
                        end_of_block: *end_of_block,
                        encoded_byte_align: *encoded_byte_align,
                        black_is1: *black_is1,
                    };
                    state.output_buf = self.read_ccitt(state.source, &params)?;
                }
                state.eof = true;
            }
            FilterKind::SubFileDecode { .. } => {
                let source = state.source;
                self.refill_subfile(
                    source,
                    &mut state.kind,
                    &mut state.output_buf,
                    &mut state.eof,
                )?;
            }
            FilterKind::EexecDecode { .. } => {
                let source = state.source;
                self.refill_eexec(
                    source,
                    &mut state.kind,
                    &mut state.output_buf,
                    &mut state.eof,
                )?;
            }
            // Encode filters are write-only, never refilled via read path
            _ => {
                state.eof = true;
            }
        }
        if state.eof {
            state.kind = FilterKind::Finished;
            if state.output_pos >= state.output_buf.len() {
                state.output_buf = Vec::new();
            }
        }
        Ok(())
    }

    /// Refill ASCIIHexDecode: read hex pairs, skip whitespace, stop at `>`.
    fn refill_ascii_hex(
        &mut self,
        source: EntityId,
        out: &mut Vec<u8>,
        eof: &mut bool,
    ) -> io::Result<()> {
        let mut nibble: Option<u8> = None;
        let target = 4096;

        while out.len() < target {
            match self.read_byte(source)? {
                None => {
                    // Pad odd nibble
                    if let Some(high) = nibble.take() {
                        out.push(high << 4);
                    }
                    *eof = true;
                    return Ok(());
                }
                Some(b'>') => {
                    // EOD marker
                    if let Some(high) = nibble.take() {
                        out.push(high << 4);
                    }
                    *eof = true;
                    return Ok(());
                }
                Some(b) => {
                    let nib = match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None, // whitespace skipped
                    };
                    if let Some(n) = nib {
                        match nibble.take() {
                            None => nibble = Some(n),
                            Some(high) => out.push((high << 4) | n),
                        }
                    }
                }
            }
        }
        // A full buffer ends on a whole byte, so no nibble is pending. Take a
        // `>` that follows it, for the reason `refill_ascii85` takes its `~>`:
        // a reader that wants exactly these bytes never asks again, and the
        // `>` left in the source is a syntax error to the interpreter.
        loop {
            match self.read_byte(source)? {
                Some(b) if b.is_ascii_whitespace() => {}
                Some(b'>') | None => {
                    *eof = true;
                    break;
                }
                Some(b) => {
                    self.putback_bytes(source, &[b]);
                    break;
                }
            }
        }
        Ok(())
    }

    /// Refill ASCII85Decode: read 5-char groups, handle `z` and partial final group.
    fn refill_ascii85(
        &mut self,
        source: EntityId,
        kind: &mut FilterKind,
        out: &mut Vec<u8>,
        eof: &mut bool,
    ) -> io::Result<()> {
        let group = match kind {
            FilterKind::ASCII85Decode { group } => group,
            _ => return Err(io::Error::other("not ASCII85")),
        };
        let target = 4096;

        while out.len() < target {
            match self.read_byte(source)? {
                None => {
                    // Flush partial group at EOF
                    if group.len() >= 2 {
                        ascii85_decode_partial(group, out);
                    }
                    group.clear();
                    *eof = true;
                    return Ok(());
                }
                Some(b'~') => {
                    // Start of EOD `~>` — consume the `>`
                    let _ = self.read_byte(source)?; // consume '>'
                    if group.len() >= 2 {
                        ascii85_decode_partial(group, out);
                    }
                    group.clear();
                    *eof = true;
                    return Ok(());
                }
                Some(b'z') => {
                    // Special: four zero bytes
                    out.extend_from_slice(&[0, 0, 0, 0]);
                }
                Some(b) if b.is_ascii_whitespace() => {
                    // Skip whitespace
                }
                Some(b) if (b'!'..=b'u').contains(&b) => {
                    group.push(b - b'!');
                    if group.len() == 5 {
                        // Decode full group
                        let val = group[0] as u64 * 85 * 85 * 85 * 85
                            + group[1] as u64 * 85 * 85 * 85
                            + group[2] as u64 * 85 * 85
                            + group[3] as u64 * 85
                            + group[4] as u64;
                        out.push((val >> 24) as u8);
                        out.push((val >> 16) as u8);
                        out.push((val >> 8) as u8);
                        out.push(val as u8);
                        group.clear();
                    }
                }
                Some(_) => {
                    // Invalid character — skip
                }
            }
        }
        // A full buffer that ends right before the `~>` must still take it: a
        // reader that wants exactly these bytes never asks again, and the
        // marker stays in the source for the interpreter to execute (`~` is
        // undefined). Ghostscript reads it with the data. Illustrator's
        // images (`flushfile` on their RunLengthDecode filter) and GIMP's
        // per-row `currentfile /ASCII85Decode filter` both hit this whenever
        // their data comes to a multiple of the buffer size.
        if group.is_empty() {
            loop {
                match self.read_byte(source)? {
                    Some(b) if b.is_ascii_whitespace() => {}
                    Some(b'~') => {
                        let _ = self.read_byte(source)?; // consume '>'
                        *eof = true;
                        break;
                    }
                    Some(b) => {
                        self.putback_bytes(source, &[b]);
                        break;
                    }
                    None => {
                        *eof = true;
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Refill RunLengthDecode.
    fn refill_rle(
        &mut self,
        source: EntityId,
        kind: &mut FilterKind,
        out: &mut Vec<u8>,
        eof: &mut bool,
    ) -> io::Result<()> {
        let rle_state = match kind {
            FilterKind::RunLengthDecode { state } => state,
            _ => return Err(io::Error::other("not RLE")),
        };
        let target = 4096;

        while out.len() < target {
            match rle_state {
                RleState::Init => {
                    match self.read_byte(source)? {
                        None | Some(128) => {
                            *rle_state = RleState::Eod;
                            *eof = true;
                            return Ok(());
                        }
                        Some(b) if b < 128 => {
                            *rle_state = RleState::Literal {
                                remaining: b as u16 + 1,
                            };
                        }
                        Some(b) => {
                            // 129..=255 → repeat next byte (257−b) times
                            let count = 257 - b as u16;
                            match self.read_byte(source)? {
                                None => {
                                    *rle_state = RleState::Eod;
                                    *eof = true;
                                    return Ok(());
                                }
                                Some(val) => {
                                    *rle_state = RleState::Repeat {
                                        byte: val,
                                        remaining: count,
                                    };
                                }
                            }
                        }
                    }
                }
                RleState::Literal { remaining } => {
                    if *remaining == 0 {
                        *rle_state = RleState::Init;
                        continue;
                    }
                    match self.read_byte(source)? {
                        None => {
                            *rle_state = RleState::Eod;
                            *eof = true;
                            return Ok(());
                        }
                        Some(b) => {
                            out.push(b);
                            *remaining -= 1;
                        }
                    }
                }
                RleState::Repeat { byte, remaining } => {
                    if *remaining == 0 {
                        *rle_state = RleState::Init;
                        continue;
                    }
                    out.push(*byte);
                    *remaining -= 1;
                }
                RleState::Eod => {
                    *eof = true;
                    return Ok(());
                }
            }
        }
        // A full buffer that ends a run: take the end-of-data byte (128) if
        // it comes next, for the reason `refill_ascii85` takes its `~>`. Left
        // in the source, it reaches the interpreter as program text.
        if matches!(
            rle_state,
            RleState::Init
                | RleState::Literal { remaining: 0 }
                | RleState::Repeat { remaining: 0, .. }
        ) {
            match self.read_byte(source)? {
                Some(128) | None => {
                    *rle_state = RleState::Eod;
                    *eof = true;
                }
                Some(b) => {
                    self.putback_bytes(source, &[b]);
                    *rle_state = RleState::Init;
                }
            }
        }
        Ok(())
    }

    /// Refill FlateDecode: read compressed data from source, decompress.
    fn refill_flate(
        &mut self,
        source: EntityId,
        kind: &mut FilterKind,
        out: &mut Vec<u8>,
        eof: &mut bool,
    ) -> io::Result<()> {
        let (decompressor, raw_buf, predictor, columns, colors, bpc, prev_row) = match kind {
            FilterKind::FlateDecode {
                decompressor,
                raw_buf,
                predictor,
                columns,
                colors,
                bpc,
                prev_row,
            } => (
                decompressor,
                raw_buf,
                *predictor,
                *columns,
                *colors,
                *bpc,
                prev_row,
            ),
            _ => return Err(io::Error::other("not Flate")),
        };

        // Read a chunk of compressed data from source
        if raw_buf.is_empty() {
            let mut chunk = vec![0u8; 8192];
            let mut total = 0;
            // Try to read a chunk
            while let Some(b) = self.read_byte(source)? {
                chunk[total] = b;
                total += 1;
                if total >= chunk.len() {
                    break;
                }
            }
            if total == 0 {
                *eof = true;
                return Ok(());
            }
            raw_buf.extend_from_slice(&chunk[..total]);
        }

        // Decompress
        let mut decompressed = vec![0u8; 16384];
        let before_in = decompressor.total_in();
        let before_out = decompressor.total_out();
        let status = decompressor
            .decompress(raw_buf, &mut decompressed, flate2::FlushDecompress::None)
            .map_err(|e| io::Error::other(format!("flate2 decompress error: {}", e)))?;

        let consumed = (decompressor.total_in() - before_in) as usize;
        let produced = (decompressor.total_out() - before_out) as usize;

        // Remove consumed bytes from raw_buf
        raw_buf.drain(..consumed);

        if status == flate2::Status::StreamEnd {
            *eof = true;
        }

        let decompressed = &decompressed[..produced];

        // Apply predictor if needed
        if predictor == 1 || predictor == 0 {
            // No prediction
            out.extend_from_slice(decompressed);
        } else if predictor == 2 {
            // TIFF predictor 2
            apply_tiff_predictor(decompressed, out, columns, colors, bpc);
        } else if (10..=15).contains(&predictor) {
            // PNG predictors
            apply_png_predictor(decompressed, out, columns, colors, bpc, prev_row);
        } else {
            out.extend_from_slice(decompressed);
        }

        Ok(())
    }

    /// Refill LZWDecode: read compressed data from source, decompress incrementally.
    fn refill_lzw(
        &mut self,
        source: EntityId,
        kind: &mut FilterKind,
        out: &mut Vec<u8>,
        eof: &mut bool,
    ) -> io::Result<()> {
        let (decoder, raw_buf) = match kind {
            FilterKind::LZWDecode { decoder, raw_buf } => (decoder, raw_buf),
            _ => return Err(io::Error::other("not LZW")),
        };

        let mut decompressed = vec![0u8; 16384];

        loop {
            // Read a chunk of compressed data from source if buffer is empty
            if raw_buf.is_empty() {
                let mut chunk = vec![0u8; 8192];
                let mut total = 0;
                while let Some(b) = self.read_byte(source)? {
                    chunk[total] = b;
                    total += 1;
                    if total >= chunk.len() {
                        break;
                    }
                }
                if total == 0 {
                    // Source exhausted — try one more decode to flush decoder internals
                    let result = decoder.decode_bytes(&[], &mut decompressed);
                    if result.consumed_out > 0 {
                        out.extend_from_slice(&decompressed[..result.consumed_out]);
                    }
                    *eof = true;
                    return Ok(());
                }
                raw_buf.extend_from_slice(&chunk[..total]);
            }

            // Decompress
            let result = decoder.decode_bytes(raw_buf, &mut decompressed);
            let consumed_in = result.consumed_in;
            let consumed_out = result.consumed_out;

            // Remove consumed bytes from raw_buf
            raw_buf.drain(..consumed_in);

            match result.status {
                Ok(weezl::LzwStatus::Done) => {
                    out.extend_from_slice(&decompressed[..consumed_out]);
                    *eof = true;
                    return Ok(());
                }
                Ok(weezl::LzwStatus::NoProgress) => {
                    if consumed_out > 0 {
                        out.extend_from_slice(&decompressed[..consumed_out]);
                        return Ok(());
                    }
                    // No progress — need more input data
                    if raw_buf.is_empty() {
                        continue; // will try to read more from source
                    }
                    // raw_buf has data but decoder made no progress — done
                    *eof = true;
                    return Ok(());
                }
                Ok(weezl::LzwStatus::Ok) => {
                    out.extend_from_slice(&decompressed[..consumed_out]);
                    if consumed_out > 0 {
                        return Ok(());
                    }
                    // Consumed input but no output yet — keep going
                    continue;
                }
                Err(e) => {
                    return Err(io::Error::other(format!("LZW decode error: {}", e)));
                }
            }
        }
    }

    /// Refill SubFileDecode.
    fn refill_subfile(
        &mut self,
        source: EntityId,
        kind: &mut FilterKind,
        out: &mut Vec<u8>,
        eof: &mut bool,
    ) -> io::Result<()> {
        let (eod_string, eod_count, bytes_remaining, matched, found) = match kind {
            FilterKind::SubFileDecode {
                eod_string,
                eod_count,
                bytes_remaining,
                matched,
                found,
            } => (eod_string, eod_count, bytes_remaining, matched, found),
            _ => return Err(io::Error::other("not SubFile")),
        };

        if eod_string.is_empty() {
            if let Some(remaining) = bytes_remaining {
                // Byte-count mode: EODString is empty and EODCount > 0, so the
                // filter simply passes EODCount bytes of arbitrary data.
                let target = (*remaining).min(4096) as usize;
                for _ in 0..target {
                    match self.read_byte(source)? {
                        Some(b) => {
                            out.push(b);
                            *remaining -= 1;
                        }
                        None => {
                            *eof = true;
                            return Ok(());
                        }
                    }
                }
                if *remaining <= 0 {
                    *eof = true;
                }
            } else {
                // EODCount 0 and a zero-length EODString: PLRM disables EOD
                // detection entirely and the filter passes everything through
                // until the underlying source runs out. This is the form used
                // to treat a procedure or string data source as a plain input
                // file — Ghostscript's opdfread.ps reads every embedded PDF
                // stream through `0 () /SubFileDecode filter`.
                for _ in 0..4096 {
                    match self.read_byte(source)? {
                        Some(b) => out.push(b),
                        None => {
                            *eof = true;
                            return Ok(());
                        }
                    }
                }
            }
        } else {
            // String-search mode: pass data until N occurrences of EOD string
            // found. The match state lives in the filter: a refill reads at
            // most 4096 bytes, and Illustrator's XMP block ends in a marker
            // that can straddle two refills.
            let eod = eod_string.clone();
            let target_count = *eod_count;

            for _ in 0..4096 {
                match self.read_byte(source)? {
                    None => {
                        // A partial match at the end of the source is data.
                        out.extend_from_slice(&eod[..*matched]);
                        *matched = 0;
                        *eof = true;
                        return Ok(());
                    }
                    Some(b) => {
                        if b == eod[*matched] {
                            *matched += 1;
                            if *matched == eod.len() {
                                *matched = 0;
                                // PLRM: with EODCount 0 the first occurrence is
                                // consumed but *not* passed through; with
                                // EODCount > 0 data up to and including the
                                // count-th occurrence is passed through.
                                if target_count == 0 {
                                    *eof = true;
                                    return Ok(());
                                }
                                *found += 1;
                                out.extend_from_slice(&eod);
                                if *found >= target_count {
                                    *eof = true;
                                    return Ok(());
                                }
                            }
                        } else if *matched == 0 {
                            out.push(b);
                        } else {
                            // The bytes matched so far plus this one: keep the
                            // longest tail that still begins the marker, pass
                            // the rest through (`%%  &&end` holds `%  &&end`).
                            let mut seen = eod[..*matched].to_vec();
                            seen.push(b);
                            let keep = (1..seen.len())
                                .rev()
                                .find(|&k| seen[seen.len() - k..] == eod[..k])
                                .unwrap_or(0);
                            out.extend_from_slice(&seen[..seen.len() - keep]);
                            *matched = keep;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Decode a fax image from `source`, reading only as far as it goes:
    /// the data ends at its end-of-block code, or after its last row, and
    /// what follows is left in the source, as Ghostscript leaves it.
    ///
    /// The source is read in chunks, each twice the last, until the decoder
    /// finishes inside what has been read, and the bytes past its end are
    /// put back. Reading the whole source instead made an image read
    /// straight from `currentfile` swallow the rest of the program. When the
    /// data is malformed, where it ends is unknown, and the whole source is
    /// the image's, as before.
    fn read_ccitt(
        &mut self,
        source: EntityId,
        params: &stet_graphics::ccitt::CcittParams,
    ) -> io::Result<Vec<u8>> {
        use stet_graphics::ccitt::CcittEnd;
        let mut data = Vec::new();
        let mut want = 16 * 1024;
        let mut exhausted = false;
        loop {
            while !exhausted && data.len() < want {
                match self.read_byte(source)? {
                    Some(b) => data.push(b),
                    None => exhausted = true,
                }
            }
            let image = stet_graphics::ccitt::decode(&data, params);
            match image.end {
                // Ended inside what was read: the rest goes back.
                CcittEnd::Finished(n) if n < data.len() => {
                    self.putback_bytes(source, &data[n..]);
                    return Ok(image.data);
                }
                // Ended at the end of the source, or had too little.
                _ if exhausted => return Ok(image.data),
                CcittEnd::Malformed => {
                    data.extend(self.read_all(source)?);
                    return Ok(stet_graphics::ccitt::decode(&data, params).data);
                }
                // Ran out, or ended exactly where the reading stopped,
                // which may be a row boundary with more rows to come.
                _ => want *= 2,
            }
        }
    }

    /// Refill EexecDecode: read from source, decrypt with eexec cipher.
    /// Uses a small target (256 bytes) to limit read-ahead, since the
    /// encrypted section is followed by a finite cleartext padding area.
    fn refill_eexec(
        &mut self,
        source: EntityId,
        kind: &mut FilterKind,
        out: &mut Vec<u8>,
        eof: &mut bool,
    ) -> io::Result<()> {
        let FilterKind::EexecDecode {
            r,
            is_hex,
            skip_count,
            hex_leftover,
        } = kind
        else {
            return Ok(());
        };

        const C1: u16 = 52845;
        const C2: u16 = 22719;
        // Produce exactly 1 output byte per refill (byte-at-a-time). The
        // underlying source stream does its own buffering; over-reading
        // here would cause the source position to drift past the
        // encrypted section into the cleartext padding.
        const TARGET: usize = 1;

        // Auto-detect format on first call: read 8 bytes and check if hex
        if is_hex.is_none() {
            let mut probe = Vec::with_capacity(8);
            for _ in 0..8 {
                match self.read_byte(source)? {
                    Some(b) => probe.push(b),
                    None => break,
                }
            }
            if probe.is_empty() {
                *eof = true;
                return Ok(());
            }
            let hex = probe
                .iter()
                .all(|&b| b.is_ascii_hexdigit() || is_ps_whitespace(b));
            *is_hex = Some(hex);

            // Process probe bytes through the cipher
            if hex {
                let mut hex_digits = Vec::new();
                for &b in &probe {
                    if b.is_ascii_hexdigit() {
                        hex_digits.push(b);
                    }
                }
                let mut i = 0;
                while i + 1 < hex_digits.len() {
                    let cipher = (hex_val(hex_digits[i]) << 4) | hex_val(hex_digits[i + 1]);
                    let plain = cipher ^ (*r >> 8) as u8;
                    *r = (cipher as u16)
                        .wrapping_add(*r)
                        .wrapping_mul(C1)
                        .wrapping_add(C2);
                    if *skip_count < 4 {
                        *skip_count += 1;
                    } else {
                        out.push(plain);
                    }
                    i += 2;
                }
                if i < hex_digits.len() {
                    *hex_leftover = Some(hex_digits[i]);
                }
            } else {
                for &cipher in &probe {
                    let plain = cipher ^ (*r >> 8) as u8;
                    *r = (cipher as u16)
                        .wrapping_add(*r)
                        .wrapping_mul(C1)
                        .wrapping_add(C2);
                    if *skip_count < 4 {
                        *skip_count += 1;
                    } else {
                        out.push(plain);
                    }
                }
            }
        }

        // Continue reading and decrypting until we have TARGET bytes
        while out.len() < TARGET {
            let cipher_byte = if *is_hex == Some(true) {
                // Hex mode: read pairs of hex digits
                let hi = if let Some(h) = hex_leftover.take() {
                    h
                } else {
                    match read_next_hex_digit(self, source)? {
                        Some(d) => d,
                        None => {
                            *eof = true;
                            return Ok(());
                        }
                    }
                };
                // Odd hex digit at end — pad with 0.
                let lo = read_next_hex_digit(self, source)?.unwrap_or(b'0');
                (hex_val(hi) << 4) | hex_val(lo)
            } else {
                // Binary mode: read raw bytes
                match self.read_byte(source)? {
                    Some(b) => b,
                    None => {
                        *eof = true;
                        return Ok(());
                    }
                }
            };

            let plain = cipher_byte ^ (*r >> 8) as u8;
            *r = (cipher_byte as u16)
                .wrapping_add(*r)
                .wrapping_mul(C1)
                .wrapping_add(C2);
            if *skip_count < 4 {
                *skip_count += 1;
            } else {
                out.push(plain);
            }
        }

        Ok(())
    }
}

/// Receives a decoded JBIG2 page and packs it as a 1-bit-per-pixel raster in
/// PDF DeviceGray polarity: MSB first, 0 = black, 1 = white, each row padded
/// to a byte boundary with white.
#[derive(Default)]
struct Jbig2Rows {
    out: Vec<u8>,
    current: u8,
    bits: u8,
}

impl hayro_jbig2::Decoder for Jbig2Rows {
    fn push_pixel(&mut self, black: bool) {
        self.current = (self.current << 1) | (!black as u8);
        self.bits += 1;
        if self.bits == 8 {
            self.out.push(self.current);
            self.current = 0;
            self.bits = 0;
        }
    }

    fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
        // The decoder promises byte alignment here; hold it to that only
        // where it is cheap to.
        if self.bits != 0 {
            for _ in 0..chunk_count.saturating_mul(8) {
                self.push_pixel(black);
            }
            return;
        }
        let byte = if black { 0x00 } else { 0xFF };
        self.out.resize(self.out.len() + chunk_count as usize, byte);
    }

    fn next_line(&mut self) {
        if self.bits > 0 {
            let pad = 8 - self.bits;
            self.out.push((self.current << pad) | ((1u8 << pad) - 1));
            self.current = 0;
            self.bits = 0;
        }
    }
}

/// Decode an embedded JBIG2 stream to a packed 1-bit raster of exactly
/// `ceil(width / 8) * height` bytes.
fn decode_jbig2_packed(data: &[u8], globals: Option<&[u8]>) -> hayro_jbig2::Result<Vec<u8>> {
    let image = hayro_jbig2::Image::new_embedded(data, globals)?;
    let mut rows = Jbig2Rows::default();
    image.decode(&mut rows)?;
    // Whatever the decoder emitted, the caller is promised the size the
    // page information declares.
    let size = (image.width() as usize).div_ceil(8) * image.height() as usize;
    rows.out.resize(size, 0xFF);
    Ok(rows.out)
}

/// Read the next hex digit from a file, skipping whitespace.
fn read_next_hex_digit(store: &mut FileStore, source: EntityId) -> io::Result<Option<u8>> {
    loop {
        match store.read_byte(source)? {
            Some(b) if b.is_ascii_hexdigit() => return Ok(Some(b)),
            Some(b) if is_ps_whitespace(b) => continue,
            Some(_) | None => return Ok(None),
        }
    }
}

/// PostScript whitespace check.
fn is_ps_whitespace(b: u8) -> bool {
    matches!(b, b'\0' | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

/// Convert a hex digit character to its numeric value.
fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

/// Decode a partial ASCII85 group (2–4 chars) at end of data.
fn ascii85_decode_partial(group: &[u8], out: &mut Vec<u8>) {
    let n = group.len();
    if n < 2 {
        return;
    }
    // Pad with 84 (value of 'u' - '!')
    let mut padded = [84u8; 5];
    padded[..n].copy_from_slice(group);

    let val = padded[0] as u64 * 85 * 85 * 85 * 85
        + padded[1] as u64 * 85 * 85 * 85
        + padded[2] as u64 * 85 * 85
        + padded[3] as u64 * 85
        + padded[4] as u64;

    let bytes = [
        (val >> 24) as u8,
        (val >> 16) as u8,
        (val >> 8) as u8,
        val as u8,
    ];
    // Output n-1 bytes
    out.extend_from_slice(&bytes[..n - 1]);
}

/// Compress data through a flate compressor, writing output via callback.
fn flate_compress_data(
    compressor: &mut flate2::Compress,
    data: &[u8],
    mut write_fn: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut out = vec![0u8; data.len() + 64];
    let mut input_pos = 0;
    loop {
        let before_in = compressor.total_in() as usize;
        let before_out = compressor.total_out() as usize;
        let status = compressor
            .compress(&data[input_pos..], &mut out, flate2::FlushCompress::None)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let consumed = compressor.total_in() as usize - before_in;
        let produced = compressor.total_out() as usize - before_out;
        input_pos += consumed;
        if produced > 0 {
            write_fn(&out[..produced])?;
        }
        if input_pos >= data.len() || matches!(status, flate2::Status::StreamEnd) {
            break;
        }
    }
    Ok(())
}

/// Encode a row using PNG Sub filter (type 1) for FlateEncode predictor.
fn encode_png_row(row: &[u8], bpp: usize) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(1 + row.len());
    encoded.push(1); // Sub filter type byte
    for i in 0..row.len() {
        let left = if i >= bpp { row[i - bpp] } else { 0 };
        encoded.push(row[i].wrapping_sub(left));
    }
    encoded
}

/// Encode a row using TIFF Predictor 2 (horizontal differencing) for FlateEncode.
fn encode_tiff_row(row: &[u8], colors: usize) -> Vec<u8> {
    let mut encoded = Vec::from(row);
    // Work backwards to avoid clobbering values we still need
    for i in (colors..encoded.len()).rev() {
        encoded[i] = encoded[i].wrapping_sub(encoded[i - colors]);
    }
    encoded
}

/// Apply TIFF horizontal differencing predictor.
fn apply_tiff_predictor(data: &[u8], out: &mut Vec<u8>, columns: u32, colors: u32, bpc: u32) {
    let bytes_per_pixel = (colors * bpc).div_ceil(8);
    let row_bytes = (columns * colors * bpc).div_ceil(8);

    for row in data.chunks(row_bytes as usize) {
        let mut prev = vec![0u8; bytes_per_pixel as usize];
        for (i, &b) in row.iter().enumerate() {
            let pi = i % bytes_per_pixel as usize;
            let val = b.wrapping_add(prev[pi]);
            out.push(val);
            prev[pi] = val;
        }
    }
}

/// Apply PNG row predictor filters.
fn apply_png_predictor(
    data: &[u8],
    out: &mut Vec<u8>,
    columns: u32,
    colors: u32,
    bpc: u32,
    prev_row: &mut Vec<u8>,
) {
    let bytes_per_pixel = (colors * bpc).div_ceil(8) as usize;
    let row_bytes = (columns * colors * bpc).div_ceil(8) as usize;
    let stride = row_bytes + 1; // +1 for filter type byte

    if prev_row.is_empty() {
        prev_row.resize(row_bytes, 0);
    }

    let mut pos = 0;
    while pos + stride <= data.len() {
        let filter_type = data[pos];
        let row_data = &data[pos + 1..pos + stride];
        let mut decoded_row = vec![0u8; row_bytes];

        for i in 0..row_bytes {
            let raw = row_data[i];
            let a = if i >= bytes_per_pixel {
                decoded_row[i - bytes_per_pixel]
            } else {
                0
            };
            let b = prev_row[i];
            let c = if i >= bytes_per_pixel {
                prev_row[i - bytes_per_pixel]
            } else {
                0
            };

            decoded_row[i] = match filter_type {
                0 => raw,                                                 // None
                1 => raw.wrapping_add(a),                                 // Sub
                2 => raw.wrapping_add(b),                                 // Up
                3 => raw.wrapping_add(((a as u16 + b as u16) / 2) as u8), // Average
                4 => raw.wrapping_add(paeth_predictor(a, b, c)),          // Paeth
                _ => raw,
            };
        }

        out.extend_from_slice(&decoded_row);
        prev_row.copy_from_slice(&decoded_row);
        pos += stride;
    }

    // Handle any remaining bytes that don't form a complete row
    if pos < data.len() {
        out.extend_from_slice(&data[pos..]);
    }
}

/// PNG Paeth predictor function.
fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

impl FilterKind {
    /// Create a new ASCIIHexDecode filter.
    pub fn ascii_hex_decode() -> Self {
        Self::ASCIIHexDecode
    }

    /// Create a new ASCII85Decode filter.
    pub fn ascii85_decode() -> Self {
        Self::ASCII85Decode { group: Vec::new() }
    }

    /// Create a new RunLengthDecode filter.
    pub fn run_length_decode() -> Self {
        Self::RunLengthDecode {
            state: RleState::Init,
        }
    }

    /// Create a new FlateDecode filter with predictor parameters.
    pub fn flate_decode(predictor: u8, columns: u32, colors: u32, bpc: u32) -> Self {
        Self::FlateDecode {
            decompressor: flate2::Decompress::new(true),
            raw_buf: Vec::new(),
            predictor,
            columns,
            colors,
            bpc,
            prev_row: Vec::new(),
        }
    }

    /// Create a new streaming LZWDecode filter.
    pub fn lzw_decode(early_change: bool) -> Self {
        let decoder = if early_change {
            weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
        } else {
            weezl::decode::Decoder::new(weezl::BitOrder::Msb, 8)
        };
        Self::LZWDecode {
            decoder,
            raw_buf: Vec::new(),
        }
    }

    /// Create a new DCTDecode filter (lazily decoded on first read).
    pub fn dct_decode(color_transform: Option<bool>) -> Self {
        Self::DCTDecode {
            decoded: false,
            color_transform,
        }
    }

    /// Create a new JBIG2Decode filter (lazily decoded on first read).
    /// `globals` is the optional /JBIG2Globals stream referenced by the
    /// PDF spec; pass `None` for an embedded stream that doesn't share a
    /// globals segment.
    pub fn jbig2_decode(globals: Option<Vec<u8>>) -> Self {
        Self::JBIG2Decode {
            decoded: false,
            globals,
        }
    }

    /// Create a new JPXDecode filter (lazily decoded on first read).
    pub fn jpx_decode() -> Self {
        Self::JPXDecode { decoded: false }
    }

    /// Create a new DCTEncode filter.
    pub fn dct_encode(
        columns: u32,
        rows: u32,
        colors: u32,
        quality: u8,
        color_transform: bool,
    ) -> Self {
        Self::DCTEncode {
            buf: Vec::new(),
            columns,
            rows,
            colors,
            quality,
            color_transform,
        }
    }

    /// Create a new SubFileDecode filter.
    pub fn sub_file_decode(
        eod_string: Vec<u8>,
        eod_count: i32,
        bytes_remaining: Option<i64>,
    ) -> Self {
        Self::SubFileDecode {
            eod_string,
            eod_count,
            bytes_remaining,
            matched: 0,
            found: 0,
        }
    }

    /// Create a new CCITTFaxDecode filter with PLRM defaults.
    pub fn ccittfax_decode(
        k: i32,
        columns: u32,
        rows: u32,
        end_of_line: bool,
        encoded_byte_align: bool,
        end_of_block: bool,
        black_is1: bool,
    ) -> Self {
        Self::CCITTFaxDecode {
            decoded: false,
            k,
            columns,
            rows,
            end_of_line,
            encoded_byte_align,
            end_of_block,
            black_is1,
        }
    }

    /// Create a new EexecDecode filter.
    pub fn eexec_decode() -> Self {
        Self::EexecDecode {
            r: 55665,
            is_hex: None,
            skip_count: 0,
            hex_leftover: None,
        }
    }

    /// Create a new ASCIIHexEncode filter.
    pub fn ascii_hex_encode() -> Self {
        Self::ASCIIHexEncode
    }

    /// Create a new ASCII85Encode filter.
    pub fn ascii85_encode() -> Self {
        Self::ASCII85Encode {
            buf: Vec::with_capacity(4),
            col: 0,
        }
    }

    /// Create a new RunLengthEncode filter.
    pub fn run_length_encode() -> Self {
        Self::RunLengthEncode {
            pending: Vec::new(),
            run_byte: None,
            run_count: 0,
        }
    }

    /// Create a new FlateEncode filter with optional predictor parameters.
    pub fn flate_encode(predictor: u8, columns: u32, colors: u32, bpc: u32) -> Self {
        let row_width = (columns as usize * colors as usize * bpc as usize).div_ceil(8);
        let bpp = (colors as usize * bpc as usize).div_ceil(8);
        Self::FlateEncode {
            compressor: flate2::Compress::new(flate2::Compression::default(), true),
            predictor,
            columns,
            colors,
            bpc,
            row_width,
            bpp: bpp.max(1),
            encode_buf: Vec::new(),
            prev_row: vec![0u8; row_width],
        }
    }

    /// Create a new LZWEncode filter (EarlyChange=1 by default).
    pub fn lzw_encode(early_change: bool) -> Self {
        let encoder = if early_change {
            weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
        } else {
            weezl::encode::Encoder::new(weezl::BitOrder::Msb, 8)
        };
        Self::LZWEncode { encoder }
    }

    /// Create a new NullEncode filter.
    pub fn null_encode() -> Self {
        Self::NullEncode
    }

    /// Returns true if this is an encode (write-direction) filter.
    pub fn is_encode(&self) -> bool {
        matches!(
            self,
            Self::ASCIIHexEncode
                | Self::ASCII85Encode { .. }
                | Self::RunLengthEncode { .. }
                | Self::FlateEncode { .. }
                | Self::LZWEncode { .. }
                | Self::NullEncode
                | Self::DCTEncode { .. }
        )
    }
}

impl FileStore {
    /// Create a lazy DCTDecode filter (decodes on first read).
    pub fn create_dct_filter(
        &mut self,
        source: EntityId,
        color_transform: Option<bool>,
    ) -> EntityId {
        self.create_filter(source, FilterKind::dct_decode(color_transform))
    }

    /// Create a DCTEncode filter.
    pub fn create_dct_encode_filter(
        &mut self,
        target: EntityId,
        columns: u32,
        rows: u32,
        colors: u32,
        quality: u8,
        color_transform: bool,
    ) -> EntityId {
        self.create_encode_filter(
            target,
            FilterKind::dct_encode(columns, rows, colors, quality, color_transform),
        )
    }
}

impl Default for FileStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Build a path inside the OS temp directory. Portable across Linux
    /// (`/tmp`), macOS (`/var/folders/...`), and Windows
    /// (`%LOCALAPPDATA%\Temp`).
    fn tmp_path(name: &str) -> String {
        std::env::temp_dir()
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn test_prealloc_standard_streams() {
        let store = FileStore::new();
        assert_eq!(store.len(), 3);
        assert!(store.is_open(FILE_STDIN));
        assert!(store.is_open(FILE_STDOUT));
        assert!(store.is_open(FILE_STDERR));
        assert_eq!(store.name(FILE_STDIN), "%stdin");
    }

    #[test]
    fn test_open_special_names() {
        let mut store = FileStore::new();
        assert_eq!(store.open("%stdin", "r").unwrap(), FILE_STDIN);
        assert_eq!(store.open("%stdout", "w").unwrap(), FILE_STDOUT);
        assert_eq!(store.open("%stderr", "w").unwrap(), FILE_STDERR);
    }

    #[test]
    fn test_file_round_trip() {
        let mut store = FileStore::new();
        let path = tmp_path("stet_test_file_store.txt");
        let path = path.as_str();

        // Write
        let wid = store.open(path, "w").unwrap();
        store.write_from(wid, b"hello\n").unwrap();
        store.flush(wid).unwrap();
        store.close(wid).unwrap();

        // Read
        let rid = store.open(path, "r").unwrap();
        let mut buf = vec![0u8; 6];
        let n = store.read_into(rid, &mut buf).unwrap();
        assert_eq!(n, 6);
        assert_eq!(&buf, b"hello\n");
        store.close(rid).unwrap();

        // Cleanup
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn test_readline() {
        let mut store = FileStore::new();
        let path = tmp_path("stet_test_readline.txt");
        let path = path.as_str();

        // Write test data
        {
            let mut f = std::fs::File::create(path).unwrap();
            f.write_all(b"line1\nline2\n").unwrap();
        }

        let id = store.open(path, "r").unwrap();
        let mut buf = vec![0u8; 20];
        let (n, nl) = store.readline(id, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"line1");
        assert!(nl);

        let (n, nl) = store.readline(id, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"line2");
        assert!(nl);

        store.close(id).unwrap();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn test_file_position() {
        let mut store = FileStore::new();
        let path = tmp_path("stet_test_filepos.txt");
        let path = path.as_str();
        {
            let mut f = std::fs::File::create(path).unwrap();
            f.write_all(b"abcdef").unwrap();
        }

        let id = store.open(path, "r").unwrap();
        assert_eq!(store.position(id).unwrap(), 0);
        let mut buf = [0u8; 3];
        store.read_into(id, &mut buf).unwrap();
        assert_eq!(store.position(id).unwrap(), 3);
        store.set_position(id, 0).unwrap();
        assert_eq!(store.position(id).unwrap(), 0);
        store.close(id).unwrap();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn test_close_and_reopen() {
        let mut store = FileStore::new();
        let path = tmp_path("stet_test_close.txt");
        let path = path.as_str();
        let id = store.open(path, "w").unwrap();
        store.write_from(id, b"test").unwrap();
        store.close(id).unwrap();
        assert!(!store.is_open(id));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn test_invalid_mode() {
        let mut store = FileStore::new();
        assert!(
            store
                .open(&tmp_path("stet_test_invalid_mode"), "z")
                .is_err()
        );
    }

    #[test]
    fn test_read_byte() {
        let mut store = FileStore::new();
        let path = tmp_path("stet_test_readbyte.txt");
        let path = path.as_str();
        {
            let mut f = std::fs::File::create(path).unwrap();
            f.write_all(b"AB").unwrap();
        }
        let id = store.open(path, "r").unwrap();
        assert_eq!(store.read_byte(id).unwrap(), Some(b'A'));
        assert_eq!(store.read_byte(id).unwrap(), Some(b'B'));
        assert_eq!(store.read_byte(id).unwrap(), None);
        store.close(id).unwrap();
        std::fs::remove_file(path).ok();
    }

    // --- String source tests ---

    #[test]
    fn test_string_source() {
        let mut store = FileStore::new();
        let id = store.create_string_source(b"Hello".to_vec());
        assert_eq!(store.read_byte(id).unwrap(), Some(b'H'));
        assert_eq!(store.read_byte(id).unwrap(), Some(b'e'));
        let mut buf = [0u8; 3];
        let n = store.read_into(id, &mut buf).unwrap();
        assert_eq!(n, 3);
        assert_eq!(&buf, b"llo");
        assert_eq!(store.read_byte(id).unwrap(), None);
    }

    #[test]
    fn test_string_source_empty() {
        let mut store = FileStore::new();
        let id = store.create_string_source(Vec::new());
        assert_eq!(store.read_byte(id).unwrap(), None);
    }

    // --- ASCIIHexDecode tests ---

    #[test]
    fn test_ascii_hex_decode() {
        let mut store = FileStore::new();
        let src = store.create_string_source(b"48 65 6C 6C 6F>".to_vec());
        let filt = store.create_filter(src, FilterKind::ASCIIHexDecode);
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, b"Hello");
    }

    #[test]
    fn test_ascii_hex_decode_odd_nibble() {
        let mut store = FileStore::new();
        let src = store.create_string_source(b"4>".to_vec());
        let filt = store.create_filter(src, FilterKind::ASCIIHexDecode);
        let b = store.read_byte(filt).unwrap().unwrap();
        assert_eq!(b, 0x40);
        assert_eq!(store.read_byte(filt).unwrap(), None);
    }

    #[test]
    fn test_ascii_hex_decode_whitespace() {
        let mut store = FileStore::new();
        let src = store.create_string_source(b"4 1\n4 2>".to_vec());
        let filt = store.create_filter(src, FilterKind::ASCIIHexDecode);
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, &[0x41, 0x42]);
    }

    // --- ASCII85Decode tests ---

    #[test]
    fn test_ascii85_decode() {
        let mut store = FileStore::new();
        // "Man " in ASCII85 is "9jqo^"
        let src = store.create_string_source(b"9jqo^~>".to_vec());
        let filt = store.create_filter(src, FilterKind::ASCII85Decode { group: Vec::new() });
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, b"Man ");
    }

    #[test]
    fn test_ascii85_decode_z() {
        let mut store = FileStore::new();
        let src = store.create_string_source(b"z~>".to_vec());
        let filt = store.create_filter(src, FilterKind::ASCII85Decode { group: Vec::new() });
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, &[0, 0, 0, 0]);
    }

    #[test]
    fn test_ascii85_decode_partial() {
        let mut store = FileStore::new();
        // Partial group: 2 chars "9j" → 1 byte
        let src = store.create_string_source(b"9j~>".to_vec());
        let filt = store.create_filter(src, FilterKind::ASCII85Decode { group: Vec::new() });
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(result.len(), 1);
    }

    /// A noisy Group 4 image `w` x `h` (`w` a multiple of 8), encoded with
    /// the `fax` crate, and its rows as `CCITTFaxDecode` gives them: a
    /// black pixel is a 0 bit.
    fn g4_noise(w: u16, h: u16) -> (Vec<u8>, Vec<u8>) {
        let mut seed = 12345u32;
        let mut rows = Vec::new();
        let mut encoder = fax::encoder::Encoder::new(fax::VecWriter::new());
        for _ in 0..h {
            let black: Vec<bool> = (0..w)
                .map(|_| {
                    seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                    (seed >> 16) & 3 == 0
                })
                .collect();
            let pels = black.iter().map(|&b| {
                if b {
                    fax::Color::Black
                } else {
                    fax::Color::White
                }
            });
            encoder.encode_line(pels, w).unwrap();
            let mut row = vec![0u8; w as usize / 8];
            for (i, _) in black.iter().enumerate().filter(|(_, b)| !**b) {
                row[i / 8] |= 0x80 >> (i % 8);
            }
            rows.extend(row);
        }
        (encoder.finish().unwrap().finish(), rows)
    }

    /// A fax image read through `CCITTFaxDecode` from `data` followed by
    /// `tail`: what the filter gives, and what is left in the source.
    fn ccitt_from(data: &[u8], tail: &[u8], kind: FilterKind) -> (Vec<u8>, Vec<u8>) {
        let mut store = FileStore::new();
        let src = store.create_string_source([data, tail].concat());
        let filt = store.create_filter(src, kind);
        let mut out = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            out.push(b);
        }
        let mut rest = Vec::new();
        while let Some(b) = store.read_byte(src).unwrap() {
            rest.push(b);
        }
        (out, rest)
    }

    /// An image larger than the first chunks read is decoded whole, and
    /// the source is left just after its end-of-block code.
    #[test]
    fn test_ccitt_reads_only_the_image() {
        let (data, rows) = g4_noise(1200, 400);
        assert!(
            data.len() > 64 * 1024,
            "spans several chunks: {}",
            data.len()
        );
        let kind = FilterKind::ccittfax_decode(-1, 1200, 400, false, false, true, false);
        let (out, rest) = ccitt_from(&data, b"\nrest of the program", kind);
        assert!(out == rows, "the image decodes whole");
        assert_eq!(rest, b"\nrest of the program");
    }

    /// Without `Rows`, the end-of-block code alone ends it.
    #[test]
    fn test_ccitt_without_rows_ends_at_its_end_of_block() {
        let (data, rows) = g4_noise(64, 40);
        let kind = FilterKind::ccittfax_decode(-1, 64, 0, false, false, true, false);
        let (out, rest) = ccitt_from(&data, b"rest", kind);
        assert!(out == rows);
        assert_eq!(rest, b"rest");
    }

    #[test]
    fn test_ascii85_full_buffer_takes_the_eod_after_it() {
        // 4096 bytes are one full refill: a reader that takes exactly those
        // must still leave the source after the `~>`, not on it.
        let mut src_bytes = Vec::new();
        for _ in 0..1024 {
            src_bytes.extend_from_slice(b"9jqo^");
        }
        src_bytes.extend_from_slice(b"\r\n~>\r\nrest");
        let mut store = FileStore::new();
        let src = store.create_string_source(src_bytes);
        let filt = store.create_filter(src, FilterKind::ASCII85Decode { group: Vec::new() });
        for _ in 0..4096 {
            assert!(store.read_byte(filt).unwrap().is_some());
        }
        let mut rest = Vec::new();
        while let Some(b) = store.read_byte(src).unwrap() {
            rest.push(b);
        }
        assert_eq!(&rest, b"\r\nrest");
        assert_eq!(store.read_byte(filt).unwrap(), None);
    }

    #[test]
    fn test_ascii85_full_buffer_leaves_what_is_not_eod() {
        let mut src_bytes = Vec::new();
        for _ in 0..1024 {
            src_bytes.extend_from_slice(b"9jqo^");
        }
        src_bytes.extend_from_slice(b"\n9jqo^~>");
        let mut store = FileStore::new();
        let src = store.create_string_source(src_bytes);
        let filt = store.create_filter(src, FilterKind::ASCII85Decode { group: Vec::new() });
        let mut n = 0;
        while store.read_byte(filt).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 4100);
    }

    /// `src` through `kind`: what the filter gives, and what is left in
    /// the source after the filter's first 4096 bytes are read.
    fn after_a_full_buffer(src: Vec<u8>, kind: FilterKind) -> (usize, Vec<u8>) {
        let mut store = FileStore::new();
        let src = store.create_string_source(src);
        let filt = store.create_filter(src, kind);
        for _ in 0..4096 {
            assert!(store.read_byte(filt).unwrap().is_some());
        }
        let mut rest = Vec::new();
        while let Some(b) = store.read_byte(src).unwrap() {
            rest.push(b);
        }
        let mut more = 0;
        while store.read_byte(filt).unwrap().is_some() {
            more += 1;
        }
        (4096 + more, rest)
    }

    /// Everything `src` gives through `kind`.
    fn all_of(src: Vec<u8>, kind: FilterKind) -> Vec<u8> {
        let mut store = FileStore::new();
        let src = store.create_string_source(src);
        let filt = store.create_filter(src, kind);
        let mut out = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            out.push(b);
        }
        out
    }

    #[test]
    fn test_asciihex_full_buffer_takes_the_eod_after_it() {
        let mut src = b"4142".repeat(2048);
        src.extend_from_slice(b"\r\n>\r\nrest");
        let (n, rest) = after_a_full_buffer(src, FilterKind::ASCIIHexDecode);
        assert_eq!((n, rest.as_slice()), (4096, &b"\r\nrest"[..]));
    }

    #[test]
    fn test_asciihex_full_buffer_leaves_what_is_not_eod() {
        let mut src = b"4142".repeat(2048);
        src.extend_from_slice(b"\n4344>");
        let out = all_of(src, FilterKind::ASCIIHexDecode);
        assert_eq!(out.len(), 4098);
        assert_eq!(&out[4096..], b"CD");
    }

    /// 4096 bytes as 32 literal runs of 128.
    fn rle_runs() -> Vec<u8> {
        let mut src = Vec::new();
        for run in 0..32u8 {
            src.push(127);
            src.extend(std::iter::repeat_n(run, 128));
        }
        src
    }

    #[test]
    fn test_rle_full_buffer_takes_the_eod_after_it() {
        let mut src = rle_runs();
        src.extend_from_slice(b"\x80rest");
        let (n, rest) = after_a_full_buffer(
            src,
            FilterKind::RunLengthDecode {
                state: RleState::Init,
            },
        );
        assert_eq!((n, rest.as_slice()), (4096, &b"rest"[..]));
    }

    #[test]
    fn test_rle_full_buffer_leaves_what_is_not_eod() {
        // A literal run and a repeated one after the full buffer.
        let mut src = rle_runs();
        src.extend_from_slice(&[1, b'x', b'y', 254, b'z', 128]);
        let out = all_of(
            src,
            FilterKind::RunLengthDecode {
                state: RleState::Init,
            },
        );
        assert_eq!(out.len(), 4096 + 5);
        assert_eq!(&out[4096..], b"xyzzz");
    }

    #[test]
    fn test_rle_run_across_a_full_buffer_is_whole() {
        // 4000 literal bytes, then a 200-byte repeat that the full buffer
        // splits: nothing is looked past while a run is still going.
        let mut src = Vec::new();
        for _ in 0..31 {
            src.push(127);
            src.extend(std::iter::repeat_n(b'a', 128));
        }
        src.push(31);
        src.extend(std::iter::repeat_n(b'a', 32));
        src.extend_from_slice(&[129, b'b', 129, b'b', 128]);
        let out = all_of(
            src,
            FilterKind::RunLengthDecode {
                state: RleState::Init,
            },
        );
        assert_eq!(out.len(), 4000 + 256);
        assert!(out[4000..].iter().all(|&b| b == b'b'));
    }

    // --- RunLengthDecode tests ---

    #[test]
    fn test_rle_literal() {
        let mut store = FileStore::new();
        // Length 2 (= 3 literal bytes), then EOD
        let src = store.create_string_source(vec![2, b'A', b'B', b'C', 128]);
        let filt = store.create_filter(
            src,
            FilterKind::RunLengthDecode {
                state: RleState::Init,
            },
        );
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, b"ABC");
    }

    #[test]
    fn test_rle_repeat() {
        let mut store = FileStore::new();
        // 253 → repeat next byte (257-253)=4 times, then EOD
        let src = store.create_string_source(vec![253, b'X', 128]);
        let filt = store.create_filter(
            src,
            FilterKind::RunLengthDecode {
                state: RleState::Init,
            },
        );
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, b"XXXX");
    }

    // --- SubFileDecode tests ---

    #[test]
    fn test_subfile_byte_count() {
        let mut store = FileStore::new();
        let src = store.create_string_source(b"Hello, World!".to_vec());
        let filt = store.create_filter(src, FilterKind::sub_file_decode(Vec::new(), 0, Some(5)));
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, b"Hello");
    }

    /// Drain a file to EOF, for the SubFileDecode EOD-mode tests below.
    fn drain(store: &mut FileStore, entity: EntityId) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(b) = store.read_byte(entity).unwrap() {
            out.push(b);
        }
        out
    }

    #[test]
    fn test_subfile_passthrough_no_eod_detection() {
        // PLRM: "If EODCount is 0 and EODString is of length 0, detection of
        // EOD markers is disabled; the filter will not reach EOD." Everything
        // passes through until the underlying source is exhausted. This is the
        // form Ghostscript's opdfread.ps uses to read embedded PDF streams.
        let mut store = FileStore::new();
        let src = store.create_string_source(b"abcdef".to_vec());
        let filt = store.create_filter(src, FilterKind::sub_file_decode(Vec::new(), 0, None));
        assert_eq!(&drain(&mut store, filt), b"abcdef");
    }

    #[test]
    fn test_subfile_eod_count_zero_consumes_without_emitting() {
        // PLRM: with EODCount 0 the first occurrence of EODString "will be
        // consumed by the filter, but it will not be passed through".
        let mut store = FileStore::new();
        let src = store.create_string_source(b"abcSTOPdef".to_vec());
        let filt = store.create_filter(src, FilterKind::sub_file_decode(b"STOP".to_vec(), 0, None));
        assert_eq!(&drain(&mut store, filt), b"abc");
    }

    #[test]
    fn test_subfile_eod_count_one_includes_the_marker() {
        // PLRM: with EODCount > 0, "all input data up to and including that
        // many occurrences of EODString will be passed through".
        let mut store = FileStore::new();
        let src = store.create_string_source(b"abcSTOPdef".to_vec());
        let filt = store.create_filter(src, FilterKind::sub_file_decode(b"STOP".to_vec(), 1, None));
        assert_eq!(&drain(&mut store, filt), b"abcSTOP");
    }

    #[test]
    fn test_subfile_marker_across_refills() {
        // A refill reads 4096 bytes; the marker starts 3 bytes before that.
        let mut data = vec![b'x'; 4093];
        data.extend_from_slice(b"STOPrest");
        let mut store = FileStore::new();
        let src = store.create_string_source(data);
        let filt = store.create_filter(src, FilterKind::sub_file_decode(b"STOP".to_vec(), 0, None));
        assert_eq!(drain(&mut store, filt), vec![b'x'; 4093]);
    }

    #[test]
    fn test_subfile_marker_after_a_partial_match() {
        let mut store = FileStore::new();
        let src = store.create_string_source(b"ab%%  &&end tail".to_vec());
        let filt = store.create_filter(
            src,
            FilterKind::sub_file_decode(b"%  &&end".to_vec(), 0, None),
        );
        assert_eq!(&drain(&mut store, filt), b"ab%");
        let src = store.create_string_source(b"aSTSTOPb".to_vec());
        let filt = store.create_filter(src, FilterKind::sub_file_decode(b"STOP".to_vec(), 0, None));
        assert_eq!(&drain(&mut store, filt), b"aST");
    }

    #[test]
    fn test_subfile_count_across_refills_and_partial_tail() {
        let mut data = b"aSTOP".to_vec();
        data.extend(vec![b'x'; 5000]);
        data.extend_from_slice(b"STOPbSTO");
        let mut expect = data[..data.len() - 4].to_vec();
        let mut store = FileStore::new();
        let src = store.create_string_source(data.clone());
        let filt = store.create_filter(src, FilterKind::sub_file_decode(b"STOP".to_vec(), 2, None));
        assert_eq!(drain(&mut store, filt), expect);
        // No second marker: everything passes, the unfinished "STO" too.
        expect = b"aSTOPbSTO".to_vec();
        let src = store.create_string_source(expect.clone());
        let filt = store.create_filter(src, FilterKind::sub_file_decode(b"STOP".to_vec(), 2, None));
        assert_eq!(drain(&mut store, filt), expect);
    }

    // --- FlateDecode tests ---

    #[test]
    fn test_flate_decode() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;

        // Compress some data
        let original = b"Hello, stet PostScript interpreter! This is a test of FlateDecode.";
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(original).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut store = FileStore::new();
        let src = store.create_string_source(compressed);
        let filt = store.create_filter(
            src,
            FilterKind::FlateDecode {
                decompressor: flate2::Decompress::new(true),
                raw_buf: Vec::new(),
                predictor: 1,
                columns: 0,
                colors: 0,
                bpc: 8,
                prev_row: Vec::new(),
            },
        );
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, original);
    }

    // --- LZWDecode test ---

    #[test]
    fn test_lzw_decode() {
        // LZW-compressed data for "TOBEORNOTTOBEORTOBEORNOT"
        // Encode with early-change (tiff_size_switch) to match default PS behavior
        let original = b"TOBEORNOTTOBEORTOBEORNOT";
        let mut encoder = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8);
        let compressed = encoder.encode(original).unwrap();

        let mut store = FileStore::new();
        let src = store.create_string_source(compressed);
        let filt = store.create_filter(src, FilterKind::lzw_decode(true));
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(filt).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, original);
    }

    #[test]
    fn test_lzw_encode_single_byte() {
        let mut store = FileStore::new();
        let path = tmp_path("stet_test_lzw_single.bin");
        let path = path.as_str();

        let target = store.open(path, "w").unwrap();
        let enc = store.create_encode_filter(target, FilterKind::lzw_encode(true));
        store.write_from(enc, b"Q").unwrap();
        store.close(enc).unwrap();

        let src = store.open(path, "r").unwrap();
        let dec = store.create_filter(src, FilterKind::lzw_decode(true));
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(dec).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, b"Q");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn test_lzw_encode_roundtrip() {
        let mut store = FileStore::new();
        let original = b"Hello LZW!";

        // Create a string source as the write target (we'll use a temp file)
        let path = tmp_path("stet_test_lzw_encode.bin");
        let path = path.as_str();
        let target = store.open(path, "w").unwrap();
        let enc = store.create_encode_filter(target, FilterKind::lzw_encode(true));

        // Write data through encoder
        store.write_from(enc, original).unwrap();
        store.close(enc).unwrap();

        // Read back and decode
        let src = store.open(path, "r").unwrap();
        let dec = store.create_filter(src, FilterKind::lzw_decode(true));
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(dec).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, original);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn test_ascii_hex_encode_roundtrip() {
        let mut store = FileStore::new();
        let original = b"Hello";
        let path = tmp_path("stet_test_hex_encode.bin");
        let path = path.as_str();

        let target = store.open(path, "w").unwrap();
        let enc = store.create_encode_filter(target, FilterKind::ascii_hex_encode());
        store.write_from(enc, original).unwrap();
        store.close(enc).unwrap();

        let src = store.open(path, "r").unwrap();
        let dec = store.create_filter(src, FilterKind::ascii_hex_decode());
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(dec).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, original);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn test_ascii85_encode_roundtrip() {
        let mut store = FileStore::new();
        let original = b"Man sure.";
        let path = tmp_path("stet_test_a85_encode.bin");
        let path = path.as_str();

        let target = store.open(path, "w").unwrap();
        let enc = store.create_encode_filter(target, FilterKind::ascii85_encode());
        store.write_from(enc, original).unwrap();
        store.close(enc).unwrap();

        let src = store.open(path, "r").unwrap();
        let dec = store.create_filter(src, FilterKind::ascii85_decode());
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(dec).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, original);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn test_rle_encode_roundtrip() {
        let mut store = FileStore::new();
        let original = b"AAAAAABCBCBCBC";
        let path = tmp_path("stet_test_rle_encode.bin");
        let path = path.as_str();

        let target = store.open(path, "w").unwrap();
        let enc = store.create_encode_filter(target, FilterKind::run_length_encode());
        store.write_from(enc, original).unwrap();
        store.close(enc).unwrap();

        let src = store.open(path, "r").unwrap();
        let dec = store.create_filter(src, FilterKind::run_length_decode());
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(dec).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, original);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn test_flate_encode_roundtrip() {
        let mut store = FileStore::new();
        let original = b"Hello Flate compression test data!";
        let path = tmp_path("stet_test_flate_encode.bin");
        let path = path.as_str();

        let target = store.open(path, "w").unwrap();
        let enc = store.create_encode_filter(target, FilterKind::flate_encode(1, 1, 1, 8));
        store.write_from(enc, original).unwrap();
        store.close(enc).unwrap();

        let src = store.open(path, "r").unwrap();
        let dec = store.create_filter(src, FilterKind::flate_decode(1, 1, 1, 8));
        let mut result = Vec::new();
        while let Some(b) = store.read_byte(dec).unwrap() {
            result.push(b);
        }
        assert_eq!(&result, original);
        std::fs::remove_file(path).ok();
    }

    // --- JBIG2Decode / JPXDecode tests ---

    /// The image operator reads the bytes it needs and no more, so a filter
    /// it has emptied stays open, until a `restore` as a rule. Each kept its
    /// decoder and last buffer: 43 KB for each small `FlateDecode` image of a
    /// page, and every sample of a `DCTDecode` one.
    #[test]
    fn test_filter_read_to_its_last_byte_holds_nothing() {
        let data = b"the quick brown fox";
        let mut flate = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        flate.write_all(data).unwrap();
        let flate = flate.finish().unwrap();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 90)
            .encode(&[128; 16 * 16], 16, 16, jpeg_encoder::ColorType::Luma)
            .unwrap();
        for (source, kind, len) in [
            (flate, FilterKind::flate_decode(1, 1, 1, 8), data.len()),
            (jpeg, FilterKind::dct_decode(None), 16 * 16),
        ] {
            let mut store = FileStore::new();
            let source = store.create_string_source(source);
            let filter = store.create_filter(source, kind);
            let mut buf = vec![0; len];
            assert_eq!(store.read_into(filter, &mut buf).unwrap(), len);

            let FileHandle::Filter(state) = &store.files[filter.raw_index()].handle else {
                panic!("the filter is still open");
            };
            assert!(matches!(state.kind, FilterKind::Finished));
            assert_eq!(state.output_buf.capacity(), 0);

            // It still answers as an open file at its end does.
            assert_eq!(store.position(filter).unwrap(), len as u64);
            store.putback_bytes(filter, b"x");
            assert_eq!(store.read_byte(filter).unwrap(), Some(b'x'));
            assert_eq!(store.read_byte(filter).unwrap(), None);
            assert!(store.is_open(filter));
        }
    }

    /// A reader that says how much it needs gets the bytes a whole decode
    /// gives, and the rest after them if it reads on. Some encoders put 60000
    /// rows in the header of a JPEG that has fewer, and a page of one took
    /// 2.7 GB to decode.
    #[test]
    fn test_dct_decode_of_the_rows_expected() {
        let (width, rows) = (48u16, 400u16);
        // Colour that changes from pixel to pixel, its chroma stored at half
        // the resolution, so that a row's depends on the next row's.
        let pixels: Vec<u8> = (0..u32::from(width) * u32::from(rows) * 3)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let mut jpeg = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 90);
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_2_2);
        encoder
            .encode(&pixels, width, rows, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let mut placeholder = jpeg.clone();
        stet_graphics::jpeg::patch_jpeg_sof_height(&mut placeholder, 60000);

        for (jpeg, rows_read) in [(jpeg, 100), (placeholder, usize::from(rows))] {
            let whole = stet_graphics::jpeg::decode(&jpeg).unwrap();
            let mut store = FileStore::new();
            let source = store.create_string_source(jpeg);
            let filter = store.create_filter(source, FilterKind::dct_decode(None));
            let mut start = vec![0; rows_read * usize::from(width) * 3];
            store.expect_read(filter, start.len());
            assert_eq!(store.read_into(filter, &mut start).unwrap(), start.len());
            assert!(whole.starts_with(&start));

            let FileHandle::Filter(state) = &store.files[filter.raw_index()].handle else {
                panic!("the filter is still open");
            };
            assert!(state.partly_decoded.is_some(), "it decoded the whole JPEG");

            let rest = store.read_all(filter).unwrap();
            assert!(whole[start.len()..] == rest, "the rest of the JPEG");
            assert_eq!(store.position(filter).unwrap(), whole.len() as u64);
        }
    }

    #[test]
    fn test_jbig2_decode_constructor() {
        let kind = FilterKind::jbig2_decode(None);
        match kind {
            FilterKind::JBIG2Decode {
                decoded: false,
                globals: None,
            } => {}
            _ => panic!("unexpected variant"),
        }
        let kind = FilterKind::jbig2_decode(Some(vec![1, 2, 3]));
        match kind {
            FilterKind::JBIG2Decode {
                decoded: false,
                globals: Some(ref g),
            } if g == &[1, 2, 3] => {}
            _ => panic!("globals not stored"),
        }
    }

    #[test]
    fn test_jpx_decode_constructor() {
        let kind = FilterKind::jpx_decode();
        match kind {
            FilterKind::JPXDecode { decoded: false } => {}
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn test_jbig2_decode_malformed_returns_ioerror() {
        // Random bytes that don't form a valid JBIG2 stream — the
        // decoder must surface the failure as an io::Error rather than
        // panicking. We don't assert the exact error string; just that
        // reading the filter produces an Err.
        let mut store = FileStore::new();
        let src = store.create_string_source(b"not a jbig2 stream".to_vec());
        let filt = store.create_filter(src, FilterKind::jbig2_decode(None));
        assert!(store.read_byte(filt).is_err());
    }

    #[test]
    fn test_jpx_decode_malformed_returns_ioerror() {
        let mut store = FileStore::new();
        let src = store.create_string_source(b"not a jpeg2000 stream".to_vec());
        let filt = store.create_filter(src, FilterKind::jpx_decode());
        assert!(store.read_byte(filt).is_err());
    }

    /// A JPEG stream that stops before its end-of-image marker still decodes.
    ///
    /// `pdftops` emits these — the writer stops at the PDF stream's declared
    /// length and the two marker bytes never make it out. Without the missing
    /// marker supplied, the decoder runs off the end of the entropy data and
    /// the whole job dies with `ioerror` in `image`.
    #[test]
    fn test_dct_decode_without_eoi_marker() {
        let pixels: Vec<u8> = (0..16 * 16 * 3).map(|i| (i % 251) as u8).collect();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 80)
            .encode(&pixels, 16, 16, jpeg_encoder::ColorType::Rgb)
            .expect("encode");
        assert!(jpeg.ends_with(&[0xFF, 0xD9]));
        jpeg.truncate(jpeg.len() - 2);

        let mut store = FileStore::new();
        let src = store.create_string_source(jpeg);
        let filt = store.create_filter(src, FilterKind::dct_decode(None));
        let mut out = vec![0u8; 16 * 16 * 3];
        let n = store.read_into(filt, &mut out).expect("decode");
        assert_eq!(n, 16 * 16 * 3);
    }
}
