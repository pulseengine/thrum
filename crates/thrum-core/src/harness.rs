//! Harness improvement loop for systematic learning.
//!
//! When the system detects gaps in its verification harness — through human
//! rejections, repeated gate failures, or self-testing — it records those gaps
//! and can optionally create tasks to strengthen the harness.
//!
//! The loop:
//! 1. Human rejects a task that passed all gates → "What check would have caught this?"
//! 2. Same gate fails 2+ times with similar errors → analyze if it's a good catch or missing earlier check
//! 3. Optionally auto-create "strengthen harness" tasks from identified gaps
//! 4. Track harness effectiveness metrics (true positives, false positives, detection rates)
//! 5. Harness self-test: intentionally introduce known-bad changes and verify gates catch them
//! 6. Store gap history in memory for convergence-aware retry reference

use crate::convergence::FailureRecord;
use crate::task::{GateLevel, GateReport, RepoName, Task, TaskId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// ── Harness Gap ──────────────────────────────────────────────────────

/// How a harness gap was discovered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GapSource {
    /// Human rejected a task that passed all gates and told us what was missing.
    HumanRejection { task_id: TaskId, feedback: String },
    /// A gate caught a bug on retry N that it missed on retry N-1 (different approach).
    /// This means the harness worked, but we should check if an earlier gate should
    /// have caught it.
    RepeatedFailure {
        task_id: TaskId,
        gate_level: GateLevel,
        check_name: String,
        occurrence_count: u32,
    },
    /// Self-test revealed that a known-bad mutation was not caught by gates.
    SelfTest {
        mutation_description: String,
        expected_gate: GateLevel,
    },
    /// Manually identified gap (e.g., from audit or retrospective).
    Manual { reporter: String },
}

/// A recorded gap in the verification harness.
///
/// Represents something the harness *should* catch but currently doesn't,
/// or caught only inconsistently.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessGap {
    /// Unique identifier for this gap.
    pub id: String,
    /// Which repository this gap applies to (or all repos if None).
    pub repo: Option<RepoName>,
    /// Short description of what's missing.
    pub description: String,
    /// The suggested check that would close this gap.
    pub suggested_check: String,
    /// How this gap was discovered.
    pub source: GapSource,
    /// Whether a task has been created to address this gap.
    pub task_created: Option<TaskId>,
    /// Whether this gap has been resolved (check added).
    pub resolved: bool,
    /// When this gap was identified.
    pub created_at: DateTime<Utc>,
    /// When this gap was last updated.
    pub updated_at: DateTime<Utc>,
}

impl HarnessGap {
    /// Create a new harness gap from a human rejection.
    pub fn from_rejection(
        task_id: TaskId,
        repo: Option<RepoName>,
        feedback: String,
        suggested_check: String,
    ) -> Self {
        let now = Utc::now();
        let id = format!("gap-{}-{}", task_id, now.timestamp_millis() % 100_000);
        Self {
            id,
            repo,
            description: format!("Human rejected task {task_id}: {feedback}"),
            suggested_check,
            source: GapSource::HumanRejection { task_id, feedback },
            task_created: None,
            resolved: false,
            created_at: now,
            updated_at: now,
        }
    }

    /// Create a new harness gap from repeated gate failures.
    pub fn from_repeated_failure(
        task_id: TaskId,
        repo: Option<RepoName>,
        gate_level: GateLevel,
        check_name: String,
        occurrence_count: u32,
    ) -> Self {
        let now = Utc::now();
        let id = format!(
            "gap-{}-{}-{}",
            task_id,
            check_name,
            now.timestamp_millis() % 100_000
        );
        Self {
            id,
            repo,
            description: format!(
                "Gate check '{check_name}' at {gate_level} failed {occurrence_count} times \
                 for task {task_id} — may indicate a missing earlier check"
            ),
            suggested_check: format!(
                "Add earlier check or lint rule to prevent the pattern caught by '{check_name}'"
            ),
            source: GapSource::RepeatedFailure {
                task_id,
                gate_level,
                check_name,
                occurrence_count,
            },
            task_created: None,
            resolved: false,
            created_at: now,
            updated_at: now,
        }
    }

