//! Shared constants, result shapes, and host-bridge types for the kernel layer.
//!
//! Ported from `core/kernel/shared.ts`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;

use crate::kernel::bootstrap::KernelPythonSkill;

pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 65_536;
pub const HOST_REQUEST_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;
pub const KERNEL_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_SNAPSHOT_DEBOUNCE_MS: u64 = 1_500;
pub const SNAPSHOT_EXECUTION_TIMEOUT_MS: u64 = 5_000;
/// Restore deserializes everything a snapshot serializes: bounded like the repair step.
pub const RESTORE_EXECUTION_TIMEOUT_MS: u64 = 30_000;
pub const KERNEL_ABORT_GRACE_MS: u64 = 1_000;
pub const KERNEL_BUSY_REUSE_WAIT_MS: u64 = 5_000;
pub const KERNEL_BUSY_INTERRUPT_INTERVAL_MS: u64 = 500;
pub const KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE: &str = "The Python kernel is still running the previously interrupted cell. Wait and try again, or kill the kernel to start fresh.";
/// A state request or an internal op cannot start while a cell runs in the
/// background (user cells run beside it).
pub const KERNEL_BUSY_BACKGROUND_CELL_MESSAGE: &str =
    "The Python kernel is running a cell in the background, so this request cannot start until it ends.";

/// Cap for unattributed background output buffered between and during cells.
pub const MAX_BACKGROUND_OUTPUT_CHARS: usize = 64 * 1024;

pub const MAX_KERNEL_STDERR_CHARS: usize = 8 * 1024;
pub const MAX_KERNEL_STDERR_LOG_BYTES: u64 = 5 * 1024 * 1024;
pub const KERNEL_STDERR_LOG_BUDGET_MARKER: &str = "[stderr log budget exhausted]\n";

/// Hard ceiling on a single attachment's base64 payload, a defensive guard
/// against a runaway direct display emit. The `attach-image` skill caps its own
/// images well under this, so a skill-produced attachment is never dropped
/// here — only a non-skill emit can hit this.
pub const MAX_ATTACHMENT_DATA_CHARS: usize = 10_000_000;

/// MIME tag the `edit` skill emits diff payloads under.
pub const DIFF_DISPLAY_MIME: &str = "application/vnd.unharnessed.diff+json";
/// MIME tag the `attach-image` skill and the runtime's `attach_audio` emit
/// media payloads under.
pub const ATTACHMENT_DISPLAY_MIME: &str = "application/vnd.unharnessed.attachment+json";
/// Internal lifetime notices, consumed before user display rendering.
pub const BASH_ACTIVITY_DISPLAY_MIME: &str = "application/vnd.unharnessed.bash-activity+json";

pub const EXECUTE_STATUS_OK: &str = "ok";
pub const EXECUTE_STATUS_ERROR: &str = "error";
pub const EXECUTE_STATUS_ABORTED: &str = "aborted";

/// Execution status of one cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecuteStatus {
    #[default]
    Ok,
    Error,
    Aborted,
}

impl ExecuteStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ExecuteStatus::Ok => EXECUTE_STATUS_OK,
            ExecuteStatus::Error => EXECUTE_STATUS_ERROR,
            ExecuteStatus::Aborted => EXECUTE_STATUS_ABORTED,
        }
    }
}

/// Stream a streamed chunk belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamName {
    Stdout,
    Stderr,
}

/// Callback receiving streamed output chunks as they arrive.
pub type StreamCallback = Arc<dyn Fn(&str, StreamName) + Send + Sync>;

/// Fires when the kernel's last live background `bash()` handle settles
/// (its activity track empties or the kernel tears down), so owed
/// continuations can resume (TS `KernelManagerOptions.onBackgroundWorkSettled`).
pub type BackgroundWorkSettledCallback = Arc<dyn Fn() + Send + Sync>;

