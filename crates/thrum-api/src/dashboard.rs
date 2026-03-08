//! Embedded web dashboard served via HTMX.
//!
//! All HTML templates are compiled into the binary via `include_str!`.
//! The dashboard polls partial endpoints that return HTML fragments,
//! keeping interactivity server-driven with zero JS build step.

use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use serde::Deserialize;
use std::fmt::Write as FmtWrite;
use std::sync::Arc;
use thrum_core::repo::ReposConfig;
use thrum_core::task::{CheckResult, GateReport, TaskId, TaskStatus};
use thrum_core::telemetry::{TraceFilter, TraceReader};
use thrum_core::trust::{RiskLevel, TrustAssessment};
use thrum_db::budget_store::BudgetStore;
use thrum_db::memory_store::MemoryStore;
use thrum_db::task_store::TaskStore;

use thrum_core::event::EventKind;

use crate::ApiState;

// ─── Embedded Assets ────────────────────────────────────────────────────

const DASHBOARD_HTML: &str = include_str!("../assets/dashboard.html");
const STYLE_CSS: &str = include_str!("../assets/style.css");
const LIVE_HTML: &str = include_str!("../assets/live.html");
const LIVE_CSS: &str = include_str!("../assets/live.css");
const REVIEW_HTML: &str = include_str!("../assets/review.html");
const REVIEW_CSS: &str = include_str!("../assets/review.css");
const HELP_HTML: &str = include_str!("../assets/help.html");
const HELP_CSS: &str = include_str!("../assets/help.css");
const FAVICON_SVG: &str = include_str!("../assets/favicon.svg");

// ─── Router ─────────────────────────────────────────────────────────────

/// Build the dashboard sub-router.
///
/// Mount this on the main router alongside the JSON API.
pub fn dashboard_router() -> Router<Arc<ApiState>> {
    Router::new()
        .route("/dashboard", get(index))
        .route("/dashboard/help", get(help_page))
        .route("/dashboard/docs", get(help_page))
        .route("/dashboard/live", get(live_index))
        .route("/dashboard/assets/style.css", get(stylesheet))
        .route("/dashboard/assets/live.css", get(live_stylesheet))
        .route("/dashboard/assets/review.css", get(review_stylesheet))
        .route("/dashboard/assets/help.css", get(help_stylesheet))
        .route("/dashboard/assets/favicon.svg", get(favicon))
        .route("/dashboard/partials/status", get(status_partial))
        .route("/dashboard/partials/tasks", get(tasks_partial))
        .route("/dashboard/partials/activity", get(activity_partial))
        .route("/dashboard/partials/budget", get(budget_partial))
        .route("/dashboard/partials/memory", get(memory_partial))
        .route(
            "/dashboard/partials/task-detail/{id}",
            get(task_detail_partial),
        )
        .route("/dashboard/tasks/create", post(create_task_action))
        .route("/dashboard/tasks/{id}/approve", post(approve_action))
        .route("/dashboard/tasks/{id}/reject", post(reject_action))
        .route("/dashboard/tasks/{id}/edit", post(edit_task_action))
        .route("/dashboard/tasks/{id}/status", post(set_status_action))
        .route("/dashboard/tasks/{id}/delete", post(delete_task_action))
        .route("/dashboard/tasks/{id}/retry", post(retry_task_action))
        .route("/dashboard/tasks/bulk-approve", post(bulk_approve_action))
        .route("/dashboard/tasks/{id}/review", get(review_page))
        .route(
            "/dashboard/tasks/{id}/review/diff",
            get(review_diff_partial),
        )
        .route("/dashboard/memory/clear", post(clear_memory_action))
        .route("/dashboard/memory/decay", post(decay_memory_action))
        .route("/dashboard/budget/update", post(update_budget_action))
        .route("/dashboard/partials/config", get(config_partial))
        .route(
            "/dashboard/partials/traceability",
            get(traceability_partial),
        )
        .route("/dashboard/tasks/{id}/spec", post(update_spec_action))
        .route(
            "/dashboard/partials/dependencies",
            get(dependencies_partial),
        )
        .route("/dashboard/a2a/send", post(a2a_send_action))
        .route(
            "/dashboard/partials/task-sessions/{id}",
            get(task_sessions_partial),
        )
        .route(
            "/dashboard/partials/session-log/{id}/{filename}",
            get(session_log_partial),
        )
        // JSON API endpoints for surgical DOM updates (no full HTML round-trip)
        .route("/dashboard/api/status", get(status_json))
        .route("/dashboard/api/budget", get(budget_json))
}

// ─── Page & Assets ──────────────────────────────────────────────────────

async fn index() -> Html<&'static str> {
    Html(DASHBOARD_HTML)
}

async fn live_index() -> Html<&'static str> {
    Html(LIVE_HTML)
}

async fn stylesheet() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
        .into_response()
}

async fn live_stylesheet() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        LIVE_CSS,
    )
        .into_response()
}

async fn review_stylesheet() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        REVIEW_CSS,
    )
        .into_response()
}

async fn help_stylesheet() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        HELP_CSS,
    )
        .into_response()
}

async fn favicon() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "image/svg+xml")],
        FAVICON_SVG,
    )
        .into_response()
}

/// GET /dashboard/help (and /dashboard/docs) — self-contained pipeline reference.
async fn help_page() -> Html<&'static str> {
    Html(HELP_HTML)
}

// ─── Review Page ────────────────────────────────────────────────────────

/// GET /dashboard/tasks/{id}/review — full-page review for approval decisions.
async fn review_page(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let task = store
        .get(&TaskId(id))?
        .ok_or_else(|| DashboardError(format!("task {id} not found")))?;

    // Extract the checkpoint summary from AwaitingApproval status
    let summary = match &task.status {
        TaskStatus::AwaitingApproval { summary } => summary.clone(),
        _ => {
            return Err(DashboardError(format!(
                "task {} is '{}', review page only available for awaiting-approval tasks",
                id,
                task.status.label()
            )));
        }
    };

    // TODO: Load convergence records once convergence_store is implemented
    let _failure_records: Vec<()> = Vec::new();

    // Load memory entries for this task's repo
    let memory_store = MemoryStore::new(db);
    let memories = memory_store
        .query_for_task(&task.repo, 20)
        .unwrap_or_default();

    // Build the review content HTML
    let mut content = String::with_capacity(8192);

    // ── Review Header
    let title_esc = escape_html(&task.title);
    let repo_esc = escape_html(&task.repo.to_string());
    let created = task.created_at.format("%Y-%m-%d %H:%M UTC").to_string();
    let _ = write!(
        content,
        "<div class=\"review-header\">\
         <div class=\"task-title\">TASK-{id:04}: {title_esc}</div>\
         <div class=\"task-meta\">\
         <span><span class=\"badge badge-awaiting-approval\">awaiting-approval</span></span>\
         <span>Repo: <strong>{repo_esc}</strong></span>\
         <span>Retries: <strong>{retries}</strong></span>\
         <span>Created: {created}</span>\
         </div></div>",
        retries = task.retry_count,
    );

    // ── Delta Summary (parsed from diff_summary or show placeholder)
    render_delta_summary(&mut content, &summary.diff_summary);

    // ── Task Description & Acceptance Criteria
    render_description_section(&mut content, &task);

    // ── Agent Reviewer Output
    render_reviewer_section(&mut content, &summary.reviewer_output);

    // ── Diff View (loaded via HTMX from the diff partial endpoint)
    let _ = write!(
        content,
        "<div class=\"review-section\">\
         <div class=\"section-header\" onclick=\"toggleSection('diff-body')\">\
         <h3>Diff</h3>\
         <button class=\"toggle-btn\">&#x25BC;</button>\
         </div>\
         <div class=\"section-body\" id=\"diff-body\">\
         <div class=\"diff-view\" \
              hx-get=\"/dashboard/tasks/{id}/review/diff\" \
              hx-trigger=\"load\" \
              hx-indicator=\"#action-indicator\">\
         <div class=\"diff-empty\">Loading diff...</div>\
         </div></div></div>",
    );

    // ── Trust Assessment
    if let Some(ref trust) = summary.trust_assessment {
        render_trust_assessment(&mut content, trust);
    }

    // ── Gate Reports
    render_gate_reports_section(&mut content, &summary.gate1_report, &summary.gate2_report);

    // ── Memory Context
    render_memory_section(&mut content, &memories);

    // ── Convergence Status (stub until convergence_store exists)
    if task.retry_count > 0 {
        let _ = write!(
            content,
            "<div class=\"review-section\">\
             <div class=\"section-header\">Convergence</div>\
             <div class=\"convergence-info\">Retry count: {}</div>\
             </div>",
            task.retry_count,
        );
    }

    // ── Approve / Reject Actions
    let _ = write!(
        content,
        "<div class=\"review-actions\">\
         <h3>Decision</h3>\
         <div id=\"action-result\"></div>\
         <form id=\"reject-form\" \
               hx-post=\"/dashboard/tasks/{id}/reject\" \
               hx-target=\"#action-result\" \
               hx-swap=\"innerHTML\">\
         <textarea name=\"feedback\" \
                   placeholder=\"Feedback for the agent (required for rejection, optional for approval)...\"></textarea>\
         <div class=\"action-buttons\">\
         <button type=\"button\" class=\"btn btn-approve btn-lg\" id=\"approve-btn\" \
                 hx-post=\"/dashboard/tasks/{id}/approve\" \
                 hx-target=\"#action-result\" \
                 hx-swap=\"innerHTML\" \
                 hx-indicator=\"#action-indicator\">Approve</button>\
         <button type=\"submit\" class=\"btn btn-reject btn-lg\" \
                 hx-indicator=\"#action-indicator\">Reject</button>\
         </div></form></div>",
    );

    // Embed the content into the review template
    let page = REVIEW_HTML.replace("{{REVIEW_CONTENT}}", &content);
    Ok(Html(page))
}

/// GET /dashboard/tasks/{id}/review/diff — HTMX partial returning syntax-colored diff.
async fn review_diff_partial(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let task = store
        .get(&TaskId(id))?
        .ok_or_else(|| DashboardError(format!("task {id} not found")))?;

    if !task.status.is_reviewable() {
        return Ok(Html(
            "<div class=\"diff-empty\">Diff not available for this task status</div>".into(),
        ));
    }

    // Try to fetch the live diff from the git repo
    let diff_text = state
        .config_path
        .as_ref()
        .and_then(|path| thrum_core::repo::ReposConfig::load(path).ok())
        .and_then(|repos_config| repos_config.get(&task.repo).cloned())
        .and_then(|repo_config| thrum_runner::git::GitRepo::open(&repo_config.path).ok())
        .and_then(|git_repo| {
            let branch = task.branch_name();
            git_repo.diff_patch_for_branch(&branch).ok()
        })
        .unwrap_or_default();

    if diff_text.is_empty() {
        return Ok(Html(
            "<div class=\"diff-empty\">No diff available (branch may not exist or repo config not set)</div>".into(),
        ));
    }

    // Render diff with +/- coloring
    let mut html = String::with_capacity(diff_text.len() * 2);
    html.push_str("<pre>");
    for line in diff_text.lines() {
        let escaped = escape_html(line);
        if line.starts_with("diff --git")
            || line.starts_with("index ")
            || line.starts_with("+++")
            || line.starts_with("---")
        {
            let _ = write!(
                html,
                "<span class=\"diff-line diff-line-file\">{escaped}</span>"
            );
        } else if line.starts_with("@@") {
            let _ = write!(
                html,
                "<span class=\"diff-line diff-line-hunk\">{escaped}</span>"
            );
        } else if line.starts_with('+') {
            let _ = write!(
                html,
                "<span class=\"diff-line diff-line-add\">{escaped}</span>"
            );
        } else if line.starts_with('-') {
            let _ = write!(
                html,
                "<span class=\"diff-line diff-line-del\">{escaped}</span>"
            );
        } else {
            let _ = write!(html, "<span class=\"diff-line\">{escaped}</span>");
        }
    }
    html.push_str("</pre>");
    Ok(Html(html))
}