    /// Create a gap from a self-test failure (mutation not caught).
    pub fn from_self_test(
        repo: Option<RepoName>,
        mutation_description: String,
        expected_gate: GateLevel,
    ) -> Self {
        let now = Utc::now();
        let id = format!("gap-selftest-{}", now.timestamp_millis() % 100_000);
        Self {
            id,
            repo,
            description: format!(
                "Self-test mutation not caught: {mutation_description} (expected {expected_gate})"
            ),
            suggested_check: format!("Add test or check that detects: {mutation_description}"),
            source: GapSource::SelfTest {
                mutation_description,
                expected_gate,
            },
            task_created: None,
            resolved: false,
            created_at: now,
            updated_at: now,
        }
    }

    /// Mark this gap as having a task created to address it.
    pub fn set_task_created(&mut self, task_id: TaskId) {
        self.task_created = Some(task_id);
        self.updated_at = Utc::now();
    }

    /// Mark this gap as resolved.
    pub fn mark_resolved(&mut self) {
        self.resolved = true;
        self.updated_at = Utc::now();
    }
}

// ── Harness Effectiveness Metrics ────────────────────────────────────

/// Effectiveness metrics for a single gate check.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckMetrics {
    /// Name of the check (e.g., "cargo_test", "cargo_clippy").
    pub check_name: String,
    /// Total times this check was run.
    pub total_runs: u32,
    /// Times this check correctly caught a real issue (true positive).
    pub true_positives: u32,
    /// Times this check failed but the issue was not real (false positive).
    /// Detected when a task eventually passes the same check on retry
    /// without fixing the flagged issue (different approach succeeds).
    pub false_positives: u32,
    /// Times this check passed but the task was later rejected (false negative).
    pub false_negatives: u32,
    /// Times this check passed and the task was eventually merged (true negative).
    pub true_negatives: u32,
}

impl CheckMetrics {
    pub fn new(check_name: String) -> Self {
        Self {
            check_name,
            ..Default::default()
        }
    }

    /// Detection rate: proportion of real issues caught.
    /// TP / (TP + FN), or 0.0 if no positive cases.
    pub fn detection_rate(&self) -> f64 {
        let total = self.true_positives + self.false_negatives;
        if total == 0 {
            return 0.0;
        }
        self.true_positives as f64 / total as f64
    }

    /// Precision: proportion of failures that were real issues.
    /// TP / (TP + FP), or 0.0 if no failures.
    pub fn precision(&self) -> f64 {
        let total = self.true_positives + self.false_positives;
        if total == 0 {
            return 0.0;
        }
        self.true_positives as f64 / total as f64
    }

    /// False positive rate: FP / (FP + TN), or 0.0 if no negative cases.
    pub fn false_positive_rate(&self) -> f64 {
        let total = self.false_positives + self.true_negatives;
        if total == 0 {
            return 0.0;
        }
        self.false_positives as f64 / total as f64
    }
}

/// Aggregate harness effectiveness metrics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessMetrics {
    /// Per-check metrics keyed by check name.
    pub checks: Vec<CheckMetrics>,
    /// Total harness gaps identified.
    pub total_gaps: u32,
    /// Gaps that have been resolved (checks added).
    pub resolved_gaps: u32,
    /// Gaps with auto-created tasks.
    pub tasks_created: u32,
    /// When these metrics were computed.
    pub computed_at: DateTime<Utc>,
}

