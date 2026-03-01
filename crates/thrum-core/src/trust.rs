//! Trust boundaries and risk stratification for file-level access control.
//!
//! Repos can declare which files are high-risk, security-sensitive, or safe
//! for auto-approval via glob patterns in `[repo.trust]`. The pipeline uses
//! these classifications to:
//!
//! - Block auto-approval of changes touching high-risk files
//! - Trigger extra security checks (cargo-audit, cargo-deny) for security-sensitive files
//! - Allow fast-path approval for changes confined to auto-ok paths

use serde::{Deserialize, Serialize};

/// Trust boundary configuration for a repository.
///
/// Parsed from the `[repo.trust]` section in repos.toml.
/// All fields are lists of glob patterns matched against file paths
/// relative to the repo root.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TrustConfig {
    /// Glob patterns for files that MUST go through human review.
    /// Changes touching these files cannot be auto-approved.
    /// Example: `["src/crypto/**", "src/safety/**", "Cargo.lock"]`
    #[serde(default)]
    pub high_risk: Vec<String>,

    /// Glob patterns for files that trigger extra security checks
    /// (cargo-audit, cargo-deny) but can still be auto-approved.
    /// Example: `["Cargo.toml", "build.rs", ".github/**"]`
    #[serde(default)]
    pub security_sensitive: Vec<String>,

    /// Glob patterns for files safe to auto-approve without extra checks.
    /// Example: `["docs/**", "README.md", "*.md"]`
    #[serde(default)]
    pub auto_ok: Vec<String>,
}

/// Risk level classification for a file or change set.
///
/// Ordered from lowest to highest risk. The overall risk for a changeset
/// is the maximum risk among all changed files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub enum RiskLevel {
    /// Safe for automatic approval.
    AutoOk,
    /// Default — no special classification.
    Standard,
    /// Triggers extra security scanning.
    SecuritySensitive,
    /// Requires mandatory human review.
    HighRisk,
}

impl std::fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RiskLevel::AutoOk => write!(f, "auto-ok"),
            RiskLevel::Standard => write!(f, "standard"),
            RiskLevel::SecuritySensitive => write!(f, "security-sensitive"),
            RiskLevel::HighRisk => write!(f, "high-risk"),
        }
    }
}

/// Assessment of trust boundaries for a set of changed files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustAssessment {
    /// Highest risk level found among all changed files.
    pub overall_risk: RiskLevel,
    /// Per-file risk classification.
    pub file_risks: Vec<(String, RiskLevel)>,
    /// True if any file is HighRisk — blocks auto-approval.
    pub requires_human_review: bool,
    /// True if any file is SecuritySensitive or HighRisk — triggers extra checks.
    pub triggers_security_checks: bool,
}

impl TrustConfig {
    /// Classify a single file path against the trust boundaries.
    ///
    /// Priority order: high_risk > security_sensitive > auto_ok > Standard.
    pub fn classify(&self, path: &str) -> RiskLevel {
        // High-risk takes precedence
        for pattern in &self.high_risk {
            if glob_match(pattern, path) {
                return RiskLevel::HighRisk;
            }
        }
        // Security-sensitive next
        for pattern in &self.security_sensitive {
            if glob_match(pattern, path) {
                return RiskLevel::SecuritySensitive;
            }
        }
        // Auto-ok
        for pattern in &self.auto_ok {
            if glob_match(pattern, path) {
                return RiskLevel::AutoOk;
            }
        }
        // Default: standard
        RiskLevel::Standard
    }

    /// Assess a set of changed files against the trust boundaries.
    pub fn assess(&self, changed_files: &[String]) -> TrustAssessment {
        let file_risks: Vec<(String, RiskLevel)> = changed_files
            .iter()
            .map(|f| (f.clone(), self.classify(f)))
            .collect();

        let overall_risk = file_risks
            .iter()
            .map(|(_, r)| *r)
            .max()
            .unwrap_or(RiskLevel::Standard);

        let requires_human_review = file_risks.iter().any(|(_, r)| *r == RiskLevel::HighRisk);
        let triggers_security_checks = file_risks
            .iter()
            .any(|(_, r)| *r >= RiskLevel::SecuritySensitive);

        TrustAssessment {
            overall_risk,
            file_risks,
            requires_human_review,
            triggers_security_checks,
        }
    }
}

