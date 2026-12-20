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
    let packet = std::str::from_utf8(&packet).expect("JSON-RPC packet should be UTF-8");
    run_mcp_raw_request(envs, packet)
}

fn run_mcp_raw_request(envs: &[(&str, String)], packet: &str) -> Value {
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
        stdin
            .write_all(packet.as_bytes())
            .expect("write MCP packet");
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

    let explain = tools
        .iter()
        .find(|tool| tool["name"] == "explain_target_context")
        .expect("explain_target_context tool");
    for argument in ["line_start", "line_end"] {
        let schema = &explain["inputSchema"]["properties"][argument];
        assert_eq!(schema["type"], "integer");
        assert_eq!(schema["minimum"], 1);
        assert_eq!(schema["maximum"], usize::MAX as u64);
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

#[test]
fn mcp_invalid_arguments_return_invalid_params_before_compiler_execution() {
    let root = make_temp_dir("mcp_invalid_arguments_root");
    let capture = root.join("capture.json");
    let file = make_temp_program("mcp_invalid_arguments", "print(1)\n");
    let file = file.display().to_string();
    let fake_fidan = make_fake_fidan(
        &root,
        &explain_context_response(Path::new(&file), vec![]),
        &capture,
    );
    let envs = [("FIDAN_EXE", fake_fidan.display().to_string())];
    let calls = [
        (
            "explain_target_context",
            json!({"file": file, "line_start": -1}),
        ),
        (
            "explain_target_context",
            json!({"file": file, "line_start": "oops"}),
        ),
        (
            "explain_target_context",
            json!({"file": file, "line_start": 1.5}),
        ),
        (
            "explain_target_context",
            json!({"file": file, "line_start": 1e100}),
        ),
        (
            "explain_target_context",
            json!({"file": file, "line_end": 0}),
        ),
        (
            "explain_target_context",
            json!({"file": file, "unexpected": true}),
        ),
        ("explain_target_context", json!({"line_start": 1})),
        ("explain_target_context", json!([])),
        ("explain_target_context", json!("not-an-object")),
        ("not_a_tool", json!({"file": file})),
    ];

    for (index, (name, arguments)) in calls.into_iter().enumerate() {
        let response = run_mcp_request(
            &envs,
            json!({
                "jsonrpc": "2.0",
                "id": 100 + index,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }),
        );
        assert_eq!(
            response["error"]["code"], -32602,
            "unexpected response for case {index}: {response}"
        );
        assert!(response["error"]["message"].is_string());
        assert!(response.get("result").is_none());
    }
    assert!(
        !capture.exists(),
        "invalid requests must not reach the compiler"
    );

    let response = run_mcp_request(
        &envs,
        json!({
            "jsonrpc": "2.0",
            "id": 200,
            "method": "tools/call",
            "params": {
                "name": "explain_target_context",
                "arguments": {"file": file, "line_start": 1, "line_end": 1}
            }
        }),
    );
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(capture.exists());

    std::fs::remove_file(&file).ok();
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn mcp_every_listed_tool_is_recognized_by_argument_validation() {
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
    assert!(!tools.is_empty());

    for (index, tool) in tools.iter().enumerate() {
        let name = tool["name"].as_str().expect("advertised tool name");
        let response = run_mcp_request(
            &[],
            json!({
                "jsonrpc": "2.0",
                "id": 100 + index,
                "method": "tools/call",
                "params": {
                    "name": name,
                    "arguments": {"__catalog_recognition_probe__": true}
                }
            }),
        );
        assert_eq!(
            response["error"]["code"], -32602,
            "advertised tool `{name}` was not validated: {response}"
        );
        let message = response["error"]["message"].as_str().unwrap_or_default();
        assert!(
            !message.contains("unsupported MCP tool"),
            "advertised tool `{name}` was rejected by the name lookup: {message}"
        );
    }

    let response = run_mcp_request(
        &[],
        json!({
            "jsonrpc": "2.0",
            "id": 200,
            "method": "tools/call",
            "params": {"name": "not_a_tool", "arguments": {}}
        }),
    );
    assert_eq!(response["error"]["code"], -32602);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("unsupported MCP tool")
    );
}

#[test]
fn mcp_integral_number_representations_reach_dispatch_as_integers() {
    let root = make_temp_dir("mcp_integral_numbers_root");
    let capture = root.join("capture.json");
    let file = make_temp_program("mcp_integral_numbers", "print(1)\n");
    let fake_fidan = make_fake_fidan(&root, &explain_context_response(&file, vec![]), &capture);
    let envs = [("FIDAN_EXE", fake_fidan.display().to_string())];
    let file = serde_json::to_string(&file.display().to_string()).expect("encode file path");

    for representation in ["1", "1.0", "1e0"] {
        std::fs::remove_file(&capture).ok();
        let packet = format!(
            r#"{{"jsonrpc":"2.0","id":300,"method":"tools/call","params":{{"name":"explain_target_context","arguments":{{"file":{file},"line_start":{representation},"line_end":{representation}}}}}}}"#
        );
        let response = run_mcp_raw_request(&envs, &packet);
        assert_eq!(
            response["result"]["isError"], false,
            "representation `{representation}` was rejected: {response}"
        );

        let captured: Value =
            serde_json::from_slice(&std::fs::read(&capture).expect("compiler request capture"))
                .expect("parse compiler request");
        assert_eq!(
            captured["command"]["line_start"], 1,
            "line_start was not normalized for `{representation}`"
        );
        assert_eq!(
            captured["command"]["line_end"], 1,
            "line_end was not normalized for `{representation}`"
        );
        assert_eq!(captured["command"]["kind"], "explain_context");
    }

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn mcp_malformed_json_line_gets_parse_error_and_server_continues() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fidan-ai-analysis-helper"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch MCP helper");
    {
        let stdin = child.stdin.as_mut().expect("helper stdin");
        stdin
            .write_all(b"not-json\n")
            .expect("write malformed line");
        stdin
            .write_all(
                serde_json::to_string(&json!({
                    "jsonrpc": "2.0", "id": 9, "method": "ping"
                }))
                .expect("serialize ping")
                .as_bytes(),
            )
            .expect("write ping");
        stdin.write_all(b"\n").expect("write ping newline");
    }
    let output = child.wait_with_output().expect("wait for MCP helper");
    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout utf-8");
    let messages = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON-RPC response"))
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 2, "expected parse error and ping: {stdout}");
    assert_eq!(messages[0]["id"], Value::Null);
    assert_eq!(messages[0]["error"]["code"], -32700);
    assert_eq!(messages[1]["id"], 9);
    assert_eq!(messages[1]["result"], json!({}));
}
