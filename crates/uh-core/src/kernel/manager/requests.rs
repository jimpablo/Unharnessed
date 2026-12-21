//! Request plumbing: enqueue/execute state machine, signal enum, and failure
//! description helpers.

use std::sync::atomic::Ordering;

use super::{
    anyhow, json, lock, merge_signals, oneshot, AbortSignal, ActiveExecution, Admission, Arc,
    AsyncWriteExt, AtomicBool, DetachReason, DetachedCell, Duration, ExecBuffers, ExecuteOptions,
    ExecuteResult, ExecuteStatus, Instant, InternalExecuteResult, KernelError, KernelStartOptions,
    KernelState, Mutex, ReplKernelManager, Request, StreamCut, DEFAULT_MAX_OUTPUT_CHARS,
    KERNEL_ABORT_GRACE_MS, KERNEL_BUSY_BACKGROUND_CELL_MESSAGE,
};

// ---------------------------------------------------------------------------
// Request plumbing
// ---------------------------------------------------------------------------

pub(crate) use crate::platform::process::Signal;

/// Append stream text up to `max_chars` Unicode scalars, keeping the buffered count in sync.
pub(crate) fn append_truncated(
    buffer: &mut String,
    truncated: &mut bool,
    chars: &mut usize,
    text: &str,
    max_chars: usize,
) {
    if *chars >= max_chars {
        if !text.is_empty() {
            // The buffer filled exactly on an earlier frame; the dropped
            // remainder still counts as truncation.
            *truncated = true;
        }
        return;
    }
    let remaining = max_chars - *chars;
    let text_chars = text.chars().count();
    if text_chars <= remaining {
        buffer.push_str(text);
        *chars += text_chars;
    } else {
        let end = text
            .char_indices()
            .nth(remaining)
            .map_or(text.len(), |(i, _)| i);
        buffer.push_str(&text[..end]);
        *chars = max_chars;
        *truncated = true;
    }
}

/// A bounded cell-stream buffer that keeps the head AND the tail of its text.
/// Python prints its verdicts last — tracebacks, summaries, exit status — so a
/// failing run loses exactly its outcome to a head-only cap.
///
/// The first three quarters of the stream's cap fill the head; later text
/// rolls through a tail window of the last quarter, and the dropped middle is
/// counted. Every cut goes through `char_indices`/char counts, so both cut
/// points sit on char boundaries by construction.
#[derive(Default)]
pub(crate) struct HeadTailBuffer {
    head: String,
    head_chars: usize,
    tail: String,
    tail_chars: usize,
    /// Chars dropped from the middle.
    omitted: usize,
    /// A gap was recorded (`skip`): later text never joins the head, so the
    /// gap stays the one cut.
    head_closed: bool,
}

impl HeadTailBuffer {
    /// The stream's head and tail budgets within `max_chars`: the tail gets a
    /// quarter, the head the rest. The one owner of the split.
    fn split_cap(max_chars: usize) -> (usize, usize) {
        let tail_cap = max_chars / 4;
        (max_chars - tail_cap, tail_cap)
    }

