//! Structured specification format for spec-driven development (SDD).
//!
//! Aligns with the SDD methodology: specifications are the source of truth,
//! AI agents generate code against them, and gates verify conformance.
//!
//! Inspired by GitHub Spec Kit's Markdown approach but extended with:
//! - Formal proof obligations (for Z3/Rocq gates)
//! - Safety relevance annotations (for ISO 26262 / IEC 62304)
//! - Structured design decisions (not just free text)

use serde::{Deserialize, Serialize};

/// A structured specification for a development task.
///
/// This is the "contract" that AI-generated code must satisfy.
/// Gates verify conformance; the spec is the audit artifact.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Spec {
    /// One-line summary of what this spec defines.
    pub title: String,
    /// Why this change is needed — business/safety/technical context.
    pub context: String,
    /// Structured requirements with IDs for traceability.
    #[serde(default)]
    pub requirements: Vec<SpecRequirement>,
    /// Design approach and constraints.
    pub design: DesignSpec,
    /// Concrete conditions that must be true when implementation is complete.
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    /// What must be formally proven (Z3/Rocq).
    #[serde(default)]
    pub proof_obligations: Vec<ProofObligation>,
    /// How to verify beyond automated gates (manual testing, edge cases).
    #[serde(default)]
    pub test_plan: Vec<String>,
}

/// A traceable requirement within a spec.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecRequirement {
    /// Unique ID for traceability (e.g., "REQ-LOOM-042").
    pub id: String,
    /// What the requirement states.
    pub description: String,
    /// Why this requirement exists.
    #[serde(default)]
    pub rationale: String,
    /// Priority level.
    #[serde(default)]
    pub priority: Priority,
    /// Safety relevance annotation (e.g., "ASIL B — translation must preserve semantics").
    #[serde(default)]
    pub safety_relevance: Option<String>,
}

/// Design decisions and constraints.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DesignSpec {
    /// High-level approach description.
    #[serde(default)]
    pub approach: String,
    /// Files expected to be modified or created.
    #[serde(default)]
    pub affected_files: Vec<String>,
    /// Interface contracts (function signatures, types).
    #[serde(default)]
    pub interfaces: Vec<String>,
    /// Hard constraints (performance, compatibility, safety).
    #[serde(default)]
    pub constraints: Vec<String>,
}

/// A formal proof obligation that Gate 2 will verify.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProofObligation {
    /// What property must be proven.
    pub property: String,
    /// Which prover (Z3, Rocq, Coq).
    #[serde(default)]
    pub prover: String,
    /// File where the proof should live.
    #[serde(default)]
    pub proof_file: Option<String>,
}

/// Priority levels for requirements.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Priority {
    /// Blocking: must be done before anything else.
    P0,
    /// High: safety-critical or integration-blocking.
    #[default]
    P1,
    /// Medium: feature development per roadmap.
    P2,
    /// Low: quality improvements, documentation.
    P3,
}

impl std::fmt::Display for Priority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Priority::P0 => write!(f, "P0"),
            Priority::P1 => write!(f, "P1"),
            Priority::P2 => write!(f, "P2"),
            Priority::P3 => write!(f, "P3"),
        }
    }
}