// ─── Review Page Render Helpers ─────────────────────────────────────────

/// Render delta summary statistics (files changed, insertions, deletions).
fn render_delta_summary(buf: &mut String, diff_summary: &str) {
    // Parse counts from diff_summary if available, otherwise show defaults
    let (files, insertions, deletions) = parse_diff_stats(diff_summary);

    let _ = write!(
        buf,
        "<div class=\"delta-summary\">\
         <div class=\"delta-stat files\">\
         <div class=\"stat-value\">{files}</div>\
         <div class=\"stat-label\">Files Changed</div>\
         </div>\
         <div class=\"delta-stat insertions\">\
         <div class=\"stat-value\">+{insertions}</div>\
         <div class=\"stat-label\">Insertions</div>\
         </div>\
         <div class=\"delta-stat deletions\">\
         <div class=\"stat-value\">-{deletions}</div>\
         <div class=\"stat-label\">Deletions</div>\
         </div></div>",
    );
}

/// Parse "X files changed, Y insertions(+), Z deletions(-)" from a diff summary.
fn parse_diff_stats(summary: &str) -> (usize, usize, usize) {
    if summary.is_empty() {
        return (0, 0, 0);
    }

    let mut files = 0usize;
    let mut insertions = 0usize;
    let mut deletions = 0usize;

    for word_pair in summary.split(',') {
        let trimmed = word_pair.trim();
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2
            && let Ok(n) = parts[0].parse::<usize>()
        {
            if trimmed.contains("file") {
                files = n;
            } else if trimmed.contains("insertion") {
                insertions = n;
            } else if trimmed.contains("deletion") {
                deletions = n;
            }
        }
    }

    (files, insertions, deletions)
}

/// Render the task description and acceptance criteria section.
fn render_description_section(buf: &mut String, task: &thrum_core::task::Task) {
    let desc_esc = escape_html(&task.description);
    buf.push_str(
        "<div class=\"review-section\">\
         <div class=\"section-header\" onclick=\"toggleSection('desc-body')\">\
         <h3>Task Description &amp; Acceptance Criteria</h3>\
         <button class=\"toggle-btn\">&#x25BC;</button>\
         </div><div class=\"section-body\" id=\"desc-body\"><div class=\"review-text\">",
    );

    // Description
    let _ = write!(buf, "<p>{desc_esc}</p>");

    // Verification-tagged criteria (preferred display)
    if !task.tagged_criteria.is_empty() {
        let (verified, failed, pending, total) =
            thrum_core::verification::verification_summary(&task.tagged_criteria);
        let _ = write!(
            buf,
            "<h4 style=\"margin-top:12px;font-size:12px;color:var(--text-muted);\
                       text-transform:uppercase;letter-spacing:1px;\">Acceptance Criteria \
             <span style=\"font-weight:normal;\">({verified}/{total} verified</span>)</h4>\
             <ul class=\"criteria-list\" style=\"list-style:none;padding-left:0;\">",
        );
        let _ = (failed, pending); // used in summary above
        for tc in &task.tagged_criteria {
            let (icon, color) = match tc.status_label() {
                "verified" => ("&#x2705;", "#22c55e"),
                "failed" => ("&#x274c;", "#ef4444"),
                _ => ("&#x23f3;", "#a3a3a3"),
            };
            let desc_esc = escape_html(&tc.description);
            let tag = tc.tag.as_tag_str();
            let _ = write!(
                buf,
                "<li style=\"padding:4px 0;\">\
                 <span style=\"color:{color};\">{icon}</span> \
                 {desc_esc} \
                 <span style=\"font-size:11px;padding:1px 6px;border-radius:3px;\
                              background:var(--bg-secondary);color:var(--text-muted);\">\
                 {tag}</span>",
            );
            // Show verification details if any
            if !tc.verifications.is_empty() {
                buf.push_str(
                    "<ul style=\"margin:2px 0 0 24px;font-size:11px;\
                                color:var(--text-muted);list-style:none;\">",
                );
                for v in &tc.verifications {
                    let v_icon = if v.passed { "&#x2714;" } else { "&#x2718;" };
                    let check_esc = escape_html(&v.check_name);
                    let _ = write!(buf, "<li>{v_icon} {check_esc}</li>");
                }
                buf.push_str("</ul>");
            }
            buf.push_str("</li>");
        }
        buf.push_str("</ul>");
    } else if !task.acceptance_criteria.is_empty() {
        // Fallback: plain string criteria (no tags yet)
        buf.push_str(
            "<h4 style=\"margin-top:12px;font-size:12px;color:var(--text-muted);\
                       text-transform:uppercase;letter-spacing:1px;\">Acceptance Criteria</h4>\
                       <ul class=\"criteria-list\">",
        );
        for criterion in &task.acceptance_criteria {
            let c_esc = escape_html(criterion);
            let _ = write!(buf, "<li>{c_esc}</li>");
        }
        buf.push_str("</ul>");
    }

    // ── Spec section (view + inline edit) ──
    if let Some(ref spec) = task.spec {
        let _ = write!(
            buf,
            "<details style=\"margin:8px 0;\"><summary style=\"cursor:pointer;font-weight:600;\">\
             &#x1F4CB; Structured Spec: {}</summary>\
             <div style=\"margin:8px 0;font-size:12px;white-space:pre-wrap;background:var(--bg-secondary);\
             padding:8px;border-radius:4px;max-height:300px;overflow-y:auto;\">{}</div>",
            escape_html(&spec.title),
            escape_html(&spec.to_markdown()),
        );
        let toml_content = spec.to_toml().unwrap_or_default();
        let _ = write!(
            buf,
            "<form hx-post=\"/dashboard/tasks/{}/spec\" hx-target=\"closest .review-section\" \
             hx-swap=\"outerHTML\" style=\"margin-top:8px;\">\
             <textarea name=\"spec_toml\" rows=\"10\" \
             style=\"width:100%;font-family:monospace;font-size:11px;background:var(--bg-secondary);\
             color:var(--text-primary);border:1px solid var(--border-color);border-radius:4px;padding:4px;\">\
             {}</textarea>\
             <button type=\"submit\" style=\"margin-top:4px;\" class=\"btn btn-sm\">Update Spec</button>\
             </form>",
            task.id.0,
            escape_html(&toml_content),
        );
        buf.push_str("</details>");
    } else {
        let _ = write!(
            buf,
            "<details style=\"margin:8px 0;\"><summary style=\"cursor:pointer;font-size:12px;\
             color:var(--text-muted);\">&#x1F4CB; Add Structured Spec</summary>\
             <form hx-post=\"/dashboard/tasks/{}/spec\" hx-target=\"closest .review-section\" \
             hx-swap=\"outerHTML\" style=\"margin-top:8px;\">\
             <textarea name=\"spec_toml\" rows=\"8\" placeholder='title = \"...\"\ncontext = \"...\"\n\n\
             [[requirements]]\nid = \"REQ-001\"\ndescription = \"...\"\n\n[design]\napproach = \"...\"' \
             style=\"width:100%;font-family:monospace;font-size:11px;background:var(--bg-secondary);\
             color:var(--text-primary);border:1px solid var(--border-color);border-radius:4px;padding:4px;\">\
             </textarea>\
             <button type=\"submit\" style=\"margin-top:4px;\" class=\"btn btn-sm\">Set Spec</button>\
             </form></details>",
            task.id.0,
        );
    }

    buf.push_str("</div></div></div>");
}

/// Render the agent reviewer output section.
fn render_reviewer_section(buf: &mut String, reviewer_output: &str) {
    buf.push_str(
        "<div class=\"review-section\">\
         <div class=\"section-header\" onclick=\"toggleSection('reviewer-body')\">\
         <h3>Agent Reviewer Insights</h3>\
         <button class=\"toggle-btn\">&#x25BC;</button>\
         </div><div class=\"section-body\" id=\"reviewer-body\">",
    );

    if reviewer_output.is_empty() {
        buf.push_str("<div class=\"diff-empty\">No reviewer output available</div>");
    } else {
        let output_esc = escape_html(reviewer_output);
        let _ = write!(buf, "<div class=\"reviewer-output\">{output_esc}</div>");
    }

    buf.push_str("</div></div>");
}

/// Render trust assessment section for the review page.
fn render_trust_assessment(buf: &mut String, assessment: &TrustAssessment) {
    let risk_class = risk_css_class(assessment.overall_risk);
    let risk_label = assessment.overall_risk.to_string();

    let _ = write!(
        buf,
        "<div class=\"review-section trust-section\">\
         <div class=\"section-header\">\
         <h3>Trust Boundary Assessment</h3>\
         <span class=\"badge-trust {risk_class}\">{risk_label}</span>\
         </div><div class=\"section-body\">",
    );

    if assessment.requires_human_review {
        let _ = write!(
            buf,
            "<div class=\"trust-warning\">\
             &#x26A0; High-risk files changed — manual review required. \
             This task cannot be batch-approved.</div>",
        );
    }
    if assessment.triggers_security_checks {
        let _ = write!(
            buf,
            "<div class=\"trust-info\">\
             &#x1F50D; Security-sensitive files changed — extra security checks triggered.</div>",
        );
    }

    if !assessment.file_risks.is_empty() {
        let _ = write!(
            buf,
            "<table class=\"trust-file-table\">\
             <thead><tr><th>File</th><th>Risk</th></tr></thead><tbody>",
        );
        for (file, risk) in &assessment.file_risks {
            let cls = risk_css_class(*risk);
            let file_esc = escape_html(file);
            let _ = write!(
                buf,
                "<tr><td><code>{file_esc}</code></td>\
                 <td><span class=\"badge-trust {cls}\">{risk}</span></td></tr>",
            );
        }
        let _ = write!(buf, "</tbody></table>");
    }

    let _ = write!(buf, "</div></div>");
}

/// CSS class for a risk level.
fn risk_css_class(level: RiskLevel) -> &'static str {
    match level {
        RiskLevel::HighRisk => "risk-high",
        RiskLevel::SecuritySensitive => "risk-security",
        RiskLevel::Standard => "risk-standard",
        RiskLevel::AutoOk => "risk-auto-ok",
    }
}

/// Render gate reports section with expandable check details.
fn render_gate_reports_section(
    buf: &mut String,
    gate1_report: &GateReport,
    gate2_report: &Option<GateReport>,
) {
    buf.push_str(
        "<div class=\"review-section\">\
         <div class=\"section-header\" onclick=\"toggleSection('gates-body')\">\
         <h3>Gate Reports</h3>\
         <button class=\"toggle-btn\">&#x25BC;</button>\
         </div><div class=\"section-body\" id=\"gates-body\">",
    );

    render_single_gate_report(buf, gate1_report, "g1");

    if let Some(g2) = gate2_report {
        render_single_gate_report(buf, g2, "g2");
    }

    buf.push_str("</div></div>");
}

