// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! CLI entry point: file input or interactive REPL.

use std::io::Write;
use std::path::PathBuf;

use stet_core::context::Context;
use stet_core::eps::{content_is_epsf, read_eps_bounding_box, strip_dos_eps_header};
use stet_core::file_access::{Access, FileAccess, FilePermits};
use stet_engine::eval::{parse_and_exec, parse_and_exec_file};
use stet_graphics::icc::{BpcMode, IccCacheOptions};
use stet_graphics::rendering_intent::RenderingIntent;
use stet_ops::build_system_dict;
use stet_pdf::PdfDevice;
use stet_pdf_reader::{PageArea, PdfDocument};
use stet_render::SkiaDevice;

/// CLI-level ICC configuration: aggregates `--no-icc`, `--output-profile`,
/// `--cmyk-profile`, and `--bpc` into a single value passed through the
/// rendering modes. Cheap to clone.
#[derive(Clone, Default)]
struct IccCliConfig {
    no_icc: bool,
    output_profile_path: Option<String>,
    cmyk_profile_path: Option<String>,
    bpc_mode: BpcMode,
    /// When true, prefer the PDF's embedded `/OutputIntents[].DestOutputProfile`
    /// over the system-default CMYK profile (unless `--cmyk-profile` is also
    /// set, which always wins). Off by default because it changes the sRGB
    /// output for every CMYK pixel and can expose CMYK-math drift that the
    /// GS default profile happens to mask.
    use_output_intent: bool,
    /// `--default-intent`: the rendering intent pages start with, for
    /// PostScript and PDF alike. Content that selects an intent still wins.
    default_intent: RenderingIntent,
}

impl IccCliConfig {
    /// The black-point compensation colours are converted with: `--bpc`,
    /// or off under `--no-icc`. Every cache a front end builds takes it from
    /// here — the one display lists are built with and the viewer's
    /// render-time one — so the two cannot disagree.
    fn effective_bpc_mode(&self) -> BpcMode {
        if self.no_icc {
            BpcMode::Off
        } else {
            self.bpc_mode
        }
    }

    /// Resolved source CMYK profile path: `--cmyk-profile` wins over
    /// `--output-profile` when both are given. Used as the "source CMYK"
    /// override; `--output-profile` continues to control PDF embedding bytes
    /// independently.
    fn source_cmyk_path(&self) -> Option<&str> {
        self.cmyk_profile_path
            .as_deref()
            .or(self.output_profile_path.as_deref())
    }
}

/// A `Write` implementation that writes to a shared `Vec<u8>` behind a mutex.
struct SharedWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

mod inspect;
mod text;

