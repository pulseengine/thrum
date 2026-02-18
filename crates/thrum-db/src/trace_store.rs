use anyhow::{Context, Result};
use redb::{Database, ReadableTable, TableDefinition};
use thrum_core::traceability::TraceRecord;

/// Trace records table: i64 trace ID -> JSON-serialized TraceRecord.
pub const TRACES_TABLE: TableDefinition<i64, &str> = TableDefinition::new("traces");

/// Counter for trace IDs.
pub const TRACE_COUNTER_TABLE: TableDefinition<&str, i64> = TableDefinition::new("trace_counters");

const NEXT_TRACE_ID: &str = "next_trace_id";

pub struct TraceStore<'a> {
    db: &'a Database,
}

impl<'a> TraceStore<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Insert a trace record.
    pub fn insert(&self, mut record: TraceRecord) -> Result<TraceRecord> {
        let write_txn = self.db.begin_write()?;
        {
            let mut counter = write_txn.open_table(TRACE_COUNTER_TABLE)?;
            let next_id = counter.get(NEXT_TRACE_ID)?.map(|v| v.value()).unwrap_or(1);
            record.id = next_id;
            counter.insert(NEXT_TRACE_ID, next_id + 1)?;

            let json = serde_json::to_string(&record)?;
            let mut traces = write_txn.open_table(TRACES_TABLE)?;
            traces.insert(next_id, json.as_str())?;
        }
        write_txn.commit()?;
        Ok(record)
    }

    /// Get all trace records for a task.
    pub fn get_for_task(&self, task_id: i64) -> Result<Vec<TraceRecord>> {
        let read_txn = self.db.begin_read()?;
        let traces = read_txn.open_table(TRACES_TABLE)?;
        let mut result = Vec::new();

        let iter = traces.iter()?;
        for entry in iter {
            let (_, value) = entry?;
            let record: TraceRecord = serde_json::from_str(value.value())?;
            if record.task_id == task_id {
                result.push(record);
            }
        }

        Ok(result)
    }

    /// Get all trace records for a requirement ID.
    pub fn get_for_requirement(&self, requirement_id: &str) -> Result<Vec<TraceRecord>> {
        let read_txn = self.db.begin_read()?;
        let traces = read_txn.open_table(TRACES_TABLE)?;
        let mut result = Vec::new();

        let iter = traces.iter()?;
        for entry in iter {
            let (_, value) = entry?;
            let record: TraceRecord = serde_json::from_str(value.value())?;
            if record.requirement_id == requirement_id {
                result.push(record);
            }
        }

        Ok(result)
    }

    /// Get a trace record by ID.
    pub fn get(&self, id: i64) -> Result<Option<TraceRecord>> {
        let read_txn = self.db.begin_read()?;
        let traces = read_txn.open_table(TRACES_TABLE)?;

        match traces.get(id)? {
            Some(guard) => {
                let record: TraceRecord = serde_json::from_str(guard.value())
                    .context("failed to deserialize trace record")?;
                Ok(Some(record))
            }
            None => Ok(None),
        }
    }

    /// List all trace records, optionally filtered by task_id and/or requirement_id.
    pub fn list_all(
        &self,
        task_id: Option<i64>,
        requirement_id: Option<&str>,
    ) -> Result<Vec<TraceRecord>> {
        let read_txn = self.db.begin_read()?;
        let traces = read_txn.open_table(TRACES_TABLE)?;
        let mut result = Vec::new();

        let iter = traces.iter()?;
        for entry in iter {
            let (_, value) = entry?;
            let record: TraceRecord = serde_json::from_str(value.value())?;
            if let Some(tid) = task_id
                && record.task_id != tid
            {
                continue;
            }
            if let Some(rid) = requirement_id
                && record.requirement_id != rid
            {
                continue;
            }
            result.push(record);
        }

        Ok(result)
    }

    /// Get the underlying database reference.
    pub fn db(&self) -> &Database {
        self.db
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thrum_core::traceability::TraceArtifact;

    fn test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.redb");
        let db = crate::open_db(&db_path).unwrap();
        (db, dir)
    }

    #[test]
    fn insert_and_get_trace_record() {
        let (db, _dir) = test_db();
        let store = TraceStore::new(&db);

        let record = TraceRecord {
            id: 0,
            task_id: 42,
            requirement_id: "REQ-001".into(),
            artifact: TraceArtifact::Requirement {
                title: "Test".into(),
                description: "Desc".into(),
            },
            created_at: chrono::Utc::now(),
        };

        let inserted = store.insert(record).unwrap();
        assert_eq!(inserted.id, 1);

        let fetched = store.get(1).unwrap().unwrap();
        assert_eq!(fetched.task_id, 42);
        assert_eq!(fetched.requirement_id, "REQ-001");
    }

    #[test]
    fn list_all_with_filters() {
        let (db, _dir) = test_db();
        let store = TraceStore::new(&db);

        // Insert records for different tasks and requirements
        for (task_id, req_id) in [(1, "REQ-001"), (1, "REQ-002"), (2, "REQ-001")] {
            store
                .insert(TraceRecord {
                    id: 0,
                    task_id,
                    requirement_id: req_id.into(),
                    artifact: TraceArtifact::Requirement {
                        title: "T".into(),
                        description: "D".into(),
                    },
                    created_at: chrono::Utc::now(),
                })
                .unwrap();
        }

        // No filter: all 3
        let all = store.list_all(None, None).unwrap();
        assert_eq!(all.len(), 3);

        // Filter by task_id=1
        let task1 = store.list_all(Some(1), None).unwrap();
        assert_eq!(task1.len(), 2);

        // Filter by requirement
        let req001 = store.list_all(None, Some("REQ-001")).unwrap();
        assert_eq!(req001.len(), 2);

        // Filter by both
        let both = store.list_all(Some(1), Some("REQ-001")).unwrap();
        assert_eq!(both.len(), 1);
    }
}
