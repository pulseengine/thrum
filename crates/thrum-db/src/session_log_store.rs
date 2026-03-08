//! Persistent session log store for agent output replay.
//!
//! Stores agent output events (tool calls, text, errors) in JSONL format
//! following the OTel Log Data Model field naming so files can be ingested
//! by Grafana Loki, Elastic, or any OTel-compatible log collector.
//!
//! Storage is file-based (one JSONL file per agent session) with a lightweight
//! redb index mapping `task_id → [session files]` for fast lookup.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use thrum_core::agent::AgentId;
use thrum_core::task::TaskId;

/// Index table: `"task:{id}"` → JSON array of session file names.
pub const SESSION_LOG_INDEX: TableDefinition<&str, &str> = TableDefinition::new("session_log_idx");

/// A single log entry in OTel Log Data Model compatible format.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionLogEntry {
    /// ISO 8601 timestamp.
    pub timestamp: DateTime<Utc>,
    /// "INFO", "WARN", "ERROR".
    pub severity_text: String,
    /// Human-readable log line.
    pub body: String,
    /// Structured attributes.
    pub attributes: LogAttributes,
}

/// Structured attributes attached to each log entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogAttributes {
    pub task_id: i64,
    pub agent_id: String,
    /// "stdout" or "stderr".
    pub stream: String,
    /// "tool_call", "tool_result", "text", "session_started", "completed".
    pub event_type: String,
    /// Tool name (for tool_call/tool_result events).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Brief tool input summary (for tool_call events).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_summary: Option<String>,
    /// Cost so far in USD (for completed events).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Whether the event indicates an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// Writer that appends JSONL entries to a session log file.
pub struct SessionLogWriter {
    file: std::io::BufWriter<std::fs::File>,
    filename: String,
}

impl SessionLogWriter {
    /// Create a new session log file at `{sessions_dir}/TASK-{id}-{timestamp}.jsonl`.
    pub fn new(sessions_dir: &Path, task_id: &TaskId, agent_id: &AgentId) -> Result<Self> {
        std::fs::create_dir_all(sessions_dir)?;
        let ts = Utc::now().format("%Y%m%dT%H%M%S");
        let filename = format!(
            "TASK-{:04}-{}-{}.jsonl",
            task_id.0,
            sanitize(&agent_id.0),
            ts
        );
        let path = sessions_dir.join(&filename);
        let file = std::fs::File::create(&path)
            .with_context(|| format!("create session log: {}", path.display()))?;
        Ok(Self {
            file: std::io::BufWriter::new(file),
            filename,
        })
    }

    /// The filename (not full path) of this session log.
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Append a log entry.
    pub fn write(&mut self, entry: &SessionLogEntry) -> Result<()> {
        let json = serde_json::to_string(entry)?;
        writeln!(self.file, "{json}")?;
        self.file.flush()?;
        Ok(())
    }
}

/// Read-side: list and read session logs for a task.
pub struct SessionLogStore<'a> {
    db: &'a Database,
    sessions_dir: PathBuf,
}

impl<'a> SessionLogStore<'a> {
    pub fn new(db: &'a Database, sessions_dir: impl Into<PathBuf>) -> Self {
        Self {
            db,
            sessions_dir: sessions_dir.into(),
        }
    }

