//! Git worktree lifecycle management.
//!
//! When `per_repo_limit > 1`, each agent gets its own worktree so that multiple
//! agents can work concurrently on the same repository without git index
//! conflicts. The worktree is automatically cleaned up when dropped.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Manages a git worktree for an isolated agent workspace.
pub struct Worktree {
    /// Path to the created worktree directory.
    pub path: PathBuf,
    /// Path to the main repository.
    repo_path: PathBuf,
}

impl Worktree {
    /// Create a new worktree for the given branch.
    ///
    /// Runs `git worktree add <base_dir>/<branch_slug> <branch>`.
    /// If a stale worktree already exists at the target path, it is
    /// cleaned up automatically before re-creating.
    pub fn create(repo_path: &Path, branch: &str, base_dir: &Path) -> Result<Self> {
        let slug: String = branch
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let worktree_path = base_dir.join(&slug);

        std::fs::create_dir_all(base_dir).context("failed to create worktree base directory")?;

        // If a stale worktree exists from a previous crash, clean it up first.
        if worktree_path.exists() {
            tracing::warn!(
                worktree = %worktree_path.display(),
                branch,
                "stale worktree directory found — cleaning up before re-creating"
            );
            // Try git worktree remove first (handles git metadata cleanly).
            let _ = Command::new("git")
                .args([
                    "worktree",
                    "remove",
                    "--force",
                    worktree_path.to_str().unwrap(),
                ])
                .current_dir(repo_path)
                .env_remove("GIT_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_WORK_TREE")
                .output();

            // Prune any dangling worktree metadata.
            let _ = Command::new("git")
                .args(["worktree", "prune"])
                .current_dir(repo_path)
                .env_remove("GIT_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_WORK_TREE")
                .output();

            // If the directory still exists (broken state), force-remove it.
            if worktree_path.exists() {
                std::fs::remove_dir_all(&worktree_path)
                    .context("failed to remove stale worktree directory")?;
                tracing::info!(
                    worktree = %worktree_path.display(),
                    "force-removed stale worktree directory"
                );
            }
        }

        let output = Command::new("git")
            .args([
                "worktree",
                "add",
                "--force",
                worktree_path.to_str().unwrap(),
                branch,
            ])
            .current_dir(repo_path)
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .output()
            .context("failed to run git worktree add")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("git worktree add failed: {stderr}");
        }

        tracing::info!(
            worktree = %worktree_path.display(),
            branch,
            "created git worktree"
        );

        // Install a pre-commit hook that runs cargo fmt + clippy.
        // This catches formatting and lint errors at commit time instead of
        // wasting a full gate cycle to discover them.
        install_precommit_hook(&worktree_path);

        Ok(Self {
            path: worktree_path,
            repo_path: repo_path.to_path_buf(),
        })
    }

    /// Remove the worktree.
    pub fn cleanup(&self) -> Result<()> {
        let output = Command::new("git")
            .args(["worktree", "remove", "--force", self.path.to_str().unwrap()])
            .current_dir(&self.repo_path)
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .output()
            .context("failed to run git worktree remove")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!(worktree = %self.path.display(), "worktree removal failed: {stderr}");
        } else {
            tracing::info!(worktree = %self.path.display(), "removed git worktree");
        }

        Ok(())
    }
}

