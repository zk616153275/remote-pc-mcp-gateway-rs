//! BrowserSkill (`bsk`) daemon lifecycle supervision and connectivity probing.
//!
//! Runs `bsk daemon start --foreground` directly as a managed child process attached to
//! `ChildJobGuard` (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), so `bsk mcp` sidecars can run
//! with `BSK_AUTO_START=0` without hitting Windows Job Object breakaway restrictions.

use anyhow::{Context, Result};
use rpc_mcp_core::browser_policy::resolve_bsk_bin;
use rpc_mcp_core::config::BskConfig;
use rpc_mcp_core::ChildJobGuard;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::{watch, Mutex};
use tracing::{info, warn};

/// Value passed to `BSK_DAEMON_IDLE` when `daemon_idle_secs == 0` so a managed
/// daemon stays alive across system sleep/wake (lifecycle is enforced by
/// `ChildJobGuard` and explicit `shutdown()`).
const MANAGED_DAEMON_NO_IDLE: &str = "365d";

fn daemon_idle_env_value(daemon_idle_secs: u64) -> String {
    if daemon_idle_secs == 0 {
        MANAGED_DAEMON_NO_IDLE.to_string()
    } else {
        format!("{daemon_idle_secs}s")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct BskProbeResult {
    pub installed: bool,
    pub bin_path: String,
    pub cli_version: Option<String>,
    pub daemon_running: bool,
    pub managed: bool,
    pub daemon_version: Option<String>,
    pub protocol_version: Option<String>,
    pub extension_connected: bool,
    pub extension_version: Option<String>,
    pub browser_count: usize,
    pub version_skew: bool,
    pub ready: bool,
    pub error: Option<String>,
    pub hint: Option<String>,
}

fn configure_hidden(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn apply_bsk_env(cmd: &mut Command, cfg: &BskConfig, auto_start_zero: bool) {
    if auto_start_zero {
        cmd.env("BSK_AUTO_START", "0");
    }
    if !cfg.home.trim().is_empty() {
        cmd.env("BSK_HOME", cfg.home.trim());
    }
    cmd.env(
        "BSK_DAEMON_IDLE",
        daemon_idle_env_value(cfg.daemon_idle_secs),
    );
    if cfg.session_idle_secs > 0 {
        cmd.env("BSK_SESSION_IDLE", format!("{}s", cfg.session_idle_secs));
    }
}

async fn run_bsk_capture(
    bin: &str,
    cfg: &BskConfig,
    args: &[&str],
    timeout_ms: u64,
) -> Result<(bool, String, String)> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_hidden(&mut cmd);
    apply_bsk_env(&mut cmd, cfg, true);

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn bsk executable: {bin}"))?;
    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("bsk {:?} timed out after {timeout_ms}ms", args))??;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

fn extract_str(val: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = val.get(*k).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(n) = val.get(*k).and_then(Value::as_f64) {
            return Some(n.to_string());
        }
    }
    None
}

/// Probes `bsk` CLI, daemon status, and BrowserSkill browser extension connectivity
/// without auto-starting a daemon (`BSK_AUTO_START=0`).
pub async fn probe_bsk_status(cfg: &BskConfig, managed: bool) -> BskProbeResult {
    let bin = resolve_bsk_bin(&cfg.bin);
    let mut res = BskProbeResult {
        bin_path: bin.clone(),
        managed,
        ..Default::default()
    };

    // 1. Check CLI availability & version
    match run_bsk_capture(&bin, cfg, &["--version"], 3_000).await {
        Ok((true, stdout, _)) => {
            res.installed = true;
            if !stdout.is_empty() {
                res.cli_version = Some(stdout.lines().next().unwrap_or(&stdout).trim().to_string());
            }
        }
        Ok((false, stdout, stderr)) => {
            res.error = Some(if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                "bsk --version failed".to_string()
            });
            res.hint = Some("请确认已安装 BrowserSkill CLI (bsk >= 0.6.0)".to_string());
            return res;
        }
        Err(e) => {
            res.error = Some(format!("未找到 bsk 可执行文件: {e}"));
            res.hint = Some(
                "请先安装 BrowserSkill CLI（bsk >= 0.6.0）并安装 Chrome/Edge BrowserSkill 扩展"
                    .to_string(),
            );
            return res;
        }
    }

    // 2. Check daemon & extension connectivity via `bsk status --json`
    match run_bsk_capture(&bin, cfg, &["status", "--json"], 4_000).await {
        Ok((ok, stdout, stderr)) => {
            let parsed = serde_json::from_str::<Value>(&stdout).ok();
            if !ok {
                if let Some(ref v) = parsed {
                    res.error = extract_str(v, &["message", "error"]).or_else(|| {
                        if !stderr.is_empty() {
                            Some(stderr.clone())
                        } else {
                            Some("bsk daemon 未运行或无法连接".to_string())
                        }
                    });
                    res.hint = extract_str(v, &["hint"]);
                } else {
                    res.error = Some(if !stderr.is_empty() {
                        stderr
                    } else if !stdout.is_empty() {
                        stdout
                    } else {
                        "bsk daemon 未运行".to_string()
                    });
                }
                if let Some(ref err) = res.error {
                    if err.to_ascii_lowercase().contains("access denied")
                        || err.contains("拒绝访问")
                    {
                        res.hint = Some(
                            "检测到 Windows 命名管道权限不匹配（通常是管理员与普通用户权限混用）。请以同一用户权限重启 bsk daemon 或停止旧进程。".to_string(),
                        );
                    }
                }
                return res;
            }

            res.daemon_running = true;
            if let Some(v) = parsed {
                let daemon_obj = v.get("daemon").unwrap_or(&v);
                res.daemon_version =
                    extract_str(daemon_obj, &["version", "daemon_version", "daemonVersion"])
                        .or_else(|| {
                            extract_str(&v, &["daemon_version", "daemonVersion", "version"])
                        });
                res.protocol_version = extract_str(
                    daemon_obj,
                    &["protocol_version", "protocolVersion", "protocol"],
                )
                .or_else(|| extract_str(&v, &["protocol_version", "protocolVersion", "protocol"]));

                res.version_skew = v
                    .get("version_skew")
                    .or_else(|| v.get("versionSkew"))
                    .or_else(|| daemon_obj.get("version_skew"))
                    .or_else(|| daemon_obj.get("versionSkew"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                // Inspect connected browsers / extension list
                let browsers = v
                    .get("browsers")
                    .or_else(|| v.get("extensions"))
                    .or_else(|| v.get("clients"))
                    .and_then(Value::as_array);
                if let Some(arr) = browsers {
                    res.browser_count = arr.len();
                    for b in arr {
                        let connected = b.get("connected").and_then(Value::as_bool).unwrap_or(true);
                        if connected {
                            res.extension_connected = true;
                            if res.extension_version.is_none() {
                                res.extension_version = extract_str(
                                    b,
                                    &[
                                        "extension_version",
                                        "extensionVersion",
                                        "version",
                                        "ext_version",
                                    ],
                                );
                            }
                            if b.get("version_skew")
                                .or_else(|| b.get("versionSkew"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                            {
                                res.version_skew = true;
                            }
                        }
                    }
                }
                if !res.extension_connected {
                    if let Some(ext) = v.get("extension") {
                        if ext
                            .get("connected")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            res.extension_connected = true;
                            res.extension_version =
                                extract_str(ext, &["version", "extension_version"]);
                        }
                    } else if v
                        .get("extension_connected")
                        .or_else(|| v.get("extensionConnected"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        res.extension_connected = true;
                    }
                }
                if res.extension_version.is_none() {
                    res.extension_version =
                        extract_str(&v, &["extension_version", "extensionVersion"]);
                }

                if res.version_skew {
                    res.error = Some(
                        "BrowserSkill CLI / daemon 与 Chrome 扩展协议版本不匹配 (version_skew=true)"
                            .to_string(),
                    );
                    res.hint = Some("请运行 `bsk update` 升级 CLI，并确保浏览器中的 BrowserSkill 扩展为最新版本。".to_string());
                } else if !res.extension_connected {
                    res.error = Some(
                        "bsk daemon 已运行，但未检测到已连接的 BrowserSkill 浏览器扩展".to_string(),
                    );
                    res.hint = Some(
                        "请在 Chrome / Edge 中安装并启用 BrowserSkill 扩展，然后点击“重新检测”。"
                            .to_string(),
                    );
                } else {
                    res.ready = true;
                }
            }
        }
        Err(e) => {
            res.error = Some(format!("执行 bsk status 失败: {e}"));
        }
    }

    res
}

fn is_permission_mismatch_error(err: Option<&str>) -> bool {
    let Some(msg) = err else {
        return false;
    };
    msg.to_ascii_lowercase().contains("access denied") || msg.contains("拒绝访问")
}

struct ManagedDaemon {
    child: Child,
    _job: Option<ChildJobGuard>,
}

struct SupervisorCore {
    cfg: BskConfig,
    bin: String,
    inner: Mutex<Option<ManagedDaemon>>,
    restart_lock: Mutex<()>,
    cached_probe: Mutex<Option<(Instant, BskProbeResult)>>,
    stopping: AtomicBool,
    ever_managed: AtomicBool,
    generation: AtomicU64,
}

impl SupervisorCore {
    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    async fn spawn_managed_daemon(&self) -> Result<BskProbeResult> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(["daemon", "start", "--foreground"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_hidden(&mut cmd);
        apply_bsk_env(&mut cmd, &self.cfg, false);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn bsk daemon: {}", self.bin))?;

        #[cfg(windows)]
        let job = child
            .raw_handle()
            .and_then(ChildJobGuard::attach_raw_handle);
        #[cfg(not(windows))]
        let job = ChildJobGuard::attach_raw_handle(std::ptr::null_mut());

        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        warn!("bsk daemon stderr: {line}");
                    }
                }
            });
        }

        {
            let mut guard = self.inner.lock().await;
            *guard = Some(ManagedDaemon { child, _job: job });
        }
        self.ever_managed.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::Relaxed);
        *self.cached_probe.lock().await = None;

        // Poll up to 5s for daemon IPC readiness
        let mut last_probe = BskProbeResult {
            installed: true,
            bin_path: self.bin.clone(),
            managed: true,
            ..Default::default()
        };
        for _ in 0..25 {
            if self.is_stopping() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            let st = probe_bsk_status(&self.cfg, true).await;
            *self.cached_probe.lock().await = Some((Instant::now(), st.clone()));
            last_probe = st.clone();
            if st.daemon_running {
                info!(
                    "Managed bsk daemon ready (cli={:?}, ext_connected={}, version_skew={})",
                    st.cli_version, st.extension_connected, st.version_skew
                );
                if st.version_skew {
                    warn!("bsk version_skew detected: {:?}", st.error);
                } else if !st.extension_connected {
                    warn!(
                        "bsk daemon started, waiting for BrowserSkill browser extension connection"
                    );
                }
                return Ok(st);
            }
            let mut guard = self.inner.lock().await;
            if let Some(ref mut md) = *guard {
                if let Ok(Some(exit)) = md.child.try_wait() {
                    warn!("Managed bsk daemon exited early with status {exit}");
                    *guard = None;
                    break;
                }
            }
        }

        warn!("bsk daemon did not confirm readiness within 5s; continuing with lazy probe");
        Ok(last_probe)
    }

    async fn ensure_running(&self, recover_if_unresponsive: bool) -> bool {
        if self.is_stopping() {
            return false;
        }
        // Fast path: managed child is still running (skipped when caller already proved IPC is dead)
        if !recover_if_unresponsive {
            let mut guard = self.inner.lock().await;
            if let Some(ref mut md) = *guard {
                if md.child.try_wait().ok().flatten().is_none() {
                    return true;
                }
                warn!("Managed bsk daemon process no longer alive; triggering recovery");
                *guard = None;
            }
        }

        // Serialize recovery attempts across background monitor, probes, and RPC callers
        let _restart_guard = self.restart_lock.lock().await;
        if self.is_stopping() {
            return false;
        }
        if !recover_if_unresponsive {
            let mut guard = self.inner.lock().await;
            if let Some(ref mut md) = *guard {
                if md.child.try_wait().ok().flatten().is_none() {
                    return true;
                }
                *guard = None;
            }
        }

        let probe = probe_bsk_status(&self.cfg, false).await;
        if probe.daemon_running {
            *self.cached_probe.lock().await = Some((Instant::now(), probe));
            return true;
        }
        if !probe.installed || is_permission_mismatch_error(probe.error.as_deref()) {
            *self.cached_probe.lock().await = Some((Instant::now(), probe));
            return false;
        }

        // If a managed child is still alive as a process but unresponsive to IPC, recycle it first
        if recover_if_unresponsive {
            let wedged = self.inner.lock().await.take();
            if let Some(mut md) = wedged {
                warn!("Managed bsk daemon is unresponsive to IPC; recycling process");
                let _ = md.child.kill().await;
                drop(md._job);
            }
        }

        match self.spawn_managed_daemon().await {
            Ok(st) => st.daemon_running,
            Err(e) => {
                warn!("Failed to restart managed bsk daemon: {e}");
                false
            }
        }
    }
}

