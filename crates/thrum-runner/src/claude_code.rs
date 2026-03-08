//! Claude Code integration — spawn agents via `claude -p` with stream-json.
//!
//! Replaces: backend.rs, claude.rs, anthropic.rs, openai_compat.rs,
//! cli_agent.rs, subprocess.rs (for agent invocation), sandbox.rs,
//! shutdown.rs, worktree.rs.
//!
//! One function: `spawn_agent()` — invokes Claude Code, parses NDJSON,
//! streams typed events, returns the final result.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Result from an AI backend invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiResponse {
    /// The text output from the AI.
    pub content: String,
    /// Model used (e.g., "claude-opus-4-6", "devstral-small-2505").
    pub model: String,
    /// Input tokens consumed.
    pub input_tokens: Option<u64>,
    /// Output tokens produced.
    pub output_tokens: Option<u64>,
    /// Whether the invocation timed out.
    pub timed_out: bool,
    /// Exit code (for CLI-based backends).
    pub exit_code: Option<i32>,
    /// Session ID from the backend, used for session continuation on retries.
    #[serde(default)]
    pub session_id: Option<String>,
}

/// Configuration for spawning a Claude Code agent.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// The prompt to send.
    pub prompt: String,
    /// Working directory (repo root).
    pub cwd: PathBuf,
    /// Maximum budget in USD. Claude Code enforces this internally.
    pub max_budget_usd: f64,
    /// Model to use.
    pub model: String,
    /// Session ID to resume (for retries with context).
    pub resume_session_id: Option<String>,
    /// Agent definition name (maps to `.claude/agents/{name}.md`).
    pub agent: Option<String>,
    /// Whether to create an isolated worktree.
    pub worktree: bool,
    /// Permission mode: "auto", "default", etc.
    pub permission_mode: String,
    /// Timeout in seconds (enforced by us, not Claude).
    pub timeout_secs: u64,
}

impl AgentConfig {
    pub fn new(prompt: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            prompt: prompt.into(),
            cwd: cwd.into(),
            max_budget_usd: 5.0,
            model: "claude-opus-4-6".into(),
            resume_session_id: None,
            agent: None,
            worktree: true,
            permission_mode: "auto".into(),
            timeout_secs: 1200,
        }
    }
}

/// A typed event parsed from Claude Code's stream-json output.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Session initialized — contains session_id and available tools.
    SessionStarted { session_id: String },
    /// Agent called a tool (Edit, Bash, Read, etc.)
    ToolCall {
        tool: String,
        input: serde_json::Value,
    },
    /// Tool execution result.
    ToolResult {
        tool: String,
        #[serde(default)]
        error: bool,
    },
    /// Agent text output (thinking/commentary).
    Text { text: String },
    /// Agent completed.
    Completed { result: AgentResult },
}

/// Final result from a Claude Code agent invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResult {
    /// The final text output.
    pub output: String,
    /// Total cost in USD (from Claude Code's accounting).
    pub cost_usd: f64,
    /// Session ID for potential resume.
    pub session_id: Option<String>,
    /// Number of turns (tool call rounds).
    pub num_turns: u32,
    /// Duration in milliseconds.
    pub duration_ms: u64,
    /// Whether the agent timed out.
    pub timed_out: bool,
}

/// Handle to a running agent — await the result or receive streaming events.
pub struct AgentHandle {
    pub join: JoinHandle<Result<AgentResult>>,
    pub events: mpsc::Receiver<AgentEvent>,
}

