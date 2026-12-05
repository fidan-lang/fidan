use crate::{config, fidan_client, provider};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

pub fn serve() -> Result<()> {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut stdout = std::io::stdout().lock();

    loop {
        let Some(message_result) = read_message(&mut reader)? else {
            return Ok(());
        };
        let message = match message_result {
            Ok(message) => message,
            Err(error) => {
                write_message(
                    &mut stdout,
                    json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": {"code": -32700, "message": error}
                    }),
                )?;
                continue;
            }
        };
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            continue;
        };
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                if let Some(id) = id {
                    write_message(
                        &mut stdout,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2024-11-05",
                                "serverInfo": {
                                    "name": "fidan-ai-analysis-helper",
                                    "version": env!("CARGO_PKG_VERSION")
                                },
                                "capabilities": {
                                    "tools": {}
                                }
                            }
                        }),
                    )?;
                }
            }
            "notifications/initialized" => {}
            "tools/list" => {
                if let Some(id) = id {
                    write_message(
                        &mut stdout,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": tool_catalog()
                            }
                        }),
                    )?;
                }
            }
            "tools/call" => {
                if let Some(id) = id {
                    let params = match validate_tool_call(&params) {
                        Ok(params) => params,
                        Err(error) => {
                            write_message(
                                &mut stdout,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {"code": -32602, "message": error}
                                }),
                            )?;
                            continue;
                        }
                    };
                    let result = handle_tool_call(&params);
                    match result {
                        Ok(value) => write_message(
                            &mut stdout,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
                                        }
                                    ],
                                    "structuredContent": value,
                                    "isError": false
                                }
                            }),
                        )?,
                        Err(error) => write_message(
                            &mut stdout,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [
                                        {
                                            "type": "text",
                                            "text": format!("{error:#}")
                                        }
                                    ],
                                    "isError": true
                                }
                            }),
                        )?,
                    }
                }
            }
            "ping" => {
                if let Some(id) = id {
                    write_message(
                        &mut stdout,
                        json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                    )?;
                }
            }
            _ => {
                if let Some(id) = id {
                    write_message(
                        &mut stdout,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32601,
                                "message": format!("unsupported MCP method `{method}`")
                            }
                        }),
                    )?;
                }
            }
        }
    }
}

fn tool_catalog() -> Vec<Value> {
    [
        (
            "explain_target_context",
            "Return grounded explain context for a file/range.",
        ),
        (
            "get_diagnostics",
            "Return diagnostics for a file or selected range.",
        ),
        (
            "module_outline",
            "Return the top-level outline for a Fidan source file.",
        ),
        (
            "project_summary",
            "Return the entry file plus imported project files and top-level items.",
        ),
        (
            "symbol_info",
            "Return matching top-level symbol definitions for a file and symbol name.",
        ),
        (
            "get_call_chain",
            "Return the static call graph for a Fidan source file.",
        ),
        (
            "get_type_info",
            "Return the inferred type map for a Fidan source file.",
        ),
        (
            "get_runtime_trace",
            "Return a static source-level trace (not live execution) for a file or selected range.",
        ),
        (
            "suggest_fix",
            "Return validated AI fix hunks for a file or selected range without applying them.",
        ),
        (
            "apply_fix_preview",
            "Return a unified diff preview for validated AI fix hunks without applying them.",
        ),
    ]
    .into_iter()
    .map(|(name, description)| tool(name, description))
    .collect()
}

fn validate_tool_call(params: &Value) -> std::result::Result<Value, String> {
    let mut params = params
        .as_object()
        .cloned()
        .ok_or_else(|| "`params` must be a JSON object".to_string())?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "tool call requires a string `name`".to_string())?;
    let selected = tool_catalog()
        .into_iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        .ok_or_else(|| format!("unsupported MCP tool `{name}`"))?;

    let empty_arguments = json!({});
    let arguments = params.get("arguments").unwrap_or(&empty_arguments);
    let normalized = validate_argument_schema(&selected["inputSchema"], arguments, "arguments")?;
    params.insert("arguments".to_string(), normalized);
    Ok(Value::Object(params))
}