pub struct BskDaemonSupervisor {
    core: Arc<SupervisorCore>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for BskDaemonSupervisor {
    fn drop(&mut self) {
        self.core.stopping.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
    }
}

fn spawn_monitor(core: Arc<SupervisorCore>, mut shutdown_rx: watch::Receiver<bool>) {
    tokio::spawn(async move {
        let mut backoff_secs: u64 = 1;
        let mut last_started_at = Instant::now();
        let mut last_external_check = Instant::now();

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() || core.is_stopping() {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }

            if core.is_stopping() || *shutdown_rx.borrow() {
                break;
            }

            let exited_status = {
                let mut guard = core.inner.lock().await;
                if let Some(ref mut md) = *guard {
                    match md.child.try_wait() {
                        Ok(Some(status)) => {
                            *guard = None;
                            Some(status)
                        }
                        Ok(None) => {
                            if last_started_at.elapsed() >= Duration::from_secs(15) {
                                backoff_secs = 1;
                            }
                            None
                        }
                        Err(_) => None,
                    }
                } else {
                    None
                }
            };

            if let Some(status) = exited_status {
                warn!("Managed bsk daemon exited ({status}); auto-restarting in {backoff_secs}s");
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() || core.is_stopping() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                if core.is_stopping() {
                    break;
                }
                if core.ensure_running(false).await {
                    last_started_at = Instant::now();
                } else {
                    backoff_secs = (backoff_secs * 2).min(30);
                }
                continue;
            }

            let has_managed = core.inner.lock().await.is_some();
            if !has_managed {
                if core.ever_managed.load(Ordering::SeqCst) {
                    // Previous managed restart failed; retry with exponential backoff
                    tokio::select! {
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() || core.is_stopping() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                    }
                    if core.is_stopping() {
                        break;
                    }
                    if core.ensure_running(false).await {
                        last_started_at = Instant::now();
                    } else {
                        backoff_secs = (backoff_secs * 2).min(30);
                    }
                } else if last_external_check.elapsed() >= Duration::from_secs(15) {
                    // Originally reused an external daemon; take over if it later dies (e.g. after sleep)
                    last_external_check = Instant::now();
                    let probe = probe_bsk_status(&core.cfg, false).await;
                    if !probe.daemon_running
                        && probe.installed
                        && !is_permission_mismatch_error(probe.error.as_deref())
                        && !core.is_stopping()
                    {
                        warn!(
                            "Previously reused external bsk daemon is no longer running; starting managed bsk daemon"
                        );
                        if core.ensure_running(false).await {
                            last_started_at = Instant::now();
                        }
                    }
                }
            }
        }
    });
}

