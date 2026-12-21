//! Kernel client for the REPL runtime: the kernel is a JSON-lines subprocess
//! (`python -m rlm.repl`) — requests on stdin, events on stdout, stderr kept
//! as a diagnostics tail. The protocol is documented in
//! unharnessed-runtime/src/rlm/repl.md (protocol version 3).
//!
//! Ported from `core/kernel/repl-manager.ts`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use std::io::Write;

use anyhow::anyhow;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Notify};

use crate::kernel::cancellation::{merge_signals, AbortSignal};
use crate::kernel::live_kernels;
use crate::kernel::orphan_journal;
use crate::kernel::protocol::{parse_event, Event, Request, REPL_PROTOCOL_VERSION};
use crate::kernel::shared::{
    parse_attachment_display, parse_diff_display, DetachReason, DetachedCell, ExecuteOptions,
    ExecuteResult, ExecuteStatus, HostRequestPayload, KernelAttachment, KernelChange,
    KernelChangeListener, KernelDiffDisplay, KernelError, KernelManagerOptions,
    KernelShutdownOptions, RecordLosses, RetireReason, StreamCallback, StreamCut, StreamName,
    TextTail, ATTACHMENT_DISPLAY_MIME, BASH_ACTIVITY_DISPLAY_MIME, DEFAULT_MAX_OUTPUT_CHARS,
    DEFAULT_SNAPSHOT_DEBOUNCE_MS, DIFF_DISPLAY_MIME, HOST_REQUEST_SHUTDOWN_TIMEOUT_MS,
    KERNEL_ABORT_GRACE_MS, KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE,
    KERNEL_BUSY_BACKGROUND_CELL_MESSAGE, KERNEL_BUSY_INTERRUPT_INTERVAL_MS,
    KERNEL_BUSY_REUSE_WAIT_MS, KERNEL_SHUTDOWN_TIMEOUT_MS, KERNEL_STDERR_LOG_BUDGET_MARKER,
    MAX_ATTACHMENT_DATA_CHARS, MAX_BACKGROUND_OUTPUT_CHARS, MAX_KERNEL_STDERR_CHARS,
    MAX_KERNEL_STDERR_LOG_BYTES, RESTORE_EXECUTION_TIMEOUT_MS, SNAPSHOT_EXECUTION_TIMEOUT_MS,
};
use crate::kernel::state_snapshot::{
    RestoreResult, SnapshotResult, SnapshotSkip, DEFAULT_SNAPSHOT_MAX_BYTES,
    DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES,
};

const READY_TIMEOUT_MS: u64 = 30_000;
/// What a listing of MCP servers may take beyond one per-server timeout.
const MCP_STATUS_SETTLE_MARGIN_MS: u64 = 5_000;
/// How long a `cells` request may take, its write included.
const CELL_NUMBER_QUERY_MS: u64 = 1_000;
/// How many times a detach asks for a number the kernel did not give yet.
const CELL_NUMBER_QUERY_ATTEMPTS: usize = 3;
const CELL_STOP_WRITE_MS: u64 = 3_000;
const CELL_STOP_RECHECK_MS: u64 = 250;
/// Give a peer time to yield; otherwise let the caller retry.
const CELL_STOP_BLOCKED_MS: u64 = 4_000;
/// One confirmed synchronous stall after delivery, as for cell admission.
const CELL_STOP_HELD_MS: u64 = 5_000;
/// How long after its interrupt a cell that took it may run on, on a free
/// loop (an async cleanup in a `finally`, or a cell that swallows the
/// cancel), before its kernel is retired.
const CELL_STOP_OUTLIVE_MS: u64 = 10_000;
/// How long a wait that a message for the turn would end gives a cell that
/// may be about to finish (its own result then comes inline).
const CELL_WAKE_SETTLE_MS: u64 = 750;
const REPAIR_STEP_TIMEOUT_MS: u64 = 30_000;
/// Largest legit frame is an attachment display event, base64 capped at
/// `MAX_ATTACHMENT_DATA_CHARS`; a line that cannot complete within this ceiling
/// is corruption the protocol repair owns, not output worth buffering until OOM.
const MAX_PROTOCOL_LINE_BYTES: usize = 32 * 1024 * 1024;
/// Runtime-minted host-request ids never repeat; the bound only guards a
/// misbehaving runtime from growing the dedup set forever.
const MAX_HANDLED_HOST_REQUEST_IDS: usize = 1024;

/// Progress callback for kernel bootstrap (`ensure_kernel_python`).
pub type KernelBootstrapProgressHandler = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
pub struct KernelStartOptions {
    pub signal: Option<AbortSignal>,
    pub on_bootstrap_progress: Option<KernelBootstrapProgressHandler>,
}

