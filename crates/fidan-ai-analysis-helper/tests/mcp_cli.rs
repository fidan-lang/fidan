#![allow(unused_crate_dependencies)]

use fidan_driver::{
    AI_ANALYSIS_PROTOCOL_VERSION, AiAnalysisResponse, AiAnalysisResult, AiCallGraph, AiCallNode,
    AiDiagnosticSummary, AiExplainContext, AiRuntimeTrace, AiTraceStep, AiTypeMap, AiTypedBinding,
};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

fn make_temp_dir(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before unix epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "fidan_ai_helper_{name}_{}_{}",
        std::process::id(),
        nonce
    ));
    std::fs::create_dir_all(&path).expect("create temp dir");
    path
}

fn make_temp_program(name: &str, source: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before unix epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "fidan_ai_helper_{name}_{}_{}.fdn",
        std::process::id(),
        nonce
    ));
    std::fs::write(&path, source).expect("write temp program");
    path
}

fn make_fake_fidan(root: &Path, response_json: &str, capture_path: &Path) -> PathBuf {
    if cfg!(windows) {
        let fake = root.join("fidan.cmd");
        let response_path = root.join("response.json");
        std::fs::write(&response_path, response_json).expect("write fake fidan response");
        let escaped_capture = capture_path.display().to_string().replace('\'', "''");
        let escaped_response = response_path.display().to_string().replace('\'', "''");
        let script = format!(
            "@echo off\r\npowershell -NoProfile -Command \"$inputJson = [Console]::In.ReadToEnd(); Set-Content -LiteralPath '{escaped_capture}' -Value $inputJson -NoNewline; [Console]::Out.Write((Get-Content -LiteralPath '{escaped_response}' -Raw))\"\r\n"
        );
        std::fs::write(&fake, script).expect("write fake fidan cmd");
        fake
    } else {
        let fake = root.join("fidan.sh");
        let response_path = root.join("response.json");
        std::fs::write(&response_path, response_json).expect("write fake fidan response");
        let script = format!(
            "#!/bin/sh\ncat > '{}'\nprintf '%s' '{}'\n",
            capture_path.display(),
            response_json.replace('\'', "'\"'\"'")
        );
        std::fs::write(&fake, script).expect("write fake fidan sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake)
                .expect("fake metadata")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake, perms).expect("set fake fidan perms");
        }
        fake
    }
}

fn run_mcp_request(envs: &[(&str, String)], request: Value) -> Value {
    let mut packet = serde_json::to_vec(&request).expect("serialize MCP request");
    packet.push(b'\n');

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fidan-ai-analysis-helper"));
    cmd.arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        cmd.env(key, value);
    }

    let mut child = cmd.spawn().expect("spawn helper MCP server");
    {
        let stdin = child.stdin.as_mut().expect("helper stdin");
        stdin.write_all(&packet).expect("write MCP packet");
    }

    let output = child
        .wait_with_output()
        .expect("wait for helper MCP output");
    assert!(
        output.status.success(),
        "expected MCP request to succeed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    parse_single_mcp_response(&output.stdout)
}

fn parse_single_mcp_response(stdout: &[u8]) -> Value {
    let output = String::from_utf8(stdout.to_vec()).expect("stdout should be utf-8");
    let mut lines = output.lines();
    let first = lines.next().expect("MCP server must send a JSON-RPC line");
    assert!(
        lines.next().is_none(),
        "expected one MCP response: {output}"
    );
    serde_json::from_str(first).expect("parse newline-delimited MCP response")
}

fn explain_context_response(file: &Path, diagnostics: Vec<AiDiagnosticSummary>) -> String {
    let response = AiAnalysisResponse {
        protocol_version: AI_ANALYSIS_PROTOCOL_VERSION,
        success: true,
        result: Some(AiAnalysisResult::ExplainContext(AiExplainContext {
            file: file.to_path_buf(),
            line_start: 1,
            line_end: 4,
            total_lines: 4,
            selected_source: std::fs::read_to_string(file).unwrap_or_default(),
            deterministic_lines: vec![],
            module_outline: vec![],
            dependencies: vec![],
            related_symbols: vec![],
            diagnostics,
            call_graph: vec![],
            type_map: vec![],
            runtime_trace: None,
        })),
        error: None,
    };
    serde_json::to_string(&response).expect("serialize explain context response")
}

