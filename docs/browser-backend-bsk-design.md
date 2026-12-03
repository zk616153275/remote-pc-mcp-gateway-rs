# Remote PC MCP Gateway — BrowserSkill (`bsk`) 浏览器后端设计与实施文档

日期：2026-12-03  
前置调研：`docs/browser-backend-bsk-research.md`（v3，基于 `bsk 0.6.0` + Chrome 158 + 扩展 0.6.0 实测）

## 1. 背景与目标

当前 `crates/chrome-broker` 硬编码托管 `npx -y chrome-devtools-mcp@latest`，依赖本机 Chrome 开启 `--remote-debugging-port=9222`。在有桌面的 Windows PC 上，这种方式既无法安全复用主浏览器的已登录态（Chrome 136+ 限制默认 User Data 目录开启 CDP），又容易触发交易站点的反爬检测。

本设计将 `chrome-broker` 演进为**可插拔 stdio MCP 浏览器后端**，在保留 `chrome-devtools-mcp` 完整兼容的前提下，新增对本机 **BrowserSkill (`bsk` 0.6.0+)** 的原生托管支持。

### 核心目标

1. **平滑可切换**：通过单一配置项在 `chromeDevtools` 与 `bsk` 之间切换，不删除旧后端，回退成本为改一行配置并重启。
2. **零孤儿进程**：沿用 `ChildJobGuard` 机制，保持 CLI（`rpc-mcp up`）与 GUI（`rpc-mcp-gui`）的解耦边界，不在退出后残留 `bsk daemon` 或孤儿 Agent Window。
3. **安全无回归**：将 `bsk` 全部文件读写参数（含嵌套参数与缺省落盘）纳入 `AllowedRoots` 白名单，补齐多客户端 `owner → session_id` 隔离，保持 Gemini Web 截图可用。
4. **版本可控**：启动与探活阶段校验 `bsk` CLI / daemon / 浏览器扩展协议版本，及时暴露 `version_skew`。

---

## 2. 关键架构决策（ADR）

### ADR-1：采用「可配置二选一」而非「同时双暴露」

- **决策**：配置中通过 `gateway.chromeBackend: "chromeDevtools" | "bsk"` 选择唯一激活的浏览器后端，复用现有的 `chrome_mcp` 本地端口（`18619`）和 VPS SSH `-R` 映射端口（`27619`）。
- **原因**：
  - 同时暴露 `chrome-devtools-mcp`（20+ 工具）和 `bsk`（11 个多路复用工具）会显著增加模型工具上下文体积，且容易导致模型在同一任务中混用两套浏览器工具。
  - 复用单端口与单隧道避免在 `config.rs`、SSH 隧道、`runtime-status.json` 和 GUI 面板中维护重复的并行链路。

### ADR-2：Daemon 托管归属 `rpc-mcp up`，不放进 `apps/gui`

- **决策**：由 `rpc-mcp up`（或独立 `rpc-mcp chrome-broker`）直接前台拉起 `bsk daemon start --foreground`，挂载 `ChildJobGuard`（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）并设置 `CREATE_NO_WINDOW`；所有 `bsk mcp` sidecar 进程注入 `BSK_AUTO_START=0`。
- **原因**：
  - 彻底规避 `bsk mcp` 子进程在 Windows Job Object 内尝试 breakaway 失败的报错，且无需开启 `JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK`，继续守住「零孤儿进程」底线。
  - 保持 `apps/gui` 作为无状态控制台外壳的架构边界：纯 CLI 启动（`Start-Agent.ps1`）同样完整可用，托盘重启 GUI 也不会中断正在执行的浏览器任务。

### ADR-3：Session 归属隔离与超时回收下沉至本机 `chrome-broker`

- **决策**：利用 Gateway 已透传的 `x-mcp-owner` 请求头，在本机 `chrome-broker` 内维护 `session_id → owner` 映射表，执行归属校验、列表过滤与超时自动清理。
- **原因**：在 VPS 穿透模式下，Gateway 运行在远端 Linux VPS，而 `bsk daemon` 运行在本机 Windows。把会话状态放在本机 Broker 离 daemon 最近，能直接感知 daemon 重启与真实会话存活状态，避免双端状态脱节。

