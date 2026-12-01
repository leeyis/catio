//! External MCP client — the Agent calls third-party MCP servers as a *client*.
//!
//! Protocol: MCP Streamable HTTP (one POST endpoint), JSON-RPC 2.0, protocol
//! version `2025-03-26`. The server may answer with a single JSON object or a
//! `text/event-stream`; we tolerate both by extracting `data:` payloads.
//!
//! Encode/decode are pure functions so the whole contract is testable against
//! raw fixtures without touching the network. The async `McpClient` is a thin
//! `reqwest` wrapper on top.

use crate::agent::types::ToolSpec;
use super::types::{McpAuth, McpConnection, McpTransport};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{json, Value};

/// Protocol version we speak. Mirrors the server-side `mcp::http` default.
const PROTOCOL_VERSION: &str = "2025-03-26";

/// A single `tools/call` result, normalized to text content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolResult {
    /// Concatenated text content blocks.
    pub content: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpError {
    #[error("mcp auth failed")]
    Auth,
    #[error("mcp http error: {0}")]
    Http(u16),
    #[error("mcp protocol error: {0}")]
    Protocol(String),
    #[error("mcp network error: {0}")]
    Network(String),
}

// ── request encoding (pure) ─────────────────────────────────────────────────

pub fn initialize_body() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "catio", "version": env!("CARGO_PKG_VERSION") }
        }
    })
}

pub fn list_tools_body() -> Value {
    json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} })
}

pub fn call_tool_body(name: &str, args: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": name, "arguments": args }
    })
}

// ── response decoding (pure) ────────────────────────────────────────────────

/// Parse the `result` of a JSON-RPC response, tolerating an SSE wrapper.
/// Returns a protocol error when the server answered with a JSON-RPC error.
fn extract_result(body: &[u8]) -> Result<Value, McpError> {
    let text = String::from_utf8_lossy(body);
    let text = if !text.trim_start().starts_with('{') {
        // text/event-stream: take the first `data:` payload as the JSON-RPC object.
        text.lines()
            .find(|l| l.trim_start().starts_with("data:"))
            .map(|l| {
                l.trim_start()
                    .trim_start_matches("data:")
                    .trim()
                    .to_string()
            })
            .ok_or_else(|| McpError::Protocol("no data: line in SSE response".into()))?
    } else {
        text.to_string()
    };
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| McpError::Protocol(format!("invalid JSON: {e}")))?;
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown jsonrpc error");
        return Err(McpError::Protocol(msg.into()));
    }
    v.get("result")
        .cloned()
        .ok_or_else(|| McpError::Protocol("response missing result".into()))
}

/// Parse a `tools/list` response into tool names.
pub fn parse_tools_list(body: &[u8]) -> Result<Vec<String>, McpError> {
    let result = extract_result(body)?;
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| McpError::Protocol("tools/list result missing tools array".into()))?;
    let mut names = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| McpError::Protocol("tool missing name".into()))?;
        names.push(name.to_string());
    }
    Ok(names)
}

/// Parse a `tools/call` response into normalized text content.
pub fn parse_call_tool(body: &[u8]) -> Result<McpToolResult, McpError> {
    let result = extract_result(body)?;
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut content = String::new();
    if let Some(blocks) = result.get("content").and_then(Value::as_array) {
        for block in blocks {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                content.push_str(text);
            }
        }
    }
    Ok(McpToolResult { content, is_error })
}

// ── async client ────────────────────────────────────────────────────────────

pub struct McpClient {
    http: reqwest::Client,
}

impl McpClient {
    pub fn new(http: reqwest::Client) -> Self { Self { http } }

