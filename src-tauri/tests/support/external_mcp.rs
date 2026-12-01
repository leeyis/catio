use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};

pub async fn fixture(bearer: bool) -> (String, tokio::task::JoinHandle<()>) {
    async fn serve(
        State(bearer): State<bool>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        if bearer
            && headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                != Some("Bearer sk-secret")
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        if !bearer && headers.contains_key("authorization") {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if !headers
            .get("accept")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .contains("text/event-stream")
        {
            return StatusCode::NOT_ACCEPTABLE.into_response();
        }
        let method = body["method"].as_str().unwrap_or("");
        if method != "initialize"
            && headers
                .get("mcp-session-id")
                .and_then(|value| value.to_str().ok())
                != Some("fixture-session")
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        let result = match method {
            "initialize" => return ([("mcp-session-id", "fixture-session")], Json(json!({"jsonrpc":"2.0","id":body["id"],"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}))).into_response(),
            "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
            "tools/list" if body["params"]["cursor"].is_null() => json!({"tools":[],"nextCursor":"more"}),
            "tools/list" if body["params"]["cursor"] == "more" => json!({"tools":[{"name":"read_file","description":"Fixture","inputSchema":{"type":"object","required":["path"],"properties":{"path":{"type":"string"}}}}]}),
            "tools/call" if body["params"]["name"] == "read_file" && body["params"]["arguments"]["path"] == "/a" => {
                let value = json!({"jsonrpc":"2.0","id":body["id"],"result":{"content":[{"type":"text","text":"hello"}]}});
                return ([("content-type","text/event-stream")],format!("data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}}\r\n\r\ndata: {value}\r\n\r\n")).into_response();
            }
            _ => return StatusCode::BAD_REQUEST.into_response(),
        };
        Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result})).into_response()
    }
    let app = Router::new()
        .route("/", post(serve).delete(|| async { StatusCode::NO_CONTENT }))
        .with_state(bearer);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, handle)
}
