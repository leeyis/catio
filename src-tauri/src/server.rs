//! Web-server head (Option B). Serves the built UI and exposes the same Rust core
//! (DB drivers + connection manager) over HTTP so a LAN browser can use catio without the
//! desktop app. The desktop (Tauri) binary is untouched — both heads call the same core.
//!
//! Sessions: there is ONE shared `ConnManager` today (early single-user / small-team LAN
//! use). The multi-user extension point is `AppState` — replace the single manager with a
//! map keyed by an authenticated session/user id and resolve it per request. The frontend
//! transport already sends `{cmd,args}` exactly like Tauri's `invoke`, so no UI rework is
//! needed when that lands.
//!
//! The dispatch arms mirror the *thin* Tauri command bodies in `db::commands` (which are
//! themselves glue over the drivers/manager). Shared gating logic (`writable_drv`,
//! `build_sql`, `drop_or_absent`, …) is reused from there rather than duplicated, so the
//! web and desktop heads cannot drift. Streaming / file-path / AppHandle-only commands
//! (terminals, SFTP transfer, file import/export) are not exposed here yet — they arrive
//! over a WebSocket / multipart in later milestones and fall through to a clear error.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    body::{Body, Bytes},
    extract::{ws::{Message, WebSocket, WebSocketUpgrade}, DefaultBodyLimit, Json, Multipart, Path as AxumPath, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{new_session_token, AuthDb, User};
use crate::db::commands::{self, ConnectResult};
use crate::events::EventSink;
use crate::server_ws::WsHub;
use crate::ssh::conn::{
    connect_checked_with_health, test_connection, ConnectArgs as SshConnectArgs,
};
use crate::ssh::manager::{Session as SshSession, SessionManager};
use crate::ssh::term::{term_close_core, term_open_core, term_resize_core, term_write_core};
use crate::vncconn::{vnc_close_core, vnc_connect_core, vnc_key_core, vnc_pointer_core, VncManager};
use crate::db::db_admin_sql::{
    self, DatabaseObjectType, DropObjectSqlOptions, DropTableChildObjectSqlOptions,
    DuplicateTableStructureSqlOptions, RenameObjectSqlOptions, TableAdminSqlOptions,
    TableChildObjectType,
};
use crate::db::driver::{self, ConnectArgs, Driver, EditRequest};
use crate::db::DbError;
use crate::db::history::{self, HistoryEntry, SnippetEntry};
use crate::db::ids::IdGen;
use crate::db::manager::ConnManager;
use crate::db::object_source_sql::{self, EditableObjectSourceSqlInput, ObjectSourceKind};

static WEB_CONN_IDS: IdGen = IdGen::new("conn");
static WEB_HISTORY_IDS: IdGen = IdGen::new("hist");
static WEB_SNIPPET_IDS: IdGen = IdGen::new("snip");
static WEB_SSH_IDS: IdGen = IdGen::new("sess");

#[derive(Clone)]
pub struct AppState {
    pub installation: crate::installation::InstallationSettings,
    pub optical: crate::optical::OpticalState,
    // MULTI-USER extension point: one shared manager today. Swap for a session-keyed map.
    pub conns: Arc<ConnManager>,
    pub static_dir: Arc<PathBuf>,
    /// Persisted state dir (history/snippets + the auth DB now; connections/vault later). Maps
    /// to the Docker data volume `/app/data`.
    pub data_dir: Arc<PathBuf>,
    /// Serializes the history/snippet load-modify-save so concurrent tabs/requests can't drop
    /// entries by last-writer-wins (the file IO is sync, so a std Mutex held without `.await`
    /// across it is correct and cheap).
    pub history_lock: Arc<std::sync::Mutex<()>>,
    /// User store (argon2-hashed accounts) backing M2 access control.
    pub auth: Arc<AuthDb>,
    /// In-memory session token → (user, expiry). A restart logs everyone out (acceptable Phase
    /// 1). Expired entries are pruned on lookup and on every login, bounding growth and stopping
    /// a leaked-but-expired token from being replayed until process restart.
    pub sessions: Arc<std::sync::Mutex<HashMap<String, Session>>>,
    /// Shared SSH session manager (M3). Like `conns`, one workspace for now; the multi-user
    /// extension point swaps this for a session-keyed map.
    pub ssh: Arc<SessionManager>,
    /// WebSocket hub: topic subscriptions + the `EventSink` the terminal core emits through.
    pub ws: Arc<WsHub>,
    /// Agent runtime: provider/tool loop shared with the desktop head. Server
    /// turns are owner-scoped via `OwnedWsAgentSink`.
    pub agent: Arc<crate::agent::AgentRuntime>,
    /// Shared VNC session manager (M5). Like `ssh`, one workspace for now.
    pub vnc: Arc<VncManager>,
    /// Network-scan cancellation registry — the scan runs on the server's network and streams
    /// `scan://*` events through the WS hub (already Arc-backed internally, so a cheap clone).
    pub scan: crate::scan::ScanState,
    pub sql_files: crate::db::SqlFileState,
    /// AES-256 key derived from `CATIO_MASTER_KEY`, encrypting the per-user connection-secret
    /// vault at rest (web head). `None` when the env var is unset → secret storage is disabled
    /// (the browser falls back to prompting each connect).
    pub secret_key: Option<[u8; 32]>,
    /// Optional ceiling on a single SFTP upload (bytes), from `CATIO_MAX_UPLOAD_BYTES`. `None` =
    /// unlimited (the default; the remote host's disk is the bound). Operators on a shared host can
    /// set it to cap a single transfer.
    pub max_upload_bytes: Option<u64>,
    /// Web-only ownership maps: live resource id → owner user id. The shared managers (`conns`,
    /// `ssh`, `vnc`) stay single-workspace (so the desktop is untouched); these side maps let the
    /// web head enforce "a user may only use their OWN live connection/session (admins: any)".
    pub conn_owners: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    pub ssh_owners: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    pub vnc_owners: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    /// 端口转发隧道的 owner 映射:隧道 id → 用户 id。隧道注册表挂在共享的 `ssh`
    /// (SessionManager)上,全局可见;此 side map 让 web head 据此过滤 tunnel_list、门控
    /// tunnel_close,使一个用户看不到也关不掉别人的隧道(admin 可见可关全部)。
    pub tunnel_owners: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    /// Active loopback local-forward ports (both DB transport tunnels and SSH L/D tunnels):
    /// local_port -> owner user id. Prevents another user from piggybacking on `127.0.0.1:<port>`.
    pub active_tunnel_ports: Arc<std::sync::Mutex<HashMap<u16, i64>>>,
    /// SSH tunnel id -> bound local loopback port (for deterministic cleanup on `tunnel_close`).
    pub ssh_tunnel_ports: Arc<std::sync::Mutex<HashMap<String, u16>>>,
    /// MCP display-name metadata (server-mode MCP). The owner maps above only know id→user; these
    /// add the friendly name + engine/host so `list_connections`/`list_hosts` render them. Keyed by
    /// the same live id, written on connect / removed on disconnect alongside the owner maps.
    pub conn_meta: Arc<std::sync::Mutex<HashMap<String, (String, String)>>>, // connId    -> (name, dbType)
    pub ssh_meta: Arc<std::sync::Mutex<HashMap<String, (String, String)>>>,  // sessionId -> (name, host)
    /// Network-layer IP allowlist for the `/mcp` route, parsed ONCE from `CATIO_MCP_IP_ALLOWLIST`
    /// (comma-separated IPv4/CIDR). EMPTY ⇒ gate disabled (the token stays the sole gate), so every
    /// existing `build_router`-based test — which never sets the env — is unaffected. Loopback is
    /// always allowed by `ip_allowed`.
    pub mcp_ip_allowlist: Arc<Vec<crate::netmatch::WhitelistRule>>,
    /// When true (`CATIO_TRUST_PROXY` truthy), the `/mcp` IP gate trusts the rightmost
    /// `X-Forwarded-For` entry when the direct peer is a trusted loopback/private proxy
    /// (reverse-proxy deployments); otherwise it uses the raw peer IP from `ConnectInfo`.
    pub mcp_trust_proxy: bool,
    /// Per-user root cancellation token for server-mode MCP. Every authenticated `/mcp` request
    /// derives its cancellation hierarchy from this token right after initial token validation, so
    /// token revocation / regeneration / user deletion cancels even body-reading requests,
    /// `"id": null` calls, and concurrent duplicate-id calls immediately.
    pub mcp_user_tokens: Arc<std::sync::Mutex<HashMap<i64, tokio_util::sync::CancellationToken>>>,
    /// Server-mode MCP in-flight `tools/call` explicit cancellation tokens, scoped by `(user_id, request_key)`
    /// so `notifications/cancelled` only cancels the calling user's own matching requests without
    /// overwriting concurrent calls sharing an id.
    pub mcp_inflight: Arc<std::sync::Mutex<HashMap<(i64, String), Vec<Arc<tokio_util::sync::CancellationToken>>>>>,
    /// Shared MCP SSH async job manager (Attached + Detached).
    pub jobs: Arc<crate::ssh::jobs::McpJobManager>,
    /// Streamable HTTP SSE upgrade/heartbeat timings (defaults to 2s/15s; overridable in tests).
    pub mcp_stream_cfg: crate::mcp::http::StreamConfig,
    /// Per-user sandboxed SQL library directory watchers (released on stop / WS disconnect / user_delete).
    pub sql_lib_watchers: Arc<crate::db::sql_library::SqlLibraryWatcherRegistry>,
}

/// True if `actor` may use the live resource `id`: admins may use any; others only their own.
/// An id absent from the map (never connected, or someone else's that they're guessing) → denied
/// for non-admins, so a crafted `connId: "conn-1"` can't reach another user's connection.
fn owns_resource(map: &std::sync::Mutex<HashMap<String, i64>>, id: &str, actor: &User) -> bool {
    if actor.is_admin {
        return true;
    }
    map.lock().unwrap().get(id).is_some_and(|&owner| owner == actor.id)
}

/// A live session: which user, and when it stops being valid (server-side enforced TTL).
pub struct Session {
    pub user: User,
    pub expires_at: Instant,
}

/// Session lifetime — mirrors the cookie `Max-Age` (7 days).
const SESSION_TTL: Duration = Duration::from_secs(604_800);

impl AppState {
    /// Construct with a fresh ConnManager + locks, opening the auth DB under `data_dir`.
    pub fn new(static_dir: PathBuf, data_dir: PathBuf) -> Result<Self, String> {
        let _ = std::fs::create_dir_all(&data_dir);
        let auth = AuthDb::open(&data_dir.join("catio.db"))?;
        let mcp_ip_allowlist = match std::env::var("CATIO_MCP_IP_ALLOWLIST") {
            Ok(raw) => crate::netmatch::parse_allowlist_strict(&raw)?,
            Err(_) => Vec::new(),
        };
        let ssh = Arc::new(SessionManager::default());
        let jobs = Arc::new(crate::ssh::jobs::McpJobManager::default());
        {
            let jobs_hook = jobs.clone();
            ssh.set_remove_hook(Arc::new(move |sid| {
                let j = jobs_hook.clone();
                Box::pin(async move {
                    j.on_session_removed(&sid).await;
                })
            }));
        }
        Ok(AppState {
            optical: crate::optical::OpticalState::from_installation(data_dir.join("optical.hash")),
            installation: crate::installation::InstallationSettings::from_installation(),
            conns: Arc::new(ConnManager::default()),
            static_dir: Arc::new(static_dir),
            data_dir: Arc::new(data_dir),
            history_lock: Arc::new(std::sync::Mutex::new(())),
            auth: Arc::new(auth),
            sessions: Arc::new(std::sync::Mutex::new(HashMap::new())),
            ssh,
            ws: Arc::new(WsHub::default()),
            agent: Arc::new(crate::agent::AgentRuntime::production()),
            vnc: Arc::new(VncManager::default()),
            scan: crate::scan::ScanState::default(),
            sql_files: crate::db::SqlFileState::default(),
            secret_key: std::env::var("CATIO_MASTER_KEY").ok()
                .filter(|k| !k.is_empty())
                .map(|k| crate::secrets::derive_key(&k)),
            max_upload_bytes: std::env::var("CATIO_MAX_UPLOAD_BYTES").ok()
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&n| n > 0),
            conn_owners: Arc::new(std::sync::Mutex::new(HashMap::new())),
            ssh_owners: Arc::new(std::sync::Mutex::new(HashMap::new())),
            vnc_owners: Arc::new(std::sync::Mutex::new(HashMap::new())),
            tunnel_owners: Arc::new(std::sync::Mutex::new(HashMap::new())),
            active_tunnel_ports: Arc::new(std::sync::Mutex::new(HashMap::new())),
            ssh_tunnel_ports: Arc::new(std::sync::Mutex::new(HashMap::new())),
            conn_meta: Arc::new(std::sync::Mutex::new(HashMap::new())),
            ssh_meta: Arc::new(std::sync::Mutex::new(HashMap::new())),
            mcp_ip_allowlist: Arc::new(mcp_ip_allowlist),
            mcp_trust_proxy: std::env::var("CATIO_TRUST_PROXY")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
            mcp_user_tokens: Arc::new(std::sync::Mutex::new(HashMap::new())),
            mcp_inflight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            jobs,
            mcp_stream_cfg: crate::mcp::http::StreamConfig::default(),
            sql_lib_watchers: Arc::new(crate::db::sql_library::SqlLibraryWatcherRegistry::default()),
        })
    }
}

/// Build the router from an explicit state — the test seam (lets integration tests inject
/// throwaway static/data dirs without touching process env).
pub fn build_router(state: AppState) -> Router {
    // No CORS layer: the UI is served from this same origin, so /api/invoke is same-origin and
    // needs no CORS headers. A permissive policy would instead let ANY website a LAN user
    // visits read this server's DB responses cross-origin — exactly the exfiltration we avoid.
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/invoke", post(invoke).layer(DefaultBodyLimit::max(12 * 1024 * 1024)))
        .route("/ws", get(ws_handler))
        // SFTP binary transfers can't go through JSON /api/invoke: download streams the remote
        // file to the browser, upload takes an HTML5 multipart body (M4).
        .route("/api/sftp/download", get(sftp_download_handler))
        .route("/api/db/large-value/:token", get(large_value_download_handler))
        .route("/api/db/export-download/:token", get(export_download_handler))
        // Disable axum's 2 MiB body limit for uploads: the handler STREAMS the multipart field to
        // SFTP chunk-by-chunk (never buffering the whole file), so multi-GB uploads work without a
        // cap or OOM. The session gate + the remote host's own disk are the real bounds.
        .route(
            "/api/sftp/upload",
            post(sftp_upload_handler).layer(DefaultBodyLimit::disable()),
        )
        // Server-mode MCP (P3a): external agents self-authenticate on `?token=` (NO cookie gate),
        // so these are NOT part of /api/invoke. The per-user token scopes them to the user's own
        // live connections/sessions (see server_mcp::ServerTargets).
        // Streamable HTTP：唯一的 MCP endpoint，POST 直接回 JSON。
        .route(
            "/mcp",
            post(crate::server_mcp::mcp_streamable_handler)
                .get(crate::server_mcp::mcp_streamable_not_allowed)
                .delete(crate::server_mcp::mcp_streamable_not_allowed)
                .layer(DefaultBodyLimit::disable()),
        )
        .fallback(spa)
        .with_state(state)
}

pub async fn run_server(addr: SocketAddr, static_dir: PathBuf) -> std::io::Result<()> {
    let data_dir = std::env::var("CATIO_DATA").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("data"));
    let state = AppState::new(static_dir, data_dir)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    bootstrap_admin_from_env(&state);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("catio-server listening on http://{addr}");
    // `with_connect_info` makes the peer `SocketAddr` available to the `/mcp` handlers (via
    // `ConnectInfo<SocketAddr>`) for the IP allowlist gate. Integration tests call
    // `axum::serve(listener, build_router(state))` directly (no connect-info), so their handlers
    // see `Option<ConnectInfo<_>> == None` — fine, since they never set the allowlist env.
    axum::serve(listener, build_router(state).into_make_service_with_connect_info::<SocketAddr>()).await
}

/// First-run admin: if there are no users yet and CATIO_ADMIN_USER / CATIO_ADMIN_PASSWORD are
/// both set, create the initial admin. Otherwise the first browser visit drives `auth_bootstrap`.
fn bootstrap_admin_from_env(state: &AppState) {
    if state.auth.user_count().unwrap_or(1) != 0 {
        return;
    }
    if let (Ok(user), Ok(pass)) = (std::env::var("CATIO_ADMIN_USER"), std::env::var("CATIO_ADMIN_PASSWORD")) {
        match state.auth.create_user(&user, &pass, true) {
            Ok(_) => println!("catio-server: created initial admin '{user}' from env"),
            Err(e) => eprintln!("catio-server: failed to create initial admin: {e}"),
        }
    } else {
        println!("catio-server: no users yet — set CATIO_ADMIN_USER/PASSWORD or create the first admin in the browser");
    }
}

#[derive(Deserialize)]
struct InvokeReq {
    cmd: String,
    #[serde(default)]
    args: Value,
}

async fn invoke(State(st): State<AppState>, headers: HeaderMap, Json(req): Json<InvokeReq>) -> Response {
    let token = session_token(&headers);
    let user = token.as_ref().and_then(|t| resolve_session(&st, t));

    // Public / cookie-managing auth commands — reachable WITHOUT a session.
    match req.cmd.as_str() {
        "auth_login" => return auth_login(&st, &req.args).await,
        "auth_register" => return auth_register(&st, &req.args).await,
        "auth_logout" => return auth_logout(&st, token),
        "auth_me" => {
            // `needsBootstrap` lets the UI show the first-run "create admin" form (no users yet)
            // instead of the normal login form.
            let needs_bootstrap = st.auth.user_count().map(|n| n == 0).unwrap_or(false);
            return Json(json!({ "user": user, "needsBootstrap": needs_bootstrap })).into_response();
        }
        "auth_bootstrap" => return auth_bootstrap(&st, &req.args).await,
        _ => {}
    }

    // Gate everything else: no valid session → 401. This is the whole access-control story for
    // M2 — one boundary in front of the shared core, so /api/invoke and (M3) /ws share it.
    let Some(user) = user else {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "未登录" }))).into_response();
    };

    // Optical grants are bound to this authenticated login, never a caller-supplied user id.
    if req.cmd.starts_with("optical_") {
        let result = optical_invoke(&st, &user, token.as_deref().unwrap_or(""), &req.cmd, &req.args).await;
        let mut response = json_or_err(result);
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return response;
    }

    // User administration. Listing is allowed for any logged-in user; mutations are admin-only;
    // changing your OWN password is self-service (any role).
    match req.cmd.as_str() {
        "user_list" => return json_or_err(st.auth.list_users()),
        "user_create" => return user_create(&st, &req.args, &user),
        "user_delete" => return user_delete(&st, &req.args, &user),
        "auth_change_password" => {
            let old = req.args.get("oldPassword").and_then(Value::as_str).unwrap_or("");
            let new = req.args.get("newPassword").and_then(Value::as_str).unwrap_or("");
            return match st.auth.change_password(user.id, old, new) {
                Ok(()) => Json(json!({ "ok": true })).into_response(),
                Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
            };
        }
        // Per-user connection-secret vault (server-side, AES-GCM under CATIO_MASTER_KEY). Lets a
        // browser remember saved-connection passwords without WebCrypto (unavailable over plain
        // HTTP). All keyed by the SESSION user, so users can't read each other's secrets.
        "secret_remember" => return secret_remember(&st, &req.args, &user),
        "secret_recall" => return secret_recall(&st, &req.args, &user),
        "secret_forget" => return secret_forget(&st, &req.args, &user),
        // Per-user data layer (connections / groups / snippets / history / tunnels). A normal user
        // only ever touches their own items; an admin sees + can target any user's (via ownerId).
        "store_list" => return store_list(&st, &req.args, &user),
        "store_set" => return store_set(&st, &req.args, &user),
        "store_delete" => return store_delete(&st, &req.args, &user),
        "store_clear" => return store_clear(&st, &req.args, &user),
        // Per-user MCP access token (server-mode). Owner-scoped to the SESSION user; desktop never
        // calls these. `get` lazily mints one so the settings page always has a token to show.
        "mcp_token_get" => return mcp_token_get(&st, &user),
        "mcp_token_regenerate" => return mcp_token_regenerate(&st, &user),
        "mcp_token_set_enabled" => return mcp_token_set_enabled(&st, &req.args, &user),
        _ => {}
    }

    match dispatch(&st, &user, &req.cmd, req.args).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => {
            let status = e.status.unwrap_or(StatusCode::BAD_REQUEST);
            (status, Json(e.into_json())).into_response()
        }
    }
}

