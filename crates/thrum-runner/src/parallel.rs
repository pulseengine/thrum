//! Parallel agent execution engine.
//!
//! Dispatches multiple agents concurrently with:
//! - Global semaphore capping total concurrent agents
//! - Per-repo semaphore (1 per repo) preventing git working directory conflicts
//! - Atomic task claiming via redb single-writer transactions
//! - Graceful shutdown via CancellationToken

use crate::coordination_hub::CoordinationHub;
use crate::event_bus::EventBus;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use thrum_core::agent::{AgentId, AgentSession};
use thrum_core::budget::BudgetTracker;
use thrum_core::coordination::ConflictPolicy;
use thrum_core::event::EventKind;
use thrum_core::repo::ReposConfig;
use thrum_core::task::{RepoName, Task};
use thrum_db::task_store::{ClaimCategory, TaskStore};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Configuration for the parallel engine.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Maximum concurrent agents across all repos.
    pub max_agents: usize,
    /// Maximum concurrent agents per repo (default: 1).
    pub per_repo_limit: usize,
    /// Per-session budget in USD (passed through to pipeline).
    pub session_budget_usd: Option<f64>,
    /// How often to poll for new tasks when idle.
    pub poll_interval: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            max_agents: 4,
            per_repo_limit: 1,
            session_budget_usd: None,
            poll_interval: Duration::from_secs(5),
        }
    }
}

/// Shared context passed to each spawned agent.
///
/// Everything behind `Arc` so it can be cheaply cloned into spawned tasks.
pub struct PipelineContext {
    pub db: Arc<redb::Database>,
    pub repos_config: Arc<ReposConfig>,
    pub agents_dir: PathBuf,
    pub session_budget_usd: Option<f64>,
    /// Shared budget tracker for global spending enforcement.
    /// Protected by a mutex for thread-safe concurrent access.
    pub budget: Arc<Mutex<BudgetTracker>>,
    pub roles: Option<Arc<thrum_core::role::RolesConfig>>,
    pub sandbox_config: Option<crate::sandbox::SandboxConfig>,
    /// Event bus for real-time pipeline observability.
    pub event_bus: EventBus,
    /// Integration gate steps (empty = Gate 3 passes vacuously).
    pub integration_steps: Vec<thrum_core::gate::IntegrationStep>,
    /// Test subsampling configuration (None = no subsampling).
    pub subsample: Option<thrum_core::subsample::SubsampleConfig>,
    /// Base directory for git worktrees (used when `per_repo_limit > 1`).
    /// Defaults to `./worktrees` relative to the process working directory.
    pub worktrees_dir: PathBuf,
    /// Agent-to-agent coordination hub for parallel execution.
    /// Manages file conflict detection, shared memory, and cross-agent notifications.
    pub coordination: CoordinationHub,
    /// Policy for handling file conflicts between concurrent agents.
    pub conflict_policy: ConflictPolicy,
    /// Process tracker for graceful shutdown of spawned agent subprocesses.
    pub process_tracker: crate::shutdown::ProcessTracker,
    /// Per-repo cooldown tracker: prevents dispatching tasks to a repo
    /// that has recently experienced consecutive failures.
    pub repo_cooldowns: RepoCooldownTracker,
    /// Directory for persisting JSONL session logs (OTel-compatible).
    /// When set, every agent invocation writes a session log file here.
    pub sessions_dir: Option<PathBuf>,
}

/// Tracks per-repo cooldown state to prevent rapid retry churn.
///
/// When multiple tasks for the same repo fail in sequence, the engine applies
/// an escalating cooldown before dispatching further work to that repo. This
/// prevents burning through retries when a systemic issue (e.g., broken
/// dependency, misconfigured toolchain) affects all tasks in a repo.
#[derive(Clone, Default)]
pub struct RepoCooldownTracker {
    inner: Arc<Mutex<HashMap<String, RepoCooldownState>>>,
}

/// Internal per-repo cooldown state.
struct RepoCooldownState {
    last_failure: Instant,
    consecutive_failures: u32,
}

/// Base cooldown in seconds per consecutive failure (capped at 300s).
const REPO_COOLDOWN_BASE_SECS: u64 = 60;

impl RepoCooldownTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a task failure for the given repo, incrementing its consecutive
    /// failure count and resetting the cooldown timer.
    pub async fn record_failure(&self, repo: &str) {
        let mut map = self.inner.lock().await;
        let state = map.entry(repo.to_string()).or_insert(RepoCooldownState {
            last_failure: Instant::now(),
            consecutive_failures: 0,
        });
        state.consecutive_failures += 1;
        state.last_failure = Instant::now();
    }

    /// Clear cooldown state for a repo after a successful task completion.
    pub async fn record_success(&self, repo: &str) {
        let mut map = self.inner.lock().await;
        map.remove(repo);
    }

    /// Check if a repo is currently in cooldown.
    ///
    /// Returns `Some(remaining_secs)` if the repo should not receive new tasks
    /// yet, or `None` if dispatching is allowed.
    pub async fn check_cooldown(&self, repo: &str) -> Option<u64> {
        let map = self.inner.lock().await;
        let state = map.get(repo)?;

        // Scale: 1×base for 1 failure, 2×base for 2, 3×base for 3+, capped at 300s
        let multiplier = state.consecutive_failures.clamp(1, 3) as u64;
        let cooldown_secs = (multiplier * REPO_COOLDOWN_BASE_SECS).min(300);
        let elapsed = state.last_failure.elapsed().as_secs();

        if elapsed < cooldown_secs {
            Some(cooldown_secs - elapsed)
        } else {
            None
        }
    }
}

/// Result of a single agent run.
struct AgentResult {
    session: AgentSession,
    outcome: Result<()>,
}

/// Run the parallel dispatch loop.
///
/// Returns when:
/// - All categories exhausted and no agents in flight
/// - Shutdown token is cancelled (graceful drain)
pub async fn run_parallel(
    ctx: Arc<PipelineContext>,
    config: EngineConfig,
    repo_filter: Option<RepoName>,
    shutdown: CancellationToken,
) -> Result<()> {
    let global_sem = Arc::new(Semaphore::new(config.max_agents));

    // Per-repo semaphores: keyed by repo name string
    let mut repo_sems: HashMap<String, Arc<Semaphore>> = HashMap::new();
    for repo in &ctx.repos_config.repo {
        repo_sems.insert(
            repo.name.to_string(),
            Arc::new(Semaphore::new(config.per_repo_limit)),
        );
    }
    let repo_sems = Arc::new(repo_sems);

    let mut join_set: JoinSet<AgentResult> = JoinSet::new();

    // Start the coordination conflict listener as a background task.
    // It watches for FileChanged events and detects overlapping file access.
    let coordination_cancel = CancellationToken::new();
    let coordination_handle = ctx
        .coordination
        .start_conflict_listener(coordination_cancel.clone());

    tracing::info!(
        max_agents = config.max_agents,
        per_repo = config.per_repo_limit,
        conflict_policy = ?ctx.conflict_policy,
        "parallel engine started"
    );

    ctx.event_bus.emit(EventKind::EngineLog {
        level: thrum_core::event::LogLevel::Info,
        message: format!(
            "parallel engine started (max_agents={}, per_repo={}, conflict_policy={:?})",
            config.max_agents, config.per_repo_limit, ctx.conflict_policy
        ),
    });

    // Run comprehensive startup recovery: kill orphaned processes, clean
    // stale worktrees, reset stuck tasks, check repos for leaked changes.
    crate::shutdown::run_startup_recovery(
        &ctx.db,
        &ctx.event_bus,
        &ctx.worktrees_dir,
        &ctx.repos_config,
    )?;

    loop {
        if shutdown.is_cancelled() {
            tracing::info!("shutdown requested, stopping dispatch");
            break;
        }

        // Reap completed agents
        while let Some(result) = join_set.try_join_next() {
            reap_agent_result(result, &ctx.event_bus);
        }

        // Process AwaitingCI tasks: poll their CI status and handle pass/fail.
        // This runs each iteration but tasks self-manage their polling interval.
        let ci_dispatched = dispatch_ci_tasks(&ctx, repo_filter.as_ref(), &mut join_set).await?;

        // Dispatch batch: try to claim and spawn agents
        let dispatched = dispatch_batch(
            &ctx,
            &config,
            repo_filter.as_ref(),
            &global_sem,
            &repo_sems,
            &mut join_set,
        )
        .await?;

        let total_dispatched = dispatched + ci_dispatched;

        if total_dispatched == 0 && join_set.is_empty() {
            tracing::info!("no tasks to dispatch and no agents in flight, exiting");
            break;
        }

        if total_dispatched == 0 {
            // Nothing new to dispatch; wait for an agent to finish or poll interval
            tokio::select! {
                _ = shutdown.cancelled() => {
                    tracing::info!("shutdown during wait");
                    break;
                }
                Some(result) = join_set.join_next() => {
                    reap_agent_result(result, &ctx.event_bus);
                }
                _ = tokio::time::sleep(config.poll_interval) => {}
            }
        }
    }

    // Graceful shutdown: kill agent child processes, then give tokio tasks
    // a window to finish. This is a two-phase approach:
    //   Phase 1: SIGTERM all tracked agent PIDs (claude -p processes), wait 30s, SIGKILL
    //   Phase 2: Abort remaining tokio tasks (should be fast since children are dead)
    if !join_set.is_empty() {
        let inflight = join_set.len();
        tracing::info!(
            count = inflight,
            "shutting down: killing agent processes and draining tasks"
        );

        // Phase 1: Kill tracked child processes with SIGTERM → 30s → SIGKILL.
        ctx.process_tracker.kill_all(Duration::from_secs(30)).await;

        // Phase 2: Wait briefly for tokio tasks to notice their children died.
        let drain_deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(drain_deadline);
        loop {
            tokio::select! {
                result = join_set.join_next() => {
                    match result {
                        Some(r) => reap_agent_result(r, &ctx.event_bus),
                        None => break, // all done
                    }
                }
                _ = &mut drain_deadline => {
                    tracing::warn!(
                        remaining = join_set.len(),
                        "drain timeout — aborting remaining tokio tasks"
                    );
                    join_set.abort_all();
                    // Collect the abort results
                    while let Some(r) = join_set.join_next().await {
                        if let Err(e) = r
                            && !e.is_cancelled()
                        {
                            tracing::warn!(error = %e, "agent task error during abort");
                        }
                    }
                    break;
                }
            }
        }
    }

    // Stop the coordination conflict listener and log a summary.
    coordination_cancel.cancel();
    let _ = coordination_handle.await;
    {
        let summary = ctx.coordination.summary().await;
        if summary.conflicts_count > 0 {
            tracing::warn!(
                conflicts = summary.conflicts_count,
                "coordination: file conflicts detected during session"
            );
        }
        tracing::info!(coordination = %summary, "coordination session summary");
    }

    // Lifecycle: decay and prune stale memory entries at engine shutdown.
    // Uses 72-hour half-life (memories lose half their relevance every 3 days)
    // and prunes entries that have decayed below 0.05 (effectively forgotten).
    {
        let memory_store = thrum_db::memory_store::MemoryStore::new(&ctx.db);
        match memory_store.decay_all(72.0) {
            Ok(n) => {
                if n > 0 {
                    tracing::info!(entries = n, "decayed memory relevance scores");
                }
            }
            Err(e) => tracing::warn!(error = %e, "failed to decay memory entries"),
        }
        match memory_store.prune_below(0.05) {
            Ok(n) => {
                if n > 0 {
                    tracing::info!(pruned = n, "pruned low-relevance memory entries");
                }
            }
            Err(e) => tracing::warn!(error = %e, "failed to prune memory entries"),
        }
    }

    // Run shutdown cleanup: reset in-flight tasks, clean worktrees, check repos.
    crate::shutdown::run_shutdown_cleanup(
        &ctx.db,
        &ctx.event_bus,
        &ctx.process_tracker,
        &ctx.worktrees_dir,
        &ctx.repos_config,
        Duration::from_secs(5), // Extra grace for any stragglers
    )
    .await;

    tracing::info!("parallel engine stopped");
    ctx.event_bus.emit(EventKind::EngineLog {
        level: thrum_core::event::LogLevel::Info,
        message: "parallel engine stopped".into(),
    });
    Ok(())
}

/// Log and emit events for a completed agent result.
fn reap_agent_result(result: Result<AgentResult, tokio::task::JoinError>, event_bus: &EventBus) {
    match result {
        Ok(agent_result) => {
            let elapsed = agent_result.session.elapsed_secs();
            let success = agent_result.outcome.is_ok();
            match &agent_result.outcome {
                Ok(()) => tracing::info!(
                    agent = %agent_result.session.agent_id,
                    task = %agent_result.session.task_id,
                    elapsed_secs = elapsed,
                    "agent completed successfully"
                ),
                Err(e) => tracing::error!(
                    agent = %agent_result.session.agent_id,
                    task = %agent_result.session.task_id,
                    error = %e,
                    "agent failed"
                ),
            }
            event_bus.emit(EventKind::AgentFinished {
                agent_id: agent_result.session.agent_id,
                task_id: agent_result.session.task_id,
                success,
                elapsed_secs: elapsed,
            });
        }
        Err(e) => {
            tracing::error!(error = %e, "agent task panicked");
        }
    }
}

/// Check for tasks in AwaitingCI status and spawn CI polling loops for them.
///
/// Returns the number of CI tasks dispatched. CI tasks run asynchronously
/// and don't consume the global agent semaphore — they primarily wait on
/// external CI systems and only briefly use compute when dispatching
/// ci_fixer agents.
async fn dispatch_ci_tasks(
    ctx: &Arc<PipelineContext>,
    repo_filter: Option<&RepoName>,
    join_set: &mut JoinSet<AgentResult>,
) -> Result<usize> {
    let task_store = TaskStore::new(&ctx.db);
    let all_tasks = task_store.list(None, None)?;
    let mut dispatched = 0;

    for task in all_tasks {
        if !task.status.is_awaiting_ci() {
            continue;
        }

        // Apply repo filter
        if let Some(filter) = repo_filter
            && &task.repo != filter
        {
            continue;
        }

        // Get the repo config
        let repo_config = match ctx.repos_config.get(&task.repo) {
            Some(rc) => rc,
            None => continue,
        };

        // CI must be enabled
        if !repo_config.ci.as_ref().is_some_and(|ci| ci.enabled) {
            continue;
        }

        let agent_id = thrum_core::agent::AgentId(format!("ci-poller-{}", task.id));
        let repo_path = repo_config.path.clone();
        let agents_dir = ctx.agents_dir.clone();
        let roles = ctx.roles.clone();
        let _worktrees_dir = ctx.worktrees_dir.clone();
        let ctx_clone = Arc::clone(ctx);

        let session = thrum_core::agent::AgentSession::new(
            agent_id,
            task.id.clone(),
            task.repo.clone(),
            repo_path.clone(),
        );

        tracing::info!(
            task_id = %task.id,
            "dispatching CI polling task"
        );

        join_set.spawn(async move {
            let mut session = session;
            let task_store = TaskStore::new(&ctx_clone.db);
            let outcome = crate::ci::run_ci_loop(
                &task_store,
                &ctx_clone.event_bus,
                &repo_path,
                &agents_dir,
                roles.as_deref(),
                task,
            )
            .await;
            session.finish();
            AgentResult { session, outcome }
        });

        dispatched += 1;
    }

    Ok(dispatched)
}

