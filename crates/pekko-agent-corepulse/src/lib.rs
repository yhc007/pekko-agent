//! CorePulse tools for the pekko-agent orchestrator.
//!
//! CorePulse is a Rust re-implementation of Pasqal's Pulser (neutral-atom pulse sequences).
//! It exposes three LLM tools through its CLI, `corepulse tool`:
//!
//! | tool | what it does | needs a store |
//! |---|---|---|
//! | `corepulse_validate` | schema + device-constraint check of a Pulser abstract-repr JSON | no |
//! | `corepulse_emulate` | local noiseless state-vector emulation; the job and results are stored | yes |
//! | `corepulse_search_similar` | similar stored sequences (register geometry and pulse shapes) | yes |
//!
//! This crate runs that CLI as a subprocess (one process per call) instead of linking CorePulse:
//! CorePulse vendors its own `pekko-actor`/`coredb` snapshot with the same crate names and versions as
//! `../rust-pekko`, and cargo cannot link both into one build. The tool definitions come from
//! `corepulse tool --list`, so they always match the installed binary.
//!
//! Configuration (environment, read by [`CorePulseConfig::from_env`]):
//! - `COREPULSE_BIN`: path of the `corepulse` binary. Unset = CorePulse is not registered.
//! - `COREPULSE_STORE`: CorePulse store directory (CoreDB + CoreVecDB). Unset = only `corepulse_validate`.
//!   The CLI locks `<store>/.lock`, so concurrent calls wait for each other instead of corrupting the store.
//!
//! Registration: [`register_corepulse_tools`] adds the tools to a [`ToolRegistry`], and
//! [`agent_info`] / [`agent_profile`] describe the `corepulse-agent` for `OrchestratorMessage::RegisterAgent`
//! (tool whitelist and a CorePulse system prompt, so the agent does not get the EHS prompt).
//!
//! No tool submits to a cloud QPU or emulator (CorePulse keeps cloud submission out of the LLM tools).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pekko_agent_core::{
    AgentInfo, AgentProfile, AgentStatus, Tool, ToolContext, ToolDefinition, ToolError, ToolOutput,
};
use pekko_agent_tools::ToolRegistry;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, info, warn};

/// Agent id used for [`agent_info`].
pub const AGENT_ID: &str = "corepulse-agent";
/// Environment variable with the `corepulse` binary path.
pub const ENV_BIN: &str = "COREPULSE_BIN";
/// Environment variable with the CorePulse store directory.
pub const ENV_STORE: &str = "COREPULSE_STORE";

/// System prompt of the `corepulse-agent` (set in [`agent_profile`]).
pub const SYSTEM_PROMPT: &str = "\
당신은 중성원자 양자 펄스 시퀀스를 다루는 CorePulse 에이전트입니다.\n\
CorePulse는 Pasqal Pulser 1.10.0을 Rust로 다시 구현한 도구입니다. 시퀀스는 Pulser abstract representation JSON(문자열)으로 주고받습니다.\n\
\n\
[도구]\n\
- corepulse_validate: 시퀀스가 스키마와 장비 제약(AnalogDevice 등)을 지키는지 확인합니다. 저장하지 않습니다. 변수가 있으면 variables에 값을 모두 주어야 build까지 검사합니다.\n\
- corepulse_emulate: 노이즈 없는 로컬 상태벡터 에뮬레이터로 실행하고 확률이 높은 bitstring을 돌려줍니다('1' = Rydberg 상태). 작업과 결과가 저장됩니다.\n\
- corepulse_search_similar: 저장된 시퀀스 중 원자 배치와 펄스 모양이 비슷한 것을 찾습니다. score는 코사인 거리로, 작을수록 비슷합니다.\n\
\n\
[규칙]\n\
- 시퀀스 JSON을 직접 지어내지 말고, 사용자가 준 JSON을 그대로 도구에 넘기세요.\n\
- 실행하기 전에 corepulse_validate로 먼저 확인하고, 오류가 있으면 단계(stage)와 메시지를 사용자에게 설명하세요.\n\
- 도구 결과의 수치(확률, 시간 ns, 거리)를 그대로 인용하고, 단위(ns, rad/µs, µm)를 밝히세요.\n\
- 실제 양자 컴퓨터(QPU)나 클라우드에 제출하는 기능은 없습니다. 요청을 받으면 그렇게 안내하세요.\n\
- 한국어로 답변하세요.";

/// Where to find CorePulse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorePulseConfig {
    /// `corepulse` binary
    pub bin: PathBuf,
    /// Store directory for `corepulse_emulate` / `corepulse_search_similar` (created if missing)
    pub store: Option<PathBuf>,
}

