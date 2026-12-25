//! Wires the session runtime (goal host bridge) and the
//! Python kernel into the session engine build. This is the product-path
//! equivalent of the TS `AgentSession` host-request controllers: the kernel
//! provisioner receives the host-handler registry, and the agent loop gains
//! the `ipython` tool backed by that kernel.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::runtime::QueuedGoalContextPurge;
use crate::kernel::bootstrap::KernelPythonSkill;
use crate::kernel::provisioner::{
    IpythonKernelProvisioner as KernelProvisioner, IpythonKernelProvisionerOptions,
};
use crate::kernel::shared::HostRequestHandlers;
use crate::session::manager::SessionManager;
use crate::skills::{get_python_skill_runtime_info, Skill};
use crate::tools::ipython::{
    BackgroundCell, CellStop, IpythonKernelProvisioner, IpythonToolOptions, KernelAttachment,
    KernelErrorInfo, KernelExecError, KernelExecuteOptions, KernelExecutor,
};

use super::runtime::SessionRuntime;

/// Session-scoped runtime wiring: the shared session manager handle, the
/// kernel host-handler registry, and the runtime itself.
pub struct SessionKernelWiring {
    pub session: Arc<tokio::sync::Mutex<SessionManager>>,
    pub handlers: HostRequestHandlers,
    pub runtime: Arc<SessionRuntime>,
}

/// Build the session runtime and register the `goal.*` host handlers the
/// kernel reaches through its registry.
/// `goal_complete_purge` is the embedding's queued-goal-context purge (TS
/// `_completeGoalFromHost` -> `_clearQueuedGoalContexts`).
#[must_use]
pub fn wire_session_runtime(
    session: SessionManager,
    goal_complete_purge: Option<QueuedGoalContextPurge>,
) -> SessionKernelWiring {
    let mut runtime = SessionRuntime::new(&session);
    if let Some(purge) = goal_complete_purge {
        runtime.set_goal_complete_purge(purge);
    }
    let runtime = Arc::new(runtime);
    let session = Arc::new(tokio::sync::Mutex::new(session));
    let mut handlers = HostRequestHandlers::default();
    runtime.register_host_handlers(session.clone(), &mut handlers);
    SessionKernelWiring {
        session,
        handlers,
        runtime,
    }
}

/// Kernel-side Python skill modules, pre-imported at bootstrap.
#[must_use]
pub fn kernel_python_skills(skills: &[Skill]) -> Vec<KernelPythonSkill> {
    get_python_skill_runtime_info(skills)
        .into_iter()
        .map(|info| KernelPythonSkill {
            name: info.name,
            import_name: info.import_name,
            package_path: info.package_path,
            pyproject_path: info.pyproject_path,
        })
        .collect()
}

/// Build the kernel provisioner for a session: host handlers for the
/// goal bridge plus the pre-imported Python skills.
///
/// The session's agent dir is propagated explicitly into the kernel env
/// (`UNHARNESSED_CODING_AGENT_DIR`): ambient inheritance is correct for the
/// product paths, but an embedding host whose ambient env differs from the
/// session's agent dir must not leak its own paths into the kernel. Same
/// discipline as the daemon worker env (#109).
///
/// `cwd` is the SESSION's working directory (TS
/// `new IpythonKernelProvisioner(this._cwd, ...)`), not the host process's:
/// the kernel-resident tools (bash/edit) run there, and a runtime whose
/// session cwd differs from the process cwd (a daemon worker switched onto
/// another session file) must spawn the kernel in the session's cwd.
#[allow(clippy::too_many_arguments)] // one wiring funnel, same style as AgentSession::from_session_arc
#[must_use]
pub fn kernel_provisioner(
    session_id: String,
    handlers: HostRequestHandlers,
    python_skills: Vec<KernelPythonSkill>,
    cwd: std::path::PathBuf,
    agent_dir: &std::path::Path,
    snapshot_dir: Option<std::path::PathBuf>,
    on_restore: Option<crate::kernel::provisioner::RestoreCallback>,
    on_background_work_settled: Option<crate::kernel::shared::BackgroundWorkSettledCallback>,
    on_unavailable_skills: Option<crate::kernel::provisioner::UnavailableSkillsCallback>,
    cell_wait_ms: Option<u64>,
) -> Arc<KernelProvisioner> {
    let mut env = HashMap::with_capacity(2);
    env.insert(
        "UNHARNESSED_CODING_AGENT_DIR".to_string(),
        agent_dir.to_string_lossy().to_string(),
    );
    let shells = crate::platform::KernelShells::resolve();
    if let Some(powershell) = shells.powershell {
        env.insert("UNHARNESSED_POWERSHELL".to_string(), powershell);
    }
    Arc::new(KernelProvisioner::new(
        cwd,
        IpythonKernelProvisionerOptions {
            python: None,
            env,
            command_prefix: None,
            shell_path: shells.git_bash.map(std::path::PathBuf::from),
            session_id: Some(session_id),
            host_handlers: handlers,
            python_skills,
            // Only persistent sessions (which have an artifact dir) get a
            // revivable snapshot, TS `snapshotDir` (the session artifact
            // dir).
            snapshot_dir,
            ready_gate: None,
            on_restore,
            on_background_work_settled,
            on_unavailable_skills,
            cell_wait_ms,
        },
    ))
}

