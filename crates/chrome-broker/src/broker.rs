use crate::bsk_daemon::{probe_bsk_status, BskDaemonSupervisor};
use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rpc_mcp_core::audit::{full_target, summarize_target, AuditLog, AuditMeta};
use rpc_mcp_core::browser_policy::{
    public_browser_tool_name, resolve_bsk_bin, validate_browser_tool_paths_fs,
};
use rpc_mcp_core::config::{BskConfig, ChromeBackendKind};
use rpc_mcp_core::path_guard::AllowedRoots;
use rpc_mcp_core::{constant_time_eq, extract_bearer_token, ChildJobGuard};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex};
use tracing::{info, warn};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Lightweight scan for `"id": <u64>` in an oversized JSON-RPC line without full JSON parsing.
fn extract_jsonrpc_id_fast(line: &str) -> Option<u64> {
    let bytes = line.as_bytes();
    let needle = b"\"id\"";
    let windows: [&[u8]; 2] = [
        &bytes[..bytes.len().min(4096)],
        &bytes[bytes.len().saturating_sub(4096)..],
    ];
    for win in windows {
        let mut pos = 0;
        while pos + needle.len() < win.len() {
            if &win[pos..pos + needle.len()] == needle {
                let mut i = pos + needle.len();
                while i < win.len() && win[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < win.len() && win[i] == b':' {
                    i += 1;
                    while i < win.len() && win[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    let start = i;
                    while i < win.len() && win[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i > start {
                        if let Ok(s) = std::str::from_utf8(&win[start..i]) {
                            if let Ok(id) = s.parse::<u64>() {
                                return Some(id);
                            }
                        }
                    }
                }
            }
            pos += 1;
        }
    }
    None
}

#[derive(Clone)]
pub struct ChromeBrokerConfig {
    pub host: String,
    pub port: u16,
    pub bearer_token: Option<String>,
    pub backend: ChromeBackendKind,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub timeout_ms: u64,
    pub audit_log: Option<PathBuf>,
    pub allowed_roots: Option<AllowedRoots>,
    pub bsk: Option<BskConfig>,
    pub bsk_daemon: Option<Arc<BskDaemonSupervisor>>,
}

impl std::fmt::Debug for ChromeBrokerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChromeBrokerConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("backend", &self.backend)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl ChromeBrokerConfig {
    /// Default configuration supervising upstream `chrome-devtools-mcp@latest` (1.14+)
    /// connected to a shared local Chrome debugging endpoint.
    pub fn default_npx(port: u16, cdp_port: u16) -> Self {
        let cmd = if cfg!(windows) {
            "npx.cmd".to_string()
        } else {
            "npx".to_string()
        };
        Self {
            host: "127.0.0.1".into(),
            port,
            bearer_token: None,
            backend: ChromeBackendKind::ChromeDevtools,
            command: cmd,
            args: vec![
                "-y".into(),
                "chrome-devtools-mcp@latest".into(),
                "--browserUrl".into(),
                format!("http://127.0.0.1:{cdp_port}"),
            ],
            env: Vec::new(),
            timeout_ms: 120_000,
            audit_log: None,
            allowed_roots: None,
            bsk: None,
            bsk_daemon: None,
        }
    }

    /// Configuration supervising local BrowserSkill (`bsk mcp`) with `BSK_AUTO_START=0`.
    pub fn default_bsk(port: u16, bsk: &BskConfig) -> Self {
        let bin = resolve_bsk_bin(&bsk.bin);
        let mut env = vec![("BSK_AUTO_START".to_string(), "0".to_string())];
        if !bsk.home.trim().is_empty() {
            env.push(("BSK_HOME".to_string(), bsk.home.trim().to_string()));
        }
        let daemon_idle = if bsk.daemon_idle_secs == 0 {
            "365d".to_string()
        } else {
            format!("{}s", bsk.daemon_idle_secs)
        };
        env.push(("BSK_DAEMON_IDLE".to_string(), daemon_idle));
        if bsk.session_idle_secs > 0 {
            env.push((
                "BSK_SESSION_IDLE".to_string(),
                format!("{}s", bsk.session_idle_secs),
            ));
        }
        Self {
            host: "127.0.0.1".into(),
            port,
            bearer_token: None,
            backend: ChromeBackendKind::Bsk,
            command: bin,
            args: vec!["mcp".into()],
            env,
            timeout_ms: 120_000,
            audit_log: None,
            allowed_roots: None,
            bsk: Some(bsk.clone()),
            bsk_daemon: None,
        }
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

struct RunningSidecar {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: PendingMap,
    daemon_gen: u64,
    _job: Option<ChildJobGuard>,
}

pub struct SidecarBackend {
    cfg: ChromeBrokerConfig,
    inner: Mutex<Option<RunningSidecar>>,
    next_id: AtomicU64,
    generation: AtomicU64,
}

impl SidecarBackend {
    pub fn new(cfg: ChromeBrokerConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            inner: Mutex::new(None),
            next_id: AtomicU64::new(1),
            generation: AtomicU64::new(0),
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    async fn ensure_started(&self) -> Result<(Arc<Mutex<ChildStdin>>, PendingMap)> {
        let current_daemon_gen = self
            .cfg
            .bsk_daemon
            .as_ref()
            .map(|s| s.generation())
            .unwrap_or(0);
        let mut guard = self.inner.lock().await;
        if let Some(ref mut running) = *guard {
            if running.daemon_gen == current_daemon_gen
                && running.child.try_wait().ok().flatten().is_none()
            {
                return Ok((Arc::clone(&running.stdin), Arc::clone(&running.pending)));
            }
            if running.daemon_gen != current_daemon_gen {
                info!(
                    "bsk daemon generation changed ({} -> {}); recycling bsk mcp sidecar",
                    running.daemon_gen, current_daemon_gen
                );
                let _ = running.child.kill().await;
            } else {
                warn!("Browser MCP sidecar exited unexpectedly; respawning");
            }
            *guard = None;
        }

        let mut cmd = Command::new(&self.cfg.command);
        cmd.args(&self.cfg.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in &self.cfg.env {
            cmd.env(k, v);
        }

        #[cfg(windows)]
        {
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "failed to spawn browser sidecar ({}): {}",
                self.cfg.backend.as_str(),
                self.cfg.command
            )
        })?;

        #[cfg(windows)]
        let job = child
            .raw_handle()
            .and_then(ChildJobGuard::attach_raw_handle);
        #[cfg(not(windows))]
        let job = ChildJobGuard::attach_raw_handle(std::ptr::null_mut());

        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut err_lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = err_lines.next_line().await {
                    if !line.trim().is_empty() {
                        warn!("browser sidecar stderr: {line}");
                    }
                }
            });
        }

        let stdin = Arc::new(Mutex::new(
            child.stdin.take().context("missing sidecar stdin")?,
        ));
        let stdout = child.stdout.take().context("missing sidecar stdout")?;
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        let pending_reader = Arc::clone(&pending);
        let stdin_pong = Arc::clone(&stdin);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.len() > MAX_RESPONSE_BYTES {
                    let id = extract_jsonrpc_id_fast(&line);
                    if let Some(id) = id {
                        if let Some(tx) = pending_reader.lock().await.remove(&id) {
                            let _ = tx.send(Err(
                                "RESPONSE_TOO_LARGE: Browser result exceeds 8 MiB; use a smaller capture"
                                    .into(),
                            ));
                        }
                    }
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if msg.get("method").is_some() && msg.get("id").is_some() {
                    let reply = if msg["method"] == "ping" {
                        json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} })
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "error": { "code": -32601, "message": "Client capability unavailable" }
                        })
                    };
                    let mut w = stdin_pong.lock().await;
                    let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
                    let _ = w.flush().await;
                    continue;
                }
                if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                    if let Some(tx) = pending_reader.lock().await.remove(&id) {
                        if let Some(err) = msg.get("error") {
                            let _ = tx.send(Err(err["message"]
                                .as_str()
                                .unwrap_or("Browser sidecar error")
                                .to_string()));
                        } else {
                            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                }
            }
            let mut map = pending_reader.lock().await;
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("Browser MCP sidecar exited unexpectedly".into()));
            }
        });

        let init_params = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "rpc-mcp-chrome-broker", "version": env!("CARGO_PKG_VERSION") }
        });
        if let Err(e) = self
            .send_rpc(&stdin, &pending, "initialize", init_params, 15_000)
            .await
        {
            let _ = child.kill().await;
            return Err(e);
        }

        {
            let mut w = stdin.lock().await;
            let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
            if let Err(e) = w.write_all(format!("{notif}\n").as_bytes()).await {
                let _ = child.kill().await;
                return Err(e.into());
            }
            if let Err(e) = w.flush().await {
                let _ = child.kill().await;
                return Err(e.into());
            }
        }

        let gen = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        info!(
            "Browser MCP sidecar started and initialized (backend={}, generation={gen})",
            self.cfg.backend.as_str()
        );

        *guard = Some(RunningSidecar {
            child,
            stdin: Arc::clone(&stdin),
            pending: Arc::clone(&pending),
            daemon_gen: current_daemon_gen,
            _job: job,
        });

        Ok((stdin, pending))
    }

    async fn send_rpc(
        &self,
        stdin: &Arc<Mutex<ChildStdin>>,
        pending: &PendingMap,
        method: &str,
        params: Value,
        timeout_ms: u64,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        pending.lock().await.insert(id, tx);

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let write_res: Result<()> = async {
            let mut w = stdin.lock().await;
            w.write_all(format!("{req}\n").as_bytes()).await?;
            w.flush().await?;
            Ok(())
        }
        .await;
        if let Err(e) = write_res {
            pending.lock().await.remove(&id);
            return Err(e);
        }

        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(e))) => anyhow::bail!("{e}"),
            Ok(Err(_)) => anyhow::bail!("Browser sidecar channel dropped"),
            Err(_) => {
                pending.lock().await.remove(&id);
                anyhow::bail!("Browser MCP call timed out after {timeout_ms}ms");
            }
        }
    }

    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        if self.cfg.backend == ChromeBackendKind::Bsk {
            if let Some(ref sup) = self.cfg.bsk_daemon {
                sup.ensure_running().await;
            }
        }
        let (stdin, pending) = self.ensure_started().await?;
        let res = self
            .send_rpc(&stdin, &pending, method, params, self.cfg.timeout_ms)
            .await;
        if let Err(ref e) = res {
            let timed_out = e.to_string().contains("timed out");
            let mut guard = self.inner.lock().await;
            if let Some(ref mut r) = *guard {
                if timed_out || r.child.try_wait().ok().flatten().is_some() {
                    if timed_out {
                        warn!("Recycling wedged browser sidecar after RPC timeout");
                        let _ = r.child.kill().await;
                    }
                    *guard = None;
                }
            }
        }
        res
    }

    pub async fn shutdown(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(mut r) = guard.take() {
            let _ = r.child.kill().await;
        }
    }
}

