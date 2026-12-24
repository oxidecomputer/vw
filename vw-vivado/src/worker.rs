// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! Vivado worker process: spawn under a PTY, accept the shim's
//! loopback connection, drive the request/response loop.
//!
//! Vivado is spawned with its stdin/stdout/stderr attached to a
//! pseudo-terminal slave (via [`portable_pty`]). The PTY matters:
//! when stdout is a pipe, glibc puts it in full-block-buffering mode
//! and Vivado's banner / source-echo / info messages don't appear
//! until ~4 KB accumulates, which kills the `--verbose` UX. With a
//! PTY Vivado sees a TTY on stdout and switches to line buffering,
//! so output streams as it's produced. `portable_pty` works on Linux
//! and macOS via Unix PTYs, and on Windows via ConPTY.

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use portable_pty::{
    native_pty_system, Child as PtyChild, CommandBuilder, MasterPty, PtySize,
};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpListener;
use tracing::{debug, warn};
use vw_eda::{
    BackendError, EdaBackend, EvalOutput, Request, RequestOp, Response,
    ResponseResult, StdoutSink, StreamKind, WireMessage,
};

/// Embedded shim TCL. Written to a temp file at worker startup and
/// passed to `vivado -source`.
const SHIM_TCL: &str = include_str!("../shim/vivado-shim.tcl");

/// How long to wait for the shim to connect back to our loopback
/// listener. Vivado's startup takes most of this on a cold cache; on
/// a warm cache it's a few seconds.
const SHIM_CONNECT_TIMEOUT: Duration = Duration::from_secs(180);

// --- TEMPORARY DIAGNOSTIC ---------------------------------------------
//
// Timing log to disentangle three arrival questions:
//
//   1. When did Vivado *write* the bytes to the PTY? (pump_read /
//      pump_send events — captured on the pump thread.)
//   2. When did our select loop *pull* them from the pty_rx
//      channel? (pty_rx_recv events.)
//   3. When did the protocol Response arrive relative to those?
//      (response_arrival events.)
//
// Answering "is a late error message A) already-written-but-not-
// pumped, or B) not-yet-written-by-Vivado?" needs the delta between
// (1) and (3). Writing to `/tmp/vw-timing.log` so it survives the
// TUI's alternate-screen mode. Remove this block (and its callers)
// once we've settled the timing question.
fn vw_timing_log(event: &str, len: usize, preview: &str) {
    use std::io::Write;
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    let elapsed_us = start.elapsed().as_micros();
    // Only write if the env var opts in — no forced disk I/O in
    // normal runs.
    static ENABLED: OnceLock<bool> = OnceLock::new();
    let enabled =
        *ENABLED.get_or_init(|| std::env::var("VW_TIMING_LOG").is_ok());
    if !enabled {
        return;
    }
    static FILE: OnceLock<std::sync::Mutex<Option<std::fs::File>>> =
        OnceLock::new();
    let file_slot = FILE.get_or_init(|| {
        std::sync::Mutex::new(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("/tmp/vw-timing.log")
                .ok(),
        )
    });
    if let Ok(mut guard) = file_slot.lock() {
        if let Some(f) = guard.as_mut() {
            let clean: String =
                preview.chars().filter(|c| *c != '\n').take(140).collect();
            let _ = writeln!(f, "{elapsed_us:>10} {event} len={len} {clean}");
            let _ = f.flush();
        }
    }
}

/// Spawn-time configuration for [`VivadoBackend`].
#[derive(Clone, Default)]
pub struct VivadoConfig {
    /// Override the `vivado` executable path. If `None`, resolution
    /// order is `$VW_VIVADO`, then a `vivado` lookup on `$PATH`, then
    /// a `vivado_lab` lookup on `$PATH` (lab machines carry only the
    /// Lab Edition).
    pub vivado: Option<PathBuf>,
    /// Working directory for the spawned process. If `None`, a
    /// scratch tempdir is created so Vivado's incidental files don't
    /// litter the user's cwd.
    pub working_dir: Option<PathBuf>,
    /// When `true`, forward Vivado's PTY output (banner, source-echo,
    /// info messages) as it's produced. When `false` (default), the
    /// bytes are read and discarded so they don't pollute either of
    /// vw's output streams. User TCL `puts` is always captured per-
    /// eval via the shim and streamed in the protocol, independent
    /// of this setting.
    ///
    /// Where the verbose output goes depends on [`verbose_log`](Self::verbose_log):
    /// when set, lines stream into that file; when unset, they go
    /// to vw's stderr.
    pub verbose: bool,
    /// When `true`, every Vivado-formatted message
    /// (`INFO:`/`WARNING:`/`ERROR:`/`CRITICAL WARNING:`) gets the
    /// Tcl call stack appended as `at <file>:<line> in ::proc`
    /// continuation lines. When `false` (default), stacks are
    /// attached only to WARNINGs and ERRORs — INFO messages render
    /// as a single line. INFOs are noisy under heavy Vivado
    /// activity (CIPS customization can emit dozens per call) and
    /// the stack adds little signal compared to the message text;
    /// power users diagnosing why a particular INFO fires can flip
    /// this on with `--info-with-stack`.
    pub info_with_stack: bool,
    /// Optional path to a log file for verbose output. When set,
    /// supersedes the default stderr destination — necessary for
    /// the REPL, which owns the terminal in alternate-screen mode
    /// and would corrupt the TUI rendering if anyone wrote raw
    /// bytes to stderr mid-frame. The file is created (or
    /// truncated) at spawn time and flushed per-line so it's safe
    /// to `tail -f` from another terminal.
    pub verbose_log: Option<PathBuf>,
    /// Optional path to a byte-perfect raw log of Vivado's PTY
    /// output. When set, every byte the PTY pump reads is teed to
    /// this file BEFORE any line-splitting, classification, or
    /// filtering — the file is the ground truth of what Vivado
    /// emitted this session. Callers are responsible for making
    /// the parent directory exist; the convention is
    /// `<workspace>/target/logs/vivado-<timestamp>.log`, produced
    /// by [`raw_log_path_for_workspace`]. Distinct from
    /// [`verbose_log`], which only captures unclassified firehose
    /// output routed through the classifier.
    pub raw_log: Option<PathBuf>,
    /// Optional RPC handler for shim-initiated calls (`vw::…`
    /// procs that reach back into Rust for values Vivado can't
    /// provide). Dispatched from the proto-read task per inbound
    /// [`vw_eda::protocol::RpcCall`]. When `None`, any RPC call
    /// from the shim is answered with "no RPC handler
    /// configured".
    pub rpc_handler: Option<std::sync::Arc<dyn crate::RpcHandler>>,
    /// When set, spawn creates an in-memory Vivado project with
    /// the given (project_name, target_part) as soon as Vivado is
    /// ready to accept commands. Eliminates the "no open project"
    /// bootstrap problem for `ip::check` / `get_ipdefs` — those
    /// commands need a project (the IP catalog is per-part).
    /// Composes with `@test(dedicated-eda part=…)` where the test
    /// runner overrides the part for isolated tests.
    pub auto_project: Option<AutoProject>,
    /// The toolchain the workspace asks for. Spawning fails if the Vivado
    /// that starts is some other release, rather than building with it.
    ///
    /// `None` accepts whatever is installed.
    pub toolchain: Option<vw_lib::Toolchain>,
}

/// Auto-created in-memory Vivado project. Materialized inside
/// [`VivadoBackend::spawn`] via
/// `create_project -in_memory -name <name> -part <part>` as soon
/// as the shim connects. Removes the need for every htcl entry to
/// bootstrap a project by hand and unblocks IP-catalog queries at
/// module load time.
#[derive(Clone, Debug)]
pub struct AutoProject {
    /// Project name shown to Vivado. Typically the workspace name.
    pub name: String,
    /// Full Vivado part specifier
    /// (e.g. `xcvm3358-vsvh1747-2M-e-S`).
    pub part: String,
    /// `None` → `create_project -in_memory` (the legacy path,
    /// kept for `vw test` isolation — persisted state would
    /// cross-contaminate parallel `@test(dedicated-eda)` runs
    /// and dirty the workspace with test scratch).
    ///
    /// `Some(dir)` → on-disk Vivado project at
    /// `<dir>/<name>/<name>.xpr`. If that `.xpr` already exists
    /// the spawn bootstrap runs `open_project` (warm path); if
    /// it doesn't exist we `create_project -name <name> -dir
    /// <dir>` + immediately `set_property source_mgmt_mode
    /// None [current_project]` so Vivado's auto-scan doesn't
    /// swallow out-of-fileset files like `vw::make_wrapper`'s
    /// `target/ip/<ip>/wrapper.vhd` into `xil_defaultlib`.
    /// Callers are responsible for staleness invalidation (see
    /// `vw_lib::project_needs_wipe`) — the worker takes whatever
    /// state is on disk as-is.
    pub persist_dir: Option<PathBuf>,
    /// The session's hold on its build directory (see
    /// [`vw_lib::lock_build_dir`]). The backend keeps it until it is
    /// dropped, so the directory stays this session's for as long as
    /// its Vivado runs. `None` for projects nothing else can reach (the
    /// in-memory ones `vw test` makes).
    pub lock: Option<std::sync::Arc<vw_lib::BuildLock>>,
}

/// Vivado [`EdaBackend`] implementation.
pub struct VivadoBackend {
    child: Option<Box<dyn PtyChild + Send + Sync>>,
    /// Master end of the PTY. Kept alive so the slave (Vivado) doesn't
    /// receive EOF on its stdin.
    _master: Box<dyn MasterPty + Send>,
    /// Protocol-socket line reader. Backed by a background task
    /// (spawned in [`Self::new`]) that owns the `BufReader` and
    /// forwards each newline-terminated frame here.
    ///
    /// Why the task exists: `BufReader::read_line` is
    /// **cancellation-unsafe** per tokio's docs — if it's the
    /// event in a `tokio::select!` and another branch fires
    /// first, the future is dropped, any bytes already accumulated
    /// into the internal buffer are lost, and the BufReader is left
    /// in an unspecified state where subsequent reads return
    /// incorrect data. Our eval loop races protocol reads against
    /// `pty_rx.recv()` in a biased `select!`, so a big-enough
    /// response (`props::get` returns ~25 KB Properties reprs)
    /// crossing a PTY-line arrival used to corrupt the buffer and
    /// produce "malformed message from shim" parse errors
    /// truncated mid-JSON. Reading through a channel makes the
    /// select's read side cancellation-safe.
    proto_read:
        tokio::sync::mpsc::UnboundedReceiver<Result<String, std::io::Error>>,
    _proto_read_task: Option<tokio::task::JoinHandle<()>>,
    proto_write: OwnedWriteHalf,
    /// Shim-initiated RPC handler (see [`crate::RpcHandler`]).
    /// Consulted by [`Self::dispatch_rpc_call`] for every inbound
    /// [`WireMessage::Rpc`]. `None` (the default) → RPCs return
    /// "no RPC handler configured" error.
    rpc_handler: Option<std::sync::Arc<dyn crate::RpcHandler>>,
    next_id: AtomicU64,
    stdout_pump: Option<std::thread::JoinHandle<()>>,
    stdout_sink: Option<StdoutSink>,
    /// Lines the PTY pump has read from Vivado's process stdout, in
    /// arrival order. Drained during eval so Vivado's own message
    /// system (ERROR/WARNING/CRITICAL WARNING/INFO) reaches the
    /// stdout sink alongside user `puts` output — otherwise the
    /// "earlier errors" Vivado refers to when failing a command are
    /// invisible to the caller.
    pty_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// Mirrors [`VivadoConfig::verbose`]. When true, PTY lines that
    /// don't classify (banner, source-echo, idle chatter) are
    /// surfaced — to [`verbose_log`](Self::verbose_log) if set,
    /// otherwise to vw's stderr. Classified lines always route
    /// through the message filter regardless of verbose.
    verbose: bool,
    /// Optional log file the verbose firehose streams into. The
    /// REPL uses this so verbose output doesn't blow through its
    /// TUI alternate screen by hitting stderr.
    verbose_log: Option<BufWriter<File>>,
    /// Off by default. When true (set via the
    /// `VW_TRACE_MESSAGE_SOURCES` env var at spawn time), emit a
    /// gray `[vw-pty]` Info line before every classified PTY
    /// chunk so the caller can see which path produced it.
    /// Useful for diagnosing "where is this warning coming from?"
    /// questions; noisy enough that it shouldn't be on by
    /// default.
    trace_message_sources: bool,
    /// Brief-buffer classifier for multi-line PTY warnings. See
    /// [`PtyClassifier`] for the merging semantics.
    pty_classifier: PtyClassifier,
    /// Stack of ready-to-use frame sets sent by the shim via
    /// `__VW_CTX_*` PTY markers. Each entry is a set of frames
    /// captured at a nesting level: outer entries are older, the
    /// top is the innermost currently-executing wrap (a user proc's
    /// body, or a wrapped `set_property` / `generate_netlist_ip`
    /// call). When a Warning/Error chunk lands without its own
    /// trace, the top entry's frames get appended as `\n  at
    /// <frame>` lines — that's what lets the REPL show "this
    /// IP_Flow warning came from configure_cips →
    /// create_versal_cips → set_property" even though Vivado's C++
    /// never went through our Tcl stack capture. Nesting matters
    /// because user procs call each other and each level's marker
    /// wraps the next; a single active slot would clobber outer
    /// context when the inner call returned mid-warning-emission.
    pty_context_stack: Vec<Vec<String>>,
    /// Frames currently being assembled between
    /// `__VW_CTX_BEGIN__` and `__VW_CTX_READY__`. Pushed onto
    /// `pty_context_stack` atomically on READY so a partial
    /// marker stream can't leak half-formed traces into emitted
    /// warnings. Scalar (not per-nesting-level) because BEGIN and
    /// READY are emitted synchronously in a single Tcl step — the
    /// shim never emits a nested BEGIN before its outer READY.
    building_pty_context: Vec<String>,
    _shim_dir: TempDir,
    /// Latched when we detect the shim has been torn down (via
    /// the `Vivado%` prompt landing in the PTY during an eval —
    /// see the shim-died detector in `read_response_for`).
    /// Once set, every subsequent `eval` returns a fast-fail
    /// error instead of writing the request into an orphaned
    /// socket that nobody will ever read. Cleared when the
    /// shim is successfully respawned via
    /// [`Self::respawn_shim`].
    shim_dead: bool,
    /// Absolute path of the shim `.tcl` file inside `_shim_dir`.
    /// Needed by [`Self::respawn_shim`] to write
    /// `source <path>\n` back to Vivado's interactive PTY prompt
    /// after Ctrl-C's `interp cancel -unwind` blew the shim's
    /// dispatch loop out from under us. Vivado keeps the same
    /// `VW_PROTOCOL_ADDR` env var across shim `source`s, so the
    /// respawn re-connects to the listener below.
    shim_path: PathBuf,
    /// Held-open listener so [`Self::respawn_shim`] can accept a
    /// second connection on the same port. Original spawn takes
    /// the first accept; if that shim dies to a cancel, the
    /// re-sourced shim connects again here.
    listener: Option<TcpListener>,
    _scratch_dir: Option<TempDir>,
    /// `true` when the process on the other end is Vivado Lab
    /// Edition (`vivado_lab`): hardware manager only, no synthesis
    /// toolchain, so [`VivadoConfig::auto_project`] is ignored.
    lab: bool,
    /// Held, never read: see [`AutoProject::lock`].
    _lock: Option<std::sync::Arc<vw_lib::BuildLock>>,
}

