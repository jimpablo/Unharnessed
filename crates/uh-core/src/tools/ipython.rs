//! The `ipython` tool: persistent Python REPL execution through a kernel.
//!
//! Port of the tool side of `packages/coding-agent/src/core/tools/ipython.ts`:
//! the model-facing definition, result text composition, busy-kernel choice,
//! and the rlm bootstrap code. Kernel process management itself lives behind
//! the [`IpythonKernelProvisioner`] trait (TS: `ReplKernelManager`), owned by
//! the kernel manager module.

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::json;

use crate::kernel::shared::{RecordLosses, RetireReason, StreamCut, TextTail};
use crate::tools::busy_wait::SpinAction;
use crate::tools::ipython_view::{compose_parts_kept, OutputPart, MODEL_OUTPUT_BUDGET_CHARS};
use crate::tools::tool_definition::{
    AbortSignal, ExecutionMode, OnUpdate, ToolContentBlock, ToolDefinition, ToolExecutionResult,
    ToolUpdate,
};

/// Mime types the model context accepts as images.
pub const IMAGE_MIME_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];
/// Mime types the model context accepts as recordings (those `attach_audio`
/// emits).
pub const AUDIO_MIME_TYPES: [&str; 4] = ["audio/wav", "audio/mpeg", "audio/mp4", "audio/ogg"];

// ---------------------------------------------------------------------------
// Kernel execution types
// ---------------------------------------------------------------------------

/// Kernel error traceback info.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KernelErrorInfo {
    pub ename: String,
    pub evalue: String,
    pub traceback: Vec<String>,
}

/// A media attachment loaded into context (by the attach-image skill or
/// `attach_audio`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelAttachment {
    pub mime_type: String,
    /// Base64 payload.
    pub data: String,
    /// How long a recording plays; `None` for an image.
    pub duration_ms: Option<u64>,
}

impl KernelAttachment {
    /// Whether the model context takes it as an image.
    #[must_use]
    pub fn is_image(&self) -> bool {
        IMAGE_MIME_TYPES.contains(&self.mime_type.as_str())
    }

    /// How long it plays, when the model context takes it as a recording:
    /// one of unknown length has no place in a request's audio budget.
    #[must_use]
    pub fn audio_duration_ms(&self) -> Option<u64> {
        self.duration_ms
            .filter(|_| AUDIO_MIME_TYPES.contains(&self.mime_type.as_str()))
    }
}

/// Outcome of one kernel cell execution.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ExecuteStatus {
    #[default]
    Ok,
    Error,
    Aborted,
}

/// A cell its call stopped waiting for: it keeps running in the kernel.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BackgroundCell {
    /// The cell's number N (`<cell-N>`, `_out[N]`), when the kernel named it.
    pub cell: Option<u64>,
    /// How long the call waited, in milliseconds.
    pub waited_ms: u64,
    /// The cell had not started yet: another cell's blocking code held the kernel.
    pub waiting: bool,
    /// A message for the running turn ended the wait early.
    pub steered: bool,
    /// Characters of stdout and stderr the call's result already showed.
    pub shown_stdout: usize,
    pub shown_stderr: usize,
}

/// Result of one kernel cell execution (TS: `ExecuteResult`).
#[derive(Debug, Clone, Default)]
pub struct ExecuteResult {
    pub status: ExecuteStatus,
    pub stdout: String,
    pub stderr: String,
    /// Where `stdout`/`stderr`/`result` lost their middle to the kernel's cap.
    pub stdout_cut: Option<StreamCut>,
    pub stderr_cut: Option<StreamCut>,
    pub result_cut: Option<StreamCut>,
    /// The cell's number N: `<cell-N>` in tracebacks, `_out[N]` in the kernel.
    pub cell: Option<u64>,
    /// Set when the call returned while the cell kept running.
    pub background: Option<BackgroundCell>,
    pub result: Option<String>,
    pub duration_ms: Option<u64>,
    /// Output that arrived without this cell's id, shown separately.
    pub background_output: Option<String>,
    /// Where `background_output` lost its middle to its cap.
    pub background_output_cut: Option<StreamCut>,
    pub error: Option<KernelErrorInfo>,
    /// The end of the error's last line when the runtime cut it in transit.
    pub error_tail: Option<TextTail>,
    /// What the kernel's record (`_out[N]`) could not keep, per part.
    pub record_losses: RecordLosses,
    /// A real BashHandle.tail call, not a read of arbitrary data.
    pub handle_tail: bool,
    pub attachments: Vec<KernelAttachment>,
}

/// The kernel is still running a previously interrupted cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelBusyAfterInterruptError {
    pub message: String,
}

impl std::fmt::Display for KernelBusyAfterInterruptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl Default for KernelBusyAfterInterruptError {
    fn default() -> Self {
        Self {
            message: "The Python kernel is still running the previously interrupted cell. Wait and try again, or kill the kernel to start fresh.".to_string(),
        }
    }
}

/// Error surfaced by a kernel execute call.
#[derive(Debug)]
pub enum KernelExecError {
    /// The kernel is busy with a previously interrupted cell.
    BusyAfterInterrupt(KernelBusyAfterInterruptError),
    /// Any other kernel failure.
    Other(anyhow::Error),
}

impl KernelExecError {
    /// True when this error is a busy-after-interrupt error.
    #[must_use]
    pub fn is_busy_after_interrupt(&self) -> bool {
        matches!(self, KernelExecError::BusyAfterInterrupt(_))
    }

    /// The model-facing message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            KernelExecError::BusyAfterInterrupt(err) => err.message.clone(),
            // The full context chain, not just the outermost layer: a bare
            // top-level message hides the actual cause of kernel failures.
            KernelExecError::Other(err) => format!("{err:#}"),
        }
    }
}

