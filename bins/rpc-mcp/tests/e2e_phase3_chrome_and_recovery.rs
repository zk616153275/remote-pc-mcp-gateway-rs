use reqwest::Client;
use rpc_mcp_chrome_broker::{build_router as build_chrome_router, ChromeBrokerConfig};
use rpc_mcp_core::path_guard::AllowedRoots;
use rpc_mcp_gateway::TaskJournal;
use serde_json::{json, Value};
use std::fs;
use tokio::net::TcpListener;

fn resolve_test_pwsh() -> String {
    for candidate in [
        r"C:\Program Files\PowerShell\7\pwsh.exe",
        r"C:\Program Files\PowerShell\7-preview\pwsh.exe",
    ] {
        if std::path::Path::new(candidate).exists() {
            return candidate.to_string();
        }
    }
    if cfg!(windows) {
        "pwsh.exe".to_string()
    } else {
        "pwsh".to_string()
    }
}

#[tokio::test]
async fn e2e_task_journal_persistence_and_owner_isolation() {
    let tmp = std::env::temp_dir().join(format!("rmcp-p3-journal-{}", std::process::id()));
    let jdir = tmp.join("journal");
    fs::create_dir_all(&jdir).unwrap();

    {
        let j = TaskJournal::new(Some(jdir.clone()));
        j.record_running("task-1".into(), "owner-a".into(), "run_command".into());
        j.record_finished(
            "task-1",
            json!({ "content": [{ "type": "text", "text": "done" }] }),
        );
    }
    let reloaded = TaskJournal::new(Some(jdir));
    assert!(reloaded.get("task-1", "owner-b").is_none());
    let rec = reloaded.get("task-1", "owner-a").unwrap();
    assert_eq!(rec.status, "completed");

    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn e2e_bsk_broker_env_session_isolation_and_path_guard() {
    let tmp = std::env::temp_dir().join(format!("rmcp-p3-bsk-{}", std::process::id()));
    let allowed_dir = tmp.join("allowed");
    fs::create_dir_all(&allowed_dir).unwrap();

    // Pure PowerShell 7 mock stdio MCP server simulating `bsk mcp` (0.6.0), zero Node.js dependency
    let mock_ps1 = tmp.join("mock-bsk-mcp.ps1");
    fs::write(
        &mock_ps1,
        r#"
$ErrorActionPreference = 'Stop'
$seq = 0
$sessions = [System.Collections.ArrayList]::new()

while ($null -ne ($line = [Console]::In.ReadLine())) {
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    $msg = $line | ConvertFrom-Json
    if ($null -eq $msg.id) { continue }
    $method = [string]$msg.method
    if ($method -eq 'initialize') {
        $resp = @{
            jsonrpc = '2.0'
            id = $msg.id
            result = @{
                protocolVersion = '2025-06-18'
                capabilities = @{ tools = @{} }
                serverInfo = @{ name = 'browser-skill'; version = '0.6.0' }
            }
        }
    } elseif ($method -eq 'tools/list') {
        $resp = @{
            jsonrpc = '2.0'
            id = $msg.id
            result = @{
                tools = @(
                    @{ name = 'bsk_session'; description = 'Session lifecycle'; inputSchema = @{ type = 'object' } },
                    @{ name = 'bsk_inspect'; description = 'Inspect/screenshot'; inputSchema = @{ type = 'object' } },
                    @{ name = 'bsk_interact'; description = 'Interact'; inputSchema = @{ type = 'object' } }
                )
            }
        }
    } elseif ($method -eq 'tools/call') {
        $name = [string]$msg.params.name
        $args = $msg.params.arguments
        $action = if ($null -ne $args -and $null -ne $args.action) { [string]$args.action } else { '' }
        if ($name -eq 'bsk_session' -and $action -eq 'start') {
            $seq++
            $sid = "s_$seq"
            $autoStart = if ($null -ne $env:BSK_AUTO_START) { [string]$env:BSK_AUTO_START } else { '' }
            [void]$sessions.Add(@{ session_id = $sid; auto_start_env = $autoStart })
            $payload = (@{ session_id = $sid; auto_start_env = $autoStart } | ConvertTo-Json -Compress)
            $resp = @{
                jsonrpc = '2.0'
                id = $msg.id
                result = @{ content = @(@{ type = 'text'; text = $payload }) }
            }
        } elseif ($name -eq 'bsk_session' -and $action -eq 'list') {
            $payload = (@{ sessions = @($sessions) } | ConvertTo-Json -Compress -Depth 6)
            $resp = @{
                jsonrpc = '2.0'
                id = $msg.id
                result = @{ content = @(@{ type = 'text'; text = $payload }) }
            }
        } else {
            $resp = @{
                jsonrpc = '2.0'
                id = $msg.id
                result = @{ content = @(@{ type = 'text'; text = "ok:${name}:${action}" }) }
            }
        }
    } else {
        $resp = @{
            jsonrpc = '2.0'
            id = $msg.id
            error = @{ code = -32601; message = "Method not found: $method" }
        }
    }
    [Console]::Out.WriteLine(($resp | ConvertTo-Json -Compress -Depth 10))
    [Console]::Out.Flush()
}
"#,
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let roots = AllowedRoots::new([allowed_dir.to_string_lossy().to_string()]).unwrap();
    let (app, backend) = build_chrome_router(ChromeBrokerConfig {
        host: "127.0.0.1".into(),
        port,
        bearer_token: Some("bsk-tok".into()),
        command: resolve_test_pwsh(),
        args: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-File".into(),
            mock_ps1.to_string_lossy().to_string(),
        ],
        env: vec![("BSK_AUTO_START".into(), "0".into())],
        timeout_ms: 15_000,
        audit_log: None,
        allowed_roots: Some(roots),
        bsk: None,
        bsk_daemon: None,
    });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = Client::new();
    let base = format!("http://127.0.0.1:{port}");

    // 0. Lazy start: generation is 0 before first tool call
    let hz: Value = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hz["ok"], true);
    assert_eq!(hz["backend"], "bsk");
    assert_eq!(hz["generation"], 0);

    // 0b. tools/list triggers lazy spawn and returns bsk_* tools intact
    let list: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("bsk-tok")
        .json(&json!({ "jsonrpc": "2.0", "id": 100, "method": "tools/list" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[0]["name"], "bsk_session");

    let hz2: Value = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hz2["generation"], 1);

    // 1. Alice starts session s_1 and verifies BSK_AUTO_START=0 reached the sidecar
    let s1: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("bsk-tok")
        .header("x-mcp-owner", "alice")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "bsk_session", "arguments": { "action": "start" } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let s1_txt = s1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(s1_txt.contains("\"session_id\":\"s_1\""));
    assert!(s1_txt.contains("\"auto_start_env\":\"0\""));

    // 2. Bob starts session s_2
    let _s2: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("bsk-tok")
        .header("x-mcp-owner", "bob")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "bsk_session", "arguments": { "action": "start" } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // 3. Bob listing sessions only sees s_2 (not Alice's s_1)
    let bob_list: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("bsk-tok")
        .header("x-mcp-owner", "bob")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "bsk_session", "arguments": { "action": "list" } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let list_txt = bob_list["result"]["content"][0]["text"].as_str().unwrap();
    assert!(list_txt.contains("s_2"));
    assert!(!list_txt.contains("s_1"));

    // 4. Bob cannot stop Alice's session s_1 or stop all sessions
    let cross_stop: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("bsk-tok")
        .header("x-mcp-owner", "bob")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "bsk_session", "arguments": { "action": "stop", "session_id": "s_1" } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cross_stop["result"]["isError"], true);

    let stop_all: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("bsk-tok")
        .header("x-mcp-owner", "bob")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 41,
            "method": "tools/call",
            "params": { "name": "bsk_session", "arguments": { "action": "stop", "all": true } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stop_all["result"]["isError"], true);

    // 5. Path guard blocks out-of-root read (`bsk_inspect.file`) and relative `out`
    let outside_read: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("bsk-tok")
        .header("x-mcp-owner", "alice")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "bsk_inspect", "arguments": { "action": "load", "session_id": "s_1", "file": r"C:\Windows\win.ini" } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(outside_read["result"]["isError"], true);

    // 6. Valid absolute `out` inside AllowedRoots succeeds
    let valid_shot = allowed_dir.join("shot.png");
    let ok_shot: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("bsk-tok")
        .header("x-mcp-owner", "alice")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "bsk_inspect", "arguments": { "action": "screenshot", "session_id": "s_1", "out": valid_shot.to_string_lossy() } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(ok_shot["result"]["isError"], true);
    assert_eq!(
        ok_shot["result"]["content"][0]["text"],
        "ok:bsk_inspect:screenshot"
    );

    backend.shutdown().await;
    let _ = fs::remove_dir_all(&tmp);
}