impl VivadoBackend {
    /// Spawn a Vivado worker under a PTY, wait for the shim to
    /// connect back on our loopback listener, and return once we're
    /// ready to accept [`EdaBackend::eval`] calls.
    pub async fn spawn(config: VivadoConfig) -> Result<Self, BackendError> {
        let vivado_path = resolve_vivado(&config)?;

        let shim_dir = tempfile::Builder::new()
            .prefix("vw-vivado-shim-")
            .tempdir()
            .map_err(BackendError::Io)?;
        let shim_path = shim_dir.path().join("vivado-shim.tcl");
        tokio::fs::write(&shim_path, SHIM_TCL)
            .await
            .map_err(BackendError::Io)?;

        // cwd resolution order:
        //   1. Explicit `config.working_dir` — caller override,
        //      used verbatim.
        //   2. Persisted on-disk project's own dir
        //      (`<persist>/<name>`) — when `auto_project` sets
        //      `persist_dir`. This anchors Vivado's runtime path
        //      resolution to the project's own location, which
        //      eliminates `[Vivado 12-13650] IP file has been moved
        //      from its original location` warnings the OOC
        //      child-synth of `synth_ip` was firing when cwd sat
        //      in a sibling tempdir. Any incidental files Vivado
        //      writes to cwd (vivado.jou, vivado.log, .Xil/,
        //      webtalk.log) land inside the project dir under
        //      `<ws>/target/vw-project/<name>/` — which is
        //      `.gitignore`d by design, so the cluttering is
        //      isolated to a machine-local dir.
        //   3. Fresh tempdir — the `vw test` and legacy
        //      `-in_memory` paths (`persist_dir = None`) keep
        //      full isolation because they intentionally have no
        //      on-disk project home.
        let (cwd, scratch_dir) =
            match (&config.working_dir, &config.auto_project) {
                (Some(dir), _) => (dir.clone(), None),
                (None, Some(ap)) if ap.persist_dir.is_some() => {
                    let persist = ap.persist_dir.as_ref().unwrap();
                    let project_cwd = persist.join(&ap.name);
                    // `prepare_vw_project_dir` (caller-side) already
                    // ensures `<persist>` exists and is wiped-on-stale,
                    // but the per-name subdir may not exist yet on a
                    // cold create path — Vivado spawns before
                    // `create_project -dir <persist>/<name>` runs.
                    std::fs::create_dir_all(&project_cwd)
                        .map_err(BackendError::Io)?;
                    (project_cwd, None)
                }
                (None, _) => {
                    let tmp = tempfile::Builder::new()
                        .prefix("vw-vivado-cwd-")
                        .tempdir()
                        .map_err(BackendError::Io)?;
                    (tmp.path().to_path_buf(), Some(tmp))
                }
            };

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(BackendError::Io)?;
        let local_addr = listener.local_addr().map_err(BackendError::Io)?;
        debug!(?vivado_path, ?shim_path, ?cwd, %local_addr, "spawning vivado worker");

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| {
                BackendError::Worker(format!("openpty failed: {e}"))
            })?;

        // `-mode tcl` keeps Vivado alive as a long-running TCL
        // interpreter; once the shim's socket loop takes over, Vivado
        // never returns to its interactive prompt.
        let mut cmd = CommandBuilder::new(&vivado_path);
        cmd.arg("-mode");
        cmd.arg("tcl");
        cmd.arg("-nojournal");
        cmd.arg("-nolog");
        cmd.arg("-source");
        cmd.arg(&shim_path);
        cmd.env("VW_PROTOCOL_ADDR", local_addr.to_string());
        // Read by the shim's `is_vivado_message` / stack-attach
        // logic to decide whether INFO-level messages get stacks
        // attached. WARNING / ERROR / CRITICAL always do.
        cmd.env(
            "VW_INFO_WITH_STACK",
            if config.info_with_stack { "1" } else { "0" },
        );
        // Diagnostic knobs — propagate whatever the shell set so
        // `VW_TRACE_STACK_CAPTURE=1 vw run …` (or the REPL
        // equivalent) reaches the shim. portable-pty inherits by
        // default on unix, but pass-through explicitly keeps the
        // contract obvious.
        if let Ok(v) = std::env::var("VW_TRACE_STACK_CAPTURE") {
            cmd.env("VW_TRACE_STACK_CAPTURE", v);
        }
        // Keep Vivado out of the per-user Tcl Store data under
        // `~/.Xilinx`. Vivados starting together on a fresh home all
        // create it at once, and the losers fail to load bundled Tcl
        // apps (Common 17-685 on `xilinx::questa` during
        // `create_project`). A session starts several — one per IP
        // job, and one per variant when variants build side by side.
        // AMD's workaround for exactly this is AR 63253. An explicit
        // setting in the caller's environment wins.
        if std::env::var_os("XILINX_LOCAL_USER_DATA").is_none() {
            cmd.env("XILINX_LOCAL_USER_DATA", "no");
        }
        cmd.cwd(&cwd);