impl Spec {
    /// Generate a Markdown representation of the spec (for agent prompts).
    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!("# {}\n\n", self.title));

        if !self.context.is_empty() {
            md.push_str(&format!("## Context\n\n{}\n\n", self.context));
        }

        if !self.requirements.is_empty() {
            md.push_str("## Requirements\n\n");
            for req in &self.requirements {
                md.push_str(&format!(
                    "- **{}** [{}]: {}\n",
                    req.id, req.priority, req.description
                ));
                if let Some(ref safety) = req.safety_relevance {
                    md.push_str(&format!("  - Safety: {safety}\n"));
                }
            }
            md.push('\n');
        }

        if !self.design.approach.is_empty() {
            md.push_str("## Design\n\n");
            md.push_str(&format!("{}\n\n", self.design.approach));
            if !self.design.affected_files.is_empty() {
                md.push_str("### Affected Files\n\n");
                for f in &self.design.affected_files {
                    md.push_str(&format!("- `{f}`\n"));
                }
                md.push('\n');
            }
            if !self.design.constraints.is_empty() {
                md.push_str("### Constraints\n\n");
                for c in &self.design.constraints {
                    md.push_str(&format!("- {c}\n"));
                }
                md.push('\n');
            }
        }

        if !self.acceptance_criteria.is_empty() {
            md.push_str("## Acceptance Criteria\n\n");
            for ac in &self.acceptance_criteria {
                md.push_str(&format!("- [ ] {ac}\n"));
            }
            md.push('\n');
        }

        if !self.proof_obligations.is_empty() {
            md.push_str("## Proof Obligations\n\n");
            for po in &self.proof_obligations {
                md.push_str(&format!("- **{}**: {}\n", po.prover, po.property));
                if let Some(ref pf) = po.proof_file {
                    md.push_str(&format!("  - File: `{pf}`\n"));
                }
            }
            md.push('\n');
        }

        if !self.test_plan.is_empty() {
            md.push_str("## Test Plan\n\n");
            for tp in &self.test_plan {
                md.push_str(&format!("- {tp}\n"));
            }
        }

        md
    }

    /// Parse a spec from TOML (for spec files in the repo).
    pub fn from_toml(content: &str) -> anyhow::Result<Self> {
        Ok(toml::from_str(content)?)
    }

    /// Serialize the spec to TOML.
    pub fn to_toml(&self) -> anyhow::Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Extract all requirement IDs from this spec.
    pub fn requirement_ids(&self) -> Vec<String> {
        self.requirements.iter().map(|r| r.id.clone()).collect()
    }

    /// Verify that the implementation matches the spec's expectations.
    ///
    /// Returns a list of compliance issues (empty = fully compliant).
    /// Checks:
    /// 1. `affected_files` — each listed file should appear in `actual_files_changed`
    /// 2. `proof_obligations` — each proof_file should exist under `repo_root`
    pub fn verify_implementation(
        &self,
        actual_files_changed: &[String],
        repo_root: &std::path::Path,
    ) -> Vec<SpecComplianceIssue> {
        let mut issues = Vec::new();

        // Check affected files: each spec-declared file should be in the changed set
        for expected in &self.design.affected_files {
            let found = actual_files_changed
                .iter()
                .any(|f| f.contains(expected) || expected.contains(f));
            if !found {
                issues.push(SpecComplianceIssue {
                    category: ComplianceCategory::AffectedFile,
                    message: format!(
                        "spec declares affected file '{}' but it was not modified",
                        expected
                    ),
                    severity: ComplianceSeverity::Warning,
                });
            }
        }

        // Check proof obligations: each proof_file should exist
        for po in &self.proof_obligations {
            if let Some(ref proof_file) = po.proof_file {
                let path = repo_root.join(proof_file);
                if !path.exists() {
                    issues.push(SpecComplianceIssue {
                        category: ComplianceCategory::ProofFile,
                        message: format!(
                            "proof obligation '{}' expects file '{}' but it does not exist",
                            po.property, proof_file
                        ),
                        severity: ComplianceSeverity::Error,
                    });
                }
            }
        }

        issues
    }

    /// Convert spec acceptance criteria to verification-tagged criteria.
    ///
    /// Uses the enrichment logic from the verification module to auto-tag
    /// criteria that don't already have tags.
    pub fn tagged_acceptance_criteria(&self) -> Vec<String> {
        crate::verification::enrich_criteria(&self.acceptance_criteria)
    }
}

/// Result of verifying an implementation against a spec.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecComplianceIssue {
    pub category: ComplianceCategory,
    pub message: String,
    pub severity: ComplianceSeverity,
}

/// What aspect of spec compliance was checked.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ComplianceCategory {
    /// Expected file was not modified.
    AffectedFile,
    /// Required proof file is missing.
    ProofFile,
}

/// How critical the compliance issue is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ComplianceSeverity {
    /// Non-blocking: may indicate spec was over-specified.
    Warning,
    /// Blocking: proof obligations must be met.
    Error,
}