/// What changed in a running kernel, for a host that shows it live: a
/// `bash()` handle started or settled, a cell ran (its variables may
/// have changed, and a handle it left running became a background one), or
/// a new kernel revived the session's saved namespace (or tried to).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelChange {
    Bash,
    Cell,
    Restored,
}

/// Hears each [`KernelChange`]; called on the kernel's event path, so it
/// must return at once.
pub type KernelChangeListener = Arc<dyn Fn(KernelChange) + Send + Sync>;

/// One file edit, captured from a [`DIFF_DISPLAY_MIME`] display payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelDiffDisplay {
    pub path: String,
    pub old_str: String,
    pub new_str: String,
    /// 1-based line where `old_str` begins in the file, for absolute line numbers.
    pub start_line: Option<u64>,
}

/// One media attachment, captured from an [`ATTACHMENT_DISPLAY_MIME`] display payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelAttachment {
    pub mime_type: String,
    /// base64-encoded bytes.
    pub data: String,
    /// Source path, surfaced to the TUI renderer.
    pub path: Option<String>,
    /// How long a recording plays; `None` for an image.
    pub duration_ms: Option<u64>,
}

/// A kernel error reported by a failed cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelError {
    pub ename: String,
    pub evalue: String,
    pub traceback: Vec<String>,
}

/// Where a captured text lost its middle to its cap: the kept text is the
/// head and the tail joined, and `at` is the byte offset where they meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamCut {
    /// Byte offset of the dropped middle in the kept text.
    pub at: usize,
    /// Characters dropped there.
    pub omitted: usize,
}

/// The end of a text the runtime cut in transit (an error whose message
/// outgrew the frame): its last characters, and how many characters lie
/// between the head the frame kept and them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextTail {
    pub text: String,
    pub omitted: usize,
}

/// The characters the kernel's record of a cell (`_out[N]`) could not keep,
/// per part: what a result may promise to be readable there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecordLosses {
    pub stdout: usize,
    pub stderr: usize,
    pub result: usize,
    pub error: usize,
    /// The record no longer keeps the cell at all (its total cap): nothing
    /// may point to `_out[N]`.
    pub evicted: bool,
}

impl RecordLosses {
    /// The losses a runtime reports, `{part: characters}` (`dropped`).
    #[must_use]
    pub fn from_parts(parts: Option<&serde_json::Value>) -> Self {
        let lost = |part: &str| {
            parts
                .and_then(|parts| parts.get(part))
                .and_then(serde_json::Value::as_u64)
                .map_or(0, |chars| chars as usize)
        };
        Self {
            stdout: lost("stdout"),
            stderr: lost("stderr"),
            result: lost("result"),
            error: lost("error"),
            evicted: false,
        }
    }
}

/// Why a stop retired the kernel of the cell it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireReason {
    /// The cell took its interrupt, and its own code kept the kernel blocked.
    Ignored,
    /// Its own code kept the kernel blocked without taking the interrupt: a
    /// call the interrupt cannot break (native code that never lets it in;
    /// on Windows, any blocking call until it returns).
    Unreachable,
    /// It took its interrupt and kept running on a free loop.
    Outlived,
}

/// Why a call stopped waiting for its cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetachReason {
    /// The call's wait ran out.
    #[default]
    WaitBudget,
    /// A message for the running turn arrived (the session's cell wake).
    Steered,
}

/// A cell the call stopped waiting for: it keeps running, and its
/// completion goes to [`ExecuteOptions::on_background_cell`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DetachedCell {
    /// The cell's request id.
    pub request_id: String,
    /// The cell's number N (`<cell-N>`, `_out[N]`), when the kernel named it.
    pub cell: Option<u64>,
    /// How long the call waited, in milliseconds.
    pub waited_ms: u64,
    /// Why the call stopped waiting.
    pub reason: DetachReason,
    /// The cell had not started yet: blocking code of another cell held the
    /// kernel (it starts once that code lets go, or is refused).
    pub waiting: bool,
    /// Characters of stdout and stderr the call's result already showed
    /// (its head and tail, the rest named by `_out`): the completion's
    /// report starts after them.
    pub shown_stdout: usize,
    pub shown_stderr: usize,
}