        let child = pair.slave.spawn_command(cmd).map_err(|e| {
            BackendError::Worker(format!(
                "failed to spawn vivado at {}: {}",
                vivado_path.display(),
                e
            ))
        })?;
        // Release our handle to the slave so the master sees EOF
        // when the child exits.
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().map_err(|e| {
            BackendError::Worker(format!("pty reader clone failed: {e}"))
        })?;
        // Open the raw byte-log if the caller asked for one.
        // Parent-directory creation is the caller's job — see
        // `raw_log_path_for_workspace`; here we just open (creating
        // the file, truncating on repeat) and wrap for buffered
        // per-chunk flush. Failure to open bubbles as a spawn
        // error rather than silently disabling the log — the
        // caller opted in, so a broken opt-in should be loud.
        let raw_log: Option<BufWriter<File>> = config
            .raw_log
            .as_ref()
            .map(|p| File::create(p).map(BufWriter::new))
            .transpose()
            .map_err(BackendError::Io)?;
        let (pty_tx, pty_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let stdout_pump = spawn_stdout_pump(reader, pty_tx, raw_log);

        // Wait for the shim to connect. Borrow `&mut listener` so
        // it stays alive for [`Self::respawn_shim`] to re-accept
        // on the same port after a cancel-induced shim teardown.
        let accept_result =
            tokio::time::timeout(SHIM_CONNECT_TIMEOUT, listener.accept()).await;
        let stream = match accept_result {
            Ok(Ok((stream, _peer))) => stream,
            Ok(Err(e)) => return Err(BackendError::Io(e)),
            Err(_) => {
                return Err(BackendError::Worker(
                    "timed out waiting for shim to connect".into(),
                ));
            }
        };
        stream.set_nodelay(true).map_err(BackendError::Io)?;
        debug!("shim connected");

        let (read_half, write_half) = stream.into_split();
        // Move BufReader::read_line onto a dedicated task so its
        // cancellation-unsafe nature can't corrupt state when the
        // eval loop's `select!` fires a different branch mid-read.
        // See the field-doc on `proto_read` for the failure mode.
        let (proto_tx, proto_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut proto_buf = BufReader::new(read_half);
        let _proto_read_task = tokio::spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                match proto_buf.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => {
                        if proto_tx.send(Ok(line.clone())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = proto_tx.send(Err(e));
                        break;
                    }
                }
            }
        });
        let trace_message_sources = std::env::var("VW_TRACE_MESSAGE_SOURCES")
            .map(|v| {
                let v = v.trim();
                !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
            })
            .unwrap_or(false);

        let verbose_log = config
            .verbose_log
            .as_ref()
            .map(|p| File::create(p).map(BufWriter::new))
            .transpose()
            .map_err(BackendError::Io)?;

        let mut backend = Self {
            child: Some(child),
            _master: pair.master,
            proto_read: proto_rx,
            _proto_read_task: Some(_proto_read_task),
            proto_write: write_half,
            rpc_handler: config.rpc_handler.clone(),
            next_id: AtomicU64::new(1),
            stdout_pump: Some(stdout_pump),
            stdout_sink: None,
            pty_rx,
            verbose: config.verbose,
            verbose_log,
            trace_message_sources,
            pty_classifier: PtyClassifier::new(PTY_CONTINUATION_WINDOW),
            pty_context_stack: Vec::new(),
            building_pty_context: Vec::new(),
            _shim_dir: shim_dir,
            _scratch_dir: scratch_dir,
            shim_dead: false,
            shim_path: shim_path.clone(),
            listener: Some(listener),
            lab: false,
            _lock: config.auto_project.as_ref().and_then(|ap| ap.lock.clone()),
        };
        // Vivado Lab Edition is the hardware manager without the
        // implementation toolchain: no synthesis, and `create_project`
        // takes no `-part`. Detect it by the toolchain being absent
        // rather than by executable name, so `$VW_VIVADO` pointing at
        // a symlink or wrapper still gets it right. `synth_design` is
        // registered at startup in full Vivado (unlike the
        // hardware-manager commands, which load on first use, so
        // `info commands` can't be trusted for those).
        {
            use vw_eda::EdaBackend as _;
            let probe = backend
                .eval("llength [info commands ::synth_design]")
                .await
                .map_err(|e| {
                    BackendError::Worker(format!("probing Vivado edition: {e}"))
                })?;
            backend.lab = probe.value.trim() == "0";
        }
        // Asked of the Vivado that started rather than worked out from its
        // path: `$VW_VIVADO` may be a wrapper or a symlink, and an update
        // changes the release without moving the install. Before the project
        // is opened, because a newer Vivado upgrades what it opens.
        //
        // Not for the Lab Edition, which builds nothing.
        if let (Some(wanted), false) = (&config.toolchain, backend.lab) {
            use vw_eda::EdaBackend as _;
            let reported =
                backend.eval("version -short").await.map_err(|e| {
                    BackendError::Worker(format!(
                        "asking Vivado its version: {e}"
                    ))
                })?;
            check_toolchain(wanted, reported.value.trim(), &vivado_path)?;
        }
        // Auto-create (or reopen) the Vivado project if the caller
        // specified one. Runs BEFORE we return to the caller so the
        // first user eval sees an existing project — `ip::check` /
        // `get_ipdefs` / etc. work without special-casing.
        //
        // Three branches keyed on `persist_dir`:
        //   * `None` → legacy `create_project -in_memory`. Kept for
        //     `vw test` isolation.
        //   * `Some(dir)` with an existing `<dir>/<name>/<name>.xpr`
        //     → `open_project` (warm path — Vivado restores the
        //     full BD/XCI/`ipshared` graph without us hand-
        //     serializing it). If Vivado rejects the file (version
        //     mismatch, truncated write, etc.) we log a warning,
        //     wipe the dir, and fall through to the fresh-create
        //     branch in the same session so users don't have to
        //     intervene manually.
        //   * `Some(dir)` otherwise → `create_project -name <n>
        //     -dir <dir>`. Immediately follow with
        //     `set_property source_mgmt_mode None
        //     [current_project]`: default is `All`, which would
        //     auto-import every `.vhd` Vivado finds under the
        //     project dir into `xil_defaultlib` — including
        //     `vw::make_wrapper`'s out-of-fileset
        //     `target/ip/<ip>/wrapper.vhd` files. That fights the
        //     "deliberately do NOT `-import`" model make_wrapper
        //     relies on.
        //
        // All branches then force `TARGET_LANGUAGE VHDL` — `vw` is
        // VHDL-first, and the default Verilog would silently emit
        // `_wrapper.v` files that downstream tools looking for
        // `.vhd` fail on with an unhelpful "no wrapper found".
        //
        // Lab Edition gets no project at all: its work is JTAG
        // through the hardware manager, which needs none, and it
        // can't create one for a part anyway.
        if backend.lab {
            if let Some(ap) = &config.auto_project {
                debug!(
                    name = %ap.name,
                    part = %ap.part,
                    "vivado lab edition: not creating a project"
                );
            }
        } else if let Some(ap) = &config.auto_project {
            use vw_eda::EdaBackend as _;
            let tcl = match &ap.persist_dir {
                None => format!(
                    "create_project -in_memory -name {{{name}}} \
                     -part {{{part}}}\n\
                     set_property TARGET_LANGUAGE VHDL [current_project]",
                    name = ap.name,
                    part = ap.part,
                ),
                Some(dir) => {
                    // Vivado's `create_project -dir D -name N`
                    // places `N.xpr` + `N.srcs` + `N.cache` +
                    // `N.hw` + `N.ip_user_files` + `N.gen`
                    // DIRECTLY under D — flat, not nested in
                    // `D/N/`. Nesting is what we want (clean
                    // `remove_dir_all` on invalidation, doesn't
                    // fight sibling artifacts), so we pass `D/N`
                    // as the `-dir` argument and let Vivado
                    // scatter its per-project files inside that.
                    let per_name = dir.join(&ap.name);
                    let xpr = per_name.join(format!("{}.xpr", ap.name));
                    if xpr.exists() {
                        // Warm path. On failure we `catch` and fall
                        // through to a fresh create in the same eval
                        // so the session stays usable even if the
                        // on-disk project got corrupted.
                        //
                        // Intentionally NO `set_property
                        // source_mgmt_mode None`: the earlier
                        // migration set it defensively to keep
                        // `vw::make_wrapper`'s workspace-side
                        // wrapper (`target/ip/<ip>/wrapper.vhd`)
                        // from being auto-imported into
                        // `xil_defaultlib`, but that's already
                        // prevented by `-import false` in
                        // `vw::make_wrapper` itself. With `None`,
                        // Vivado also stops adding IP-generated
                        // RTL under `.gen/sources_1/ip/<ip>/synth/`
                        // to the synth fileset, so `synth_design`
                        // fails to find `entity xil_defaultlib.<ip>`
                        // — regressing top-level IPs like
                        // `primary_clock`.
                        format!(
                            "if {{[catch {{open_project {{{xpr}}}}} err]}} {{\n  \
                             puts \"WARNING: open_project failed ({xpr}): \
                             $err — recreating\"\n  \
                             file delete -force {{{per_name}}}\n  \
                             file mkdir {{{per_name}}}\n  \
                             create_project -name {{{name}}} -part {{{part}}} \
                             -dir {{{per_name}}}\n  \
                             }}\n\
                             set_property TARGET_LANGUAGE VHDL [current_project]",
                            xpr = xpr.display(),
                            per_name = per_name.display(),
                            name = ap.name,
                            part = ap.part,
                        )
                    } else {
                        format!(
                            "file mkdir {{{per_name}}}\n\
                             create_project -name {{{name}}} -part {{{part}}} \
                             -dir {{{per_name}}}\n\
                             set_property TARGET_LANGUAGE VHDL [current_project]",
                            per_name = per_name.display(),
                            name = ap.name,
                            part = ap.part,
                        )
                    }
                }
            };
            backend.eval(&tcl).await.map_err(|e| {
                BackendError::Worker(format!(
                    "auto-creating Vivado project (name={}, part={}, \
                     persist_dir={:?}): {e}",
                    ap.name, ap.part, ap.persist_dir,
                ))
            })?;
        }
        Ok(backend)
    }

    /// The Vivado child process's OS pid, if the child is still
    /// alive. Callers use this to send SIGINT for eval
    /// cancellation — see [`Self::interrupt`] for the mechanism
    /// and design assumptions.
    pub fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|c| c.process_id())
    }

    /// Cancel the current in-flight Tcl eval WITHOUT killing the
    /// Vivado session. Sends `SIGINT` to the child; Vivado's Tcl
    /// runtime installs a `SIGINT` handler that traps the signal
    /// into `interp cancel`, so the mechanism is:
    ///
    /// 1. Vivado receives `SIGINT` in the middle of executing the
    ///    current eval body (a `synth_ip`, a long `get_pins
    ///    -hierarchical`, whatever).
    /// 2. Tcl catches the signal, sets the "cancel" flag on the
    ///    active interpreter, and the currently-executing script
    ///    returns with `TCL_ERROR` / message `"interrupted"`.
    /// 3. Our shim wraps every user eval in `catch`, so the error
    ///    is caught, wrapped into a protocol response, and sent
    ///    back over the wire. The eval returns from the caller's
    ///    perspective as a normal [`vw_eda::BackendError::Tcl`]
    ///    with the interrupted message.
    /// 4. Vivado's outer read loop is untouched — it goes right
    ///    back to reading the next request from the shim's
    ///    protocol socket. Project state, IP synth results, all
    ///    open designs survive.
    ///
    /// Same semantics as pressing Ctrl-C on an interactive
    /// `vivado -mode tcl` console: the running command aborts,
    /// the Tcl prompt returns.
    ///
    /// **Signals the process group, not the process.** Vivado on
    /// disk is a bash wrapper (`~/Xilinx/…/bin/vivado`) that runs
    /// `loader -exec vivado …` without `exec`, so bash sticks
    /// around as the child we spawned, and the actual Vivado
    /// runtime is a grandchild via loader. If we `kill(pid,
    /// SIGINT)` we hit bash-running-a-script, which normally does
    /// NOT forward SIGINT to its children — the signal dies with
    /// bash's SIGINT-default handling and Vivado never sees it.
    ///
    /// portable-pty sets each spawned command up as its own
    /// session leader with a fresh PGID = its own pid, and
    /// descendants inherit that PGID unless they explicitly call
    /// `setpgrp`. So `kill(-pid, SIGINT)` — i.e. signalling the
    /// negative-of-pid, which POSIX interprets as "the process
    /// group with this ID" — reaches bash, loader, and Vivado
    /// all at once. Bash is a no-op recipient (script mode
    /// SIGINT); loader relays; Vivado's Tcl runtime catches it
    /// and does the `interp cancel`.
    ///
    /// **Design assumption**: SIGINT-under-PTY behaves the same
    /// as SIGINT-on-console. Historically true for Vivado 2020+
    /// (we're on 2025.1). If a future release drops that
    /// handling, callers see `interrupt()` return without
    /// actually cancelling — the current eval keeps running. We
    /// have no clean fallback in that world; the eval would have
    /// to be killed via full backend restart.
    ///
    /// Returns the pid (== pgid) we signalled so callers can log
    /// something meaningful ("interrupted eval on pid 12345").
    /// Returns `None` if the child is already gone — in which
    /// case there's nothing to interrupt anyway.
    ///
    /// Unix-only. Windows has no analogue that reliably pumps
    /// into the child's Tcl signal handler, and every vw
    /// interactive user is on Unix; when Windows matters we'll
    /// add a ConPTY-native cancellation path.
    #[cfg(unix)]
    pub fn interrupt(&self) -> Option<u32> {
        let pid = self.child_pid()?;
        interrupt_process_group(pid);
        Some(pid)
    }

    /// Windows stub: no-op. See the unix variant's doc for the
    /// eval-cancellation model.
    #[cfg(not(unix))]
    pub fn interrupt(&self) -> Option<u32> {
        None
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn write_request(
        &mut self,
        req: &Request,
    ) -> Result<(), BackendError> {
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        self.proto_write.write_all(line.as_bytes()).await?;
        self.proto_write.flush().await?;
        Ok(())
    }

    /// Read messages until we get the response that matches
    /// `expected_id`. Stream notifications for the same id are routed
    /// to [`Self::stdout_sink`] if set, or accumulated into the
    /// returned `String` if not.
    ///
    /// While waiting, the worker also drains the PTY channel — so
    /// Vivado's own `send_msg_id` output (ERROR/WARNING/CRITICAL
    /// WARNING/INFO lines printed to the process stdout, not through
    /// the shim's `puts` interception) reaches the same sink and
    /// gets attributed to the in-flight eval. Without this, the
    /// "earlier errors" Vivado refers to when a command fails are
    /// invisible to the caller.
    async fn read_response_for(
        &mut self,
        expected_id: u64,
    ) -> Result<(Response, String), BackendError> {
        let mut accumulated = String::new();
        let mut line = String::new();
        // Whether the PTY pump is still running. Once it has gone, its
        // channel answers every poll at once with `None`; left in a
        // `biased` select that branch would win forever and the protocol
        // socket would never be read again — a loop that spins without end,
        // holding the session's build directory, waiting for an answer it
        // has stopped listening for.
        let mut pty_open = true;
        loop {
            line.clear();
            // Race the protocol socket against the PTY channel. The
            // protocol path eventually terminates the loop (a
            // Response arrives); PTY lines are forwarded as
            // best-effort context until then.
            tokio::select! {
                biased;
                pty = self.pty_rx.recv(), if pty_open => {
                    let Some(pty_line) = pty else {
                        // Pump exited: Vivado's PTY closed.
                        // Stop trying to drain it but keep waiting
                        // for a Response on the protocol socket —
                        // most teardown sequences send the
                        // shutdown ack before the PTY EOFs.
                        pty_open = false;
                        continue;
                    };
                    vw_timing_log(
                        "pty_rx_recv",
                        pty_line.len(),
                        &pty_line,
                    );
                    // Shim-died detector. When Vivado catches Ctrl-C
                    // during a long C++ command (`place_design`,
                    // `phys_opt_design`, ...), its signal handler
                    // does `interp cancel -unwind` — and -unwind
                    // rips through EVERYTHING, including the shim's
                    // `while {1}` dispatch loop AND the `source`
                    // that loaded it. Vivado then drops to its
                    // interactive `Vivado%` prompt with no shim
                    // running, so our protocol socket is orphaned:
                    // no response will ever come for this id, and
                    // `read_response_for` would hang forever.
                    //
                    // Vivado announces the shim-source unwind with a
                    // very specific `[Common 17-344] 'source' was
                    // cancelled` line — precise (per-command
                    // cancellation like `'opt_design' was cancelled`
                    // is a different scope; only `'source'` means
                    // the shim's own `source $shim_path` was
                    // unwound). Match on that substring rather
                    // than on the `Vivado% ` prompt itself — the
                    // prompt has no trailing newline, so the
                    // line-buffered PTY pump never delivers it
                    // to us.
                    if pty_line.contains("'source' was cancelled")
                    {
                        // Shim died. Try to re-establish it in
                        // place — Vivado's C++ state (project,
                        // IP catalog, loaded designs) survives
                        // an `interp cancel -unwind`, only the
                        // Tcl-level shim/user state is lost.
                        // Fast respawn keeps the Vivado process
                        // warm (avoids the ~minutes-long
                        // startup) at the cost of user Tcl
                        // bindings needing to be reloaded.
                        self.shim_dead = true;
                        let respawn = self.respawn_shim().await;
                        let recovery = match respawn {
                            Ok(()) => "shim was respawned; \
                                Vivado process + project state \
                                preserved, but Tcl-level proc \
                                bindings and session vars are \
                                gone — re-source your entry \
                                htcl to restore them",
                            Err(_) => "shim respawn failed; \
                                session is unusable — exit vw \
                                and re-launch (`:exit` in the \
                                REPL, then `vw repl` / `vw run` \
                                again)",
                        };
                        return Err(BackendError::Tcl {
                            message: format!(
                                "vivado shim was torn down by \
                                 Ctrl-C cancellation (Vivado's \
                                 `interp cancel -unwind` blew \
                                 through the shim's dispatch \
                                 loop). {recovery}."
                            ),
                            code: Some("VW_SHIM_DEAD".to_string()),
                            info: None,
                            stdout: std::mem::take(&mut accumulated),
                        });
                    }
                    self.handle_pty_line_during_eval(
                        &pty_line,
                        &mut accumulated,
                    );
                    continue;
                }
                read = self.proto_read.recv() => {
                    // `recv()` on `UnboundedReceiver` is
                    // cancellation-safe (per tokio's docs on
                    // mpsc::Receiver::recv), so a losing branch
                    // in this `select!` just drops a poll — no
                    // in-flight bytes to corrupt.
                    let Some(res) = read else {
                        return Err(BackendError::Worker(
                            "vivado shim closed protocol socket".into(),
                        ));
                    };
                    let Ok(l) = res else {
                        return Err(BackendError::Io(res.unwrap_err()));
                    };
                    line = l;
                }
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: WireMessage =
                serde_json::from_str(trimmed).map_err(|e| {
                    BackendError::Worker(format!(
                        "malformed message from shim: {e}; payload={trimmed}"
                    ))
                })?;
            match msg {
                WireMessage::Stream(s) if s.id == expected_id => {
                    if let Some(sink) = self.stdout_sink.as_mut() {
                        // Default: shim-stream chunks are user
                        // `puts` output (StreamKind::Stdout). But
                        // our send_msg_id override in the shim
                        // also emits via this path — those chunks
                        // start with a Vivado-standard severity
                        // prefix (`WARNING:`/`ERROR:`/etc.) which
                        // we re-use the PTY-line classifier to
                        // detect.
                        let kind = classify_chunk_for_sink(&s.data);
                        // Provenance marker (opt-in via
                        // VW_TRACE_MESSAGE_SOURCES), only on
                        // classified (non-Stdout) chunks — plain
                        // user output doesn't benefit from a
                        // "came via the shim" tag, but a warning
                        // does so the user can tell it from a
                        // PTY-routed one.
                        if self.trace_message_sources
                            && kind != StreamKind::Stdout
                        {
                            sink(
                                StreamKind::Info,
                                &format!(
                                    "[vw-shim-stream] \
                                     classified-as={kind:?}\n"
                                ),
                            );
                        }
                        sink(kind, &s.data);
                    } else {
                        // Same separator rule as `emit_pty_chunk` —
                        // if the shim's incoming chunk is a
                        // classified WARNING/ERROR and the tail of
                        // `accumulated` isn't newline-terminated,
                        // inject one so the failure-block renderer
                        // sees line-bounded messages instead of
                        // `…clk_in1ERROR:…` smashes.
                        let kind = classify_chunk_for_sink(&s.data);
                        if matches!(
                            kind,
                            StreamKind::Warning | StreamKind::Error
                        ) && !accumulated.is_empty()
                            && !accumulated.ends_with('\n')
                        {
                            accumulated.push('\n');
                        }
                        accumulated.push_str(&s.data);
                    }
                }
                WireMessage::Stream(s) => {
                    warn!(
                        got = s.id,
                        expected = expected_id,
                        "stream id mismatch; discarding"
                    );
                }
                WireMessage::Response(r) if r.id == expected_id => {
                    vw_timing_log(
                        "response_arrival",
                        trimmed.len(),
                        &format!(
                            "id={} kind={}",
                            r.id,
                            match &r.result {
                                ResponseResult::Ok { .. } => "Ok",
                                ResponseResult::Err { .. } => "Err",
                            }
                        ),
                    );
                    // Force-flush any buffered PTY message — a
                    // classified line that arrived right before
                    // the Vivado response would otherwise linger
                    // in the classifier until the next eval's
                    // drain. Flushing here means the user always
                    // sees every classified message attributable
                    // to the eval before the eval's result.
                    if let Some((kind, text)) = self.pty_classifier.flush() {
                        self.emit_pty_chunk(kind, &text, &mut accumulated);
                    }
                    return Ok((r, accumulated));
                }
                WireMessage::Response(r) => {
                    warn!(
                        got = r.id,
                        expected = expected_id,
                        "response id mismatch; discarding"
                    );
                }
                WireMessage::Rpc(call) => {
                    // Shim-initiated RPC (a `vw::…` proc reaching
                    // back into Rust). Dispatch synchronously here
                    // — we're the only reader of `proto_read`
                    // during an eval, and we're the writer of
                    // `proto_write` too, so replying inline keeps
                    // ownership simple and avoids a second writer
                    // task. The htcl caller is blocked on
                    // `gets $sock` waiting for exactly this
                    // response; other in-flight RPCs on other
                    // evals aren't a concern (only one eval runs
                    // at a time on the shim).
                    self.dispatch_rpc_call(call).await?;
                }
            }
        }
    }

    /// Handle one inbound [`RpcCall`], write the response back to
    /// the shim.
    ///
    /// While the handler runs, whatever it sends through its
    /// [`crate::RpcContext`] goes to this worker's stream sink, as though
    /// this worker had printed it.
    async fn dispatch_rpc_call(
        &mut self,
        call: vw_eda::protocol::RpcCall,
    ) -> Result<(), BackendError> {
        let (output, mut produced) = tokio::sync::mpsc::unbounded_channel();
        let ctx = crate::RpcContext {
            output,
            caller_pid: self.child_pid(),
        };
        let handler = self.rpc_handler.clone();
        let method = call.method.clone();
        let answer = async move {
            match handler {
                Some(handler) => handler.call(&method, call.args, ctx).await,
                None => Err(format!(
                    "no RPC handler configured; can't answer '{method}'"
                )),
            }
        };
        tokio::pin!(answer);
        let result = loop {
            tokio::select! {
                result = &mut answer => break result,
                Some((kind, text)) = produced.recv() => {
                    if let Some(sink) = self.stdout_sink.as_mut() {
                        sink(kind, &text);
                    }
                }
            }
        };
        while let Ok((kind, text)) = produced.try_recv() {
            if let Some(sink) = self.stdout_sink.as_mut() {
                sink(kind, &text);
            }
        }
        let resp = match result {
            Ok(value) => Response::ok(call.id, value),
            Err(msg) => Response::err(
                call.id,
                vw_eda::protocol::ErrorPayload {
                    message: msg,
                    code: None,
                    info: None,
                },
            ),
        };
        // Reuse the same write path Rust's own Requests take.
        // Writing to `proto_write` while `proto_read` is being
        // consumed here (we own both, we're inside `read_
        // response_for`) is safe: TCP is full-duplex and no other
        // task holds `proto_write` while `eval` is in progress.
        let mut line = serde_json::to_string(&resp)?;
        line.push('\n');
        self.proto_write.write_all(line.as_bytes()).await?;
        self.proto_write.flush().await?;
        Ok(())
    }

    /// Filter a PTY line received during an in-flight eval. Lines
    /// matching Vivado's standard message format are forwarded to
    /// the stdout sink (or accumulated when there's no sink);
    /// everything else (banner, source-echo, idle chatter) is
    /// dropped — or stderr-mirrored when `verbose` is set, so a
    /// user diagnosing a flaky eval can still get the full firehose.
    fn handle_pty_line_during_eval(
        &mut self,
        line: &str,
        accumulated: &mut String,
    ) {
        if self.consume_ctx_marker(line) {
            return;
        }
        if is_vivado_known_noise(line) {
            // Verbose still logs it so the transcript is intact
            // when someone's debugging what Vivado emitted.
            if self.verbose {
                self.write_verbose_line(line);
            }
            return;
        }
        let outcome =
            self.pty_classifier.handle(line, std::time::Instant::now());
        for (kind, text) in outcome.chunks {
            self.emit_pty_chunk(kind, &text, accumulated);
        }
        if !outcome.absorbed {
            // Unclassified PTY output DURING an eval — the tail
            // of a multi-line Vivado message that arrived after
            // the continuation window closed, or arbitrary
            // chatter the user's command triggered.
            // Route as Stdout so the user can SEE it in the
            // scrollback without it inheriting the previous
            // warning/error's styling. Verbose-log too, for
            // parity with the previous behavior.
            self.emit_pty_chunk(StreamKind::Stdout, line, accumulated);
            if self.verbose {
                self.write_verbose_line(line);
            }
        }
    }

    /// Recognize one of the `__VW_CTX_*` lines the shim emits
    /// around wrapped commands and user proc bodies. Returns
    /// `true` if the line was a marker (and should be swallowed);
    /// `false` if it's a normal PTY line for the classifier.
    ///
    /// The marker protocol is stack-based: BEGIN opens a new
    /// entry, FRAME lines accumulate into it, READY seals it onto
    /// `pty_context_stack`, END pops the top entry. Nested proc
    /// calls produce nested BEGIN/END pairs, and the top of the
    /// stack — the innermost wrap in flight — is what tags any
    /// traceless warning/error that arrives while it's active.
    fn consume_ctx_marker(&mut self, line: &str) -> bool {
        let stripped = line.trim_end_matches(['\r', '\n']);
        match stripped {
            "__VW_CTX_BEGIN__" => {
                self.building_pty_context.clear();
                true
            }
            "__VW_CTX_READY__" => {
                let frames = std::mem::take(&mut self.building_pty_context);
                self.pty_context_stack.push(frames);
                true
            }
            "__VW_CTX_END__" => {
                self.pty_context_stack.pop();
                // Defensively clear building too — a stray FRAME
                // that arrived after END shouldn't leak into the
                // next window.
                self.building_pty_context.clear();
                true
            }
            _ => {
                if let Some(frame) = stripped.strip_prefix("__VW_CTX_FRAME__:")
                {
                    self.building_pty_context.push(frame.to_string());
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Drain whatever PTY lines have queued up between evals. Two
    /// classes of line show up here in practice:
    ///
    /// 1. **Shim startup logs** (`[vw-shim] ...`) — emitted by
    ///    Vivado-startup-time code before the user's first eval.
    ///    Routed via the sink as Info so the user can see
    ///    whether the send_msg_id override installed.
    /// 2. **Vivado messages emitted between evals** (e.g., delayed
    ///    `WARNING:` from a previous eval's async work, or
    ///    initialization messages fired by Vivado without any
    ///    eval in flight). Same deal — route to sink so the user
    ///    sees them in scrollback.
    ///
    /// Unclassified lines (banner, source-echo, the Vivado prompt)
    /// still drop on the floor — or stderr-mirror if `verbose`.
    /// Forwarding those would flood scrollback.
    /// Post-Err PTY drain — see the call site in [`Self::eval`] for
    /// the timing rationale. Polls `pty_rx` with a 10 ms per-wait
    /// timeout so a quiescent channel exits fast; caps total wait
    /// at 50 ms so a truly stuck Vivado can't hold the REPL longer
    /// than that. Each retrieved line is fed through
    /// [`Self::handle_pty_line_during_eval`] — same code path as an
    /// in-flight eval — so marker BEGIN/END events pop the stack
    /// coherently and error messages carry the failed eval's
    /// frames when they reach the REPL sink.
    /// Recover from a cancelled-shim state. Called by
    /// [`Self::read_response_for`] when it sees the `Vivado%`
    /// prompt in the PTY — that means Vivado's SIGINT handler
    /// did `interp cancel -unwind` and the shim's dispatch loop
    /// unwound all the way through the `source` that loaded it,
    /// dropping Vivado back to interactive Tcl.
    ///
    /// Recovery steps:
    ///   1. Drop the orphaned protocol socket + its reader task.
    ///   2. Write `source <shim_path>\n` to the PTY master —
    ///      Vivado's interactive prompt sees it and re-runs the
    ///      shim. `VW_PROTOCOL_ADDR` is still set in the child
    ///      env, so the re-sourced shim connects back on the
    ///      same listener.
    ///   3. Accept the new connection (with the same connect
    ///      timeout as the initial spawn) and rewire
    ///      [`Self::proto_read`] / [`Self::proto_write`].
    ///   4. Clear [`Self::shim_dead`] so subsequent evals can
    ///      run.
    ///
    /// Post-condition: Vivado is warm — project, IP catalog,
    /// C++-level state all survive — but every Tcl-level user
    /// binding (proc definitions from htcl `src`, `set` vars,
    /// namespace state) is gone. Callers that had lowered
    /// procs into the session need to reload them.
    ///
    /// Returns `Ok(())` on successful respawn. On failure
    /// leaves `shim_dead` latched so future evals fast-fail
    /// with a clear error.
    async fn respawn_shim(&mut self) -> Result<(), BackendError> {
        // Cancel the old reader task so it doesn't fight the
        // new one when the old socket goes away.
        if let Some(handle) = self._proto_read_task.take() {
            handle.abort();
        }
        // Drop the old socket ends — closing our side lets any
        // buffered writes from the dead shim get discarded, and
        // the listener stays open on the same port for accept.
        // We can't literally "close" via `drop` here because
        // `proto_write` is not Option; replace it below when we
        // wire up the new stream.
        // Write the `source` line to the PTY. `_master.take_writer()`
        // returns a `Box<dyn Write>`; each call gives a fresh
        // handle so we can grab one just for this write.
        let mut writer = self._master.take_writer().map_err(|e| {
            BackendError::Worker(format!(
                "respawn_shim: cannot obtain PTY writer: {e}"
            ))
        })?;
        let source_cmd = format!("source {}\n", self.shim_path.display());
        use std::io::Write as _;
        writer.write_all(source_cmd.as_bytes()).map_err(|e| {
            BackendError::Worker(format!("respawn_shim: PTY write failed: {e}"))
        })?;
        writer.flush().map_err(|e| {
            BackendError::Worker(format!("respawn_shim: PTY flush failed: {e}"))
        })?;
        drop(writer);
        // Await the new shim's connection on the retained
        // listener.
        let listener = self.listener.as_ref().ok_or_else(|| {
            BackendError::Worker(
                "respawn_shim: no listener retained (backend was \
                 constructed without one)"
                    .into(),
            )
        })?;
        let accept_result =
            tokio::time::timeout(SHIM_CONNECT_TIMEOUT, listener.accept()).await;
        let stream = match accept_result {
            Ok(Ok((s, _peer))) => s,
            Ok(Err(e)) => return Err(BackendError::Io(e)),
            Err(_) => {
                return Err(BackendError::Worker(
                    "respawn_shim: timed out waiting for re-sourced \
                     shim to connect back"
                        .into(),
                ));
            }
        };
        stream.set_nodelay(true).map_err(BackendError::Io)?;
        let (read_half, write_half) = stream.into_split();
        let (proto_tx, proto_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut proto_buf = BufReader::new(read_half);
        let task = tokio::spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                match proto_buf.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => {
                        if proto_tx.send(Ok(line.clone())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = proto_tx.send(Err(e));
                        break;
                    }
                }
            }
        });
        self.proto_read = proto_rx;
        self.proto_write = write_half;
        self._proto_read_task = Some(task);
        self.shim_dead = false;
        Ok(())
    }

    async fn settle_late_pty_after_err(&mut self) {
        use std::time::{Duration, Instant};
        let mut sink_void = String::new();
        let hard_deadline = Instant::now() + Duration::from_millis(50);
        loop {
            let now = Instant::now();
            if now >= hard_deadline {
                break;
            }
            let per_wait = Duration::from_millis(10);
            match tokio::time::timeout(per_wait, self.pty_rx.recv()).await {
                Ok(Some(line)) => {
                    self.handle_pty_line_during_eval(&line, &mut sink_void);
                }
                _ => break, // idle window elapsed or channel closed
            }
        }
        // Flush any classifier-pending message so it emits with
        // THIS eval's context, not the next one's.
        if let Some((kind, text)) = self.pty_classifier.flush() {
            self.emit_pty_chunk(kind, &text, &mut sink_void);
        }
    }

    fn drain_pty_between_evals(&mut self) {
        // Force-flush any pending PTY message from the previous
        // eval first — if the eval ended right after a classified
        // line and before any continuation could arrive, we want
        // it surfaced before whatever the drain finds.
        let mut sink_void = String::new();
        if let Some((kind, text)) = self.pty_classifier.flush() {
            self.emit_pty_chunk(kind, &text, &mut sink_void);
        }
        while let Ok(line) = self.pty_rx.try_recv() {
            if self.consume_ctx_marker(&line) {
                continue;
            }
            let outcome =
                self.pty_classifier.handle(&line, std::time::Instant::now());
            for (kind, text) in outcome.chunks {
                self.emit_pty_chunk(kind, &text, &mut sink_void);
            }
            if !outcome.absorbed && self.verbose {
                self.write_verbose_line(&line);
            }
        }
        // Flush again at end of drain — a classified line that
        // landed right before the drain stopped might still be
        // buffered. No new lines will arrive before the next
        // eval's read_response_for, so we'd rather surface this
        // now than wait.
        if let Some((kind, text)) = self.pty_classifier.flush() {
            self.emit_pty_chunk(kind, &text, &mut sink_void);
        }
    }

    /// Write one verbose-firehose line — to the log file when
    /// configured, otherwise to vw's stderr. Used for unclassified
    /// PTY lines we'd otherwise discard. Errors silently because
    /// dropping a verbose line shouldn't break the eval.
    fn write_verbose_line(&mut self, line: &str) {
        if let Some(w) = self.verbose_log.as_mut() {
            let _ = writeln!(w, "{line}");
            let _ = w.flush();
        } else {
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }

    /// Emit one classified PTY chunk: the optional gray provenance
    /// marker (when `trace_message_sources` is on) followed by the
    /// chunk itself. Used by both the in-eval and between-eval
    /// classification paths so the marker / sink-vs-accumulator
    /// rule lives in exactly one place.
    ///
    /// `[vw-*]` self-diagnostic chunks (shim install logs, future
    /// internal tracers) are suppressed unless trace is on. Most
    /// users don't care that the shim connected to a port and
    /// installed an override — that's housekeeping noise. When
    /// something goes wrong, set `VW_TRACE_MESSAGE_SOURCES=1` to
    /// surface both these chunks AND the per-message provenance
    /// markers.
    fn emit_pty_chunk(
        &mut self,
        kind: StreamKind,
        text: &str,
        accumulated: &mut String,
    ) {
        if !self.trace_message_sources && is_vw_log_chunk(text) {
            return;
        }
        // Tag warnings/errors that arrived without a trace with the
        // innermost active context (the top of `pty_context_stack`
        // — frames captured by the shim around the in-flight C++
        // call or user proc body). This is the path that resolves
        // "IP_Flow 19-7090" and friends — they go straight from
        // Vivado's C++ to the PTY, bypassing every Tcl-side
        // stack-capture hook.
        let tagged: String;
        let payload: &str = if let Some(frames) = self
            .pty_context_stack
            .last()
            .filter(|_| {
                matches!(kind, StreamKind::Warning | StreamKind::Error)
                    && !text.contains("\n  at ")
            })
            .filter(|f| !f.is_empty())
        {
            let trimmed = text.trim_end_matches('\n');
            let mut buf = String::with_capacity(text.len() + 80);
            buf.push_str(trimmed);
            for frame in frames {
                buf.push_str("\n  at ");
                buf.push_str(frame);
            }
            // Restore the trailing newline if the caller had one
            // — downstream chunk handling assumes line-terminated.
            if text.ends_with('\n') {
                buf.push('\n');
            }
            tagged = buf;
            &tagged
        } else {
            text
        };
        if let Some(sink) = self.stdout_sink.as_mut() {
            if self.trace_message_sources {
                sink(
                    StreamKind::Info,
                    &format!("[vw-pty] classified-as={kind:?}\n"),
                );
            }
            sink(kind, payload);
        } else {
            // A classified WARNING/ERROR is always the start of a
            // new logical message from Vivado. The PTY pump can
            // split chunks at arbitrary byte boundaries, so the
            // preceding chunk may lack a trailing newline — if we
            // just push_str, we get e.g. `/clocky/clk_in1ERROR: [BD
            // 41-1031]…` in the failure block. Inject a separator
            // so downstream renderers see line-bounded messages.
            if matches!(kind, StreamKind::Warning | StreamKind::Error)
                && !accumulated.is_empty()
                && !accumulated.ends_with('\n')
            {
                accumulated.push('\n');
            }
            accumulated.push_str(payload);
        }
    }
}

/// True when the chunk's first non-whitespace content matches one
/// of our `[vw-*]` self-diagnostic prefixes (see [`VW_LOG_PREFIXES`]).
/// Used by [`VivadoBackend::emit_pty_chunk`] to suppress these
/// chunks when trace isn't enabled.
pub(crate) fn is_vw_log_chunk(text: &str) -> bool {
    let trimmed = text.trim_start();
    VW_LOG_PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

/// True for lines Vivado is known to emit but which carry no signal
/// the user needs at REPL / `vw run` level. Filtered out during
/// eval (verbose mode still records them in the log). Keep this
/// list tight — filter only stuff Vivado has no knob for and no
/// downstream tool cares about.
///
/// Current entries:
///
/// - `Wrote  : <path>` — status echo emitted by `save_bd_design`,
///   `write_bd_tcl`, `write_xci`, etc. No Vivado parameter
///   suppresses it (searched `list_param` for wrote / write /
///   save / persist / log / quiet / silent / banner / bd. /
///   verbose / echo / message / command — zero matches).
///
/// If a genuine Vivado parameter shows up in a later release, drop
/// the corresponding pattern here.
pub(crate) fn is_vivado_known_noise(line: &str) -> bool {
    // Vivado uses two spaces between "Wrote" and ":" — match on
    // the whole `Wrote  : <` prefix rather than just "Wrote" so
    // a genuine user `puts "Wrote foo"` doesn't get filtered.
    let trimmed = line.trim_start();
    trimmed.starts_with("Wrote  : <")
}

#[async_trait]
impl EdaBackend for VivadoBackend {
    fn name(&self) -> &str {
        "vivado"
    }

    async fn eval(&mut self, tcl: &str) -> Result<EvalOutput, BackendError> {
        if self.shim_dead {
            // Fast-fail after a prior eval detected the shim was
            // torn down by cancellation — writing to the orphaned
            // socket would either buffer silently or block, and
            // reading a response would hang forever. Surface the
            // same message the initial detection did so every
            // subsequent eval says the same clear thing.
            return Err(BackendError::Tcl {
                message: "vivado shim is dead (torn down by an \
                    earlier Ctrl-C cancellation). The session \
                    cannot recover — exit vw and re-launch \
                    (`:exit` in the REPL, then `vw repl` / \
                    `vw run` again)."
                    .to_string(),
                code: Some("VW_SHIM_DEAD".to_string()),
                info: None,
                stdout: String::new(),
            });
        }
        self.drain_pty_between_evals();
        let id = self.alloc_id();
        let req = Request {
            id,
            op: RequestOp::Eval { tcl: tcl.into() },
        };
        self.write_request(&req).await?;
        let (resp, stdout) = self.read_response_for(id).await?;
        // Vivado writes the Err response to the protocol socket
        // *before* the underlying error text and marker cleanup
        // reach the PTY — empirical: 65 μs between an Err response
        // arrival and the [BD 41-71] error line landing on our
        // pump thread's `read(2)`; another ~180 μs before the
        // pump forwards it into `pty_rx`. Returning here without
        // draining those bytes leaves them queued in `pty_rx`
        // until the NEXT eval's `drain_pty_between_evals`, which
        // runs after `pending_eval_index` has advanced — so the
        // origin fallback in the REPL tags them with a completely
        // unrelated command. Poll briefly for the tail so the
        // late messages get emitted with THIS eval's marker
        // context still on the stack. Err-only: successful evals
        // don't have this misattribution risk (any tail markers
        // just adjust the stack idempotently), and running it on
        // every eval would add ~1 ms to each of the ~1800
        // auto-load evals.
        if matches!(resp.result, ResponseResult::Err { .. }) {
            self.settle_late_pty_after_err().await;
        }
        match resp.result {
            ResponseResult::Ok { result, .. } => {
                let value = match result {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                };
                Ok(EvalOutput { value, stdout })
            }
            ResponseResult::Err { error, .. } => Err(BackendError::Tcl {
                message: error.message,
                code: error.code,
                info: error.info,
                stdout,
            }),
        }
    }

    async fn send(
        &mut self,
        mut request: Request,
    ) -> Result<Response, BackendError> {
        self.drain_pty_between_evals();
        if request.id == 0 {
            request.id = self.alloc_id();
        }
        let id = request.id;
        self.write_request(&request).await?;
        let (resp, _stdout) = self.read_response_for(id).await?;
        Ok(resp)
    }

    fn set_stdout_sink(&mut self, sink: StdoutSink) {
        self.stdout_sink = Some(sink);
    }

    async fn shutdown(&mut self) -> Result<(), BackendError> {
        if self.child.is_none() {
            return Ok(());
        }
        let id = self.alloc_id();
        let req = Request {
            id,
            op: RequestOp::Shutdown,
        };
        let _ = self.write_request(&req).await;
        // Bounded, like the wait below. A Vivado that has already gone —
        // because the shutdown it was sent was not the first — answers
        // nothing, and nothing after this is worth holding the session for.
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            self.read_response_for(id),
        )
        .await;
        if let Some(mut child) = self.child.take() {
            let pid = child.process_id();
            // Vivado's tear-down is slow; bound it.
            let waited = tokio::task::spawn_blocking(move || {
                let deadline =
                    std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => return Ok(status),
                        Ok(None) => {
                            if std::time::Instant::now() >= deadline {
                                // The whole group, not just the child: the
                                // child is vivado's bash wrapper, and the
                                // vivado under it would outlive a kill aimed
                                // at the wrapper alone — keeping the PTY open
                                // and the pump below from ever finishing.
                                if let Some(pid) = pid {
                                    kill_process_group(pid);
                                }
                                let _ = child.kill();
                                return child.wait();
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        Err(e) => return Err(e),
                    }
                }
            })
            .await;
            match waited {
                Ok(Ok(status)) => debug!(?status, "vivado exited"),
                Ok(Err(e)) => return Err(BackendError::Io(e)),
                Err(e) => warn!(?e, "vivado wait join error"),
            }
        }
        if let Some(handle) = self.stdout_pump.take() {
            let _ = handle.join();
        }
        Ok(())
    }
}

impl Drop for VivadoBackend {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // The group for the same reason as in `shutdown`: killing the
            // wrapper alone leaves the vivado under it running.
            if let Some(pid) = child.process_id() {
                kill_process_group(pid);
            }
            let _ = child.kill();
        }
        // The pump thread will exit on its own when the PTY master is
        // dropped and the read returns EOF.
    }
}

/// Cancel whatever the vivado at `pid` is running, without killing it.
///
/// Split out from [`VivadoBackend::interrupt`] because the two callers cannot
/// both hold the backend. An interactive session interrupts from the UI while
/// an eval has the backend borrowed, and an agent interrupts on behalf of a
/// developer whose keyboard is on another continent — neither can take a
/// `&mut`, and the part that is easy to get wrong should exist once.
///
/// Unix-only. Windows has no analogue that reliably reaches the child's Tcl
/// signal handler, and every vw interactive user is on Unix.
///
/// Workers started on behalf of the one at `pid` (see [`register_helper`])
/// are interrupted along with it: they are doing the work it is waiting on,
/// so stopping it means stopping them.
#[cfg(unix)]
pub fn interrupt_process_group(pid: u32) {
    for helper in helpers_of(pid) {
        interrupt_process_group(helper);
    }
    // SAFETY: `libc::kill(-pid, SIGINT)` on a process group we spawned.
    // Negative pid selects the pgid — necessary because vivado's on-disk
    // binary is a bash wrapper that forks loader+vivado as children without
    // `exec`, so signalling the pid alone would only reach bash, which does
    // not forward it. The documented failures are EPERM (we don't own the
    // group — impossible, we are the parent) and ESRCH (the group is empty —
    // a benign race with the child exiting).
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGINT);
    }
}