fn main() {
    // winit's Wayland backend (0.30+) doesn't support drag-and-drop.
    // Force X11 backend (via XWayland) by hiding WAYLAND_DISPLAY so winit
    // falls back to X11 where XDnD file drops work.
    #[cfg(target_os = "linux")]
    if std::env::var("WAYLAND_DISPLAY").is_ok() && std::env::var("DISPLAY").is_ok() {
        // SAFETY: called at program start before any other threads exist.
        unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
    }

    let args: Vec<String> = std::env::args().collect();

    // Top-level `--help` / `--version` short-circuit. Match early so neither
    // gets treated as a file path by the fall-through arm of the main flag
    // parser (the parser's `_ =>` silently pushes unrecognised tokens onto
    // `file_args`, which previously caused `stet --help` to error with
    // "cannot read '--help'").
    if let Some(arg1) = args.get(1).map(String::as_str) {
        match arg1 {
            "--help" | "-h" | "-?" => {
                print_help();
                std::process::exit(0);
            }
            "--version" | "-V" => {
                println!("stet {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            _ => {}
        }
    }

    // `stet inspect <file.pdf> [--password <pw>]` — print PDF structure.
    // Dispatch before the main render-flag parser so `inspect` can take its
    // own narrow flag set.
    if args.get(1).map(String::as_str) == Some("inspect") {
        std::process::exit(run_inspect_subcommand(&args[2..]));
    }
    // `stet text <file>` — print the text a file shows. Its own flags, too.
    if args.get(1).map(String::as_str) == Some("text") {
        std::process::exit(run_text_subcommand(&args[2..]));
    }

    // Parse flags
    let mut dpi: Option<f64> = None;
    let mut threads: Option<usize> = None;
    let mut device_name: Option<String> = None;
    let mut no_icc = false;
    let mut no_aa = false;
    let mut transparent = false;
    let mut page_area: Option<PageArea> = None;
    let mut box_snap = false;
    let mut output_profile_path: Option<String> = None;
    let mut cmyk_profile_path: Option<String> = None;
    let mut bpc_mode = BpcMode::Auto;
    let mut default_intent = RenderingIntent::RelativeColorimetric;
    let mut default_intent_explicit = false;
    let mut bpc_explicit = false;
    // Default: honour the PDF's declared OutputIntent as the CMYK→sRGB
    // source profile. Matches Acrobat's behaviour for PDF/X files and
    // eliminates profile-approximation artefacts on GWG swatches (e.g.
    // the near-invisible Hue/Sat/Color X on 16.2). `--no-output-intent`
    // reverts to the system CMYK profile for comparison renders.
    let mut use_output_intent = true;
    let mut pages_spec: Option<String> = None;
    // No timeout by default: PostScript is Turing-complete and plenty of
    // legitimate jobs run for minutes. `--timeout` is for untrusted input.
    let mut timeout_secs: Option<f64> = None;
    // Ceiling on PostScript VM. `None` keeps Context's own default, which is
    // generous rather than absent — see `Context::max_local_vm`.
    let mut max_vm_mb: Option<u64> = None;
    // Largest page side a file may declare. `None` keeps Context's default,
    // 14400 pt — see `Context::max_page_size_points`.
    let mut max_page_size_points: Option<f64> = None;
    // `--safer` and the `--permit-…` flags: what PostScript's file
    // operators reach. Full by default, as before.
    let mut file_access = FileAccess::Full;
    let mut file_permits = FilePermits::new();
    let mut password: Option<String> = None;
    let mut target_width: Option<u32> = None;
    let mut target_height: Option<u32> = None;
    let mut page_size: Option<(f64, f64)> = None;
    let mut output_arg: Option<String> = None;
    let mut file_args: Vec<String> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if let Some(taken) =
            file_access_flag(args.as_slice(), i, &mut file_access, &mut file_permits)
        {
            i += taken;
            continue;
        }
        match args[i].as_str() {
            "--page" => {
                if i + 1 < args.len() {
                    page_size = Some(parse_page_size(&args[i + 1]).unwrap_or_else(|e| {
                        eprintln!("Error: {}", e);
                        std::process::exit(1);
                    }));
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --page requires a value (e.g. 'a4' or '620x1000')");
                    std::process::exit(1);
                }
            }
            "--dpi" => {
                if i + 1 < args.len() {
                    dpi = Some(args[i + 1].parse().unwrap_or_else(|_| {
                        eprintln!("Error: invalid DPI value '{}'", args[i + 1]);
                        std::process::exit(1);
                    }));
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --dpi requires a value");
                    std::process::exit(1);
                }
            }
            "--threads" => {
                if i + 1 < args.len() {
                    let n: usize = args[i + 1].parse().unwrap_or_else(|_| {
                        eprintln!("Error: invalid thread count '{}'", args[i + 1]);
                        std::process::exit(1);
                    });
                    if n == 0 {
                        eprintln!("Error: --threads must be at least 1");
                        std::process::exit(1);
                    }
                    threads = Some(n);
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --threads requires a value");
                    std::process::exit(1);
                }
            }
            "--device" => {
                if i + 1 < args.len() {
                    device_name = Some(args[i + 1].clone());
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --device requires a value");
                    std::process::exit(1);
                }
            }
            "--no-icc" => {
                no_icc = true;
                i += 1;
                continue;
            }
            "--use-output-intent" => {
                // Kept for backward compat; OutputIntent is on by default now.
                use_output_intent = true;
                i += 1;
                continue;
            }
            "--no-output-intent" => {
                use_output_intent = false;
                i += 1;
                continue;
            }
            "--no-aa" => {
                no_aa = true;
                i += 1;
                continue;
            }
            "--transparent" => {
                transparent = true;
                i += 1;
                continue;
            }
            "--box-snap" => {
                box_snap = true;
                i += 1;
                continue;
            }
            "--box" => {
                if i + 1 < args.len() {
                    page_area = Some(parse_box_spec(&args[i + 1]).unwrap_or_else(|e| {
                        eprintln!("Error: invalid --box value '{}': {}", args[i + 1], e);
                        std::process::exit(1);
                    }));
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --box requires a box name or llx,lly,urx,ury");
                    std::process::exit(1);
                }
            }
            "--output-profile" => {
                if i + 1 < args.len() {
                    output_profile_path = Some(args[i + 1].clone());
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --output-profile requires a path");
                    std::process::exit(1);
                }
            }
            "--cmyk-profile" => {
                if i + 1 < args.len() {
                    cmyk_profile_path = Some(args[i + 1].clone());
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --cmyk-profile requires a path");
                    std::process::exit(1);
                }
            }
            "--bpc" => {
                if i + 1 < args.len() {
                    bpc_mode = match args[i + 1].as_str() {
                        "on" => BpcMode::On,
                        "off" => BpcMode::Off,
                        "auto" => BpcMode::Auto,
                        other => {
                            eprintln!(
                                "Error: --bpc must be one of: on, off, auto (got '{}')",
                                other
                            );
                            std::process::exit(1);
                        }
                    };
                    bpc_explicit = true;
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --bpc requires a value (on|off|auto)");
                    std::process::exit(1);
                }
            }
            "--default-intent" => {
                if i + 1 < args.len() {
                    default_intent = match args[i + 1].as_str() {
                        "relative" => RenderingIntent::RelativeColorimetric,
                        "perceptual" => RenderingIntent::Perceptual,
                        "saturation" => RenderingIntent::Saturation,
                        "absolute" => RenderingIntent::AbsoluteColorimetric,
                        other => {
                            eprintln!(
                                "Error: --default-intent must be one of: relative, perceptual, \
                                 saturation, absolute (got '{}')",
                                other
                            );
                            std::process::exit(1);
                        }
                    };
                    default_intent_explicit = true;
                    i += 2;
                    continue;
                } else {
                    eprintln!(
                        "Error: --default-intent requires a value \
                         (relative|perceptual|saturation|absolute)"
                    );
                    std::process::exit(1);
                }
            }
            "--max-vm" => {
                if i + 1 < args.len() {
                    match args[i + 1].parse::<u64>() {
                        Ok(mb) if mb > 0 => {
                            max_vm_mb = Some(mb);
                            i += 2;
                            continue;
                        }
                        _ => {
                            eprintln!("Error: --max-vm requires a positive size in megabytes");
                            std::process::exit(1);
                        }
                    }
                } else {
                    eprintln!("Error: --max-vm requires a value in megabytes");
                    std::process::exit(1);
                }
            }
            "--max-page-size" => {
                if i + 1 < args.len() {
                    // `f64` parsing takes "inf", which lifts the limit.
                    match args[i + 1].parse::<f64>() {
                        Ok(points) if points > 0.0 => {
                            max_page_size_points = Some(points);
                            i += 2;
                            continue;
                        }
                        _ => {
                            eprintln!(
                                "Error: --max-page-size requires a positive size in points, \
                                 or inf for no limit"
                            );
                            std::process::exit(1);
                        }
                    }
                } else {
                    eprintln!("Error: --max-page-size requires a value in points");
                    std::process::exit(1);
                }
            }
            "--timeout" => {
                if i + 1 < args.len() {
                    match args[i + 1].parse::<f64>() {
                        Ok(secs) if secs > 0.0 && secs.is_finite() => {
                            timeout_secs = Some(secs);
                            i += 2;
                            continue;
                        }
                        _ => {
                            eprintln!("Error: --timeout requires a positive number of seconds");
                            std::process::exit(1);
                        }
                    }
                } else {
                    eprintln!("Error: --timeout requires a value in seconds");
                    std::process::exit(1);
                }
            }
            "--pages" => {
                if i + 1 < args.len() {
                    pages_spec = Some(args[i + 1].clone());
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --pages requires a value (e.g., 1-5, 3, 1-3,7,10-12)");
                    std::process::exit(1);
                }
            }
            "--password" => {
                if i + 1 < args.len() {
                    password = Some(args[i + 1].clone());
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --password requires a value");
                    std::process::exit(1);
                }
            }
            "-o" | "--output" => {
                if i + 1 < args.len() {
                    if output_arg.is_some() {
                        eprintln!("Error: --output given more than once");
                        std::process::exit(1);
                    }
                    output_arg = Some(args[i + 1].clone());
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --output requires a path");
                    std::process::exit(1);
                }
            }
            "--width" => {
                if i + 1 < args.len() {
                    target_width = Some(args[i + 1].parse().unwrap_or_else(|_| {
                        eprintln!("Error: invalid --width value '{}'", args[i + 1]);
                        std::process::exit(1);
                    }));
                    if target_width == Some(0) {
                        eprintln!("Error: --width must be at least 1");
                        std::process::exit(1);
                    }
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --width requires a pixel value");
                    std::process::exit(1);
                }
            }
            "--height" => {
                if i + 1 < args.len() {
                    target_height = Some(args[i + 1].parse().unwrap_or_else(|_| {
                        eprintln!("Error: invalid --height value '{}'", args[i + 1]);
                        std::process::exit(1);
                    }));
                    if target_height == Some(0) {
                        eprintln!("Error: --height must be at least 1");
                        std::process::exit(1);
                    }
                    i += 2;
                    continue;
                } else {
                    eprintln!("Error: --height requires a pixel value");
                    std::process::exit(1);
                }
            }
            _ => {}
        }
        file_args.push(args[i].clone());
        i += 1;
    }

    if no_icc && cmyk_profile_path.is_some() {
        eprintln!("Error: --cmyk-profile cannot be combined with --no-icc");
        std::process::exit(1);
    }
    if no_icc && bpc_explicit {
        eprintln!("Error: --bpc cannot be combined with --no-icc");
        std::process::exit(1);
    }
    if no_icc && default_intent_explicit {
        eprintln!("Error: --default-intent cannot be combined with --no-icc");
        std::process::exit(1);
    }
    if (target_width.is_some() || target_height.is_some()) && dpi.is_some() {
        eprintln!("Error: --width/--height cannot be combined with --dpi");
        std::process::exit(1);
    }

    // Parse and validate `--output` before anything is rendered, so a typo in
    // the template is reported at the command line rather than at the first
    // `showpage` with pages already on disk.
    let output_template = output_arg.as_deref().map(|raw| {
        if raw == "-" {
            eprintln!(
                "Error: --output '-' (write to stdout) is not supported yet; \
give a file path"
            );
            std::process::exit(1);
        }
        stet_core::output_template::OutputTemplate::parse(raw).unwrap_or_else(|e| {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        })
    });
    if output_template.is_some() && file_args.len() > 1 {
        eprintln!(
            "Error: --output takes a single input file (got {}); \
run stet once per file",
            file_args.len()
        );
        std::process::exit(1);
    }

    let _ = bpc_explicit; // already consumed by the conflict check above
    let icc_cfg = IccCliConfig {
        no_icc,
        output_profile_path,
        cmyk_profile_path,
        bpc_mode,
        use_output_intent,
        default_intent,
    };

    // Determine the output device. With the viewer compiled in, it is the
    // default with or without files: a bare `stet` runs the REPL on the
    // interpreter thread and opens the viewer window at the first
    // `showpage` (`run_viewer_mode` waits for a page before creating it),
    // so a session that never draws anything never opens a window.
    // `--output` names a file to write, which the viewer never does, so it
    // selects png instead — the device a headless build defaults to anyway.
    let device = device_name.unwrap_or_else(|| {
        if cfg!(feature = "viewer") && output_template.is_none() {
            "viewer".to_string()
        } else {
            "png".to_string()
        }
    });

    // Configure rayon thread pool. Viewer uses 75% of cores (no PNG bottleneck);
    // other modes cap at 8 (sequential PNG writing limits additional core benefit).
    // --threads overrides either default.
    let default_pool_size = if device == "viewer" {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(8);
        (cpus * 3 / 4).max(1)
    } else {
        8
    };
    let pool_size = threads.unwrap_or(default_pool_size);
    rayon::ThreadPoolBuilder::new()
        .num_threads(pool_size)
        .build_global()
        .unwrap_or_else(|e| {
            eprintln!("Error: failed to set thread count: {}", e);
            std::process::exit(1);
        });

    // Parse --pages spec into a filter set
    let page_filter = pages_spec.map(|spec| {
        parse_page_ranges(&spec).unwrap_or_else(|e| {
            eprintln!("Error: {}", e);
            eprintln!("Expected format: 1-5, 3, 1-3,7,10-12");
            std::process::exit(1);
        })
    });

    // `--page` sets the PostScript page device; a PDF carries its own page
    // sizes, and `--width`/`--height` are the PDF-side scaling knobs.
    if page_size.is_some() && !file_args.is_empty() && file_args.iter().all(|f| is_pdf_file(f)) {
        eprintln!(
            "Error: --page applies to PostScript/EPS input; PDF pages carry their own \
size (use --width/--height to scale PDF output)"
        );
        std::process::exit(1);
    }
    if page_size.is_some() && (target_width.is_some() || target_height.is_some()) {
        eprintln!("Error: --page cannot be combined with --width/--height");
        std::process::exit(1);
    }

    // `--output` names a file; devices that write none have nothing to name.
    if output_template.is_some() && matches!(device.as_str(), "viewer" | "null") {
        eprintln!(
            "Error: --output does not apply to --device {} (it writes no file)",
            device
        );
        std::process::exit(1);
    }
    if output_template.is_some() && file_args.is_empty() {
        eprintln!("Error: --output requires an input file");
        std::process::exit(1);
    }
    // PDF output is a single file containing every page, so there is no page
    // number for a `%d` to stand for.
    if device == "pdf"
        && let Some(t) = output_template.as_ref()
        && t.has_page_token()
    {
        eprintln!(
            "Error: --output '{}' has a '%d' page-number token, but --device pdf \
writes all pages to one file",
            t.raw()
        );
        std::process::exit(1);
    }

    if (target_width.is_some() || target_height.is_some())
        && !matches!(device.as_str(), "png" | "viewport-png")
    {
        eprintln!(
            "Error: --width/--height is only supported for --device png (got '{}')",
            device
        );
        std::process::exit(1);
    }

    if transparent && device != "png" {
        eprintln!(
            "Error: --transparent is only supported for --device png (got '{}')",
            device
        );
        std::process::exit(1);
    }

    // `--box` picks an area of a PDF page; PostScript has no page boxes.
    if page_area.is_some() {
        if !matches!(device.as_str(), "png" | "viewport-png" | "pdf") {
            eprintln!(
                "Error: --box is only supported for --device png and --device pdf (got '{}')",
                device
            );
            std::process::exit(1);
        }
        if file_args.is_empty() || !file_args.iter().all(|f| is_pdf_file(f)) {
            eprintln!("Error: --box applies to PDF input only");
            std::process::exit(1);
        }
    }
    // `--box-snap` moves the area onto the page's pixel grid, which only a
    // raster output at a known resolution has.
    if box_snap {
        if page_area.is_none() {
            eprintln!("Error: --box-snap requires --box");
            std::process::exit(1);
        }
        if !matches!(device.as_str(), "png" | "viewport-png") {
            eprintln!(
                "Error: --box-snap is only supported for --device png (got '{}')",
                device
            );
            std::process::exit(1);
        }
        if target_width.is_some() || target_height.is_some() {
            eprintln!("Error: --box-snap cannot be combined with --width/--height");
            std::process::exit(1);
        }
    }

    let limits = JobLimits {
        timeout_secs,
        max_vm_mb,
        max_page_size_points,
        file_access,
        file_permits,
    };

    match device.as_str() {
        "png" => {
            run_png_mode(
                dpi,
                file_args,
                &icc_cfg,
                no_aa,
                transparent,
                page_area,
                box_snap,
                page_filter,
                false,
                password.as_deref(),
                target_width,
                target_height,
                page_size,
                &limits,
                output_template,
            );
        }
        "viewport-png" => {
            // Audit path: renders through the viewport pipeline instead of
            // the banded page pipeline. Used by the visual test runner to
            // exercise the viewer's render path against the same baselines.
            run_png_mode(
                dpi,
                file_args,
                &icc_cfg,
                no_aa,
                false,
                page_area,
                box_snap,
                page_filter,
                true,
                password.as_deref(),
                target_width,
                target_height,
                page_size,
                &limits,
                output_template,
            );
        }
        "pdf" => {
            // All-PDF inputs → fast path that bypasses the PS interpreter
            // entirely (PdfDocument → DisplayList → PdfDevice). All-PS
            // inputs → the existing pdfmark-driven path. A mix is rejected
            // because the two pipelines aren't composable in one output.
            let any_pdf = file_args.iter().any(|f| is_pdf_file(f));
            let all_pdf = !file_args.is_empty() && file_args.iter().all(|f| is_pdf_file(f));
            if any_pdf && !all_pdf {
                eprintln!(
                    "Error: --device pdf requires either all-PostScript or all-PDF inputs, not a mix"
                );
                std::process::exit(1);
            }
            if all_pdf {
                run_pdf_input_pdf(
                    &file_args,
                    &icc_cfg,
                    &page_filter,
                    password.as_deref(),
                    output_template.as_ref(),
                    page_area,
                );
            } else {
                // PS input → PDF output. --password does not apply here.
                let _ = &password;
                run_pdf_mode(
                    dpi,
                    file_args,
                    &icc_cfg,
                    no_aa,
                    page_filter,
                    page_size,
                    &limits,
                    output_template,
                );
            }
        }
        "null" => {
            run_null_mode(
                dpi,
                file_args,
                &icc_cfg,
                no_aa,
                page_filter,
                page_size,
                &limits,
            );
        }
        #[cfg(feature = "viewer")]
        "viewer" => run_viewer_mode(
            dpi,
            file_args,
            &icc_cfg,
            no_aa,
            page_filter,
            password,
            page_size,
            &limits,
        ),
        #[cfg(not(feature = "viewer"))]
        "viewer" => {
            eprintln!("Error: viewer not available (built without 'viewer' feature)");
            std::process::exit(1);
        }
        other => {
            eprintln!("Error: unknown device '{}'", other);
            eprintln!("Available devices: png, viewport-png, pdf, null, viewer");
            std::process::exit(1);
        }
    }
}

/// Run in PNG output mode. When `use_viewport` is true, rendering is routed
/// through the viewport pipeline (same code path the interactive viewer
/// uses) instead of the banded full-page pipeline — this is the audit mode
/// behind `--device viewport-png`.
#[expect(clippy::too_many_arguments)]
fn run_png_mode(
    dpi_override: Option<f64>,
    file_args: Vec<String>,
    icc_cfg: &IccCliConfig,
    no_aa: bool,
    transparent: bool,
    page_area: Option<PageArea>,
    box_snap: bool,
    page_filter: Option<std::collections::HashSet<i32>>,
    use_viewport: bool,
    password: Option<&str>,
    target_width: Option<u32>,
    target_height: Option<u32>,
    page_size: Option<(f64, f64)>,
    limits: &JobLimits,
    output_template: Option<stet_core::output_template::OutputTemplate>,
) {
    // Check if all files are PDFs — use fast path (no PS interpreter needed)
    if !file_args.is_empty() && file_args.iter().all(|f| is_pdf_file(f)) {
        let dpi = dpi_override.unwrap_or(300.0);
        run_pdf_input_png(
            dpi,
            &file_args,
            &page_filter,
            no_aa,
            transparent,
            page_area,
            box_snap,
            use_viewport,
            icc_cfg,
            password,
            target_width,
            target_height,
            output_template.as_ref(),
        );
        return;
    }

    if target_width.is_some() || target_height.is_some() {
        eprintln!(
            "Error: --width/--height is not yet supported for PostScript input — use --dpi for now"
        );
        std::process::exit(1);
    }

    let mut ctx = create_context(icc_cfg, limits);
    ctx.page_filter = page_filter;
    ctx.output_template = output_template;

    // Register device factory (before setpagedevice)
    let cmyk_bytes = ctx.icc_cache.system_cmyk_bytes().cloned();
    let bpc_mode = ctx.icc_cache.bpc_mode();
    ctx.device_factory = Some(Box::new(move |w, h| {
        let mut dev = SkiaDevice::new(w, h);
        if let Some(ref bytes) = cmyk_bytes {
            dev.set_system_cmyk_bytes(bytes.clone());
        }
        dev.set_bpc_mode(bpc_mode);
        dev.set_no_aa(no_aa);
        dev.set_page_background(page_background(transparent));
        dev.set_use_viewport_path(use_viewport);
        Box::new(dev)
    }));

    if !file_args.is_empty() {
        run_file_jobs(
            &mut ctx,
            dpi_override,
            &file_args,
            "png",
            page_size,
            None,
            None,
        );
    } else {
        run_repl(&mut ctx);
    }
}

/// Build a `%03d` form of a path, for the "use a template like this" hint.
fn suggest_page_template(path: &str) -> String {
    match stet_core::output_template::split_extension(path) {
        Some((stem, ext)) => format!("{}-%03d{}", stem, ext),
        None => format!("{}-%03d", path),
    }
}

/// Run in PDF output mode — vector PDF output.
// One parameter per CLI option, matching run_png_mode above.
#[expect(clippy::too_many_arguments)]
fn run_pdf_mode(
    dpi_override: Option<f64>,
    file_args: Vec<String>,
    icc_cfg: &IccCliConfig,
    _no_aa: bool,
    page_filter: Option<std::collections::HashSet<i32>>,
    page_size: Option<(f64, f64)>,
    limits: &JobLimits,
    output_template: Option<stet_core::output_template::OutputTemplate>,
) {
    let mut ctx = create_context(icc_cfg, limits);
    ctx.page_filter = page_filter;
    let dpi_val = dpi_override.unwrap_or(300.0);

    // PDF output is one file for the whole job, so an explicit `--output`
    // pins the device's path directly rather than being rederived per page
    // from the name `showpage` passes down.
    let pinned_output = output_template.as_ref().map(|t| t.raw().to_string());
    ctx.output_template = output_template;
    ctx.device_factory = Some(Box::new(move |w, h| {
        let mut dev = PdfDevice::new(w, h, dpi_val);
        if let Some(ref path) = pinned_output {
            dev.set_output_path(path.clone());
        }
        Box::new(dev)
    }));

    // PDF output: enable pdfmark + distiller-params so prologues see a
    // Distiller-equivalent host. Screen-rendering modes deliberately
    // leave these undefined.
    stet_ops::register_pdf_authoring_ops(&mut ctx);

    if !file_args.is_empty() {
        run_file_jobs(
            &mut ctx,
            dpi_override,
            &file_args,
            "pdf",
            page_size,
            None,
            None,
        );
    } else {
        eprintln!("Error: PDF device requires input files");
        std::process::exit(1);
    }
}

/// Run in null device mode — no rendering output, no user interaction.
///
/// Useful for running test suites and scripts that don't produce pages.
fn run_null_mode(
    dpi_override: Option<f64>,
    file_args: Vec<String>,
    icc_cfg: &IccCliConfig,
    _no_aa: bool,
    page_filter: Option<std::collections::HashSet<i32>>,
    page_size: Option<(f64, f64)>,
    limits: &JobLimits,
) {
    use stet_core::device::NullDevice;

    let mut ctx = create_context(icc_cfg, limits);
    ctx.page_filter = page_filter;
    ctx.device_factory = Some(Box::new(|w, h| Box::new(NullDevice::new(w, h))));

    if !file_args.is_empty() {
        run_file_jobs(
            &mut ctx,
            dpi_override,
            &file_args,
            "null",
            page_size,
            None,
            None,
        );
    } else {
        run_repl(&mut ctx);
    }
}

/// Run in viewer mode — interpreter on background thread, viewer on main thread.
///
/// The interpreter uses NullDevice (no rendering) and sends display lists to
/// the viewer via channels. The viewer renders visible viewport regions on
/// demand using `render_region()`.
#[cfg(feature = "viewer")]
// One parameter per CLI option, matching run_png_mode above.
#[expect(clippy::too_many_arguments)]
fn run_viewer_mode(
    dpi_override: Option<f64>,
    file_args: Vec<String>,
    icc_cfg: &IccCliConfig,
    no_aa: bool,
    page_filter: Option<std::collections::HashSet<i32>>,
    cli_password: Option<String>,
    page_size: Option<(f64, f64)>,
    limits: &JobLimits,
) {
    use stet_core::device::NullDevice;

    // Get CMYK profile bytes for ICC-aware viewer rendering.
    // --cmyk-profile takes precedence over --output-profile when both are set.
    let system_cmyk_bytes = if !icc_cfg.no_icc {
        if let Some(path) = icc_cfg.source_cmyk_path() {
            std::fs::read(path).ok().map(std::sync::Arc::new)
        } else {
            // The profile the interpreter's cache gets (`build_icc_cache`),
            // so that the viewer renders with the one the page was made with.
            let mut cache = stet_graphics::icc::IccCache::new();
            let system = stet_graphics::icc::find_system_cmyk_profile_bytes();
            load_default_cmyk_profile(&mut cache, system.as_deref().map(Vec::as_slice));
            cache.system_cmyk_bytes().cloned()
        }
    } else {
        None
    };

    let (
        interp_end,
        viewer_end,
        dl_sender,
        advance_rx,
        file_drop_rx,
        interrupt_flag,
        password_response_rx,
    ) = stet_viewer::create_channels();
    let first_file = file_args.first().cloned();

    // Determine page size for the first file so the window is created at the
    // correct aspect ratio. On Wayland the compositor centers the window at
    // creation time and ignores later repositioning, so getting this right
    // upfront is essential.
    let first_page_size = first_file.as_deref().and_then(|path| {
        let lower = path.to_lowercase();
        if lower.ends_with(".eps") || lower.ends_with(".epsf") {
            let data = std::fs::read(path).ok()?;
            let ps_data = strip_dos_eps_header(&data);
            let (llx, lly, urx, ury) = read_eps_bounding_box(ps_data)?;
            let w = urx - llx;
            let h = ury - lly;
            if w > 0.0 && h > 0.0 {
                Some((w, h))
            } else {
                None
            }
        } else {
            None // PS files use default US Letter
        }
    });

    // Spawn relay thread: converts raw display list tuples from Context's
    // sender into PageReady messages for the viewer. Runs concurrently with
    // interpretation so pages appear in the viewer as they're produced.
    // A clone of `page_sender` also goes to the interpreter thread so it
    // can post `PasswordRequired` prompts for encrypted PDFs directly.
    let page_sender = interp_end.page_sender;
    let page_sender_for_interp = page_sender.clone();
    let dl_receiver = interp_end.dl_receiver;
    std::thread::spawn(move || {
        let mut page_num = 1u32;
        while let Ok((dl, dpi, w, h, cmyk_bytes, cmyk_proofing)) = dl_receiver.recv() {
            // Sentinel: zero dimensions = control message
            if w == 0 && h == 0 {
                if dpi < 0.0 {
                    // JobDone sentinel
                    let _ = page_sender.send(stet_viewer::ViewerMsg::JobDone);
                } else {
                    // NewJob sentinel
                    let _ = page_sender.send(stet_viewer::ViewerMsg::NewJob);
                    page_num = 1;
                }
                continue;
            }
            let _ = page_sender.send(stet_viewer::ViewerMsg::Page(stet_viewer::PageReady {
                display_list: dl,
                width: w,
                height: h,
                dpi,
                page_num,
                cmyk_bytes,
                cmyk_proofing,
            }));
            page_num += 1;
        }
        // dl_sender dropped (interpreter done) → loop ends → page_sender drops
        // → viewer sees Disconnected
    });

    // Spawn interpreter thread
    let _screen_info_receiver = interp_end.screen_info_receiver;
    let icc_cfg_thread = icc_cfg.clone();
    let limits_thread = limits.clone();
    let interrupt_flag_thread = interrupt_flag.clone();
    let password_response_rx_thread = password_response_rx;
    let page_sender_thread = page_sender_for_interp;
    let cli_password_thread = cli_password;
    std::thread::spawn(move || {
        let mut ctx = create_context(&icc_cfg_thread, &limits_thread);
        ctx.page_filter = page_filter;
        ctx.interrupt_flag = Some(interrupt_flag_thread.clone());

        // Set display_list_sender for incremental delivery at each showpage
        ctx.display_list_sender = Some(dl_sender);

        // NullDevice: no-op rendering — display list capture is the output
        ctx.device_factory = Some(Box::new(|w, h| Box::new(NullDevice::new(w, h))));

        if file_args.is_empty() {
            // REPL mode with viewer: install a default device, run the REPL,
            // and send display lists to the viewer as showpage is called.
            install_device(&mut ctx, dpi_override, "png");
            run_repl(&mut ctx);

            // REPL done — signal JobDone, then accept dropped files
            if let Some(ref sender) = ctx.display_list_sender {
                let _ = sender.send((
                    stet_graphics::display_list::DisplayList::new(),
                    -1.0,
                    0,
                    0,
                    None,
                    false,
                ));
            }
        } else {
            // Process initial CLI files: PDF files go direct, PS/EPS through interpreter
            let ps_files: Vec<String> = file_args
                .iter()
                .filter(|f| !is_pdf_file(f))
                .cloned()
                .collect();
            let pdf_files: Vec<String> = file_args
                .iter()
                .filter(|f| is_pdf_file(f))
                .cloned()
                .collect();

            // Render PDF files first (no interpreter needed)
            for (i, path) in pdf_files.iter().enumerate() {
                if (i > 0 || !ps_files.is_empty())
                    && let Some(ref sender) = ctx.display_list_sender
                {
                    let _ = sender.send((
                        stet_graphics::display_list::DisplayList::new(),
                        0.0,
                        0,
                        0,
                        None,
                        false,
                    ));
                }
                if let Some(ref sender) = ctx.display_list_sender {
                    render_dropped_pdf(
                        path,
                        dpi_override,
                        sender,
                        &ctx.icc_cache,
                        &icc_cfg_thread,
                        &interrupt_flag_thread,
                        Some(&page_sender_thread),
                        Some(&password_response_rx_thread),
                        cli_password_thread.as_deref(),
                    );
                }
            }

            // Render PS/EPS files through interpreter
            if !ps_files.is_empty() {
                if !pdf_files.is_empty()
                    && let Some(ref sender) = ctx.display_list_sender
                {
                    let _ = sender.send((
                        stet_graphics::display_list::DisplayList::new(),
                        0.0,
                        0,
                        0,
                        None,
                        false,
                    ));
                }
                run_file_jobs_viewer(&mut ctx, dpi_override, &ps_files, page_size, advance_rx);
            }

            // CLI files done — send final JobDone
            if let Some(ref sender) = ctx.display_list_sender {
                let _ = sender.send((
                    stet_graphics::display_list::DisplayList::new(),
                    -1.0,
                    0,
                    0,
                    None,
                    false,
                ));
            }
        }

        // Wait for dropped files (works for both REPL and file-based paths)
        // Use the explicit --dpi override if given; otherwise let the viewer
        // OutputDevice resource supply its default (300 DPI).  Don't inherit
        // from the post-restore page device — that reverts to 72 and would
        // override the resource's own HWResolution.
        let established_dpi = dpi_override;

        while let Ok(mut path) = file_drop_rx.recv() {
            loop {
                // Drain any additional paths queued while we were blocked or
                // parsing — only the most recent drop matters.
                while let Ok(newer) = file_drop_rx.try_recv() {
                    path = newer;
                }

                // Clear the interrupt flag now that we've picked up the
                // latest path. Any *further* drops during parsing will set
                // it again and abort the job.
                interrupt_flag_thread.store(false, std::sync::atomic::Ordering::Relaxed);

                let sender = match ctx.display_list_sender {
                    Some(ref s) => s.clone(),
                    None => return,
                };

                // Signal new job so viewer clears old pages
                let _ = sender.send((
                    stet_graphics::display_list::DisplayList::new(),
                    0.0,
                    0,
                    0,
                    None,
                    false,
                ));

                if is_pdf_file(&path) {
                    render_dropped_pdf(
                        &path,
                        established_dpi,
                        &sender,
                        &ctx.icc_cache,
                        &icc_cfg_thread,
                        &interrupt_flag_thread,
                        Some(&page_sender_thread),
                        Some(&password_response_rx_thread),
                        None,
                    );
                } else {
                    run_file_jobs(
                        &mut ctx,
                        established_dpi,
                        &[path.clone()],
                        "viewer",
                        page_size,
                        None,
                        None,
                    );
                }

                // Signal job done
                let _ = sender.send((
                    stet_graphics::display_list::DisplayList::new(),
                    -1.0,
                    0,
                    0,
                    None,
                    false,
                ));

                // If the job was interrupted by a new drop, the next path is
                // already (or about to be) in the channel — loop back and
                // grab it without blocking on recv().
                if interrupt_flag_thread.load(std::sync::atomic::Ordering::Relaxed) {
                    match file_drop_rx.try_recv() {
                        Ok(next) => {
                            path = next;
                            continue;
                        }
                        Err(_) => {
                            // Flag set but channel hadn't delivered yet — race
                            // is rare; fall through to outer recv().
                            break;
                        }
                    }
                }
                break;
            }
        }
        // file_drop_sender dropped (viewer closed) → loop ends → ctx drops
    });

    // Wait for the first page before creating the viewer window.
    // If the interpreter finishes without producing any pages (e.g. unit tests,
    // nulldevice), skip the viewer entirely — no window flash.
    let page_rx = viewer_end.page_receiver;
    let screen_info_sender = viewer_end.screen_info_sender;
    let advance_sender = viewer_end.advance_sender;

    // Block until the first real page, a password prompt, or disconnect.
    // A `PasswordRequired` is enough reason to open the viewer — the modal
    // must be drawn before the user can respond.
    let mut first_event: Option<stet_viewer::ViewerMsg> = None;
    loop {
        match page_rx.recv() {
            Ok(msg @ stet_viewer::ViewerMsg::Page(_)) => {
                first_event = Some(msg);
                break;
            }
            Ok(msg @ stet_viewer::ViewerMsg::PasswordRequired { .. }) => {
                first_event = Some(msg);
                break;
            }
            Ok(stet_viewer::ViewerMsg::JobDone) => {
                // All CLI files processed without producing pages — no viewer needed
                break;
            }
            Ok(_) => {
                // NewJob and other control messages — keep waiting
                continue;
            }
            Err(_) => {
                // Interpreter done without producing any pages — no viewer needed
                break;
            }
        }
    }

    if let Some(first) = first_event {
        // Forward first event + remaining messages through a new channel
        let (fwd_tx, fwd_rx) = std::sync::mpsc::channel();
        fwd_tx.send(first).ok();
        std::thread::spawn(move || {
            for msg in page_rx {
                if fwd_tx.send(msg).is_err() {
                    break;
                }
            }
        });
        let new_viewer_end = stet_viewer::ViewerEnd {
            page_receiver: fwd_rx,
            screen_info_sender,
            advance_sender,
            file_drop_sender: viewer_end.file_drop_sender,
            interrupt_flag: viewer_end.interrupt_flag,
            password_response_sender: viewer_end.password_response_sender,
        };
        stet_viewer::run_viewer_with_options(
            new_viewer_end,
            first_file.as_deref(),
            stet_viewer::ViewerOptions {
                dpi_override,
                page_size: first_page_size,
                system_cmyk_bytes,
                no_aa,
                bpc_mode: icc_cfg.effective_bpc_mode(),
            },
        );
    }
    std::process::exit(0);
}

/// Print the top-level usage/help text.
fn print_help() {
    // A headless build (`--no-default-features`, which is what the static
    // musl artifact is) has no viewer, so its help must not offer one — the
    // device errors out and there is no window for a bare `stet` to open.
    let viewer_device_line = if cfg!(feature = "viewer") {
        "    --device viewer         Show pages in the interactive desktop viewer\n\
         \x20                           (default).\n"
    } else {
        ""
    };
    let png_default = if cfg!(feature = "viewer") {
        ""
    } else {
        " (default)"
    };
    let no_file_behaviour = if cfg!(feature = "viewer") {
        "With no FILE, stet starts an interactive PostScript REPL and opens the\n\
         viewer at the first showpage."
    } else {
        "With no FILE, stet starts an interactive PostScript REPL.\n\
         This build has no viewer (compiled without the 'viewer' feature)."
    };
    let examples_default = if cfg!(feature = "viewer") {
        "    stet                                # REPL; viewer opens at showpage\n\
         \x20   stet doc.ps                         # view PostScript\n"
    } else {
        "    stet                                # REPL\n\
         \x20   stet doc.ps                         # render PostScript to PNG\n"
    };
    println!(
        "stet {} — PostScript Level 3 interpreter and PDF renderer.

Usage:
    stet [OPTIONS] <FILE>...
    stet inspect <FILE.pdf> [--password <PW>]
    stet text <FILE> [-o <PATH>] [--pages <SPEC>] [--password <PW>]
              [--json [--word-boxes]]
    stet --help
    stet --version

{}

Output devices:
    --device png            Render each page to PNG{}.
    --device pdf            Render to PDF (vector output).
{}    --device viewport-png   Render via the viewport pipeline (audit mode).
    --device null           No rendering output (test / scripting use).

Common options:
    -o, --output <PATH>     Write output to PATH instead of alongside the
                            input. A \"%d\" token in PATH is replaced by the
                            page number (\"%03d\" zero-pads to three digits);
                            without one, PATH names a single file and a job
                            that produces a second page is an error. Takes
                            one input file. Without --device, selects png.
    --dpi <DPI>             DPI for raster output (default 300).
    --page <SIZE>           Page size for PostScript/EPS input, in points:
                            a named size (letter, legal, tabloid, ledger,
                            executive, a0-a6, b4, b5) or WIDTHxHEIGHT, e.g.
                            \"620x1000\". Append -landscape or -portrait to
                            orient a named size (\"a4-landscape\"). A plain
                            %!PS program gets the default page unless it
                            calls setpagedevice -- %%BoundingBox sets the
                            page only for EPS -- so this is how to render a
                            program whose artwork is larger than US Letter.
                            Overrides an EPS %%BoundingBox when both apply.
    --pages <SPEC>          Page selection: \"3\", \"1-5\", \"1-3,7,10-12\".
    --max-vm <MB>           Ceiling on PostScript VM (strings, arrays, dicts).
                            Defaults to 8192; exceeding it raises VMerror
                            rather than aborting. Separate from the renderer's
                            image and band buffers.
    --max-page-size <PT>    Largest page side PostScript/EPS input may
                            declare, in points (default 14400, 200 inches).
                            A larger page is clamped and loses what lies
                            beyond it; \"inf\" removes the limit. Raise it
                            for large-format artwork: Illustrator artboards
                            reach 16383 pt. The render resolution is not
                            capped either way.
    --timeout <SECONDS>     Abort a job running longer than this. PostScript is
                            Turing-complete, so there is no limit by default;
                            set one when the input is untrusted.
    --safer                 Restrict PostScript's file operators, as
                            Ghostscript's -dSAFER does: a program reads only
                            stet's resources and the installed fonts, and
                            writes, deletes and renames nothing. Fonts and
                            colour profiles stet finds itself are still used,
                            so pages render the same. Output (-o) is not
                            affected.
    --permit-read <PATH>    Let programs read PATH: a folder and everything
                            in it, or one file. Implies --safer; may be given
                            more than once. Ghostscript's --permit-file-read.
    --permit-write <PATH>   Let programs write PATH; a file need not exist
                            yet. Otherwise as --permit-read.
    --permit-control <PATH> Let programs delete and rename files in PATH.
                            Otherwise as --permit-read.
    --permit-all <PATH>     --permit-read, --permit-write and --permit-control.
    --width <PX>            Override page width (PDF input only). Cannot
                            be combined with --dpi.
    --height <PX>           Override page height (PDF input only). Cannot
                            be combined with --dpi.
    --box <BOX>             Render one area of each PDF page as the page:
                            media, crop, bleed, trim or art, or a rectangle
                            llx,lly,urx,ury in PDF points in the page's
                            unrotated space. A box the page does not declare
                            is its crop box. PDF input; --device png or pdf.
    --box-snap              Widen the --box area outward to whole pixels of
                            the full page's pixel grid, so it renders the
                            same pixels as the page cropped to it (up to one
                            pixel larger per side). --device png only; not
                            with --width/--height.
    --threads <N>           Parallel band-rendering thread count. Defaults to
                            75% of cores in viewer mode and 8 otherwise, where
                            sequential PNG writing limits the benefit of more.
    --no-aa                 Disable anti-aliasing.
    --transparent           Leave unpainted areas transparent instead of
                            white paper (--device png only). Pixels are
                            written as straight-alpha RGBA.
    --password <PW>         Password for encrypted PDF input.

Colour management:
    --no-icc                Skip system CMYK profile loading; use the
                            PLRM CMYK→sRGB formulas. Cannot combine
                            with --cmyk-profile, --bpc or
                            --default-intent.
    --cmyk-profile <PATH>   Override the system CMYK source profile.
    --output-profile <PATH> Output ICC profile (forward-compatible
                            with planned PDF/X-4 work).
    --use-output-intent     Honour the PDF's OutputIntent profile as
                            the source CMYK profile (default ON).
    --no-output-intent      Ignore the PDF's OutputIntent and fall
                            back to the system CMYK profile.
    --bpc <on|off|auto>     Black-point compensation mode (default auto).
    --default-intent <relative|perceptual|saturation|absolute>
                            Rendering intent pages start with (default
                            relative). Selects which of a CMYK profile's
                            tables converts CMYK colour; the document's
                            own intent (ri, /RI, /Intent,
                            setrenderingintent) still wins.

Subcommands:
    inspect <FILE.pdf>      Print a structural summary of a PDF
                            (metadata, outline, annotations, form
                            fields, embedded files, layers,
                            warnings). Use `stet inspect --help` for
                            details.
    text <FILE>             Print the text a PDF, PostScript or EPS file
                            shows, a line at a time; -o writes it to a
                            file (all pages in one), and --pages and
                            --password work as above. --json prints JSON
                            with each line's position in points;
                            --word-boxes adds each word's. Use
                            `stet text --help` for details.

Exit status:
    0 when every job succeeded; 1 when a file could not be read or any
    job failed (a PostScript error, a timeout, a memory limit). The jobs
    after a failed one still run.

Examples:
{}    stet --device png --pages 1 doc.pdf # render PDF page 1 to PNG
    stet -o out.png --pages 1 doc.pdf   # render one page to a chosen path
    stet -o 'p-%03d.png' doc.pdf        # render every page as p-001.png, ...
    stet --device pdf in.ps             # PostScript → PDF
    stet --device pdf in.pdf            # PDF → PDF (content-fidelity rewrite)
    stet inspect doc.pdf                # show PDF structure
    stet text doc.pdf                   # print the text of a PDF
    stet text -o doc.txt doc.pdf        # write it to doc.txt
    stet text --json --pages 2 doc.ps   # page 2's text, with positions

Documentation: https://github.com/AndyCappDev/stet
Issues:        https://github.com/AndyCappDev/stet/issues",
        env!("CARGO_PKG_VERSION"),
        no_file_behaviour,
        png_default,
        viewer_device_line,
        examples_default
    );
}

/// Parse a page range specification into a set of page numbers (1-based).
///
/// Supports single pages (`3`), ranges (`1-5`), and comma-separated
/// combinations (`1-3,7,10-12`).
fn parse_page_ranges(spec: &str) -> Result<std::collections::HashSet<i32>, String> {
    let mut pages = std::collections::HashSet::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start_s, end_s)) = part.split_once('-') {
            let start: i32 = start_s
                .trim()
                .parse()
                .map_err(|_| format!("Invalid page range: '{}'", part))?;
            let end: i32 = end_s
                .trim()
                .parse()
                .map_err(|_| format!("Invalid page range: '{}'", part))?;
            if start < 1 || end < 1 {
                return Err(format!("Page numbers must be positive: '{}'", part));
            }
            if start > end {
                return Err(format!("Invalid page range (start > end): '{}'", part));
            }
            pages.extend(start..=end);
        } else {
            let num: i32 = part
                .parse()
                .map_err(|_| format!("Invalid page number: '{}'", part))?;
            if num < 1 {
                return Err(format!("Page numbers must be positive: '{}'", part));
            }
            pages.insert(num);
        }
    }
    if pages.is_empty() {
        return Err("Empty page range specification".to_string());
    }
    Ok(pages)
}