fn analysis_response(result: AiAnalysisResult) -> String {
    serde_json::to_string(&AiAnalysisResponse {
        protocol_version: AI_ANALYSIS_PROTOCOL_VERSION,
        success: true,
        result: Some(result),
        error: None,
    })
    .expect("serialize ai-analysis response")
}

fn spawn_openai_stub(content: String) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local HTTP stub");
    let addr = listener.local_addr().expect("read local HTTP stub address");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept HTTP connection");
        let mut buffer = vec![0u8; 16 * 1024];
        let _ = stream.read(&mut buffer).expect("read HTTP request");
        let body = json!({
            "choices": [{
                "message": {
                    "content": content
                }
            }]
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .expect("write HTTP response");
    });
    (format!("http://{addr}/v1/chat/completions"), handle)
}

fn write_config(path: &Path, base_url: &str) {
    let config = format!(
        "schema_version = 1\nprovider = \"openai-compatible\"\nmodel = \"test-model\"\nbase_url = \"{base_url}\"\napi_key_env = \"FIDAN_TEST_FAKE_API_KEY_SHOULD_NOT_EXIST\"\ntimeout_secs = 10\n"
    );
    std::fs::write(path, config).expect("write helper config");
}

#[test]
fn mcp_stdio_initialize_and_multiple_requests_are_newline_delimited() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fidan-ai-analysis-helper"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch MCP helper");

    let requests = [
        json!({
            "jsonrpc": "2.0", "id": 100, "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "fidan-mcp-integration-test", "version": "1.0.0"}
            }
        }),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 101, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 102, "method": "ping"}),
    ];
    {
        let input = child.stdin.as_mut().unwrap();
        for request in &requests {
            input
                .write_all(serde_json::to_string(request).unwrap().as_bytes())
                .unwrap();
            input
                .write_all(
                    b"
",
                )
                .unwrap();
        }
    }
    let output = child.wait_with_output().expect("wait for MCP server");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 output");
    assert!(
        !stdout.contains("Content-Length:"),
        "stdio must use newline-delimited JSON"
    );
    let messages = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON-RPC line"))
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 3, "only request messages receive replies");
    assert_eq!(messages[0]["id"], 100);
    assert_eq!(messages[0]["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(messages[1]["id"], 101);
    let tools = messages[1]["result"]["tools"].as_array().unwrap();
    let diagnostics = tools
        .iter()
        .find(|t| t["name"] == "get_diagnostics")
        .unwrap();
    assert_eq!(
        diagnostics["inputSchema"]["properties"]["file"]["type"],
        "string"
    );
    assert_eq!(diagnostics["inputSchema"]["required"][0], "file");
    let symbol = tools.iter().find(|t| t["name"] == "symbol_info").unwrap();
    assert_eq!(symbol["inputSchema"]["required"], json!(["file", "symbol"]));
    assert_eq!(messages[2]["id"], 102);
}

#[test]
fn mcp_tools_list_includes_phase_d_tools() {
    let response = run_mcp_request(
        &[],
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        }),
    );

    let tools = response["result"]["tools"]
        .as_array()
        .expect("tools/list result array");
    let names = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect::<Vec<_>>();

    for expected in [
        "get_diagnostics",
        "get_call_chain",
        "get_type_info",
        "get_runtime_trace",
        "suggest_fix",
        "apply_fix_preview",
    ] {
        assert!(
            names.contains(&expected),
            "expected tools/list to include `{expected}`, got {names:?}"
        );
    }
}

#[test]
fn mcp_get_diagnostics_returns_structured_diagnostics() {
    let root = make_temp_dir("mcp_diag_root");
    let capture = root.join("capture.json");
    let file = make_temp_program(
        "mcp_diag",
        "action main {\n    print(completely_unknown_xyz)\n}\nmain()\n",
    );
    let fake_fidan = make_fake_fidan(
        &root,
        &explain_context_response(
            &file,
            vec![AiDiagnosticSummary {
                file: Some(file.clone()),
                severity: "error".to_string(),
                code: "E0101".to_string(),
                message: "undefined name `completely_unknown_xyz`".to_string(),
                line: 2,
            }],
        ),
        &capture,
    );

    let response = run_mcp_request(
        &[("FIDAN_EXE", fake_fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "get_diagnostics",
                "arguments": { "file": file }
            }
        }),
    );

    std::fs::remove_file(&file).ok();
    std::fs::remove_dir_all(&root).ok();

    let diagnostics = response["result"]["structuredContent"]
        .as_array()
        .expect("structured diagnostics array");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["code"], "E0101");
}