/// Windows stub. See the unix variant.
#[cfg(not(unix))]
pub fn interrupt_process_group(_pid: u32) {}

/// Kill the vivado at `pid` and everything in its process group.
///
/// For teardown, where `interrupt_process_group`'s politeness is no longer the
/// point. Signalled by group for the same reason: the pid is a bash wrapper,
/// and the vivado doing the work is its child.
#[cfg(unix)]
fn kill_process_group(pid: u32) {
    // SAFETY: as in `interrupt_process_group` — a process group we spawned,
    // whose only documented failures (EPERM, ESRCH) are harmless here.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
}

/// Windows stub. See the unix variant.
#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

/// Workers each worker has started, by the starting worker's pid.
static HELPERS: std::sync::Mutex<
    std::collections::BTreeMap<u32, std::collections::BTreeSet<u32>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Record the worker at `helper` as working for the one at `caller`, until
/// the returned guard is dropped. Interrupting `caller` interrupts it too.
pub(crate) fn register_helper(caller: u32, helper: u32) -> HelperGuard {
    if let Ok(mut map) = HELPERS.lock() {
        map.entry(caller).or_default().insert(helper);
    }
    HelperGuard { caller, helper }
}

fn helpers_of(caller: u32) -> Vec<u32> {
    HELPERS
        .lock()
        .map(|map| {
            map.get(&caller)
                .map(|set| set.iter().copied().collect())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

/// See [`register_helper`].
pub(crate) struct HelperGuard {
    caller: u32,
    helper: u32,
}

impl Drop for HelperGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = HELPERS.lock() {
            if let Some(set) = map.get_mut(&self.caller) {
                set.remove(&self.helper);
                if set.is_empty() {
                    map.remove(&self.caller);
                }
            }
        }
    }
}

/// Pump Vivado's PTY output in the background.
///
/// Pump Vivado's process stdout into the worker as a stream of
/// newline-split lines. Runs on a blocking std thread because
/// `portable_pty` only exposes a synchronous `Read`.
///
/// We always *read* the bytes — otherwise the PTY backpressures and
/// Vivado eventually blocks. Splitting on `\n` here (rather than
/// shipping raw chunks) keeps line semantics consistent for the
/// downstream message-line filter, which works one line at a time.
/// `\r` is stripped — Vivado's PTY output sometimes contains CRLF.
///
/// The thread exits when the PTY closes (Vivado died) or the
/// receiver is dropped (the worker shut down).
fn spawn_stdout_pump(
    mut reader: Box<dyn Read + Send>,
    tx: tokio::sync::mpsc::UnboundedSender<String>,
    mut raw_log: Option<BufWriter<File>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut line = String::new();
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // Raw byte-log tee. Write BEFORE any line
                    // processing so the log is a byte-perfect
                    // record of what Vivado emitted — CR/LF
                    // preserved, non-UTF-8 bytes preserved, tables
                    // and banners preserved. Flush per chunk so a
                    // `tail -f` from another terminal stays near
                    // real-time. Errors are ignored: dropping a log
                    // write should never take out the eval channel.
                    if let Some(w) = raw_log.as_mut() {
                        let _ = w.write_all(&buf[..n]);
                        let _ = w.flush();
                    }
                    // DIAGNOSTIC (temporary): log every `read(2)`
                    // completion so we can see when Vivado actually
                    // wrote bytes to the PTY. Paired with the
                    // response-arrival and pty_rx.recv() logs in
                    // `read_response_for`, this tells us whether a
                    // late message is a pump-forwarding lag or a
                    // Vivado-flush lag.
                    let preview: String = std::str::from_utf8(&buf[..n])
                        .unwrap_or("<non-utf8>")
                        .chars()
                        .take(140)
                        .collect();
                    vw_timing_log("pump_read", n, &preview);
                    for &b in &buf[..n] {
                        if b == b'\n' {
                            let send = std::mem::take(&mut line);
                            vw_timing_log("pump_send", send.len(), &send);
                            if tx.send(send).is_err() {
                                return;
                            }
                        } else if b != b'\r' {
                            // Best-effort UTF-8 — replace bytes that
                            // aren't valid mid-line. Vivado's stdout
                            // is ASCII in practice.
                            line.push(b as char);
                        }
                    }
                }
                Err(e) => {
                    debug!(error = %e, "pty read error");
                    break;
                }
            }
        }
        // Flush any partial trailing line so EOF doesn't swallow the
        // last unterminated message.
        if !line.is_empty() {
            let _ = tx.send(line);
        }
    })
}

