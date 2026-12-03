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
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{info, warn};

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
    if cfg.daemon_idle_secs > 0 {
        cmd.env("BSK_DAEMON_IDLE", format!("{}s", cfg.daemon_idle_secs));
    }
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
                        .or_else(|| extract_str(&v, &["daemon_version", "daemonVersion", "version"]));
                res.protocol_version = extract_str(
                    daemon_obj,
                    &["protocol_version", "protocolVersion", "protocol"],
                )
                .or_else(|| {
                    extract_str(&v, &["protocol_version", "protocolVersion", "protocol"])
                });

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
                        let connected = b
                            .get("connected")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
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
                    res.error = Some("bsk daemon 已运行，但未检测到已连接的 BrowserSkill 浏览器扩展".to_string());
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

struct ManagedDaemon {
    child: Child,
    _job: Option<ChildJobGuard>,
}

pub struct BskDaemonSupervisor {
    cfg: BskConfig,
    bin: String,
    inner: Mutex<Option<ManagedDaemon>>,
    cached_probe: Mutex<Option<(Instant, BskProbeResult)>>,
}

impl BskDaemonSupervisor {
    /// Ensures a `bsk` daemon is running. If none is reachable, spawns
    /// `bsk daemon start --foreground` attached to `ChildJobGuard`.
    pub async fn start(cfg: &BskConfig) -> Result<Self> {
        let bin = resolve_bsk_bin(&cfg.bin);
        let initial = probe_bsk_status(cfg, false).await;
        if initial.daemon_running {
            info!(
                "Reusing existing bsk daemon (cli={:?}, ext_connected={}, version_skew={})",
                initial.cli_version, initial.extension_connected, initial.version_skew
            );
            return Ok(Self {
                cfg: cfg.clone(),
                bin,
                inner: Mutex::new(None),
                cached_probe: Mutex::new(Some((Instant::now(), initial))),
            });
        }

        if !initial.installed {
            anyhow::bail!(
                "bsk CLI not found at '{}': {}",
                bin,
                initial.error.unwrap_or_default()
            );
        }

        let mut cmd = Command::new(&bin);
        cmd.args(["daemon", "start", "--foreground"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_hidden(&mut cmd);
        apply_bsk_env(&mut cmd, cfg, false);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn bsk daemon: {bin}"))?;

        #[cfg(windows)]
        let job = child
            .raw_handle()
            .and_then(|h| ChildJobGuard::attach_raw_handle(h as *mut std::ffi::c_void));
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

        let sup = Self {
            cfg: cfg.clone(),
            bin,
            inner: Mutex::new(Some(ManagedDaemon { child, _job: job })),
            cached_probe: Mutex::new(None),
        };

        // Poll up to 5s for daemon IPC readiness
        for _ in 0..25 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let st = sup.probe().await;
            if st.daemon_running {
                info!(
                    "Managed bsk daemon ready (cli={:?}, ext_connected={}, version_skew={})",
                    st.cli_version, st.extension_connected, st.version_skew
                );
                if st.version_skew {
                    warn!("bsk version_skew detected: {:?}", st.error);
                } else if !st.extension_connected {
                    warn!("bsk daemon started, waiting for BrowserSkill browser extension connection");
                }
                return Ok(sup);
            }
            let mut guard = sup.inner.lock().await;
            if let Some(ref mut md) = *guard {
                if let Ok(Some(exit)) = md.child.try_wait() {
                    warn!("Managed bsk daemon exited early with status {exit}");
                    *guard = None;
                    break;
                }
            }
        }

        warn!("bsk daemon did not confirm readiness within 5s; continuing with lazy probe");
        Ok(sup)
    }

    pub async fn probe(&self) -> BskProbeResult {
        let managed = self.inner.lock().await.is_some();
        let res = probe_bsk_status(&self.cfg, managed).await;
        *self.cached_probe.lock().await = Some((Instant::now(), res.clone()));
        res
    }

    /// Returns a cached probe result if fresh (within 15s), otherwise refreshes it.
    pub async fn cached_probe(&self) -> BskProbeResult {
        {
            let guard = self.cached_probe.lock().await;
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
        let _ = run_bsk_capture(&self.bin, &self.cfg, &["session", "stop", sid], 5_000).await;
    }

    pub async fn shutdown(&self) {
        let managed = self.inner.lock().await.take();
        if let Some(mut md) = managed {
            info!("Shutting down managed bsk daemon and active sessions");
            let _ = run_bsk_capture(&self.bin, &self.cfg, &["session", "stop", "--all"], 5_000)
                .await;
            let _ = run_bsk_capture(&self.bin, &self.cfg, &["daemon", "stop"], 3_000).await;
            let _ = md.child.kill().await;
            drop(md._job);
        }
    }
}