/// Build an [`IccCache`](stet_graphics::icc::IccCache) from the CLI config.
///
/// Resolution rules:
/// - `--no-icc` ⇒ empty cache, BPC mode forced to `Off`.
/// - `--cmyk-profile <path>` overrides `--output-profile` for the source CMYK
///   profile. The path is read and validated as a 4-component CMYK ICC.
/// - `--output-profile <path>` (without `--cmyk-profile`) preserves prior
///   behavior: bytes serve as both the source CMYK profile and the embedded
///   PDF output profile. Validated as a generic ICC (`acsp` magic) only.
/// - Otherwise the system CMYK profile is searched in the standard locations,
///   and stet's own is used when there is none
///   ([`load_default_cmyk_profile`]).
fn build_icc_cache(icc_cfg: &IccCliConfig) -> stet_graphics::icc::IccCache {
    use stet_graphics::icc::IccCache;

    // The cache says nothing by itself; the command reports what it could
    // not use on stderr. The sink is set before any profile is loaded, so
    // that a `--cmyk-profile` or `--output-profile` it rejects is reported
    // too.
    let new_cache = |profile: Option<Vec<u8>>| {
        let mut cache = IccCache::new_with_options(IccCacheOptions {
            bpc_mode: icc_cfg.effective_bpc_mode(),
            source_cmyk_profile: None,
        });
        cache.set_diagnostic_sink(Some(std::sync::Arc::new(|message: &str| {
            eprintln!("[ICC] {message}");
        })));
        if let Some(bytes) = profile {
            cache.load_cmyk_profile_bytes(&bytes);
        }
        cache
    };

    if icc_cfg.no_icc {
        return new_cache(None);
    }

    if let Some(path) = icc_cfg.cmyk_profile_path.as_deref() {
        let bytes = std::fs::read(path).unwrap_or_else(|e| {
            eprintln!("Error: cannot read --cmyk-profile '{}': {}", path, e);
            std::process::exit(1);
        });
        validate_cmyk_icc(&bytes, path);
        eprintln!("[ICC] Loaded source CMYK profile: {}", path);
        return new_cache(Some(bytes));
    }

    if let Some(path) = icc_cfg.output_profile_path.as_deref() {
        let bytes = std::fs::read(path).unwrap_or_else(|e| {
            eprintln!("Error: cannot read output profile '{}': {}", path, e);
            std::process::exit(1);
        });
        if bytes.len() < 40 || &bytes[36..40] != b"acsp" {
            eprintln!("Error: '{}' is not a valid ICC profile", path);
            std::process::exit(1);
        }
        eprintln!("[ICC] Loaded output profile: {}", path);
        return new_cache(Some(bytes));
    }

    let mut cache = new_cache(None);
    let system = stet_graphics::icc::find_system_cmyk_profile_bytes();
    if load_default_cmyk_profile(&mut cache, system.as_deref().map(Vec::as_slice)) {
        eprintln!("[ICC] Loaded system CMYK profile");
    } else {
        eprintln!("[ICC] No usable system CMYK profile; using stet's own (CGATS001, SWOP)");
    }
    cache
}

