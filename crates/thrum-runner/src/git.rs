use anyhow::{Context, Result};
use git2::{BranchType, MergeOptions, Repository, Signature};
use std::path::Path;
use std::time::SystemTime;

/// Git operations on a repository using libgit2.
pub struct GitRepo {
    repo: Repository,
}

impl GitRepo {
    /// Open an existing repository.
    pub fn open(path: &Path) -> Result<Self> {
        let repo = Repository::open(path)
            .context(format!("failed to open git repo at {}", path.display()))?;
        Ok(Self { repo })
    }

    /// Get the current branch name.
    pub fn current_branch(&self) -> Result<String> {
        let head = self.repo.head()?;
        let name = head
            .shorthand()
            .context("HEAD is not a named branch")?
            .to_string();
        Ok(name)
    }

    /// Get the HEAD commit SHA.
    pub fn head_sha(&self) -> Result<String> {
        let head = self.repo.head()?;
        let oid = head.target().context("HEAD has no target")?;
        Ok(oid.to_string())
    }

    /// Create a new branch from the current HEAD.
    pub fn create_branch(&self, name: &str) -> Result<()> {
        let head_commit = self.repo.head()?.peel_to_commit()?;
        // force=true: if the branch already exists (e.g. from a previous run
        // that was killed), reset it to current HEAD instead of failing.
        self.repo.branch(name, &head_commit, true)?;
        // Checkout the new branch
        let refname = format!("refs/heads/{name}");
        let obj = self.repo.revparse_single(&refname)?;
        self.repo.checkout_tree(&obj, None)?;
        self.repo.set_head(&refname)?;
        Ok(())
    }

    /// Create a branch ref without checking it out, or update it to HEAD if
    /// it already exists.
    ///
    /// Used when creating worktrees: the branch must exist as a ref but must
    /// NOT be checked out in the main working directory, otherwise
    /// `git worktree add` will fail with "already used by worktree".
    ///
    /// Uses `force=true` so that existing branches (e.g. from a previous run)
    /// are updated to the current HEAD instead of silently keeping a stale
    /// commit pointer.
    pub fn create_branch_detached(&self, name: &str) -> Result<()> {
        let head_commit = self.repo.head()?.peel_to_commit()?;
        self.repo.branch(name, &head_commit, true)?;
        Ok(())
    }

    /// Checkout an existing branch.
    pub fn checkout(&self, branch: &str) -> Result<()> {
        let refname = format!("refs/heads/{branch}");
        let obj = self.repo.revparse_single(&refname)?;
        self.repo.checkout_tree(&obj, None)?;
        self.repo.set_head(&refname)?;
        Ok(())
    }

    /// Check if the working directory is clean.
    pub fn is_clean(&self) -> Result<bool> {
        let statuses = self.repo.statuses(None)?;
        Ok(statuses.is_empty())
    }

    /// Check if HEAD has any commits beyond the default branch (main/master).
    pub fn has_commits_beyond_main(&self) -> Result<bool> {
        let main = self.default_branch()?;
        let main_ref = format!("refs/heads/{main}");
        let main_oid = self.repo.revparse_single(&main_ref)?.id();
        let head_oid = self.repo.head()?.target().context("HEAD has no target")?;
        if main_oid == head_oid {
            return Ok(false);
        }
        let mut revwalk = self.repo.revwalk()?;
        revwalk.push(head_oid)?;
        revwalk.hide(main_oid)?;
        Ok(revwalk.next().is_some())
    }

    /// Check if a named branch has any commits beyond the default branch.
    pub fn branch_has_commits_beyond_main(&self, branch: &str) -> Result<bool> {
        let main = self.default_branch()?;
        let main_ref = format!("refs/heads/{main}");
        let branch_ref = format!("refs/heads/{branch}");
        let main_oid = self.repo.revparse_single(&main_ref)?.id();
        let branch_oid = self.repo.revparse_single(&branch_ref)?.id();
        if main_oid == branch_oid {
            return Ok(false);
        }
        let mut revwalk = self.repo.revwalk()?;
        revwalk.push(branch_oid)?;
        revwalk.hide(main_oid)?;
        Ok(revwalk.next().is_some())
    }