    /// Whether any text was kept.
    pub(crate) fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty()
    }

    /// Every char pushed so far, kept or dropped.
    pub(crate) fn total_chars(&self) -> usize {
        self.head_chars + self.omitted + self.tail_chars
    }

    /// Count `chars` dropped at the current end (text the sender cut before
    /// it arrived): what the tail window holds joins them, and later text
    /// rolls into the tail only.
    pub(crate) fn skip(&mut self, chars: usize) {
        self.head_closed = true;
        self.omitted += self.tail_chars + chars;
        self.tail.clear();
        self.tail_chars = 0;
    }

    /// Buffer stream text within `max_chars`: fill the head, then roll the
    /// tail window at its cap, counting the chars that fall out of it.
    pub(crate) fn push(&mut self, text: &str, max_chars: usize) {
        let (head_cap, tail_cap) = Self::split_cap(max_chars);
        if self.head_chars < head_cap && !self.head_closed {
            let remaining = head_cap - self.head_chars;
            let text_chars = text.chars().count();
            if text_chars <= remaining {
                self.head.push_str(text);
                self.head_chars += text_chars;
                return;
            }
            let end = text
                .char_indices()
                .nth(remaining)
                .map_or(text.len(), |(i, _)| i);
            self.head.push_str(&text[..end]);
            self.head_chars = head_cap;
            self.push_tail(&text[end..], tail_cap);
        } else {
            self.push_tail(text, tail_cap);
        }
    }

    /// Roll text into the tail window. A frame at or over the window's size
    /// displaces the old tail in place — buffering such a frame whole (then
    /// draining it) would keep its allocation resident until settle. Smaller
    /// frames accumulate, compacting the front once the window grows past
    /// twice its cap (amortized linear, bounded memory).
    fn push_tail(&mut self, text: &str, tail_cap: usize) {
        let text_chars = text.chars().count();
        if text_chars == 0 {
            return;
        }
        if text_chars >= tail_cap {
            self.omitted += self.tail_chars + text_chars - tail_cap;
            // Keep the window's worth of the frame's END. The None case is
            // tail_cap == 0: keep nothing.
            let keep_from = text
                .char_indices()
                .nth(text_chars - tail_cap)
                .map_or(text.len(), |(i, _)| i);
            self.tail.clear();
            self.tail.push_str(&text[keep_from..]);
            self.tail_chars = tail_cap;
            return;
        }
        self.tail.push_str(text);
        self.tail_chars += text_chars;
        if self.tail_chars > 2 * tail_cap {
            self.drop_tail_front(self.tail_chars - tail_cap);
        }
    }

    /// Drop the first `chars` chars off the tail, counting them omitted.
    fn drop_tail_front(&mut self, chars: usize) {
        let end = self
            .tail
            .char_indices()
            .nth(chars)
            .map_or(self.tail.len(), |(i, _)| i);
        self.tail.drain(..end);
        self.tail_chars -= chars;
        self.omitted += chars;
    }

    /// The kept text (head then tail) and where its middle was dropped,
    /// leaving the buffer untouched: the detach path reads the partial
    /// output while the cell keeps writing.
    pub(crate) fn snapshot(&self, max_chars: usize) -> (String, Option<StreamCut>) {
        let (_, tail_cap) = Self::split_cap(max_chars);
        let mut omitted = self.omitted;
        let tail = if self.tail_chars > tail_cap {
            let drop = self.tail_chars - tail_cap;
            omitted += drop;
            let end = self
                .tail
                .char_indices()
                .nth(drop)
                .map_or(self.tail.len(), |(i, _)| i);
            &self.tail[end..]
        } else {
            self.tail.as_str()
        };
        let mut text = String::with_capacity(self.head.len() + tail.len());
        text.push_str(&self.head);
        text.push_str(tail);
        let cut = (omitted > 0).then_some(StreamCut {
            at: self.head.len(),
            omitted,
        });
        (text, cut)
    }

    /// Append text the runtime did not stream (a host-side note) after what
    /// was kept.
    pub(crate) fn push_note(&mut self, note: &str, max_chars: usize) {
        if !self.is_empty() {
            self.push("\n", max_chars);
        }
        self.push(note, max_chars);
    }
}

/// Cut a complete text to `max_chars`, keeping its first three quarters and
/// its last quarter.
pub(crate) fn cut_text(text: &str, max_chars: usize) -> (String, Option<StreamCut>) {
    let mut buffer = HeadTailBuffer::default();
    buffer.push(text, max_chars);
    buffer.snapshot(max_chars)
}

/// The suffix the runtime puts on a text it cut in transit, keeping its head
/// (`_RESULT_TRUNCATION_MARKER` in repl.py).
const RUNTIME_CUT_MARKER_PREFIX: &str = "\n[... result truncated at ";
const RUNTIME_CUT_MARKER_SUFFIX: &str = " characters ...]";

/// `text` without the runtime's transit-cut suffix, when it ends in one.
pub(crate) fn strip_runtime_cut_marker(text: &str) -> &str {
    let Some(start) = text.rfind(RUNTIME_CUT_MARKER_PREFIX) else {
        return text;
    };
    let rest = &text[start + RUNTIME_CUT_MARKER_PREFIX.len()..];
    match rest.strip_suffix(RUNTIME_CUT_MARKER_SUFFIX) {
        Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            &text[..start]
        }
        _ => text,
    }
}