/// Load into `cache` the source CMYK profile used when no option names one:
/// `system`, the profile found where Ghostscript and colord install theirs,
/// or else, with none or one that cannot be used, stet's own
/// (`CGATS001Compat-v2-micro`, a SWOP profile), which the `stet` library
/// always uses. With no profile at all, CMYK would be converted with the
/// PLRM formulas, and the same file would come out in other colours on a
/// machine that has no profile installed (issue #49). True when the system's
/// profile was loaded.
fn load_default_cmyk_profile(
    cache: &mut stet_graphics::icc::IccCache,
    system: Option<&[u8]>,
) -> bool {
    if let Some(bytes) = system {
        cache.load_cmyk_profile_bytes(bytes);
        if cache.default_cmyk_hash().is_some() {
            return true;
        }
    }
    cache.load_cmyk_profile_bytes(stet::embedded_resources::DEFAULT_CMYK_ICC);
    false
}

/// Validate that an ICC profile byte slice is a 4-component CMYK profile.
/// Exits the process on failure.
fn validate_cmyk_icc(bytes: &[u8], path: &str) {
    if bytes.len() < 40 || &bytes[36..40] != b"acsp" {
        eprintln!("Error: '{}' is not a valid ICC profile", path);
        std::process::exit(1);
    }
    // ICC header: data color space at offset 16..20.
    if &bytes[16..20] != b"CMYK" {
        let cs = String::from_utf8_lossy(&bytes[16..20]);
        eprintln!(
            "Error: --cmyk-profile '{}' has data color space '{}'; expected CMYK",
            path,
            cs.trim()
        );
        std::process::exit(1);
    }
}

/// Create and initialize a Context with the resource system.
/// `--safer` and the `--permit-…` flags, for the main command line and
/// `stet text` alike. Returns how many arguments `args[i]` took, or `None`
/// when it is not one of these flags. Exits on a missing value, or a
/// permit for a folder that does not exist.
fn file_access_flag(
    args: &[String],
    i: usize,
    file_access: &mut FileAccess,
    file_permits: &mut FilePermits,
) -> Option<usize> {
    let flag = args[i].as_str();
    let accesses: &[Access] = match flag {
        "--safer" => {
            *file_access = FileAccess::Safer;
            return Some(1);
        }
        "--permit-read" => &[Access::Read],
        "--permit-write" => &[Access::Write],
        "--permit-control" => &[Access::Control],
        "--permit-all" => &[Access::Read, Access::Write, Access::Control],
        _ => return None,
    };
    let Some(path) = args.get(i + 1) else {
        eprintln!("Error: {flag} requires a file or folder");
        std::process::exit(1);
    };
    for &access in accesses {
        if let Err(e) = file_permits.add(access, path) {
            eprintln!("Error: {flag}: {e}");
            std::process::exit(1);
        }
    }
    // A permit is only meaningful with the rest refused.
    *file_access = FileAccess::Safer;
    Some(2)
}

/// What a job may take: time, memory, and files on the host. Parsed once
/// from the command line and applied to each job's context by
/// [`create_context`].
#[derive(Clone, Default)]
struct JobLimits {
    timeout_secs: Option<f64>,
    max_vm_mb: Option<u64>,
    /// `--max-page-size`, in points.
    max_page_size_points: Option<f64>,
    /// `--safer` or any `--permit-…`.
    file_access: FileAccess,
    file_permits: FilePermits,
}

fn create_context(icc_cfg: &IccCliConfig, limits: &JobLimits) -> Context {
    let mut ctx = Context::new();
    // Armed here rather than at the call sites: each mode builds its context
    // once per job, so "from now" is the start of the job's interpretation.
    ctx.set_timeout(limits.timeout_secs.map(std::time::Duration::from_secs_f64));
    if let Some(mb) = limits.max_vm_mb {
        ctx.max_local_vm = (mb as usize).saturating_mul(1024 * 1024);
    }
    if let Some(points) = limits.max_page_size_points {
        ctx.max_page_size_points = points;
    }
    // Replace the default IccCache with one configured per the CLI options.
    // This is where `--bpc` lands; commits 2-3 of docs/PLAN-BPC.md will turn
    // the stored mode into actual conversion-time behavior.
    ctx.icc_cache = build_icc_cache(icc_cfg);
    ctx.set_default_rendering_intent(icc_cfg.default_intent);
    ctx.exec_sync_fn = Some(stet_engine::eval::exec_sync);
    build_system_dict(&mut ctx);

    // Register the embedded resource tree (init scripts, encodings, fonts,
    // CMaps, ICC profile) into the virtual filesystem. This is what the init
    // scripts and findresource lookups consume — without it, the CLI would
    // have to rely on an external resources/ directory.
    stet::embedded_resources::register_all(&mut ctx.files);
    ctx.font_resource_path = Some("Font".to_string());

    // If a filesystem resources/ tree is adjacent to the binary (development
    // builds, explicit install layouts), expose it so users can override or
    // extend the embedded set with their own fonts/resources.
    if let Some(rp) = find_resource_path() {
        ctx.resource_base_path = Some(rp.clone());
        let font_path = PathBuf::from(&rp).join("Font");
        if font_path.is_dir() {
            ctx.font_resource_path = Some(font_path.to_string_lossy().to_string());
        }
    }

    // Run init scripts to bootstrap the resource system.
    run_init_scripts(&mut ctx);

    // After initialization, whose scripts are stet's own.
    ctx.file_access = limits.file_access;
    ctx.file_permits = limits.file_permits.clone();

    ctx
}

/// Run file jobs in viewer mode with per-job save/restore isolation.
#[cfg(feature = "viewer")]
fn run_file_jobs_viewer(
    ctx: &mut Context,
    dpi_override: Option<f64>,
    file_args: &[String],
    page_size: Option<(f64, f64)>,
    advance_rx: std::sync::mpsc::Receiver<()>,
) {
    run_file_jobs(
        ctx,
        dpi_override,
        file_args,
        "viewer",
        page_size,
        None,
        Some(&advance_rx),
    );
}