impl CorePulseConfig {
    /// Binary only (no store: only `corepulse_validate` is registered).
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        CorePulseConfig {
            bin: bin.into(),
            store: None,
        }
    }

    /// With a store directory.
    pub fn with_store(mut self, store: impl Into<PathBuf>) -> Self {
        self.store = Some(store.into());
        self
    }

    /// `COREPULSE_BIN` (+ optional `COREPULSE_STORE`). `None` when `COREPULSE_BIN` is unset or empty.
    pub fn from_env() -> Option<Self> {
        let non_empty = |key| std::env::var_os(key).filter(|v| !v.is_empty());
        let mut cfg = CorePulseConfig::new(non_empty(ENV_BIN)?);
        if let Some(store) = non_empty(ENV_STORE) {
            cfg = cfg.with_store(store);
        }
        Some(cfg)
    }
}

/// Failure to talk to the `corepulse` binary (listing the tools).
#[derive(Debug, thiserror::Error)]
pub enum CorePulseError {
    /// The binary could not be started.
    #[error("cannot run {bin}: {source}")]
    Spawn {
        /// binary path
        bin: String,
        /// cause
        source: std::io::Error,
    },
    /// The binary exited with an error.
    #[error("`corepulse tool` exited with {status}: {stderr}")]
    Exit {
        /// exit status
        status: String,
        /// end of stderr
        stderr: String,
    },
    /// The output was not what `corepulse tool` prints.
    #[error("unexpected `corepulse tool` output: {0}")]
    Protocol(String),
}

/// One entry of `corepulse tool --list`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CliToolSpec {
    /// tool name
    pub name: String,
    /// description shown to the LLM
    pub description: String,
    /// input JSON Schema
    pub input_schema: Value,
    /// default time limit (ms)
    pub timeout_ms: u64,
    /// same input → same result, no store change
    pub idempotent: bool,
    /// needs `COREPULSE_STORE`
    pub needs_store: bool,
}

/// Last `max` characters of stderr (CorePulse writes CoreVecDB log lines there).
fn stderr_tail(out: &Output, max: usize) -> String {
    let text = String::from_utf8_lossy(&out.stderr);
    let text = text.trim();
    let start = text
        .char_indices()
        .rev()
        .nth(max.saturating_sub(1))
        .map_or(0, |(i, _)| i);
    text[start..].to_string()
}

/// The JSON line `corepulse tool` printed (the last non-empty stdout line).
fn stdout_json(out: &Output) -> Result<Value, String> {
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| "empty stdout".to_string())?;
    serde_json::from_str(line).map_err(|e| format!("{e}: {line}"))
}

fn spawn(cfg: &CorePulseConfig, args: &[&str]) -> Result<tokio::process::Child, CorePulseError> {
    Command::new(&cfg.bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // On timeout the child keeps running to completion so CorePulse finishes writing its store.
        .kill_on_drop(false)
        .spawn()
        .map_err(|source| CorePulseError::Spawn {
            bin: cfg.bin.display().to_string(),
            source,
        })
}

/// `corepulse tool --list`.
pub async fn list_tool_specs(cfg: &CorePulseConfig) -> Result<Vec<CliToolSpec>, CorePulseError> {
    let child = spawn(cfg, &["tool", "--list"])?;
    let out = child
        .wait_with_output()
        .await
        .map_err(|source| CorePulseError::Spawn {
            bin: cfg.bin.display().to_string(),
            source,
        })?;
    if !out.status.success() {
        return Err(CorePulseError::Exit {
            status: out.status.to_string(),
            stderr: stderr_tail(&out, 2000),
        });
    }
    let value = stdout_json(&out).map_err(CorePulseError::Protocol)?;
    serde_json::from_value(value).map_err(|e| CorePulseError::Protocol(e.to_string()))
}

/// One CorePulse tool; each call runs `corepulse tool <name> [--store DIR]` with the input on stdin.
#[derive(Debug, Clone)]
pub struct CorePulseTool {
    cfg: Arc<CorePulseConfig>,
    spec: CliToolSpec,
}

impl CorePulseTool {
    /// Tool from a `--list` entry.
    pub fn new(cfg: Arc<CorePulseConfig>, spec: CliToolSpec) -> Self {
        CorePulseTool { cfg, spec }
    }

    /// The `--list` entry.
    pub fn spec(&self) -> &CliToolSpec {
        &self.spec
    }

    /// Time limit of one call: the caller's limit, but at least the tool's own default.
    /// (The orchestrator passes the same 10 s to every tool; emulation needs up to 120 s.)
    pub fn time_limit(&self, ctx: &ToolContext) -> Duration {
        ctx.timeout.max(Duration::from_millis(self.spec.timeout_ms))
    }
}

/// `corepulse tool` envelope → `ToolOutput` / `ToolError`.
fn parse_envelope(out: &Output) -> Result<ToolOutput, ToolError> {
    if !out.status.success() {
        return Err(ToolError::ExecutionFailed(format!(
            "corepulse exited with {}: {}",
            out.status,
            stderr_tail(out, 2000)
        )));
    }
    let env = stdout_json(out)
        .map_err(|e| ToolError::ExecutionFailed(format!("unexpected corepulse output: {e}")))?;
    match env.get("ok").and_then(Value::as_bool) {
        Some(true) => {
            let metadata = env
                .get("metadata")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| {
                            let v = v.as_str().map_or_else(|| v.to_string(), str::to_string);
                            (k.clone(), v)
                        })
                        .collect()
                })
                .unwrap_or_else(HashMap::new);
            Ok(ToolOutput {
                content: env.get("content").cloned().unwrap_or(Value::Null),
                metadata,
                is_error: env
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        }
        Some(false) => {
            let kind = env.pointer("/error/kind").and_then(Value::as_str);
            let message = env
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Err(match kind {
                Some("not_found") => ToolError::NotFound(message),
                Some("validation_failed") => ToolError::ValidationFailed(message),
                Some("timeout") => ToolError::Timeout,
                _ => ToolError::ExecutionFailed(message),
            })
        }
        None => Err(ToolError::ExecutionFailed(format!(
            "unexpected corepulse output: {env}"
        ))),
    }
}

