use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const AI_ANALYSIS_PROTOCOL_VERSION: u32 = 1;
pub const AI_ANALYSIS_HELPER_PROTOCOL_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiAnalysisRequest {
    pub protocol_version: u32,
    pub command: AiAnalysisCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AiAnalysisCommand {
    ExplainContext {
        file: PathBuf,
        line_start: Option<usize>,
        line_end: Option<usize>,
    },
    ModuleOutline {
        file: PathBuf,
    },
    ProjectSummary {
        entry: PathBuf,
    },
    SymbolInfo {
        file: PathBuf,
        symbol: String,
    },
    CallGraph {
        file: PathBuf,
    },
    TypeMap {
        file: PathBuf,
    },
    RuntimeTrace {
        file: PathBuf,
        line_start: Option<usize>,
        line_end: Option<usize>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiAnalysisResponse {
    pub protocol_version: u32,
    pub success: bool,
    pub result: Option<AiAnalysisResult>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AiAnalysisResult {
    ExplainContext(AiExplainContext),
    ModuleOutline(AiModuleOutline),
    ProjectSummary(AiProjectSummary),
    SymbolInfo(AiSymbolInfo),
    CallGraph(AiCallGraph),
    TypeMap(AiTypeMap),
    RuntimeTrace(AiRuntimeTrace),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiExplainContext {
    pub file: PathBuf,
    pub line_start: usize,
    pub line_end: usize,
    pub total_lines: usize,
    pub selected_source: String,
    pub deterministic_lines: Vec<AiDeterministicExplainLine>,
    pub module_outline: Vec<AiOutlineItem>,
    pub dependencies: Vec<AiDependency>,
    pub related_symbols: Vec<AiSymbolRef>,
    pub diagnostics: Vec<AiDiagnosticSummary>,
    pub call_graph: Vec<AiCallNode>,
    pub type_map: Vec<AiTypedBinding>,
    pub runtime_trace: Option<AiRuntimeTrace>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiDeterministicExplainLine {
    pub line: usize,
    pub source: String,
    pub what_it_does: String,
    pub inferred_type: Option<String>,
    pub reads: Vec<String>,
    pub writes: Vec<String>,
    pub risks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiOutlineItem {
    pub kind: String,
    pub name: String,
    pub line: usize,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiDependency {
    pub path: String,
    pub alias: Option<String>,
    pub is_re_export: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiSymbolRef {
    pub name: String,
    pub kind: String,
    pub file: PathBuf,
    pub line: usize,
    pub snippet: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiDiagnosticSummary {
    /// Source file containing this diagnostic. Absent in legacy protocol-1
    /// payloads, in which case consumers fall back to the requested entry file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    pub severity: String,
    pub code: String,
    pub message: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiModuleOutline {
    pub file: PathBuf,
    pub items: Vec<AiOutlineItem>,
    pub dependencies: Vec<AiDependency>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiProjectSummary {
    pub entry: PathBuf,
    pub file_count: usize,
    pub files: Vec<PathBuf>,
    pub top_level_items: Vec<AiOutlineItem>,
    pub dependencies: Vec<AiDependency>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiSymbolInfo {
    pub file: PathBuf,
    pub symbol: String,
    pub matches: Vec<AiSymbolRef>,
}

/// One node in the call graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiCallNode {
    /// Caller identity: top-level actions use `"name"`, object methods (with
    /// constructors as `"ObjectName::new"`) use `"ObjectName::method"`, and
    /// extension actions use `"TargetType::method"`.
    pub caller: String,
    /// Deduplicated call targets invoked inside this body. Statically resolved
    /// object methods are emitted as `"OwnerType::method"`, while top-level
    /// actions, builtins, and dynamic or unresolved calls are kept bare.
    pub callees: Vec<String>,
    /// Declaration line in the source file.
    pub line: usize,
    /// True when this body invokes a statically resolved target whose identity
    /// equals `caller`.
    pub is_recursive: bool,
}

/// Static call graph for the whole module.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiCallGraph {
    pub nodes: Vec<AiCallNode>,
}

/// One typed binding (variable, constant, or parameter) discovered statically.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiTypedBinding {
    /// Variable / parameter name.
    pub name: String,
    /// Inferred type string (e.g. `"integer"`, `"string"`, `"bool"`).
    pub inferred_type: String,
    /// Source line of the declaration.
    pub line: usize,
    /// `"var"`, `"const"`, or `"param"`.
    pub kind: String,
}

/// Type map for the whole module (or a selected range).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiTypeMap {
    pub bindings: Vec<AiTypedBinding>,
}

/// A single step in a static execution trace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiTraceStep {
    /// Category: `"assign"`, `"call"`, `"return"`, `"branch"`,
    /// `"loop"`, `"concurrent"`, `"panic"`, `"import"`, or `"other"`.
    pub kind: String,
    /// Human-readable description of what this step does.
    pub description: String,
    /// Source line, if known.
    pub line: Option<usize>,
    /// Static value hint (e.g. `"42"` for an integer literal), if determinable.
    pub value: Option<String>,
}

/// A static trace simulating execution order for the selected range.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiRuntimeTrace {
    pub steps: Vec<AiTraceStep>,
    /// True when the step limit (250) was reached before visiting all statements.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiAnalysisHelperRequest {
    pub protocol_version: u32,
    pub command: AiAnalysisHelperCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiFixMode {
    Diagnostics,
    Improve,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AiAnalysisHelperCommand {
    Explain {
        file: PathBuf,
        line_start: Option<usize>,
        line_end: Option<usize>,
        prompt: Option<String>,
        fidan_path: Option<PathBuf>,
    },
    Fix {
        /// Path of the source file (for display only — source is passed inline).
        file: PathBuf,
        /// Source content after deterministic high-confidence fixes have been applied.
        source: String,
        /// Remaining diagnostics that could not be auto-fixed.
        diagnostics: Vec<AiDiagnosticSummary>,
        /// Optional compiler-backed context derived from the patched source.
        #[serde(default)]
        explain_context: Box<Option<AiExplainContext>>,
        /// Whether the AI should resolve compiler diagnostics or perform general improvements.
        mode: AiFixMode,
        /// Optional steering prompt from the user.
        prompt: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiAnalysisHelperResponse {
    pub protocol_version: u32,
    pub success: bool,
    pub result: Option<AiAnalysisHelperResult>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AiAnalysisHelperResult {
    Explain(AiStructuredExplanation),
    Fix(AiFixResult),
}

/// One source-text hunk returned by the AI fixer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiFixHunk {
    /// Line number of the first line to replace (1-based, inclusive).
    pub line_start: usize,
    /// Line number of the last line to replace (1-based, inclusive).
    pub line_end: usize,
    /// Exact original text (used to verify the hunk is still applicable).
    pub old_text: String,
    /// Replacement text (the minimal fix).
    pub new_text: String,
    /// One-sentence rationale explaining what diagnostic this resolves.
    pub reason: String,
}

/// Full fix result returned by the AI analysis helper.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiFixResult {
    /// High-level summary of all changes made.
    pub summary: String,
    /// Individual text hunks to apply (in any order; `fix.rs` sorts them).
    pub hunks: Vec<AiFixHunk>,
    /// Model identifier returned by the provider, if available.
    pub model: Option<String>,
    /// Provider name (`"openai-compatible"`, `"anthropic"`, etc.).
    pub provider: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiStructuredExplanation {
    pub summary: String,
    pub input_output_behavior: String,
    pub dependencies: String,
    pub possible_edge_cases: String,
    pub why_pattern_is_used: String,
    pub related_symbols: String,
    pub underlying_behaviour: String,
    pub model: Option<String>,
    pub provider: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_diagnostic_summary_without_file_deserializes_to_none() {
        let legacy = r#"{
            "severity": "error",
            "code": "E0101",
            "message": "undefined name `x`",
            "line": 4
        }"#;
        let parsed: AiDiagnosticSummary =
            serde_json::from_str(legacy).expect("legacy diagnostic payload should deserialize");
        assert_eq!(parsed.file, None);
        assert_eq!(parsed.severity, "error");
        assert_eq!(parsed.code, "E0101");
        assert_eq!(parsed.message, "undefined name `x`");
        assert_eq!(parsed.line, 4);

        let reserialized: serde_json::Value =
            serde_json::to_value(&parsed).expect("serialize diagnostic summary");
        assert!(
            reserialized.get("file").is_none(),
            "file: None should be omitted when serializing: {reserialized}"
        );
    }

    #[test]
    fn diagnostic_summary_with_file_round_trips() {
        let diag = AiDiagnosticSummary {
            file: Some(PathBuf::from("dep.fdn")),
            severity: "error".to_string(),
            code: "E0201".to_string(),
            message: "type mismatch".to_string(),
            line: 7,
        };
        let encoded = serde_json::to_string(&diag).expect("serialize diagnostic with file");
        let decoded: AiDiagnosticSummary =
            serde_json::from_str(&encoded).expect("deserialize diagnostic with file");
        assert_eq!(decoded.file, Some(PathBuf::from("dep.fdn")));
        assert_eq!(decoded.code, "E0201");
        assert_eq!(decoded.line, 7);
    }
}