impl HarnessMetrics {
    /// Compute metrics from gate reports and task history.
    ///
    /// - `gate_reports`: all gate reports for tasks (task_id, report)
    /// - `rejected_task_ids`: tasks that were rejected by humans
    /// - `merged_task_ids`: tasks that were successfully merged
    /// - `gaps`: all known harness gaps
    pub fn compute(
        gate_reports: &[(TaskId, GateReport)],
        rejected_task_ids: &[TaskId],
        merged_task_ids: &[TaskId],
        gaps: &[HarnessGap],
    ) -> Self {
        let mut checks_map: std::collections::HashMap<String, CheckMetrics> =
            std::collections::HashMap::new();

        for (task_id, report) in gate_reports {
            for check in &report.checks {
                let metrics = checks_map
                    .entry(check.name.clone())
                    .or_insert_with(|| CheckMetrics::new(check.name.clone()));

                metrics.total_runs += 1;

                if !check.passed {
                    // Check failed: is this a true positive or false positive?
                    // If the task was eventually merged, the failure might have been
                    // a true positive (issue was fixed) — count as TP.
                    // If the task is still failing on the same check, it's ongoing.
                    if merged_task_ids.contains(task_id) {
                        metrics.true_positives += 1;
                    } else {
                        // Still pending or rejected — count as TP (caught something)
                        metrics.true_positives += 1;
                    }
                } else {
                    // Check passed: is this a true negative or false negative?
                    if rejected_task_ids.contains(task_id) {
                        // Task passed this check but was rejected → potential false negative
                        metrics.false_negatives += 1;
                    } else if merged_task_ids.contains(task_id) {
                        metrics.true_negatives += 1;
                    }
                    // If neither merged nor rejected, task is in progress — don't count yet
                }
            }
        }

        let mut checks: Vec<CheckMetrics> = checks_map.into_values().collect();
        checks.sort_by(|a, b| a.check_name.cmp(&b.check_name));

        let total_gaps = gaps.len() as u32;
        let resolved_gaps = gaps.iter().filter(|g| g.resolved).count() as u32;
        let tasks_created = gaps.iter().filter(|g| g.task_created.is_some()).count() as u32;

        Self {
            checks,
            total_gaps,
            resolved_gaps,
            tasks_created,
            computed_at: Utc::now(),
        }
    }

    /// Find the check with the highest detection rate.
    pub fn best_detection_check(&self) -> Option<&CheckMetrics> {
        self.checks
            .iter()
            .filter(|c| c.total_runs > 0)
            .max_by(|a, b| {
                a.detection_rate()
                    .partial_cmp(&b.detection_rate())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    }

    /// Find checks with the highest false positive rate.
    pub fn worst_precision_checks(&self, threshold: f64) -> Vec<&CheckMetrics> {
        self.checks
            .iter()
            .filter(|c| c.total_runs > 0 && c.precision() < threshold)
            .collect()
    }
}

// ── Failure Analysis ─────────────────────────────────────────────────

/// Analysis of repeated gate failures for a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureAnalysis {
    /// The gate is catching the issue correctly — the agent keeps making the same mistake.
    GoodCatch {
        check_name: String,
        occurrence_count: u32,
    },
    /// The failure suggests a missing earlier check — the error could have been
    /// prevented by a lint rule or earlier validation.
    MissingEarlierCheck {
        check_name: String,
        gate_level: GateLevel,
        occurrence_count: u32,
        suggested_earlier_gate: GateLevel,
    },
}

/// Analyze whether repeated failures indicate good gate behavior or a harness gap.
///
/// Heuristic: if a test-level failure (cargo_test) repeats 2+ times,
/// check if there's a corresponding lint/format check that could catch it earlier.
/// Format and lint failures repeating suggest the agent isn't following instructions,
/// not a harness gap.
pub fn analyze_repeated_failures(records: &[FailureRecord]) -> Vec<FailureAnalysis> {
    let mut analyses = Vec::new();

    for record in records {
        if record.occurrence_count < 2 {
            continue;
        }

        let analysis = match record.signature.check_name.as_str() {
            // Format/lint failures repeating = agent issue, gate is working correctly
            "cargo_fmt" | "cargo_clippy" => FailureAnalysis::GoodCatch {
                check_name: record.signature.check_name.clone(),
                occurrence_count: record.occurrence_count,
            },
            // Test failures repeating might indicate a missing lint/check
            "cargo_test" => {
                if record.occurrence_count >= 3 {
                    // If tests fail 3+ times, there might be a missing earlier check
                    FailureAnalysis::MissingEarlierCheck {
                        check_name: record.signature.check_name.clone(),
                        gate_level: record.signature.gate_level.clone(),
                        occurrence_count: record.occurrence_count,
                        suggested_earlier_gate: GateLevel::Quality,
                    }
                } else {
                    FailureAnalysis::GoodCatch {
                        check_name: record.signature.check_name.clone(),
                        occurrence_count: record.occurrence_count,
                    }
                }
            }
            // Proof failures may indicate missing quality checks
            "z3_verify" | "rocq_proofs" => {
                if record.occurrence_count >= 2 {
                    FailureAnalysis::MissingEarlierCheck {
                        check_name: record.signature.check_name.clone(),
                        gate_level: record.signature.gate_level.clone(),
                        occurrence_count: record.occurrence_count,
                        suggested_earlier_gate: GateLevel::Quality,
                    }
                } else {
                    FailureAnalysis::GoodCatch {
                        check_name: record.signature.check_name.clone(),
                        occurrence_count: record.occurrence_count,
                    }
                }
            }
            // Integration failures repeating may indicate missing proof checks
            name if record.signature.gate_level == GateLevel::Integration => {
                FailureAnalysis::MissingEarlierCheck {
                    check_name: name.to_string(),
                    gate_level: GateLevel::Integration,
                    occurrence_count: record.occurrence_count,
                    suggested_earlier_gate: GateLevel::Proof,
                }
            }
            // Default: treat as good catch
            _ => FailureAnalysis::GoodCatch {
                check_name: record.signature.check_name.clone(),
                occurrence_count: record.occurrence_count,
            },
        };

        analyses.push(analysis);
    }

    analyses
}

// ── Harness Self-Test ────────────────────────────────────────────────

/// A mutation to apply for harness self-testing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfTestMutation {
    /// Human-readable description of the mutation.
    pub description: String,
    /// File path relative to repo root.
    pub file_path: String,
    /// Original content (to restore after test).
    pub original_content: String,
    /// Mutated content (intentionally bad).
    pub mutated_content: String,
    /// Which gate should catch this mutation.
    pub expected_gate: GateLevel,
    /// Which specific check should catch it.
    pub expected_check: String,
}

