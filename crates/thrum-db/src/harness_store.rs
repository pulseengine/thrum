//! Persistence for harness gaps and self-test results.
//!
//! Uses redb with the same patterns as other stores in the workspace:
//! - String keys, JSON-serialized values
//! - Single-table design with prefix-based queries

use anyhow::Result;
use redb::{Database, ReadableTable, TableDefinition};
use thrum_core::harness::{HarnessGap, SelfTestSummary};
use thrum_core::task::RepoName;

/// Harness gaps table: gap ID -> JSON-serialized HarnessGap.
pub const HARNESS_TABLE: TableDefinition<&str, &str> = TableDefinition::new("harness_gaps");

/// Self-test results table: "selftest:{timestamp}" -> JSON-serialized SelfTestSummary.
pub const SELFTEST_TABLE: TableDefinition<&str, &str> = TableDefinition::new("harness_selftests");

pub struct HarnessStore<'a> {
    db: &'a Database,
}

impl<'a> HarnessStore<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    // ── Harness Gaps ─────────────────────────────────────────────────

    /// Store or update a harness gap.
    pub fn store_gap(&self, gap: &HarnessGap) -> Result<()> {
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(HARNESS_TABLE)?;
            let json = serde_json::to_string(gap)?;
            table.insert(gap.id.as_str(), json.as_str())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Get a harness gap by ID.
    pub fn get_gap(&self, id: &str) -> Result<Option<HarnessGap>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(HARNESS_TABLE)?;
        match table.get(id)? {
            Some(guard) => {
                let gap: HarnessGap = serde_json::from_str(guard.value())?;
                Ok(Some(gap))
            }
            None => Ok(None),
        }
    }

    /// List all harness gaps, optionally filtered by repo.
    pub fn list_gaps(&self, repo_filter: Option<&RepoName>) -> Result<Vec<HarnessGap>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(HARNESS_TABLE)?;
        let mut gaps = Vec::new();

        let iter = table.iter()?;
        for item in iter {
            let (_, value) = item?;
            let gap: HarnessGap = serde_json::from_str(value.value())?;
            if let Some(repo) = repo_filter
                && gap.repo.as_ref() != Some(repo)
            {
                continue;
            }
            gaps.push(gap);
        }

        // Sort by creation time, newest first
        gaps.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(gaps)
    }

    /// List only unresolved harness gaps.
    pub fn list_unresolved_gaps(&self, repo_filter: Option<&RepoName>) -> Result<Vec<HarnessGap>> {
        let all = self.list_gaps(repo_filter)?;
        Ok(all.into_iter().filter(|g| !g.resolved).collect())
    }

    /// Count all gaps, optionally filtered by resolved status.
    pub fn count_gaps(&self, resolved: Option<bool>) -> Result<u32> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(HARNESS_TABLE)?;
        let mut count = 0u32;

        let iter = table.iter()?;
        for item in iter {
            let (_, value) = item?;
            if let Some(filter) = resolved {
                let gap: HarnessGap = serde_json::from_str(value.value())?;
                if gap.resolved == filter {
                    count += 1;
                }
            } else {
                count += 1;
            }
        }

        Ok(count)
    }

    /// Remove a harness gap by ID. Returns true if it existed.
    pub fn remove_gap(&self, id: &str) -> Result<bool> {
        let write_txn = self.db.begin_write()?;
        let existed;
        {
            let mut table = write_txn.open_table(HARNESS_TABLE)?;
            existed = table.remove(id)?.is_some();
        }
        write_txn.commit()?;
        Ok(existed)
    }

    // ── Self-Test Results ────────────────────────────────────────────

    /// Store a self-test summary.
    pub fn store_self_test(&self, summary: &SelfTestSummary) -> Result<String> {
        let key = format!("selftest:{}", summary.tested_at.timestamp_millis());
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(SELFTEST_TABLE)?;
            let json = serde_json::to_string(summary)?;
            table.insert(key.as_str(), json.as_str())?;
        }
        write_txn.commit()?;
        Ok(key)
    }

    /// Get the most recent self-test summary.
    pub fn latest_self_test(&self) -> Result<Option<SelfTestSummary>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(SELFTEST_TABLE)?;
        let mut latest: Option<SelfTestSummary> = None;

        let iter = table.iter()?;
        for item in iter {
            let (_, value) = item?;
            let summary: SelfTestSummary = serde_json::from_str(value.value())?;
            if latest.is_none() || summary.tested_at > latest.as_ref().unwrap().tested_at {
                latest = Some(summary);
            }
        }

        Ok(latest)
    }

    /// List all self-test summaries, newest first.
    pub fn list_self_tests(&self, limit: usize) -> Result<Vec<SelfTestSummary>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(SELFTEST_TABLE)?;
        let mut summaries = Vec::new();

        let iter = table.iter()?;
        for item in iter {
            let (_, value) = item?;
            let summary: SelfTestSummary = serde_json::from_str(value.value())?;
            summaries.push(summary);
        }

        summaries.sort_by(|a, b| b.tested_at.cmp(&a.tested_at));
        summaries.truncate(limit);
        Ok(summaries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thrum_core::harness::{SelfTestMutation, SelfTestResult};
    use thrum_core::task::{CheckResult, GateLevel, GateReport, TaskId};

    fn test_db() -> Database {
        let dir = tempfile::tempdir().unwrap();
        crate::open_db(&dir.path().join("test.redb")).unwrap()
    }

    #[test]
    fn store_and_get_gap() {
        let db = test_db();
        let store = HarnessStore::new(&db);

        let gap = HarnessGap::from_rejection(
            TaskId(1),
            Some(RepoName::new("loom")),
            "missing thread safety".into(),
            "add property test for thread safety".into(),
        );
        let id = gap.id.clone();
        store.store_gap(&gap).unwrap();

        let fetched = store.get_gap(&id).unwrap().unwrap();
        assert_eq!(fetched.description, gap.description);
        assert!(!fetched.resolved);
    }

    #[test]
    fn list_gaps_filtered_by_repo() {
        let db = test_db();
        let store = HarnessStore::new(&db);

        store
            .store_gap(&HarnessGap::from_rejection(
                TaskId(1),
                Some(RepoName::new("loom")),
                "gap1".into(),
                "check1".into(),
            ))
            .unwrap();
        store
            .store_gap(&HarnessGap::from_rejection(
                TaskId(2),
                Some(RepoName::new("synth")),
                "gap2".into(),
                "check2".into(),
            ))
            .unwrap();

        let all = store.list_gaps(None).unwrap();
        assert_eq!(all.len(), 2);

        let loom_only = store.list_gaps(Some(&RepoName::new("loom"))).unwrap();
        assert_eq!(loom_only.len(), 1);
        assert!(loom_only[0].description.contains("gap1"));
    }

    #[test]
    fn list_unresolved_gaps() {
        let db = test_db();
        let store = HarnessStore::new(&db);

        let gap1 =
            HarnessGap::from_rejection(TaskId(1), None, "unresolved".into(), "check1".into());
        store.store_gap(&gap1).unwrap();

        let mut gap2 =
            HarnessGap::from_rejection(TaskId(2), None, "resolved".into(), "check2".into());
        gap2.mark_resolved();
        store.store_gap(&gap2).unwrap();

        let unresolved = store.list_unresolved_gaps(None).unwrap();
        assert_eq!(unresolved.len(), 1);
        assert!(unresolved[0].description.contains("unresolved"));
    }

    #[test]
    fn count_gaps() {
        let db = test_db();
        let store = HarnessStore::new(&db);

        store
            .store_gap(&HarnessGap::from_rejection(
                TaskId(1),
                None,
                "gap1".into(),
                "c1".into(),
            ))
            .unwrap();

        let mut gap2 = HarnessGap::from_rejection(TaskId(2), None, "gap2".into(), "c2".into());
        gap2.mark_resolved();
        store.store_gap(&gap2).unwrap();

        assert_eq!(store.count_gaps(None).unwrap(), 2);
        assert_eq!(store.count_gaps(Some(true)).unwrap(), 1);
        assert_eq!(store.count_gaps(Some(false)).unwrap(), 1);
    }

    #[test]
    fn remove_gap() {
        let db = test_db();
        let store = HarnessStore::new(&db);

        let gap = HarnessGap::from_rejection(TaskId(1), None, "removable".into(), "check".into());
        let id = gap.id.clone();
        store.store_gap(&gap).unwrap();

        assert!(store.remove_gap(&id).unwrap());
        assert!(!store.remove_gap(&id).unwrap()); // already removed
        assert!(store.get_gap(&id).unwrap().is_none());
    }

    #[test]
    fn store_and_list_self_tests() {
        let db = test_db();
        let store = HarnessStore::new(&db);

        let mutation = SelfTestMutation {
            description: "add failing test".into(),
            file_path: "src/lib.rs".into(),
            original_content: "original".into(),
            mutated_content: "mutated".into(),
            expected_gate: GateLevel::Quality,
            expected_check: "cargo_test".into(),
        };

        let report = GateReport {
            level: GateLevel::Quality,
            checks: vec![CheckResult {
                name: "cargo_test".into(),
                passed: false,
                stdout: String::new(),
                stderr: "test failed".into(),
                exit_code: 1,
                duration_secs: 0.0,
                findings: Vec::new(),
            }],
            passed: false,
            duration_secs: 1.0,
        };

        let result = SelfTestResult::caught(mutation, "cargo_test".into(), report);
        let summary = thrum_core::harness::SelfTestSummary::from_results(vec![result]);

        let key = store.store_self_test(&summary).unwrap();
        assert!(key.starts_with("selftest:"));

        let latest = store.latest_self_test().unwrap().unwrap();
        assert_eq!(latest.caught_count, 1);
        assert_eq!(latest.missed_count, 0);

        let all = store.list_self_tests(10).unwrap();
        assert_eq!(all.len(), 1);
    }

    #[test]
    fn update_gap() {
        let db = test_db();
        let store = HarnessStore::new(&db);

        let mut gap =
            HarnessGap::from_rejection(TaskId(1), None, "updatable".into(), "check".into());
        store.store_gap(&gap).unwrap();

        // Update: mark as having a task
        gap.set_task_created(TaskId(42));
        store.store_gap(&gap).unwrap();

        let fetched = store.get_gap(&gap.id).unwrap().unwrap();
        assert_eq!(fetched.task_created, Some(TaskId(42)));
    }
}