#[test]
fn mcp_get_call_chain_returns_graph() {
    let root = make_temp_dir("mcp_call_graph_root");
    let capture = root.join("capture.json");
    let file = make_temp_program("mcp_call_graph", "action main {\n    greet()\n}\nmain()\n");
    let fake_fidan = make_fake_fidan(
        &root,
        &analysis_response(AiAnalysisResult::CallGraph(AiCallGraph {
            nodes: vec![AiCallNode {
                caller: "main".to_string(),
                callees: vec!["greet".to_string()],
                line: 1,
                is_recursive: false,
            }],
        })),
        &capture,
    );

    let response = run_mcp_request(
        &[("FIDAN_EXE", fake_fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "get_call_chain",
                "arguments": { "file": file }
            }
        }),
    );

    std::fs::remove_file(&file).ok();
    std::fs::remove_dir_all(&root).ok();

    let nodes = response["result"]["structuredContent"]["nodes"]
        .as_array()
        .expect("call graph nodes");
    assert_eq!(nodes[0]["caller"], "main");
    assert_eq!(nodes[0]["callees"][0], "greet");
}

#[test]
fn mcp_get_call_chain_preserves_qualified_object_methods() {
    let root = make_temp_dir("mcp_qualified_call_graph_root");
    let capture = root.join("capture.json");
    let file = make_temp_program(
        "mcp_qualified_call_graph",
        "object First {\n    action run returns integer { return 1 }\n}\nobject Second {\n    action run returns integer { return 2 }\n}\n",
    );
    let fake_fidan = make_fake_fidan(
        &root,
        &analysis_response(AiAnalysisResult::CallGraph(AiCallGraph {
            nodes: vec![
                AiCallNode {
                    caller: "First::run".to_string(),
                    callees: vec![],
                    line: 2,
                    is_recursive: false,
                },
                AiCallNode {
                    caller: "Second::run".to_string(),
                    callees: vec!["First::run".to_string()],
                    line: 5,
                    is_recursive: false,
                },
            ],
        })),
        &capture,
    );

    let response = run_mcp_request(
        &[("FIDAN_EXE", fake_fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "get_call_chain",
                "arguments": { "file": file }
            }
        }),
    );

    std::fs::remove_file(&file).ok();
    std::fs::remove_dir_all(&root).ok();

    let nodes = response["result"]["structuredContent"]["nodes"]
        .as_array()
        .expect("call graph nodes");
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0]["caller"], "First::run");
    assert_eq!(nodes[1]["caller"], "Second::run");
    assert_eq!(nodes[1]["callees"][0], "First::run");
}

#[test]
fn mcp_get_type_info_returns_bindings() {
    let root = make_temp_dir("mcp_type_map_root");
    let capture = root.join("capture.json");
    let file = make_temp_program("mcp_type_map", "action main {\n    var x = 1\n}\nmain()\n");
    let fake_fidan = make_fake_fidan(
        &root,
        &analysis_response(AiAnalysisResult::TypeMap(AiTypeMap {
            bindings: vec![AiTypedBinding {
                name: "x".to_string(),
                inferred_type: "integer".to_string(),
                line: 2,
                kind: "var".to_string(),
            }],
        })),
        &capture,
    );

    let response = run_mcp_request(
        &[("FIDAN_EXE", fake_fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "get_type_info",
                "arguments": { "file": file }
            }
        }),
    );

    std::fs::remove_file(&file).ok();
    std::fs::remove_dir_all(&root).ok();

    let bindings = response["result"]["structuredContent"]["bindings"]
        .as_array()
        .expect("type map bindings");
    assert_eq!(bindings[0]["name"], "x");
    assert_eq!(bindings[0]["inferred_type"], "integer");
}

#[test]
fn mcp_get_runtime_trace_returns_steps() {
    let root = make_temp_dir("mcp_runtime_trace_root");
    let capture = root.join("capture.json");
    let file = make_temp_program(
        "mcp_runtime_trace",
        "action main {\n    print(1)\n}\nmain()\n",
    );
    let fake_fidan = make_fake_fidan(
        &root,
        &analysis_response(AiAnalysisResult::RuntimeTrace(AiRuntimeTrace {
            steps: vec![AiTraceStep {
                kind: "call".to_string(),
                description: "enter action `main`".to_string(),
                line: Some(1),
                value: None,
            }],
            truncated: false,
        })),
        &capture,
    );

    let response = run_mcp_request(
        &[("FIDAN_EXE", fake_fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "get_runtime_trace",
                "arguments": { "file": file }
            }
        }),
    );

    std::fs::remove_file(&file).ok();
    std::fs::remove_dir_all(&root).ok();

    let steps = response["result"]["structuredContent"]["steps"]
        .as_array()
        .expect("runtime trace steps");
    assert_eq!(steps[0]["kind"], "call");
    assert_eq!(steps[0]["description"], "enter action `main`");
}