/// Try to dispatch agents for each claim category in priority order.
///
/// Returns the number of agents spawned this batch.
///
/// When `per_repo_limit > 1`, each agent is given its own git worktree for
/// isolated concurrent work on the same repository. With `per_repo_limit == 1`
/// agents use the main repo working directory (no worktree overhead).
async fn dispatch_batch(
    ctx: &Arc<PipelineContext>,
    config: &EngineConfig,
    repo_filter: Option<&RepoName>,
    global_sem: &Arc<Semaphore>,
    repo_sems: &Arc<HashMap<String, Arc<Semaphore>>>,
    join_set: &mut JoinSet<AgentResult>,
) -> Result<usize> {
    let categories = [
        ClaimCategory::RetryableFailed,
        ClaimCategory::Approved,
        ClaimCategory::Pending,
    ];

    let mut dispatched = 0;
    let use_worktrees = config.per_repo_limit > 1;

    // Compute completed task IDs for dependency checking.
    let task_store = TaskStore::new(&ctx.db);
    let completed_ids = task_store.completed_task_ids()?;

    // Emit predicted conflict warnings for tasks that are about to be dispatched.
    emit_predicted_conflicts(&task_store, &ctx.event_bus, repo_filter)?;

    for &category in &categories {
        loop {
            // Check global capacity
            let global_permit = match global_sem.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => break, // At capacity
            };

            // Try to claim a task, respecting dependency ordering
            let task_store = TaskStore::new(&ctx.db);
            let claimed = task_store.claim_next_with_deps(
                "pre-dispatch",
                category,
                repo_filter,
                &completed_ids,
            )?;

            let task = match claimed {
                Some(t) => t,
                None => {
                    // Return the permit — nothing to claim in this category
                    drop(global_permit);
                    break;
                }
            };

            // Check per-repo capacity
            let repo_key = task.repo.to_string();
            let repo_sem = repo_sems
                .get(&repo_key)
                .context(format!("no semaphore for repo {repo_key}"))?;

            let repo_permit = match repo_sem.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    // Repo at capacity — unclaim the task back to its original state
                    unclaim_task(&ctx.db, &task, category)?;
                    drop(global_permit);
                    break;
                }
            };

            // Check per-repo cooldown: if this repo has consecutive failures,
            // skip dispatching until the cooldown period expires.
            if let Some(remaining_secs) = ctx.repo_cooldowns.check_cooldown(&repo_key).await {
                tracing::info!(
                    repo = %repo_key,
                    remaining_secs,
                    "repo in cooldown after consecutive failures, deferring dispatch"
                );
                ctx.event_bus.emit(EventKind::EngineLog {
                    level: thrum_core::event::LogLevel::Info,
                    message: format!(
                        "repo '{}' in cooldown ({}s remaining) — deferring task {}",
                        repo_key, remaining_secs, task.id
                    ),
                });
                unclaim_task(&ctx.db, &task, category)?;
                drop(repo_permit);
                drop(global_permit);
                break;
            }

            // Generate agent ID and spawn
            let agent_id = AgentId::generate(&task.repo, &task.id);
            let repo_config = ctx
                .repos_config
                .get(&task.repo)
                .context(format!("no config for repo {}", task.repo))?;

            // Create worktree for isolation when running multiple agents per repo.
            // The worktree is moved into the spawned task and auto-cleaned on drop.
            let (work_dir, worktree) = if use_worktrees {
                let branch = task.branch_name();
                let git = crate::git::GitRepo::open(&repo_config.path)?;

                // Ensure the branch exists before creating the worktree.
                // Use create_branch_detached to avoid checking out the branch
                // in the main working directory — git won't allow the same branch
                // to be checked out in two worktrees simultaneously.
                if let Err(e) = git.create_branch_detached(&branch) {
                    tracing::warn!(
                        branch,
                        error = %e,
                        "failed to create/update branch ref — worktree may use stale code"
                    );
                }

                let wt = git.create_worktree(&branch, &ctx.worktrees_dir)?;
                let path = wt.path.clone();
                tracing::info!(
                    agent = %agent_id,
                    worktree = %path.display(),
                    "created worktree for agent isolation"
                );
                (path, Some(wt))
            } else {
                (repo_config.path.clone(), None)
            };

            // Update the claimed status with the actual agent ID
            let mut claimed_task = task.clone();
            claimed_task.status = thrum_core::task::TaskStatus::Claimed {
                agent_id: agent_id.to_string(),
                claimed_at: chrono::Utc::now(),
            };
            claimed_task.updated_at = chrono::Utc::now();
            task_store.update(&claimed_task)?;

            let session = AgentSession::new(
                agent_id.clone(),
                task.id.clone(),
                task.repo.clone(),
                work_dir,
            );

            tracing::info!(
                agent = %agent_id,
                task = %task.id,
                repo = %task.repo,
                category = ?category,
                work_dir = %session.work_dir.display(),
                "dispatching agent"
            );

            // Register the agent with the coordination hub for conflict detection.
            ctx.coordination
                .register_agent(agent_id.clone(), task.id.clone(), task.repo.clone())
                .await;

            ctx.event_bus.emit(EventKind::AgentStarted {
                agent_id: agent_id.clone(),
                task_id: task.id.clone(),
                repo: task.repo.clone(),
                task_title: task.title.clone(),
            });

            let ctx = Arc::clone(ctx);
            let category_copy = category;

            join_set.spawn(async move {
                let mut session = session;
                let outcome = run_agent_task(&ctx, task, category_copy, worktree.as_ref()).await;
                session.finish();
                // Unregister from coordination hub — clears file ownership tracking.
                ctx.coordination.unregister_agent(&session.agent_id).await;
                // Permits are dropped when this future completes, releasing semaphores.
                // The worktree (if any) is dropped here, triggering auto-cleanup.
                drop(global_permit);
                drop(repo_permit);
                drop(worktree);
                AgentResult { session, outcome }
            });

            dispatched += 1;
        }
    }

    Ok(dispatched)
}

/// Unclaim a task back to its pre-claimed state when dispatch can't proceed.
fn unclaim_task(db: &redb::Database, task: &Task, category: ClaimCategory) -> Result<()> {
    let task_store = TaskStore::new(db);
    let mut t = task_store
        .get(&task.id)?
        .context("task disappeared during unclaim")?;

    // Restore to the appropriate pre-claim status
    t.status = match category {
        ClaimCategory::Pending => thrum_core::task::TaskStatus::Pending,
        ClaimCategory::Approved => thrum_core::task::TaskStatus::Approved,
        ClaimCategory::RetryableFailed => {
            // We can't perfectly restore the old report, so leave it as Pending
            // for the retry path to pick up again
            thrum_core::task::TaskStatus::Pending
        }
    };
    t.updated_at = chrono::Utc::now();
    task_store.update(&t)?;
    Ok(())
}