/// Lock a mutex, surviving poisoning: the guarded state is plain data, and a
/// panicked reader must not cascade into an unusable kernel.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Wait until the execution behind `settled_rx` settled (`true`) or the
/// deadline passed (`false`).
async fn wait_settled(
    settled_rx: &mut tokio::sync::watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> bool {
    loop {
        if *settled_rx.borrow_and_update() {
            return true;
        }
        tokio::select! {
            changed = settled_rx.changed() => {
                if changed.is_err() {
                    return true;
                }
            }
            () = tokio::time::sleep_until(deadline) => return *settled_rx.borrow(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KernelState {
    Idle,
    Starting,
    Running,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExitInfo {
    code: Option<i32>,
    signal: Option<i32>,
}

/// Which running requests a new request must wait out before it starts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// Internal ops and state requests: every running request.
    Exclusive,
    /// A user cell: attached requests only, so it runs beside cells in the
    /// background (the kernel refuses it while one runs synchronous code).
    BesideDetached,
}

/// Fields of a settled execution shared with the stdout reader task.
#[derive(Default)]
pub(crate) struct ExecBuffers {
    stdout: HeadTailBuffer,
    stderr: HeadTailBuffer,
    result: Option<String>,
    diffs: Vec<KernelDiffDisplay>,
    attachments: Vec<KernelAttachment>,
    attachment_oversized: bool,
    background_output: String,
    background_output_chars: usize,
    background_output_truncated: bool,
    background_tail: requests::BackgroundTail,
    error: Option<KernelError>,
    status: ExecuteStatus,
    done_fields: Option<Value>,
    settled: bool,
}

pub(crate) struct ActiveExecution {
    request_id: String,
    code: String,
    started: Instant,
    max_chars: usize,
    opts: ExecuteOptions,
    /// Live stdout/stderr callback of the waiting call; taken at the detach,
    /// so a cell in the background stops forwarding chunks to it.
    on_stream: Mutex<Option<StreamCallback>>,
    /// The call stopped waiting (its wait ran out): the result goes to the
    /// call's background sink, and no new cell's reuse wait interrupts it.
    detached: AtomicBool,
    /// The cell's number in the kernel (`<cell-N>`), once the kernel named it.
    cell: Mutex<Option<u64>>,
    /// When a stop (the call's abort, `stop_cell`, a cancel) first sent the
    /// cell its interrupt: a second stop never sends another one, which
    /// would cancel again a cell already cleaning up after the first.
    interrupted_at: Mutex<Option<tokio::time::Instant>>,
    /// `true` once the execution settled, was rejected, or retired: every
    /// watcher selects on it, so no task outlives the execution waiting for
    /// a signal that will never fire.
    settled_tx: tokio::sync::watch::Sender<bool>,
    /// The request runs user-namespace code (an execute — the bootstrap
    /// class included, internal or not): its settle can rebind or mutate
    /// names, which ends the capture-freshness memo's description.
    namespace_code: bool,
    /// The request replaces the namespace wholesale (a restore).
    restores_namespace: bool,
    buffers: Mutex<ExecBuffers>,
    result_tx: Mutex<Option<oneshot::Sender<anyhow::Result<InternalExecuteResult>>>>,
}

/// `ExecuteResult` plus the raw fields of the request's `done` event (state ops).
pub(crate) struct InternalExecuteResult {
    result: ExecuteResult,
    done_fields: Option<Value>,
}

impl InternalExecuteResult {
    fn aborted(started: Instant) -> Self {
        Self {
            result: ExecuteResult {
                stdout: String::new(),
                stderr: String::new(),
                stdout_cut: None,
                stderr_cut: None,
                result: None,
                result_cut: None,
                cell: None,
                detached: None,
                diffs: None,
                attachments: None,
                background_output: None,
                background_output_cut: None,
                status: ExecuteStatus::Aborted,
                error: None,
                error_tail: None,
                record_losses: RecordLosses::default(),
                handle_tail: false,
                duration_ms: started.elapsed().as_millis() as u64,
            },
            done_fields: None,
        }
    }

    /// The early return of a call that stopped waiting: the cell keeps
    /// running; the result carries its output so far, and what the cell's
    /// record lost of it so far.
    fn detached(
        started: Instant,
        detached: DetachedCell,
        (stdout, stdout_cut): (String, Option<StreamCut>),
        (stderr, stderr_cut): (String, Option<StreamCut>),
        record_losses: RecordLosses,
    ) -> Self {
        Self {
            result: ExecuteResult {
                stdout,
                stderr,
                stdout_cut,
                stderr_cut,
                result: None,
                result_cut: None,
                cell: detached.cell,
                detached: Some(detached),
                diffs: None,
                attachments: None,
                background_output: None,
                background_output_cut: None,
                status: ExecuteStatus::Ok,
                error: None,
                error_tail: None,
                record_losses,
                handle_tail: false,
                duration_ms: started.elapsed().as_millis() as u64,
            },
            done_fields: None,
        }
    }
}

/// The outcome of a [`ReplKernelManager::stop_cell`] request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellStop {
    /// No cell with that number runs in the background.
    NotRunning,
    /// The cell stopped on its interrupt.
    Stopped,
    /// The cell kept running after its stop, so its kernel was retired
    /// (`why`).
    KernelRetired { why: RetireReason },
    /// The cell could not take its interrupt yet: other code holds the
    /// kernel's only thread (`holder`: that cell's number, when the kernel
    /// knows it for sure). Its cancel stays pending: it stops once that code
    /// lets go.
    Blocked { holder: Option<u64> },
    /// The kernel did not answer: native code holding Python's GIL freezes
    /// its threads. Nothing was restarted; `sent`: the cell's interrupt went
    /// out, and lands once that code returns.
    Unresponsive { sent: bool },
}

/// How long a cell that took its interrupt may run on before its kernel is
/// retired, in seconds (for the messages that say so).
#[must_use]
pub fn cell_stop_outlive_seconds() -> u64 {
    CELL_STOP_OUTLIVE_MS / 1000
}

/// Whose code holds the kernel's loop thread, as `cells` reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LoopHolder {
    /// The request id of the running cell whose code it is: its body or
    /// finishing work, a task it created, a callback it scheduled (`None`:
    /// code no running cell owns, or the kernel cannot tell whose).
    request_id: Option<String>,
    /// That cell's number; unconfirmed, only the cell where the running code
    /// was written.
    cell: Option<u64>,
    /// `request_id` and `cell` name the cell whose code holds the loop for
    /// sure; a stop never acts on a guess.
    confirmed: bool,
}

/// The kernel's answer to `cells`.
#[derive(Debug, Clone, Default)]
pub(crate) struct CellsReply {
    /// Cell numbers by request id: running cells, and waiting ones whose
    /// number was reserved.
    numbers: HashMap<String, u64>,
    /// Execute requests not started yet.
    waiting: HashSet<String>,
    /// Whose code holds the loop thread; `None` while the loop waits for
    /// events (nothing holds it).
    holder: Option<LoopHolder>,
    /// Interrupted cells whose cancel the loop has not delivered yet.
    cancel_pending: HashSet<String>,
    /// Positive acknowledgement of delivery, not merely a signal sent.
    interrupt_delivered: HashSet<String>,
    /// What the record (`_out[N]`) of each numbered cell lost so far.
    losses: HashMap<String, RecordLosses>,
    /// A bounded snapshot for completions still awaiting delivery.
    records: HashMap<u64, RecordLosses>,
    /// The loop's progress probe: the one this request sent, and the last one
    /// the loop ran. The loop made progress since an earlier reply once it
    /// ran that reply's probe.
    probe_sent: Option<u64>,
    probe_seen: u64,
}

impl CellsReply {
    fn parse(fields: &Value) -> Self {
        let strings = |key: &str| -> HashSet<String> {
            fields
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        };
        let mut losses: HashMap<String, RecordLosses> = fields
            .get("dropped")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(id, parts)| (id.clone(), RecordLosses::from_parts(Some(parts))))
            .collect();
        for id in strings("unrecorded") {
            losses.entry(id).or_default().evicted = true;
        }
        Self {
            numbers: fields
                .get("cells")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(id, number)| Some((id.clone(), number.as_u64()?)))
                .collect(),
            waiting: strings("waiting"),
            holder: fields
                .get("loop")
                .and_then(Value::as_object)
                .map(|holder| LoopHolder {
                    request_id: holder.get("id").and_then(Value::as_str).map(str::to_string),
                    cell: holder.get("cell").and_then(Value::as_u64),
                    confirmed: holder
                        .get("confirmed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }),
            cancel_pending: strings("cancel_pending"),
            interrupt_delivered: strings("interrupt_delivered"),
            losses,
            records: fields
                .get("records")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(n, parts)| {
                    Some((n.parse().ok()?, RecordLosses::from_parts(Some(parts))))
                })
                .collect(),
            probe_sent: fields
                .get("probe")
                .and_then(|probe| probe.get("sent"))
                .and_then(Value::as_u64),
            probe_seen: fields
                .get("probe")
                .and_then(|probe| probe.get("seen"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        }
    }
}

/// A memoized one-shot operation (start / shutdown / repair / rebootstrap /
/// flush) that concurrent callers join, with an optional abort-aware wait.
struct MemoSlot {
    done: AtomicBool,
    failed: Mutex<Option<String>>,
    notify: Notify,
}

impl MemoSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            failed: Mutex::new(None),
            notify: Notify::new(),
        })
    }

    fn outcome(&self) -> anyhow::Result<()> {
        match &*lock(&self.failed) {
            Some(err) => Err(anyhow!("{err}")),
            None => Ok(()),
        }
    }

    async fn wait(&self) -> anyhow::Result<()> {
        loop {
            if self.done.load(Ordering::SeqCst) {
                return self.outcome();
            }
            self.notify.notified().await;
        }
    }

    /// Wait for completion, returning an abort error as soon as `signal` fires.
    async fn wait_or_abort(
        &self,
        signal: Option<&AbortSignal>,
        message: &str,
    ) -> anyhow::Result<()> {
        match signal {
            None => self.wait().await,
            Some(signal) => {
                if signal.is_aborted() {
                    return Err(anyhow!("{message}"));
                }
                let wait = self.wait();
                tokio::select! {
                    r = wait => r,
                    () = signal.cancelled() => Err(anyhow!("{message}")),
                }
            }
        }
    }

    fn finish(&self, error: Option<anyhow::Error>) {
        if let Some(err) = error {
            *lock(&self.failed) = Some(format!("{err:#}"));
        }
        self.done.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

struct RepairOwner {
    superseded: AtomicBool,
}

struct RepairHandle {
    owner: Arc<RepairOwner>,
    slot: Arc<MemoSlot>,
}

/// File-stat identity of a snapshot manifest (TS `manifestStatOf`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManifestStat {
    mtime: std::time::SystemTime,
    size: u64,
}

/// One-shot post-restore snapshot skip: the debounced auto-snapshot that
/// follows a successful bootstrap would rewrite identical content — or, after
/// a failed restore, clobber the healthy on-disk payload with a skills-only
/// namespace — so it is skipped while the namespace is unchanged.
struct RestoredNamespaceSkip {
    manifest_stat: Option<ManifestStat>,
    completed_executions: u64,
}

/// The last committed capture, replayed while the namespace provably cannot
/// have changed since it: the recurring freshness memo. Fresh means no USER
/// execution settled since the commit — a settled cell is the only product
/// path that rebinds or mutates namespace objects; internal state requests
/// (the namespace listing, the captures themselves, the repair bootstrap)
/// settle without touching the user namespace — and the committed manifest
/// is still the one on disk (nothing external replaced the payload). A fresh
/// capture would reproduce the committed payload byte-for-byte, so the
/// kernel request — a full-namespace re-dump serialized on the kernel's
/// single request queue — is skipped wholesale. The same witness class as
/// the shipped post-restore skip and boot hold, held across every capture:
/// the compact-time prune, the dispose flush, and the debounced fire. A
/// capture that found a task, loop callback or thread a cell started still
/// alive (`background`) never arms: that work mutates the namespace between
/// cells.
#[derive(Clone)]
struct CaptureFreshness {
    /// Settled USER-execution count at the commit; any later user settle
    /// defeats the memo (internal state requests never move it), and any
    /// settled request that runs namespace code or restores the namespace
    /// clears the memo outright (see `resolve_execution`).
    user_executions: u64,
    /// The invalidation epoch at the commit: any later bump (a
    /// namespace-code or restore settle, a kernel start) defeats the
    /// memo even if the count and the stat pair still match.
    epoch: u64,
    /// The payload stat right after the commit: the load-bearing witness —
    /// it fingerprints the file a later restore actually reads, so an
    /// external payload replacement defeats the skip.
    payload_stat: Option<ManifestStat>,
    /// The manifest stat right after the commit, re-checked at every consult.
    manifest_stat: Option<ManifestStat>,
    /// The committed capture's result, replayed to callers while fresh: a
    /// fresh capture reports the same lists (the namespace is unchanged),
    /// except the prune, whose names are already gone from the live
    /// namespace (a fresh prune finds nothing).
    result: SnapshotResult,
    /// Live names above the per-variable cap survived the commit: a pruning
    /// capture must still run to remove and disclose them (#227 semantics).
    live_over_cap: bool,
}

// The mirrored TS API shape is deliberate (the booleans are the
// product's own surface, not a refactor target).
#[allow(clippy::struct_excessive_bools)]
struct Guarded {
    state: KernelState,
    start_generation: u64,
    /// Generation whose graceful `shutdown()` owns the teardown, so the exit
    /// handler must not run it.
    graceful_shutdown_generation: Option<u64>,
    teardown_in_flight: u32,
    startup_protocol_error: Option<String>,
    /// A repair discarded its kernel: the next fresh start must re-run the runtime bootstrap.
    pending_rebootstrap: bool,
    /// Restore the saved namespace on that fresh start too (false when the
    /// snapshot itself is the declared culprit). A failed non-repair restore
    /// re-arms it: the namespace never got the saved state, so the on-disk
    /// payload must stay the fresher copy (dispose flush skips it).
    pending_restore: bool,
    /// Settled-execution counter: the post-restore skip arm and the debounced
    /// snapshot compare it to spot a real cell in between.
    completed_executions: u64,
    /// Settled USER executions only: internal state requests (the namespace
    /// listing, the captures, the repair bootstrap) settle like any request
    /// but never change the user namespace, so the capture-freshness memo
    /// compares this counter — a real cell is the only product path that
    /// rebinds or mutates namespace objects between captures.
    user_executions: u64,
    /// A restore attempt failed outright or revived only part of the saved
    /// namespace: the on-disk payload stays the fresher copy, so the dispose
    /// flush must not overwrite it. Unlike `pending_restore`, the reprovision
    /// retry does not clear it — only a fully-successful restore does.
    restore_incomplete: bool,
    /// The restore settle's execution count: the debounced auto-snapshot the
    /// bootstrap schedules stays suppressed until a third execution (any user
    /// cell) settles, so a zero/near-zero debounce cannot fire before the
    /// post-restore skip arm is installed (production order: bootstrap, then
    /// the arm).
    restore_boot_hold: Option<u64>,
    /// Tri-state manifest stat of the last non-repair restore ATTEMPT:
    /// `None` = no attempt yet, `Some(None)` = manifest was missing at it.
    #[allow(clippy::option_option)] // the tri-state IS the semantics
    restored_manifest_stat: Option<Option<ManifestStat>>,
    /// Armed one-shot post-restore snapshot skip (see `RestoredNamespaceSkip`).
    restored_namespace_skip: Option<RestoredNamespaceSkip>,
    /// The last committed capture while the namespace provably cannot have
    /// changed: the recurring freshness memo every capture entry consults
    /// (see `CaptureFreshness`).
    capture_freshness: Option<CaptureFreshness>,
    /// Bumped by every memo invalidation (a namespace-code or restore
    /// settle, a kernel start): the consult and the arm compare it, so an
    /// invalidation that lands while a capture's own request is in flight
    /// can never be re-described by that capture's post-await arm.
    freshness_epoch: u64,
    /// Bumped by every capture COMMIT: the arm compares it so only the
    /// LATEST capture's record arms — a straggling earlier capture's
    /// delayed stat probe could otherwise pair its stale result lists with
    /// the newer capture's files.
    capture_sequence: u64,
    /// Unattributed stream text that arrived between cells; surfaced on the next execution.
    pending_background_output: String,
    pending_background_output_chars: usize,
    pending_background_output_truncated: bool,
    /// What did not fit the head of `pending_background_output`.
    pending_background_tail: requests::BackgroundTail,
    flushing_snapshot_for_dispose: bool,
    protocol_repair: Option<Arc<RepairHandle>>,
    /// A protocol repair is killing its child to settle at Idle: the kernel
    /// reads Shutdown meanwhile, but is not defunct.
    discarding: bool,
    kernel_stderr: String,
    background_bash_handles: HashMap<String, i32>,
    handled_host_request_ids: (HashSet<String>, VecDeque<String>),
    /// Resolvers for done events outside the active execution (the shutdown reply).
    pending_done_waiters: HashMap<String, oneshot::Sender<()>>,
    /// Resolvers for the out-of-band requests (bash activity, variables).
    side_waiters: HashMap<String, oneshot::Sender<Value>>,
    host_inflight: Vec<tokio::task::JoinHandle<()>>,
    /// Running requests, oldest first: at most one the caller still waits
    /// for, beside cells in the background.
    active_executions: Vec<Arc<ActiveExecution>>,
    /// Source of the most recently started cell, retained after it finishes so
    /// rlm.run spawns from detached asyncio tasks (cell already idle) can
    /// still attribute their spawning program.
    last_cell_code: Option<String>,
    ready_tx: Option<oneshot::Sender<anyhow::Result<i64>>>,
}

struct ChildHandle {
    pid: i32,
    stdin: Arc<tokio::sync::Mutex<Option<tokio::process::ChildStdin>>>,
    exit_rx: tokio::sync::watch::Receiver<Option<ExitInfo>>,
}

/// The RLM kernel manager: owns one `python -m rlm.repl` subprocess and the
/// JSON-lines protocol v3 conversation with it.
#[derive(Clone)]
pub struct ReplKernelManager {
    pub(crate) inner: Arc<Inner>,
}

impl std::fmt::Debug for ReplKernelManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplKernelManager")
            .field("running", &self.is_running())
            .field("defunct", &self.is_defunct())
            .field("owner_session_id", &self.owner_session_id())
            .finish()
    }
}