/// Result of running a single self-test mutation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfTestResult {
    /// The mutation that was applied.
    pub mutation: SelfTestMutation,
    /// Whether the gate caught the mutation.
    pub caught: bool,
    /// Which check caught it (if any).
    pub caught_by: Option<String>,
    /// The gate report from running against the mutation.
    pub gate_report: Option<GateReport>,
    /// When the self-test was run.
    pub tested_at: DateTime<Utc>,
}

impl SelfTestResult {
    /// Create a result for a caught mutation.
    pub fn caught(mutation: SelfTestMutation, caught_by: String, report: GateReport) -> Self {
        Self {
            mutation,
            caught: true,
            caught_by: Some(caught_by),
            gate_report: Some(report),
            tested_at: Utc::now(),
        }
    }

    /// Create a result for an uncaught mutation (harness gap!).
    pub fn missed(mutation: SelfTestMutation, report: GateReport) -> Self {
        Self {
            mutation,
            caught: false,
            caught_by: None,
            gate_report: Some(report),
            tested_at: Utc::now(),
        }
    }
}

/// Summary of a harness self-test run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfTestSummary {
    /// All mutation results.
    pub results: Vec<SelfTestResult>,
    /// How many mutations were caught by gates.
    pub caught_count: usize,
    /// How many mutations were missed (harness gaps).
    pub missed_count: usize,
    /// Total mutations tested.
    pub total: usize,
    /// Mutation score: caught / total.
    pub mutation_score: f64,
    /// When the self-test was run.
    pub tested_at: DateTime<Utc>,
}

impl SelfTestSummary {
    pub fn from_results(results: Vec<SelfTestResult>) -> Self {
        let total = results.len();
        let caught_count = results.iter().filter(|r| r.caught).count();
        let missed_count = total - caught_count;
        let mutation_score = if total == 0 {
            1.0
        } else {
            caught_count as f64 / total as f64
        };

        Self {
            results,
            caught_count,
            missed_count,
            total,
            mutation_score,
            tested_at: Utc::now(),
        }
    }

    /// Get all missed mutations (these become harness gaps).
    pub fn missed_mutations(&self) -> Vec<&SelfTestResult> {
        self.results.iter().filter(|r| !r.caught).collect()
    }
}

// ── Task Generation ──────────────────────────────────────────────────

/// Generate a "strengthen harness" task from a harness gap.
///
/// Returns a new Task with the appropriate title, description, and
/// acceptance criteria derived from the gap.
pub fn create_harness_improvement_task(gap: &HarnessGap, repo: RepoName) -> Task {
    let title = format!("Strengthen harness: {}", truncate(&gap.description, 60));
    let description = format!(
        "Auto-generated harness improvement task.\n\n\
         ## Gap\n{}\n\n\
         ## Suggested Check\n{}\n\n\
         ## Source\n{}\n\n\
         ## Goal\nAdd or improve a verification check so that the harness \
         catches this class of issue automatically in the future.",
        gap.description,
        gap.suggested_check,
        format_gap_source(&gap.source),
    );

    let mut task = Task::new(repo, title, description);
    task.acceptance_criteria = vec![
        format!("New check added: {} (TEST)", gap.suggested_check),
        "Existing tests continue to pass (TEST)".to_string(),
        "Gate checks cover the identified gap (TEST)".to_string(),
    ];
    task
}