impl BskDaemonSupervisor {
    /// Ensures a `bsk` daemon is running and spawns a background supervision loop
    /// to auto-recover if the daemon exits (e.g. after system sleep/wake or crash).
    /// If no daemon is reachable at startup, spawns `bsk daemon start --foreground`
    /// attached to `ChildJobGuard`.
    pub async fn start(cfg: &BskConfig) -> Result<Self> {
        let bin = resolve_bsk_bin(&cfg.bin);
        let initial = probe_bsk_status(cfg, false).await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        if initial.daemon_running {
            info!(
                "Reusing existing bsk daemon (cli={:?}, ext_connected={}, version_skew={})",
                initial.cli_version, initial.extension_connected, initial.version_skew
            );
            let core = Arc::new(SupervisorCore {
                cfg: cfg.clone(),
                bin,
                inner: Mutex::new(None),
                restart_lock: Mutex::new(()),
                cached_probe: Mutex::new(Some((Instant::now(), initial))),
                stopping: AtomicBool::new(false),
                ever_managed: AtomicBool::new(false),
                generation: AtomicU64::new(0),
            });
            spawn_monitor(Arc::clone(&core), shutdown_rx);
            return Ok(Self { core, shutdown_tx });
        }

        if !initial.installed {
            anyhow::bail!(
                "bsk CLI not found at '{}': {}",
                bin,
                initial.error.unwrap_or_default()
            );
        }

        let core = Arc::new(SupervisorCore {
            cfg: cfg.clone(),
            bin,
            inner: Mutex::new(None),
            restart_lock: Mutex::new(()),
            cached_probe: Mutex::new(None),
            stopping: AtomicBool::new(false),
            ever_managed: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        });
        let _ = core.spawn_managed_daemon().await?;
        spawn_monitor(Arc::clone(&core), shutdown_rx);
        Ok(Self { core, shutdown_tx })
    }

