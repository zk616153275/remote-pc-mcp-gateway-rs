use reqwest::Client;
use rpc_mcp_chrome_broker::{build_router as build_chrome_router, ChromeBrokerConfig};
use rpc_mcp_core::config::ChromeBackendKind;
use rpc_mcp_core::path_guard::AllowedRoots;
use rpc_mcp_gateway::TaskJournal;
use serde_json::{json, Value};
use std::fs;
use tokio::net::TcpListener;

#[tokio::test]
async fn e2e_chrome_broker_sidecar_isolation_and_task_journal() {
    let tmp = std::env::temp_dir().join(format!("rmcp-p3-{}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();

    // Mock stdio MCP server in Node.js simulating upstream chrome-devtools-mcp
    let mock_js = tmp.join("mock-chrome-mcp.mjs");
    fs::write(
        &mock_js,
        r#"
import readline from "node:readline";
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  const msg = JSON.parse(line);
  if (msg.id === undefined) return;
  if (msg.method === "initialize") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { protocolVersion: "2025-06-18", capabilities: { tools: {} }, serverInfo: { name: "mock-chrome", version: "1.14.0" } } }) + "\n");
  } else if (msg.method === "tools/list") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { tools: [
      { name: "list_pages", description: "List tabs", inputSchema: { type: "object", properties: {} } },
      { name: "select_page", description: "Unsafe shared select", inputSchema: { type: "object", properties: {} } }
    ] } }) + "\n");
  } else if (msg.method === "tools/call") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { content: [{ type: "text", text: "mock-called:" + msg.params.name }] } }) + "\n");
  }
});
"#,
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (app, backend) = build_chrome_router(ChromeBrokerConfig {
        host: "127.0.0.1".into(),
        port,
        bearer_token: Some("chrome-tok".into()),
        backend: ChromeBackendKind::ChromeDevtools,
        command: "node".into(),
        args: vec![mock_js.to_string_lossy().to_string()],
        env: Vec::new(),
        timeout_ms: 10_000,
        audit_log: None,
        allowed_roots: None,
        bsk: None,
        bsk_daemon: None,
    });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = Client::new();
    let base = format!("http://127.0.0.1:{port}");

    // 1. Lazy start: generation is 0 before first tool call
    let hz: Value = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hz["ok"], true);
    assert_eq!(hz["generation"], 0);

    // 2. tools/list triggers lazy spawn and strips select_page
    let list: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("chrome-tok")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "list_pages");

    // 3. Direct select_page call is blocked by broker
    let blocked: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("chrome-tok")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "select_page", "arguments": {} }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(blocked["result"]["isError"], true);

    // 4. Valid list_pages call forwards cleanly to sidecar
    let ok_call: Value = client
        .post(format!("{base}/mcp"))
        .bearer_auth("chrome-tok")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "list_pages", "arguments": {} }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ok_call["result"]["content"][0]["text"],
        "mock-called:list_pages"
    );

    backend.shutdown().await;

    // 5. TaskJournal persistence across restart
    let jdir = tmp.join("journal");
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

    // Mock stdio MCP server simulating `bsk mcp` (0.6.0)
    let mock_js = tmp.join("mock-bsk-mcp.mjs");
    fs::write(
        &mock_js,
        r#"
import readline from "node:readline";
let seq = 0;
const sessions = [];
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  const msg = JSON.parse(line);
  if (msg.id === undefined) return;
  if (msg.method === "initialize") {
    process.stdout.write(JSON.stringify({
      jsonrpc: "2.0",
      id: msg.id,
      result: { protocolVersion: "2025-06-18", capabilities: { tools: {} }, serverInfo: { name: "browser-skill", version: "0.6.0" } }
    }) + "\n");
  } else if (msg.method === "tools/list") {
    process.stdout.write(JSON.stringify({
      jsonrpc: "2.0",
      id: msg.id,
      result: { tools: [
        { name: "bsk_session", description: "Session lifecycle", inputSchema: { type: "object" } },
        { name: "bsk_inspect", description: "Inspect/screenshot", inputSchema: { type: "object" } },
        { name: "bsk_interact", description: "Interact", inputSchema: { type: "object" } }
      ] }
    }) + "\n");
  } else if (msg.method === "tools/call") {
    const name = msg.params.name;
    const args = msg.params.arguments || {};
    if (name === "bsk_session" && args.action === "start") {
      seq += 1;
      const sid = "s_" + seq;
      sessions.push({ session_id: sid, auto_start_env: process.env.BSK_AUTO_START || "" });
      process.stdout.write(JSON.stringify({
        jsonrpc: "2.0",
        id: msg.id,
        result: { content: [{ type: "text", text: JSON.stringify({ session_id: sid, auto_start_env: process.env.BSK_AUTO_START || "" }) }] }
      }) + "\n");
    } else if (name === "bsk_session" && args.action === "list") {
      process.stdout.write(JSON.stringify({
        jsonrpc: "2.0",
        id: msg.id,
        result: { content: [{ type: "text", text: JSON.stringify({ sessions }) }] }
      }) + "\n");
    } else {
      process.stdout.write(JSON.stringify({
        jsonrpc: "2.0",
        id: msg.id,
        result: { content: [{ type: "text", text: "ok:" + name + ":" + (args.action || "") }] }
      }) + "\n");
    }
  }
});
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
        backend: ChromeBackendKind::Bsk,
        command: "node".into(),
        args: vec![mock_js.to_string_lossy().to_string()],
        env: vec![("BSK_AUTO_START".into(), "0".into())],
        timeout_ms: 10_000,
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