impl IpythonKernelProvisioner for KernelProvisioner {
    fn ensure(
        &self,
        on_progress: Option<crate::tools::ipython::BootstrapProgressHandler>,
        signal: Option<crate::tools::tool_definition::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            // The tool contract uses the raw cancellation token; the kernel
            // wraps it in its own abort signal.
            let signal = signal.map(crate::kernel::cancellation::AbortSignal::from_token);
            let (background_sink, pending) = this.background_cell_sink();
            let manager = this.ensure(on_progress, signal).await?;
            Ok(Box::new(KernelManagerExecutor {
                manager,
                background_sink,
                pending,
                provisioner: this.clone(),
            }) as Box<dyn KernelExecutor>)
        })
    }

    fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            this.kill();
        })
    }

    fn supports_background_cells(&self) -> bool {
        // `pythonCellTimeoutMs: 0`: a call always waits for its cell.
        self.cell_wait_ms() != Some(0)
    }

    fn default_wait_ms(&self) -> u64 {
        self.cell_wait_ms()
            .filter(|ms| *ms > 0)
            .unwrap_or(crate::tools::ipython::DEFAULT_CELL_TIMEOUT_S * 1000)
    }

    fn observe_cell(&self, code: &str) -> crate::tools::busy_wait::SpinAction {
        KernelProvisioner::observe_cell(self, code)
    }

    fn stop_cell(&self, cell: u64) -> Pin<Box<dyn Future<Output = CellStop> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            match KernelProvisioner::stop_cell(&this, cell).await {
                crate::kernel::manager::CellStop::NotRunning => CellStop::NotRunning,
                crate::kernel::manager::CellStop::Stopped => CellStop::Stopped,
                crate::kernel::manager::CellStop::KernelRetired { why } => {
                    CellStop::KernelRetired {
                        why,
                        outlive_s: crate::kernel::manager::cell_stop_outlive_seconds(),
                    }
                }
                crate::kernel::manager::CellStop::Blocked { holder } => {
                    CellStop::Blocked { holder }
                }
                crate::kernel::manager::CellStop::Unresponsive { sent } => {
                    CellStop::Unresponsive { sent }
                }
            }
        })
    }

    fn reset_polling(&self) {
        KernelProvisioner::reset_polling(self);
    }

    fn take_background_cells<'a>(
        &'a self,
        signal: Option<&'a crate::tools::tool_definition::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Vec<crate::tools::ipython::ExecuteResult>> + Send + 'a>> {
        Box::pin(async move {
            KernelProvisioner::take_background_cells(self, false, signal)
                .await
                .into_iter()
                .map(|outcome| convert_execute_result(outcome.result))
                .collect()
        })
    }
}

/// Adapts the kernel manager to the ipython tool's executor contract,
/// converting the kernel protocol result to the tool-facing shape.
struct KernelManagerExecutor {
    manager: crate::kernel::manager::ReplKernelManager,
    /// Receives the completion of a cell that continued in the background.
    background_sink: crate::kernel::shared::BackgroundCellCallback,
    pending: Arc<crate::kernel::shared::PendingCompletions>,
    /// Hears the cell numbers the kernel reports.
    provisioner: KernelProvisioner,
}