/// Classify `line` as a Vivado standard-format message and
/// translate the prefix into the [`StreamKind`] the sink should
/// receive. Returns `None` for lines that don't match the
/// `common::send_msg_id` prefix set — those are banner /
/// source-echo / idle chatter and don't reach the sink.
///
/// Conservative on purpose: a false-negative just means a useful
/// line is dropped (recoverable with `verbose=true` for users who
/// need the full firehose), but a false-positive injects banner /
/// source-echo noise into every eval's output, which would degrade
/// the REPL experience for everyone. Leading whitespace is allowed
/// because Vivado occasionally indents within scripted blocks.
/// Classify a multi-line shim-stream chunk for sink routing. The
/// chunk's first line determines its kind: a Vivado-standard
/// severity prefix routes to the matching [`StreamKind`];
/// anything else falls back to [`StreamKind::Stdout`] (the
/// chunk is treated as user `puts` output).
///
/// Continuation lines (the `at file:line in proc` frames the
/// send_msg_id override appends) inherit the first-line kind by
/// virtue of being part of the same chunk. The downstream
/// renderer treats each chunk as one scrollback entry.
pub(crate) fn classify_chunk_for_sink(chunk: &str) -> StreamKind {
    let first = chunk.lines().next().unwrap_or("");
    classify_vivado_message_line(first).unwrap_or(StreamKind::Stdout)
}