/// Read the `catio_session` value out of the Cookie header.
fn session_token(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    cookie.split(';').find_map(|p| {
        p.trim().strip_prefix("catio_session=").filter(|v| !v.is_empty()).map(str::to_string)
    })
}

/// Resolve a token to its user, enforcing the server-side TTL: an expired entry is pruned and
/// treated as logged-out (so a leaked-but-stale token stops working without a restart).
fn resolve_session(st: &AppState, token: &str) -> Option<User> {
    let mut map = st.sessions.lock().unwrap();
    match map.get(token) {
        Some(s) if s.expires_at > Instant::now() => Some(s.user.clone()),
        Some(_) => { map.remove(token); st.optical.lock_scope(token); None }
        None => None,
    }
}

/// Mint a session for `user`, opportunistically pruning expired entries so the map can't grow
/// without bound across repeated logins. Returns the new token.
fn create_session(st: &AppState, user: User) -> String {
    let token = new_session_token();
    let now = Instant::now();
    let mut map = st.sessions.lock().unwrap();
    map.retain(|scope, s| {
        if s.expires_at > now { true } else { st.optical.lock_scope(scope); false }
    });
    map.insert(token.clone(), Session { user, expires_at: now + SESSION_TTL });
    token
}

/// Invalidate every session belonging to `user_id` — used when a user is deleted so their live
/// cookie stops working immediately (the session cached a clone of the user, incl. is_admin).
fn purge_user_sessions(st: &AppState, user_id: i64) {
    st.sessions.lock().unwrap().retain(|scope, s| {
        if s.user.id != user_id { true } else { st.optical.lock_scope(scope); false }
    });
}

/// Build the session cookie. `Secure` is added when CATIO_COOKIE_SECURE is truthy — set it when a
/// reverse proxy terminates TLS, but leave it off for a bare-HTTP LAN where the browser would
/// otherwise refuse to send the cookie.
fn session_cookie(token: &str, max_age: u32) -> String {
    let secure = std::env::var("CATIO_COOKIE_SECURE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let mut c = format!("catio_session={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age}");
    if secure { c.push_str("; Secure"); }
    c
}

/// JSON `{ user }` response that (re)sets the session cookie.
fn login_response(user: &User, token: &str) -> Response {
    let mut resp = Json(json!({ "user": user })).into_response();
    if let Ok(v) = HeaderValue::from_str(&session_cookie(token, 604_800)) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

async fn auth_login(st: &AppState, args: &Value) -> Response {
    let username = args.get("username").and_then(Value::as_str).unwrap_or("");
    let password = args.get("password").and_then(Value::as_str).unwrap_or("");
    match st.auth.verify_login(username, password) {
        Ok(user) => {
            let token = create_session(st, user.clone());
            login_response(&user, &token)
        }
        Err(e) => (StatusCode::UNAUTHORIZED, Json(json!({ "error": e }))).into_response(),
    }
}

/// Self-service signup for the web deploy. It is intentionally NOT a bootstrap path: the first
/// account must still be an admin created by `auth_bootstrap` or CATIO_ADMIN_* env vars. Every
/// self-registered account is a normal user; admins can still create admin accounts via
/// `user_create`.
async fn auth_register(st: &AppState, args: &Value) -> Response {
    if st.auth.user_count().map(|n| n == 0).unwrap_or(true) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "请先创建管理员账户" })),
        )
            .into_response();
    }
    let username = args.get("username").and_then(Value::as_str).unwrap_or("");
    let password = args.get("password").and_then(Value::as_str).unwrap_or("");
    match st.auth.create_user(username, password, false) {
        Ok(user) => {
            let token = create_session(st, user.clone());
            login_response(&user, &token)
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

fn auth_logout(st: &AppState, token: Option<String>) -> Response {
    if let Some(t) = token {
        st.optical.lock_scope(&t);
        st.sessions.lock().unwrap().remove(&t);
    }
    let mut resp = Json(json!({ "ok": true })).into_response();
    if let Ok(v) = HeaderValue::from_str(&session_cookie("", 0)) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

async fn optical_invoke(st: &AppState, actor: &User, scope: &str, cmd: &str, args: &Value) -> Result<Value, String> {
    match cmd {
        "optical_status" => serde_json::to_value(st.optical.status(actor.is_admin)?).map_err(estr),
        "optical_unlock" => {
            let passphrase = require(args, "passphrase")?.to_owned();
            let setup = args.get("setup").and_then(Value::as_bool).unwrap_or(false);
            let grant = st.optical.unlock(scope.to_owned(), passphrase, setup, actor.is_admin).await?;
            if resolve_session(st, scope).is_none() {
                st.optical.lock(scope, &grant);
                return Err("optical.locked".into());
            }
            Ok(Value::String(grant))
        }
        "optical_lock" => { st.optical.lock(scope, require(args, "token")?); Ok(Value::Null) }
        "optical_check" => Ok(Value::Bool(st.optical.valid(scope, require(args, "token")?))),
        "optical_cancel" => {
            st.optical.cancel(scope, require(args, "token")?, require(args, "requestId")?); Ok(Value::Null)
        }
        "optical_read" => {
            let session_id = require(args, "sessionId")?;
            if !owns_resource(&st.ssh_owners, session_id, actor) { return Err("optical.readFailed".into()); }
            let file = st.optical.read(&st.ssh, scope, require(args, "token")?, require(args, "requestId")?, session_id, require(args, "path")?).await?;
            // The user may have logged out while the file was being read.
            if resolve_session(st, scope).is_none() { return Err("optical.locked".into()); }
            serde_json::to_value(file).map_err(estr)
        }
        _ => Err("optical.invalidRequest".into()),
    }
}

/// First-run: atomically create the initial admin when no users exist, then auto-login.
async fn auth_bootstrap(st: &AppState, args: &Value) -> Response {
    let username = args.get("username").and_then(Value::as_str).unwrap_or("");
    let password = args.get("password").and_then(Value::as_str).unwrap_or("");
    match st.auth.bootstrap_admin(username, password) {
        Ok(user) => {
            let token = create_session(st, user.clone());
            login_response(&user, &token)
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

fn user_create(st: &AppState, args: &Value, actor: &User) -> Response {
    if !actor.is_admin {
        return forbidden();
    }
    let username = args.get("username").and_then(Value::as_str).unwrap_or("");
    let password = args.get("password").and_then(Value::as_str).unwrap_or("");
    let is_admin = args.get("isAdmin").and_then(Value::as_bool).unwrap_or(false);
    json_or_err(st.auth.create_user(username, password, is_admin))
}

/// Synchronously cancel all in-flight MCP requests (including those still reading request bodies,
/// using `"id": null`, or sharing duplicate ids) and attached SSH jobs owned by `user_id`.
/// Non-blocking so it can be called directly inside synchronous admin/token handlers.
fn revoke_user_mcp(st: &AppState, user_id: i64) {
    if let Some(root) = st.mcp_user_tokens.lock().unwrap().remove(&user_id) {
        root.cancel();
    }
    let tokens: Vec<Arc<tokio_util::sync::CancellationToken>> = {
        let inflight = st.mcp_inflight.lock().unwrap();
        inflight
            .iter()
            .filter(|((uid, _), _)| *uid == user_id)
            .flat_map(|(_, list)| list.iter().cloned())
            .collect()
    };
    for tok in tokens {
        tok.cancel();
    }
    st.jobs
        .cancel_owner_attached_jobs(&crate::mcp::core::McpOwner::User(user_id));
}

fn user_delete(st: &AppState, args: &Value, actor: &User) -> Response {
    if !actor.is_admin {
        return forbidden();
    }
    let Some(id) = args.get("id").and_then(Value::as_i64) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "`id` required" }))).into_response();
    };
    match st.auth.delete_user(id) {
        Ok(()) => {
            // Invalidate the deleted user's live sessions, cancel in-flight MCP calls & attached jobs,
            // purge their detached job records (sending best-effort remote cancellation before SSH
            // teardown), and asynchronously disconnect all live SSH sessions & DB connections.
            purge_user_sessions(st, id);
            st.conns.remove_large_values_for_owner(id);
            st.conns.remove_schema_diffs_for_owner(id);
            st.conns.remove_operations_for_owner(id);
            crate::db::data_compare::global_store().remove_for_owner(id);
            crate::db::transfer_runner::transfer_plans().remove_for_owner(id);
            st.sql_lib_watchers.stop(&id.to_string());
            revoke_user_mcp(st, id);
            let detached_to_cancel = st
                .jobs
                .purge_owner_detached_jobs(&crate::mcp::core::McpOwner::User(id));

            let ssh_ids: Vec<String> = {
                let mut owners = st.ssh_owners.lock().unwrap();
                let ids: Vec<String> = owners
                    .iter()
                    .filter(|(_, &o)| o == id)
                    .map(|(sid, _)| sid.clone())
                    .collect();
                for sid in &ids {
                    owners.remove(sid);
                }
                let mut meta = st.ssh_meta.lock().unwrap();
                for sid in &ids {
                    meta.remove(sid);
                }
                ids
            };
            let conn_ids: Vec<String> = {
                let mut owners = st.conn_owners.lock().unwrap();
                let ids: Vec<String> = owners
                    .iter()
                    .filter(|(_, &o)| o == id)
                    .map(|(cid, _)| cid.clone())
                    .collect();
                for cid in &ids {
                    owners.remove(cid);
                }
                let mut meta = st.conn_meta.lock().unwrap();
                for cid in &ids {
                    meta.remove(cid);
                }
                ids
            };
            if !ssh_ids.is_empty() || !conn_ids.is_empty() || !detached_to_cancel.is_empty() {
                let ssh_mgr = st.ssh.clone();
                let conn_mgr = st.conns.clone();
                tokio::spawn(async move {
                    // Best-effort: signal active detached jobs before tearing down the user's SSH sessions.
                    for (sid, meta) in detached_to_cancel {
                        if let Ok(script) = crate::ssh::detached::build_detached_cancel_script(
                            &meta,
                            crate::ssh::jobs::CancelSignal::Kill,
                            true,
                        ) {
                            if let Some(sess) = ssh_mgr.try_get_connected(&sid) {
                                let _ = crate::ssh::exec::run_on_session(
                                    &sess,
                                    &script,
                                    Some(Duration::from_secs(3)),
                                )
                                .await;
                            }
                        }
                    }
                    for sid in ssh_ids {
                        ssh_mgr.remove_monitor(&sid).await;
                        if let Some(sess) = ssh_mgr.remove(&sid).await {
                            let _ = sess
                                .lock()
                                .await
                                .handle
                                .disconnect(russh::Disconnect::ByApplication, "", "en")
                                .await;
                        }
                    }
                    for cid in conn_ids {
                        let _ = conn_mgr.remove(&cid).await;
                    }
                });
            }
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

/// Encrypt + store a connection secret for the CURRENT user (keyed by their session id).
fn secret_remember(st: &AppState, args: &Value, actor: &User) -> Response {
    let Some(key) = st.secret_key.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": "服务器未配置 CATIO_MASTER_KEY,无法保存连接密码" }))).into_response();
    };
    let profile_id = args.get("profileId").and_then(Value::as_str).unwrap_or("");
    let secret = args.get("secret").and_then(Value::as_str).unwrap_or("");
    if profile_id.is_empty() || secret.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "profileId 与 secret 必填" }))).into_response();
    }
    let aad = crate::secrets::secret_aad(actor.id, profile_id);
    match crate::secrets::encrypt(key, &aad, secret.as_bytes()) {
        Ok((nonce, ct)) => json_or_err(st.auth.store_secret(actor.id, profile_id, &nonce, &ct).map(|_| true)),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

/// Recall + decrypt the CURRENT user's secret for a profile → `{ secret: string|null }`.
fn secret_recall(st: &AppState, args: &Value, actor: &User) -> Response {
    let profile_id = args.get("profileId").and_then(Value::as_str).unwrap_or("");
    let Some(key) = st.secret_key.as_ref() else {
        return Json(json!({ "secret": Value::Null })).into_response();
    };
    match st.auth.load_secret(actor.id, profile_id) {
        Ok(Some((nonce, ct))) => {
            let aad = crate::secrets::secret_aad(actor.id, profile_id);
            let secret = crate::secrets::decrypt(key, &aad, &nonce, &ct);
            Json(json!({ "secret": secret })).into_response()
        }
        Ok(None) => Json(json!({ "secret": Value::Null })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

/// Forget the CURRENT user's stored secret for a profile.
fn secret_forget(st: &AppState, args: &Value, actor: &User) -> Response {
    let profile_id = args.get("profileId").and_then(Value::as_str).unwrap_or("");
    json_or_err(st.auth.delete_secret(actor.id, profile_id).map(|_| true))
}

// ── Per-user data store handlers (connections / groups / snippets / history / tunnels) ──

/// Which user a write targets: a normal user always writes their OWN items; an admin may target
/// any user's row by passing `ownerId` (so admins can manage everyone's connections).
fn store_owner(args: &Value, actor: &User) -> i64 {
    if actor.is_admin {
        args.get("ownerId").and_then(Value::as_i64).unwrap_or(actor.id)
    } else {
        actor.id
    }
}

fn store_list(st: &AppState, args: &Value, actor: &User) -> Response {
    let store = args.get("store").and_then(Value::as_str).unwrap_or("");
    if store.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "store 必填" }))).into_response();
    }
    json_or_err(st.auth.store_list(store, actor.id, actor.is_admin))
}

fn store_set(st: &AppState, args: &Value, actor: &User) -> Response {
    let store = args.get("store").and_then(Value::as_str).unwrap_or("");
    let item_id = args.get("itemId").and_then(Value::as_str).unwrap_or("");
    if store.is_empty() || item_id.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "store/itemId 必填" }))).into_response();
    }
    // Strip the server-injected owner tags before persisting; they're re-added on list.
    let mut payload = args.get("payload").cloned().unwrap_or(Value::Null);
    if let Value::Object(ref mut m) = payload {
        m.remove("__ownerId");
        m.remove("__ownerName");
    }
    let payload_str = serde_json::to_string(&payload).unwrap_or_else(|_| "null".into());
    json_or_err(st.auth.store_set(store_owner(args, actor), store, item_id, &payload_str).map(|_| true))
}

fn store_delete(st: &AppState, args: &Value, actor: &User) -> Response {
    let store = args.get("store").and_then(Value::as_str).unwrap_or("");
    let item_id = args.get("itemId").and_then(Value::as_str).unwrap_or("");
    json_or_err(st.auth.store_delete(store_owner(args, actor), store, item_id).map(|_| true))
}

fn store_clear(st: &AppState, args: &Value, actor: &User) -> Response {
    let store = args.get("store").and_then(Value::as_str).unwrap_or("");
    json_or_err(st.auth.store_clear(store_owner(args, actor), store).map(|_| true))
}

// ── Per-user MCP access token (server-mode MCP) ──
// All owner-scoped to the SESSION user; the SSE routes self-authenticate on the resulting token.

