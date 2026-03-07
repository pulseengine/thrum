use crate::sync::SyncConfig;
use crate::task::RepoName;
use crate::trust::TrustConfig;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Automotive Safety Integrity Level (ISO 26262).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AsilLevel {
    Qm,
    AsilA,
    AsilB,
    AsilC,
    AsilD,
}

impl std::fmt::Display for AsilLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AsilLevel::Qm => write!(f, "QM"),
            AsilLevel::AsilA => write!(f, "ASIL A"),
            AsilLevel::AsilB => write!(f, "ASIL B"),
            AsilLevel::AsilC => write!(f, "ASIL C"),
            AsilLevel::AsilD => write!(f, "ASIL D"),
        }
    }
}

/// Which gate checks to run for a repository.
///
/// Defaults to `["cargo_fmt", "cargo_clippy", "cargo_test"]` — the original
/// minimum viable harness. Repos can opt in to additional checks:
/// - `cargo_audit`: scan for known vulnerabilities (CVSS >= 7.0 fails gate)
/// - `cargo_deny`: license policy, banned crates, duplicate detection
/// - `cargo_mutants`: mutation testing on changed files (opt-in)
pub const DEFAULT_CHECKS: &[&str] = &["cargo_fmt", "cargo_clippy", "cargo_test"];

/// All recognised check names for validation.
pub const ALL_KNOWN_CHECKS: &[&str] = &[
    "cargo_fmt",
    "cargo_clippy",
    "cargo_test",
    "cargo_audit",
    "cargo_deny",
    "cargo_mutants",
];

/// Configuration for a managed repository.
#[derive(Debug, Clone, Deserialize)]
pub struct RepoConfig {
    pub name: RepoName,
    pub path: PathBuf,
    pub build_cmd: String,
    pub test_cmd: String,
    pub lint_cmd: String,
    pub fmt_cmd: String,
    /// Z3 verification command, if applicable.
    pub verify_cmd: Option<String>,
    /// Rocq/Coq proof build command, if applicable.
    pub proofs_cmd: Option<String>,
    /// Path to the repo's CLAUDE.md for agent prompt embedding.
    pub claude_md: Option<PathBuf>,
    /// Functional safety target for this tool.
    pub safety_target: Option<AsilLevel>,
    /// CI integration configuration (opt-in).
    #[serde(default)]
    pub ci: Option<CIConfig>,
    /// Which gate checks to run for Gate 1 (Quality).
    ///
    /// Defaults to `["cargo_fmt", "cargo_clippy", "cargo_test"]`.
    /// Add `"cargo_audit"`, `"cargo_deny"`, `"cargo_mutants"` to expand the harness.
    #[serde(default = "default_checks")]
    pub checks: Vec<String>,
    /// Configuration for cargo-mutants (mutation testing).
    /// Only used when `"cargo_mutants"` is in the `checks` list.
    #[serde(default)]
    pub mutants: Option<MutantsConfig>,
    /// Trust boundary configuration for file-level risk classification.
    #[serde(default)]
    pub trust: Option<TrustConfig>,
}

pub fn default_checks() -> Vec<String> {
    DEFAULT_CHECKS.iter().map(|s| (*s).to_string()).collect()
}

/// Configuration for cargo-mutants (mutation testing).
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct MutantsConfig {
    /// Only test mutations in files changed by the current task (default: true).
    #[serde(default = "default_changed_only")]
    pub changed_files_only: bool,
    /// Maximum mutation survival rate before the check warns (percentage, 0-100).
    /// Default: 20.0 (warn if > 20% of mutations survive).
    #[serde(default = "default_max_survival_rate")]
    pub max_survival_rate: f64,
    /// Extra arguments to pass to cargo-mutants.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Timeout per mutant in seconds (default: 60).
    #[serde(default = "default_mutant_timeout")]
    pub timeout_secs: u64,
}

fn default_changed_only() -> bool {
    true
}

fn default_max_survival_rate() -> f64 {
    20.0
}

fn default_mutant_timeout() -> u64 {
    60
}

impl Default for MutantsConfig {
    fn default() -> Self {
        Self {
            changed_files_only: default_changed_only(),
            max_survival_rate: default_max_survival_rate(),
            extra_args: Vec::new(),
            timeout_secs: default_mutant_timeout(),
        }
    }
}