/// Execute the pipeline for a single claimed task.
///
/// This is the per-agent entrypoint, called from within a spawned tokio task.
/// It delegates to the appropriate pipeline function based on claim category.
///
/// When a `worktree` is provided (parallel multi-agent mode), the agent uses
/// the worktree path as its working directory instead of the main repo path.
///
/// A [`FileWatcher`](crate::watcher::FileWatcher) is started on the working
/// directory before the pipeline runs and stopped when it completes.
async fn run_agent_task(
    ctx: &PipelineContext,
    task: Task,
    category: ClaimCategory,
    worktree: Option<&crate::worktree::Worktree>,
) -> Result<()> {
    let task_store = TaskStore::new(&ctx.db);
    let gate_store = thrum_db::gate_store::GateStore::new(&ctx.db);

    let roles_ref = ctx.roles.as_deref();

    // Determine the effective working directory: worktree path (if isolated)
    // or main repo path (single-agent mode).
    let work_dir = worktree.map(|wt| wt.path.clone());

    // Set up seatbelt sandbox for macOS.
    //
    // "os-native": enforce the seatbelt profile (wraps agent with sandbox-exec).
    // "observe":   run without enforcement, but write the profile and audit
    //              filesystem writes after execution to log would-be violations.
    let sandbox_backend = ctx
        .sandbox_config
        .as_ref()
        .map(|s| s.backend.as_str())
        .unwrap_or("none");
    let observe_mode = sandbox_backend == "observe";

    let effective_dir = work_dir
        .clone()
        .or_else(|| ctx.repos_config.get(&task.repo).map(|rc| rc.path.clone()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let task_slug = format!("TASK-{:04}", task.id.0);

    // Create scratch dir for both os-native and observe modes.
    let scratch_dir =
        if cfg!(target_os = "macos") && (sandbox_backend == "os-native" || observe_mode) {
            crate::sandbox::create_scratch_dir(&ctx.worktrees_dir, &task_slug).ok()
        } else {
            None
        };

    let sandbox_profile = if cfg!(target_os = "macos") && sandbox_backend == "os-native" {
        if let Some(ref scratch) = scratch_dir {
            match crate::sandbox::write_seatbelt_profile(&effective_dir, scratch) {
                Ok(profile) => {
                    tracing::info!(
                        task_id = %task.id,
                        profile = %profile.display(),
                        scratch = %scratch.display(),
                        "seatbelt sandbox enabled for agent"
                    );
                    Some(profile)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to write seatbelt profile, running unsandboxed");
                    None
                }
            }
        } else {
            None
        }
    } else if observe_mode {
        // Write the profile for reference but don't enforce it.
        if let Some(ref scratch) = scratch_dir {
            match crate::sandbox::write_seatbelt_profile(&effective_dir, scratch) {
                Ok(profile) => {
                    tracing::info!(
                        task_id = %task.id,
                        profile = %profile.display(),
                        "sandbox OBSERVE mode: profile written for reference (not enforced)"
                    );
                }
                Err(e) => {
                    tracing::debug!(error = %e, "observe mode: could not write reference profile");
                }
            }
        }
        // Return None so the agent runs without sandbox-exec.
        None
    } else {
        None
    };

    // Start file watcher for real-time change detection
    let agent_id = AgentId::generate(&task.repo, &task.id);
    let repo_config = ctx.repos_config.get(&task.repo);
    let watch_dir = work_dir
        .clone()
        .or_else(|| repo_config.map(|rc| rc.path.clone()));
    let watcher = if let Some(dir) = watch_dir {
        match crate::watcher::FileWatcher::start(
            dir,
            agent_id,
            task.id.clone(),
            ctx.event_bus.clone(),
        ) {
            Ok(w) => Some(w),
            Err(e) => {
                tracing::warn!(error = %e, "failed to start file watcher, continuing without it");
                None
            }
        }
    } else {
        None
    };

    // Capture identifiers before `task` is consumed by the pipeline.
    let task_id = task.id.clone();
    let task_repo = task.repo.to_string();

    let result = match category {
        ClaimCategory::RetryableFailed => {
            crate::parallel::pipeline::retry_task_pipeline(
                &task_store,
                &gate_store,
                &ctx.repos_config,
                &ctx.agents_dir,
                &ctx.event_bus,
                &ctx.budget,
                ctx.subsample.as_ref(),
                task,
                work_dir.as_deref(),
                ctx.sessions_dir.as_deref(),
                Some(&ctx.db),
            )
            .await
        }
        ClaimCategory::Approved => {
            crate::parallel::pipeline::post_approval_pipeline(
                &task_store,
                &gate_store,
                &ctx.repos_config,
                &ctx.event_bus,
                &ctx.integration_steps,
                task,
                work_dir.as_deref(),
            )
            .await
        }
        ClaimCategory::Pending => {
            crate::parallel::pipeline::run_task_pipeline(
                &task_store,
                &gate_store,
                &ctx.repos_config,
                &ctx.agents_dir,
                roles_ref,
                &ctx.event_bus,
                &ctx.budget,
                ctx.subsample.as_ref(),
                task,
                work_dir.as_deref(),
                ctx.sessions_dir.as_deref(),
                Some(&ctx.db),
            )
            .await
        }
    };

    // Stop the file watcher now that the pipeline is done.
    if let Some(w) = watcher {
        w.stop().await;
    }

    // Observe mode: audit filesystem writes for would-be violations.
    if observe_mode {
        let audit_dir = work_dir.as_ref().unwrap_or(&effective_dir);
        let scratch = scratch_dir
            .as_ref()
            .cloned()
            .unwrap_or_else(|| ctx.worktrees_dir.join("scratch").join(&task_slug));
        let violations = crate::sandbox::audit_observe_violations(audit_dir, &scratch);
        if !violations.is_empty() {
            tracing::warn!(
                task_id = %task_slug,
                count = violations.len(),
                "sandbox observe: {} write(s) would be denied under enforcement",
                violations.len()
            );
        }
    }

    // Clean up the seatbelt profile temp file.
    if let Some(ref profile) = sandbox_profile
        && let Err(e) = std::fs::remove_file(profile)
    {
        tracing::debug!(error = %e, "seatbelt profile cleanup (non-fatal)");
    }

    // Update per-repo cooldown based on the pipeline outcome.
    // Re-read the task from the store to see its final status.
    if let Ok(Some(final_task)) = task_store.get(&task_id) {
        if final_task.status.is_claimable_retry() {
            ctx.repo_cooldowns.record_failure(&task_repo).await;
            tracing::info!(
                task_id = %task_id,
                repo = %task_repo,
                "recorded repo cooldown failure"
            );
        } else if final_task.status.is_terminal()
            || final_task.status.is_reviewable()
            || final_task.status.is_awaiting_ci()
        {
            ctx.repo_cooldowns.record_success(&task_repo).await;
        }
    }

    result
}

/// Emit predicted conflict warnings for tasks about to be dispatched.
///
/// Uses the file lists from task specs/plans to detect potential overlaps
/// before tasks start running, giving the engine (and humans) early warning.
fn emit_predicted_conflicts(
    task_store: &TaskStore,
    event_bus: &EventBus,
    repo_filter: Option<&RepoName>,
) -> Result<()> {
    let tasks = task_store.list(Some("pending"), repo_filter)?;
    let conflicts = thrum_core::dependency::predict_conflicts(&tasks);

    for conflict in &conflicts {
        event_bus.emit(EventKind::PredictedConflictDetected {
            task_a: conflict.task_a.clone(),
            task_b: conflict.task_b.clone(),
            path: conflict.path.clone(),
            severity: conflict.severity.to_string(),
        });
    }

    if !conflicts.is_empty() {
        tracing::warn!(
            count = conflicts.len(),
            "predicted file conflicts between pending tasks"
        );
    }

    Ok(())
}

/// Run a post-merge compilation check for a repository.
///
/// After a batch of tasks merges, verifies the repo still compiles by
/// running its configured build command. This prevents broken cross-references
/// (like the convergence module issue) from propagating to the next batch.
pub async fn run_post_merge_check(
    repos_config: &ReposConfig,
    repo_name: &RepoName,
    after_batch: Option<&str>,
    event_bus: &EventBus,
) -> Result<bool> {
    let repo_config = repos_config
        .get(repo_name)
        .context(format!("no config for repo {repo_name}"))?;

    let start = std::time::Instant::now();
    let build_cmd = &repo_config.build_cmd;

    tracing::info!(
        repo = %repo_name,
        command = %build_cmd,
        "running post-merge compilation check"
    );

    let output = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(build_cmd.as_str())
        .current_dir(&repo_config.path)
        .output()
        .await
        .context("failed to run post-merge build")?;

    let duration_secs = start.elapsed().as_secs_f64();
    let passed = output.status.success();

    event_bus.emit(EventKind::PostMergeCheckCompleted {
        repo: repo_name.clone(),
        passed,
        after_batch: after_batch.map(String::from),
        duration_secs,
    });

    if !passed {
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracing::error!(
            repo = %repo_name,
            duration = duration_secs,
            "post-merge compilation check FAILED: {}",
            stderr.chars().take(500).collect::<String>()
        );
    } else {
        tracing::info!(
            repo = %repo_name,
            duration = duration_secs,
            "post-merge compilation check passed"
        );
    }

    Ok(passed)
}

/// Pipeline functions extracted for sharing between sequential and parallel paths.
pub mod pipeline {
    use crate::claude_code::AiResponse;
    use crate::event_bus::EventBus;
    use crate::git::GitRepo;
    use anyhow::{Context, Result};
    use chrono::Utc;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use thrum_core::agent::AgentId;
    use thrum_core::budget::{self, BudgetEntry, BudgetTracker, SessionType};
    use thrum_core::checkpoint::Checkpoint;
    use thrum_core::event::EventKind;
    use thrum_core::gate::{run_gate, run_integration_gate_configured, run_security_checks};
    use thrum_core::repo::ReposConfig;
    use thrum_core::subsample::SubsampleConfig;
    use thrum_core::task::{CheckpointSummary, GateLevel, MAX_RETRIES, Task, TaskStatus};
    use thrum_core::traceability::{TraceArtifact, TraceRecord};
    use thrum_db::checkpoint_store::CheckpointStore;
    use thrum_db::gate_store::GateStore;
    use thrum_db::session_store::SessionStore;
    use thrum_db::task_store::TaskStore;
    use tokio::sync::Mutex;

    /// Base backoff delay (seconds) for the first retry. Scales exponentially.
    /// retry 1: 30s, retry 2: 120s, retry 3+: 300s
    const RETRY_BACKOFF_SECS: [u64; 4] = [0, 30, 120, 300];

    /// Extra cooldown (seconds) when a rate limit is detected.
    const RATE_LIMIT_COOLDOWN_SECS: u64 = 300;

    /// Check if an agent invocation result looks like an API rate limit.
    ///
    /// Heuristics:
    /// - Non-zero exit code (not timeout)
    /// - Content is empty/very short OR contains rate-limit keywords
    fn is_likely_rate_limited(result: &AiResponse) -> bool {
        let failed = result.exit_code.is_some_and(|c| c != 0) && !result.timed_out;
        if !failed {
            return false;
        }

        let content_lower = result.content.to_lowercase();
        let rate_limit_patterns = [
            "rate limit",
            "usage limit",
            "hit your limit",
            "too many requests",
            "429",
            "quota exceeded",
            "overloaded",
        ];

        // Very short output with error exit is suspicious
        if result.content.len() < 200 {
            return true;
        }

        rate_limit_patterns
            .iter()
            .any(|p| content_lower.contains(p))
    }

    /// Threshold for "rapid failure" detection: if an agent exits with an
    /// error in less than this many seconds, it likely hit an immediate
    /// configuration or permission issue rather than doing real work.
    const RAPID_FAILURE_THRESHOLD_SECS: u64 = 30;

    /// Extra cooldown (seconds) applied when a rapid failure is detected.
    const RAPID_FAILURE_COOLDOWN_SECS: u64 = 120;

    /// Check if an agent invocation failed rapidly (error exit in under 30s).
    ///
    /// Rapid failures indicate systemic issues (API keys, permissions, model
    /// availability) that won't resolve on immediate retry. A cooldown period
    /// prevents burning through retry budget on instant failures.
    fn is_rapid_failure(result: &AiResponse, elapsed: &std::time::Duration) -> bool {
        let failed = result.exit_code.is_some_and(|c| c != 0) && !result.timed_out;
        if !failed {
            return false;
        }
        elapsed.as_secs() < RAPID_FAILURE_THRESHOLD_SECS
    }

    /// Emit a task state change event.
    fn emit_state_change(event_bus: &EventBus, task: &Task, from: &str, to: &str) {
        event_bus.emit(EventKind::TaskStateChange {
            task_id: task.id.clone(),
            repo: task.repo.clone(),
            from: from.to_string(),
            to: to.to_string(),
        });
    }

    /// Save a checkpoint and emit a CheckpointSaved event.
    fn save_checkpoint(
        checkpoint_store: &CheckpointStore<'_>,
        event_bus: &EventBus,
        checkpoint: &Checkpoint,
    ) {
        if let Err(e) = checkpoint_store.save(checkpoint) {
            tracing::warn!(
                task_id = %checkpoint.task_id,
                phase = %checkpoint.completed_phase,
                error = %e,
                "failed to save checkpoint"
            );
        } else {
            tracing::info!(
                task_id = %checkpoint.task_id,
                phase = %checkpoint.completed_phase,
                "checkpoint saved"
            );
            event_bus.emit(EventKind::CheckpointSaved {
                task_id: checkpoint.task_id.clone(),
                repo: checkpoint.repo.clone(),
                phase: checkpoint.completed_phase.clone(),
            });
        }
    }

    /// Remove a checkpoint after a task reaches a terminal state (merged)
    /// or moves to AwaitingApproval (checkpoint data is now in the task status).
    fn remove_checkpoint(checkpoint_store: &CheckpointStore<'_>, task: &Task) {
        if let Err(e) = checkpoint_store.remove(&task.id) {
            tracing::debug!(
                task_id = %task.id,
                error = %e,
                "failed to remove checkpoint (non-fatal)"
            );
        }
    }

    /// Record the cost of an AI invocation into the shared budget tracker.
    ///
    /// Estimates cost from token counts in the response, falling back to
    /// the role's per-invocation budget if tokens are unavailable.
    async fn record_invocation_cost(
        budget: &Arc<Mutex<BudgetTracker>>,
        task_id: i64,
        session_type: SessionType,
        response: &AiResponse,
        role_budget_usd: f64,
    ) {
        let estimated_cost = budget::estimate_cost(
            &response.model,
            response.input_tokens,
            response.output_tokens,
            role_budget_usd,
        );

        let entry = BudgetEntry {
            task_id,
            session_type,
            model: response.model.clone(),
            input_tokens: response.input_tokens.unwrap_or(0),
            output_tokens: response.output_tokens.unwrap_or(0),
            estimated_cost_usd: estimated_cost,
            timestamp: Utc::now(),
        };

        let mut tracker = budget.lock().await;
        tracker.record(entry);

        tracing::info!(
            estimated_cost_usd = estimated_cost,
            remaining_usd = tracker.remaining(),
            ceiling_usd = tracker.ceiling_usd,
            "recorded invocation cost"
        );
    }

    /// Insert a trace record into the database, logging any errors without failing.
    ///
    /// Returns the requirement_id used for the record (either from the task or a
    /// generated fallback), which callers can reuse for subsequent trace records.
    fn emit_trace(db: &redb::Database, task: &Task, artifact: TraceArtifact) -> String {
        let requirement_id = task
            .requirement_id
            .clone()
            .unwrap_or_else(|| format!("TASK-{:04}", task.id.0));

        let record = TraceRecord {
            id: 0, // auto-assigned by TraceStore
            task_id: task.id.0,
            requirement_id: requirement_id.clone(),
            artifact,
            created_at: Utc::now(),
        };

        let trace_store = thrum_db::trace_store::TraceStore::new(db);
        match trace_store.insert(record) {
            Ok(r) => {
                tracing::debug!(
                    task_id = %task.id,
                    trace_id = r.id,
                    "trace record created"
                );
            }
            Err(e) => {
                tracing::warn!(
                    task_id = %task.id,
                    error = %e,
                    "failed to create trace record (non-fatal)"
                );
            }
        }
        requirement_id
    }

    /// Handle a review timeout by applying the configured recovery strategy.
    ///
    /// Returns the review content to use (either a skip note, retried result, or
    /// the original partial content). Persists timeout events as distinct memory
    /// entries for observability, separate from other failure types.
    #[allow(clippy::too_many_arguments)]
    async fn handle_review_timeout(
        task: &Task,
        event_bus: &EventBus,
        task_store: &TaskStore<'_>,
        repo_path: &std::path::Path,
        reviewer_system: &str,
        diff_stats: &str,
        budget: &Arc<Mutex<BudgetTracker>>,
        review_budget_usd: f64,
        strategy: thrum_core::role::TimeoutRecoveryStrategy,
        original_result: &AiResponse,
        sessions_dir: Option<&Path>,
        db: Option<&redb::Database>,
    ) -> Result<String> {
        tracing::warn!(
            task_id = %task.id,
            recovery = %strategy,
            "review invocation timed out — applying recovery strategy"
        );

        match strategy {
            thrum_core::role::TimeoutRecoveryStrategy::Skip => {
                let skip_note = "[review-skipped-timeout] Review timed out. \
                    Implementation passed Gate 1 (quality checks). \
                    Proceeding without code review."
                    .to_string();

                event_bus.emit(EventKind::TimeoutRecovered {
                    task_id: task.id.clone(),
                    repo: task.repo.clone(),
                    role: "reviewer".into(),
                    recovery_action: "review-skipped-timeout".into(),
                    had_partial_changes: false,
                });

                store_timeout_memory(task_store, task, "skip");
                Ok(skip_note)
            }
            thrum_core::role::TimeoutRecoveryStrategy::Retry => {
                // Retry with reduced scope: stats only, no full diff patch
                tracing::info!(
                    task_id = %task.id,
                    "retrying review with reduced scope (stats only)"
                );
                let reduced_prompt = format!(
                    "{reviewer_system}\n\n---\n\n\
                     Brief review of this change (stats only, full diff omitted due to size):\n\n\
                     **Stats:** {diff_stats}\n\n\
                     Please review based on the change summary above."
                );

                let retry_config = crate::claude_code::AgentConfig {
                    prompt: reduced_prompt,
                    cwd: repo_path.to_path_buf(),
                    max_budget_usd: review_budget_usd,
                    model: "claude-sonnet-4-6".into(),
                    resume_session_id: None,
                    agent: None,
                    worktree: false,
                    permission_mode: "default".into(),
                    timeout_secs: 180,
                };

                let retry_agent_id = AgentId::generate(&task.repo, &task.id);
                let retry_result = crate::claude_code::invoke_streaming_with_log(
                    &retry_config,
                    event_bus,
                    &retry_agent_id,
                    &task.id,
                    sessions_dir,
                    db,
                )
                .await?;
                record_invocation_cost(
                    budget,
                    task.id.0,
                    SessionType::Review,
                    &retry_result,
                    review_budget_usd,
                )
                .await;

                if retry_result.timed_out {
                    tracing::warn!(
                        task_id = %task.id,
                        "reduced-scope review also timed out — skipping review"
                    );
                    event_bus.emit(EventKind::TimeoutRecovered {
                        task_id: task.id.clone(),
                        repo: task.repo.clone(),
                        role: "reviewer".into(),
                        recovery_action: "review-skipped-timeout-after-retry".into(),
                        had_partial_changes: false,
                    });
                    store_timeout_memory(task_store, task, "retry-then-skip");
                    Ok(
                        "[review-skipped-timeout] Review timed out twice (full + reduced scope). \
                         Implementation passed Gate 1. Proceeding without review."
                            .to_string(),
                    )
                } else {
                    event_bus.emit(EventKind::TimeoutRecovered {
                        task_id: task.id.clone(),
                        repo: task.repo.clone(),
                        role: "reviewer".into(),
                        recovery_action: "review-retried-reduced-scope".into(),
                        had_partial_changes: false,
                    });
                    Ok(retry_result.content)
                }
            }
            thrum_core::role::TimeoutRecoveryStrategy::Extend
            | thrum_core::role::TimeoutRecoveryStrategy::Fail => {
                // Record as a distinct timeout event for observability
                store_timeout_memory(task_store, task, &strategy.to_string());
                // Use whatever partial content we got (may be empty)
                Ok(original_result.content.clone())
            }
        }
    }

    /// Persist a review timeout event as a distinct memory entry for observability.
    ///
    /// Using `error_type: "review_timeout"` ensures these events are tracked
    /// separately from other failures (gate failures, rate limits, etc.).
    fn store_timeout_memory(task_store: &TaskStore<'_>, task: &Task, strategy: &str) {
        let mem = thrum_core::memory::MemoryEntry::new(
            task.id.clone(),
            task.repo.clone(),
            thrum_core::memory::MemoryCategory::Error {
                error_type: "review_timeout".into(),
            },
            format!(
                "Task '{}' review timed out (strategy={})",
                task.title, strategy
            ),
        );
        let memory_store = thrum_db::memory_store::MemoryStore::new(task_store.db());
        let _ = memory_store.store(&mem);
    }

    /// Full pipeline: Pending/Claimed → Implement → Gate1 → Review → Gate2 → AwaitingApproval.
    ///
    /// When `roles` is provided, backend selection uses role→backend resolution
    /// (enabling any coding agent to be swapped in via config). When `None`,
    /// falls back to capability-based selection (first Agent, first Chat).
    ///
    /// When `subsample` is `Some` and enabled, test commands at each gate are
    /// wrapped through `subsample_test_cmd()` using the configured ratios.
    ///
    /// When `work_dir` is `Some`, all operations (git, gates, AI invocations)
    /// run in the worktree directory instead of the main repo path.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_task_pipeline(
        task_store: &TaskStore<'_>,
        gate_store: &GateStore<'_>,
        repos_config: &ReposConfig,
        agents_dir: &Path,
        roles: Option<&thrum_core::role::RolesConfig>,
        event_bus: &EventBus,
        budget: &Arc<Mutex<BudgetTracker>>,
        subsample: Option<&SubsampleConfig>,
        mut task: Task,
        work_dir: Option<&Path>,
        sessions_dir: Option<&Path>,
        db: Option<&redb::Database>,
    ) -> Result<()> {
        let base_repo_config = repos_config
            .get(&task.repo)
            .context(format!("no config for repo {}", task.repo))?;

        // If a worktree work_dir is provided, override the repo path so that
        // all gate checks, git operations, and AI invocations use it.
        let repo_config = match work_dir {
            Some(dir) => base_repo_config.with_work_dir(dir.to_path_buf()),
            None => base_repo_config.clone(),
        };
        let repo_config = &repo_config;

        // Implementation budget from roles config (or default)
        let impl_budget_usd = if let Some(roles) = roles {
            let impl_role = roles.implementer();
            impl_role.budget_usd.unwrap_or(6.0)
        } else {
            6.0
        };

        tracing::info!(
            role = "implementer",
            budget_usd = impl_budget_usd,
            "preparing implementation via claude code"
        );

        // --- Budget check: ensure enough remaining before starting ---
        {
            let tracker = budget.lock().await;
            if !tracker.can_afford(impl_budget_usd) {
                tracing::warn!(
                    task_id = %task.id,
                    remaining_usd = tracker.remaining(),
                    required_usd = impl_budget_usd,
                    ceiling_usd = tracker.ceiling_usd,
                    "budget exhausted, skipping task"
                );
                return Ok(());
            }
        }

        // --- Pre-dispatch audit: validate verification-tagged criteria ---
        if !task.acceptance_criteria.is_empty() {
            let audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
            if audit.passed {
                // Populate tagged_criteria from the audit result
                task.tagged_criteria = audit.tagged_criteria;
                tracing::info!(
                    task_id = %task.id,
                    criteria_count = task.tagged_criteria.len(),
                    "pre-dispatch audit passed — all criteria have verification tags"
                );
            } else {
                // Auto-enrich: add suggested tags so the task can proceed
                tracing::warn!(
                    task_id = %task.id,
                    feedback = ?audit.feedback,
                    "pre-dispatch audit found untagged criteria — auto-enriching"
                );
                let enriched = thrum_core::verification::enrich_criteria(&task.acceptance_criteria);
                task.acceptance_criteria = enriched;
                let re_audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
                task.tagged_criteria = re_audit.tagged_criteria;
            }
            task.updated_at = Utc::now();
            task_store.update(&task)?;
        }

        // --- Implement ---
        let branch = task.branch_name();
        let prev_status = task.status.label().to_string();
        task.status = TaskStatus::Implementing {
            branch: branch.clone(),
            started_at: Utc::now(),
        };
        task.updated_at = Utc::now();
        task_store.update(&task)?;
        emit_state_change(event_bus, &task, &prev_status, "implementing");

        // --- Trace: Requirement records ---
        // When a spec exists, emit a trace record for each spec requirement.
        // This feeds requirement IDs into the traceability chain.
        if let Some(ref spec) = task.spec {
            for req in &spec.requirements {
                let trace_store = thrum_db::trace_store::TraceStore::new(task_store.db());
                let record = TraceRecord {
                    id: 0,
                    task_id: task.id.0,
                    requirement_id: req.id.clone(),
                    artifact: TraceArtifact::Requirement {
                        title: req.description.clone(),
                        description: req.rationale.clone(),
                    },
                    created_at: Utc::now(),
                };
                if let Err(e) = trace_store.insert(record) {
                    tracing::warn!(
                        task_id = %task.id,
                        req_id = %req.id,
                        error = %e,
                        "failed to create spec requirement trace record"
                    );
                }
            }

            // Emit design record from spec
            emit_trace(
                task_store.db(),
                &task,
                TraceArtifact::Design {
                    rationale: spec.design.approach.clone(),
                },
            );
        } else {
            // Fallback: use task-level info as the requirement
            emit_trace(
                task_store.db(),
                &task,
                TraceArtifact::Requirement {
                    title: task.title.clone(),
                    description: task.description.clone(),
                },
            );

            emit_trace(
                task_store.db(),
                &task,
                TraceArtifact::Design {
                    rationale: task.description.clone(),
                },
            );
        }

        let git = GitRepo::open(&repo_config.path)?;
        // When using a worktree, the branch was already created and checked
        // out by create_branch_detached + git worktree add in the dispatch
        // code. Calling create_branch here would fail because git refuses to
        // force-update a branch that is the current HEAD of a worktree.
        if work_dir.is_none() {
            git.create_branch(&branch)?;
        }

        let agent_file = agents_dir.join(format!("implementer_{}.md", task.repo));
        let system_prompt =
            crate::claude_code::load_agent_prompt(&agent_file, repo_config.claude_md.as_deref())
                .await
                .unwrap_or_default();

        // Inject relevant memories as context.
        // Touch accessed entries so frequently-used memories maintain higher
        // relevance scores under exponential decay.
        let memory_context = {
            let memory_store = thrum_db::memory_store::MemoryStore::new(task_store.db());
            match memory_store.query_for_task(&task.repo, 5) {
                Ok(memories) if !memories.is_empty() => {
                    let ids: Vec<_> = memories.iter().map(|m| m.id.clone()).collect();
                    let _ = memory_store.touch_entries(&ids);

                    let ctx: Vec<String> = memories.iter().map(|m| m.to_prompt_context()).collect();
                    format!(
                        "\n\n## Relevant context from previous sessions\n{}",
                        ctx.join("\n")
                    )
                }
                _ => String::new(),
            }
        };

        let base_prompt = build_implementation_prompt(&task, &branch);
        let containment_note = if work_dir.is_some() {
            "\n\nIMPORTANT: You are running inside an isolated git worktree. \
             Your current working directory IS the repo root — all files are here. \
             Do NOT navigate to any other directory or absolute path. \
             Stay in your current working directory for all operations.\
             \n\nCRITICAL: Before you finish, you MUST commit your work with \
             `git add -A && git commit -m \"your message\"`. \
             If you do not commit, ALL your work will be lost. \
             A pre-commit hook runs cargo fmt and clippy — if the commit is \
             rejected, fix the issues and commit again. Do NOT use --no-verify."
        } else {
            ""
        };
        let prompt = format!("{base_prompt}{containment_note}{memory_context}");

        // Look up a previous session ID for session continuation on retries.
        // Only resume if the prior invocation was interrupted (timeout or error).
        // Do NOT resume sessions that exited 0 — the agent thinks it's "done"
        // and will just re-confirm without redoing work on a clean worktree.
        let session_store = SessionStore::new(task_store.db());
        let resume_session_id = session_store.get(&task.id).unwrap_or(None);

        // Determine if the previous attempt was interrupted mid-work.
        // Gate1Failed with exit_code=0 means agent thought it finished but
        // produced nothing — resuming would repeat the same empty exit.
        let was_interrupted = task.retry_count > 0
            && matches!(
                &task.status,
                thrum_core::task::TaskStatus::Gate1Failed { report }
                    if report.checks.iter().any(|c| c.exit_code != 0)
            )
            || matches!(
                &task.status,
                thrum_core::task::TaskStatus::Gate2Failed { .. }
                    | thrum_core::task::TaskStatus::Gate3Failed { .. }
            );

        let resume_sid = resume_session_id.filter(|_| was_interrupted);
        if let Some(ref sid) = resume_sid {
            tracing::info!(
                task_id = %task.id,
                session_id = sid,
                "resuming previous session (interrupted attempt)"
            );
            event_bus.emit(EventKind::SessionContinued {
                task_id: task.id.clone(),
                repo: task.repo.clone(),
                session_id: sid.clone(),
            });
        } else if task.retry_count > 0 {
            tracing::info!(
                task_id = %task.id,
                "starting fresh session (previous attempt exited cleanly)"
            );
            let _ = session_store.remove(&task.id);
        }

        // Build the full prompt including system prompt
        let full_prompt = if system_prompt.is_empty() {
            prompt.clone()
        } else {
            format!("{system_prompt}\n\n---\n\n{prompt}")
        };

        let agent_config = crate::claude_code::AgentConfig {
            prompt: full_prompt,
            cwd: repo_config.path.clone(),
            max_budget_usd: impl_budget_usd,
            model: "claude-opus-4-6".into(),
            resume_session_id: resume_sid,
            agent: None,
            worktree: false, // Thrum already provides worktree isolation
            permission_mode: "auto".into(),
            timeout_secs: 1200,
        };

        let agent_id = AgentId::generate(&task.repo, &task.id);
        let invoke_start = std::time::Instant::now();
        let result = crate::claude_code::invoke_streaming_with_log(
            &agent_config,
            event_bus,
            &agent_id,
            &task.id,
            sessions_dir,
            db,
        )
        .await?;
        let invoke_elapsed = invoke_start.elapsed();

        // Store the session ID for potential future retries (timeout/failure recovery).
        // This persists even if the invocation timed out — especially important then,
        // since the agent's partial work is preserved in the session.
        if let Some(ref sid) = result.session_id
            && let Err(e) = session_store.save(&task.id, sid)
        {
            tracing::warn!(error = %e, "failed to store session ID");
        }

        // Record implementation cost
        record_invocation_cost(
            budget,
            task.id.0,
            SessionType::Implementation,
            &result,
            impl_budget_usd,
        )
        .await;

        if result.timed_out || result.exit_code.is_some_and(|c| c != 0) {
            tracing::warn!(
                timed_out = result.timed_out,
                exit_code = ?result.exit_code,
                "implementation session had issues"
            );

            // Persist implementation timeout as a distinct event for observability
            if result.timed_out {
                let mem = thrum_core::memory::MemoryEntry::new(
                    task.id.clone(),
                    task.repo.clone(),
                    thrum_core::memory::MemoryCategory::Error {
                        error_type: "implementation_timeout".into(),
                    },
                    format!(
                        "Task '{}' implementation timed out (session_id={:?})",
                        task.title,
                        result.session_id.as_deref().unwrap_or("none"),
                    ),
                );
                let memory_store = thrum_db::memory_store::MemoryStore::new(task_store.db());
                let _ = memory_store.store(&mem);
            }
        }

        // Detect API rate limit early. If the agent hit a usage limit, cool down
        // before failing. This gives the limit time to reset and prevents the
        // retry from immediately hitting the same wall.
        if is_likely_rate_limited(&result) {
            tracing::warn!(
                task_id = %task.id,
                exit_code = ?result.exit_code,
                content_len = result.content.len(),
                "API rate limit likely hit — cooling down for {}s",
                RATE_LIMIT_COOLDOWN_SECS
            );
            event_bus.emit(EventKind::EngineLog {
                level: thrum_core::event::LogLevel::Warn,
                message: format!(
                    "TASK-{:04} rate limit detected (exit {:?}, {}B output). \
                     Cooling down {}s before marking as failed.",
                    task.id.0,
                    result.exit_code,
                    result.content.len(),
                    RATE_LIMIT_COOLDOWN_SECS,
                ),
            });
            tokio::time::sleep(std::time::Duration::from_secs(RATE_LIMIT_COOLDOWN_SECS)).await;
        } else if is_rapid_failure(&result, &invoke_elapsed) {
            tracing::warn!(
                task_id = %task.id,
                elapsed_secs = invoke_elapsed.as_secs(),
                exit_code = ?result.exit_code,
                "rapid failure detected (exited <{}s) — cooling down for {}s",
                RAPID_FAILURE_THRESHOLD_SECS,
                RAPID_FAILURE_COOLDOWN_SECS
            );
            event_bus.emit(EventKind::EngineLog {
                level: thrum_core::event::LogLevel::Warn,
                message: format!(
                    "TASK-{:04} rapid failure (exit {:?} in {}s). \
                     Cooling down {}s before continuing.",
                    task.id.0,
                    result.exit_code,
                    invoke_elapsed.as_secs(),
                    RAPID_FAILURE_COOLDOWN_SECS,
                ),
            });
            tokio::time::sleep(std::time::Duration::from_secs(RAPID_FAILURE_COOLDOWN_SECS)).await;
        }

        // Salvage uncommitted partial work before checking for changes.
        // If the agent timed out or errored before committing, there may be
        // useful partial progress in the worktree. Committing it as WIP
        // preserves it on the branch so the next retry can continue.
        //
        // Use repo_config.path directly: when a worktree is provided,
        // with_work_dir() already set repo_config.path to the worktree path.
        // Constructing a nested worktrees/ subpath would be wrong.
        let effective_work_dir = repo_config.path.clone();
        if effective_work_dir.exists() {
            match crate::git::GitRepo::open(&effective_work_dir) {
                Ok(g) => {
                    let reason = if result.timed_out {
                        "timed out".to_string()
                    } else if let Some(code) = result.exit_code {
                        format!("agent exited with code {code}")
                    } else {
                        "agent stopped".to_string()
                    };
                    let msg = format!("WIP: partial progress ({})", reason);
                    match g.salvage_uncommitted(&msg) {
                        Ok(true) => {
                            tracing::info!(
                                task_id = %task.id,
                                "salvaged uncommitted partial work as WIP commit"
                            );
                            event_bus.emit(EventKind::EngineLog {
                                level: thrum_core::event::LogLevel::Info,
                                message: format!(
                                    "TASK-{:04} salvaged partial work as WIP commit ({})",
                                    task.id.0, reason,
                                ),
                            });
                            // Emit a distinct timeout-recovery event when partial
                            // work was preserved after an implementation timeout.
                            if result.timed_out {
                                event_bus.emit(EventKind::TimeoutRecovered {
                                    task_id: task.id.clone(),
                                    repo: task.repo.clone(),
                                    role: "implementer".into(),
                                    recovery_action: "salvaged-partial-work".into(),
                                    had_partial_changes: true,
                                });
                            }
                        }
                        Ok(false) => {} // clean worktree, nothing to salvage
                        Err(e) => {
                            tracing::warn!(
                                task_id = %task.id,
                                error = %e,
                                "failed to salvage partial work — continuing without it"
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        task_id = %task.id,
                        error = %e,
                        "could not open worktree for salvage — skipping"
                    );
                }
            }
        }

        // Check if the implementation actually produced any changes.
        // If the branch has no commits beyond main, the agent returned empty
        // (e.g., due to rate limits, API errors, or permission issues).
        // Fail early instead of passing an empty diff through gates.
        //
        // IMPORTANT: default to has_changes=true on ANY error. It's better to
        // run gates on unchanged code than to silently discard real agent work.
        // Git status can fail due to index lock contention between concurrent agents.
        //
        // Use repo_config.path directly: when a worktree is provided,
        // with_work_dir() already set repo_config.path to the worktree path.
        let change_check_dir = repo_config.path.clone();
        let has_changes = if change_check_dir.exists() {
            match crate::git::GitRepo::open(&change_check_dir) {
                Ok(g) => {
                    // Retry once after a short delay if git status fails
                    // (transient index lock from concurrent agents).
                    let clean_result = g.is_clean().or_else(|e| {
                        tracing::warn!(
                            task_id = %task.id,
                            error = %e,
                            "git status failed, retrying after 1s (likely index lock)"
                        );
                        std::thread::sleep(std::time::Duration::from_secs(1));
                        g.is_clean()
                    });
                    let (dirty, dirty_from_failsafe) = match clean_result {
                        Ok(clean) => (!clean, false),
                        Err(e) => {
                            tracing::error!(
                                task_id = %task.id,
                                error = %e,
                                "git status failed twice — assuming dirty (fail-safe)"
                            );
                            (true, true) // fail-safe: assume dirty
                        }
                    };
                    // Retry once after a short delay if commit check fails
                    // (transient index lock from concurrent agents).
                    let commits_result = g.has_commits_beyond_main().or_else(|e| {
                        tracing::warn!(
                            task_id = %task.id,
                            error = %e,
                            "has_commits_beyond_main failed, retrying after 1s (likely index lock)"
                        );
                        std::thread::sleep(std::time::Duration::from_secs(1));
                        g.has_commits_beyond_main()
                    });
                    let (commits, commits_from_failsafe) = match commits_result {
                        Ok(v) => (v, false),
                        Err(e) => {
                            tracing::error!(
                                task_id = %task.id,
                                error = %e,
                                "has_commits_beyond_main failed twice — assuming commits exist (fail-safe)"
                            );
                            (true, true) // fail-safe: assume commits exist rather than discard work
                        }
                    };

                    let git_says_changes = dirty || commits;
                    let any_git_error = dirty_from_failsafe || commits_from_failsafe;

                    if git_says_changes {
                        true
                    } else if any_git_error {
                        // Git operations errored — use filesystem fallback
                        // since we can't trust the git result.
                        let fs_has_changes =
                            crate::git::has_modified_source_files(&change_check_dir);
                        if fs_has_changes {
                            tracing::warn!(
                                task_id = %task.id,
                                "git errored but filesystem has modified source files — preserving work (fail-safe)"
                            );
                        }
                        fs_has_changes
                    } else {
                        // Both git checks succeeded and report no changes.
                        // Trust the result — do NOT use filesystem fallback here
                        // because worktree checkout sets all mtimes to "now",
                        // which would always trigger a false positive.
                        tracing::info!(
                            task_id = %task.id,
                            "git confirms no changes (clean worktree, 0 commits beyond main)"
                        );
                        false
                    }
                }
                Err(e) => {
                    tracing::error!(
                        task_id = %task.id,
                        error = %e,
                        work_dir = %change_check_dir.display(),
                        "failed to open worktree git repo — assuming has changes (fail-safe)"
                    );
                    true // fail-safe: assume changes exist
                }
            }
        } else {
            // Fallback: check if branch has commits beyond main in main repo
            match crate::git::GitRepo::open(&repo_config.path)
                .and_then(|g| g.branch_has_commits_beyond_main(&task.branch_name()))
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(
                        task_id = %task.id,
                        error = %e,
                        "branch_has_commits_beyond_main failed — assuming changes exist (fail-safe)"
                    );
                    true // fail-safe: don't discard work on git errors
                }
            }
        };

        // Emit a TimeoutRecovered event when the agent timed out but there
        // ARE changes to proceed with. The salvage block above only emits
        // when uncommitted work was saved; this covers the case where the
        // agent committed before timing out (committed changes, clean worktree).
        if result.timed_out && has_changes {
            tracing::info!(
                task_id = %task.id,
                "implementation timed out but changes detected — proceeding to gates"
            );
            event_bus.emit(EventKind::TimeoutRecovered {
                task_id: task.id.clone(),
                repo: task.repo.clone(),
                role: "implementer".into(),
                recovery_action: "continued-with-partial-changes".into(),
                had_partial_changes: true,
            });
        }

        if !has_changes {
            tracing::error!(
                task_id = %task.id,
                exit_code = ?result.exit_code,
                timed_out = result.timed_out,
                "implementation produced no changes — failing task"
            );
            emit_state_change(event_bus, &task, "implementing", "gate1_failed");
            let report = thrum_core::task::GateReport {
                level: thrum_core::task::GateLevel::Quality,
                checks: vec![thrum_core::task::CheckResult::simple(
                    "implementation_produced_changes",
                    false,
                    "",
                    format!(
                        "Agent returned without making any changes (exit code: {:?}, timed_out: {}). \
                         This usually means the API rate limit was hit or the agent errored.",
                        result.exit_code, result.timed_out,
                    ),
                    result.exit_code.unwrap_or(-1),
                )],
                passed: false,
                duration_secs: 0.0,
            };
            task.status = TaskStatus::Gate1Failed { report };
            task.updated_at = Utc::now();
            task_store.update(&task)?;
            return Ok(());
        }

        // --- Trace: Implementation record ---
        {
            let commit_sha = GitRepo::open(&repo_config.path)
                .and_then(|g| g.head_sha())
                .ok();
            let files_changed = GitRepo::open(&repo_config.path)
                .and_then(|g| g.changed_files_on_branch(&branch))
                .unwrap_or_default();
            emit_trace(
                task_store.db(),
                &task,
                TraceArtifact::Implementation {
                    branch: branch.clone(),
                    commit_sha,
                    files_changed,
                },
            );
        }

        // --- Spec Compliance Check (if spec exists) ---
        if let Some(ref spec) = task.spec {
            let files_changed = GitRepo::open(&repo_config.path)
                .and_then(|g| g.changed_files_on_branch(&branch))
                .unwrap_or_default();
            let compliance = thrum_core::gate::run_spec_compliance_check(
                spec,
                &files_changed,
                &repo_config.path,
            );
            tracing::info!(
                task_id = %task.id,
                passed = compliance.passed,
                "spec compliance check: {}",
                if compliance.passed { "passed" } else { "issues found" }
            );
            if !compliance.stdout.is_empty() {
                for line in compliance.stdout.lines() {
                    tracing::info!(task_id = %task.id, "  {}", line);
                }
            }
        }

        // --- Gate 1: Quality ---
        let checkpoint_store = CheckpointStore::new(task_store.db());
        tracing::info!("running Gate 1: Quality");
        event_bus.emit(EventKind::GateStarted {
            task_id: task.id.clone(),
            level: GateLevel::Quality,
        });
        let gate1 = run_gate(&GateLevel::Quality, repo_config, subsample, Some(task.id.0))?;
        gate_store.store(&task.id, &gate1)?;
        event_bus.emit(EventKind::GateFinished {
            task_id: task.id.clone(),
            level: GateLevel::Quality,
            passed: gate1.passed,
            duration_secs: gate1.duration_secs,
        });

        // --- Trace: Gate 1 Test record ---
        emit_trace(
            task_store.db(),
            &task,
            TraceArtifact::Test {
                gate_level: "Quality".to_string(),
                passed: gate1.passed,
                report_json: serde_json::to_string(&gate1).unwrap_or_default(),
            },
        );

        if !gate1.passed {
            emit_state_change(event_bus, &task, "implementing", "gate1_failed");
            task.status = TaskStatus::Gate1Failed {
                report: gate1.clone(),
            };
            task.updated_at = Utc::now();
            task_store.update(&task)?;

            // Store failure as memory for future context.
            // Include the task title so the agent can correlate errors with
            // specific features when working on similar tasks later.
            let failed_checks: String = gate1
                .checks
                .iter()
                .filter(|c| !c.passed)
                .map(|c| {
                    format!(
                        "{}: {}",
                        c.name,
                        c.stderr.chars().take(200).collect::<String>()
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            let error_summary = format!(
                "Task '{}' failed Gate 1 (Quality): {failed_checks}",
                task.title
            );
            let mem = thrum_core::memory::MemoryEntry::new(
                task.id.clone(),
                task.repo.clone(),
                thrum_core::memory::MemoryCategory::Error {
                    error_type: "gate1_failure".into(),
                },
                error_summary,
            );
            let memory_store = thrum_db::memory_store::MemoryStore::new(task_store.db());
            let _ = memory_store.store(&mem);

            // Record failure signatures for convergence detection.
            // On retry, the convergence store is read to determine if the
            // agent is stuck repeating the same failure.
            record_convergence_failures(task_store.db(), &task.id, &gate1);

            return Ok(());
        }

        // --- Map Gate 1 results to tagged criteria ---
        if !task.tagged_criteria.is_empty() {
            task.tagged_criteria =
                thrum_core::verification::map_gate_results(&task.tagged_criteria, &gate1.checks);
            let report = thrum_core::verification::VerificationReport::from_criteria(
                task.id.0,
                &task.tagged_criteria,
            );
            tracing::info!(
                task_id = %task.id,
                verified = report.verified_count,
                failed = report.failed_count,
                pending = report.pending_count,
                total = report.total_count,
                "mapped Gate 1 results to tagged criteria"
            );
            if report.has_failures() {
                tracing::warn!(
                    task_id = %task.id,
                    "some tagged criteria failed verification at Gate 1"
                );
            }
            task.updated_at = Utc::now();
            task_store.update(&task)?;
        }

        // --- Checkpoint: Gate 1 passed ---
        {
            let mut cp = Checkpoint::after_implementation(
                task.id.clone(),
                task.repo.clone(),
                branch.clone(),
            );
            cp.advance_to_gate1(gate1.clone());
            save_checkpoint(&checkpoint_store, event_bus, &cp);
        }

        // --- Review via Claude Code ---
        let (review_budget_usd, review_timeout_recovery) = if let Some(roles) = roles {
            let rev_role = roles.reviewer();
            (
                rev_role.budget_usd.unwrap_or(1.0),
                rev_role.timeout_recovery,
            )
        } else {
            (1.0, thrum_core::role::TimeoutRecoveryStrategy::Skip)
        };

        tracing::info!(
            role = "reviewer",
            budget_usd = review_budget_usd,
            timeout_recovery = %review_timeout_recovery,
            "preparing review via claude code"
        );

        let reviewer_prompt_file = agents_dir.join("reviewer.md");
        let reviewer_system = crate::claude_code::load_agent_prompt(&reviewer_prompt_file, None)
            .await
            .unwrap_or_default();

        let diff_patch = git.diff_patch_for_branch(&branch).unwrap_or_default();
        let diff_stats = git.diff_summary_for_branch(&branch).unwrap_or_default();
        let review_prompt = format!(
            "{reviewer_system}\n\n---\n\n\
             Review this change for correctness, proof obligations, and style:\n\n\
             **Stats:** {diff_stats}\n\n```diff\n{diff_patch}\n```"
        );

        let review_config = crate::claude_code::AgentConfig {
            prompt: review_prompt,
            cwd: repo_config.path.clone(),
            max_budget_usd: review_budget_usd,
            model: "claude-sonnet-4-6".into(),
            resume_session_id: None,
            agent: None,
            worktree: false,
            permission_mode: "default".into(),
            timeout_secs: 300,
        };

        let review_agent_id = AgentId::generate(&task.repo, &task.id);
        let review_result = crate::claude_code::invoke_streaming_with_log(
            &review_config,
            event_bus,
            &review_agent_id,
            &task.id,
            sessions_dir,
            db,
        )
        .await?;

        // Record review cost
        record_invocation_cost(
            budget,
            task.id.0,
            SessionType::Review,
            &review_result,
            review_budget_usd,
        )
        .await;

        // --- Handle review timeout with configurable recovery ---
        let review_content = if review_result.timed_out {
            handle_review_timeout(
                &task,
                event_bus,
                task_store,
                &repo_config.path,
                &reviewer_system,
                &diff_stats,
                budget,
                review_budget_usd,
                review_timeout_recovery,
                &review_result,
                sessions_dir,
                db,
            )
            .await?
        } else {
            review_result.content
        };

        // --- Trace: Review record ---
        emit_trace(
            task_store.db(),
            &task,
            TraceArtifact::Review {
                reviewer: "claude-code".to_string(),
                approved: true, // passed Gate 1 review
                comments: review_content.clone(),
            },
        );

        emit_state_change(event_bus, &task, "implementing", "reviewing");
        task.status = TaskStatus::Reviewing {
            reviewer_output: review_content.clone(),
        };
        task.updated_at = Utc::now();
        task_store.update(&task)?;

        // --- Checkpoint: Review completed ---
        {
            let cp_store = CheckpointStore::new(task_store.db());
            match cp_store.get(&task.id) {
                Ok(Some(mut cp)) => {
                    cp.advance_to_review(review_content.clone());
                    save_checkpoint(&cp_store, event_bus, &cp);
                }
                _ => {
                    // No existing checkpoint — create a fresh one with review state
                    let mut cp = Checkpoint::after_implementation(
                        task.id.clone(),
                        task.repo.clone(),
                        branch.clone(),
                    );
                    cp.advance_to_gate1(gate1.clone());
                    cp.advance_to_review(review_content.clone());
                    save_checkpoint(&cp_store, event_bus, &cp);
                }
            }
        }

        // --- Gate 2: Proofs ---
        tracing::info!("running Gate 2: Proof");
        event_bus.emit(EventKind::GateStarted {
            task_id: task.id.clone(),
            level: GateLevel::Proof,
        });
        let mut gate2 = run_gate(&GateLevel::Proof, repo_config, subsample, Some(task.id.0))?;

        // If the task has a spec with proof obligations, run spec-driven proof checks
        // and merge them into the gate report.
        if let Some(ref spec) = task.spec
            && !spec.proof_obligations.is_empty()
        {
            tracing::info!(
                task_id = %task.id,
                obligations = spec.proof_obligations.len(),
                "running spec-driven proof obligation checks"
            );
            match thrum_core::gate::run_spec_proof_checks(spec, repo_config) {
                Ok(spec_checks) => {
                    let spec_failed = spec_checks.iter().any(|c| !c.passed);
                    gate2.checks.extend(spec_checks);
                    if spec_failed {
                        gate2.passed = false;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        task_id = %task.id,
                        error = %e,
                        "failed to run spec proof checks"
                    );
                }
            }
        }

        gate_store.store(&task.id, &gate2)?;
        event_bus.emit(EventKind::GateFinished {
            task_id: task.id.clone(),
            level: GateLevel::Proof,
            passed: gate2.passed,
            duration_secs: gate2.duration_secs,
        });

        // --- Trace: Gate 2 Test record ---
        emit_trace(
            task_store.db(),
            &task,
            TraceArtifact::Test {
                gate_level: "Proof".to_string(),
                passed: gate2.passed,
                report_json: serde_json::to_string(&gate2).unwrap_or_default(),
            },
        );

        // --- Trace: Proof records for Z3/Rocq checks ---
        for check in &gate2.checks {
            let prover = if check.name.contains("z3") {
                "z3"
            } else if check.name.contains("rocq") || check.name.contains("coq") {
                "rocq"
            } else {
                continue;
            };
            emit_trace(
                task_store.db(),
                &task,
                TraceArtifact::Proof {
                    prover: prover.to_string(),
                    passed: check.passed,
                    report_json: serde_json::to_string(check).unwrap_or_default(),
                },
            );
        }

        if !gate2.passed {
            emit_state_change(event_bus, &task, "reviewing", "gate2_failed");
            task.status = TaskStatus::Gate2Failed {
                report: gate2.clone(),
            };
            task.updated_at = Utc::now();
            task_store.update(&task)?;

            // Store failure as memory for future context
            let failed_checks: String = gate2
                .checks
                .iter()
                .filter(|c| !c.passed)
                .map(|c| {
                    format!(
                        "{}: {}",
                        c.name,
                        c.stderr.chars().take(200).collect::<String>()
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            let error_summary = format!(
                "Task '{}' failed Gate 2 (Proof): {failed_checks}",
                task.title
            );
            let mem = thrum_core::memory::MemoryEntry::new(
                task.id.clone(),
                task.repo.clone(),
                thrum_core::memory::MemoryCategory::Error {
                    error_type: "gate2_failure".into(),
                },
                error_summary,
            );
            let memory_store = thrum_db::memory_store::MemoryStore::new(task_store.db());
            let _ = memory_store.store(&mem);

            // Record failure signatures for convergence detection.
            record_convergence_failures(task_store.db(), &task.id, &gate2);

            return Ok(());
        }

        // --- Map Gate 2 results to tagged criteria ---
        if !task.tagged_criteria.is_empty() {
            task.tagged_criteria =
                thrum_core::verification::map_gate_results(&task.tagged_criteria, &gate2.checks);
            let report = thrum_core::verification::VerificationReport::from_criteria(
                task.id.0,
                &task.tagged_criteria,
            );
            tracing::info!(
                task_id = %task.id,
                verified = report.verified_count,
                failed = report.failed_count,
                pending = report.pending_count,
                total = report.total_count,
                "mapped Gate 2 results to tagged criteria"
            );
            if report.all_verified() {
                tracing::info!(
                    task_id = %task.id,
                    "all tagged criteria verified after Gate 2"
                );
            }
            task.updated_at = Utc::now();
            task_store.update(&task)?;
        }

        // --- Checkpoint: Gate 2 passed ---
        {
            let cp_store = CheckpointStore::new(task_store.db());
            match cp_store.get(&task.id) {
                Ok(Some(mut cp)) => {
                    cp.advance_to_gate2(gate2.clone());
                    save_checkpoint(&cp_store, event_bus, &cp);
                }
                _ => {
                    let mut cp = Checkpoint::after_implementation(
                        task.id.clone(),
                        task.repo.clone(),
                        branch.clone(),
                    );
                    cp.advance_to_gate1(gate1.clone());
                    cp.advance_to_review(review_content.clone());
                    cp.advance_to_gate2(gate2.clone());
                    save_checkpoint(&cp_store, event_bus, &cp);
                }
            }
        }

        // --- Trust Boundary Assessment ---
        let trust_assessment = if let Some(ref trust_config) = repo_config.trust {
            let changed_files: Vec<String> = diff_stats
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.trim().to_string())
                .collect();
            let assessment = trust_config.assess(&changed_files);

            if assessment.requires_human_review {
                tracing::warn!(
                    task_id = %task.id,
                    overall_risk = %assessment.overall_risk,
                    "HIGH-RISK files changed — auto-approval blocked"
                );
            }
            if assessment.triggers_security_checks {
                tracing::info!(task_id = %task.id, "running security checks for sensitive changes");
                if let Ok(sec_checks) = run_security_checks(repo_config) {
                    for check in &sec_checks {
                        if !check.passed {
                            tracing::warn!(
                                check = %check.name,
                                "security check failed (advisory)"
                            );
                        }
                    }
                }
            }
            Some(assessment)
        } else {
            None
        };

        // --- Await Human Approval ---
        let summary = CheckpointSummary {
            diff_summary: diff_stats,
            reviewer_output: review_content,
            gate1_report: gate1,
            gate2_report: Some(gate2),
            trust_assessment,
        };
        emit_state_change(event_bus, &task, "reviewing", "awaiting_approval");
        task.status = TaskStatus::AwaitingApproval { summary };
        task.updated_at = Utc::now();
        task_store.update(&task)?;

        // Clean up checkpoint and session — task state now captures all needed data
        remove_checkpoint(&checkpoint_store, &task);
        let _ = session_store.remove(&task.id);

        tracing::info!(
            task_id = %task.id,
            "task awaiting approval — use `thrum task approve {}`",
            task.id.0
        );

        // Store successful approach as pattern memory.
        // Include acceptance criteria so future similar tasks can reference
        // what a successful implementation looked like.
        {
            let criteria_summary = if task.acceptance_criteria.is_empty() {
                String::new()
            } else {
                format!(" (criteria: {})", task.acceptance_criteria.join(", "))
            };
            let mem = thrum_core::memory::MemoryEntry::new(
                task.id.clone(),
                task.repo.clone(),
                thrum_core::memory::MemoryCategory::Pattern {
                    pattern_name: "successful_implementation".into(),
                },
                format!(
                    "Task '{}' passed gates and reached approval{criteria_summary}",
                    task.title
                ),
            );
            let memory_store = thrum_db::memory_store::MemoryStore::new(task_store.db());
            let _ = memory_store.store(&mem);
        }

        Ok(())
    }

    /// Post-approval: Approved → Integrating → Gate 3 → Merged.
    ///
    /// `integration_steps`: if non-empty, runs config-driven integration gate.
    /// If empty, Gate 3 passes vacuously (single-repo or no integration configured).
    ///
    /// When `work_dir` is `Some`, merge operations use the worktree path.
    pub async fn post_approval_pipeline(
        task_store: &TaskStore<'_>,
        gate_store: &GateStore<'_>,
        repos_config: &ReposConfig,
        event_bus: &EventBus,
        integration_steps: &[thrum_core::gate::IntegrationStep],
        mut task: Task,
        work_dir: Option<&Path>,
    ) -> Result<()> {
        let base_repo_config = repos_config
            .get(&task.repo)
            .context(format!("no config for repo {}", task.repo))?;

        let repo_config = match work_dir {
            Some(dir) => base_repo_config.with_work_dir(dir.to_path_buf()),
            None => base_repo_config.clone(),
        };
        let repo_config = &repo_config;

        emit_state_change(event_bus, &task, "approved", "integrating");
        task.status = TaskStatus::Integrating;
        task.updated_at = Utc::now();
        task_store.update(&task)?;

        // --- Gate 3: Integration pipeline ---
        tracing::info!("running Gate 3: Integration");
        event_bus.emit(EventKind::GateStarted {
            task_id: task.id.clone(),
            level: GateLevel::Integration,
        });

        let gate3 = if integration_steps.is_empty() {
            // No integration steps configured — pass vacuously
            tracing::info!("no integration steps configured, Gate 3 passes vacuously");
            thrum_core::task::GateReport {
                level: GateLevel::Integration,
                checks: vec![thrum_core::task::CheckResult::simple(
                    "no_integration_steps",
                    true,
                    "No integration steps configured for this pipeline",
                    "",
                    0,
                )],
                passed: true,
                duration_secs: 0.0,
            }
        } else {
            let config = thrum_core::gate::IntegrationGateConfig {
                steps: integration_steps.to_vec(),
            };
            let fixture = PathBuf::from("fixtures/pipeline_test.wat");
            run_integration_gate_configured(repos_config, &fixture, &config)?
        };

        gate_store.store(&task.id, &gate3)?;
        event_bus.emit(EventKind::GateFinished {
            task_id: task.id.clone(),
            level: GateLevel::Integration,
            passed: gate3.passed,
            duration_secs: gate3.duration_secs,
        });

        // --- Trace: Gate 3 Test record ---
        emit_trace(
            task_store.db(),
            &task,
            TraceArtifact::Test {
                gate_level: "Integration".to_string(),
                passed: gate3.passed,
                report_json: serde_json::to_string(&gate3).unwrap_or_default(),
            },
        );

        if !gate3.passed {
            emit_state_change(event_bus, &task, "integrating", "gate3_failed");
            task.status = TaskStatus::Gate3Failed { report: gate3 };
            task.updated_at = Utc::now();
            task_store.update(&task)?;
            tracing::warn!(task_id = %task.id, "Gate 3 failed — integration pipeline broken");
            return Ok(());
        }

        // --- CI or local merge ---
        let branch = task.branch_name();

        // Check if CI integration is configured for this repo
        let ci_enabled = base_repo_config.ci.as_ref().is_some_and(|ci| ci.enabled);

        if ci_enabled {
            // Push branch and create PR, then transition to AwaitingCI
            tracing::info!(
                task_id = %task.id,
                branch = %branch,
                "CI integration enabled — pushing branch and creating PR"
            );

            crate::ci::push_branch(&repo_config.path, &branch)
                .context("failed to push branch to remote")?;

            let pr_title = format!("[thrum] {}", task.title);
            let pr_body = format!(
                "## {}\n\n{}\n\n---\n*Created by thrum ({}).*",
                task.title, task.description, task.id
            );

            let (pr_number, pr_url) =
                crate::ci::create_pr(&repo_config.path, &branch, &pr_title, &pr_body)
                    .context("failed to create PR")?;

            emit_state_change(event_bus, &task, "integrating", "awaiting-ci");
            task.status = TaskStatus::AwaitingCI {
                pr_number,
                pr_url: pr_url.clone(),
                branch: branch.clone(),
                started_at: Utc::now(),
                ci_attempts: 0,
            };
            task.updated_at = Utc::now();
            task_store.update(&task)?;

            tracing::info!(
                task_id = %task.id,
                pr_number,
                pr_url = %pr_url,
                "PR created, transitioning to AwaitingCI"
            );
        } else {
            // Local merge (original behavior)
            tracing::info!(branch = %branch, "merging branch to main");
            let git = GitRepo::open(&repo_config.path)?;
            let commit_sha = git
                .merge_branch_to_main(&branch)
                .context("failed to merge branch")?;

            emit_state_change(event_bus, &task, "integrating", "merged");
            task.status = TaskStatus::Merged {
                commit_sha: commit_sha.clone(),
            };
            task.updated_at = Utc::now();
            task_store.update(&task)?;

            // Clean up any stale checkpoint and session for this task
            let checkpoint_store = CheckpointStore::new(task_store.db());
            remove_checkpoint(&checkpoint_store, &task);
            let _ = SessionStore::new(task_store.db()).remove(&task.id);

            tracing::info!(
                task_id = %task.id,
                commit = %commit_sha,
                "task merged successfully"
            );
        }

        Ok(())
    }

    /// Retry a failed task with convergence-aware strategy rotation.
    ///
    /// Instead of blind retries, analyzes failure history to detect convergence
    /// (the agent repeating the same failure). When convergence is detected,
    /// the strategy escalates:
    /// 1. Normal: standard retry with failure feedback
    /// 2. ExpandedContext: more detail, explicit "read the full error" directive
    /// 3. DifferentApproach: "your approach is NOT working, try something else"
    /// 4. HumanReview: stops automatic retry, flags for human intervention
    ///
    /// Also queries failure-specific memories from the memory store for context.
    #[allow(clippy::too_many_arguments)]
    pub async fn retry_task_pipeline(
        task_store: &TaskStore<'_>,
        gate_store: &GateStore<'_>,
        repos_config: &ReposConfig,
        agents_dir: &Path,
        event_bus: &EventBus,
        budget: &Arc<Mutex<BudgetTracker>>,
        subsample: Option<&SubsampleConfig>,
        mut task: Task,
        work_dir: Option<&Path>,
        sessions_dir: Option<&Path>,
        db: Option<&redb::Database>,
    ) -> Result<()> {
        use thrum_core::convergence::RetryStrategy;

        let (feedback, convergence_augmentation) = match &task.status {
            TaskStatus::Gate1Failed { report } => {
                let failed_checks: Vec<_> = report
                    .checks
                    .iter()
                    .filter(|c| !c.passed)
                    .map(|c| {
                        format!(
                            "{}: {}",
                            c.name,
                            c.stderr.chars().take(500).collect::<String>()
                        )
                    })
                    .collect();
                let feedback = format!(
                    "Gate 1 (Quality) failed. Fix these issues:\n{}",
                    failed_checks.join("\n")
                );

                // Convergence analysis: compare new failure against history
                let augmentation =
                    analyze_convergence(task_store.db(), &task.id, report, event_bus);
                (feedback, augmentation)
            }
            TaskStatus::Gate2Failed { report } => {
                let failed_checks: Vec<_> = report
                    .checks
                    .iter()
                    .filter(|c| !c.passed)
                    .map(|c| {
                        format!(
                            "{}: {}",
                            c.name,
                            c.stderr.chars().take(500).collect::<String>()
                        )
                    })
                    .collect();
                let feedback = format!(
                    "Gate 2 (Proof) failed. Fix these issues:\n{}",
                    failed_checks.join("\n")
                );

                let augmentation =
                    analyze_convergence(task_store.db(), &task.id, report, event_bus);
                (feedback, augmentation)
            }
            TaskStatus::Claimed { .. } => {
                // Was claimed from a retryable state — check original retry count
                let feedback = "Previous gate failure (details in prior attempts).".to_string();
                (feedback, ConvergenceAugmentation::normal())
            }
            _ => return Ok(()),
        };

        // If convergence analysis says human review is needed, don't retry.
        // The task stays in its failed state and will not be automatically claimed.
        if convergence_augmentation.strategy == RetryStrategy::HumanReview {
            tracing::warn!(
                task_id = %task.id,
                strategy = "human-review",
                "convergence detected: flagging task for human review instead of retrying"
            );
            event_bus.emit(EventKind::TaskConvergenceDetected {
                task_id: task.id.clone(),
                strategy: "human-review".into(),
                repeated_count: convergence_augmentation.max_occurrence,
            });
            // Don't increment retry_count or reset status — leave in failed state
            return Ok(());
        }

        tracing::info!(
            task_id = %task.id,
            strategy = convergence_augmentation.strategy.label(),
            repeated_failures = convergence_augmentation.repeated_count,
            "retrying with convergence-aware strategy"
        );

        // Exponential backoff: wait before retrying to avoid rapid churn.
        // This prevents burning through all retries in seconds when hitting
        // rate limits or transient API errors.
        //
        // NOTE: retry_count has NOT been incremented yet at this point, so
        // we use (retry_count + 1) as the index. Index 0 in the schedule
        // represents the initial run (no backoff), while every retry gets
        // at least the minimum delay.
        {
            let backoff_idx = (task.retry_count + 1).min(3) as usize;
            let backoff_secs = RETRY_BACKOFF_SECS[backoff_idx];
            tracing::info!(
                task_id = %task.id,
                retry = task.retry_count + 1,
                backoff_secs,
                "applying exponential backoff before retry"
            );
            event_bus.emit(EventKind::EngineLog {
                level: thrum_core::event::LogLevel::Info,
                message: format!(
                    "TASK-{:04} retry {}/{}: backing off {}s before next attempt",
                    task.id.0,
                    task.retry_count + 1,
                    MAX_RETRIES,
                    backoff_secs
                ),
            });
            tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
        }

        // Query failure-specific memories for THIS task only.
        // Previously this queried all errors for the entire repo, which
        // injected error context from unrelated tasks and confused agents.
        let failure_memories = {
            let memory_store = thrum_db::memory_store::MemoryStore::new(task_store.db());
            match memory_store.query_errors_for_task(&task.id, 5) {
                Ok(memories) if !memories.is_empty() => {
                    // Touch accessed memories to maintain their relevance
                    let ids: Vec<_> = memories.iter().map(|m| m.id.clone()).collect();
                    let _ = memory_store.touch_entries(&ids);

                    let ctx: Vec<String> = memories.iter().map(|m| m.to_prompt_context()).collect();
                    format!(
                        "\n\n## Failure-specific context from previous attempts\n{}",
                        ctx.join("\n")
                    )
                }
                _ => String::new(),
            }
        };

        // Preserve the current gate report in history before resetting status.
        if let Some(report) = task.status.gate_report() {
            task.gate_history.push(report.clone());
        }

        task.retry_count += 1;
        task.status = TaskStatus::Pending;
        task.updated_at = Utc::now();
        task_store.update(&task)?;

        // Only keep the ORIGINAL description (before any retry blocks were appended).
        // Accumulating retry context across 10+ retries makes prompts enormous and
        // causes agents to time out before writing any code.
        let base_desc = task
            .description
            .split("\n\n---\n**RETRY ")
            .next()
            .unwrap_or(&task.description)
            .to_string();
        task.description = format!(
            "{base_desc}\n\n---\n**RETRY {}/{} [strategy: {}]** — Previous attempt failed:\n\
             {feedback}{failure_memories}{convergence_prompt}",
            task.retry_count,
            MAX_RETRIES,
            convergence_augmentation.strategy.label(),
            convergence_prompt = convergence_augmentation.prompt,
        );

        run_task_pipeline(
            task_store,
            gate_store,
            repos_config,
            agents_dir,
            None,
            event_bus,
            budget,
            subsample,
            task,
            work_dir,
            sessions_dir,
            db,
        )
        .await
    }

    /// Resume a task from its last checkpoint, skipping already-completed gates.
    ///
    /// Detects the existing branch and checkpoint, then picks up the pipeline
    /// from the phase after the last checkpoint. This avoids re-running
    /// expensive AI invocations and gate checks that already passed.
    ///
    /// Returns `Ok(true)` if resumption was performed, `Ok(false)` if no
    /// checkpoint was found (caller should run the full pipeline instead).
    #[allow(clippy::too_many_arguments)]
    pub async fn resume_task_pipeline(
        task_store: &TaskStore<'_>,
        gate_store: &GateStore<'_>,
        repos_config: &ReposConfig,
        agents_dir: &Path,
        roles: Option<&thrum_core::role::RolesConfig>,
        event_bus: &EventBus,
        budget: &Arc<Mutex<BudgetTracker>>,
        subsample: Option<&SubsampleConfig>,
        mut task: Task,
        work_dir: Option<&Path>,
        sessions_dir: Option<&Path>,
        db: Option<&redb::Database>,
    ) -> Result<bool> {
        let checkpoint_store = CheckpointStore::new(task_store.db());
        let checkpoint = match checkpoint_store.get(&task.id)? {
            Some(cp) => cp,
            None => return Ok(false), // No checkpoint — cannot resume
        };

        let base_repo_config = repos_config
            .get(&task.repo)
            .context(format!("no config for repo {}", task.repo))?;

        let repo_config = match work_dir {
            Some(dir) => base_repo_config.with_work_dir(dir.to_path_buf()),
            None => base_repo_config.clone(),
        };
        let repo_config = &repo_config;

        let branch = checkpoint.branch.clone();

        tracing::info!(
            task_id = %task.id,
            phase = %checkpoint.completed_phase,
            branch = %branch,
            "resuming task from checkpoint"
        );

        // Ensure the task is in Implementing state for resumption
        let prev_status = task.status.label().to_string();
        task.status = TaskStatus::Implementing {
            branch: branch.clone(),
            started_at: Utc::now(),
        };
        task.updated_at = Utc::now();
        task_store.update(&task)?;
        emit_state_change(event_bus, &task, &prev_status, "implementing (resumed)");

        // Verify the branch still exists.
        // When using a worktree, the branch is already checked out there;
        // calling create_branch would fail because git refuses to force-update
        // a branch that is the current HEAD of a worktree.
        let git = GitRepo::open(&repo_config.path)?;
        if work_dir.is_none()
            && let Err(e) = git.create_branch(&branch)
        {
            tracing::debug!(
                error = %e,
                "branch already exists (expected for resume)"
            );
        }

        // Determine what we can skip based on checkpoint phase
        let gate1_report = if checkpoint.gate1_passed() {
            tracing::info!(
                task_id = %task.id,
                "skipping Gate 1 (already passed in checkpoint)"
            );
            checkpoint
                .gate1_report
                .clone()
                .context("checkpoint says gate1 passed but no report found")?
        } else {
            // Gate 1 not yet passed — run it
            tracing::info!("running Gate 1: Quality (resume)");
            event_bus.emit(EventKind::GateStarted {
                task_id: task.id.clone(),
                level: GateLevel::Quality,
            });
            let gate1 = run_gate(&GateLevel::Quality, repo_config, subsample, Some(task.id.0))?;
            gate_store.store(&task.id, &gate1)?;
            event_bus.emit(EventKind::GateFinished {
                task_id: task.id.clone(),
                level: GateLevel::Quality,
                passed: gate1.passed,
                duration_secs: gate1.duration_secs,
            });

            if !gate1.passed {
                emit_state_change(event_bus, &task, "implementing", "gate1_failed");
                task.status = TaskStatus::Gate1Failed { report: gate1 };
                task.updated_at = Utc::now();
                task_store.update(&task)?;
                // Remove stale checkpoint on failure
                remove_checkpoint(&checkpoint_store, &task);
                return Ok(true);
            }

            // Save checkpoint after gate1
            let mut cp = checkpoint.clone();
            cp.advance_to_gate1(gate1.clone());
            save_checkpoint(&checkpoint_store, event_bus, &cp);

            gate1
        };

        let reviewer_output = if checkpoint.review_completed() {
            tracing::info!(
                task_id = %task.id,
                "skipping review (already completed in checkpoint)"
            );
            checkpoint.reviewer_output.clone().unwrap_or_default()
        } else {
            // Run review via Claude Code
            let (review_budget_usd, review_timeout_recovery) = if let Some(roles) = roles {
                let rev_role = roles.reviewer();
                (
                    rev_role.budget_usd.unwrap_or(1.0),
                    rev_role.timeout_recovery,
                )
            } else {
                (1.0, thrum_core::role::TimeoutRecoveryStrategy::Skip)
            };

            let reviewer_prompt_file = agents_dir.join("reviewer.md");
            let reviewer_system =
                crate::claude_code::load_agent_prompt(&reviewer_prompt_file, None)
                    .await
                    .unwrap_or_default();

            let diff_patch = git.diff_patch_for_branch(&branch).unwrap_or_default();
            let diff_stats = git.diff_summary_for_branch(&branch).unwrap_or_default();
            let review_prompt = format!(
                "{reviewer_system}\n\n---\n\n\
                 Review this change for correctness, proof obligations, and style:\n\n\
                 **Stats:** {diff_stats}\n\n```diff\n{diff_patch}\n```"
            );

            let review_config = crate::claude_code::AgentConfig {
                prompt: review_prompt,
                cwd: repo_config.path.clone(),
                max_budget_usd: review_budget_usd,
                model: "claude-sonnet-4-6".into(),
                resume_session_id: None,
                agent: None,
                worktree: false,
                permission_mode: "default".into(),
                timeout_secs: 300,
            };

            let review_agent_id = AgentId::generate(&task.repo, &task.id);
            let review_result = crate::claude_code::invoke_streaming_with_log(
                &review_config,
                event_bus,
                &review_agent_id,
                &task.id,
                sessions_dir,
                db,
            )
            .await?;
            record_invocation_cost(
                budget,
                task.id.0,
                SessionType::Review,
                &review_result,
                review_budget_usd,
            )
            .await;

            // Handle review timeout with recovery strategy
            let review_content = if review_result.timed_out {
                handle_review_timeout(
                    &task,
                    event_bus,
                    task_store,
                    &repo_config.path,
                    &reviewer_system,
                    &diff_stats,
                    budget,
                    review_budget_usd,
                    review_timeout_recovery,
                    &review_result,
                    sessions_dir,
                    db,
                )
                .await?
            } else {
                review_result.content
            };

            emit_state_change(event_bus, &task, "implementing", "reviewing");
            task.status = TaskStatus::Reviewing {
                reviewer_output: review_content.clone(),
            };
            task.updated_at = Utc::now();
            task_store.update(&task)?;

            // Save checkpoint after review
            {
                let cp_store = CheckpointStore::new(task_store.db());
                if let Ok(Some(mut cp)) = cp_store.get(&task.id) {
                    cp.advance_to_review(review_content.clone());
                    save_checkpoint(&cp_store, event_bus, &cp);
                }
            }

            review_content
        };

        let gate2_report = if checkpoint.gate2_passed() {
            tracing::info!(
                task_id = %task.id,
                "skipping Gate 2 (already passed in checkpoint)"
            );
            checkpoint.gate2_report.clone()
        } else {
            // Run Gate 2
            tracing::info!("running Gate 2: Proof (resume)");
            event_bus.emit(EventKind::GateStarted {
                task_id: task.id.clone(),
                level: GateLevel::Proof,
            });
            let gate2 = run_gate(&GateLevel::Proof, repo_config, subsample, Some(task.id.0))?;
            gate_store.store(&task.id, &gate2)?;
            event_bus.emit(EventKind::GateFinished {
                task_id: task.id.clone(),
                level: GateLevel::Proof,
                passed: gate2.passed,
                duration_secs: gate2.duration_secs,
            });

            if !gate2.passed {
                emit_state_change(event_bus, &task, "reviewing", "gate2_failed");
                task.status = TaskStatus::Gate2Failed { report: gate2 };
                task.updated_at = Utc::now();
                task_store.update(&task)?;
                remove_checkpoint(&checkpoint_store, &task);
                return Ok(true);
            }

            // Save checkpoint after gate2
            {
                let cp_store = CheckpointStore::new(task_store.db());
                if let Ok(Some(mut cp)) = cp_store.get(&task.id) {
                    cp.advance_to_gate2(gate2.clone());
                    save_checkpoint(&cp_store, event_bus, &cp);
                }
            }

            Some(gate2)
        };

        // --- AwaitingApproval ---
        let diff_stats = git.diff_summary_for_branch(&branch).unwrap_or_default();

        // Trust boundary assessment for resumed pipeline
        let trust_assessment = if let Some(ref trust_config) = repo_config.trust {
            let changed_files: Vec<String> = diff_stats
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.trim().to_string())
                .collect();
            let assessment = trust_config.assess(&changed_files);
            if assessment.requires_human_review {
                tracing::warn!(
                    task_id = %task.id,
                    overall_risk = %assessment.overall_risk,
                    "HIGH-RISK files changed — auto-approval blocked"
                );
            }
            if assessment.triggers_security_checks {
                tracing::info!(task_id = %task.id, "running security checks for sensitive changes");
                if let Ok(sec_checks) = run_security_checks(repo_config) {
                    for check in &sec_checks {
                        if !check.passed {
                            tracing::warn!(check = %check.name, "security check failed (advisory)");
                        }
                    }
                }
            }
            Some(assessment)
        } else {
            None
        };

        let summary = CheckpointSummary {
            diff_summary: diff_stats,
            reviewer_output,
            gate1_report,
            gate2_report,
            trust_assessment,
        };
        emit_state_change(event_bus, &task, "reviewing", "awaiting_approval");
        task.status = TaskStatus::AwaitingApproval { summary };
        task.updated_at = Utc::now();
        task_store.update(&task)?;

        // Clean up checkpoint — task state now captures all needed data
        remove_checkpoint(&checkpoint_store, &task);

        tracing::info!(
            task_id = %task.id,
            "resumed task now awaiting approval — use `thrum task approve {}`",
            task.id.0
        );

        // Store successful approach as pattern memory
        {
            let criteria_summary = if task.acceptance_criteria.is_empty() {
                String::new()
            } else {
                format!(" (criteria: {})", task.acceptance_criteria.join(", "))
            };
            let mem = thrum_core::memory::MemoryEntry::new(
                task.id.clone(),
                task.repo.clone(),
                thrum_core::memory::MemoryCategory::Pattern {
                    pattern_name: "successful_implementation".into(),
                },
                format!(
                    "Task '{}' passed gates and reached approval (resumed){criteria_summary}",
                    task.title
                ),
            );
            let memory_store = thrum_db::memory_store::MemoryStore::new(task_store.db());
            let _ = memory_store.store(&mem);
        }

        Ok(true)
    }

    pub fn build_implementation_prompt(task: &Task, branch: &str) -> String {
        if let Some(ref spec) = task.spec {
            format!(
                "Implement the following specification on branch '{branch}':\n\n{}\n\n\
                 Follow the CLAUDE.md conventions for this repo exactly.",
                spec.to_markdown()
            )
        } else {
            format!(
                "Implement the following task on branch '{branch}':\n\n\
                 **Title**: {}\n\
                 **Description**: {}\n\
                 **Acceptance Criteria**:\n{}\n\n\
                 Follow the CLAUDE.md conventions for this repo exactly.",
                task.title,
                task.description,
                task.acceptance_criteria
                    .iter()
                    .map(|c| format!("- {c}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
    }

    /// Result of convergence analysis, carrying the strategy and prompt augmentation.
    struct ConvergenceAugmentation {
        strategy: thrum_core::convergence::RetryStrategy,
        prompt: String,
        repeated_count: u32,
        max_occurrence: u32,
    }

    impl ConvergenceAugmentation {
        fn normal() -> Self {
            Self {
                strategy: thrum_core::convergence::RetryStrategy::Normal,
                prompt: String::new(),
                repeated_count: 0,
                max_occurrence: 0,
            }
        }
    }

    /// Record failure signatures from a gate report into the convergence store.
    ///
    /// Called when a gate fails. Updates existing records (incrementing occurrence
    /// count) or creates new ones. This data is read during retry to detect
    /// convergence.
    fn record_convergence_failures(
        db: &redb::Database,
        task_id: &thrum_core::task::TaskId,
        report: &thrum_core::task::GateReport,
    ) {
        use thrum_core::convergence::{FailureRecord, FailureSignature};
        use thrum_db::convergence_store::ConvergenceStore;

        let store = ConvergenceStore::new(db);
        let signatures = FailureSignature::from_gate_report(report);

        for sig in signatures {
            // Find the stderr for this check
            let stderr = report
                .checks
                .iter()
                .find(|c| c.name == sig.check_name && !c.passed)
                .map(|c| c.stderr.chars().take(1000).collect::<String>())
                .unwrap_or_default();

            match store.get(task_id, &sig.error_hash) {
                Ok(Some(mut existing)) => {
                    existing.record_occurrence(stderr);
                    if let Err(e) = store.store(&existing) {
                        tracing::warn!(
                            task_id = %task_id,
                            error = %e,
                            "failed to update convergence record"
                        );
                    }
                }
                Ok(None) => {
                    let record = FailureRecord::new(task_id.clone(), sig, stderr);
                    if let Err(e) = store.store(&record) {
                        tracing::warn!(
                            task_id = %task_id,
                            error = %e,
                            "failed to store convergence record"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        task_id = %task_id,
                        error = %e,
                        "failed to query convergence store"
                    );
                }
            }
        }
    }

    /// Analyze convergence for a task and produce a strategy-specific prompt augmentation.
    ///
    /// Reads historical failure records from the convergence store, compares them
    /// against the new gate report, and determines the retry strategy. Also emits
    /// a convergence event when repeated failures are detected.
    fn analyze_convergence(
        db: &redb::Database,
        task_id: &thrum_core::task::TaskId,
        report: &thrum_core::task::GateReport,
        event_bus: &EventBus,
    ) -> ConvergenceAugmentation {
        use thrum_core::convergence::ConvergenceAnalysis;
        use thrum_db::convergence_store::ConvergenceStore;

        let store = ConvergenceStore::new(db);
        let existing_records = match store.get_for_task(task_id) {
            Ok(records) => records,
            Err(e) => {
                tracing::warn!(
                    task_id = %task_id,
                    error = %e,
                    "failed to read convergence history, falling back to normal retry"
                );
                return ConvergenceAugmentation::normal();
            }
        };

        let analysis = ConvergenceAnalysis::analyze(&existing_records, report);
        let max_occurrence = analysis
            .occurrence_counts
            .values()
            .copied()
            .max()
            .unwrap_or(1);

        if !analysis.repeated_signatures.is_empty() {
            tracing::info!(
                task_id = %task_id,
                strategy = analysis.strategy.label(),
                repeated_count = analysis.repeated_signatures.len(),
                max_occurrence,
                "convergence analysis complete"
            );

            event_bus.emit(EventKind::TaskConvergenceDetected {
                task_id: task_id.clone(),
                strategy: analysis.strategy.label().to_string(),
                repeated_count: max_occurrence,
            });
        }

        let prompt = analysis
            .strategy
            .prompt_augmentation(&analysis.repeated_signatures);

        ConvergenceAugmentation {
            strategy: analysis.strategy,
            prompt,
            repeated_count: analysis.repeated_signatures.len() as u32,
            max_occurrence,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn make_response(exit_code: Option<i32>, content: &str, timed_out: bool) -> AiResponse {
            AiResponse {
                content: content.to_string(),
                model: "test".into(),
                input_tokens: None,
                output_tokens: None,
                timed_out,
                exit_code,
                session_id: None,
            }
        }

        #[test]
        fn rate_limit_empty_output_with_error() {
            let r = make_response(Some(1), "", false);
            assert!(is_likely_rate_limited(&r));
        }

        #[test]
        fn rate_limit_short_output_with_error() {
            let r = make_response(Some(1), "Error occurred", false);
            assert!(is_likely_rate_limited(&r));
        }

        #[test]
        fn rate_limit_keyword_in_long_output() {
            let long = "x".repeat(300) + " You've hit your limit for today.";
            let r = make_response(Some(1), &long, false);
            assert!(is_likely_rate_limited(&r));
        }

        #[test]
        fn rate_limit_429_keyword() {
            let r = make_response(Some(1), "HTTP 429 Too Many Requests", false);
            assert!(is_likely_rate_limited(&r));
        }

        #[test]
        fn not_rate_limited_on_success() {
            let r = make_response(Some(0), "", false);
            assert!(!is_likely_rate_limited(&r));
        }

        #[test]
        fn not_rate_limited_on_timeout() {
            let r = make_response(Some(-1), "", true);
            assert!(!is_likely_rate_limited(&r));
        }

        #[test]
        fn not_rate_limited_long_real_output() {
            let long = "Implementation complete. ".repeat(50);
            let r = make_response(Some(1), &long, false);
            assert!(!is_likely_rate_limited(&r));
        }

        #[test]
        fn backoff_schedule() {
            assert_eq!(RETRY_BACKOFF_SECS[0], 0); // initial run (no backoff)
            assert_eq!(RETRY_BACKOFF_SECS[1], 30); // first retry
            assert_eq!(RETRY_BACKOFF_SECS[2], 120); // second retry
            assert_eq!(RETRY_BACKOFF_SECS[3], 300); // third+ retry
        }

        /// Verify the retry-count-to-backoff mapping used in retry_task_pipeline.
        ///
        /// retry_count has NOT been incremented when the backoff is computed,
        /// so (retry_count + 1) is the index. This ensures every retry gets
        /// at least the minimum delay (30s).
        #[test]
        fn backoff_index_maps_retry_count_correctly() {
            fn backoff_for_retry(retry_count: u32) -> u64 {
                let idx = (retry_count + 1).min(3) as usize;
                RETRY_BACKOFF_SECS[idx]
            }
            assert_eq!(backoff_for_retry(0), 30);
            assert_eq!(backoff_for_retry(1), 120);
            assert_eq!(backoff_for_retry(2), 300);
            assert_eq!(backoff_for_retry(9), 300);
        }

        // --- Rapid failure detection tests ---

        #[test]
        fn rapid_failure_fast_exit_with_error() {
            let r = make_response(Some(1), "Error", false);
            let elapsed = std::time::Duration::from_secs(5);
            assert!(is_rapid_failure(&r, &elapsed));
        }

        #[test]
        fn rapid_failure_not_triggered_on_slow_exit() {
            let r = make_response(Some(1), "Error", false);
            let elapsed = std::time::Duration::from_secs(60);
            assert!(!is_rapid_failure(&r, &elapsed));
        }

        #[test]
        fn rapid_failure_not_triggered_on_success() {
            let r = make_response(Some(0), "Done", false);
            let elapsed = std::time::Duration::from_secs(5);
            assert!(!is_rapid_failure(&r, &elapsed));
        }

        #[test]
        fn rapid_failure_not_triggered_on_timeout() {
            let r = make_response(Some(-1), "", true);
            let elapsed = std::time::Duration::from_secs(5);
            assert!(!is_rapid_failure(&r, &elapsed));
        }

        #[test]
        fn rapid_failure_boundary_at_threshold() {
            let r = make_response(Some(1), "Error", false);
            let at = std::time::Duration::from_secs(RAPID_FAILURE_THRESHOLD_SECS);
            assert!(!is_rapid_failure(&r, &at));
            let below = std::time::Duration::from_secs(RAPID_FAILURE_THRESHOLD_SECS - 1);
            assert!(is_rapid_failure(&r, &below));
        }
    }

    // --- RepoCooldownTracker tests (async) ---

    #[cfg(test)]
    mod cooldown_tests {
        use super::super::RepoCooldownTracker;

        #[tokio::test]
        async fn repo_cooldown_no_cooldown_initially() {
            let tracker = RepoCooldownTracker::new();
            assert!(tracker.check_cooldown("test-repo").await.is_none());
        }

        #[tokio::test]
        async fn repo_cooldown_active_after_failure() {
            let tracker = RepoCooldownTracker::new();
            tracker.record_failure("test-repo").await;
            let remaining = tracker.check_cooldown("test-repo").await;
            assert!(remaining.is_some());
            assert!(remaining.unwrap() > 0);
        }

        #[tokio::test]
        async fn repo_cooldown_cleared_on_success() {
            let tracker = RepoCooldownTracker::new();
            tracker.record_failure("test-repo").await;
            assert!(tracker.check_cooldown("test-repo").await.is_some());
            tracker.record_success("test-repo").await;
            assert!(tracker.check_cooldown("test-repo").await.is_none());
        }

        #[tokio::test]
        async fn repo_cooldown_independent_per_repo() {
            let tracker = RepoCooldownTracker::new();
            tracker.record_failure("repo-a").await;
            assert!(tracker.check_cooldown("repo-a").await.is_some());
            assert!(tracker.check_cooldown("repo-b").await.is_none());
        }

        #[tokio::test]
        async fn repo_cooldown_consecutive_failures_scale() {
            let tracker = RepoCooldownTracker::new();

            tracker.record_failure("test-repo").await;
            let r1 = tracker.check_cooldown("test-repo").await.unwrap();

            tracker.record_failure("test-repo").await;
            let r2 = tracker.check_cooldown("test-repo").await.unwrap();

            tracker.record_failure("test-repo").await;
            let r3 = tracker.check_cooldown("test-repo").await.unwrap();

            // 4th failure: clamped to 3 * base (not 4 * base)
            tracker.record_failure("test-repo").await;
            let r4 = tracker.check_cooldown("test-repo").await.unwrap();

            assert!(r1 <= r2, "r1={r1} should be <= r2={r2}");
            assert!(r2 <= r3, "r2={r2} should be <= r3={r3}");
            assert!(
                (r3 as i64 - r4 as i64).unsigned_abs() <= 1,
                "r3={r3} should be approx r4={r4} (clamped at 3)"
            );
        }
    }

    #[cfg(test)]
    mod spec_tests {
        use super::build_implementation_prompt;

        /// Planner produces a Spec stored in task metadata.
        #[test]
        fn planner_task_with_spec_stores_spec_on_task() {
            use thrum_core::spec::{DesignSpec, Priority, Spec, SpecRequirement};
            use thrum_core::task::{RepoName, Task};

            let spec = Spec {
                title: "Add feature X".into(),
                context: "Business requirement".into(),
                requirements: vec![SpecRequirement {
                    id: "REQ-001".into(),
                    description: "Feature X must work".into(),
                    rationale: "Customer request".into(),
                    priority: Priority::P1,
                    safety_relevance: None,
                }],
                design: DesignSpec {
                    approach: "Modify module Y".into(),
                    affected_files: vec!["src/y.rs".into()],
                    ..Default::default()
                },
                acceptance_criteria: vec!["Feature X works (TEST)".into()],
                proof_obligations: Vec::new(),
                test_plan: Vec::new(),
            };

            let mut task = Task::new(RepoName::new("test"), "Add X".into(), "desc".into());
            task.spec = Some(spec.clone());
            task.acceptance_criteria = spec.tagged_acceptance_criteria();

            assert!(task.spec.is_some());
            assert_eq!(task.spec.as_ref().unwrap().title, "Add feature X");
            assert!(!task.acceptance_criteria.is_empty());
        }

        /// Spec requirements feed into traceability chain.
        #[test]
        fn spec_requirements_provide_traceability_ids() {
            use thrum_core::spec::{Priority, Spec, SpecRequirement};

            let spec = Spec {
                requirements: vec![
                    SpecRequirement {
                        id: "REQ-FEAT-001".into(),
                        description: "First requirement".into(),
                        rationale: String::new(),
                        priority: Priority::P1,
                        safety_relevance: None,
                    },
                    SpecRequirement {
                        id: "REQ-FEAT-002".into(),
                        description: "Second requirement".into(),
                        rationale: String::new(),
                        priority: Priority::P2,
                        safety_relevance: None,
                    },
                ],
                ..Default::default()
            };

            let ids = spec.requirement_ids();
            assert_eq!(ids, vec!["REQ-FEAT-001", "REQ-FEAT-002"]);
        }

        /// Proof obligations configure Gate 2 checks.
        #[test]
        fn spec_proof_obligations_checked_at_gate2() {
            use thrum_core::spec::{ProofObligation, Spec};

            let spec = Spec {
                proof_obligations: vec![
                    ProofObligation {
                        property: "Memory safety".into(),
                        prover: "Z3".into(),
                        proof_file: Some("proofs/safety.z3".into()),
                    },
                    ProofObligation {
                        property: "Type soundness".into(),
                        prover: "Rocq".into(),
                        proof_file: Some("proofs/types.v".into()),
                    },
                ],
                ..Default::default()
            };

            // Proof obligations should drive Gate 2 checks
            assert_eq!(spec.proof_obligations.len(), 2);
            assert_eq!(spec.proof_obligations[0].prover, "Z3");
            assert_eq!(spec.proof_obligations[1].prover, "Rocq");
        }

        /// Implementer receives spec as Markdown context.
        #[test]
        fn implementer_gets_spec_markdown() {
            use thrum_core::spec::{DesignSpec, Priority, Spec, SpecRequirement};
            use thrum_core::task::{RepoName, Task};

            let spec = Spec {
                title: "Implement feature".into(),
                context: "Technical context".into(),
                requirements: vec![SpecRequirement {
                    id: "REQ-001".into(),
                    description: "Must implement".into(),
                    rationale: String::new(),
                    priority: Priority::P1,
                    safety_relevance: None,
                }],
                design: DesignSpec {
                    approach: "Add module".into(),
                    affected_files: vec!["src/new.rs".into()],
                    ..Default::default()
                },
                acceptance_criteria: vec!["Works (TEST)".into()],
                proof_obligations: Vec::new(),
                test_plan: Vec::new(),
            };

            let mut task = Task::new(RepoName::new("test"), "Add feature".into(), "desc".into());
            task.spec = Some(spec);

            let prompt = build_implementation_prompt(&task, "auto/TASK-0001/test/add-feature");
            // When spec exists, the prompt uses spec.to_markdown()
            assert!(prompt.contains("# Implement feature"));
            assert!(prompt.contains("REQ-001"));
            assert!(prompt.contains("src/new.rs"));
        }

        /// Gate checks verify implementation matches spec.
        #[test]
        fn gate_checks_verify_spec_compliance() {
            use thrum_core::gate::run_spec_compliance_check;
            use thrum_core::spec::{ComplianceSeverity, DesignSpec, ProofObligation, Spec};

            let spec = Spec {
                design: DesignSpec {
                    affected_files: vec!["src/lib.rs".into(), "src/extra.rs".into()],
                    ..Default::default()
                },
                proof_obligations: vec![ProofObligation {
                    property: "safety".into(),
                    prover: "Z3".into(),
                    proof_file: Some("proofs/safety.z3".into()),
                }],
                ..Default::default()
            };

            let changed = vec!["src/lib.rs".into()];
            let result = run_spec_compliance_check(
                &spec,
                &changed,
                std::path::Path::new("/nonexistent-test-root"),
            );

            // Should fail because proof file doesn't exist (Error severity)
            assert!(!result.passed);
            assert!(result.stdout.contains("safety.z3"));

            // Separate test: only affected_files mismatch (Warning severity)
            let spec_no_proofs = Spec {
                design: DesignSpec {
                    affected_files: vec!["src/missing.rs".into()],
                    ..Default::default()
                },
                ..Default::default()
            };
            let issues = spec_no_proofs
                .verify_implementation(&["src/lib.rs".into()], std::path::Path::new("/tmp"));
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].severity, ComplianceSeverity::Warning);
        }

        /// Planner task JSON with embedded spec deserializes correctly.
        ///
        /// This validates the actual JSON deserialization path used by the planner
        /// when it produces a spec as part of its output.
        #[test]
        fn planner_task_json_with_spec_deserializes() {
            use thrum_core::spec::Spec;
            use thrum_core::task::{RepoName, Task};

            // Simulate the JSON the planner agent would produce
            let planner_json = r#"[{
                "repo": "loom",
                "title": "Add safety check",
                "description": "Implement safety verification",
                "acceptance_criteria": ["Safety check works (TEST)"],
                "requirement_id": "REQ-SAFETY-001",
                "spec": {
                    "title": "Safety check implementation",
                    "context": "Required for ASIL compliance",
                    "requirements": [{
                        "id": "REQ-SAFETY-001",
                        "description": "Safety verification must pass",
                        "rationale": "ISO 26262 compliance",
                        "priority": "P0",
                        "safety_relevance": "ASIL B"
                    }],
                    "design": {
                        "approach": "Add runtime checks",
                        "affected_files": ["src/safety.rs", "src/lib.rs"],
                        "interfaces": ["fn verify_safety() -> Result<()>"],
                        "constraints": ["Must not add > 1ms latency"]
                    },
                    "acceptance_criteria": [
                        "Safety check passes (TEST)",
                        "No performance regression (BENCH)"
                    ],
                    "proof_obligations": [{
                        "property": "Safety invariant holds",
                        "prover": "Z3",
                        "proof_file": "proofs/safety.z3"
                    }],
                    "test_plan": ["Test edge cases with malformed input"]
                }
            }]"#;

            // This is the exact deserialization path used in invoke_planner()
            #[derive(serde::Deserialize)]
            #[allow(dead_code)]
            struct PlannerTask {
                repo: String,
                title: String,
                #[serde(default)]
                description: String,
                #[serde(default)]
                acceptance_criteria: Vec<String>,
                #[serde(default)]
                requirement_id: Option<String>,
                #[serde(default)]
                spec: Option<Spec>,
            }

            let tasks: Vec<PlannerTask> = serde_json::from_str(planner_json).unwrap();
            assert_eq!(tasks.len(), 1);

            let pt = &tasks[0];
            assert_eq!(pt.repo, "loom");
            assert!(pt.spec.is_some());

            let spec = pt.spec.as_ref().unwrap();
            assert_eq!(spec.title, "Safety check implementation");
            assert_eq!(spec.requirements.len(), 1);
            assert_eq!(spec.requirements[0].id, "REQ-SAFETY-001");
            assert_eq!(spec.requirements[0].safety_relevance, Some("ASIL B".into()));
            assert_eq!(spec.design.affected_files.len(), 2);
            assert_eq!(spec.proof_obligations.len(), 1);
            assert_eq!(spec.proof_obligations[0].prover, "Z3");

            // Simulate what invoke_planner does: create task and store spec
            let mut task = Task::new(
                RepoName::new(&pt.repo),
                pt.title.clone(),
                pt.description.clone(),
            );
            task.requirement_id = pt.requirement_id.clone();

            if let Some(ref spec) = pt.spec {
                task.acceptance_criteria = spec.tagged_acceptance_criteria();
                if task.requirement_id.is_none() {
                    task.requirement_id = spec.requirements.first().map(|r| r.id.clone());
                }
                task.spec = Some(spec.clone());
            }

            assert!(task.spec.is_some());
            assert_eq!(task.requirement_id, Some("REQ-SAFETY-001".into()));
            assert!(!task.acceptance_criteria.is_empty());
        }

        /// Spec requirement IDs feed into separate trace records per requirement.
        #[test]
        fn spec_requirements_emit_separate_trace_records() {
            use thrum_core::spec::{Priority, Spec, SpecRequirement};
            use thrum_core::traceability::{TraceArtifact, TraceRecord, TraceabilityMatrix};

            let spec = Spec {
                requirements: vec![
                    SpecRequirement {
                        id: "REQ-A".into(),
                        description: "Requirement A".into(),
                        rationale: "Reason A".into(),
                        priority: Priority::P0,
                        safety_relevance: None,
                    },
                    SpecRequirement {
                        id: "REQ-B".into(),
                        description: "Requirement B".into(),
                        rationale: "Reason B".into(),
                        priority: Priority::P1,
                        safety_relevance: Some("ASIL D".into()),
                    },
                ],
                ..Default::default()
            };

            // Simulate what run_task_pipeline does: emit trace records per requirement
            let mut records = Vec::new();
            for req in &spec.requirements {
                records.push(TraceRecord {
                    id: records.len() as i64 + 1,
                    task_id: 42,
                    requirement_id: req.id.clone(),
                    artifact: TraceArtifact::Requirement {
                        title: req.description.clone(),
                        description: req.rationale.clone(),
                    },
                    created_at: chrono::Utc::now(),
                });
            }

            // Verify that the traceability matrix has entries for each requirement
            let matrix = TraceabilityMatrix::from_records(&records);
            assert_eq!(matrix.entries.len(), 2);

            let req_a = matrix
                .entries
                .iter()
                .find(|e| e.requirement_id == "REQ-A")
                .unwrap();
            assert!(req_a.design.is_none()); // no design yet

            let req_b = matrix
                .entries
                .iter()
                .find(|e| e.requirement_id == "REQ-B")
                .unwrap();
            assert!(req_b.design.is_none());

            // CSV export should list both requirement IDs
            let csv = matrix.to_csv();
            assert!(csv.contains("REQ-A"));
            assert!(csv.contains("REQ-B"));
        }

        /// Spec proof obligations are checked via run_spec_proof_checks.
        #[test]
        fn run_spec_proof_checks_with_obligations() {
            use thrum_core::gate::run_spec_proof_checks;
            use thrum_core::repo::RepoConfig;
            use thrum_core::spec::{ProofObligation, Spec};
            use thrum_core::task::RepoName;

            let tmp = std::env::temp_dir().join("thrum-proof-test");
            let _ = std::fs::create_dir_all(&tmp);

            // Create a proof file to satisfy one obligation
            let proof_path = tmp.join("existing.z3");
            std::fs::write(&proof_path, "(check-sat)").unwrap();

            let spec = Spec {
                proof_obligations: vec![
                    ProofObligation {
                        property: "Existing proof".into(),
                        prover: "Z3".into(),
                        proof_file: Some("existing.z3".into()),
                    },
                    ProofObligation {
                        property: "Missing proof".into(),
                        prover: "Rocq".into(),
                        proof_file: Some("missing.v".into()),
                    },
                ],
                ..Default::default()
            };

            let repo = RepoConfig {
                name: RepoName::new("test"),
                path: tmp.clone(),
                build_cmd: "true".into(),
                test_cmd: "true".into(),
                fmt_cmd: "true".into(),
                lint_cmd: "true".into(),
                verify_cmd: None, // no verify_cmd, so falls back to file existence check
                proofs_cmd: None,
                claude_md: None,
                safety_target: None,
                ci: None,
                checks: thrum_core::repo::default_checks(),
                mutants: None,
                trust: None,
            };

            let checks = run_spec_proof_checks(&spec, &repo).unwrap();

            // Should produce checks for both obligations
            assert_eq!(checks.len(), 2);

            // Existing proof file should pass
            let z3_check = checks.iter().find(|c| c.name.contains("z3")).unwrap();
            assert!(z3_check.passed, "Z3 proof file exists and should pass");

            // Missing proof file should fail
            let rocq_check = checks.iter().find(|c| c.name.contains("rocq")).unwrap();
            assert!(
                !rocq_check.passed,
                "Rocq proof file missing and should fail"
            );

            // Cleanup
            let _ = std::fs::remove_dir_all(&tmp);
        }

        /// Spec acceptance_criteria become tagged criteria on the task.
        #[test]
        fn spec_acceptance_criteria_become_tagged() {
            use thrum_core::spec::Spec;
            use thrum_core::task::{RepoName, Task};
            use thrum_core::verification;

            let spec = Spec {
                title: "Tagged criteria test".into(),
                acceptance_criteria: vec![
                    "Tests pass (TEST)".into(),
                    "Dashboard shows results (BROWSER)".into(),
                    "Lint clean (LINT)".into(),
                ],
                ..Default::default()
            };

            let mut task = Task::new(RepoName::new("test"), "Test".into(), "desc".into());
            task.acceptance_criteria = spec.tagged_acceptance_criteria();
            let audit = verification::audit_criteria(&task.acceptance_criteria);
            task.tagged_criteria = audit.tagged_criteria;

            assert_eq!(task.tagged_criteria.len(), 3);
            // Each criterion should have a tag
            for tc in &task.tagged_criteria {
                assert!(
                    !tc.tag.as_tag_str().is_empty(),
                    "criterion '{}' should have a tag",
                    tc.description
                );
            }
        }
    }
}
