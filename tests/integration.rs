use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_batchbox")
}

#[test]
fn cli_version_help_and_unknown_flags() {
    let ver = Command::new(bin()).arg("--version").output().unwrap();
    assert!(ver.status.success());
    let stdout = String::from_utf8_lossy(&ver.stdout);
    assert!(stdout.starts_with("batchbox "), "{stdout}");

    let help = Command::new(bin()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("USAGE:") && help_out.contains("--check"), "{help_out}");

    let bad = Command::new(bin()).arg("--does-not-exist").output().unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown option"));
}

#[test]
fn cli_check_validates_config_expansion_and_errors() {
    let dir = std::env::temp_dir().join(format!("batchbox-cli-check-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let good_cfg = dir.join("servers.json");
    std::fs::write(
        &good_cfg,
        r#"{
          "mcpServers": {
            "docs": { "type": "http", "url": "https://example.com/${BATCHBOX_TEST_PATH:-mcp}" },
            "off": { "command": "echo", "disabled": true },
            "self_ref": { "command": "batchbox" }
          }
        }"#,
    )
    .unwrap();

    let ok = Command::new(bin())
        .args(["--check", "--config"])
        .arg(&good_cfg)
        .env("BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS", "2500")
        .output()
        .unwrap();
    assert!(ok.status.success(), "stderr: {}", String::from_utf8_lossy(&ok.stderr));
    let out = String::from_utf8_lossy(&ok.stdout);
    assert!(out.contains("configuration OK"), "{out}");
    assert!(out.contains("downstream servers (1): docs"), "{out}");
    assert!(out.contains("skipped (disabled): off"), "{out}");
    assert!(out.contains("skipped (self-reference): self_ref"), "{out}");

    let bad_cfg = dir.join("invalid.json");
    std::fs::write(&bad_cfg, r#"{"mcpServers": {"broken": {}}}"#).unwrap();
    let bad = Command::new(bin()).args(["--check"]).arg(&bad_cfg).output().unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("invalid server `broken`"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stdio_mcp_e2e_session_store_spill_and_cleanup() {
    let mut child = Command::new(bin())
        .env("BATCHBOX_DEFAULT_MAX_OUTPUT_TOKENS", "2500")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let pid = child.id();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |msg: &Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };
    let mut recv_id = |expected_id: u64| -> Value {
        let mut line = String::new();
        loop {
            line.clear();
            let n = stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "unexpected EOF waiting for response {expected_id}");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id").and_then(Value::as_u64) == Some(expected_id) {
                return msg;
            }
        }
    };

    // 1. Initialize MCP session
    send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "batchbox-integration-test", "version": "1.0.0" }
        }
    }));
    let init = recv_id(1);
    assert_eq!(init["result"]["serverInfo"]["name"], "batchbox", "{init}");
    send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    // 2. List tools
    send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }));
    let list = recv_id(2);
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "batchbox");
    assert_eq!(tools[0]["annotations"], json!({
        "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true
    }));
    // Without this, Claude Code hides the tool until the model searches for it.
    assert_eq!(tools[0]["_meta"], json!({ "anthropic/alwaysLoad": true }));
    // Claude Code cuts a description off at 4,096 characters, and the list of MCP servers needs room too.
    let length = tools[0]["description"].as_str().unwrap().chars().count();
    assert!(length < 3_500, "the description is {length} characters");

    // 3. Call batchbox to store state + run bash
    send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "batchbox",
            "arguments": {
                "code": "store('answer', 41); const r = await tools.bash({ command: 'echo hello-mcp' }); return r.output.trim();"
            }
        }
    }));
    let call1 = recv_id(3);
    assert_eq!(call1["result"]["isError"], Value::Bool(false), "{call1}");
    let text1 = call1["result"]["content"].as_array().unwrap().iter().filter_map(|c| c["text"].as_str()).collect::<String>();
    assert!(text1.contains("Script completed") && text1.contains("hello-mcp"), "{text1}");
    // The list of calls holds a command, so a host that didn't ask for it only gets the counts.
    assert_eq!(call1["result"]["_meta"], json!({ "batchbox/stats": { "calls": 1, "failed": 0, "readBytes": "hello-mcp\n".len() } }));

    // 4. Second call verifies store() persistence across turns and triggers a spill file, for a host that asks what ran
    send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "batchbox",
            "arguments": {
                "code": "// @options: {\"max_output_tokens\": 10}\nawait tools.read({ path: 'no-such-file' }).catch(() => {}); tools.bash({ command: 'sleep 30' }); const n = load('answer') + 1; return { n, rows: Array.from({ length: 30 }, (_, i) => ({ i, v: 'payload' })) };"
            },
            "_meta": { "batchbox/calls": true }
        }
    }));
    let call2 = recv_id(4);
    assert_eq!(call2["result"]["isError"], Value::Bool(false), "{call2}");
    let stats2 = &call2["result"]["_meta"]["batchbox/stats"];
    assert_eq!((&stats2["calls"], &stats2["failed"]), (&json!(2), &json!(1)), "{stats2}");
    let mut calls2 = call2["result"]["_meta"]["batchbox/calls"].clone();
    let took = calls2[0].as_object_mut().unwrap().remove("ms");
    assert!(took.is_some_and(|ms| ms.is_u64()), "{calls2}");
    assert_eq!(calls2, json!([
        { "tool": "read", "status": "error", "target": "no-such-file" },
        { "tool": "bash", "status": "cancelled", "target": "sleep 30" }
    ]));
    let text2 = call2["result"]["content"].as_array().unwrap().iter().filter_map(|c| c["text"].as_str()).collect::<String>();
    assert!(text2.contains("Warning: truncated output"), "{text2}");
    let start = text2.find("[Full output: ").unwrap() + "[Full output: ".len();
    let end = text2[start..].find(" (read with offset/limit)]").unwrap() + start;
    let spill_path = PathBuf::from(&text2[start..end]);
    let spill_body = std::fs::read_to_string(&spill_path).unwrap();
    assert!(spill_body.contains("\"n\": 42"), "{spill_body}");

    // 5. Close stdin cleanly and verify server exits 0 and removes its temp spill directory
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "expected clean exit on EOF, got {status}");
    let spill_dir = std::env::temp_dir().join(format!("batchbox-{pid}"));
    assert!(!spill_dir.exists(), "expected spill dir {} to be removed on exit", spill_dir.display());
}