#[test]
fn mcp_suggest_fix_returns_validated_hunks() {
    let root = make_temp_dir("mcp_suggest_fix_root");
    let capture = root.join("capture.json");
    let file = make_temp_program(
        "mcp_suggest_fix",
        "action main {\n    print(completely_unknown_xyz)\n}\nmain()\n",
    );
    let fake_fidan = make_fake_fidan(
        &root,
        &explain_context_response(
            &file,
            vec![AiDiagnosticSummary {
                file: Some(file.clone()),
                severity: "error".to_string(),
                code: "E0101".to_string(),
                message: "undefined name `completely_unknown_xyz`".to_string(),
                line: 2,
            }],
        ),
        &capture,
    );
    let (base_url, server) = spawn_openai_stub(
        json!({
            "summary": "Replace the undefined symbol with a string literal.",
            "hunks": [{
                "line_start": 2,
                "line_end": 2,
                "old_text": "    print(completely_unknown_xyz)",
                "new_text": "    print(\"hello\")",
                "reason": "E0101 undefined name"
            }]
        })
        .to_string(),
    );
    let config_path = root.join("ai-analysis.toml");
    write_config(&config_path, &base_url);

    let response = run_mcp_request(
        &[
            ("FIDAN_EXE", fake_fidan.display().to_string()),
            (
                "FIDAN_AI_ANALYSIS_CONFIG",
                config_path.display().to_string(),
            ),
        ],
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "suggest_fix",
                "arguments": { "file": file }
            }
        }),
    );

    server.join().expect("join OpenAI stub server");
    std::fs::remove_file(&file).ok();
    std::fs::remove_dir_all(&root).ok();

    let hunks = response["result"]["structuredContent"]["hunks"]
        .as_array()
        .expect("suggest_fix hunks");
    assert_eq!(
        response["result"]["structuredContent"]["summary"],
        "Replace the undefined symbol with a string literal."
    );
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0]["new_text"], "    print(\"hello\")");
}

#[test]
fn mcp_apply_fix_preview_returns_unified_diff() {
    let root = make_temp_dir("mcp_fix_preview_root");
    let capture = root.join("capture.json");
    let file = make_temp_program(
        "mcp_fix_preview",
        "action main {\n    print(completely_unknown_xyz)\n}\nmain()\n",
    );
    let fake_fidan = make_fake_fidan(
        &root,
        &explain_context_response(
            &file,
            vec![AiDiagnosticSummary {
                file: Some(file.clone()),
                severity: "error".to_string(),
                code: "E0101".to_string(),
                message: "undefined name `completely_unknown_xyz`".to_string(),
                line: 2,
            }],
        ),
        &capture,
    );
    let (base_url, server) = spawn_openai_stub(
        json!({
            "summary": "Replace the undefined symbol with a string literal.",
            "hunks": [{
                "line_start": 2,
                "line_end": 2,
                "old_text": "    print(completely_unknown_xyz)",
                "new_text": "    print(\"hello\")",
                "reason": "E0101 undefined name"
            }]
        })
        .to_string(),
    );
    let config_path = root.join("ai-analysis.toml");
    write_config(&config_path, &base_url);

    let response = run_mcp_request(
        &[
            ("FIDAN_EXE", fake_fidan.display().to_string()),
            (
                "FIDAN_AI_ANALYSIS_CONFIG",
                config_path.display().to_string(),
            ),
        ],
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "apply_fix_preview",
                "arguments": { "file": file }
            }
        }),
    );

    server.join().expect("join OpenAI stub server");
    std::fs::remove_file(&file).ok();
    std::fs::remove_dir_all(&root).ok();

    let diff = response["result"]["structuredContent"]["diff"]
        .as_str()
        .expect("apply_fix_preview diff string");
    assert!(diff.contains("--- "));
    assert!(diff.contains("+++ "));
    assert!(diff.contains("-    print(completely_unknown_xyz)"));
    assert!(diff.contains("+    print(\"hello\")"));
}

