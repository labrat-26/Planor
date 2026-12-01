//! `planor-rec`: record the desktop on one clock, then check Planor's claims against pixels.

use clap::{Parser, Subcommand};
use planor_rec::{analyze, capture, pipe, prune, record, review, ring, util};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "planor-rec",
    version,
    about = "Planor screen recorder and pixel analyzer"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Record all monitors (or one) until `stop`, Ctrl+C or Ctrl+Alt+Shift+R.
    Record {
        /// Recording directory (created if missing).
        #[arg(long)]
        out: PathBuf,
        /// Also record the microphone to audio.wav (16 kHz mono).
        #[arg(long)]
        mic: bool,
        /// Microphone dshow device name (default: the AMD array, else the first audio device).
        #[arg(long)]
        mic_device: Option<String>,
        /// `all` or a monitor index (see meta.json after a run).
        #[arg(long, default_value = "all")]
        monitors: String,
        /// Frames per second on the constant timeline (default: the highest refresh rate of any monitor).
        #[arg(long)]
        fps: Option<u32>,
        /// Planor trace to copy into the recording instead of %LOCALAPPDATA%\planor\trace.log
        /// (an isolated test daemon writes its trace elsewhere).
        #[arg(long)]
        trace: Option<PathBuf>,
        /// Write this text as a marker at the start (a test name).
        #[arg(long)]
        mark: Option<String>,
        /// Pipe name suffix, so `stop`/`mark --pipe <name>` can address this recorder when several run.
        #[arg(long)]
        pipe: Option<String>,
        /// Do not register the global hotkeys (a test recorder next to a manual one).
        #[arg(long)]
        no_hotkeys: bool,
        /// Stop cleanly once the video/audio files reach this size.
        #[arg(long)]
        max_size_mb: Option<u64>,
        /// Stop cleanly after this many minutes.
        #[arg(long)]
        max_minutes: Option<f64>,
        /// x264 preset. ultrafast is the default because veryfast cannot keep up with three monitors of live
        /// motion on this machine (it drops frames); veryfast makes files about half the size.
        #[arg(long, default_value = "ultrafast")]
        preset: String,
        /// Use lossless RGB H.264 instead of lossy YUV for exact pixel checks.
        #[arg(long)]
        lossless: bool,
        /// Threads per FFmpeg encoder (0 = x264 decides: about one per core and much more memory).
        #[arg(long, default_value_t = 4)]
        encoder_threads: u32,
    },
    /// Stop a running recorder.
    Stop {
        /// Pipe name suffix given to `record --pipe`.
        #[arg(long)]
        pipe: Option<String>,
    },
    /// Add a timeline marker: `planor-rec mark "window stuck"`.
    Mark {
        /// Pipe name suffix given to `record --pipe`.
        #[arg(long)]
        pipe: Option<String>,
        /// Marker text (joined with spaces).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Analyze a recording: writes report.json, report.md and suspects/.
    Analyze {
        dir: PathBuf,
        /// Planor trace to use instead of the one in the recording or in %LOCALAPPDATA%.
        #[arg(long)]
        trace: Option<PathBuf>,
    },
    /// Copy only the flagged suspect crops (no video) into <dir>\review\ with a manifest and a narrow
    /// prompt for a Haiku subagent. Never sends anything anywhere.
    ReviewPack {
        dir: PathBuf,
        /// Most images in the pack.
        #[arg(long, default_value_t = 12)]
        max_images: usize,
        /// Also include `unmeasurable` suspects (failures only by default).
        #[arg(long)]
        include_unmeasurable: bool,
    },
    /// Live contract check for the scenario tests: the test opens and closes contract segments over the pipe
    /// (`seg-begin <json>`, `seg-end`); every composition shown while one is open is compared pixel-exactly.
    Watch {
        #[arg(long)]
        out: PathBuf,
        /// Pipe name suffix (`\.\pipe\planor-rec-<name>`).
        #[arg(long)]
        pipe: Option<String>,
        /// planor.exe used to read (never change) the user's own daemon's overlay, which is masked.
        #[arg(long)]
        planor: Option<PathBuf>,
        /// Stop by itself after this long.
        #[arg(long, default_value_t = 600)]
        max_seconds: u64,
    },
    /// Build `<dir>/run.db` from a verify, watch, or ring-dump directory (optionally pairing an external `obs.jsonl`),
    /// and optionally print a QPC-correlated summary of findings against nearby spans (`--correlate`).
    Rundb {
        /// Run or ring-dump directory.
        dir: PathBuf,
        /// Optional external `obs.jsonl` to join into `run.db` (e.g. for a ring dump).
        #[arg(long)]
        obs: Option<PathBuf>,
        /// Print a QPC correlation summary of findings vs spans (replaces `scripts/correlate.ps1`).
        #[arg(long)]
        correlate: bool,
        /// Half-window in ms around each finding for `--correlate`.
        #[arg(long, default_value_t = 50)]
        window_ms: i64,
    },
    /// Frame-exact visual verification: pattern windows tiled by Planor, every frame of every monitor checked on
    /// the GPU against the pattern and Planor's placements (docs/VISUAL_VERIFICATION_PLAN.md).
    Verify {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 15)]
        seconds: u64,
        /// Pattern windows to open (1-6).
        #[arg(long, default_value_t = 3)]
        windows: u32,
        /// planor.exe of the instance under test (enables the observation stream and plan checks).
        #[arg(long)]
        planor: Option<PathBuf>,
        /// Send Alt+Left/Right through Planor every 400 ms.
        #[arg(long)]
        drive: bool,
        #[arg(long, default_value_t = 2)]
        border_px: i32,
        #[arg(long, default_value_t = 8)]
        radius_px: i32,
        /// Check the pointer's pixels too (default: masked).
        #[arg(long)]
        include_pointer: bool,
        /// Check the taskbars too (default: masked).
        #[arg(long)]
        include_taskbar: bool,
        /// Self-test: inject a fault the run must catch (stray_border, taskbar_border, skip_step; Planor-side faults
        /// go through PLANOR_FAULT, see scriptsverify-visual.ps1 -Inject).
        #[arg(long)]
        inject: Option<String>,
        /// Baseline: run the scene and driving without capture (Planor's JANK marks only).
        #[arg(long)]
        no_capture: bool,
        /// Add an always-on-top pattern window over the tiles: Planor must never paint over it.
        #[arg(long)]
        privileged: bool,
    },
    /// Print where the outline fit finds a rectangle in each frame between two times (a diagnostic).
    Probe {
        dir: PathBuf,
        #[arg(long)]
        monitor: u32,
        /// Desktop rectangle `x,y,w,h` to look for.
        #[arg(long, allow_hyphen_values = true)]
        rect: String,
        /// Milliseconds since the recording start.
        #[arg(long)]
        from_ms: i64,
        #[arg(long)]
        to_ms: i64,
        /// Also print the wallpaper/window runs along this desktop y row.
        #[arg(long, allow_hyphen_values = true)]
        row: Option<i32>,
    },
    /// Delete the oldest recordings in a folder, keeping the newest N.
    Prune {
        /// Folder that contains recording folders (each with a meta.json).
        dir: PathBuf,
        #[arg(long)]
        keep: usize,
        /// Only list what would be deleted.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run a continuous rolling video/event ring buffer (default 10 s at the highest monitor refresh rate).
    Ring {
        /// Rolling window duration in seconds (2..120).
        #[arg(long, default_value_t = 10)]
        seconds: u32,
        /// Capture frame rate on the ring timeline (default: the highest refresh rate of any monitor).
        #[arg(long)]
        fps: Option<u32>,
        /// `all` or a monitor index.
        #[arg(long, default_value = "all")]
        monitors: String,
        /// x264 preset.
        #[arg(long, default_value = "ultrafast")]
        preset: String,
        /// Threads per FFmpeg encoder.
        #[arg(long, default_value_t = 2)]
        encoder_threads: u32,
        /// Pipe name suffix (defaults to `ring`, listening on `\\.\pipe\planor-rec-ring`).
        #[arg(long)]
        pipe: Option<String>,
        /// Optional trace file to tail into dumps (defaults to `%LOCALAPPDATA%\planor\trace.log`).
        #[arg(long)]
        trace: Option<PathBuf>,
        /// Scratch directory for temporary rolling TS segments.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Frame capture source (`dxgi` for real desktop, `synthetic` for headless/pipeline checks).
        #[arg(long, value_enum, default_value_t = ring::RingSource::Dxgi)]
        source: ring::RingSource,
        /// Resolution `WxH` per monitor when `--source synthetic` is used.
        #[arg(long, default_value = "640x360", value_parser = ring::parse_synthetic_size)]
        synthetic_size: (u32, u32),
        /// Number of simulated monitors (1..=3) when `--source synthetic` is used.
        #[arg(long, default_value_t = 1)]
        synthetic_monitors: u32,
    },
    /// Dump the active ring buffer window into `<out>` (`video-N.mp4`, `frames-N.csv`, `events.jsonl`, `meta.json`).
    Dump {
        /// Target folder for the dumped clip.
        #[arg(long)]
        out: PathBuf,
        /// Reason tag recorded in `meta.json` and `events.jsonl`.
        #[arg(long)]
        reason: Option<String>,
        /// Pipe name suffix (defaults to `ring`).
        #[arg(long)]
        pipe: Option<String>,
    },
    /// Query live CPU, memory, disk and frame stats of a running `planor-rec ring`.
    RingStatus {
        /// Pipe name suffix (defaults to `ring`).
        #[arg(long)]
        pipe: Option<String>,
    },
}