/// Run self-test by applying mutations and checking if gates catch them.
///
/// This is a pure analysis function — the actual file I/O and gate execution
/// should be done by the caller (in thrum-runner or thrum-cli).
/// Here we just evaluate the results.
pub fn evaluate_self_test(
    mutations: Vec<SelfTestMutation>,
    gate_results: Vec<(SelfTestMutation, GateReport)>,
) -> SelfTestSummary {
    let mut results = Vec::new();

    for (mutation, report) in gate_results {
        if !report.passed {
            // Gate failed → mutation was caught
            let caught_by = report
                .checks
                .iter()
                .find(|c| !c.passed)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            results.push(SelfTestResult::caught(mutation, caught_by, report));
        } else {
            // Gate passed → mutation was NOT caught (gap!)
            results.push(SelfTestResult::missed(mutation, report));
        }
    }

    // Add mutations that weren't tested (no gate results)
    let tested_paths: Vec<String> = results
        .iter()
        .map(|r| r.mutation.file_path.clone())
        .collect();
    for mutation in mutations {
        if !tested_paths.contains(&mutation.file_path) {
            // Not tested — mark as missed with no report
            results.push(SelfTestResult {
                mutation,
                caught: false,
                caught_by: None,
                gate_report: None,
                tested_at: Utc::now(),
            });
        }
    }

    SelfTestSummary::from_results(results)
}

/// Generate standard mutations for self-testing a Rust repo.
///
/// These are common patterns that gates should always catch.
pub fn standard_rust_mutations() -> Vec<SelfTestMutation> {
    vec![
        SelfTestMutation {
            description: "Remove a closing brace (syntax error)".into(),
            file_path: "src/lib.rs".into(),
            original_content: String::new(), // filled in by caller
            mutated_content: String::new(),   // filled in by caller
            expected_gate: GateLevel::Quality,
            expected_check: "cargo_fmt".into(),
        },
        SelfTestMutation {
            description: "Add unused import (clippy lint)".into(),
            file_path: "src/lib.rs".into(),
            original_content: String::new(),
            mutated_content: "use std::collections::BTreeSet;\n".into(),
            expected_gate: GateLevel::Quality,
            expected_check: "cargo_clippy".into(),
        },
        SelfTestMutation {
            description: "Add always-failing test".into(),
            file_path: "src/lib.rs".into(),
            original_content: String::new(),
            mutated_content: "\n#[cfg(test)]\nmod harness_self_test {\n    #[test]\n    fn intentionally_failing() { assert!(false, \"harness self-test\"); }\n}\n".into(),
            expected_gate: GateLevel::Quality,
            expected_check: "cargo_test".into(),
        },
    ]
}

// ── Helpers ──────────────────────────────────────────────────────────

fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        format!("{}...", &s[..max_len.saturating_sub(3)])
    }
}

fn format_gap_source(source: &GapSource) -> String {
    match source {
        GapSource::HumanRejection { task_id, feedback } => {
            format!("Human rejected {task_id}: {feedback}")
        }
        GapSource::RepeatedFailure {
            task_id,
            gate_level,
            check_name,
            occurrence_count,
        } => {
            format!("Task {task_id}: '{check_name}' failed {occurrence_count}x at {gate_level}")
        }
        GapSource::SelfTest {
            mutation_description,
            expected_gate,
        } => {
            format!("Self-test: {mutation_description} (expected {expected_gate})")
        }
        GapSource::Manual { reporter } => {
            format!("Manually reported by {reporter}")
        }
    }
}

/// Check if a gate report has any failing checks.
pub fn report_has_failures(report: &GateReport) -> bool {
    report.checks.iter().any(|c| !c.passed)
}

