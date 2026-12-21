//! Execution bookkeeping: request writes, interrupts, abort forcing, and
//! active-execution resolution.

use std::sync::atomic::Ordering;

use super::requests::{background_output_text, join_runtime_cut};
use super::{
    anyhow, cut_text, json, lock, AbortSignal, ActiveExecution, Admission, Arc, AsyncWriteExt,
    Duration, ExecuteResult, ExecuteStatus, Inner, Instant, InternalExecuteResult, KernelState,
    RecordLosses, TextTail, Value, KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE,
    KERNEL_BUSY_BACKGROUND_CELL_MESSAGE, KERNEL_BUSY_INTERRUPT_INTERVAL_MS,
    KERNEL_BUSY_REUSE_WAIT_MS,
};

impl Inner {
    /// Write one JSON-lines request frame; completes when the OS accepted the bytes.
    pub(crate) async fn write_line(&self, frame: &Value) -> anyhow::Result<()> {
        let stdin = {
            let child = lock(&self.child);
            child
                .as_ref()
                .map(|c| c.stdin.clone())
                .ok_or_else(|| anyhow!("Kernel stdin is not connected"))?
        };
        let mut guard = stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(anyhow!("Kernel stdin is not connected"));
        };
        let mut line = frame.to_string();
        line.push('\n');
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    pub(crate) async fn interrupt(&self, id: Option<&str>) -> anyhow::Result<()> {
        let mut frame = json!({ "type": "interrupt" });
        if let Some(id) = id {
            frame["id"] = json!(id);
        }
        self.write_line(&frame).await
    }

    pub(crate) fn force_abort(&self, execution: &Arc<ActiveExecution>) {
        if !self.execution_is_live(execution) {
            return;
        }
        lock(&execution.buffers).status = ExecuteStatus::Aborted;
        self.resolve_execution(execution, false);
    }