/// Run PostScript file jobs with per-job save/restore isolation.
///
/// `advance_receiver`: if provided (viewer mode), the interpreter waits
/// between jobs for the viewer to signal advancement.
fn run_file_jobs(
    ctx: &mut Context,
    dpi_override: Option<f64>,
    file_args: &[String],
    device: &str,
    page_size: Option<(f64, f64)>,
    viewer_wait: Option<&std::sync::Arc<std::sync::atomic::AtomicU64>>,
    advance_receiver: Option<&std::sync::mpsc::Receiver<()>>,
) {
    use stet_graphics::display_list::DisplayList;

    let num_jobs = file_args.len();
    let mut failed_jobs = 0usize;

    for (job_idx, filename) in file_args.iter().enumerate() {
        let display_name = std::path::Path::new(filename)
            .canonicalize()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| filename.to_string());

        eprintln!("\n{}", "=".repeat(60));
        eprintln!(
            "Processing Job {}/{}: {}",
            job_idx + 1,
            num_jobs,
            display_name
        );
        eprintln!("{}", "=".repeat(60));

        let filename_lower = filename.to_ascii_lowercase();

        // Derive output path: strip known extensions, add .png
        let output_base = filename
            .strip_suffix(".ps")
            .or_else(|| filename.strip_suffix(".PS"))
            .or_else(|| filename.strip_suffix(".eps"))
            .or_else(|| filename.strip_suffix(".EPS"))
            .or_else(|| filename.strip_suffix(".epsf"))
            .or_else(|| filename.strip_suffix(".EPSF"))
            .unwrap_or(filename);
        let ext = if device == "pdf" { "pdf" } else { "png" };
        ctx.output_path = Some(format!("{}.{}", output_base, ext));

        let source = match std::fs::read(filename) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Error: cannot read '{}': {}", filename, e);
                std::process::exit(1);
            }
        };

        // Strip DOS EPS binary header if present
        let ps_data = strip_dos_eps_header(&source);
        let is_eps = filename_lower.ends_with(".eps")
            || filename_lower.ends_with(".epsf")
            || content_is_epsf(ps_data);

        // Signal new job to viewer (clear previous job's pages)
        if job_idx > 0
            && let Some(ref sender) = ctx.display_list_sender
        {
            let _ = sender.send((DisplayList::new(), 0.0, 0, 0, None, false));
        }

        let job_start = std::time::Instant::now();
        let wait_before = viewer_wait
            .map(|w| w.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(0);

        let exec_result = execjob(
            ctx,
            dpi_override,
            ps_data,
            filename,
            device,
            page_size,
            is_eps,
        );

        let wait_after = viewer_wait
            .map(|w| w.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(0);
        let viewer_wait_dur = std::time::Duration::from_nanos(wait_after - wait_before);
        let job_duration = job_start.elapsed() - viewer_wait_dur;

        match exec_result {
            Ok(()) => {
                eprintln!(
                    "\nJob execution time: {:.3} seconds",
                    job_duration.as_secs_f64()
                );
                eprintln!(
                    "Job {} completed successfully: {}",
                    job_idx + 1,
                    display_name
                );
            }
            Err(e) => {
                eprintln!(
                    "\nJob execution time: {:.3} seconds",
                    job_duration.as_secs_f64()
                );
                match e {
                    // `quit` covers both a clean early exit and a job that
                    // asked for a failing status via `.quitwithcode` or a
                    // fatal `--output` clash. A non-zero requested code means
                    // the job did not do what was asked.
                    stet_core::error::PsError::Quit => {
                        if ctx.exit_code.unwrap_or(0) != 0 {
                            failed_jobs += 1;
                            eprintln!("Job {} FAILED: {}", job_idx + 1, display_name);
                        } else {
                            eprintln!("Job {} completed (quit): {}", job_idx + 1, display_name);
                        }
                    }
                    // The PostScript error handler has already reported
                    // the error that stopped the job.
                    stet_core::error::PsError::Stop => {
                        failed_jobs += 1;
                        eprintln!("Job {} FAILED: {}", job_idx + 1, display_name);
                    }
                    // An error that bypassed the handler, such as a
                    // `--timeout`, has not been reported: name it here.
                    other => {
                        failed_jobs += 1;
                        eprintln!("Job {} FAILED ({}): {}", job_idx + 1, other, display_name);
                    }
                }
            }
        }

        // Signal job done and wait for viewer to advance (between jobs only)
        if let Some(adv_rx) = advance_receiver
            && job_idx + 1 < num_jobs
        {
            if let Some(ref sender) = ctx.display_list_sender {
                let _ = sender.send((DisplayList::new(), -1.0, 0, 0, None, false));
            }
            // Block until viewer signals advance (or disconnects)
            let _ = adv_rx.recv();
        }
    }

    // Final summary
    eprintln!("\n{}", "=".repeat(60));
    eprintln!(
        "Processed {} job{}{}",
        num_jobs,
        if num_jobs == 1 { "" } else { "s" },
        if failed_jobs > 0 {
            format!(", {failed_jobs} failed")
        } else {
            String::new()
        }
    );
    eprintln!("{}", "=".repeat(60));

    // Dump final stacks
    eprintln!("\nFinal operand stack:");
    print_stack(ctx);
    eprintln!("\nexecution stack");
    print_exec_stack(ctx);

    // Honour `.quitwithcode` — the running PS program may have requested
    // a specific shell exit code (e.g. `unit_tests/ps_tests.ps` exits 1
    // when any test fails). Propagate to the process now so downstream
    // tooling and CI gates see the requested status.
    //
    // A job that failed — stopped by a PostScript error, a timeout or a
    // memory limit — fails the run as well: every remaining job is still
    // processed, and the status is 1 unless a program asked for another
    // non-zero one. Not in the viewer, where this runs beside the window
    // and exiting would close it on the pages the job did produce.
    match ctx.exit_code {
        Some(code) if code != 0 => std::process::exit(code),
        _ if failed_jobs > 0 && device != "viewer" => std::process::exit(1),
        Some(code) => std::process::exit(code),
        None => {}
    }
}

/// Run the interactive REPL via PostScript's executive procedure.
fn run_repl(ctx: &mut Context) {
    match parse_and_exec(ctx, b"{executive} stopped pop") {
        Ok(()) => {}
        Err(stet_core::error::PsError::Quit) => {}
        Err(stet_core::error::PsError::Stop) => {}
        Err(e) => eprintln!("Error: {}", e),
    }
}

/// Execute a single PostScript job with PLRM 3.7.7 save/restore isolation.
///
/// Each job runs bracketed by `save`/`restore` so that state changes
/// (userdict definitions, graphics state, local VM mutations) don't bleed
/// across files.
fn execjob(
    ctx: &mut Context,
    dpi_override: Option<f64>,
    ps_data: &[u8],
    filename: &str,
    device_name: &str,
    page_size: Option<(f64, f64)>,
    is_eps: bool,
) -> Result<(), stet_core::error::PsError> {
    use stet_core::error::PsError;
    use stet_core::object::PsValue;

    // --- Job start (PLRM 3.7.7 steps 1-3) ---

    // 1. Save VM state
    let save_obj = ctx.vm_save();
    let save_id = match save_obj.value {
        PsValue::Save(sl) => sl.0,
        _ => unreachable!(),
    };

    // 2. Record job start save depth (for startjob condition 3)
    ctx.job_start_save_depth = ctx.save_stack.depth();

    // 3. Clear execution state
    ctx.o_stack.clear();
    ctx.e_stack.clear();
    ctx.loops.clear();

    // 4. Reset d_stack to base (systemdict, globaldict, userdict)
    ctx.d_stack.truncate(3);

    // 5. Reset graphics state
    let _ = parse_and_exec(ctx, b"initgraphics");

    // 5. Local VM allocation mode
    ctx.vm_alloc_mode = false;

    // 6. Clear transient state
    ctx.display_list.clear();
    ctx.null_device_used = false;
    ctx.in_error_handler = false;
    ctx.current_operator = None;

    // 7. Install device for this job
    //
    // `--page` wins over everything: it is the user saying what the page is,
    // which is the only way to render a plain `%!PS` program whose artwork is
    // larger than the default page. `%%BoundingBox` cannot serve that purpose
    // outside EPS — DSC makes it a description of the artwork's extent, not a
    // page-size request, and a conforming interpreter uses the default page
    // unless the program calls `setpagedevice`. Ghostscript does the same.
    if let Some((w, h)) = page_size {
        install_device_with_size(ctx, dpi_override, w, h, device_name);
        if let Some(ref mut dev) = ctx.device {
            dev.set_trim_box(0.0, 0.0, w, h);
        }
    } else if is_eps {
        if let Some((llx, lly, urx, ury)) = read_eps_bounding_box(ps_data) {
            let w = urx - llx;
            let h = ury - lly;
            if w > 0.0 && h > 0.0 {
                install_device_with_size(ctx, dpi_override, w, h, device_name);
                // Set trim box for PDF output (BoundingBox defines the artwork area)
                if let Some(ref mut dev) = ctx.device {
                    dev.set_trim_box(0.0, 0.0, w, h);
                }
            } else {
                install_device(ctx, dpi_override, device_name);
            }
        } else {
            install_device(ctx, dpi_override, device_name);
        }
    } else {
        install_device(ctx, dpi_override, device_name);
    }

    // --- Job execution (step 4) ---
    let exec_result = if is_eps {
        (|| {
            // An EPS need not call showpage; add one only if it did not, or
            // an EPS that does gets a second, blank page.
            let showpages_before = ctx.showpage_count;
            let translated =
                read_eps_bounding_box(ps_data).filter(|&(llx, lly, _, _)| llx != 0.0 || lly != 0.0);
            if let Some((llx, lly, _urx, _ury)) = translated {
                let wrapper = format!("gsave {} {} translate", -llx, -lly);
                parse_and_exec(ctx, wrapper.as_bytes())?;
            }
            parse_and_exec_file(ctx, ps_data, filename)?;
            // Before the `grestore`, as the EPS would have called it: on
            // the page device it left current. One that called
            // `setpagedevice` is on a device of its own, which the
            // `grestore` deactivates, taking what was painted with it.
            if ctx.showpage_count == showpages_before {
                parse_and_exec(ctx, b"showpage")?;
            }
            if translated.is_some() {
                parse_and_exec(ctx, b"grestore")?;
            }
            Ok(())
        })()
    } else {
        parse_and_exec_file(ctx, ps_data, filename)
    };

    // --- Error handling ---
    // Check $error/newerror to distinguish real errors from clean exits
    // (quit sets newerror=false before calling stop).
    let job_result = match &exec_result {
        Err(PsError::Stop) => {
            if ctx.newerror() {
                let _ = parse_and_exec(ctx, b"{ handleerror } stopped pop");
                exec_result
            } else {
                // Clean stop (e.g. quit) — not an error
                Ok(())
            }
        }
        _ => exec_result,
    };

    // --- Job cleanup (always runs, like a finally-block) ---

    // End of job deactivates the page device: its EndPage runs with reason 2
    // and may transmit a page no showpage ended (PLRM 3e §6.2.6). Only after
    // a clean run — a job that failed is not asked for more output.
    if job_result.is_ok()
        && let Err(e) = stet_ops::device_ops::deactivate_page_device(ctx)
    {
        eprintln!("Error: {}: EndPage at end of job: {}", filename, e);
    }

    // 0. Diagnose the dropped-final-page case: the program painted marks and
    //    then ended without a matching `showpage`, so the device was never
    //    asked to emit that page. PLRM-correct, and what Ghostscript's file
    //    devices do, but indistinguishable from a broken renderer unless we
    //    say so — a program with no `showpage` at all writes no file.
    //    Shares its detection and wording with the library's
    //    `Interpreter::warnings`, so the two can't drift.
    if job_result.is_ok()
        && let Some(w) = stet::diagnostics::dropped_final_page(ctx)
    {
        eprintln!("Warning: {} {}.", filename, w);
        eprintln!("         {}", w.hint());
    }

    // 1. Flush device BEFORE restore (restore reverts gstate.page_device).
    //    The device belongs to this job: the next one gets its own from the
    //    factory. A PDF device would otherwise be resized by the next job's
    //    `setpagedevice` and keep this job's pages.
    if let Some(mut dev) = ctx.device.take()
        && let Err(e) = dev.finish_with_context(ctx)
    {
        eprintln!("render error: {}", e);
    }

    // 2. Clear execution state
    ctx.o_stack.clear();
    ctx.e_stack.clear();
    ctx.loops.clear();
    ctx.d_stack.truncate(3);

    // 3. Restore VM (reverts local VM + graphics state). The device has read
    //    the job's font copies; dropping them first spares the restore from
    //    copying fonts no one will read.
    ctx.font_snapshots.clear();
    let _ = ctx.vm_restore(save_id);

    // 4. Clear display list (rendering state, not VM)
    ctx.display_list.clear();

    // 5. Reset transient error state
    ctx.in_error_handler = false;
    ctx.current_operator = None;

    job_result
}

/// Run init scripts to bootstrap the resource system, error handlers, and
/// encoding/font definitions. If init fails, warn but continue with
/// Rust-only mode (all Rust operators are still functional as fallbacks).
fn run_init_scripts(ctx: &mut Context) {
    // sysdict.ps expects systemdict as the ONLY dict on the stack —
    // it creates and pushes globaldict + userdict itself.
    // Save the original d_stack so we can restore it on failure.
    let saved_d_stack = ctx.d_stack.clone();
    ctx.d_stack.truncate(1); // keep only systemdict

    // Capture stdout to detect "Init failed" from the stopped handler
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let old_stdout = std::mem::replace(&mut ctx.stdout, Box::new(SharedWriter(captured.clone())));

    let init_script = b"{(resources/Init/sysdict.ps) run} stopped { (Init failed\\n) print } if";
    let exec_ok = match parse_and_exec(ctx, init_script) {
        Ok(()) => true,
        Err(e) => {
            match e {
                stet_core::error::PsError::Quit => {}
                _ => eprintln!("Warning: init script error: {}", e),
            }
            false
        }
    };

    // Restore original stdout and check if init failed
    ctx.stdout = old_stdout;
    let output = captured.lock().unwrap();
    let init_failed = !exec_ok || output.windows(11).any(|w| w == b"Init failed");
    if !output.is_empty() {
        // Forward any captured output
        use std::io::Write;
        let _ = ctx.stdout.write_all(&output);
    }
    drop(output);

    if !init_failed && ctx.d_stack.len() >= 3 {
        // Init succeeded — sync Context fields to PS-created dicts
        sync_context_after_init(ctx);
    } else {
        // Init failed or left d_stack in a bad state — restore original
        ctx.d_stack = saved_d_stack;
        ctx.o_stack.clear();
        ctx.e_stack.clear();
    }

    // Ensure sane state regardless of init success/failure:
    // - VM allocation mode should be local (false) after init
    // - End initialization phase — enable access checks
    // - Set systemdict to read-only
    ctx.vm_alloc_mode = false;
    ctx.initializing = false;
    ctx.dicts.set_access(
        ctx.systemdict,
        stet_core::object::ObjFlags::ACCESS_READ_ONLY,
    );
}