fn validate_argument_schema(
    schema: &Value,
    value: &Value,
    path: &str,
) -> std::result::Result<Value, String> {
    match schema.get("type").and_then(Value::as_str) {
        Some("object") => {
            let object = value
                .as_object()
                .ok_or_else(|| format!("`{path}` must be an object"))?;
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required {
                    let key = key.as_str().unwrap_or_default();
                    if !object.contains_key(key) {
                        return Err(format!("missing required argument `{key}`"));
                    }
                }
            }
            let properties = schema.get("properties").and_then(Value::as_object);
            if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
                for key in object.keys() {
                    if properties.is_none_or(|properties| !properties.contains_key(key)) {
                        return Err(format!("unknown tool argument `{key}`"));
                    }
                }
            }
            let mut normalized = object.clone();
            if let Some(properties) = properties {
                for (key, subschema) in properties {
                    if let Some(child) = object.get(key) {
                        normalized.insert(
                            key.clone(),
                            validate_argument_schema(subschema, child, &format!("{path}.{key}"))?,
                        );
                    }
                }
            }
            Ok(Value::Object(normalized))
        }
        Some("string") => {
            if !value.is_string() {
                return Err(format!("`{path}` must be a string"));
            }
            Ok(value.clone())
        }
        Some("integer") => normalize_integer(schema, value, path).map(Value::from),
        _ => Ok(value.clone()),
    }
}

fn normalize_integer(
    schema: &Value,
    value: &Value,
    path: &str,
) -> std::result::Result<u64, String> {
    let invalid = || format!("`{path}` must be a non-negative integer");
    let number = if let Some(number) = value.as_u64() {
        number
    } else {
        let number = value.as_f64().ok_or_else(invalid)?;
        if !number.is_finite()
            || number < 0.0
            || number.fract() != 0.0
            || number >= 18_446_744_073_709_551_616.0
        {
            return Err(invalid());
        }
        number as u64
    };

    if let Some(minimum) = schema.get("minimum").and_then(Value::as_u64)
        && number < minimum
    {
        return Err(format!("`{path}` must be at least {minimum}"));
    }
    if let Some(maximum) = schema.get("maximum").and_then(Value::as_u64)
        && number > maximum
    {
        return Err(format!("`{path}` must be at most {maximum}"));
    }
    if usize::try_from(number).is_err() {
        return Err(format!("`{path}` is too large for this platform"));
    }
    Ok(number)
}

fn handle_tool_call(params: &Value) -> Result<Value> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .context("tool call was missing `name`")?;
    let args = params
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match name {
        "explain_target_context" => {
            let file = required_path(&args, "file")?;
            let line_start = optional_usize(&args, "line_start");
            let line_end = optional_usize(&args, "line_end");
            Ok(serde_json::to_value(
                fidan_client::request_explain_context(None, &file, line_start, line_end)?,
            )?)
        }
        "get_diagnostics" => {
            let file = required_path(&args, "file")?;
            let line_start = optional_usize(&args, "line_start");
            let line_end = optional_usize(&args, "line_end");
            let context = fidan_client::request_explain_context(None, &file, line_start, line_end)?;
            Ok(serde_json::to_value(context.diagnostics)?)
        }
        "module_outline" => {
            let file = required_path(&args, "file")?;
            fidan_client::request_module_outline(None, &file)
        }
        "project_summary" => {
            let entry = required_path(&args, "entry")?;
            fidan_client::request_project_summary(None, &entry)
        }
        "symbol_info" => {
            let file = required_path(&args, "file")?;
            let symbol = args
                .get("symbol")
                .and_then(Value::as_str)
                .context("symbol_info requires `symbol`")?;
            fidan_client::request_symbol_info(None, &file, symbol)
        }
        "get_call_chain" => {
            let file = required_path(&args, "file")?;
            Ok(serde_json::to_value(fidan_client::request_call_graph(
                None, &file,
            )?)?)
        }
        "get_type_info" => {
            let file = required_path(&args, "file")?;
            Ok(serde_json::to_value(fidan_client::request_type_map(
                None, &file,
            )?)?)
        }
        "get_runtime_trace" => {
            let file = required_path(&args, "file")?;
            let line_start = optional_usize(&args, "line_start");
            let line_end = optional_usize(&args, "line_end");
            Ok(serde_json::to_value(fidan_client::request_runtime_trace(
                None, &file, line_start, line_end,
            )?)?)
        }
        "suggest_fix" => {
            let file = required_path(&args, "file")?;
            let prompt = optional_string(&args, "prompt");
            let line_start = optional_usize(&args, "line_start");
            let line_end = optional_usize(&args, "line_end");
            Ok(serde_json::to_value(run_fix_suggestion(
                &file,
                line_start,
                line_end,
                prompt.as_deref(),
            )?)?)
        }
        "apply_fix_preview" => {
            let file = required_path(&args, "file")?;
            let prompt = optional_string(&args, "prompt");
            let line_start = optional_usize(&args, "line_start");
            let line_end = optional_usize(&args, "line_end");
            let fix_result = run_fix_suggestion(&file, line_start, line_end, prompt.as_deref())?;
            Ok(json!({
                "summary": fix_result.summary,
                "diff": render_unified_diff(&file, &fix_result.hunks)
            }))
        }
        _ => anyhow::bail!("unsupported MCP tool `{name}`"),
    }
}

