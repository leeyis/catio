//! Task 2 contract tests: external MCP client over Streamable HTTP.
//!
//! Pure parse/encode functions are tested against raw fixtures (no network). One
//! integration test drives a real `McpClient::list_tools` against a local
//! loopback listener to prove the full request/parse chain — still no external
//! network.

use catio_lib::agent::ApiCredential;
use catio_lib::automation::mcp_client::{
    call_tool_body, initialize_body, list_tools_body, parse_call_tool, parse_tools_list, McpClient,
};
use catio_lib::automation::{McpAuth, McpConnection, McpTransport};

fn conn(url: &str) -> McpConnection {
    McpConnection {
        id: "m1".into(),
        name: "Filesystem".into(),
        transport: McpTransport::Http,
        url: url.into(),
        auth: McpAuth::None,
        credential: ApiCredential::from(String::new()),
        tool_allowlist: vec![],
        status: Default::default(),
        discovered_specs: vec![],
        discovered_tools: vec![],
        owner_id: "owner-a".into(),
    }
}

// ── request encoding ────────────────────────────────────────────────────────

#[test]
fn initialize_body_is_jsonrpc_with_protocol_version() {
    let v = initialize_body();
    assert_eq!(v["jsonrpc"], "2.0");
    assert_eq!(v["method"], "initialize");
    assert_eq!(v["params"]["protocolVersion"], "2025-03-26");
    assert!(v["params"]["clientInfo"]["name"].as_str().unwrap().len() > 0);
    assert!(v.get("id").is_some());
}

#[test]
fn list_tools_body_is_jsonrpc() {
    let v = list_tools_body();
    assert_eq!(v["jsonrpc"], "2.0");
    assert_eq!(v["method"], "tools/list");
}

#[test]
fn call_tool_body_includes_name_and_arguments() {
    let args = serde_json::json!({ "path": "/tmp/a" });
    let v = call_tool_body("read_file", &args);
    assert_eq!(v["method"], "tools/call");
    assert_eq!(v["params"]["name"], "read_file");
    assert_eq!(v["params"]["arguments"]["path"], "/tmp/a");
}

// ── response decoding (raw fixtures, no network) ────────────────────────────

#[test]
fn parses_tools_list_from_fixture() {
    let body = include_bytes!("fixtures/automation/mcp_list_tools.json");
    let tools = parse_tools_list(body).unwrap();
    assert_eq!(tools, vec!["read_file", "write_file", "list_directory"]);
}

#[test]
fn parses_call_tool_result_concatenating_text_content() {
    let body = include_bytes!("fixtures/automation/mcp_call_tool.json");
    let res = parse_call_tool(body).unwrap();
    assert!(res.content.contains("file.txt 2048 bytes"));
    assert!(res.content.contains("modified 2h ago"));
    assert!(!res.is_error);
}

#[test]
fn rejects_jsonrpc_error() {
    let body = include_bytes!("fixtures/automation/mcp_error.json");
    let err = parse_tools_list(body).unwrap_err();
    assert!(err.to_string().contains("Method not found"));
    let err2 = parse_call_tool(body).unwrap_err();
    assert!(err2.to_string().contains("Method not found"));
}

#[test]
fn rejects_response_without_tools_field() {
    let body = br#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
    assert!(parse_tools_list(body).is_err());
}

#[test]
fn rejects_non_json_body() {
    assert!(parse_tools_list(b"<html>oops</html>").is_err());
}

#[test]
fn parses_sse_wrapped_data_line() {
    // A server may respond `text/event-stream`; the data line holds the JSON-RPC
    // object. We tolerate it by extracting `data:` payloads.
    let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"ping\"}]}}\n\n";
    let tools = parse_tools_list(sse.as_bytes()).unwrap();
    assert_eq!(tools, vec!["ping"]);
}

// ── integration: full list_tools against a local loopback listener ──────────

#[path = "support/external_mcp.rs"]
mod external_mcp;

#[tokio::test]
async fn list_tools_round_trips_over_local_http() {
    let (url, server) = external_mcp::fixture(false).await;
    let client = McpClient::new(reqwest::Client::builder().no_proxy().build().unwrap());
    let specs = client.discover(&conn(&url)).await.unwrap();
    assert_eq!(specs[0].input_schema["required"][0], "path");
    assert_eq!(specs[0].name, "read_file");
    server.abort();
}

#[tokio::test]
async fn list_tools_sends_bearer_credential() {
    let (url, server) = external_mcp::fixture(true).await;
    let mut conn = conn(&url);
    conn.auth = McpAuth::Bearer;
    conn.credential = ApiCredential::from("sk-secret".to_string());
    let client = McpClient::new(reqwest::Client::builder().no_proxy().build().unwrap());
    assert_eq!(client.list_tools(&conn).await.unwrap(), vec!["read_file"]);
    server.abort();
}
