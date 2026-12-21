//! Event dispatch: kernel protocol events routed to streams, display updates,
//! and background output buffers.

use std::sync::atomic::Ordering;

use super::requests::push_background_output;
#[cfg(test)]
use super::MAX_BACKGROUND_OUTPUT_CHARS;
use super::{
    lock, parse_attachment_display, parse_diff_display, Arc, Event, ExecBuffers, ExecuteStatus,
    Guarded, Inner, KernelChange, KernelError, StreamName, Value, ATTACHMENT_DISPLAY_MIME,
    BASH_ACTIVITY_DISPLAY_MIME, DIFF_DISPLAY_MIME, MAX_ATTACHMENT_DATA_CHARS,
};

// ---------------------------------------------------------------------------
// Event dispatch
// ---------------------------------------------------------------------------

impl Inner {
    pub(crate) fn handle_event(self: &Arc<Self>, event: Event) {
        match event {
            Event::Display { id, ref data } => {
                if let Some(activity) = data.get(BASH_ACTIVITY_DISPLAY_MIME) {
                    let Some(obj) = activity.as_object() else {
                        return;
                    };
                    let activity_id = obj.get("id").and_then(Value::as_str).unwrap_or_default();
                    let pid = obj.get("pid").and_then(Value::as_i64).unwrap_or_default();
                    let active = obj.get("active").and_then(Value::as_bool);
                    if activity_id.len() == 32
                        && activity_id.chars().all(|c| c.is_ascii_hexdigit())
                        && pid > 0
                        && matches!(active, Some(true | false))
                    {
                        let mut settled = false;
                        {
                            let mut g = lock(&self.guarded);
                            if active == Some(true) {
                                g.background_bash_handles
                                    .entry(activity_id.to_string())
                                    .or_insert(pid as i32);
                            } else if g.background_bash_handles.get(activity_id)
                                == Some(&(pid as i32))
                            {
                                g.background_bash_handles.remove(activity_id);
                                // The last live handle settled: the completion
                                // notice for it is already admitted, so owed
                                // continuations may resume. The settlement is
                                // recorded on the map before the callback runs.
                                settled = g.background_bash_handles.is_empty();
                            }
                        }
                        if settled {
                            self.notify_background_work_settled();
                        }
                        self.notify_change(KernelChange::Bash);
                    }
                    return;
                }
                self.dispatch_display(id.as_deref(), data);
            }
            Event::Ready { protocol } => {
                if let Some(tx) = lock(&self.guarded).ready_tx.take() {
                    let _ = tx.send(Ok(protocol));
                }
            }
            Event::HostRequest { id, data } => self.start_host_request(&id, data),
            Event::Stdout { id, text } => {
                self.route_stream(id.as_deref(), StreamName::Stdout, &text);
            }
            Event::Stderr { id, text } => {
                self.route_stream(id.as_deref(), StreamName::Stderr, &text);
            }
            Event::Result { id, text } => {
                if let Some(execution) = self.execution_for(&id) {
                    lock(&execution.buffers).result = Some(text);
                }
            }
            Event::Error {
                id,
                ename,
                evalue,
                traceback,
            } => {
                let execution = id.as_deref().and_then(|id| self.execution_for(id));
                match (execution, id) {
                    (Some(execution), _) => {
                        let mut buffers = lock(&execution.buffers);
                        buffers.error = Some(KernelError {
                            ename,
                            evalue,
                            traceback,
                        });
                        buffers.status = ExecuteStatus::Error;
                    }
                    (None, None) => {
                        // A protocol-level error without a cell id is runtime noise.
                        self.append_diagnostic(&format!("protocol error: {evalue}"));
                    }
                    (None, Some(_)) => {}
                }
            }
            Event::Done { id, fields } => {
                if let Some(waiter) = lock(&self.guarded).side_waiters.remove(&id) {
                    let _ = waiter.send(fields);
                    return;
                }
                let status = fields
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                if let Some(execution) = self.execution_for(&id) {
                    if let Some(cell) = fields.get("cell").and_then(Value::as_u64) {
                        *lock(&execution.cell) = Some(cell);
                    }
                    {
                        let mut buffers = lock(&execution.buffers);
                        buffers.done_fields = Some(fields.clone());
                        if status != "ok" && buffers.status == ExecuteStatus::Ok {
                            buffers.status = ExecuteStatus::Error;
                            // State requests report failures as a done reason
                            // without an error event.
                            if buffers.error.is_none() {
                                if let Some(reason) = fields.get("reason").and_then(Value::as_str) {
                                    buffers.error = Some(KernelError {
                                        ename: "KernelError".to_string(),
                                        evalue: reason.to_string(),
                                        traceback: Vec::new(),
                                    });
                                }
                            }
                        }
                    }
                    self.finish_active_execution(&execution);
                    return;
                }
                // A done outside the active execution settles its waiter.
                let waiter = lock(&self.guarded).pending_done_waiters.remove(&id);
                if let Some(tx) = waiter {
                    let _ = tx.send(());
                }
            }
        }
    }