fn run_fix_suggestion(
    file: &std::path::Path,
    line_start: Option<usize>,
    line_end: Option<usize>,
    prompt: Option<&str>,
) -> Result<fidan_driver::AiFixResult> {
    let source = std::fs::read_to_string(file)
        .with_context(|| format!("failed to read `{}`", file.display()))?;
    let context = fidan_client::request_explain_context(None, file, line_start, line_end)?;
    if context.diagnostics.is_empty() {
        return Ok(fidan_driver::AiFixResult {
            summary: "No fixes needed.".to_string(),
            hunks: vec![],
            model: None,
            provider: None,
        });
    }
    let cfg = config::load()?;
    provider::run_fix(
        &cfg,
        file,
        &source,
        &context.diagnostics,
        Some(&context),
        fidan_driver::AiFixMode::Diagnostics,
        prompt,
    )
}

fn render_unified_diff(file: &std::path::Path, hunks: &[fidan_driver::AiFixHunk]) -> String {
    if hunks.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    out.push_str(&format!("--- {}\n", file.display()));
    out.push_str(&format!("+++ {}\n", file.display()));

    let mut sorted = hunks.to_vec();
    sorted.sort_by_key(|h| h.line_start);
    for hunk in &sorted {
        let old_count = if hunk.old_text.is_empty() {
            0
        } else {
            hunk.old_text.trim_end_matches('\n').lines().count()
        };
        let new_count = if hunk.new_text.is_empty() {
            0
        } else {
            hunk.new_text.trim_end_matches('\n').lines().count()
        };
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.line_start, old_count, hunk.line_start, new_count
        ));
        for line in hunk.old_text.trim_end_matches('\n').lines() {
            out.push('-');
            out.push_str(line);
            out.push('\n');
        }
        for line in hunk.new_text.trim_end_matches('\n').lines() {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn read_message(reader: &mut impl BufRead) -> Result<Option<std::result::Result<Value, String>>> {
    const MAX_MCP_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader
            .read_line(&mut line)
            .context("failed to read MCP JSON-RPC line")?;
        if bytes == 0 {
            return Ok(None);
        }
        if line.len() > MAX_MCP_MESSAGE_BYTES {
            anyhow::bail!("MCP message exceeds 8 MiB");
        }
        let payload = line.trim_end_matches(&['\r', '\n'][..]);
        if payload.is_empty() {
            continue;
        }
        let value = serde_json::from_str(payload)
            .map_err(|error| format!("invalid JSON-RPC message: {error}"));
        return Ok(Some(value));
    }
}

fn write_message(writer: &mut impl Write, value: Value) -> Result<()> {
    let payload = serde_json::to_vec(&value).context("failed to serialize MCP JSON-RPC")?;
    writer
        .write_all(&payload)
        .context("failed to write MCP JSON-RPC body")?;
    writer
        .write_all(b"\n")
        .context("failed to write MCP JSON-RPC newline")?;
    writer.flush().context("failed to flush MCP output")
}

fn tool(name: &str, description: &str) -> Value {
    let mut properties = serde_json::Map::new();
    let mut required: Vec<&str> = Vec::new();

    if name == "project_summary" {
        properties.insert(
            "entry".to_string(),
            json!({"type": "string", "description": "Entry .fdn source file path"}),
        );
        required.push("entry");
    } else {
        properties.insert(
            "file".to_string(),
            json!({"type": "string", "description": "Fidan .fdn source file path"}),
        );
        required.push("file");
    }

    if name == "symbol_info" {
        properties.insert(
            "symbol".to_string(),
            json!({"type": "string", "description": "Symbol name to inspect"}),
        );
        required.push("symbol");
    }

    if matches!(
        name,
        "explain_target_context"
            | "get_diagnostics"
            | "get_runtime_trace"
            | "suggest_fix"
            | "apply_fix_preview"
    ) {
        properties.insert(
            "line_start".to_string(),
            json!({"type": "integer", "minimum": 1, "maximum": usize::MAX as u64, "description": "Optional first source line, 1-based"}),
        );
        properties.insert(
            "line_end".to_string(),
            json!({"type": "integer", "minimum": 1, "maximum": usize::MAX as u64, "description": "Optional last source line, 1-based"}),
        );
    }
    if matches!(name, "suggest_fix" | "apply_fix_preview") {
        properties.insert(
            "prompt".to_string(),
            json!({"type": "string", "description": "Optional steering instructions for the AI"}),
        );
    }

    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        }
    })
}

fn required_path(args: &serde_json::Map<String, Value>, key: &str) -> Result<PathBuf> {
    let value = args
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("tool argument `{key}` is required"))?;
    Ok(PathBuf::from(value))
}

fn optional_usize(args: &serde_json::Map<String, Value>, key: &str) -> Option<usize> {
    args.get(key)
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
}

fn optional_string(args: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}