pub(crate) struct Inner {
    options: KernelManagerOptions,
    freshness_stat_probe: std::sync::atomic::AtomicBool,
    resolved_python: Mutex<Option<std::path::PathBuf>>,
    guarded: Mutex<Guarded>,
    child: Mutex<Option<ChildHandle>>,
    busy_notify: Notify,
    /// Serializes `execute()` calls — the runtime runs one request at a time.
    execution_queue: tokio::sync::Mutex<()>,
    start_memo: Mutex<Option<Arc<MemoSlot>>>,
    shutdown_memo: Mutex<Option<Arc<MemoSlot>>>,
    rebootstrap_memo: Mutex<Option<Arc<MemoSlot>>>,
    flush_memo: Mutex<Option<Arc<MemoSlot>>>,
    snapshot_timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stderr_closed: Notify,
    stderr_closed_flag: AtomicBool,
    /// File receiving pre-ready kernel stderr, with its remaining write budget.
    stderr_log: Mutex<Option<Arc<Mutex<StderrLog>>>>,
    /// The host's live view of the kernel (`set_change_listener`).
    change_listener: Mutex<Option<KernelChangeListener>>,
}

struct StderrLog {
    file: std::fs::File,
    budget: u64,
}

impl Inner {
    /// Tell the host's live view what changed. A panicking listener lands
    /// in the diagnostics tail, never on the kernel's event path.
    pub(crate) fn notify_change(&self, change: KernelChange) {
        let Some(listener) = lock(&self.change_listener).clone() else {
            return;
        };
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(change))).is_err() {
            self.append_diagnostic("kernel change listener failed");
        }
    }

    /// The running request `id` names.
    fn execution_for(&self, id: &str) -> Option<Arc<ActiveExecution>> {
        lock(&self.guarded)
            .active_executions
            .iter()
            .find(|execution| execution.request_id == id)
            .cloned()
    }

    /// Whether a cell runs in the background.
    pub(crate) fn has_detached_execution(&self) -> bool {
        lock(&self.guarded)
            .active_executions
            .iter()
            .any(|execution| execution.detached.load(Ordering::SeqCst))
    }

    /// The cell in the background numbered `cell`, as far as the kernel named it.
    fn detached_execution_numbered(&self, cell: u64) -> Option<Arc<ActiveExecution>> {
        lock(&self.guarded)
            .active_executions
            .iter()
            .find(|execution| {
                execution.detached.load(Ordering::SeqCst) && *lock(&execution.cell) == Some(cell)
            })
            .cloned()
    }

    /// Whether the execution still runs here: listed and not settled.
    pub(crate) fn execution_is_live(&self, execution: &Arc<ActiveExecution>) -> bool {
        self.execution_is_listed(execution) && !lock(&execution.buffers).settled
    }

    /// Whether the execution is one of the running requests.
    fn execution_is_listed(&self, execution: &Arc<ActiveExecution>) -> bool {
        lock(&self.guarded)
            .active_executions
            .iter()
            .any(|active| Arc::ptr_eq(active, execution))
    }

    /// Drop a request that never ran (its write failed or never happened).
    pub(crate) fn remove_active_execution(&self, execution: &Arc<ActiveExecution>) {
        let removed = {
            let mut g = lock(&self.guarded);
            let before = g.active_executions.len();
            g.active_executions
                .retain(|active| !Arc::ptr_eq(active, execution));
            before != g.active_executions.len()
        };
        execution.notify_terminated();
        if removed {
            self.busy_notify.notify_waiters();
        }
    }

    /// Ask the kernel about its cells (out-of-band, answered without the
    /// loop), reserving numbers for the waiting requests in `reserve`.
    /// `None` when it did not answer in time, the write included.
    pub(crate) async fn query_cells(&self, reserve: &[String]) -> Option<CellsReply> {
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        lock(&self.guarded).side_waiters.insert(id.clone(), tx);
        let mut frame = json!({"type": "cells", "id": id});
        if !reserve.is_empty() {
            frame["reserve"] = json!(reserve);
        }
        let reply = tokio::time::timeout(Duration::from_millis(CELL_NUMBER_QUERY_MS), async {
            self.write_line(&frame).await.ok()?;
            rx.await.ok()
        })
        .await;
        lock(&self.guarded).side_waiters.remove(&id);
        let reply = CellsReply::parse(&reply.ok()??);
        for (request_id, cell) in &reply.numbers {
            if let Some(execution) = self.execution_for(request_id) {
                *lock(&execution.cell) = Some(*cell);
            }
        }
        Some(reply)
    }

    /// Send `execution` its interrupt, unless a stop already did: one cell
    /// takes one interrupt, whoever stops it (its call's abort, `stop_cell`,
    /// a cancel). Returns when it was first sent.
    pub(crate) async fn interrupt_once(
        &self,
        execution: &Arc<ActiveExecution>,
        deadline: tokio::time::Instant,
    ) -> tokio::time::Instant {
        let first = {
            let mut sent = lock(&execution.interrupted_at);
            if let Some(at) = *sent {
                return at;
            }
            let now = tokio::time::Instant::now();
            *sent = Some(now);
            now
        };
        if self.execution_is_live(execution) {
            tokio::select! {
                _ = self.interrupt(Some(&execution.request_id)) => {}
                () = tokio::time::sleep_until(deadline) => {}
            }
        }
        first
    }

    /// Interrupt once. The write deadline bounds the send, not the cleanup:
    /// the first positive acknowledgement starts the grace period.
    pub(crate) async fn stop_execution(
        self: &Arc<Self>,
        execution: &Arc<ActiveExecution>,
    ) -> CellStop {
        let mut settled_rx = execution.settled_tx.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(CELL_STOP_WRITE_MS);
        self.interrupt_once(execution, deadline).await;
        self.diagnose_ignored_interrupt(execution, &mut settled_rx)
            .await
    }

    /// Retire only on evidence about this execution. Its own code stalling
    /// the loop for [`CELL_STOP_HELD_MS`] counts whether or not the interrupt
    /// reached it: on Windows the interrupt lands only once a blocking call
    /// returns, and native code may never let it in. After a confirmed
    /// delivery, a cleanup on a free loop gets [`CELL_STOP_OUTLIVE_MS`]. Time
    /// spent behind other code never counts, a retry sends no second signal,
    /// and a kernel that does not answer proves nothing.
    pub(crate) async fn diagnose_ignored_interrupt(
        &self,
        execution: &Arc<ActiveExecution>,
        settled_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> CellStop {
        use tokio::time::Instant;
        let request_id = execution.request_id.as_str();
        let mut blocked_since = Instant::now();
        let mut delivered_since = None;
        let mut held_since = None;
        let mut previous_probe = None;
        loop {
            let recheck = Instant::now() + Duration::from_millis(CELL_STOP_RECHECK_MS);
            if wait_settled(settled_rx, recheck).await {
                return CellStop::Stopped;
            }
            let Some(reply) = self.query_cells(&[]).await else {
                // Native code holding Python's GIL freezes the runtime's
                // threads too; the interrupt waits in the pipe meanwhile.
                return CellStop::Unresponsive { sent: true };
            };
            let now = Instant::now();
            if !reply.numbers.contains_key(request_id) && !reply.waiting.contains(request_id) {
                // Its done is in transit.
                wait_settled(
                    settled_rx,
                    now + Duration::from_millis(CELL_NUMBER_QUERY_MS),
                )
                .await;
                return CellStop::Stopped;
            }
            let progressed = previous_probe.is_some_and(|probe| reply.probe_seen >= probe);
            let stalled = previous_probe.is_some() && !progressed;
            previous_probe = reply.probe_sent;
            let delivered = reply.interrupt_delivered.contains(request_id)
                && !reply.cancel_pending.contains(request_id)
                && !reply.waiting.contains(request_id);
            let holder = reply.holder.as_ref().filter(|h| h.confirmed);
            let own = holder.is_some_and(|h| h.request_id.as_deref() == Some(request_id));
            let free = reply.holder.is_none() || progressed;
            if own && stalled {
                // One continuous stall by its own code: any progress, or
                // another occupant, starts the count over.
                blocked_since = now;
                if now.duration_since(*held_since.get_or_insert(now))
                    >= Duration::from_millis(CELL_STOP_HELD_MS)
                {
                    let why = if delivered {
                        RetireReason::Ignored
                    } else {
                        RetireReason::Unreachable
                    };
                    return if self.retire_for_ignored_interrupt(execution, why) {
                        CellStop::KernelRetired { why }
                    } else {
                        CellStop::Stopped
                    };
                }
                continue;
            }
            held_since = None;
            if delivered && (own || free) {
                blocked_since = now;
                let since = *delivered_since.get_or_insert(now);
                if free && now.duration_since(since) >= Duration::from_millis(CELL_STOP_OUTLIVE_MS)
                {
                    let why = RetireReason::Outlived;
                    return if self.retire_for_ignored_interrupt(execution, why) {
                        CellStop::KernelRetired { why }
                    } else {
                        CellStop::Stopped
                    };
                }
                continue;
            }
            delivered_since = None;
            if now.duration_since(blocked_since) >= Duration::from_millis(CELL_STOP_BLOCKED_MS) {
                // Other code holds the loop, or the cancel has yet to reach it.
                return CellStop::Blocked {
                    holder: holder.filter(|_| !own).and_then(|h| h.cell),
                };
            }
        }
    }

    /// A cell in the background settled: capture the namespace it may have
    /// changed, tell the live view, and hear the settlement once nothing runs
    /// in the background any more.
    pub(crate) fn after_background_cell_settled(self: &Arc<Self>) {
        if self.is_running_state() {
            let manager = ReplKernelManager {
                inner: Arc::clone(self),
            };
            manager.schedule_snapshot();
        }
        self.notify_change(KernelChange::Cell);
        let idle = {
            let g = lock(&self.guarded);
            g.background_bash_handles.is_empty()
                && !g
                    .active_executions
                    .iter()
                    .any(|execution| execution.detached.load(Ordering::SeqCst))
        };
        if idle {
            self.notify_background_work_settled();
        }
    }

    /// A cell in the background kept running after its stop (`why`). Retire
    /// the kernel (the next call starts a new one, which revives the last
    /// snapshot). The cell settles with an error naming it. Its done and the retirement race:
    /// whichever settles the cell first wins, under the cell's lock, and
    /// only a won retirement kills the kernel (`true`).
    pub(crate) fn retire_for_ignored_interrupt(
        &self,
        execution: &Arc<ActiveExecution>,
        why: RetireReason,
    ) -> bool {
        let mut buffers = lock(&execution.buffers);
        if buffers.settled || !self.execution_is_listed(execution) {
            return false;
        }
        buffers.status = ExecuteStatus::Error;
        let why = match why {
            RetireReason::Ignored => "The cell ignored its interrupt".to_string(),
            RetireReason::Unreachable => format!(
                "The cell's own code kept the kernel blocked for {} s in a call its interrupt cannot break",
                CELL_STOP_HELD_MS / 1000
            ),
            RetireReason::Outlived => format!(
                "The cell was still running {} s after its interrupt reached it",
                cell_stop_outlive_seconds()
            ),
        };
        buffers.error = Some(KernelError {
            ename: "KernelRestarted".to_string(),
            evalue: format!(
                "{why}, so the kernel was restarted; variables not saved in its last snapshot are lost."
            ),
            traceback: Vec::new(),
        });
        self.settle_locked(execution, buffers, true);
        self.supersede_protocol_repair();
        lock(&self.guarded).state = KernelState::Shutdown;
        live_kernels::remove_inner(self);
        self.cleanup_resources(Signal::Kill);
        true
    }

    /// Fire the embedding's background-work settlement notice (TS
    /// `ReplKernelManager`'s `onBackgroundWorkSettled`): the settlement is
    /// already recorded on the activity map, so a host-callback panic
    /// neither breaks the kernel event path nor aborts the teardown — it
    /// lands in the diagnostics tail.
    fn notify_background_work_settled(&self) {
        let Some(callback) = self.options.on_background_work_settled.clone() else {
            return;
        };
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback())) {
            let reason = panic
                .downcast_ref::<&str>()
                .map(|message| (*message).to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            self.append_diagnostic(&format!(
                "background work settled callback failed: {reason}"
            ));
        }
    }
}