/// Install a pre-commit hook in a worktree that runs cargo fmt --check and clippy.
///
/// In worktrees, hooks live in the worktree's gitdir (found via the `.git` file),
/// NOT in `.git/hooks/`. This ensures agents get immediate feedback on fmt/clippy
/// failures at commit time rather than discovering them after a full gate cycle.
fn install_precommit_hook(worktree_path: &Path) {
    let hook_script = r#"#!/bin/sh
# Pre-commit hook installed by thrum — catches fmt/clippy before gate checks.
# Runs cargo fmt --check and cargo clippy to fail fast on obvious issues.

# cargo fmt --check
if ! cargo fmt -- --check >/dev/null 2>&1; then
    echo "pre-commit: cargo fmt --check failed. Run 'cargo fmt' to fix." >&2
    exit 1
fi

# cargo clippy
if ! cargo clippy --workspace --tests -- -D warnings 2>/dev/null; then
    echo "pre-commit: cargo clippy failed. Fix warnings before committing." >&2
    exit 1
fi
"#;

    // In a worktree, `.git` is a file containing `gitdir: /path/to/.git/worktrees/<name>`.
    // Hooks go in that gitdir's `hooks/` subdirectory.
    let git_file = worktree_path.join(".git");
    let hooks_dir = if git_file.is_file() {
        std::fs::read_to_string(&git_file).ok().and_then(|content| {
            content
                .strip_prefix("gitdir: ")
                .map(|p| PathBuf::from(p.trim()).join("hooks"))
        })
    } else if git_file.is_dir() {
        Some(git_file.join("hooks"))
    } else {
        None
    };

    if let Some(hooks_dir) = hooks_dir {
        if let Err(e) = std::fs::create_dir_all(&hooks_dir) {
            tracing::warn!(error = %e, "failed to create hooks dir for pre-commit hook");
            return;
        }
        let hook_path = hooks_dir.join("pre-commit");
        match std::fs::write(&hook_path, hook_script) {
            Ok(()) => {
                // Make executable
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &hook_path,
                        std::fs::Permissions::from_mode(0o755),
                    );
                }
                tracing::info!(
                    hook = %hook_path.display(),
                    "installed pre-commit hook (fmt + clippy)"
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to write pre-commit hook");
            }
        }
    }
}

impl Drop for Worktree {
    fn drop(&mut self) {
        if self.path.exists()
            && let Err(e) = self.cleanup()
        {
            tracing::warn!(error = %e, "best-effort worktree cleanup failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Create a temporary git repo for testing.
    ///
    /// Strips environment variables that may leak from the outer repo
    /// (e.g. `GIT_DIR`, `GIT_INDEX_FILE`) so the fresh repo is fully
    /// isolated.
    fn git_in(dir: &std::path::Path, args: &[&str]) {
        Command::new("git")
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
        // Create an initial commit so HEAD exists
        git_in(p, &["commit", "--allow-empty", "-m", "initial"]);
        // Create a branch to attach the worktree to
        git_in(p, &["branch", "test-branch"]);
        dir
    }

    #[test]
    fn create_and_cleanup_worktree() {
        let repo_dir = init_test_repo();
        let base = tempfile::tempdir().unwrap();

        let wt = Worktree::create(repo_dir.path(), "test-branch", base.path()).unwrap();
        assert!(
            wt.path.exists(),
            "worktree directory should exist after create"
        );
        assert!(
            wt.path.join(".git").exists(),
            "worktree should have a .git file/dir"
        );

        let path = wt.path.clone();
        wt.cleanup().unwrap();
        assert!(
            !path.exists(),
            "worktree directory should be removed after cleanup"
        );
    }

    #[test]
    fn drop_cleans_up_worktree() {
        let repo_dir = init_test_repo();
        let base = tempfile::tempdir().unwrap();

        let wt = Worktree::create(repo_dir.path(), "test-branch", base.path()).unwrap();
        let path = wt.path.clone();
        assert!(path.exists());

        drop(wt);
        assert!(!path.exists(), "drop should auto-cleanup the worktree");
    }

    #[test]
    fn branch_slug_normalizes_special_chars() {
        let slug: String = "auto/TASK-42/foo/bar"
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        assert_eq!(slug, "auto_TASK-42_foo_bar");
    }

    #[test]
    fn create_recovers_from_stale_worktree() {
        let repo_dir = init_test_repo();
        let base = tempfile::tempdir().unwrap();

        // Create a worktree then simulate a crash by leaking it (no cleanup).
        let wt = Worktree::create(repo_dir.path(), "test-branch", base.path()).unwrap();
        let path = wt.path.clone();
        assert!(path.exists());
        // Leak the worktree without cleanup — simulates engine crash.
        std::mem::forget(wt);

        // Creating the same worktree again should succeed (auto-cleans stale).
        let wt2 = Worktree::create(repo_dir.path(), "test-branch", base.path()).unwrap();
        assert!(wt2.path.exists());
        assert_eq!(wt2.path, path);
    }
}
