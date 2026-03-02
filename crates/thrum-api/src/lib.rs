//! HTTP API for thrum, enabling external integrations
//! (OpenClawed, Telegram bots, CI/CD webhooks).
//!
//! Built with axum for async HTTP serving.
//! Includes an embedded HTMX-powered dashboard at `/dashboard`.

mod a2a;
mod dashboard;
mod sse;
mod ws;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect},
    routing::{get, post},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use thrum_core::repo::ReposConfig;
use thrum_core::task::{GateReport, RepoName, Task, TaskId, TaskStatus};
use thrum_core::telemetry::{TraceFilter, TraceReader};
use thrum_db::task_store::TaskStore;
use thrum_runner::event_bus::EventBus;
use thrum_runner::git::GitRepo;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

/// Shared application state for API handlers.
///
/// Holds an `Arc<Database>` opened once at server start, shared across all
/// request handlers. This avoids the overhead of reopening the database on
/// every request and prevents per-request file lock churn.
pub struct ApiState {
    pub db: Arc<redb::Database>,
    pub trace_dir: PathBuf,
    /// Path to repos.toml — needed for diff endpoint to locate repo working dirs.
    pub config_path: Option<PathBuf>,
    /// Event bus for real-time SSE streaming of pipeline events.
    pub event_bus: EventBus,
}

impl ApiState {
    /// Create ApiState with a shared database connection.
    pub fn new(
        db_path: &std::path::Path,
        trace_dir: PathBuf,
        config_path: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let db = Arc::new(thrum_db::open_db(db_path)?);
        Ok(Self {
            db,
            trace_dir,
            config_path,
            event_bus: EventBus::new(),
        })
    }

    /// Create ApiState with a pre-existing EventBus (for sharing with the engine).
    pub fn with_event_bus(
        db_path: &std::path::Path,
        trace_dir: PathBuf,
        config_path: Option<PathBuf>,
        event_bus: EventBus,
    ) -> anyhow::Result<Self> {
        let db = Arc::new(thrum_db::open_db(db_path)?);
        Ok(Self {
            db,
            trace_dir,
            config_path,
            event_bus,
        })
    }

    /// Create ApiState with a pre-opened shared database and EventBus.
    ///
    /// Used when the engine already holds the DB lock (redb is exclusive)
    /// and we need to share the same handle with the API server.
    pub fn with_shared_db(
        db: Arc<redb::Database>,
        trace_dir: PathBuf,
        config_path: Option<PathBuf>,
        event_bus: EventBus,
    ) -> Self {
        Self {
            db,
            trace_dir,
            config_path,
            event_bus,
        }
    }

    /// Get a reference to the shared database.
    fn db(&self) -> &redb::Database {
        &self.db
    }

    /// Load repos configuration. Returns an error if config_path is not set.
    fn repos_config(&self) -> Result<ReposConfig, AppError> {
        let path = self
            .config_path
            .as_ref()
            .ok_or_else(|| AppError::internal("repos config path not configured"))?;
        ReposConfig::load(path).map_err(AppError::Internal)
    }
}

/// Build the axum router with all API routes and the embedded dashboard.
pub fn api_router(state: Arc<ApiState>) -> Router {
    Router::new()
        // Root redirects to the dashboard
        .route("/", get(|| async { Redirect::permanent("/dashboard") }))
        // JSON API
        .route("/api/v1/health", get(health_check))
        .route("/api/v1/status", get(status))
        .route("/api/v1/tasks", get(list_tasks).post(create_task))
        .route("/api/v1/tasks/{id}", get(get_task))
        .route("/api/v1/tasks/{id}/diff", get(get_task_diff))
        .route("/api/v1/tasks/{id}/approve", post(approve_task))
        .route("/api/v1/tasks/{id}/reject", post(reject_task))
        .route(
            "/api/v1/tasks/{id}/spec",
            get(get_task_spec).post(set_task_spec),
        )
        .route(
            "/api/v1/tasks/{id}/dependencies",
            post(add_dependency).get(get_dependencies),
        )
        .route("/api/v1/dependencies/graph", get(dependency_graph))
        .route("/api/v1/traces", get(list_traces))
        .route("/api/v1/traces/records", get(list_trace_records))
        .route("/api/v1/traces/matrix", get(trace_matrix))
        .route("/api/v1/traces/needs.json", get(trace_needs_json))
        .route("/api/v1/sync", post(trigger_sync))
        // SSE event stream (kept for backwards compatibility)
        .route("/api/v1/events/stream", get(sse::event_stream))
        // WebSocket endpoint for bidirectional communication
        .route("/ws", get(ws::ws_handler))
        // A2A protocol endpoints
        .route("/.well-known/agent.json", get(a2a::agent_card))
        .route("/a2a", post(a2a::jsonrpc_handler))
        .route("/a2a/stream", post(a2a::streaming_handler))
        .route("/a2a/subscribe/{task_id}", get(a2a::subscribe_handler))
        // Embedded web dashboard
        .merge(dashboard::dashboard_router())
        .layer(TraceLayer::new_for_http())
        .layer(CorsLayer::permissive())
        .with_state(state)
}

/// Start the API server.
pub async fn serve(state: Arc<ApiState>, bind_addr: &str) -> anyhow::Result<()> {
    let app = api_router(state);
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    tracing::info!(%bind_addr, "starting API server");
    tracing::info!("dashboard available at http://{bind_addr}/dashboard");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Start the API server with a graceful shutdown signal.
///
/// When the token is cancelled, the server stops accepting new connections
/// and finishes in-flight requests. Used by `thrum run --serve` so the API server
/// shuts down together with the engine, releasing the shared DB lock.
pub async fn serve_with_shutdown(
    state: Arc<ApiState>,
    bind_addr: &str,
    shutdown: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    let app = api_router(state);
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    tracing::info!(%bind_addr, "starting API server (with graceful shutdown)");
    tracing::info!("dashboard available at http://{bind_addr}/dashboard");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await?;
    tracing::info!("API server shut down gracefully");
    Ok(())
}

// ─── Error type ──────────────────────────────────────────────────────────

#[derive(Debug)]
struct AppError {
    status: StatusCode,
    error: anyhow::Error,
}

impl AppError {
    fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error: anyhow::anyhow!(msg.into()),
        }
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            error: anyhow::anyhow!(msg.into()),
        }
    }

    #[allow(non_snake_case)]
    fn Internal(e: anyhow::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error: e,
        }
    }
}

impl axum::response::IntoResponse for AppError {
    fn into_response(self) -> axum::response::Response {
        let body = serde_json::json!({ "error": self.error.to_string() });
        (self.status, Json(body)).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error: e.into(),
        }
    }
}

// ─── Health & Status ─────────────────────────────────────────────────────

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

async fn health_check() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
    })
}

#[derive(Serialize)]
struct StatusResponse {
    healthy: bool,
    task_counts: std::collections::HashMap<String, usize>,
    db_path: String,
    trace_dir: String,
    /// Remaining budget in USD, if a budget tracker has been persisted.
    budget_remaining: Option<f64>,
    /// Total budget ceiling in USD, if a budget tracker has been persisted.
    budget_ceiling: Option<f64>,
    /// Total spent so far in USD, if a budget tracker has been persisted.
    budget_spent: Option<f64>,
}

async fn status(State(state): State<Arc<ApiState>>) -> Result<Json<StatusResponse>, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let counts = store.status_counts()?;

    // Load budget info from the budget store
    let budget_store = thrum_db::budget_store::BudgetStore::new(db);
    let (budget_remaining, budget_ceiling, budget_spent) = match budget_store.load() {
        Ok(Some(tracker)) => (
            Some(tracker.remaining()),
            Some(tracker.ceiling_usd),
            Some(tracker.total_spent()),
        ),
        _ => (None, None, None),
    };

    Ok(Json(StatusResponse {
        healthy: true,
        task_counts: counts,
        db_path: "(shared)".to_string(),
        trace_dir: state.trace_dir.display().to_string(),
        budget_remaining,
        budget_ceiling,
        budget_spent,
    }))
}

