//! Graceful shutdown and startup recovery for the engine.
//!
//! Provides:
//! - **Process tracking**: Global registry of spawned child process PIDs, enabling
//!   clean SIGTERM→SIGKILL escalation on shutdown.
//! - **Startup recovery**: Scans for orphaned worktrees, orphaned `claude -p`
//!   processes, stuck tasks, and dirty main-repo state.
//! - **Shutdown cleanup**: Kills tracked processes, resets in-flight tasks,
//!   removes worktrees created during this run, and checks the main repo.

use anyhow::Result;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Registry of child process PIDs spawned by this engine run.
///
/// Subprocess functions register PIDs on spawn and unregister on exit.
/// During graceful shutdown, all registered PIDs receive SIGTERM, then
/// SIGKILL after a timeout.
#[derive(Clone, Default)]
pub struct ProcessTracker {
    pids: Arc<Mutex<HashSet<u32>>>,
}

impl ProcessTracker {
    pub fn new() -> Self {
        Self {
            pids: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Register a child process PID.
    pub async fn register(&self, pid: u32) {
        self.pids.lock().await.insert(pid);
    }

    /// Unregister a child process PID (it exited normally).
    pub async fn unregister(&self, pid: u32) {
        self.pids.lock().await.remove(&pid);
    }

    /// Get a snapshot of all currently tracked PIDs.
    pub async fn tracked_pids(&self) -> Vec<u32> {
        self.pids.lock().await.iter().copied().collect()
    }

    /// Send SIGTERM to all tracked processes, wait up to `grace_period`,
    /// then SIGKILL any survivors.
    pub async fn kill_all(&self, grace_period: std::time::Duration) {
        let pids = self.tracked_pids().await;
        if pids.is_empty() {
            return;
        }

        tracing::info!(
            count = pids.len(),
            "sending SIGTERM to tracked agent processes"
        );

        for &pid in &pids {
            send_signal(pid, Signal::Term);
        }

        // Wait for processes to exit, checking periodically.
        let start = tokio::time::Instant::now();
        let check_interval = std::time::Duration::from_secs(1);

        loop {
            tokio::time::sleep(check_interval).await;
            let alive: Vec<u32> = pids
                .iter()
                .copied()
                .filter(|&p| is_process_alive(p))
                .collect();
            if alive.is_empty() {
                tracing::info!("all agent processes exited after SIGTERM");
                break;
            }
            if start.elapsed() >= grace_period {
                tracing::warn!(
                    count = alive.len(),
                    "grace period expired — sending SIGKILL to remaining processes"
                );
                for &pid in &alive {
                    send_signal(pid, Signal::Kill);
                }
                break;
            }
        }

        // Clear the tracker.
        self.pids.lock().await.clear();
    }
}

/// Unix signal types we send during shutdown.
#[derive(Debug, Clone, Copy)]
enum Signal {
    Term,
    Kill,
}

/// Send a signal to a process. Best-effort — ignores errors (process may have
/// already exited).
fn send_signal(pid: u32, sig: Signal) {
    #[cfg(unix)]
    {
        let signal = match sig {
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
        };
        // Safety: we're sending to a known PID. If the process is gone,
        // kill() returns ESRCH which we ignore.
        unsafe {
            libc::kill(pid as libc::pid_t, signal);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, sig);
        tracing::warn!("process signaling not supported on this platform");
    }
}

/// Check if a process is still alive.
fn is_process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // kill(pid, 0) checks if the process exists without sending a signal.
        // Returns 0 if the process exists, -1 with ESRCH if not.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

// ─── Startup Recovery ───────────────────────────────────────────────────────

/// Scan for orphaned `claude` processes spawned by a previous engine run.
///
/// Identifies processes whose command line references `thrum-sysprompt` temp
/// files (the marker for agent system prompts). Returns the list of killed PIDs.
pub fn kill_orphaned_claude_processes() -> Vec<u32> {
    let mut killed = Vec::new();

    #[cfg(unix)]
    {
        // Use `ps` to find claude processes with thrum-sysprompt in their args.
        let output = std::process::Command::new("ps").args(["aux"]).output();

        let output = match output {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(error = %e, "failed to run ps for orphan detection");
                return killed;
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            // Match lines that contain both "claude" and "thrum-sysprompt"
            // but NOT our own PID (don't kill ourselves).
            if line.contains("thrum-sysprompt") && line.contains("claude") {
                // Parse PID from ps output (second whitespace-delimited field).
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2
                    && let Ok(pid) = parts[1].parse::<u32>()
                {
                    let my_pid = std::process::id();
                    if pid != my_pid {
                        tracing::warn!(pid, "killing orphaned claude process from previous run");
                        send_signal(pid, Signal::Term);
                        killed.push(pid);
                    }
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        tracing::debug!("orphaned process scanning not supported on this platform");
    }

    killed
}

/// Scan the worktrees directory for orphaned worktrees and remove them.
///
/// A worktree is considered orphaned if it exists on disk but has no
/// corresponding in-flight task. During startup recovery we assume ALL
/// worktrees are orphaned (no agents should be running at startup).
pub fn cleanup_orphaned_worktrees(worktrees_dir: &Path, repos_config: &[PathBuf]) -> usize {
    if !worktrees_dir.exists() {
        return 0;
    }

    let entries = match std::fs::read_dir(worktrees_dir) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(
                error = %e,
                dir = %worktrees_dir.display(),
                "failed to read worktrees directory"
            );
            return 0;
        }
    };

    let mut cleaned = 0;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        tracing::warn!(
            worktree = %path.display(),
            "removing orphaned worktree from previous run"
        );

        // Try `git worktree remove --force` from each known repo.
        let mut removed = false;
        for repo_path in repos_config {
            let result = std::process::Command::new("git")
                .args(["worktree", "remove", "--force", &path.to_string_lossy()])
                .current_dir(repo_path)
                .env_remove("GIT_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_WORK_TREE")
                .output();

            if let Ok(output) = result
                && output.status.success()
            {
                removed = true;
                break;
            }
        }

        // If git worktree remove didn't work, force-remove the directory.
        if !removed && path.exists() {
            if let Err(e) = std::fs::remove_dir_all(&path) {
                tracing::warn!(
                    error = %e,
                    worktree = %path.display(),
                    "failed to force-remove orphaned worktree"
                );
            } else {
                removed = true;
            }
        }

        if removed {
            tracing::info!(worktree = %path.display(), "cleaned up orphaned worktree");
            cleaned += 1;
        }
    }

    // Prune worktree metadata in all repos.
    for repo_path in repos_config {
        let _ = std::process::Command::new("git")
            .args(["worktree", "prune"])
            .current_dir(repo_path)
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .output();
    }

    cleaned
}

/// Check git status of a repository for uncommitted changes.
///
/// Returns a human-readable summary if the repo is dirty, or `None` if clean.
pub fn check_repo_dirty(repo_path: &Path) -> Option<String> {
    let git = match crate::git::GitRepo::open(repo_path) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %repo_path.display(),
                "failed to open repo for dirty check"
            );
            return None;
        }
    };

    match git.is_clean() {
        Ok(true) => None,
        Ok(false) => {
            // Get a quick summary via git status.
            let output = std::process::Command::new("git")
                .args(["status", "--porcelain"])
                .current_dir(repo_path)
                .env_remove("GIT_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_WORK_TREE")
                .output();

            let detail = match output {
                Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
                Err(_) => "(unable to get details)".to_string(),
            };

            Some(detail)
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %repo_path.display(),
                "failed to check repo cleanliness"
            );
            None
        }
    }
}

