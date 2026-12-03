# Remote PC MCP Gateway — 环境依赖、配置与安装部署指南

本文档面向开发者与自动化 AI 助手，完整列出本项目的运行环境前提、各模式可选依赖（特别是 **BrowserSkill (`bsk`) 浏览器后端** 的二进制与 Chrome 扩展）、配置文件字段及常见排查方法。

---

## 0. 从 GitHub Release 5 步快速上手（无需安装 Rust）

1. **下载并解压**：从 GitHub Releases 下载 `remote-pc-mcp-gateway-windows-x86_64.zip` 并解压到本地目录（如 `D:\Apps\remote-pc-mcp-gateway`）。
   - 如果 Windows 对下载的脚本弹出「未知发布者」安全警告，在解压目录运行一次：
     ```powershell
     Get-ChildItem *.bat,*.ps1,*.exe | Unblock-File
     ```
2. **启动桌面控制台**：双击 **`Start-GUI.bat`**（首次运行会自动初始化 `config\config.local.json` 并生成随机 OAuth/Approval 密钥，无需手写 JSON）。
3. **补齐必需依赖与授权目录**：
   - 在 **「目录与守卫」** 中添加至少一个允许 AI 访问的工作区目录（禁止盘符根目录和用户主目录）；
   - 若使用默认的 Cloudflare 隧道模式，点击界面提示中的 **「一键下载 cloudflared」**（自动落盘至 `tools\cloudflared.exe`）；
   - 如需执行终端命令，确保已安装 PowerShell 7（`winget install --id Microsoft.PowerShell -e`）。
4. **（可选）启用浏览器自动化**：
   - **推荐（BrowserSkill 真实登录态）**：先按第 3.2 节安装 `bsk.exe`（>= 0.6.0）与 Chrome/Edge BrowserSkill 扩展，再在 GUI「目录与守卫」中把浏览器后端切换为 `BrowserSkill (bsk) MCP` 并保存；
   - **或默认（Chrome DevTools）**：安装 Node.js LTS 并按第 3.1 节启动带 `--remote-debugging-port=9222` 的独立 Chrome。
5. **启动服务并绑定 AI**：点击右上角 **「启动服务」**，等待顶部状态与 BrowserSkill 连通性自动变绿，复制首页的 **`MCP Server URL`** 与 **`Owner Approval Key`**，填入 ChatGPT 或 Google Gemini 的自定义 MCP 连接即可。

---

## 1. 环境依赖总览

| 组件 / 依赖 | 是否必需 | 适用场景 | 最低版本 / 校验命令 | 安装方式 |
|---|---|---|---|---|
| **Windows 10 / 11 (x64)** | 必需（客户端） | 本机执行端与 GUI | 64 位 Windows | 系统自带 |
| **WebView2 Runtime** | GUI 必需 | `rpc-mcp-gui.exe` | Windows 10/11 预装 | 若缺失从 Microsoft Edge WebView2 官网安装 |
| **PowerShell 7 (`pwsh.exe`)** | 命令工作台必需 | `enableCommands: true` | `pwsh --version` | `winget install --id Microsoft.PowerShell -e` |
| **Git (`git.exe`)** | Git 工具必需 | 只读 Git 检视工具 | `git --version` | `winget install --id Git.Git -e` |
| **Cloudflared (`cloudflared.exe`)** | Cloudflare 模式必需 | `cloudflare-quick` / `cloudflare-named` | `cloudflared --version` | GUI 一键下载至 `tools/cloudflared.exe`，或 `winget install --id Cloudflare.cloudflared -e` |
| **OpenSSH Client (`ssh.exe`)** | VPS 模式必需 | `connectionMode: "vps"` | `ssh -V` | `Add-WindowsCapability -Online -Name OpenSSH.Client~~~~0.0.1.0` |
| **Node.js LTS (`node`/`npx`)** | `chromeDevtools` 后端必需 | `chromeBackend: "chromeDevtools"` | `node -v` (>= 18) | `winget install --id OpenJS.NodeJS.LTS -e` |
| **BrowserSkill CLI (`bsk.exe`)** | **`bsk` 后端必需** | `chromeBackend: "bsk"` | **`bsk --version` (>= 0.6.0，协议 2.0)** | 见第 3.2 节（独立下载安装，**未打包在 Release 中**） |
| **BrowserSkill Chrome/Edge 扩展** | **`bsk` 后端必需** | `chromeBackend: "bsk"` | **扩展版本 >= 0.6.0（协议 2.0）** | 见第 3.2 节（需在浏览器中手动安装启用） |