/// Options for one kernel execute call.
pub type StreamFn<'a> = Option<&'a (dyn Fn(&str, &'static str) + Send + Sync)>;

/// A live view of a cell's output (`stdout`/`stderr` chunks as they come),
/// owned so the kernel can feed it for as long as the call waits.
pub type LiveOutputFn = Arc<dyn Fn(&str, &'static str) + Send + Sync>;

pub struct KernelExecuteOptions<'a> {
    pub signal: Option<AbortSignal>,
    /// Streams cell output while the cell runs.
    pub on_stream: StreamFn<'a>,
    /// The same chunks for an executor that streams from a task of its own
    /// (the kernel manager); the interface shows them, the model reads the
    /// result.
    pub live_output: Option<LiveOutputFn>,
    /// How long the call waits for the cell before the cell continues in
    /// the background (`None`: until it ends).
    pub wait_ms: Option<u64>,
}

/// The longest live view of a cell's output an update carries: its end.
const LIVE_OUTPUT_CHARS: usize = 30_000;
/// The least time between two live updates; the chunks in between join the
/// next one.
const LIVE_OUTPUT_INTERVAL_MS: u64 = 200;

/// The live view of one call's cell output: what the cell printed so far
/// (its last [`LIVE_OUTPUT_CHARS`] characters, as a terminal shows them),
/// sent as tool updates at most every [`LIVE_OUTPUT_INTERVAL_MS`]: an
/// interface replacing its view with each update shows the whole output so
/// far. Nothing of it reaches the model, which reads the call's result.
struct LiveOutput {
    on_update: OnUpdate,
    state: std::sync::Mutex<LiveOutputState>,
}

#[derive(Default)]
struct LiveOutputState {
    text: String,
    chars: usize,
    last_sent: Option<std::time::Instant>,
    flush_pending: bool,
    /// The call returned: its result is the last word.
    closed: bool,
}

impl LiveOutput {
    fn new(on_update: OnUpdate) -> Arc<Self> {
        Arc::new(Self {
            on_update,
            state: std::sync::Mutex::new(LiveOutputState::default()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LiveOutputState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push(self: &Arc<Self>, chunk: &str) {
        let interval = std::time::Duration::from_millis(LIVE_OUTPUT_INTERVAL_MS);
        let wait = {
            let mut state = self.lock();
            if state.closed {
                return;
            }
            state.text.push_str(chunk);
            state.chars += chunk.chars().count();
            if state.chars > 2 * LIVE_OUTPUT_CHARS {
                let drop = state.chars - LIVE_OUTPUT_CHARS;
                let end = state
                    .text
                    .char_indices()
                    .nth(drop)
                    .map_or(state.text.len(), |(i, _)| i);
                state.text.drain(..end);
                state.chars -= drop;
            }
            let wait = state
                .last_sent
                .and_then(|at| interval.checked_sub(at.elapsed()))
                .filter(|wait| !wait.is_zero());
            if wait.is_some() {
                if state.flush_pending {
                    return;
                }
                state.flush_pending = true;
            }
            wait
        };
        match wait {
            None => self.send(),
            Some(wait) => {
                let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                    self.send();
                    return;
                };
                let live = Arc::clone(self);
                runtime.spawn(async move {
                    tokio::time::sleep(wait).await;
                    live.send();
                });
            }
        }
    }

    fn send(&self) {
        let snapshot = {
            let mut state = self.lock();
            state.flush_pending = false;
            if state.closed {
                return;
            }
            state.last_sent = Some(std::time::Instant::now());
            let skip = state.chars.saturating_sub(LIVE_OUTPUT_CHARS);
            let start = state
                .text
                .char_indices()
                .nth(skip)
                .map_or(state.text.len(), |(i, _)| i);
            crate::tools::ipython_view::render_terminal(&state.text[start..]).into_owned()
        };
        (self.on_update)(ToolUpdate {
            content: vec![ToolContentBlock::text(snapshot)],
            details: Some(json!({ "status": "ok" })),
        });
    }

    fn close(&self) {
        self.lock().closed = true;
    }
}

type ExecuteCellFuture =
    Pin<Box<dyn Future<Output = Result<ExecuteResult, KernelExecError>> + Send>>;

/// A running kernel able to execute code cells.
pub trait KernelExecutor: Send + Sync {
    /// Execute one cell in the persistent kernel.
    fn execute(&self, code: &str, options: KernelExecuteOptions<'_>) -> ExecuteCellFuture;
}

/// Startup progress handler (TS: `KernelBootstrapProgressHandler`).
pub type BootstrapProgressHandler = Arc<dyn Fn(&str) + Send + Sync>;

type EnsureFuture = Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>>;

/// Owns the lazy create+start+bootstrap of one session's Python kernel
/// (TS: `IpythonKernelProvisioner`).
///
/// Implementations memoize one running kernel: concurrent `ensure` calls
/// await the same in-flight startup, a failed startup clears the memo so
/// the next call retries fresh, and `kill` terminates the kernel losing
/// all in-memory state. Object-safe on purpose (`Arc<dyn>` injection
/// without generics, hence `Pin<Box<dyn Future>>` returns instead of
/// RPITIT).
pub trait IpythonKernelProvisioner: Send + Sync {
    /// Start (or reuse) the kernel; resolves once it is ready to execute.
    fn ensure(
        &self,
        on_progress: Option<BootstrapProgressHandler>,
        signal: Option<AbortSignal>,
    ) -> EnsureFuture;

    /// Kill the kernel immediately, losing all in-memory state.
    fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    /// Whether a cell can continue in the background once its call stops
    /// waiting: the tool then offers `timeout` and `stop_cell`.
    fn supports_background_cells(&self) -> bool {
        false
    }

    /// How long a call waits for its cell by default before the cell
    /// continues in the background, in milliseconds.
    fn default_wait_ms(&self) -> u64 {
        DEFAULT_CELL_TIMEOUT_S * 1000
    }

    /// One more cell of the run, after it ran: whether the run only polls
    /// work that runs in the background, and what the call does then.
    fn observe_cell(&self, _code: &str) -> SpinAction {
        SpinAction::None
    }

    /// Stop cell `cell` that runs in the background; resolves once it
    /// settled or its kernel was retired.
    fn stop_cell(&self, _cell: u64) -> Pin<Box<dyn Future<Output = CellStop> + Send>> {
        Box::pin(std::future::ready(CellStop::NotRunning))
    }

    /// The cells that ended in the background since the last take, oldest
    /// first; each is reported once, here or as a message to the session.
    fn take_background_cells<'a>(
        &'a self,
        _signal: Option<&'a AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Vec<ExecuteResult>> + Send + 'a>> {
        Box::pin(std::future::ready(Vec::new()))
    }

    fn reset_polling(&self) {}
}

/// The outcome of a `stop_cell` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellStop {
    /// No cell with that number runs in the background.
    NotRunning,
    /// The cell stopped on its interrupt.
    Stopped,
    /// The cell kept running after its stop, so its kernel was restarted
    /// (`why`; `outlive_s`: how long a cell that took its interrupt may run
    /// on).
    KernelRetired { why: RetireReason, outlive_s: u64 },
    /// Other code holds the kernel's thread (`holder`: that cell's number,
    /// when the kernel knows it), so the cell has not taken its interrupt
    /// yet; it stops once that code lets go.
    Blocked { holder: Option<u64> },
    /// The kernel did not answer (native code holding Python's GIL freezes
    /// it); nothing was restarted. `sent`: the cell's interrupt went out.
    Unresponsive { sent: bool },
}

// ---------------------------------------------------------------------------
// Busy-kernel choice UI
// ---------------------------------------------------------------------------

pub const BUSY_KERNEL_WAIT_CHOICE: &str = "Wait and preserve state";
pub const BUSY_KERNEL_KILL_CHOICE: &str = "Kill kernel and restart";

pub fn busy_kernel_prompt() -> String {
    [
        "Interrupted Python cell is still running",
        "Ctrl+C sent an interrupt, but the previous cell has not stopped yet. A new command cannot start until it finishes.",
        "Waiting preserves the current kernel state. Killing restarts the kernel and loses in-memory variables, imports, and running tasks.",
    ]
    .join("\n")
}

pub fn kernel_restart_notice() -> &'static str {
    "<ipython_kernel_reset>\nThe Python kernel was restarted after a previous interrupted cell kept running. Variables, imports, async tasks, and open resources from before the restart are no longer available; recreate them before using them.\n</ipython_kernel_reset>"
}

/// The UI surface the ipython tool needs from the host session (the TS
/// tool context).
pub trait IpythonToolUi: Send + Sync {
    /// Prompt the user to choose between `choices`.
    fn select(
        &self,
        prompt: &str,
        choices: &[&str],
        signal: Option<&AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send>>;

    /// Show/hide a transient working message.
    fn set_working_message(&self, message: Option<&str>);
}

// ---------------------------------------------------------------------------
// Tool definition
// ---------------------------------------------------------------------------

/// Turn kernel attachments into image and audio blocks; the rest is dropped.
pub fn media_blocks_from_attachments(attachments: &[KernelAttachment]) -> Vec<ToolContentBlock> {
    attachments
        .iter()
        .filter_map(|a| {
            let (data, mime_type) = (a.data.clone(), a.mime_type.clone());
            if a.is_image() {
                return Some(ToolContentBlock::Image { data, mime_type });
            }
            a.audio_duration_ms()
                .map(|duration_ms| ToolContentBlock::Audio {
                    data,
                    mime_type,
                    duration_ms,
                })
        })
        .collect()
}

/// A report's output starts after what its call's result already showed,
/// once that was this long: a short prefix reads better whole.
const SHOWN_PREFIX_SKIP_CHARS: usize = 2_000;

/// One part of a cell's output, owned, before it is fitted to the budget.
struct PartText {
    text: String,
    cut: Option<StreamCut>,
    pointer: Option<String>,
    keep_tail: bool,
    /// Characters the kernel's record behind `pointer` lost.
    unkept: usize,
}

/// A failed cell's failure as text: its traceback, or its error name and
/// value when there is none (a refusal or a host-side stop). An error the
/// runtime cut in transit gets its end back, with the gap as a cut.
fn failure_text(result: &ExecuteResult) -> Option<(String, Option<StreamCut>)> {
    let error = (result.status == ExecuteStatus::Error)
        .then_some(result.error.as_ref())
        .flatten()?;
    let mut text = if error.traceback.is_empty() {
        if error.evalue.is_empty() {
            error.ename.clone()
        } else {
            format!("{}: {}", error.ename, error.evalue)
        }
    } else {
        // Lines that end in their own newline (Python's) are not doubled;
        // bare lines are joined by one.
        let mut text = String::new();
        for (index, line) in error.traceback.iter().enumerate() {
            // A runtime marker was accurate at `done`, not necessarily when
            // this queued report is delivered (eviction or kernel restart).
            if index == 0
                && result.record_losses.evicted
                && line.starts_with("[... traceback truncated:")
            {
                text.push_str("[... traceback truncated; record no longer available ...]\n");
                continue;
            }
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(line);
        }
        text
    };
    let Some(tail) = &result.error_tail else {
        return Some((text, None));
    };
    let head_len = crate::kernel::manager::strip_runtime_cut_marker(&text).len();
    text.truncate(head_len);
    text.push_str(&tail.text);
    Some((
        text,
        Some(StreamCut {
            at: head_len,
            omitted: tail.omitted,
        }),
    ))
}

/// The stream text past its first `shown` chars (what an earlier result
/// already showed): the kernel's gap, if any, stays one cut, now possibly at
/// the start.
fn skip_shown(text: &str, cut: Option<StreamCut>, shown: usize) -> (String, Option<StreamCut>) {
    let (head, omitted, tail) = match cut {
        Some(cut) if cut.at <= text.len() && text.is_char_boundary(cut.at) => {
            (&text[..cut.at], cut.omitted, &text[cut.at..])
        }
        _ => (text, 0, ""),
    };
    let head_chars = head.chars().count();
    let char_at = |text: &str, n: usize| text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
    if shown <= head_chars {
        let head = &head[char_at(head, shown)..];
        let cut = (omitted > 0).then_some(StreamCut {
            at: head.len(),
            omitted,
        });
        return (format!("{head}{tail}"), cut);
    }
    if shown <= head_chars + omitted {
        // Printed after the call returned but dropped by the kernel's cap.
        let missed = head_chars + omitted - shown;
        return (
            tail.to_string(),
            (missed > 0).then_some(StreamCut {
                at: 0,
                omitted: missed,
            }),
        );
    }
    let skip = (shown - head_chars - omitted).min(tail.chars().count());
    (tail[char_at(tail, skip)..].to_string(), None)
}

/// The five parts of one cell's output, in display order: stdout, stderr,
/// the result value, the failure, and the unattributed background output.
/// `shown` skips the stream chars an earlier result already showed.
fn output_parts(
    result: &ExecuteResult,
    background_output: Option<&str>,
    shown: Option<(usize, usize)>,
) -> Vec<PartText> {
    // A cell the kernel's record no longer keeps has nothing to point to.
    let pointer = |field: &str| {
        result
            .cell
            .filter(|_| !result.record_losses.evicted)
            .map(|cell| format!("_out[{cell}].{field}"))
    };
    let stream = |text: &str, cut: Option<StreamCut>, shown: Option<usize>| match shown {
        Some(shown) => skip_shown(text, cut, shown),
        None => (text.to_string(), cut),
    };
    let (stdout, stdout_cut) = stream(&result.stdout, result.stdout_cut, shown.map(|s| s.0));
    let (stderr, stderr_cut) = stream(&result.stderr, result.stderr_cut, shown.map(|s| s.1));
    let (failure, failure_cut) = failure_text(result).unwrap_or_default();
    let losses = result.record_losses;
    vec![
        PartText {
            text: stdout,
            cut: stdout_cut,
            pointer: pointer("stdout"),
            keep_tail: false,
            unkept: losses.stdout,
        },
        PartText {
            text: stderr,
            cut: stderr_cut,
            pointer: pointer("stderr"),
            keep_tail: false,
            unkept: losses.stderr,
        },
        PartText {
            text: result.result.clone().unwrap_or_default(),
            cut: result.result_cut,
            pointer: pointer("result"),
            keep_tail: false,
            unkept: losses.result,
        },
        PartText {
            text: failure,
            cut: failure_cut,
            pointer: pointer("error"),
            keep_tail: true,
            unkept: losses.error,
        },
        PartText {
            text: background_output.unwrap_or_default().to_string(),
            cut: result.background_output_cut,
            // Unattributed output is not in `_out`.
            pointer: None,
            keep_tail: true,
            unkept: 0,
        },
    ]
}

/// One cell's output text from its fitted part views.
fn join_views(
    result: &ExecuteResult,
    parts: &[PartText],
    background_output: Option<&str>,
    views: &[String],
) -> String {
    let view = |i: usize| views.get(i).cloned().unwrap_or_default();
    let mut text = view(0);
    let add = |present: bool, part: &str, text: &mut String| {
        if present {
            text.push_str(if text.is_empty() { "" } else { "\n" });
            text.push_str(part);
        }
    };
    let stderr = parts.get(1);
    add(
        stderr.is_some_and(|part| !part.text.is_empty() || part.cut.is_some()),
        &view(1),
        &mut text,
    );
    add(result.result.is_some(), &view(2), &mut text);
    add(
        result.status == ExecuteStatus::Error && result.error.is_some(),
        &view(3),
        &mut text,
    );
    if background_output.is_some() {
        let separator = if text.is_empty() { "" } else { "\n" };
        let _ = write!(
            text,
            "{separator}[background output (unattributed)]\n{}",
            view(4)
        );
    }
    text
}

/// One cell's output to show, and how: as a plain result, or as the report
/// of a cell that ended in the background (header first, and the output its
/// call's result already showed left out).
#[derive(Clone, Copy)]
pub enum CellView<'a> {
    Result(&'a ExecuteResult),
    Report(&'a ExecuteResult),
}

/// The texts of `cells`, fitted together within [`MODEL_OUTPUT_BUDGET_CHARS`]
/// less `overhead` (text shown around them): one budget for a whole tool
/// result or a whole batch of reports, its markers and headers included.
#[must_use]
pub fn render_cells(cells: &[CellView<'_>], overhead: usize) -> Vec<String> {
    struct Prepared<'a> {
        result: &'a ExecuteResult,
        header: Option<String>,
        parts: Vec<PartText>,
    }
    let prepared: Vec<Prepared<'_>> = cells
        .iter()
        .map(|cell| match *cell {
            CellView::Result(result) => Prepared {
                result,
                header: None,
                parts: output_parts(result, result.background_output.as_deref(), None),
            },
            CellView::Report(result) => {
                let shown = result
                    .background
                    .as_ref()
                    .map(|background| (background.shown_stdout, background.shown_stderr))
                    .filter(|(stdout, stderr)| {
                        *stdout >= SHOWN_PREFIX_SKIP_CHARS || *stderr >= SHOWN_PREFIX_SKIP_CHARS
                    });
                Prepared {
                    result,
                    header: Some(report_header(result, shown.is_some())),
                    parts: output_parts(result, result.background_output.as_deref(), shown),
                }
            }
        })
        .collect();
    let headers: usize = prepared
        .iter()
        .filter_map(|cell| cell.header.as_ref())
        .map(|header| header.chars().count() + 1)
        .sum();
    let parts: Vec<OutputPart<'_>> = prepared
        .iter()
        .flat_map(|cell| cell.parts.iter())
        .map(|part| OutputPart {
            text: &part.text,
            cut: part.cut,
            pointer: part.pointer.clone(),
            keep_tail: part.keep_tail,
        })
        .collect();
    let unkept: Vec<usize> = prepared
        .iter()
        .flat_map(|cell| cell.parts.iter().map(|part| part.unkept))
        .collect();
    let fixed = overhead + headers;
    let mut budget = MODEL_OUTPUT_BUDGET_CHARS.saturating_sub(fixed);
    let mut texts = Vec::new();
    // Markers and separators come on top of the parts: fit again, smaller,
    // until the whole stays within the budget.
    for _ in 0..4 {
        let views = compose_parts_kept(&parts, &unkept, budget);
        texts = prepared
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let body = join_views(
                    cell.result,
                    &cell.parts,
                    cell.result.background_output.as_deref(),
                    &views[i * 5..i * 5 + 5],
                );
                match &cell.header {
                    Some(header) if body.is_empty() => header.clone(),
                    Some(header) => format!("{header}\n{body}"),
                    None => body,
                }
            })
            .collect();
        let total = overhead + texts.iter().map(|text| text.chars().count()).sum::<usize>();
        if total <= MODEL_OUTPUT_BUDGET_CHARS || budget == 0 {
            break;
        }
        budget = budget.saturating_sub(total - MODEL_OUTPUT_BUDGET_CHARS);
    }
    texts
}

/// The model-facing text of one cell's output: stdout, stderr, the result
/// value, a failed cell's failure, and the unattributed background output,
/// within one budget for them all (see `ipython_view`). A failure renders its
/// traceback, or its error name and value when there is none (a refusal or a
/// host-side stop).
#[cfg(test)]
#[must_use]
pub fn format_execute_text(result: &ExecuteResult, background_output: Option<&str>) -> String {
    if background_output == result.background_output.as_deref() {
        return render_cells(&[CellView::Result(result)], 0)
            .pop()
            .unwrap_or_default();
    }
    let with_background = ExecuteResult {
        background_output: background_output.map(str::to_string),
        ..result.clone()
    };
    render_cells(&[CellView::Result(&with_background)], 0)
        .pop()
        .unwrap_or_default()
}

/// Seconds as one short reading: tenths under ten seconds, whole above.
fn seconds(ms: u64) -> String {
    if ms < 10_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        format!("{} s", (ms + 500) / 1000)
    }
}

fn cell_name(cell: Option<u64>) -> String {
    cell.map_or_else(|| "The cell".to_string(), |cell| format!("Cell {cell}"))
}

/// The note on a result whose cell continues in the background; `printed`
/// tells whether the result shows output of it so far.
#[must_use]
pub fn background_cell_note(background: &BackgroundCell, printed: bool, recorded: bool) -> String {
    let output = match (printed, background.cell.filter(|_| recorded)) {
        (true, Some(cell)) => {
            format!(" (its output so far is above; _out[{cell}] records it as it runs)")
        }
        (true, None) => " (its output so far is above)".to_string(),
        (false, Some(cell)) => format!(" (no output yet; _out[{cell}] will record it)"),
        (false, None) => String::new(),
    };
    let later = "Its result comes with a later ipython result, or as a new message once your turn has ended.";
    if background.waiting {
        let stop = background
            .cell
            .map(|cell| format!(" stop_cell={cell} cancels it."))
            .unwrap_or_default();
        return format!(
            "[{} has not started after {}: blocking code in another cell holds the kernel. \
It starts once that code lets go, unless the kernel refuses it first. {later}{stop}]",
            cell_name(background.cell),
            seconds(background.waited_ms),
        );
    }
    let stop = background
        .cell
        .map(|cell| format!(" stop_cell={cell} stops it."))
        .unwrap_or_default();
    let why = if background.steered {
        "; a new message came, so the call stopped waiting, and it continues in the background"
    } else {
        "; it continues in the background"
    };
    format!(
        "[{} is still running after {}{why}{output}. {later}{stop}]",
        cell_name(background.cell),
        seconds(background.waited_ms),
    )
}

/// The header of a report: which cell ended in the background, and how.
fn report_header(result: &ExecuteResult, skipped: bool) -> String {
    let cell = result.cell.or_else(|| {
        result
            .background
            .as_ref()
            .and_then(|background| background.cell)
    });
    let ending = match result.status {
        ExecuteStatus::Ok => "ended".to_string(),
        ExecuteStatus::Error => "ended with an error".to_string(),
        ExecuteStatus::Aborted => "was stopped".to_string(),
    };
    let duration = result
        .duration_ms
        .map(|ms| format!(" after {}", seconds(ms)))
        .unwrap_or_default();
    let mut header = format!("[{} {ending} in the background{duration}", cell_name(cell));
    if skipped {
        header.push_str("; what its call's result showed is not repeated");
    }
    let attached = &result.attachments;
    let images = attached.iter().filter(|a| a.is_image()).count();
    let recordings = attached
        .iter()
        .filter(|a| a.audio_duration_ms().is_some())
        .count();
    for (count, noun) in [(images, "image"), (recordings, "recording")] {
        match count {
            0 => {}
            1 => {
                let _ = write!(header, "; its {noun} follows");
            }
            n => {
                let _ = write!(header, "; its {n} {noun}s follow");
            }
        }
    }
    header.push(']');
    header
}

/// The reports of cells that ended in the background: each a header naming
/// the cell and how it ended, then its output as a tool result would show
/// it, all fitted together in one budget (a wake may carry several), less
/// `overhead`: the text the caller puts around them.
#[must_use]
pub fn background_cell_reports(results: &[ExecuteResult], overhead: usize) -> Vec<String> {
    let cells: Vec<CellView<'_>> = results.iter().map(CellView::Report).collect();
    render_cells(&cells, overhead)
}

#[allow(clippy::too_many_arguments)]
async fn execute_with_busy_kernel_choice(
    provisioner: &dyn IpythonKernelProvisioner,
    report_startup_progress: &BootstrapProgressHandler,
    code: &str,
    wait_ms: Option<u64>,
    signal: Option<AbortSignal>,
    on_stream: StreamFn<'_>,
    live_output: Option<LiveOutputFn>,
    on_working_message: &(dyn Fn(Option<&str>) + Send + Sync),
    ui: Option<&Arc<dyn IpythonToolUi>>,
) -> Result<(ExecuteResult, bool), KernelExecError> {
    let mut kernel_restarted = false;
    loop {
        let manager = provisioner
            .ensure(Some(report_startup_progress.clone()), signal.clone())
            .await
            .map_err(KernelExecError::Other)?;
        let result = manager
            .execute(
                code,
                KernelExecuteOptions {
                    signal: signal.clone(),
                    on_stream,
                    live_output: live_output.clone(),
                    wait_ms,
                },
            )
            .await;
        match result {
            Ok(result) => return Ok((result, kernel_restarted)),
            Err(err) => {
                let aborted = signal
                    .as_ref()
                    .is_some_and(tokio_util::sync::CancellationToken::is_cancelled);
                if !err.is_busy_after_interrupt() || aborted {
                    return Err(err);
                }
                // No UI (headless): cancel immediately.
                let Some(ui) = ui else {
                    return Err(err);
                };
                let choice = ui
                    .select(
                        &busy_kernel_prompt(),
                        &[BUSY_KERNEL_WAIT_CHOICE, BUSY_KERNEL_KILL_CHOICE],
                        signal.as_ref(),
                    )
                    .await;
                match choice.as_deref() {
                    Some(BUSY_KERNEL_WAIT_CHOICE) => {
                        on_working_message(Some("Waiting for Python kernel..."));
                    }
                    Some(BUSY_KERNEL_KILL_CHOICE) => {
                        on_working_message(Some("Restarting Python kernel..."));
                        provisioner.kill().await;
                        kernel_restarted = true;
                    }
                    _ => return Err(err),
                }
            }
        }
    }
}

/// Options for the ipython tool.
pub struct IpythonToolOptions {
    /// Shared provisioner owning the kernel lifecycle.
    pub provisioner: Arc<dyn IpythonKernelProvisioner>,
    /// UI surface; `None` in headless sessions.
    pub ui: Option<Arc<dyn IpythonToolUi>>,
}

pub fn ipython_tool_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "required": ["code"],
        "properties": {
            "code": {
                "type": "string",
                "description": "Python code to run."
            }
        }
    })
}