/// Render a single gate report with its checks.
fn render_single_gate_report(buf: &mut String, report: &GateReport, prefix: &str) {
    let status_class = if report.passed {
        "gate-passed"
    } else {
        "gate-failed"
    };
    let status_icon = if report.passed { "PASSED" } else { "FAILED" };

    let _ = write!(
        buf,
        "<div class=\"gate-report\">\
         <div class=\"gate-header\">\
         <span class=\"gate-label {status_class}\">{level} — {status_icon}</span>\
         <span class=\"gate-duration\">{duration:.1}s</span>\
         </div><ul class=\"check-list\">",
        level = report.level,
        duration = report.duration_secs,
    );

    for (i, check) in report.checks.iter().enumerate() {
        render_check_item(buf, check, prefix, i);
    }

    buf.push_str("</ul></div>");
}

/// Render a single check result item with expandable stdout/stderr.
fn render_check_item(buf: &mut String, check: &CheckResult, prefix: &str, index: usize) {
    let status_class = if check.passed {
        "check-pass"
    } else {
        "check-fail"
    };
    let icon = if check.passed { "&#x2714;" } else { "&#x2718;" };
    let name_esc = escape_html(&check.name);
    let output_id = format!("{prefix}-check-{index}");

    let _ = write!(
        buf,
        "<li class=\"check-item\">\
         <span class=\"check-icon {status_class}\">{icon}</span>\
         <span class=\"check-name {status_class}\">{name_esc}</span>\
         <span style=\"margin-left:8px;font-size:11px;color:var(--text-muted);\">\
         (exit code: {exit_code})</span>",
        exit_code = check.exit_code,
    );

    // Show expandable output if there's stdout or stderr
    let has_stdout = !check.stdout.is_empty();
    let has_stderr = !check.stderr.is_empty();
    if has_stdout || has_stderr {
        let _ = write!(
            buf,
            "<div class=\"check-output\">\
             <button class=\"check-output-toggle\" \
             onclick=\"document.getElementById('{output_id}').classList.toggle('expanded')\">\
             Show output</button>\
             <div class=\"check-output-content\" id=\"{output_id}\">"
        );
        if has_stdout {
            let stdout_esc = escape_html(&check.stdout);
            let _ = write!(buf, "<strong>stdout:</strong>\n{stdout_esc}");
        }
        if has_stdout && has_stderr {
            buf.push_str("\n\n");
        }
        if has_stderr {
            let stderr_esc = escape_html(&check.stderr);
            let _ = write!(buf, "<strong>stderr:</strong>\n{stderr_esc}");
        }
        buf.push_str("</div></div>");
    }

    buf.push_str("</li>");
}

/// Render the memory context section.
fn render_memory_section(buf: &mut String, memories: &[thrum_core::memory::MemoryEntry]) {
    buf.push_str(
        "<div class=\"review-section\">\
         <div class=\"section-header\" onclick=\"toggleSection('memory-body')\">\
         <h3>Memory Context</h3>\
         <button class=\"toggle-btn\">&#x25BC;</button>\
         </div><div class=\"section-body\" id=\"memory-body\">",
    );

    if memories.is_empty() {
        buf.push_str("<div class=\"memory-empty\">No memories recorded for this repo</div>");
    } else {
        buf.push_str("<div class=\"memory-list\">");
        for entry in memories {
            let category_label = entry.category.label();
            let content_esc = escape_html(&entry.content);
            let cat_detail = match &entry.category {
                thrum_core::memory::MemoryCategory::Error { error_type } => escape_html(error_type),
                thrum_core::memory::MemoryCategory::Pattern { pattern_name } => {
                    escape_html(pattern_name)
                }
                thrum_core::memory::MemoryCategory::Decision { alternatives } => {
                    let alts: Vec<String> = alternatives.iter().map(|a| escape_html(a)).collect();
                    alts.join(", ")
                }
                thrum_core::memory::MemoryCategory::Context { scope } => escape_html(scope),
            };
            let _ = write!(
                buf,
                "<div class=\"memory-entry\">\
                 <div class=\"memory-category {category_label}\">\
                 {category_label}: {cat_detail}</div>\
                 <div class=\"memory-content\">{content_esc}</div>\
                 </div>",
            );
        }
        buf.push_str("</div>");
    }

    buf.push_str("</div></div>");
}

// ─── Partials ───────────────────────────────────────────────────────────

/// Status counts summary — rendered as a row of cards.
async fn status_partial(
    State(state): State<Arc<ApiState>>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let counts = store.status_counts()?;

    let mut html = String::with_capacity(512);
    html.push_str("<div class=\"status-grid\">");

    // Group counts into meaningful categories
    let pending = counts.get("pending").copied().unwrap_or(0);
    let active = counts.get("claimed").copied().unwrap_or(0)
        + counts.get("implementing").copied().unwrap_or(0)
        + counts.get("reviewing").copied().unwrap_or(0)
        + counts.get("integrating").copied().unwrap_or(0);
    let approval = counts.get("awaiting-approval").copied().unwrap_or(0);
    let merged = counts.get("merged").copied().unwrap_or(0);
    let failed = counts.get("gate1-failed").copied().unwrap_or(0)
        + counts.get("gate2-failed").copied().unwrap_or(0)
        + counts.get("gate3-failed").copied().unwrap_or(0)
        + counts.get("rejected").copied().unwrap_or(0);

    write_card(&mut html, "pending", pending, "Pending");
    write_card(&mut html, "active", active, "Active");
    write_card(&mut html, "approval", approval, "Approval");
    write_card(&mut html, "merged", merged, "Merged");
    write_card(&mut html, "failed", failed, "Failed");

    html.push_str("</div>");
    Ok(Html(html))
}

fn write_card(buf: &mut String, class: &str, count: usize, label: &str) {
    let _ = write!(
        buf,
        "<div class=\"status-card {class}\">\
         <div class=\"count\">{count}</div>\
         <div class=\"label\">{label}</div>\
         </div>",
    );
}

/// Task queue table — full table body with action buttons and bulk approve bar.
async fn tasks_partial(State(state): State<Arc<ApiState>>) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let tasks = store.list(None, None)?;

    let mut html = String::with_capacity(4096);

    // Note: #task-action-result lives in the static HTML (dashboard.html)
    // OUTSIDE the morphed container, so action results persist across morph cycles.

    // Bulk approve bar for awaiting-approval tasks
    let awaiting: Vec<_> = tasks.iter().filter(|t| t.status.needs_human()).collect();
    if !awaiting.is_empty() {
        html.push_str(
            "<form class=\"bulk-bar\" \
             hx-post=\"/dashboard/tasks/bulk-approve\" \
             hx-target=\"#task-action-result\" \
             hx-swap=\"innerHTML\">",
        );
        let _ = write!(
            html,
            "<span class=\"bulk-label\">{} awaiting approval</span>",
            awaiting.len(),
        );
        for t in &awaiting {
            let _ = write!(
                html,
                "<label class=\"bulk-check\">\
                 <input type=\"checkbox\" name=\"task_ids\" value=\"{}\"> TASK-{:04}\
                 </label>",
                t.id.0, t.id.0,
            );
        }
        html.push_str(
            "<button type=\"submit\" class=\"btn btn-approve btn-sm\">Approve Selected</button>\
             </form>",
        );
    }

    if tasks.is_empty() {
        html.push_str("<div class=\"empty\">No tasks in queue</div>");
        return Ok(Html(html));
    }

    html.push_str("<table class=\"task-table\">");
    html.push_str(
        "<thead><tr>\
         <th>ID</th><th>Repo</th><th>Title</th><th>Status</th><th>Timeline</th><th>Retries</th><th>Actions</th>\
         </tr></thead><tbody>",
    );

    for task in &tasks {
        render_task_row_into(&mut html, task);
    }

    html.push_str("</tbody></table>");
    Ok(Html(html))
}

/// Activity log — recent pipeline-meaningful events (gate results, state
/// transitions, errors). Generic infrastructure traces are filtered out.
async fn activity_partial(
    State(state): State<Arc<ApiState>>,
) -> Result<Html<String>, DashboardError> {
    let reader = TraceReader::new(&state.trace_dir);
    let filter = TraceFilter {
        limit: Some(30),
        level: None,
        target_prefix: None,
        field_filter: None,
        pipeline_only: true,
    };

    let events = reader.read_events(&filter).unwrap_or_default();

    if events.is_empty() {
        return Ok(Html(
            "<div class=\"activity-log\">\
             <div class=\"empty\">No activity yet</div>\
             </div>"
                .into(),
        ));
    }

    let mut html = String::with_capacity(2048);
    html.push_str("<div class=\"activity-log\">");

    for event in &events {
        let level = event.level.as_deref().unwrap_or("info");
        let timestamp = event.timestamp.as_deref().unwrap_or("");
        // The tracing JSON format nests the message inside `fields.message`.
        // Fall back to extracting it from the fields object.
        let fields_message;
        let message = if let Some(msg) = event.message.as_deref() {
            msg
        } else if let Some(msg) = event.fields.get("message").and_then(|v| v.as_str()) {
            msg
        } else {
            // Build a summary from all fields as last resort
            fields_message = event.fields.to_string();
            fields_message.as_str()
        };
        let target = event.target.as_deref().unwrap_or("");

        // Show only HH:MM:SS portion for readability
        let short_time = if timestamp.len() >= 19 {
            &timestamp[11..19]
        } else {
            timestamp
        };

        let level_lower = level.to_lowercase();
        let time_esc = escape_html(short_time);
        let level_esc = escape_html(&level_lower);
        let msg_esc = escape_html(message);
        let target_esc = escape_html(target);
        let _ = write!(
            html,
            "<div class=\"log-entry\">\
             <span class=\"log-time\">{time_esc}</span>\
             <span class=\"log-level {level_esc}\">{level_esc}</span>\
             <span class=\"log-message\">{msg_esc}</span>\
             <span class=\"log-target\">{target_esc}</span>\
             </div>",
        );
    }

    html.push_str("</div>");
    Ok(Html(html))
}

// ─── Budget, Memory, Task Detail Partials ───────────────────────────────

/// Budget usage widget — shows spent/remaining/ceiling.
async fn budget_partial(
    State(state): State<Arc<ApiState>>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let budget_store = BudgetStore::new(db);
    let tracker = budget_store
        .load()?
        .unwrap_or_else(|| thrum_core::budget::BudgetTracker::new(1000.0));

    let spent = tracker.total_spent();
    let ceiling = tracker.ceiling_usd;
    let remaining = ceiling - spent;
    let pct = if ceiling > 0.0 {
        (spent / ceiling * 100.0).min(100.0)
    } else {
        0.0
    };

    let fill_class = if pct > 90.0 {
        "budget-bar-fill danger"
    } else if pct > 70.0 {
        "budget-bar-fill warning"
    } else {
        "budget-bar-fill"
    };
    Ok(Html(format!(
        "<div class=\"budget-widget\">\
         <div class=\"budget-header\">\
         <span class=\"budget-label\">Budget</span>\
         <span class=\"budget-numbers\">${spent:.2} / ${ceiling:.2} \
         <span class=\"budget-remaining\">(${remaining:.2} remaining)</span></span>\
         </div>\
         <div class=\"budget-bar\"><div class=\"{fill_class}\" style=\"width:{pct:.0}%\"></div></div>\
         <div id=\"budget-action-result\"></div>\
         <form class=\"budget-controls\" \
               hx-post=\"/dashboard/budget/update\" \
               hx-target=\"#budget-action-result\" \
               hx-swap=\"innerHTML\">\
         <input type=\"number\" name=\"ceiling_usd\" value=\"{ceiling:.0}\" \
                step=\"100\" min=\"0\" class=\"input-sm\" placeholder=\"Ceiling USD\">\
         <label class=\"bulk-check\">\
         <input type=\"checkbox\" name=\"reset_spent\" value=\"on\"> Reset spent\
         </label>\
         <button type=\"submit\" class=\"btn btn-sm\">Update</button>\
         </form>\
         </div>"
    )))
}