/// Current `{ token, enabled }` for the user, lazily minting one (enabled) on first call so the
/// settings page always has a token to display. The endpoint URL is built client-side.
fn mcp_token_get(st: &AppState, actor: &User) -> Response {
    match st.auth.mcp_token_get(actor.id) {
        Ok(Some((token, enabled))) => Json(json!({ "token": token, "enabled": enabled })).into_response(),
        Ok(None) => {
            let token = new_session_token();
            match st.auth.mcp_token_upsert(actor.id, &token) {
                Ok(()) => Json(json!({ "token": token, "enabled": true })).into_response(),
                Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
            }
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

/// Rotate the token (fresh secret), PRESERVING the enabled flag. The OLD token immediately fails
/// `mcp_token_resolve`, so existing SSE URLs 401 at once.
fn mcp_token_regenerate(st: &AppState, actor: &User) -> Response {
    let token = new_session_token();
    match st.auth.mcp_token_upsert(actor.id, &token) {
        Ok(()) => {
            revoke_user_mcp(st, actor.id);
            let enabled = st.auth.mcp_token_get(actor.id).ok().flatten().map(|(_, e)| e).unwrap_or(true);
            Json(json!({ "token": token, "enabled": enabled })).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

/// Enable/disable the token WITHOUT rotating it. Disabled → `mcp_token_resolve` reports
/// `enabled=false` → the /mcp routes 401, while the token value is preserved.
fn mcp_token_set_enabled(st: &AppState, args: &Value, actor: &User) -> Response {
    let enabled = args.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    match st.auth.mcp_token_set_enabled(actor.id, enabled) {
        Ok(()) => {
            if !enabled {
                revoke_user_mcp(st, actor.id);
            }
            Json(json!({ "enabled": enabled })).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "error": "需要管理员权限" }))).into_response()
}

/// Serialize `Ok` as JSON (200) or map `Err(String)` to a 400 `{error}`.
fn json_or_err<T: serde::Serialize>(r: Result<T, String>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

fn estr<E: std::fmt::Display>(e: E) -> String { e.to_string() }

pub(crate) struct InvokeError {
    error: String,
    kind: Option<&'static str>,
    details: Option<Value>,
    status: Option<StatusCode>,
}

impl InvokeError {
    pub(crate) fn structured(error: impl Into<String>, kind: &'static str, details: Value) -> Self {
        Self { error: error.into(), kind: Some(kind), details: Some(details), status: None }
    }

    pub(crate) fn with_status(status: StatusCode, error: impl Into<String>, kind: &'static str, details: Value) -> Self {
        Self { error: error.into(), kind: Some(kind), details: Some(details), status: Some(status) }
    }

    pub(crate) fn not_found() -> Self {
        Self::structured("connection not found", "NotFound", json!({}))
    }

    fn from_large_value(err: crate::db::large_value::LargeValueAccessError) -> Self {
        use crate::db::large_value::LargeValueAccessError;
        match err {
            LargeValueAccessError::Forbidden(msg) => {
                Self::with_status(StatusCode::FORBIDDEN, msg, "NotFound", json!({}))
            }
            LargeValueAccessError::NotFound(msg) => {
                Self::with_status(StatusCode::NOT_FOUND, msg, "NotFound", json!({}))
            }
        }
    }

    fn from_operation(err: crate::db::task_history::OperationAccessError) -> Self {
        use crate::db::task_history::OperationAccessError;
        match err {
            OperationAccessError::Forbidden(msg) => {
                Self::with_status(StatusCode::FORBIDDEN, msg, "NotFound", json!({}))
            }
            OperationAccessError::NotFound(msg) => {
                Self::with_status(StatusCode::NOT_FOUND, msg, "NotFound", json!({}))
            }
            OperationAccessError::Invalid(msg) => {
                Self::with_status(StatusCode::BAD_REQUEST, msg, "QueryFailed", json!({}))
            }
        }
    }

    fn into_json(self) -> Value {
        if let Some(kind) = self.kind {
            json!({
                "error": self.error,
                "kind": kind,
                "details": self.details.unwrap_or_else(|| json!({})),
            })
        } else {
            json!({ "error": self.error })
        }
    }
}

impl From<String> for InvokeError {
    fn from(error: String) -> Self { Self { error, kind: None, details: None, status: None } }
}

impl From<&str> for InvokeError {
    fn from(error: &str) -> Self { Self { error: error.to_string(), kind: None, details: None, status: None } }
}

impl From<DbError> for InvokeError {
    fn from(e: DbError) -> Self {
        Self {
            error: e.to_string(),
            kind: Some(e.kind()),
            details: Some(e.details().unwrap_or_else(|| json!({}))),
            status: None,
        }
    }
}

fn require<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("`{key}` required"))
}
/// Optional string arg → `None` for missing OR JSON `null` (the frontend sends `null` for an
/// unset schema). Empty strings pass through (the SQL builders trim/treat them as default).
fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}
fn u32_or(args: &Value, key: &str, default: u32) -> u32 {
    // Saturate, don't truncate: `as u32` would wrap 4_294_967_296 → 0, and some drivers read
    // 0 as "unbounded", an accidental resource blowup. Clamp to u32::MAX instead.
    args.get(key).and_then(Value::as_u64).map(|n| n.min(u32::MAX as u64) as u32).unwrap_or(default)
}
fn from_arg<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<T, String> {
    serde_json::from_value(args.get(key).cloned().unwrap_or(Value::Null)).map_err(estr)
}
fn to_json_val<T: serde::Serialize>(v: T) -> Result<Value, InvokeError> {
    serde_json::to_value(v).map_err(|e| InvokeError::from(estr(e)))
}

fn now_stamp() -> String {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs().to_string()).unwrap_or_default()
}

/// Best-effort: record a DB query in the persisted history (never fails the query). The
/// `history_lock` serializes the load-modify-save so concurrent requests don't drop entries.
/// Per-user data subdir (web multi-user): query history / snippets / known_hosts live here, keyed
/// by the owner's user id, so one user can't see or clear another's. Admins still call with their
/// own id for these (per-user history is personal); cross-user visibility is only for connections.
fn user_data_dir(st: &AppState, actor: &User) -> PathBuf {
    st.data_dir.join("users").join(actor.id.to_string())
}

fn record_history(
    st: &AppState,
    actor: &User,
    conn_id: &str,
    sql: &str,
    dur: String,
    args: &Value,
    success: bool,
    affected_rows: Option<u64>,
    error: Option<String>,
    activity_kind: Option<&str>,
    rollback_sql: Option<String>,
) {
    let dir = user_data_dir(st, actor);
    let dir: &Path = dir.as_ref();
    if std::fs::create_dir_all(dir).is_err() { return; }
    let _guard = st.history_lock.lock().unwrap_or_else(|e| e.into_inner());
    let entry = HistoryEntry {
        id: WEB_HISTORY_IDS.next(),
        kind: "sql".into(),
        target: conn_id.to_string(),
        text: sql.to_string(),
        when: now_stamp(),
        dur,
        name: opt_str(args, "connName").map(str::to_string),
        engine: opt_str(args, "engine").map(str::to_string),
        profile_id: opt_str(args, "profileId").map(str::to_string),
        success,
        affected_rows,
        error,
        activity_kind: activity_kind
            .map(str::to_string)
            .unwrap_or_else(|| history::classify_activity_kind(sql).to_string()),
        rollback_sql,
    };
    let list = history::append_capped(history::load_history(dir), entry, history::MAX_HISTORY);
    let _ = history::save_history(dir, &list);
}

fn check_loopback_tunnel_port(
    st: &AppState,
    actor: &User,
    host: &str,
    port: u16,
) -> Result<(), InvokeError> {
    if port == 0 || !crate::db::transport::is_loopback_or_unspecified_host(host) {
        return Ok(());
    }
    let owner = st.active_tunnel_ports.lock().unwrap().get(&port).copied();
    if let Some(owner_id) = owner {
        if owner_id != actor.id && !actor.is_admin {
            return Err(DbError::ConnectFailed(format!(
                "access to another user's local tunnel port {port} is denied"
            ))
            .into());
        }
    }
    Ok(())
}

/// Web Server transport guard:
/// 1. Rejects `proxy_command` and server filesystem `key_path` (primary + jump).
/// 2. Forces `local_port = 0` so no user can bind fixed ports on the server.
/// 3. Validates `ssh_host_id` ownership against the caller's `connections` store.
/// 4. Blocks piggybacking on another user's active loopback tunnel port.
fn validate_and_sanitize_web_transport(
    st: &AppState,
    actor: &User,
    target_host: &str,
    target_port: u16,
    transport: &mut Option<crate::db::transport::DbTransportConfig>,
) -> Result<(), InvokeError> {
    use crate::db::transport::{DbTransportConfig, SshTunnelAuth};
    match transport {
        None | Some(DbTransportConfig::Direct) => {
            check_loopback_tunnel_port(st, actor, target_host, target_port)?;
        }
        Some(DbTransportConfig::SshTunnel(ref mut ssh)) => {
            if ssh
                .proxy_command
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                return Err(DbError::Unsupported(
                    "ProxyCommand is disabled in web server mode".into(),
                )
                .into());
            }
            if matches!(ssh.auth, SshTunnelAuth::KeyFile { .. }) {
                return Err(DbError::Unsupported(
                    "Server filesystem keyPath is disabled in web server mode".into(),
                )
                .into());
            }
            if ssh
                .jump
                .as_ref()
                .is_some_and(|j| matches!(j.auth, SshTunnelAuth::KeyFile { .. }))
            {
                return Err(DbError::Unsupported(
                    "Server filesystem keyPath is disabled in web server mode".into(),
                )
                .into());
            }
            // Force ephemeral local port in multi-user Web mode.
            ssh.local_port = 0;

            if let Some(ref host_id) = ssh.ssh_host_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let visible = st
                    .auth
                    .store_list("connections", actor.id, actor.is_admin)
                    .map_err(InvokeError::from)?;
                let owns_host = visible
                    .iter()
                    .any(|item| item.get("id").and_then(Value::as_str) == Some(*host_id));
                if !owns_host {
                    return Err(DbError::NotFound(format!(
                        "SSH host profile not found: {host_id}"
                    ))
                    .into());
                }
            }

            check_loopback_tunnel_port(st, actor, &ssh.host, ssh.port)?;
            if let Some(ref j) = ssh.jump {
                check_loopback_tunnel_port(st, actor, &j.host, j.port)?;
            }
        }
        Some(DbTransportConfig::Socks5(ref mut proxy))
        | Some(DbTransportConfig::HttpProxy(ref mut proxy)) => {
            proxy.local_port = 0;
            check_loopback_tunnel_port(st, actor, &proxy.host, proxy.port)?;
        }
    }
    Ok(())
}

fn register_managed_transport_port(
    st: &AppState,
    actor: &User,
    managed: &crate::db::transport::ManagedDriver,
) {
    if let Some(transport) = managed.transport() {
        let port = transport.local_port();
        let owner_id = actor.id;
        st.active_tunnel_ports.lock().unwrap().insert(port, owner_id);
        let registry = st.active_tunnel_ports.clone();
        transport.set_on_drop(Box::new(move || {
            if let Ok(mut map) = registry.lock() {
                if map.get(&port).copied() == Some(owner_id) {
                    map.remove(&port);
                }
            }
        }));
    }
}