    async fn post(&self, conn: &McpConnection, message: Value, session: Option<&str>) -> Result<(Value, Option<String>), McpError> {
        if conn.transport != McpTransport::Http { return Err(McpError::Protocol("unsupported transport".into())); }
        let mut post = self.http.post(&conn.url).headers(build_headers(conn)?).timeout(std::time::Duration::from_secs(8)).json(&message);
        if let Some(id) = session { post = post.header("Mcp-Session-Id", id); }
        let mut response = post.send().await.map_err(|_| McpError::Network("request interrupted".into()))?;
        let status = response.status();
        if !status.is_success() { return Err(if matches!(status.as_u16(), 401 | 403) { McpError::Auth } else { McpError::Http(status.as_u16()) }); }
        let session_id = response.headers().get("Mcp-Session-Id").map(|value| value.to_str().map(str::to_owned)).transpose().map_err(|_| McpError::Protocol("invalid session header".into()))?;
        let Some(expected) = message.get("id") else {
            if status.as_u16() != 202 { return Err(McpError::Protocol("notification was not acknowledged".into())); }
            return Ok((Value::Null, session_id));
        };
        let sse = response.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()).is_some_and(|value| value.starts_with("text/event-stream"));
        let mut body = Vec::new();
        let mut consumed = 0;
        let mut scanned = 0;
        while let Some(chunk) = response.chunk().await.map_err(|_| McpError::Network("response interrupted".into()))? {
            if body.len() + chunk.len() > 1024 * 1024 { return Err(McpError::Protocol("response too large".into())); }
            body.extend_from_slice(&chunk);
            if sse {
                while let Some(relative) = body[scanned..].iter().position(|byte| *byte == b'\n') {
                    let end = scanned + relative;
                    if body[consumed..end].is_empty() || body[consumed..end] == [b'\r'] {
                        let event = String::from_utf8_lossy(&body[..scanned]);
                        let data = event.lines().filter_map(|line| line.strip_prefix("data:")).collect::<Vec<_>>().join("\n");
                        if let Ok(value) = serde_json::from_str::<Value>(&data) {
                            if value.get("id") == Some(expected) { return rpc_result(value).map(|value| (value, session_id)); }
                        }
                        body.drain(..=end); consumed = 0; scanned = 0;
                    } else { scanned = end + 1; consumed = scanned; }
                }
                scanned = body.len();
            }
        }
        let value: Value = serde_json::from_slice(&body).map_err(|_| McpError::Protocol("invalid JSON-RPC response".into()))?;
        if value.get("id") != Some(expected) { return Err(McpError::Protocol("response id mismatch".into())); }
        rpc_result(value).map(|value| (value, session_id))
    }

    async fn initialize(&self, conn: &McpConnection) -> Result<Option<String>, McpError> {
        let (result, id) = self.post(conn, initialize_body(), None).await?;
        if result.get("protocolVersion").and_then(Value::as_str) != Some(PROTOCOL_VERSION) {
            self.close(conn, id.as_deref()).await;
            return Err(McpError::Protocol("unsupported protocol version".into()));
        }
        if let Err(error) = self.post(conn, json!({"jsonrpc":"2.0","method":"notifications/initialized"}), id.as_deref()).await {
            self.close(conn, id.as_deref()).await; return Err(error);
        }
        Ok(id)
    }

    async fn close(&self, conn: &McpConnection, session: Option<&str>) {
        if let (Some(id), Ok(headers)) = (session, build_headers(conn)) {
            let _ = self.http.delete(&conn.url).headers(headers).header("Mcp-Session-Id", id).timeout(std::time::Duration::from_secs(2)).send().await;
        }
    }

    pub async fn discover(&self, conn: &McpConnection) -> Result<Vec<ToolSpec>, McpError> {
        let session = self.initialize(conn).await?;
        let result = async {
            let mut specs = Vec::new(); let mut message = list_tools_body();
            let mut cursors = std::collections::HashSet::new();
            for page in 0..16 {
                message["id"] = json!(2 + page);
                let (result, _) = self.post(conn, message.clone(), session.as_deref()).await?;
                for tool in result["tools"].as_array().ok_or_else(|| McpError::Protocol("missing tools".into()))? {
                    let name = tool["name"].as_str().filter(|value| !value.is_empty() && value.len() <= 128).ok_or_else(|| McpError::Protocol("invalid tool name".into()))?;
                    if !tool["inputSchema"].is_object() || specs.len() >= 256 || specs.iter().any(|spec: &ToolSpec| spec.name == name) { return Err(McpError::Protocol("invalid or duplicate tool schema".into())); }
                    specs.push(ToolSpec { name: name.into(), description: tool["description"].as_str().unwrap_or("").chars().take(512).collect(), input_schema: tool["inputSchema"].clone() });
                }
                match result.get("nextCursor").and_then(Value::as_str) {
                    None | Some("") => return Ok(specs),
                    Some(cursor) if cursors.insert(cursor.to_string()) => message["params"]["cursor"] = json!(cursor),
                    _ => break,
                }
            }
            Err(McpError::Protocol("discovery pagination limit".into()))
        }.await;
        self.close(conn, session.as_deref()).await;
        result
    }

    pub async fn list_tools(&self, conn: &McpConnection) -> Result<Vec<String>, McpError> {
        Ok(self.discover(conn).await?.into_iter().map(|spec| spec.name).collect())
    }

    pub async fn call_tool(&self, conn: &McpConnection, name: &str, args: &Value) -> Result<McpToolResult, McpError> {
        let session = self.initialize(conn).await?;
        let result = self.post(conn, call_tool_body(name, args), session.as_deref()).await;
        self.close(conn, session.as_deref()).await;
        let (result, _) = result?;
        parse_call_tool(&serde_json::to_vec(&json!({"result":result})).unwrap_or_default())
    }
}

fn rpc_result(value: Value) -> Result<Value, McpError> {
    if value.get("jsonrpc") != Some(&json!("2.0")) || value.get("error").is_some() { return Err(McpError::Protocol("server returned a JSON-RPC error".into())); }
    value.get("result").cloned().ok_or_else(|| McpError::Protocol("missing result".into()))
}

fn build_headers(conn: &McpConnection) -> Result<HeaderMap, McpError> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    match conn.auth {
        McpAuth::None => {}
        McpAuth::Bearer => {
            if conn.credential.expose().is_empty() {
                return Err(McpError::Auth);
            }
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {}", conn.credential.expose()))
                    .map_err(|e| McpError::Network(e.to_string()))?,
            );
        }
        McpAuth::Header => {
            if conn.credential.expose().is_empty() {
                return Err(McpError::Auth);
            }
            // ponytail: P0 pins the header name to X-API-Key; add a per-connection
            // header-name field if a server needs a different one.
            headers.insert(
                "x-api-key",
                HeaderValue::from_str(conn.credential.expose())
                    .map_err(|e| McpError::Network(e.to_string()))?,
            );
        }
    }
    Ok(headers)
}
