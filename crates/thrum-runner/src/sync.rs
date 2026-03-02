//! Remote sync engine: fetch remote main, fast-forward local, rebase in-flight branches.
//!
//! This module orchestrates the "sync point" operation:
//! 1. `git fetch origin main` to get the latest remote state.
//! 2. Fast-forward (or rebase) local main to match remote.
//! 3. Rebase all in-flight task branches onto the updated main.
//! 4. Dispatch rebase agents for any branches with conflicts.
//! 5. Emit events to the EventBus for real-time dashboard visibility.

use anyhow::{Context, Result};
use chrono::Utc;
use std::path::Path;
use std::process::Command;
use thrum_core::event::EventKind;
use thrum_core::sync::{
    BranchRebaseResult, SyncConfig, SyncPointRecord, SyncStrategy, SyncTrigger,
};
use thrum_core::task::{RepoName, TaskId};
use thrum_db::task_store::TaskStore;

use crate::event_bus::EventBus;

/// Tracks accumulated merges for batched sync strategy.
#[derive(Debug)]
pub struct SyncState {
    /// Number of merges since last sync.
    pub pending_merges: u32,
    /// Timestamp of last sync (if any).
    pub last_sync: Option<chrono::DateTime<Utc>>,
}

impl Default for SyncState {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncState {
    pub fn new() -> Self {
        Self {
            pending_merges: 0,
            last_sync: None,
        }
    }

    /// Record that a PR merge happened.
    pub fn record_merge(&mut self) {
        self.pending_merges += 1;
    }

    /// Check whether we should trigger a sync based on the strategy and current state.
    pub fn should_sync(&self, config: &SyncConfig) -> bool {
        if !config.enabled {
            return false;
        }
        match &config.sync_strategy {
            SyncStrategy::Eager => self.pending_merges > 0,
            SyncStrategy::Batched {
                batch_count,
                interval_secs,
            } => {
                if self.pending_merges >= *batch_count {
                    return true;
                }
                // Timer-based: if we have pending merges and enough time has elapsed
                if self.pending_merges > 0
                    && let Some(last) = self.last_sync
                {
                    let elapsed = Utc::now().signed_duration_since(last);
                    return elapsed.num_seconds() >= *interval_secs as i64;
                }
                false
            }
            SyncStrategy::Manual => false,
        }
    }

    /// Clear pending state after a successful sync.
    pub fn clear_pending(&mut self) {
        self.pending_merges = 0;
        self.last_sync = Some(Utc::now());
    }
}

/// Create a git `Command` targeting a specific repo path.
///
/// Removes environment variables (`GIT_DIR`, `GIT_INDEX_FILE`, etc.) that
/// could leak from parent git contexts (e.g., pre-commit hooks, worktrees)
/// and cause commands to target the wrong repository.
fn git_cmd(repo_path: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_path);
    cmd.env_remove("GIT_DIR");
    cmd.env_remove("GIT_INDEX_FILE");
    cmd.env_remove("GIT_WORK_TREE");
    cmd.env_remove("GIT_OBJECT_DIRECTORY");
    cmd.env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
    cmd
}

/// Fetch the latest remote main branch.
pub fn fetch_remote_main(repo_path: &Path) -> Result<()> {
    let output = git_cmd(repo_path)
        .args(["fetch", "origin", "main"])
        .output()
        .context("failed to execute git fetch")?;

    if !output.status.success() {
        // Try master if main fails
        let output2 = git_cmd(repo_path)
            .args(["fetch", "origin", "master"])
            .output()
            .context("failed to execute git fetch for master")?;

        if !output2.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("git fetch failed: {stderr}");
        }
    }

    Ok(())
}

/// Build a `Command` for git that strips enclosing git context variables.
///
/// When thrum itself runs inside a worktree, environment variables like
/// `GIT_DIR`, `GIT_INDEX_FILE`, and `GIT_WORK_TREE` leak into subprocess
/// invocations, causing them to operate on the wrong repository.  This
/// helper removes those variables so every git call targets `repo_path`.
fn clean_git(repo_path: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE");
    cmd
}