fn validate_and_sanitize_web_file_db(
    st: &AppState,
    actor: &User,
    args: &mut ConnectArgs,
) -> Result<(), InvokeError> {
    if !matches!(args.db_type, crate::db::DatabaseType::Sqlite | crate::db::DatabaseType::Duckdb) {
        return Ok(());
    }
    args.web_sandbox = true;
    let raw = args.host.trim();
    if raw.eq_ignore_ascii_case(":memory:") {
        args.host = ":memory:".into();
        return Ok(());
    }
    if raw.is_empty() {
        return Err(DbError::Unsupported(
            "File database path is required (use :memory: in web server mode)".into(),
        )
        .into());
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("file:")
        || lower.contains("catio.db")
        || raw.contains("..")
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.contains('\0')
        || std::path::Path::new(raw).is_absolute()
    {
        return Err(DbError::Unsupported(
            "Host filesystem SQLite/DuckDB paths are disabled in web server mode; use :memory: or a simple sandbox filename".into(),
        )
        .into());
    }
    let sandbox_dir = user_data_dir(st, actor).join("databases");
    std::fs::create_dir_all(&sandbox_dir).map_err(|e| DbError::Io(e.to_string()))?;
    // Verify via cap-std capability directory that the entry cannot escape via symlink.
    let cap_dir = cap_std::fs::Dir::open_ambient_dir(&sandbox_dir, cap_std::ambient_authority())
        .map_err(|e| DbError::Io(e.to_string()))?;
    if let Ok(meta) = cap_dir.symlink_metadata(raw) {
        if meta.file_type().is_symlink() || meta.is_dir() {
            return Err(DbError::Unsupported(
                "Symlinks and directories are not permitted as web sandbox databases".into(),
            )
            .into());
        }
    }
    let canonical_dir = std::fs::canonicalize(&sandbox_dir).map_err(|e| DbError::Io(e.to_string()))?;
    let target = canonical_dir.join(raw);
    args.host = target.to_string_lossy().into_owned();
    Ok(())
}

fn validate_web_ssh_connect_args(args: &SshConnectArgs) -> Result<(), InvokeError> {
    if matches!(args.auth, crate::ssh::conn::AuthMethod::KeyFile { .. }) {
        return Err(InvokeError::structured(
            "Server filesystem SSH keyFile auth is disabled in web server mode",
            "Unsupported",
            json!({}),
        ));
    }
    if args
        .jump
        .as_ref()
        .is_some_and(|j| matches!(j.auth, crate::ssh::conn::AuthMethod::KeyFile { .. }))
    {
        return Err(InvokeError::structured(
            "Server filesystem SSH keyFile auth in jump host is disabled in web server mode",
            "Unsupported",
            json!({}),
        ));
    }
    Ok(())
}

/// Web Server connection redlines (`WU-02` §4):
/// 1. Mark `args.web_sandbox = true` for all engines so drivers apply defense-in-depth guards.
/// 2. Reject server host filesystem TLS cert/key paths (`ca_cert_path`, `client_cert_path`, `client_key_path`).
/// 3. Sanitize `args.options` against host file reads / sockets / local_infile / init commands.
/// 4. Reject custom JDBC, embedded/local JDBC profiles (`h2`, `access`, etc.), and JDBC URL parameter injection.
/// 5. Constrain `sqlite`/`duckdb` to `:memory:` or per-user `cap-std` sandbox (blocking `catio.db` and setting `web_sandbox`).
/// 6. Enforce SSH/Proxy transport redlines (`validate_and_sanitize_web_transport`).
fn validate_and_sanitize_web_connect_args(
    st: &AppState,
    actor: &User,
    args: &mut ConnectArgs,
) -> Result<(), InvokeError> {
    args.web_sandbox = true;
    if args.ca_cert_path.as_deref().map(str::trim).is_some_and(|s| !s.is_empty())
        || args.client_cert_path.as_deref().map(str::trim).is_some_and(|s| !s.is_empty())
        || args.client_key_path.as_deref().map(str::trim).is_some_and(|s| !s.is_empty())
    {
        return Err(DbError::Unsupported(
            "Server filesystem TLS certificate/key paths are disabled in web server mode".into(),
        )
        .into());
    }
    crate::db::driver::validate_web_sandbox_options(args.options.as_deref())?;
    crate::db::driver::validate_web_sandbox_jdbc(args)?;
    validate_and_sanitize_web_file_db(st, actor, args)?;
    validate_and_sanitize_web_transport(st, actor, &args.host, args.port, &mut args.transport)?;
    Ok(())
}

/// Dispatch one `invoke(cmd, args)` to the shared core. Mirrors the Tauri command bodies.
async fn dispatch(st: &AppState, actor: &User, cmd: &str, args: Value) -> Result<Value, InvokeError> {
    let conns = st.conns.as_ref();
    // ── Ownership gate ──────────────────────────────────────────────────────────────
    // Any command that references a live `connId`/`sessionId` (top-level or nested under `req`)
    // must be issued by the OWNER of that resource (admins may use any). Centralized here so every
    // db/ssh/sftp op is covered uniformly and a crafted id can't reach another user's connection.
    let is_large_value_cmd = matches!(
        cmd,
        "db_read_large_value_chunk" | "db_download_large_value" | "db_release_large_value"
    );
    for field in ["connId", "sourceConnId", "targetConnId"] {
        if let Some(conn_id) = args.get(field).and_then(Value::as_str) {
            if !owns_resource(&st.conn_owners, conn_id, actor) {
                if is_large_value_cmd {
                    return Err(InvokeError::with_status(
                        StatusCode::NOT_FOUND,
                        "connection not found",
                        "NotFound",
                        json!({}),
                    ));
                }
                return Err(InvokeError::not_found());
            }
        }
        if let Some(conn_id) = args.get("req").and_then(|r| r.get(field)).and_then(Value::as_str) {
            if !owns_resource(&st.conn_owners, conn_id, actor) {
                return Err(InvokeError::not_found());
            }
        }
    }
    if let Some(session_id) = args.get("sessionId").and_then(Value::as_str) {
        if !owns_resource(&st.ssh_owners, session_id, actor) {
            return Err("session not found".into());
        }
    }
    match cmd {
        "installation_settings" => to_json_val(&st.installation),
        // ── Connection lifecycle ────────────────────────────────────────────────
        "db_connect" => {
            let mut a: ConnectArgs = from_arg(&args, "args")?;
            validate_and_sanitize_web_connect_args(st, actor, &mut a)?;
            let dir = user_data_dir(st, actor);
            let _ = std::fs::create_dir_all(&dir);
            let managed = driver::connect_managed(&a, Some(dir.as_path())).await?;
            register_managed_transport_port(st, actor, &managed);
            let drv: Arc<dyn driver::Driver> = Arc::new(managed);
            let version = drv.test().await?;
            if let Err(err) = commands::run_init_script(drv.as_ref(), &a).await {
                drv.close();
                drop(drv);
                return Err(err.into());
            }
            let caps = drv.capabilities();
            let id = WEB_CONN_IDS.next();
            let liveness_sink: Arc<dyn crate::events::EventSink> = Arc::new(
                crate::server_ws::OwnedWsEventSink::new(st.ws.clone(), actor.id.to_string()),
            );
            conns.insert_from_args(id.clone(), drv, &a, Some(liveness_sink)).await;
            st.conn_owners.lock().unwrap().insert(id.clone(), actor.id); // record owner for the gate
            // MCP meta: the display name is a top-level sibling of `args` (sent only by the server
            // frontend; desktop ignores it); the engine string comes from the inner ConnectArgs.
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let db_type = args.get("args").and_then(|a| a.get("dbType")).and_then(Value::as_str).unwrap_or("");
            st.conn_meta.lock().unwrap().insert(id.clone(), (name.to_string(), db_type.to_string()));
            to_json_val(ConnectResult { conn_id: id, version, capabilities: caps })
        }
        "db_test_connection" => {
            let mut a: ConnectArgs = from_arg(&args, "args")?;
            validate_and_sanitize_web_connect_args(st, actor, &mut a)?;
            let dir = user_data_dir(st, actor);
            let _ = std::fs::create_dir_all(&dir);
            let started = Instant::now();
            let managed = driver::connect_managed(&a, Some(dir.as_path())).await?;
            register_managed_transport_port(st, actor, &managed);
            let version = managed.test().await?;
            managed.close();
            drop(managed);
            tokio::task::yield_now().await;
            Ok(json!({ "version": version, "latencyMs": started.elapsed().as_millis() as u64 }))
        }
        "db_test_connection_info" => {
            let mut a: ConnectArgs = from_arg(&args, "args")?;
            validate_and_sanitize_web_connect_args(st, actor, &mut a)?;
            let dir = user_data_dir(st, actor);
            let _ = std::fs::create_dir_all(&dir);
            to_json_val(commands::db_test_connection_info_core(a, Some(dir.as_path())).await?)
        }
        "db_change_expired_password" => {
            let mut a: ConnectArgs = from_arg(&args, "args")?;
            validate_and_sanitize_web_connect_args(st, actor, &mut a)?;
            let new_password = require(&args, "newPassword")?.to_string();
            let dir = user_data_dir(st, actor);
            let _ = std::fs::create_dir_all(&dir);
            let msg = commands::db_change_expired_password_core(a, new_password, Some(dir.as_path())).await?;
            Ok(Value::String(msg))
        }
        "db_unlock_writes" => {
            let conn_id = require(&args, "connId")?;
            let duration_secs = args
                .get("durationSecs")
                .and_then(Value::as_u64)
                .ok_or("`durationSecs` required")?;
            let reason = opt_str(&args, "reason").map(str::to_string);
            let password = opt_str(&args, "password").map(str::to_string);
            to_json_val(
                conns
                    .unlock_writes_with_password(conn_id, duration_secs, reason, password)
                    .await?,
            )
        }
        "db_lock_writes" => {
            let conn_id = require(&args, "connId")?;
            to_json_val(conns.lock_writes(conn_id).await?)
        }
        "db_write_unlock_state" => {
            let conn_id = require(&args, "connId")?;
            to_json_val(conns.write_unlock_state(conn_id).await?)
        }
        "db_connection_parameters" => {
            let conn_id = require(&args, "connId")?;
            to_json_val(conns.connection_parameters(conn_id).await?)
        }
        "db_test_transport" => {
            let transport_val: crate::db::transport::DbTransportConfig = from_arg(&args, "transport")?;
            let target_host = require(&args, "targetHost")?.to_string();
            let target_port = args
                .get("targetPort")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .ok_or("`targetPort` required")?;
            let mut transport_opt = Some(transport_val);
            validate_and_sanitize_web_transport(st, actor, &target_host, target_port, &mut transport_opt)?;
            let dir = user_data_dir(st, actor);
            let _ = std::fs::create_dir_all(&dir);
            let res = crate::db::transport::test_transport(
                transport_opt.as_ref().unwrap(),
                &target_host,
                target_port,
                Some(dir.as_path()),
            )
            .await?;
            to_json_val(res)
        }
        "db_disconnect" => {
            let conn_id = require(&args, "connId")?;
            st.conn_owners.lock().unwrap().remove(conn_id);
            st.conn_meta.lock().unwrap().remove(conn_id);
            st.sql_files.cancel_connection(conn_id);
            if conns.remove(conn_id).await { Ok(Value::Null) }
            else { Err(InvokeError::not_found()) }
        }

        // ── Query / pagination / explain ────────────────────────────────────────
        "db_query" => {
            let conn_id = require(&args, "connId")?;
            let sql = require(&args, "sql")?;
            let max_rows = u32_or(&args, "maxRows", 1000);
            let ns = opt_str(&args, "defaultNamespace");
            let started = Instant::now();
            match conns
                .query_in_session(
                    conn_id,
                    sql,
                    max_rows,
                    ns,
                    opt_str(&args, "executionId"),
                    args.get("timeoutMs").and_then(Value::as_u64),
                    opt_str(&args, "querySessionId"),
                )
                .await
            {
                Ok(mut result) => {
                    conns.externalize_large_values(
                        conn_id,
                        Some(actor.id),
                        &mut result,
                        crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD,
                    );
                    record_history(
                        st,
                        actor,
                        conn_id,
                        sql,
                        format!("{}ms", started.elapsed().as_millis()),
                        &args,
                        true,
                        result.rows_affected,
                        None,
                        None,
                        None,
                    );
                    to_json_val(result)
                }
                Err(err) => {
                    record_history(
                        st,
                        actor,
                        conn_id,
                        sql,
                        format!("{}ms", started.elapsed().as_millis()),
                        &args,
                        false,
                        None,
                        Some(err.to_string()),
                        None,
                        None,
                    );
                    Err(err.into())
                }
            }
        }
        "db_split_query" => {
            let driver = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(commands::split_query_core(driver.db_type(), require(&args, "sql")?)?)
        }
        "db_cancel_query" => {
            conns.cancel_query_in_session(require(&args, "connId")?, require(&args, "executionId")?, opt_str(&args,"querySessionId")).await?;
            Ok(Value::Null)
        }
        "db_open_query_session" => to_json_val(conns.open_query_session(require(&args,"connId")?).await?),
        "db_close_query_session" => {
            conns.close_query_session(require(&args,"connId")?,require(&args,"querySessionId")?).await?;Ok(Value::Null)
        }
        "db_query_session_ping" => {
            conns.touch_query_session(require(&args,"connId")?,require(&args,"querySessionId")?).await?;Ok(Value::Null)
        }
        "db_query_session_status" => to_json_val(conns.query_session_status(require(&args,"connId")?,require(&args,"querySessionId")?).await?),
        "db_query_session_transaction" => to_json_val(conns.query_session_transaction(require(&args,"connId")?,require(&args,"querySessionId")?,from_arg(&args,"action")?).await?),
        "db_query_page" => {
            let conn_id = require(&args, "connId")?;
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            let sql = require(&args, "sql")?;
            let limit = u32_or(&args, "limit", 1000);
            let offset = u32_or(&args, "offset", 0);
            let ns = opt_str(&args, "defaultNamespace");
            let mut result = if let Some(session) = opt_str(&args, "querySessionId") {
                conns.query_page_in_session(conn_id, session, sql, limit, offset, ns).await?
            } else {
                drv.paginated_query_with_default_namespace(sql, limit, offset, ns).await?
            };
            conns.externalize_large_values(conn_id, Some(actor.id), &mut result, crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD);
            to_json_val(result)
        }
        "db_explain" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            let sql = require(&args, "sql")?;
            let ns = opt_str(&args, "defaultNamespace");
            let built = crate::db::query_explain_sql::build_explain_sql_for_profile(
                drv.db_type(),
                drv.driver_profile(),
                sql,
            );
            match built.sql {
                Some(explain_sql) => to_json_val(
                    conns.query_in_session(require(&args,"connId")?,&explain_sql,1000,ns,None,None,opt_str(&args,"querySessionId")).await?,
                ),
                None => Err(match built.reason.as_deref() {
                    Some("unsupported") => InvokeError::structured("此引擎不支持执行计划", "Unsupported", json!({})),
                    Some("empty") => InvokeError::structured("没有可解释的 SQL", "QueryFailed", json!({})),
                    _ => InvokeError::structured("仅支持解释只读查询(SELECT/WITH/TABLE/VALUES)", "QueryFailed", json!({})),
                }),
            }
        }

        // ── Schema / structure introspection ────────────────────────────────────
        "db_schema_catalog" => {
            let driver=conns.get(require(&args,"connId")?).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(crate::db::metadata::catalog(driver.as_ref()).await?)
        }
        "db_schema_namespace" => {
            let driver=conns.get(require(&args,"connId")?).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(crate::db::metadata::namespace(driver.as_ref(),require(&args,"schema")?).await?)
        }
        "db_search_objects" => to_json_val(conns.search_metadata(require(&args,"connId")?,require(&args,"pattern")?,u32_or(&args,"limit",200) as usize,require(&args,"executionId")?).await?),
        "db_cancel_metadata" => {conns.cancel_metadata(require(&args,"connId")?,require(&args,"executionId")?).await?;Ok(Value::Null)}
        "db_schema" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            let mut out = Vec::new();
            for s in drv.list_schemas().await? {
                let tables = drv.list_tables(&s).await.unwrap_or_default();
                out.push((s, tables));
            }
            to_json_val(out)
        }
        "db_table_structure" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            let schema = opt_str(&args, "schema").unwrap_or("");
            to_json_val(drv.table_structure(schema, require(&args, "table")?).await?)
        }
        "db_column_catalog" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(crate::db::metadata::columns(drv.as_ref(), require(&args, "schema")?).await?)
        }
        "db_schema_columns" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(drv.schema_columns(require(&args, "schema")?).await?)
        }
        "db_schema_functions" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(drv.list_functions(require(&args, "schema")?).await?)
        }
        "db_object_source" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            let src = drv.object_source(require(&args, "schema")?, require(&args, "name")?, require(&args, "kind")?).await?;
            Ok(Value::String(src))
        }
        "db_er_model" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(drv.er_relations(require(&args, "schema")?).await?)
        }
        "db_keyspace_info" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(drv.keyspace_info(require(&args, "schema")?).await?)
        }

        // ── Table data preview / filtered query ─────────────────────────────────
        "db_table_preview" => {
            let conn_id = require(&args, "connId")?;
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            let schema = opt_str(&args, "schema");
            let table = require(&args, "table")?;
            let limit = u32_or(&args, "limit", 200);
            let offset = u32_or(&args, "offset", 0);
            let mut result = drv.table_data(schema, table, limit, offset).await?;
            conns.externalize_large_values(conn_id, Some(actor.id), &mut result, crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD);
            to_json_val(result)
        }
        "db_table_query" => {
            let conn_id = require(&args, "connId")?;
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            let mut result = drv.table_query(opt_str(&args, "schema"), require(&args, "table")?,
                opt_str(&args, "whereClause"), opt_str(&args, "orderBy"),
                u32_or(&args, "limit", 200), u32_or(&args, "offset", 0)).await?;
            conns.externalize_large_values(conn_id, Some(actor.id), &mut result, crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD);
            to_json_val(result)
        }
        "db_read_large_value_chunk" => {
            let conn_id = require(&args, "connId")?;
            let handle_id = require(&args, "handleId")?;
            let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
            let length = args.get("length").and_then(Value::as_u64).unwrap_or(65_536);
            let chunk = conns
                .read_large_value_chunk_checked(conn_id, Some(actor.id), handle_id, offset, length)
                .map_err(InvokeError::from_large_value)?;
            to_json_val(chunk)
        }
        "db_download_large_value" => {
            let conn_id = require(&args, "connId")?;
            let handle_id = require(&args, "handleId")?;
            // Web Server security red line: forbid writing to any local server filesystem path.
            if let Some(p) = args.get("path") {
                if !p.is_null() {
                    return Err(DbError::Unsupported(
                        "Writing large values to a server filesystem path is disabled in web server mode".into(),
                    )
                    .into());
                }
            }
            let (token, byte_length, mime_hint) = conns
                .issue_large_value_download_token_checked(conn_id, Some(actor.id), handle_id)
                .map_err(InvokeError::from_large_value)?;
            let download_url = format!("/api/db/large-value/{token}");
            to_json_val(crate::db::large_value::LargeValueDownloadResult {
                byte_length,
                mime_hint,
                path: None,
                download_token: Some(token),
                download_url: Some(download_url),
            })
        }
        "db_release_large_value" => {
            let conn_id = require(&args, "connId")?;
            let handle_id = require(&args, "handleId")?;
            conns
                .release_large_value_checked(conn_id, Some(actor.id), handle_id)
                .map_err(InvokeError::from_large_value)?;
            Ok(Value::Null)
        }

        // ── Grid edits (preview / apply) + Data-Compare sync batch ───────────────
        "db_preview_dml" => {
            let drv = conns.get(require(&args, "connId")?).await.ok_or_else(InvokeError::not_found)?;
            let req: EditRequest = from_arg(&args, "req")?;
            if !drv.capabilities().writable { return Err(InvokeError::structured("read-only engine", "Unsupported", json!({}))); }
            if matches!(drv.db_type(), crate::db::DatabaseType::Mongodb | crate::db::DatabaseType::Elasticsearch | crate::db::DatabaseType::Redis) {
                return Err(InvokeError::structured("editing via SQL DML is not supported for this engine", "Unsupported", json!({})));
            }
            Ok(Value::String(commands::build_sql(drv.db_type(), &req)?))
        }
        "db_apply_edits" => {
            let conn_id = require(&args, "connId")?;
            let reqs: Vec<EditRequest> = from_arg(&args, "reqs")?;
            commands::assert_edits_write_allowed(conns, conn_id, &reqs).await?;
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            let started = Instant::now();
            let affected = crate::db::write_ops::apply_edits(drv.as_ref(), &reqs).await?;
            let rollback_sql = history::build_edits_rollback_sql(drv.db_type(), &reqs);
            let summary_sql = reqs
                .iter()
                .filter_map(|r| commands::build_sql(drv.db_type(), r).ok())
                .collect::<Vec<_>>()
                .join(";\n");
            if !summary_sql.is_empty() {
                record_history(
                    st,
                    actor,
                    conn_id,
                    &summary_sql,
                    format!("{}ms", started.elapsed().as_millis()),
                    &args,
                    true,
                    Some(affected),
                    None,
                    Some("data_change"),
                    rollback_sql,
                );
            }
            Ok(json!(affected))
        }
        "db_exec_batch" => {
            let conn_id = require(&args, "connId")?;
            conns.assert_write_allowed(conn_id, "execute batch statements", None).await?;
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            if !drv.capabilities().writable { return Err(InvokeError::structured("read-only engine", "Unsupported", json!({}))); }
            if matches!(drv.db_type(), crate::db::DatabaseType::Mongodb | crate::db::DatabaseType::Elasticsearch | crate::db::DatabaseType::Redis) {
                return Err(InvokeError::structured("transactional batch execution is not supported for this engine", "Unsupported", json!({})));
            }
            let stmts: Vec<String> = from_arg::<Vec<String>>(&args, "statements")?
                .into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            if stmts.is_empty() { return Ok(json!(0u64)); }
            Ok(json!(drv.exec_batch(&stmts).await?))
        }
        "db_redis_edit" => {
            use crate::db::drivers::redis_command::{argv_to_command_string, build_confirmed_edit_argv, rows_affected_from_result};
            let conn_id = require(&args, "connId")?;
            conns.assert_write_allowed(conn_id, "redis edit", None).await?;
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            if drv.db_type() != crate::db::DatabaseType::Redis {
                return Err(InvokeError::structured("db_redis_edit 仅支持 Redis 引擎", "Unsupported", json!({})));
            }
            let edit = from_arg(&args, "edit")?;
            let confirm = args.get("confirm").and_then(Value::as_bool).unwrap_or(false);
            let argv = build_confirmed_edit_argv(&edit, confirm)?;
            let r = drv.query(&argv_to_command_string(&argv), 0).await?;
            Ok(json!(rows_affected_from_result(&r).unwrap_or(0)))
        }

        // ── Whole-DB SQL export (pure request/response; returns the script string) ─
        "db_export_database" => {
            let sql = commands::export_database_core(
                conns,
                require(&args, "connId")?.to_string(),
                require(&args, "database")?.to_string(),
                require(&args, "schema")?.to_string(),
                serde_json::from_value(args.get("selectedTables").cloned().unwrap_or(json!([]))).map_err(estr)?,
                serde_json::from_value(args.get("tableDdls").cloned().unwrap_or(json!({}))).map_err(estr)?,
                args.get("includeStructure").and_then(Value::as_bool).unwrap_or(false),
                args.get("includeData").and_then(Value::as_bool).unwrap_or(false),
                args.get("batchSize").and_then(Value::as_u64).map(|n| n as usize),
                args.get("rowLimit").and_then(Value::as_u64).map(|n| n.min(u32::MAX as u64) as u32),
            ).await?;
            Ok(Value::String(sql))
        }

        "db_sql_file_preview_bytes" | "db_run_sql_file_bytes" => {
            let user_dir = user_data_dir(st, actor);
            crate::server_sql_file::handle(
                st,
                actor.id,
                user_dir,
                cmd == "db_run_sql_file_bytes",
                args,
            )
            .await
        }
        "db_cancel_sql_file" => {
            st.sql_files.cancel(require(&args,"connId")?,require(&args,"executionId")?)?;
            Ok(Value::Null)
        }

        // Browser imports accept bounded bytes, never a renderer-provided server file path.
        "db_import_preview_bytes" | "db_import_table_bytes" => {
            use base64::{engine::general_purpose::STANDARD as B64, Engine};
            const MAX_WEB_IMPORT: usize = 8 * 1024 * 1024;
            let encoded = require(&args, "dataBase64")?;
            if encoded.len() > (MAX_WEB_IMPORT + 2) / 3 * 4 {
                return Err("Browser imports are limited to 8 MiB".into());
            }
            let bytes = B64.decode(encoded).map_err(|_| "Invalid import file encoding")?;
            if bytes.len() > MAX_WEB_IMPORT { return Err("Browser imports are limited to 8 MiB".into()); }
            let name = require(&args, "fileName")?;
            let options: Option<crate::db::table_import::ImportParseOptions> = serde_json::from_value(args.get("parseOptions").cloned().unwrap_or(Value::Null)).map_err(estr)?;
            let fingerprint: Option<String> = serde_json::from_value(args.get("sourceFingerprint").cloned().unwrap_or(Value::Null)).map_err(estr)?;
            if cmd == "db_import_preview_bytes" {
                let db_type: Option<crate::db::DatabaseType> = serde_json::from_value(args.get("dbType").cloned().unwrap_or(Value::Null)).map_err(estr)?;
                return to_json_val(crate::db::write_ops::import_preview_with_options_for_db(
                    name,
                    &bytes,
                    options.as_ref(),
                    db_type,
                )?);
            }
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema");
            conns.assert_write_allowed(conn_id, "import table", schema).await?;
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            let mappings = from_arg::<Vec<crate::db::table_import::ImportColumnMapping>>(&args, "mappings")?;
            let target_mode: crate::db::table_import::ImportTargetMode =
                serde_json::from_value(args.get("targetMode").cloned().filter(|v| !v.is_null()).unwrap_or(json!("existing"))).map_err(estr)?;
            let create_columns: Option<Vec<crate::db::table_import::InferredColumn>> =
                serde_json::from_value(args.get("createColumns").cloned().unwrap_or(Value::Null)).map_err(estr)?;
            let conflict_strategy: crate::db::table_import::ImportConflictStrategy =
                serde_json::from_value(args.get("conflictStrategy").cloned().filter(|v| !v.is_null()).unwrap_or(json!("abort"))).map_err(estr)?;
            let conflict_keys: Vec<String> =
                serde_json::from_value(args.get("conflictKeys").cloned().filter(|v| !v.is_null()).unwrap_or(json!([]))).map_err(estr)?;
            let continue_on_error = args.get("continueOnError").and_then(Value::as_bool).unwrap_or(false);
            let operation_id = opt_str(&args, "operationId").map(str::to_string);

            let table = require(&args, "table")?;
            let user_dir = user_data_dir(st, actor);
            let sink: Arc<dyn crate::events::EventSink> = Arc::new(
                crate::server_ws::OwnedWsEventSink::new(st.ws.clone(), actor.id.to_string()),
            );
            let op_handle = conns.operations().register(crate::db::task_history::RegisterOperation {
                operation_id,
                kind: crate::db::task_history::TaskKind::Import,
                title: format!("Import {table}"),
                conn_id: Some(conn_id.to_string()),
                owner_id: Some(actor.id),
                history_dir: Some(user_dir.clone()),
                sink: Some(sink),
            })?;
            let op_id = op_handle.operation_id().to_string();
            let cancel = op_handle.token();
            let exec_opts = crate::db::write_ops::ImportExecutionOptions {
                target_mode,
                create_columns,
                conflict_strategy,
                conflict_keys,
                continue_on_error,
                operation_id: Some(op_id.clone()),
            };
            let progress = |processed: u64, total: u64| {
                op_handle.report_progress("importing", processed, Some(total), None);
            };
            let res = crate::db::write_ops::import_bytes_advanced(
                drv.as_ref(),
                schema,
                table,
                name,
                &bytes,
                &mappings,
                require(&args, "mode")?,
                u32_or(&args, "batchSize", 500) as usize,
                args.get("allowDestructive").and_then(Value::as_bool).unwrap_or(false),
                options.as_ref(),
                fingerprint.as_deref(),
                &exec_opts,
                cancel,
                &progress,
            )
            .await;
            match res {
                Ok(mut summary) => {
                    summary.operation_id = Some(op_id);
                    if let Some(ref csv_err) = summary.error_csv_content {
                        let temp_dir = user_dir.join("export_tmp");
                        if std::fs::create_dir_all(&temp_dir).is_ok() {
                            let tmp_path = temp_dir.join(format!(
                                "import-errors-{}.csv",
                                crate::db::task_history::generate_csprng_hex_128()
                            ));
                            if std::fs::write(&tmp_path, csv_err.as_bytes()).is_ok() {
                                let token = conns.operations().issue_export_download_token(
                                    Some(actor.id),
                                    conn_id.to_string(),
                                    tmp_path,
                                    format!("{table}-import-errors.csv"),
                                    "text/csv; charset=utf-8".to_string(),
                                    csv_err.len() as u64,
                                );
                                summary.error_csv_download_url =
                                    Some(format!("/api/db/export-download/{token}"));
                                summary.error_csv_download_token = Some(token);
                            }
                        }
                    }
                    op_handle.complete(
                        summary.rows_imported as u64,
                        Some(summary.total_rows as u64),
                        Some(bytes.len() as u64),
                        Some(name.rsplit(['/', '\\']).next().unwrap_or(name).to_string()),
                        summary.error_csv_download_token.clone(),
                        summary.error_csv_download_url.clone(),
                    );
                    to_json_val(summary)
                }
                Err(crate::db::DbError::Cancelled) => {
                    op_handle.cancel_and_finish(Some("importing".into()), 0, None);
                    Err(crate::db::DbError::Cancelled.into())
                }
                Err(err) => {
                    op_handle.fail(Some("importing".into()), 0, None, err.to_string());
                    Err(err.into())
                }
            }
        }
        "db_transfer_table" => {
            let source_id = require(&args, "sourceConnId")?;
            let target_id = require(&args, "targetConnId")?;
            let source_schema = opt_str(&args, "sourceSchema");
            let target_schema = opt_str(&args, "targetSchema");
            conns.assert_write_allowed(target_id, "transfer table to target", target_schema).await?;
            let source = conns.get(source_id).await.ok_or_else(InvokeError::not_found)?;
            let target = conns.get(target_id).await.ok_or_else(InvokeError::not_found)?;
            let source_table = require(&args, "sourceTable")?;
            let target_table = require(&args, "targetTable")?;
            if source_id == target_id && source_schema == target_schema && source_table == target_table {
                return Err("Source and target must not be the same table".into());
            }
            let mappings = from_arg::<Vec<crate::db::transfer::TransferColumnMapping>>(&args, "mappings")?;
            let keys: Vec<String> = serde_json::from_value(args.get("upsertKeys").cloned().filter(|v| !v.is_null()).unwrap_or(json!([]))).map_err(estr)?;
            let result = crate::db::write_ops::transfer_table(source.as_ref(), source_schema, source_table,
                target.as_ref(), target_schema, target_table, &mappings, from_arg(&args, "mode")?, &keys,
                u32_or(&args, "batchSize", 1000) as usize,
                args.get("allowDestructive").and_then(Value::as_bool).unwrap_or(false), &|_, _| {}).await?;
            to_json_val(result)
        }

        // ── Whole-grid .xlsx export → bytes (server mode downloads in the browser) ───
        "db_export_xlsx_bytes" => {
            use base64::{engine::general_purpose::STANDARD as B64, Engine};
            let columns: Vec<String> = serde_json::from_value(args.get("columns").cloned().unwrap_or(json!([]))).map_err(estr)?;
            let rows: Vec<Vec<Value>> = serde_json::from_value(args.get("rows").cloned().unwrap_or(json!([]))).map_err(estr)?;
            // Bound the in-memory workbook build (whole sheet held in RAM + base64'd into JSON).
            const MAX_XLSX_CELLS: usize = 5_000_000;
            if rows.len().saturating_mul(columns.len().max(1)) > MAX_XLSX_CELLS {
                return Err("导出数据过大,请缩小范围后重试".into());
            }
            let sheet_name = args.get("sheetName").and_then(Value::as_str).map(str::to_string);
            let bytes = crate::db::xlsx_export::build_xlsx_workbook(&crate::db::xlsx_export::XlsxWorksheetData {
                sheet_name, columns, rows,
            }).map_err(estr)?;
            Ok(Value::String(B64.encode(&bytes)))
        }

        // ── Object administration (drop / rename / truncate / duplicate / source) ─
        "db_drop_object" => {
            let drv = commands::writable_drv(require(&args, "connId")?, conns).await?;
            let sql = db_admin_sql::build_drop_object_sql(DropObjectSqlOptions {
                database_type: drv.db_type(),
                object_type: from_arg::<DatabaseObjectType>(&args, "objectType")?,
                schema: opt_str(&args, "schema").map(str::to_string),
                name: require(&args, "name")?.to_string(),
            })?;
            Ok(json!(commands::drop_or_absent(drv.query(&sql, 0).await)?))
        }
        "db_drop_table_child_object" => {
            let drv = commands::writable_drv(require(&args, "connId")?, conns).await?;
            let sql = db_admin_sql::build_drop_table_child_object_sql(DropTableChildObjectSqlOptions {
                database_type: drv.db_type(),
                object_type: from_arg::<TableChildObjectType>(&args, "objectType")?,
                schema: opt_str(&args, "schema").map(str::to_string),
                table_name: require(&args, "table")?.to_string(),
                name: require(&args, "name")?.to_string(),
            })?;
            Ok(json!(commands::drop_or_absent(drv.query(&sql, 0).await)?))
        }
        "db_rename_object" => {
            let drv = commands::writable_drv(require(&args, "connId")?, conns).await?;
            let sql = db_admin_sql::build_rename_object_sql(RenameObjectSqlOptions {
                database_type: drv.db_type(),
                object_type: from_arg::<DatabaseObjectType>(&args, "objectType")?,
                schema: opt_str(&args, "schema").map(str::to_string),
                old_name: require(&args, "oldName")?.to_string(),
                new_name: require(&args, "newName")?.to_string(),
            })?;
            let r = drv.query(&sql, 0).await?;
            Ok(json!(r.rows_affected.unwrap_or(0)))
        }
        "db_truncate_table" => {
            let drv = commands::writable_drv(require(&args, "connId")?, conns).await?;
            let sql = db_admin_sql::build_truncate_table_sql(TableAdminSqlOptions {
                database_type: drv.db_type(),
                schema: opt_str(&args, "schema").map(str::to_string),
                table_name: require(&args, "table")?.to_string(),
            })?;
            let r = drv.query(&sql, 0).await?;
            Ok(json!(r.rows_affected.unwrap_or(0)))
        }
        "db_duplicate_table_structure" => {
            let drv = commands::writable_drv(require(&args, "connId")?, conns).await?;
            let sql = db_admin_sql::build_duplicate_table_structure_sql(DuplicateTableStructureSqlOptions {
                database_type: drv.db_type(),
                schema: opt_str(&args, "schema").map(str::to_string),
                source_name: require(&args, "source")?.to_string(),
                target_name: require(&args, "target")?.to_string(),
            })?;
            let r = drv.query(&sql, 0).await?;
            Ok(json!(r.rows_affected.unwrap_or(0)))
        }
        "db_save_object_source" => {
            let drv = commands::writable_drv(require(&args, "connId")?, conns).await?;
            let kind = require(&args, "kind")?;
            let object_type = ObjectSourceKind::parse(kind).ok_or_else(|| format!("unknown object kind: {kind}"))?;
            let sql = object_source_sql::build_executable_object_source_sql(EditableObjectSourceSqlInput {
                database_type: drv.db_type(),
                object_type,
                schema: opt_str(&args, "schema").map(str::to_string),
                name: require(&args, "name")?.to_string(),
                source: require(&args, "source")?.to_string(),
            })?;
            let r = drv.query(&sql, 0).await?;
            Ok(json!(r.rows_affected.unwrap_or(0)))
        }

        // ── History / snippets (per-user under the data volume: users/{id}/) ──────
        "db_history" => {
            let list = history::load_history(&user_data_dir(st, actor));
            let filter: Option<history::HistoryFilter> = args
                .get("filter")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value(v.clone()).map_err(estr))
                .transpose()?;
            let out = match filter {
                Some(f) => history::filter_history(&list, &f),
                None => list,
            };
            to_json_val(out)
        }
        "db_clear_history" => {
            let dir = user_data_dir(st, actor);
            let _guard = st.history_lock.lock().unwrap_or_else(|e| e.into_inner());
            history::save_history(&dir, &[]).map_err(estr)?;
            Ok(Value::Null)
        }
        "db_delete_history" => {
            let id = require(&args, "id")?;
            let dir = user_data_dir(st, actor);
            let _guard = st.history_lock.lock().unwrap_or_else(|e| e.into_inner());
            let list: Vec<HistoryEntry> = history::load_history(&dir)
                .into_iter().filter(|h| h.id != id).collect();
            history::save_history(&dir, &list).map_err(estr)?;
            Ok(Value::Null)
        }
        "db_delete_history_for_profile" => {
            let pid = require(&args, "profileId")?;
            let dir = user_data_dir(st, actor);
            let _guard = st.history_lock.lock().unwrap_or_else(|e| e.into_inner());
            let list: Vec<HistoryEntry> = history::load_history(&dir)
                .into_iter().filter(|h| h.profile_id.as_deref() != Some(pid)).collect();
            history::save_history(&dir, &list).map_err(estr)?;
            Ok(Value::Null)
        }
        "db_snippets" => {
            to_json_val(history::load_snippets(&user_data_dir(st, actor)))
        }
        "db_save_snippet" => {
            let mut snippet: SnippetEntry = from_arg(&args, "snippet")?;
            if snippet.id.is_empty() { snippet.id = WEB_SNIPPET_IDS.next(); }
            let dir = user_data_dir(st, actor);
            let _guard = st.history_lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut list = history::load_snippets(&dir);
            match list.iter_mut().find(|s| s.id == snippet.id) {
                Some(existing) => *existing = snippet,
                None => list.push(snippet),
            }
            history::save_snippets(&dir, &list).map_err(estr)?;
            Ok(Value::Null)
        }

        // ── SSH connection lifecycle (HTTP request/response; terminals stream over /ws) ──
        "ssh_test" => {
            let a: SshConnectArgs = from_arg(&args, "args")?;
            validate_web_ssh_connect_args(&a)?;
            to_json_val(test_connection(a).await)
        }
        "ssh_connect" => {
            let a: SshConnectArgs = from_arg(&args, "args")?;
            validate_web_ssh_connect_args(&a)?;
            let dir = user_data_dir(st, actor); // per-user known_hosts
            let _ = std::fs::create_dir_all(&dir);
            let (handle, fingerprint, forwarded, jump, host_key_trusted, disconnected) =
                connect_checked_with_health(&a, Some(dir.as_path())).await.map_err(estr)?;
            let session_id = WEB_SSH_IDS.next();
            st.ssh.insert_with_health_and_port(
                session_id.clone(),
                SshSession {
                    handle,
                    host: a.host.clone(),
                    user: a.user.clone(),
                    terms: std::collections::HashMap::new(),
                    forwarded,
                    _jump: jump,
                },
                disconnected,
                Some(a.port),
            ).await;
            st.ssh_owners.lock().unwrap().insert(session_id.clone(), actor.id); // record owner
            // MCP meta: display name is the top-level sibling of `args`; host from the ConnectArgs.
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            st.ssh_meta.lock().unwrap().insert(session_id.clone(), (name.to_string(), a.host.clone()));
            Ok(json!({
                "sessionId": session_id,
                "hostKeyFingerprint": fingerprint,
                "hostKeyTrusted": host_key_trusted,
            }))
        }
        "ssh_disconnect" => {
            let session_id = require(&args, "sessionId")?;
            st.ssh_owners.lock().unwrap().remove(session_id);
            st.ssh_meta.lock().unwrap().remove(session_id);
            st.ssh.remove_monitor(session_id).await;
            let sess = st.ssh.remove(session_id).await.ok_or("session not found")?;
            sess.lock().await.handle
                .disconnect(russh::Disconnect::ByApplication, "", "en").await.ok();
            Ok(Value::Null)
        }
        "ssh_trust_host" => {
            let host_port = require(&args, "hostPort")?.to_string();
            let fingerprint = require(&args, "fingerprint")?.to_string();
            let dir = user_data_dir(st, actor); // per-user known_hosts
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join("known_hosts");
            let mut map = std::fs::read_to_string(&path)
                .map(|s| crate::ssh::knownhosts::parse(&s)).unwrap_or_default();
            map.insert(host_port, fingerprint);
            std::fs::write(&path, crate::ssh::knownhosts::serialize(&map)).map_err(estr)?;
            Ok(Value::Null)
        }

        // ── Host info (request/response): live monitor frames ride the WS, but these one-shot
        //    queries (host summary + OS glyph) go over /api/invoke. ──
        "ssh_sysinfo" => Ok(Value::String(
            crate::ssh::monitor::ssh_sysinfo_core(require(&args, "sessionId")?.to_string(), &st.ssh).await.map_err(estr)?,
        )),
        "ssh_detect_os" => Ok(Value::String(
            crate::ssh::monitor::ssh_detect_os_core(require(&args, "sessionId")?.to_string(), &st.ssh).await.map_err(estr)?,
        )),

        // ── SFTP browse + file ops (request/response; download/upload are separate routes) ──
        "sftp_list" => to_json_val(
            crate::ssh::sftp::list_directory(&st.ssh, require(&args, "sessionId")?, require(&args, "path")?).await.map_err(estr)?,
        ),
        "sftp_realpath" => Ok(Value::String(
            crate::ssh::sftp::realpath(&st.ssh, require(&args, "sessionId")?, require(&args, "path")?).await.map_err(estr)?,
        )),
        "sftp_mkdir" => {
            crate::ssh::sftp::sftp_mkdir_core(&st.ssh, require(&args, "sessionId")?, require(&args, "path")?).await.map_err(estr)?;
            Ok(Value::Null)
        }
        "sftp_rename" => {
            crate::ssh::sftp::sftp_rename_core(&st.ssh, require(&args, "sessionId")?, require(&args, "from")?, require(&args, "to")?).await.map_err(estr)?;
            Ok(Value::Null)
        }
        "sftp_delete" => {
            crate::ssh::sftp::sftp_delete_core(&st.ssh, require(&args, "sessionId")?, require(&args, "path")?).await.map_err(estr)?;
            Ok(Value::Null)
        }
        "sftp_touch" => {
            crate::ssh::sftp::sftp_touch_core(&st.ssh, require(&args, "sessionId")?, require(&args, "path")?).await.map_err(estr)?;
            Ok(Value::Null)
        }
        "sftp_read_file" => to_json_val(
            crate::ssh::sftp::sftp_read_file_core(
                &st.ssh,
                require(&args, "sessionId")?.to_string(),
                require(&args, "path")?.to_string(),
                args.get("maxBytes").and_then(Value::as_u64),
            ).await.map_err(estr)?,
        ),
        "sftp_write_file" => {
            let mt = crate::ssh::sftp::sftp_write_file_core(
                &st.ssh,
                require(&args, "sessionId")?.to_string(),
                require(&args, "path")?.to_string(),
                require(&args, "content")?.to_string(),
                args.get("baseModified").and_then(Value::as_i64),
                args.get("mode").and_then(Value::as_u64).map(|m| m as u32),
            ).await.map_err(estr)?;
            Ok(json!(mt))
        }

        // ── 端口转发 / 隧道(L/R/D)。隧道注册表挂在共享 SessionManager 上;字节计数经 WS
        //    hub 以 `tunnel://{id}` 广播给订阅者。owner 隔离:tunnel_open 记录 owner、
        //    tunnel_list 按 owner 过滤、tunnel_close 校验 owner。tunnel_open 的 sessionId 已被
        //    顶部 owner 门控覆盖。 ──
        "tunnel_defaults" => {
            let session_id = require(&args, "sessionId")?.to_string();
            let defaults = crate::ssh::tunnel::tunnel_defaults_core(session_id, &st.ssh)
                .await
                .map_err(estr)?;
            to_json_val(defaults)
        }
        "tunnel_open" => {
            let session_id = require(&args, "sessionId")?.to_string();
            let spec: crate::ssh::tunnel::TunnelSpec = from_arg(&args, "spec")?;
            let sink: Arc<dyn EventSink> = st.ws.clone();
            let id = crate::ssh::tunnel::tunnel_open_core(session_id, spec, sink, &st.ssh)
                .await
                .map_err(estr)?;
            st.tunnel_owners.lock().unwrap().insert(id.clone(), actor.id); // record owner for the gate
            // Record bound loopback port for L/D tunnels so other users cannot piggyback via db_connect.
            if let Some(status) = st.ssh.tunnel_status_list().await.into_iter().find(|t| t.id == id) {
                if status.kind == "L" || status.kind == "D" {
                    if let Some((_, p)) = status.bind.rsplit_once(':') {
                        if let Ok(port) = p.parse::<u16>() {
                            if port > 0 {
                                st.active_tunnel_ports.lock().unwrap().insert(port, actor.id);
                                st.ssh_tunnel_ports.lock().unwrap().insert(id.clone(), port);
                            }
                        }
                    }
                }
            }
            Ok(Value::String(id))
        }
        "tunnel_close" => {
            let tunnel_id = require(&args, "tunnelId")?.to_string();
            if !owns_resource(&st.tunnel_owners, &tunnel_id, actor) {
                return Err("tunnel not found".into());
            }
            st.ssh.remove_tunnel(&tunnel_id).await;
            st.tunnel_owners.lock().unwrap().remove(&tunnel_id);
            if let Some(port) = st.ssh_tunnel_ports.lock().unwrap().remove(&tunnel_id) {
                st.active_tunnel_ports.lock().unwrap().remove(&port);
            }
            Ok(Value::Null)
        }
        "tunnel_list" => {
            let all = st.ssh.tunnel_status_list().await;
            let owners = st.tunnel_owners.lock().unwrap();
            // 非 admin 只见自己的隧道;admin 见全部(管理视角)。
            let visible: Vec<_> = all
                .into_iter()
                .filter(|t| actor.is_admin || owners.get(&t.id).is_some_and(|&o| o == actor.id))
                .collect();
            to_json_val(visible)
        }

        // Not exposed over web in M1 — the frontend degrades on this error (it keeps the
        // desktop-only `if (!isTauri())` guard for these, so server mode never calls them):
        //   • terminals / VNC  → arrive over WebSocket in M3 / M5
        //   • SFTP             → M4 (browse/download + HTML5 upload)
        //   • file-path/AppHandle commands (export_file, db_export_xlsx, db_import_*,
        //     db_sql_file_*) → operate on the USER's local filesystem, meaningless server-side
        //   • db_transfer_table → deferred to M3 (its progress stream needs the WS channel)
        //   • JDBC engines      → the Docker image ships no JRE/plugin jar (documented gap)
        // ── Agent runtime (owner-scoped) ────────────────────────────────────
        // The authenticated `User` is the only source of the owner id; any
        // `ownerId` inside the args is rejected by `StartTurnRequest`
        // (`deny_unknown_fields`).
        "agent_start_turn" => {
            let request: crate::agent::StartTurnRequest =
                serde_json::from_value(args.get("request").cloned().unwrap_or(Value::Null))
                    .map_err(|e| format!("invalid agent request: {e}"))?;
            let actor_ctx = crate::agent::ActorContext {
                owner_id: actor.id.to_string(),
            };
            let sink: Arc<dyn crate::agent::AgentEventSink> = Arc::new(
                crate::server_ws::OwnedWsAgentSink::new(st.ws.clone(), actor.id.to_string()),
            );
            let handle = st
                .agent
                .start_turn(actor_ctx, request, sink)
                .await
                .map_err(estr)?;
            to_json_val(handle)
        }
        "agent_respond" => {
            let turn_id = require(&args, "turnId")?.to_string();
            let response: crate::agent::ClientTurnResponse =
                serde_json::from_value(args.get("response").cloned().unwrap_or(Value::Null))
                    .map_err(|e| format!("invalid agent response: {e}"))?;
            let actor_ctx = crate::agent::ActorContext {
                owner_id: actor.id.to_string(),
            };
            st.agent
                .respond(actor_ctx, crate::agent::TurnHandle { turn_id }, response)
                .await
                .map_err(estr)?;
            Ok(Value::Null)
        }
        "agent_cancel" => {
            let turn_id = require(&args, "turnId")?.to_string();
            let actor_ctx = crate::agent::ActorContext {
                owner_id: actor.id.to_string(),
            };
            st.agent
                .cancel(actor_ctx, crate::agent::TurnHandle { turn_id })
                .await
                .map_err(estr)?;
            Ok(Value::Null)
        }

        // ── WU-05: Query editability & parameterized conditional batch update ─
        "db_analyze_query_editability" => {
            let conn_id = require(&args, "connId")?;
            let sql = require(&args, "sql")?;
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(crate::db::write_ops::analyze_query_editability(drv.as_ref(), sql).await?)
        }
        "db_execute_conditional_update" => {
            let conn_id = require(&args, "connId")?;
            let req: crate::db::dml::ConditionalUpdateRequest = from_arg(&args, "req")?;
            if !req.dry_run {
                conns
                    .assert_write_allowed(conn_id, "conditional batch update", req.schema.as_deref())
                    .await?;
            }
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(crate::db::write_ops::execute_conditional_update(drv.as_ref(), &req).await?)
        }

        // ── WU-07: Read-only DML change preview & SELECT * wildcard expansion ────
        "db_preview_dml_changes" => {
            let conn_id = require(&args, "connId")?;
            let sql = require(&args, "sql")?;
            let ns = opt_str(&args, "defaultNamespace");
            let max_rows = u32_or(&args, "maxRows", 100);
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            let mut preview = crate::db::dml_preview::preview_dml_changes_core(
                drv.as_ref(),
                sql,
                ns,
                max_rows,
            )
            .await?;
            conns.externalize_large_values(
                conn_id,
                Some(actor.id),
                &mut preview.sample,
                crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD,
            );
            to_json_val(preview)
        }
        "db_expand_wildcard" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema");
            let table = require(&args, "table")?;
            let alias = opt_str(&args, "tableAlias");
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(
                crate::db::dml_preview::expand_wildcard_core(drv.as_ref(), schema, table, alias)
                    .await?,
            )
        }

        // ── WU-08: Sandboxed SQL file library & dual-mode full-DB search ────────
        // Web Server security red line: SQL library root is strictly locked to
        // `<data_dir>/users/<actor.id>/sql_library`; arbitrary host `dir` paths are rejected.
        "db_sql_lib_list" => {
            if opt_str(&args, "dir").is_some() {
                return Err(DbError::Unsupported(
                    "Custom SQL library directory paths are disabled in web server mode".into(),
                )
                .into());
            }
            let root = user_data_dir(st, actor).join("sql_library");
            to_json_val(crate::db::sql_library::list_library_with_label(&root, Some("sql_library"))?)
        }
        "db_sql_lib_save_file" => {
            if opt_str(&args, "dir").is_some() {
                return Err(DbError::Unsupported(
                    "Custom SQL library directory paths are disabled in web server mode".into(),
                )
                .into());
            }
            let root = user_data_dir(st, actor).join("sql_library");
            let req = crate::db::sql_library::SqlLibrarySaveFileRequest {
                dir: None,
                path: require(&args, "path")?.to_string(),
                content: require(&args, "content")?.to_string(),
                connection_id: opt_str(&args, "connectionId").map(str::to_string),
                connection_name: opt_str(&args, "connectionName").map(str::to_string),
                schema: opt_str(&args, "schema").map(str::to_string),
                expected_updated_at: args.get("expectedUpdatedAt").and_then(Value::as_u64),
            };
            let saved = crate::db::sql_library::save_file(&root, &req)?;
            st.sql_lib_watchers.notify_if_watching(
                &actor.id.to_string(),
                &root,
                &saved.path,
                "modified",
            );
            to_json_val(saved)
        }
        "db_sql_lib_delete_file" => {
            if opt_str(&args, "dir").is_some() {
                return Err(DbError::Unsupported(
                    "Custom SQL library directory paths are disabled in web server mode".into(),
                )
                .into());
            }
            let root = user_data_dir(st, actor).join("sql_library");
            let path = require(&args, "path")?;
            let deleted = crate::db::sql_library::delete_file(&root, path)?;
            if deleted {
                st.sql_lib_watchers
                    .notify_if_watching(&actor.id.to_string(), &root, path, "deleted");
            }
            Ok(json!(deleted))
        }
        "db_sql_lib_save_folder" => {
            if opt_str(&args, "dir").is_some() {
                return Err(DbError::Unsupported(
                    "Custom SQL library directory paths are disabled in web server mode".into(),
                )
                .into());
            }
            let root = user_data_dir(st, actor).join("sql_library");
            let path = require(&args, "path")?;
            to_json_val(crate::db::sql_library::save_folder(&root, path)?)
        }
        "db_sql_lib_search_content" => {
            if opt_str(&args, "dir").is_some() {
                return Err(DbError::Unsupported(
                    "Custom SQL library directory paths are disabled in web server mode".into(),
                )
                .into());
            }
            let root = user_data_dir(st, actor).join("sql_library");
            let keyword = require(&args, "keyword")?;
            let max_results = u32_or(&args, "maxResults", 100) as usize;
            to_json_val(crate::db::sql_library::search_content(&root, keyword, max_results)?)
        }
        "db_sql_lib_watch_dir" => {
            if opt_str(&args, "dir").is_some() {
                return Err(DbError::Unsupported(
                    "Watching arbitrary host directories is disabled in web server mode".into(),
                )
                .into());
            }
            let scope = actor.id.to_string();
            if args.get("stop").and_then(Value::as_bool).unwrap_or(false) {
                st.sql_lib_watchers.stop(&scope);
                return to_json_val(crate::db::sql_library::SqlLibraryWatchStatus {
                    watching: false,
                    dir: String::new(),
                });
            }
            let root = user_data_dir(st, actor).join("sql_library");
            let sink: Arc<dyn EventSink> = Arc::new(
                crate::server_ws::OwnedWsEventSink::new(st.ws.clone(), scope.clone()),
            );
            let status = st.sql_lib_watchers.watch_with_label(
                scope,
                root,
                Some("sql_library".into()),
                sink,
                Duration::from_millis(250),
            )?;
            to_json_val(status)
        }
        "db_search_data" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema");
            let keyword = require(&args, "keyword")?;
            let tables: Option<Vec<String>> = args
                .get("tables")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value(v.clone()).map_err(estr))
                .transpose()?;
            let limit_per_table = u32_or(&args, "limitPerTable", 50);
            let execution_id = opt_str(&args, "executionId");
            to_json_val(
                conns
                    .search_data(
                        conn_id,
                        schema,
                        keyword,
                        tables.as_deref(),
                        limit_per_table,
                        execution_id,
                    )
                    .await?,
            )
        }
        "db_search_structure" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema");
            let keyword = require(&args, "keyword")?;
            let execution_id = opt_str(&args, "executionId");
            to_json_val(
                conns
                    .search_structure(conn_id, schema, keyword, execution_id)
                    .await?,
            )
        }

        // ── WU-06: DataGrid distinct values & foreign-key inline preview ────────
        "db_column_distinct_values" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema");
            let table = require(&args, "table")?;
            let column = require(&args, "column")?;
            let where_clause = opt_str(&args, "whereClause");
            let limit = u32_or(&args, "limit", crate::db::dialect::MAX_DISTINCT_VALUES_LIMIT);
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            to_json_val(
                commands::column_distinct_values_core(
                    drv.as_ref(),
                    schema,
                    table,
                    column,
                    where_clause,
                    limit,
                )
                .await?,
            )
        }
        "db_fetch_fk_preview" => {
            let conn_id = require(&args, "connId")?;
            let ref_schema = opt_str(&args, "refSchema");
            let ref_table = require(&args, "refTable")?;
            let key_pairs: Vec<(String, Value)> = from_arg(&args, "keyPairs")?;
            let drv = conns.get(conn_id).await.ok_or_else(InvokeError::not_found)?;
            let mut result = commands::fetch_fk_preview_core(
                drv.as_ref(),
                ref_schema,
                ref_table,
                &key_pairs,
            )
            .await?;
            conns.externalize_large_values(
                conn_id,
                Some(actor.id),
                &mut result,
                crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD,
            );
            to_json_val(result)
        }

        // ── WU-09: Native DDL, extended objects, dependencies, stats & 11 admin ops ─
        "db_table_ddl" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").unwrap_or("");
            let table = require(&args, "table")?;
            let include_storage = args
                .get("includeStorage")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            to_json_val(
                commands::table_ddl_core(conn_id, schema, table, include_storage, conns).await?,
            )
        }
        "db_list_extended_objects" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").unwrap_or("");
            to_json_val(commands::list_extended_objects_core(conn_id, schema, conns).await?)
        }
        "db_object_dependencies" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").unwrap_or("");
            let name = require(&args, "name")?;
            let object_type = opt_str(&args, "objectType");
            to_json_val(
                commands::object_dependencies_core(conn_id, schema, name, object_type, conns)
                    .await?,
            )
        }
        "db_table_stats" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").unwrap_or("");
            let table = require(&args, "table")?;
            to_json_val(commands::table_stats_core(conn_id, schema, table, conns).await?)
        }
        "db_create_database" => {
            let conn_id = require(&args, "connId")?;
            let name = require(&args, "name")?.to_string();
            let charset = opt_str(&args, "charset").map(str::to_string);
            let collation = opt_str(&args, "collation").map(str::to_string);
            let owner = opt_str(&args, "owner").map(str::to_string);
            Ok(json!(
                commands::create_database_core(conn_id, name, charset, collation, owner, conns)
                    .await?
            ))
        }
        "db_drop_database" => {
            let conn_id = require(&args, "connId")?;
            let name = require(&args, "name")?.to_string();
            let if_exists = args.get("ifExists").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!(
                commands::drop_database_core(conn_id, name, if_exists, conns).await?
            ))
        }
        "db_alter_database" => {
            let conn_id = require(&args, "connId")?;
            let name = require(&args, "name")?.to_string();
            let new_name = opt_str(&args, "newName").map(str::to_string);
            let charset = opt_str(&args, "charset").map(str::to_string);
            let collation = opt_str(&args, "collation").map(str::to_string);
            let owner = opt_str(&args, "owner").map(str::to_string);
            Ok(json!(
                commands::alter_database_core(conn_id, name, new_name, charset, collation, owner, conns)
                    .await?
            ))
        }
        // P0 Web Server security redline: `web_mode = true` restricts `db_attach_database` to `:memory:` ONLY.
        "db_attach_database" => {
            let conn_id = require(&args, "connId")?;
            let path = args.get("path").and_then(Value::as_str).unwrap_or("").to_string();
            let alias = require(&args, "alias")?.to_string();
            let read_only = args.get("readOnly").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!(
                commands::attach_database_core(conn_id, path, alias, read_only, true, conns)
                    .await?
            ))
        }
        "db_create_schema" => {
            let conn_id = require(&args, "connId")?;
            let name = require(&args, "name")?.to_string();
            let if_not_exists = args.get("ifNotExists").and_then(Value::as_bool).unwrap_or(false);
            let authorization = opt_str(&args, "authorization").map(str::to_string);
            Ok(json!(
                commands::create_schema_core(conn_id, name, if_not_exists, authorization, conns)
                    .await?
            ))
        }
        "db_drop_schema" => {
            let conn_id = require(&args, "connId")?;
            let name = require(&args, "name")?.to_string();
            let if_exists = args.get("ifExists").and_then(Value::as_bool).unwrap_or(false);
            let cascade = args.get("cascade").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!(
                commands::drop_schema_core(conn_id, name, if_exists, cascade, conns).await?
            ))
        }
        "db_empty_table" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").map(str::to_string);
            let table = require(&args, "table")?.to_string();
            Ok(json!(
                commands::empty_table_core(conn_id, schema, table, conns).await?
            ))
        }
        "db_duplicate_table_with_data" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").map(str::to_string);
            let source = require(&args, "source")?.to_string();
            let target = require(&args, "target")?.to_string();
            Ok(json!(
                commands::duplicate_table_with_data_core(conn_id, schema, source, target, conns)
                    .await?
            ))
        }
        "db_refresh_materialized_view" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").map(str::to_string);
            let name = require(&args, "name")?.to_string();
            let concurrently = args.get("concurrently").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!(
                commands::refresh_materialized_view_core(conn_id, schema, name, concurrently, conns)
                    .await?
            ))
        }
        "db_vacuum_table" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").map(str::to_string);
            let table = opt_str(&args, "table").map(str::to_string);
            let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
            let analyze = args.get("analyze").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!(
                commands::vacuum_table_core(conn_id, schema, table, full, analyze, conns).await?
            ))
        }
        "db_execute_procedure" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").map(str::to_string);
            let name = require(&args, "name")?.to_string();
            let kind = opt_str(&args, "kind").map(str::to_string);
            let params: Vec<crate::db::db_admin_sql::ProcedureParamValue> =
                serde_json::from_value(args.get("params").cloned().unwrap_or(json!([])))
                    .map_err(estr)?;
            let max_rows = u32_or(&args, "maxRows", 1000);
            let mut result = commands::execute_procedure_core(
                conn_id, schema, name, kind, params, max_rows, conns,
            )
            .await?;
            conns.externalize_large_values(
                conn_id,
                Some(actor.id),
                &mut result,
                crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD,
            );
            to_json_val(result)
        }

        // ── WU-11: Cross-connection Schema Diff & tamper-proof server plan deploy ──
        "db_prepare_schema_diff" => {
            let source_conn_id = require(&args, "sourceConnId")?;
            let target_conn_id = require(&args, "targetConnId")?;
            if !owns_resource(&st.conn_owners, source_conn_id, actor)
                || !owns_resource(&st.conn_owners, target_conn_id, actor)
            {
                return Err(InvokeError::not_found());
            }
            let source_schema = args
                .get("sourceSchema")
                .and_then(Value::as_str)
                .unwrap_or("");
            let target_schema = args
                .get("targetSchema")
                .and_then(Value::as_str)
                .unwrap_or("");
            let options: Option<crate::db::sql::schema_diff::SchemaDiffOptions> = match args.get("options") {
                Some(v) if !v.is_null() => Some(serde_json::from_value(v.clone()).map_err(estr)?),
                _ => None,
            };
            let snap = crate::db::schema_diff_runner::prepare_schema_diff_core(
                conns,
                Some(actor.id),
                source_conn_id,
                source_schema,
                target_conn_id,
                target_schema,
                options,
            )
            .await?;
            to_json_val(snap)
        }
        "db_build_schema_sync_plan" => {
            let diff_id = require(&args, "diffId")?;
            let (src_cid, tgt_cid) = conns
                .schema_diffs
                .diff_connections(diff_id, Some(actor.id), actor.is_admin)?;
            if !owns_resource(&st.conn_owners, &src_cid, actor)
                || !owns_resource(&st.conn_owners, &tgt_cid, actor)
            {
                return Err(InvokeError::not_found());
            }
            let selected_object_ids: Vec<String> = serde_json::from_value(
                args.get("selectedObjectIds").cloned().unwrap_or(json!([])),
            )
            .map_err(estr)?;
            let enable_rollback = args
                .get("enableRollback")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let plan = crate::db::schema_diff_runner::build_schema_sync_plan_core(
                conns,
                Some(actor.id),
                actor.is_admin,
                diff_id,
                selected_object_ids,
                enable_rollback,
            )
            .await?;
            to_json_val(plan)
        }
        "db_deploy_schema_sync" => {
            let diff_id = require(&args, "diffId")?;
            let plan_id = require(&args, "planId")?;
            let (src_cid, tgt_cid) = conns.schema_diffs.plan_connections(
                diff_id,
                plan_id,
                Some(actor.id),
                actor.is_admin,
            )?;
            if !owns_resource(&st.conn_owners, &src_cid, actor)
                || !owns_resource(&st.conn_owners, &tgt_cid, actor)
            {
                return Err(InvokeError::not_found());
            }
            let expected_target_fingerprint = require(&args, "expectedTargetFingerprint")?;
            let receipt = crate::db::schema_diff_runner::deploy_schema_sync_core(
                conns,
                Some(actor.id),
                actor.is_admin,
                diff_id,
                plan_id,
                expected_target_fingerprint,
            )
            .await?;
            to_json_val(receipt)
        }

        // ── WU-13: Unified data jobs & streaming export ──────────────────────
        "db_task_history_list" => {
            let limit = args.get("limit").and_then(Value::as_u64).map(|n| n as usize);
            let dir = user_data_dir(st, actor);
            to_json_val(conns.list_task_history(&dir, Some(actor.id), limit))
        }
        "db_task_cancel" => {
            let operation_id = require(&args, "operationId")?;
            let cancelled = conns
                .cancel_operation_checked(operation_id, Some(actor.id))
                .map_err(InvokeError::from_operation)?;
            Ok(json!(cancelled))
        }
        "db_start_export" => {
            let mut req: crate::db::streaming_export::StreamingExportRequest =
                from_arg(&args, "req")?;
            // Defense-in-depth ownership check on nested `req.connId`.
            if !owns_resource(&st.conn_owners, &req.conn_id, actor) {
                return Err(InvokeError::not_found());
            }
            // Web Server security red line: strictly ignore any client-supplied server path.
            req.path = None;
            let op_id = opt_str(&args, "operationId").map(str::to_string);
            let user_dir = user_data_dir(st, actor);
            let temp_dir = user_dir.join("export_tmp");
            let sink: Arc<dyn crate::events::EventSink> = Arc::new(
                crate::server_ws::OwnedWsEventSink::new(st.ws.clone(), actor.id.to_string()),
            );
            let res = crate::db::streaming_export::start_streaming_export(
                conns,
                req,
                op_id,
                Some(actor.id),
                Some(user_dir),
                crate::db::streaming_export::ExportDestination::Web {
                    temp_dir,
                    owner_id: actor.id,
                },
                Some(sink),
            )
            .await?;
            to_json_val(res)
        }

        // ── WU-10: Visual CREATE TABLE, multi-change ALTER TABLE & SQLite safe rebuild ─
        "db_preview_create_table" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema");
            let plan: crate::db::sql::table_alter::TableCreatePlan = from_arg(&args, "plan")?;
            to_json_val(commands::preview_create_table_core(conn_id, schema, &plan, conns).await?)
        }
        "db_apply_create_table" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema");
            let plan: crate::db::sql::table_alter::TableCreatePlan = from_arg(&args, "plan")?;
            to_json_val(commands::apply_create_table_core(conn_id, schema, &plan, conns).await?)
        }
        "db_preview_table_alter" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").unwrap_or("");
            let table = require(&args, "table")?;
            let plan: crate::db::sql::table_alter::TableStructureChangePlan =
                from_arg(&args, "plan")?;
            to_json_val(
                commands::preview_table_alter_core(conn_id, schema, table, &plan, conns).await?,
            )
        }
        "db_apply_table_alter" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema").unwrap_or("");
            let table = require(&args, "table")?;
            let plan: crate::db::sql::table_alter::TableStructureChangePlan =
                from_arg(&args, "plan")?;
            let expected_fingerprint = require(&args, "expectedFingerprint")?;
            to_json_val(
                commands::apply_table_alter_core(
                    conn_id,
                    schema,
                    table,
                    &plan,
                    expected_fingerprint,
                    conns,
                )
                .await?,
            )
        }

        // ── WU-12: Batch multi-table streaming Data Compare & truncation-safe sync ─
        "db_data_compare_batch" => {
            let req: crate::db::data_compare::BatchCompareRequest = from_arg(&args, "req")?;
            // Defense-in-depth ownership check on nested `req.sourceConnId` & `req.targetConnId`.
            if !owns_resource(&st.conn_owners, &req.source_conn_id, actor)
                || !owns_resource(&st.conn_owners, &req.target_conn_id, actor)
            {
                return Err(InvokeError::not_found());
            }
            let op_id = opt_str(&args, "operationId").map(str::to_string);
            let user_dir = user_data_dir(st, actor);
            let sink: Arc<dyn crate::events::EventSink> = Arc::new(
                crate::server_ws::OwnedWsEventSink::new(st.ws.clone(), actor.id.to_string()),
            );
            let res = crate::db::data_compare::run_batch_compare_core(
                conns,
                Some(actor.id),
                req,
                op_id,
                Some(user_dir),
                Some(sink),
            )
            .await?;
            to_json_val(res)
        }
        "db_build_data_compare_sync_sql" => {
            let compare_id = require(&args, "compareId")?;
            let (src_cid, tgt_cid, _tgt_schema) = crate::db::data_compare::global_store()
                .compare_connections(compare_id, Some(actor.id), actor.is_admin)?;
            if !owns_resource(&st.conn_owners, &src_cid, actor)
                || !owns_resource(&st.conn_owners, &tgt_cid, actor)
            {
                return Err(InvokeError::not_found());
            }
            let selection: Option<crate::db::data_compare::DataCompareSyncSelection> =
                match args.get("selection") {
                    Some(v) if !v.is_null() => Some(serde_json::from_value(v.clone()).map_err(estr)?),
                    _ => None,
                };
            let res = crate::db::data_compare::build_data_compare_sync_sql_core(
                conns,
                Some(actor.id),
                actor.is_admin,
                compare_id,
                selection,
            )
            .await?;
            to_json_val(res)
        }
        "db_apply_data_compare_sync" => {
            let compare_id = require(&args, "compareId")?;
            let (src_cid, tgt_cid, tgt_schema) = crate::db::data_compare::global_store()
                .compare_connections(compare_id, Some(actor.id), actor.is_admin)?;
            if !owns_resource(&st.conn_owners, &src_cid, actor)
                || !owns_resource(&st.conn_owners, &tgt_cid, actor)
            {
                return Err(InvokeError::not_found());
            }
            // Command-level WU-02 read-only gate before entering apply core.
            conns
                .assert_write_allowed(&tgt_cid, "apply data compare sync", Some(&tgt_schema))
                .await?;
            let selection: Option<crate::db::data_compare::DataCompareSyncSelection> =
                match args.get("selection") {
                    Some(v) if !v.is_null() => Some(serde_json::from_value(v.clone()).map_err(estr)?),
                    _ => None,
                };
            let op_id = opt_str(&args, "operationId").map(str::to_string);
            let user_dir = user_data_dir(st, actor);
            let sink: Arc<dyn crate::events::EventSink> = Arc::new(
                crate::server_ws::OwnedWsEventSink::new(st.ws.clone(), actor.id.to_string()),
            );
            let res = crate::db::data_compare::apply_data_compare_sync_core(
                conns,
                Some(actor.id),
                actor.is_admin,
                compare_id,
                selection,
                op_id,
                Some(user_dir),
                Some(sink),
            )
            .await?;
            to_json_val(res)
        }

        // ── WU-15: Multi-object structure + data transfer & query result transfer ─
        "db_plan_transfer" => {
            let req: crate::db::transfer_structure_plan::MultiObjectTransferPlanRequest =
                from_arg(&args, "req")?;
            if !owns_resource(&st.conn_owners, &req.source_conn_id, actor)
                || !owns_resource(&st.conn_owners, &req.target_conn_id, actor)
            {
                return Err(InvokeError::not_found());
            }
            let summary =
                crate::db::transfer_runner::plan_transfer_core(conns, Some(actor.id), req).await?;
            to_json_val(summary)
        }
        "db_start_transfer" => {
            let plan_id = require(&args, "planId")?;
            let (src_cid, tgt_cid) = crate::db::transfer_runner::transfer_plans()
                .plan_connections(plan_id, Some(actor.id), actor.is_admin)?;
            if !owns_resource(&st.conn_owners, &src_cid, actor)
                || !owns_resource(&st.conn_owners, &tgt_cid, actor)
            {
                return Err(InvokeError::not_found());
            }
            let expected_target_fingerprint = require(&args, "expectedTargetFingerprint")?;
            let op_id = opt_str(&args, "operationId").map(str::to_string);
            let user_dir = user_data_dir(st, actor);
            let sink: Arc<dyn crate::events::EventSink> = Arc::new(
                crate::server_ws::OwnedWsEventSink::new(st.ws.clone(), actor.id.to_string()),
            );
            let res = crate::db::transfer_runner::start_transfer_core(
                conns,
                Some(actor.id),
                actor.is_admin,
                plan_id,
                expected_target_fingerprint,
                op_id,
                Some(user_dir),
                Some(sink),
            )
            .await?;
            to_json_val(res)
        }
        "db_transfer_query_result" => {
            let req: crate::db::transfer_runner::QueryResultTransferRequest =
                from_arg(&args, "req")?;
            if !owns_resource(&st.conn_owners, &req.target_conn_id, actor) {
                return Err(InvokeError::not_found());
            }
            let op_id = opt_str(&args, "operationId").map(str::to_string);
            let user_dir = user_data_dir(st, actor);
            let sink: Arc<dyn crate::events::EventSink> = Arc::new(
                crate::server_ws::OwnedWsEventSink::new(st.ws.clone(), actor.id.to_string()),
            );
            let res = crate::db::transfer_runner::transfer_query_result_core(
                conns,
                Some(actor.id),
                req,
                op_id,
                Some(user_dir),
                Some(sink),
            )
            .await?;
            to_json_val(res)
        }

        // ── WU-14: Import DDL preview, SQL dump table inspection & multi-file SQL ─
        "db_preview_import_ddl" => {
            let conn_id = require(&args, "connId")?;
            let schema = opt_str(&args, "schema");
            let table = require(&args, "table")?;
            let columns: Vec<crate::db::table_import::InferredColumn> = from_arg(&args, "columns")?;
            let ddl = commands::preview_import_ddl_core(conn_id, schema, table, &columns, conns).await?;
            Ok(Value::String(ddl))
        }
        "db_inspect_sql_file_tables_bytes" => {
            crate::server_sql_file::handle_inspect_tables(st, args).await
        }
        "db_run_sql_files_bytes" => {
            let user_dir = user_data_dir(st, actor);
            crate::server_sql_file::handle_multi(st, actor.id, user_dir, args).await
        }

        other => Err(InvokeError::from(format!("command not exposed over web yet: {other}"))),
    }
}