fn unreachable_recorder(
    pipe_name: &Option<String>,
    e: std::io::Error,
) -> Box<dyn std::error::Error + Send + Sync> {
    util::fmt_err(format!(
        "could not reach a recorder on {}: {e}",
        pipe::pipe_path(pipe_name.as_deref())
    ))
}

/// The highest current refresh rate of any connected monitor (owner rule: always record at that rate), 60 if
/// none can be read.
fn max_refresh_hz() -> u32 {
    use windows_sys::Win32::Graphics::Gdi::*;
    unsafe extern "system" fn each(
        m: HMONITOR,
        _: HDC,
        _: *mut windows_sys::Win32::Foundation::RECT,
        data: isize,
    ) -> i32 {
        unsafe {
            let best = &mut *(data as *mut u32);
            let mut info: MONITORINFOEXW = std::mem::zeroed();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(m, &mut info.monitorInfo) != 0 {
                let mut mode: DEVMODEW = std::mem::zeroed();
                mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
                if EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode)
                    != 0
                    && mode.dmDisplayFrequency > 1
                {
                    *best = (*best).max(mode.dmDisplayFrequency);
                }
            }
            1
        }
    }
    let mut best = 0u32;
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(each),
            &mut best as *mut u32 as isize,
        )
    };
    if best == 0 { 60 } else { best.clamp(10, 360) }
}
fn main() {
    capture::dpi_aware();
    let result = match Cli::parse().command {
        Command::Record {
            out,
            mic,
            mic_device,
            monitors,
            fps,
            trace,
            mark,
            pipe,
            no_hotkeys,
            max_size_mb,
            max_minutes,
            preset,
            lossless,
            encoder_threads,
        } => record::run(record::RecordArgs {
            out,
            mic,
            mic_device,
            monitors,
            fps: fps.unwrap_or_else(max_refresh_hz),
            trace,
            mark,
            pipe,
            no_hotkeys,
            max_size_mb,
            max_minutes,
            preset,
            lossless,
            encoder_threads,
        }),
        Command::Stop { pipe } => pipe::send("stop", pipe.as_deref())
            .map(|reply| println!("{reply}"))
            .map_err(|e| unreachable_recorder(&pipe, e)),
        Command::Mark { pipe, text } => {
            let text = text.join(" ");
            pipe::send(&format!("mark {text}"), pipe.as_deref())
                .map(|reply| println!("{reply}"))
                .map_err(|e| unreachable_recorder(&pipe, e))
        }
        Command::Watch {
            out,
            pipe,
            planor,
            max_seconds,
        } => planor_rec::watch::run(planor_rec::watch::Options {
            out,
            pipe,
            planor,
            max_seconds,
        })
        .map_err(|e| util::fmt_err(e.to_string())),
        Command::Rundb {
            dir,
            obs,
            correlate,
            window_ms,
        } => planor_rec::rundb::build_with_obs(&dir, obs.as_deref())
            .and_then(|counts| {
                if correlate {
                    let lines = planor_rec::rundb::correlate_report(&dir, window_ms, 25)?;
                    for l in lines {
                        println!("{l}");
                    }
                } else {
                    let summary: Vec<String> = counts
                        .into_iter()
                        .filter(|(_, n)| *n > 0)
                        .map(|(k, n)| format!("{k}={n}"))
                        .collect();
                    println!(
                        "run.db: {} ({})",
                        dir.join("run.db").display(),
                        if summary.is_empty() {
                            "empty".into()
                        } else {
                            summary.join(" ")
                        }
                    );
                }
                Ok(())
            })
            .map_err(|e| util::fmt_err(e.to_string())),
        Command::Verify {
            out,
            seconds,
            windows,
            planor,
            drive,
            border_px,
            radius_px,
            include_pointer,
            include_taskbar,
            inject,
            no_capture,
            privileged,
        } => planor_rec::verify::run(planor_rec::verify::Options {
            out,
            seconds,
            windows,
            planor,
            drive,
            border_px,
            radius_px,
            include_pointer,
            include_taskbar,
            inject,
            no_capture,
            privileged,
        })
        .map_err(|e| util::fmt_err(e.to_string())),
        Command::Analyze { dir, trace } => analyze::run(&dir, trace.as_deref()),
        Command::ReviewPack {
            dir,
            max_images,
            include_unmeasurable,
        } => review::run_with(&dir, max_images, include_unmeasurable),
        Command::Probe {
            dir,
            monitor,
            rect,
            from_ms,
            to_ms,
            row,
        } => {
            let parts: Vec<i32> = rect
                .split(",")
                .filter_map(|v| v.trim().parse().ok())
                .collect();
            if parts.len() != 4 {
                Err(util::fmt_err("--rect must be x,y,w,h"))
            } else {
                analyze::probe(
                    &dir,
                    monitor,
                    planor_rec::Rect::new(parts[0], parts[1], parts[2], parts[3]),
                    from_ms,
                    to_ms,
                    row,
                )
            }
        }
        Command::Prune { dir, keep, dry_run } => prune::run(&dir, keep, dry_run),
        Command::Ring {
            seconds,
            fps,
            monitors,
            preset,
            encoder_threads,
            pipe,
            trace,
            dir,
            source,
            synthetic_size,
            synthetic_monitors,
        } => ring::run(ring::RingArgs {
            seconds,
            fps: fps.unwrap_or_else(max_refresh_hz),
            monitors,
            preset,
            encoder_threads,
            pipe,
            trace,
            dir,
            source,
            synthetic_size,
            synthetic_monitors,
        }),
        Command::Dump { out, reason, pipe } => {
            ring::send_dump(&out, reason.as_deref(), pipe.as_deref())
        }
        Command::RingStatus { pipe } => ring::send_status(pipe.as_deref()),
    };
    if let Err(e) = result {
        eprintln!("planor-rec: {e}");
        std::process::exit(1);
    }
}