/// Run all startup recovery actions.
///
/// Called at the beginning of `run_parallel` before dispatching any agents.
/// Logs all recovery actions clearly so the operator knows what was cleaned up.
pub fn run_startup_recovery(
    db: &redb::Database,
    event_bus: &crate::event_bus::EventBus,
    worktrees_dir: &Path,
    repos_config: &thrum_core::repo::ReposConfig,
) -> Result<()> {
    use thrum_core::event::{EventKind, LogLevel};

    tracing::info!("running startup recovery checks");

    // 1. Kill orphaned claude processes.
    let killed = kill_orphaned_claude_processes();
    if !killed.is_empty() {
        let msg = format!(
            "startup recovery: killed {} orphaned claude process(es) (PIDs: {:?})",
            killed.len(),
            killed
        );
        tracing::warn!("{msg}");
        event_bus.emit(EventKind::EngineLog {
            level: LogLevel::Warn,
            message: msg,
        });
    }

    // 2. Scan and clean orphaned worktrees.
    let repo_paths: Vec<PathBuf> = repos_config.repo.iter().map(|r| r.path.clone()).collect();
    let cleaned = cleanup_orphaned_worktrees(worktrees_dir, &repo_paths);
    if cleaned > 0 {
        let msg = format!(
            "startup recovery: removed {cleaned} orphaned worktree(s) from {}",
            worktrees_dir.display()
        );
        tracing::warn!("{msg}");
        event_bus.emit(EventKind::EngineLog {
            level: LogLevel::Warn,
            message: msg,
        });
    }

    // 3. Check all managed repos for uncommitted changes.
    for repo in &repos_config.repo {
        if let Some(dirty_detail) = check_repo_dirty(&repo.path) {
            let trimmed: String = dirty_detail.lines().take(10).collect::<Vec<_>>().join(", ");
            tracing::warn!(
                repo = %repo.name,
                path = %repo.path.display(),
                files = trimmed,
                "repo has uncommitted changes — agent work may have leaked from a previous run"
            );
            event_bus.emit(EventKind::EngineLog {
                level: LogLevel::Warn,
                message: format!(
                    "startup recovery: repo '{}' has uncommitted changes: {}",
                    repo.name, trimmed
                ),
            });
        }
    }

    // 4. Recover stuck tasks (already existed, now integrated into this flow).
    recover_stuck_tasks(db, event_bus)?;

    // 5. Clean up stale thrum-sysprompt temp files.
    cleanup_stale_sysprompt_files();

    tracing::info!("startup recovery checks complete");
    Ok(())
}