/// Simple glob matching supporting `*` and `**` patterns.
///
/// - `*` matches any sequence of non-`/` characters
/// - `**` matches any sequence of characters including `/`
/// - Patterns without wildcards are matched as exact suffixes
fn glob_match(pattern: &str, path: &str) -> bool {
    if pattern.contains("**") {
        // Split on ** and check that all parts appear in order
        let parts: Vec<&str> = pattern.split("**").collect();
        if parts.len() == 2 {
            let prefix = parts[0].trim_end_matches('/');
            let suffix = parts[1].trim_start_matches('/');

            if prefix.is_empty() && suffix.is_empty() {
                return true; // "**" matches everything
            }
            if prefix.is_empty() {
                return glob_simple_match(suffix, path)
                    || path
                        .rfind('/')
                        .map(|i| glob_simple_match(suffix, &path[i + 1..]))
                        .unwrap_or(false);
            }
            if suffix.is_empty() {
                return path.starts_with(prefix)
                    && (path.len() == prefix.len()
                        || path.as_bytes().get(prefix.len()) == Some(&b'/'));
            }
            // prefix/**/suffix: path starts with prefix/ and ends matching suffix
            if path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/') {
                let rest = &path[prefix.len() + 1..];
                return glob_simple_match(suffix, rest)
                    || rest
                        .rfind('/')
                        .map(|i| glob_simple_match(suffix, &rest[i + 1..]))
                        .unwrap_or(false);
            }
            return false;
        }
        // Fallback: treat as simple
        glob_simple_match(pattern, path)
    } else if pattern.contains('*') {
        glob_simple_match(pattern, path)
    } else {
        // Exact match only (no wildcards)
        path == pattern
    }
}

