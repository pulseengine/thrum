//! Claude Code CLI backend — the primary agent for implementation tasks.
//!
//! Spawns `claude -p "prompt" --output-format json` as a subprocess.
//! This backend has full agent capabilities: file editing, terminal, git.
//!
//! Supports session continuation: when a previous session ID is provided
//! via `AiRequest::resume_session_id`, uses `--resume {id}` to continue
//! the existing session, preserving agent context across retries.

use crate::backend::{AiBackend, AiRequest, AiResponse, BackendCapability, StreamingContext};
use crate::shutdown::ProcessTracker;
use crate::subprocess::{
    LineCallback, SubprocessOutput, run_cmd, run_cmd_streaming_tracked,
    run_cmd_with_sandbox_tracked,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thrum_core::event::{EventKind, OutputStream};

/// Default timeout for a Claude session (20 minutes).
const CLAUDE_TIMEOUT: Duration = Duration::from_secs(1200);

/// Claude Code CLI backend.
pub struct ClaudeCliBackend {
    /// Default working directory.
    pub default_cwd: PathBuf,
    /// Session timeout.
    pub timeout: Duration,
    /// Whether to use --dangerously-skip-permissions.
    pub skip_permissions: bool,
    /// Process tracker for graceful shutdown (registers spawned PIDs).
    pub process_tracker: Option<ProcessTracker>,
}

impl ClaudeCliBackend {
    pub fn new(default_cwd: PathBuf) -> Self {
        Self {
            default_cwd,
            timeout: CLAUDE_TIMEOUT,
            skip_permissions: false,
            process_tracker: None,
        }
    }

    /// Create a new backend with process tracking enabled.
    pub fn with_process_tracker(mut self, tracker: ProcessTracker) -> Self {
        self.process_tracker = Some(tracker);
        self
    }

    /// Build the claude CLI command string from a request.
    ///
    /// Shared by both `invoke()` and `invoke_streaming()` to avoid duplication.
    async fn build_cmd(&self, request: &AiRequest) -> Result<String> {
        let mut cmd_parts = vec!["claude".to_string()];

        if let Some(ref session_id) = request.resume_session_id {
            cmd_parts.push("--resume".into());
            cmd_parts.push(session_id.clone());
            tracing::info!(session_id, "resuming Claude session");
        }

        cmd_parts.push("-p".into());

        let escaped = request.prompt.replace('\'', "'\\''");
        cmd_parts.push(format!("'{escaped}'"));
        cmd_parts.push("--output-format".into());
        cmd_parts.push("json".into());

        if self.skip_permissions {
            cmd_parts.push("--dangerously-skip-permissions".into());
        }

        if let Some(ref sys) = request.system_prompt {
            let tmp =
                std::env::temp_dir().join(format!("thrum-sysprompt-{}.md", std::process::id()));
            tokio::fs::write(&tmp, sys).await?;
            cmd_parts.push("--system-prompt".into());
            cmd_parts.push(format!("'{}'", tmp.display()));
        }

        Ok(cmd_parts.join(" "))
    }
}

#[async_trait]
impl AiBackend for ClaudeCliBackend {
    fn name(&self) -> &str {
        "claude-code"
    }

    fn capability(&self) -> BackendCapability {
        BackendCapability::Agent
    }

    fn model(&self) -> &str {
        "claude-opus-4-6"
    }

    async fn invoke(&self, request: &AiRequest) -> Result<AiResponse> {
        let cwd = request.cwd.as_deref().unwrap_or(&self.default_cwd);
        let cmd = self.build_cmd(request).await?;
        tracing::info!(prompt_len = request.prompt.len(), cwd = %cwd.display(), "invoking claude CLI");

        let output = run_cmd_with_sandbox_tracked(
            &cmd,
            cwd,
            self.timeout,
            request.sandbox_profile.as_deref(),
            self.process_tracker.as_ref(),
        )
        .await?;
        let (content, session_id) = parse_claude_output(&output);

        Ok(AiResponse {
            content,
            model: "claude-opus-4-6".into(),
            input_tokens: None,
            output_tokens: None,
            timed_out: output.timed_out,
            exit_code: Some(output.exit_code),
            session_id,
        })
    }

    async fn invoke_streaming(
        &self,
        request: &AiRequest,
        ctx: &StreamingContext,
    ) -> Result<AiResponse> {
        let cwd = request.cwd.as_deref().unwrap_or(&self.default_cwd);
        let cmd = self.build_cmd(request).await?;
        tracing::info!(
            prompt_len = request.prompt.len(),
            cwd = %cwd.display(),
            "invoking claude CLI (streaming)"
        );

        // Build the line callback that emits AgentOutput events.
        let event_bus = ctx.event_bus.clone();
        let agent_id = ctx.agent_id.clone();
        let task_id = ctx.task_id.clone();
        let callback: LineCallback = Box::new(move |stream: OutputStream, line: &str| {
            event_bus.emit(EventKind::AgentOutput {
                agent_id: agent_id.clone(),
                task_id: task_id.clone(),
                stream,
                line: line.to_string(),
            });
        });

        let output = run_cmd_streaming_tracked(
            &cmd,
            cwd,
            self.timeout,
            &ctx.event_bus,
            callback,
            self.process_tracker.as_ref(),
            request.sandbox_profile.as_deref(),
        )
        .await?;
        let (content, session_id) = parse_claude_output(&output);

        Ok(AiResponse {
            content,
            model: "claude-opus-4-6".into(),
            input_tokens: None,
            output_tokens: None,
            timed_out: output.timed_out,
            exit_code: Some(output.exit_code),
            session_id,
        })
    }

    async fn health_check(&self) -> Result<()> {
        let output = run_cmd(
            "claude --version",
            &self.default_cwd,
            Duration::from_secs(5),
        )
        .await?;
        if output.success() {
            Ok(())
        } else {
            anyhow::bail!("claude CLI not available: {}", output.stderr)
        }
    }
}

/// Parse Claude CLI JSON output, extracting both the result text and session ID.
///
/// Claude Code's `--output-format json` can return either:
/// - A single JSON object with `result` and `session_id` fields
/// - A JSON array of events, where the last element with `type: "result"` contains
///   the `result` text and `session_id`
fn parse_claude_output(output: &SubprocessOutput) -> (String, Option<String>) {
    if output.timed_out {
        // On timeout, still try to extract session_id from any partial output
        if let Some((_, sid)) = try_parse_json(&output.stdout) {
            return (String::new(), sid);
        }
        return (String::new(), None);
    }

    // Try JSON parse, fall back to raw stdout
    if let Some((content, session_id)) = try_parse_json(&output.stdout) {
        let text = content.unwrap_or_else(|| output.stdout.clone());
        (text, session_id)
    } else {
        (output.stdout.clone(), None)
    }
}

/// Try to extract result text and session_id from Claude CLI JSON output.
/// Handles both single-object and array-of-events formats.
fn try_parse_json(stdout: &str) -> Option<(Option<String>, Option<String>)> {
    let json: serde_json::Value = serde_json::from_str(stdout).ok()?;

    // If it's an array, find the "result" event (typically the last element)
    if let Some(arr) = json.as_array() {
        let result_event = arr
            .iter()
            .rev()
            .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("result"));
        if let Some(event) = result_event {
            let content = event
                .get("result")
                .and_then(|v| v.as_str())
                .map(String::from);
            let session_id = event
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            return Some((content, session_id));
        }
        // Array but no result event — try init event for session_id
        let init_event = arr
            .iter()
            .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("system"));
        let session_id = init_event
            .and_then(|v| v.get("session_id"))
            .and_then(|v| v.as_str())
            .map(String::from);
        return Some((None, session_id));
    }

    // Single object format
    let content = json
        .get("result")
        .and_then(|v| v.as_str())
        .map(String::from);
    let session_id = json
        .get("session_id")
        .and_then(|v| v.as_str())
        .map(String::from);
    Some((content, session_id))
}