/// Recover tasks stuck in transient states from a previous engine run.
///
/// On engine startup, any tasks in "claimed", "implementing", or "integrating"
/// state are orphaned (their agent is no longer running). This function resets
/// them to a re-dispatchable state so they don't stay stuck forever.
pub fn recover_stuck_tasks(
    db: &redb::Database,
    event_bus: &crate::event_bus::EventBus,
) -> Result<()> {
    use thrum_core::event::EventKind;
    use thrum_core::task::TaskStatus;
    use thrum_db::task_store::TaskStore;

    let task_store = TaskStore::new(db);
    let all_tasks = task_store.list(None, None)?;
    let mut recovered = 0;

    for mut task in all_tasks {
        let reset_to = match &task.status {
            TaskStatus::Claimed { .. } | TaskStatus::Implementing { .. } => {
                // Agent was working on this but the engine stopped.
                // Reset to Pending so it gets re-dispatched.
                Some(TaskStatus::Pending)
            }
            TaskStatus::Integrating => {
                // Post-approval integration was in progress.
                // Reset to Approved so it re-enters the integration path.
                Some(TaskStatus::Approved)
            }
            TaskStatus::Reviewing { .. } => {
                // Review was in progress — implementation is done, just re-run review.
                // Reset to Pending to run the full pipeline again (safe, gates will catch issues).
                Some(TaskStatus::Pending)
            }
            _ => None,
        };

        if let Some(new_status) = reset_to {
            let old_label = task.status.label().to_string();
            let new_label = new_status.label();
            tracing::warn!(
                task_id = %task.id,
                from = old_label,
                to = new_label,
                "recovering stuck task from previous engine run"
            );
            task.status = new_status;
            task.updated_at = chrono::Utc::now();
            task_store.update(&task)?;
            recovered += 1;

            event_bus.emit(EventKind::TaskStateChange {
                task_id: task.id.clone(),
                repo: task.repo.clone(),
                from: old_label,
                to: task.status.label().to_string(),
            });
        }
    }

    if recovered > 0 {
        tracing::info!(count = recovered, "recovered stuck tasks");
        event_bus.emit(EventKind::EngineLog {
            level: thrum_core::event::LogLevel::Info,
            message: format!("recovered {recovered} stuck tasks from previous run"),
        });
    }

    Ok(())
}