    /// Wait until the running requests `admission` must wait out are gone,
    /// interrupting a busy cell the caller still waits for, bounded by the
    /// busy-reuse window. A cell in the background is never interrupted
    /// here: a user cell runs beside it, and an internal op fails at once
    /// (unless the dispose flush, which stopped it, waits it out).
    pub(crate) async fn wait_for_active_execution_to_clear_for_reuse(
        self: &Arc<Self>,
        admission: Admission,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        let started = Instant::now();
        let blocking = |g: &super::Guarded| -> Option<Option<String>> {
            // Some(Some(id)): an attached request to interrupt; Some(None): a
            // request in the background to wait out; None: clear.
            if let Some(attached) = g
                .active_executions
                .iter()
                .find(|execution| !execution.detached.load(Ordering::SeqCst))
            {
                return Some(Some(attached.request_id.clone()));
            }
            (admission == Admission::Exclusive && !g.active_executions.is_empty()).then_some(None)
        };
        loop {
            let notified = self.busy_notify.notified();
            let target = {
                let g = lock(&self.guarded);
                if g.state == KernelState::Shutdown {
                    return Err(anyhow!("Kernel has been shut down"));
                }
                match blocking(&g) {
                    None => return Ok(()),
                    Some(target) => target,
                }
            };
            let elapsed = started.elapsed();
            let window_ms = if target.is_some() {
                KERNEL_BUSY_REUSE_WAIT_MS
            } else {
                // Only the dispose flush waits behind a cell in the background:
                // bounded like a snapshot.
                super::SNAPSHOT_EXECUTION_TIMEOUT_MS
            };
            if elapsed >= Duration::from_millis(window_ms) {
                break;
            }
            let wait_ms =
                (window_ms - elapsed.as_millis() as u64).min(KERNEL_BUSY_INTERRUPT_INTERVAL_MS);
            let wait = tokio::time::sleep(Duration::from_millis(wait_ms.max(1)));
            let interrupt = target.map(|active_id| {
                let inner = Arc::clone(self);
                tokio::spawn(async move {
                    let _ = inner.interrupt(Some(&active_id)).await;
                })
            });
            tokio::select! {
                () = notified => {}
                () = wait => {}
                () = async {
                    match signal {
                        Some(signal) => signal.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(interrupt) = interrupt {
                        interrupt.abort();
                    }
                    return Ok(());
                }
            }
        }
        let g = lock(&self.guarded);
        match blocking(&g) {
            None => Ok(()),
            Some(Some(_)) => Err(anyhow!("{KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE}")),
            Some(None) => Err(anyhow!("{KERNEL_BUSY_BACKGROUND_CELL_MESSAGE}")),
        }
    }

    fn notify_active_execution_idle(&self) {
        self.busy_notify.notify_waiters();
    }

    /// Fail every running request (teardown, repair): no done can arrive.
    pub(crate) fn reject_active_execution(&self, message: &str) {
        let executions = std::mem::take(&mut lock(&self.guarded).active_executions);
        if executions.is_empty() {
            return;
        }
        for execution in executions {
            lock(&execution.buffers).settled = true;
            if let Some(tx) = lock(&execution.result_tx).take() {
                let _ = tx.send(Err(anyhow!("{message}")));
            }
            execution.notify_terminated();
        }
        self.notify_active_execution_idle();
    }

    pub(crate) fn finish_active_execution(&self, execution: &Arc<ActiveExecution>) {
        // A force-aborted execution already settled but stays listed until
        // its done arrives: the done clears it.
        let listed = lock(&self.guarded)
            .active_executions
            .iter()
            .any(|active| Arc::ptr_eq(active, execution));
        if !listed {
            return;
        }
        self.resolve_execution(execution, true);
    }

    pub(crate) fn resolve_execution(&self, execution: &Arc<ActiveExecution>, clear_active: bool) {
        let buffers = lock(&execution.buffers);
        self.settle_locked(execution, buffers, clear_active);
    }

    /// Settle the execution whose buffers the caller locked (a no-op when it
    /// already settled), then wake its watchers. Holding the lock from the
    /// caller's check through the settle makes a done and a retirement
    /// arbitrate: exactly one of them settles the cell.
    pub(crate) fn settle_locked(
        &self,
        execution: &Arc<ActiveExecution>,
        mut buffers: std::sync::MutexGuard<'_, super::ExecBuffers>,
        clear_active: bool,
    ) {
        let did_clear_active = if clear_active {
            let mut g = lock(&self.guarded);
            let before = g.active_executions.len();
            g.active_executions
                .retain(|active| !Arc::ptr_eq(active, execution));
            before != g.active_executions.len()
        } else {
            false
        };
        if buffers.settled {
            drop(buffers);
        } else {
            buffers.settled = true;
            {
                let mut g = lock(&self.guarded);
                g.completed_executions += 1;
                if !execution.opts.internal {
                    g.user_executions += 1;
                }
                // The freshness memo describes the namespace as of its
                // commit. A settled request that runs user-namespace code
                // (an execute — the bootstrap class included, internal or
                // not) or replaces the namespace wholesale (a restore) ends
                // that description: the next capture must re-dump. The
                // state reads (the listing) and the captures themselves do
                // not clear it — the captures re-arm the memo at their own
                // commits.
                if execution.namespace_code || execution.restores_namespace {
                    g.capture_freshness = None;
                    g.freshness_epoch += 1;
                }
            }
            let max_chars = execution.max_chars;
            let done_fields = buffers.done_fields.take();
            let field = |key: &str| done_fields.as_ref().and_then(|fields| fields.get(key));
            let (stdout, stdout_cut) = std::mem::take(&mut buffers.stdout).snapshot(max_chars);
            let (stderr, stderr_cut) = std::mem::take(&mut buffers.stderr).snapshot(max_chars);
            let (result, result_cut) = match buffers.result.take() {
                // Cut like the streams, in Unicode scalars: a byte index could
                // split a multi-byte char. A result the runtime cut in transit
                // gets its end back from the done event.
                Some(text) => {
                    let (text, cut) = match text_tail(field("result_tail")) {
                        Some(tail) => join_runtime_cut(&text, tail.omitted, &tail.text, max_chars),
                        None => cut_text(&text, max_chars),
                    };
                    (Some(text), cut)
                }
                None => (None, None),
            };
            let mut status = buffers.status;
            if execution
                .opts
                .signal
                .as_ref()
                .is_some_and(AbortSignal::is_aborted)
            {
                status = ExecuteStatus::Aborted;
            }

            let head = std::mem::take(&mut buffers.background_output);
            buffers.background_output_chars = 0;
            buffers.background_output_truncated = false;
            let tail = std::mem::take(&mut buffers.background_tail);
            let (background_output, background_output_cut) = background_output_text(head, &tail);
            let cell = field("cell")
                .and_then(Value::as_u64)
                .or(*lock(&execution.cell));
            let mut record_losses = RecordLosses::from_parts(field("dropped"));
            record_losses.evicted = done_fields.is_none()
                || field("unrecorded")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            let result = ExecuteResult {
                stdout,
                stderr,
                stdout_cut,
                stderr_cut,
                result,
                result_cut,
                cell,
                detached: None,
                diffs: (!buffers.diffs.is_empty()).then(|| std::mem::take(&mut buffers.diffs)),
                attachments: (!buffers.attachments.is_empty())
                    .then(|| std::mem::take(&mut buffers.attachments)),
                background_output_cut: background_output_cut
                    .filter(|_| !background_output.is_empty()),
                background_output: (!background_output.is_empty()).then_some(background_output),
                status,
                error: buffers.error.take(),
                error_tail: text_tail(field("error_tail")),
                record_losses,
                handle_tail: field("handle_tail")
                    .and_then(Value::as_bool)
                    .unwrap_or_default(),
                duration_ms: execution.started.elapsed().as_millis() as u64,
            };
            drop(buffers);
            if let Some(tx) = lock(&execution.result_tx).take() {
                let _ = tx.send(Ok(InternalExecuteResult {
                    result,
                    done_fields,
                }));
            }
        }
        execution.notify_terminated();
        if did_clear_active {
            self.notify_active_execution_idle();
        }
    }
}

/// A `{text, omitted}` done field: the end of a text the runtime cut.
fn text_tail(value: Option<&Value>) -> Option<TextTail> {
    let value = value?;
    Some(TextTail {
        text: value.get("text")?.as_str()?.to_string(),
        omitted: value.get("omitted").and_then(Value::as_u64).unwrap_or(0) as usize,
    })
}