    /// stdout/stderr events: attributed to the running request the id names
    /// (one the caller waits for, or a cell in the background), otherwise
    /// buffered as background output.
    fn route_stream(&self, id: Option<&str>, stream: StreamName, text: &str) {
        let Some(execution) = id.and_then(|id| self.execution_for(id)) else {
            // Unowned output (null id, or a finished cell's id): never merge it
            // into a running cell's streams; buffer it as background output.
            self.append_background_output(text);
            return;
        };
        {
            let mut buffers = lock(&execution.buffers);
            let max_chars = execution.max_chars;
            match stream {
                StreamName::Stdout => buffers.stdout.push(text, max_chars),
                StreamName::Stderr => buffers.stderr.push(text, max_chars),
            }
        }
        let on_stream = lock(&execution.on_stream).clone();
        if let Some(on_stream) = on_stream {
            on_stream(text, stream);
        }
    }

    /// display events: diffs and attachments of the live cell.
    fn dispatch_display(&self, id: Option<&str>, data: &Value) {
        let Some(execution) = id.and_then(|id| self.execution_for(id)) else {
            return;
        };
        let mut buffers = lock(&execution.buffers);
        if let Some(payload) = data.get(DIFF_DISPLAY_MIME) {
            if let Some(diff) = parse_diff_display(payload) {
                buffers.diffs.push(diff);
            }
        }
        match data
            .get(ATTACHMENT_DISPLAY_MIME)
            .and_then(parse_attachment_display)
        {
            Some(Err(_)) => {
                buffers.attachment_oversized = true;
                let max_chars = execution.max_chars;
                buffers.stderr.push_note(
                    &format!(
                        "attachment dropped: exceeds {MAX_ATTACHMENT_DATA_CHARS} base64 chars"
                    ),
                    max_chars,
                );
                buffers.status = ExecuteStatus::Error;
            }
            Some(Ok(attachment)) => buffers.attachments.push(attachment),
            None => {}
        }
    }