/// CI integration configuration for a repository.
///
/// When present, the post-approval pipeline will push the branch,
/// create a PR, and poll CI status instead of merging locally.
#[derive(Debug, Clone, Deserialize)]
pub struct CIConfig {
    /// Whether CI integration is enabled.
    #[serde(default = "default_ci_enabled")]
    pub enabled: bool,
    /// Polling interval in seconds (default: 60).
    #[serde(default = "default_ci_poll_interval")]
    pub poll_interval_secs: u64,
    /// Maximum number of ci_fixer retries before escalating (default: 3).
    #[serde(default = "default_max_ci_retries")]
    pub max_ci_retries: u32,
    /// Whether to auto-merge on green CI (default: true).
    #[serde(default = "default_auto_merge")]
    pub auto_merge: bool,
    /// Merge strategy: "squash", "merge", "rebase" (default: "squash").
    #[serde(default = "default_merge_strategy")]
    pub merge_strategy: String,
    /// Remote sync configuration.
    #[serde(default)]
    pub sync: SyncConfig,
}

fn default_ci_enabled() -> bool {
    true
}

fn default_ci_poll_interval() -> u64 {
    60
}

fn default_max_ci_retries() -> u32 {
    3
}

fn default_auto_merge() -> bool {
    true
}

fn default_merge_strategy() -> String {
    "squash".into()
}

impl Default for CIConfig {
    fn default() -> Self {
        Self {
            enabled: default_ci_enabled(),
            poll_interval_secs: default_ci_poll_interval(),
            max_ci_retries: default_max_ci_retries(),
            auto_merge: default_auto_merge(),
            merge_strategy: default_merge_strategy(),
            sync: SyncConfig::default(),
        }
    }
}

impl RepoConfig {
    /// Return a clone with `path` overridden to `work_dir`.
    ///
    /// Used for worktree-based isolation: gate checks, AI requests, and git
    /// operations all derive their working directory from `repo_config.path`,
    /// so swapping it is sufficient to redirect everything into a worktree.
    pub fn with_work_dir(&self, work_dir: PathBuf) -> Self {
        let mut cloned = self.clone();
        cloned.path = work_dir;
        cloned
    }
}

/// Top-level repos configuration (parsed from repos.toml).
#[derive(Debug, Clone, Deserialize)]
pub struct ReposConfig {
    pub repo: Vec<RepoConfig>,
}