    /// Get list of files changed on a branch relative to the default branch.
    pub fn changed_files_on_branch(&self, _branch: &str) -> Result<Vec<String>> {
        let main = self.default_branch()?;
        let main_ref = format!("refs/heads/{main}");
        let main_commit = self.repo.revparse_single(&main_ref)?.peel_to_commit()?;
        let head_commit = self.repo.head()?.peel_to_commit()?;

        let main_tree = main_commit.tree()?;
        let head_tree = head_commit.tree()?;

        let diff = self
            .repo
            .diff_tree_to_tree(Some(&main_tree), Some(&head_tree), None)?;

        let mut files = Vec::new();
        for delta in diff.deltas() {
            if let Some(path) = delta.new_file().path() {
                files.push(path.display().to_string());
            }
        }
        Ok(files)
    }

    /// Get a diff summary between the default branch and HEAD.
    pub fn diff_summary(&self) -> Result<String> {
        let main = self.default_branch()?;
        let main_ref = format!("refs/heads/{main}");
        let main_commit = self.repo.revparse_single(&main_ref)?.peel_to_commit()?;
        let head_commit = self.repo.head()?.peel_to_commit()?;

        let main_tree = main_commit.tree()?;
        let head_tree = head_commit.tree()?;

        let diff = self
            .repo
            .diff_tree_to_tree(Some(&main_tree), Some(&head_tree), None)?;

        let stats = diff.stats()?;
        Ok(format!(
            "{} files changed, {} insertions(+), {} deletions(-)",
            stats.files_changed(),
            stats.insertions(),
            stats.deletions()
        ))
    }

    /// Get a diff summary between the default branch and a named branch.
    ///
    /// Unlike `diff_summary()` (which compares main vs HEAD), this compares
    /// main vs a specific branch — essential when the git repo is opened
    /// on the main worktree but we want stats for a task branch.
    pub fn diff_summary_for_branch(&self, branch: &str) -> Result<String> {
        let main = self.default_branch()?;
        let main_ref = format!("refs/heads/{main}");
        let branch_ref = format!("refs/heads/{branch}");

        let main_commit = self
            .repo
            .revparse_single(&main_ref)?
            .peel_to_commit()
            .context(format!("failed to resolve default branch '{main}'"))?;
        let branch_commit = self
            .repo
            .revparse_single(&branch_ref)?
            .peel_to_commit()
            .context(format!("failed to resolve branch '{branch}'"))?;

        let main_tree = main_commit.tree()?;
        let branch_tree = branch_commit.tree()?;

        let diff = self
            .repo
            .diff_tree_to_tree(Some(&main_tree), Some(&branch_tree), None)?;

        let stats = diff.stats()?;
        Ok(format!(
            "{} files changed, {} insertions(+), {} deletions(-)",
            stats.files_changed(),
            stats.insertions(),
            stats.deletions()
        ))
    }

    /// Get the full unified diff (patch) between the default branch and a named branch.
    ///
    /// Returns the diff as plain text in unified diff format, suitable for
    /// display in code review tools. Does not require checking out the branch.
    pub fn diff_patch_for_branch(&self, branch: &str) -> Result<String> {
        let main = self.default_branch()?;
        let main_ref = format!("refs/heads/{main}");
        let branch_ref = format!("refs/heads/{branch}");

        let main_commit = self
            .repo
            .revparse_single(&main_ref)?
            .peel_to_commit()
            .context(format!("failed to resolve default branch '{main}'"))?;
        let branch_commit = self
            .repo
            .revparse_single(&branch_ref)?
            .peel_to_commit()
            .context(format!("failed to resolve branch '{branch}'"))?;

        let main_tree = main_commit.tree()?;
        let branch_tree = branch_commit.tree()?;

        let diff = self
            .repo
            .diff_tree_to_tree(Some(&main_tree), Some(&branch_tree), None)?;

        let mut patch = String::new();
        diff.print(git2::DiffFormat::Patch, |_delta, _hunk, line| {
            let origin = line.origin();
            // Prefix context/add/remove lines with their origin character
            if origin == '+' || origin == '-' || origin == ' ' {
                patch.push(origin);
            }
            if let Ok(content) = std::str::from_utf8(line.content()) {
                patch.push_str(content);
            }
            true
        })?;

        Ok(patch)
    }