impl ActiveExecution {
    /// Mark the execution terminal and wake its watchers: they exit instead
    /// of awaiting a stop signal that will never fire.
    pub(crate) fn notify_terminated(&self) {
        let _ = self.settled_tx.send_if_modified(|settled| {
            if *settled {
                false
            } else {
                *settled = true;
                true
            }
        });
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Synchronous best-effort cleanup, mirroring disposeSync().
        self.supersede_protocol_repair();
        lock(&self.guarded).state = KernelState::Shutdown;
        live_kernels::remove_inner(self);
        self.cleanup_resources(Signal::Kill);
    }
}

// The manager's sections live in child modules; all sections operate on the
// same [`Inner`] state defined here, so private fields stay in this module.
mod delegations;
mod events;
mod execution;
mod host_requests;
mod repair;
mod requests;
mod snapshot;
mod startup;
mod teardown;

pub(crate) use requests::strip_runtime_cut_marker;
use requests::{cut_text, describe_failure, HeadTailBuffer, Signal};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

impl ReplKernelManager {
    #[must_use]
    pub fn new(options: KernelManagerOptions) -> Self {
        let inner = Arc::new(Inner {
            options,
            freshness_stat_probe: std::sync::atomic::AtomicBool::new(false),
            resolved_python: Mutex::new(None),
            guarded: Mutex::new(Guarded {
                state: KernelState::Idle,
                start_generation: 0,
                graceful_shutdown_generation: None,
                teardown_in_flight: 0,
                startup_protocol_error: None,
                pending_rebootstrap: false,
                pending_restore: false,
                completed_executions: 0,
                user_executions: 0,
                restore_incomplete: false,
                restore_boot_hold: None,
                restored_manifest_stat: None,
                restored_namespace_skip: None,
                capture_freshness: None,
                freshness_epoch: 0,
                capture_sequence: 0,
                pending_background_output: String::new(),
                pending_background_output_chars: 0,
                pending_background_output_truncated: false,
                pending_background_tail: requests::BackgroundTail::default(),
                flushing_snapshot_for_dispose: false,
                protocol_repair: None,
                discarding: false,
                kernel_stderr: String::new(),
                background_bash_handles: HashMap::new(),
                handled_host_request_ids: (HashSet::new(), VecDeque::new()),
                pending_done_waiters: HashMap::new(),
                side_waiters: HashMap::new(),
                host_inflight: Vec::new(),
                active_executions: Vec::new(),
                last_cell_code: None,
                ready_tx: None,
            }),
            child: Mutex::new(None),
            busy_notify: Notify::new(),
            execution_queue: tokio::sync::Mutex::new(()),
            start_memo: Mutex::new(None),
            shutdown_memo: Mutex::new(None),
            rebootstrap_memo: Mutex::new(None),
            flush_memo: Mutex::new(None),
            snapshot_timer: Mutex::new(None),
            stderr_closed: Notify::new(),
            stderr_closed_flag: AtomicBool::new(false),
            stderr_log: Mutex::new(None),
            change_listener: Mutex::new(None),
        });
        Self { inner }
    }