fn infer_cargo_build_layout(helper_exe: &Path) -> (PathBuf, Option<String>, String) {
    let profile_dir = helper_exe
        .parent()
        .expect("helper executable should have a parent dir");
    let profile_name = profile_dir
        .file_name()
        .and_then(|name| name.to_str())
        .expect("profile directory should have a UTF-8 name")
        .to_string();
    let parent = profile_dir
        .parent()
        .expect("profile directory should have a parent target dir");

    let is_target_root =
        |dir: &Path| dir.join(".rustc_info.json").is_file() || dir.join("CACHEDIR.TAG").is_file();

    if is_target_root(parent) {
        (parent.to_path_buf(), None, profile_name)
    } else if let Some(grandparent) = parent.parent()
        && is_target_root(grandparent)
    {
        let triple = parent
            .file_name()
            .and_then(|name| name.to_str())
            .expect("target triple directory should have a UTF-8 name")
            .to_string();
        (grandparent.to_path_buf(), Some(triple), profile_name)
    } else {
        (parent.to_path_buf(), None, profile_name)
    }
}

fn real_fidan_exe() -> PathBuf {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        if let Ok(path) = std::env::var("FIDAN_EXE")
            && !path.trim().is_empty()
        {
            return PathBuf::from(path);
        }
        let helper_exe = PathBuf::from(env!("CARGO_BIN_EXE_fidan-ai-analysis-helper"));
        let (target_dir, target_triple, profile_name) = infer_cargo_build_layout(&helper_exe);
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");

        let mut cmd = Command::new(env!("CARGO"));
        cmd.args([
            "build",
            "--locked",
            "-p",
            "fidan-cli",
            "--bin",
            "fidan",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(workspace_root)
        .arg("--target-dir")
        .arg(&target_dir);
        if let Some(triple) = target_triple {
            cmd.arg("--target").arg(triple);
        }
        match profile_name.as_str() {
            "debug" => {}
            "release" => {
                cmd.arg("--release");
            }
            other => {
                cmd.arg("--profile").arg(other);
            }
        }

        let output = cmd
            .output()
            .expect("build fidan-cli binary for real-compiler MCP test");
        assert!(
            output.status.success(),
            "cargo build -p fidan-cli failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let built_exe = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|msg| msg["reason"] == "compiler-artifact")
            .find(|msg| msg["target"]["name"] == "fidan")
            .and_then(|msg| msg["executable"].as_str().map(PathBuf::from))
            .expect("cargo build did not report a `fidan` binary executable");
        assert!(
            built_exe.is_file(),
            "expected built fidan binary at {}",
            built_exe.display()
        );
        built_exe
    })
    .clone()
}

fn extract_check_codes(stderr: &str) -> std::collections::BTreeSet<String> {
    let mut codes = std::collections::BTreeSet::new();
    let bytes = stderr.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'['
            && i + 6 < bytes.len()
            && bytes[i + 6] == b']'
            && matches!(bytes[i + 1], b'E' | b'W' | b'R')
            && bytes[i + 2..i + 6].iter().all(u8::is_ascii_digit)
            && let Ok(code) = std::str::from_utf8(&bytes[i + 1..i + 6])
        {
            codes.insert(code.to_string());
        }
    }
    codes
}