/// Extract the names of all failing checks from a gate report.
pub fn failing_check_names(report: &GateReport) -> Vec<String> {
    report
        .checks
        .iter()
        .filter(|c| !c.passed)
        .map(|c| c.name.clone())
        .collect()
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convergence::FailureSignature;
    use crate::task::CheckResult;

    fn make_check(name: &str, passed: bool) -> CheckResult {
        CheckResult {
            name: name.to_string(),
            passed,
            stdout: String::new(),
            stderr: if passed {
                String::new()
            } else {
                "error".into()
            },
            exit_code: if passed { 0 } else { 1 },
            duration_secs: 0.0,
            findings: Vec::new(),
        }
    }

    fn make_report(level: GateLevel, checks: Vec<CheckResult>) -> GateReport {
        let passed = checks.iter().all(|c| c.passed);
        GateReport {
            level,
            checks,
            passed,
            duration_secs: 1.0,
        }
    }

    #[test]
    fn gap_from_rejection() {
        let gap = HarnessGap::from_rejection(
            TaskId(1),
            Some(RepoName::new("loom")),
            "Code is not thread-safe".into(),
            "Add thread-safety property test".into(),
        );
        assert!(!gap.resolved);
        assert!(gap.task_created.is_none());
        assert!(gap.id.starts_with("gap-"));
        assert!(gap.description.contains("thread-safe"));
        assert_eq!(gap.suggested_check, "Add thread-safety property test");
        match &gap.source {
            GapSource::HumanRejection { task_id, .. } => assert_eq!(*task_id, TaskId(1)),
            _ => panic!("expected HumanRejection source"),
        }
    }

    #[test]
    fn gap_from_repeated_failure() {
        let gap = HarnessGap::from_repeated_failure(
            TaskId(2),
            Some(RepoName::new("synth")),
            GateLevel::Quality,
            "cargo_test".into(),
            3,
        );
        assert!(gap.description.contains("cargo_test"));
        assert!(gap.description.contains("3 times"));
        match &gap.source {
            GapSource::RepeatedFailure {
                occurrence_count, ..
            } => {
                assert_eq!(*occurrence_count, 3);
            }
            _ => panic!("expected RepeatedFailure source"),
        }
    }

    #[test]
    fn gap_from_self_test() {
        let gap = HarnessGap::from_self_test(
            Some(RepoName::new("meld")),
            "Remove bounds check".into(),
            GateLevel::Quality,
        );
        assert!(gap.description.contains("Remove bounds check"));
        match &gap.source {
            GapSource::SelfTest {
                mutation_description,
                ..
            } => {
                assert_eq!(mutation_description, "Remove bounds check");
            }
            _ => panic!("expected SelfTest source"),
        }
    }

    #[test]
    fn gap_lifecycle() {
        let mut gap =
            HarnessGap::from_rejection(TaskId(1), None, "missing check".into(), "add check".into());
        assert!(!gap.resolved);
        assert!(gap.task_created.is_none());

        gap.set_task_created(TaskId(42));
        assert_eq!(gap.task_created, Some(TaskId(42)));

        gap.mark_resolved();
        assert!(gap.resolved);
    }

    #[test]
    fn check_metrics_detection_rate() {
        let mut m = CheckMetrics::new("cargo_test".into());
        m.true_positives = 8;
        m.false_negatives = 2;
        assert!((m.detection_rate() - 0.8).abs() < f64::EPSILON);
    }

    #[test]
    fn check_metrics_precision() {
        let mut m = CheckMetrics::new("cargo_clippy".into());
        m.true_positives = 9;
        m.false_positives = 1;
        assert!((m.precision() - 0.9).abs() < f64::EPSILON);
    }

    #[test]
    fn check_metrics_zero_division() {
        let m = CheckMetrics::new("empty".into());
        assert_eq!(m.detection_rate(), 0.0);
        assert_eq!(m.precision(), 0.0);
        assert_eq!(m.false_positive_rate(), 0.0);
    }

    #[test]
    fn harness_metrics_compute() {
        let reports = vec![
            (
                TaskId(1),
                make_report(
                    GateLevel::Quality,
                    vec![
                        make_check("cargo_fmt", true),
                        make_check("cargo_test", false),
                    ],
                ),
            ),
            (
                TaskId(2),
                make_report(
                    GateLevel::Quality,
                    vec![
                        make_check("cargo_fmt", true),
                        make_check("cargo_test", true),
                    ],
                ),
            ),
        ];
        let rejected = vec![TaskId(1)];
        let merged = vec![TaskId(2)];
        let gaps = vec![HarnessGap::from_rejection(
            TaskId(1),
            None,
            "bad".into(),
            "fix".into(),
        )];

        let metrics = HarnessMetrics::compute(&reports, &rejected, &merged, &gaps);
        assert_eq!(metrics.total_gaps, 1);
        assert_eq!(metrics.resolved_gaps, 0);

        // cargo_fmt: 2 runs, passed both times
        let fmt = metrics.checks.iter().find(|c| c.check_name == "cargo_fmt");
        assert!(fmt.is_some());
        let fmt = fmt.unwrap();
        assert_eq!(fmt.total_runs, 2);
        // Task 1 rejected → false negative for cargo_fmt (it passed but task was bad)
        assert_eq!(fmt.false_negatives, 1);
        // Task 2 merged → true negative for cargo_fmt
        assert_eq!(fmt.true_negatives, 1);
    }

    #[test]
    fn analyze_repeated_failures_good_catch_for_fmt() {
        let records = vec![FailureRecord {
            task_id: TaskId(1),
            signature: FailureSignature {
                gate_level: GateLevel::Quality,
                check_name: "cargo_fmt".into(),
                error_hash: "hash1".into(),
            },
            occurrence_count: 3,
            latest_stderr: "formatting diff".into(),
            first_seen: Utc::now(),
            last_seen: Utc::now(),
        }];

        let analyses = analyze_repeated_failures(&records);
        assert_eq!(analyses.len(), 1);
        assert!(matches!(analyses[0], FailureAnalysis::GoodCatch { .. }));
    }

    #[test]
    fn analyze_repeated_failures_missing_check_for_test() {
        let records = vec![FailureRecord {
            task_id: TaskId(1),
            signature: FailureSignature {
                gate_level: GateLevel::Quality,
                check_name: "cargo_test".into(),
                error_hash: "hash2".into(),
            },
            occurrence_count: 3,
            latest_stderr: "test failed".into(),
            first_seen: Utc::now(),
            last_seen: Utc::now(),
        }];

        let analyses = analyze_repeated_failures(&records);
        assert_eq!(analyses.len(), 1);
        match &analyses[0] {
            FailureAnalysis::MissingEarlierCheck {
                occurrence_count, ..
            } => {
                assert_eq!(*occurrence_count, 3);
            }
            _ => panic!("expected MissingEarlierCheck"),
        }
    }

    #[test]
    fn analyze_skips_low_occurrence() {
        let records = vec![FailureRecord {
            task_id: TaskId(1),
            signature: FailureSignature {
                gate_level: GateLevel::Quality,
                check_name: "cargo_test".into(),
                error_hash: "hash3".into(),
            },
            occurrence_count: 1,
            latest_stderr: "test failed".into(),
            first_seen: Utc::now(),
            last_seen: Utc::now(),
        }];

        let analyses = analyze_repeated_failures(&records);
        assert!(analyses.is_empty());
    }

    #[test]
    fn self_test_summary_all_caught() {
        let results = vec![SelfTestResult::caught(
            SelfTestMutation {
                description: "mutation1".into(),
                file_path: "src/lib.rs".into(),
                original_content: String::new(),
                mutated_content: String::new(),
                expected_gate: GateLevel::Quality,
                expected_check: "cargo_test".into(),
            },
            "cargo_test".into(),
            make_report(GateLevel::Quality, vec![make_check("cargo_test", false)]),
        )];

        let summary = SelfTestSummary::from_results(results);
        assert_eq!(summary.caught_count, 1);
        assert_eq!(summary.missed_count, 0);
        assert!((summary.mutation_score - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn self_test_summary_with_missed() {
        let results = vec![
            SelfTestResult::caught(
                SelfTestMutation {
                    description: "caught mutation".into(),
                    file_path: "a.rs".into(),
                    original_content: String::new(),
                    mutated_content: String::new(),
                    expected_gate: GateLevel::Quality,
                    expected_check: "cargo_test".into(),
                },
                "cargo_test".into(),
                make_report(GateLevel::Quality, vec![make_check("cargo_test", false)]),
            ),
            SelfTestResult::missed(
                SelfTestMutation {
                    description: "missed mutation".into(),
                    file_path: "b.rs".into(),
                    original_content: String::new(),
                    mutated_content: String::new(),
                    expected_gate: GateLevel::Quality,
                    expected_check: "cargo_test".into(),
                },
                make_report(GateLevel::Quality, vec![make_check("cargo_test", true)]),
            ),
        ];

        let summary = SelfTestSummary::from_results(results);
        assert_eq!(summary.caught_count, 1);
        assert_eq!(summary.missed_count, 1);
        assert!((summary.mutation_score - 0.5).abs() < f64::EPSILON);
        assert_eq!(summary.missed_mutations().len(), 1);
    }

    #[test]
    fn create_improvement_task() {
        let gap = HarnessGap::from_rejection(
            TaskId(5),
            Some(RepoName::new("loom")),
            "Missing property test for encoding".into(),
            "Add property test for ARM encoding roundtrip".into(),
        );

        let task = create_harness_improvement_task(&gap, RepoName::new("loom"));
        assert!(task.title.contains("Strengthen harness"));
        assert!(task.description.contains("property test"));
        assert!(!task.acceptance_criteria.is_empty());
        assert!(task.acceptance_criteria[0].contains("(TEST)"));
    }

    #[test]
    fn evaluate_self_test_catches_failures() {
        let mutation = SelfTestMutation {
            description: "add failing test".into(),
            file_path: "src/lib.rs".into(),
            original_content: "original".into(),
            mutated_content: "mutated".into(),
            expected_gate: GateLevel::Quality,
            expected_check: "cargo_test".into(),
        };

        let report = make_report(GateLevel::Quality, vec![make_check("cargo_test", false)]);

        let summary = evaluate_self_test(vec![mutation.clone()], vec![(mutation, report)]);
        assert_eq!(summary.caught_count, 1);
        assert_eq!(summary.missed_count, 0);
    }

    #[test]
    fn standard_mutations_are_non_empty() {
        let mutations = standard_rust_mutations();
        assert!(!mutations.is_empty());
        assert!(mutations.len() >= 3);
    }

    #[test]
    fn report_has_failures_works() {
        let passing = make_report(GateLevel::Quality, vec![make_check("cargo_test", true)]);
        let failing = make_report(GateLevel::Quality, vec![make_check("cargo_test", false)]);
        assert!(!report_has_failures(&passing));
        assert!(report_has_failures(&failing));
    }

    #[test]
    fn failing_check_names_extracts_correct_names() {
        let report = make_report(
            GateLevel::Quality,
            vec![
                make_check("cargo_fmt", true),
                make_check("cargo_clippy", false),
                make_check("cargo_test", false),
            ],
        );
        let names = failing_check_names(&report);
        assert_eq!(names, vec!["cargo_clippy", "cargo_test"]);
    }

    #[test]
    fn harness_metrics_best_detection_check() {
        let metrics = HarnessMetrics {
            checks: vec![
                CheckMetrics {
                    check_name: "cargo_fmt".into(),
                    total_runs: 10,
                    true_positives: 5,
                    false_positives: 0,
                    false_negatives: 5,
                    true_negatives: 0,
                },
                CheckMetrics {
                    check_name: "cargo_test".into(),
                    total_runs: 10,
                    true_positives: 9,
                    false_positives: 0,
                    false_negatives: 1,
                    true_negatives: 0,
                },
            ],
            total_gaps: 0,
            resolved_gaps: 0,
            tasks_created: 0,
            computed_at: Utc::now(),
        };

        let best = metrics.best_detection_check().unwrap();
        assert_eq!(best.check_name, "cargo_test");
        assert!((best.detection_rate() - 0.9).abs() < f64::EPSILON);
    }

    #[test]
    fn integration_failures_flag_missing_proof_check() {
        let records = vec![FailureRecord {
            task_id: TaskId(1),
            signature: FailureSignature {
                gate_level: GateLevel::Integration,
                check_name: "loom_optimize".into(),
                error_hash: "hash4".into(),
            },
            occurrence_count: 2,
            latest_stderr: "optimization failed".into(),
            first_seen: Utc::now(),
            last_seen: Utc::now(),
        }];

        let analyses = analyze_repeated_failures(&records);
        assert_eq!(analyses.len(), 1);
        match &analyses[0] {
            FailureAnalysis::MissingEarlierCheck {
                suggested_earlier_gate,
                ..
            } => {
                assert_eq!(*suggested_earlier_gate, GateLevel::Proof);
            }
            _ => panic!("expected MissingEarlierCheck for integration failure"),
        }
    }
}