/// Detect the default branch name (main or master).
fn detect_default_branch(repo_path: &Path) -> Result<String> {
    let output = git_cmd(repo_path)
        .args(["rev-parse", "--verify", "refs/heads/main"])
        .output()?;

    if output.status.success() {
        return Ok("main".into());
    }

    let output = git_cmd(repo_path)
        .args(["rev-parse", "--verify", "refs/heads/master"])
        .output()?;

    if output.status.success() {
        return Ok("master".into());
    }

    anyhow::bail!("no default branch found (tried main, master)")
}

/// Get the current local SHA for main.
pub fn local_main_sha(repo_path: &Path) -> Result<String> {
    let branch = detect_default_branch(repo_path)?;
    let output = git_cmd(repo_path)
        .args(["rev-parse", &format!("refs/heads/{branch}")])
        .output()
        .context("failed to get local main SHA")?;

    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        anyhow::bail!("local main SHA is empty");
    }
    Ok(sha)
}

/// Fast-forward local main to match remote. Returns the new SHA.
pub fn fast_forward_main(repo_path: &Path, remote_sha: &str) -> Result<bool> {
    let branch = detect_default_branch(repo_path)?;
    let local_sha = local_main_sha(repo_path)?;

    if local_sha == remote_sha {
        return Ok(false); // Already up to date
    }

    // Try fast-forward via update-ref
    let output = git_cmd(repo_path)
        .args([
            "update-ref",
            &format!("refs/heads/{branch}"),
            remote_sha,
            &local_sha,
        ])
        .output()
        .context("failed to update-ref for fast-forward")?;

    if output.status.success() {
        return Ok(true);
    }

    // If update-ref fails, try a merge-based approach
    let output = git_cmd(repo_path)
        .args(["rebase", &format!("origin/{branch}"), &branch])
        .output()
        .context("failed to rebase local main onto remote")?;

    if !output.status.success() {
        // Abort the rebase
        let _ = git_cmd(repo_path).args(["rebase", "--abort"]).output();

        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("failed to fast-forward local main: {stderr}");
    }

    Ok(true)
}

/// Rebase a single branch onto the updated default branch.
pub fn rebase_branch(
    repo_path: &Path,
    branch: &str,
    task_id: Option<TaskId>,
) -> BranchRebaseResult {
    let default_branch = match detect_default_branch(repo_path) {
        Ok(b) => b,
        Err(e) => {
            return BranchRebaseResult {
                branch: branch.into(),
                task_id,
                success: false,
                had_conflicts: false,
                agent_dispatched: false,
                new_head_sha: None,
                error: Some(format!("failed to detect default branch: {e}")),
            };
        }
    };

    let output = git_cmd(repo_path)
        .args(["rebase", &default_branch, branch])
        .output();

    match output {
        Ok(out) if out.status.success() => {
            // Get the new HEAD SHA for this branch
            let sha_output = git_cmd(repo_path)
                .args(["rev-parse", &format!("refs/heads/{branch}")])
                .output();

            let new_sha = sha_output
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());

            BranchRebaseResult {
                branch: branch.into(),
                task_id,
                success: true,
                had_conflicts: false,
                agent_dispatched: false,
                new_head_sha: new_sha,
                error: None,
            }
        }
        Ok(out) => {
            // Rebase failed — check if it was a conflict
            let stderr = String::from_utf8_lossy(&out.stderr);
            let had_conflicts = stderr.contains("CONFLICT") || stderr.contains("conflict");

            // Abort the rebase
            let _ = git_cmd(repo_path).args(["rebase", "--abort"]).output();

            BranchRebaseResult {
                branch: branch.into(),
                task_id,
                success: false,
                had_conflicts,
                agent_dispatched: false,
                new_head_sha: None,
                error: Some(stderr.to_string()),
            }
        }
        Err(e) => BranchRebaseResult {
            branch: branch.into(),
            task_id,
            success: false,
            had_conflicts: false,
            agent_dispatched: false,
            new_head_sha: None,
            error: Some(format!("failed to execute rebase: {e}")),
        },
    }
}