/// Memory entries viewer — shows stored memory entries with clear/decay controls.
async fn memory_partial(
    State(state): State<Arc<ApiState>>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = MemoryStore::new(db);
    let entries = store.list_all(None, 50)?;

    let mut html = String::with_capacity(2048);

    // Memory management controls
    html.push_str("<div id=\"memory-action-result\"></div>");
    html.push_str(
        "<div class=\"memory-controls\">\
         <form class=\"inline-form\" \
               hx-post=\"/dashboard/memory/clear\" \
               hx-target=\"#memory-action-result\" \
               hx-swap=\"innerHTML\">\
         <input type=\"text\" name=\"repo\" placeholder=\"Repo filter (empty=all)\" class=\"input-sm\">\
         <button type=\"submit\" class=\"btn btn-reject btn-sm\">Clear</button>\
         </form>\
         <form class=\"inline-form\" \
               hx-post=\"/dashboard/memory/decay\" \
               hx-target=\"#memory-action-result\" \
               hx-swap=\"innerHTML\">\
         <input type=\"number\" name=\"half_life_hours\" value=\"168\" \
                step=\"24\" min=\"1\" class=\"input-sm\" placeholder=\"Half-life (hours)\">\
         <button type=\"submit\" class=\"btn btn-sm\">Decay &amp; Prune</button>\
         </form>\
         </div>",
    );

    html.push_str("<div class=\"memory-list\">");
    if entries.is_empty() {
        html.push_str("<div class=\"empty\">No memory entries</div>");
    } else {
        for entry in &entries {
            let truncated: String = entry.content.chars().take(120).collect();
            let _ = write!(
                html,
                "<div class=\"memory-entry\">\
                 <div class=\"memory-header\">\
                 <span class=\"memory-repo\">{repo}</span>\
                 <span class=\"memory-score\">{score:.2}</span>\
                 </div>\
                 <div class=\"memory-content\">{content}</div>\
                 </div>",
                repo = escape_html(&entry.repo.to_string()),
                score = entry.relevance_score,
                content = escape_html(&truncated),
            );
        }
    }
    html.push_str("</div>");
    Ok(Html(html))
}

/// Task detail partial — shows expanded info for a single task.
async fn task_detail_partial(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let task = store
        .get(&TaskId(id))?
        .ok_or_else(|| DashboardError(format!("task {id} not found")))?;

    let branch = format!(
        "auto/TASK-{:04}/{}/{}",
        task.id.0,
        task.repo,
        task.title.to_lowercase().replace(' ', "-")
    );

    let mut html = String::with_capacity(1024);
    let _ = write!(
        html,
        "<div class=\"task-detail\">\
         <h4>TASK-{:04}: {}</h4>\
         <p>{}</p>\
         <div class=\"branch-name\">{branch}</div>",
        task.id.0,
        escape_html(&task.title),
        escape_html(&task.description),
    );

    // Show trust boundary risk badge if available
    if let TaskStatus::AwaitingApproval { ref summary } = task.status
        && let Some(ref assessment) = summary.trust_assessment
    {
        let cls = risk_css_class(assessment.overall_risk);
        let risk_label = assessment.overall_risk.to_string();
        let _ = write!(
            html,
            "<div style=\"margin:8px 0;\">\
             <span class=\"badge-trust {cls}\" \
             title=\"Trust boundary: {risk_label}\">{risk_label}</span>",
        );
        if assessment.requires_human_review {
            html.push_str(
                " <span style=\"font-size:11px;color:#ef4444;\"\
                 >&#x26a0; requires human review</span>",
            );
        }
        if assessment.triggers_security_checks {
            html.push_str(
                " <span style=\"font-size:11px;color:#f59e0b;\"\
                 >&#x1f50d; security checks triggered</span>",
            );
        }
        html.push_str("</div>");
    }

    // Show verification-tagged criteria with status icons and progress bar
    if !task.tagged_criteria.is_empty() {
        let report = thrum_core::verification::VerificationReport::from_criteria(
            task.id.0,
            &task.tagged_criteria,
        );
        let pct = if report.total_count > 0 {
            (report.verified_count * 100) / report.total_count
        } else {
            0
        };
        let bar_color = if report.has_failures() {
            "#ef4444"
        } else if report.all_verified() {
            "#22c55e"
        } else {
            "#3b82f6"
        };
        let _ = write!(
            html,
            "<div style=\"margin:8px 0;\">\
             <div style=\"font-size:11px;color:var(--text-muted);margin-bottom:2px;\">\
             {}/{} criteria verified</div>\
             <div style=\"height:4px;background:var(--bg-secondary);border-radius:2px;\">\
             <div style=\"height:4px;width:{pct}%;background:{bar_color};border-radius:2px;\"></div>\
             </div></div>",
            report.verified_count, report.total_count,
        );
        html.push_str("<ul class=\"criteria\" style=\"list-style:none;padding-left:0;\">");
        for tc in &task.tagged_criteria {
            let icon = match tc.status_label() {
                "verified" => "&#x2705;",
                "failed" => "&#x274c;",
                _ => "&#x23f3;",
            };
            let desc_esc = escape_html(&tc.description);
            let tag = tc.tag.as_tag_str();
            let _ = write!(html, "<li>{icon} {desc_esc} <small>{tag}</small></li>");
        }
        html.push_str("</ul>");
    } else if !task.acceptance_criteria.is_empty() {
        html.push_str("<ul class=\"criteria\">");
        for ac in &task.acceptance_criteria {
            let _ = write!(html, "<li>{}</li>", escape_html(ac));
        }
        html.push_str("</ul>");
    }

    // Show spec section (view + edit)
    if let Some(ref spec) = task.spec {
        let _ = write!(
            html,
            "<details style=\"margin:8px 0;\"><summary style=\"cursor:pointer;font-weight:600;\">\
             📋 Structured Spec: {}</summary>\
             <div style=\"margin:8px 0;font-size:12px;white-space:pre-wrap;background:var(--bg-secondary);\
             padding:8px;border-radius:4px;max-height:300px;overflow-y:auto;\">{}</div>",
            escape_html(&spec.title),
            escape_html(&spec.to_markdown()),
        );

        // Inline edit form for spec (TOML)
        let toml_content = spec.to_toml().unwrap_or_default();
        let _ = write!(
            html,
            "<form hx-post=\"/dashboard/tasks/{}/spec\" hx-target=\"closest .task-detail\" \
             hx-swap=\"outerHTML\" style=\"margin-top:8px;\">\
             <textarea name=\"spec_toml\" rows=\"10\" \
             style=\"width:100%;font-family:monospace;font-size:11px;background:var(--bg-secondary);\
             color:var(--text-primary);border:1px solid var(--border-color);border-radius:4px;padding:4px;\">\
             {}</textarea>\
             <button type=\"submit\" style=\"margin-top:4px;\" class=\"btn btn-sm\">Update Spec</button>\
             </form>",
            task.id.0,
            escape_html(&toml_content),
        );
        html.push_str("</details>");
    } else {
        // No spec — show form to add one
        let _ = write!(
            html,
            "<details style=\"margin:8px 0;\"><summary style=\"cursor:pointer;font-size:12px;\
             color:var(--text-muted);\">📋 Add Structured Spec</summary>\
             <form hx-post=\"/dashboard/tasks/{}/spec\" hx-target=\"closest .task-detail\" \
             hx-swap=\"outerHTML\" style=\"margin-top:8px;\">\
             <textarea name=\"spec_toml\" rows=\"8\" placeholder='title = \"...\"\ncontext = \"...\"\n\n\
             [[requirements]]\nid = \"REQ-001\"\ndescription = \"...\"\n\n[design]\napproach = \"...\"' \
             style=\"width:100%;font-family:monospace;font-size:11px;background:var(--bg-secondary);\
             color:var(--text-primary);border:1px solid var(--border-color);border-radius:4px;padding:4px;\">\
             </textarea>\
             <button type=\"submit\" style=\"margin-top:4px;\" class=\"btn btn-sm\">Set Spec</button>\
             </form></details>",
            task.id.0,
        );
    }

    // Show current gate failure report if the task is in a gate-failed state
    if let Some(report) = task.status.gate_report() {
        html.push_str(
            "<div class=\"gate-failure-section\" style=\"margin-top:12px;\">\
             <details open>\
             <summary style=\"cursor:pointer;font-weight:600;color:#ef4444;\">\
             Gate Failure Report</summary>\
             <div style=\"margin-top:8px;\">",
        );
        render_single_gate_report(&mut html, report, "detail");
        html.push_str("</div></details></div>");
    }

    // Show historical gate reports from previous retries
    if !task.gate_history.is_empty() {
        html.push_str(
            "<div class=\"gate-history-section\" style=\"margin-top:12px;\">\
             <details>\
             <summary style=\"cursor:pointer;font-weight:600;color:var(--text-muted);\">\
             Previous Gate Reports (",
        );
        let _ = write!(html, "{}", task.gate_history.len());
        html.push_str(
            ")</summary>\
             <div style=\"margin-top:8px;\">",
        );
        for (i, report) in task.gate_history.iter().enumerate() {
            let prefix = format!("hist-{i}");
            let _ = write!(
                html,
                "<div style=\"margin-bottom:8px;padding:4px 0;\
                 border-bottom:1px solid var(--border);\">\
                 <span style=\"font-size:11px;color:var(--text-muted);\">\
                 Attempt {}</span>",
                i + 1
            );
            render_single_gate_report(&mut html, report, &prefix);
            html.push_str("</div>");
        }
        html.push_str("</div></details></div>");
    }

    // Session logs section — lazy-loaded via HTMX
    let _ = write!(
        html,
        "<div style=\"margin-top:12px;\">\
         <details hx-get=\"/dashboard/partials/task-sessions/{id}\" \
         hx-trigger=\"toggle once\" hx-target=\"find .session-list\" hx-swap=\"innerHTML\">\
         <summary style=\"cursor:pointer;font-weight:600;\">Session Logs</summary>\
         <div class=\"session-list\" style=\"margin-top:8px;\"></div>\
         </details></div>",
    );

    html.push_str("</div>");
    Ok(Html(html))
}

// ─── Actions ────────────────────────────────────────────────────────────

#[derive(serde::Deserialize, Default)]
struct ApproveQuery {
    /// When true, bypass the high-risk trust boundary warning.
    /// The human operator has explicitly reviewed the diff.
    #[serde(default)]
    force: Option<bool>,
}

