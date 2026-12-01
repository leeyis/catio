//! Client bridge port: approval decisions and tool execution are brokered
//! through this seam so the engine never touches UI or transport directly.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::agent::types::{
    AgentError, ApprovalDecision, ClientTurnResponse, ExpectedResponse, ToolExecutionOutcome,
    ToolExecutionStatus,
};

/// Broker for human decisions and client `ToolHost` outcomes.
#[async_trait]
pub trait ClientBridge: Send + Sync {
    /// Injected only by the desktop runtime; never read from model/client arguments.
    fn local_files(&self) -> Option<Arc<super::local_files::FileSession>> {
        None
    }
    async fn request_approval(
        &self,
        tool_use_id: &str,
        reason: &str,
    ) -> Result<ApprovalDecision, AgentError>;

    async fn execute_tool(
        &self,
        tool_use_id: &str,
        target: &str,
        input: Value,
    ) -> Result<ToolExecutionOutcome, AgentError>;
}

/// Bridge that never executes; used where a turn has no tool path.
pub struct NoopBridge;

#[async_trait]
impl ClientBridge for NoopBridge {
    async fn request_approval(
        &self,
        _tool_use_id: &str,
        _reason: &str,
    ) -> Result<ApprovalDecision, AgentError> {
        Ok(ApprovalDecision::Allow)
    }

    async fn execute_tool(
        &self,
        _tool_use_id: &str,
        _target: &str,
        _input: Value,
    ) -> Result<ToolExecutionOutcome, AgentError> {
        Err(AgentError::Internal(
            "noop bridge cannot execute tools".into(),
        ))
    }
}

/// Default bridge timeout: no human approval can reasonably wait forever.
const DEFAULT_BRIDGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Production bridge for an active Turn: waits on the `AgentRuntime` response
/// channel and honours the cancel token.
///
/// Timeout policy (per the design):
/// - before dispatch (approval): timeout fails CLOSED as `ApprovalTimeout`
///   (the engine marks the tool Blocked and never executes it);
/// - after dispatch (tool result): timeout is `ToolBridgeTimeout` — the
///   dispatch already happened, so the engine reports `OutcomeUnknown`.
pub struct RuntimeBridge {
    background_ssh: Option<Arc<crate::ssh::manager::SessionManager>>,
    local_files: Option<Arc<super::local_files::FileSession>>,
    receiver: Arc<Mutex<mpsc::UnboundedReceiver<ClientTurnResponse>>>,
    cancel_token: CancellationToken,
    timeout: std::time::Duration,
}

impl RuntimeBridge {
    pub(crate) fn with_background_ssh(
        mut self,
        sessions: Option<Arc<crate::ssh::manager::SessionManager>>,
    ) -> Self {
        self.background_ssh = sessions;
        self
    }

    async fn run_in_background(
        &self,
        session_id: &str,
        target: &str,
        input: &Value,
    ) -> ToolExecutionOutcome {
        use crate::ssh::exec::{command_receipt, open_agent_channel};
        use ToolExecutionStatus::{Blocked, Failed, OutcomeUnknown, Succeeded};
        let blocked = || ToolExecutionOutcome {
            status: Blocked,
            content:
                "The authorized SSH terminal is unavailable. The new command was not executed."
                    .into(),
        };
        let (Some(sessions), Some(command)) = (
            &self.background_ssh,
            input.get("command").and_then(Value::as_str),
        ) else {
            return blocked();
        };
        if self.cancel_token.is_cancelled() {
            return blocked();
        }
        let Ok(mut channel) = open_agent_channel(sessions, session_id, target).await else {
            return blocked();
        };
        let Ok(receipt) =
            command_receipt(&mut channel, command, self.timeout, &self.cancel_token).await
        else {
            return ToolExecutionOutcome {
                status: OutcomeUnknown,
                content: "No verified background execution receipt. Do not retry automatically."
                    .into(),
            };
        };
        let (capture, status) = match (receipt.timed_out, receipt.exit_code) {
            (true, _) => ("timeout", OutcomeUnknown),
            (false, None) => ("closed", OutcomeUnknown),
            (false, Some(0)) => ("completed", Succeeded),
            (false, Some(_)) => ("completed", Failed),
        };
        let output = [receipt.stdout, receipt.stderr]
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        ToolExecutionOutcome { status, content: serde_json::json!({ "captureStatus": capture, "exitCode": receipt.exit_code, "output": output, "truncated": receipt.truncated, "execution": "background" }).to_string() }
    }
    pub fn with_local_files(mut self, files: Option<Arc<super::local_files::FileSession>>) -> Self {
        self.local_files = files;
        self
    }
    pub fn new(
        receiver: mpsc::UnboundedReceiver<ClientTurnResponse>,
        cancel_token: CancellationToken,
    ) -> Self {
        Self::with_timeout(receiver, cancel_token, DEFAULT_BRIDGE_TIMEOUT)
    }