/// A text the runtime cut in transit, made whole again as far as it went:
/// the head the frame kept (its marker dropped), the chars it left out, and
/// the end the done event carried, cut to `max_chars` with one gap.
pub(crate) fn join_runtime_cut(
    head: &str,
    omitted: usize,
    tail: &str,
    max_chars: usize,
) -> (String, Option<StreamCut>) {
    let mut buffer = HeadTailBuffer::default();
    buffer.push(strip_runtime_cut_marker(head), max_chars);
    buffer.skip(omitted);
    buffer.push(tail, max_chars);
    buffer.snapshot(max_chars)
}

/// Unattributed stream text (raw fd writes, user threads): the first three
/// quarters of [`MAX_BACKGROUND_OUTPUT_CHARS`] as a head, the last quarter
/// as a rolling tail, and the chars dropped between them.
#[derive(Default)]
pub(crate) struct BackgroundTail {
    text: String,
    chars: usize,
    pub(crate) omitted: usize,
}

impl BackgroundTail {
    fn push(&mut self, text: &str, cap: usize) {
        let text_chars = text.chars().count();
        if text_chars == 0 {
            return;
        }
        if text_chars >= cap {
            self.omitted += self.chars + text_chars - cap;
            let keep_from = text
                .char_indices()
                .nth(text_chars - cap)
                .map_or(text.len(), |(i, _)| i);
            self.text = text[keep_from..].to_string();
            self.chars = cap;
            return;
        }
        self.text.push_str(text);
        self.chars += text_chars;
        if self.chars > 2 * cap {
            let drop = self.chars - cap;
            let end = self
                .text
                .char_indices()
                .nth(drop)
                .map_or(self.text.len(), |(i, _)| i);
            self.text.drain(..end);
            self.chars -= drop;
            self.omitted += drop;
        }
    }

    /// The window's last `cap` chars, and the chars dropped before them.
    fn window(&self, cap: usize) -> (&str, usize) {
        if self.chars <= cap {
            return (&self.text, self.omitted);
        }
        let drop = self.chars - cap;
        let start = self
            .text
            .char_indices()
            .nth(drop)
            .map_or(self.text.len(), |(i, _)| i);
        (&self.text[start..], self.omitted + drop)
    }
}

/// Buffer unattributed text: the head fills first (`append_truncated`, its
/// count and flag), then the rest rolls through `tail`.
pub(crate) fn push_background_output(
    head: &mut String,
    head_full: &mut bool,
    head_chars: &mut usize,
    tail: &mut BackgroundTail,
    text: &str,
) {
    let tail_cap = super::MAX_BACKGROUND_OUTPUT_CHARS / 4;
    let head_cap = super::MAX_BACKGROUND_OUTPUT_CHARS - tail_cap;
    if *head_chars < head_cap {
        let room = head_cap - *head_chars;
        let end = text.char_indices().nth(room).map(|(i, _)| i);
        append_truncated(head, head_full, head_chars, text, head_cap);
        if let Some(end) = end {
            tail.push(&text[end..], tail_cap);
        }
    } else if !text.is_empty() {
        *head_full = true;
        tail.push(text, tail_cap);
    }
}

/// The unattributed text a buffer kept: head and tail joined, and where
/// chars were dropped between them.
pub(crate) fn background_output_text(
    head: String,
    tail: &BackgroundTail,
) -> (String, Option<StreamCut>) {
    let (window, omitted) = tail.window(super::MAX_BACKGROUND_OUTPUT_CHARS / 4);
    let at = head.len();
    let mut text = head;
    text.push_str(window);
    (text, (omitted > 0).then_some(StreamCut { at, omitted }))
}

pub(crate) fn describe_failure(result: &ExecuteResult) -> String {
    if let Some(error) = &result.error {
        if error.evalue.is_empty() {
            return error.ename.clone();
        }
        return format!("{}: {}", error.ename, error.evalue);
    }
    result.stderr.trim_end().to_string()
}