// ─── Tasks ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct TaskListQuery {
    status: Option<String>,
    repo: Option<String>,
}

#[derive(Serialize)]
struct TaskResponse {
    id: i64,
    repo: String,
    title: String,
    description: String,
    status: String,
    retry_count: u32,
    requirement_id: Option<String>,
    acceptance_criteria: Vec<String>,
    tagged_criteria: Vec<thrum_core::verification::TaggedCriterion>,
    /// Structured verification report aggregating per-criterion results.
    /// `None` if no tagged criteria are present.
    #[serde(skip_serializing_if = "Option::is_none")]
    verification_report: Option<thrum_core::verification::VerificationReport>,
    /// Task dependency ordering — IDs of tasks that must finish first.
    depends_on: Vec<DependencyInfo>,
    /// Batch barrier for grouping tasks into ordered waves.
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_barrier: Option<BatchBarrierInfo>,
    /// Full gate report when the task is in a gate-failed state.
    /// Includes check names, stdout, stderr, and exit codes.
    #[serde(skip_serializing_if = "Option::is_none")]
    gate_report: Option<GateReport>,
    /// Names of the failing checks (convenience for tooltips and summaries).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    failing_checks: Vec<String>,
    /// Historical gate reports from previous retry cycles, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    gate_history: Vec<GateReport>,
    created_at: String,
    updated_at: String,
}

#[derive(Serialize)]
struct DependencyInfo {
    prerequisite: i64,
    kind: String,
}

#[derive(Serialize)]
struct BatchBarrierInfo {
    name: String,
    order: u32,
}

impl From<Task> for TaskResponse {
    fn from(t: Task) -> Self {
        let verification_report = if t.tagged_criteria.is_empty() {
            None
        } else {
            Some(thrum_core::verification::VerificationReport::from_criteria(
                t.id.0,
                &t.tagged_criteria,
            ))
        };
        let depends_on = t
            .depends_on
            .iter()
            .map(|d| DependencyInfo {
                prerequisite: d.prerequisite.0,
                kind: d.kind.to_string(),
            })
            .collect();
        let batch_barrier = t.batch_barrier.as_ref().map(|b| BatchBarrierInfo {
            name: b.name.clone(),
            order: b.order,
        });
        let gate_report = t.status.gate_report().cloned();
        let failing_checks = t
            .status
            .failing_check_names()
            .into_iter()
            .map(String::from)
            .collect();
        let gate_history = t.gate_history.clone();
        Self {
            id: t.id.0,
            repo: t.repo.to_string(),
            title: t.title,
            description: t.description,
            status: t.status.label().to_string(),
            retry_count: t.retry_count,
            requirement_id: t.requirement_id,
            acceptance_criteria: t.acceptance_criteria,
            tagged_criteria: t.tagged_criteria,
            verification_report,
            depends_on,
            batch_barrier,
            gate_report,
            failing_checks,
            gate_history,
            created_at: t.created_at.to_rfc3339(),
            updated_at: t.updated_at.to_rfc3339(),
        }
    }
}

async fn list_tasks(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<TaskListQuery>,
) -> Result<Json<Vec<TaskResponse>>, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let repo_filter = query
        .repo
        .as_deref()
        .map(|r| r.parse::<RepoName>())
        .transpose()
        .map_err(|e| AppError::internal(format!("invalid repo: {e}")))?;

    let tasks = store.list(query.status.as_deref(), repo_filter.as_ref())?;
    let response: Vec<TaskResponse> = tasks.into_iter().map(TaskResponse::from).collect();
    Ok(Json(response))
}

async fn get_task(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Json<TaskResponse>, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let task = store
        .get(&TaskId(id))?
        .ok_or_else(|| AppError::internal(format!("task {id} not found")))?;

    Ok(Json(TaskResponse::from(task)))
}

#[derive(Deserialize)]
struct CreateTaskRequest {
    repo: String,
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    requirement_id: Option<String>,
    #[serde(default)]
    acceptance_criteria: Vec<String>,
    /// Task IDs this task depends on (hard dependencies by default).
    #[serde(default)]
    depends_on: Vec<i64>,
    /// Optional batch barrier for grouping tasks.
    #[serde(default)]
    batch_barrier: Option<CreateBatchBarrier>,
}

#[derive(Deserialize)]
struct CreateBatchBarrier {
    name: String,
    order: u32,
}

async fn create_task(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<CreateTaskRequest>,
) -> Result<(StatusCode, Json<TaskResponse>), AppError> {
    use thrum_core::dependency::{BatchBarrier, TaskDependency};

    let repo_name = RepoName::new(&req.repo);

    let db = state.db();
    let store = TaskStore::new(db);

    let mut task = Task::new(repo_name, req.title, req.description);
    task.requirement_id = req.requirement_id;
    // Enrich criteria with verification tags if not already tagged
    task.acceptance_criteria = thrum_core::verification::enrich_criteria(&req.acceptance_criteria);
    let audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
    task.tagged_criteria = audit.tagged_criteria;

    // Set up dependencies
    task.depends_on = req
        .depends_on
        .iter()
        .map(|&id| TaskDependency::hard(TaskId(id)))
        .collect();

    // Set up batch barrier
    if let Some(bb) = req.batch_barrier {
        task.batch_barrier = Some(BatchBarrier::new(bb.name, bb.order));
    }

    let task = store.insert(task)?;
    Ok((StatusCode::CREATED, Json(TaskResponse::from(task))))
}

async fn approve_task(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Json<TaskResponse>, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| AppError::internal(format!("task {id} not found")))?;

    if !task.status.needs_human() {
        return Err(AppError::internal(format!(
            "task {} is '{}', not awaiting approval",
            id,
            task.status.label()
        )));
    }

    task.status = TaskStatus::Approved;
    task.updated_at = Utc::now();
    store.update(&task)?;

    Ok(Json(TaskResponse::from(task)))
}

#[derive(Deserialize)]
struct RejectRequest {
    feedback: String,
}

async fn reject_task(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
    Json(req): Json<RejectRequest>,
) -> Result<Json<TaskResponse>, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| AppError::internal(format!("task {id} not found")))?;

    task.status = TaskStatus::Rejected {
        feedback: req.feedback,
    };
    task.updated_at = Utc::now();
    store.update(&task)?;

    Ok(Json(TaskResponse::from(task)))
}

// ─── Spec ────────────────────────────────────────────────────────────────

/// GET /api/v1/tasks/{id}/spec — view a task's structured spec
async fn get_task_spec(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Json<Option<thrum_core::spec::Spec>>, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let task = store
        .get(&TaskId(id))?
        .ok_or_else(|| AppError::internal(format!("task {id} not found")))?;
    Ok(Json(task.spec))
}

#[derive(Deserialize)]
struct SetSpecRequest {
    spec: thrum_core::spec::Spec,
}

/// POST /api/v1/tasks/{id}/spec — set a task's structured spec
async fn set_task_spec(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
    Json(req): Json<SetSpecRequest>,
) -> Result<Json<TaskResponse>, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| AppError::internal(format!("task {id} not found")))?;

    task.acceptance_criteria = req.spec.tagged_acceptance_criteria();
    let audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
    task.tagged_criteria = audit.tagged_criteria;

    if task.requirement_id.is_none() {
        task.requirement_id = req.spec.requirements.first().map(|r| r.id.clone());
    }

    task.spec = Some(req.spec);
    task.updated_at = Utc::now();
    store.update(&task)?;

    Ok(Json(TaskResponse::from(task)))
}

// ─── Dependencies ────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct AddDependencyRequest {
    prerequisite_id: i64,
    #[serde(default = "default_dep_kind")]
    kind: String,
}

fn default_dep_kind() -> String {
    "hard".into()
}