/// The session's count of cells whose call stopped waiting and whose
/// completion is not delivered yet: a cell counts from its detach until
/// its outcome is queued for the session, so nothing deciding the session
/// is idle misses it, even when its kernel is replaced meanwhile.
#[derive(Debug, Default)]
pub struct PendingCompletions {
    count: std::sync::atomic::AtomicUsize,
}

impl PendingCompletions {
    /// The completions still owed.
    #[must_use]
    pub fn count(&self) -> usize {
        self.count.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Count one completion as owed until the hold drops.
    #[must_use]
    pub fn acquire(self: &Arc<Self>) -> PendingCompletionHold {
        self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        PendingCompletionHold {
            owner: Arc::clone(self),
        }
    }
}

/// One owed completion: released exactly once, when dropped.
#[derive(Debug)]
pub struct PendingCompletionHold {
    owner: Arc<PendingCompletions>,
}

impl Drop for PendingCompletionHold {
    fn drop(&mut self) {
        self.owner
            .count
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The completion of a cell its call stopped waiting for.
#[derive(Debug, Clone)]
pub struct BackgroundCellOutcome {
    pub detached: DetachedCell,
    pub result: ExecuteResult,
}

/// Receives [`BackgroundCellOutcome`]s; called once per detached cell.
pub type BackgroundCellCallback = Arc<dyn Fn(BackgroundCellOutcome) + Send + Sync>;

/// Result of executing one cell.
#[derive(Debug, Clone)]
pub struct ExecuteResult {
    /// The kept stdout: the whole stream, or its head and tail (see `stdout_cut`).
    pub stdout: String,
    pub stderr: String,
    /// Where `stdout` lost its middle to the per-stream cap.
    pub stdout_cut: Option<StreamCut>,
    pub stderr_cut: Option<StreamCut>,
    /// Text of the cell's trailing expression value, if the cell produced one.
    pub result: Option<String>,
    pub result_cut: Option<StreamCut>,
    /// The cell's number N: `<cell-N>` in tracebacks, `_out[N]` in the kernel.
    pub cell: Option<u64>,
    /// Set when the call returned while the cell kept running.
    pub detached: Option<DetachedCell>,
    /// Diffs emitted via display events, in order.
    pub diffs: Option<Vec<KernelDiffDisplay>>,
    /// Media attachments emitted via display events, in order.
    pub attachments: Option<Vec<KernelAttachment>>,
    /// Output that arrived without this cell's id (user threads, other cells' leftovers, raw fd writes).
    pub background_output: Option<String>,
    /// Where `background_output` lost its middle to its cap.
    pub background_output_cut: Option<StreamCut>,
    pub status: ExecuteStatus,
    pub error: Option<KernelError>,
    /// The end of the error's last traceback line when the runtime cut it
    /// in transit (the error event keeps its head).
    pub error_tail: Option<TextTail>,
    /// What the kernel's record of the cell (`_out[N]`) could not keep.
    pub record_losses: RecordLosses,
    /// A real BashHandle.tail call, not a read of arbitrary data.
    pub handle_tail: bool,
    pub duration_ms: u64,
}

/// Options for one `execute` call.
#[derive(Default)]
pub struct ExecuteOptions {
    /// Aborting interrupts the kernel out-of-band.
    pub signal: Option<crate::kernel::cancellation::AbortSignal>,
    /// Streaming callback for stdout/stderr chunks.
    pub on_stream: Option<StreamCallback>,
    /// Cap stdout / stderr / result at this many characters, keeping their
    /// head and tail. Default 65536.
    pub max_output_chars: Option<usize>,
    /// How long this call waits for its cell, from the request write: a cell
    /// still running then keeps running while the call returns its output so
    /// far ([`ExecuteResult::detached`]). `None` or 0: wait until it settles.
    /// Only user cells honor it.
    pub wait_ms: Option<u64>,
    /// Receives the completion of this call's cell when the call stopped
    /// waiting for it (`None`: the cell still runs, its completion is dropped).
    pub on_background_cell: Option<BackgroundCellCallback>,
    /// Ends the call's wait early, leaving the cell running: the session's
    /// signal that a message for the running turn arrived. Only user cells
    /// with a wait (`wait_ms`) honor it.
    pub wake: Option<crate::kernel::cell_wake::CellWake>,
    /// Counts this call's cell from its detach until its completion went to
    /// `on_background_cell` (see [`PendingCompletions`]).
    pub pending_completions: Option<Arc<PendingCompletions>>,
    /// Synthetic host cell (snapshot/restore/list); excluded from lastCellCode attribution.
    pub internal: bool,
    /// The protocol repair's own request; exempt from waiting on the repair it belongs to.
    pub protocol_repair: bool,
}

/// The error raised when a new cell cannot start because the previously
/// interrupted cell is still running.
#[derive(Debug, thiserror::Error)]
#[error("{KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE}")]
pub struct KernelBusyAfterInterruptError;

/// A typed request from Python code running in the kernel to the host.
#[derive(Debug, Clone)]
pub struct HostRequestPayload {
    /// The request payload with `cellSourceCode` merged in when known.
    pub data: Value,
    /// Source of the cell that triggered the request, when attributable.
    pub cell_source_code: Option<String>,
}

pub type HostHandlerFuture = Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send>>;
pub type HostHandlerFn = Arc<dyn Fn(HostRequestPayload) -> HostHandlerFuture + Send + Sync>;

/// Handles one typed request from Python code running in the kernel.
/// The returned value is delivered verbatim to the Python caller.
pub trait HostRequestHandler: Send + Sync {
    fn handle(&self, payload: HostRequestPayload) -> HostHandlerFuture;
}

impl<F> HostRequestHandler for F
where
    F: Fn(HostRequestPayload) -> HostHandlerFuture + Send + Sync,
{
    fn handle(&self, payload: HostRequestPayload) -> HostHandlerFuture {
        self(payload)
    }
}

/// Build a [`HostRequestHandler`] from a closure returning a future.
pub fn host_handler<F, Fut>(f: F) -> HostHandlerFn
where
    F: Fn(HostRequestPayload) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<Value>> + Send + 'static,
{
    Arc::new(move |payload| Box::pin(f(payload)) as HostHandlerFuture)
}

/// Host request handlers keyed by request type (e.g. `rlm.run`, `goal.complete`).
#[derive(Clone, Default)]
pub struct HostRequestHandlers {
    handlers: Arc<HashMap<String, HostHandlerFn>>,
}

impl HostRequestHandlers {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, request_type: impl Into<String>, handler: HostHandlerFn) {
        let mut map = Arc::try_unwrap(std::mem::take(&mut self.handlers))
            .unwrap_or_else(|shared| (*shared).clone());
        map.insert(request_type.into(), handler);
        self.handlers = Arc::new(map);
    }

    /// Merge another registry into this one; the other registry's entries
    /// win on key collisions (later registrations override).
    pub fn merge(&mut self, other: Self) {
        let other_map = Arc::try_unwrap(other.handlers).unwrap_or_else(|shared| (*shared).clone());
        let mut map = Arc::try_unwrap(std::mem::take(&mut self.handlers))
            .unwrap_or_else(|shared| (*shared).clone());
        for (key, handler) in other_map {
            map.insert(key, handler);
        }
        self.handlers = Arc::new(map);
    }

    #[must_use]
    pub fn get(&self, request_type: &str) -> Option<&HostHandlerFn> {
        self.handlers.get(request_type)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.handlers.len()
    }
}

/// Where and how to persist the kernel's user namespace so it survives resume.
#[derive(Debug, Clone)]
pub struct KernelSnapshotConfig {
    /// Absolute path for the dill payload.
    pub path: std::path::PathBuf,
    /// Absolute path for the JSON manifest written alongside the payload.
    pub manifest_path: std::path::PathBuf,
    /// Maximum aggregate snapshot size. Default 256 MiB.
    pub max_bytes: Option<u64>,
    /// Maximum serialized size of one variable. Default 16 MiB.
    pub max_variable_bytes: Option<u64>,
    /// Debounce window for the auto-snapshot after a successful execution. Default 1500 ms.
    pub debounce_ms: Option<u64>,
}

/// Options for constructing a [`ReplKernelManager`].
#[derive(Clone, Default)]
pub struct KernelManagerOptions {
    /// Python interpreter with the kernel runtime available. Defaults to the auto-bootstrapped kernel.
    pub python: Option<std::path::PathBuf>,
    pub cwd: Option<std::path::PathBuf>,
    pub env: HashMap<String, String>,
    pub session_id: Option<String>,
    pub host_handlers: HostRequestHandlers,
    pub python_skills: Vec<KernelPythonSkill>,
    /// Fires when the last live background `bash()` handle settles (its
    /// activity track empties or the kernel tears down), so owed
    /// continuations can resume.
    pub on_background_work_settled: Option<BackgroundWorkSettledCallback>,
    /// Persist/revive the user namespace across kernel restarts and session resume.
    pub snapshot: Option<KernelSnapshotConfig>,
    /// Runtime bootstrap re-run on a protocol-repaired kernel so live handles (rlm, bash, skills) exist again.
    pub bootstrap_code: Option<String>,
    /// File receiving the kernel process's stderr, rotated once at each spawn.
    pub stderr_log_path: Option<std::path::PathBuf>,
}

/// Shutdown options: whether to flush a final namespace snapshot and drain
/// in-flight host requests before tearing the kernel down.
#[derive(Debug, Clone, Copy, Default)]
pub struct KernelShutdownOptions {
    pub snapshot: bool,
    pub drain_host_requests: bool,
}

/// Parse a [`DIFF_DISPLAY_MIME`] payload, tolerating malformed input.
#[must_use]
pub fn parse_diff_display(payload: &Value) -> Option<KernelDiffDisplay> {
    let obj = payload.as_object()?;
    let path = obj.get("path")?.as_str()?;
    let old_str = obj.get("old_str")?.as_str()?;
    let new_str = obj.get("new_str")?.as_str()?;
    let start_line = match obj.get("start_line") {
        Some(v) => v.as_u64(),
        None => None,
    };
    Some(KernelDiffDisplay {
        path: path.to_string(),
        old_str: old_str.to_string(),
        new_str: new_str.to_string(),
        start_line,
    })
}

/// Parse an [`ATTACHMENT_DISPLAY_MIME`] payload. Malformed payloads are
/// tolerantly ignored (`None`); a well-formed payload exceeding
/// [`MAX_ATTACHMENT_DATA_CHARS`] is reported as [`AttachmentParse::Oversized`]
/// so the caller can fail the cell loudly rather than silently dropping the image.
pub fn parse_attachment_display(
    payload: &Value,
) -> Option<Result<KernelAttachment, AttachmentOversized>> {
    let obj = payload.as_object()?;
    let mime_type = obj.get("mime_type")?.as_str()?;
    let data = obj.get("data")?.as_str()?;
    if data.len() > MAX_ATTACHMENT_DATA_CHARS {
        return Some(Err(AttachmentOversized));
    }
    Some(Ok(KernelAttachment {
        mime_type: mime_type.to_string(),
        data: data.to_string(),
        path: obj.get("path").and_then(Value::as_str).map(str::to_string),
        duration_ms: obj.get("duration_ms").and_then(Value::as_u64),
    }))
}

/// Marker for an attachment exceeding the size ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentOversized;