/// Spawn a Claude Code agent and stream its output as typed events.
///
/// This single function replaces the entire backend/subprocess/claude/sandbox
/// stack. Claude Code manages its own worktree, sandbox, and session state.
pub async fn spawn_agent(config: &AgentConfig) -> Result<AgentHandle> {
    let mut cmd = Command::new("claude");

    // Core: print mode with stream-json output
    cmd.arg("-p").arg(&config.prompt);
    cmd.arg("--output-format").arg("stream-json");

    // Model selection
    cmd.arg("--model").arg(&config.model);

    // Budget enforcement (Claude Code tracks this internally)
    cmd.arg("--max-budget-usd")
        .arg(config.max_budget_usd.to_string());

    // Permission mode
    cmd.arg("--permission-mode").arg(&config.permission_mode);

    // Worktree isolation (Claude manages lifecycle)
    if config.worktree {
        cmd.arg("--worktree");
    }

    // Resume previous session
    if let Some(ref session_id) = config.resume_session_id {
        cmd.arg("--resume").arg(session_id);
    }

    // Agent definition
    if let Some(ref agent) = config.agent {
        cmd.arg("--agent").arg(agent);
    }

    // Environment: prevent nesting detection
    cmd.current_dir(&config.cwd)
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    tracing::info!(
        cwd = %config.cwd.display(),
        model = %config.model,
        budget = config.max_budget_usd,
        worktree = config.worktree,
        resume = ?config.resume_session_id,
        agent = ?config.agent,
        "spawning claude code agent"
    );

    let mut child = cmd.spawn().context("failed to spawn claude CLI")?;
    let stdout = child.stdout.take().context("no stdout from claude")?;
    let stderr = child.stderr.take().context("no stderr from claude")?;

    let (tx, rx) = mpsc::channel(256);
    let timeout = std::time::Duration::from_secs(config.timeout_secs);

    let handle = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout).lines();
        let mut stderr_reader = BufReader::new(stderr).lines();
        let mut session_id: Option<String> = None;
        let mut last_result: Option<AgentResult> = None;

        // Drain stderr in background (just log it)
        let stderr_handle = tokio::spawn(async move {
            while let Ok(Some(line)) = stderr_reader.next_line().await {
                tracing::debug!(stderr = %line, "claude stderr");
            }
        });

        let stream_future = async {
            while let Ok(Some(line)) = reader.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }

                let json: serde_json::Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::trace!(line = %line, error = %e, "non-json line from claude");
                        continue;
                    }
                };

                let event_type = json.get("type").and_then(|v| v.as_str()).unwrap_or("");

                match event_type {
                    "system" => {
                        if let Some(sid) = json.get("session_id").and_then(|v| v.as_str()) {
                            session_id = Some(sid.to_string());
                            let _ = tx
                                .send(AgentEvent::SessionStarted {
                                    session_id: sid.to_string(),
                                })
                                .await;
                        }
                    }
                    "assistant" => {
                        // Extract tool_use and text content blocks
                        if let Some(content) =
                            json.pointer("/message/content").and_then(|v| v.as_array())
                        {
                            for block in content {
                                let block_type =
                                    block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                match block_type {
                                    "tool_use" => {
                                        let tool = block
                                            .get("name")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("unknown")
                                            .to_string();
                                        let input = block
                                            .get("input")
                                            .cloned()
                                            .unwrap_or(serde_json::Value::Null);
                                        let _ = tx.send(AgentEvent::ToolCall { tool, input }).await;
                                    }
                                    "tool_result" => {
                                        let tool = block
                                            .get("name")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("unknown")
                                            .to_string();
                                        let error = block
                                            .get("is_error")
                                            .and_then(|v| v.as_bool())
                                            .unwrap_or(false);
                                        let _ =
                                            tx.send(AgentEvent::ToolResult { tool, error }).await;
                                    }
                                    "text" => {
                                        if let Some(text) =
                                            block.get("text").and_then(|v| v.as_str())
                                            && !text.is_empty()
                                        {
                                            let _ = tx
                                                .send(AgentEvent::Text {
                                                    text: text.to_string(),
                                                })
                                                .await;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "result" => {
                        let cost = json
                            .get("total_cost_usd")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        let num_turns =
                            json.get("num_turns").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        let duration_ms = json
                            .get("duration_ms")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let result_text = json
                            .get("result")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let result_session = json
                            .get("session_id")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                            .or_else(|| session_id.clone());

                        last_result = Some(AgentResult {
                            output: result_text,
                            cost_usd: cost,
                            session_id: result_session,
                            num_turns,
                            duration_ms,
                            timed_out: false,
                        });
                    }
                    _ => {
                        // Ignore unknown event types (partial messages, etc.)
                    }
                }
            }
        };

        // Apply timeout
        let timed_out = tokio::time::timeout(timeout, stream_future).await.is_err();

        if timed_out {
            tracing::warn!("claude agent timed out, killing process");
            let _ = child.kill().await;
        }

        // Wait for process exit
        let _ = child.wait().await;
        let _ = stderr_handle.await;

        if timed_out {
            let result = AgentResult {
                output: String::new(),
                cost_usd: 0.0,
                session_id,
                num_turns: 0,
                duration_ms: 0,
                timed_out: true,
            };
            let _ = tx
                .send(AgentEvent::Completed {
                    result: result.clone(),
                })
                .await;
            return Ok(result);
        }

        let result = last_result.unwrap_or(AgentResult {
            output: String::new(),
            cost_usd: 0.0,
            session_id,
            num_turns: 0,
            duration_ms: 0,
            timed_out: false,
        });

        let _ = tx
            .send(AgentEvent::Completed {
                result: result.clone(),
            })
            .await;
        Ok(result)
    });

    Ok(AgentHandle {
        join: handle,
        events: rx,
    })
}

/// Load an agent prompt from a markdown file, optionally embedding
/// a CLAUDE.md from the target repo.
pub async fn load_agent_prompt(agent_file: &Path, claude_md: Option<&Path>) -> Result<String> {
    let mut prompt = tokio::fs::read_to_string(agent_file)
        .await
        .context(format!(
            "failed to read agent file: {}",
            agent_file.display()
        ))?;

    if let Some(claude_md_path) = claude_md {
        let repo_claude = tokio::fs::read_to_string(claude_md_path)
            .await
            .context(format!(
                "failed to read CLAUDE.md: {}",
                claude_md_path.display()
            ))?;
        prompt = prompt.replace("{{CLAUDE_MD}}", &repo_claude);
    }

    Ok(prompt)
}

/// Invoke a Claude Code agent and return a legacy `AiResponse` for compatibility
/// with the existing pipeline, while streaming events to the event bus.
///
/// This bridges `spawn_agent()` into the existing `run_task_pipeline()` flow.
/// As the pipeline is thinned, callers will switch to using `spawn_agent()` directly.
///
/// If `sessions_dir` is provided, the full agent stream is persisted as a JSONL
/// file (OTel Log Data Model compatible) for later replay in the dashboard.
pub async fn invoke_streaming(
    config: &AgentConfig,
    event_bus: &crate::event_bus::EventBus,
    agent_id: &thrum_core::agent::AgentId,
    task_id: &thrum_core::task::TaskId,
) -> Result<AiResponse> {
    invoke_streaming_with_log(config, event_bus, agent_id, task_id, None, None).await
}

/// Like `invoke_streaming` but also persists the session log to disk.
pub async fn invoke_streaming_with_log(
    config: &AgentConfig,
    event_bus: &crate::event_bus::EventBus,
    agent_id: &thrum_core::agent::AgentId,
    task_id: &thrum_core::task::TaskId,
    sessions_dir: Option<&std::path::Path>,
    db: Option<&redb::Database>,
) -> Result<AiResponse> {
    let handle = spawn_agent(config).await?;
    let mut events = handle.events;
    let join = handle.join;

    // Create session log writer if sessions_dir is configured
    let session_writer = sessions_dir.and_then(|dir| {
        thrum_db::session_log_store::SessionLogWriter::new(dir, task_id, agent_id)
            .map_err(|e| tracing::warn!("failed to create session log: {e}"))
            .ok()
    });

    // Register session file in the DB index
    if let (Some(writer), Some(db)) = (&session_writer, db) {
        let store = thrum_db::session_log_store::SessionLogStore::new(db, sessions_dir.unwrap());
        if let Err(e) = store.register(task_id, writer.filename()) {
            tracing::warn!("failed to register session log: {e}");
        }
    }

    // Forward stream events to the event bus as AgentOutput events,
    // and simultaneously persist to the session log file.
    let bus = event_bus.clone();
    let aid = agent_id.clone();
    let tid = task_id.clone();
    let tid_i64 = task_id.0;
    let aid_str = agent_id.0.clone();
    let forwarder = tokio::spawn(async move {
        // Move writer into the async task
        let mut writer = session_writer;

        while let Some(event) = events.recv().await {
            match &event {
                AgentEvent::ToolCall { tool, input } => {
                    let summary = if let Some(cmd) = input.get("command").and_then(|v| v.as_str()) {
                        format!("{tool}: {cmd}")
                    } else if let Some(fp) = input.get("file_path").and_then(|v| v.as_str()) {
                        format!("{tool}: {fp}")
                    } else {
                        tool.clone()
                    };
                    let line = format!("[tool] {summary}");
                    bus.emit(thrum_core::event::EventKind::AgentOutput {
                        agent_id: aid.clone(),
                        task_id: tid.clone(),
                        stream: thrum_core::event::OutputStream::Stdout,
                        line: line.clone(),
                    });
                    if let Some(ref mut w) = writer {
                        let _ = w.write(&thrum_db::session_log_store::SessionLogEntry {
                            timestamp: chrono::Utc::now(),
                            severity_text: "INFO".into(),
                            body: line,
                            attributes: thrum_db::session_log_store::LogAttributes {
                                task_id: tid_i64,
                                agent_id: aid_str.clone(),
                                stream: "stdout".into(),
                                event_type: "tool_call".into(),
                                tool_name: Some(tool.clone()),
                                tool_summary: Some(summary),
                                cost_usd: None,
                                is_error: None,
                            },
                        });
                    }
                }
                AgentEvent::Text { text } => {
                    bus.emit(thrum_core::event::EventKind::AgentOutput {
                        agent_id: aid.clone(),
                        task_id: tid.clone(),
                        stream: thrum_core::event::OutputStream::Stdout,
                        line: text.clone(),
                    });
                    if let Some(ref mut w) = writer {
                        let _ = w.write(&thrum_db::session_log_store::SessionLogEntry {
                            timestamp: chrono::Utc::now(),
                            severity_text: "INFO".into(),
                            body: text.clone(),
                            attributes: thrum_db::session_log_store::LogAttributes {
                                task_id: tid_i64,
                                agent_id: aid_str.clone(),
                                stream: "stdout".into(),
                                event_type: "text".into(),
                                tool_name: None,
                                tool_summary: None,
                                cost_usd: None,
                                is_error: None,
                            },
                        });
                    }
                }
                AgentEvent::ToolResult { tool, error } => {
                    if *error {
                        let line = format!("[tool error] {tool}");
                        bus.emit(thrum_core::event::EventKind::AgentOutput {
                            agent_id: aid.clone(),
                            task_id: tid.clone(),
                            stream: thrum_core::event::OutputStream::Stderr,
                            line: line.clone(),
                        });
                        if let Some(ref mut w) = writer {
                            let _ = w.write(&thrum_db::session_log_store::SessionLogEntry {
                                timestamp: chrono::Utc::now(),
                                severity_text: "ERROR".into(),
                                body: line,
                                attributes: thrum_db::session_log_store::LogAttributes {
                                    task_id: tid_i64,
                                    agent_id: aid_str.clone(),
                                    stream: "stderr".into(),
                                    event_type: "tool_result".into(),
                                    tool_name: Some(tool.clone()),
                                    tool_summary: None,
                                    cost_usd: None,
                                    is_error: Some(true),
                                },
                            });
                        }
                    }
                }
                AgentEvent::Completed { result } => {
                    if let Some(ref mut w) = writer {
                        let _ = w.write(&thrum_db::session_log_store::SessionLogEntry {
                            timestamp: chrono::Utc::now(),
                            severity_text: if result.timed_out { "WARN" } else { "INFO" }.into(),
                            body: format!(
                                "completed: {} turns, {:.3}s, ${:.4}",
                                result.num_turns,
                                result.duration_ms as f64 / 1000.0,
                                result.cost_usd,
                            ),
                            attributes: thrum_db::session_log_store::LogAttributes {
                                task_id: tid_i64,
                                agent_id: aid_str.clone(),
                                stream: "stdout".into(),
                                event_type: "completed".into(),
                                tool_name: None,
                                tool_summary: None,
                                cost_usd: Some(result.cost_usd),
                                is_error: if result.timed_out { Some(true) } else { None },
                            },
                        });
                    }
                }
                AgentEvent::SessionStarted { session_id } => {
                    if let Some(ref mut w) = writer {
                        let _ = w.write(&thrum_db::session_log_store::SessionLogEntry {
                            timestamp: chrono::Utc::now(),
                            severity_text: "INFO".into(),
                            body: format!("session started: {session_id}"),
                            attributes: thrum_db::session_log_store::LogAttributes {
                                task_id: tid_i64,
                                agent_id: aid_str.clone(),
                                stream: "stdout".into(),
                                event_type: "session_started".into(),
                                tool_name: None,
                                tool_summary: None,
                                cost_usd: None,
                                is_error: None,
                            },
                        });
                    }
                }
            }
        }
    });

    let result = join.await.context("agent task panicked")??;
    let _ = forwarder.await;

    Ok(AiResponse {
        content: result.output,
        model: "claude-opus-4-6".into(),
        input_tokens: None,
        output_tokens: None,
        timed_out: result.timed_out,
        exit_code: if result.timed_out { Some(-1) } else { Some(0) },
        session_id: result.session_id,
    })
}

/// Quick health check — verify the `claude` CLI is available.
pub async fn health_check() -> Result<()> {
    let output = Command::new("claude")
        .arg("--version")
        .output()
        .await
        .context("claude CLI not found")?;

    if output.status.success() {
        let version = String::from_utf8_lossy(&output.stdout);
        tracing::info!(version = %version.trim(), "claude CLI available");
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("claude CLI not available: {stderr}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_config_defaults() {
        let config = AgentConfig::new("test prompt", "/tmp/repo");
        assert_eq!(config.model, "claude-opus-4-6");
        assert_eq!(config.max_budget_usd, 5.0);
        assert!(config.worktree);
        assert_eq!(config.permission_mode, "auto");
        assert_eq!(config.timeout_secs, 1200);
        assert!(config.resume_session_id.is_none());
        assert!(config.agent.is_none());
    }

    #[test]
    fn agent_event_serialization() {
        let event = AgentEvent::ToolCall {
            tool: "Edit".into(),
            input: serde_json::json!({"file_path": "/src/main.rs"}),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"tool_call\""));
        assert!(json.contains("\"tool\":\"Edit\""));
    }

    #[test]
    fn agent_result_defaults() {
        let result = AgentResult {
            output: "done".into(),
            cost_usd: 0.42,
            session_id: Some("ses-123".into()),
            num_turns: 5,
            duration_ms: 30000,
            timed_out: false,
        };
        assert_eq!(result.cost_usd, 0.42);
        assert!(!result.timed_out);
    }

    #[test]
    fn parse_stream_json_system_event() {
        let line = r#"{"type":"system","subtype":"init","session_id":"ses-abc","tools":["Bash","Read","Edit"]}"#;
        let json: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(json["type"], "system");
        assert_eq!(json["session_id"], "ses-abc");
    }

    #[test]
    fn parse_stream_json_result_event() {
        let line = r#"{"type":"result","subtype":"success","total_cost_usd":0.0653,"num_turns":3,"duration_ms":45000,"result":"Fixed the bug.","session_id":"ses-abc"}"#;
        let json: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(json["type"], "result");
        assert_eq!(json["total_cost_usd"], 0.0653);
        assert_eq!(json["num_turns"], 3);
    }

    #[test]
    fn parse_stream_json_assistant_tool_use() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}"#;
        let json: serde_json::Value = serde_json::from_str(line).unwrap();
        let content = json["message"]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "tool_use");
        assert_eq!(content[0]["name"], "Bash");
    }
}