/// POST /api/v1/tasks/{id}/dependencies — add a dependency.
async fn add_dependency(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
    Json(req): Json<AddDependencyRequest>,
) -> Result<Json<TaskResponse>, AppError> {
    use thrum_core::dependency::{DependencyKind, TaskDependency};

    let db = state.db();
    let store = TaskStore::new(db);

    let mut task = store
        .get(&TaskId(id))?
        .ok_or_else(|| AppError::internal(format!("task {id} not found")))?;

    // Verify the prerequisite task exists
    store.get(&TaskId(req.prerequisite_id))?.ok_or_else(|| {
        AppError::internal(format!(
            "prerequisite task {} not found",
            req.prerequisite_id
        ))
    })?;

    // Prevent self-dependency
    if req.prerequisite_id == id {
        return Err(AppError::internal("task cannot depend on itself"));
    }

    let kind = match req.kind.as_str() {
        "soft" => DependencyKind::SoftOrder,
        _ => DependencyKind::MustFinishBefore,
    };

    // Check for duplicate
    let already_exists = task
        .depends_on
        .iter()
        .any(|d| d.prerequisite.0 == req.prerequisite_id);
    if !already_exists {
        task.depends_on.push(TaskDependency {
            prerequisite: TaskId(req.prerequisite_id),
            kind,
        });

        // Check for cycles in the resulting graph
        let all_tasks = store.list(None, None)?;
        let mut check_tasks = all_tasks;
        // Update the task in the list for the cycle check
        if let Some(pos) = check_tasks.iter().position(|t| t.id.0 == id) {
            check_tasks[pos] = task.clone();
        }
        let graph = thrum_core::dependency::DependencyGraph::from_tasks(&check_tasks);
        if graph.find_cycle().is_some() {
            return Err(AppError::internal(format!(
                "adding dependency on TASK-{:04} would create a cycle",
                req.prerequisite_id
            )));
        }

        task.updated_at = Utc::now();
        store.update(&task)?;
    }

    Ok(Json(TaskResponse::from(task)))
}

/// GET /api/v1/tasks/{id}/dependencies — get dependencies for a task.
async fn get_dependencies(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<DependencyInfo>>, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let task = store
        .get(&TaskId(id))?
        .ok_or_else(|| AppError::internal(format!("task {id} not found")))?;

    let deps: Vec<DependencyInfo> = task
        .depends_on
        .iter()
        .map(|d| DependencyInfo {
            prerequisite: d.prerequisite.0,
            kind: d.kind.to_string(),
        })
        .collect();

    Ok(Json(deps))
}

/// GET /api/v1/dependencies/graph — full dependency graph with ordering info.
#[derive(Serialize)]
struct DependencyGraphResponse {
    nodes: Vec<DependencyNodeInfo>,
    edges: Vec<DependencyEdgeInfo>,
    topological_order: Vec<i64>,
    has_cycle: bool,
    predicted_conflicts: Vec<PredictedConflictInfo>,
}

#[derive(Serialize)]
struct DependencyNodeInfo {
    id: i64,
    title: String,
    status: String,
    is_ready: bool,
}

#[derive(Serialize)]
struct DependencyEdgeInfo {
    from: i64,
    to: i64,
    kind: String,
}

#[derive(Serialize)]
struct PredictedConflictInfo {
    task_a: i64,
    task_b: i64,
    path: String,
    severity: String,
}

async fn dependency_graph(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<DependencyGraphResponse>, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);
    let tasks = store.list(None, None)?;

    let completed: std::collections::HashSet<i64> = tasks
        .iter()
        .filter(|t| t.status.is_terminal())
        .map(|t| t.id.0)
        .collect();

    let graph = thrum_core::dependency::DependencyGraph::from_tasks(&tasks);
    let has_cycle = graph.find_cycle().is_some();
    let topological_order = graph.topological_sort().unwrap_or_default();

    let nodes: Vec<DependencyNodeInfo> = tasks
        .iter()
        .map(|t| DependencyNodeInfo {
            id: t.id.0,
            title: t.title.clone(),
            status: t.status.label().to_string(),
            is_ready: t.dependencies_satisfied(&completed),
        })
        .collect();

    let mut edges = Vec::new();
    for task in &tasks {
        for dep in &task.depends_on {
            edges.push(DependencyEdgeInfo {
                from: dep.prerequisite.0,
                to: task.id.0,
                kind: dep.kind.to_string(),
            });
        }
    }

    let pending_tasks: Vec<_> = tasks
        .iter()
        .filter(|t| matches!(t.status, TaskStatus::Pending))
        .cloned()
        .collect();
    let conflicts = thrum_core::dependency::predict_conflicts(&pending_tasks);
    let predicted_conflicts: Vec<PredictedConflictInfo> = conflicts
        .iter()
        .map(|c| PredictedConflictInfo {
            task_a: c.task_a.0,
            task_b: c.task_b.0,
            path: c.path.display().to_string(),
            severity: c.severity.to_string(),
        })
        .collect();

    Ok(Json(DependencyGraphResponse {
        nodes,
        edges,
        topological_order,
        has_cycle,
        predicted_conflicts,
    }))
}

// ─── Diff ────────────────────────────────────────────────────────────────

/// GET /api/v1/tasks/{id}/diff
///
/// Returns the full unified diff for a task's branch vs. the default branch.
/// Only available for tasks in `Reviewing` or `AwaitingApproval` state.
/// Returns plain text (not JSON) so it can be displayed directly in chat.
async fn get_task_diff(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, AppError> {
    let db = state.db();
    let store = TaskStore::new(db);

    let task = store
        .get(&TaskId(id))?
        .ok_or_else(|| AppError::not_found(format!("task {id} not found")))?;

    if !task.status.is_reviewable() {
        return Err(AppError::not_found(format!(
            "task {} is '{}', diff only available for reviewing or awaiting-approval tasks",
            id,
            task.status.label()
        )));
    }

    let repos_config = state.repos_config()?;
    let repo_config = repos_config
        .get(&task.repo)
        .ok_or_else(|| AppError::not_found(format!("repo '{}' not found in config", task.repo)))?;

    let git_repo = GitRepo::open(&repo_config.path)
        .map_err(|e| AppError::internal(format!("failed to open git repo: {e}")))?;

    let branch = task.branch_name();
    let diff = git_repo
        .diff_patch_for_branch(&branch)
        .map_err(|e| AppError::internal(format!("failed to generate diff: {e}")))?;

    Ok((
        StatusCode::OK,
        [("content-type", "text/plain; charset=utf-8")],
        diff,
    ))
}

// ─── Traces ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct TracesQuery {
    #[serde(default = "default_trace_limit")]
    limit: usize,
    level: Option<String>,
    target: Option<String>,
}

fn default_trace_limit() -> usize {
    50
}

async fn list_traces(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<TracesQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let reader = TraceReader::new(&state.trace_dir);
    let filter = TraceFilter {
        limit: Some(query.limit),
        level: query.level,
        target_prefix: query.target,
        field_filter: None,
        pipeline_only: false,
    };

    let events = reader.read_events(&filter)?;
    let json_events: Vec<serde_json::Value> = events
        .iter()
        .map(|e| serde_json::to_value(e).unwrap_or_default())
        .collect();

    Ok(Json(serde_json::json!({
        "count": json_events.len(),
        "events": json_events,
    })))
}

// ─── Traceability Records ────────────────────────────────────────────

#[derive(Deserialize)]
struct TraceRecordsQuery {
    task_id: Option<i64>,
    requirement_id: Option<String>,
}

/// GET /api/v1/traces/records — list traceability records filtered by task or requirement.
async fn list_trace_records(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<TraceRecordsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let db = state.db();
    let store = thrum_db::trace_store::TraceStore::new(db);
    let records = store.list_all(query.task_id, query.requirement_id.as_deref())?;

    Ok(Json(serde_json::json!({
        "count": records.len(),
        "records": records,
    })))
}

