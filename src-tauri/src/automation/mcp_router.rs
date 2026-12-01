//! External-MCP tools as a `ToolRouter`: the built-in Catio Agent can call the
//! tools of configured MCP connections.
//!
//! The router is *live* — every `tool_specs`/`dispatch` reads the store, so
//! adding/removing MCP connections (or re-testing a connection and refreshing
//! its discovered tools) is reflected on the next turn without restarting.
//!
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::agent::engine::ToolRouter;
use crate::agent::types::{ToolResult, ToolResultStatus, ToolSpec};

use super::mcp_client::McpClient;
use super::repo::AutomationStore;

pub struct McpRouter {
    repo: Arc<AutomationStore>,
    client: Arc<McpClient>,
    /// Optional connection-id allowlist; `None` = all of the owner's
    /// connections. Used for task-scoped prompt runs.
    ids: Option<Vec<String>>,
}

impl McpRouter {
    pub fn new(repo: Arc<AutomationStore>, client: Arc<McpClient>) -> Self {
        Self {
            repo,
            client,
            ids: None,
        }
    }

    /// Router restricted to a fixed set of connection ids (scheduled task).
    pub fn scoped(repo: Arc<AutomationStore>, client: Arc<McpClient>, ids: Vec<String>) -> Self {
        Self {
            repo,
            client,
            ids: Some(ids),
        }
    }

    fn allowed_connections(&self, owner: &str) -> Vec<crate::automation::McpConnection> {
        let allow_ids = self.ids.clone();
        self.repo
            .list_mcps(owner)
            .into_iter()
            .filter(|m| allow_ids.as_ref().is_none_or(|ids| ids.contains(&m.id)))
            .collect()
    }
}

fn advertised(conn: &super::McpConnection, tool: &str) -> String {
    let identity = serde_json::to_vec(&(&conn.id, &conn.url, &conn.auth, tool)).unwrap_or_default();
    let hash = ring::digest::digest(&ring::digest::SHA256, &identity);
    let prefix = hash.as_ref()[..8].iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let label = tool.chars().take(40).map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' { ch } else { '_' }).collect::<String>();
    format!("mcp_{prefix}_{label}")
}

fn allowed(conn: &super::McpConnection, name: &str) -> bool {
    conn.tool_allowlist.is_empty() || conn.tool_allowlist.iter().any(|listed| listed == name)
}

#[async_trait]
impl ToolRouter for McpRouter {
    fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tool_specs_for("local")
    }

    fn destination(&self, owner: &str, name: &str) -> Option<String> {
        self.allowed_connections(owner).into_iter().find_map(|conn| {
            let original = conn.discovered_tools.iter().find(|tool| allowed(&conn, tool) && advertised(&conn, tool) == name)?;
            let origin = reqwest::Url::parse(&conn.url).ok()?.origin().ascii_serialization();
            Some(format!("{} · {} · {}", conn.name, origin, original))
        })
    }

    fn tool_specs_for(&self, owner: &str) -> Vec<ToolSpec> {
        let mut specs = Vec::new();
        for conn in self.allowed_connections(owner) {
            for name in conn.discovered_tools.iter().filter(|name| allowed(&conn, name)) {
                let discovered = conn.discovered_specs.iter().find(|tool| tool.name == *name);
                specs.push(ToolSpec { name: advertised(&conn, name), description: format!("{} / {}: {}", conn.name, name, discovered.map(|tool| tool.description.as_str()).unwrap_or("external tool")), input_schema: discovered.map(|tool| tool.input_schema.clone()).unwrap_or_else(|| serde_json::json!({ "type":"object" })) });
            }
        }
        specs
    }

    async fn dispatch(
        &self,
        tool_use_id: &str,
        owner_id: &str,
        name: &str,
        input: Value,
    ) -> Option<ToolResult> {
        let (mut conn, remote) = self.allowed_connections(owner_id).into_iter().find_map(|conn| {
            let remote = conn.discovered_tools.iter().find(|tool| allowed(&conn, tool) && advertised(&conn, tool) == name)?.clone();
            Some((conn, remote))
        })?;
        if conn.auth != super::McpAuth::None {
            let Some(key) = self.repo.mcp_credential_for(&conn) else {
                return Some(ToolResult { tool_use_id: tool_use_id.into(), content: "MCP credential not set for this endpoint".into(), status: ToolResultStatus::Failed });
            };
            conn.credential = key;
        }
        match self.client.call_tool(&conn, &remote, &input).await {
            Ok(result) => Some(ToolResult {
                tool_use_id: tool_use_id.to_string(),
                content: if result.content.trim().is_empty() {
                    if result.is_error {
                        "mcp tool returned an error (no content)".to_string()
                    } else {
                        "mcp tool returned empty".to_string()
                    }
                } else {
                    result.content
                },
                status: if result.is_error {
                    ToolResultStatus::Failed
                } else {
                    ToolResultStatus::Succeeded
                },
            }),
            Err(e) => Some(ToolResult {
                tool_use_id: tool_use_id.to_string(),
                content: format!("mcp tool failed: {e}"),
                status: ToolResultStatus::Failed,
            }),
        }
    }
}