    /// Monotonically increasing counter incremented each time a managed daemon is spawned.
    pub fn generation(&self) -> u64 {
        self.core.generation.load(Ordering::Relaxed)
    }

    /// Fast-path check that the bsk daemon is alive; transparently restarts it if dead.
    pub async fn ensure_running(&self) -> bool {
        self.core.ensure_running(false).await
    }

    pub async fn probe(&self) -> BskProbeResult {
        let managed = self.core.inner.lock().await.is_some();
        let mut res = probe_bsk_status(&self.core.cfg, managed).await;
        if !res.daemon_running
            && res.installed
            && !is_permission_mismatch_error(res.error.as_deref())
            && !self.core.is_stopping()
        {
            info!("bsk daemon not running during probe; triggering auto-recovery");
            if self.core.ensure_running(true).await {
                let managed_now = self.core.inner.lock().await.is_some();
                res = probe_bsk_status(&self.core.cfg, managed_now).await;
            }
        }
        *self.core.cached_probe.lock().await = Some((Instant::now(), res.clone()));
        res
    }

    /// Returns a cached probe result if fresh (within 15s), otherwise refreshes it.
    pub async fn cached_probe(&self) -> BskProbeResult {
        {
            let guard = self.core.cached_probe.lock().await;
            if let Some((ts, ref res)) = *guard {
                if ts.elapsed() < Duration::from_secs(15) {
                    return res.clone();
                }
            }
        }
        self.probe().await
    }