// ── WebSocket streaming channel (M3) ────────────────────────────────────────────────────────

/// Cap on simultaneous WS connections — a coarse backstop against connection-flood DoS.
const MAX_WS_CONNECTIONS: usize = 128;
/// Cap on VNC sessions one WS connection may open (each spins a reader/writer/ticker + 20fps refresh).
const MAX_VNC_PER_CONN: usize = 8;
/// Cap on concurrent network scans one WS connection may run (each spins a bounded task pool).
const MAX_SCANS_PER_CONN: usize = 2;
/// Upper bound on a scan's requested concurrency (0 still means "use the default"); stops a client
/// from asking the server to open thousands of simultaneous sockets.
const MAX_SCAN_CONCURRENCY: u32 = 256;

/// `GET /ws` — the single streaming channel. Gated by the SAME session cookie as `/api/invoke`
/// plus a same-origin Origin check (browsers always send Origin on a WS handshake, so this blocks
/// cross-site WebSocket hijacking; the SameSite=Strict cookie already prevents the cookie itself
/// from riding a cross-site handshake). Rejected before the upgrade when unauthenticated.
async fn ws_handler(State(st): State<AppState>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    if !origin_ok(&headers) {
        return (StatusCode::FORBIDDEN, "bad origin").into_response();
    }
    let Some(token) = session_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "未登录").into_response();
    };
    let Some(user) = resolve_session(&st, &token) else {
        return (StatusCode::UNAUTHORIZED, "未登录").into_response();
    };
    if st.ws.conn_count() >= MAX_WS_CONNECTIONS {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many connections").into_response();
    }
    let owner_id = user.id.to_string();
    ws.on_upgrade(move |socket| handle_ws(socket, st, token, owner_id))
}