    /// Merge the named branch into the default branch.
    pub fn merge_branch_to_main(&self, branch: &str) -> Result<String> {
        let main = self.default_branch()?;

        // Get the commit to merge
        let branch_ref = format!("refs/heads/{branch}");
        let branch_commit = self.repo.revparse_single(&branch_ref)?.peel_to_commit()?;
        let annotated = self.repo.find_annotated_commit(branch_commit.id())?;

        // Checkout main
        self.checkout(&main)?;

        // Merge
        self.repo
            .merge(&[&annotated], Some(&mut MergeOptions::new()), None)?;

        // Commit the merge
        let sig = self.signature()?;
        let head_commit = self.repo.head()?.peel_to_commit()?;
        let tree_id = self.repo.index()?.write_tree()?;
        let tree = self.repo.find_tree(tree_id)?;

        let merge_msg = format!("Merge branch '{branch}' into {main}");
        let oid = self.repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            &merge_msg,
            &tree,
            &[&head_commit, &branch_commit],
        )?;

        // Cleanup merge state
        self.repo.cleanup_state()?;

        Ok(oid.to_string())
    }

    /// Create a git worktree for the given branch, returning an isolated
    /// working directory. The worktree is placed under `base_dir/<branch_slug>`.
    ///
    /// The returned [`Worktree`](crate::worktree::Worktree) auto-cleans on drop.
    pub fn create_worktree(
        &self,
        branch: &str,
        base_dir: &Path,
    ) -> Result<crate::worktree::Worktree> {
        // workdir() returns None when core.bare=true (e.g. Claude Code worktrees
        // set this flag). Fall back to repo path minus the .git suffix.
        let repo_path = self.repo.workdir().unwrap_or_else(|| {
            let p = self.repo.path();
            // .git/ dir → parent is the working directory
            p.parent().unwrap_or(p)
        });
        crate::worktree::Worktree::create(repo_path, branch, base_dir)
    }

    /// Salvage uncommitted changes by staging and committing them as WIP.
    ///
    /// Returns `Ok(true)` if a WIP commit was created, `Ok(false)` if the
    /// worktree was clean (nothing to salvage). Errors are non-fatal — the
    /// caller should log and continue.
    ///
    /// This is used to preserve partial agent work when an invocation times
    /// out or fails before the agent can commit. The WIP commit stays on
    /// the branch so the next retry has the partial progress.
    pub fn salvage_uncommitted(&self, message: &str) -> Result<bool> {
        // Remove stale index.lock left by killed agent processes.
        if let Some(workdir) = self.repo.workdir() {
            let lock = workdir.join(".git/index.lock");
            if lock.exists() {
                tracing::warn!(path = %lock.display(), "removing stale index.lock");
                let _ = std::fs::remove_file(&lock);
            }
        }

        // Check if there's anything to salvage.
        let statuses = self.repo.statuses(None)?;
        if statuses.is_empty() {
            return Ok(false);
        }

        // Stage all changes (respects .gitignore).
        let mut index = self.repo.index()?;
        index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)?;
        index.write()?;
        let tree_oid = index.write_tree()?;
        let tree = self.repo.find_tree(tree_oid)?;

        // Commit.
        let sig = self.signature()?;
        let head = self.repo.head()?.peel_to_commit()?;
        self.repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &[&head])?;

        Ok(true)
    }

    /// Detect the default branch (main or master).
    fn default_branch(&self) -> Result<String> {
        // Check local branches first
        for name in &["main", "master"] {
            if self.repo.find_branch(name, BranchType::Local).is_ok() {
                return Ok(name.to_string());
            }
        }
        // In worktrees, local branch lookup can fail. Check refs directly.
        for name in &["main", "master"] {
            let refname = format!("refs/heads/{name}");
            if self.repo.revparse_single(&refname).is_ok() {
                return Ok(name.to_string());
            }
        }
        anyhow::bail!("no default branch found (tried main, master)")
    }

    /// Get or create a signature for commits.
    fn signature(&self) -> Result<Signature<'_>> {
        self.repo
            .signature()
            .or_else(|_| Signature::now("automator", "automator@pulseengine.dev"))
            .context("failed to create git signature")
    }
}