    /// Register a session log file in the index for a task.
    pub fn register(&self, task_id: &TaskId, filename: &str) -> Result<()> {
        let key = format!("task:{}", task_id.0);
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(SESSION_LOG_INDEX)?;
            let existing: Vec<String> = match table.get(key.as_str())? {
                Some(guard) => serde_json::from_str(guard.value()).unwrap_or_default(),
                None => Vec::new(),
            };
            let mut files = existing;
            if !files.iter().any(|f| f == filename) {
                files.push(filename.to_string());
            }
            let json = serde_json::to_string(&files)?;
            table.insert(key.as_str(), json.as_str())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// List session log filenames for a task.
    pub fn list_sessions(&self, task_id: &TaskId) -> Result<Vec<String>> {
        let key = format!("task:{}", task_id.0);
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(SESSION_LOG_INDEX)?;
        match table.get(key.as_str())? {
            Some(guard) => Ok(serde_json::from_str(guard.value()).unwrap_or_default()),
            None => Ok(Vec::new()),
        }
    }

    /// Read all entries from a session log file.
    pub fn read_session(&self, filename: &str) -> Result<Vec<SessionLogEntry>> {
        let path = self.sessions_dir.join(filename);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let file = std::fs::File::open(&path)?;
        let reader = BufReader::new(file);
        let mut entries = Vec::new();
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<SessionLogEntry>(&line) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    /// Read a windowed slice of entries from a session log file.
    ///
    /// Returns `(entries, total_count)` so the caller can render pagination controls.
    pub fn read_session_window(
        &self,
        filename: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<SessionLogEntry>, usize)> {
        let all = self.read_session(filename)?;
        let total = all.len();
        let start = offset.min(total);
        let end = (start + limit).min(total);
        Ok((all[start..end].to_vec(), total))
    }

    /// Read the last N entries from a session log file (for tail/follow).
    pub fn tail_session(&self, filename: &str, n: usize) -> Result<Vec<SessionLogEntry>> {
        let all = self.read_session(filename)?;
        let start = all.len().saturating_sub(n);
        Ok(all[start..].to_vec())
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Database {
        let dir = tempfile::tempdir().unwrap();
        crate::open_db(&dir.path().join("test.redb")).unwrap()
    }

    #[test]
    fn write_and_read_session_log() {
        let dir = tempfile::tempdir().unwrap();
        let sessions_dir = dir.path().join("sessions");
        let task_id = TaskId(42);
        let agent_id = AgentId("agent-1-loom".into());

        let mut writer = SessionLogWriter::new(&sessions_dir, &task_id, &agent_id).unwrap();
        let entry = SessionLogEntry {
            timestamp: Utc::now(),
            severity_text: "INFO".into(),
            body: "[tool] Edit: src/main.rs".into(),
            attributes: LogAttributes {
                task_id: 42,
                agent_id: "agent-1-loom".into(),
                stream: "stdout".into(),
                event_type: "tool_call".into(),
                tool_name: Some("Edit".into()),
                tool_summary: Some("src/main.rs".into()),
                cost_usd: None,
                is_error: None,
            },
        };
        writer.write(&entry).unwrap();
        writer.write(&entry).unwrap();

        let db = test_db();
        let store = SessionLogStore::new(&db, &sessions_dir);
        store.register(&task_id, writer.filename()).unwrap();

        let sessions = store.list_sessions(&task_id).unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].starts_with("TASK-0042-"));

        let entries = store.read_session(&sessions[0]).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].body, "[tool] Edit: src/main.rs");
        assert_eq!(entries[0].attributes.event_type, "tool_call");
    }

    #[test]
    fn tail_session_returns_last_n() {
        let dir = tempfile::tempdir().unwrap();
        let sessions_dir = dir.path().join("sessions");
        let task_id = TaskId(1);
        let agent_id = AgentId("agent-1".into());

        let mut writer = SessionLogWriter::new(&sessions_dir, &task_id, &agent_id).unwrap();
        for i in 0..10 {
            writer
                .write(&SessionLogEntry {
                    timestamp: Utc::now(),
                    severity_text: "INFO".into(),
                    body: format!("line {i}"),
                    attributes: LogAttributes {
                        task_id: 1,
                        agent_id: "agent-1".into(),
                        stream: "stdout".into(),
                        event_type: "text".into(),
                        tool_name: None,
                        tool_summary: None,
                        cost_usd: None,
                        is_error: None,
                    },
                })
                .unwrap();
        }

        let db = test_db();
        let store = SessionLogStore::new(&db, &sessions_dir);
        let entries = store.tail_session(writer.filename(), 3).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].body, "line 7");
        assert_eq!(entries[2].body, "line 9");
    }

    #[test]
    fn register_is_idempotent() {
        let db = test_db();
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLogStore::new(&db, dir.path());
        let task_id = TaskId(5);

        store.register(&task_id, "file-a.jsonl").unwrap();
        store.register(&task_id, "file-a.jsonl").unwrap();
        store.register(&task_id, "file-b.jsonl").unwrap();

        let sessions = store.list_sessions(&task_id).unwrap();
        assert_eq!(sessions, vec!["file-a.jsonl", "file-b.jsonl"]);
    }

    #[test]
    fn otel_compatible_json_format() {
        let entry = SessionLogEntry {
            timestamp: Utc::now(),
            severity_text: "INFO".into(),
            body: "test".into(),
            attributes: LogAttributes {
                task_id: 1,
                agent_id: "a".into(),
                stream: "stdout".into(),
                event_type: "text".into(),
                tool_name: None,
                tool_summary: None,
                cost_usd: None,
                is_error: None,
            },
        };
        let json = serde_json::to_string(&entry).unwrap();
        // OTel Log Data Model uses PascalCase for top-level fields
        assert!(json.contains("\"Timestamp\""));
        assert!(json.contains("\"SeverityText\""));
        assert!(json.contains("\"Body\""));
        assert!(json.contains("\"Attributes\""));
    }
}