/// GET /api/v1/traces/matrix — build and return a TraceabilityMatrix.
async fn trace_matrix(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<TraceRecordsQuery>,
) -> Result<Json<thrum_core::traceability::TraceabilityMatrix>, AppError> {
    let db = state.db();
    let store = thrum_db::trace_store::TraceStore::new(db);
    let records = store.list_all(query.task_id, query.requirement_id.as_deref())?;
    let matrix = thrum_core::traceability::TraceabilityMatrix::from_records(&records);
    Ok(Json(matrix))
}

/// GET /api/v1/traces/needs.json — export trace records as sphinx-needs format.
async fn trace_needs_json(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<TraceRecordsQuery>,
) -> Result<Json<thrum_core::sphinx_needs::NeedsJson>, AppError> {
    let db = state.db();
    let store = thrum_db::trace_store::TraceStore::new(db);
    let records = store.list_all(query.task_id, query.requirement_id.as_deref())?;

    let mut needs_json =
        thrum_core::sphinx_needs::NeedsJson::new("thrum", env!("CARGO_PKG_VERSION"));
    for record in &records {
        let needs = thrum_core::sphinx_needs::trace_record_to_needs(record);
        for need in needs {
            needs_json.add(need);
        }
    }

    Ok(Json(needs_json))
}

// ─── Sync ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct SyncRequest {
    repo: String,
}

#[derive(Serialize)]
struct SyncResponse {
    success: bool,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    branches_rebased: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branches_conflicted: Option<u32>,
}