/// Approve a task and return a success message (or updated row for dashboard).
///
/// If the task's trust assessment indicates high-risk files were changed,
/// approval requires explicit acknowledgment via `?force=true`.
async fn approve_action(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
    axum::extract::Query(query): axum::extract::Query<ApproveQuery>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| DashboardError(format!("task {id} not found")))?;

    if !task.status.needs_human() {
        return Err(DashboardError(format!(
            "task {} is '{}', not awaiting approval",
            id,
            task.status.label()
        )));
    }

    // Block auto-approval for high-risk files unless explicitly forced
    if !query.force.unwrap_or(false)
        && let TaskStatus::AwaitingApproval { ref summary } = task.status
        && let Some(ref assessment) = summary.trust_assessment
        && assessment.requires_human_review
    {
        let high_risk_files: Vec<&str> = assessment
            .file_risks
            .iter()
            .filter(|(_, r)| *r == thrum_core::trust::RiskLevel::HighRisk)
            .map(|(f, _)| f.as_str())
            .collect();
        return Ok(Html(format!(
            "<div class=\"action-result warning\">\
             <strong>&#x26a0; HIGH-RISK files changed</strong> — \
             this task touches trust-boundary files that require careful human review: \
             <code>{}</code>. \
             <br>Please review the diff thoroughly before approving. \
             <button class=\"btn btn-approve btn-sm\" \
             hx-post=\"/dashboard/tasks/{id}/approve?force=true\" \
             hx-target=\"#action-result\" \
             hx-swap=\"innerHTML\">I have reviewed — Approve</button>\
             </div>",
            high_risk_files.join("</code>, <code>"),
        )));
    }

    task.status = TaskStatus::Approved;
    task.updated_at = Utc::now();
    store.update(&task)?;
    state.event_bus.emit(EventKind::TaskDataChanged);

    // Return a success message (works for both dashboard row swap and review page)
    Ok(Html(format!(
        "<div class=\"action-result success\">\
         TASK-{id:04} approved — moving to integration</div>"
    )))
}

#[derive(serde::Deserialize)]
struct RejectForm {
    feedback: String,
}

/// Reject a task and return a feedback message.
async fn reject_action(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
    Form(form): Form<RejectForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| DashboardError(format!("task {id} not found")))?;

    task.status = TaskStatus::Rejected {
        feedback: form.feedback,
    };
    task.updated_at = Utc::now();
    store.update(&task)?;
    state.event_bus.emit(EventKind::TaskDataChanged);

    Ok(Html(format!(
        "<div class=\"action-result error\">\
         TASK-{id:04} rejected — returning to implementation with feedback</div>"
    )))
}

// ─── Task Management Actions ─────────────────────────────────────────────

#[derive(Deserialize)]
struct CreateTaskForm {
    repo: String,
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    acceptance_criteria: String,
}

async fn create_task_action(
    State(state): State<Arc<ApiState>>,
    Form(form): Form<CreateTaskForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let repo_name = thrum_core::task::RepoName::new(&form.repo);
    let mut task = thrum_core::task::Task::new(repo_name, form.title, form.description);
    let raw_criteria: Vec<String> = form
        .acceptance_criteria
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    // Enrich criteria with verification tags if not already tagged
    task.acceptance_criteria = thrum_core::verification::enrich_criteria(&raw_criteria);
    let audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
    task.tagged_criteria = audit.tagged_criteria;
    let task = store.insert(task)?;
    state.event_bus.emit(EventKind::TaskDataChanged);
    Ok(Html(format!(
        "<div class=\"action-result success\">\
         Created TASK-{:04}: {}</div>",
        task.id.0,
        escape_html(&task.title),
    )))
}

#[derive(Deserialize)]
struct EditTaskForm {
    title: String,
    description: String,
    #[serde(default)]
    acceptance_criteria: String,
}

async fn edit_task_action(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
    Form(form): Form<EditTaskForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| DashboardError(format!("task {id} not found")))?;
    task.title = form.title;
    task.description = form.description;
    let raw_criteria: Vec<String> = form
        .acceptance_criteria
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    // Enrich criteria with verification tags if not already tagged
    task.acceptance_criteria = thrum_core::verification::enrich_criteria(&raw_criteria);
    let audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
    task.tagged_criteria = audit.tagged_criteria;
    task.updated_at = Utc::now();
    store.update(&task)?;
    state.event_bus.emit(EventKind::TaskDataChanged);
    Ok(Html(format!(
        "<div class=\"action-result success\">TASK-{id:04} updated</div>"
    )))
}

#[derive(Deserialize)]
struct UpdateSpecForm {
    spec_toml: String,
}

/// Update a task's structured specification from TOML input.
async fn update_spec_action(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
    Form(form): Form<UpdateSpecForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| DashboardError(format!("task {id} not found")))?;

    if form.spec_toml.trim().is_empty() {
        // Clear the spec
        task.spec = None;
        task.updated_at = Utc::now();
        store.update(&task)?;
        return Ok(Html(format!(
            "<div class=\"action-result success\">Spec cleared for TASK-{id:04}</div>"
        )));
    }

    match thrum_core::spec::Spec::from_toml(&form.spec_toml) {
        Ok(spec) => {
            // Update acceptance criteria from spec
            task.acceptance_criteria = spec.tagged_acceptance_criteria();
            let audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
            task.tagged_criteria = audit.tagged_criteria;

            // Use first spec requirement as requirement_id if not already set
            if task.requirement_id.is_none() {
                task.requirement_id = spec.requirements.first().map(|r| r.id.clone());
            }

            task.spec = Some(spec);
            task.updated_at = Utc::now();
            store.update(&task)?;

            Ok(Html(format!(
                "<div class=\"action-result success\">Spec updated for TASK-{id:04}</div>"
            )))
        }
        Err(e) => Ok(Html(format!(
            "<div class=\"action-result error\">Invalid TOML: {}</div>",
            escape_html(&e.to_string())
        ))),
    }
}

#[derive(Deserialize)]
struct SetStatusForm {
    status: String,
}

async fn set_status_action(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
    Form(form): Form<SetStatusForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| DashboardError(format!("task {id} not found")))?;
    task.status = match form.status.as_str() {
        "pending" => TaskStatus::Pending,
        "approved" => TaskStatus::Approved,
        "integrating" => TaskStatus::Integrating,
        "merged" => TaskStatus::Merged {
            commit_sha: "manual".into(),
        },
        "rejected" => TaskStatus::Rejected {
            feedback: "manually rejected from dashboard".into(),
        },
        other => {
            return Ok(Html(format!(
                "<div class=\"action-result error\">Cannot set status to '{}'</div>",
                escape_html(other)
            )));
        }
    };
    task.updated_at = Utc::now();
    store.update(&task)?;
    state.event_bus.emit(EventKind::TaskDataChanged);
    Ok(Html(format!(
        "<div class=\"action-result success\">\
         TASK-{id:04} status set to {}</div>",
        escape_html(&form.status)
    )))
}

async fn delete_task_action(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let existed = store.delete(&TaskId(id))?;
    if existed {
        state.event_bus.emit(EventKind::TaskDataChanged);
        Ok(Html(format!(
            "<div class=\"action-result success\">TASK-{id:04} deleted</div>"
        )))
    } else {
        Ok(Html(format!(
            "<div class=\"action-result error\">TASK-{id:04} not found</div>"
        )))
    }
}

async fn retry_task_action(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| DashboardError(format!("task {id} not found")))?;
    let old_status = task.status.label().to_string();
    task.retry_count = 0;
    task.status = TaskStatus::Pending;
    task.updated_at = Utc::now();
    store.update(&task)?;
    state.event_bus.emit(EventKind::TaskDataChanged);
    Ok(Html(format!(
        "<div class=\"action-result success\">\
         TASK-{id:04} reset for retry (was {old_status}, retries cleared)</div>"
    )))
}

#[derive(Deserialize)]
struct BulkApproveForm {
    #[serde(default)]
    task_ids: Vec<String>,
}

async fn bulk_approve_action(
    State(state): State<Arc<ApiState>>,
    Form(form): Form<BulkApproveForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let mut approved = 0u32;
    let mut skipped = 0u32;
    let mut high_risk_blocked = Vec::new();
    for id_str in &form.task_ids {
        if let Ok(id) = id_str.parse::<i64>() {
            if let Ok(Some(mut task)) = store.get(&TaskId(id))
                && task.status.needs_human()
            {
                // Block high-risk tasks from bulk approval — require individual review
                if let TaskStatus::AwaitingApproval { ref summary } = task.status
                    && summary
                        .trust_assessment
                        .as_ref()
                        .is_some_and(|ta| ta.requires_human_review)
                {
                    high_risk_blocked.push(format!("TASK-{id:04}"));
                    skipped += 1;
                    continue;
                }
                task.status = TaskStatus::Approved;
                task.updated_at = Utc::now();
                if store.update(&task).is_ok() {
                    approved += 1;
                    continue;
                }
            }
            skipped += 1;
        }
    }
    let mut msg = format!("Approved {approved} tasks, skipped {skipped}");
    if !high_risk_blocked.is_empty() {
        msg.push_str(&format!(
            ". &#x26a0; {} blocked (high-risk files — review individually)",
            high_risk_blocked.join(", ")
        ));
    }
    if approved > 0 {
        state.event_bus.emit(EventKind::TaskDataChanged);
    }
    Ok(Html(format!(
        "<div class=\"action-result success\">{msg}</div>"
    )))
}

// ─── Memory & Budget Actions ─────────────────────────────────────────────

#[derive(Deserialize)]
struct ClearMemoryForm {
    #[serde(default)]
    repo: String,
}

async fn clear_memory_action(
    State(state): State<Arc<ApiState>>,
    Form(form): Form<ClearMemoryForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = MemoryStore::new(db);
    let count = if form.repo.is_empty() {
        store.prune_below(f64::INFINITY)?
    } else {
        let repo_name = thrum_core::task::RepoName::new(&form.repo);
        store.clear_for_repo(&repo_name)?
    };
    let scope = if form.repo.is_empty() {
        "all repos".to_string()
    } else {
        format!("repo '{}'", escape_html(&form.repo))
    };
    state.event_bus.emit(EventKind::MemoryUpdated);
    Ok(Html(format!(
        "<div class=\"action-result success\">\
         Cleared {count} memory entries for {scope}</div>"
    )))
}

#[derive(Deserialize)]
struct DecayMemoryForm {
    #[serde(default)]
    half_life_hours: String,
}

async fn decay_memory_action(
    State(state): State<Arc<ApiState>>,
    Form(form): Form<DecayMemoryForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = MemoryStore::new(db);
    let half_life: f64 = form.half_life_hours.parse().unwrap_or(168.0);
    let decayed = store.decay_all(half_life)?;
    let pruned = store.prune_below(0.05)?;
    state.event_bus.emit(EventKind::MemoryUpdated);
    Ok(Html(format!(
        "<div class=\"action-result success\">\
         Decayed {decayed} entries (half-life {half_life:.0}h), pruned {pruned} below threshold</div>"
    )))
}

#[derive(Deserialize)]
struct UpdateBudgetForm {
    #[serde(default)]
    ceiling_usd: String,
    #[serde(default)]
    reset_spent: Option<String>,
}

async fn update_budget_action(
    State(state): State<Arc<ApiState>>,
    Form(form): Form<UpdateBudgetForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let budget_store = BudgetStore::new(db);
    let mut tracker = budget_store
        .load()?
        .unwrap_or_else(|| thrum_core::budget::BudgetTracker::new(1000.0));
    let mut changes = Vec::new();
    if let Ok(ceiling) = form.ceiling_usd.parse::<f64>()
        && (ceiling - tracker.ceiling_usd).abs() > 0.01
    {
        tracker.ceiling_usd = ceiling;
        changes.push(format!("ceiling set to ${ceiling:.2}"));
    }
    if form.reset_spent.as_deref() == Some("on") {
        let old_spent = tracker.total_spent();
        tracker.entries.clear();
        changes.push(format!("reset ${old_spent:.2} spent"));
    }
    budget_store.save(&tracker)?;
    if !changes.is_empty() {
        state.event_bus.emit(EventKind::BudgetUpdated);
    }
    let msg = if changes.is_empty() {
        "No changes made".to_string()
    } else {
        changes.join(", ")
    };
    Ok(Html(format!(
        "<div class=\"action-result success\">Budget updated: {msg}</div>"
    )))
}

