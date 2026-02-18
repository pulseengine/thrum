use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A record in the functional safety traceability chain:
/// Requirement -> Design -> Implementation -> Test -> Proof -> Release
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceRecord {
    pub id: i64,
    pub task_id: i64,
    pub requirement_id: String,
    pub artifact: TraceArtifact,
    pub created_at: DateTime<Utc>,
}

/// Types of traceable artifacts in the verification chain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TraceArtifact {
    Requirement {
        title: String,
        description: String,
    },
    Design {
        rationale: String,
    },
    Implementation {
        branch: String,
        commit_sha: Option<String>,
        files_changed: Vec<String>,
    },
    Test {
        gate_level: String,
        passed: bool,
        report_json: String,
    },
    Proof {
        prover: String, // "z3", "rocq"
        passed: bool,
        report_json: String,
    },
    Review {
        reviewer: String,
        approved: bool,
        comments: String,
    },
    Release {
        version: String,
        targets: Vec<String>,
        checksums: Vec<(String, String)>,
    },
}

// TCL is defined in crate::safety::Tcl — use that for tool classification.

/// Full traceability matrix for a release.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceabilityMatrix {
    pub tool: String,
    pub version: String,
    pub entries: Vec<TraceMatrixEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceMatrixEntry {
    pub requirement_id: String,
    pub design: Option<String>,
    pub implementation_commit: Option<String>,
    pub test_status: Option<bool>,
    pub proof_status: Option<bool>,
    pub review_status: Option<bool>,
}

impl TraceabilityMatrix {
    /// Build a traceability matrix from a collection of trace records.
    ///
    /// Groups records by requirement_id and extracts the status of each
    /// artifact type to populate the matrix entries.
    pub fn from_records(records: &[TraceRecord]) -> Self {
        use std::collections::HashMap;

        let mut by_req: HashMap<String, Vec<&TraceRecord>> = HashMap::new();
        for r in records {
            by_req.entry(r.requirement_id.clone()).or_default().push(r);
        }

        let mut entries: Vec<TraceMatrixEntry> = by_req
            .into_iter()
            .map(|(req_id, recs)| {
                let mut entry = TraceMatrixEntry {
                    requirement_id: req_id,
                    design: None,
                    implementation_commit: None,
                    test_status: None,
                    proof_status: None,
                    review_status: None,
                };
                for r in recs {
                    match &r.artifact {
                        TraceArtifact::Design { rationale } => {
                            entry.design = Some(rationale.clone());
                        }
                        TraceArtifact::Implementation { commit_sha, .. } => {
                            entry.implementation_commit =
                                Some(commit_sha.clone().unwrap_or_default());
                        }
                        TraceArtifact::Test { passed, .. } => {
                            // Latest test result wins, but a failure overrides success
                            entry.test_status = Some(match entry.test_status {
                                Some(prev) => prev && *passed,
                                None => *passed,
                            });
                        }
                        TraceArtifact::Proof { passed, .. } => {
                            entry.proof_status = Some(match entry.proof_status {
                                Some(prev) => prev && *passed,
                                None => *passed,
                            });
                        }
                        TraceArtifact::Review { approved, .. } => {
                            entry.review_status = Some(*approved);
                        }
                        _ => {}
                    }
                }
                entry
            })
            .collect();

        entries.sort_by(|a, b| a.requirement_id.cmp(&b.requirement_id));

        Self {
            tool: "thrum".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            entries,
        }
    }