    /// Hear what changes in the kernel (`None` stops): its `bash()` handles
    /// and its cells.
    pub fn set_change_listener(&self, listener: Option<KernelChangeListener>) {
        *lock(&self.inner.change_listener) = listener;
    }

    #[must_use]
    pub fn owner_session_id(&self) -> Option<&str> {
        self.inner.options.session_id.as_deref()
    }

    /// Whether a `bash()` command or a cell still runs in the background.
    #[must_use]
    pub fn has_background_work(&self) -> bool {
        let g = lock(&self.inner.guarded);
        !g.background_bash_handles.is_empty()
            || g.active_executions
                .iter()
                .any(|execution| execution.detached.load(Ordering::SeqCst))
    }

    /// Whether a cell runs in the background (its call stopped waiting).
    #[must_use]
    pub fn has_detached_cells(&self) -> bool {
        self.inner.has_detached_execution()
    }

    /// Only the current, running kernel can promise a read from `_out`.
    pub(crate) async fn output_records(&self) -> Option<HashMap<u64, RecordLosses>> {
        let reply = self.inner.query_cells(&[]).await?;
        self.is_running().then_some(reply.records)
    }

    /// The request ids of the cells running in the background.
    #[must_use]
    pub fn detached_cell_ids(&self) -> Vec<String> {
        lock(&self.inner.guarded)
            .active_executions
            .iter()
            .filter(|execution| execution.detached.load(Ordering::SeqCst))
            .map(|execution| execution.request_id.clone())
            .collect()
    }