/// Topics that carry per-session/per-user data (terminal output, VNC frames, host monitor, scan
/// results with hit credentials, command history). The server subscribes the owning connection to
/// these inside the relevant cmd handler; clients must not be able to `sub` to them directly.
fn is_protected_topic(topic: &str) -> bool {
    const PREFIXES: [&str; 7] = [
        "term://", "history://", "vnc-init://", "vnc-rect://", "vnc-closed://", "monitor://", "scan://",
    ];
    PREFIXES.iter().any(|p| topic.starts_with(p))
}

/// Allow same-origin requests and Origin-absent ones (non-browser tools, e.g. the test client);
/// reject a present-but-mismatched Origin.
fn origin_ok(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else { return true };
    let origin_authority = origin.split("://").nth(1).unwrap_or("");
    matches!(headers.get(header::HOST).and_then(|v| v.to_str().ok()), Some(host) if host == origin_authority)
}

/// Drive one WS connection: a writer task drains the per-connection BOUNDED channel to the socket
/// while the reader loop handles sub/unsub/cmd/ping. Every `cmd` re-validates the session, so a
/// logout/deletion/expiry severs an established socket. On close the connection is unregistered
/// and any terminals it opened are closed (so a dropped browser tab doesn't leak remote shells).
async fn handle_ws(socket: WebSocket, st: AppState, token: String, owner_id: String) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(2048);
    let conn_id = st.ws.register(tx.clone(), Some(owner_id.clone()));
    // Terminals (session_id, chan_id) and VNC sessions opened on THIS connection — closed on
    // disconnect so a dropped browser tab doesn't leak remote shells / VNC streams.
    let opened: Arc<std::sync::Mutex<Vec<(String, String)>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let opened_vnc: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    // Scan ids + monitor session_ids started on THIS connection — cancelled/stopped on disconnect
    // so a dropped tab doesn't leave the server scanning the LAN or polling a host forever.
    let opened_scans: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let opened_monitors: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));

    let writer = tokio::spawn(async move {
        while let Some(env) = rx.recv().await {
            if ws_tx.send(Message::Text(env.to_string())).await.is_err() {
                break;
            }
        }
    });

    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Text(t) => {
                let Ok(env) = serde_json::from_str::<Value>(&t) else { continue };
                match env.get("type").and_then(Value::as_str) {
                    Some("sub") => if let Some(topic) = env.get("topic").and_then(Value::as_str) {
                        // `mcp-log://<scope>` realtime-log streams are client-subscribable but
                        // AUTHORIZED here (not by client trust): resolve the session and allow only
                        // the owner to sub their OWN id, or an admin to sub `all` / any user's id.
                        // A non-admin thus can't eavesdrop on `mcp-log://all` or another user's id.
                        let actor = resolve_session(&st, &token);
                        let authenticated = actor.is_some();
                        let allowed = actor.is_some_and(|actor| {
                            if let Some(scope) = topic.strip_prefix("mcp-log://") {
                                actor.is_admin || scope == actor.id.to_string()
                            } else {
                                // Sensitive streams remain server-subscribed by their command handlers.
                                !is_protected_topic(topic)
                            }
                        });
                        if allowed { st.ws.subscribe(conn_id, topic); }
                        // Optional receipt is backward compatible with fire-and-forget subscribers.
                        // Emit only AFTER registration so a subsequent HTTP request cannot overtake it.
                        if let Some(id) = env.get("id") {
                            let reply = if allowed {
                                json!({ "type": "reply", "id": id, "ok": true, "result": { "topic": topic } })
                            } else {
                                json!({ "type": "reply", "id": id, "ok": false, "error": if authenticated { "Subscription denied" } else { "Subscription session expired" } })
                            };
                            let _ = tx.try_send(reply);
                        }
                    },
                    Some("unsub") => if let Some(topic) = env.get("topic").and_then(Value::as_str) {
                        st.ws.unsubscribe(conn_id, topic);
                    },
                    Some("ping") => { let _ = tx.try_send(json!({ "type": "pong" })); }
                    Some("cmd") => {
                        // Re-validate on every command — an upgrade-time check alone would leave an
                        // established socket as a long-lived SSH control channel after logout.
                        let Some(actor) = resolve_session(&st, &token) else {
                            let _ = tx.try_send(json!({ "type": "reply", "id": env.get("id").cloned().unwrap_or(Value::Null), "ok": false, "error": "会话已失效,请重新登录" }));
                            break;
                        };
                        let cmd = env.get("cmd").and_then(Value::as_str).unwrap_or("").to_string();
                        let id = env.get("id").cloned().unwrap_or(Value::Null);
                        let cmd_args = env.get("args").cloned().unwrap_or_else(|| json!({}));
                        // Slow connect commands do blocking network I/O (TCP + handshake, up to
                        // ~25s) — run them OFF the reader loop so other cmds / ping / close on this
                        // same (singleton) socket aren't frozen while a host connects.
                        if matches!(cmd.as_str(), "vnc_connect" | "term_open") {
                            let (st2, tx2, op2, opv2, ops2, opm2, actor2) = (st.clone(), tx.clone(), opened.clone(), opened_vnc.clone(), opened_scans.clone(), opened_monitors.clone(), actor.clone());
                            tokio::spawn(async move {
                                handle_ws_cmd(&st2, conn_id, &actor2, &tx2, &cmd, id, &cmd_args, &op2, &opv2, &ops2, &opm2).await;
                            });
                        } else {
                            handle_ws_cmd(&st, conn_id, &actor, &tx, &cmd, id, &cmd_args, &opened, &opened_vnc, &opened_scans, &opened_monitors).await;
                        }
                    }
                    _ => {}
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    writer.abort();
    st.ws.unregister(conn_id);
    if !st.ws.has_owner_connections(&owner_id) {
        st.sql_lib_watchers.stop(&owner_id);
    }
    let terms = opened.lock().unwrap().clone();
    for (sid, cid) in terms {
        let _ = term_close_core(&st.ssh, &sid, &cid).await;
    }
    let vncs = opened_vnc.lock().unwrap().clone();
    for sid in vncs {
        st.vnc_owners.lock().unwrap().remove(&sid);
        let _ = vnc_close_core(&st.vnc, &sid);
    }
    // Cancel any scans this connection started, and stop any host monitors it was driving.
    let scans = opened_scans.lock().unwrap().clone();
    for scan_id in scans {
        st.scan.cancel(&scan_id).await;
    }
    let monitors = opened_monitors.lock().unwrap().clone();
    for session_id in monitors {
        st.ssh.remove_monitor(&session_id).await;
    }
}

/// Handle a `cmd` envelope (the streaming commands that don't fit request/response), replying
/// `{type:"reply", id, ok, result|error}`. term_open subscribes the originating connection to
/// `term://{chanId}` via the core's `on_open` hook — BEFORE the owner task can emit — so no early
/// output is lost, and to `history://{sessionId}` for the command-audit stream.
#[allow(clippy::too_many_arguments)]
async fn handle_ws_cmd(
    st: &AppState,
    conn_id: u64,
    actor: &User,
    tx: &tokio::sync::mpsc::Sender<Value>,
    cmd: &str,
    id: Value,
    args: &Value,
    opened: &std::sync::Mutex<Vec<(String, String)>>,
    opened_vnc: &std::sync::Mutex<Vec<String>>,
    opened_scans: &std::sync::Mutex<Vec<String>>,
    opened_monitors: &std::sync::Mutex<Vec<String>>,
) {
    let actor_admin = actor.is_admin;
    let sid = || args.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();
    let cid = || args.get("chanId").and_then(Value::as_str).unwrap_or("").to_string();
    // Ownership gate (WS): terminal/monitor commands act on an SSH `sessionId`; vnc pointer/key/close
    // act on a VNC `sessionId`. The owner (or an admin) only — same rule as the HTTP dispatch gate.
    let ws_owned = match cmd {
        "term_open" | "term_write" | "term_resize" | "term_close" | "monitor_start" | "monitor_stop" =>
            owns_resource(&st.ssh_owners, &sid(), actor),
        "vnc_pointer" | "vnc_key" | "vnc_close" => owns_resource(&st.vnc_owners, &sid(), actor),
        _ => true,
    };
    let result: Result<Value, String> = if !ws_owned {
        Err("资源不存在或无权访问".to_string())
    } else { match cmd {
        "term_open" => {
            let session_id = sid();
            let cols = u32_or(args, "cols", 80);
            let rows = u32_or(args, "rows", 24);
            st.ws.subscribe(conn_id, &format!("history://{session_id}"));
            let sink: Arc<dyn EventSink> = st.ws.clone();
            let hub = st.ws.clone();
            match term_open_core(session_id.clone(), cols, rows, sink, &st.ssh, |chan_id| {
                hub.subscribe(conn_id, &format!("term://{chan_id}"));
            }).await {
                Ok(chan_id) => {
                    opened.lock().unwrap().push((session_id, chan_id.clone()));
                    Ok(json!({ "chanId": chan_id }))
                }
                Err(e) => Err(e.to_string()),
            }
        }
        "term_write" => term_write_core(&st.ssh, &sid(), &cid(),
            args.get("dataBase64").and_then(Value::as_str).unwrap_or(""))
            .await.map(|_| Value::Null).map_err(|e| e.to_string()),
        "term_resize" => term_resize_core(&st.ssh, &sid(), &cid(),
            u32_or(args, "cols", 80), u32_or(args, "rows", 24))
            .await.map(|_| Value::Null).map_err(|e| e.to_string()),
        "term_close" => {
            let (s, c) = (sid(), cid());
            opened.lock().unwrap().retain(|(os, oc)| !(os == &s && oc == &c));
            st.ws.unsubscribe(conn_id, &format!("term://{c}"));
            term_close_core(&st.ssh, &s, &c).await.map(|_| Value::Null).map_err(|e| e.to_string())
        }

        // ── VNC over WS (M5): connect streams vnc-init/rect/closed; pointer/key drive input ──
        "vnc_connect" if opened_vnc.lock().unwrap().len() >= MAX_VNC_PER_CONN => {
            Err("VNC 会话数已达上限".to_string())
        }
        "vnc_connect" => {
            let host = args.get("host").and_then(Value::as_str).unwrap_or("").to_string();
            let port = args.get("port").and_then(Value::as_u64).unwrap_or(5900) as u16;
            let password = args.get("password").and_then(Value::as_str).unwrap_or("").to_string();
            let sink: Arc<dyn EventSink> = st.ws.clone();
            let hub = st.ws.clone();
            match vnc_connect_core(host, port, password, sink, st.vnc.clone(), |vid| {
                hub.subscribe(conn_id, &format!("vnc-init://{vid}"));
                hub.subscribe(conn_id, &format!("vnc-rect://{vid}"));
                hub.subscribe(conn_id, &format!("vnc-closed://{vid}"));
            }).await {
                Ok(vid) => {
                    opened_vnc.lock().unwrap().push(vid.clone());
                    st.vnc_owners.lock().unwrap().insert(vid.clone(), actor.id); // record owner
                    Ok(json!({ "sessionId": vid }))
                }
                Err(e) => Err(e.to_string()),
            }
        }
        "vnc_pointer" => vnc_pointer_core(
            &st.vnc, &sid(),
            args.get("mask").and_then(Value::as_u64).unwrap_or(0) as u8,
            args.get("x").and_then(Value::as_u64).unwrap_or(0) as u16,
            args.get("y").and_then(Value::as_u64).unwrap_or(0) as u16,
        ).map(|_| Value::Null).map_err(|e| e.to_string()),
        "vnc_key" => vnc_key_core(
            &st.vnc, &sid(),
            args.get("down").and_then(Value::as_bool).unwrap_or(false),
            args.get("keysym").and_then(Value::as_u64).unwrap_or(0) as u32,
        ).map(|_| Value::Null).map_err(|e| e.to_string()),
        "vnc_close" => {
            let s = sid();
            opened_vnc.lock().unwrap().retain(|x| x != &s);
            st.vnc_owners.lock().unwrap().remove(&s);
            st.ws.unsubscribe(conn_id, &format!("vnc-init://{s}"));
            st.ws.unsubscribe(conn_id, &format!("vnc-rect://{s}"));
            st.ws.unsubscribe(conn_id, &format!("vnc-closed://{s}"));
            vnc_close_core(&st.vnc, &s).map(|_| Value::Null).map_err(|e| e.to_string())
        }

        // ── System monitor over WS (M3+): subscribe the live frames topic, then start the loop ──
        "monitor_start" => {
            let session_id = sid();
            let interval_ms = args.get("intervalMs").and_then(Value::as_u64).unwrap_or(2000);
            st.ws.subscribe(conn_id, &format!("monitor://{session_id}"));
            // Track so a dropped tab's monitor loop is stopped on disconnect (no orphan polling).
            { let mut m = opened_monitors.lock().unwrap(); if !m.contains(&session_id) { m.push(session_id.clone()); } }
            let sink: Arc<dyn EventSink> = st.ws.clone();
            crate::ssh::monitor::monitor_start_core(session_id, interval_ms, sink, &st.ssh)
                .await.map(|_| Value::Null).map_err(|e| e.to_string())
        }
        "monitor_stop" => {
            let session_id = sid();
            st.ws.unsubscribe(conn_id, &format!("monitor://{session_id}"));
            opened_monitors.lock().unwrap().retain(|s| s != &session_id);
            st.ssh.remove_monitor(&session_id).await;
            Ok(Value::Null)
        }

        // ── Network scan over WS (admin-only): scanning the server's LAN + brute-forcing creds is
        //    a privileged server-side network operation, so a non-admin must not start it. ──
        "scan_start" if !actor_admin => Err("仅管理员可发起网络扫描".to_string()),
        "scan_start" if opened_scans.lock().unwrap().len() >= MAX_SCANS_PER_CONN =>
            Err("并发扫描数已达上限".to_string()),
        "scan_start" => {
            for topic in ["scan://progress", "scan://found", "scan://log", "scan://done"] {
                st.ws.subscribe(conn_id, topic);
            }
            let sink: Arc<dyn EventSink> = st.ws.clone();
            match serde_json::from_value::<crate::scan::commands::ScanArgs>(args.get("args").cloned().unwrap_or(Value::Null)) {
                Ok(mut a) => {
                    a.concurrency = a.concurrency.min(MAX_SCAN_CONCURRENCY); // 0 = default; clamp the upper bound
                    match crate::scan::commands::scan_start_core(a, sink, st.scan.clone()).await {
                        Ok(scan_id) => {
                            opened_scans.lock().unwrap().push(scan_id.clone());
                            Ok(Value::String(scan_id))
                        }
                        Err(e) => Err(e.to_string()),
                    }
                }
                Err(e) => Err(e.to_string()),
            }
        }
        "scan_cancel" if !actor_admin => Err("仅管理员可操作网络扫描".to_string()),
        "scan_cancel" => {
            let scan_id = args.get("scanId").and_then(Value::as_str).unwrap_or("");
            st.scan.cancel(scan_id).await;
            opened_scans.lock().unwrap().retain(|s| s != scan_id);
            Ok(Value::Null)
        }

        other => Err(format!("ws command not supported: {other}")),
    } };
    // Fire-and-forget commands carry no `id` (vnc_pointer/key) — don't generate reply traffic for
    // every mouse event. Commands with an id always get a reply.
    if !id.is_null() {
        let reply = match result {
            Ok(v) => json!({ "type": "reply", "id": id, "ok": true, "result": v }),
            Err(e) => json!({ "type": "reply", "id": id, "ok": false, "error": e }),
        };
        let _ = tx.try_send(reply);
    }
}

// ── SFTP binary transfer endpoints (M4) ──────────────────────────────────────────────────────

/// Resolve the caller's user from the session cookie, or None. Shared by the SFTP binary routes
/// (which, like /api/invoke, must be gated AND ownership-checked against the SSH session).
fn authed_user(st: &AppState, headers: &HeaderMap) -> Option<User> {
    session_token(headers).as_deref().and_then(|t| resolve_session(st, t))
}

/// Build an RFC 6266 `Content-Disposition: attachment` value with both an ASCII `filename=`
/// fallback (control/quote/non-ASCII → `_`) and a UTF-8 `filename*=` (RFC 5987 percent-encoded),
/// so non-ASCII names (中文/emoji) download correctly and no control char can inject a header.
fn content_disposition_attachment(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii() && !c.is_control() && c != '"' && c != '\\' { c } else { '_' })
        .collect();
    let ascii = if ascii.trim().is_empty() { "download".to_string() } else { ascii };
    let mut enc = String::new();
    for &b in name.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => enc.push(b as char),
            _ => enc.push_str(&format!("%{b:02X}")),
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{enc}")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadQuery {
    session_id: String,
    path: String,
}