/// How long a call waits for its cell by default before the cell continues
/// in the background, in seconds.
pub const DEFAULT_CELL_TIMEOUT_S: u64 = 60;
/// The longest wait a call may ask for, in seconds.
pub const MAX_CELL_TIMEOUT_S: u64 = 180;

/// The schema with the background-cell parameters, for a kernel whose cells
/// can continue in the background once a call waited `default_wait_ms`.
#[must_use]
pub fn ipython_tool_schema_waiting(default_wait_ms: u64) -> serde_json::Value {
    let mut schema = ipython_tool_schema();
    let default = seconds(default_wait_ms);
    let default = default.strip_suffix(" s").unwrap_or(&default);
    schema["properties"]["timeout"] = json!({
        "type": "integer",
        "description": format!(
            "Seconds to wait for the cell before it continues in the background (default {default}, 1 to {MAX_CELL_TIMEOUT_S})."
        )
    });
    schema["properties"]["stop_cell"] = json!({
        "type": "integer",
        "description": "Number of a cell running in the background to stop before this code runs. A cell that ignores the stop restarts the kernel, losing variables not saved in its last snapshot."
    });
    schema
}

/// The call's `timeout` in milliseconds, clamped to 1..=[`MAX_CELL_TIMEOUT_S`] seconds.
fn timeout_arg_ms(params: &serde_json::Value) -> Option<u64> {
    let value = params.get("timeout")?;
    let seconds = value.as_f64().or_else(|| {
        value
            .as_str()
            .and_then(|text| text.trim().parse::<f64>().ok())
    })?;
    if !seconds.is_finite() {
        return None;
    }
    Some((seconds.max(1.0) as u64).clamp(1, MAX_CELL_TIMEOUT_S) * 1000)
}