async fn trigger_sync(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<SyncRequest>,
) -> Result<Json<SyncResponse>, AppError> {
    let repo_name = RepoName::new(&req.repo);

    let repos_config = state.repos_config()?;
    let repo_config = repos_config
        .get(&repo_name)
        .ok_or_else(|| AppError::not_found(format!("repo '{}' not found in config", req.repo)))?;

    let db = state.db();
    let task_store = TaskStore::new(db);

    match thrum_runner::sync::trigger_manual_sync(
        &repo_config.path,
        &repo_name,
        &task_store,
        &state.event_bus,
    ) {
        Ok(record) => Ok(Json(SyncResponse {
            success: true,
            message: format!(
                "Sync completed: {} branches rebased, {} conflicts",
                record.branches_rebased, record.branches_conflicted
            ),
            branches_rebased: Some(record.branches_rebased),
            branches_conflicted: Some(record.branches_conflicted),
        })),
        Err(e) => Ok(Json(SyncResponse {
            success: false,
            message: format!("Sync failed: {e}"),
            branches_rebased: None,
            branches_conflicted: None,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use thrum_core::task::{CheckpointSummary, GateLevel, GateReport};
    use tower::ServiceExt;

    fn test_state() -> (Arc<ApiState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.redb");
        let state = Arc::new(ApiState::new(&db_path, dir.path().join("traces"), None).unwrap());
        (state, dir) // Keep dir alive for the test duration
    }

    #[tokio::test]
    async fn health_endpoint() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn task_crud_lifecycle() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        // Create a task
        let create_body = serde_json::json!({
            "repo": "loom",
            "title": "Test task via API",
            "description": "A test"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&create_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn diff_endpoint_returns_404_for_missing_task() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tasks/999/diff")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn diff_endpoint_returns_404_for_pending_task() {
        let (state, _dir) = test_state();

        // Create a task (starts as Pending)
        {
            let store = TaskStore::new(state.db());
            let task = Task::new(RepoName::new("test"), "Test".into(), "desc".into());
            store.insert(task).unwrap();
        }

        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tasks/1/diff")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_serves_html() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("Thrum Dashboard"));
        assert!(html.contains("htmx.org"));
        // Unified dashboard has budget, memory, and agent sections
        assert!(html.contains("budget-bar"));
        assert!(html.contains("memory-section"));
        assert!(html.contains("agent-grid"));
    }

    #[tokio::test]
    async fn dashboard_css_served() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/assets/style.css")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let ct = response.headers().get("content-type").unwrap();
        assert_eq!(ct, "text/css; charset=utf-8");
    }

    #[tokio::test]
    async fn dashboard_status_partial() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("status-grid"));
        assert!(html.contains("Pending"));
    }

    #[tokio::test]
    async fn dashboard_tasks_partial_empty() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/tasks")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("No tasks in queue"));
    }

    #[tokio::test]
    async fn dashboard_tasks_partial_with_tasks() {
        let (state, _dir) = test_state();

        // Insert a task directly via the shared DB
        {
            let store = TaskStore::new(state.db());
            let task = Task::new(RepoName::new("loom"), "Test task".into(), "desc".into());
            store.insert(task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/tasks")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("task-table"));
        assert!(html.contains("loom"));
        assert!(html.contains("Test task"));
        assert!(html.contains("pending"));
        // Unified dashboard includes timeline and expandable rows
        assert!(html.contains("timeline"));
        assert!(html.contains("task-row"));
    }

    #[tokio::test]
    async fn dashboard_activity_partial_empty() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/activity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("No activity yet"));
    }

    #[tokio::test]
    async fn sse_endpoint_returns_200() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/events/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            ct.contains("text/event-stream"),
            "expected text/event-stream, got: {ct}"
        );
    }

    #[tokio::test]
    async fn unified_dashboard_includes_websocket_and_sse_fallback() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        // Dashboard connects via WebSocket first
        assert!(html.contains("WebSocket"));
        assert!(html.contains("connectWebSocket"));
        assert!(html.contains("/ws"));
        // SSE fallback is still present
        assert!(html.contains("EventSource"));
        assert!(html.contains("/api/v1/events/stream"));
        assert!(html.contains("connectSSE"));
        assert!(html.contains("agent-grid"));
        // Also still has HTMX polling partials
        assert!(html.contains("partials/budget"));
        assert!(html.contains("partials/memory"));
    }

    #[tokio::test]
    async fn dashboard_budget_partial() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/budget")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("budget-widget"));
    }

    #[tokio::test]
    async fn dashboard_memory_partial() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/memory")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("memory-list"));
    }

    #[tokio::test]
    async fn dashboard_task_detail_partial() {
        let (state, _dir) = test_state();

        // Insert a task so we can fetch its detail
        {
            let store = TaskStore::new(state.db());
            let mut task = Task::new(
                RepoName::new("loom"),
                "Detail test".into(),
                "A description".into(),
            );
            task.acceptance_criteria = vec!["criterion 1".into()];
            store.insert(task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/task-detail/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("task-detail"));
        assert!(html.contains("A description"));
        assert!(html.contains("criterion 1"));
        assert!(html.contains("branch-name"));
    }

    #[tokio::test]
    async fn api_state_with_event_bus() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.redb");
        let event_bus = EventBus::new();
        let state =
            ApiState::with_event_bus(&db_path, dir.path().join("traces"), None, event_bus.clone())
                .unwrap();
        assert_eq!(state.event_bus.subscriber_count(), 0);
        let _rx = state.event_bus.subscribe();
        assert_eq!(event_bus.subscriber_count(), 1);
    }

    // ─── --serve flag verification tests ─────────────────────────────────

    /// Helper: spin up the API server on an OS-assigned port and return the base URL.
    /// The returned `tempfile::TempDir` must be kept alive for the duration of the test.
    async fn start_serve(state: Arc<ApiState>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let handle = tokio::spawn(async move {
            let app = api_router(state);
            axum::serve(listener, app).await.unwrap();
        });

        // Give the server a moment to start accepting connections
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        (base_url, handle)
    }

    #[tokio::test]
    async fn serve_binds_and_responds() {
        let (state, _dir) = test_state();
        let (base_url, _handle) = start_serve(state).await;

        // Hit the health endpoint over real TCP
        let resp = reqwest::get(format!("{base_url}/api/v1/health"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "ok");
    }

    #[tokio::test]
    async fn serve_with_shared_db_exposes_a2a_agent_card() {
        // This exercises the exact ApiState::with_shared_db path that --serve uses
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.redb");
        let shared_db = Arc::new(thrum_db::open_db(&db_path).unwrap());
        let event_bus = EventBus::new();
        let state = Arc::new(ApiState::with_shared_db(
            shared_db,
            dir.path().join("traces"),
            None,
            event_bus,
        ));

        let (base_url, _handle) = start_serve(state).await;

        let resp = reqwest::get(format!("{base_url}/.well-known/agent.json"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let card: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(card["name"], "Thrum");
        assert_eq!(card["capabilities"]["streaming"], true);
        // Agent card should advertise 3 skills: implement, review, status
        assert_eq!(card["skills"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn serve_a2a_roundtrip_via_tcp() {
        // Full A2A roundtrip through real HTTP: SendMessage → GetTask
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.redb");
        let shared_db = Arc::new(thrum_db::open_db(&db_path).unwrap());
        let event_bus = EventBus::new();
        let state = Arc::new(ApiState::with_shared_db(
            shared_db,
            dir.path().join("traces"),
            None,
            event_bus,
        ));

        let (base_url, _handle) = start_serve(state).await;

        let client = reqwest::Client::new();

        // 1. Create a task via A2A SendMessage
        let send_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "a2a.SendMessage",
            "params": {
                "message": {
                    "message_id": "test-m1",
                    "role": "user",
                    "parts": [{"type": "text", "text": "Verify --serve flag\nEnd-to-end test"}]
                },
                "metadata": {"repo": "test-repo"}
            }
        });

        let resp = client
            .post(format!("{base_url}/a2a"))
            .json(&send_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let rpc_resp: serde_json::Value = resp.json().await.unwrap();
        assert!(rpc_resp["error"].is_null(), "expected no error: {rpc_resp}");
        let task_id = rpc_resp["result"]["id"].as_str().unwrap().to_string();
        assert!(task_id.starts_with("thrum-"));
        assert_eq!(rpc_resp["result"]["status"]["state"], "submitted");
        assert_eq!(rpc_resp["result"]["metadata"]["repo"], "test-repo");

        // 2. Retrieve the same task via A2A GetTask
        let get_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "a2a.GetTask",
            "params": {"task_id": task_id}
        });

        let resp = client
            .post(format!("{base_url}/a2a"))
            .json(&get_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let rpc_resp: serde_json::Value = resp.json().await.unwrap();
        assert!(rpc_resp["error"].is_null());
        assert_eq!(rpc_resp["result"]["id"], task_id);

        // 3. Verify the task also shows up in ListTasks
        let list_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "a2a.ListTasks",
            "params": {}
        });

        let resp = client
            .post(format!("{base_url}/a2a"))
            .json(&list_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let rpc_resp: serde_json::Value = resp.json().await.unwrap();
        let tasks = rpc_resp["result"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["id"], task_id);
    }

    #[tokio::test]
    async fn serve_shared_event_bus_delivers_events() {
        // Verify that events emitted on a shared EventBus reach the API's SSE endpoint.
        // This is the core mechanism that makes --serve useful: the engine emits events
        // on the bus, and the API server streams them to subscribers.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.redb");
        let shared_db = Arc::new(thrum_db::open_db(&db_path).unwrap());
        let event_bus = EventBus::new();
        let state = Arc::new(ApiState::with_shared_db(
            shared_db,
            dir.path().join("traces"),
            None,
            event_bus.clone(),
        ));

        let (base_url, _handle) = start_serve(state).await;

        // Verify the SSE endpoint is available
        let resp = reqwest::get(format!("{base_url}/api/v1/events/stream"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            ct.contains("text/event-stream"),
            "expected text/event-stream, got: {ct}"
        );

        // Verify the shared event bus is actually connected:
        // subscribing through the bus should see events emitted externally.
        let mut rx = event_bus.subscribe();
        event_bus.emit(thrum_core::event::EventKind::TaskStateChange {
            task_id: TaskId(42),
            repo: RepoName::new("test"),
            from: "pending".into(),
            to: "implementing".into(),
        });
        let event = rx.recv().await.unwrap();
        assert!(matches!(
            event.kind,
            thrum_core::event::EventKind::TaskStateChange { .. }
        ));
    }

    #[tokio::test]
    async fn serve_rest_and_a2a_share_state() {
        // Verify that a task created via REST API is visible through A2A and vice versa.
        // This confirms the shared Arc<Database> is working correctly under --serve.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.redb");
        let shared_db = Arc::new(thrum_db::open_db(&db_path).unwrap());
        let event_bus = EventBus::new();
        let state = Arc::new(ApiState::with_shared_db(
            shared_db,
            dir.path().join("traces"),
            None,
            event_bus,
        ));

        let (base_url, _handle) = start_serve(state).await;
        let client = reqwest::Client::new();

        // Create via REST
        let create_body = serde_json::json!({
            "repo": "cross-check",
            "title": "REST-created task",
            "description": "Should be visible via A2A"
        });
        let resp = client
            .post(format!("{base_url}/api/v1/tasks"))
            .json(&create_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let task: serde_json::Value = resp.json().await.unwrap();
        let task_id = task["id"].as_i64().unwrap();

        // Retrieve via A2A GetTask
        let get_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "a2a.GetTask",
            "params": {"task_id": format!("thrum-{task_id}")}
        });
        let resp = client
            .post(format!("{base_url}/a2a"))
            .json(&get_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let rpc_resp: serde_json::Value = resp.json().await.unwrap();
        assert!(rpc_resp["error"].is_null());
        assert_eq!(rpc_resp["result"]["id"], format!("thrum-{task_id}"));
        assert_eq!(rpc_resp["result"]["metadata"]["repo"], "cross-check");
    }

    #[tokio::test]
    async fn review_page_returns_404_for_missing_task() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/tasks/999/review")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn review_page_rejects_non_awaiting_task() {
        let (state, _dir) = test_state();

        // Create a task (starts as Pending — not awaiting approval)
        {
            let store = TaskStore::new(state.db());
            let task = Task::new(RepoName::new("test"), "Test".into(), "desc".into());
            store.insert(task).unwrap();
        }

        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/tasks/1/review")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("review page only available"));
    }

    #[tokio::test]
    async fn review_page_renders_for_awaiting_approval_task() {
        let (state, _dir) = test_state();

        // Create a task and set it to AwaitingApproval with a CheckpointSummary
        {
            use thrum_core::task::{CheckResult, CheckpointSummary, GateLevel, GateReport};

            let store = TaskStore::new(state.db());
            let mut task = Task::new(
                RepoName::new("loom"),
                "Add widget feature".into(),
                "Implement the widget".into(),
            );
            task.acceptance_criteria = vec!["Widget renders correctly".into()];
            let mut task = store.insert(task).unwrap();

            task.status = TaskStatus::AwaitingApproval {
                summary: CheckpointSummary {
                    diff_summary: "3 files changed, 42 insertions(+), 7 deletions(-)".into(),
                    reviewer_output: "Code looks good, tests pass.".into(),
                    gate1_report: GateReport {
                        level: GateLevel::Quality,
                        checks: vec![
                            CheckResult::simple("cargo_fmt", true, "", "", 0),
                            CheckResult::simple("cargo_test", true, "test result: ok", "", 0),
                        ],
                        passed: true,
                        duration_secs: 12.5,
                    },
                    gate2_report: None,
                    trust_assessment: None,
                },
            };
            store.update(&task).unwrap();
        }

        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/tasks/1/review")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();

        // Verify key sections are present
        assert!(html.contains("Review Task"), "should have page title");
        assert!(html.contains("TASK-0001"), "should show task ID");
        assert!(
            html.contains("Add widget feature"),
            "should show task title"
        );
        assert!(
            html.contains("Implement the widget"),
            "should show description"
        );
        assert!(
            html.contains("Widget renders correctly"),
            "should show acceptance criteria"
        );
        assert!(
            html.contains("Code looks good"),
            "should show reviewer output"
        );
        assert!(
            html.contains("Gate Reports"),
            "should have gate reports section"
        );
        assert!(
            html.contains("cargo_fmt"),
            "should show individual gate checks"
        );
        assert!(html.contains("cargo_test"), "should show test check");
        assert!(
            html.contains("Memory Context"),
            "should have memory section"
        );
        // Convergence section only shows for retried tasks
        assert!(html.contains("Approve"), "should have approve button");
        assert!(html.contains("Reject"), "should have reject button");
        assert!(
            html.contains("/dashboard/tasks/1/review/diff"),
            "should have HTMX diff loader"
        );
        // Delta summary
        assert!(html.contains("+42"), "should show insertions count");
        assert!(html.contains("-7"), "should show deletions count");
    }

    #[tokio::test]
    async fn review_css_served() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/assets/review.css")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let ct = response.headers().get("content-type").unwrap();
        assert_eq!(ct, "text/css; charset=utf-8");
    }

    #[tokio::test]
    async fn sync_endpoint_returns_error_for_unknown_repo() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let body = serde_json::json!({ "repo": "nonexistent" });
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/sync")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Config not set, so it should fail
        assert_ne!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn dashboard_includes_sync_section() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("Remote Sync"));
        assert!(html.contains("sync-controls"));
    }

    #[tokio::test]
    async fn trace_records_endpoint_empty() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/traces/records")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["count"], 0);
    }

    #[tokio::test]
    async fn trace_records_endpoint_with_data() {
        let (state, _dir) = test_state();

        // Insert a trace record directly
        {
            use thrum_core::traceability::{TraceArtifact, TraceRecord};
            let store = thrum_db::trace_store::TraceStore::new(state.db());
            let record = TraceRecord {
                id: 0,
                task_id: 1,
                requirement_id: "REQ-001".into(),
                artifact: TraceArtifact::Requirement {
                    title: "Test req".into(),
                    description: "Test desc".into(),
                },
                created_at: chrono::Utc::now(),
            };
            store.insert(record).unwrap();
        }

        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/traces/records?task_id=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["count"], 1);
    }

    #[tokio::test]
    async fn trace_matrix_endpoint() {
        let (state, _dir) = test_state();

        // Insert some trace records
        {
            use thrum_core::traceability::{TraceArtifact, TraceRecord};
            let store = thrum_db::trace_store::TraceStore::new(state.db());
            store
                .insert(TraceRecord {
                    id: 0,
                    task_id: 1,
                    requirement_id: "REQ-001".into(),
                    artifact: TraceArtifact::Test {
                        gate_level: "Quality".into(),
                        passed: true,
                        report_json: "{}".into(),
                    },
                    created_at: chrono::Utc::now(),
                })
                .unwrap();
        }

        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/traces/matrix")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["entries"].as_array().unwrap().len(), 1);
        assert_eq!(json["entries"][0]["requirement_id"], "REQ-001");
        assert_eq!(json["entries"][0]["test_status"], true);
    }

    #[tokio::test]
    async fn trace_needs_json_endpoint() {
        let (state, _dir) = test_state();

        {
            use thrum_core::traceability::{TraceArtifact, TraceRecord};
            let store = thrum_db::trace_store::TraceStore::new(state.db());
            store
                .insert(TraceRecord {
                    id: 0,
                    task_id: 1,
                    requirement_id: "REQ-LOOM-001".into(),
                    artifact: TraceArtifact::Requirement {
                        title: "Add popcnt".into(),
                        description: "Support popcount".into(),
                    },
                    created_at: chrono::Utc::now(),
                })
                .unwrap();
        }

        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/traces/needs.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["project"], "thrum");
        assert!(
            json["needs"]
                .as_object()
                .unwrap()
                .contains_key("REQ_LOOM_001")
        );
    }

    #[tokio::test]
    async fn dashboard_traceability_section() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("Traceability"));
        assert!(html.contains("partials/traceability"));
    }

    #[tokio::test]
    async fn dashboard_traceability_partial_empty() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/traceability")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("No traceability records yet"));
    }

    #[tokio::test]
    async fn dashboard_traceability_partial_with_records() {
        let (state, _dir) = test_state();

        // Insert a trace record
        {
            use thrum_core::traceability::{TraceArtifact, TraceRecord};
            let store = thrum_db::trace_store::TraceStore::new(state.db());
            store
                .insert(TraceRecord {
                    id: 0,
                    task_id: 1,
                    requirement_id: "REQ-001".into(),
                    artifact: TraceArtifact::Requirement {
                        title: "Test req".into(),
                        description: "Test desc".into(),
                    },
                    created_at: chrono::Utc::now(),
                })
                .unwrap();
            store
                .insert(TraceRecord {
                    id: 0,
                    task_id: 1,
                    requirement_id: "REQ-001".into(),
                    artifact: TraceArtifact::Test {
                        gate_level: "Quality".into(),
                        passed: true,
                        report_json: "{}".into(),
                    },
                    created_at: chrono::Utc::now(),
                })
                .unwrap();
        }

        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/traceability")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("V-Model Traceability Chain"));
        assert!(html.contains("REQ-001"));
        assert!(html.contains("vmodel-step"));
    }

    // ─── Spec API tests ─────────────────────────────────────────────────

    #[tokio::test]
    async fn spec_api_get_returns_none_for_new_task() {
        let (state, _dir) = test_state();
        // Create a task first
        {
            let db = state.db();
            let store = TaskStore::new(db);
            let task = Task::new(RepoName::new("test"), "Spec test".into(), "desc".into());
            store.insert(task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tasks/1/spec")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let spec: Option<thrum_core::spec::Spec> = serde_json::from_slice(&body).unwrap();
        assert!(spec.is_none());
    }

    #[tokio::test]
    async fn spec_api_set_and_get_roundtrip() {
        let (state, _dir) = test_state();
        // Create a task
        {
            let db = state.db();
            let store = TaskStore::new(db);
            let task = Task::new(RepoName::new("test"), "Spec test".into(), "desc".into());
            store.insert(task).unwrap();
        }

        // Set a spec via POST
        let spec_body = serde_json::json!({
            "spec": {
                "title": "API spec test",
                "context": "Testing API endpoint",
                "requirements": [{
                    "id": "REQ-API-001",
                    "description": "Must work via API",
                    "rationale": "API integration",
                    "priority": "P1"
                }],
                "design": {
                    "approach": "Direct API call",
                    "affected_files": ["src/api.rs"]
                },
                "acceptance_criteria": ["API works (TEST)"],
                "proof_obligations": [],
                "test_plan": []
            }
        });

        let app = api_router(state.clone());
    #[test]
    fn dashboard_has_no_polling_triggers() {
        let html = include_str!("../assets/dashboard.html");
        // No hx-trigger should contain "every" (polling pattern)
        for line in html.lines() {
            if line.contains("hx-trigger") && line.contains("every") {
                panic!("Found polling trigger in dashboard.html: {}", line.trim());
            }
        }
    }

    #[test]
    fn dashboard_uses_event_driven_triggers() {
        let html = include_str!("../assets/dashboard.html");
        // All sections should use custom event triggers instead of polling
        assert!(
            html.contains("refreshBudget"),
            "budget section should use refreshBudget trigger"
        );
        assert!(
            html.contains("refreshStatus"),
            "status section should use refreshStatus trigger"
        );
        assert!(
            html.contains("refreshTasks"),
            "task section should use refreshTasks trigger"
        );
        assert!(
            html.contains("refreshMemory"),
            "memory section should use refreshMemory trigger"
        );
        assert!(
            html.contains("refreshTraceability"),
            "traceability section should use refreshTraceability trigger"
        );
        assert!(
            html.contains("refreshActivity"),
            "activity section should use refreshActivity trigger"
        );
    }

    #[test]
    fn dashboard_still_has_initial_load() {
        let html = include_str!("../assets/dashboard.html");
        // Every section should still load on page load
        let load_triggers = html.matches("hx-trigger=\"load").count();
        assert!(
            load_triggers >= 5,
            "expected at least 5 initial load triggers, found {load_triggers}"
        );
    }

    #[test]
    fn dashboard_has_form_protection() {
        let html = include_str!("../assets/dashboard.html");
        assert!(
            html.contains("sectionHasActiveForm"),
            "dashboard should have form protection function"
        );
        assert!(
            html.contains("safeRefreshSection"),
            "dashboard should have safe refresh function"
        );
    }

    #[test]
    fn dashboard_has_checkbox_persistence() {
        let html = include_str!("../assets/dashboard.html");
        assert!(
            html.contains("saveCheckboxState"),
            "dashboard should save checkbox state"
        );
        assert!(
            html.contains("restoreCheckboxState"),
            "dashboard should restore checkbox state"
        );
    }

    #[test]
    fn dashboard_action_banners_persist_until_dismissed() {
        let html = include_str!("../assets/dashboard.html");
        // Should have dismiss button functionality
        assert!(
            html.contains("addDismissButton"),
            "dashboard should add dismiss buttons to action results"
        );
        assert!(
            html.contains("action-dismiss"),
            "dashboard should use action-dismiss class"
        );
        // Should NOT auto-clear action results via setTimeout
        let show_fn_pos = html.find("function showActionResult").unwrap();
        let show_fn_end = html[show_fn_pos..].find("\n    }").unwrap() + show_fn_pos;
        let show_fn_body = &html[show_fn_pos..show_fn_end];
        assert!(
            !show_fn_body.contains("setTimeout"),
            "showActionResult should not use setTimeout for auto-clearing"
        );
    }

    #[test]
    fn dashboard_handles_budget_and_memory_events() {
        let html = include_str!("../assets/dashboard.html");
        assert!(
            html.contains("BudgetUpdated"),
            "dashboard should handle BudgetUpdated events"
        );
        assert!(
            html.contains("MemoryUpdated"),
            "dashboard should handle MemoryUpdated events"
        );
    }

    #[test]
    fn dashboard_has_debounced_task_refresh() {
        let html = include_str!("../assets/dashboard.html");
        assert!(
            html.contains("_taskRefreshTimer"),
            "dashboard should have debounced task refresh timer"
        );
    }

    #[test]
    fn dashboard_refreshes_on_agent_and_gate_completion() {
        let html = include_str!("../assets/dashboard.html");
        // Find the AgentFinished handler block and verify it triggers section refresh
        let af_pos = html
            .find("kind.AgentFinished")
            .expect("should have AgentFinished handler");
        let af_end = af_pos + 1000.min(html.len() - af_pos);
        let af_block = &html[af_pos..af_end];
        assert!(
            af_block.contains("refreshTasks") || af_block.contains("safeRefreshSection"),
            "AgentFinished handler should trigger task refresh. Block:\n{af_block}"
        );
        // Find the GateFinished handler block and verify it triggers section refresh
        let gf_pos = html
            .find("kind.GateFinished")
            .expect("should have GateFinished handler");
        let gf_end = gf_pos + 1000.min(html.len() - gf_pos);
        let gf_block = &html[gf_pos..gf_end];
        assert!(
            gf_block.contains("refreshTasks") || gf_block.contains("safeRefreshSection"),
            "GateFinished handler should trigger task refresh. Block:\n{gf_block}"
        );
    }

    #[tokio::test]
    async fn status_json_endpoint_returns_counts() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json.get("pending").is_some());
        assert!(json.get("active").is_some());
        assert!(json.get("merged").is_some());
    }

    #[tokio::test]
    async fn budget_json_endpoint_returns_data() {
        let (state, _dir) = test_state();
        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/api/budget")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json.get("spent").is_some());
        assert!(json.get("ceiling").is_some());
        assert!(json.get("remaining").is_some());
    }

    #[tokio::test]
    async fn task_actions_emit_state_change_events() {
        let (state, _dir) = test_state();

        let task = {
            let db = state.db();
            let store = thrum_db::task_store::TaskStore::new(db);
            let task = thrum_core::task::Task::new(
                thrum_core::task::RepoName::new("test-repo"),
                "Test task".into(),
                "Description".into(),
            );
            store.insert(task).unwrap()
        };

        let mut rx = state.event_bus.subscribe();

        let app = api_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tasks/1/spec")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&spec_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        // GET the spec back
        let app = api_router(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tasks/1/spec")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let spec: Option<thrum_core::spec::Spec> = serde_json::from_slice(&body).unwrap();
        assert!(spec.is_some());
        let spec = spec.unwrap();
        assert_eq!(spec.title, "API spec test");
        assert_eq!(spec.requirements.len(), 1);
        assert_eq!(spec.requirements[0].id, "REQ-API-001");

        // Verify the task's requirement_id was set from spec
        let db = state.db();
        let store = TaskStore::new(db);
        let task = store.get(&TaskId(1)).unwrap().unwrap();
        assert_eq!(task.requirement_id, Some("REQ-API-001".into()));
    }

    #[tokio::test]
    async fn dashboard_shows_spec_section_when_spec_exists() {
        let (state, _dir) = test_state();
        // Create a task with a spec
        {
            let db = state.db();
            let store = TaskStore::new(db);
            let mut task = Task::new(RepoName::new("test"), "Spec task".into(), "desc".into());
            task.spec = Some(thrum_core::spec::Spec {
                title: "Dashboard spec visibility".into(),
                context: "Testing dashboard rendering".into(),
                requirements: vec![thrum_core::spec::SpecRequirement {
                    id: "REQ-DASH-001".into(),
                    description: "Visible on dashboard".into(),
                    rationale: String::new(),
                    priority: thrum_core::spec::Priority::P1,
                    safety_relevance: None,
                }],
                design: thrum_core::spec::DesignSpec {
                    approach: "Render in HTML".into(),
                    affected_files: vec!["src/dashboard.rs".into()],
                    ..Default::default()
                },
                acceptance_criteria: vec!["Spec visible (BROWSER)".into()],
                proof_obligations: Vec::new(),
                test_plan: Vec::new(),
            });
            task.status = TaskStatus::AwaitingApproval {
                summary: CheckpointSummary {
                    diff_summary: "test diff".into(),
                    reviewer_output: "LGTM".into(),
                    gate1_report: GateReport {
                        level: GateLevel::Quality,
                        checks: vec![],
                        passed: true,
                        duration_secs: 0.0,
                    },
                    gate2_report: None,
                },
            };
            store.insert(task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/tasks/1/review")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        // Spec should be visible on the dashboard review page
        // The HTML uses the Unicode escape &#x1F4CB; for the clipboard emoji
        assert!(
            html.contains("Structured Spec"),
            "review page should show 'Structured Spec' heading"
        );
        assert!(
            html.contains("Dashboard spec visibility"),
            "review page should show the spec title"
        );
    }

    #[tokio::test]
    async fn dashboard_shows_add_spec_form_when_no_spec() {
        let (state, _dir) = test_state();
        // Create a task without a spec
        {
            let db = state.db();
            let store = TaskStore::new(db);
            let mut task = Task::new(RepoName::new("test"), "No spec".into(), "desc".into());
            task.status = TaskStatus::AwaitingApproval {
                summary: CheckpointSummary {
                    diff_summary: "diff".into(),
                    reviewer_output: "ok".into(),
                    gate1_report: GateReport {
                        level: GateLevel::Quality,
                        checks: vec![],
                        passed: true,
                        duration_secs: 0.0,
                    },
                    gate2_report: None,
                },
            };
            store.insert(task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/tasks/1/review")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        // Should show the "Add Structured Spec" form
        assert!(
            html.contains("Add Structured Spec"),
            "review page should show 'Add Structured Spec' prompt"
        );
        assert!(
            html.contains("spec_toml"),
            "review page should have spec_toml textarea"
        );
    }

    #[tokio::test]
    async fn dashboard_update_spec_action() {
        let (state, _dir) = test_state();
        // Create a task
        {
            let db = state.db();
            let store = TaskStore::new(db);
            let task = Task::new(RepoName::new("test"), "Update spec".into(), "desc".into());
            store.insert(task).unwrap();
        }

        let spec_toml = "title = \"Updated spec\"\ncontext = \"Via dashboard\"\n\n[design]\napproach = \"Direct edit\"\n";

        // Manually percent-encode the TOML for form submission
        let encoded: String = spec_toml
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    format!("{}", b as char)
                }
                b' ' => "+".to_string(),
                _ => format!("%{:02X}", b),
            })
            .collect();

        let app = api_router(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/dashboard/tasks/1/spec")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("spec_toml={}", encoded)))
                    .uri(format!("/dashboard/tasks/{}/status", task.id.0))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("status=approved"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("Spec updated"));

        // Verify spec was stored
        let db = state.db();
        let store = TaskStore::new(db);
        let task = store.get(&TaskId(1)).unwrap().unwrap();
        assert!(task.spec.is_some());
        assert_eq!(task.spec.as_ref().unwrap().title, "Updated spec");
    }

    // ─── Gate failure report tests ──────────────────────────────────────

    #[tokio::test]
    async fn api_task_response_includes_gate_report_for_failed_task() {
        let (state, _dir) = test_state();

        // Insert a task and set it to Gate1Failed with a report
        {
            let store = TaskStore::new(state.db());
            let mut task = Task::new(
                RepoName::new("loom"),
                "Gate fail test".into(),
                "desc".into(),
            );
            task = store.insert(task).unwrap();
            task.status = TaskStatus::Gate1Failed {
                report: thrum_core::task::GateReport {
                    level: thrum_core::task::GateLevel::Quality,
                    checks: vec![
                        thrum_core::task::CheckResult {
                            name: "cargo_fmt".into(),
                            passed: true,
                            stdout: String::new(),
                            stderr: String::new(),
                            exit_code: 0,
                        },
                        thrum_core::task::CheckResult {
                            name: "cargo_clippy".into(),
                            passed: false,
                            stdout: String::new(),
                            stderr: "error: unused variable `x`".into(),
                            exit_code: 1,
                        },
                    ],
                    passed: false,
                    duration_secs: 3.5,
                },
            };
            store.update(&task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tasks/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        // gate_report should be present
        assert!(json["gate_report"].is_object(), "gate_report should exist");
        assert_eq!(json["gate_report"]["passed"], false);
        assert_eq!(json["gate_report"]["level"], "Quality");
        assert_eq!(json["gate_report"]["checks"].as_array().unwrap().len(), 2);

        // failing_checks convenience field
        let failing = json["failing_checks"].as_array().unwrap();
        assert_eq!(failing.len(), 1);
        assert_eq!(failing[0], "cargo_clippy");

        // status should still be a string
        assert_eq!(json["status"], "gate1-failed");
    }

    #[tokio::test]
    async fn api_task_response_omits_gate_report_for_pending_task() {
        let (state, _dir) = test_state();

        {
            let store = TaskStore::new(state.db());
            let task = Task::new(RepoName::new("loom"), "Pending task".into(), "desc".into());
            store.insert(task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tasks/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        // gate_report should be absent (skip_serializing_if)
        assert!(json.get("gate_report").is_none());
        // failing_checks should be absent (empty vec)
        assert!(json.get("failing_checks").is_none());
        // gate_history should be absent (empty vec)
        assert!(json.get("gate_history").is_none());
    }

    #[tokio::test]
    async fn dashboard_task_detail_shows_gate_failure_report() {
        let (state, _dir) = test_state();

        {
            let store = TaskStore::new(state.db());
            let mut task = Task::new(
                RepoName::new("loom"),
                "Gate detail test".into(),
                "description".into(),
            );
            task = store.insert(task).unwrap();
            task.status = TaskStatus::Gate1Failed {
                report: thrum_core::task::GateReport {
                    level: thrum_core::task::GateLevel::Quality,
                    checks: vec![thrum_core::task::CheckResult {
                        name: "cargo_test".into(),
                        passed: false,
                        stdout: "test output".into(),
                        stderr: "test failed: assertion".into(),
                        exit_code: 1,
                    }],
                    passed: false,
                    duration_secs: 7.2,
                },
            };
            store.update(&task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/task-detail/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();

        // Should contain the gate failure section
        assert!(
            html.contains("Gate Failure Report"),
            "should show gate failure header"
        );
        assert!(
            html.contains("cargo_test"),
            "should show failing check name"
        );
        assert!(html.contains("FAILED"), "should show FAILED status");
    }

    #[tokio::test]
    async fn dashboard_task_row_tooltip_shows_failing_checks() {
        let (state, _dir) = test_state();

        {
            let store = TaskStore::new(state.db());
            let mut task = Task::new(RepoName::new("loom"), "Tooltip test".into(), "desc".into());
            task = store.insert(task).unwrap();
            task.status = TaskStatus::Gate1Failed {
                report: thrum_core::task::GateReport {
                    level: thrum_core::task::GateLevel::Quality,
                    checks: vec![thrum_core::task::CheckResult {
                        name: "cargo_clippy".into(),
                        passed: false,
                        stdout: String::new(),
                        stderr: "error: lint".into(),
                        exit_code: 1,
                    }],
                    passed: false,
                    duration_secs: 2.0,
                },
            };
            store.update(&task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/dashboard/partials/tasks")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();

        // The tooltip should include the failing check name
        assert!(
            html.contains("Gate 1 failed: cargo_clippy"),
            "task row tooltip should show failing check: {html}"
        );
    }

    #[tokio::test]
    async fn api_task_response_includes_gate_history() {
        let (state, _dir) = test_state();

        {
            let store = TaskStore::new(state.db());
            let mut task = Task::new(RepoName::new("loom"), "History test".into(), "desc".into());
            task = store.insert(task).unwrap();
            // Simulate a previous gate failure stored in history
            task.gate_history.push(thrum_core::task::GateReport {
                level: thrum_core::task::GateLevel::Quality,
                checks: vec![thrum_core::task::CheckResult {
                    name: "cargo_fmt".into(),
                    passed: false,
                    stdout: String::new(),
                    stderr: "formatting error".into(),
                    exit_code: 1,
                }],
                passed: false,
                duration_secs: 1.0,
            });
            task.retry_count = 1;
            // Currently in gate1-failed again
            task.status = TaskStatus::Gate1Failed {
                report: thrum_core::task::GateReport {
                    level: thrum_core::task::GateLevel::Quality,
                    checks: vec![thrum_core::task::CheckResult {
                        name: "cargo_clippy".into(),
                        passed: false,
                        stdout: String::new(),
                        stderr: "clippy error".into(),
                        exit_code: 1,
                    }],
                    passed: false,
                    duration_secs: 2.0,
                },
            };
            store.update(&task).unwrap();
        }

        let app = api_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tasks/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        // Current gate_report
        assert!(json["gate_report"].is_object());
        assert_eq!(json["gate_report"]["checks"][0]["name"], "cargo_clippy");

        // Historical gate reports
        let history = json["gate_history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["checks"][0]["name"], "cargo_fmt");
        let status = response.status();
        assert!(
            status.is_success(),
            "set_status action should succeed, got {status}"
        );

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("should receive event within timeout")
            .expect("channel should not be closed");

        match &event.kind {
            thrum_core::event::EventKind::TaskDataChanged => {}
            thrum_core::event::EventKind::TaskStateChange { .. } => {}
            other => panic!("expected TaskDataChanged or TaskStateChange, got {other:?}"),
        }
    }
}