pub(crate) fn classify_vivado_message_line(line: &str) -> Option<StreamKind> {
    let l = line.trim_start();
    // `CRITICAL WARNING:` must be checked BEFORE `WARNING:` because
    // the latter is a prefix of the former when leading whitespace
    // is trimmed. `CRITICAL WARNING:` routes to Error rather than
    // Warning — in Vivado's severity hierarchy it's between WARNING
    // and ERROR but semantically means "your run may fail because
    // of this" (bad connection, missing property, etc.), which
    // reads like a hard failure to the user. Rendering it with the
    // same red ✗ style as ERROR matches how a reader treats it.
    if l.starts_with("CRITICAL WARNING:") {
        Some(StreamKind::CriticalWarning)
    } else if l.starts_with("ERROR:") {
        Some(StreamKind::Error)
    } else if l.starts_with("WARNING:") {
        Some(StreamKind::Warning)
    } else if l.starts_with("INFO:") {
        Some(StreamKind::Info)
    } else if VW_LOG_PREFIXES.iter().any(|p| l.starts_with(p)) {
        // Our own diagnostics — see [`VW_LOG_PREFIXES`] for the
        // canonical list. All route as Info: they're gray "where
        // did this come from" markers, not warnings. The
        // allowlist (rather than a generic `starts_with("[vw-")`)
        // prevents a user's `puts "[vw-mystuff] hi"` from getting
        // accidentally absorbed.
        Some(StreamKind::Info)
    } else {
        None
    }
}

/// Allowlist of prefixes our shim and worker emit for self-
/// diagnostics. Any line starting with one of these classifies
/// as [`StreamKind::Info`].
pub(crate) const VW_LOG_PREFIXES: &[&str] =
    &["[vw-shim]", "[vw-pty]", "[vw-shim-stream]"];

/// Window during which a classified PTY line will absorb a
/// following unclassified line as a continuation. Vivado
/// occasionally emits multi-line messages where the severity
/// prefix only sits on the first line; treating an
/// immediately-following unclassified line as part of the same
/// message renders the warning as one scrollback entry instead
/// of two.
///
/// 20ms is well above the inter-line latency our PTY pump sees
/// for a single Vivado write (which is sub-millisecond) but
/// well below human reaction time, so a real follow-up message
/// from a *different* call site can't be misattributed.
pub(crate) const PTY_CONTINUATION_WINDOW: std::time::Duration =
    std::time::Duration::from_millis(20);

/// Per-message buffer the worker uses to merge a multi-line PTY
/// warning into one chunk. See [`PtyClassifier`] for the merge
/// semantics.
#[derive(Debug, Clone)]
struct PendingPtyMessage {
    kind: StreamKind,
    text: String,
    arrived_at: std::time::Instant,
    /// The header line ended in `:`, announcing a list body (e.g.
    /// `[BD 41-758] … not connected to a valid clock source:`
    /// followed by one `/pin` per line). Vivado prints those list
    /// lines *unindented*, so the usual leading-whitespace
    /// continuation rule would split them off — see
    /// [`PtyClassifier::handle`].
    expects_list: bool,
}