#[derive(Debug, Clone)]
struct SessionRecord {
    owner: String,
    last_used_at: Instant,
}

struct BrokerState {
    cfg: ChromeBrokerConfig,
    backend: Arc<SidecarBackend>,
    audit: AuditLog,
    sessions: Arc<Mutex<HashMap<String, SessionRecord>>>,
}

fn check_auth(headers: &HeaderMap, token: &Option<String>) -> bool {
    let Some(expected) = token else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    let Some(got) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(extract_bearer_token)
    else {
        return false;
    };
    constant_time_eq(got, expected)
}

fn normalize_owner(owner: &str) -> String {
    let trimmed = owner.trim();
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Extracts `session_id` returned by `bsk_session(action="start")` from either
/// `structuredContent` or JSON text inside `content[0].text`.
fn extract_created_session_id(result: &Value) -> Option<String> {
    if let Some(sid) = result
        .pointer("/structuredContent/session_id")
        .or_else(|| result.pointer("/structuredContent/sessionId"))
        .or_else(|| result.get("session_id"))
        .or_else(|| result.get("sessionId"))
        .and_then(Value::as_str)
    {
        if !sid.trim().is_empty() {
            return Some(sid.trim().to_string());
        }
    }
    if let Some(arr) = result.get("content").and_then(Value::as_array) {
        for item in arr {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                    if let Some(sid) = parsed
                        .get("session_id")
                        .or_else(|| parsed.get("sessionId"))
                        .and_then(Value::as_str)
                    {
                        if !sid.trim().is_empty() {
                            return Some(sid.trim().to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

/// Filters `bsk_session(action="list")` response so a caller only sees sessions it owns.
fn filter_session_list_result(
    mut result: Value,
    owner: &str,
    sessions: &HashMap<String, SessionRecord>,
) -> Value {
    let is_owned = |item: &Value| -> bool {
        let Some(sid) = item
            .get("session_id")
            .or_else(|| item.get("sessionId"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
        else {
            return false;
        };
        sessions.get(sid).map(|r| r.owner == owner).unwrap_or(false)
    };

    if let Some(arr) = result
        .pointer_mut("/structuredContent/sessions")
        .and_then(Value::as_array_mut)
    {
        arr.retain(|item| is_owned(item));
    }

    if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
        for block in content.iter_mut() {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                if let Ok(mut parsed) = serde_json::from_str::<Value>(text) {
                    let mut changed = false;
                    if let Some(arr) = parsed.get_mut("sessions").and_then(Value::as_array_mut) {
                        arr.retain(|item| is_owned(item));
                        changed = true;
                    } else if let Some(arr) = parsed.as_array_mut() {
                        arr.retain(|item| is_owned(item));
                        changed = true;
                    }
                    if changed {
                        if let Ok(s) = serde_json::to_string(&parsed) {
                            block["text"] = json!(s);
                        }
                    }
                }
            }
        }
    }
    result
}

fn summarize_browser_target(raw_name: &str, args: &Value) -> String {
    if raw_name.starts_with("bsk_") {
        let mut parts = Vec::new();
        if let Some(act) = args.get("action").and_then(Value::as_str) {
            if !act.trim().is_empty() {
                parts.push(format!("action={}", act.trim()));
            }
        }
        if let Some(sid) = args
            .get("session")
            .or_else(|| args.get("session_id"))
            .or_else(|| args.get("sessionId"))
            .and_then(Value::as_str)
        {
            if !sid.trim().is_empty() {
                parts.push(format!("session={}", sid.trim()));
            }
        }
        if let Some(url) = args.get("url").and_then(Value::as_str) {
            if !url.trim().is_empty() {
                parts.push(format!("url={}", url.trim()));
            }
        }
        if !parts.is_empty() {
            return parts.join(" ");
        }
    }
    summarize_target(args)
}

async fn healthz(State(state): State<Arc<BrokerState>>) -> impl IntoResponse {
    if state.cfg.backend == ChromeBackendKind::Bsk {
        let probe = if let Some(ref sup) = state.cfg.bsk_daemon {
            sup.probe().await
        } else if let Some(ref bsk_cfg) = state.cfg.bsk {
            probe_bsk_status(bsk_cfg, false).await
        } else {
            probe_bsk_status(&BskConfig::default(), false).await
        };
        return Json(json!({
            "ok": true,
            "service": "rpc-mcp-chrome-broker",
            "backend": state.cfg.backend.as_str(),
            "generation": state.backend.generation(),
            "bsk": probe
        }));
    }
    Json(json!({
        "ok": true,
        "service": "rpc-mcp-chrome-broker",
        "backend": state.cfg.backend.as_str(),
        "generation": state.backend.generation()
    }))
}

async fn mcp_delete(State(state): State<Arc<BrokerState>>, headers: HeaderMap) -> Response {
    if !check_auth(&headers, &state.cfg.bearer_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp_post(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if !check_auth(&headers, &state.cfg.bearer_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }

    let id = payload.get("id").cloned();
    if id.is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = id.unwrap();
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");

    let body = match method {
        "initialize" => {
            let ver = payload
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-06-18");
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": ver,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "rpc-mcp-chrome-broker", "version": env!("CARGO_PKG_VERSION") }
                }
            })
        }
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "tools/list" => match state.backend.rpc("tools/list", json!({})).await {
            Ok(mut res) => {
                if state.cfg.backend == ChromeBackendKind::ChromeDevtools {
                    if let Some(arr) = res.get_mut("tools").and_then(Value::as_array_mut) {
                        arr.retain(|t| {
                            t.get("name").and_then(Value::as_str) != Some("select_page")
                        });
                    }
                }
                json!({ "jsonrpc": "2.0", "id": id, "result": res })
            }
            Err(e) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32000, "message": e.to_string() }
            }),
        },
        "tools/call" => {
            let params = payload.get("params").cloned().unwrap_or_else(|| json!({}));
            let raw_name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();

            if state.cfg.backend == ChromeBackendKind::ChromeDevtools && raw_name == "select_page" {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": "select_page is disabled in shared-browser mode; pass an explicit pageId to each tool." }]
                    }
                })
            } else {
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                // 1. Unified AllowedRoots file path validation (both chrome-devtools & bsk)
                if let Some(ref roots) = state.cfg.allowed_roots {
                    if let Err(e) = validate_browser_tool_paths_fs(&raw_name, &args, roots) {
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": true,
                                    "content": [{ "type": "text", "text": e }]
                                }
                            })),
                        )
                            .into_response();
                    }
                }

                // 1b. Strict version skew enforcement (when configured for bsk backend)
                if state.cfg.backend == ChromeBackendKind::Bsk
                    && state
                        .cfg
                        .bsk
                        .as_ref()
                        .is_some_and(|b| b.strict_version_check)
                {
                    if let Some(ref sup) = state.cfg.bsk_daemon {
                        let probe = sup.cached_probe().await;
                        if probe.version_skew {
                            return (
                                StatusCode::OK,
                                Json(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "isError": true,
                                        "content": [{
                                            "type": "text",
                                            "text": "BrowserSkill CLI / daemon and Chrome extension protocol mismatch (version_skew=true, strictVersionCheck enabled). Run `bsk update` and update the BrowserSkill extension."
                                        }]
                                    }
                                })),
                            )
                                .into_response();
                        }
                    }
                }

                let meta = AuditMeta::from_header_values(
                    headers.get("x-mcp-platform").and_then(|v| v.to_str().ok()),
                    headers.get("x-mcp-owner").and_then(|v| v.to_str().ok()),
                    headers.get("x-mcp-tool").and_then(|v| v.to_str().ok()),
                );
                let owner = normalize_owner(&meta.owner);

                // 2. Multi-tenant bsk session ownership check & native caller scope injection
                let bsk_action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let req_session_id = args
                    .get("session")
                    .or_else(|| args.get("session_id"))
                    .or_else(|| args.get("sessionId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);

                let mut params = params;
                if state.cfg.backend == ChromeBackendKind::Bsk {
                    // Enforce bsk 0.6+ native caller scope isolation (`caller_scope` on bsk_tabs, `scope` elsewhere)
                    if let Some(arg_map) =
                        params.get_mut("arguments").and_then(Value::as_object_mut)
                    {
                        let scope_key = if raw_name == "bsk_tabs" {
                            "caller_scope"
                        } else {
                            "scope"
                        };
                        arg_map.insert(scope_key.to_string(), json!(owner));
                    }

                    // Prevent cross-tenant `bsk_session(action="stop", all=true)` or array bypass.
                    // Omitting `session` (with `all` unset/false) is allowed and safely scoped to `owner`.
                    if raw_name == "bsk_session" && bsk_action == "stop" {
                        let stop_all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
                        let array_ids: Vec<String> = args
                            .get("session_ids")
                            .or_else(|| args.get("sessionIds"))
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(String::from)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if stop_all {
                            return (
                                StatusCode::OK,
                                Json(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "isError": true,
                                        "content": [{ "type": "text", "text": "bsk_session(stop, all=true) is disabled in shared multi-client mode; omit 'all' or pass a session you own." }]
                                    }
                                })),
                            )
                                .into_response();
                        }
                        if !array_ids.is_empty() {
                            let guard = state.sessions.lock().await;
                            for sid in &array_ids {
                                match guard.get(sid) {
                                    Some(rec) if rec.owner == owner => {}
                                    _ => {
                                        return (
                                            StatusCode::OK,
                                            Json(json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "isError": true,
                                                    "content": [{ "type": "text", "text": format!("session_id '{sid}' does not belong to current caller") }]
                                                }
                                            })),
                                        )
                                            .into_response();
                                    }
                                }
                            }
                        }
                    }

                    if let Some(ref sid) = req_session_id {
                        let mut guard = state.sessions.lock().await;
                        match guard.get_mut(sid) {
                            Some(rec) if rec.owner == owner => {
                                rec.last_used_at = Instant::now();
                            }
                            Some(_) => {
                                return (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "isError": true,
                                            "content": [{ "type": "text", "text": format!("session_id '{sid}' does not belong to current caller") }]
                                        }
                                    })),
                                )
                                    .into_response();
                            }
                            None => {
                                return (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "isError": true,
                                            "content": [{ "type": "text", "text": format!("session_id '{sid}' is unknown or not owned by current caller; start a session first") }]
                                        }
                                    })),
                                )
                                    .into_response();
                            }
                        }
                    }
                }

                let tool_name = meta
                    .tool_override
                    .unwrap_or_else(|| public_browser_tool_name(&raw_name));
                let target = summarize_browser_target(&raw_name, &args);
                let full = full_target(&args);
                state.audit.record(
                    "tool_call",
                    json!({
                        "tool": tool_name,
                        "lane": "chrome",
                        "owner": meta.owner,
                        "platform": meta.platform,
                        "target": target,
                        "fullTarget": full,
                        "source": "local-chrome"
                    }),
                );

                match state.backend.rpc("tools/call", params).await {
                    Ok(res) => {
                        let final_res = if state.cfg.backend == ChromeBackendKind::Bsk {
                            let is_err =
                                res.get("isError").and_then(Value::as_bool).unwrap_or(false);
                            if !is_err && raw_name == "bsk_session" && bsk_action == "start" {
                                if let Some(sid) = extract_created_session_id(&res) {
                                    state.sessions.lock().await.insert(
                                        sid,
                                        SessionRecord {
                                            owner: owner.clone(),
                                            last_used_at: Instant::now(),
                                        },
                                    );
                                }
                                res
                            } else if !is_err && raw_name == "bsk_session" && bsk_action == "stop" {
                                if let Some(ref sid) = req_session_id {
                                    state.sessions.lock().await.remove(sid);
                                }
                                res
                            } else if raw_name == "bsk_session" && bsk_action == "list" {
                                let guard = state.sessions.lock().await;
                                filter_session_list_result(res, &owner, &guard)
                            } else {
                                res
                            }
                        } else {
                            res
                        };
                        json!({ "jsonrpc": "2.0", "id": id, "result": final_res })
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if state.cfg.backend == ChromeBackendKind::Bsk && msg.contains("timed out")
                        {
                            if let Some(sid) = req_session_id {
                                state.sessions.lock().await.remove(&sid);
                                if let Some(ref sup) = state.cfg.bsk_daemon {
                                    let sup = Arc::clone(sup);
                                    tokio::spawn(async move {
                                        sup.stop_session(&sid).await;
                                    });
                                }
                            }
                        }
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": true,
                                "content": [{ "type": "text", "text": msg }]
                            }
                        })
                    }
                }
            }
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {other}") }
        }),
    };

    (StatusCode::OK, Json(body)).into_response()
}