/// The call's `stop_cell`: a cell number, as an integer or a numeric string
/// (`"7"`, `"cell-7"`); absent, null or blank means none.
fn stop_cell_arg(params: &serde_json::Value) -> anyhow::Result<Option<u64>> {
    match params.get("stop_cell") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("ipython stop_cell must be a cell number")),
        Some(serde_json::Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(None);
            }
            let digits = text
                .trim_start_matches("<cell-")
                .trim_start_matches("cell-")
                .trim_start_matches("cell ")
                .trim_end_matches('>');
            digits
                .parse::<u64>()
                .map(Some)
                .map_err(|_| anyhow::anyhow!("ipython stop_cell must be a cell number"))
        }
        Some(_) => anyhow::bail!("ipython stop_cell must be a cell number"),
    }
}

pub fn ipython_tool_description() -> &'static str {
    "Run Python code in the persistent REPL."
}

/// Execute one ipython tool call against a provisioner.
#[tracing::instrument(
    level = "debug",
    name = "tool_ipython_execute",
    skip(options, on_update)
    fields(code),
)]
pub async fn execute_ipython(
    options: &IpythonToolOptions,
    code: &str,
    signal: Option<AbortSignal>,
    on_update: Option<OnUpdate>,
) -> anyhow::Result<ToolExecutionResult> {
    execute_ipython_call(options, code, None, signal, on_update).await
}