/// Outcome of feeding one PTY line through [`PtyClassifier`].
#[derive(Debug, Default)]
pub(crate) struct ClassifyOutcome {
    /// Chunks ready for the sink (or accumulator) in arrival
    /// order. At most one *new* classified chunk per call; an
    /// additional preceding entry appears only when this call
    /// flushed a previously-pending message (either because a
    /// new classified line arrived or the window expired).
    pub chunks: Vec<(StreamKind, String)>,
    /// True when the classifier took responsibility for the
    /// input line (stored it as pending, or appended it to a
    /// pending message). False when the line was an unclassified
    /// non-continuation — caller may stderr-mirror it.
    pub absorbed: bool,
}

/// Brief-buffer classifier for PTY lines. Holds one classified
/// message at a time; an unclassified line arriving within
/// [`PTY_CONTINUATION_WINDOW`] gets folded into it, so a multi-
/// line Vivado warning whose first line carries the severity
/// prefix renders as a single chunk (and thus a single scrollback
/// entry on the App side).
///
/// Pure / time-injected so it's unit-testable without setting up
/// a worker.
#[derive(Debug)]
pub(crate) struct PtyClassifier {
    pending: Option<PendingPtyMessage>,
    window: std::time::Duration,
}

impl PtyClassifier {
    pub fn new(window: std::time::Duration) -> Self {
        Self {
            pending: None,
            window,
        }
    }

    /// Feed one PTY line. `now` is when the line arrived (taken
    /// as a parameter so tests can drive the clock).
    pub fn handle(
        &mut self,
        line: &str,
        now: std::time::Instant,
    ) -> ClassifyOutcome {
        let mut out = ClassifyOutcome::default();
        if let Some(kind) = classify_vivado_message_line(line) {
            // A new classified line starts a new pending. Flush
            // whatever was pending first — same path as the
            // window-expired case below.
            if let Some(prev) = self.pending.take() {
                out.chunks
                    .push((prev.kind, with_trailing_newline(&prev.text)));
            }
            self.pending = Some(PendingPtyMessage {
                kind,
                text: line.to_string(),
                arrived_at: now,
                expects_list: line.trim_end().ends_with(':'),
            });
            out.absorbed = true;
            return out;
        }
        // Unclassified. Maybe a continuation of the current
        // pending warning/error? We only fold for Warning/Error
        // kinds because Info messages (`[vw-shim] ...` and
        // Vivado `INFO:`) are always single-line in practice —
        // and absorbing into them swallowed Vivado's source-echo
        // of our shim script (`# catch {...}`, `# while {1} {`,
        // etc.) which arrived inside the window during boot.
        // Restricting to Warning|Error covers the case we
        // actually care about (Vivado occasionally emits multi-
        // line WARNING/ERROR text with `\n` between the header
        // and a body) without the noise.
        if let Some(p) = self.pending.as_mut() {
            let merges = matches!(
                p.kind,
                StreamKind::Warning
                    | StreamKind::CriticalWarning
                    | StreamKind::Error
            );
            // Only a leading-whitespace non-empty line is a
            // real continuation. Vivado indents every body line
            // of a multi-line message (e.g. the `.xci` path
            // that follows `[Vivado_Tcl 4-393]`), so an
            // unindented line — or a blank line acting as a
            // separator — signals a new, unrelated message
            // (Vivado's `Attempting to get a license…` status
            // echoes are the motivating case). Reject them
            // even inside the merge window; otherwise those
            // status lines glom onto the previous warning and
            // inherit its orange/red styling. Non-continuation
            // unclassified lines return `absorbed=false` — the
            // during-eval caller routes them to Stdout so they
            // still surface, just without the pending's severity
            // style.
            //
            // Exception: a header ending in `:` announces a list
            // body, which Vivado prints unindented (the `/pin`
            // list after `[BD 41-758] … clock source:`). Absorb
            // any non-blank line for those, so the list stays
            // attached to the diagnostic instead of degrading to
            // Stdout — which terse log levels (`vw check`) elide.
            let looks_like_continuation =
                line.chars().next().is_some_and(char::is_whitespace)
                    || (p.expects_list && !line.trim().is_empty());
            if merges
                && looks_like_continuation
                && now.duration_since(p.arrived_at) < self.window
            {
                p.text.push('\n');
                p.text.push_str(line);
                // Refresh the arrival time so a chain of
                // continuation lines all qualifies, not just the
                // first.
                p.arrived_at = now;
                out.absorbed = true;
                return out;
            }
            // Either kind doesn't merge, the shape doesn't
            // qualify as a continuation, or the window expired —
            // flush the pending. The current line itself is not
            // absorbed; caller may stderr-mirror it.
            let p = self.pending.take().unwrap();
            out.chunks.push((p.kind, with_trailing_newline(&p.text)));
        }
        out
    }

    /// Force-flush any pending message. Called at eval end so a
    /// message buffered right before the Vivado response doesn't
    /// linger unseen.
    pub fn flush(&mut self) -> Option<(StreamKind, String)> {
        self.pending
            .take()
            .map(|p| (p.kind, with_trailing_newline(&p.text)))
    }
}

fn with_trailing_newline(s: &str) -> String {
    if s.ends_with('\n') {
        s.to_string()
    } else {
        format!("{s}\n")
    }
}

/// Refuse a Vivado that is not the release the workspace asks for.
fn check_toolchain(
    wanted: &vw_lib::Toolchain,
    reported: &str,
    vivado: &std::path::Path,
) -> Result<(), BackendError> {
    // Exhaustive so that another vendor's toolchain has to be considered
    // here: this backend can only ever satisfy its own.
    match wanted.name {
        vw_lib::ToolchainName::Vivado => {}
    }
    if wanted.is_satisfied_by(reported) {
        return Ok(());
    }
    Err(BackendError::Worker(format!(
        "this workspace builds with {wanted}, but {} is vivado {reported}; \
         put the right one first on PATH, point $VW_VIVADO at it, or change \
         `[toolchain]` in vw.toml",
        vivado.display(),
    )))
}