    /// Stop every cell running in the background, each like `stop_cell`.
    pub fn stop_detached_cells(
        &self,
    ) -> impl std::future::Future<Output = Vec<CellStop>> + Send + 'static {
        let executions: Vec<Arc<ActiveExecution>> = lock(&self.inner.guarded)
            .active_executions
            .iter()
            .filter(|execution| execution.detached.load(Ordering::SeqCst))
            .cloned()
            .collect();
        let inner = self.inner.clone();
        async move {
            futures::future::join_all(
                executions
                    .iter()
                    .map(|execution| inner.stop_execution(execution)),
            )
            .await
        }
    }

    /// Stop the cell numbered `cell` that runs in the background: interrupt
    /// it (a cell still waiting to start never starts), and retire its
    /// kernel only when the cell itself ignores the interrupt. Resolves once
    /// it settled, its kernel was retired, or other code holding the
    /// kernel's thread keeps its cancel pending.
    pub async fn stop_cell(&self, cell: u64) -> CellStop {
        let mut execution = self.inner.detached_execution_numbered(cell);
        if execution.is_none() {
            // Numbers the kernel never reported yet: one `cells` names them all.
            let unnumbered: Vec<String> = lock(&self.inner.guarded)
                .active_executions
                .iter()
                .filter(|e| e.detached.load(Ordering::SeqCst) && lock(&e.cell).is_none())
                .map(|e| e.request_id.clone())
                .collect();
            if !unnumbered.is_empty() {
                if self.inner.query_cells(&unnumbered).await.is_none() {
                    // A frozen kernel cannot say which cell runs under it.
                    return CellStop::Unresponsive { sent: false };
                }
                execution = self.inner.detached_execution_numbered(cell);
            }
        }
        let Some(execution) = execution else {
            return CellStop::NotRunning;
        };
        self.inner.stop_execution(&execution).await
    }

    /// Process id of the spawned kernel child, when present. Used by tests and
    /// orphan bookkeeping; not part of the TS surface.
    #[must_use]
    pub fn process_id(&self) -> Option<i32> {
        lock(&self.inner.child).as_ref().map(|c| c.pid)
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        lock(&self.inner.guarded).state == KernelState::Running
    }

    /// Terminal: the kernel died or was torn down; only a fresh manager can serve again.
    #[must_use]
    pub fn is_defunct(&self) -> bool {
        let g = lock(&self.inner.guarded);
        g.state == KernelState::Shutdown && !g.discarding
    }

    /// Diagnostics tail (kernel stderr, at most the last 8 KiB).
    #[must_use]
    pub fn kernel_stderr(&self) -> String {
        lock(&self.inner.guarded).kernel_stderr.clone()
    }

    // ---------------------------------------------------------------- start

    /// Start the kernel, memoizing concurrent callers onto one startup.
    /// An aborted signal abandons the wait without stopping the underlying
    /// startup, mirroring the TS `raceStartupWithAbort`.
    ///
    /// # Errors
    ///
    /// Returns an error when the abort signal is already cancelled or fires
    /// during the wait, when the kernel process fails to spawn or bootstrap,
    /// or when the startup task itself fails to join.
    pub async fn start(&self, options: KernelStartOptions) -> anyhow::Result<()> {
        if let Some(signal) = &options.signal {
            if signal.is_aborted() {
                return Err(anyhow!("Kernel startup aborted"));
            }
        }
        // The guard is strictly scoped: a conditionally dropped non-Send
        // MutexGuard would make the whole future non-Send.
        let existing = lock(&self.inner.start_memo).as_ref().cloned();
        if let Some(existing) = existing {
            return existing
                .wait_or_abort(options.signal.as_ref(), "Kernel startup aborted")
                .await;
        }
        let slot = {
            let mut memo = lock(&self.inner.start_memo);
            let slot = MemoSlot::new();
            *memo = Some(slot.clone());
            slot
        };
        // Owner: run the startup to completion in a task so the caller\'s abort
        // signal can abandon the wait without killing the kernel for others.
        let inner = self.inner.clone();
        let run_slot = slot.clone();
        let wait_signal = options.signal.clone();
        let task = tokio::spawn(async move {
            let result = inner.do_start(&options).await;
            run_slot.finish(result.as_ref().err().map(|e| anyhow!("{e:#}")));
            if result.is_err() {
                let mut memo = lock(&inner.start_memo);
                // Only clear our own memoization: a stale start must not evict a newer one.
                if matches!(memo.as_ref(), Some(current) if Arc::ptr_eq(current, &run_slot)) {
                    *memo = None;
                }
            }
            result
        });
        match wait_signal.as_ref() {
            None => match task.await {
                Ok(result) => result,
                Err(join_error) => {
                    slot.finish(Some(anyhow!("{join_error}")));
                    Err(anyhow!("{join_error}"))
                }
            },
            Some(signal) => {
                let wait = slot.wait();
                tokio::select! {
                    r = wait => {
                        // Join the task to keep it observable; its result is already in the slot.
                        let _ = task.await;
                        r
                    }
                    () = signal.cancelled() => {
                        // The startup keeps running for other callers.
                        Err(anyhow!("Kernel startup aborted"))
                    }
                }
            }
        }
    }

    // -------------------------------------------------------------- execute

    /// Execute one cell. Refreshes the on-disk snapshot after real work so a
    /// later resume (or a crash before graceful shutdown) revives the most
    /// recent namespace.
    ///
    /// # Errors
    ///
    /// Returns an error when the in-flight protocol repair fails, or when the
    /// enqueued execution fails (kernel error, timeout, or aborted request).
    pub async fn execute(&self, code: &str, opts: ExecuteOptions) -> anyhow::Result<ExecuteResult> {
        self.wait_for_protocol_repair(opts.signal.as_ref()).await?;
        let result = self.enqueue_execute(code, opts, None).await;
        // A failed cell may have bound names before it failed.
        self.inner.notify_change(KernelChange::Cell);
        let result = result?;
        // A cell in the background captures once it settles.
        if result.result.status == ExecuteStatus::Ok && result.result.detached.is_none() {
            self.schedule_snapshot();
        }
        Ok(result.result)
    }

    /// Queue and run a cell, serializing against all other executions.
    async fn enqueue_execute(
        &self,
        code: &str,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> anyhow::Result<InternalExecuteResult> {
        self.enqueue_request(
            Request::Execute {
                code: code.to_string(),
            },
            code,
            opts,
            execution_timeout_ms,
        )
        .await
    }

    /// Inspect or stop a kernel-owned bash handle without waiting behind a cell.
    /// Does not boot an idle kernel. The caller scopes this manager to its session.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, the action is
    /// unknown, `tail`/`kill` is missing its activity id, the `tail` line
    /// count is out of the 1..=200 range, or the request to the kernel
    /// fails.
    pub async fn bash_activity(
        &self,
        action: &str,
        activity_id: Option<&str>,
        lines: usize,
    ) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        // The runtime's pre-validation answers with a protocol error that
        // carries no request id (so the waiter could only time out);
        // mirror the contract locally and fail fast instead.
        if !matches!(action, "list" | "tail" | "kill" | "kill_all") {
            return Err(anyhow!("unknown bash activity action"));
        }
        let requires_id =
            matches!(action, "tail" | "kill") && activity_id.map_or("", str::trim).is_empty();
        if requires_id {
            return Err(anyhow!(
                "bash activity tail/kill requires string activityId"
            ));
        }
        if action == "tail" && !(1..=200).contains(&lines) {
            return Err(anyhow!("lines must be an integer between 1 and 200"));
        }
        self.side_request(
            json!({"type": "bash_activity", "action": action,
                   "activityId": activity_id, "lines": lines}),
            "bash activity",
            Duration::from_secs(3),
        )
        .await
    }

    /// The variables the cells made, as the host's panel lists them: name,
    /// type, and a size or a short value. Read off the cell queue; does not
    /// boot an idle kernel.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running or the request fails.
    pub async fn variables(&self) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        let mut fields = self
            .side_request(
                json!({"type": "variables"}),
                "variables",
                Duration::from_secs(3),
            )
            .await?;
        Ok(fields
            .get_mut("variables")
            .map_or_else(|| json!([]), Value::take))
    }

    /// A bounded preview of one variable's value (`preview`, `style`,
    /// `truncated`). The kernel formats it only between cells, under its own
    /// deadline.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, the name is not a
    /// listed variable, a cell is running (`busy`), or formatting fails or
    /// runs past its deadline.
    pub async fn variable_preview(&self, name: &str) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        if name.is_empty() || name.len() > 256 {
            return Err(anyhow!("Unknown variable"));
        }
        self.side_request(
            json!({"type": "variable_preview", "name": name}),
            "variable preview",
            Duration::from_secs(5),
        )
        .await
    }

    /// One out-of-band request: it bypasses the cell queue, and its done
    /// event settles a waiter of its own.
    async fn side_request(
        &self,
        mut frame: Value,
        what: &str,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let request_id = uuid::Uuid::new_v4().to_string();
        frame["id"] = json!(request_id);
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.guarded)
            .side_waiters
            .insert(request_id.clone(), tx);
        if let Err(error) = self.inner.write_line(&frame).await {
            lock(&self.inner.guarded).side_waiters.remove(&request_id);
            return Err(error);
        }
        let Ok(Ok(fields)) = tokio::time::timeout(timeout, rx).await else {
            lock(&self.inner.guarded).side_waiters.remove(&request_id);
            return Err(anyhow!("Kernel {what} request did not settle"));
        };
        if fields.get("status").and_then(Value::as_str) != Some("ok") {
            return Err(anyhow!(
                "{}",
                fields
                    .get("reason")
                    .and_then(Value::as_str)
                    .map_or_else(|| format!("Kernel {what} failed"), str::to_string)
            ));
        }
        Ok(fields)
    }

    // -------------------------------------------------------- state ops API

    /// Serialize the user namespace to disk (best-effort, per-variable).
    /// `None` when the kernel isn\'t running or no snapshot target was
    /// configured. Never fails on kernel errors; they land in diagnostics.
    pub async fn snapshot_state(&self) -> Option<SnapshotResult> {
        self.capture_snapshot(None, false).await
    }

    /// Persist the namespace, then remove variables above the per-variable cap.
    pub async fn prune_oversized_variables(&self) -> Option<SnapshotResult> {
        self.capture_snapshot(Some(SNAPSHOT_EXECUTION_TIMEOUT_MS), true)
            .await
    }

    /// Revive a previously snapshotted namespace into the kernel. Call right
    /// after `start()` and before the runtime bootstrap, which then refreshes
    /// live handles (rlm, skills) over anything restored.
    pub async fn restore_state(&self) -> Option<RestoreResult> {
        self.perform_restore(false).await
    }

    /// Arm the one-shot post-restore snapshot skip: the debounced auto-snapshot
    /// the bootstrap scheduled would rewrite identical content — or, after a
    /// failed restore, clobber the healthy on-disk payload with a skills-only
    /// namespace — so it is skipped while the namespace is unchanged. Call
    /// after the bootstrap succeeds; its own settled execution must not
    /// defeat the arm. No-op when no non-repair restore was attempted.
    pub fn mark_restored_namespace_fresh(&self) {
        self.inner.mark_restored_namespace_fresh();
    }

    /// Live user-defined top-level names, or `None` if the kernel isn\'t running.
    pub async fn list_namespace_names(&self, signal: Option<AbortSignal>) -> Option<Vec<String>> {
        if !self.is_running() {
            return None;
        }
        let opts = ExecuteOptions {
            internal: true,
            signal,
            ..ExecuteOptions::default()
        };
        match self
            .enqueue_request(Request::ListNames, "", opts, None)
            .await
        {
            Ok(r) if r.result.status == ExecuteStatus::Ok => {
                let names = r
                    .done_fields
                    .as_ref()
                    .and_then(|fields| fields.get("names"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                Some(names)
            }
            Ok(r) => {
                self.inner.append_diagnostic(&format!(
                    "namespace listing failed: {}",
                    describe_failure(&r.result)
                ));
                None
            }
            Err(error) => {
                self.inner
                    .append_diagnostic(&format!("namespace listing error: {error:#}"));
                None
            }
        }
    }

    /// Per-server MCP tool listing for the host's connections view (the
    /// runtime `mcp_status` request): one entry per requested server with
    /// its tool names/descriptions, or the error string when that server
    /// failed or timed out. `None` when the kernel isn't running.
    ///
    /// The listing opens each not-yet-connected server (bounded by
    /// `per_server_timeout_ms`), so the call can take seconds; it settles
    /// within one per-server timeout plus a margin.
    pub async fn mcp_tool_listing(
        &self,
        servers: &[String],
        per_server_timeout_ms: u64,
    ) -> Option<Vec<Value>> {
        if !self.is_running() {
            return None;
        }
        if servers.is_empty() {
            return Some(Vec::new());
        }
        // Out-of-band, on the runtime's own MCP lane: the listing never
        // waits behind a cell, and a slow or unreachable server never holds
        // the next cell behind its handshake. The kernel lists the servers
        // concurrently, so one per-server timeout plus a margin bounds it.
        let bound = Duration::from_millis(
            per_server_timeout_ms.saturating_add(MCP_STATUS_SETTLE_MARGIN_MS),
        );
        match self
            .side_request(
                json!({
                    "type": "mcp_status",
                    "servers": servers,
                    "timeout_ms": per_server_timeout_ms,
                }),
                "mcp tool listing",
                bound,
            )
            .await
        {
            Ok(fields) => Some(
                fields
                    .get("connections")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
            Err(error) => {
                self.inner
                    .append_diagnostic(&format!("mcp tool listing error: {error:#}"));
                None
            }
        }
    }

    // ----------------------------------------------------- lifecycle (rest)

    /// Resolves `true` when this call performed the cleanup (false: a
    /// concurrent teardown won; a joiner\'s options are ignored — the first
    /// caller\'s policy wins).
    ///
    /// # Errors
    ///
    /// The current implementation never returns `Err`: a failed teardown
    /// task is swallowed and reported as `Ok(false)`.
    pub async fn shutdown(&self, opts: KernelShutdownOptions) -> anyhow::Result<bool> {
        let existing = lock(&self.inner.shutdown_memo).as_ref().cloned();
        if let Some(existing) = existing {
            let _ = existing.wait().await;
            return Ok(false);
        }
        let slot = {
            let mut memo = lock(&self.inner.shutdown_memo);
            let slot = MemoSlot::new();
            *memo = Some(slot.clone());
            slot
        };
        lock(&self.inner.guarded).teardown_in_flight += 1;
        self.supersede_protocol_repair();
        let inner = self.inner.clone();
        let result = tokio::spawn(async move {
            let performed = inner.perform_shutdown(opts).await;
            slot.finish(None);
            let mut memo = lock(&inner.shutdown_memo);
            if matches!(memo.as_ref(), Some(current) if Arc::ptr_eq(current, &slot)) {
                *memo = None;
            }
            performed
        })
        .await
        .unwrap_or(false);
        lock(&self.inner.guarded).teardown_in_flight -= 1;
        Ok(result)
    }

    /// Restart the kernel: shut it down with the default options, then start
    /// it again. Does nothing when a concurrent teardown wins the shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error when a final dispose flush owns the queue tail, or
    /// when the underlying shutdown or start fails.
    pub async fn restart(&self) -> anyhow::Result<()> {
        // A final dispose flush owns the queue tail. Taking a slot now and
        // joining the in-flight shutdown would deadlock: the flush\'s snapshot
        // waits on our slot while we wait on the flush\'s shutdown.
        if lock(&self.inner.guarded).flushing_snapshot_for_dispose {
            return Err(anyhow!("Kernel is shutting down"));
        }
        let _queue_guard = self.inner.execution_queue.lock().await;
        let performed = self.shutdown(KernelShutdownOptions::default()).await?;
        if !performed {
            return Ok(());
        }
        lock(&self.inner.guarded).state = KernelState::Idle;
        lock(&self.inner.guarded).kernel_stderr.clear();
        self.start(KernelStartOptions::default()).await
    }

    pub fn kill(&self) {
        self.supersede_protocol_repair();
        {
            let mut g = lock(&self.inner.guarded);
            g.state = KernelState::Shutdown;
        }
        live_kernels::remove_inner(&self.inner);
        self.inner.cleanup_resources(Signal::Kill);
    }

    /// Synchronous best-effort cleanup. Safe to call from drop paths.
    pub fn dispose_sync(&self) {
        self.supersede_protocol_repair();
        lock(&self.inner.guarded).state = KernelState::Shutdown;
        live_kernels::remove_inner(&self.inner);
        self.inner.cleanup_resources(Signal::Term);
    }
}
