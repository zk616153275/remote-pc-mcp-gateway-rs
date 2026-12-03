# 调研：把 Chrome DevTools MCP 换成本机 BrowserSkill(bsk) MCP

日期：2026-12-03（v3，已完成端到端实测）

**结论：可行，已实测打通。** bsk 0.6.0 作为 stdio MCP 后端可以 1:1 插进 `chrome-broker` 的坑位；
需要改的是**守护进程监管**、**路径白名单**、**版本校验**这三块。

**拓扑**：程序跑在本机，浏览器/网关/rpc-mcp 全在同一台有桌面的 Windows 上；
"Remote PC" 指远程 AI 客户端经隧道连进来操作这台 PC。

## 1. 现状：本仓库的"浏览器支持"是什么

`crates/chrome-broker` 是**通用 stdio → streamable-HTTP MCP 适配器**，默认托管 `chrome-devtools-mcp`：

- `ChromeBrokerConfig::default_npx()` → `npx -y chrome-devtools-mcp@latest --browserUrl http://127.0.0.1:<cdp>`
- 懒启动 + `initialize`（protocolVersion `2025-06-18`）+ `generation` + `/healthz`
- `tools/list` 剥 `select_page`；`tools/call` 转发；其余方法 `-32601`
- 8 MiB 单行响应上限；`filePath` 走 `AllowedRoots`；审计 `chrome_*` + lane=chrome
- Windows：`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `CREATE_NO_WINDOW`
- 网关：`chrome_` 前缀、chrome 泳道（并发 8）、Google/Gemini 平台 `chrome_take_screenshot` 补丁

`command`/`args` 在结构体里可配置，但 `config.rs` 未暴露，`up` 模式硬编码 `default_npx(...)`。

## 2. 实测结果（bsk 0.6.0 + Chrome 158 + 扩展 0.6.0）

### 2.1 环境前提（有坑）

扩展是**协议 2.0**，CLI 必须 0.6.0 才有 protocol 2.0。原机 0.4.2 时扩展直接提示"需要升级"：

```
bsk 0.4.2 → daemon protocol 1.8 → extension 2.0 → 拒绝连接（提示升级）
bsk update → 0.6.0 → daemon protocol 2.0 → 连接成功，version_skew=false
```

**推论：CLI/daemon/扩展三者版本必须对齐**，这是运行时稳定性要求，不能"随便装个版本"。

### 2.2 端到端链路（完全模拟 broker 的调用方式）

用 stdio 驱动 `bsk mcp`，结果：

| 步骤 | 结果 | 耗时 |
|---|---|---|
| `initialize`（2025-06-18） | protocol 2025-06-18, server `browser-skill` | 20 ms |
| `tools/list` | **11 个工具** | - |
| `tools/call bsk_session{start}` | `session_id: asrr`，Agent Window 打开 | 385 ms |
| `tools/call bsk_page{navigate}` | example.com 到达 load，返回 tab_id | - |
| `tools/call bsk_session{sync}` | 返回 `context_id` + `observation_id` + VOM（5 refs） | - |
| `tools/call bsk_session{stop}` | `stopped:["asrr"]`，窗口关闭 | - |

→ **broker 的协议面完全兼容，无需改传输层。**

### 2.3 工具面（0.6.0 有 11 个，0.4.2 只有 6 个）

`bsk_session`、`bsk_page`、`bsk_inspect`、`bsk_interact`、`bsk_tabs`、`bsk_assist`、
`bsk_plan`、`bsk_ledger`、`bsk_debug`、`bsk_video`、`bsk_record`

**工具列表跨版本不稳定**（6 → 11），任何硬编码清单/提示词都会过时。网关是每次请求实时 `tools/list`，这点没问题；文档和 prompt 要注意。

### 2.4 落盘/读盘参数（安全关键）

bsk 的文件面比预想大得多，且**参数名与 `filePath` 无关**：

| 工具 | 参数 | 作用 |
|---|---|---|
| `bsk_inspect` | `file` | **读本地文件**（载入已保存的 observation） |
| `bsk_inspect` | `out`, `overwrite` | 截图/HTML/extract 落盘 |
| `bsk_interact` | `params`（upload/download） | 上传读本地文件、下载写本地文件 |
| `bsk_debug` | `output`（export） | 导出调试数据 |
| `bsk_video` | `out` | 保存 MP4 |
| `bsk_record` | `output` | 保存录制 |

→ 当前网关只校验顶层 `filePath`，**这些全部会静默绕过 `AllowedRoots`**。这是一处实打实的安全回归，必须补。
（另外 `bsk_interact.evaluate` = 页面内任意 JS，等价于放开 `Runtime.evaluate`。）

### 2.5 多租户可见性

session 存在于共享 daemon 中（`bsk status` 顶层就有 `sessions` 数组），任何 MCP 客户端都能 `bsk_session{list}` 看到全部会话。
**隔离必须在网关层做**（owner → session_id 映射/校验），不能指望 bsk。
一个安全增益：借用用户标签页需要人工确认（start 返回 `borrow_confirmation: "always"`），人不在场拿不到用户标签页。

## 3. 兼容性矩阵

| 维度 | chrome-devtools-mcp | bsk 0.6.0 | 判定 |
|---|---|---|---|
| MCP 协议 | 2025-06-18 / stdio | 2025-06-18 / stdio | ✅ 实测兼容 |
| 方法面 | tools/list, tools/call | 同 | ✅ |
| 工具形态 | 数十个扁平工具 | 11 个 action 多路复用 | ⚠️ 契约全变 |
| 工具名 | navigate_page / take_screenshot | bsk_session / bsk_inspect | ⚠️ 变 `chrome_bsk_*` |
| 隔离模型 | 剥 `select_page` + pageId | 自建 session + tab borrow | ⚠️ 拦截逻辑作废，改 session 归属 |
| 路径管控 | 顶层 `filePath` | `file`/`out`/`output`/嵌套 params | ❌ 静默绕过，必须补 |
| Gemini 截图补丁 | 命中 `chrome_take_screenshot` | 无此名（`bsk_inspect` screenshot） | ❌ 失效，需重映射 |
| 进程模型 | 单进程 + Job 监管 | 常驻 daemon + 短命 client | ⚠️ 需改监管 |
| 版本耦合 | npm 包自洽 | CLI/daemon/扩展三方对齐 | ⚠️ 需加版本校验 |
| 登录态 | 需 Chrome 开 CDP 端口 | 真实已登录 profile | ✅ |
| 反爬指纹 | CDP 驱动，有 `navigator.webdriver` | 扩展驱动，无 CDP 面 | ✅ 对交易站点更友好 |
| 桌面依赖 | 可 headless | 需交互式桌面 | ✅ 本机常驻桌面 |

## 4. 三个必须处理的问题

### 4.1 daemon 生命周期 vs Job Object

broker 用 `KILL_ON_JOB_CLOSE` 把子进程钉死在 Job；bsk 需要 daemon 活过 client。实测报错：

```
cannot start an independent Windows daemon; the Job Object of this process does not allow breakaway
```

解法（推荐 2，其次 1）：

1. chrome Job 加 `JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK`，退出路径补 `bsk daemon stop` + `bsk session stop --all`
2. **交给 `apps/gui` 托管**：Tauri 侧用 `windowsHide` 前台起 `bsk daemon start --foreground`，
   broker 只做 `bsk status` 探活 + `BSK_AUTO_START=0`。贴合现有 GUI+后台 agent 形态
3. 只要求 daemon 外部预置，探活失败即禁用浏览器工具

兜底：`BSK_DAEMON_IDLE`（默认 10m）无附着自动退出，`BSK_SESSION_IDLE`（默认 5m）回收闲置会话。

### 4.2 路径白名单（安全，优先级最高）

按 2.4 的表补齐：`bsk_inspect.file/out`、`bsk_interact.params` 的 upload/download、
`bsk_debug.output`、`bsk_video.out`、`bsk_record.output`，全部纳入 `AllowedRoots`。
建议抽一个 `extract_paths(tool, args) -> Vec<PathBuf>` 统一处理（含嵌套 params），
broker 和 gateway 两处都要接（现在两处各写一遍 `filePath` 判断，本就重复）。

### 4.3 语义层

- `select_page` 剥离/拦截（broker.rs:489-511、server.rs:414）作废 → 换成 session 归属校验
- Gemini 补丁：`chrome_take_screenshot` → 映射 `bsk_inspect{action:"screenshot"}`；
  注意 bsk 截图的 `out` 落盘是唯一能绕开"内联图片被吞"的方式，正好可以强制要求
- 审计：`chrome_bsk_*` + lane=chrome 仍可用，但一次调用覆盖多动作，语义要重写
- 超时回收：kill client 不回收会话，需显式 `bsk_session stop`

## 5. 改造方案

**方案 B（推荐先做）：并存**
`enableChrome` 拆成两个开关，网关按前缀分 `chrome_`（devtools）/ `browser_`（bsk）。零回归、可灰度、可回退。

**方案 A：收敛为可插拔后端**
1. `config.rs` 增加 `chromeBackend` + `chromeSidecarCommand/Args` + `bskHome`/`bskBin`
2. `up` 模式按 backend 拼 `command/args/env`（`BSK_AUTO_START=0`）
3. daemon 监管按 4.1 落地
4. 路径白名单按 4.2 抽公共函数
5. 版本校验：启动时比对 `daemon_version`/`extension_version`/`protocol_version`，不匹配则告警或禁用
6. 更新 e2e（mock 换成 bsk 形状）、README、config.example.json、docs

改动面约 250 行，网关的泳道/鉴权/审计骨架不动。

## 6. 已完成的验证

- [x] `bsk update` 到 0.6.0，daemon protocol 2.0
- [x] 扩展连通（Chrome 158 / ext 0.6.0 / `version_skew: false`）
- [x] stdio 完整会话：initialize → tools/list → start → navigate → sync → stop
- [x] 工具面 / 参数面/落盘面盘点

## 7. 待验证

1. 截图 `out`、下载、`bsk_video` 落盘能否稳定纳入 `AllowedRoots`（含嵌套 params）
2. `SILENT_BREAKAWAY_OK` 或 GUI 托管下 daemon 零残留
3. 并发多客户端下 owner→session 隔离是否够用
4. 真实登录态交易站点上的实际稳定性（这是最终验收项）

## 8. 探针脚本

`state/bsk-mcp-probe.mjs`（完整会话）、`state/bsk-schema-probe.mjs`（工具/参数面）。
运行：`BSK_BIN="$HOME/.local/bin/bsk.exe" node state/bsk-mcp-probe.mjs`