    /// Test seam: injects a short timeout so timeout behaviour is deterministic
    /// without real sleeps.
    pub fn with_timeout(
        receiver: mpsc::UnboundedReceiver<ClientTurnResponse>,
        cancel_token: CancellationToken,
        timeout: std::time::Duration,
    ) -> Self {
        Self {
            background_ssh: None,
            local_files: None,
            receiver: Arc::new(Mutex::new(receiver)),
            cancel_token,
            timeout,
        }
    }

    async fn recv_matching(
        &self,
        expected: &ExpectedResponse,
    ) -> Result<ClientTurnResponse, AgentError> {
        loop {
            let response = self
                .receiver
                .lock()
                .await
                .recv()
                .await
                .ok_or(AgentError::TurnNotFound)?;
            if expected.matches(&response) {
                return Ok(response);
            }
            // Defensive: a mismatched response was already rejected by
            // `AgentRuntime::respond`; skip anything unexpected.
        }
    }
}

#[async_trait]
impl ClientBridge for RuntimeBridge {
    fn local_files(&self) -> Option<Arc<super::local_files::FileSession>> {
        self.local_files.clone()
    }
    async fn request_approval(
        &self,
        tool_use_id: &str,
        _reason: &str,
    ) -> Result<ApprovalDecision, AgentError> {
        let expected = ExpectedResponse::Approval {
            tool_use_id: tool_use_id.to_string(),
        };
        let wait = self.recv_matching(&expected);
        tokio::pin!(wait);
        tokio::select! {
            response = &mut wait => match response? {
                ClientTurnResponse::ApprovalDecision { decision, .. } => Ok(decision),
                _ => Err(AgentError::TurnStateConflict("wrong response kind".into())),
            },
            _ = self.cancel_token.cancelled() => Err(AgentError::TurnCancelled),
            _ = tokio::time::sleep(self.timeout) => {
                // Fail-closed BEFORE dispatch: never execute without a decision.
                Err(AgentError::ApprovalTimeout)
            }
        }
    }

    async fn execute_tool(
        &self,
        tool_use_id: &str,
        target: &str,
        input: Value,
    ) -> Result<ToolExecutionOutcome, AgentError> {
        let expected = ExpectedResponse::ToolResult {
            tool_use_id: tool_use_id.to_string(),
        };
        let wait = self.recv_matching(&expected);
        tokio::pin!(wait);
        tokio::select! {
            response = &mut wait => match response? {
                ClientTurnResponse::ToolExecutionResult { outcome, .. } => Ok(outcome),
                ClientTurnResponse::RunInBackground { session_id, .. } => Ok(self.run_in_background(&session_id, target, &input).await),
                _ => Err(AgentError::TurnStateConflict("wrong response kind".into())),
            },
            // The dispatch already happened; cancellation cannot prove the
            // target stopped, so the outcome stays unknown.
            _ = self.cancel_token.cancelled() => Ok(ToolExecutionOutcome {
                content: "cancelled; outcome unknown".into(),
                status: ToolExecutionStatus::OutcomeUnknown,
            }),
            _ = tokio::time::sleep(self.timeout) => {
                // Dispatch already happened; the engine reports OutcomeUnknown.
                Err(AgentError::ToolBridgeTimeout)
            }
        }
    }
}