/// Discover in-flight task branches from the task store.
pub fn in_flight_branches(task_store: &TaskStore, repo: &RepoName) -> Vec<(String, TaskId)> {
    let active_statuses = [
        "implementing",
        "reviewing",
        "awaiting-approval",
        "approved",
        "integrating",
    ];

    let mut branches = Vec::new();
    for status in &active_statuses {
        if let Ok(tasks) = task_store.list(Some(status), Some(repo)) {
            for task in tasks {
                let branch = task.branch_name();
                branches.push((branch, task.id));
            }
        }
    }
    branches
}

/// Execute a full sync operation for a repository.
pub fn execute_sync(
    repo_path: &Path,
    repo: &RepoName,
    task_store: &TaskStore,
    event_bus: &EventBus,
    config: &SyncConfig,
    trigger: SyncTrigger,
) -> Result<SyncPointRecord> {
    // Emit start event
    event_bus.emit(EventKind::SyncStarted {
        repo: repo.clone(),
        trigger: trigger.clone(),
    });

    let previous_sha = local_main_sha(repo_path)?;

    // Step 1: Fetch remote
    if let Err(e) = fetch_remote_main(repo_path) {
        let error_msg = format!("fetch failed: {e}");
        event_bus.emit(EventKind::SyncFailed {
            repo: repo.clone(),
            error: error_msg.clone(),
            trigger: trigger.clone(),
        });
        anyhow::bail!(error_msg);
    }

    // Step 2: Get remote SHA
    let branch = detect_default_branch(repo_path)?;
    let remote_sha_output = git_cmd(repo_path)
        .args(["rev-parse", &format!("origin/{branch}")])
        .output()
        .context("failed to get remote SHA")?;

    let remote_sha = String::from_utf8_lossy(&remote_sha_output.stdout)
        .trim()
        .to_string();
    if remote_sha.is_empty() {
        let error_msg = "remote SHA is empty after fetch".to_string();
        event_bus.emit(EventKind::SyncFailed {
            repo: repo.clone(),
            error: error_msg.clone(),
            trigger: trigger.clone(),
        });
        anyhow::bail!(error_msg);
    }

    // Step 3: Fast-forward local main
    let fast_forward = match fast_forward_main(repo_path, &remote_sha) {
        Ok(ff) => ff,
        Err(e) => {
            let error_msg = format!("fast-forward failed: {e}");
            event_bus.emit(EventKind::SyncFailed {
                repo: repo.clone(),
                error: error_msg.clone(),
                trigger: trigger.clone(),
            });
            anyhow::bail!(error_msg);
        }
    };

    // Step 4: Rebase in-flight branches
    let mut branch_results = Vec::new();
    let mut branches_rebased = 0u32;
    let mut branches_conflicted = 0u32;

    if config.auto_rebase {
        let branches = in_flight_branches(task_store, repo);
        for (branch_name, task_id) in branches {
            let mut result = rebase_branch(repo_path, &branch_name, Some(task_id.clone()));

            // Emit per-branch event
            event_bus.emit(EventKind::BranchRebased {
                repo: repo.clone(),
                branch: branch_name.clone(),
                task_id: Some(task_id.clone()),
                success: result.success,
                had_conflicts: result.had_conflicts,
            });

            if result.success {
                branches_rebased += 1;
            }
            if result.had_conflicts {
                branches_conflicted += 1;

                // Dispatch rebase agent if configured
                if config.dispatch_rebase_agent {
                    result.agent_dispatched = true;
                    event_bus.emit(EventKind::RebaseAgentDispatched {
                        repo: repo.clone(),
                        branch: branch_name.clone(),
                        task_id: Some(task_id),
                    });
                }
            }

            branch_results.push(result);
        }
    }

    // Emit completion event
    event_bus.emit(EventKind::SyncCompleted {
        repo: repo.clone(),
        remote_sha: remote_sha.clone(),
        branches_rebased,
        branches_conflicted,
        trigger: trigger.clone(),
    });

    let record = SyncPointRecord {
        id: format!("sync-{}", Utc::now().timestamp_millis()),
        repo: repo.clone(),
        remote_sha,
        previous_local_sha: previous_sha,
        fast_forward,
        branch_results,
        branches_rebased,
        branches_conflicted,
        synced_at: Utc::now(),
        trigger,
    };

    Ok(record)
}