fn run_real_check_codes(fidan: &Path, entry: &Path) -> (bool, std::collections::BTreeSet<String>) {
    let output = Command::new(fidan)
        .args(["check", "--max-errors", "0"])
        .arg(entry)
        .output()
        .expect("run fidan check");
    let stderr = String::from_utf8_lossy(&output.stderr);
    (output.status.success(), extract_check_codes(&stderr))
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || match (left.canonicalize(), right.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

#[test]
fn mcp_get_diagnostics_accepts_legacy_payload_without_file_field() {
    let root = make_temp_dir("mcp_legacy_diag_root");
    let capture = root.join("capture.json");
    let file = make_temp_program(
        "mcp_legacy_diag",
        "action main {\n    print(completely_unknown_xyz)\n}\nmain()\n",
    );
    let legacy_response = json!({
        "protocol_version": AI_ANALYSIS_PROTOCOL_VERSION,
        "success": true,
        "result": {
            "kind": "explain_context",
            "file": file,
            "line_start": 1,
            "line_end": 4,
            "total_lines": 4,
            "selected_source": "action main {\n    print(completely_unknown_xyz)\n}\nmain()\n",
            "deterministic_lines": [],
            "module_outline": [],
            "dependencies": [],
            "related_symbols": [],
            "diagnostics": [{
                "severity": "error",
                "code": "E0101",
                "message": "undefined name `completely_unknown_xyz`",
                "line": 2
            }],
            "call_graph": [],
            "type_map": [],
            "runtime_trace": null
        },
        "error": null
    })
    .to_string();
    let fake_fidan = make_fake_fidan(&root, &legacy_response, &capture);

    let response = run_mcp_request(
        &[("FIDAN_EXE", fake_fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "get_diagnostics",
                "arguments": { "file": file }
            }
        }),
    );

    std::fs::remove_file(&file).ok();
    std::fs::remove_dir_all(&root).ok();

    assert_eq!(response["result"]["isError"], false);
    let diagnostics = response["result"]["structuredContent"]
        .as_array()
        .expect("structured diagnostics array");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["code"], "E0101");
    assert_eq!(diagnostics[0]["line"], 2);
    assert!(diagnostics[0].get("file").is_none());
}