/// Simple glob with single `*` (matches non-`/` chars).
fn glob_simple_match(pattern: &str, text: &str) -> bool {
    if let Some(star_pos) = pattern.find('*') {
        let prefix = &pattern[..star_pos];
        let suffix = &pattern[star_pos + 1..];

        if !text.starts_with(prefix) {
            return false;
        }
        let rest = &text[prefix.len()..];

        if suffix.is_empty() {
            // * at end — match rest if no slashes
            return !rest.contains('/');
        }

        // Find suffix in rest (no slashes before it)
        if let Some(pos) = rest.find(suffix) {
            let between = &rest[..pos];
            return !between.contains('/') && pos + suffix.len() == rest.len();
        }
        false
    } else {
        text == pattern
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> TrustConfig {
        TrustConfig {
            high_risk: vec![
                "src/crypto/**".into(),
                "src/safety/**".into(),
                "Cargo.lock".into(),
            ],
            security_sensitive: vec!["Cargo.toml".into(), "build.rs".into(), ".github/**".into()],
            auto_ok: vec!["docs/**".into(), "*.md".into(), "README.md".into()],
        }
    }

    #[test]
    fn classify_high_risk_file() {
        let config = test_config();
        assert_eq!(config.classify("src/crypto/aes.rs"), RiskLevel::HighRisk);
        assert_eq!(config.classify("src/safety/asil.rs"), RiskLevel::HighRisk);
        assert_eq!(config.classify("Cargo.lock"), RiskLevel::HighRisk);
    }

    #[test]
    fn classify_security_sensitive_file() {
        let config = test_config();
        assert_eq!(config.classify("Cargo.toml"), RiskLevel::SecuritySensitive);
        assert_eq!(config.classify("build.rs"), RiskLevel::SecuritySensitive);
        assert_eq!(
            config.classify(".github/workflows/ci.yml"),
            RiskLevel::SecuritySensitive
        );
    }

    #[test]
    fn classify_auto_ok_file() {
        let config = test_config();
        assert_eq!(config.classify("docs/guide.md"), RiskLevel::AutoOk);
        assert_eq!(config.classify("README.md"), RiskLevel::AutoOk);
        assert_eq!(config.classify("CHANGELOG.md"), RiskLevel::AutoOk);
    }

    #[test]
    fn classify_standard_file() {
        let config = test_config();
        assert_eq!(config.classify("src/main.rs"), RiskLevel::Standard);
        assert_eq!(config.classify("tests/integration.rs"), RiskLevel::Standard);
    }

    #[test]
    fn high_risk_takes_priority() {
        // A file matching both high_risk and security_sensitive
        let config = TrustConfig {
            high_risk: vec!["Cargo.*".into()],
            security_sensitive: vec!["Cargo.toml".into()],
            auto_ok: vec![],
        };
        assert_eq!(config.classify("Cargo.toml"), RiskLevel::HighRisk);
    }

    #[test]
    fn assess_mixed_changeset() {
        let config = test_config();
        let files = vec![
            "src/main.rs".into(),
            "docs/readme.md".into(),
            "src/crypto/key.rs".into(),
        ];
        let assessment = config.assess(&files);
        assert_eq!(assessment.overall_risk, RiskLevel::HighRisk);
        assert!(assessment.requires_human_review);
        assert!(assessment.triggers_security_checks);
    }

    #[test]
    fn assess_auto_ok_only() {
        let config = test_config();
        let files = vec!["docs/api.md".into(), "README.md".into()];
        let assessment = config.assess(&files);
        assert_eq!(assessment.overall_risk, RiskLevel::AutoOk);
        assert!(!assessment.requires_human_review);
        assert!(!assessment.triggers_security_checks);
    }

    #[test]
    fn assess_security_sensitive_triggers_checks() {
        let config = test_config();
        let files = vec!["Cargo.toml".into(), "src/lib.rs".into()];
        let assessment = config.assess(&files);
        assert_eq!(assessment.overall_risk, RiskLevel::SecuritySensitive);
        assert!(!assessment.requires_human_review);
        assert!(assessment.triggers_security_checks);
    }

    #[test]
    fn assess_empty_changeset() {
        let config = test_config();
        let assessment = config.assess(&[]);
        assert_eq!(assessment.overall_risk, RiskLevel::Standard);
        assert!(!assessment.requires_human_review);
    }

    #[test]
    fn glob_double_star_prefix() {
        assert!(glob_match("src/crypto/**", "src/crypto/aes.rs"));
        assert!(glob_match("src/crypto/**", "src/crypto/deep/nested.rs"));
        assert!(!glob_match("src/crypto/**", "src/other/file.rs"));
    }

    #[test]
    fn glob_single_star() {
        assert!(glob_match("*.md", "README.md"));
        assert!(glob_match("*.md", "CHANGELOG.md"));
        assert!(!glob_match("*.md", "docs/guide.md")); // * doesn't cross /
    }

    #[test]
    fn glob_exact_match() {
        assert!(glob_match("Cargo.lock", "Cargo.lock"));
        assert!(!glob_match("Cargo.lock", "other/Cargo.lock"));
    }

    #[test]
    fn glob_suffix_match_for_filenames() {
        assert!(glob_match("build.rs", "build.rs"));
    }

    #[test]
    fn risk_level_ordering() {
        assert!(RiskLevel::AutoOk < RiskLevel::Standard);
        assert!(RiskLevel::Standard < RiskLevel::SecuritySensitive);
        assert!(RiskLevel::SecuritySensitive < RiskLevel::HighRisk);
    }

    #[test]
    fn risk_level_display() {
        assert_eq!(RiskLevel::AutoOk.to_string(), "auto-ok");
        assert_eq!(RiskLevel::HighRisk.to_string(), "high-risk");
        assert_eq!(
            RiskLevel::SecuritySensitive.to_string(),
            "security-sensitive"
        );
        assert_eq!(RiskLevel::Standard.to_string(), "standard");
    }

    #[test]
    fn trust_config_default_is_empty() {
        let config = TrustConfig::default();
        assert!(config.high_risk.is_empty());
        assert!(config.security_sensitive.is_empty());
        assert!(config.auto_ok.is_empty());
        // All files should be Standard with empty config
        assert_eq!(config.classify("anything.rs"), RiskLevel::Standard);
    }

    #[test]
    fn trust_config_from_toml() {
        let toml_str = r#"
            high_risk = ["src/crypto/**"]
            security_sensitive = ["Cargo.toml"]
            auto_ok = ["docs/**"]
        "#;
        let config: TrustConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.high_risk.len(), 1);
        assert_eq!(config.security_sensitive.len(), 1);
        assert_eq!(config.auto_ok.len(), 1);
        assert_eq!(config.classify("src/crypto/key.rs"), RiskLevel::HighRisk);
    }

    #[test]
    fn trust_config_partial_toml() {
        // Only high_risk specified — others default to empty
        let toml_str = r#"
            high_risk = ["*.lock"]
        "#;
        let config: TrustConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.classify("Cargo.lock"), RiskLevel::HighRisk);
        assert_eq!(config.classify("Cargo.toml"), RiskLevel::Standard);
    }

    #[test]
    fn per_file_risks_in_assessment() {
        let config = test_config();
        let files = vec![
            "src/crypto/aes.rs".into(),
            "src/main.rs".into(),
            "docs/api.md".into(),
        ];
        let assessment = config.assess(&files);
        assert_eq!(assessment.file_risks.len(), 3);
        assert_eq!(assessment.file_risks[0].1, RiskLevel::HighRisk);
        assert_eq!(assessment.file_risks[1].1, RiskLevel::Standard);
        assert_eq!(assessment.file_risks[2].1, RiskLevel::AutoOk);
    }

    // ── Pipeline-relevant integration tests ──

    #[test]
    fn high_risk_blocks_auto_approval() {
        let config = test_config();

        // Only auto-ok files → can auto-approve
        let safe = config.assess(&["docs/guide.md".into(), "README.md".into()]);
        assert!(
            !safe.requires_human_review,
            "auto-ok files should not block"
        );

        // Standard files → can auto-approve
        let standard = config.assess(&["src/main.rs".into()]);
        assert!(
            !standard.requires_human_review,
            "standard files should not block"
        );

        // Security-sensitive → can auto-approve (but triggers extra checks)
        let sec = config.assess(&["Cargo.toml".into()]);
        assert!(
            !sec.requires_human_review,
            "security-sensitive should not block"
        );
        assert!(
            sec.triggers_security_checks,
            "should trigger security checks"
        );

        // High-risk → BLOCKS auto-approval
        let risky = config.assess(&["src/crypto/key.rs".into()]);
        assert!(
            risky.requires_human_review,
            "high-risk must block auto-approval"
        );
    }

    #[test]
    fn security_checks_triggered_for_sensitive_and_high_risk() {
        let config = test_config();

        // auto-ok → no security checks
        let ok = config.assess(&["docs/readme.md".into()]);
        assert!(!ok.triggers_security_checks);

        // standard → no security checks
        let std = config.assess(&["src/lib.rs".into()]);
        assert!(!std.triggers_security_checks);

        // security-sensitive → YES
        let sec = config.assess(&[".github/workflows/ci.yml".into()]);
        assert!(sec.triggers_security_checks);

        // high-risk → YES (superset of security-sensitive)
        let high = config.assess(&["Cargo.lock".into()]);
        assert!(high.triggers_security_checks);
    }

    #[test]
    fn mixed_changeset_overall_risk_is_maximum() {
        let config = test_config();

        // Mix of standard + auto-ok → standard (higher of the two)
        let assessment = config.assess(&["src/main.rs".into(), "docs/readme.md".into()]);
        assert_eq!(assessment.overall_risk, RiskLevel::Standard);

        // Mix of security-sensitive + standard → security-sensitive
        let assessment = config.assess(&["Cargo.toml".into(), "src/main.rs".into()]);
        assert_eq!(assessment.overall_risk, RiskLevel::SecuritySensitive);

        // Mix of all levels → high-risk (maximum)
        let assessment = config.assess(&[
            "docs/readme.md".into(), // auto-ok
            "src/main.rs".into(),    // standard
            "Cargo.toml".into(),     // security-sensitive
            "Cargo.lock".into(),     // high-risk
        ]);
        assert_eq!(assessment.overall_risk, RiskLevel::HighRisk);
        assert!(assessment.requires_human_review);
        assert!(assessment.triggers_security_checks);
    }

    #[test]
    fn trust_config_from_full_repo_toml() {
        let toml_str = r#"
            name = "test-repo"
            path = "/tmp/test"
            build_cmd = "cargo build"
            test_cmd = "cargo test"
            lint_cmd = "cargo clippy"
            fmt_cmd = "cargo fmt --check"

            [trust]
            high_risk = ["src/gate.rs", "src/budget.rs"]
            security_sensitive = ["src/api.rs"]
            auto_ok = ["assets/*"]
        "#;
        let config: crate::repo::RepoConfig = toml::from_str(toml_str).unwrap();
        let trust = config.trust.expect("trust config should be present");
        assert_eq!(trust.classify("src/gate.rs"), RiskLevel::HighRisk);
        assert_eq!(trust.classify("src/api.rs"), RiskLevel::SecuritySensitive);
        assert_eq!(trust.classify("assets/logo.png"), RiskLevel::AutoOk);
        assert_eq!(trust.classify("src/main.rs"), RiskLevel::Standard);
    }

    #[test]
    fn trust_assessment_serialization_roundtrip() {
        let config = test_config();
        let assessment = config.assess(&["src/crypto/aes.rs".into(), "docs/api.md".into()]);

        // Serialize to JSON and back
        let json = serde_json::to_string(&assessment).unwrap();
        let deserialized: TrustAssessment = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.overall_risk, assessment.overall_risk);
        assert_eq!(
            deserialized.requires_human_review,
            assessment.requires_human_review
        );
        assert_eq!(
            deserialized.triggers_security_checks,
            assessment.triggers_security_checks
        );
        assert_eq!(deserialized.file_risks.len(), assessment.file_risks.len());
    }
}