/// Update worktree branch tracking refs after a sync.
///
/// When local main moves forward, worktrees that track main need their
/// refs updated so that subsequent rebases use the correct base.
pub fn update_worktree_bases(
    repo_path: &Path,
    worktrees_dir: &Path,
    _repo: &RepoName,
    _event_bus: &EventBus,
) -> Result<()> {
    if !worktrees_dir.exists() {
        return Ok(());
    }

    let branch = detect_default_branch(repo_path)?;
    let new_sha = local_main_sha(repo_path)?;

    // Update refs in each worktree
    for entry in std::fs::read_dir(worktrees_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }

        let wt_path = entry.path();
        // Update the worktree's view of main
        let _ = git_cmd(&wt_path)
            .args(["update-ref", &format!("refs/heads/{branch}"), &new_sha])
            .output();
    }

    Ok(())
}

/// Trigger a manual sync for a repository (called from API endpoint).
pub fn trigger_manual_sync(
    repo_path: &Path,
    repo: &RepoName,
    task_store: &TaskStore,
    event_bus: &EventBus,
) -> Result<SyncPointRecord> {
    let config = SyncConfig::default();
    execute_sync(
        repo_path,
        repo,
        task_store,
        event_bus,
        &config,
        SyncTrigger::Manual,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    fn git_in(dir: &Path, args: &[&str]) {
        StdCommand::new("git")
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
    }

    fn init_test_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git_in(p, &["init", "-b", "main"]);
        git_in(p, &["config", "user.email", "test@test.com"]);
        git_in(p, &["config", "user.name", "Test"]);
        git_in(p, &["config", "commit.gpgsign", "false"]);
        std::fs::write(p.join("initial.txt"), "hello").unwrap();
        git_in(p, &["add", "."]);
        git_in(p, &["commit", "-m", "initial"]);
        dir
    }

    #[test]
    fn sync_state_record_merge() {
        let mut state = SyncState::new();
        assert_eq!(state.pending_merges, 0);
        state.record_merge();
        assert_eq!(state.pending_merges, 1);
        state.record_merge();
        assert_eq!(state.pending_merges, 2);
    }

    #[test]
    fn sync_state_should_sync_eager() {
        let mut state = SyncState::new();
        let config = SyncConfig {
            enabled: true,
            sync_strategy: SyncStrategy::Eager,
            auto_rebase: true,
            dispatch_rebase_agent: true,
        };
        assert!(!state.should_sync(&config));
        state.record_merge();
        assert!(state.should_sync(&config));
    }

    #[test]
    fn sync_state_should_sync_manual() {
        let mut state = SyncState::new();
        let config = SyncConfig {
            enabled: true,
            sync_strategy: SyncStrategy::Manual,
            auto_rebase: true,
            dispatch_rebase_agent: true,
        };
        state.record_merge();
        assert!(!state.should_sync(&config));
    }

    #[test]
    fn sync_state_should_sync_batched() {
        let mut state = SyncState::new();
        let config = SyncConfig {
            enabled: true,
            sync_strategy: SyncStrategy::Batched {
                batch_count: 3,
                interval_secs: 300,
            },
            auto_rebase: true,
            dispatch_rebase_agent: true,
        };

        state.record_merge();
        assert!(!state.should_sync(&config)); // 1 < 3

        state.record_merge();
        assert!(!state.should_sync(&config)); // 2 < 3

        state.record_merge();
        assert!(state.should_sync(&config)); // 3 >= 3
    }

    #[test]
    fn sync_state_clear_pending() {
        let mut state = SyncState::new();
        state.record_merge();
        state.record_merge();
        assert_eq!(state.pending_merges, 2);
        state.clear_pending();
        assert_eq!(state.pending_merges, 0);
        assert!(state.last_sync.is_some());
    }

    #[test]
    fn sync_state_disabled_never_triggers() {
        let mut state = SyncState::new();
        let config = SyncConfig {
            enabled: false,
            sync_strategy: SyncStrategy::Eager,
            auto_rebase: true,
            dispatch_rebase_agent: true,
        };
        state.record_merge();
        assert!(!state.should_sync(&config));
    }

    #[test]
    fn detect_default_branch_finds_main() {
        let dir = init_test_repo();
        let branch = detect_default_branch(dir.path()).unwrap();
        assert_eq!(branch, "main");
    }

    #[test]
    fn local_main_sha_returns_sha() {
        let dir = init_test_repo();
        let sha = local_main_sha(dir.path()).unwrap();
        assert!(!sha.is_empty());
        assert!(sha.len() >= 7);
    }

    #[test]
    fn fast_forward_main_noop_when_same_sha() {
        let dir = init_test_repo();
        let sha = local_main_sha(dir.path()).unwrap();
        let changed = fast_forward_main(dir.path(), &sha).unwrap();
        assert!(!changed);
    }

    #[test]
    fn rebase_branch_nonexistent_branch() {
        let dir = init_test_repo();
        let result = rebase_branch(dir.path(), "nonexistent-branch", None);
        assert!(!result.success);
        assert!(result.error.is_some());
    }

    #[test]
    fn rebase_branch_no_changes_needed() {
        let dir = init_test_repo();
        let p = dir.path();

        // Create a branch at the same point as main
        git_in(p, &["branch", "feature-a"]);

        let result = rebase_branch(p, "feature-a", Some(TaskId(1)));
        assert!(result.success);
        assert!(!result.had_conflicts);
    }

    #[test]
    fn rebase_branch_with_diverged_commits() {
        let dir = init_test_repo();
        let p = dir.path();

        // Create a feature branch with a commit
        git_in(p, &["checkout", "-b", "feature-b"]);
        std::fs::write(p.join("feature.txt"), "feature work").unwrap();
        git_in(p, &["add", "."]);
        git_in(p, &["commit", "-m", "feature commit"]);

        // Go back to main and add a commit
        git_in(p, &["checkout", "main"]);
        std::fs::write(p.join("main-update.txt"), "main update").unwrap();
        git_in(p, &["add", "."]);
        git_in(p, &["commit", "-m", "main update"]);

        // Rebase feature-b onto main
        let result = rebase_branch(p, "feature-b", Some(TaskId(2)));
        assert!(result.success);
        assert!(!result.had_conflicts);
        assert!(result.new_head_sha.is_some());
    }

    #[test]
    fn rebase_branch_with_conflicts() {
        let dir = init_test_repo();
        let p = dir.path();

        // Create a feature branch that modifies the same file
        git_in(p, &["checkout", "-b", "feature-c"]);
        std::fs::write(p.join("initial.txt"), "feature version").unwrap();
        git_in(p, &["add", "."]);
        git_in(p, &["commit", "-m", "feature change"]);

        // Go back to main and modify the same file differently
        git_in(p, &["checkout", "main"]);
        std::fs::write(p.join("initial.txt"), "main version").unwrap();
        git_in(p, &["add", "."]);
        git_in(p, &["commit", "-m", "main change"]);

        // This should conflict
        let result = rebase_branch(p, "feature-c", Some(TaskId(3)));
        assert!(!result.success);
        assert!(result.had_conflicts);
    }
}