### ADR-4：公共策略层收口安全校验，统一工具命名

- **决策**：在 `crates/core` 中新增 `browser_policy.rs`，集中管理两套后端的路径提取规则、工具前缀规范与 Gemini 平台适配，供 `gateway` 与 `chrome-broker` 共同调用。
- **原因**：消除目前 `gateway/src/server.rs` 与 `chrome-broker/src/broker.rs` 中重复的 `filePath` 校验逻辑，防止新增 `bsk` 工具参数时出现双端不一致。

---

## 3. 配置模型设计（`crates/core/src/config.rs`）

在保持现有 `config.local.json` 100% 向后兼容的前提下，扩展以下字段（缺省值均指向原有 `chromeDevtools` 行为）：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ChromeBackendKind {
    #[default]
    ChromeDevtools,
    Bsk,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BskConfig {
    /// bsk 可执行文件路径，默认 "bsk"（或自动探测 %USERPROFILE%\.local\bin\bsk.exe）
    pub bin: String,
    /// 可选 BSK_HOME 覆盖目录
    pub home: String,
    /// BSK_DAEMON_IDLE（秒），默认 600
    pub daemon_idle_secs: u64,
    /// BSK_SESSION_IDLE（秒），默认 300
    pub session_idle_secs: u64,
    /// 检测到 version_skew 时是否直接拒绝工具调用（默认 false：仅告警并在 healthz 标记）
    pub strict_version_check: bool,
}
```

在 `GatewayConfig` 中增加：

```rust
pub chrome_backend: ChromeBackendKind, // 默认 ChromeDevtools
```

在 `AppConfig` 中增加：

```rust
pub bsk: BskConfig,
```

### `config.example.json` 片段示例

```json
{
  "gateway": {
    "enableChrome": true,
    "chromeBackend": "bsk"
  },
  "bsk": {
    "bin": "bsk",
    "home": "",
    "daemonIdleSecs": 600,
    "sessionIdleSecs": 300,
    "strictVersionCheck": false
  }
}
```

---

## 4. 模块级详细设计

### 4.1 公共策略层（`crates/core/src/browser_policy.rs`）

统一处理后端差异，避免散落 `if backend == bsk` 判断：

#### A. 工具命名与路由
- **`chromeDevtools`**：保持现状，剥离 `select_page`，其余工具加 `chrome_` 前缀（如 `chrome_list_pages`）。
- **`bsk`**：上游工具本身自带 `bsk_` 前缀（`bsk_session`、`bsk_page`、`bsk_inspect`、`bsk_interact`、`bsk_tabs`、`bsk_assist`、`bsk_plan`、`bsk_ledger`、`bsk_debug`、`bsk_video`、`bsk_record`），**直接透传原名**，不再拼接 `chrome_` 双前缀。
- **`lanes.rs` 路由**：
  ```rust
  } else if name.starts_with("chrome_") || name.starts_with("bsk_") {
      "chrome"
  ```

#### B. 路径白名单提取（`validate_browser_tool_paths`）

根据工具名与 `arguments` 提取所有涉及本机读/写盘的路径，并强制校验两项规则：
1. **绝对路径要求**：所有 `bsk` 文件读写参数必须为绝对路径（防止 VPS 词法校验与本地 daemon `cwd` 不一致导致越权）。
2. **禁止缺省落盘绕过**：对会写盘的 action（如 `bsk_inspect` 的 `screenshot` / `html` / `extract` 落盘、`bsk_video`、`bsk_record`、`bsk_debug(export)`、`bsk_interact` 下载），若调用方省略输出路径或传空字符串且该 action 会写入默认目录（如 `Downloads`/`%TEMP%`），直接拒绝并提示传入 `AllowedRoots` 内的显式绝对路径。

需覆盖的参数矩阵：

| 工具 | 触发条件 / Action | 检查字段 | 方向 |
|---|---|---|---|
| `chrome_*` | 任意含 `filePath` | 顶层 `filePath` | 写 |
| `chrome_upload_file` | 上传 | 顶层 `filePaths[]` | 读 |
| `bsk_inspect` | 任意含 `file` | 顶层 `file` | **读** |
| `bsk_inspect` | `screenshot` / 写盘类 action | 顶层 `out` | 写 |
| `bsk_interact` | `upload` / `download` 等 | 嵌套 `params` 中路径字段（递归扫描 `path`/`file`/`files`/`filePath`/`filePaths`/`out`/`output`/`savePath`/`destination`） | 读 / 写 |
| `bsk_debug` | `export` | 顶层 `output` | 写 |
| `bsk_video` | 录制/保存 | 顶层 `out` | 写 |
| `bsk_record` | 录制/保存 | 顶层 `output` | 写 |

> 说明：`gateway` 侧调用 `validate_workspace_path_lexical` 做前置拦截，`chrome-broker` 侧调用 `AllowedRoots::validate` 做真实文件系统正则化校验（含符号链接/Junction 防逃逸）。

#### C. Google Gemini Web 平台适配
- 当 `platform == Platform::Google` 且工具为 `bsk_inspect` 时：
  - 在 `tools/list` 返回的 description 末尾追加提示：在 Google Gemini Web 中截图必须传入位于允许目录内的绝对路径 `out`，避免内联图片块被剥离。
  - 在 `tools/call` 时，若 `arguments.action == "screenshot"` 且 `out` 为空，直接返回明确的错误提示，要求提供显式 `out` 路径。

---

### 4.2 Daemon 托管与版本校验（`crates/chrome-broker/src/bsk_daemon.rs`）

新增 `BskDaemonSupervisor` 负责 `bsk daemon` 的全生命周期：

1. **二进制解析**：优先使用 `cfg.bsk.bin`，若为默认 `"bsk"` 且不在 `PATH` 中，自动探测 `%USERPROFILE%\.local\bin\bsk.exe`。
2. **启动流程**：
   - 先执行一次轻量 `bsk status --json`（超时 3s）。若外部已有健康 daemon 且协议版本匹配，可直接复用并记录 `managed = false`；否则由本进程拉起：
     ```text
     bsk daemon start --foreground
     ```
   - 设置环境变量：`BSK_DAEMON_IDLE`、`BSK_SESSION_IDLE`、`BSK_HOME`（若配置）。
   - Windows 下设置 `creation_flags(0x08000000)`（`CREATE_NO_WINDOW`），立即调用 `ChildJobGuard::attach_raw_handle(child.raw_handle())` 绑定内核级生命周期。
   - 轮询 `bsk status --json`（间隔 200ms，最长 5s）等待 daemon 就绪。
3. **版本对齐校验**：
   - 解析 `bsk status --json` 中的 `daemon_version`、`extension_version`、`protocol_version`、`version_skew` 及已连接浏览器列表。
   - 若 `version_skew == true` 或无扩展连接，打印结构化 `warn!` 日志，并写入健康快照供 `/healthz` 返回；若 `strict_version_check == true`，在 `version_skew` 时拒绝工具调用并给出 `bsk update` 修复提示。
4. **优雅退出（`shutdown()`）**：
   - 仅当 `managed == true` 时执行：
     1. 调用 `bsk session stop --all`（超时 5s），关闭所有 Agent Window。
     2. 调用 `bsk daemon stop`（超时 3s）。
     3. 结束子进程并 `drop(ChildJobGuard)`。
   - 若主进程异常崩溃，`ChildJobGuard` 由 Windows 内核直接回收 daemon 进程树。

---

### 4.3 Broker 层改造（`crates/chrome-broker/src/broker.rs`）

#### A. 配置与环境变量透传
- `ChromeBrokerConfig` 增加：
  - `pub backend: ChromeBackendKind`
  - `pub env: Vec<(String, String)>`
- 新增构造器 `ChromeBrokerConfig::default_bsk(port, bin, bsk_home)`：
  - `command`: 解析后的 `bsk` 路径
  - `args`: `vec!["mcp".into()]`
  - `env`: 注入 `("BSK_AUTO_START", "0")`（及可选 `BSK_HOME`）
- `SidecarBackend::ensure_started()` 在 `Command::new` 时应用 `self.cfg.env`。

#### B. 多租户 Session 归属隔离（`SessionOwnershipGuard`）
在 `BrokerState` 中新增 `sessions: Arc<Mutex<HashMap<String, SessionRecord>>>`：

```rust
struct SessionRecord {
    owner: String,
    created_at: Instant,
    last_used_at: Instant,
}
```

拦截规则（仅 `backend == ChromeBackendKind::Bsk` 生效）：
1. **`bsk_session` + `action == "start"`**：透传调用上游；成功后解析返回 JSON 中的 `session_id`，登记 `session_id → owner`（取自 `x-mcp-owner`，缺省为 `"default"`）。
2. **`bsk_session` + `action == "list"`**：上游返回后，仅保留属于当前 `owner` 的 session 条目（或标记为本客户端可见的会话），避免暴露其他客户端会话。
3. **所有携带 `session_id` 的 `bsk_*` 调用**：
   - 查找 `sessions.get(session_id)`：
     - 若存在且 `record.owner != owner` → 拒绝执行，返回 `isError: true`（`session_id does not belong to current caller`）。
     - 若存在且归属一致 → 更新 `last_used_at`；若为 `bsk_session(stop)` 且成功，从表里移除。
     - 若不存在（例如 daemon 外部创建或 Broker 重启后残留）→ 仅允许 `bsk_session(stop)` 清理或拒绝访问，防止越权接管未知会话。
4. **超时与故障回收**：
   - 当某次携带 `session_id` 的 `tools/call` 触发 sidecar RPC 超时时，在回收 wedged sidecar 进程的同时，异步执行一次 `bsk session stop <session_id>`（超时 5s）防止桌面残留僵尸 Agent Window。

#### C. `/healthz` 扩展
返回字段补充后端信息，便于 GUI 与诊断脚本统一观测：

```json
{
  "ok": true,
  "service": "rpc-mcp-chrome-broker",
  "backend": "bsk",
  "generation": 1,
  "daemon": {
    "running": true,
    "managed": true,
    "versionSkew": false,
    "extensionConnected": true
  }
}
```

#### D. 审计摘要增强
在 `summarize_target` 中对 `bsk_*` 工具提取 `action` + `url` / `session_id`（例如 `action=navigate url=https://example.com`），确保 `state/logs/local-audit.jsonl` 和 GUI「AI 指挥动态」可读性清晰。

---

### 4.4 Gateway 与 `rpc-mcp up` 集成

1. **`crates/gateway/src/lanes.rs`**：将 `bsk_` 前缀纳入 `"chrome"` 泳道（并发 8）。
2. **`crates/gateway/src/server.rs`**：
   - `tools/list`：对上游返回的工具名，若已以 `bsk_` 开头则原样保留，否则按原逻辑加 `chrome_` 前缀；仅对非 `bsk_` 工具过滤 `select_page`。
   - `tools/call`：同时匹配 `name.strip_prefix("chrome_")` 与 `name.starts_with("bsk_")`，统一走 `validate_browser_tool_paths` 与 Gemini 截图检查后转发至 `chrome_url`。
3. **`bins/rpc-mcp/src/main.rs`**：
   - `Commands::Up`：读取 `cfg.gateway.chrome_backend`：
     - `ChromeDevtools`：沿用 `ChromeBrokerConfig::default_npx(...)`。
     - `Bsk`：先启动 `BskDaemonSupervisor::start(&cfg.bsk).await`，再构建 `ChromeBrokerConfig::default_bsk(...)`。
   - 退出清理顺序：先 `chrome_backend.shutdown().await`，再 `bsk_daemon.shutdown().await`，最后关闭 SSH 隧道。
   - `Commands::ChromeBroker`：同步增加 `--backend <chromeDevtools|bsk>` 与 `--bsk-bin` 参数，便于独立调试。
4. **`apps/gui`**：无需接管进程生命周期，仅在运行面板展示 `/healthz` 返回的 `backend` 与 `versionSkew` 状态即可。

---

## 5. 分阶段实施计划

| 阶段 | 范围与核心文件 | 预计改动量 | 交付产出 |
|---|---|---|---|
| **Phase 1：配置与公共策略** | `crates/core/src/config.rs`<br>`crates/core/src/browser_policy.rs`<br>`crates/core/src/lib.rs` | ~150 行 | `ChromeBackendKind`、`BskConfig`、统一路径提取与校验函数、单元测试 |
| **Phase 2：Daemon 托管与 Broker 改造** | `crates/chrome-broker/src/bsk_daemon.rs`<br>`crates/chrome-broker/src/broker.rs`<br>`crates/chrome-broker/src/lib.rs` | ~260 行 | `BskDaemonSupervisor`、`env` 注入、`SessionOwnershipGuard`、超时回收、扩展 `/healthz` |
| **Phase 3：Gateway 与编排集成** | `crates/gateway/src/lanes.rs`<br>`crates/gateway/src/server.rs`<br>`bins/rpc-mcp/src/main.rs`<br>`config/config.example.json` | ~120 行 | `bsk_` 泳道与无双前缀透传、Gemini `bsk_inspect` 补丁、`rpc-mcp up` 按配置切换与退出清理 |
| **Phase 4：测试与真机验收** | `bins/rpc-mcp/tests/e2e_phase3_chrome_and_recovery.rs`<br>`docs/architecture-design.md` | ~140 行 | Mock bsk E2E 测试（11 工具、路径拦截、owner 隔离、超时回收）+ 真机全链路验收 |

总改动量约 **650~700 行**（含测试与新增模块），不触及 OAuth、FS MCP、Workbench、SSH 隧道核心逻辑。

---

## 6. 测试与验收清单

### 6.1 自动化测试（`cargo test`）

- [ ] **路径策略单测**：验证 `bsk_inspect.{file,out}`、`bsk_interact.params.{upload,download}`、`bsk_debug.output`、`bsk_video.out`、`bsk_record.output` 的越权路径、相对路径、缺省空路径均被拦截；合法 `AllowedRoots` 绝对路径放行。
- [ ] **工具路由单测**：验证 `lanes.rs` 将 `bsk_session`、`bsk_interact` 路由到 `chrome` 泳道，且 `tools/list` 不产生 `chrome_bsk_*` 双前缀。
- [ ] **Broker E2E（Mock bsk）**：
  - `BSK_AUTO_START=0` 成功传入子进程环境。
  - `owner A` 创建的 `session_id` 无法被 `owner B` 查看（`list` 过滤）、操作或 `stop`。
  - RPC 超时后自动回收 sidecar 进程。
  - Gemini 平台调用 `bsk_inspect{action:"screenshot"}` 未传 `out` 时返回明确错误。
- [ ] **回归测试**：`chromeBackend: "chromeDevtools"`（默认配置）下原有 `e2e_phase3_chrome_and_recovery` 全部通过。

### 6.2 真机端到端验收（Windows 桌面）

- [ ] `rpc-mcp up`（`chromeBackend: "bsk"`）无黑框拉起 `bsk daemon`，`/healthz` 返回 `backend: "bsk"`、`versionSkew: false`、`extensionConnected: true`。
- [ ] 通过远程 AI 客户端穿过 VPS 隧道完成 `bsk_session(start) → bsk_page(navigate) → bsk_session(sync) → bsk_inspect(screenshot, out=<AllowedRoot>) → bsk_session(stop)`。
- [ ] 强制结束 `rpc-mcp.exe` 后，确认任务管理器中无残留 `bsk.exe` daemon 进程，且正常退出时桌面无残留 Agent Window。
- [ ] 在真实已登录交易站点完成连续交互与页面读取，确认登录态复用与稳定性达标。