/// Clean up stale `thrum-sysprompt-*.md` temp files from previous runs.
fn cleanup_stale_sysprompt_files() {
    let tmp = std::env::temp_dir();
    let entries = match std::fs::read_dir(&tmp) {
        Ok(e) => e,
        Err(_) => return,
    };

    let my_pid = std::process::id();
    let mut cleaned = 0;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with("thrum-sysprompt-") && name_str.ends_with(".md") {
            // Extract PID from filename: thrum-sysprompt-{pid}.md
            let pid_str = name_str
                .strip_prefix("thrum-sysprompt-")
                .and_then(|s| s.strip_suffix(".md"));

            if let Some(pid_str) = pid_str
                && let Ok(pid) = pid_str.parse::<u32>()
            {
                // Don't delete our own temp file.
                if pid == my_pid {
                    continue;
                }
                // Delete if the owning process is no longer alive.
                if !is_process_alive(pid) {
                    let _ = std::fs::remove_file(entry.path());
                    cleaned += 1;
                }
            }
        }
    }

    if cleaned > 0 {
        tracing::info!(
            count = cleaned,
            "cleaned up stale thrum-sysprompt temp files"
        );
    }
}

// ─── Shutdown Cleanup ───────────────────────────────────────────────────────

/// Run all shutdown cleanup actions.
///
/// Called after the dispatch loop exits (either from Ctrl+C/SIGTERM or
/// natural completion). Ensures no orphaned state is left behind.
pub async fn run_shutdown_cleanup(
    db: &redb::Database,
    event_bus: &crate::event_bus::EventBus,
    process_tracker: &ProcessTracker,
    worktrees_dir: &Path,
    repos_config: &thrum_core::repo::ReposConfig,
    grace_period: std::time::Duration,
) {
    use thrum_core::event::{EventKind, LogLevel};

    tracing::info!("running shutdown cleanup");

    // 1. Kill all tracked agent processes.
    process_tracker.kill_all(grace_period).await;

    // 2. Reset any in-flight tasks back to dispatchable states.
    match reset_inflight_tasks(db) {
        Ok(count) => {
            if count > 0 {
                let msg = format!("shutdown: reset {count} in-flight task(s) to pending");
                tracing::info!("{msg}");
                event_bus.emit(EventKind::EngineLog {
                    level: LogLevel::Info,
                    message: msg,
                });
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "failed to reset in-flight tasks during shutdown");
        }
    }

    // 3. Clean up worktrees.
    let repo_paths: Vec<PathBuf> = repos_config.repo.iter().map(|r| r.path.clone()).collect();
    let cleaned = cleanup_orphaned_worktrees(worktrees_dir, &repo_paths);
    if cleaned > 0 {
        tracing::info!(count = cleaned, "shutdown: cleaned up worktrees");
    }

    // 4. Check repos for leaked modifications.
    for repo in &repos_config.repo {
        if let Some(dirty_detail) = check_repo_dirty(&repo.path) {
            let trimmed: String = dirty_detail.lines().take(10).collect::<Vec<_>>().join(", ");
            tracing::warn!(
                repo = %repo.name,
                files = trimmed,
                "shutdown: repo has unexpected modifications (may need manual cleanup)"
            );
            event_bus.emit(EventKind::EngineLog {
                level: LogLevel::Warn,
                message: format!(
                    "shutdown: repo '{}' has modifications: {}",
                    repo.name, trimmed
                ),
            });
        }
    }

    // 5. Clean up sysprompt temp files from this run.
    let tmp = std::env::temp_dir();
    let my_pid = std::process::id();
    let my_sysprompt = tmp.join(format!("thrum-sysprompt-{my_pid}.md"));
    if my_sysprompt.exists() {
        let _ = std::fs::remove_file(&my_sysprompt);
    }

    tracing::info!("shutdown cleanup complete");
    event_bus.emit(EventKind::EngineLog {
        level: LogLevel::Info,
        message: "shutdown cleanup complete".into(),
    });
}