#[test]
fn mcp_get_diagnostics_real_compiler_missing_import_matches_check_codes() {
    let fidan = real_fidan_exe();
    let root = make_temp_dir("mcp_real_missing_import");
    let entry = root.join("case.fdn");
    std::fs::write(&entry, "use \"./does-not-exist.fdn\"\n").unwrap();

    let (check_ok, check_codes) = run_real_check_codes(&fidan, &entry);
    assert!(!check_ok, "fidan check should fail on missing import");
    assert!(check_codes.contains("E0106"));

    let response = run_mcp_request(
        &[("FIDAN_EXE", fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "get_diagnostics",
                "arguments": { "file": entry }
            }
        }),
    );

    assert_eq!(response["result"]["isError"], false);
    let diagnostics = response["result"]["structuredContent"]
        .as_array()
        .expect("structured diagnostics array");
    let mcp_codes: std::collections::BTreeSet<String> = diagnostics
        .iter()
        .filter_map(|d| d["code"].as_str().map(str::to_string))
        .collect();
    assert_eq!(mcp_codes, check_codes);
    let missing = diagnostics
        .iter()
        .find(|d| d["code"] == "E0106")
        .expect("E0106 in MCP diagnostics");
    assert_eq!(missing["line"], 1);
    assert!(same_path(
        Path::new(missing["file"].as_str().expect("diagnostic file")),
        &entry
    ));

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn mcp_get_diagnostics_real_compiler_valid_import_has_no_false_e0101() {
    let fidan = real_fidan_exe();
    let root = make_temp_dir("mcp_real_valid_import");
    let dep = root.join("dep.fdn");
    let entry = root.join("main.fdn");
    std::fs::write(&dep, "var value oftype integer = 42\n").unwrap();
    std::fs::write(
        &entry,
        "use \"./dep.fdn\"\naction main {\n    print(value)\n}\nmain()\n",
    )
    .unwrap();

    let (check_ok, check_codes) = run_real_check_codes(&fidan, &entry);
    assert!(check_ok, "fidan check should pass on valid import");
    assert!(check_codes.is_empty());

    let response = run_mcp_request(
        &[("FIDAN_EXE", fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "get_diagnostics",
                "arguments": { "file": entry }
            }
        }),
    );

    assert_eq!(response["result"]["isError"], false);
    let diagnostics = response["result"]["structuredContent"]
        .as_array()
        .expect("structured diagnostics array");
    assert!(
        diagnostics.is_empty(),
        "valid import should produce no diagnostics (no false E0101), got: {diagnostics:?}"
    );

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn mcp_get_diagnostics_real_compiler_transitively_broken_import_preserves_file_and_line() {
    let fidan = real_fidan_exe();
    let root = make_temp_dir("mcp_real_transitive_broken");
    let leaf = root.join("leaf.fdn");
    let mid = root.join("mid.fdn");
    let entry = root.join("main.fdn");
    // Distinct line positions: leaf error on line 6, entry usage on line 3 (entry has 4 lines).
    std::fs::write(
        &leaf,
        "# 1\n# 2\n# 3\n# 4\n# 5\nvar leaf_val oftype integer = \"bad\"\n",
    )
    .unwrap();
    std::fs::write(&mid, "export use \"./leaf.fdn\"\n").unwrap();
    std::fs::write(
        &entry,
        "use \"./mid.fdn\"\naction main {\n    print(leaf_val)\n}\n",
    )
    .unwrap();

    let (check_ok, check_codes) = run_real_check_codes(&fidan, &entry);
    assert!(!check_ok);
    assert!(check_codes.contains("E0201"));

    let response = run_mcp_request(
        &[("FIDAN_EXE", fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "get_diagnostics",
                "arguments": { "file": entry }
            }
        }),
    );

    assert_eq!(response["result"]["isError"], false);
    let diagnostics = response["result"]["structuredContent"]
        .as_array()
        .expect("structured diagnostics array");
    let mcp_codes: std::collections::BTreeSet<String> = diagnostics
        .iter()
        .filter_map(|d| d["code"].as_str().map(str::to_string))
        .collect();
    assert_eq!(mcp_codes, check_codes);

    let leaf_diag = diagnostics
        .iter()
        .find(|d| d["code"] == "E0201")
        .expect("expected transitive E0201");
    assert_eq!(leaf_diag["line"], 6);
    assert!(same_path(
        Path::new(leaf_diag["file"].as_str().expect("leaf file")),
        &leaf
    ));

    let entry_diag = diagnostics
        .iter()
        .find(|d| d["code"] == "E0101")
        .expect("expected downstream E0101");
    assert_eq!(entry_diag["line"], 3);
    assert!(same_path(
        Path::new(entry_diag["file"].as_str().expect("entry file")),
        &entry
    ));

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn mcp_get_diagnostics_real_compiler_import_cycle_matches_check_codes() {
    let fidan = real_fidan_exe();
    let root = make_temp_dir("mcp_real_import_cycle");
    let a = root.join("a.fdn");
    let b = root.join("b.fdn");
    std::fs::write(&a, "use \"./b.fdn\"\naction main {}\n").unwrap();
    std::fs::write(&b, "use \"./a.fdn\"\naction helper {}\n").unwrap();

    let (check_ok, check_codes) = run_real_check_codes(&fidan, &a);
    assert!(!check_ok);
    assert!(check_codes.contains("E0106"));

    let response = run_mcp_request(
        &[("FIDAN_EXE", fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "tools/call",
            "params": {
                "name": "get_diagnostics",
                "arguments": { "file": a }
            }
        }),
    );

    assert_eq!(response["result"]["isError"], false);
    let diagnostics = response["result"]["structuredContent"]
        .as_array()
        .expect("structured diagnostics array");
    let mcp_codes: std::collections::BTreeSet<String> = diagnostics
        .iter()
        .filter_map(|d| d["code"].as_str().map(str::to_string))
        .collect();
    assert_eq!(mcp_codes, check_codes);

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn mcp_get_diagnostics_real_compiler_selected_range_retains_imported_error() {
    let fidan = real_fidan_exe();
    let root = make_temp_dir("mcp_real_selected_range");
    let dep = root.join("dep.fdn");
    let entry = root.join("main.fdn");
    std::fs::write(
        &dep,
        "# 1\n# 2\n# 3\n# 4\nvar broken oftype integer = \"bad\"\n",
    )
    .unwrap();
    std::fs::write(
        &entry,
        "use \"./dep.fdn\"\nvar ok = 1\nprint(ok)\naction other {\n    print(missing_local)\n}\n",
    )
    .unwrap();

    let response = run_mcp_request(
        &[("FIDAN_EXE", fidan.display().to_string())],
        json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "tools/call",
            "params": {
                "name": "get_diagnostics",
                "arguments": {
                    "file": entry,
                    "line_start": 2,
                    "line_end": 3
                }
            }
        }),
    );

    assert_eq!(response["result"]["isError"], false);
    let diagnostics = response["result"]["structuredContent"]
        .as_array()
        .expect("structured diagnostics array");
    assert!(
        !diagnostics
            .iter()
            .any(|d| d["code"] == "E0101" && d["line"] == 5),
        "entry diagnostic outside [2, 3] should be filtered out: {diagnostics:?}"
    );
    let imported = diagnostics
        .iter()
        .find(|d| d["code"] == "E0201")
        .expect("imported E0201 should remain visible for selected range");
    assert_eq!(imported["line"], 5);
    assert!(same_path(
        Path::new(imported["file"].as_str().expect("imported file")),
        &dep
    ));

    std::fs::remove_dir_all(&root).ok();
}
