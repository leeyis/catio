//! Task 13 contract tests: McpRouter (external-MCP tools as ToolRouter).
//! One integration test drives a real HTTP round-trip against a loopback
//! JSON-RPC "MCP server" — no external network.

#[path = "support/external_mcp.rs"]
mod external_mcp;
use catio_lib::agent::engine::ToolRouter;
use catio_lib::agent::{ApiCredential, ToolResultStatus};
use catio_lib::automation::mcp_client::McpClient;
use catio_lib::automation::{AutomationStore, McpAuth, McpConnection, McpRouter, McpTransport};
use serde_json::json;
use std::sync::Arc;

fn mcp(id: &str, url: &str, tools: Vec<&str>, owner: &str) -> McpConnection {
    McpConnection {
        id: id.into(),
        name: id.into(),
        transport: McpTransport::Http,
        url: url.into(),
        auth: McpAuth::None,
        credential: ApiCredential::from(String::new()),
        tool_allowlist: vec![],
        status: Default::default(),
        discovered_specs: vec![],
        discovered_tools: tools.into_iter().map(String::from).collect(),
        owner_id: owner.into(),
    }
}

fn store_in(dir: &std::path::Path) -> Arc<AutomationStore> {
    let _ = std::fs::remove_dir_all(dir);
    Arc::new(AutomationStore::open(dir))
}

#[test]
fn tool_specs_include_configured_connections_tools() {
    let dir = std::env::temp_dir().join(format!("catio-mr-spec-{}", std::process::id()));
    let store = store_in(&dir);
    store
        .upsert_mcp(&mcp(
            "m1",
            "http://127.0.0.1:1/mcp",
            vec!["read_file", "write_file"],
            "owner-a",
        ))
        .unwrap();
    let client = Arc::new(McpClient::new(reqwest::Client::builder().no_proxy().build().unwrap()));
    let router = McpRouter::new(store.clone(), client);
    let specs = router.tool_specs_for("owner-a");
    let names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
    assert!(names.iter().any(|n| n.ends_with("_read_file")));
    assert!(names.iter().any(|n| n.ends_with("_write_file")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn scoped_router_only_exposes_allowed_connections() {
    let dir = std::env::temp_dir().join(format!("catio-mr-scope-{}", std::process::id()));
    let store = store_in(&dir);
    store
        .upsert_mcp(&mcp(
            "m1",
            "http://127.0.0.1:1/a",
            vec!["read_file"],
            "owner-a",
        ))
        .unwrap();
    store
        .upsert_mcp(&mcp(
            "m2",
            "http://127.0.0.1:1/b",
            vec!["github_api"],
            "owner-a",
        ))
        .unwrap();
    let client = Arc::new(McpClient::new(reqwest::Client::builder().no_proxy().build().unwrap()));
    let router = McpRouter::scoped(store.clone(), client, vec!["m1".into()]);
    let names: Vec<String> = router.tool_specs_for("owner-a").iter().map(|s| s.name.clone()).collect();
    assert!(names.iter().any(|n| n.ends_with("_read_file")));
    assert!(
        !names.iter().any(|n| n.ends_with("_github_api")),
        "scoped router leaked other connection tools"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dispatch_resolves_tool_to_owners_connection_and_calls_over_http() {
    let (url, handle) = external_mcp::fixture(false).await;
    let dir = std::env::temp_dir().join(format!("catio-mr-live-{}", std::process::id()));
    let store = store_in(&dir);
    store
        .upsert_mcp(&mcp("m1", &url, vec!["read_file"], "owner-a"))
        .unwrap();
    let client = Arc::new(McpClient::new(reqwest::Client::builder().no_proxy().build().unwrap()));
    let router = McpRouter::new(store.clone(), client);

    let result = router
        .dispatch("u1", "owner-a", &router.tool_specs_for("owner-a")[0].name, json!({ "path": "/a" }))
        .await
        .expect("dispatched");
    assert_eq!(result.status, ToolResultStatus::Succeeded);
    assert!(result.content.contains("hello"), "got: {}", result.content);
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dispatch_ignores_other_owners_connections() {
    let dir = std::env::temp_dir().join(format!("catio-mr-owner-{}", std::process::id()));
    let store = store_in(&dir);
    store
        .upsert_mcp(&mcp(
            "m1",
            "http://127.0.0.1:1/mcp",
            vec!["read_file"],
            "owner-a",
        ))
        .unwrap();
    let client = Arc::new(McpClient::new(reqwest::Client::builder().no_proxy().build().unwrap()));
    let router = McpRouter::new(store.clone(), client);
    // Owner B doesn't own m1 → no match → falls through.
    let result = router
        .dispatch("u1", "owner-b", "read_file", json!({}))
        .await;
    assert!(result.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unknown_tool_falls_through() {
    let dir = std::env::temp_dir().join(format!("catio-mr-unk-{}", std::process::id()));
    let store = store_in(&dir);
    store
        .upsert_mcp(&mcp(
            "m1",
            "http://127.0.0.1:1/mcp",
            vec!["read_file"],
            "owner-a",
        ))
        .unwrap();
    let client = Arc::new(McpClient::new(reqwest::Client::builder().no_proxy().build().unwrap()));
    let router = McpRouter::new(store.clone(), client);
    let result = router.dispatch("u1", "owner-a", "nope", json!({})).await;
    assert!(result.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn duplicate_remote_names_are_distinct_and_do_not_bypass_the_allowlist() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(AutomationStore::open(directory.path()));
    for id in ["a", "b"] {
        let mut connection = mcp(id, "http://localhost", vec!["same", "hidden"], "alice");
        connection.tool_allowlist = vec!["same".into()];
        store.upsert_mcp(&connection).unwrap();
    }
    let router = McpRouter::new(store, Arc::new(McpClient::new(reqwest::Client::new())));
    let specs = router.tool_specs_for("alice");
    assert_eq!(specs.len(), 2);
    assert_ne!(specs[0].name, specs[1].name);
    assert!(router.tool_specs_for("bob").is_empty());
}