/// Load an agent system prompt from a markdown file, optionally embedding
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_json_with_session_id() {
        let output = SubprocessOutput {
            stdout: r#"{"result": "done", "session_id": "ses-abc123"}"#.into(),
            stderr: String::new(),
            exit_code: 0,
            timed_out: false,
        };
        let (content, session_id) = parse_claude_output(&output);
        assert_eq!(content, "done");
        assert_eq!(session_id.as_deref(), Some("ses-abc123"));
    }

    #[test]
    fn parse_json_without_session_id() {
        let output = SubprocessOutput {
            stdout: r#"{"result": "done"}"#.into(),
            stderr: String::new(),
            exit_code: 0,
            timed_out: false,
        };
        let (content, session_id) = parse_claude_output(&output);
        assert_eq!(content, "done");
        assert!(session_id.is_none());
    }

    #[test]
    fn parse_timeout_extracts_session_id() {
        let output = SubprocessOutput {
            stdout: r#"{"result": "partial", "session_id": "ses-timeout"}"#.into(),
            stderr: "timed out".into(),
            exit_code: -1,
            timed_out: true,
        };
        let (content, session_id) = parse_claude_output(&output);
        assert!(content.is_empty());
        assert_eq!(session_id.as_deref(), Some("ses-timeout"));
    }

    #[test]
    fn parse_timeout_no_output() {
        let output = SubprocessOutput {
            stdout: String::new(),
            stderr: "timed out".into(),
            exit_code: -1,
            timed_out: true,
        };
        let (content, session_id) = parse_claude_output(&output);
        assert!(content.is_empty());
        assert!(session_id.is_none());
    }

    #[test]
    fn parse_non_json_output() {
        let output = SubprocessOutput {
            stdout: "raw text output".into(),
            stderr: String::new(),
            exit_code: 0,
            timed_out: false,
        };
        let (content, session_id) = parse_claude_output(&output);
        assert_eq!(content, "raw text output");
        assert!(session_id.is_none());
    }

    #[test]
    fn parse_json_array_format() {
        // Claude CLI --output-format json can return a JSON array of events
        let output = SubprocessOutput {
            stdout: r#"[{"type":"system","subtype":"init","session_id":"ses-arr"},{"type":"assistant","message":{"content":[{"type":"text","text":"review text"}]}},{"type":"result","subtype":"success","result":"Code looks good.","session_id":"ses-arr"}]"#.into(),
            stderr: String::new(),
            exit_code: 0,
            timed_out: false,
        };
        let (content, session_id) = parse_claude_output(&output);
        assert_eq!(content, "Code looks good.");
        assert_eq!(session_id.as_deref(), Some("ses-arr"));
    }

    #[test]
    fn parse_json_array_timeout() {
        // On timeout with array format, extract session_id but no content
        let output = SubprocessOutput {
            stdout: r#"[{"type":"system","subtype":"init","session_id":"ses-timeout-arr"}]"#.into(),
            stderr: "timed out".into(),
            exit_code: -1,
            timed_out: true,
        };
        let (content, session_id) = parse_claude_output(&output);
        assert!(content.is_empty());
        assert_eq!(session_id.as_deref(), Some("ses-timeout-arr"));
    }

    #[test]
    fn default_timeout_is_1200s() {
        assert_eq!(CLAUDE_TIMEOUT, Duration::from_secs(1200));
    }
}
