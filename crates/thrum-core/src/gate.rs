use crate::repo::{MutantsConfig, RepoConfig, ReposConfig};
use crate::subsample::{self, SubsampleConfig};
use crate::task::{CheckFinding, CheckResult, GateLevel, GateReport, RepoName};
use serde::Deserialize;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

#[derive(Debug, Clone, Deserialize)]
pub struct IntegrationStep {
    pub repo: String,
    pub label: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IntegrationGateConfig {
    pub steps: Vec<IntegrationStep>,
}

/// Run a gate's checks against a repo.
///
/// When `subsample` is `Some` and enabled, test commands are wrapped through
/// `subsample_test_cmd()` using the ratio for the corresponding gate level.
/// Gate 1 uses `gate1_ratio`, Gate 2 uses `gate2_ratio`, Gate 3 uses `gate3_ratio`.
///
/// Quality gate checks are now configurable per-repo via `repo.checks`:
/// `["cargo_fmt", "cargo_clippy", "cargo_test", "cargo_audit", "cargo_deny", "cargo_mutants"]`
pub fn run_gate(
    level: &GateLevel,
    repo: &RepoConfig,
    subsample: Option<&SubsampleConfig>,
    task_id: Option<i64>,
) -> anyhow::Result<GateReport> {
    let start = Instant::now();

    let checks = match level {
        GateLevel::Quality => run_quality_checks(repo, subsample, task_id)?,
        GateLevel::Proof => run_proof_checks(repo, subsample, task_id)?,
        GateLevel::Integration => {
            // Integration gate needs run_integration_gate() with full ReposConfig
            vec![CheckResult {
                name: "integration_pipeline".into(),
                passed: true,
                stdout: "Use run_integration_gate() for Gate 3".into(),
                stderr: String::new(),
                exit_code: 0,
                duration_secs: 0.0,
                findings: Vec::new(),
            }]
        }
    };

    let passed = checks.iter().all(|c| c.passed);
    let duration = start.elapsed();

    Ok(GateReport {
        level: level.clone(),
        checks,
        passed,
        duration_secs: duration.as_secs_f64(),
    })
}

/// Run Gate 3: full integration pipeline (meld -> loom -> synth).
///
/// Executes the three tools in sequence on a test fixture:
/// 1. meld fuse: WASM component -> fused WASM module
/// 2. loom optimize: fused WASM -> optimized WASM
/// 3. synth compile: optimized WASM -> native binary (ARM ELF)
///
/// Each step's output feeds into the next. If any step fails,
/// the gate reports the failure with captured stdout/stderr.
pub fn run_integration_gate(repos: &ReposConfig, fixture: &Path) -> anyhow::Result<GateReport> {
    let start = Instant::now();
    let mut checks = Vec::new();

    // Create temp dir for pipeline artifacts
    let tmp = std::env::temp_dir().join("thrum-integration");
    std::fs::create_dir_all(&tmp)?;

    let fused = tmp.join("fused.wasm");
    let optimized = tmp.join("optimized.wasm");
    let output_elf = tmp.join("output.elf");

    // Step 1: meld fuse
    if let Some(meld) = repos.get(&RepoName::new("meld")) {
        let cmd = format!(
            "cargo run --release -- fuse {} -o {}",
            fixture.display(),
            fused.display()
        );
        let result = run_cmd("meld_fuse", &cmd, &meld.path)?;
        let step_passed = result.passed;
        checks.push(result);

        if !step_passed {
            return finish_gate(GateLevel::Integration, checks, start);
        }
    } else {
        checks.push(make_error_result("meld_fuse", "meld repo not configured"));
        return finish_gate(GateLevel::Integration, checks, start);
    }

    // Step 2: loom optimize
    if let Some(loom) = repos.get(&RepoName::new("loom")) {
        let cmd = format!(
            "cargo run --release -- optimize {} -o {}",
            fused.display(),
            optimized.display()
        );
        let result = run_cmd("loom_optimize", &cmd, &loom.path)?;
        let step_passed = result.passed;
        checks.push(result);

        if !step_passed {
            return finish_gate(GateLevel::Integration, checks, start);
        }
    } else {
        checks.push(make_error_result(
            "loom_optimize",
            "loom repo not configured",
        ));
        return finish_gate(GateLevel::Integration, checks, start);
    }

    // Step 3: synth compile
    if let Some(synth) = repos.get(&RepoName::new("synth")) {
        let cmd = format!(
            "cargo run --release -- compile {} -o {}",
            optimized.display(),
            output_elf.display()
        );
        let result = run_cmd("synth_compile", &cmd, &synth.path)?;
        checks.push(result);
    } else {
        checks.push(make_error_result(
            "synth_compile",
            "synth repo not configured",
        ));
    }

    // Verify final output exists
    if output_elf.exists() {
        let meta = std::fs::metadata(&output_elf)?;
        checks.push(CheckResult {
            name: "output_validation".into(),
            passed: meta.len() > 0,
            stdout: format!("Output ELF: {} bytes", meta.len()),
            stderr: String::new(),
            exit_code: 0,
            duration_secs: 0.0,
            findings: Vec::new(),
        });
    }

    // Cleanup temp artifacts (best-effort)
    let _ = std::fs::remove_dir_all(&tmp);

    finish_gate(GateLevel::Integration, checks, start)
}

/// Run Gate 3 using config-driven integration steps.
///
/// Each step runs `cargo run --release -- {args}` in the repo's directory,
/// with `{fixture}` and `{output_dir}` placeholders resolved.
pub fn run_integration_gate_configured(
    repos: &ReposConfig,
    fixture: &Path,
    config: &IntegrationGateConfig,
) -> anyhow::Result<GateReport> {
    let start = Instant::now();
    let mut checks = Vec::new();

    let tmp = std::env::temp_dir().join("thrum-integration");
    std::fs::create_dir_all(&tmp)?;

    for step in &config.steps {
        let repo_name = RepoName::new(&step.repo);
        let repo_config = match repos.get(&repo_name) {
            Some(r) => r,
            None => {
                checks.push(make_error_result(
                    &step.label,
                    &format!("{} repo not configured", step.repo),
                ));
                return finish_gate(GateLevel::Integration, checks, start);
            }
        };

        // Resolve placeholders in args
        let resolved_args: Vec<String> = step
            .args
            .iter()
            .map(|a| {
                a.replace("{fixture}", &fixture.display().to_string())
                    .replace("{output_dir}", &tmp.display().to_string())
            })
            .collect();

        let cmd = format!("cargo run --release -- {}", resolved_args.join(" "));
        let result = run_cmd(&step.label, &cmd, &repo_config.path)?;
        let step_passed = result.passed;
        checks.push(result);

        if !step_passed {
            let _ = std::fs::remove_dir_all(&tmp);
            return finish_gate(GateLevel::Integration, checks, start);
        }
    }

    let _ = std::fs::remove_dir_all(&tmp);
    finish_gate(GateLevel::Integration, checks, start)
}

fn finish_gate(
    level: GateLevel,
    checks: Vec<CheckResult>,
    start: Instant,
) -> anyhow::Result<GateReport> {
    let passed = checks.iter().all(|c| c.passed);
    let duration = start.elapsed();
    Ok(GateReport {
        level,
        checks,
        passed,
        duration_secs: duration.as_secs_f64(),
    })
}

/// Construct an error CheckResult without running a command.
fn make_error_result(name: &str, message: &str) -> CheckResult {
    CheckResult {
        name: name.into(),
        passed: false,
        stdout: String::new(),
        stderr: message.into(),
        exit_code: -1,
        duration_secs: 0.0,
        findings: Vec::new(),
    }
}

// ─── Quality checks (configurable per-repo) ─────────────────────────

/// Run Gate 1 quality checks according to the repo's `checks` configuration.
///
/// The check list is driven by `repo.checks`. Recognised values:
/// - `cargo_fmt`: run `repo.fmt_cmd`
/// - `cargo_clippy`: run `repo.lint_cmd`
/// - `cargo_test`: run `repo.test_cmd` (with optional subsampling)
/// - `cargo_audit`: scan dependencies for known vulnerabilities
/// - `cargo_deny`: enforce license/ban/duplicate policy
/// - `cargo_mutants`: mutation testing (opt-in, configurable via `repo.mutants`)
fn run_quality_checks(
    repo: &RepoConfig,
    subsample: Option<&SubsampleConfig>,
    task_id: Option<i64>,
) -> anyhow::Result<Vec<CheckResult>> {
    let test_cmd = maybe_subsample(&repo.test_cmd, subsample, task_id, |c| c.gate1_ratio);
    let mut checks = Vec::new();

    for check_name in &repo.checks {
        let result = match check_name.as_str() {
            "cargo_fmt" => run_cmd("cargo_fmt", &repo.fmt_cmd, &repo.path)?,
            "cargo_clippy" => run_cmd("cargo_clippy", &repo.lint_cmd, &repo.path)?,
            "cargo_test" => run_cmd("cargo_test", &test_cmd, &repo.path)?,
            "cargo_audit" => run_cargo_audit(&repo.path)?,
            "cargo_deny" => run_cargo_deny(&repo.path)?,
            "cargo_mutants" => {
                let mutants_config = repo.mutants.clone().unwrap_or_default();
                run_cargo_mutants(&repo.path, &mutants_config)?
            }
            other => {
                tracing::warn!(check = other, "unknown check name, skipping");
                CheckResult {
                    name: other.to_string(),
                    passed: false,
                    stdout: String::new(),
                    stderr: format!("unknown check: {other}"),
                    exit_code: -1,
                    duration_secs: 0.0,
                    findings: vec![CheckFinding {
                        category: "config_error".into(),
                        severity: "error".into(),
                        message: format!("Unknown check name: {other}"),
                        value: None,
                    }],
                }
            }
        };
        checks.push(result);
    }

    Ok(checks)
}

fn run_proof_checks(
    repo: &RepoConfig,
    subsample: Option<&SubsampleConfig>,
    task_id: Option<i64>,
) -> anyhow::Result<Vec<CheckResult>> {
    let mut checks = Vec::new();

    if let Some(ref verify_cmd) = repo.verify_cmd {
        checks.push(run_cmd("z3_verify", verify_cmd, &repo.path)?);
    }

    if let Some(ref proofs_cmd) = repo.proofs_cmd {
        checks.push(run_cmd("rocq_proofs", proofs_cmd, &repo.path)?);
    }

    // If the repo has a test command and we're at Gate 2, run tests at gate2_ratio
    // (Gate 2 typically runs at 1.0 for full coverage)
    if repo.verify_cmd.is_none() && repo.proofs_cmd.is_none() {
        // No proof tooling -- gate passes vacuously
        checks.push(CheckResult {
            name: "no_proofs_configured".into(),
            passed: true,
            stdout: "No proof commands configured for this repo".into(),
            stderr: String::new(),
            exit_code: 0,
            duration_secs: 0.0,
            findings: Vec::new(),
        });
    }

    // Note: subsample and task_id are accepted for API consistency but Gate 2
    // ratio defaults to 1.0 (full coverage). The config is available if someone
    // explicitly sets gate2_ratio < 1.0.
    let _ = (subsample, task_id);

    Ok(checks)
}

// ─── New check runners ──────────────────────────────────────────────

/// Run `cargo audit` to scan for known vulnerabilities in dependencies.
///
/// Parses the JSON output to find advisories with CVSS >= 7.0.
/// The check fails if any high-severity advisory is found.
pub fn run_cargo_audit(cwd: &Path) -> anyhow::Result<CheckResult> {
    let start = Instant::now();
    tracing::info!(?cwd, "running cargo audit");

    let output = Command::new("sh")
        .arg("-c")
        .arg("cargo audit --json 2>/dev/null || cargo audit 2>&1")
        .current_dir(cwd)
        .output()?;

    let duration = start.elapsed().as_secs_f64();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    let findings = parse_audit_findings(&stdout);
    let high_severity_count = findings.iter().filter(|f| f.severity == "error").count();

    // Fail if any advisory with CVSS >= 7.0 (those are marked severity "error")
    let passed = output.status.success() || high_severity_count == 0;

    let result = CheckResult {
        name: "cargo_audit".into(),
        passed,
        stdout,
        stderr,
        exit_code,
        duration_secs: duration,
        findings,
    };

    if result.passed {
        tracing::info!("cargo_audit passed");
    } else {
        tracing::warn!(
            high_severity_count,
            "cargo_audit failed: {} high-severity advisories",
            high_severity_count
        );
    }

    Ok(result)
}

/// Parse cargo-audit output into structured findings.
///
/// Attempts JSON parsing first; falls back to text scanning.
fn parse_audit_findings(stdout: &str) -> Vec<CheckFinding> {
    let mut findings = Vec::new();

    // Try JSON parsing (cargo audit --json)
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(stdout) {
        if let Some(vulns) = json
            .get("vulnerabilities")
            .and_then(|v| v.get("list"))
            .and_then(|l| l.as_array())
        {
            for vuln in vulns {
                let id = vuln
                    .get("advisory")
                    .and_then(|a| a.get("id"))
                    .and_then(|i| i.as_str())
                    .unwrap_or("unknown");
                let title = vuln
                    .get("advisory")
                    .and_then(|a| a.get("title"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("unknown");
                let cvss = vuln
                    .get("advisory")
                    .and_then(|a| a.get("cvss"))
                    .and_then(|c| c.as_f64());

                let severity = if cvss.unwrap_or(0.0) >= 7.0 {
                    "error"
                } else {
                    "warning"
                };

                findings.push(CheckFinding {
                    category: "advisory".into(),
                    severity: severity.into(),
                    message: format!("{id}: {title}"),
                    value: cvss,
                });
            }
        }
        // Report summary counts
        if let Some(count) = json
            .get("vulnerabilities")
            .and_then(|v| v.get("found"))
            .and_then(|f| f.as_u64())
        {
            findings.push(CheckFinding {
                category: "summary".into(),
                severity: "info".into(),
                message: format!("{count} total vulnerabilities found"),
                value: Some(count as f64),
            });
        }
    } else {
        // Fallback: scan text for RUSTSEC advisories
        for line in stdout.lines() {
            if line.contains("RUSTSEC-") {
                findings.push(CheckFinding {
                    category: "advisory".into(),
                    severity: "warning".into(),
                    message: line.trim().to_string(),
                    value: None,
                });
            }
        }
    }

    findings
}

/// Run `cargo deny check` to enforce license policy, banned crates, and duplicates.
///
/// Requires a `deny.toml` in the repo root. If not present, the check passes
/// with an info finding noting the absence.
pub fn run_cargo_deny(cwd: &Path) -> anyhow::Result<CheckResult> {
    let start = Instant::now();
    tracing::info!(?cwd, "running cargo deny");

    // Check if deny.toml exists — if not, note it and pass
    let deny_toml = cwd.join("deny.toml");
    if !deny_toml.exists() {
        let duration = start.elapsed().as_secs_f64();
        return Ok(CheckResult {
            name: "cargo_deny".into(),
            passed: true,
            stdout: "No deny.toml found — cargo-deny not configured for this repo".into(),
            stderr: String::new(),
            exit_code: 0,
            duration_secs: duration,
            findings: vec![CheckFinding {
                category: "config".into(),
                severity: "info".into(),
                message: "deny.toml not found; skipping cargo-deny checks".into(),
                value: None,
            }],
        });
    }

    let output = Command::new("sh")
        .arg("-c")
        .arg("cargo deny check 2>&1")
        .current_dir(cwd)
        .output()?;

    let duration = start.elapsed().as_secs_f64();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    let findings = parse_deny_findings(&stdout);
    let passed = output.status.success();

    let result = CheckResult {
        name: "cargo_deny".into(),
        passed,
        stdout,
        stderr,
        exit_code,
        duration_secs: duration,
        findings,
    };

    if result.passed {
        tracing::info!("cargo_deny passed");
    } else {
        tracing::warn!(exit_code, "cargo_deny failed");
    }

    Ok(result)
}

/// Parse cargo-deny output into structured findings.
fn parse_deny_findings(output: &str) -> Vec<CheckFinding> {
    let mut findings = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.contains("DENIED") || trimmed.contains("error[") {
            findings.push(CheckFinding {
                category: "policy_violation".into(),
                severity: "error".into(),
                message: trimmed.to_string(),
                value: None,
            });
        } else if trimmed.contains("warning[") || trimmed.contains("WARN") {
            findings.push(CheckFinding {
                category: "policy_warning".into(),
                severity: "warning".into(),
                message: trimmed.to_string(),
                value: None,
            });
        }
    }

    findings
}

/// Run `cargo mutants` for mutation testing on the repository.
///
/// When `config.changed_files_only` is true and there are changed files
/// detectable via git, only those files are tested. Reports mutation
/// survival rate as a structured finding. Warns (but does not fail the gate)
/// if survival rate exceeds `config.max_survival_rate`.
pub fn run_cargo_mutants(cwd: &Path, config: &MutantsConfig) -> anyhow::Result<CheckResult> {
    let start = Instant::now();
    tracing::info!(?cwd, ?config, "running cargo mutants");

    // Build the command
    let mut cmd_parts = vec!["cargo".to_string(), "mutants".to_string()];

    // Add timeout
    cmd_parts.push(format!("--timeout={}", config.timeout_secs));

    // If changed_files_only, detect changed files via git
    if config.changed_files_only {
        let git_output = Command::new("git")
            .args(["diff", "--name-only", "HEAD~1", "--diff-filter=ACMR"])
            .current_dir(cwd)
            .output();

        if let Ok(out) = git_output {
            let files: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|f| f.ends_with(".rs"))
                .map(|f| f.to_string())
                .collect();

            if files.is_empty() {
                let duration = start.elapsed().as_secs_f64();
                return Ok(CheckResult {
                    name: "cargo_mutants".into(),
                    passed: true,
                    stdout: "No .rs files changed — mutation testing skipped".into(),
                    stderr: String::new(),
                    exit_code: 0,
                    duration_secs: duration,
                    findings: vec![CheckFinding {
                        category: "mutation_skipped".into(),
                        severity: "info".into(),
                        message: "No Rust source files changed".into(),
                        value: None,
                    }],
                });
            }

            for file in &files {
                cmd_parts.push(format!("--file={file}"));
            }
        }
    }

    // Add extra args
    for arg in &config.extra_args {
        cmd_parts.push(arg.clone());
    }

    let cmd_str = cmd_parts.join(" ");
    let output = Command::new("sh")
        .arg("-c")
        .arg(&cmd_str)
        .current_dir(cwd)
        .output()?;

    let duration = start.elapsed().as_secs_f64();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    let (survival_rate, findings) = parse_mutants_findings(&stdout, config.max_survival_rate);

    // Mutation testing is advisory: the check passes, but we warn if survival
    // rate is too high. Only fail if cargo-mutants itself errored out (not
    // because of surviving mutants).
    let passed = exit_code != -1; // Only fail on tool crash, not on surviving mutants

    let result = CheckResult {
        name: "cargo_mutants".into(),
        passed,
        stdout,
        stderr,
        exit_code,
        duration_secs: duration,
        findings,
    };

    if let Some(rate) = survival_rate
        && rate > config.max_survival_rate
    {
        tracing::warn!(
            survival_rate = rate,
            threshold = config.max_survival_rate,
            "mutation survival rate exceeds threshold"
        );
    }

    Ok(result)
}

/// Parse cargo-mutants output to extract mutation survival rate.
///
/// Returns (survival_rate, findings).
fn parse_mutants_findings(stdout: &str, max_rate: f64) -> (Option<f64>, Vec<CheckFinding>) {
    let mut findings = Vec::new();
    let mut total_mutants: Option<u64> = None;
    let mut survived: Option<u64> = None;

    for line in stdout.lines() {
        let trimmed = line.trim();

        // Look for summary lines like "42 mutants tested: 35 killed, 7 survived"
        if trimmed.contains("mutants tested") {
            if let Some(total) = extract_number_before(trimmed, "mutants tested") {
                total_mutants = Some(total);
            }
            if let Some(s) = extract_number_before(trimmed, "survived") {
                survived = Some(s);
            }
        }
    }

    let survival_rate = match (total_mutants, survived) {
        (Some(total), Some(surv)) if total > 0 => {
            let rate = (surv as f64 / total as f64) * 100.0;
            findings.push(CheckFinding {
                category: "mutation_summary".into(),
                severity: "info".into(),
                message: format!("{surv}/{total} mutants survived ({rate:.1}%)"),
                value: Some(rate),
            });

            if rate > max_rate {
                findings.push(CheckFinding {
                    category: "mutation_survival_high".into(),
                    severity: "warning".into(),
                    message: format!(
                        "Mutation survival rate {rate:.1}% exceeds threshold {max_rate:.1}%"
                    ),
                    value: Some(rate),
                });
            }

            Some(rate)
        }
        (Some(total), None) if total > 0 => {
            findings.push(CheckFinding {
                category: "mutation_summary".into(),
                severity: "info".into(),
                message: format!("{total} mutants tested, 0 survived (0.0%)"),
                value: Some(0.0),
            });
            Some(0.0)
        }
        _ => {
            findings.push(CheckFinding {
                category: "mutation_parse".into(),
                severity: "info".into(),
                message: "Could not parse mutation testing summary".into(),
                value: None,
            });
            None
        }
    };

    (survival_rate, findings)
}

/// Extract a number appearing before a keyword in a line.
/// E.g., "35 killed" -> 35 when keyword is "killed".
fn extract_number_before(line: &str, keyword: &str) -> Option<u64> {
    if let Some(pos) = line.find(keyword) {
        let before = &line[..pos].trim_end();
        // Walk backwards to find the number
        let num_str: String = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        num_str.parse().ok()
    } else {
        None
    }
}

// ─── Command runner ─────────────────────────────────────────────────

/// Optionally wrap a test command through `subsample_test_cmd()`.
///
/// Only applies subsampling when the config is `Some`, enabled, and a task_id
/// is available. The `ratio_fn` selects which ratio to use (gate1_ratio,
/// gate2_ratio, etc.).
fn maybe_subsample(
    cmd: &str,
    subsample: Option<&SubsampleConfig>,
    task_id: Option<i64>,
    ratio_fn: fn(&SubsampleConfig) -> f64,
) -> String {
    match (subsample, task_id) {
        (Some(cfg), Some(tid)) if cfg.enabled => {
            let ratio = ratio_fn(cfg);
            let seed = subsample::compute_seed(&cfg.seed_strategy, tid);
            let result = subsample::subsample_test_cmd(cmd, ratio, seed);
            if result != cmd {
                tracing::info!(
                    original = cmd,
                    subsampled = %result,
                    ratio,
                    seed,
                    "applied test subsampling"
                );
            }
            result
        }
        _ => cmd.to_string(),
    }
}

/// Run spec compliance checks: verify that the implementation matches the spec.
///
/// Checks:
/// 1. Affected files in spec match actual files changed
/// 2. Proof obligation files exist
///
/// Returns a `CheckResult` that can be added to a gate report.
pub fn run_spec_compliance_check(
    spec: &crate::spec::Spec,
    actual_files_changed: &[String],
    repo_root: &std::path::Path,
) -> CheckResult {
    let issues = spec.verify_implementation(actual_files_changed, repo_root);

    if issues.is_empty() {
        return CheckResult {
            name: "spec_compliance".into(),
            passed: true,
            stdout: "All spec compliance checks passed".into(),
            stderr: String::new(),
            exit_code: 0,
            duration_secs: 0.0,
            findings: Vec::new(),
        };
    }

    let has_errors = issues
        .iter()
        .any(|i| i.severity == crate::spec::ComplianceSeverity::Error);

    let mut stdout = String::new();
    for issue in &issues {
        stdout.push_str(&format!("{issue}\n"));
    }

    CheckResult {
        name: "spec_compliance".into(),
        passed: !has_errors,
        stdout,
        stderr: String::new(),
        exit_code: if has_errors { 1 } else { 0 },
        duration_secs: 0.0,
        findings: Vec::new(),
    }
}

/// Run proof obligation checks from a spec.
///
/// For each proof obligation in the spec, runs the appropriate prover command
/// if configured, or checks that the proof file exists at minimum.
pub fn run_spec_proof_checks(
    spec: &crate::spec::Spec,
    repo: &RepoConfig,
) -> anyhow::Result<Vec<CheckResult>> {
    let mut checks = Vec::new();

    for po in &spec.proof_obligations {
        let prover_lower = po.prover.to_lowercase();

        // Try to match proof obligation prover to repo commands
        let check_name = format!("spec_proof_{}", prover_lower);

        if prover_lower.contains("z3") {
            if let Some(ref verify_cmd) = repo.verify_cmd {
                checks.push(run_cmd(&check_name, verify_cmd, &repo.path)?);
            } else if let Some(ref proof_file) = po.proof_file {
                // No verify_cmd configured — check that the proof file at least exists
                let exists = repo.path.join(proof_file).exists();
                checks.push(CheckResult {
                    name: check_name,
                    passed: exists,
                    stdout: if exists {
                        format!("Proof file '{}' exists (no verify_cmd to run)", proof_file)
                    } else {
                        format!(
                            "Proof file '{}' required by spec but does not exist",
                            proof_file
                        )
                    },
                    stderr: String::new(),
                    exit_code: if exists { 0 } else { 1 },
                    duration_secs: 0.0,
                    findings: Vec::new(),
                });
            }
        } else if prover_lower.contains("rocq") || prover_lower.contains("coq") {
            if let Some(ref proofs_cmd) = repo.proofs_cmd {
                checks.push(run_cmd(&check_name, proofs_cmd, &repo.path)?);
            } else if let Some(ref proof_file) = po.proof_file {
                let exists = repo.path.join(proof_file).exists();
                checks.push(CheckResult {
                    name: check_name,
                    passed: exists,
                    stdout: if exists {
                        format!("Proof file '{}' exists (no proofs_cmd to run)", proof_file)
                    } else {
                        format!(
                            "Proof file '{}' required by spec but does not exist",
                            proof_file
                        )
                    },
                    stderr: String::new(),
                    exit_code: if exists { 0 } else { 1 },
                    duration_secs: 0.0,
                    findings: Vec::new(),
                });
            }
        } else {
            // Unknown prover — just check file existence
            if let Some(ref proof_file) = po.proof_file {
                let exists = repo.path.join(proof_file).exists();
                checks.push(CheckResult {
                    name: check_name,
                    passed: exists,
                    stdout: format!(
                        "Prover '{}': proof file '{}' {}",
                        po.prover,
                        proof_file,
                        if exists { "exists" } else { "missing" }
                    ),
                    stderr: String::new(),
                    exit_code: if exists { 0 } else { 1 },
                    duration_secs: 0.0,
                    findings: Vec::new(),
                });
            }
        }
    }

    Ok(checks)
}

/// Run security-focused checks for repos with security-sensitive changes.
///
/// Attempts `cargo audit` and `cargo deny check` if available. Missing tools
/// produce advisory-only (passing) results so the pipeline isn't blocked.
pub fn run_security_checks(repo: &RepoConfig) -> anyhow::Result<Vec<CheckResult>> {
    let mut checks = Vec::new();

    // cargo-audit: check for known vulnerabilities
    let audit = run_cmd("cargo_audit", "cargo audit", &repo.path);
    match audit {
        Ok(result) => checks.push(result),
        Err(_) => {
            checks.push(CheckResult {
                name: "cargo_audit".into(),
                passed: true,
                stdout: "cargo-audit not installed (advisory only)".into(),
                stderr: String::new(),
                exit_code: 0,
                duration_secs: 0.0,
                findings: Vec::new(),
            });
        }
    }

    // cargo-deny: check licenses and advisories
    let deny = run_cmd("cargo_deny", "cargo deny check", &repo.path);
    match deny {
        Ok(result) => checks.push(result),
        Err(_) => {
            checks.push(CheckResult {
                name: "cargo_deny".into(),
                passed: true,
                stdout: "cargo-deny not installed (advisory only)".into(),
                stderr: String::new(),
                exit_code: 0,
                duration_secs: 0.0,
                findings: Vec::new(),
            });
        }
    }

    Ok(checks)
}

fn run_cmd(name: &str, cmd: &str, cwd: &std::path::Path) -> anyhow::Result<CheckResult> {
    let check_start = Instant::now();
    tracing::info!(name, cmd, ?cwd, "running gate check");

    let output = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(cwd)
        .output()?;

    let duration = check_start.elapsed().as_secs_f64();

    let result = CheckResult {
        name: name.to_string(),
        passed: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        exit_code: output.status.code().unwrap_or(-1),
        duration_secs: duration,
        findings: Vec::new(),
    };

    if result.passed {
        tracing::info!(name, duration_secs = duration, "check passed");
    } else {
        tracing::warn!(
            name,
            exit_code = result.exit_code,
            duration_secs = duration,
            "check failed"
        );
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::default_checks;
    use std::path::PathBuf;

    fn test_repo_config() -> RepoConfig {
        RepoConfig {
            name: RepoName::new("test"),
            path: PathBuf::from("/tmp/nonexistent"),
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
    fn subsampled_cmd_differs_when_ratio_below_one() {
        let config = SubsampleConfig {
            enabled: true,
            gate1_ratio: 0.3,
            gate2_ratio: 1.0,
            gate3_ratio: 1.0,
            seed_strategy: "task-id".into(),
        };
        let original = "cargo test --release";
        let result = maybe_subsample(original, Some(&config), Some(42), |c| c.gate1_ratio);

        // With ratio 0.3, the command should be wrapped with env vars
        assert_ne!(result, original);
        assert!(result.contains("AUTOMATOR_SUBSAMPLE_SEED="));
        assert!(result.contains("AUTOMATOR_SUBSAMPLE_PARTITION="));
        assert!(result.contains(original));
    }

    #[test]
    fn no_subsampling_when_disabled() {
        let config = SubsampleConfig {
            enabled: false,
            gate1_ratio: 0.3,
            ..SubsampleConfig::default()
        };
        let original = "cargo test --release";
        let result = maybe_subsample(original, Some(&config), Some(42), |c| c.gate1_ratio);
        assert_eq!(result, original);
    }

    #[test]
    fn no_subsampling_when_config_is_none() {
        let original = "cargo test --release";
        let result = maybe_subsample(original, None, Some(42), |c| c.gate1_ratio);
        assert_eq!(result, original);
    }

    #[test]
    fn no_subsampling_when_task_id_is_none() {
        let config = SubsampleConfig {
            enabled: true,
            gate1_ratio: 0.3,
            ..SubsampleConfig::default()
        };
        let original = "cargo test --release";
        let result = maybe_subsample(original, Some(&config), None, |c| c.gate1_ratio);
        assert_eq!(result, original);
    }

    #[test]
    fn gate2_ratio_passthrough_at_full_coverage() {
        let config = SubsampleConfig {
            enabled: true,
            gate1_ratio: 0.3,
            gate2_ratio: 1.0,
            ..SubsampleConfig::default()
        };
        let original = "cargo test --release";
        // Gate 2 uses gate2_ratio=1.0, so the command should pass through unmodified
        let result = maybe_subsample(original, Some(&config), Some(42), |c| c.gate2_ratio);
        assert_eq!(result, original);
    }

    #[test]
    fn spec_compliance_check_passes_when_no_issues() {
        let spec = crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/lib.rs".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let changed = vec!["src/lib.rs".into()];
        let result =
            run_spec_compliance_check(&spec, &changed, std::path::Path::new("/nonexistent"));
        assert!(result.passed);
        assert_eq!(result.name, "spec_compliance");
    }

    #[test]
    fn spec_compliance_check_warns_missing_file() {
        let spec = crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/lib.rs".into(), "src/missing.rs".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let changed = vec!["src/lib.rs".into()];
        let result =
            run_spec_compliance_check(&spec, &changed, std::path::Path::new("/nonexistent"));
        // Warnings don't fail the check — only errors do
        assert!(result.passed);
        assert!(result.stdout.contains("src/missing.rs"));
    }

    #[test]
    fn spec_compliance_check_fails_missing_proof() {
        let spec = crate::spec::Spec {
            proof_obligations: vec![crate::spec::ProofObligation {
                property: "test".into(),
                prover: "Z3".into(),
                proof_file: Some("proofs/missing.z3".into()),
            }],
            ..Default::default()
        };
        let result =
            run_spec_compliance_check(&spec, &[], std::path::Path::new("/nonexistent-repo-root"));
        assert!(!result.passed);
        assert!(result.stdout.contains("missing.z3"));
    }

    #[test]
    fn spec_proof_checks_no_obligations() {
        let spec = crate::spec::Spec::default();
        let repo = RepoConfig {
            name: RepoName::new("test"),
            path: std::path::PathBuf::from("/tmp"),
            build_cmd: "true".into(),
            test_cmd: "true".into(),
            fmt_cmd: "true".into(),
            lint_cmd: "true".into(),
            verify_cmd: None,
            proofs_cmd: None,
            claude_md: None,
            safety_target: None,
            ci: None,
            checks: default_checks(),
            mutants: None,
            trust: None,
        };
        let checks = run_spec_proof_checks(&spec, &repo).unwrap();
        assert!(checks.is_empty());
    }

    #[test]
    fn different_tasks_get_different_seeds() {
        let config = SubsampleConfig {
            enabled: true,
            gate1_ratio: 0.5,
            ..SubsampleConfig::default()
        };
        let original = "cargo test";
        let result1 = maybe_subsample(original, Some(&config), Some(1), |c| c.gate1_ratio);
        let result2 = maybe_subsample(original, Some(&config), Some(2), |c| c.gate1_ratio);

        // Both should be subsampled but with different seeds
        assert_ne!(result1, original);
        assert_ne!(result2, original);
        assert!(result1.contains("SEED=1"));
        assert!(result2.contains("SEED=2"));
    }

    // ─── Configurable checks tests ──────────────────────────────────────

    #[test]
    fn default_repo_has_three_checks() {
        let repo = test_repo_config();
        assert_eq!(repo.checks.len(), 3);
        assert_eq!(repo.checks[0], "cargo_fmt");
        assert_eq!(repo.checks[1], "cargo_clippy");
        assert_eq!(repo.checks[2], "cargo_test");
    }

    #[test]
    fn repo_with_expanded_checks() {
        let mut repo = test_repo_config();
        repo.checks = vec![
            "cargo_fmt".into(),
            "cargo_clippy".into(),
            "cargo_test".into(),
            "cargo_audit".into(),
            "cargo_deny".into(),
            "cargo_mutants".into(),
        ];
        assert_eq!(repo.checks.len(), 6);
        assert!(repo.checks.contains(&"cargo_audit".to_string()));
        assert!(repo.checks.contains(&"cargo_deny".to_string()));
        assert!(repo.checks.contains(&"cargo_mutants".to_string()));
    }

    // ─── Audit findings parsing tests ───────────────────────────────────

    #[test]
    fn parse_audit_json_findings() {
        let json = r#"{
            "vulnerabilities": {
                "found": 2,
                "list": [
                    {
                        "advisory": {
                            "id": "RUSTSEC-2024-0001",
                            "title": "Buffer overflow in foo",
                            "cvss": 9.1
                        }
                    },
                    {
                        "advisory": {
                            "id": "RUSTSEC-2024-0002",
                            "title": "Denial of service in bar",
                            "cvss": 5.0
                        }
                    }
                ]
            }
        }"#;

        let findings = parse_audit_findings(json);
        // 2 advisories + 1 summary = 3
        assert_eq!(findings.len(), 3);

        // First advisory: CVSS 9.1 -> error
        assert_eq!(findings[0].category, "advisory");
        assert_eq!(findings[0].severity, "error");
        assert!(findings[0].message.contains("RUSTSEC-2024-0001"));
        assert_eq!(findings[0].value, Some(9.1));

        // Second advisory: CVSS 5.0 -> warning
        assert_eq!(findings[1].severity, "warning");
        assert_eq!(findings[1].value, Some(5.0));

        // Summary
        assert_eq!(findings[2].category, "summary");
        assert_eq!(findings[2].value, Some(2.0));
    }

    #[test]
    fn parse_audit_text_findings() {
        let text = "Crate: foo\nRUSTSEC-2024-0001: Some issue\nOther line\n";
        let findings = parse_audit_findings(text);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].message.contains("RUSTSEC-2024-0001"));
    }

    #[test]
    fn parse_audit_empty_output() {
        let findings = parse_audit_findings("");
        assert!(findings.is_empty());
    }

    // ─── Deny findings parsing tests ────────────────────────────────────

    #[test]
    fn parse_deny_error_findings() {
        let output =
            "error[L002]: license is DENIED for crate foo\nwarning[A001]: advisory found\n";
        let findings = parse_deny_findings(output);
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].severity, "error");
        assert_eq!(findings[0].category, "policy_violation");
        assert_eq!(findings[1].severity, "warning");
        assert_eq!(findings[1].category, "policy_warning");
    }

    #[test]
    fn parse_deny_clean_output() {
        let output = "advisories ok, bans ok, licenses ok, sources ok\n";
        let findings = parse_deny_findings(output);
        assert!(findings.is_empty());
    }

    // ─── Mutation findings parsing tests ────────────────────────────────

    #[test]
    fn parse_mutants_survival_rate() {
        let output = "42 mutants tested: 35 killed, 7 survived\n";
        let (rate, findings) = parse_mutants_findings(output, 20.0);
        let rate = rate.unwrap();
        // 7/42 = 16.67%
        assert!(rate > 16.0 && rate < 17.0);
        assert!(!findings.is_empty());
        // Should have a summary finding
        assert!(findings.iter().any(|f| f.category == "mutation_summary"));
        // 16.67% < 20% threshold, so no warning
        assert!(
            findings
                .iter()
                .all(|f| f.category != "mutation_survival_high")
        );
    }

    #[test]
    fn parse_mutants_high_survival_warns() {
        let output = "10 mutants tested: 5 killed, 5 survived\n";
        let (rate, findings) = parse_mutants_findings(output, 20.0);
        let rate = rate.unwrap();
        // 5/10 = 50%
        assert!((rate - 50.0).abs() < 0.1);
        // Should have a warning about high survival
        assert!(
            findings
                .iter()
                .any(|f| f.category == "mutation_survival_high")
        );
    }

    #[test]
    fn parse_mutants_no_output() {
        let (rate, findings) = parse_mutants_findings("", 20.0);
        assert!(rate.is_none());
        assert!(findings.iter().any(|f| f.category == "mutation_parse"));
    }

    // ─── Check timing tests ────────────────────────────────────────────

    #[test]
    fn check_result_has_duration() {
        let result = CheckResult {
            name: "test".into(),
            passed: true,
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
            duration_secs: 1.5,
            findings: Vec::new(),
        };
        assert!((result.duration_secs - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn check_result_default_duration_is_zero() {
        // Verify that serde default gives 0.0
        let json = r#"{"name":"test","passed":true,"stdout":"","stderr":"","exit_code":0}"#;
        let result: CheckResult = serde_json::from_str(json).unwrap();
        assert!((result.duration_secs - 0.0).abs() < f64::EPSILON);
        assert!(result.findings.is_empty());
    }

    // ─── Structured gate results tests ──────────────────────────────────

    #[test]
    fn gate_report_is_structured() {
        let report = GateReport {
            level: GateLevel::Quality,
            checks: vec![
                CheckResult {
                    name: "cargo_fmt".into(),
                    passed: true,
                    stdout: "ok".into(),
                    stderr: String::new(),
                    exit_code: 0,
                    duration_secs: 0.5,
                    findings: Vec::new(),
                },
                CheckResult {
                    name: "cargo_audit".into(),
                    passed: true,
                    stdout: "{}".into(),
                    stderr: String::new(),
                    exit_code: 0,
                    duration_secs: 2.3,
                    findings: vec![CheckFinding {
                        category: "summary".into(),
                        severity: "info".into(),
                        message: "0 vulnerabilities".into(),
                        value: Some(0.0),
                    }],
                },
            ],
            passed: true,
            duration_secs: 2.8,
        };

        // Gate results are structured data: each check has timing and findings
        assert_eq!(report.checks.len(), 2);
        assert!((report.checks[0].duration_secs - 0.5).abs() < f64::EPSILON);
        assert!((report.checks[1].duration_secs - 2.3).abs() < f64::EPSILON);
        assert_eq!(report.checks[1].findings.len(), 1);
        assert_eq!(report.checks[1].findings[0].category, "summary");

        // Can serialize to JSON for dashboard display
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("duration_secs"));
        assert!(json.contains("findings"));
        assert!(json.contains("cargo_audit"));
    }

    #[test]
    fn check_finding_serialization() {
        let finding = CheckFinding {
            category: "advisory".into(),
            severity: "error".into(),
            message: "RUSTSEC-2024-0001: Buffer overflow".into(),
            value: Some(9.1),
        };
        let json = serde_json::to_string(&finding).unwrap();
        assert!(json.contains("advisory"));
        assert!(json.contains("9.1"));

        let parsed: CheckFinding = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.category, "advisory");
        assert_eq!(parsed.value, Some(9.1));
    }

    // ─── Extract number helper tests ────────────────────────────────────

    #[test]
    fn extract_number_before_keyword() {
        assert_eq!(
            extract_number_before("42 mutants tested", "mutants tested"),
            Some(42)
        );
        assert_eq!(extract_number_before("7 survived", "survived"), Some(7));
        assert_eq!(extract_number_before("no numbers here", "survived"), None);
        assert_eq!(
            extract_number_before("35 killed, 7 survived", "survived"),
            Some(7)
        );
    }
}