/// After init scripts run, update Context fields to match PS-created dicts.
fn sync_context_after_init(ctx: &mut Context) {
    use stet_core::dict::DictKey;
    use stet_core::object::PsValue;

    let sd = ctx.systemdict;
    let lookup = |ctx: &Context, name: &[u8]| -> Option<stet_core::object::EntityId> {
        let id = ctx.names.find(name)?;
        let obj = ctx.dicts.get(sd, &DictKey::Name(id))?;
        match obj.value {
            PsValue::Dict(e) => Some(e),
            _ => None,
        }
    };

    if let Some(e) = lookup(ctx, b"$error") {
        ctx.dollar_error = e;
    }
    if let Some(e) = lookup(ctx, b"errordict") {
        ctx.errordict = e;
    }
    if let Some(e) = lookup(ctx, b"FontDirectory") {
        ctx.font_directory = e;
    }
    if let Some(e) = lookup(ctx, b"userdict") {
        ctx.userdict = e;
    }
    if let Some(e) = lookup(ctx, b"globaldict") {
        ctx.globaldict = e;
    }
}

/// Install the output device via `setpagedevice`.
///
/// If `dpi_override` is `Some`, overwrite the device's HWResolution.
/// Otherwise, use the HWResolution from the device's .ps resource file.
/// Named page sizes, in PostScript points (1/72 inch).
///
/// The ISO sizes are the exact millimetre dimensions converted to points and
/// rounded, matching what `setpagedevice` implementations and Ghostscript's
/// `-sPAPERSIZE` use.
const NAMED_PAGE_SIZES: &[(&str, f64, f64)] = &[
    ("letter", 612.0, 792.0),
    ("legal", 612.0, 1008.0),
    ("tabloid", 792.0, 1224.0),
    ("ledger", 1224.0, 792.0),
    ("executive", 522.0, 756.0),
    ("a0", 2384.0, 3370.0),
    ("a1", 1684.0, 2384.0),
    ("a2", 1191.0, 1684.0),
    ("a3", 842.0, 1191.0),
    ("a4", 595.0, 842.0),
    ("a5", 420.0, 595.0),
    ("a6", 297.0, 420.0),
    ("b4", 709.0, 1001.0),
    ("b5", 499.0, 709.0),
];

/// Parse a `--box` value: a page box name (`media`, `crop`, `bleed`, `trim`,
/// `art`, any case) or four comma-separated numbers `llx,lly,urx,ury` in PDF
/// points.
fn parse_box_spec(spec: &str) -> Result<PageArea, String> {
    let spec = spec.trim();
    match spec.to_ascii_lowercase().as_str() {
        "media" => return Ok(PageArea::MediaBox),
        "crop" => return Ok(PageArea::CropBox),
        "bleed" => return Ok(PageArea::BleedBox),
        "trim" => return Ok(PageArea::TrimBox),
        "art" => return Ok(PageArea::ArtBox),
        _ => {}
    }
    let numbers = spec
        .split(',')
        .map(|n| n.trim().parse::<f64>().ok().filter(|v| v.is_finite()))
        .collect::<Option<Vec<f64>>>();
    match numbers.as_deref() {
        Some(&[llx, lly, urx, ury]) if urx != llx && ury != lly => {
            Ok(PageArea::Rect([llx, lly, urx, ury]))
        }
        Some(&[_, _, _, _]) => Err("the rectangle has no area".into()),
        _ => Err("expected media, crop, bleed, trim, art, or llx,lly,urx,ury".into()),
    }
}

/// Parse a `--page` value: a named size or `WIDTHxHEIGHT` in points.
///
/// Accepts an optional `landscape`/`portrait` suffix separated by `-` or `,`
/// (`a4-landscape`), which swaps the two dimensions rather than rotating the
/// content — a PostScript program draws into whatever page it is given.
fn parse_page_size(spec: &str) -> Result<(f64, f64), String> {
    let lower = spec.trim().to_ascii_lowercase();
    let (base, orientation) = match lower.rsplit_once(['-', ',']) {
        Some((b, o)) if o == "landscape" || o == "portrait" => (b, Some(o)),
        _ => (lower.as_str(), None),
    };

    let (mut w, mut h) = if let Some(&(_, w, h)) =
        NAMED_PAGE_SIZES.iter().find(|(name, _, _)| *name == base)
    {
        (w, h)
    } else {
        let (ws, hs) = base.split_once('x').ok_or_else(|| {
            format!(
                "invalid --page value '{}' — expected a named size ({}) or WIDTHxHEIGHT in points, e.g. '620x1000'",
                spec,
                NAMED_PAGE_SIZES
                    .iter()
                    .map(|(n, _, _)| *n)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        let w: f64 = ws
            .trim()
            .parse()
            .map_err(|_| format!("invalid --page width '{}'", ws))?;
        let h: f64 = hs
            .trim()
            .parse()
            .map_err(|_| format!("invalid --page height '{}'", hs))?;
        (w, h)
    };

    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return Err(format!(
            "--page dimensions must be positive, got {}x{}",
            w, h
        ));
    }

    match orientation {
        Some("landscape") if h > w => std::mem::swap(&mut w, &mut h),
        Some("portrait") if w > h => std::mem::swap(&mut w, &mut h),
        _ => {}
    }
    Ok((w, h))
}

fn install_device(ctx: &mut Context, dpi_override: Option<f64>, device: &str) {
    let resource_name = match device {
        "viewer" => "viewer",
        "pdf" => "pdf",
        // Not the `nulldevice` operator: that resets the CTM to identity and
        // leaves no page-device parameters, so `currentpagedevice` has no
        // /OutputDevice to report and `initmatrix` has no device matrix to
        // restore. `--device null` is documented for test and scripting use,
        // so it installs a real page device that happens to discard output.
        "null" => "null",
        _ => "png",
    };
    // Copy the resource dict before modifying HWResolution — the original is
    // in global VM and must not be mutated (would bleed into subsequent jobs).
    let setup = if let Some(dpi) = dpi_override {
        format!(
            "/{0} /OutputDevice findresource dup length dict copy \
             dup /HWResolution [{1} {1}] put setpagedevice",
            resource_name, dpi
        )
    } else {
        format!(
            "/{} /OutputDevice findresource setpagedevice",
            resource_name
        )
    };
    // Temporarily allow HWResolution changes so the CLI's own DPI override
    // isn't blocked by the PS-program filter in merge_request_dict.
    let saved = ctx.allow_ps_resolution;
    ctx.allow_ps_resolution = true;
    let result = parse_and_exec(ctx, setup.as_bytes());
    ctx.allow_ps_resolution = saved;
    if let Err(e) = result {
        eprintln!(
            "Warning: setpagedevice via resource failed ({}), using fallback",
            e
        );
        install_device_fallback(ctx, dpi_override.unwrap_or(300.0));
    }
}

/// Fallback device setup when the resource system isn't available.
fn install_device_fallback(ctx: &mut Context, dpi: f64) {
    use stet_fonts::geometry::Matrix;

    let scale = dpi / 72.0;
    let dev_width = (612.0 * scale).round() as u32;
    let dev_height = (792.0 * scale).round() as u32;

    let device = SkiaDevice::new(dev_width, dev_height);
    ctx.device = Some(Box::new(device));

    let default_ctm = Matrix::new(scale, 0.0, 0.0, -scale, 0.0, dev_height as f64);
    ctx.gstate.ctm = default_ctm;
    ctx.gstate.default_ctm = default_ctm;
}

/// Install the device with a custom page size (for EPS bounding boxes).
fn install_device_with_size(
    ctx: &mut Context,
    dpi_override: Option<f64>,
    width: f64,
    height: f64,
    device: &str,
) {
    let resource_name = match device {
        "viewer" => "viewer",
        "pdf" => "pdf",
        // Not the `nulldevice` operator: that resets the CTM to identity and
        // leaves no page-device parameters, so `currentpagedevice` has no
        // /OutputDevice to report and `initmatrix` has no device matrix to
        // restore. `--device null` is documented for test and scripting use,
        // so it installs a real page device that happens to discard output.
        "null" => "null",
        _ => "png",
    };
    // Copy the resource dict before modifying PageSize — the original is in
    // global VM and must not be mutated (would bleed into subsequent jobs).
    let setup = if let Some(dpi) = dpi_override {
        format!(
            "/{0} /OutputDevice findresource dup length dict copy \
             dup /HWResolution [{1} {1}] put \
             dup /PageSize [{2} {3}] put setpagedevice",
            resource_name, dpi, width, height
        )
    } else {
        format!(
            "/{0} /OutputDevice findresource dup length dict copy \
             dup /PageSize [{1} {2}] put setpagedevice",
            resource_name, width, height
        )
    };
    // Temporarily allow HWResolution changes so the CLI's own DPI override
    // isn't blocked by the PS-program filter in merge_request_dict.
    let saved = ctx.allow_ps_resolution;
    ctx.allow_ps_resolution = true;
    let result = parse_and_exec(ctx, setup.as_bytes());
    ctx.allow_ps_resolution = saved;
    if let Err(e) = result {
        eprintln!(
            "Warning: setpagedevice with size failed ({}), using fallback",
            e
        );
        install_device_fallback(ctx, dpi_override.unwrap_or(300.0));
    }
}

/// Print the operand stack contents to stderr, each object formatted
/// as `==` would render it, wrapped in `[…]` with comma separators.
fn print_stack(ctx: &Context) {
    let slice = ctx.o_stack.as_slice();
    if slice.is_empty() {
        eprintln!("[]");
        return;
    }
    let mut buf = Vec::new();
    buf.push(b'[');
    for (i, obj) in slice.iter().enumerate() {
        if i > 0 {
            buf.extend_from_slice(b", ");
        }
        stet_ops::type_ops::write_obj_equal(ctx, obj, &mut buf);
    }
    buf.push(b']');
    std::io::stderr().write_all(&buf).ok();
    eprintln!();
}

/// Print the execution stack contents to stderr in the same `[…]` form
/// as `print_stack`.
fn print_exec_stack(ctx: &Context) {
    let slice = ctx.e_stack.as_slice();
    if slice.is_empty() {
        eprintln!("[]");
        return;
    }
    let mut buf = Vec::new();
    buf.push(b'[');
    for (i, obj) in slice.iter().enumerate() {
        if i > 0 {
            buf.extend_from_slice(b", ");
        }
        stet_ops::type_ops::write_obj_equal(ctx, obj, &mut buf);
    }
    buf.push(b']');
    std::io::stderr().write_all(&buf).ok();
    eprintln!();
}

/// Check if a filename has a PDF extension.
fn is_pdf_file(filename: &str) -> bool {
    filename.to_ascii_lowercase().ends_with(".pdf")
}

/// Render a dropped PDF file and send its pages through the display list channel.
///
/// When the PDF is password-protected, posts a `ViewerMsg::PasswordRequired`
/// via `page_sender` and blocks on `password_response_rx` for the user's
/// reply; loops until the PDF opens, the user cancels, or the interrupt
/// flag fires. The caller-supplied `initial_password` (from `--password`)
/// is tried first; if absent or wrong, the prompt is used. `page_sender`
/// and `password_response_rx` may be `None` for headless callers (no
/// viewer) — in that case only `initial_password` is tried and failure
/// is reported to stderr.
// Only reachable from `run_viewer_mode`, and its signature names viewer
// channel types, so it compiles only when the viewer does. Without this the
// `viewer` feature is not genuinely optional and `--no-default-features`
// fails to build — which is the configuration a static musl binary needs.
#[cfg(feature = "viewer")]
#[expect(clippy::too_many_arguments)]
fn render_dropped_pdf(
    path: &str,
    dpi_override: Option<f64>,
    dl_sender: &std::sync::mpsc::Sender<stet_viewer::DisplayListMsg>,
    icc_cache: &stet_graphics::icc::IccCache,
    icc_cfg: &IccCliConfig,
    interrupt_flag: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    page_sender: Option<&std::sync::mpsc::Sender<stet_viewer::ViewerMsg>>,
    password_response_rx: Option<&std::sync::mpsc::Receiver<Option<String>>>,
    initial_password: Option<&str>,
) {
    let dpi = dpi_override.unwrap_or(150.0);

    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("Error: cannot read '{}': {}", path, e);
            return;
        }
    };

    let mut password_attempt: Option<String> = initial_password.map(|s| s.to_string());
    let mut any_password_tried = false;
    let mut doc = loop {
        let result = match password_attempt.as_deref() {
            None => PdfDocument::from_bytes_with_icc(&data, icc_cache.clone()),
            Some(pw) => {
                PdfDocument::from_bytes_with_password(&data, icc_cache.clone(), pw.as_bytes())
            }
        };
        match result {
            Ok(d) => break d,
            Err(stet_pdf_reader::PdfError::PasswordRequired) => {
                let (Some(tx), Some(rx)) = (page_sender, password_response_rx) else {
                    eprintln!(
                        "Error: '{}' is password-protected (use --password or drop onto viewer)",
                        path
                    );
                    return;
                };
                if tx
                    .send(stet_viewer::ViewerMsg::PasswordRequired {
                        filename: path.to_string(),
                        retry: any_password_tried,
                    })
                    .is_err()
                {
                    return;
                }
                match rx.recv() {
                    Ok(Some(pw)) => {
                        password_attempt = Some(pw);
                        any_password_tried = true;
                        if interrupt_flag.load(std::sync::atomic::Ordering::Relaxed) {
                            return;
                        }
                        continue;
                    }
                    _ => return,
                }
            }
            Err(e) => {
                eprintln!("Error: cannot parse '{}': {}", path, e);
                return;
            }
        }
    };
    doc.set_default_rendering_intent(icc_cfg.default_intent);
    if icc_cfg.use_output_intent && doc.apply_output_intent_as_default_cmyk() {
        eprintln!("[ICC] Using PDF OutputIntent profile for {}", path);
    }
    // Snapshot the effective CMYK bytes (post-OI-apply) so the viewer's
    // render-time ICC cache matches the one used to bake the display list.
    let effective_cmyk_bytes = doc.icc_cache().system_cmyk_bytes().cloned();
    let cmyk_proofing = doc.icc_cache().proofing_enabled();

    let page_count = doc.page_count();
    eprintln!("PDF: {} ({} pages)", path, page_count);

    let start = std::time::Instant::now();
    for page in 0..page_count {
        if interrupt_flag.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let rendered = doc.render_page(page, dpi);
        print_content_warnings(&doc);
        match rendered {
            Ok(display_list) => {
                let (w, h) = doc.page_size(page).unwrap_or((612.0, 792.0));
                let scale = dpi / 72.0;
                let pixel_w = (w * scale).round() as u32;
                let pixel_h = (h * scale).round() as u32;
                let _ = dl_sender.send((
                    display_list,
                    dpi,
                    pixel_w,
                    pixel_h,
                    effective_cmyk_bytes.clone(),
                    cmyk_proofing,
                ));
            }
            Err(e) => {
                eprintln!("  Page {}: render error: {}", page + 1, e);
            }
        }
    }
    eprintln!(
        "PDF interpret time: {:.3} seconds",
        start.elapsed().as_secs_f64()
    );
}

