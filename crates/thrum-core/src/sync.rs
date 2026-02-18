//! Remote sync point types for keeping local branches in sync with remote.
//!
//! After a PR is merged to remote main, all local branches need updating.
//! A "sync point" represents this operation and its results.

use crate::task::{RepoName, TaskId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// How aggressively to sync local main with remote after PR merges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncStrategy {
    /// Sync immediately after every PR merge.
    #[default]
    Eager,
    /// Batch syncs after N merges or on a timer.
    Batched {
        /// Number of merges before triggering a sync.
        #[serde(default = "default_batch_count")]
        batch_count: u32,
        /// Maximum seconds between syncs (timer-based trigger).
        #[serde(default = "default_batch_interval_secs")]
        interval_secs: u64,
    },
    /// Sync only when triggered manually via dashboard/API.
    Manual,
}

fn default_batch_count() -> u32 {
    3
}

fn default_batch_interval_secs() -> u64 {
    300
}

/// Configuration for remote sync behavior.
///
/// Parsed from `[repo.ci]` section in repos.toml alongside CI config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConfig {
    /// Whether remote sync is enabled (default: true when CI is enabled).
    #[serde(default = "default_sync_enabled")]
    pub enabled: bool,
    /// Sync strategy: eager, batched, or manual.
    #[serde(default)]
    pub sync_strategy: SyncStrategy,
    /// Whether to automatically rebase in-flight task branches.
    #[serde(default = "default_auto_rebase")]
    pub auto_rebase: bool,
    /// Whether to dispatch a rebase agent on conflict.
    #[serde(default = "default_dispatch_rebase_agent")]
    pub dispatch_rebase_agent: bool,
}

fn default_sync_enabled() -> bool {
    true
}

fn default_auto_rebase() -> bool {
    true
}

fn default_dispatch_rebase_agent() -> bool {
    true
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            enabled: default_sync_enabled(),
            sync_strategy: SyncStrategy::default(),
            auto_rebase: default_auto_rebase(),
            dispatch_rebase_agent: default_dispatch_rebase_agent(),
        }
    }
}

/// Result of rebasing a single branch onto updated main.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchRebaseResult {
    /// Branch that was rebased.
    pub branch: String,
    /// Task associated with this branch (if any).
    pub task_id: Option<TaskId>,
    /// Whether the rebase succeeded without conflicts.
    pub success: bool,
    /// Whether conflicts were encountered.
    pub had_conflicts: bool,
    /// Whether a rebase agent was dispatched for conflict resolution.
    pub agent_dispatched: bool,
    /// New HEAD SHA after rebase (if successful).
    pub new_head_sha: Option<String>,
    /// Error message if the rebase failed.
    pub error: Option<String>,
}

/// A sync point event: captures the result of syncing local with remote.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncPointRecord {
    /// Unique identifier for this sync point.
    pub id: String,
    /// Repository that was synced.
    pub repo: RepoName,
    /// The commit SHA on remote main that we synced to.
    pub remote_sha: String,
    /// Previous local main SHA before sync.
    pub previous_local_sha: String,
    /// Whether the local main was fast-forwarded (no rebase needed).
    pub fast_forward: bool,
    /// Results of rebasing in-flight branches.
    pub branch_results: Vec<BranchRebaseResult>,
    /// How many branches were rebased successfully.
    pub branches_rebased: u32,
    /// How many branches had conflicts.
    pub branches_conflicted: u32,
    /// Timestamp of the sync.
    pub synced_at: DateTime<Utc>,
    /// What triggered the sync.
    pub trigger: SyncTrigger,
}

/// What triggered a sync point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncTrigger {
    /// Automatic sync after a PR merge.
    PrMerge { pr_number: u64 },
    /// Batched sync (multiple merges accumulated).
    Batched { merge_count: u32 },
    /// Manual sync triggered via API or dashboard.
    Manual,
    /// Sync on engine startup.
    Startup,
}