// ─── Config & A2A Partials ──────────────────────────────────────────────

async fn config_partial(
    State(state): State<Arc<ApiState>>,
) -> Result<Html<String>, DashboardError> {
    let mut html = String::with_capacity(4096);
    html.push_str("<div class=\"config-panel\">");
    html.push_str("<h3>Repositories</h3>");
    match &state.config_path {
        Some(path) => match ReposConfig::load(path) {
            Ok(config) => {
                html.push_str(
                    "<table class=\"config-table\"><thead><tr>\
                     <th>Name</th><th>Path</th><th>Build</th><th>Test</th><th>Safety</th>\
                     </tr></thead><tbody>",
                );
                for repo in &config.repo {
                    let name_esc = escape_html(&repo.name.to_string());
                    let path_esc = escape_html(&repo.path.display().to_string());
                    let build_esc = escape_html(&repo.build_cmd);
                    let test_esc = escape_html(&repo.test_cmd);
                    let safety = repo
                        .safety_target
                        .as_ref()
                        .map(|s| format!("{s:?}"))
                        .unwrap_or_else(|| "\u{2014}".into());
                    let _ = write!(
                        html,
                        "<tr><td class=\"task-id\">{name_esc}</td><td>{path_esc}</td>\
                         <td><code>{build_esc}</code></td><td><code>{test_esc}</code></td>\
                         <td>{safety}</td></tr>",
                    );
                }
                html.push_str("</tbody></table>");
            }
            Err(e) => {
                let _ = write!(
                    html,
                    "<div class=\"empty\">Failed to load repos config: {}</div>",
                    escape_html(&e.to_string())
                );
            }
        },
        None => {
            html.push_str("<div class=\"empty\">No config path configured</div>");
        }
    }
    html.push_str("<h3 style=\"margin-top:16px;\">Pipeline Configuration</h3>");
    if let Some(pipeline_toml) = state.config_path.as_ref().and_then(|repos_path| {
        let pipeline_path = repos_path.with_file_name("pipeline.toml");
        std::fs::read_to_string(pipeline_path).ok()
    }) {
        let _ = write!(
            html,
            "<pre class=\"config-pre\">{}</pre>",
            escape_html(&pipeline_toml)
        );
    } else {
        html.push_str("<div class=\"empty\">No pipeline.toml found</div>");
    }
    html.push_str("</div>");
    Ok(Html(html))
}

#[derive(Deserialize)]
struct A2aSendForm {
    repo: String,
    message: String,
}

async fn a2a_send_action(
    State(state): State<Arc<ApiState>>,
    Form(form): Form<A2aSendForm>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let mut lines = form.message.lines();
    let title = lines.next().unwrap_or("Untitled task").to_string();
    let description: String = lines.collect::<Vec<_>>().join("\n");
    let repo_name = thrum_core::task::RepoName::new(&form.repo);
    let task = thrum_core::task::Task::new(repo_name, title, description);
    let task = store.insert(task)?;
    Ok(Html(format!(
        "<div class=\"action-result success\">\
         A2A task created: TASK-{:04} ({})</div>",
        task.id.0,
        escape_html(&task.title),
    )))
}

// ─── Traceability V-Model ─────────────────────────────────────────────

/// V-model traceability visualization showing REQ→DESIGN→IMPL→TEST→PROOF→REVIEW chain.
async fn traceability_partial(
    State(state): State<Arc<ApiState>>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let trace_store = thrum_db::trace_store::TraceStore::new(db);
    let all_records = trace_store.list_all(None, None)?;

    let mut html = String::with_capacity(4096);

    if all_records.is_empty() {
        html.push_str(
            "<div class=\"empty\">No traceability records yet. \
             Records are created as tasks move through the pipeline.</div>",
        );
        return Ok(Html(html));
    }

    // Build matrix from all records
    let matrix = thrum_core::traceability::TraceabilityMatrix::from_records(&all_records);

    // V-model visualization header
    html.push_str(
        "<div class=\"vmodel-container\">\
         <div class=\"vmodel-header\">\
         <h4>V-Model Traceability Chain</h4>\
         <div class=\"vmodel-legend\">\
         <span class=\"vmodel-legend-item vmodel-done\">&#x25cf; Done</span>\
         <span class=\"vmodel-legend-item vmodel-pass\">&#x2714; Passed</span>\
         <span class=\"vmodel-legend-item vmodel-fail\">&#x2718; Failed</span>\
         <span class=\"vmodel-legend-item vmodel-pending\">&#x25cb; Pending</span>\
         </div></div>",
    );

    // Group records by requirement
    let mut by_req: std::collections::HashMap<String, Vec<&thrum_core::traceability::TraceRecord>> =
        std::collections::HashMap::new();
    for r in &all_records {
        by_req.entry(r.requirement_id.clone()).or_default().push(r);
    }

    // V-model per requirement
    let mut req_ids: Vec<_> = by_req.keys().cloned().collect();
    req_ids.sort();

    for req_id in &req_ids {
        let records = &by_req[req_id];
        let req_esc = escape_html(req_id);

        // Determine which artifact types exist
        let has_req = records.iter().any(|r| {
            matches!(
                r.artifact,
                thrum_core::traceability::TraceArtifact::Requirement { .. }
            )
        });
        let has_design = records.iter().any(|r| {
            matches!(
                r.artifact,
                thrum_core::traceability::TraceArtifact::Design { .. }
            )
        });
        let has_impl = records.iter().any(|r| {
            matches!(
                r.artifact,
                thrum_core::traceability::TraceArtifact::Implementation { .. }
            )
        });
        let test_status = records.iter().find_map(|r| {
            if let thrum_core::traceability::TraceArtifact::Test { passed, .. } = &r.artifact {
                Some(*passed)
            } else {
                None
            }
        });
        let proof_status = records.iter().find_map(|r| {
            if let thrum_core::traceability::TraceArtifact::Proof { passed, .. } = &r.artifact {
                Some(*passed)
            } else {
                None
            }
        });
        let review_status = records.iter().find_map(|r| {
            if let thrum_core::traceability::TraceArtifact::Review { approved, .. } = &r.artifact {
                Some(*approved)
            } else {
                None
            }
        });

        let _ = write!(
            html,
            "<div class=\"vmodel-row\">\
             <div class=\"vmodel-req-id\">{req_esc}</div>\
             <div class=\"vmodel-chain\">",
        );

        // Each step in the V-model chain
        let steps: &[(&str, Option<bool>)] = &[
            ("REQ", if has_req { Some(true) } else { None }),
            ("DESIGN", if has_design { Some(true) } else { None }),
            ("IMPL", if has_impl { Some(true) } else { None }),
            ("TEST", test_status),
            ("PROOF", proof_status),
            ("REVIEW", review_status),
        ];

        for (i, (label, status)) in steps.iter().enumerate() {
            let (class, icon) = match status {
                Some(true) => ("vmodel-step done", "&#x2714;"),
                Some(false) => ("vmodel-step failed", "&#x2718;"),
                None => ("vmodel-step pending", "&#x25cb;"),
            };
            let _ = write!(html, "<span class=\"{class}\">{icon} {label}</span>");
            if i < steps.len() - 1 {
                html.push_str("<span class=\"vmodel-arrow\">&#x2192;</span>");
            }
        }

        html.push_str("</div></div>");
    }

    html.push_str("</div>");

    // Traceability matrix table
    if !matrix.entries.is_empty() {
        html.push_str(
            "<h4 style=\"margin-top:16px;\">Traceability Matrix</h4>\
             <table class=\"task-table\">\
             <thead><tr>\
             <th>Requirement</th><th>Design</th><th>Implementation</th>\
             <th>Test</th><th>Proof</th><th>Review</th>\
             </tr></thead><tbody>",
        );

        for entry in &matrix.entries {
            let req_esc = escape_html(&entry.requirement_id);
            let design = entry
                .design
                .as_deref()
                .map(|d| {
                    let truncated: String = d.chars().take(40).collect();
                    escape_html(&truncated)
                })
                .unwrap_or_else(|| "\u{2014}".to_string());
            let impl_val = entry
                .implementation_commit
                .as_deref()
                .map(|c| {
                    let short: String = c.chars().take(8).collect();
                    escape_html(&short)
                })
                .unwrap_or_else(|| "\u{2014}".to_string());
            let test_val = entry
                .test_status
                .map(|b| if b { "&#x2714;" } else { "&#x2718;" })
                .unwrap_or("\u{2014}");
            let proof_val = entry
                .proof_status
                .map(|b| if b { "&#x2714;" } else { "&#x2718;" })
                .unwrap_or("\u{2014}");
            let review_val = entry
                .review_status
                .map(|b| if b { "&#x2714;" } else { "&#x2718;" })
                .unwrap_or("\u{2014}");

            let _ = write!(
                html,
                "<tr>\
                 <td class=\"task-id\">{req_esc}</td>\
                 <td>{design}</td>\
                 <td><code>{impl_val}</code></td>\
                 <td>{test_val}</td>\
                 <td>{proof_val}</td>\
                 <td>{review_val}</td>\
                 </tr>",
            );
        }
        html.push_str("</tbody></table>");
    }

    Ok(Html(html))
}

// ─── JSON API Endpoints ──────────────────────────────────────────────────

#[derive(serde::Serialize)]
struct StatusJson {
    pending: u32,
    active: u32,
    approval: u32,
    merged: u32,
    failed: u32,
}

async fn status_json(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<StatusJson>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let tasks = store.list(None, None)?;
    let mut pending = 0u32;
    let mut active = 0u32;
    let mut approval = 0u32;
    let mut merged = 0u32;
    let mut failed = 0u32;
    for t in &tasks {
        match &t.status {
            thrum_core::task::TaskStatus::Pending => pending += 1,
            thrum_core::task::TaskStatus::Implementing { .. }
            | thrum_core::task::TaskStatus::Claimed { .. }
            | thrum_core::task::TaskStatus::Reviewing { .. }
            | thrum_core::task::TaskStatus::Integrating => active += 1,
            thrum_core::task::TaskStatus::AwaitingApproval { .. } => approval += 1,
            thrum_core::task::TaskStatus::Merged { .. } => merged += 1,
            thrum_core::task::TaskStatus::Approved => {}
            _ => failed += 1,
        }
    }
    Ok(Json(StatusJson {
        pending,
        active,
        approval,
        merged,
        failed,
    }))
}

#[derive(serde::Serialize)]
struct BudgetJson {
    spent: f64,
    ceiling: f64,
    remaining: f64,
}