/// `GET /api/db/large-value/:token` — stream an externalized large value to its authenticated owner.
/// Validates BOTH the `authed_user` session Cookie AND `token.owner_id == user.id` before consuming
/// the one-time token (unauthorized attempts return 403 without burning the owner's token).
async fn large_value_download_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(token): AxumPath<String>,
) -> Response {
    use crate::db::large_value::{extension_for_mime, LargeValueAccessError};

    let Some(user) = authed_user(&st, &headers) else {
        return (StatusCode::UNAUTHORIZED, "未登录").into_response();
    };
    let (data, mime_hint, _is_binary) = match st
        .conns
        .consume_large_value_download_token(&token, Some(user.id))
    {
        Ok(entry) => entry,
        Err(LargeValueAccessError::Forbidden(msg)) => {
            return (StatusCode::FORBIDDEN, msg).into_response();
        }
        Err(LargeValueAccessError::NotFound(msg)) => {
            return (StatusCode::NOT_FOUND, msg).into_response();
        }
    };

    let total_len = data.len();
    let ext = extension_for_mime(&mime_hint);
    let cd = content_disposition_attachment(&format!("large-value.{ext}"));
    let content_type = if mime_hint.contains('\r') || mime_hint.contains('\n') {
        "application/octet-stream".to_string()
    } else {
        mime_hint
    };

    const STREAM_CHUNK: usize = 64 * 1024;
    let total_chunks = (total_len + STREAM_CHUNK - 1) / STREAM_CHUNK;
    let data_for_stream = data.clone();
    let stream = futures_util::stream::iter((0..total_chunks.max(1)).map(move |idx| {
        let start = idx * STREAM_CHUNK;
        let end = (start + STREAM_CHUNK).min(data_for_stream.len());
        Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&data_for_stream[start..end]))
    }));

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, cd)
        .header(header::CONTENT_LENGTH, total_len.to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "stream error").into_response())
}