impl ReposConfig {
    /// Load from a TOML file.
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let config: ReposConfig = toml::from_str(&content)?;
        Ok(config)
    }

    /// Find config for a specific repo.
    pub fn get(&self, name: &RepoName) -> Option<&RepoConfig> {
        self.repo.iter().find(|r| &r.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_repo_config() -> RepoConfig {
        RepoConfig {
            name: RepoName::new("test"),
            path: PathBuf::from("/original/path"),
            build_cmd: "cargo build".into(),
            test_cmd: "cargo test".into(),
            lint_cmd: "cargo clippy".into(),
            fmt_cmd: "cargo fmt --check".into(),
            verify_cmd: None,
            proofs_cmd: None,
            claude_md: None,
            safety_target: None,
            ci: None,
            checks: default_checks(),
            mutants: None,
            trust: None,
        }
    }

    #[test]
    fn ci_config_includes_sync_defaults() {
        let ci = CIConfig::default();
        assert!(ci.sync.enabled);
        assert!(ci.sync.auto_rebase);
        assert!(ci.sync.dispatch_rebase_agent);
        assert_eq!(ci.sync.sync_strategy, crate::sync::SyncStrategy::Eager);
    }

    #[test]
    fn with_work_dir_overrides_path_only() {
        let config = test_repo_config();
        let overridden = config.with_work_dir(PathBuf::from("/worktree/path"));

        assert_eq!(overridden.path, PathBuf::from("/worktree/path"));
        // Everything else should be preserved
        assert_eq!(overridden.name, config.name);
        assert_eq!(overridden.build_cmd, config.build_cmd);
        assert_eq!(overridden.test_cmd, config.test_cmd);
        assert_eq!(overridden.lint_cmd, config.lint_cmd);
        assert_eq!(overridden.fmt_cmd, config.fmt_cmd);
    }

    #[test]
    fn ci_config_default_values() {
        let ci = CIConfig::default();
        assert!(ci.enabled, "CI should be enabled by default");
        assert_eq!(
            ci.poll_interval_secs, 60,
            "default poll interval should be 60s"
        );
        assert_eq!(ci.max_ci_retries, 3, "default max retries should be 3");
        assert!(ci.auto_merge, "auto_merge should be true by default");
        assert_eq!(
            ci.merge_strategy, "squash",
            "default merge strategy should be squash"
        );
    }

    #[test]
    fn ci_config_from_toml() {
        let toml_str = r#"
            enabled = true
            poll_interval_secs = 120
            max_ci_retries = 5
            auto_merge = false
            merge_strategy = "rebase"
        "#;
        let ci: CIConfig = toml::from_str(toml_str).unwrap();
        assert!(ci.enabled);
        assert_eq!(ci.poll_interval_secs, 120);
        assert_eq!(ci.max_ci_retries, 5);
        assert!(!ci.auto_merge);
        assert_eq!(ci.merge_strategy, "rebase");
    }

    #[test]
    fn ci_config_from_toml_with_defaults() {
        let toml_str = r#"
            poll_interval_secs = 30
        "#;
        let ci: CIConfig = toml::from_str(toml_str).unwrap();
        assert!(ci.enabled);
        assert_eq!(ci.poll_interval_secs, 30);
        assert_eq!(ci.max_ci_retries, 3);
        assert!(ci.auto_merge);
        assert_eq!(ci.merge_strategy, "squash");
    }

    #[test]
    fn repo_config_ci_opt_in() {
        let config = test_repo_config();
        let ci_enabled = config.ci.as_ref().is_some_and(|ci| ci.enabled);
        assert!(!ci_enabled, "CI should be opt-in (disabled when ci=None)");
    }

    #[test]
    fn repo_config_with_ci_enabled() {
        let mut config = test_repo_config();
        config.ci = Some(CIConfig::default());
        let ci_enabled = config.ci.as_ref().is_some_and(|ci| ci.enabled);
        assert!(
            ci_enabled,
            "CI should be enabled when section is present with defaults"
        );
    }

    #[test]
    fn repo_config_with_ci_disabled() {
        let mut config = test_repo_config();
        config.ci = Some(CIConfig {
            enabled: false,
            ..CIConfig::default()
        });
        let ci_enabled = config.ci.as_ref().is_some_and(|ci| ci.enabled);
        assert!(!ci_enabled, "CI should be disabled when enabled=false");
    }

    #[test]
    fn with_work_dir_preserves_ci_config() {
        let mut config = test_repo_config();
        config.ci = Some(CIConfig {
            poll_interval_secs: 30,
            max_ci_retries: 5,
            ..CIConfig::default()
        });
        let overridden = config.with_work_dir(PathBuf::from("/worktree"));
        assert!(
            overridden.ci.is_some(),
            "CI config should be preserved in worktree"
        );
        let ci = overridden.ci.unwrap();
        assert_eq!(ci.poll_interval_secs, 30);
        assert_eq!(ci.max_ci_retries, 5);
    }

    // ─── Gate checks configurability tests ──────────────────────────────

    #[test]
    fn default_checks_are_fmt_clippy_test() {
        let config = test_repo_config();
        assert_eq!(
            config.checks,
            vec!["cargo_fmt", "cargo_clippy", "cargo_test"]
        );
    }

    #[test]
    fn expanded_checks_from_toml() {
        let toml_str = r#"
            name = "myrepo"
            path = "/tmp/myrepo"
            build_cmd = "cargo build"
            test_cmd = "cargo test"
            lint_cmd = "cargo clippy"
            fmt_cmd = "cargo fmt --check"
            checks = ["cargo_fmt", "cargo_clippy", "cargo_test", "cargo_audit", "cargo_deny"]
        "#;
        let config: RepoConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.checks.len(), 5);
        assert!(config.checks.contains(&"cargo_audit".to_string()));
        assert!(config.checks.contains(&"cargo_deny".to_string()));
    }

    #[test]
    fn mutants_config_from_toml() {
        let toml_str = r#"
            name = "myrepo"
            path = "/tmp/myrepo"
            build_cmd = "cargo build"
            test_cmd = "cargo test"
            lint_cmd = "cargo clippy"
            fmt_cmd = "cargo fmt --check"
            checks = ["cargo_fmt", "cargo_clippy", "cargo_test", "cargo_mutants"]

            [mutants]
            changed_files_only = true
            max_survival_rate = 15.0
            timeout_secs = 120
        "#;
        let config: RepoConfig = toml::from_str(toml_str).unwrap();
        assert!(config.checks.contains(&"cargo_mutants".to_string()));
        let mutants = config.mutants.unwrap();
        assert!(mutants.changed_files_only);
        assert!((mutants.max_survival_rate - 15.0).abs() < f64::EPSILON);
        assert_eq!(mutants.timeout_secs, 120);
    }

    #[test]
    fn mutants_config_defaults() {
        let mc = MutantsConfig::default();
        assert!(mc.changed_files_only);
        assert!((mc.max_survival_rate - 20.0).abs() < f64::EPSILON);
        assert_eq!(mc.timeout_secs, 60);
        assert!(mc.extra_args.is_empty());
    }

    #[test]
    fn checks_default_when_omitted_from_toml() {
        let toml_str = r#"
            name = "myrepo"
            path = "/tmp/myrepo"
            build_cmd = "cargo build"
            test_cmd = "cargo test"
            lint_cmd = "cargo clippy"
            fmt_cmd = "cargo fmt --check"
        "#;
        let config: RepoConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(
            config.checks,
            vec!["cargo_fmt", "cargo_clippy", "cargo_test"],
            "omitted checks should default to the basic three"
        );
    }

    #[test]
    fn with_work_dir_preserves_checks() {
        let mut config = test_repo_config();
        config.checks = vec![
            "cargo_fmt".into(),
            "cargo_clippy".into(),
            "cargo_test".into(),
            "cargo_audit".into(),
        ];
        let overridden = config.with_work_dir(PathBuf::from("/worktree"));
        assert_eq!(overridden.checks.len(), 4);
        assert!(overridden.checks.contains(&"cargo_audit".to_string()));
    }

    // ─── Trust boundary tests ──────────────────────────────────────────

    #[test]
    fn repo_config_trust_opt_in() {
        let config = test_repo_config();
        assert!(
            config.trust.is_none(),
            "Trust should be opt-in (None when not specified)"
        );
    }

    #[test]
    fn repo_config_trust_from_toml() {
        let toml_str = r#"
            name = "my-project"
            path = "/tmp/project"
            build_cmd = "cargo build"
            test_cmd = "cargo test"
            lint_cmd = "cargo clippy"
            fmt_cmd = "cargo fmt --check"

            [trust]
            high_risk = ["src/crypto/**", "Cargo.lock"]
            security_sensitive = ["Cargo.toml", "build.rs"]
            auto_ok = ["docs/**", "*.md"]
        "#;
        let config: RepoConfig = toml::from_str(toml_str).unwrap();
        let trust = config.trust.expect("trust config should parse");
        assert_eq!(trust.high_risk.len(), 2);
        assert_eq!(trust.security_sensitive.len(), 2);
        assert_eq!(trust.auto_ok.len(), 2);
    }

    #[test]
    fn repo_config_trust_partial_from_toml() {
        let toml_str = r#"
            name = "myrepo"
            path = "/tmp/myrepo"
            build_cmd = "cargo build"
            test_cmd = "cargo test"
            lint_cmd = "cargo clippy"
            fmt_cmd = "cargo fmt --check"

            [trust]
            high_risk = ["*.lock"]
        "#;
        let config: RepoConfig = toml::from_str(toml_str).unwrap();
        let trust = config.trust.expect("trust config should parse");
        assert_eq!(trust.high_risk.len(), 1);
        assert!(trust.security_sensitive.is_empty());
        assert!(trust.auto_ok.is_empty());
    }

    #[test]
    fn with_work_dir_preserves_trust_config() {
        let mut config = test_repo_config();
        config.trust = Some(TrustConfig {
            high_risk: vec!["src/crypto/**".into()],
            security_sensitive: vec!["Cargo.toml".into()],
            auto_ok: vec!["docs/**".into()],
        });
        let overridden = config.with_work_dir(PathBuf::from("/worktree"));
        assert!(
            overridden.trust.is_some(),
            "Trust config should be preserved in worktree"
        );
        let trust = overridden.trust.unwrap();
        assert_eq!(trust.high_risk.len(), 1);
        assert_eq!(trust.security_sensitive.len(), 1);
        assert_eq!(trust.auto_ok.len(), 1);
    }
}