/// The CLI's `--transparent` flag as the renderer's own vocabulary.
fn page_background(transparent: bool) -> stet_render::PageBackground {
    if transparent {
        stet_render::PageBackground::Transparent
    } else {
        stet_render::PageBackground::White
    }
}

/// Render PDF files to PNG output.
/// Render a single PDF page to RGBA with configurable anti-aliasing.
/// When `use_viewport` is true, rendering is routed through the viewport
/// pipeline so visual tests can audit that path against the same baseline.
/// Compute aspect-preserving fit dimensions.
///
/// Given the source page's point dimensions and optional target pixel
/// dimensions (at least one of which must be `Some`), returns
/// `(output_width_px, output_height_px, effective_dpi)`. The output
/// aspect ratio matches the input; when both targets are given, the
/// smaller of the two scale factors wins (the page fits *inside* the
/// target box).
fn compute_fit_dims(
    page_w_pt: f64,
    page_h_pt: f64,
    target_w: Option<u32>,
    target_h: Option<u32>,
) -> (u32, u32, f64) {
    let scale = match (target_w, target_h) {
        (Some(w), Some(h)) => {
            let sx = w as f64 / page_w_pt;
            let sy = h as f64 / page_h_pt;
            sx.min(sy)
        }
        (Some(w), None) => w as f64 / page_w_pt,
        (None, Some(h)) => h as f64 / page_h_pt,
        (None, None) => {
            // Caller contract: at least one must be Some. This branch is
            // unreachable in correct CLI flow.
            return (page_w_pt.round() as u32, page_h_pt.round() as u32, 72.0);
        }
    };
    let dpi = scale * 72.0;
    let out_w = ((page_w_pt * scale).round().max(1.0)) as u32;
    let out_h = ((page_h_pt * scale).round().max(1.0)) as u32;
    (out_w, out_h, dpi)
}

/// Print the problems the reader found in a page's content, as `warning:`
/// lines on stderr.
///
/// The reader itself prints nothing: it records them for
/// `PdfDocument::parse_warnings`, and what to do with them is the
/// application's call. This is the command line's: say each one once per
/// run, however many pages repeat it — a font that will not load fails the
/// same way on every page that uses it.
pub(crate) fn print_content_warnings(doc: &PdfDocument) {
    use std::collections::HashSet;
    use std::sync::Mutex;
    use stet_pdf_reader::ParsePhase;

    static PRINTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let Ok(mut printed) = PRINTED.lock() else {
        return;
    };
    let printed = printed.get_or_insert_with(HashSet::new);
    for warning in doc.parse_warnings().iter() {
        // Content problems, a page tree that lost pages, an image left
        // out for its size or because it cannot be read, text read without
        // its CMap, saves skipped past the saved-state limit, and objects
        // not read for the memory they would take: the ones that mean the
        // output may not be the whole document as it is.
        if matches!(
            warning.phase,
            ParsePhase::Content
                | ParsePhase::PageTree
                | ParsePhase::ImageLeftOut { .. }
                | ParsePhase::ImageUnreadable
                | ParsePhase::MissingCMap
                | ParsePhase::SavedStateLimit
                | ParsePhase::ObjectMemoryLimit
        ) && printed.insert(warning.message.clone())
        {
            eprintln!("warning: {}", warning.message);
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn render_pdf_page_to_rgba(
    doc: &PdfDocument,
    page: usize,
    dpi: f64,
    no_aa: bool,
    transparent: bool,
    use_viewport: bool,
    target_width: Option<u32>,
    target_height: Option<u32>,
) -> Result<(Vec<u8>, u32, u32), stet_pdf_reader::PdfError> {
    let (page_w, page_h) = doc.page_size(page)?;
    let (pixel_w, pixel_h, effective_dpi) = if target_width.is_some() || target_height.is_some() {
        compute_fit_dims(page_w, page_h, target_width, target_height)
    } else {
        let scale = dpi / 72.0;
        (
            (page_w * scale).round() as u32,
            (page_h * scale).round() as u32,
            dpi,
        )
    };
    let display_list = doc.render_page(page, effective_dpi);
    print_content_warnings(doc);
    let display_list = display_list?;
    let rgba = if use_viewport {
        stet_render::render_to_rgba_viewport(
            &display_list,
            pixel_w,
            pixel_h,
            effective_dpi,
            Some(doc.icc_cache()),
            no_aa,
        )
    } else {
        stet_render::render_to_rgba_with_background(
            &display_list,
            pixel_w,
            pixel_h,
            effective_dpi,
            Some(doc.icc_cache()),
            no_aa,
            &stet_graphics::layer_set::LayerSet::new(),
            page_background(transparent),
        )
    };
    Ok((rgba, pixel_w, pixel_h))
}

#[expect(clippy::too_many_arguments)]
fn run_pdf_input_png(
    dpi: f64,
    file_args: &[String],
    page_filter: &Option<std::collections::HashSet<i32>>,
    no_aa: bool,
    transparent: bool,
    page_area: Option<PageArea>,
    box_snap: bool,
    use_viewport: bool,
    icc_cfg: &IccCliConfig,
    password: Option<&str>,
    target_width: Option<u32>,
    target_height: Option<u32>,
    output_template: Option<&stet_core::output_template::OutputTemplate>,
) {
    let icc_cache = build_icc_cache(icc_cfg);

    for filename in file_args {
        let data = std::fs::read(filename).unwrap_or_else(|e| {
            eprintln!("Error: cannot read '{}': {}", filename, e);
            std::process::exit(1);
        });

        let open_result = match password {
            Some(pw) => {
                PdfDocument::from_bytes_with_password(&data, icc_cache.clone(), pw.as_bytes())
            }
            None => PdfDocument::from_bytes_with_icc(&data, icc_cache.clone()),
        };
        let mut doc = open_result.unwrap_or_else(|e| {
            match e {
                stet_pdf_reader::PdfError::PasswordRequired => eprintln!(
                    "Error: '{}' is password-protected (use --password)",
                    filename
                ),
                _ => eprintln!("Error: cannot parse '{}': {}", filename, e),
            }
            std::process::exit(1);
        });
        if let Some(area) = page_area {
            doc.set_page_area(area);
        }
        // Each page's display list is rasterised at the resolution it was
        // built for and dropped, so an image need not be decoded beyond the
        // size it is drawn at.
        doc.set_image_resolution(stet_pdf_reader::ImageResolution::Rendered);
        doc.set_default_rendering_intent(icc_cfg.default_intent);
        // Opt-in: when `--use-output-intent` is set and the user didn't pin a
        // source CMYK profile via `--cmyk-profile`/`--output-profile`, prefer
        // the PDF's own `/OutputIntents[].DestOutputProfile`. Gated because
        // changing the CMYK→sRGB profile shifts every pixel and can expose
        // small CMYK-math drift that the system-default profile happens to
        // mask (e.g. GWG overprint swatches on PDFX-ready_Output-Test).
        if icc_cfg.use_output_intent
            && icc_cfg.source_cmyk_path().is_none()
            && doc.apply_output_intent_as_default_cmyk()
        {
            eprintln!("[ICC] Using PDF OutputIntent profile for {}", filename);
        }

        let output_base = filename
            .strip_suffix(".pdf")
            .or_else(|| filename.strip_suffix(".PDF"))
            .unwrap_or(filename);

        let start = std::time::Instant::now();
        let page_count = doc.page_count();
        // Unlike PostScript, a PDF's page count is known before rendering, so
        // a no-token `--output` on a multi-page selection can be refused up
        // front rather than after page 1 is already on disk.
        if let Some(t) = output_template
            && !t.has_page_token()
        {
            let selected = (0..page_count)
                .filter(|p| {
                    page_filter
                        .as_ref()
                        .is_none_or(|f| f.contains(&(*p as i32 + 1)))
                })
                .count();
            if selected > 1 {
                eprintln!(
                    "Error: --output '{}' has no '%d' page-number token, but {} pages \
were selected from '{}'",
                    t.raw(),
                    selected,
                    filename
                );
                eprintln!(
                    "help: use a template such as '{}', or select one page with --pages",
                    suggest_page_template(t.raw())
                );
                std::process::exit(1);
            }
        }
        eprintln!("\n{}", "=".repeat(60));
        eprintln!("Processing PDF: {} ({} pages)", filename, page_count);
        eprintln!("{}", "=".repeat(60));
        print_content_warnings(&doc);

        for page in 0..page_count {
            let page_1based = page as i32 + 1;
            if let Some(filter) = page_filter
                && !filter.contains(&page_1based)
            {
                continue;
            }

            // `--box-snap`: widen this page's area onto its own pixel grid, so the
            // area renders the pixels a full-page render has there.
            if box_snap && let Some(area) = page_area {
                doc.set_page_area(area);
                match doc.page_area_rect_on_pixel_grid(page, dpi) {
                    Ok(rect) => doc.set_page_area(PageArea::Rect(rect)),
                    Err(e) => {
                        eprintln!("  Page {}: render error: {}", page_1based, e);
                        continue;
                    }
                }
            }

            match render_pdf_page_to_rgba(
                &doc,
                page,
                dpi,
                no_aa,
                transparent,
                use_viewport,
                target_width,
                target_height,
            ) {
                Ok((rgba, w, h)) => {
                    let out_path = match output_template {
                        // Validated above: without a token exactly one page is
                        // selected, so the first-emitted index is always 1.
                        Some(t) => t.expand(page_1based, 1).unwrap_or_else(|e| {
                            eprintln!("Error: {}", e);
                            std::process::exit(1);
                        }),
                        None if page_count == 1 => format!("{}.png", output_base),
                        None => format!("{}-{:03}.png", output_base, page_1based),
                    };
                    if let Err(e) = write_png_file(&out_path, &rgba, w, h) {
                        eprintln!("Error: page {}: {}", page_1based, e);
                        std::process::exit(1);
                    }
                    eprintln!("  Page {}: {}x{} → {}", page_1based, w, h, out_path);
                }
                Err(e) => {
                    eprintln!("  Page {}: render error: {}", page_1based, e);
                }
            }
        }

        eprintln!(
            "PDF render time: {:.3} seconds",
            start.elapsed().as_secs_f64()
        );
    }
}

/// PDF input → PDF output. Mirrors `run_pdf_input_png`'s shape but feeds
/// each page's display list directly into `PdfDevice` instead of
/// rasterising. Content fidelity only — structural data (outline,
/// annotations, metadata, layers, AcroForm, embedded files) does not
/// round-trip in this stage.
fn run_pdf_input_pdf(
    file_args: &[String],
    icc_cfg: &IccCliConfig,
    page_filter: &Option<std::collections::HashSet<i32>>,
    password: Option<&str>,
    output_template: Option<&stet_core::output_template::OutputTemplate>,
    page_area: Option<PageArea>,
) {
    use stet_core::device::OutputDevice;

    let icc_cache = build_icc_cache(icc_cfg);

    for filename in file_args {
        let data = std::fs::read(filename).unwrap_or_else(|e| {
            eprintln!("Error: cannot read '{}': {}", filename, e);
            std::process::exit(1);
        });

        let open_result = match password {
            Some(pw) => {
                PdfDocument::from_bytes_with_password(&data, icc_cache.clone(), pw.as_bytes())
            }
            None => PdfDocument::from_bytes_with_icc(&data, icc_cache.clone()),
        };
        let mut doc = open_result.unwrap_or_else(|e| {
            match e {
                stet_pdf_reader::PdfError::PasswordRequired => eprintln!(
                    "Error: '{}' is password-protected (use --password)",
                    filename
                ),
                _ => eprintln!("Error: cannot parse '{}': {}", filename, e),
            }
            std::process::exit(1);
        });
        if let Some(area) = page_area {
            doc.set_page_area(area);
        }
        doc.set_default_rendering_intent(icc_cfg.default_intent);
        if icc_cfg.use_output_intent
            && icc_cfg.source_cmyk_path().is_none()
            && doc.apply_output_intent_as_default_cmyk()
        {
            eprintln!("[ICC] Using PDF OutputIntent profile for {}", filename);
        }

        // Default output path: `<base>-out.pdf` to avoid the default name
        // colliding with the input. If a user actually feeds us
        // `foo-out.pdf` the would-be output is `foo-out-out.pdf` which is
        // safe — the collision check below is the defense-in-depth.
        let output_path = match output_template {
            // One PDF holds every page, so the template is a plain path; a
            // `%d` token is rejected at the command line.
            Some(t) => t.expand(1, 1).unwrap_or_else(|e| {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }),
            None => {
                let base = filename
                    .strip_suffix(".pdf")
                    .or_else(|| filename.strip_suffix(".PDF"))
                    .unwrap_or(filename);
                format!("{}-out.pdf", base)
            }
        };

        // Refuse to overwrite the input. Compare canonical forms when
        // both exist on disk; fall back to a string compare otherwise.
        let same_path = match (
            std::fs::canonicalize(filename).ok(),
            std::fs::canonicalize(&output_path).ok(),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => std::path::Path::new(filename) == std::path::Path::new(&output_path),
        };
        if same_path {
            eprintln!(
                "Error: refusing to overwrite input '{}' (rename the input file)",
                filename
            );
            std::process::exit(1);
        }

        let start = std::time::Instant::now();
        let page_count = doc.page_count();
        eprintln!("\n{}", "=".repeat(60));
        eprintln!(
            "Processing PDF: {} ({} pages) → {}",
            filename, page_count, output_path
        );
        eprintln!("{}", "=".repeat(60));
        print_content_warnings(&doc);

        let mut device = PdfDevice::new(0, 0, 72.0);
        // The source PDF already constrains content to its page bounds, so
        // the writer must not inject an implicit page-box clip — it would
        // reappear as a spurious top-level `Clip` element when this output
        // is re-parsed and perturb overprint / transparency-group decisions.
        device.set_emit_page_box_clip(false);
        let output_intents = doc.output_intents();
        if !output_intents.is_empty() {
            device.set_output_intents(output_intents);
        }
        let mut pages_emitted = 0;

        for page in 0..page_count {
            let page_1based = page as i32 + 1;
            if let Some(filter) = page_filter
                && !filter.contains(&page_1based)
            {
                continue;
            }

            let (w_pts, h_pts) = match doc.page_size(page) {
                Ok(sz) => sz,
                Err(e) => {
                    eprintln!("  Page {}: page_size error: {}", page_1based, e);
                    continue;
                }
            };

            let rendered = doc.render_page(page, 72.0);
            print_content_warnings(&doc);
            let display_list = match rendered {
                Ok(dl) => dl,
                Err(e) => {
                    eprintln!("  Page {}: render error: {}", page_1based, e);
                    continue;
                }
            };

            // dpi=72 above means the DisplayList is in points, drawn at the
            // page's exact size; the device is at dpi=72 too (scale = 1.0
            // throughout), so the page is its own size, not rounded.
            device.set_page_size_in_points(w_pts, h_pts);

            if let Err(e) = device.replay_and_show(display_list, &output_path) {
                eprintln!("  Page {}: replay error: {}", page_1based, e);
                continue;
            }
            pages_emitted += 1;
            eprintln!("  Page {}: {:.0}x{:.0} pts", page_1based, w_pts, h_pts);
        }

        if pages_emitted == 0 {
            eprintln!("Error: no pages emitted for '{}'", filename);
            std::process::exit(1);
        }

        if let Err(e) = device.finish() {
            eprintln!("Error: writing '{}': {}", output_path, e);
            std::process::exit(1);
        }

        eprintln!(
            "PDF rewrite time: {:.3} seconds",
            start.elapsed().as_secs_f64()
        );
    }
}

/// Write RGBA data to a PNG file.
///
/// Fails rather than panics: the size comes from the page, and a page
/// smaller than half a pixel at the chosen resolution has none to write.
fn write_png_file(path: &str, rgba: &[u8], width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err(format!(
            "cannot write '{path}': the page is {width}x{height} pixels at this resolution"
        ));
    }
    let file = std::fs::File::create(path).map_err(|e| format!("cannot create '{path}': {e}"))?;
    let w = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Default);
    encoder.set_adaptive_filter(png::AdaptiveFilterType::Adaptive);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("cannot write '{path}': {e}"))?;
    writer
        .write_image_data(rgba)
        .map_err(|e| format!("cannot write '{path}': {e}"))
}