/// `GET /api/db/export-download/:token` — stream a Web streaming export artifact to its
/// authenticated owner (`WU-13`). Validates BOTH the `authed_user` session Cookie AND
/// `token.owner_id == user.id` before consuming the one-time token, then deletes the
/// temporary file immediately once the response stream finishes or drops.
async fn export_download_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(token): AxumPath<String>,
) -> Response {
    use crate::db::task_history::OperationAccessError;
    use tokio::io::AsyncReadExt;

    let Some(user) = authed_user(&st, &headers) else {
        return (StatusCode::UNAUTHORIZED, "未登录").into_response();
    };
    let ticket = match st
        .conns
        .consume_export_download_token(&token, Some(user.id))
    {
        Ok(t) => t,
        Err(OperationAccessError::Forbidden(msg)) => {
            return (StatusCode::FORBIDDEN, msg).into_response();
        }
        Err(OperationAccessError::NotFound(msg) | OperationAccessError::Invalid(msg)) => {
            return (StatusCode::NOT_FOUND, msg).into_response();
        }
    };

    let file = match tokio::fs::File::open(ticket.path()).await {
        Ok(f) => f,
        Err(_) => {
            return (StatusCode::NOT_FOUND, "export file no longer available").into_response();
        }
    };
    let file_len = file
        .metadata()
        .await
        .map(|m| m.len())
        .unwrap_or(ticket.bytes_written);
    let cd = content_disposition_attachment(&ticket.file_name);
    let content_type = if ticket.content_type.contains('\r') || ticket.content_type.contains('\n') {
        "application/octet-stream".to_string()
    } else {
        ticket.content_type.clone()
    };

    const STREAM_CHUNK: usize = 64 * 1024;
    // Move `ticket` into the unfold stream state so its RAII Drop removes the temp file
    // deterministically as soon as the stream ends or is dropped by client disconnect.
    let stream = futures_util::stream::unfold(
        (file, ticket, vec![0u8; STREAM_CHUNK]),
        |(mut file, ticket, mut buf)| async move {
            match file.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    let chunk = Bytes::copy_from_slice(&buf[..n]);
                    Some((Ok::<Bytes, std::io::Error>(chunk), (file, ticket, buf)))
                }
                Err(err) => Some((Err(err), (file, ticket, buf))),
            }
        },
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, cd)
        .header(header::CONTENT_LENGTH, file_len.to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "stream error").into_response())
}

/// `GET /api/sftp/download?sessionId=&path=` — read the remote file and stream it to the browser
/// as an attachment (the browser's own download UI shows progress). Buffers fully (Phase-1 LAN).
async fn sftp_download_handler(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<DownloadQuery>) -> Response {
    let Some(user) = authed_user(&st, &headers) else {
        return (StatusCode::UNAUTHORIZED, "未登录").into_response();
    };
    if !owns_resource(&st.ssh_owners, &q.session_id, &user) {
        return (StatusCode::BAD_REQUEST, "session not found").into_response();
    }
    match crate::ssh::sftp::read_remote_bytes(&st.ssh, &q.session_id, &q.path).await {
        Ok(bytes) => {
            let cd = content_disposition_attachment(q.path.rsplit('/').next().unwrap_or("download"));
            (
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                    (header::CONTENT_DISPOSITION, cd),
                ],
                bytes,
            ).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

fn upload_field_err(e: axum::extract::multipart::MultipartError) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("读取上传字段失败: {e}") }))).into_response()
}

/// `POST /api/sftp/upload` (multipart: sessionId, remotePath, file) — receive the browser-picked
/// file and write it to the remote path over SFTP (the HTML5 upload that replaces Tauri's native
/// drag-drop / local-path upload).
async fn sftp_upload_handler(State(st): State<AppState>, headers: HeaderMap, mut multipart: Multipart) -> Response {
    let Some(user) = authed_user(&st, &headers) else {
        return (StatusCode::UNAUTHORIZED, "未登录").into_response();
    };
    let (mut session_id, mut remote_path) = (String::new(), String::new());
    loop {
        // Surface a multipart parse error as 400 rather than silently stopping with a half-read
        // body (which could otherwise write a truncated file).
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("multipart 解析失败: {e}") }))).into_response(),
        };
        match field.name() {
            Some("sessionId") => match field.text().await { Ok(v) => session_id = v, Err(e) => return upload_field_err(e) },
            Some("remotePath") => match field.text().await { Ok(v) => remote_path = v, Err(e) => return upload_field_err(e) },
            // STREAM the file straight to SFTP chunk-by-chunk — never buffer the whole file in
            // memory, so multi-GB uploads work without OOM or a size cap. The frontend appends the
            // fields in order (sessionId, remotePath, file), so the path is known by now.
            Some("file") => {
                if session_id.is_empty() || remote_path.is_empty() {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": "file 字段需在 sessionId/remotePath 之后" }))).into_response();
                }
                if !owns_resource(&st.ssh_owners, &session_id, &user) {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": "session not found" }))).into_response();
                }
                use futures_util::StreamExt;
                let stream = field.map(|r| r.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string())));
                return match crate::ssh::sftp::write_remote_stream(&st.ssh, &session_id, &remote_path, stream, st.max_upload_bytes).await {
                    Ok(n) => Json(json!({ "ok": true, "bytes": n })).into_response(),
                    Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
                };
            }
            _ => {}
        }
    }
    (StatusCode::BAD_REQUEST, Json(json!({ "error": "缺少文件" }))).into_response()
}

// SPA fallback: serve a dist asset if it exists, else index.html with the server flag injected
// (so the frontend routes calls over HTTP instead of falling back to mock data).
async fn spa(State(st): State<AppState>, uri: Uri) -> Response {
    if let Some(file) = safe_asset_path(st.static_dir.as_ref(), uri.path()) {
        if let Ok(bytes) = tokio::fs::read(&file).await {
            return ([(header::CONTENT_TYPE, mime_of(&file))], bytes).into_response();
        }
    }
    match tokio::fs::read_to_string(st.static_dir.join("index.html")).await {
        Ok(html) => Html(inject_flag(&html)).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "UI not built — run `npm run build` first").into_response(),
    }
}

/// Resolve a request path to a real file STRICTLY inside `static_dir`, or `None`.
///
/// A `contains("..")` check is not enough: on Windows `dir.join("C:/Windows/x")` *replaces*
/// `dir` (absolute joins win), and a symlink inside `dist` can point outside. So we canonicalize
/// both the base and the candidate and require true prefix containment — the only robust guard
/// against path traversal. Non-existent paths (SPA client routes like `/vault`) canonicalize to
/// an error and fall through to index.html, which is the correct SPA behavior.
fn safe_asset_path(static_dir: &Path, req_path: &str) -> Option<PathBuf> {
    let rel = req_path.trim_start_matches('/');
    if rel.is_empty() || rel.contains("..") || rel.contains('\\') { return None; }
    let base = std::fs::canonicalize(static_dir).ok()?;
    let full = std::fs::canonicalize(base.join(rel)).ok()?;
    if full.starts_with(&base) && full.is_file() { Some(full) } else { None }
}

fn inject_flag(html: &str) -> String {
    let tag = "<script>window.__CATIO_SERVER__=true</script>";
    match html.find("</head>") {
        Some(i) => format!("{}{}{}", &html[..i], tag, &html[i..]),
        None => format!("{tag}{html}"),
    }
}

fn mime_of(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("woff2") => "font/woff2",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::{content_disposition_attachment, safe_asset_path};
    use std::fs;

    #[test]
    fn content_disposition_handles_ascii_and_unicode() {
        // ASCII stays as filename=, no filename* surprises break it.
        let cd = content_disposition_attachment("report.csv");
        assert!(cd.starts_with("attachment; filename=\"report.csv\""));
        assert!(cd.contains("filename*=UTF-8''report.csv"));

        // Non-ASCII → underscore fallback + percent-encoded UTF-8 filename*.
        let cd = content_disposition_attachment("报告.csv");
        assert!(cd.contains("filename=\"__.csv\""), "ascii fallback: {cd}");
        assert!(cd.contains("filename*=UTF-8''%E6%8A%A5%E5%91%8A.csv"), "utf8: {cd}");

        // Control chars / quotes can't inject a header.
        let cd = content_disposition_attachment("a\"b\r\n.txt");
        assert!(!cd.contains('\r') && !cd.contains('\n'));
        assert!(cd.contains("filename=\"a_b__.txt\""), "{cd}");
    }

    #[test]
    fn safe_asset_path_serves_real_assets_but_blocks_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let dist = tmp.path().join("dist");
        fs::create_dir_all(dist.join("assets")).unwrap();
        fs::write(dist.join("app.js"), "x").unwrap();
        fs::write(dist.join("assets/i.js"), "y").unwrap();
        // A secret sibling OUTSIDE dist — a successful traversal would leak it.
        fs::write(tmp.path().join("secret.txt"), "SECRET").unwrap();

        // Legit assets resolve inside dist.
        assert!(safe_asset_path(&dist, "/app.js").is_some());
        assert!(safe_asset_path(&dist, "/assets/i.js").is_some());

        // dotdot, backslash, percent-encoded dots, and missing files are all rejected.
        assert!(safe_asset_path(&dist, "/../secret.txt").is_none());
        assert!(safe_asset_path(&dist, "/..\\secret.txt").is_none());
        assert!(safe_asset_path(&dist, "/%2e%2e/secret.txt").is_none());
        assert!(safe_asset_path(&dist, "/nope.js").is_none());

        // An absolute path that canonicalizes OUTSIDE dist (the Windows `/C:/...` / unix `/etc`
        // escape that `contains("..")` misses) must be rejected by the containment check.
        let abs = tmp.path().join("secret.txt");
        let abs_req = format!("/{}", abs.to_string_lossy().replace('\\', "/"));
        assert!(safe_asset_path(&dist, &abs_req).is_none(), "leaked via absolute path: {abs_req}");
    }
}