> **说明**：如果不需要浏览器自动化（`enableChrome: false`），或者仅使用默认的 `chromeDevtools` 后端，则**不需要**安装 `bsk.exe` 或 BrowserSkill 浏览器扩展。

---

## 2. 配置文件初始化（`config/config.local.json`）

1. 复制模板：
   ```powershell
   Copy-Item .\config\config.example.json .\config\config.local.json
   ```
2. 必改字段：
   - `allowedRoots`：至少配置一个合法工作区目录（例如 `["D:\\trading-AI"]`）。**禁止**配置盘符根目录（如 `C:\`）或用户主目录（如 `C:\Users\xxx`），会被 `AllowedRoots` 路径守卫拒绝。
   - `connectionMode`：可选 `"cloudflare-quick"`、`"cloudflare-named"`、`"vps"`、`"local"`。
   - `gateway.secret` / `oauthSigningKey` / `approvalKey` / `tokens.*`：留空或保留 `"GENERATE_ON_FIRST_RUN"`，首次通过 GUI 保存或启动时会自动生成随机密钥。
3. 浏览器后端配置字段：
   ```json
   {
     "gateway": {
       "mode": "readwrite",
       "enableCommands": true,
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
   - `gateway.chromeBackend`：`"chromeDevtools"`（默认）或 `"bsk"`。
   - `bsk.bin`：默认 `"bsk"`，程序会依次查找 `PATH` 以及 `%USERPROFILE%\.local\bin\bsk.exe`；也可填绝对路径。
   - `bsk.strictVersionCheck`：设为 `true` 时，若检测到 CLI/daemon 与浏览器扩展协议版本不匹配（`version_skew=true`），将直接拒绝浏览器工具调用。

---

## 3. 浏览器自动化后端安装指引（二选一）

### 3.1 方案一：`chromeDevtools`（默认，标准 CDP）

适用场景：无人值守、无需复用主浏览器登录态、或连接独立测试 Chrome。

1. 安装 Node.js LTS（确保 `npx.cmd` 在 `PATH` 中）：
   ```powershell
   winget install --id OpenJS.NodeJS.LTS -e
   ```
2. 启动带 `9222` 调试端口的独立 Chrome 窗口（Chrome 136+ 禁止对默认 User Data 目录开启远程调试，必须指定独立 `--user-data-dir`）：
   ```powershell
   & "C:\Program Files\Google\Chrome\Application\chrome.exe" --remote-debugging-port=9222 --user-data-dir="$env:LOCALAPPDATA\Google\Chrome\MCP-Profile"
   ```
3. 验证端口已监听：
   ```powershell
   Invoke-RestMethod http://127.0.0.1:9222/json/version
   ```

### 3.2 方案二：`bsk`（BrowserSkill，推荐日常桌面使用）

适用场景：有交互式桌面的 Windows PC，需要直接复用主浏览器真实登录态且免开 `9222` CDP 端口。

使用 `bsk` 后端**必须同时完成以下两步**（`bsk.exe` 二进制与浏览器扩展均需用户或 AI 另行安装）：

#### 第一步：安装 / 升级 `bsk` CLI 二进制（>= 0.6.0，协议 2.0）

- 项目主页与官方安装方式：`https://github.com/Tencent/BrowserSkill`
- 推荐安装位置：加入系统 `PATH`，或放到 `%USERPROFILE%\.local\bin\bsk.exe`（本程序自动识别该路径）。
- 若本机已安装旧版（如 `0.4.x`，协议 1.8 会被 2.0 扩展拒绝连接），执行升级：
  ```powershell
  bsk update
  bsk --version
  ```
  确认输出版本 `>= 0.6.0`。

#### 第二步：在 Chrome / Edge 中安装并启用 BrowserSkill 插件

1. 在 Chrome Web Store / Edge Add-ons 或 `https://github.com/Tencent/BrowserSkill` 获取并安装 **BrowserSkill** 扩展（版本需与 CLI 协议对齐，0.6.0+ / protocol 2.0）。
2. 在浏览器右上角扩展栏启用 BrowserSkill 开关（默认本机端口 `ws://127.0.0.1:52800`）。
3. 在 `config/config.local.json`（或 GUI「目录与守卫」面板）中将浏览器后端切到 `bsk`，保存并**重启服务**。
   - `rpc-mcp up` 与 `rpc-mcp-gui` 会自动以 `ChildJobGuard` 前台托管 `bsk daemon start --foreground`，并给 `bsk mcp` 注入 `BSK_AUTO_START=0`。
4. 验证连通性：
   - **GUI 内检查**：打开桌面端「运行面板」或「目录与守卫」，程序会**自动检测**并在未安装/未连接时弹出提示横幅，也可随时点击 **「立即检测连通性」** 手动检查。
   - **命令行检查**：
     ```powershell
     $env:BSK_AUTO_START = "0"
     bsk status --json
     ```
     确认 `daemon` 正在运行、已连接浏览器扩展且 `version_skew` 为 `false`。

---

## 4. 公网接入模式前提

### 4.1 Cloudflare Tunnel（`cloudflare-quick` / `cloudflare-named`）
- 需要 `cloudflared.exe`（可直接在 GUI 内点「一键下载 cloudflared」自动落盘到 `tools/cloudflared.exe`）。
- 若本机运行 Clash/Mihomo Fake-IP（`198.18.0.0/15`），内置桥接会自动绕过 Fake-IP 并回落到 QUIC / 直连 IP。

### 4.2 自建 Linux VPS 反向隧道（`vps`）
- 本机需启用 Windows OpenSSH Client，并将 VPS 主机公钥写入 `config/vps-known-hosts`。
- 需配置 `vps.host`、`vps.sshPort`、`vps.user`、`vps.domain`、`vps.sshKeyPath` 及三个远端映射端口（默认 FS `27618`、Chrome/Browser Broker `27619`、Workbench `27623`）。
- 远端 Linux VPS 上需部署通过 `deploy/build-vps-linux.ps1` 构建的 `rpc-mcp` Linux 静态二进制并以 `rpc-mcp gateway` 运行。

---

## 5. 从源码编译与 Windows 注意事项

### 5.1 Rust 工具链

- 工具链：`stable-x86_64-pc-windows-gnu`（纯 Rust 依赖栈 `rustls`/`ignore`/`windows-sys`，无需 MSVC `cl.exe` 或 OpenSSL）。
- 常用命令：
  ```powershell
  cargo test --workspace
  cargo build-agent   # 编译 target\release\rpc-mcp.exe
  cargo build-gui     # 热编译 target\release\rpc-mcp-gui.exe（自动轮换运行中 exe）
  cargo build-all     # 编译 CLI + GUI
  ```

### 5.2 Windows 完整性级别（Mandatory Integrity Level）避坑

- 请始终在**普通 Medium 完整性级别的 PowerShell 窗口**中运行 `cargo build-all` / `cargo build-gui`。
- 如果在低完整性（Low Mandatory Level）沙箱中编译，生成的 `.exe` 与 `WebView2Loader.dll` 会继承 `Low` 完整性标签，导致双击 `Start-GUI.bat` 时 WebView2 报错 `0x8000FFFF` 且 `bsk` 报命名管道 `Access Denied`。
- 修复命令（在普通 PowerShell 中执行一次即可永久生效）：
  ```powershell
  icacls target\release\rpc-mcp-gui.exe /setintegritylevel Medium
  icacls target\release\rpc-mcp.exe /setintegritylevel Medium
  icacls target\release\WebView2Loader.dll /setintegritylevel Medium
  ```