impl ReplKernelManager {
    /// Queue one protocol request (execute or state op) behind every other request.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn enqueue_request(
        &self,
        request: Request,
        code: &str,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> anyhow::Result<InternalExecuteResult> {
        let started = Instant::now();
        if let Some(signal) = &opts.signal {
            if signal.is_aborted() {
                return Ok(InternalExecuteResult::aborted(started));
            }
        }
        self.start(KernelStartOptions {
            signal: opts.signal.clone(),
            on_bootstrap_progress: None,
        })
        .await?;
        if self.state() == KernelState::Shutdown {
            return Err(anyhow!("Kernel has been shut down"));
        }
        if lock(&self.inner.guarded).flushing_snapshot_for_dispose && !opts.internal {
            return Err(anyhow!("Kernel is shutting down"));
        }
        if !opts.protocol_repair {
            self.ensure_kernel_rebootstrapped(opts.signal.as_ref())
                .await?;
        }
        // Aborted while waiting on the re-bootstrap: settle now instead of
        // parking on the queue slot behind the still-running bootstrap.
        if let Some(signal) = &opts.signal {
            if signal.is_aborted() {
                return Ok(InternalExecuteResult::aborted(started));
            }
        }
        // Re-check: a final flush may have started while this request awaited
        // the lazy re-bootstrap; admitting it now would splice it between the
        // flush's captured queue and the final snapshot, unbounding the teardown.
        if lock(&self.inner.guarded).flushing_snapshot_for_dispose && !opts.internal {
            return Err(anyhow!("Kernel is shutting down"));
        }

        let queue_guard = self.inner.execution_queue.lock().await;

        // A repair started while this request was queued or busy-waiting:
        // release the slot so the repair's own restore can run, then requeue
        // behind it.
        if lock(&self.inner.guarded).protocol_repair.is_some() && !opts.protocol_repair {
            drop(queue_guard);
            self.wait_for_protocol_repair(opts.signal.as_ref()).await?;
            return Box::pin(self.enqueue_request(request, code, opts, execution_timeout_ms)).await;
        }
        // A cell in the background is never interrupted for another request,
        // so an internal op behind it fails at once instead of waiting out
        // the busy window. The dispose flush stops the cell first and waits.
        if opts.internal
            && self.inner.has_detached_execution()
            && !lock(&self.inner.guarded).flushing_snapshot_for_dispose
        {
            return Err(anyhow!("{KERNEL_BUSY_BACKGROUND_CELL_MESSAGE}"));
        }

        // A user cell runs beside cells in the background; everything else
        // (the runtime bootstrap, state requests) waits out every request.
        let admission = match &request {
            Request::Execute { .. } if !opts.internal => Admission::BesideDetached,
            _ => Admission::Exclusive,
        };
        self.wait_for_active_execution_to_clear_for_reuse(admission, opts.signal.as_ref())
            .await?;
        if let Some(signal) = &opts.signal {
            if signal.is_aborted() {
                return Ok(InternalExecuteResult::aborted(started));
            }
        }
        if self.state() == KernelState::Shutdown {
            return Err(anyhow!("Kernel has been shut down"));
        }

        // Bound the execution with an out-of-band abort (interrupt + grace).
        let timeout_signal = execution_timeout_ms.map(|ms| {
            let signal = AbortSignal::new();
            let timer_signal = signal.clone();
            // The abort below, once the execution settled, ends the timer.
            tokio::spawn(async move {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(ms)) => timer_signal.abort(),
                    () = timer_signal.cancelled() => {}
                }
            });
            signal
        });
        let merged = merge_signals(opts.signal.as_ref(), timeout_signal.clone());
        let mut opts = opts;
        opts.signal = merged;
        let result = self.execute_inner(request, code, opts, started).await;
        // Also fires a merged signal, which ends its relay to the caller's.
        if let Some(signal) = &timeout_signal {
            signal.abort();
        }
        result
    }

    fn state(&self) -> KernelState {
        lock(&self.inner.guarded).state
    }

    #[allow(clippy::too_many_lines)]
    async fn execute_inner(
        &self,
        request: Request,
        code: &str,
        mut opts: ExecuteOptions,
        started: Instant,
    ) -> anyhow::Result<InternalExecuteResult> {
        let max_chars = opts.max_output_chars.unwrap_or(DEFAULT_MAX_OUTPUT_CHARS);
        let request_id = uuid::Uuid::new_v4().to_string();

        if let Some(signal) = &opts.signal {
            if signal.is_aborted() {
                return Ok(InternalExecuteResult::aborted(started));
            }
        }
        if lock(&self.inner.guarded)
            .active_executions
            .iter()
            .any(|active| !active.detached.load(Ordering::SeqCst))
        {
            return Err(anyhow!("Kernel already has an active execution"));
        }

        let (result_tx, mut result_rx) =
            oneshot::channel::<anyhow::Result<InternalExecuteResult>>();
        let mut buffers = ExecBuffers {
            status: ExecuteStatus::Ok,
            ..ExecBuffers::default()
        };
        // Output no cell owns, held since no user cell ran: this cell's result
        // shows it, once. An internal request (a snapshot, the bootstrap) shows
        // nothing, so it never takes it.
        if !opts.internal && matches!(&request, Request::Execute { .. }) {
            let mut g = lock(&self.inner.guarded);
            buffers.background_output = std::mem::take(&mut g.pending_background_output);
            buffers.background_output_chars =
                std::mem::take(&mut g.pending_background_output_chars);
            buffers.background_output_truncated =
                std::mem::replace(&mut g.pending_background_output_truncated, false);
            buffers.background_tail = std::mem::take(&mut g.pending_background_tail);
        }
        let (namespace_code, restores_namespace) = match &request {
            Request::Execute { .. } => (true, false),
            Request::Restore { .. } => (false, true),
            _ => (false, false),
        };
        // Only a user cell may continue in the background.
        let wait_ms = if opts.internal || !namespace_code {
            None
        } else {
            opts.wait_ms.filter(|ms| *ms > 0)
        };
        let on_stream = Mutex::new(opts.on_stream.take());
        let execution = Arc::new(ActiveExecution {
            request_id: request_id.clone(),
            code: code.to_string(),
            started,
            max_chars,
            namespace_code,
            restores_namespace,
            buffers: Mutex::new(buffers),
            result_tx: Mutex::new(Some(result_tx)),
            on_stream,
            detached: AtomicBool::new(false),
            cell: Mutex::new(None),
            interrupted_at: Mutex::new(None),
            settled_tx: tokio::sync::watch::channel(false).0,
            opts,
        });
        lock(&self.inner.guarded)
            .active_executions
            .push(execution.clone());

        // Abort watcher: interrupts the kernel out-of-band, then — if the
        // runtime did not settle the cell within the grace window — frees the
        // call (force-abort) or, for a cell in the background that has no call
        // to free, retires the kernel that cell holds.
        if let Some(signal) = execution.opts.signal.clone() {
            // Weak on both sides: a strong manager would pin the kernel past
            // the last manager's drop (the reader-retention class). The settle
            // watch ends the watcher once the execution is over.
            let inner = Arc::downgrade(&self.inner);
            let weak_exec = Arc::downgrade(&execution);
            let mut settled_rx = execution.settled_tx.subscribe();
            tokio::spawn(async move {
                if *settled_rx.borrow() {
                    return;
                }
                tokio::select! {
                    () = signal.cancelled() => {}
                    _ = settled_rx.changed() => return,
                }
                let Some(execution) = weak_exec.upgrade() else {
                    return;
                };
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                // A blocked request write holds the stdin mutex: the interrupt
                // queued behind it must not postpone the force-abort forever.
                // Dropping it at the deadline cannot tear its frame: the small
                // frame is one write on the pipe, all-or-nothing below PIPE_BUF.
                // A stop that interrupted the cell already (a cancel, a
                // `stop_cell`) counts: the cell gets one interrupt.
                let deadline =
                    tokio::time::Instant::now() + Duration::from_millis(KERNEL_ABORT_GRACE_MS);
                let interrupted_at = inner.interrupt_once(&execution, deadline).await;
                let deadline = interrupted_at + Duration::from_millis(KERNEL_ABORT_GRACE_MS);
                if super::wait_settled(&mut settled_rx, deadline).await {
                    return;
                }
                // The execution stays active until its done event arrives;
                // clearing it early would let a new cell race the interrupted
                // one (see busy-after-interrupt). A cell in the background has
                // no call to free: its kernel is retired only when the cell
                // itself ignores the interrupt (see `diagnose_ignored_interrupt`).
                if execution.detached.load(Ordering::SeqCst) {
                    inner
                        .diagnose_ignored_interrupt(&execution, &mut settled_rx)
                        .await;
                } else {
                    inner.force_abort(&execution);
                }
            });
        }

        if !execution.opts.internal {
            lock(&self.inner.guarded).last_cell_code = Some(code.to_string());
        }

        let mut frame = request.to_json();
        frame["id"] = json!(request_id);

        let (mut send_task, stdin_retire) = {
            let writer = lock(&self.inner.child).as_ref().map(|c| c.stdin.clone());
            let Some(stdin) = writer else {
                self.inner.remove_active_execution(&execution);
                return Err(anyhow!("Kernel stdin is not connected"));
            };
            let mut line = frame.to_string();
            line.push('\n');
            // The retire handle names this exact kernel's stream; re-deriving
            // it from `child` later could reach a restarted kernel's stdin.
            let stdin_retire = stdin.clone();
            let send_task = tokio::spawn(async move {
                let mut guard = stdin.lock().await;
                let Some(stdin) = guard.as_mut() else {
                    return Err(anyhow!("Kernel stdin is not connected"));
                };
                stdin.write_all(line.as_bytes()).await?;
                stdin.flush().await?;
                Ok(())
            });
            (send_task, stdin_retire)
        };

        let mut settled_result: Option<anyhow::Result<InternalExecuteResult>> = None;
        let send_outcome: anyhow::Result<()> = {
            tokio::select! {
                biased;
                settled = &mut result_rx => {
                    // The cell settled before the write completed (fast runtime).
                    // Only an aborted status may skip waiting for the write; a
                    // failed write on a successful cell must surface.
                    let settled: anyhow::Result<InternalExecuteResult> = match settled {
                        Ok(result) => result,
                        Err(_) => Err(anyhow!("Kernel has been shut down")),
                    };
                    let early_settle = matches!(&settled, Ok(result) if result.result.status == ExecuteStatus::Aborted);
                    if early_settle {
                        // A blocked request writer would otherwise keep stdin's
                        // mutex after the caller returned, wedging shutdown too.
                        send_task.abort();
                        // A cancelled write leaves the request unsent or torn:
                        // the runtime never sees it, and any frame written next
                        // glues onto its prefix. Retire stdin so the kernel is
                        // replaced.
                        if matches!(send_task.await, Err(e) if e.is_cancelled()) {
                            // Detached: a queued stdin writer must not park this request.
                            tokio::spawn(async move {
                                *stdin_retire.lock().await = None;
                            });
                        }
                        settled_result = Some(settled);
                    } else {
                        // Surfacing a failed write outranks the settled cell.
                        if let Err(error) = (&mut send_task).await.unwrap_or_else(|e| Err(anyhow!("{e}"))) {
                            settled_result = Some(Err(error));
                        } else {
                            settled_result = Some(settled);
                        }
                    }
                    Ok(())
                }
                r = &mut send_task => {
                    r.unwrap_or_else(|e| Err(anyhow!("{e}")))
                }
            }
        };

        if let Some(result) = settled_result.take() {
            return result;
        }
        if let Err(error) = send_outcome {
            self.inner.remove_active_execution(&execution);
            return Err(error);
        }
        // The wait: the cell's settlement, the end of this call's wait
        // (measured from the write: queue wait and kernel boot excluded), or
        // a message for the running turn (the session's wake). A settled cell
        // wins a tie: the work is done, nothing to background.
        let Some(wait_ms) = wait_ms else {
            return match result_rx.await {
                Ok(result) => result,
                Err(_) => Err(anyhow!("Kernel has been shut down")),
            };
        };
        let wait_started = Instant::now();
        let budget = tokio::time::sleep(Duration::from_millis(wait_ms));
        tokio::pin!(budget);
        let wake = execution.opts.wake.clone();
        let mut wake_rx = wake
            .as_ref()
            .map(crate::kernel::cell_wake::CellWake::subscribe);
        // An aborted call stops its cell (the abort watcher interrupts it) and
        // waits for that: it never leaves the cell running in the background,
        // where its end would wake a session whose turn was cancelled.
        let aborted = execution.opts.signal.clone();
        let abort = async {
            match aborted.as_ref() {
                Some(signal) => signal.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(abort);
        let reason = loop {
            if wake
                .as_ref()
                .is_some_and(crate::kernel::cell_wake::CellWake::pending)
            {
                // A message already waits: a cell about to end keeps its own
                // result; a longer one leaves the turn to the message.
                let settle = tokio::time::sleep(Duration::from_millis(super::CELL_WAKE_SETTLE_MS));
                tokio::select! {
                    biased;
                    settled = &mut result_rx => {
                        return settled.unwrap_or_else(|_| Err(anyhow!("Kernel has been shut down")));
                    }
                    () = &mut abort => {
                        return result_rx.await.unwrap_or_else(|_| Err(anyhow!("Kernel has been shut down")));
                    }
                    () = &mut budget => break DetachReason::WaitBudget,
                    () = settle => {
                        if wake.as_ref().is_some_and(crate::kernel::cell_wake::CellWake::pending) {
                            break DetachReason::Steered;
                        }
                    }
                }
            }
            tokio::select! {
                biased;
                settled = &mut result_rx => {
                    return settled.unwrap_or_else(|_| Err(anyhow!("Kernel has been shut down")));
                }
                () = &mut abort => {
                    return result_rx.await.unwrap_or_else(|_| Err(anyhow!("Kernel has been shut down")));
                }
                () = async {
                    match wake_rx.as_mut() {
                        Some(receiver) => receiver.awakened().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // The loop top reads the level (through the settle window).
                }
                () = &mut budget => break DetachReason::WaitBudget,
            }
        };
        // What the call waited: its budget, or until the message came.
        let waited_ms = match reason {
            DetachReason::WaitBudget => wait_ms,
            DetachReason::Steered => wait_started.elapsed().as_millis() as u64,
        };
        Ok(self.detach(&execution, result_rx, waited_ms, reason).await)
    }

    /// The call stops waiting; the cell does not. Its completion resolves
    /// through the same channel and goes to the call's background sink,
    /// exactly once, counted as owed to the session until then.
    async fn detach(
        &self,
        execution: &Arc<ActiveExecution>,
        result_rx: oneshot::Receiver<anyhow::Result<InternalExecuteResult>>,
        waited_ms: u64,
        reason: DetachReason,
    ) -> InternalExecuteResult {
        execution.detached.store(true, Ordering::SeqCst);
        // Owed from now: nothing deciding the session is idle misses it.
        let hold = execution
            .opts
            .pending_completions
            .as_ref()
            .map(crate::kernel::shared::PendingCompletions::acquire);
        // The caller's live-update channel closes now, not at the cell's end.
        lock(&execution.on_stream).take();
        // The output so far, taken first: the record's losses asked below
        // then cover at least all of it, so the result never promises more
        // than `_out` holds.
        let max_chars = execution.max_chars;
        let ((stdout, stdout_cut), (stderr, stderr_cut), shown_stdout, shown_stderr) = {
            let buffers = lock(&execution.buffers);
            (
                buffers.stdout.snapshot(max_chars),
                buffers.stderr.snapshot(max_chars),
                buffers.stdout.total_chars(),
                buffers.stderr.total_chars(),
            )
        };
        // The number the call names must be one `stop_cell` can reach: ask
        // the kernel, which reserves it for a request still waiting to start.
        let mut cell = *lock(&execution.cell);
        let mut waiting = false;
        let mut record_losses = crate::kernel::shared::RecordLosses {
            evicted: true,
            ..Default::default()
        };
        for _ in 0..super::CELL_NUMBER_QUERY_ATTEMPTS {
            let Some(reply) = self
                .inner
                .query_cells(std::slice::from_ref(&execution.request_id))
                .await
            else {
                continue;
            };
            cell = reply.numbers.get(&execution.request_id).copied().or(cell);
            waiting = reply.waiting.contains(&execution.request_id);
            if let Some(losses) = reply
                .losses
                .get(&execution.request_id)
                .copied()
                .or_else(|| cell.and_then(|number| reply.records.get(&number).copied()))
            {
                record_losses = losses;
            }
            if cell.is_some() || !self.inner.execution_is_live(execution) {
                break;
            }
        }
        let detached = DetachedCell {
            request_id: execution.request_id.clone(),
            cell,
            waited_ms,
            reason,
            waiting,
            shown_stdout,
            shown_stderr,
        };
        let completion = execution.opts.on_background_cell.clone();
        let detached_execution = Arc::clone(execution);
        let inner = Arc::downgrade(&self.inner);
        let outcome_detached = detached.clone();
        tokio::spawn(async move {
            // Every exit delivers exactly one outcome: a normal settle, a
            // forced stop, a teardown's reject, or a dropped channel (the
            // manager died with its kernel) — never silence.
            let settled = match result_rx.await {
                Ok(settled) => settled,
                Err(_) => Err(anyhow!("Kernel has been shut down")),
            };
            let mut result = match settled {
                Ok(settled) => settled.result,
                Err(error) => {
                    // The kernel ended without settling the cell (teardown,
                    // crash, restart): the outcome names the cause and keeps
                    // the cell's partial output.
                    let max_chars = detached_execution.max_chars;
                    let ((stdout, stdout_cut), (stderr, stderr_cut)) = {
                        let buffers = lock(&detached_execution.buffers);
                        (
                            buffers.stdout.snapshot(max_chars),
                            buffers.stderr.snapshot(max_chars),
                        )
                    };
                    ExecuteResult {
                        stdout,
                        stderr,
                        stdout_cut,
                        stderr_cut,
                        result: None,
                        result_cut: None,
                        cell: *lock(&detached_execution.cell),
                        detached: None,
                        diffs: None,
                        attachments: None,
                        background_output: None,
                        background_output_cut: None,
                        status: ExecuteStatus::Error,
                        error: Some(KernelError {
                            ename: "KernelShutdown".to_string(),
                            evalue: format!("{error:#}"),
                            traceback: Vec::new(),
                        }),
                        error_tail: None,
                        record_losses: crate::kernel::shared::RecordLosses {
                            evicted: true,
                            ..Default::default()
                        },
                        handle_tail: false,
                        duration_ms: detached_execution.started.elapsed().as_millis() as u64,
                    }
                }
            };
            let mut detached = outcome_detached;
            if result.cell.is_some() {
                detached.cell = result.cell;
            }
            result.detached = Some(detached.clone());
            if let Some(callback) = completion {
                let outcome = crate::kernel::shared::BackgroundCellOutcome { detached, result };
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(outcome)))
                    .is_err()
                {
                    if let Some(inner) = inner.upgrade() {
                        inner.append_diagnostic("background cell callback failed");
                    }
                }
            }
            // Delivered (queued for the session): no longer owed.
            drop(hold);
            if let Some(inner) = inner.upgrade() {
                inner.after_background_cell_settled();
            }
        });
        InternalExecuteResult::detached(
            execution.started,
            detached,
            (stdout, stdout_cut),
            (stderr, stderr_cut),
            record_losses,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::append_truncated;

    #[test]
    fn capped_stream_matches_original_unicode_and_frame_semantics() {
        let frames = ["", "a", "é", "🍁", "xy", "é🍁abc", "", "tail"];
        for cap in [0, 1, 2, 3, 4, 7, 65_536] {
            let mut actual = String::new();
            let mut count = 0;
            let mut truncated = false;
            let mut expected = String::new();
            let mut expected_truncated = false;
            for text in frames {
                append_truncated(&mut actual, &mut truncated, &mut count, text, cap);
                if expected.chars().count() < cap {
                    expected.push_str(text);
                    if expected.chars().count() > cap {
                        expected = expected.chars().take(cap).collect();
                        expected_truncated = true;
                    }
                } else if !text.is_empty() {
                    // The buffer filled exactly on an earlier frame; the dropped
                    // remainder still counts as truncation (TS #2423).
                    expected_truncated = true;
                }
                assert_eq!(
                    (actual.as_str(), truncated, count),
                    (
                        expected.as_str(),
                        expected_truncated,
                        expected.chars().count()
                    )
                );
            }
        }
    }

    #[test]
    fn exact_fill_remainder_counts_as_truncation() {
        // The buffer filled exactly on an earlier frame; a later non-empty
        // frame is dropped but still marks the stream truncated (TS #2423:
        // without this, exactly-filled streams reported no truncation).
        let mut buffer = String::from("abcd");
        let mut truncated = false;
        let mut count = 4;
        append_truncated(&mut buffer, &mut truncated, &mut count, "ef", 4);
        assert!(truncated);
        assert_eq!(buffer, "abcd");
        assert_eq!(count, 4);

        // Empty frames never flip the flag.
        let mut empty = String::new();
        let mut never = false;
        let mut zero = 0;
        append_truncated(&mut empty, &mut never, &mut zero, "", 4);
        assert!(!never);
    }
}