    /// Export as CSV (for certification documentation).
    pub fn to_csv(&self) -> String {
        let mut out = String::from("requirement_id,design,implementation,test,proof,review\n");
        for entry in &self.entries {
            out.push_str(&format!(
                "{},{},{},{},{},{}\n",
                entry.requirement_id,
                entry.design.as_deref().unwrap_or("—"),
                entry.implementation_commit.as_deref().unwrap_or("—"),
                entry.test_status.map_or("—".into(), |b| b.to_string()),
                entry.proof_status.map_or("—".into(), |b| b.to_string()),
                entry.review_status.map_or("—".into(), |b| b.to_string()),
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_record(id: i64, task_id: i64, req_id: &str, artifact: TraceArtifact) -> TraceRecord {
        TraceRecord {
            id,
            task_id,
            requirement_id: req_id.to_string(),
            artifact,
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn matrix_from_empty_records() {
        let matrix = TraceabilityMatrix::from_records(&[]);
        assert!(matrix.entries.is_empty());
        assert_eq!(matrix.tool, "thrum");
    }

    #[test]
    fn matrix_groups_by_requirement() {
        let records = vec![
            make_record(
                1,
                1,
                "REQ-001",
                TraceArtifact::Requirement {
                    title: "Req 1".into(),
                    description: "Desc".into(),
                },
            ),
            make_record(
                2,
                1,
                "REQ-001",
                TraceArtifact::Implementation {
                    branch: "auto/TASK-0001".into(),
                    commit_sha: Some("abc123".into()),
                    files_changed: vec!["src/lib.rs".into()],
                },
            ),
            make_record(
                3,
                1,
                "REQ-001",
                TraceArtifact::Test {
                    gate_level: "Quality".into(),
                    passed: true,
                    report_json: "{}".into(),
                },
            ),
            make_record(
                4,
                2,
                "REQ-002",
                TraceArtifact::Design {
                    rationale: "Design rationale".into(),
                },
            ),
        ];

        let matrix = TraceabilityMatrix::from_records(&records);
        assert_eq!(matrix.entries.len(), 2);

        let req001 = matrix
            .entries
            .iter()
            .find(|e| e.requirement_id == "REQ-001")
            .unwrap();
        assert_eq!(req001.implementation_commit, Some("abc123".into()));
        assert_eq!(req001.test_status, Some(true));
        assert!(req001.proof_status.is_none());

        let req002 = matrix
            .entries
            .iter()
            .find(|e| e.requirement_id == "REQ-002")
            .unwrap();
        assert_eq!(req002.design, Some("Design rationale".into()));
    }

    #[test]
    fn matrix_test_failure_overrides_success() {
        let records = vec![
            make_record(
                1,
                1,
                "REQ-001",
                TraceArtifact::Test {
                    gate_level: "Quality".into(),
                    passed: true,
                    report_json: "{}".into(),
                },
            ),
            make_record(
                2,
                1,
                "REQ-001",
                TraceArtifact::Test {
                    gate_level: "Integration".into(),
                    passed: false,
                    report_json: "{}".into(),
                },
            ),
        ];

        let matrix = TraceabilityMatrix::from_records(&records);
        assert_eq!(matrix.entries.len(), 1);
        // A failure should override the previous success
        assert_eq!(matrix.entries[0].test_status, Some(false));
    }

    #[test]
    fn matrix_review_status() {
        let records = vec![make_record(
            1,
            1,
            "REQ-001",
            TraceArtifact::Review {
                reviewer: "claude".into(),
                approved: true,
                comments: "LGTM".into(),
            },
        )];

        let matrix = TraceabilityMatrix::from_records(&records);
        assert_eq!(matrix.entries[0].review_status, Some(true));
    }

    #[test]
    fn matrix_csv_export() {
        let records = vec![
            make_record(
                1,
                1,
                "REQ-001",
                TraceArtifact::Test {
                    gate_level: "Quality".into(),
                    passed: true,
                    report_json: "{}".into(),
                },
            ),
            make_record(
                2,
                1,
                "REQ-001",
                TraceArtifact::Review {
                    reviewer: "claude".into(),
                    approved: false,
                    comments: "needs work".into(),
                },
            ),
        ];

        let matrix = TraceabilityMatrix::from_records(&records);
        let csv = matrix.to_csv();
        assert!(csv.contains("requirement_id,design,implementation,test,proof,review"));
        assert!(csv.contains("REQ-001"));
        assert!(csv.contains("true"));
        assert!(csv.contains("false"));
    }
}