impl std::fmt::Display for SyncStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncStrategy::Eager => write!(f, "eager"),
            SyncStrategy::Batched {
                batch_count,
                interval_secs,
            } => write!(f, "batched(n={batch_count}, interval={interval_secs}s)"),
            SyncStrategy::Manual => write!(f, "manual"),
        }
    }
}

impl std::fmt::Display for SyncTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncTrigger::PrMerge { pr_number } => write!(f, "pr-merge(#{pr_number})"),
            SyncTrigger::Batched { merge_count } => write!(f, "batched({merge_count} merges)"),
            SyncTrigger::Manual => write!(f, "manual"),
            SyncTrigger::Startup => write!(f, "startup"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_strategy_default_is_eager() {
        assert_eq!(SyncStrategy::default(), SyncStrategy::Eager);
    }

    #[test]
    fn sync_strategy_display() {
        assert_eq!(SyncStrategy::Eager.to_string(), "eager");
        assert_eq!(SyncStrategy::Manual.to_string(), "manual");
        assert_eq!(
            SyncStrategy::Batched {
                batch_count: 5,
                interval_secs: 600
            }
            .to_string(),
            "batched(n=5, interval=600s)"
        );
    }

    #[test]
    fn sync_trigger_display() {
        assert_eq!(
            SyncTrigger::PrMerge { pr_number: 42 }.to_string(),
            "pr-merge(#42)"
        );
        assert_eq!(
            SyncTrigger::Batched { merge_count: 3 }.to_string(),
            "batched(3 merges)"
        );
        assert_eq!(SyncTrigger::Manual.to_string(), "manual");
        assert_eq!(SyncTrigger::Startup.to_string(), "startup");
    }

    #[test]
    fn sync_config_defaults() {
        let config = SyncConfig::default();
        assert!(config.enabled);
        assert_eq!(config.sync_strategy, SyncStrategy::Eager);
        assert!(config.auto_rebase);
        assert!(config.dispatch_rebase_agent);
    }

    #[test]
    fn sync_strategy_serde_roundtrip() {
        let strategies = vec![
            SyncStrategy::Eager,
            SyncStrategy::Manual,
            SyncStrategy::Batched {
                batch_count: 5,
                interval_secs: 120,
            },
        ];
        for strategy in strategies {
            let json = serde_json::to_string(&strategy).unwrap();
            let parsed: SyncStrategy = serde_json::from_str(&json).unwrap();
            assert_eq!(strategy, parsed);
        }
    }

    #[test]
    fn sync_config_serde_roundtrip() {
        let config = SyncConfig {
            enabled: true,
            sync_strategy: SyncStrategy::Batched {
                batch_count: 2,
                interval_secs: 60,
            },
            auto_rebase: false,
            dispatch_rebase_agent: true,
        };
        let json = serde_json::to_string(&config).unwrap();
        let parsed: SyncConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.enabled, config.enabled);
        assert_eq!(parsed.auto_rebase, config.auto_rebase);
        assert_eq!(parsed.sync_strategy, config.sync_strategy);
    }

    #[test]
    fn branch_rebase_result_construction() {
        let result = BranchRebaseResult {
            branch: "auto/TASK-0001/loom/feature".into(),
            task_id: Some(TaskId(1)),
            success: true,
            had_conflicts: false,
            agent_dispatched: false,
            new_head_sha: Some("abc123".into()),
            error: None,
        };
        assert!(result.success);
        assert!(!result.had_conflicts);
    }

    #[test]
    fn sync_point_record_construction() {
        let record = SyncPointRecord {
            id: "sync-001".into(),
            repo: RepoName::new("loom"),
            remote_sha: "abc123".into(),
            previous_local_sha: "def456".into(),
            fast_forward: true,
            branch_results: vec![],
            branches_rebased: 0,
            branches_conflicted: 0,
            synced_at: Utc::now(),
            trigger: SyncTrigger::PrMerge { pr_number: 42 },
        };
        assert!(record.fast_forward);
        assert_eq!(record.branches_rebased, 0);
    }
}