impl KernelExecutor for KernelManagerExecutor {
    fn execute(
        &self,
        code: &str,
        options: KernelExecuteOptions<'_>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<crate::tools::ipython::ExecuteResult, KernelExecError>>
                + Send,
        >,
    > {
        let manager = self.manager.clone();
        let code = code.to_string();
        let signal = options.signal;
        let wait_ms = options.wait_ms;
        // The interface's live view of the output, while the call waits (the
        // manager stops feeding it once the cell continues in the background).
        let on_stream = options.live_output.map(|live| {
            Arc::new(
                move |chunk: &str, stream: crate::kernel::shared::StreamName| {
                    live(
                        chunk,
                        match stream {
                            crate::kernel::shared::StreamName::Stdout => "stdout",
                            crate::kernel::shared::StreamName::Stderr => "stderr",
                        },
                    );
                },
            ) as crate::kernel::shared::StreamCallback
        });
        let on_background_cell = Some(Arc::clone(&self.background_sink));
        let provisioner = self.provisioner.clone();
        let wake = provisioner.cell_wake();
        let pending_completions = Some(self.pending.clone());
        Box::pin(async move {
            let result = manager
                .execute(
                    &code,
                    crate::kernel::shared::ExecuteOptions {
                        signal: signal.map(crate::kernel::cancellation::AbortSignal::from_token),
                        on_stream,
                        wait_ms,
                        on_background_cell,
                        wake,
                        pending_completions,
                        ..Default::default()
                    },
                )
                .await
                .map_err(KernelExecError::Other)?;
            if let Some(cell) = result.cell {
                provisioner.note_cell(cell);
            }
            Ok(convert_execute_result(result))
        })
    }
}

fn convert_status(
    status: crate::kernel::shared::ExecuteStatus,
) -> crate::tools::ipython::ExecuteStatus {
    match status {
        crate::kernel::shared::ExecuteStatus::Ok => crate::tools::ipython::ExecuteStatus::Ok,
        crate::kernel::shared::ExecuteStatus::Error => crate::tools::ipython::ExecuteStatus::Error,
        crate::kernel::shared::ExecuteStatus::Aborted => {
            crate::tools::ipython::ExecuteStatus::Aborted
        }
    }
}

pub(crate) fn convert_execute_result(
    result: crate::kernel::shared::ExecuteResult,
) -> crate::tools::ipython::ExecuteResult {
    crate::tools::ipython::ExecuteResult {
        status: convert_status(result.status),
        stdout: result.stdout,
        stderr: result.stderr,
        stdout_cut: result.stdout_cut,
        stderr_cut: result.stderr_cut,
        result_cut: result.result_cut,
        cell: result.cell,
        background: result.detached.map(|detached| BackgroundCell {
            cell: detached.cell,
            waited_ms: detached.waited_ms,
            waiting: detached.waiting,
            steered: detached.reason == crate::kernel::shared::DetachReason::Steered,
            shown_stdout: detached.shown_stdout,
            shown_stderr: detached.shown_stderr,
        }),
        result: result.result,
        duration_ms: Some(result.duration_ms),
        background_output: result.background_output,
        background_output_cut: result.background_output_cut,
        error: result.error.map(|error| KernelErrorInfo {
            ename: error.ename,
            evalue: error.evalue,
            traceback: error.traceback,
        }),
        error_tail: result.error_tail,
        record_losses: result.record_losses,
        handle_tail: result.handle_tail,
        attachments: result
            .attachments
            .unwrap_or_default()
            .into_iter()
            .map(|attachment| KernelAttachment {
                mime_type: attachment.mime_type,
                data: attachment.data,
                duration_ms: attachment.duration_ms,
            })
            .collect(),
    }
}

/// The highest cell number the conversation shows: in an ipython result
/// (its cell, the cell it left in the background, the cell whose stop
/// restarted the kernel) or in the report of a cell that ended in the
/// background. A resumed session numbers its new cells after it.
#[must_use]
pub(crate) fn last_cell_shown(entries: &[uh_types::session::FileEntry]) -> Option<u64> {
    use uh_types::session::{AgentMessage, FileEntry};
    fn cells(details: Option<&serde_json::Value>) -> impl Iterator<Item = u64> + '_ {
        [
            details.and_then(|d| d.get("cell")),
            details.and_then(|d| d.pointer("/background/cell")),
            details.and_then(|d| d.pointer("/kernelRestart/cell")),
        ]
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_u64)
    }
    let report = super::messages::BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE;
    entries
        .iter()
        .flat_map(|entry| -> Vec<u64> {
            match entry {
                FileEntry::Message {
                    message: AgentMessage::ToolResult(result),
                    ..
                } if result.tool_name == "ipython" => cells(result.details.as_ref()).collect(),
                FileEntry::Message {
                    message: AgentMessage::Custom(custom),
                    ..
                } if custom.custom_type == report => cells(custom.details.as_ref()).collect(),
                FileEntry::CustomMessage { payload, .. } if payload.custom_type == report => {
                    cells(payload.details.as_ref()).collect()
                }
                _ => Vec::new(),
            }
        })
        .max()
}

/// Build the ipython tool options for a wired kernel provisioner.
#[must_use]
pub fn ipython_tool_options(provisioner: Arc<KernelProvisioner>) -> IpythonToolOptions {
    IpythonToolOptions {
        provisioner,
        ui: None,
    }
}