#[async_trait]
impl Tool for CorePulseTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.spec.name.clone(),
            description: self.spec.description.clone(),
            input_schema: self.spec.input_schema.clone(),
            required_permissions: Vec::new(),
            timeout_ms: self.spec.timeout_ms,
            idempotent: self.spec.idempotent,
        }
    }

    /// Only the shape; CorePulse checks the fields (and reports them as `ValidationFailed`).
    fn validate_input(&self, input: &Value) -> Result<(), ToolError> {
        if input.is_object() {
            Ok(())
        } else {
            Err(ToolError::ValidationFailed(format!(
                "{} input must be a JSON object",
                self.spec.name
            )))
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let mut args = vec!["tool", self.spec.name.as_str()];
        let store;
        if let Some(dir) = &self.cfg.store {
            store = dir.display().to_string();
            args.extend(["--store", store.as_str()]);
        }
        let mut child =
            spawn(&self.cfg, &args).map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let body = serde_json::to_vec(&input)
            .map_err(|e| ToolError::ValidationFailed(format!("input is not JSON: {e}")))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| ToolError::ExecutionFailed("no stdin pipe".into()))?;
        let limit = self.time_limit(ctx);
        let started = std::time::Instant::now();
        // Waiting runs in its own task: after a timeout it still reaps the child, which finishes
        // its job (and store writes) instead of being killed half-way.
        let wait = tokio::spawn(async move {
            stdin.write_all(&body).await?;
            drop(stdin);
            child.wait_with_output().await
        });
        let out = match tokio::time::timeout(limit, wait).await {
            Ok(Ok(Ok(out))) => out,
            Ok(Ok(Err(e))) => {
                return Err(ToolError::ExecutionFailed(format!(
                    "running corepulse failed: {e}"
                )))
            }
            Ok(Err(e)) => return Err(ToolError::ExecutionFailed(format!("tool task failed: {e}"))),
            Err(_) => {
                warn!(tool = %self.spec.name, limit_ms = limit.as_millis() as u64,
                      "CorePulse tool timed out; the corepulse process keeps running to completion");
                return Err(ToolError::Timeout);
            }
        };
        // Inputs, outputs and ctx (credentials) are not logged.
        debug!(tool = %self.spec.name, elapsed_ms = started.elapsed().as_millis() as u64,
               status = %out.status, "CorePulse tool finished");
        parse_envelope(&out)
    }
}

/// CorePulse tools for this configuration (store tools only when a store is configured).
pub async fn corepulse_tools(cfg: &CorePulseConfig) -> Result<Vec<Arc<dyn Tool>>, CorePulseError> {
    let shared = Arc::new(cfg.clone());
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    for spec in list_tool_specs(cfg).await? {
        if spec.needs_store && cfg.store.is_none() {
            warn!(tool = %spec.name, "CorePulse tool skipped: set {ENV_STORE} to enable it");
            continue;
        }
        tools.push(Arc::new(CorePulseTool::new(Arc::clone(&shared), spec)));
    }
    Ok(tools)
}