/// Execute one ipython tool call; `wait_ms` bounds how long it waits for a
/// cell that can continue in the background.
pub async fn execute_ipython_call(
    options: &IpythonToolOptions,
    code: &str,
    wait_ms: Option<u64>,
    signal: Option<AbortSignal>,
    on_update: Option<OnUpdate>,
) -> anyhow::Result<ToolExecutionResult> {
    run_ipython_call(options, code, wait_ms, signal, on_update, None).await
}

/// One ipython tool call. `stop_note` (what a `stop_cell` did first) leads
/// the result's text, inside its budget.
#[allow(clippy::too_many_lines)]
async fn run_ipython_call(
    options: &IpythonToolOptions,
    code: &str,
    wait_ms: Option<u64>,
    signal: Option<AbortSignal>,
    on_update: Option<OnUpdate>,
    stop_note: Option<&str>,
) -> anyhow::Result<ToolExecutionResult> {
    let set_tool_working_message = |message: Option<&str>| {
        if let Some(ui) = &options.ui {
            ui.set_working_message(message);
        }
    };

    let ui = options.ui.clone();
    let report_startup_progress: BootstrapProgressHandler = {
        let on_update = on_update.clone();
        let ui = ui.clone();
        Arc::new(move |message: &str| {
            if let Some(ui) = &ui {
                ui.set_working_message(Some(message));
            }
            if let Some(on_update) = &on_update {
                on_update(ToolUpdate {
                    content: vec![ToolContentBlock::text(message.to_string())],
                    details: Some(json!({ "status": "starting" })),
                });
            }
        })
    };

    // The cell's output so far, as in-flight updates for the interface.
    let live = on_update.clone().map(LiveOutput::new);
    let live_output: Option<LiveOutputFn> = live.clone().map(|live| {
        Arc::new(move |chunk: &str, _stream: &'static str| live.push(chunk)) as LiveOutputFn
    });

    let result = execute_with_busy_kernel_choice(
        options.provisioner.as_ref(),
        &report_startup_progress,
        code,
        wait_ms,
        signal.clone(),
        live_output.as_deref(),
        live_output.clone(),
        &|message| {
            set_tool_working_message(message);
        },
        options.ui.as_ref(),
    )
    .await;
    if let Some(live) = &live {
        live.close();
    }

    set_tool_working_message(None);

    let (r, kernel_restarted) = result.map_err(|err| anyhow::anyhow!("{}", err.message()))?;

    // A run that only polls the work in the background is told to stop,
    // then its turn ends: that work goes on, and its end wakes the session.
    // Never end a turn on the only copy of a completion. Nor should a
    // cancelled call steal reports being saved for the next explicit call.
    let ended = if r.status == ExecuteStatus::Aborted {
        Vec::new()
    } else {
        options
            .provisioner
            .take_background_cells(signal.as_ref())
            .await
    };
    // Method spelling alone cannot distinguish DataFrame.tail from a
    // BashHandle probe. The runtime observed the actual receiver.
    let data_read = code.contains(".tail(") && !r.handle_tail;
    let polling = if ended.is_empty() && !data_read && r.status == ExecuteStatus::Ok {
        options.provisioner.observe_cell(code)
    } else {
        options.provisioner.reset_polling();
        SpinAction::None
    };
    let polling_note = match polling {
        SpinAction::None => None,
        SpinAction::Warn => Some(crate::tools::busy_wait::SPIN_WARNING_MESSAGE),
        SpinAction::EndTurn => Some(crate::tools::busy_wait::SPIN_END_TURN_MESSAGE),
    };

    // Cells that ended in the background meanwhile: their results ride
    // this result instead of waking the session later, one blank line
    // apart, and share its budget.
    let note = r.background.as_ref().map(|background| {
        // Whether the result shows output of the cell so far.
        let printed = !r.stdout.is_empty()
            || !r.stderr.is_empty()
            || r.result.is_some()
            || r.background_output.is_some();
        background_cell_note(background, printed, !r.record_losses.evicted)
    });
    // Text around the cells shares their budget: the notes, the blank lines
    // between reports, the restart notice and the stop note.
    let overhead = note.as_ref().map_or(0, |note| note.chars().count() + 1)
        + 2 * ended.len()
        + if kernel_restarted {
            kernel_restart_notice().chars().count() + 2
        } else {
            0
        }
        + stop_note.map_or(0, |note| note.chars().count() + 1)
        + polling_note.map_or(0, |note| note.chars().count() + 2);
    let mut cells = vec![CellView::Result(&r)];
    cells.extend(ended.iter().map(CellView::Report));
    let mut texts = render_cells(&cells, overhead).into_iter();
    let mut text = texts.next().unwrap_or_default();
    if let Some(note) = note {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&note);
    }
    for report in texts {
        if !text.is_empty() {
            text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
        }
        text.push_str(&report);
    }
    if kernel_restarted {
        text = if text.is_empty() {
            kernel_restart_notice().to_string()
        } else {
            format!("{}\n\n{}", kernel_restart_notice(), text)
        };
    }
    if let Some(note) = stop_note {
        text = if text.is_empty() {
            note.to_string()
        } else {
            format!("{note}\n{text}")
        };
    }
    if let Some(note) = polling_note {
        if !text.is_empty() {
            text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
        }
        text.push_str(note);
    }

    // Media in the order of the text: this cell's, then each report's
    // (whose header says they follow).
    let mut content = vec![ToolContentBlock::text(text)];
    content.extend(media_blocks_from_attachments(&r.attachments));
    for report in &ended {
        content.extend(media_blocks_from_attachments(&report.attachments));
    }

    let mut details = json!({
        "status": match r.status {
            ExecuteStatus::Ok => "ok",
            ExecuteStatus::Error => "error",
            ExecuteStatus::Aborted => "aborted",
        },
        "kernelRestarted": kernel_restarted,
    });
    if let Some(duration) = r.duration_ms {
        details["durationMs"] = json!(duration);
    }
    if !r.stdout.is_empty() {
        details["stdout"] = json!(with_cut_marker(&r.stdout, r.stdout_cut));
    }
    if !r.stderr.is_empty() {
        details["stderr"] = json!(with_cut_marker(&r.stderr, r.stderr_cut));
    }
    if let Some(result_text) = &r.result {
        details["result"] = json!(with_cut_marker(result_text, r.result_cut));
    }
    if let Some(cell) = r.cell {
        details["cell"] = json!(cell);
    }
    if let Some(background) = &r.background {
        details["background"] = json!({
            "cell": background.cell,
            "waitedMs": background.waited_ms,
            "waiting": background.waiting,
            "reason": if background.steered { "message" } else { "timeout" },
        });
    }
    if let Some(background) = &r.background_output {
        details["backgroundOutput"] = json!(background);
    }
    if let Some(error) = &r.error {
        details["error"] = json!({
            "ename": error.ename,
            "evalue": error.evalue,
            "traceback": error.traceback,
        });
        details["errorEname"] = json!(error.ename);
    }

    Ok(ToolExecutionResult {
        content,
        details: Some(details),
        is_error: r.status == ExecuteStatus::Error || r.status == ExecuteStatus::Aborted,
        terminate: polling == SpinAction::EndTurn,
    })
}