/// Runs a script for a host on protocol 2026-07-28, which sends its details with each request instead of `initialize`.
/// Returns the output, and how many times the host was asked for its workspace.
fn run_as(host: &str, started_in: &Path, workspace: &Path, code: &str) -> (String, usize) {
    let mut child = Command::new(bin())
        .current_dir(started_in)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "batchbox",
            "arguments": { "code": code },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": host, "version": "1.0.0" },
                "io.modelcontextprotocol/clientCapabilities": { "roots": { "listChanged": true } }
            }
        }
    });
    writeln!(stdin, "{call}").unwrap();

    let (mut output, mut asked) = (String::new(), 0);
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if msg["method"] == "roots/list" {
            asked += 1;
            let root = json!({ "uri": format!("file://{}", workspace.display()) });
            writeln!(stdin, "{}", json!({ "jsonrpc": "2.0", "id": msg["id"], "result": { "roots": [root] } })).unwrap();
        } else if msg["id"] == 1 {
            output = msg["result"]["content"].to_string();
            break;
        }
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
    (output, asked)
}

#[test]
fn scripts_run_in_the_project_folder_on_2026_07_28_hosts() {
    let dir = std::env::temp_dir().join(format!("batchbox-workspace-{}", std::process::id()));
    let (project, plugin) = (dir.join("project"), dir.join("plugin"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(project.join("marker.txt"), "read from the project").unwrap();
    let code = "return await tools.read({ path: 'marker.txt' });";

    // Antigravity starts servers in the plugin folder and answers `roots/list`.
    let (output, asked) = run_as("antigravity", &plugin, &project, code);
    assert!(output.contains("read from the project"), "{output}");
    assert_eq!(asked, 1);

    // Claude Code starts them in the project folder. It says it has roots too, but never answers `roots/list`.
    let (output, asked) = run_as("claude-code", &project, &project, code);
    assert!(output.contains("read from the project"), "{output}");
    assert_eq!(asked, 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn stdio_mcp_cleans_up_spill_dir_on_sigterm() {
    let mut child = Command::new(bin())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let pid = child.id();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |msg: &Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };
    let mut recv_id = |expected_id: u64| -> Value {
        let mut line = String::new();
        loop {
            line.clear();
            let n = stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "unexpected EOF waiting for response {expected_id}");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id").and_then(Value::as_u64) == Some(expected_id) {
                return msg;
            }
        }
    };

    send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "batchbox-sigterm-test", "version": "1.0.0" }
        }
    }));
    let _ = recv_id(1);
    send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "batchbox",
            "arguments": {
                "code": "// @options: {\"max_output_tokens\": 5}\nreturn 'x'.repeat(500);"
            }
        }
    }));
    let _ = recv_id(2);
    let spill_dir = std::env::temp_dir().join(format!("batchbox-{pid}"));
    assert!(spill_dir.exists(), "expected spill dir {} to exist before SIGTERM", spill_dir.display());

    // Send SIGTERM while stdin is still open and verify graceful shutdown + cleanup.
    // SAFETY: `pid` is the live child process we spawned above.
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0);
    let status = child.wait().unwrap();
    assert!(status.success(), "expected graceful exit on SIGTERM, got {status}");
    assert!(!spill_dir.exists(), "expected spill dir {} to be removed on SIGTERM", spill_dir.display());
}
