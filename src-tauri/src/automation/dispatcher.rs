//! Production `TaskDispatcher`: drives a fired scheduled task to completion.
//!
//! - `shell` tasks execute the script on the target's **live SSH session**
//!   (`SessionManager` — the session is already authenticated, so no secret
//!   ever touches the store or task payload). If the target isn't connected the
//!   run is recorded as failed.
//! - `prompt` tasks assemble a `StartTurnRequest` (rendered skills + unattended
//!   policy + the session provider config) and run it through `AgentRuntime`,
//!   recording the outcome into prompt history.
//!
//! Every run writes a `TaskRunInfo` into a shared results map the frontend
//! reads to show "last run" state per task.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use parking_lot::{Mutex, RwLock};

use crate::agent::runtime::AgentRuntime;
use crate::agent::types::{
    ActorContext, AgentError, AgentMessage, AgentRole, ContentBlock, ExecutionMode, ProviderConfig,
    StartTurnRequest, UnattendedPolicy,
};
use crate::agent::AgentEventSink;
use crate::ssh::manager::SessionManager;
use crate::ssh::exec::run_with_receipt;

use super::history::{PromptHistoryEntry, PromptHistoryStore, PromptOutcome, PromptSource};
use super::mcp_client::McpClient;
use super::mcp_router::McpRouter;
use super::prompt::build_user_prompt;
use super::repo::AutomationStore;
use super::scheduler::TaskDispatcher;
use super::types::{AutomationError, ScheduledTask, TaskKind, TaskPolicy};

/// Result of one fired run, surfaced to the frontend task list.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRunInfo {
    pub task_id: String,
    pub status: TaskRunStatus,
    /// Output summary or error message.
    pub summary: String,
    pub at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskRunStatus {
    Success,
    Failed,
    Unknown,
    Running,
}

/// Supplies the provider config for prompt tasks. Desktop keeps one in session
/// memory (set by the frontend); server mode would scope per owner.
#[async_trait]
pub trait ProviderConfigSource: Send + Sync {
    async fn current(&self) -> Option<ProviderConfig>;
}

/// Session-memory provider source; the frontend pushes it via a command.
#[derive(Default)]
pub struct SessionProviderConfig {
    current: RwLock<Option<ProviderConfig>>,
}

impl SessionProviderConfig {
    pub fn set(&self, config: ProviderConfig) {
        *self.current.write() = Some(config);
    }
}

#[async_trait]
impl ProviderConfigSource for SessionProviderConfig {
    async fn current(&self) -> Option<ProviderConfig> {
        self.current.read().clone()
    }
}

/// Shared "last run" results keyed by task id.
pub type TaskResults = Arc<RwLock<HashMap<String, TaskRunInfo>>>;

/// Live-run callback (e.g. emits a Tauri event so the frontend sees a task run
/// immediately instead of waiting for polling).
pub type RunNotifier = Arc<dyn Fn(&TaskRunInfo) + Send + Sync>;

pub struct AutomationDispatcher {
    repo: Arc<AutomationStore>,
    sessions: Arc<SessionManager>,
    runtime: Arc<AgentRuntime>,
    history: Arc<PromptHistoryStore>,
    provider: Arc<dyn ProviderConfigSource>,
    results: TaskResults,
    mcp: Arc<McpClient>,
    on_run: Option<RunNotifier>,
}