/// Locate the `resources/` directory relative to the executable.
///
/// Walks up from the executable's directory (up to 5 levels) looking for a
/// `resources/` subdirectory. Does NOT search CWD — that would pick up
/// other projects' resources when running from their directories.
fn find_resource_path() -> Option<String> {
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(PathBuf::from);
        for _ in 0..5 {
            if let Some(ref d) = dir {
                let candidate = d.join("resources");
                if candidate.is_dir() {
                    return Some(candidate.to_string_lossy().to_string());
                }
                dir = d.parent().map(PathBuf::from);
            }
        }
    }

    None
}

/// Implementation of the `stet inspect` subcommand. Parses its own narrow
/// argument set (a single file path plus optional `--password`) and
/// delegates the printing to [`inspect::run_inspect`].
fn run_inspect_subcommand(args: &[String]) -> i32 {
    let mut password: Option<String> = None;
    let mut path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--password" => {
                if i + 1 >= args.len() {
                    eprintln!("Error: --password requires a value");
                    return 1;
                }
                password = Some(args[i + 1].clone());
                i += 2;
            }
            "--help" | "-h" => {
                println!("stet inspect <file.pdf> [--password <pw>]");
                println!();
                println!("Prints a structural summary of a PDF: metadata, outline,");
                println!("annotations, form fields, embedded files, and parse warnings.");
                return 0;
            }
            other if other.starts_with('-') => {
                eprintln!("Error: unknown flag '{other}' for `stet inspect`");
                return 1;
            }
            _ => {
                if path.is_some() {
                    eprintln!("Error: `stet inspect` accepts a single file path");
                    return 1;
                }
                path = Some(args[i].clone());
                i += 1;
            }
        }
    }
    let Some(path) = path else {
        eprintln!("Error: `stet inspect` requires a file path");
        eprintln!("Usage: stet inspect <file.pdf> [--password <pw>]");
        return 1;
    };
    inspect::run_inspect(&path, password.as_deref().map(str::as_bytes))
}

/// Implementation of the `stet text` subcommand. Parses its own flags
/// and delegates to [`text::run_text`].
fn run_text_subcommand(args: &[String]) -> i32 {
    let mut options = text::TextOptions {
        pages: None,
        password: None,
        json: false,
        word_boxes: false,
        output: None,
        file_access: FileAccess::Full,
        file_permits: FilePermits::new(),
    };
    let mut path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if let Some(taken) =
            file_access_flag(args, i, &mut options.file_access, &mut options.file_permits)
        {
            i += taken;
            continue;
        }
        match args[i].as_str() {
            "--pages" => {
                let Some(spec) = args.get(i + 1) else {
                    eprintln!("Error: --pages requires a value");
                    return 1;
                };
                match parse_page_ranges(spec) {
                    Ok(pages) => options.pages = Some(pages),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        eprintln!("Expected format: 1-5, 3, 1-3,7,10-12");
                        return 1;
                    }
                }
                i += 2;
            }
            "--password" => {
                let Some(pw) = args.get(i + 1) else {
                    eprintln!("Error: --password requires a value");
                    return 1;
                };
                options.password = Some(pw.clone());
                i += 2;
            }
            "-o" | "--output" => {
                let Some(output) = args.get(i + 1) else {
                    eprintln!("Error: --output requires a value");
                    return 1;
                };
                options.output = Some(output.clone());
                i += 2;
            }
            "--json" => {
                options.json = true;
                i += 1;
            }
            "--word-boxes" => {
                options.word_boxes = true;
                i += 1;
            }
            "--help" | "-h" => {
                text::print_text_help();
                return 0;
            }
            other if other.starts_with('-') => {
                eprintln!("Error: unknown flag '{other}' for `stet text`");
                return 1;
            }
            _ => {
                if path.is_some() {
                    eprintln!("Error: `stet text` accepts a single file path");
                    return 1;
                }
                path = Some(args[i].clone());
                i += 1;
            }
        }
    }
    let Some(path) = path else {
        eprintln!("Error: `stet text` requires a file path");
        eprintln!(
            "Usage: stet text <FILE> [-o <PATH>] [--pages <SPEC>] [--password <PW>] \
             [--json [--word-boxes]]"
        );
        return 1;
    };
    if options.word_boxes && !options.json {
        eprintln!("Error: --word-boxes applies to --json output");
        return 1;
    }
    text::run_text(&path, &options)
}

#[cfg(test)]
mod tests {
    use super::{PageArea, compute_fit_dims, parse_box_spec, parse_page_size};

    const LETTER_W: f64 = 612.0;
    const LETTER_H: f64 = 792.0;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn fit_letter_portrait_into_256_square_is_height_constrained() {
        // Portrait Letter into 256x256 box: height 792pt is the long side,
        // so height caps at 256px; width scales proportionally.
        let (w, h, dpi) = compute_fit_dims(LETTER_W, LETTER_H, Some(256), Some(256));
        assert_eq!(h, 256);
        assert_eq!(w, 198); // 612 * 256/792 = 197.8...
        assert!(close(dpi, 256.0 * 72.0 / 792.0));
    }

    #[test]
    fn fit_letter_landscape_into_256_square_is_width_constrained() {
        let (w, h, dpi) = compute_fit_dims(LETTER_H, LETTER_W, Some(256), Some(256));
        assert_eq!(w, 256);
        assert_eq!(h, 198);
        assert!(close(dpi, 256.0 * 72.0 / 792.0));
    }

    #[test]
    fn width_only_preserves_aspect() {
        let (w, h, dpi) = compute_fit_dims(LETTER_W, LETTER_H, Some(512), None);
        assert_eq!(w, 512);
        assert_eq!(h, 663); // 792 * 512/612 = 662.588 → rounds to 663
        assert!(close(dpi, 512.0 * 72.0 / 612.0));
    }

    #[test]
    fn height_only_preserves_aspect() {
        let (w, h, dpi) = compute_fit_dims(LETTER_W, LETTER_H, None, Some(512));
        assert_eq!(h, 512);
        assert_eq!(w, 396); // 612 * 512/792 = 395.6...
        assert!(close(dpi, 512.0 * 72.0 / 792.0));
    }

    #[test]
    fn fit_preserves_minimum_dimension_of_one() {
        // A very tall skinny page fit into a box where the width would
        // round to zero should still produce at least 1x1.
        let (w, h, _dpi) = compute_fit_dims(1.0, 10000.0, Some(32), Some(32));
        assert!(w >= 1);
        assert!(h >= 1);
    }

    #[test]
    fn thumbnailer_128_bucket_letter_portrait() {
        // XDG "normal" bucket — matches what file manager thumbnailers request.
        let (w, h, dpi) = compute_fit_dims(LETTER_W, LETTER_H, Some(128), Some(128));
        assert_eq!(w, 99);
        assert_eq!(h, 128);
        assert!(close(dpi, 128.0 * 72.0 / 792.0)); // ~11.6
    }

    #[test]
    fn page_size_named_and_explicit() {
        assert_eq!(parse_page_size("a4"), Ok((595.0, 842.0)));
        assert_eq!(parse_page_size("LETTER"), Ok((612.0, 792.0)));
        assert_eq!(parse_page_size("620x1000"), Ok((620.0, 1000.0)));
        // Whitespace around the dimensions is tolerated.
        assert_eq!(parse_page_size(" 620 x 1000 "), Ok((620.0, 1000.0)));
        // Fractional points are legal — PostScript units are reals.
        assert_eq!(parse_page_size("100.5x200.25"), Ok((100.5, 200.25)));
    }

    #[test]
    fn box_spec_names_and_rectangles() {
        assert_eq!(parse_box_spec("art"), Ok(PageArea::ArtBox));
        assert_eq!(parse_box_spec("TRIM"), Ok(PageArea::TrimBox));
        assert_eq!(parse_box_spec(" media "), Ok(PageArea::MediaBox));
        assert_eq!(parse_box_spec("crop"), Ok(PageArea::CropBox));
        assert_eq!(parse_box_spec("bleed"), Ok(PageArea::BleedBox));
        assert_eq!(
            parse_box_spec("10, 20.5,300,-40"),
            Ok(PageArea::Rect([10.0, 20.5, 300.0, -40.0]))
        );
        assert!(parse_box_spec("artbox").is_err());
        assert!(parse_box_spec("1,2,3").is_err());
        assert!(parse_box_spec("1,2,3,4,5").is_err());
        assert!(parse_box_spec("0,0,0,100").is_err());
        assert!(parse_box_spec("0,0,nan,100").is_err());
        assert!(parse_box_spec("0,0,inf,100").is_err());
    }

    #[test]
    fn page_size_orientation_swaps_rather_than_rotates() {
        assert_eq!(parse_page_size("a4-landscape"), Ok((842.0, 595.0)));
        assert_eq!(parse_page_size("a4-portrait"), Ok((595.0, 842.0)));
        // Already in the requested orientation — no double swap.
        assert_eq!(parse_page_size("a4-landscape"), parse_page_size("842x595"));
        // `ledger` is landscape `tabloid`; asking for portrait swaps it back.
        assert_eq!(parse_page_size("ledger"), Ok((1224.0, 792.0)));
        assert_eq!(parse_page_size("ledger-portrait"), Ok((792.0, 1224.0)));
    }

    #[test]
    fn page_size_rejects_bad_input() {
        // A non-positive or non-finite page has no meaning.
        assert!(parse_page_size("0x100").is_err());
        assert!(parse_page_size("-5x10").is_err());
        assert!(parse_page_size("100x0").is_err());
        // Unknown name, and malformed WIDTHxHEIGHT.
        assert!(parse_page_size("bogus").is_err());
        assert!(parse_page_size("620x").is_err());
        assert!(parse_page_size("abcxdef").is_err());
        assert!(parse_page_size("").is_err());
        // The message names the alternatives, so the user can act on it.
        let msg = parse_page_size("bogus").unwrap_err();
        assert!(
            msg.contains("letter"),
            "message should list named sizes: {msg}"
        );
        assert!(
            msg.contains("WIDTHxHEIGHT"),
            "message should show the explicit form: {msg}"
        );
    }

    #[test]
    fn page_size_hyphen_only_special_for_orientation() {
        // A trailing token that is not an orientation is part of the name,
        // so it fails as an unknown size rather than being silently dropped.
        assert!(parse_page_size("a4-sideways").is_err());
    }
}

/// The source CMYK profile used when no option names one.
#[cfg(test)]
mod default_cmyk_profile_tests {
    use super::load_default_cmyk_profile;
    use stet_graphics::icc::IccCache;

    fn loaded(cache: &IccCache) -> &[u8] {
        assert!(
            cache.default_cmyk_hash().is_some(),
            "no CMYK profile loaded"
        );
        cache.system_cmyk_bytes().expect("profile bytes")
    }

    /// With no system profile, stet's own is used, not the PLRM formulas.
    #[test]
    fn no_system_profile_uses_stets_own() {
        let mut cache = IccCache::new();
        assert!(!load_default_cmyk_profile(&mut cache, None));
        assert_eq!(loaded(&cache), stet::embedded_resources::DEFAULT_CMYK_ICC);
    }

    /// A system profile that cannot be used is passed over for stet's own.
    #[test]
    fn an_unusable_system_profile_uses_stets_own() {
        let mut cache = IccCache::new();
        assert!(!load_default_cmyk_profile(
            &mut cache,
            Some(b"not a profile")
        ));
        assert_eq!(loaded(&cache), stet::embedded_resources::DEFAULT_CMYK_ICC);
    }

    /// A system profile is preferred to stet's own.
    #[test]
    fn a_system_profile_is_used() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../stet-graphics/tests/data/cmyk_intent/split.icc");
        let system = std::fs::read(path).expect("test profile");
        let mut cache = IccCache::new();
        assert!(load_default_cmyk_profile(&mut cache, Some(&system)));
        assert_eq!(loaded(&cache), system.as_slice());
    }
}