/// Reset in-flight tasks (Claimed/Implementing/Integrating) back to
/// dispatchable states during shutdown.
fn reset_inflight_tasks(db: &redb::Database) -> Result<usize> {
    use thrum_core::task::TaskStatus;
    use thrum_db::task_store::TaskStore;

    let task_store = TaskStore::new(db);
    let all_tasks = task_store.list(None, None)?;
    let mut reset_count = 0;

    for mut task in all_tasks {
        let reset_to = match &task.status {
            TaskStatus::Claimed { .. } | TaskStatus::Implementing { .. } => {
                Some(TaskStatus::Pending)
            }
            TaskStatus::Integrating => Some(TaskStatus::Approved),
            TaskStatus::Reviewing { .. } => Some(TaskStatus::Pending),
            _ => None,
        };

        if let Some(new_status) = reset_to {
            tracing::info!(
                task_id = %task.id,
                from = task.status.label(),
                to = new_status.label(),
                "shutdown: resetting in-flight task"
            );
            task.status = new_status;
            task.updated_at = chrono::Utc::now();
            task_store.update(&task)?;
            reset_count += 1;
        }
    }

    Ok(reset_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_tracker_new_is_empty() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let tracker = ProcessTracker::new();
        let pids = rt.block_on(tracker.tracked_pids());
        assert!(pids.is_empty());
    }

    #[tokio::test]
    async fn process_tracker_register_and_unregister() {
        let tracker = ProcessTracker::new();
        tracker.register(12345).await;
        tracker.register(67890).await;
        assert_eq!(tracker.tracked_pids().await.len(), 2);

        tracker.unregister(12345).await;
        let pids = tracker.tracked_pids().await;
        assert_eq!(pids.len(), 1);
        assert!(pids.contains(&67890));
    }

    #[cfg(unix)]
    #[test]
    fn is_process_alive_current_process() {
        // Our own PID should be alive.
        assert!(is_process_alive(std::process::id()));
    }

    #[cfg(unix)]
    #[test]
    fn is_process_alive_nonexistent() {
        // PID 99999999 almost certainly doesn't exist.
        assert!(!is_process_alive(99_999_999));
    }

    #[test]
    fn kill_orphaned_processes_does_not_panic() {
        // Should succeed without panicking, even if no orphans exist.
        let killed = kill_orphaned_claude_processes();
        // We can't assert much — just that it didn't crash.
        let _ = killed;
    }

    #[test]
    fn check_repo_dirty_nonexistent_path() {
        // Should return None (logs a warning) for a path that doesn't exist.
        let result = check_repo_dirty(Path::new("/nonexistent/repo"));
        assert!(result.is_none());
    }

    #[test]
    fn cleanup_orphaned_worktrees_nonexistent_dir() {
        let cleaned = cleanup_orphaned_worktrees(Path::new("/nonexistent/worktrees"), &[]);
        assert_eq!(cleaned, 0);
    }

    #[test]
    fn cleanup_stale_sysprompt_does_not_panic() {
        cleanup_stale_sysprompt_files();
    }
}