impl AutomationDispatcher {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo: Arc<AutomationStore>,
        sessions: Arc<SessionManager>,
        runtime: Arc<AgentRuntime>,
        history: Arc<PromptHistoryStore>,
        provider: Arc<dyn ProviderConfigSource>,
        results: TaskResults,
        mcp: Arc<McpClient>,
    ) -> Self {
        Self {
            repo,
            sessions,
            runtime,
            history,
            provider,
            results,
            mcp,
            on_run: None,
        }
    }

    /// Attach a notifier invoked on every recorded run.
    pub fn with_on_run(mut self, on_run: RunNotifier) -> Self {
        self.on_run = Some(on_run);
        self
    }

    fn record(&self, task_id: &str, status: TaskRunStatus, summary: String) {
        let info = TaskRunInfo {
            task_id: task_id.to_string(),
            status,
            summary,
            at: Utc::now().to_rfc3339(),
        };
        if status != TaskRunStatus::Running { let _ = self.repo.runs.finish(&info); }
        self.results
            .write()
            .insert(task_id.to_string(), info.clone());
        if let Some(notify) = &self.on_run {
            notify(&info);
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

#[async_trait]
impl TaskDispatcher for AutomationDispatcher {
    async fn dispatch(&self, task: &ScheduledTask) -> Result<(), AutomationError> {
        match task.kind {
            TaskKind::Shell => self.run_shell(task).await,
            TaskKind::Prompt => self.run_prompt(task).await,
        }
    }
}

impl AutomationDispatcher {
    async fn run_shell(&self, task: &ScheduledTask) -> Result<(), AutomationError> {
        let target = task.target_ref.clone().unwrap_or_default();
        if target.is_empty() {
            self.record(&task.id, TaskRunStatus::Failed, "任务未指定目标连接".into());
            return Ok(());
        }
        let session = match self.sessions.get(&target).await {
            Some(s) => s,
            None => {
                self.record(
                    &task.id,
                    TaskRunStatus::Failed,
                    "目标未连接（请先在 Catio 中连接该主机）".into(),
                );
                return Ok(());
            }
        };
        let script = task.script.clone().unwrap_or_default();
        self.record(&task.id, TaskRunStatus::Running, "正在执行…".into());
        match run_with_receipt(&session, &script, std::time::Duration::from_secs(120)).await {
            Ok(receipt) => {
                let (status, summary) = match receipt.exit_code {
                    Some(0) => (TaskRunStatus::Success, "exit 0".into()),
                    Some(code) => (TaskRunStatus::Failed, format!("exit {code}")),
                    None => (TaskRunStatus::Unknown, "未收到退出码，请检查目标后再运行".into()),
                };
                self.record(&task.id, status, summary);
            }
            Err(_) => self.record(&task.id, TaskRunStatus::Unknown, "未取得执行回执，请检查目标".into()),
        }
        Ok(())
    }

    async fn run_prompt(&self, task: &ScheduledTask) -> Result<(), AutomationError> {
        if !task.mcp_ids.is_empty() {
            self.record(&task.id, TaskRunStatus::Failed, "指定的 MCP 工具需要交互审批，未运行".into());
            return Ok(());
        }
        let Some(provider) = self.provider.current().await else {
            self.record(
                &task.id,
                TaskRunStatus::Failed,
                "未配置 AI Provider（请在设置中配置模型）".into(),
            );
            return Ok(());
        };

        let target = task.target_ref.as_deref().unwrap_or("");
        let Some(skills) = task.skill_ids.iter().map(|id| self.repo.selected_skill(&task.owner_id, target, id)).collect::<Option<Vec<_>>>() else {
            self.record(&task.id, TaskRunStatus::Failed, "引用的技能版本不可用于此目标".into());
            return Ok(());
        };
        let ctx = super::prompt::target_context(&self.sessions, target).await;
        let user_prompt = build_user_prompt(task, &skills, &ctx);

        let request = StartTurnRequest {
            conversation_id: format!("task-{}", task.id),
            messages: vec![AgentMessage {
                role: AgentRole::User,
                content: vec![ContentBlock::Text { text: user_prompt }],
            }],
            system_prompt: "Unattended text analysis only. No terminal, search or MCP tools are available. Do not claim to have executed or observed external work.".into(),
            terminal_context: String::new(),
            target_ref: task.target_ref.clone().unwrap_or_default(),
            provider,
            execution_mode: ExecutionMode::Manual,
            single_line_commands: true,
            round_cap: 5,
        };
        let unattended = match task.policy {
            TaskPolicy::Reject => Some(UnattendedPolicy::RejectSensitive),
            TaskPolicy::Whitelist => Some(UnattendedPolicy::Whitelist {
                commands: task.whitelist.clone(),
            }),
            TaskPolicy::Auto => Some(UnattendedPolicy::Auto),
        };
        let actor = ActorContext {
            owner_id: task.owner_id.clone(),
        };
        let (done, finished) = tokio::sync::oneshot::channel();
        let sink = HistoryCollectingSink::new(self.history.clone(), done, task.clone());
        // Scope the turn's external-MCP tools to the task's chosen connections.
        let mcp_router: Option<Arc<dyn crate::agent::engine::ToolRouter>> =
            if task.mcp_ids.is_empty() {
                None
            } else {
                Some(Arc::new(McpRouter::scoped(
                    self.repo.clone(),
                    self.mcp.clone(),
                    task.mcp_ids.clone(),
                )))
            };
        if let Err(e) = self
            .runtime
            .start_turn_with_router(actor, request, Arc::new(sink), unattended, mcp_router)
            .await
        {
            self.record(&task.id, TaskRunStatus::Failed, format!("启动失败: {e}"));
        } else {
            let (status, summary) = finished.await.unwrap_or((TaskRunStatus::Unknown, "未取得执行回执".to_string()));
            self.record(&task.id, status, summary);
        }
        Ok(())
    }
}

/// Collects a prompt turn's terminal outcome, writes prompt history and the
/// task's last-run result on drop.
struct HistoryCollectingSink {
    history: Arc<PromptHistoryStore>,
    done: Option<tokio::sync::oneshot::Sender<(TaskRunStatus, String)>>,
    task: ScheduledTask,
    outcome: Mutex<PromptOutcome>,
}

impl HistoryCollectingSink {
    fn new(history: Arc<PromptHistoryStore>, done: tokio::sync::oneshot::Sender<(TaskRunStatus, String)>, task: ScheduledTask) -> Self {
        Self {
            history,
            done: Some(done),
            task,
            outcome: Mutex::new(PromptOutcome::OutcomeUnknown),
        }
    }
}

#[async_trait]
impl AgentEventSink for HistoryCollectingSink {
    async fn emit(
        &self,
        _envelope: crate::agent::types::AgentEventEnvelope,
    ) -> Result<(), AgentError> {
        use crate::agent::types::AgentEvent;
        match &_envelope.event {
            AgentEvent::TurnFinished => *self.outcome.lock() = PromptOutcome::Completed,
            AgentEvent::TurnCancelled => *self.outcome.lock() = PromptOutcome::Cancelled,
            AgentEvent::TurnFailed { .. } => *self.outcome.lock() = PromptOutcome::Failed,
            _ => {}
        }
        Ok(())
    }
}

impl Drop for HistoryCollectingSink {
    fn drop(&mut self) {
        let outcome = self.outcome.lock().clone();
        let entry = PromptHistoryEntry {
            id: format!(
                "ph-{}-{}",
                self.task.id,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            ),
            kind: "prompt".into(),
            source: PromptSource::Task,
            turn_id: self.task.id.clone(),
            target: self.task.target_ref.clone().unwrap_or_default(),
            text: truncate(&self.task.prompt.clone().unwrap_or_default(), 120),
            outcome: outcome.clone(),
            when: Utc::now().to_rfc3339(),
            dur: String::new(),
            owner_id: self.task.owner_id.clone(),
        };
        let _ = self.history.push(entry);

        let (status, summary) = match outcome {
            PromptOutcome::Completed => (TaskRunStatus::Success, "已完成".to_string()),
            PromptOutcome::Failed => (TaskRunStatus::Failed, "失败".to_string()),
            PromptOutcome::Cancelled => (TaskRunStatus::Failed, "已取消".to_string()),
            PromptOutcome::OutcomeUnknown => (TaskRunStatus::Unknown, "结果未知".to_string()),
        };
        if let Some(done) = self.done.take() { let _ = done.send((status, summary)); }
    }
}