impl std::fmt::Display for SpecComplianceIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let level = match self.severity {
            ComplianceSeverity::Warning => "WARN",
            ComplianceSeverity::Error => "ERROR",
        };
        write!(f, "[{level}] {}", self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_roundtrip_json() {
        let spec = Spec {
            title: "Add i32.popcnt to ISLE pipeline".into(),
            context: "Required for WASM spec compliance".into(),
            requirements: vec![SpecRequirement {
                id: "REQ-LOOM-042".into(),
                description: "Implement i32.popcnt instruction".into(),
                rationale: "WASM MVP spec requirement".into(),
                priority: Priority::P1,
                safety_relevance: Some("ASIL B — must preserve semantics".into()),
            }],
            design: DesignSpec {
                approach: "Add to 9 ISLE locations per CLAUDE.md checklist".into(),
                affected_files: vec!["src/isle/lower.rs".into()],
                interfaces: vec!["fn emit_popcnt(dst: Reg, src: Reg)".into()],
                constraints: vec!["Must not regress existing instruction lowering".into()],
            },
            acceptance_criteria: vec![
                "cargo test passes with new popcnt tests".into(),
                "Z3 translation validation proof added".into(),
            ],
            proof_obligations: vec![ProofObligation {
                property: "popcnt(x) == popcount(x) for all i32 values".into(),
                prover: "Z3".into(),
                proof_file: Some("proofs/popcnt.z3".into()),
            }],
            test_plan: vec!["Test all edge cases: 0, 1, MAX_U32, alternating bits".into()],
        };

        let json = serde_json::to_string_pretty(&spec).unwrap();
        let parsed: Spec = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.title, spec.title);
        assert_eq!(parsed.requirements.len(), 1);
    }

    #[test]
    fn spec_to_markdown() {
        let spec = Spec {
            title: "Test spec".into(),
            context: "Testing markdown generation".into(),
            requirements: vec![SpecRequirement {
                id: "REQ-001".into(),
                description: "Must work".into(),
                rationale: String::new(),
                priority: Priority::P0,
                safety_relevance: None,
            }],
            design: DesignSpec::default(),
            acceptance_criteria: vec!["Tests pass".into()],
            proof_obligations: Vec::new(),
            test_plan: Vec::new(),
        };
        let md = spec.to_markdown();
        assert!(md.contains("# Test spec"));
        assert!(md.contains("REQ-001"));
        assert!(md.contains("- [ ] Tests pass"));
    }

    #[test]
    fn priority_display() {
        assert_eq!(format!("{}", Priority::P0), "P0");
        assert_eq!(format!("{}", Priority::P3), "P3");
    }

    #[test]
    fn spec_toml_roundtrip() {
        let spec = Spec {
            title: "Test TOML roundtrip".into(),
            context: "Testing serialization".into(),
            requirements: vec![SpecRequirement {
                id: "REQ-TEST-001".into(),
                description: "Must roundtrip".into(),
                rationale: "Testing".into(),
                priority: Priority::P1,
                safety_relevance: None,
            }],
            design: DesignSpec {
                approach: "Direct serialization".into(),
                affected_files: vec!["src/lib.rs".into()],
                interfaces: Vec::new(),
                constraints: Vec::new(),
            },
            acceptance_criteria: vec!["TOML roundtrip works (TEST)".into()],
            proof_obligations: Vec::new(),
            test_plan: Vec::new(),
        };
        let toml_str = spec.to_toml().unwrap();
        let parsed = Spec::from_toml(&toml_str).unwrap();
        assert_eq!(parsed.title, spec.title);
        assert_eq!(parsed.requirements.len(), 1);
        assert_eq!(parsed.requirements[0].id, "REQ-TEST-001");
    }

    #[test]
    fn requirement_ids_extraction() {
        let spec = Spec {
            requirements: vec![
                SpecRequirement {
                    id: "REQ-001".into(),
                    description: "First".into(),
                    rationale: String::new(),
                    priority: Priority::P1,
                    safety_relevance: None,
                },
                SpecRequirement {
                    id: "REQ-002".into(),
                    description: "Second".into(),
                    rationale: String::new(),
                    priority: Priority::P2,
                    safety_relevance: None,
                },
            ],
            ..Default::default()
        };
        assert_eq!(spec.requirement_ids(), vec!["REQ-001", "REQ-002"]);
    }

    #[test]
    fn verify_implementation_affected_files() {
        let spec = Spec {
            design: DesignSpec {
                affected_files: vec!["src/lib.rs".into(), "src/main.rs".into()],
                ..Default::default()
            },
            ..Default::default()
        };

        let changed = vec!["src/lib.rs".into()];
        let issues = spec.verify_implementation(&changed, std::path::Path::new("/nonexistent"));
        // src/main.rs was not changed → warning
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].severity, ComplianceSeverity::Warning);
        assert!(issues[0].message.contains("src/main.rs"));
    }

    #[test]
    fn verify_implementation_proof_files() {
        let tmp = std::env::temp_dir().join("thrum-spec-test");
        let _ = std::fs::create_dir_all(&tmp);

        let spec = Spec {
            proof_obligations: vec![ProofObligation {
                property: "test property".into(),
                prover: "Z3".into(),
                proof_file: Some("nonexistent_proof.z3".into()),
            }],
            ..Default::default()
        };

        let issues = spec.verify_implementation(&[], &tmp);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].severity, ComplianceSeverity::Error);
        assert!(issues[0].message.contains("nonexistent_proof.z3"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn spec_tagged_acceptance_criteria() {
        let spec = Spec {
            acceptance_criteria: vec![
                "Tests pass (TEST)".into(),
                "Dashboard shows results".into(), // should get auto-tagged
            ],
            ..Default::default()
        };
        let tagged = spec.tagged_acceptance_criteria();
        assert_eq!(tagged.len(), 2);
        // First already has tag
        assert!(tagged[0].contains("(TEST)"));
        // Second should be enriched with a tag
        assert!(tagged[1].contains('('));
    }
}