/// The kept text with a marker where the kernel's cap dropped its middle.
fn with_cut_marker(text: &str, cut: Option<StreamCut>) -> String {
    match cut {
        Some(cut) if cut.at <= text.len() && text.is_char_boundary(cut.at) => format!(
            "{}{}{}",
            &text[..cut.at],
            crate::tools::ipython_view::omission_marker(cut.omitted, None),
            &text[cut.at..]
        ),
        _ => text.to_string(),
    }
}

/// The note a `stop_cell` request leaves on the call's result, and whether
/// the stop restarted the kernel.
async fn stop_cell_before_run(
    provisioner: &dyn IpythonKernelProvisioner,
    cell: u64,
) -> anyhow::Result<(String, bool)> {
    match provisioner.stop_cell(cell).await {
        CellStop::NotRunning => anyhow::bail!(
            "Cell {cell} is not running in the background, so this code did not run."
        ),
        CellStop::Stopped => Ok((format!("Stopped cell {cell}."), false)),
        CellStop::KernelRetired {
            why: RetireReason::Ignored,
            ..
        } => Ok((
            format!(
                "Cell {cell} ignored its interrupt, so the kernel was restarted: variables not saved in its last snapshot are lost."
            ),
            true,
        )),
        CellStop::KernelRetired {
            why: RetireReason::Unreachable,
            ..
        } => Ok((
            format!(
                "Cell {cell} kept the kernel blocked in a call its interrupt cannot break (native code, or a blocking call on Windows), so the kernel was restarted: variables not saved in its last snapshot are lost."
            ),
            true,
        )),
        CellStop::KernelRetired {
            why: RetireReason::Outlived,
            outlive_s,
        } => Ok((
            format!(
                "Cell {cell} took its interrupt but was still running {outlive_s} s later (a long cleanup, or code that swallows the cancel), so the kernel was restarted: variables not saved in its last snapshot are lost."
            ),
            true,
        )),
        CellStop::Blocked { holder: Some(holder) } => anyhow::bail!(
            "Cell {cell} has not stopped yet: cell {holder} is running blocking code and holds the kernel, \
so cell {cell} takes its interrupt once cell {holder} lets go. This code did not run. \
Pass stop_cell={holder} to stop cell {holder} as well, or wait for it."
        ),
        CellStop::Blocked { holder: None } => anyhow::bail!(
            "Cell {cell} has not stopped yet: other code holds the kernel (a task an earlier cell started, \
or code the kernel could not name), so cell {cell} takes its interrupt once that code lets go. \
This code did not run; call again once it has."
        ),
        CellStop::Unresponsive { sent: true } => anyhow::bail!(
            "Cell {cell} has not stopped yet: the kernel does not answer, most likely because native code holds \
Python's GIL. Its interrupt is sent and lands once that code returns; nothing was restarted. This code did not run."
        ),
        CellStop::Unresponsive { sent: false } => anyhow::bail!(
            "The kernel does not answer, most likely because native code holds Python's GIL, so cell {cell} \
could not be found or stopped; nothing was restarted. This code did not run; call again once it answers."
        ),
    }
}