async fn budget_json(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<BudgetJson>, DashboardError> {
    let db = state.db();
    let budget_store = BudgetStore::new(db);
    let tracker = budget_store
        .load()?
        .unwrap_or_else(|| thrum_core::budget::BudgetTracker::new(1000.0));
    let spent = tracker.total_spent();
    let ceiling = tracker.ceiling_usd;
    Ok(Json(BudgetJson {
        spent,
        ceiling,
        remaining: ceiling - spent,
    }))
}

// ─── Helpers ────────────────────────────────────────────────────────────

/// Stage name, description, and docs anchor for pipeline timeline tooltips.
const PIPELINE_STEPS: [(&str, &str, &str, &str); 9] = [
    (
        "P",
        "Pending",
        "Task is queued and waiting for an agent to pick it up.",
        "pending",
    ),
    (
        "I",
        "Implementing",
        "An agent is actively writing code for this task.",
        "implementing",
    ),
    (
        "G1",
        "Gate 1: Quality",
        "Automated quality checks: cargo fmt, clippy, and tests.",
        "gate1",
    ),
    (
        "R",
        "Reviewing",
        "AI reviewer is analyzing the implementation for correctness.",
        "reviewing",
    ),
    (
        "G2",
        "Gate 2: Proof",
        "Formal verification checks: Z3 and Rocq proofs.",
        "gate2",
    ),
    (
        "A",
        "Awaiting Approval",
        "Implementation passed gates; waiting for human approval.",
        "approval",
    ),
    (
        "Int",
        "Integrating",
        "Merging changes into the target branch.",
        "integrating",
    ),
    (
        "CI",
        "Awaiting CI",
        "PR created; waiting for CI pipeline to pass.",
        "ci",
    ),
    (
        "M",
        "Merged",
        "Task is complete and merged into the main branch.",
        "merged",
    ),
];

/// Status badge tooltip text: explains the current state and what happens next.
/// Build a tooltip string for the task status badge.
///
/// For gate-failed statuses, includes the names of the failing checks
/// so users can see WHY the gate failed without expanding the row.
fn status_tooltip_string(status: &TaskStatus) -> String {
    match status {
        TaskStatus::Gate1Failed { report } => {
            let failed: Vec<&str> = report
                .checks
                .iter()
                .filter(|c| !c.passed)
                .map(|c| c.name.as_str())
                .collect();
            if failed.is_empty() {
                "Quality checks failed (fmt/clippy/test).".to_string()
            } else {
                format!("Gate 1 failed: {}", failed.join(", "))
            }
        }
        TaskStatus::Gate2Failed { report } => {
            let failed: Vec<&str> = report
                .checks
                .iter()
                .filter(|c| !c.passed)
                .map(|c| c.name.as_str())
                .collect();
            if failed.is_empty() {
                "Proof checks failed (Z3/Rocq).".to_string()
            } else {
                format!("Gate 2 failed: {}", failed.join(", "))
            }
        }
        TaskStatus::Gate3Failed { report } => {
            let failed: Vec<&str> = report
                .checks
                .iter()
                .filter(|c| !c.passed)
                .map(|c| c.name.as_str())
                .collect();
            if failed.is_empty() {
                "Integration checks failed.".to_string()
            } else {
                format!("Gate 3 failed: {}", failed.join(", "))
            }
        }
        other => status_tooltip_static(other).to_string(),
    }
}

fn status_tooltip_static(status: &TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "Queued for processing. An agent will claim this task next.",
        TaskStatus::Claimed { .. } => "An agent has claimed this task and will begin shortly.",
        TaskStatus::Implementing { .. } => "Agent is writing code. Next: Gate 1 quality checks.",
        TaskStatus::Gate1Failed { .. } => {
            "Quality checks failed (fmt/clippy/test). Task returns to Implementing for retry."
        }
        TaskStatus::Reviewing { .. } => {
            "AI reviewer is checking the code. Next: Gate 2 proof checks."
        }
        TaskStatus::Gate2Failed { .. } => {
            "Proof checks failed (Z3/Rocq). Task returns to Implementing for retry."
        }
        TaskStatus::AwaitingApproval { .. } => {
            "All gates passed. A human must approve or reject this task."
        }
        TaskStatus::Approved => "Human approved. Task will be integrated into the target branch.",
        TaskStatus::Rejected { .. } => {
            "Human rejected. Task returns to Implementing with feedback."
        }
        TaskStatus::Integrating => {
            "Merging changes into the target branch. Next: push and create PR."
        }
        TaskStatus::Gate3Failed { .. } => {
            "Integration failed. Task returns to Implementing for retry."
        }
        TaskStatus::AwaitingCI { .. } => "PR created and pushed. Waiting for CI pipeline to pass.",
        TaskStatus::CIFailed { .. } => "CI pipeline failed. Needs human review or retry.",
        TaskStatus::Merged { .. } => "Task is complete. Changes are merged into main.",
    }
}

/// Render an inline timeline showing pipeline progress as small step indicators.
///
/// Each step has a tooltip with the full stage name and description, and links
/// to the relevant section of the help page.
fn render_inline_timeline(status: &TaskStatus) -> String {
    let stage = match status {
        TaskStatus::Pending => 0,
        TaskStatus::Claimed { .. } => 0,
        TaskStatus::Implementing { .. } => 1,
        TaskStatus::Gate1Failed { .. } => 2,
        TaskStatus::Reviewing { .. } => 3,
        TaskStatus::Gate2Failed { .. } => 4,
        TaskStatus::AwaitingApproval { .. } => 5,
        TaskStatus::Approved => 5,
        TaskStatus::Rejected { .. } => 5,
        TaskStatus::Integrating => 6,
        TaskStatus::Gate3Failed { .. } => 6,
        TaskStatus::AwaitingCI { .. } => 7,
        TaskStatus::CIFailed { .. } => 7,
        TaskStatus::Merged { .. } => 8,
    };

    let is_failed = matches!(
        status,
        TaskStatus::Gate1Failed { .. }
            | TaskStatus::Gate2Failed { .. }
            | TaskStatus::Gate3Failed { .. }
            | TaskStatus::CIFailed { .. }
            | TaskStatus::Rejected { .. }
    );

    let mut out = String::with_capacity(512);
    for (i, &(abbr, name, desc, anchor)) in PIPELINE_STEPS.iter().enumerate() {
        let class = if i < stage {
            "timeline-step done"
        } else if i == stage && is_failed {
            "timeline-step failed"
        } else if i == stage {
            "timeline-step active"
        } else {
            "timeline-step"
        };
        let _ = write!(
            out,
            "<a href=\"/dashboard/help#{anchor}\" class=\"{class}\" \
             title=\"{name}: {desc}\">{abbr}</a>",
        );
    }
    out
}