pub(crate) fn resolve_vivado(
    config: &VivadoConfig,
) -> Result<PathBuf, BackendError> {
    if let Some(path) = &config.vivado {
        return Ok(path.clone());
    }
    if let Ok(env) = std::env::var("VW_VIVADO") {
        if !env.is_empty() {
            return Ok(PathBuf::from(env));
        }
    }
    // Full Vivado first: a machine with both is a build machine,
    // and the Lab Edition can't do what most scripts there ask of it.
    if let Some(paths) = std::env::var_os("PATH") {
        for exe in ["vivado", "vivado_lab"] {
            for dir in std::env::split_paths(&paths) {
                let candidate = dir.join(exe);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    Err(BackendError::Worker(
        "could not find `vivado` or `vivado_lab` on PATH; set $VW_VIVADO \
         or pass VivadoConfig::vivado"
            .into(),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        check_toolchain, classify_chunk_for_sink, classify_vivado_message_line,
        is_vw_log_chunk, PtyClassifier, StreamKind,
    };

    #[test]
    fn a_vivado_of_another_release_is_refused() {
        let wanted = vw_lib::Toolchain::default();
        let vivado = std::path::Path::new("/opt/2026.2/Vivado/bin/vivado");

        assert!(check_toolchain(&wanted, "2025.1", vivado).is_ok());
        assert!(check_toolchain(&wanted, "2025.1.1", vivado).is_ok());

        // Names what was wanted, what was found, and where.
        let refused = check_toolchain(&wanted, "2026.2", vivado)
            .unwrap_err()
            .to_string();
        for part in ["vivado 2025.1", "vivado 2026.2", "/opt/2026.2"] {
            assert!(refused.contains(part), "{refused}");
        }
    }

    fn classifier(window_ms: u64) -> PtyClassifier {
        PtyClassifier::new(Duration::from_millis(window_ms))
    }

    #[test]
    fn classifier_emits_classified_line_only_on_flush() {
        // A classified line gets buffered, not emitted, until
        // either a new classified line arrives or flush() is
        // called. This is what enables the multi-line-message
        // merge that follows.
        let mut c = classifier(20);
        let t0 = Instant::now();
        let out = c.handle("WARNING: [X 1-1] hi", t0);
        assert!(out.chunks.is_empty(), "{:?}", out.chunks);
        assert!(out.absorbed);
        let flushed = c.flush().expect("pending must flush");
        assert_eq!(flushed.0, StreamKind::Warning);
        assert_eq!(flushed.1, "WARNING: [X 1-1] hi\n");
    }

    #[test]
    fn classifier_absorbs_indented_continuation_within_window() {
        let mut c = classifier(20);
        let t0 = Instant::now();
        let out = c.handle("WARNING: [X 1-1] header", t0);
        assert!(out.absorbed);
        // Real Vivado multi-line messages indent every body line.
        let out = c.handle("  second body line", t0 + Duration::from_millis(5));
        assert!(out.chunks.is_empty(), "{:?}", out.chunks);
        assert!(out.absorbed);
        // A third continuation works too (window refreshes on
        // each absorb).
        let out = c.handle("    third line", t0 + Duration::from_millis(15));
        assert!(out.chunks.is_empty(), "{:?}", out.chunks);
        assert!(out.absorbed);
        let (kind, text) = c.flush().unwrap();
        assert_eq!(kind, StreamKind::Warning);
        assert_eq!(
            text,
            "WARNING: [X 1-1] header\n  second body line\n    third line\n"
        );
    }

    /// Regression: an unindented follow-up line (e.g. Vivado's
    /// `Attempting to get a license for feature 'Synthesis'…`
    /// status echo) must NOT be absorbed as a continuation of the
    /// preceding WARNING. Real Vivado multi-line messages indent
    /// every body line — an unindented line is a separate message,
    /// even when it lands inside the merge window.
    #[test]
    fn classifier_does_not_absorb_unindented_line_as_continuation() {
        let mut c = classifier(20);
        let t0 = Instant::now();
        assert!(c.handle("WARNING: [X 1-1] header", t0).absorbed);
        // Indented body line: legitimate continuation.
        let out =
            c.handle("  /path/to/file.xci", t0 + Duration::from_millis(2));
        assert!(out.chunks.is_empty(), "{:?}", out.chunks);
        assert!(out.absorbed);
        // Unindented follow-up: NOT a continuation. Pending
        // flushes, current line is reported as not-absorbed.
        let out = c.handle(
            "Attempting to get a license for feature 'Synthesis'",
            t0 + Duration::from_millis(4),
        );
        assert_eq!(out.chunks.len(), 1, "{:?}", out.chunks);
        assert_eq!(out.chunks[0].0, StreamKind::Warning);
        assert_eq!(
            out.chunks[0].1,
            "WARNING: [X 1-1] header\n  /path/to/file.xci\n"
        );
        assert!(!out.absorbed, "unindented follow-up must not be absorbed");
    }

    /// Regression: `[BD 41-758]` ends its header with `:` and then
    /// lists the offending pins *unindented*. Those lines must stay
    /// attached to the error — split off as Stdout, terse log
    /// levels (`vw check`'s IP pass) elide them and the user sees
    /// a header promising a list with nothing under it.
    #[test]
    fn classifier_absorbs_unindented_list_after_colon_header() {
        let mut c = classifier(20);
        let t0 = Instant::now();
        assert!(
            c.handle(
                "ERROR: [BD 41-758] The following clock pins are not \
                 connected to a valid clock source: ",
                t0,
            )
            .absorbed
        );
        let out = c.handle("/cips/pl0_ref_clk", t0 + Duration::from_millis(1));
        assert!(out.chunks.is_empty(), "{:?}", out.chunks);
        assert!(out.absorbed);
        let out = c.handle("/dcmac/core_clk", t0 + Duration::from_millis(2));
        assert!(out.chunks.is_empty(), "{:?}", out.chunks);
        assert!(out.absorbed);
        // A blank line still ends the list.
        let out = c.handle("", t0 + Duration::from_millis(3));
        assert_eq!(out.chunks.len(), 1, "{:?}", out.chunks);
        assert!(!out.absorbed);
        assert_eq!(out.chunks[0].0, StreamKind::Error);
        assert_eq!(
            out.chunks[0].1,
            "ERROR: [BD 41-758] The following clock pins are not \
             connected to a valid clock source: \n\
             /cips/pl0_ref_clk\n/dcmac/core_clk\n"
        );
    }

    /// Regression: a blank line between the warning body and the
    /// next status message must terminate the pending, not extend
    /// it. Blank lines are visual separators, not warning bodies.
    #[test]
    fn classifier_treats_blank_line_as_message_separator() {
        let mut c = classifier(20);
        let t0 = Instant::now();
        assert!(c.handle("WARNING: [X 1-1] header", t0).absorbed);
        assert!(c.handle("  body", t0 + Duration::from_millis(1)).absorbed);
        let out = c.handle("", t0 + Duration::from_millis(2));
        assert_eq!(out.chunks.len(), 1, "{:?}", out.chunks);
        assert_eq!(out.chunks[0].1, "WARNING: [X 1-1] header\n  body\n");
        assert!(!out.absorbed);
    }

    #[test]
    fn classifier_flushes_pending_when_window_expires() {
        let mut c = classifier(20);
        let t0 = Instant::now();
        let out = c.handle("WARNING: [X 1-1] one", t0);
        assert!(out.absorbed);
        // Unclassified line arrives well past the window:
        // pending flushes, line itself is reported as
        // not-absorbed so the caller may stderr-mirror it.
        let out = c.handle("a", t0 + Duration::from_millis(50));
        assert_eq!(out.chunks.len(), 1);
        assert_eq!(out.chunks[0].0, StreamKind::Warning);
        assert_eq!(out.chunks[0].1, "WARNING: [X 1-1] one\n");
        assert!(!out.absorbed);
        // Nothing further pending.
        assert!(c.flush().is_none());
    }

    #[test]
    fn classifier_flushes_previous_pending_on_new_classified() {
        // Two classified lines back-to-back: the first flushes
        // as soon as the second arrives, and the second becomes
        // the new pending.
        let mut c = classifier(20);
        let t0 = Instant::now();
        c.handle("WARNING: [X 1-1] one", t0);
        let out = c.handle("ERROR: [Y 1-1] two", t0 + Duration::from_millis(5));
        assert_eq!(out.chunks.len(), 1);
        assert_eq!(out.chunks[0].0, StreamKind::Warning);
        assert_eq!(out.chunks[0].1, "WARNING: [X 1-1] one\n");
        assert!(out.absorbed);
        let (kind, text) = c.flush().unwrap();
        assert_eq!(kind, StreamKind::Error);
        assert_eq!(text, "ERROR: [Y 1-1] two\n");
    }

    #[test]
    fn vw_log_chunk_detection() {
        // Recognized chunks for emit-time suppression.
        assert!(is_vw_log_chunk(
            "[vw-shim] installed send_msg_id override\n"
        ));
        assert!(is_vw_log_chunk("[vw-pty] classified-as=Warning\n"));
        assert!(is_vw_log_chunk("  [vw-shim-stream] classified-as=Error\n"));
        // Real message content stays — never accidentally
        // suppress a Vivado warning that mentions our tag in its
        // body.
        assert!(!is_vw_log_chunk("WARNING: [Common 17-1] no\n"));
        assert!(!is_vw_log_chunk(
            "INFO: [Common 17-1] something about [vw-shim]\n"
        ));
        assert!(!is_vw_log_chunk(""));
    }

    #[test]
    fn classifier_info_kind_does_not_absorb_continuations() {
        // Regression guard: Info-kind pending (typically a
        // [vw-shim] log line or a Vivado INFO line) must NOT
        // absorb subsequent unclassified lines, because those
        // are almost always unrelated content arriving in the
        // same time window (Vivado source-echo during boot,
        // banner lines, etc.). Only Warning/Error kinds merge.
        let mut c = classifier(20);
        let t0 = Instant::now();
        c.handle("[vw-shim] installed send_msg_id override", t0);
        let out = c.handle(
            "# catch {::vw::install_send_msg_override}",
            t0 + Duration::from_millis(5),
        );
        // The pending Info flushed as its own chunk; the source-
        // echo line was NOT absorbed.
        assert_eq!(out.chunks.len(), 1);
        assert_eq!(out.chunks[0].0, StreamKind::Info);
        assert_eq!(
            out.chunks[0].1,
            "[vw-shim] installed send_msg_id override\n"
        );
        assert!(!out.absorbed);
    }

    #[test]
    fn classifier_drops_unclassified_lines_when_no_pending() {
        let mut c = classifier(20);
        let out = c.handle("plain output, no prefix", Instant::now());
        assert!(out.chunks.is_empty());
        assert!(!out.absorbed);
        assert!(c.flush().is_none());
    }

    #[test]
    fn classifies_each_standard_prefix_to_its_stream_kind() {
        let cases = [
            (
                "ERROR: [Common 17-53] No open project. ...",
                StreamKind::Error,
            ),
            (
                "WARNING: [Coretcl 2-1184] no open project",
                StreamKind::Warning,
            ),
            (
                "CRITICAL WARNING: [Vivado 12-180] ...",
                // Critical warnings classify as their own kind so
                // log-level filtering can treat them distinctly from
                // ERROR. Downstream renderers may still paint them
                // with the red ✗ treatment, but the classifier keeps
                // the semantic distinction intact.
                StreamKind::CriticalWarning,
            ),
            (
                "INFO: [Vivado 12-3661] auto-pinning enabled",
                StreamKind::Info,
            ),
        ];
        for (line, expected) in cases {
            assert_eq!(
                classify_vivado_message_line(line),
                Some(expected),
                "wrong classification for: {line}"
            );
        }
    }

    #[test]
    fn classifies_lines_with_leading_whitespace() {
        // Scripted blocks sometimes indent messages — still a
        // Vivado-formatted line, still useful to surface.
        assert_eq!(
            classify_vivado_message_line("  ERROR: [X 1-2] indented"),
            Some(StreamKind::Error)
        );
        assert_eq!(
            classify_vivado_message_line("\tWARNING: [X 1-2] tabbed"),
            Some(StreamKind::Warning)
        );
    }

    #[test]
    fn drops_banner_and_source_echo_and_chatter() {
        for line in [
            "",
            "Vivado v2024.2 (64-bit)",
            "SW Build 5095499 on Wed Nov 13 22:37:05 MST 2024",
            "Copyright 1986-2024 Xilinx, Inc.",
            "Vivado% ", // The interactive prompt
            "source /tmp/vw-vivado-shim/vivado-shim.tcl -notrace",
            "create_bd_design metroid",
            "errors not at start of line: ERROR: foo",
            // Has the substring but not at the start — looks like
            // shell or log output, not a message-system line.
            "[2024-01-01 12:00] INFO: forwarded by other tool",
        ] {
            assert_eq!(
                classify_vivado_message_line(line),
                None,
                "should drop: {line:?}"
            );
        }
    }

    #[test]
    fn does_not_match_partial_prefixes() {
        // `ERRORS:` would be a hypothetical other label and we
        // shouldn't false-positive on it.
        assert_eq!(classify_vivado_message_line("ERRORS: bogus prefix"), None);
        assert_eq!(
            classify_vivado_message_line("INFOMERCIAL: not a message"),
            None
        );
    }

    #[test]
    fn plain_chunk_routes_to_stdout() {
        // User `puts hi` produces an ordinary stdout chunk —
        // nothing matches the Vivado prefix set so it falls
        // through to Stdout.
        assert_eq!(classify_chunk_for_sink("hi\n"), StreamKind::Stdout);
        assert_eq!(
            classify_chunk_for_sink("progress: 42%\n"),
            StreamKind::Stdout
        );
        assert_eq!(classify_chunk_for_sink(""), StreamKind::Stdout);
    }

    #[test]
    fn classified_chunk_with_stack_inherits_first_line_kind() {
        // The exact shape our send_msg_id override produces: a
        // severity-prefixed first line followed by `at ...`
        // continuation frames. The whole chunk should route to
        // the kind matching the first line, so the warning and
        // its stack stay together as one orange (or red) entry.
        let warning_with_stack = "WARNING: [Common 17-1496] tclapp out of date\n\
                                  \x20\x20at /opt/Vivado/foo.tcl:42 in ::tclapp::loader\n\
                                  \x20\x20at /opt/Vivado/init.tcl:10\n";
        assert_eq!(
            classify_chunk_for_sink(warning_with_stack),
            StreamKind::Warning
        );

        let error_with_stack = "ERROR: [BD 5-148] no open project\n\
                                \x20\x20at /opt/Vivado/bd.tcl:99 in ::bd::create\n";
        assert_eq!(
            classify_chunk_for_sink(error_with_stack),
            StreamKind::Error
        );
    }

    #[test]
    fn shim_log_lines_route_as_info() {
        // Our shim's own log lines start with `[vw-shim]`. They're
        // diagnostic-level info — we don't want them to look like
        // a hot error, just a "here's what the worker said"
        // notice in the scrollback.
        assert_eq!(
            classify_vivado_message_line(
                "[vw-shim] installed send_msg_id override"
            ),
            Some(StreamKind::Info)
        );
        assert_eq!(
            classify_vivado_message_line(
                "[vw-shim] ::common::send_msg_id not present; skipping override"
            ),
            Some(StreamKind::Info)
        );
        // The matcher uses an explicit allowlist — see
        // VW_LOG_PREFIXES. Each member routes as Info; anything
        // outside the list does NOT match, even when it bears
        // the `[vw-` shape.
        for prefix in super::VW_LOG_PREFIXES {
            let line = format!("{prefix} something");
            assert_eq!(
                classify_vivado_message_line(&line),
                Some(StreamKind::Info),
                "should classify our known prefix: {prefix}"
            );
        }
        // Look-alike inside our namespace that we DIDN'T sanction
        // (a future shim subsystem nobody added to the allowlist,
        // or a user's puts that happens to bracket `[vw-*]`) is
        // rejected — keeps the classifier conservative.
        assert_eq!(classify_vivado_message_line("[vw-mystuff] foo"), None);
        assert_eq!(classify_vivado_message_line("[other] foo"), None);
    }

    #[test]
    fn classified_chunk_with_leading_indent_still_routes() {
        // `classify_vivado_message_line` tolerates leading
        // whitespace; `classify_chunk_for_sink` should inherit
        // that — Vivado occasionally indents scripted messages.
        let chunk = "  WARNING: [X 1-2] indented\n  at foo:1\n";
        assert_eq!(classify_chunk_for_sink(chunk), StreamKind::Warning);
    }

    /// Regression test for `VivadoBackend::interrupt`'s
    /// process-group signalling.
    ///
    /// The `vivado` on-disk binary is a bash wrapper that runs
    /// `loader -exec vivado ...` WITHOUT `exec` — so bash stays
    /// as our direct child (which is what `Child::process_id`
    /// returns) and the actual Vivado runtime is a grandchild.
    /// A naive `kill(pid, SIGINT)` hits bash-running-a-script,
    /// which does NOT forward SIGINT to its child; Vivado never
    /// sees it. `interrupt` fixes this by signalling the process
    /// GROUP (`kill(-pid, SIGINT)`) — under portable-pty every
    /// spawned command becomes its own session leader with a
    /// fresh PGID equal to its pid, and children inherit that
    /// PGID, so the group signal reaches everyone.
    ///
    /// This test mirrors the shape without needing Vivado: bash
    /// spawns a long `sleep` in the background then waits for
    /// it. Same lack-of-`exec` as the Vivado wrapper. The group
    /// signal must terminate both bash AND the sleep within a
    /// small bounded time (a signal that lands takes
    /// milliseconds; anything past 3s means we missed the
    /// target).
    ///
    /// If this test starts failing under a future portable-pty
    /// release, the fix in `interrupt` needs revisiting — some
    /// alternate mechanism (writing ETX to the PTY, using
    /// `process_group_leader`, or an out-of-band `interp cancel`
    /// through the shim protocol) will be needed instead.
    #[cfg(unix)]
    #[test]
    fn interrupt_reaches_wrapped_grandchild_via_process_group() {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::time::{Duration, Instant};

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        // Mirror the Vivado wrapper's shape: bash spawns a
        // long-running child WITHOUT `exec`, then waits. The
        // background `sleep` is the stand-in for Vivado's
        // `loader`/runtime; `wait $!` is what keeps bash in the
        // foreground so it can propagate the eventual exit.
        let mut cmd = CommandBuilder::new("bash");
        cmd.arg("-c");
        cmd.arg("sleep 300 & wait $!");
        let mut child =
            pair.slave.spawn_command(cmd).expect("spawn bash wrapper");
        // Match VivadoBackend::spawn: drop the slave so the
        // master sees EOF at child exit.
        drop(pair.slave);
        let pid = child.process_id().expect("child pid");

        // Give bash a beat to fork off the `sleep` before we
        // signal. Without this the test races between spawn and
        // signal delivery.
        std::thread::sleep(Duration::from_millis(300));

        // The exact call `VivadoBackend::interrupt` makes.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGINT);
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match child.try_wait() {
                Ok(Some(_status)) => return, // pass
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        panic!(
                            "wrapper + grandchild did not exit \
                             within 3s of group SIGINT — signalling \
                             mechanism is broken"
                        );
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("try_wait error: {e}"),
            }
        }
    }
}