/// The `ipython` tool definition: exact name, schema, and description.
#[must_use]
pub fn create_ipython_tool_definition(_cwd: &str, options: IpythonToolOptions) -> ToolDefinition {
    let background_cells = options.provisioner.supports_background_cells();
    let default_wait_ms = options.provisioner.default_wait_ms();
    let options = Arc::new(options);
    let execute: crate::tools::tool_definition::ExecuteFn = {
        let options = options;
        Arc::new(move |_tool_call_id, params, signal, on_update| {
            let options = options.clone();
            Box::pin(async move {
                let code = params
                    .get("code")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("ipython tool requires a code string"))?
                    .to_string();
                if !background_cells {
                    return execute_ipython(&options, &code, signal, on_update).await;
                }
                let wait_ms = timeout_arg_ms(&params).or(Some(default_wait_ms));
                let stop = match stop_cell_arg(&params)? {
                    Some(cell) => Some((
                        cell,
                        stop_cell_before_run(options.provisioner.as_ref(), cell).await?,
                    )),
                    None => None,
                };
                let note = stop.as_ref().map(|(_, (note, _))| note.as_str());
                let result =
                    run_ipython_call(&options, &code, wait_ms, signal, on_update, note).await;
                let Some((cell, (note, restarted))) = stop else {
                    return result;
                };
                let mut result = result.map_err(|err| anyhow::anyhow!("{note}\n{err:#}"))?;
                if restarted {
                    // The text says the kernel restarted; so do the details.
                    if let Some(details) = result.details.as_mut() {
                        details["kernelRestarted"] = json!(true);
                        details["kernelRestart"] = json!({ "reason": "stop_cell", "cell": cell });
                    }
                }
                Ok(result)
            })
        })
    };
    ToolDefinition {
        name: "ipython".to_string(),
        label: "ipython".to_string(),
        description: ipython_tool_description().to_string(),
        prompt_snippet:
            "ipython - persistent Python REPL for code, state, and bash() orchestration".to_string(),
        // One call at a time: a cell that runs on in the background frees
        // the next call, which then runs beside it in the same kernel.
        execution_mode: Some(ExecutionMode::Sequential),
        parameters: if background_cells {
            ipython_tool_schema_waiting(default_wait_ms)
        } else {
            ipython_tool_schema()
        },
        prepare_arguments: None,
        execute,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_and_stop_cell_arguments_parse_and_clamp() {
        assert_eq!(timeout_arg_ms(&json!({ "code": "" })), None);
        assert_eq!(timeout_arg_ms(&json!({ "timeout": 5 })), Some(5_000));
        assert_eq!(timeout_arg_ms(&json!({ "timeout": 0 })), Some(1_000));
        assert_eq!(timeout_arg_ms(&json!({ "timeout": -3 })), Some(1_000));
        assert_eq!(timeout_arg_ms(&json!({ "timeout": 2.9 })), Some(2_000));
        assert_eq!(timeout_arg_ms(&json!({ "timeout": "30" })), Some(30_000));
        assert_eq!(
            timeout_arg_ms(&json!({ "timeout": 3600 })),
            Some(MAX_CELL_TIMEOUT_S * 1000)
        );
        assert_eq!(timeout_arg_ms(&json!({ "timeout": "soon" })), None);

        assert_eq!(stop_cell_arg(&json!({})).unwrap(), None);
        assert_eq!(stop_cell_arg(&json!({ "stop_cell": null })).unwrap(), None);
        assert_eq!(stop_cell_arg(&json!({ "stop_cell": " " })).unwrap(), None);
        assert_eq!(stop_cell_arg(&json!({ "stop_cell": 7 })).unwrap(), Some(7));
        assert_eq!(
            stop_cell_arg(&json!({ "stop_cell": "7" })).unwrap(),
            Some(7)
        );
        assert_eq!(
            stop_cell_arg(&json!({ "stop_cell": "cell-12" })).unwrap(),
            Some(12)
        );
        assert_eq!(
            stop_cell_arg(&json!({ "stop_cell": "<cell-3>" })).unwrap(),
            Some(3)
        );
        assert!(stop_cell_arg(&json!({ "stop_cell": -1 })).is_err());
        assert!(stop_cell_arg(&json!({ "stop_cell": "seven" })).is_err());
        assert!(stop_cell_arg(&json!({ "stop_cell": [7] })).is_err());
    }

    #[test]
    fn a_failure_without_traceback_names_its_error() {
        let result = ExecuteResult {
            status: ExecuteStatus::Error,
            error: Some(KernelErrorInfo {
                ename: "KernelBusy".to_string(),
                evalue: "cell 3 is running blocking code".to_string(),
                traceback: Vec::new(),
            }),
            ..ExecuteResult::default()
        };
        assert_eq!(
            format_execute_text(&result, None),
            "KernelBusy: cell 3 is running blocking code"
        );
    }
}