    /// Best-effort stop of a single bsk session (used on RPC timeout to avoid leaked Agent Windows).
    pub async fn stop_session(&self, session_id: &str) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        let _ = run_bsk_capture(
            &self.core.bin,
            &self.core.cfg,
            &["session", "stop", sid],
            5_000,
        )
        .await;
    }

    pub async fn shutdown(&self) {
        self.core.stopping.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
        let _restart_guard = self.core.restart_lock.lock().await;
        let managed = self.core.inner.lock().await.take();
        if let Some(mut md) = managed {
            info!("Shutting down managed bsk daemon and active sessions");
            let _ = run_bsk_capture(
                &self.core.bin,
                &self.core.cfg,
                &["session", "stop", "--all"],
                5_000,
            )
            .await;
            let _ =
                run_bsk_capture(&self.core.bin, &self.core.cfg, &["daemon", "stop"], 3_000).await;
            let _ = md.child.kill().await;
            drop(md._job);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_idle_zero_maps_to_no_idle_timeout() {
        assert_eq!(daemon_idle_env_value(0), "365d");
        assert_eq!(daemon_idle_env_value(600), "600s");
    }

    #[test]
    fn detects_named_pipe_permission_mismatch_errors() {
        assert!(is_permission_mismatch_error(Some(
            "Access denied (os error 5)"
        )));
        assert!(is_permission_mismatch_error(Some("管道拒绝访问")));
        assert!(!is_permission_mismatch_error(Some("daemon not running")));
        assert!(!is_permission_mismatch_error(None));
    }
}