    /// Unattributed stream text (raw fd writes, user threads): attached to
    /// the background buffer of the user cell the caller waits for, else of
    /// the newest cell in the background (most likely its writer, and its
    /// report or the result that carries it shows it), else held for the
    /// next user cell's result. An internal request (a snapshot) never takes
    /// it: its result shows nothing. Past its cap it keeps its head and its
    /// tail.
    fn append_background_output(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let owner = {
            let g = lock(&self.guarded);
            g.active_executions
                .iter()
                .find(|execution| {
                    !execution.detached.load(Ordering::SeqCst) && !execution.opts.internal
                })
                .or_else(|| {
                    g.active_executions
                        .iter()
                        .rev()
                        .find(|execution| execution.detached.load(Ordering::SeqCst))
                })
                .cloned()
        };
        if let Some(execution) = owner {
            let mut buffers = lock(&execution.buffers);
            let ExecBuffers {
                background_output,
                background_output_truncated,
                background_output_chars,
                background_tail,
                ..
            } = &mut *buffers;
            push_background_output(
                background_output,
                background_output_truncated,
                background_output_chars,
                background_tail,
                text,
            );
            return;
        }
        let mut g = lock(&self.guarded);
        let Guarded {
            pending_background_output,
            pending_background_output_truncated,
            pending_background_output_chars,
            pending_background_tail,
            ..
        } = &mut *g;
        push_background_output(
            pending_background_output,
            pending_background_output_truncated,
            pending_background_output_chars,
            pending_background_tail,
            text,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::kernel::manager::ReplKernelManager;
    use crate::kernel::shared::{BackgroundWorkSettledCallback, KernelManagerOptions};
    use crate::platform::process::Signal;
    use serde_json::json;

    #[test]
    fn teardown_resets_pending_background_count() {
        let manager = ReplKernelManager::new(KernelManagerOptions::default());
        manager
            .inner
            .append_background_output(&"é".repeat(MAX_BACKGROUND_OUTPUT_CHARS));
        manager.inner.cleanup_resources(Signal::Term);
        manager.inner.append_background_output("new🍁");
        let pending = lock(&manager.inner.guarded);
        assert_eq!(pending.pending_background_output, "new🍁");
        assert_eq!(pending.pending_background_output_chars, 4);
        assert!(!pending.pending_background_output_truncated);
    }

    /// Deliver one bash-activity display event into the manager (the
    /// kernel's activity track).
    fn deliver_activity(manager: &ReplKernelManager, activity: serde_json::Value) {
        let mut data = serde_json::Map::new();
        data.insert(BASH_ACTIVITY_DISPLAY_MIME.to_string(), activity);
        manager.inner.handle_event(Event::Display {
            id: None,
            data: Value::Object(data),
        });
    }

    /// One settlement counter wired as the manager's
    /// `on_background_work_settled` callback.
    fn settlement_counter() -> (Arc<AtomicUsize>, BackgroundWorkSettledCallback) {
        let fired = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&fired);
        (
            fired,
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    #[test]
    fn background_work_settlement_fires_once_and_ignores_malformed_releases() {
        let (fired, on_settled) = settlement_counter();
        let manager = ReplKernelManager::new(KernelManagerOptions {
            on_background_work_settled: Some(on_settled),
            ..Default::default()
        });
        let activity = json!({ "id": "a".repeat(32), "pid": 42, "active": true });
        deliver_activity(&manager, activity);
        assert!(manager.has_background_work());
        assert_eq!(fired.load(Ordering::SeqCst), 0);
        // Malformed or mismatched releases never settle the track (the
        // TS validation rows): a zero/negative pid, a missing active flag,
        // an unknown id, and an unrelated display payload all leave the
        // handle live.
        for release in [
            json!({ "id": "a".repeat(32), "pid": 0, "active": false }),
            json!({ "id": "a".repeat(32), "pid": -1, "active": false }),
            json!({ "id": "a".repeat(32), "pid": 42 }),
            json!({ "id": "b".repeat(32), "pid": 42, "active": false }),
            json!({ "id": "a".repeat(32), "pid": 7, "active": false }),
        ] {
            deliver_activity(&manager, release);
            assert!(manager.has_background_work());
            assert_eq!(fired.load(Ordering::SeqCst), 0);
        }
        manager.inner.handle_event(Event::Display {
            id: None,
            data: json!({ "application/vnd.unharnessed.diff+json": { "path": "p" } }),
        });
        assert!(manager.has_background_work());
        // The matching release settles the track exactly once.
        deliver_activity(
            &manager,
            json!({ "id": "a".repeat(32), "pid": 42, "active": false }),
        );
        assert!(!manager.has_background_work());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        // An already-empty track never re-fires, teardown included.
        deliver_activity(
            &manager,
            json!({ "id": "a".repeat(32), "pid": 42, "active": false }),
        );
        manager.inner.cleanup_resources(Signal::Term);
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn teardown_with_live_handles_settles_once() {
        let (fired, on_settled) = settlement_counter();
        let manager = ReplKernelManager::new(KernelManagerOptions {
            on_background_work_settled: Some(on_settled),
            ..Default::default()
        });
        for (id, pid) in [("a", 42), ("b", 43)] {
            deliver_activity(
                &manager,
                json!({ "id": id.repeat(32), "pid": pid, "active": true }),
            );
        }
        assert!(manager.has_background_work());
        // Teardown kills the handles with the kernel, so owed continuations
        // waiting on them must hear the settlement once before it is lost.
        manager.inner.cleanup_resources(Signal::Term);
        assert!(!manager.has_background_work());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        // A second teardown over the already-empty track fires nothing.
        manager.inner.cleanup_resources(Signal::Kill);
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_panic_in_the_settlement_callback_neither_breaks_the_event_path_nor_the_teardown() {
        let manager = ReplKernelManager::new(KernelManagerOptions {
            on_background_work_settled: Some(Arc::new(|| panic!("settlement callback failed"))),
            ..Default::default()
        });
        deliver_activity(
            &manager,
            json!({ "id": "a".repeat(32), "pid": 42, "active": true }),
        );
        assert!(manager.has_background_work());
        // The settlement is recorded on the map either way; the callback's
        // panic lands in the diagnostics tail instead of unwinding through
        // the event path or the teardown.
        deliver_activity(
            &manager,
            json!({ "id": "a".repeat(32), "pid": 42, "active": false }),
        );
        assert!(!manager.has_background_work());
        deliver_activity(
            &manager,
            json!({ "id": "b".repeat(32), "pid": 43, "active": true }),
        );
        manager.inner.cleanup_resources(Signal::Term);
        assert!(manager
            .kernel_stderr()
            .contains("background work settled callback failed"));
    }
}