/// Write a single `<tr>` for a task into the buffer.
fn render_task_row_into(buf: &mut String, task: &thrum_core::task::Task) {
    let id = task.id.0;
    let label = task.status.label();
    let repo = escape_html(&task.repo.to_string());
    let title = escape_html(&task.title);
    let retries = task.retry_count;
    let max_retries = thrum_core::task::MAX_RETRIES;
    let exhausted = retries >= max_retries;
    let timeline = render_inline_timeline(&task.status);

    let is_failed = matches!(
        task.status,
        TaskStatus::Gate1Failed { .. }
            | TaskStatus::Gate2Failed { .. }
            | TaskStatus::Gate3Failed { .. }
            | TaskStatus::Rejected { .. }
    );

    let retry_class = if exhausted && is_failed {
        "retry-exhausted"
    } else if retries > 0 {
        "retry-warn"
    } else {
        ""
    };

    // Dependency indicators
    let dep_info = if task.has_dependencies() {
        let dep_ids: Vec<String> = task
            .depends_on
            .iter()
            .map(|d| d.prerequisite.to_string())
            .collect();
        format!(
            " <span class=\"badge badge-pending\" title=\"Depends on: {}\">dep:{}</span>",
            dep_ids.join(", "),
            task.depends_on.len()
        )
    } else {
        String::new()
    };

    // Trust badge for tasks with trust assessment
    let trust_badge = if let TaskStatus::AwaitingApproval { ref summary } = task.status {
        if let Some(ref ta) = summary.trust_assessment {
            let cls = risk_css_class(ta.overall_risk);
            format!(
                " <span class=\"badge-trust {cls}\">{}</span>",
                ta.overall_risk
            )
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let batch_info = if let Some(ref barrier) = task.batch_barrier {
        format!(
            " <span class=\"badge badge-implementing\" title=\"Batch: {}\">B{}</span>",
            escape_html(&barrier.name),
            barrier.order
        )
    } else {
        String::new()
    };

    let badge_tip = escape_html(&status_tooltip_string(&task.status));
    let _ = write!(
        buf,
        "<tr id=\"task-row-{id}\" class=\"task-row\">\
         <td class=\"task-id\">TASK-{id:04}</td>\
         <td>{repo}</td>\
         <td>{title}{dep_info}{batch_info}{trust_badge}</td>\
         <td><span class=\"badge badge-{label}\" title=\"{badge_tip}\">{label}</span></td>\
         <td><div class=\"timeline\">{timeline}</div></td>\
         <td><span class=\"{retry_class}\" title=\"{retries} of {max_retries} retries used\">\
         {retries}/{max_retries}</span></td>\
         <td><div class=\"actions\">",
    );

    // PR link for AwaitingCI and CIFailed tasks
    match &task.status {
        TaskStatus::AwaitingCI {
            pr_number,
            pr_url,
            ci_attempts,
            ..
        } => {
            let url = escape_html(pr_url);
            let _ = write!(
                buf,
                "<a href=\"{url}\" target=\"_blank\" rel=\"noopener\" \
                 class=\"btn btn-pr btn-sm\" \
                 title=\"PR #{pr_number} (CI attempt {ci_attempts})\">\
                 PR #{pr_number}</a>",
            );
        }
        TaskStatus::CIFailed {
            pr_number,
            pr_url,
            ci_attempts,
            ..
        } => {
            let url = escape_html(pr_url);
            let _ = write!(
                buf,
                "<a href=\"{url}\" target=\"_blank\" rel=\"noopener\" \
                 class=\"btn btn-pr btn-sm\" \
                 title=\"PR #{pr_number} (CI failed after {ci_attempts} attempts)\">\
                 PR #{pr_number}</a>",
            );
        }
        _ => {}
    }

    // Review link for AwaitingApproval tasks
    if task.status.needs_human() {
        let _ = write!(
            buf,
            "<a href=\"/dashboard/tasks/{id}/review\" class=\"btn btn-approve btn-sm\">Review</a>",
        );
    }

    // Retry button for failed/rejected tasks.
    // Uses onclick+fetch instead of hx-post because idiomorph morph cycles
    // don't reliably call htmx.process() on new elements in this version.
    if is_failed {
        let _ = write!(
            buf,
            "<button class=\"btn btn-retry btn-sm\" \
             onclick=\"retryTask({id}, this)\" \
             title=\"Reset to pending and clear retry count\">\u{21bb} Retry</button>",
        );
    }

    // Status dropdown — uses onchange+fetch (morph-safe)
    let _ = write!(
        buf,
        "<select class=\"status-select\" name=\"status\" \
         onchange=\"setTaskStatus({id}, this.value); this.selectedIndex=0;\">\
         <option value=\"\" selected disabled>\u{2699}</option>\
         <option value=\"pending\">Reset to Pending</option>\
         <option value=\"approved\">Set Approved</option>\
         <option value=\"merged\">Mark Merged</option>\
         <option value=\"rejected\">Mark Rejected</option>\
         </select>",
    );

    // Delete button — uses onclick+fetch (morph-safe)
    let _ = write!(
        buf,
        "<button class=\"btn btn-reject btn-sm\" \
         onclick=\"deleteTask({id}, this)\" \
         title=\"Delete TASK-{id:04}\">\u{2715}</button>",
    );

    buf.push_str("</div></td></tr>");
}

/// GET /dashboard/partials/dependencies — dependency graph visualization
/// and conflict warnings between tasks.
async fn dependencies_partial(
    State(state): State<Arc<ApiState>>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let tasks = store.list(None, None)?;

    let mut html = String::with_capacity(4096);

    if tasks.is_empty() {
        html.push_str("<div class=\"empty\">No tasks to analyze</div>");
        return Ok(Html(html));
    }

    // Build dependency graph
    let graph = thrum_core::dependency::DependencyGraph::from_tasks(&tasks);

    // Check for cycles
    if let Some(cycle) = graph.find_cycle() {
        html.push_str("<div class=\"conflict-warning\">");
        html.push_str("<strong>\u{26a0} Dependency Cycle Detected:</strong> ");
        let cycle_str: Vec<String> = cycle.iter().map(|id| format!("TASK-{id:04}")).collect();
        let _ = write!(html, "{}", cycle_str.join(" \u{2192} "));
        html.push_str("</div>");
    }

    // Predicted file conflicts
    let pending_tasks: Vec<_> = tasks
        .iter()
        .filter(|t| matches!(t.status, TaskStatus::Pending))
        .cloned()
        .collect();
    let conflicts = thrum_core::dependency::predict_conflicts(&pending_tasks);

    if !conflicts.is_empty() {
        html.push_str("<div class=\"conflict-section\">");
        html.push_str("<h4>\u{26a0} Predicted File Conflicts</h4>");
        html.push_str("<table class=\"task-table\"><thead><tr>");
        html.push_str("<th>File</th><th>Task A</th><th>Task B</th><th>Severity</th>");
        html.push_str("</tr></thead><tbody>");

        for conflict in &conflicts {
            let path_esc = escape_html(&conflict.path.display().to_string());
            let _ = write!(
                html,
                "<tr>\
                 <td><code>{path_esc}</code></td>\
                 <td>{}</td>\
                 <td>{}</td>\
                 <td><span class=\"badge badge-gate1-failed\">{}</span></td>\
                 </tr>",
                conflict.task_a, conflict.task_b, conflict.severity,
            );
        }
        html.push_str("</tbody></table></div>");
    }

    // Dependency graph visualization (text-based DAG)
    let completed: std::collections::HashSet<i64> = tasks
        .iter()
        .filter(|t| t.status.is_terminal())
        .map(|t| t.id.0)
        .collect();

    let has_deps: Vec<_> = tasks.iter().filter(|t| !t.depends_on.is_empty()).collect();

    if has_deps.is_empty() && conflicts.is_empty() {
        html.push_str("<div class=\"empty\">No dependencies or conflicts configured</div>");
        return Ok(Html(html));
    }

    if !has_deps.is_empty() {
        html.push_str("<div class=\"dependency-graph\">");
        html.push_str("<h4>Task Dependencies</h4>");
        html.push_str("<table class=\"task-table\"><thead><tr>");
        html.push_str("<th>Task</th><th>Depends On</th><th>Status</th><th>Ready</th>");
        html.push_str("</tr></thead><tbody>");

        for task in &has_deps {
            let deps_str: Vec<String> = task
                .depends_on
                .iter()
                .map(|d| {
                    let kind = &d.kind;
                    format!("{} ({})", d.prerequisite, kind)
                })
                .collect();

            let is_ready = task.dependencies_satisfied(&completed);
            let ready_badge = if is_ready {
                "<span class=\"badge badge-merged\">\u{2713} ready</span>"
            } else {
                "<span class=\"badge badge-pending\">\u{23f3} blocked</span>"
            };

            let title_esc = escape_html(&task.title);
            let _ = write!(
                html,
                "<tr>\
                 <td><strong>{}</strong><br><small>{title_esc}</small></td>\
                 <td>{}</td>\
                 <td><span class=\"badge badge-{}\">{}</span></td>\
                 <td>{ready_badge}</td>\
                 </tr>",
                task.id,
                deps_str.join(", "),
                task.status.label(),
                task.status.label(),
            );
        }

        html.push_str("</tbody></table></div>");
    }

    // Batch barrier visualization
    let batched: Vec<_> = tasks.iter().filter(|t| t.batch_barrier.is_some()).collect();

    if !batched.is_empty() {
        html.push_str("<div class=\"batch-section\">");
        html.push_str("<h4>Batch Barriers</h4>");

        let mut batches: std::collections::HashMap<u32, Vec<&thrum_core::task::Task>> =
            std::collections::HashMap::new();
        for task in &batched {
            if let Some(ref barrier) = task.batch_barrier {
                batches.entry(barrier.order).or_default().push(task);
            }
        }

        let mut orders: Vec<u32> = batches.keys().copied().collect();
        orders.sort();

        for order in orders {
            let batch_tasks = &batches[&order];
            let batch_name = batch_tasks
                .first()
                .and_then(|t| t.batch_barrier.as_ref())
                .map(|b| b.name.as_str())
                .unwrap_or("unnamed");

            let all_done = batch_tasks.iter().all(|t| completed.contains(&t.id.0));
            let status = if all_done {
                "\u{2705} complete"
            } else {
                "\u{23f3} in progress"
            };

            let _ = write!(
                html,
                "<div class=\"batch-group\">\
                 <strong>Batch {order}: {}</strong> — {status}<br>",
                escape_html(batch_name),
            );

            for task in batch_tasks {
                let _ = write!(
                    html,
                    "<span class=\"badge badge-{}\" style=\"margin:2px\">{}: {}</span> ",
                    task.status.label(),
                    task.id,
                    escape_html(&task.title),
                );
            }

            html.push_str("</div>");
        }
        html.push_str("</div>");
    }

    Ok(Html(html))
}

/// Minimal HTML escaping for dynamic content.
fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ─── Session Log Partials ────────────────────────────────────────────────

/// List session log files for a task (lazy-loaded into task detail).
async fn task_sessions_partial(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Html<String>, DashboardError> {
    let db = state.db();
    let store =
        thrum_db::session_log_store::SessionLogStore::new(db, state.trace_dir.join("sessions"));
    let sessions = store.list_sessions(&TaskId(id))?;

    if sessions.is_empty() {
        return Ok(Html(
            "<div style=\"font-size:12px;color:var(--text-muted);\">No session logs recorded.</div>"
                .into(),
        ));
    }

    let mut html = String::with_capacity(512);
    for filename in &sessions {
        let label = filename.strip_suffix(".jsonl").unwrap_or(filename);
        let _ = write!(
            html,
            "<div style=\"margin:4px 0;\">\
             <a href=\"#\" style=\"font-family:monospace;font-size:12px;color:var(--accent);\" \
             hx-get=\"/dashboard/partials/session-log/{id}/{filename}\" \
             hx-target=\"#session-viewer-{id}\" \
             hx-swap=\"innerHTML\">{label}</a></div>",
        );
    }
    let _ = write!(
        html,
        "<div id=\"session-viewer-{id}\" style=\"margin-top:8px;\"></div>",
    );

    Ok(Html(html))
}

/// Query params for paginated session log viewing.
#[derive(Deserialize)]
struct SessionLogQuery {
    /// Starting entry offset (default 0 = most recent page).
    #[serde(default)]
    offset: Option<usize>,
    /// Entries per page (default 50).
    #[serde(default)]
    limit: Option<usize>,
}

/// Default page size for session log viewer.
const SESSION_PAGE_SIZE: usize = 50;

/// Render a session log file as an OTel-style event stream with sliding window.
async fn session_log_partial(
    State(state): State<Arc<ApiState>>,
    Path((id, filename)): Path<(i64, String)>,
    axum::extract::Query(query): axum::extract::Query<SessionLogQuery>,
) -> Result<Html<String>, DashboardError> {
    // Path traversal guard
    let expected_prefix = format!("TASK-{:04}-", id);
    if !filename.starts_with(&expected_prefix) || filename.contains("..") {
        return Err(DashboardError("invalid session filename".into()));
    }

    let db = state.db();
    let store =
        thrum_db::session_log_store::SessionLogStore::new(db, state.trace_dir.join("sessions"));

    let limit = query.limit.unwrap_or(SESSION_PAGE_SIZE);
    let offset = query.offset.unwrap_or(0);
    let (entries, total) = store.read_session_window(&filename, offset, limit)?;

    if total == 0 {
        return Ok(Html(
            "<div style=\"font-size:12px;color:var(--text-muted);\">Empty session log.</div>"
                .into(),
        ));
    }

    let end = (offset + entries.len()).min(total);

    let mut html = String::with_capacity(entries.len() * 200 + 512);

    // Navigation bar
    let _ = write!(
        html,
        "<div style=\"display:flex;justify-content:space-between;align-items:center;\
         font-size:11px;color:var(--text-muted);margin-bottom:4px;\">\
         <span>Showing {start}\u{2013}{end} of {total} events</span>\
         <span>",
        start = offset + 1,
    );

    // Previous page button
    if offset > 0 {
        let prev_offset = offset.saturating_sub(limit);
        let _ = write!(
            html,
            "<a href=\"#\" style=\"color:var(--accent);margin-right:8px;\" \
             hx-get=\"/dashboard/partials/session-log/{id}/{filename}?offset={prev_offset}&limit={limit}\" \
             hx-target=\"closest div\" hx-swap=\"outerHTML\">&larr; Newer</a>",
        );
    }
    // Next page button
    if end < total {
        let _ = write!(
            html,
            "<a href=\"#\" style=\"color:var(--accent);\" \
             hx-get=\"/dashboard/partials/session-log/{id}/{filename}?offset={end}&limit={limit}\" \
             hx-target=\"closest div\" hx-swap=\"outerHTML\">Older &rarr;</a>",
        );
    }
    html.push_str("</span></div>");

    html.push_str(
        "<div class=\"session-log\" style=\"font-family:monospace;font-size:11px;\
         max-height:500px;overflow-y:auto;background:var(--bg-secondary);\
         border-radius:4px;padding:8px;\">",
    );

    for entry in &entries {
        let time = entry.timestamp.format("%H:%M:%S");
        let sev = &entry.severity_text;
        let evt = &entry.attributes.event_type;
        let body = escape_html(&entry.body);

        let color = match sev.as_str() {
            "ERROR" => "#ef4444",
            "WARN" => "#f59e0b",
            _ => "var(--text-muted)",
        };

        let icon = match evt.as_str() {
            "tool_call" => "&#x1f527;",      // wrench
            "tool_result" => "&#x2705;",     // check
            "text" => "&#x1f4ac;",           // speech bubble
            "completed" => "&#x2728;",       // sparkles
            "session_started" => "&#x25b6;", // play
            _ => "&#x2022;",                 // bullet
        };

        let _ = write!(
            html,
            "<div style=\"padding:2px 0;border-bottom:1px solid var(--border-color);\">\
             <span style=\"color:{color};\">{time}</span> \
             {icon} <span style=\"color:var(--text-primary);\">{body}</span></div>",
        );
    }

    // Show cost on the last page if the final entry has it
    if end == total
        && let Some(last) = entries.last()
        && let Some(cost) = last.attributes.cost_usd
    {
        let _ = write!(
            html,
            "<div style=\"padding:4px 0;font-weight:600;color:var(--accent);\">\
             Total cost: ${cost:.4}</div>",
        );
    }

    html.push_str("</div>");
    Ok(Html(html))
}

// ─── Error Type ─────────────────────────────────────────────────────────

struct DashboardError(String);

impl From<anyhow::Error> for DashboardError {
    fn from(e: anyhow::Error) -> Self {
        Self(e.to_string())
    }
}

impl IntoResponse for DashboardError {
    fn into_response(self) -> Response {
        let msg = escape_html(&self.0);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(format!("<div class=\"empty\">Error: {msg}</div>")),
        )
            .into_response()
    }
}