/// Filesystem-level check for recently modified source files in a worktree.
///
/// This is a git-independent fallback used when both `is_clean()` and
/// `has_commits_beyond_main()` report no changes. If the git index is stale
/// or corrupted (e.g. due to lock contention between concurrent agents), this
/// catches the case where real files were modified on disk.
///
/// Checks for common source file extensions modified within the last 24 hours.
/// Returns `true` if any modified source files are found, `false` otherwise.
/// Never errors — returns `false` on any I/O failure.
pub fn has_modified_source_files(work_dir: &Path) -> bool {
    let cutoff = match SystemTime::now().checked_sub(std::time::Duration::from_secs(24 * 3600)) {
        Some(t) => t,
        None => return false,
    };

    // Source extensions we care about — if any of these were recently touched,
    // the agent likely did real work.
    let source_extensions: &[&str] = &[
        "rs", "toml", "md", "json", "yaml", "yml", "ts", "tsx", "js", "jsx", "py", "go", "c",
        "cpp", "h", "hpp", "java", "kt", "swift", "sh", "css", "html", "sql", "lock",
    ];

    walk_for_recent_sources(work_dir, &cutoff, source_extensions, 0)
}

/// Recursively walk directories looking for recently modified source files.
/// Limits recursion depth to avoid traversing deeply nested node_modules etc.
fn walk_for_recent_sources(
    dir: &Path,
    cutoff: &SystemTime,
    extensions: &[&str],
    depth: usize,
) -> bool {
    const MAX_DEPTH: usize = 8;
    if depth > MAX_DEPTH {
        return false;
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return false,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // Skip hidden dirs and common noise directories
        if name_str.starts_with('.')
            || name_str == "target"
            || name_str == "node_modules"
            || name_str == "__pycache__"
        {
            continue;
        }

        if path.is_dir() {
            if walk_for_recent_sources(&path, cutoff, extensions, depth + 1) {
                return true;
            }
        } else if path.is_file() {
            // Check extension
            let ext_match = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| extensions.contains(&ext));
            if !ext_match {
                continue;
            }
            // Check mtime
            if let Ok(meta) = path.metadata()
                && let Ok(mtime) = meta.modified()
                && mtime > *cutoff
            {
                tracing::debug!(
                    path = %path.display(),
                    "found recently modified source file"
                );
                return true;
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a temporary git repo with an initial commit.
    ///
    /// Strips environment variables that may leak from the outer repo
    /// (e.g. `GIT_DIR`, `GIT_INDEX_FILE`) so the fresh repo is fully
    /// isolated.
    fn git_in(dir: &Path, args: &[&str]) {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
    }

    fn init_test_repo() -> (tempfile::TempDir, GitRepo) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git_in(p, &["init", "-b", "main"]);
        git_in(p, &["config", "user.email", "test@test.com"]);
        git_in(p, &["config", "user.name", "Test"]);
        git_in(p, &["config", "commit.gpgsign", "false"]);
        git_in(p, &["commit", "--allow-empty", "-m", "initial"]);
        let git = GitRepo::open(p).unwrap();
        (dir, git)
    }

    #[test]
    fn create_worktree_via_git_repo() {
        let (repo_dir, git) = init_test_repo();
        let _ = repo_dir; // keep alive

        // Create a branch first
        git.create_branch("feature-wt").unwrap();
        // Switch back to main so the branch is available
        git.checkout("main").unwrap();

        let base = tempfile::tempdir().unwrap();
        let wt = git.create_worktree("feature-wt", base.path()).unwrap();

        assert!(wt.path.exists());
        assert!(wt.path.join(".git").exists());

        // Cleanup is automatic via Drop
        let path = wt.path.clone();
        drop(wt);
        assert!(!path.exists());
    }

    #[test]
    fn create_branch_and_get_sha() {
        let (_dir, git) = init_test_repo();
        let sha = git.head_sha().unwrap();
        assert!(!sha.is_empty());

        git.create_branch("test-branch").unwrap();
        let branch = git.current_branch().unwrap();
        assert_eq!(branch, "test-branch");
    }

    #[test]
    fn salvage_uncommitted_creates_wip_commit() {
        let (dir, git) = init_test_repo();
        let initial_sha = git.head_sha().unwrap();

        // Write an uncommitted file
        std::fs::write(dir.path().join("partial.rs"), "fn wip() {}").unwrap();
        assert!(!git.is_clean().unwrap());

        // Salvage it
        let committed = git.salvage_uncommitted("WIP: timed out").unwrap();
        assert!(committed);

        // Worktree should now be clean
        assert!(git.is_clean().unwrap());

        // HEAD should have moved
        let new_sha = git.head_sha().unwrap();
        assert_ne!(initial_sha, new_sha);
    }

    #[test]
    fn salvage_uncommitted_noop_on_clean_worktree() {
        let (_dir, git) = init_test_repo();
        let committed = git.salvage_uncommitted("WIP: nothing here").unwrap();
        assert!(!committed);
    }

    #[test]
    fn salvage_uncommitted_removes_stale_index_lock() {
        let (dir, git) = init_test_repo();
        let lock_path = dir.path().join(".git/index.lock");
        std::fs::write(&lock_path, "stale").unwrap();
        assert!(lock_path.exists());

        // Write a file so there's something to commit
        std::fs::write(dir.path().join("file.txt"), "content").unwrap();

        let committed = git.salvage_uncommitted("WIP: after lock cleanup").unwrap();
        assert!(committed);
        assert!(!lock_path.exists());
    }

    #[test]
    fn create_branch_detached_updates_existing_branch_to_head() {
        let (dir, git) = init_test_repo();

        // Create a detached branch at the initial commit.
        git.create_branch_detached("feature-x").unwrap();
        let initial_sha = git.head_sha().unwrap();

        // Advance HEAD with a new commit on main.
        std::fs::write(dir.path().join("new.txt"), "content").unwrap();
        git_in(dir.path(), &["add", "."]);
        git_in(dir.path(), &["commit", "-m", "second"]);
        let advanced_sha = git.head_sha().unwrap();
        assert_ne!(initial_sha, advanced_sha);

        // Calling create_branch_detached again must update the branch to the
        // new HEAD, not leave it pointing at the old commit.
        git.create_branch_detached("feature-x").unwrap();

        let branch = git
            .repo
            .find_branch("feature-x", BranchType::Local)
            .unwrap();
        let branch_sha = branch.get().target().unwrap().to_string();
        assert_eq!(branch_sha, advanced_sha);
    }

    #[test]
    fn has_modified_source_files_detects_recent_source_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();

        // Empty directory — no source files
        assert!(!super::has_modified_source_files(p));

        // Write a non-source file — should not match
        std::fs::write(p.join("readme.txt"), "hello").unwrap();
        assert!(!super::has_modified_source_files(p));

        // Write a source file — should match (mtime is now)
        std::fs::write(p.join("lib.rs"), "fn main() {}").unwrap();
        assert!(super::has_modified_source_files(p));
    }

    #[test]
    fn has_modified_source_files_ignores_hidden_and_target_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();

        // Create a source file inside .git/ — should be ignored
        std::fs::create_dir_all(p.join(".git")).unwrap();
        std::fs::write(p.join(".git/config.rs"), "fn git() {}").unwrap();
        assert!(!super::has_modified_source_files(p));

        // Create a source file inside target/ — should be ignored
        std::fs::create_dir_all(p.join("target")).unwrap();
        std::fs::write(p.join("target/build.rs"), "fn build() {}").unwrap();
        assert!(!super::has_modified_source_files(p));
    }

    #[test]
    fn has_modified_source_files_detects_nested_source_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();

        // Create a nested source file
        std::fs::create_dir_all(p.join("src/core")).unwrap();
        std::fs::write(p.join("src/core/main.rs"), "fn main() {}").unwrap();
        assert!(super::has_modified_source_files(p));
    }

    #[test]
    fn has_modified_source_files_nonexistent_dir() {
        // Non-existent directory — should return false, not panic
        let p = Path::new("/nonexistent/path/that/does/not/exist");
        assert!(!super::has_modified_source_files(p));
    }
}