/// Registers the CorePulse tools and returns their names (for [`agent_info`] / [`agent_profile`]).
pub async fn register_corepulse_tools(
    registry: &mut ToolRegistry,
    cfg: &CorePulseConfig,
) -> Result<Vec<String>, CorePulseError> {
    let tools = corepulse_tools(cfg).await?;
    let names: Vec<String> = tools.iter().map(|t| t.definition().name).collect();
    for tool in tools {
        registry.register(tool);
    }
    info!(tools = ?names, bin = %cfg.bin.display(), "CorePulse tools registered");
    Ok(names)
}

/// `corepulse-agent` registry entry; `capabilities` are the registered tool names.
pub fn agent_info(tools: &[String]) -> AgentInfo {
    AgentInfo {
        agent_id: AGENT_ID.into(),
        agent_type: "quantum".into(),
        description:
            "중성원자 양자 펄스 시퀀스(Pulser 호환) 검증·에뮬레이션·유사 실험 검색 에이전트".into(),
        capabilities: tools.to_vec(),
        status: AgentStatus::Available,
    }
}

/// `corepulse-agent` profile: only the CorePulse tools, and [`SYSTEM_PROMPT`].
pub fn agent_profile(tools: &[String]) -> AgentProfile {
    AgentProfile {
        tool_whitelist: Some(tools.to_vec()),
        max_tokens_override: None,
        system_prompt: Some(SYSTEM_PROMPT.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn envelope_success_keeps_content_metadata_and_is_error() {
        let out = output(
            0,
            "{\"ok\":true,\"content\":{\"status\":\"failed\"},\"metadata\":{\"job_id\":\"job-1\",\"n\":3},\"is_error\":true}\n",
            "Loaded collection: x\n",
        );
        let o = parse_envelope(&out).unwrap();
        assert_eq!(o.content["status"], "failed");
        assert_eq!(o.metadata["job_id"], "job-1");
        assert_eq!(o.metadata["n"], "3");
        assert!(o.is_error);
    }

    #[test]
    fn envelope_errors_map_to_tool_errors() {
        let err = |kind: &str| {
            let line =
                format!("{{\"ok\":false,\"error\":{{\"kind\":\"{kind}\",\"message\":\"m\"}}}}");
            parse_envelope(&output(0, &line, "")).unwrap_err()
        };
        assert!(matches!(err("not_found"), ToolError::NotFound(m) if m == "m"));
        assert!(matches!(err("validation_failed"), ToolError::ValidationFailed(m) if m == "m"));
        assert!(matches!(err("timeout"), ToolError::Timeout));
        assert!(matches!(err("execution_failed"), ToolError::ExecutionFailed(m) if m == "m"));
        assert!(matches!(err("other"), ToolError::ExecutionFailed(_)));
    }

    #[test]
    fn bad_exit_or_output_is_an_execution_failure() {
        let e = parse_envelope(&output(1, "", "Error: boom")).unwrap_err();
        assert!(matches!(e, ToolError::ExecutionFailed(m) if m.contains("boom")));
        let e = parse_envelope(&output(0, "not json", "")).unwrap_err();
        assert!(matches!(e, ToolError::ExecutionFailed(m) if m.contains("not json")));
        let e = parse_envelope(&output(0, "", "")).unwrap_err();
        assert!(matches!(e, ToolError::ExecutionFailed(m) if m.contains("empty stdout")));
        let e = parse_envelope(&output(0, "{\"x\":1}", "")).unwrap_err();
        assert!(matches!(e, ToolError::ExecutionFailed(_)));
    }

    #[test]
    fn stderr_tail_keeps_the_end() {
        let out = output(1, "", "aaaa\nbbbb\nërror at the end");
        assert_eq!(stderr_tail(&out, 6), "he end");
        assert_eq!(stderr_tail(&out, 1000), "aaaa\nbbbb\nërror at the end");
    }

    #[test]
    fn profile_whitelists_tools_and_sets_the_prompt() {
        let names = vec!["corepulse_validate".to_string()];
        let p = agent_profile(&names);
        assert_eq!(p.tool_whitelist.as_deref(), Some(names.as_slice()));
        assert!(p
            .system_prompt
            .as_deref()
            .unwrap()
            .contains("corepulse_validate"));
        let info = agent_info(&names);
        assert_eq!(info.agent_id, AGENT_ID);
        assert_eq!(info.capabilities, names);
    }
}