pub fn build_router(cfg: ChromeBrokerConfig) -> (Router, Arc<SidecarBackend>) {
    let backend = SidecarBackend::new(cfg.clone());
    let audit = AuditLog::new(cfg.audit_log.clone());
    let state = Arc::new(BrokerState {
        cfg,
        backend: Arc::clone(&backend),
        audit,
        sessions: Arc::new(Mutex::new(HashMap::new())),
    });
    let router = Router::new()
        .route("/healthz", get(healthz))
        .route("/mcp", post(mcp_post).delete(mcp_delete))
        .with_state(state);
    (router, backend)
}

pub async fn serve_chrome_broker(cfg: ChromeBrokerConfig) -> Result<()> {
    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port).parse()?;
    let daemon = cfg.bsk_daemon.clone();
    let (app, backend) = build_router(cfg);
    let listener = TcpListener::bind(addr).await?;
    info!("READY rpc-mcp-chrome-broker listening on http://{addr}");
    let res = axum::serve(listener, app).await;
    backend.shutdown().await;
    if let Some(sup) = daemon {
        sup.shutdown().await;
    }
    res?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_jsonrpc_id_from_prefix_or_suffix() {
        assert_eq!(
            extract_jsonrpc_id_fast(r#"{"jsonrpc":"2.0","id":42,"result":{"data":"x"}}"#),
            Some(42)
        );
        let big = format!(
            r#"{{"jsonrpc":"2.0","result":"{}","id": 98765}}"#,
            "x".repeat(10_000)
        );
        assert_eq!(extract_jsonrpc_id_fast(&big), Some(98765));
    }

    #[test]
    fn extracts_session_id_and_filters_list() {
        let res = json!({
            "content": [{ "type": "text", "text": "{\"session_id\":\"s1\",\"status\":\"ok\"}" }]
        });
        assert_eq!(extract_created_session_id(&res).as_deref(), Some("s1"));

        let mut sessions = HashMap::new();
        sessions.insert(
            "s1".to_string(),
            SessionRecord {
                owner: "alice".to_string(),
                last_used_at: Instant::now(),
            },
        );
        sessions.insert(
            "s2".to_string(),
            SessionRecord {
                owner: "bob".to_string(),
                last_used_at: Instant::now(),
            },
        );
        let list_res = json!({
            "content": [{ "type": "text", "text": "{\"sessions\":[{\"session_id\":\"s1\"},{\"session_id\":\"s2\"}]}" }]
        });
        let filtered = filter_session_list_result(list_res, "alice", &sessions);
        let txt = filtered["content"][0]["text"].as_str().unwrap();
        assert!(txt.contains("s1"));
        assert!(!txt.contains("s2"));
    }
}
