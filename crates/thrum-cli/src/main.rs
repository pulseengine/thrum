mod watch;

use anyhow::{Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand};
use redb::ReadableTable;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thrum_core::budget::BudgetTracker;
use thrum_core::consistency::check_consistency;
use thrum_core::gate::{run_gate, run_integration_gate};
use thrum_core::repo::ReposConfig;
use thrum_core::spec::Spec;
use thrum_core::sphinx_needs::{NeedsJson, trace_record_to_needs};
use thrum_core::task::{GateLevel, RepoName, Task, TaskId, TaskStatus};
use thrum_core::telemetry::{TelemetryConfig, TraceFilter, TraceReader, init_telemetry};
use thrum_db::budget_store::BudgetStore;
use thrum_db::gate_store::GateStore;
use thrum_db::meta_store::MetaStore;
use thrum_db::task_store::TaskStore;
use thrum_db::trace_store::TraceStore;
use thrum_runner::backend::{AiRequest, BackendRegistry};
use thrum_runner::claude::{ClaudeCliBackend, load_agent_prompt};
use thrum_runner::parallel::{EngineConfig, PipelineContext};
use tokio_util::sync::CancellationToken;

/// Build version string including git commit and dirty state.
fn long_version() -> &'static str {
    const VERSION: &str = env!("CARGO_PKG_VERSION");
    const COMMIT: &str = env!("THRUM_GIT_COMMIT");
    const BRANCH: &str = env!("THRUM_GIT_BRANCH");
    const DIRTY: &str = env!("THRUM_GIT_DIRTY");
    const BUILD_TIME: &str = env!("THRUM_BUILD_TIME");

    // Use a static OnceLock to build the string once
    use std::sync::OnceLock;
    static VERSION_STRING: OnceLock<String> = OnceLock::new();
    VERSION_STRING.get_or_init(|| {
        if DIRTY == "clean" {
            format!("{VERSION} ({COMMIT} {BRANCH}) built {BUILD_TIME}")
        } else {
            format!("{VERSION} ({COMMIT} {BRANCH} {DIRTY}) built {BUILD_TIME}")
        }
    })
}

#[derive(Parser)]
#[command(
    name = "thrum",
    about = "Autonomous AI-driven development orchestrator",
    long_version = long_version(),
)]
struct Cli {
    /// Path to the database file.
    #[arg(long, default_value = "thrum.redb")]
    db: PathBuf,

    /// Path to repos.toml configuration.
    #[arg(long, default_value = "configs/repos.toml")]
    config: PathBuf,

    /// Path to pipeline.toml configuration (backends, roles, sandbox, gates).
    #[arg(long, default_value = "configs/pipeline.toml")]
    pipeline: PathBuf,

    /// Path to agent prompts directory.
    #[arg(long, default_value = "agents")]
    agents_dir: PathBuf,

    /// Directory for trace file storage.
    #[arg(long, default_value = "traces")]
    trace_dir: PathBuf,

    /// OTLP endpoint for OpenTelemetry export (e.g., "http://localhost:4317").
    #[arg(long)]
    otlp_endpoint: Option<String>,

    /// Output JSON-structured logs to console.
    #[arg(long)]
    json_logs: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the autonomous development loop.
    Run {
        /// Only process tasks for this repo.
        #[arg(long)]
        repo: Option<String>,
        /// Run one task then stop.
        #[arg(long)]
        once: bool,
        /// Number of parallel agents (default: 1 = sequential).
        #[arg(long, default_value = "1")]
        agents: usize,
        /// Also start the A2A/HTTP API server alongside the engine.
        #[arg(long)]
        serve: bool,
        /// Bind address for the API server (requires --serve).
        #[arg(long, default_value = "127.0.0.1:3000")]
        bind: String,
        /// Resume tasks from their last checkpoint instead of starting over.
        /// When set, the engine detects existing checkpoints and skips
        /// already-completed gates for in-progress tasks.
        #[arg(long)]
        resume: bool,
    },
    /// Manage tasks in the queue.
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Show dashboard: tasks, consistency, budget.
    Status,
    /// Run cross-repo consistency checker.
    Check,
    /// Export traceability data.
    Trace {
        #[command(subcommand)]
        action: TraceAction,
    },
    /// View locally stored OpenTelemetry traces.
    Traces {
        #[command(subcommand)]
        action: TracesAction,
    },
    /// Show tool safety classification (TCL, ASIL, SOUP).
    Safety,
    /// Build release artifacts.
    Release {
        /// Dry run (don't actually create release).
        #[arg(long)]
        dry_run: bool,
        /// Git tag for the release.
        #[arg(long)]
        tag: Option<String>,
    },
    /// Start the HTTP API server.
    Serve {
        /// Bind address.
        #[arg(long, default_value = "127.0.0.1:3000")]
        bind: String,
    },
    /// Show changelog since last release tag.
    Changelog,
    /// Inspect and manage agent memory entries.
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Live TUI dashboard showing agent activity.
    Watch,
    /// Inspect and manage harness improvement loop.
    Harness {
        #[command(subcommand)]
        action: HarnessAction,
    },
}

#[derive(Subcommand)]
enum TracesAction {
    /// List recent trace events.
    List {
        #[arg(long, default_value = "50")]
        limit: usize,
        #[arg(long)]
        level: Option<String>,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        filter: Option<String>,
    },
    /// Show summary of stored trace files.
    Summary,
    /// Show full JSON of recent events (for piping to jq, etc.).
    Dump {
        #[arg(long, default_value = "100")]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum TraceAction {
    /// Export traceability as sphinx-needs JSON (needs.json).
    Export {
        #[arg(long, default_value = "docs/needs.json")]
        output: PathBuf,
        #[arg(long, default_value = "0.1.0")]
        version: String,
    },
    /// Generate RST traceability page for a tool.
    Rst {
        tool: String,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Show traceability gaps (requirements without tests/proofs).
    Gaps,
}

#[derive(Subcommand)]
enum MemoryAction {
    /// List memory entries, optionally filtered by repo or category.
    List {
        #[arg(long)]
        repo: Option<String>,
        /// Filter by category: error, pattern, decision, context.
        #[arg(long)]
        category: Option<String>,
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// Show a single memory entry by ID.
    Show { id: String },
    /// Manually trigger decay and pruning of stale entries.
    Decay {
        /// Half-life in hours (default: 72).
        #[arg(long, default_value = "72.0")]
        half_life: f64,
        /// Minimum relevance score; entries below this are pruned.
        #[arg(long, default_value = "0.05")]
        prune_threshold: f64,
    },
    /// Clear all memory entries for a repo (or all repos).
    Clear {
        #[arg(long)]
        repo: Option<String>,
    },
}

#[derive(Subcommand)]
enum HarnessAction {
    /// List harness gaps (unresolved by default).
    Gaps {
        /// Show all gaps including resolved ones.
        #[arg(long)]
        all: bool,
        /// Filter by repo.
        #[arg(long)]
        repo: Option<String>,
    },
    /// Show harness effectiveness metrics.
    Metrics,
    /// Show a specific harness gap by ID.
    Show { id: String },
    /// Record a harness gap manually.
    AddGap {
        /// Description of what's missing.
        #[arg(long)]
        description: String,
        /// Suggested check to add.
        #[arg(long)]
        check: String,
        /// Repo this applies to (optional).
        #[arg(long)]
        repo: Option<String>,
    },
    /// Resolve a harness gap (mark as fixed).
    Resolve { id: String },
    /// Create a task to fix a harness gap.
    CreateTask {
        /// Harness gap ID.
        id: String,
        /// Repo to create the task in.
        #[arg(long)]
        repo: String,
    },
    /// Run harness self-test (verify gates catch known-bad mutations).
    SelfTest {
        /// Repo to test against.
        #[arg(long)]
        repo: String,
    },
    /// Show the latest self-test results.
    SelfTestResults,
}

#[derive(Subcommand)]
enum TaskAction {
    /// Add a new task to the queue.
    Add {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        desc: String,
        #[arg(long)]
        requirement_id: Option<String>,
        /// Path to a TOML spec file for structured SDD.
        #[arg(long)]
        spec: Option<PathBuf>,
    },
    /// List all tasks.
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        repo: Option<String>,
    },
    /// Approve a task awaiting checkpoint review.
    Approve { id: i64 },
    /// Reject a task with feedback.
    ///
    /// Use --gap-check to describe what check would have caught the issue.
    /// This records a harness gap for systematic improvement.
    Reject {
        id: i64,
        #[arg(long)]
        feedback: String,
        /// What check would have caught this? Records a harness gap.
        #[arg(long)]
        gap_check: Option<String>,
    },
    /// Show detailed info about a task.
    Show { id: i64 },
    /// Force-set a task's status (for operational recovery).
    SetStatus {
        id: i64,
        #[arg(long)]
        status: String,
    },
    /// Show checkpoint info for a task (if any).
    Checkpoint { id: i64 },
    /// Show stored session ID for a task (used for session continuation on retries).
    Session { id: i64 },
    /// Export the full agent conversation transcript for a task.
    ///
    /// Calls the agent CLI's export command (e.g., `claude export`) using the
    /// stored session ID. Output is saved in the traces/ directory alongside
    /// OTEL trace files.
    Export {
        id: i64,
        /// Output format: "markdown" (default) or "html".
        #[arg(long, default_value = "markdown")]
        format: String,
        /// Override the output path (default: traces/export-TASK-XXXX-{timestamp}.{ext}).
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// View or set a task's structured specification (SDD).
    ///
    /// Without --set, prints the current spec as Markdown (or TOML with --toml).
    /// With --set, loads a TOML spec file and stores it on the task.
    Spec {
        id: i64,
        /// Path to a TOML spec file to set on the task.
        #[arg(long)]
        set: Option<PathBuf>,
        /// Output as TOML instead of Markdown.
        #[arg(long)]
        toml: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Initialize telemetry (OTel + local file traces)
    let telemetry_config = TelemetryConfig {
        service_name: "thrum".into(),
        otlp_endpoint: cli.otlp_endpoint.clone(),
        json_logs: cli.json_logs,
        log_filter: "thrum=info".into(),
        trace_dir: Some(cli.trace_dir.clone()),
    };
    let _telemetry_guard = init_telemetry(&telemetry_config)?;

    // Open database lazily — only commands that need a persistent handle open it.
    // This avoids holding the redb exclusive file lock during `serve` or `check`,
    // which don't need it and would block other CLI commands.
    let open_db = || thrum_db::open_db(&cli.db);

    match cli.command {
        Commands::Run {
            repo,
            once,
            agents,
            serve,
            bind,
            resume,
        } => {
            let repo_filter = repo.map(RepoName::new);
            let repos_config = ReposConfig::load(&cli.config)?;
            // Use parallel path when multiple agents OR when --serve is requested
            // (serve needs Arc<Database> + shared EventBus which only the parallel path provides)
            if (agents > 1 && !once) || serve {
                cmd_run_parallel(
                    &cli.db,
                    repos_config,
                    &cli.agents_dir,
                    &cli.pipeline,
                    repo_filter,
                    agents.max(1),
                    serve,
                    &bind,
                    &cli.trace_dir,
                    cli.config.clone(),
                )
                .await
            } else {
                let db = open_db()?;
                cmd_run(
                    &db,
                    &repos_config,
                    &cli.agents_dir,
                    &cli.pipeline,
                    repo_filter,
                    once,
                    resume,
                )
                .await
            }
        }
        Commands::Task { action } => {
            let db = open_db()?;
            cmd_task(&db, action, &cli.trace_dir)
        }
        Commands::Memory { action } => {
            let db = open_db()?;
            cmd_memory(&db, action)
        }
        Commands::Trace { action } => {
            let db = open_db()?;
            cmd_trace(&db, action)
        }
        Commands::Traces { action } => cmd_traces(&cli.trace_dir, action),
        Commands::Safety => cmd_safety(),
        Commands::Status => {
            let db = open_db()?;
            cmd_status(&db, &cli.config)
        }
        Commands::Check => cmd_check(&cli.config),
        Commands::Release { dry_run, tag } => {
            let db = open_db()?;
            let repos_config = ReposConfig::load(&cli.config)?;
            cmd_release(dry_run, tag, &repos_config, &db).await
        }
        Commands::Serve { bind } => {
            let state = std::sync::Arc::new(thrum_api::ApiState::new(
                &cli.db,
                cli.trace_dir.clone(),
                Some(cli.config.clone()),
            )?);
            thrum_api::serve(state, &bind).await
        }
        Commands::Harness { action } => {
            let db = open_db()?;
            cmd_harness(&db, action)
        }
        Commands::Changelog => {
            cmd_changelog();
            Ok(())
        }
        Commands::Watch => {
            let db = open_db()?;
            let repos_config = ReposConfig::load(&cli.config)?;
            let pipeline = PipelineConfig::load(&cli.pipeline)?;
            let registry = build_registry(&pipeline, None)?;

            let roles_config = if pipeline.roles.is_empty() {
                thrum_core::role::RolesConfig::default()
            } else {
                thrum_core::role::RolesConfig {
                    roles: pipeline.roles,
                }
            };

            let budget_tracker = {
                let budget_store = BudgetStore::new(&db);
                match budget_store.load()? {
                    Some(mut existing) => {
                        existing.ceiling_usd = pipeline.budget.ceiling_usd;
                        existing
                    }
                    None => BudgetTracker::new(pipeline.budget.ceiling_usd),
                }
            };
            let budget = Arc::new(tokio::sync::Mutex::new(budget_tracker));

            let shared_db = Arc::new(db);
            let event_bus = thrum_runner::event_bus::EventBus::new();
            let conflict_policy = thrum_core::coordination::ConflictPolicy::default();
            let coordination = thrum_runner::coordination_hub::CoordinationHub::new(
                event_bus.clone(),
                conflict_policy,
            );

            let ctx = Arc::new(PipelineContext {
                db: shared_db,
                repos_config: Arc::new(repos_config),
                agents_dir: cli.agents_dir.clone(),
                registry: Arc::new(registry),
                session_budget_usd: None,
                budget,
                roles: Some(Arc::new(roles_config)),
                sandbox_config: pipeline.sandbox,
                event_bus,
                integration_steps: pipeline
                    .gates
                    .integration
                    .as_ref()
                    .map(|g| g.steps.clone())
                    .unwrap_or_default(),
                subsample: pipeline.subsample,
                worktrees_dir: pipeline.engine.worktrees_dir,
                coordination,
                conflict_policy,
                process_tracker: thrum_runner::shutdown::ProcessTracker::new(),
                repo_cooldowns: thrum_runner::parallel::RepoCooldownTracker::new(),
            });

            watch::run_watch_tui(ctx).await
        }
    }
}

// ─── Changelog ──────────────────────────────────────────────────────────

fn cmd_changelog() {
    let last_tag: &str = env!("THRUM_LAST_TAG");
    let changelog: &str = include_str!(concat!(env!("OUT_DIR"), "/changelog.txt"));
    let commit: &str = env!("THRUM_GIT_COMMIT");

    if last_tag.is_empty() || last_tag == "unknown" {
        println!("No release tags found. Recent commits:");
    } else {
        println!("Changes since {last_tag} (current: {commit}):");
    }
    println!();
    if changelog.is_empty() {
        println!("  (no changes)");
    } else {
        for line in changelog.lines() {
            println!("  {line}");
        }
    }
}

// ─── Pipeline Config ─────────────────────────────────────────────────────

/// Unified pipeline configuration loaded from pipeline.toml.
///
/// All sections are optional — the engine falls back to sensible defaults
/// when a section is absent.
#[derive(serde::Deserialize, Default)]
struct PipelineConfig {
    /// Registered AI backends (coding agents + chat APIs).
    #[serde(default)]
    backends: Vec<thrum_core::role::BackendConfig>,
    /// Role definitions keyed by role name.
    #[serde(default)]
    roles: HashMap<String, thrum_core::role::AgentRole>,
    /// Sandbox configuration for agent isolation.
    #[serde(default)]
    sandbox: Option<thrum_runner::sandbox::SandboxConfig>,
    /// Gate configurations (integration steps, etc.).
    #[serde(default)]
    gates: GatesConfig,
    /// Budget configuration for AI spending limits.
    #[serde(default)]
    budget: BudgetConfig,
    /// Test subsampling: run a fraction of tests at Gate 1 for speed.
    #[serde(default)]
    subsample: Option<thrum_core::subsample::SubsampleConfig>,
    /// Engine concurrency settings.
    #[serde(default)]
    engine: EngineToml,
}

/// Engine concurrency settings from `[engine]` section in pipeline.toml.
#[derive(serde::Deserialize)]
struct EngineToml {
    /// Maximum concurrent agents working on the same repo.
    ///
    /// When > 1, each agent gets an isolated git worktree so that multiple
    /// agents can work concurrently without index conflicts.
    #[serde(default = "default_per_repo_limit")]
    per_repo_limit: usize,
    /// Base directory for git worktrees.
    #[serde(default = "default_worktrees_dir")]
    worktrees_dir: PathBuf,
}

fn default_per_repo_limit() -> usize {
    1
}

fn default_worktrees_dir() -> PathBuf {
    PathBuf::from("worktrees")
}

impl Default for EngineToml {
    fn default() -> Self {
        Self {
            per_repo_limit: default_per_repo_limit(),
            worktrees_dir: default_worktrees_dir(),
        }
    }
}

/// Budget configuration from [budget] section in pipeline.toml.
#[derive(serde::Deserialize)]
struct BudgetConfig {
    /// Overall spending ceiling in USD.
    #[serde(default = "default_budget_ceiling")]
    ceiling_usd: f64,
}

fn default_budget_ceiling() -> f64 {
    1000.0
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            ceiling_usd: default_budget_ceiling(),
        }
    }
}

#[derive(serde::Deserialize, Default)]
struct GatesConfig {
    #[serde(default)]
    integration: Option<IntegrationGateToml>,
}

#[derive(serde::Deserialize, Default)]
struct IntegrationGateToml {
    #[serde(default)]
    steps: Vec<thrum_core::gate::IntegrationStep>,
}

impl PipelineConfig {
    /// Load from a TOML file. Returns defaults if the file doesn't exist.
    fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            tracing::info!(path = %path.display(), "pipeline config not found, using defaults");
            return Ok(Self::default());
        }
        let contents = std::fs::read_to_string(path).context(format!(
            "failed to read pipeline config: {}",
            path.display()
        ))?;
        let config: Self = toml::from_str(&contents).context(format!(
            "failed to parse pipeline config: {}",
            path.display()
        ))?;
        tracing::info!(
            backends = config.backends.len(),
            roles = config.roles.len(),
            sandbox = config.sandbox.is_some(),
            path = %path.display(),
            "loaded pipeline config"
        );
        Ok(config)
    }
}

// ─── Autonomous Loop ─────────────────────────────────────────────────────

/// Build a backend registry from pipeline config.
///
/// If `[[backends]]` are configured, uses config-driven registration.
/// Otherwise falls back to hardcoded defaults (Claude CLI + Anthropic API).
fn build_registry(
    pipeline: &PipelineConfig,
    process_tracker: Option<thrum_runner::shutdown::ProcessTracker>,
) -> Result<BackendRegistry> {
    let default_cwd = std::env::current_dir()?;

    let registry = if !pipeline.backends.is_empty() {
        // Config-driven: any coding agent can be plugged in via pipeline.toml
        thrum_runner::backend::build_registry_from_config_tracked(
            &pipeline.backends,
            &default_cwd,
            process_tracker,
        )?
    } else {
        // Fallback: hardcoded Claude + Anthropic API (backward compatible)
        let mut registry = BackendRegistry::new();
        let mut claude = ClaudeCliBackend::new(default_cwd);
        if let Some(tracker) = process_tracker {
            claude.process_tracker = Some(tracker);
        }
        registry.register(Box::new(claude));
        if let Ok(backend) =
            thrum_runner::anthropic::AnthropicApiBackend::from_env("claude-sonnet-4-5-20250929")
        {
            registry.register(Box::new(backend));
        }
        registry
    };

    tracing::info!(
        backends = ?registry.list().iter().map(|(n, c, m)| format!("{n} ({c:?}, {m})")).collect::<Vec<_>>(),
        "initialized backend registry"
    );

    Ok(registry)
}

/// Check all managed repos for advancement beyond what Thrum last saw.
///
/// Also checks if the Thrum binary itself has been upgraded since the last
/// run (different build commit) and shows the embedded changelog.
///
/// Logs warnings for repos that moved forward (e.g. manual commits, external merges)
/// and records the current HEAD so subsequent runs won't re-warn.
fn check_repos_advanced(db: &redb::Database, repos_config: &ReposConfig) {
    let meta = MetaStore::new(db);

    // Check if Thrum itself was upgraded
    const BUILD_COMMIT: &str = env!("THRUM_GIT_COMMIT");
    const CHANGELOG: &str = include_str!(concat!(env!("OUT_DIR"), "/changelog.txt"));
    const LAST_TAG: &str = env!("THRUM_LAST_TAG");
    match meta.check_repo_advanced("__thrum_build__", BUILD_COMMIT) {
        Ok(Some((old_build, _new_build))) => {
            tracing::info!(
                old_build = &old_build[..8.min(old_build.len())],
                new_build = BUILD_COMMIT,
                "Thrum binary upgraded — what's new since {LAST_TAG}:"
            );
            for line in CHANGELOG.lines().take(10) {
                tracing::info!("  {line}");
            }
            if let Err(e) = meta.record_commit("__thrum_build__", BUILD_COMMIT) {
                tracing::debug!(error = %e, "failed to record thrum build version");
            }
        }
        Ok(None) => {
            // First run or same build — record silently
            if let Err(e) = meta.record_commit("__thrum_build__", BUILD_COMMIT) {
                tracing::debug!(error = %e, "failed to record thrum build version");
            }
        }
        Err(e) => {
            tracing::debug!(error = %e, "failed to check thrum build version");
        }
    }
    for repo_cfg in &repos_config.repo {
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo_cfg.path)
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
                } else {
                    None
                }
            });

        let Some(current_sha) = head else {
            tracing::debug!(repo = %repo_cfg.name, "could not determine HEAD, skipping advancement check");
            continue;
        };

        match meta.check_repo_advanced(&repo_cfg.name.to_string(), &current_sha) {
            Ok(Some((old, new))) => {
                // Show how many commits happened since last seen
                let count = std::process::Command::new("git")
                    .args(["rev-list", "--count", &format!("{old}..{new}")])
                    .current_dir(&repo_cfg.path)
                    .output()
                    .ok()
                    .and_then(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .trim()
                            .parse::<u32>()
                            .ok()
                    })
                    .unwrap_or(0);

                tracing::warn!(
                    repo = %repo_cfg.name,
                    old_commit = &old[..8.min(old.len())],
                    new_commit = &new[..8.min(new.len())],
                    commits_ahead = count,
                    "repo has advanced since last Thrum run — review changes with: git log {}..{}",
                    &old[..8.min(old.len())],
                    &new[..8.min(new.len())],
                );
                // Record the new commit so we don't re-warn next run
                if let Err(e) = meta.record_commit(&repo_cfg.name.to_string(), &current_sha) {
                    tracing::debug!(error = %e, "failed to record commit after advancement");
                }
            }
            Ok(None) => {
                // First run or same commit — record it silently
                if let Err(e) = meta.record_commit(&repo_cfg.name.to_string(), &current_sha) {
                    tracing::debug!(error = %e, "failed to record commit");
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, repo = %repo_cfg.name, "failed to check repo advancement");
            }
        }
    }
}

/// Parallel execution path: dispatches multiple agents via the parallel engine.
///
/// Re-opens the DB as Arc<Database> because the parallel engine needs owned
/// shared access across spawned tasks (redb serializes writers internally).
#[allow(clippy::too_many_arguments)]
async fn cmd_run_parallel(
    db_path: &Path,
    repos_config: ReposConfig,
    agents_dir: &Path,
    pipeline_config: &Path,
    repo_filter: Option<RepoName>,
    max_agents: usize,
    serve: bool,
    bind: &str,
    trace_dir: &Path,
    config_path: PathBuf,
) -> Result<()> {
    let pipeline = PipelineConfig::load(pipeline_config)?;

    // Create the process tracker for graceful shutdown of agent subprocesses.
    let process_tracker = thrum_runner::shutdown::ProcessTracker::new();
    let registry = build_registry(&pipeline, Some(process_tracker.clone()))?;
    let shared_db = Arc::new(thrum_db::open_db(db_path)?);

    // Check if any repos have advanced since last Thrum run
    check_repos_advanced(&shared_db, &repos_config);

    let roles_config = if pipeline.roles.is_empty() {
        thrum_core::role::RolesConfig::default()
    } else {
        thrum_core::role::RolesConfig {
            roles: pipeline.roles,
        }
    };

    // Load or create the budget tracker from DB, using the configured ceiling
    let budget_tracker = {
        let budget_store = BudgetStore::new(&shared_db);
        match budget_store.load()? {
            Some(mut existing) => {
                // Update ceiling in case config changed
                existing.ceiling_usd = pipeline.budget.ceiling_usd;
                existing
            }
            None => BudgetTracker::new(pipeline.budget.ceiling_usd),
        }
    };
    tracing::info!(
        ceiling_usd = budget_tracker.ceiling_usd,
        spent_usd = budget_tracker.total_spent(),
        remaining_usd = budget_tracker.remaining(),
        "budget tracker loaded"
    );
    let budget = Arc::new(tokio::sync::Mutex::new(budget_tracker));

    let event_bus = thrum_runner::event_bus::EventBus::new();

    // Create the cancellation token early so the API server can share it.
    let shutdown = CancellationToken::new();
    let shutdown_signal = shutdown.clone();

    // Signal handler for graceful shutdown: handles both SIGINT (Ctrl+C) and SIGTERM.
    tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();

        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm =
                signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");

            tokio::select! {
                _ = ctrl_c => {
                    tracing::info!("received SIGINT (Ctrl+C), initiating graceful shutdown");
                }
                _ = sigterm.recv() => {
                    tracing::info!("received SIGTERM, initiating graceful shutdown");
                }
            }
        }

        #[cfg(not(unix))]
        {
            let _ = ctrl_c.await;
            tracing::info!("received Ctrl+C, initiating graceful shutdown");
        }

        shutdown_signal.cancel();
    });

    // Spawn A2A/HTTP API server if --serve was passed.
    // Uses the same Arc<Database> to avoid redb exclusive lock conflict.
    // The API server receives the CancellationToken so it shuts down
    // when the engine stops, releasing the shared DB lock.
    if serve {
        let api_state = Arc::new(thrum_api::ApiState::with_shared_db(
            shared_db.clone(),
            trace_dir.to_path_buf(),
            Some(config_path),
            event_bus.clone(),
        ));
        let bind_addr = bind.to_string();
        let api_shutdown = shutdown.clone();
        tokio::spawn(async move {
            if let Err(e) =
                thrum_api::serve_with_shutdown(api_state, &bind_addr, api_shutdown).await
            {
                tracing::error!(error = %e, "API server failed");
            }
        });
    }

    let per_repo_limit = pipeline.engine.per_repo_limit;

    let conflict_policy = thrum_core::coordination::ConflictPolicy::default();
    let coordination =
        thrum_runner::coordination_hub::CoordinationHub::new(event_bus.clone(), conflict_policy);

    let ctx = Arc::new(PipelineContext {
        db: shared_db.clone(),
        repos_config: Arc::new(repos_config),
        agents_dir: agents_dir.to_path_buf(),
        registry: Arc::new(registry),
        session_budget_usd: None,
        budget: budget.clone(),
        roles: Some(Arc::new(roles_config)),
        sandbox_config: pipeline.sandbox,
        event_bus,
        integration_steps: pipeline
            .gates
            .integration
            .as_ref()
            .map(|g| g.steps.clone())
            .unwrap_or_default(),
        subsample: pipeline.subsample,
        worktrees_dir: pipeline.engine.worktrees_dir,
        coordination,
        conflict_policy,
        process_tracker: process_tracker.clone(),
        repo_cooldowns: thrum_runner::parallel::RepoCooldownTracker::new(),
    });

    let config = EngineConfig {
        max_agents,
        per_repo_limit,
        session_budget_usd: None,
        poll_interval: std::time::Duration::from_secs(5),
    };

    // Keep a clone to signal the API server after the engine finishes.
    let final_shutdown = shutdown.clone();

    tracing::info!(agents = max_agents, "starting parallel execution engine");
    let result = thrum_runner::parallel::run_parallel(ctx, config, repo_filter, shutdown).await;

    // Signal the API server to shut down (no-op if already cancelled via Ctrl+C).
    final_shutdown.cancel();

    // Persist budget tracker to DB after run completes
    {
        let tracker = budget.lock().await;
        let budget_store = BudgetStore::new(&shared_db);
        if let Err(e) = budget_store.save(&tracker) {
            tracing::warn!(error = %e, "failed to persist budget tracker");
        } else {
            tracing::info!(
                spent_usd = tracker.total_spent(),
                remaining_usd = tracker.remaining(),
                "budget tracker persisted"
            );
        }
    }

    result
}

async fn cmd_run(
    db: &redb::Database,
    repos_config: &ReposConfig,
    agents_dir: &Path,
    pipeline_config: &Path,
    repo_filter: Option<RepoName>,
    once: bool,
    resume: bool,
) -> Result<()> {
    let task_store = TaskStore::new(db);
    let gate_store = GateStore::new(db);
    let event_bus = thrum_runner::event_bus::EventBus::new();

    // Check if any repos have advanced since last Thrum run
    check_repos_advanced(db, repos_config);

    let pipeline = PipelineConfig::load(pipeline_config)?;
    let registry = build_registry(&pipeline, None)?;
    let integration_steps = pipeline
        .gates
        .integration
        .as_ref()
        .map(|g| g.steps.clone())
        .unwrap_or_default();
    let subsample = pipeline.subsample;

    // Load or create budget tracker
    let budget_tracker = {
        let budget_store = BudgetStore::new(db);
        match budget_store.load()? {
            Some(mut existing) => {
                existing.ceiling_usd = pipeline.budget.ceiling_usd;
                existing
            }
            None => BudgetTracker::new(pipeline.budget.ceiling_usd),
        }
    };
    tracing::info!(
        ceiling_usd = budget_tracker.ceiling_usd,
        spent_usd = budget_tracker.total_spent(),
        remaining_usd = budget_tracker.remaining(),
        "budget tracker loaded"
    );
    let budget = Arc::new(tokio::sync::Mutex::new(budget_tracker));

    loop {
        // Phase A: Retry failed tasks (Gate1/Gate2 failures under retry limit)
        if let Some(task) = task_store
            .retryable_failures(repo_filter.as_ref())?
            .into_iter()
            .next()
        {
            // Note: exponential backoff is applied inside retry_task_pipeline
            // (see RETRY_BACKOFF_SECS). No extra delay needed here.
            tracing::info!(
                task_id = %task.id,
                retry = task.retry_count,
                "retrying failed task"
            );
            let result = thrum_runner::parallel::pipeline::retry_task_pipeline(
                &task_store,
                &gate_store,
                repos_config,
                agents_dir,
                &registry,
                &event_bus,
                &budget,
                subsample.as_ref(),
                task,
                None, // sequential mode: no worktree
                None, // no sandbox in sequential mode
            )
            .await;
            if let Err(e) = result {
                tracing::error!("retry pipeline failed: {e:#}");
            }
            if once {
                break;
            }
            continue;
        }

        // Phase B: Process approved tasks (post-approval → Gate 3 → merge)
        if let Some(task) = task_store.next_approved(repo_filter.as_ref())? {
            tracing::info!(task_id = %task.id, "processing approved task");
            let result = thrum_runner::parallel::pipeline::post_approval_pipeline(
                &task_store,
                &gate_store,
                repos_config,
                &event_bus,
                &integration_steps,
                task,
                None, // sequential mode: no worktree
            )
            .await;
            match result {
                Ok(()) => tracing::info!("post-approval pipeline completed"),
                Err(e) => tracing::error!("post-approval pipeline failed: {e:#}"),
            }
            if once {
                break;
            }
            continue;
        }

        // Phase B¾: Process AwaitingCI tasks (poll CI, handle pass/fail)
        {
            let all_tasks = task_store.list(None, None)?;
            let mut handled_ci = false;
            for ci_task in all_tasks {
                if !ci_task.status.is_awaiting_ci() {
                    continue;
                }
                if let Some(ref filter) = repo_filter
                    && &ci_task.repo != filter
                {
                    continue;
                }
                let repo_config = repos_config.get(&ci_task.repo);
                let ci_enabled = repo_config
                    .and_then(|rc| rc.ci.as_ref())
                    .is_some_and(|ci| ci.enabled);
                if !ci_enabled {
                    continue;
                }
                let repo_path = repo_config.map(|rc| rc.path.clone()).unwrap_or_default();
                tracing::info!(task_id = %ci_task.id, "processing AwaitingCI task");
                let result = thrum_runner::ci::run_ci_loop(
                    &task_store,
                    &event_bus,
                    &repo_path,
                    agents_dir,
                    &registry,
                    None,
                    &std::path::PathBuf::from("worktrees"),
                    ci_task,
                )
                .await;
                match result {
                    Ok(()) => tracing::info!("CI loop completed"),
                    Err(e) => tracing::error!("CI loop failed: {e:#}"),
                }
                handled_ci = true;
                break; // Process one CI task per iteration
            }
            if handled_ci {
                if once {
                    break;
                }
                continue;
            }
        }

        // Phase B½: Resume tasks with checkpoints (if --resume flag is set)
        if resume {
            let checkpoint_store = thrum_db::checkpoint_store::CheckpointStore::new(db);
            let checkpoints = checkpoint_store.list().unwrap_or_default();
            for checkpoint in checkpoints {
                // Only resume tasks matching the repo filter
                if let Some(ref filter) = repo_filter
                    && &checkpoint.repo != filter
                {
                    continue;
                }

                if let Some(task) = task_store.get(&checkpoint.task_id)? {
                    // Only resume tasks that are in a resumable state
                    // (implementing or claimed — not already in a gate-failed/merged state)
                    let resumable = matches!(
                        task.status,
                        TaskStatus::Implementing { .. }
                            | TaskStatus::Claimed { .. }
                            | TaskStatus::Pending
                    );
                    if !resumable {
                        continue;
                    }

                    tracing::info!(
                        task_id = %task.id,
                        phase = %checkpoint.completed_phase,
                        "resuming task from checkpoint"
                    );

                    let result = thrum_runner::parallel::pipeline::resume_task_pipeline(
                        &task_store,
                        &gate_store,
                        repos_config,
                        agents_dir,
                        &registry,
                        None,
                        &event_bus,
                        &budget,
                        subsample.as_ref(),
                        task,
                        None,
                    )
                    .await;

                    match result {
                        Ok(true) => {
                            tracing::info!("resumed task pipeline completed");
                        }
                        Ok(false) => {
                            tracing::debug!("no checkpoint found for resume");
                        }
                        Err(e) => {
                            tracing::error!("resume pipeline failed: {e:#}");
                        }
                    }

                    if once {
                        break;
                    }
                    continue;
                }
            }
        }

        // Phase C: Pick next pending task
        let task = match task_store.next_pending(repo_filter.as_ref())? {
            Some(t) => t,
            None => {
                // Phase D: No pending tasks — invoke planner if queue empty
                tracing::info!("no pending tasks, invoking planner");
                let planned = invoke_planner(
                    &task_store,
                    repos_config,
                    agents_dir,
                    &registry,
                    repo_filter.as_ref(),
                )
                .await;
                match planned {
                    Ok(count) if count > 0 => {
                        tracing::info!(count, "planner created new tasks");
                        continue;
                    }
                    Ok(_) => {
                        tracing::info!("planner found nothing to do, loop complete");
                        break;
                    }
                    Err(e) => {
                        tracing::warn!("planner failed: {e:#}, loop complete");
                        break;
                    }
                }
            }
        };

        tracing::info!(task_id = %task.id, title = %task.title, repo = %task.repo, "starting task");

        let result = thrum_runner::parallel::pipeline::run_task_pipeline(
            &task_store,
            &gate_store,
            repos_config,
            agents_dir,
            &registry,
            None,
            &event_bus,
            &budget,
            subsample.as_ref(),
            task,
            None, // sequential mode: no worktree
            None, // no sandbox in sequential mode
        )
        .await;

        match result {
            Ok(()) => tracing::info!("task pipeline completed successfully"),
            Err(e) => tracing::error!("task pipeline failed: {e:#}"),
        }

        if once {
            break;
        }
    }

    // Lifecycle: decay and prune stale memory entries after run completes
    {
        let memory_store = thrum_db::memory_store::MemoryStore::new(db);
        let _ = memory_store.decay_all(72.0);
        let _ = memory_store.prune_below(0.05);
    }

    // Persist budget tracker
    {
        let tracker = budget.lock().await;
        let budget_store = BudgetStore::new(db);
        if let Err(e) = budget_store.save(&tracker) {
            tracing::warn!(error = %e, "failed to persist budget tracker");
        }
    }

    Ok(())
}

/// Invoke the planner agent to auto-generate tasks.
async fn invoke_planner(
    task_store: &TaskStore<'_>,
    repos_config: &ReposConfig,
    agents_dir: &Path,
    registry: &BackendRegistry,
    repo_filter: Option<&RepoName>,
) -> Result<usize> {
    let planner = registry
        .chat()
        .or_else(|| registry.agent())
        .context("no backend available for planning")?;

    let planner_prompt_file = agents_dir.join("planner.md");
    let system_prompt = load_agent_prompt(&planner_prompt_file, None)
        .await
        .unwrap_or_default();

    // Build context for the planner
    let mut context = String::new();
    context.push_str("## Current Task Queue\n\n");
    let existing = task_store.list(None, None)?;
    if existing.is_empty() {
        context.push_str("No tasks in queue.\n\n");
    } else {
        for t in &existing {
            context.push_str(&format!(
                "- {} [{}] ({}): {}\n",
                t.id,
                t.status.label(),
                t.repo,
                t.title
            ));
        }
        context.push('\n');
    }

    // Run consistency check for context
    let mut repo_paths: HashMap<RepoName, &std::path::Path> = HashMap::new();
    for repo in &repos_config.repo {
        repo_paths.insert(repo.name.clone(), &repo.path);
    }
    if let Ok(report) = check_consistency(&repo_paths)
        && !report.issues.is_empty()
    {
        context.push_str("## Consistency Issues\n\n");
        for issue in &report.issues {
            context.push_str(&format!("- {issue}\n"));
        }
        context.push('\n');
    }

    if let Some(filter) = repo_filter {
        context.push_str(&format!("\nFocus on repo: {filter}\n"));
    }

    context.push_str("\nGenerate a JSON array of tasks. Respond with ONLY the JSON array.\n");

    let request = AiRequest::new(&context).with_system(system_prompt);
    let result = planner.invoke(&request).await?;

    // Parse JSON array of tasks from planner output
    let tasks: Vec<PlannerTask> = match serde_json::from_str(&result.content) {
        Ok(t) => t,
        Err(_) => {
            // Try to extract JSON from mixed output
            if let Some(start) = result.content.find('[') {
                if let Some(end) = result.content.rfind(']') {
                    serde_json::from_str(&result.content[start..=end]).unwrap_or_default()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        }
    };

    let mut created = 0;
    for pt in tasks {
        if pt.repo.is_empty() {
            continue;
        }
        let repo_name = RepoName::new(&pt.repo);
        if let Some(filter) = repo_filter
            && &repo_name != filter
        {
            continue;
        }
        let mut task = Task::new(repo_name, pt.title, pt.description);
        task.requirement_id = pt.requirement_id;

        // If the planner produced a structured spec, store it and use its criteria
        if let Some(spec) = pt.spec {
            task.acceptance_criteria = spec.tagged_acceptance_criteria();
            // If no explicit requirement_id, use the first spec requirement
            if task.requirement_id.is_none() {
                task.requirement_id = spec.requirements.first().map(|r| r.id.clone());
            }
            task.spec = Some(spec);
        } else {
            // Enrich criteria with verification tags if not already tagged
            task.acceptance_criteria =
                thrum_core::verification::enrich_criteria(&pt.acceptance_criteria);
        }

        // Pre-parse tagged criteria for storage
        let audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
        task.tagged_criteria = audit.tagged_criteria;
        task_store.insert(task)?;
        created += 1;
    }

    Ok(created)
}

#[derive(serde::Deserialize, Default)]
struct PlannerTask {
    repo: String,
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    acceptance_criteria: Vec<String>,
    #[serde(default)]
    requirement_id: Option<String>,
    /// Structured spec produced by planner agent (optional).
    #[serde(default)]
    spec: Option<Spec>,
}

// ─── Release Pipeline ───────────────────────────────────────────────────

async fn cmd_release(
    dry_run: bool,
    tag: Option<String>,
    repos_config: &ReposConfig,
    db: &redb::Database,
) -> Result<()> {
    let targets = [
        "aarch64-apple-darwin",
        "x86_64-unknown-linux-gnu",
        "wasm32-wasip2",
    ];

    if dry_run {
        println!("=== Release Dry Run ===\n");
        if let Some(ref t) = tag {
            println!("Tag: {t}");
        }
        println!("\nWould build for targets:");
        for target in &targets {
            println!("  - {target}");
        }
        println!("\nWould generate artifacts:");
        println!("  - verification-report.json (gate results)");
        println!("  - test-report.json");
        println!("  - traceability-matrix.csv");
        println!("  - checksums.sha256");

        // Show gate status for each repo
        let _gate_store = GateStore::new(db);
        println!("\nLatest gate status:");
        for repo in &repos_config.repo {
            println!("  {}: configured", repo.name);
        }

        println!("\n(dry run complete)");
        return Ok(());
    }

    let tag = tag.context("--tag is required for actual release")?;
    println!("=== Building Release {tag} ===\n");

    let release_dir = PathBuf::from(format!("release/{tag}"));
    std::fs::create_dir_all(&release_dir)?;

    // Step 1: Build for each target
    for repo in &repos_config.repo {
        println!("Building {}...", repo.name);
        for target in &targets {
            let cmd = format!(
                "cargo build --release --target {target} --manifest-path {}",
                repo.path.join("Cargo.toml").display()
            );
            println!("  Target: {target}");
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .current_dir(&repo.path)
                .output()?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                tracing::warn!(repo = %repo.name, target, "build failed: {stderr}");
                println!("    FAILED (non-fatal, continuing)");
            } else {
                println!("    OK");
            }
        }
    }

    // Step 2: Run all gates and collect reports
    // Release gates always run at full coverage (no subsampling).
    let mut gate_reports = Vec::new();
    for repo in &repos_config.repo {
        println!("\nRunning gates for {}...", repo.name);
        let g1 = run_gate(&GateLevel::Quality, repo, None, None)?;
        println!(
            "  Gate 1 (Quality): {}",
            if g1.passed { "PASS" } else { "FAIL" }
        );
        gate_reports.push(serde_json::to_value(&g1)?);

        let g2 = run_gate(&GateLevel::Proof, repo, None, None)?;
        println!(
            "  Gate 2 (Proof): {}",
            if g2.passed { "PASS" } else { "FAIL" }
        );
        gate_reports.push(serde_json::to_value(&g2)?);
    }

    // Step 3: Integration gate
    println!("\nRunning Gate 3 (Integration)...");
    let fixture = PathBuf::from("fixtures/pipeline_test.wat");
    let g3 = run_integration_gate(repos_config, &fixture)?;
    println!("  Gate 3: {}", if g3.passed { "PASS" } else { "FAIL" });
    gate_reports.push(serde_json::to_value(&g3)?);

    // Step 4: Write verification report
    let verification = serde_json::json!({
        "tag": tag,
        "timestamp": Utc::now().to_rfc3339(),
        "gates": gate_reports,
        "all_passed": gate_reports.iter().all(|g| g["passed"].as_bool().unwrap_or(false)),
    });
    let report_path = release_dir.join("verification-report.json");
    std::fs::write(&report_path, serde_json::to_string_pretty(&verification)?)?;
    println!("\nWrote {}", report_path.display());

    // Step 5: Traceability matrix export
    let trace_store = TraceStore::new(db);
    let task_store = TaskStore::new(db);
    let mut needs_json = NeedsJson::new("Thrum", &tag);
    for task in task_store.list(None, None)? {
        for record in trace_store.get_for_task(task.id.0)? {
            for need in trace_record_to_needs(&record) {
                needs_json.add(need);
            }
        }
    }
    let trace_path = release_dir.join("traceability.json");
    std::fs::write(&trace_path, needs_json.to_json()?)?;
    println!("Wrote {}", trace_path.display());

    // Step 6: Checksums
    let mut checksums = String::new();
    for entry in std::fs::read_dir(&release_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && path.file_name().is_none_or(|n| n != "checksums.sha256") {
            let data = std::fs::read(&path)?;
            let digest = sha256_hex(&data);
            let name = path.file_name().unwrap().to_string_lossy();
            checksums.push_str(&format!("{digest}  {name}\n"));
        }
    }
    let checksums_path = release_dir.join("checksums.sha256");
    std::fs::write(&checksums_path, &checksums)?;
    println!("Wrote {}", checksums_path.display());

    println!(
        "\nRelease {tag} artifacts ready in {}",
        release_dir.display()
    );
    println!(
        "To publish: gh release create {tag} {}/*",
        release_dir.display()
    );

    Ok(())
}

fn sha256_hex(data: &[u8]) -> String {
    // Simple SHA-256 using std (no extra dep) — we just need checksums
    use std::io::Write;
    let mut hasher = std::process::Command::new("shasum")
        .args(["-a", "256"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("shasum not available");
    hasher.stdin.take().unwrap().write_all(data).ok();
    let output = hasher.wait_with_output().expect("shasum failed");
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("?")
        .to_string()
}

// ─── Traces (OTel local viewer) ─────────────────────────────────────────

fn cmd_traces(trace_dir: &Path, action: TracesAction) -> Result<()> {
    let reader = TraceReader::new(trace_dir);

    match action {
        TracesAction::List {
            limit,
            level,
            target,
            filter,
        } => {
            let field_filter = filter.and_then(|f| {
                let parts: Vec<&str> = f.splitn(2, '=').collect();
                if parts.len() == 2 {
                    Some((parts[0].to_string(), parts[1].to_string()))
                } else {
                    None
                }
            });

            let trace_filter = TraceFilter {
                limit: Some(limit),
                level,
                target_prefix: target,
                field_filter,
                pipeline_only: false,
            };

            let events = reader.read_events(&trace_filter)?;
            if events.is_empty() {
                println!("No trace events found in {}", trace_dir.display());
            } else {
                for event in &events {
                    println!("{event}");
                }
                println!("\n({} events)", events.len());
            }
        }
        TracesAction::Summary => {
            let summary = reader.summary()?;
            println!("=== Trace Storage ===\n");
            print!("{summary}");

            let files = reader.trace_files()?;
            if !files.is_empty() {
                println!("\nFiles:");
                for f in &files {
                    let meta = std::fs::metadata(f)?;
                    println!(
                        "  {} ({:.1} KB)",
                        f.file_name().unwrap_or_default().to_string_lossy(),
                        meta.len() as f64 / 1024.0
                    );
                }
            }
        }
        TracesAction::Dump { limit } => {
            let trace_filter = TraceFilter {
                limit: Some(limit),
                ..Default::default()
            };
            let events = reader.read_events(&trace_filter)?;
            for event in &events {
                println!("{}", serde_json::to_string(event)?);
            }
        }
    }

    Ok(())
}

// ─── Task management ────────────────────────────────────────────────────

fn cmd_task(db: &redb::Database, action: TaskAction, trace_dir: &Path) -> Result<()> {
    let store = TaskStore::new(db);

    match action {
        TaskAction::Add {
            repo,
            title,
            desc,
            requirement_id,
            spec,
        } => {
            let repo_name = RepoName::new(repo);
            let mut task = Task::new(repo_name, title, desc);
            task.requirement_id = requirement_id;

            // Load spec from TOML file if provided
            if let Some(spec_path) = spec {
                let content = std::fs::read_to_string(&spec_path)
                    .context(format!("failed to read spec: {}", spec_path.display()))?;
                let parsed_spec = Spec::from_toml(&content)?;
                // Enrich spec criteria with verification tags
                task.acceptance_criteria =
                    thrum_core::verification::enrich_criteria(&parsed_spec.acceptance_criteria);
                task.spec = Some(parsed_spec);
            }

            // Pre-parse tagged criteria for storage
            let audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
            task.tagged_criteria = audit.tagged_criteria;

            let task = store.insert(task)?;
            println!("Created {}: {}", task.id, task.title);
        }
        TaskAction::List { status, repo } => {
            let repo_filter = repo.map(RepoName::new);
            let tasks = store.list(status.as_deref(), repo_filter.as_ref())?;
            if tasks.is_empty() {
                println!("No tasks found.");
            } else {
                println!(
                    "{:<12} {:<18} {:<8} {:<4} TITLE",
                    "ID", "STATUS", "REPO", "TRY"
                );
                println!("{}", "-".repeat(78));
                for t in tasks {
                    println!(
                        "{:<12} {:<18} {:<8} {:<4} {}",
                        t.id,
                        t.status.label(),
                        t.repo,
                        t.retry_count,
                        t.title
                    );
                }
            }
        }
        TaskAction::Approve { id } => {
            let mut task = store
                .get(&TaskId(id))?
                .context(format!("task {id} not found"))?;

            if !task.status.needs_human() {
                anyhow::bail!(
                    "task {} is in state '{}', not awaiting approval",
                    id,
                    task.status.label()
                );
            }

            task.status = TaskStatus::Approved;
            task.updated_at = Utc::now();
            store.update(&task)?;
            println!("Approved {}: {}", task.id, task.title);
        }
        TaskAction::Reject {
            id,
            feedback,
            gap_check,
        } => {
            let mut task = store
                .get(&TaskId(id))?
                .context(format!("task {id} not found"))?;

            // Record harness gap if the user specified what check would have caught this
            if let Some(ref check) = gap_check {
                use thrum_core::harness::HarnessGap;
                use thrum_db::harness_store::HarnessStore;

                let harness_store = HarnessStore::new(db);
                let gap = HarnessGap::from_rejection(
                    task.id.clone(),
                    Some(task.repo.clone()),
                    feedback.clone(),
                    check.clone(),
                );
                harness_store.store_gap(&gap)?;
                println!(
                    "Recorded harness gap: {} (suggested check: {})",
                    gap.id, check
                );
            } else {
                println!("Tip: Use --gap-check to record what check would have caught this issue.");
                println!(
                    "  Example: thrum task reject {id} --feedback '...' --gap-check 'Add property test for X'"
                );
            }

            task.status = TaskStatus::Rejected {
                feedback: feedback.clone(),
            };
            task.updated_at = Utc::now();
            store.update(&task)?;
            println!("Rejected {}: {}", task.id, task.title);
        }
        TaskAction::Show { id } => {
            let task = store
                .get(&TaskId(id))?
                .context(format!("task {id} not found"))?;
            println!("{}", serde_json::to_string_pretty(&task)?);
        }
        TaskAction::SetStatus { id, status } => {
            let mut task = store
                .get(&TaskId(id))?
                .context(format!("task {id} not found"))?;

            task.status = match status.as_str() {
                "pending" => {
                    task.retry_count = 0;
                    TaskStatus::Pending
                }
                "merged" => TaskStatus::Merged {
                    commit_sha: "manually-set".into(),
                },
                "approved" => TaskStatus::Approved,
                "awaiting-ci" => TaskStatus::AwaitingCI {
                    pr_number: 0,
                    pr_url: "manually-set".into(),
                    branch: task.branch_name(),
                    started_at: Utc::now(),
                    ci_attempts: 0,
                },
                other => {
                    anyhow::bail!(
                        "unsupported status '{other}'. Use: pending, approved, merged, awaiting-ci"
                    )
                }
            };
            task.updated_at = Utc::now();
            store.update(&task)?;
            println!(
                "Set {} to '{}': {}",
                task.id,
                task.status.label(),
                task.title
            );
        }
        TaskAction::Checkpoint { id } => {
            let task_id = TaskId(id);
            let checkpoint_store = thrum_db::checkpoint_store::CheckpointStore::new(db);
            match checkpoint_store.get(&task_id)? {
                Some(cp) => {
                    println!("{}", serde_json::to_string_pretty(&cp)?);
                }
                None => {
                    println!("No checkpoint found for TASK-{id:04}");
                }
            }
        }

        TaskAction::Session { id } => {
            let task_id = TaskId(id);
            let session_store = thrum_db::session_store::SessionStore::new(db);
            match session_store.get(&task_id)? {
                Some(sid) => {
                    println!("TASK-{id:04} session ID: {sid}");
                }
                None => {
                    println!("No stored session for TASK-{id:04}");
                }
            }
        }

        TaskAction::Spec { id, set, toml } => {
            let task_id = TaskId(id);

            if let Some(spec_path) = set {
                // Set mode: load spec from TOML and store on task
                let mut task = store
                    .get(&task_id)?
                    .context(format!("task {id} not found"))?;

                let content = std::fs::read_to_string(&spec_path)
                    .context(format!("failed to read spec: {}", spec_path.display()))?;
                let parsed_spec = Spec::from_toml(&content)?;

                // Update acceptance criteria from spec
                task.acceptance_criteria = parsed_spec.tagged_acceptance_criteria();
                let audit = thrum_core::verification::audit_criteria(&task.acceptance_criteria);
                task.tagged_criteria = audit.tagged_criteria;

                // Use first spec requirement as requirement_id if not already set
                if task.requirement_id.is_none() {
                    task.requirement_id = parsed_spec.requirements.first().map(|r| r.id.clone());
                }

                task.spec = Some(parsed_spec);
                task.updated_at = Utc::now();
                store.update(&task)?;
                println!("Spec set for TASK-{id:04}: {}", task.title);
            } else {
                // View mode: print spec
                let task = store
                    .get(&task_id)?
                    .context(format!("task {id} not found"))?;

                match &task.spec {
                    Some(spec) => {
                        if toml {
                            match spec.to_toml() {
                                Ok(toml_str) => println!("{toml_str}"),
                                Err(e) => anyhow::bail!("failed to serialize spec: {e}"),
                            }
                        } else {
                            println!("{}", spec.to_markdown());
                        }
                    }
                    None => {
                        println!("TASK-{id:04} has no structured spec.");
                        println!("\nUse `thrum task spec {id} --set <spec.toml>` to attach one.");
                    }
                }
            }
        }

        TaskAction::Export { id, format, output } => {
            use thrum_core::session_export::ExportFormat;

            let task_id = TaskId(id);
            let format: ExportFormat = format.parse().map_err(|e: String| anyhow::anyhow!(e))?;

            // Look up the stored session ID
            let session_store = thrum_db::session_store::SessionStore::new(db);
            let session_id = session_store.get(&task_id)?.context(format!(
                "no stored session for TASK-{id:04}. \
                     The task may not have been run yet, or the session was cleaned up after merge."
            ))?;

            println!("Exporting session {session_id} for TASK-{id:04} as {format}...");

            // Run the export (async)
            let rt = tokio::runtime::Handle::current();
            let export_dir = output
                .as_deref()
                .map(|p| p.parent().unwrap_or(trace_dir))
                .unwrap_or(trace_dir);

            let result = rt.block_on(thrum_runner::session_export::export_session(
                &session_id,
                id,
                format,
                export_dir,
                None, // auto-detect backend
            ))?;

            // If a custom output path was specified, rename the file
            if let Some(ref custom_path) = output {
                std::fs::rename(&result.path, custom_path).context(format!(
                    "failed to move export to {}",
                    custom_path.display()
                ))?;
                println!(
                    "Exported TASK-{id:04} session to {} ({} bytes)",
                    custom_path.display(),
                    result.size_bytes
                );
            } else {
                println!(
                    "Exported TASK-{id:04} session to {} ({} bytes)",
                    result.path.display(),
                    result.size_bytes
                );
            }

            // Also list any previous exports for this task
            let existing = thrum_runner::session_export::list_exports(trace_dir, id)?;
            if existing.len() > 1 {
                println!(
                    "\n{} total export(s) for TASK-{id:04} in {}:",
                    existing.len(),
                    trace_dir.display()
                );
                for path in &existing {
                    println!(
                        "  {}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    );
                }
            }
        }
    }

    Ok(())
}

fn cmd_memory(db: &redb::Database, action: MemoryAction) -> Result<()> {
    use thrum_db::memory_store::MemoryStore;

    let store = MemoryStore::new(db);

    match action {
        MemoryAction::List {
            repo,
            category,
            limit,
        } => {
            let entries = if let Some(ref repo_name) = repo {
                let rn = RepoName::new(repo_name);
                if category.as_deref() == Some("error") {
                    store.query_errors_for_repo(&rn, limit)?
                } else {
                    let mut all = store.query_for_task(&rn, limit)?;
                    if let Some(ref cat) = category {
                        all.retain(|e| e.category.label() == cat.as_str());
                    }
                    all
                }
            } else {
                // No repo filter: query all entries (use a high limit, then filter)
                // MemoryStore doesn't have a "list all" — iterate manually
                let read_txn = db.begin_read()?;
                let table = read_txn.open_table(thrum_db::memory_store::MEMORY_TABLE)?;
                let mut entries = Vec::new();
                for item in table.iter()? {
                    let (_, value) = item?;
                    let entry: thrum_core::memory::MemoryEntry =
                        serde_json::from_str(value.value())?;
                    if let Some(ref cat) = category
                        && entry.category.label() != cat.as_str()
                    {
                        continue;
                    }
                    entries.push(entry);
                }
                entries.sort_by(|a, b| {
                    b.relevance_score
                        .partial_cmp(&a.relevance_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                entries.truncate(limit);
                entries
            };

            if entries.is_empty() {
                println!("No memory entries found.");
            } else {
                println!(
                    "{:<18} {:<10} {:<10} {:<8} {:<6} CONTENT",
                    "ID", "REPO", "CATEGORY", "SCORE", "HITS"
                );
                println!("{}", "-".repeat(80));
                for e in &entries {
                    println!(
                        "{:<18} {:<10} {:<10} {:<8.3} {:<6} {}",
                        &e.id.0[..16.min(e.id.0.len())],
                        e.repo,
                        e.category.label(),
                        e.relevance_score,
                        e.access_count,
                        e.content.chars().take(50).collect::<String>(),
                    );
                }
                println!("\n({} entries)", entries.len());
            }
        }
        MemoryAction::Show { id } => {
            let memory_id = thrum_core::memory::MemoryId(id);
            match store.get(&memory_id)? {
                Some(entry) => {
                    println!("{}", serde_json::to_string_pretty(&entry)?);
                }
                None => {
                    println!("Memory entry not found: {}", memory_id);
                }
            }
        }
        MemoryAction::Decay {
            half_life,
            prune_threshold,
        } => {
            let decayed = store.decay_all(half_life)?;
            let pruned = store.prune_below(prune_threshold)?;
            println!(
                "Decayed {decayed} entries (half-life: {half_life}h), pruned {pruned} below {prune_threshold}"
            );
        }
        MemoryAction::Clear { repo } => {
            if let Some(ref repo_name) = repo {
                let rn = RepoName::new(repo_name);
                // Get all entries for this repo, then remove them
                let entries = store.query_for_task(&rn, usize::MAX)?;
                let write_txn = db.begin_write()?;
                {
                    let mut table = write_txn.open_table(thrum_db::memory_store::MEMORY_TABLE)?;
                    for entry in &entries {
                        table.remove(entry.id.0.as_str())?;
                    }
                }
                write_txn.commit()?;
                println!(
                    "Cleared {} memory entries for repo '{repo_name}'",
                    entries.len()
                );
            } else {
                // Clear all entries
                let write_txn = db.begin_write()?;
                {
                    let mut table = write_txn.open_table(thrum_db::memory_store::MEMORY_TABLE)?;
                    let keys: Vec<String> = table
                        .iter()?
                        .map(|item| {
                            let (key, _) = item.unwrap();
                            key.value().to_string()
                        })
                        .collect();
                    let count = keys.len();
                    for key in &keys {
                        table.remove(key.as_str())?;
                    }
                    println!("Cleared {count} memory entries");
                }
                write_txn.commit()?;
            }
        }
    }

    Ok(())
}

fn cmd_harness(db: &redb::Database, action: HarnessAction) -> Result<()> {
    use thrum_core::harness::{self, HarnessGap, HarnessMetrics, SelfTestSummary};
    use thrum_db::harness_store::HarnessStore;

    let store = HarnessStore::new(db);

    match action {
        HarnessAction::Gaps { all, repo } => {
            let repo_filter = repo.map(RepoName::new);
            let gaps = if all {
                store.list_gaps(repo_filter.as_ref())?
            } else {
                store.list_unresolved_gaps(repo_filter.as_ref())?
            };

            if gaps.is_empty() {
                println!("No harness gaps found.");
            } else {
                println!("=== Harness Gaps ===\n");
                println!(
                    "{:<30} {:<10} {:<10} {:<8} DESCRIPTION",
                    "ID", "REPO", "RESOLVED", "TASK"
                );
                println!("{}", "-".repeat(90));
                for gap in &gaps {
                    let repo_str = gap
                        .repo
                        .as_ref()
                        .map(|r| r.to_string())
                        .unwrap_or_else(|| "all".into());
                    let resolved_str = if gap.resolved { "yes" } else { "no" };
                    let task_str = gap
                        .task_created
                        .as_ref()
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "-".into());
                    let desc: String = gap.description.chars().take(40).collect();
                    println!(
                        "{:<30} {:<10} {:<10} {:<8} {}",
                        gap.id, repo_str, resolved_str, task_str, desc,
                    );
                }
                println!("\n({} gaps)", gaps.len());
            }
        }

        HarnessAction::Metrics => {
            let task_store = TaskStore::new(db);
            let gate_store = GateStore::new(db);
            let tasks = task_store.list(None, None)?;

            // Collect gate reports for all tasks
            let mut gate_reports = Vec::new();
            let mut rejected_ids = Vec::new();
            let mut merged_ids = Vec::new();

            for task in &tasks {
                let reports = gate_store.get_all_for_task(&task.id)?;
                for report in reports {
                    gate_reports.push((task.id.clone(), report));
                }
                match &task.status {
                    TaskStatus::Rejected { .. } => rejected_ids.push(task.id.clone()),
                    TaskStatus::Merged { .. } => merged_ids.push(task.id.clone()),
                    _ => {}
                }
            }

            let gaps = store.list_gaps(None)?;
            let metrics = HarnessMetrics::compute(&gate_reports, &rejected_ids, &merged_ids, &gaps);

            println!("=== Harness Effectiveness Metrics ===\n");

            if metrics.checks.is_empty() {
                println!("No gate check data available yet.");
            } else {
                println!(
                    "{:<20} {:<8} {:<6} {:<6} {:<6} {:<6} {:<10} {:<10}",
                    "CHECK", "RUNS", "TP", "FP", "FN", "TN", "DETECT%", "PRECIS%"
                );
                println!("{}", "-".repeat(80));
                for c in &metrics.checks {
                    println!(
                        "{:<20} {:<8} {:<6} {:<6} {:<6} {:<6} {:<10.1} {:<10.1}",
                        c.check_name,
                        c.total_runs,
                        c.true_positives,
                        c.false_positives,
                        c.false_negatives,
                        c.true_negatives,
                        c.detection_rate() * 100.0,
                        c.precision() * 100.0,
                    );
                }

                if let Some(best) = metrics.best_detection_check() {
                    println!(
                        "\nBest detection rate: {} ({:.1}%)",
                        best.check_name,
                        best.detection_rate() * 100.0
                    );
                }
            }

            println!("\nHarness gaps:");
            println!("  Total:    {}", metrics.total_gaps);
            println!("  Resolved: {}", metrics.resolved_gaps);
            println!("  Tasks:    {}", metrics.tasks_created);

            // Show latest self-test results if available
            if let Some(latest) = store.latest_self_test()? {
                println!("\nLatest self-test:");
                println!("  Mutations tested: {}", latest.total);
                println!("  Caught: {}", latest.caught_count);
                println!("  Missed: {}", latest.missed_count);
                println!("  Score: {:.1}%", latest.mutation_score * 100.0);
            }
        }

        HarnessAction::Show { id } => match store.get_gap(&id)? {
            Some(gap) => {
                println!("{}", serde_json::to_string_pretty(&gap)?);
            }
            None => {
                println!("Harness gap not found: {id}");
            }
        },

        HarnessAction::AddGap {
            description,
            check,
            repo,
        } => {
            let gap = HarnessGap {
                id: format!("gap-manual-{}", Utc::now().timestamp_millis() % 100_000),
                repo: repo.map(RepoName::new),
                description: description.clone(),
                suggested_check: check.clone(),
                source: thrum_core::harness::GapSource::Manual {
                    reporter: "cli".into(),
                },
                task_created: None,
                resolved: false,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            store.store_gap(&gap)?;
            println!("Created harness gap: {}", gap.id);
            println!("  Description: {description}");
            println!("  Suggested check: {check}");
        }

        HarnessAction::Resolve { id } => match store.get_gap(&id)? {
            Some(mut gap) => {
                gap.mark_resolved();
                store.store_gap(&gap)?;
                println!("Resolved harness gap: {id}");
            }
            None => {
                anyhow::bail!("harness gap not found: {id}");
            }
        },

        HarnessAction::CreateTask { id, repo } => {
            let gap = store
                .get_gap(&id)?
                .context(format!("harness gap not found: {id}"))?;

            let task_store = TaskStore::new(db);
            let repo_name = RepoName::new(&repo);
            let task = harness::create_harness_improvement_task(&gap, repo_name);
            let task = task_store.insert(task)?;
            println!("Created task {}: {}", task.id, task.title);

            // Update gap with task reference
            let mut gap = gap;
            gap.set_task_created(task.id.clone());
            store.store_gap(&gap)?;
            println!("Updated gap {} with task reference", gap.id);
        }

        HarnessAction::SelfTest { repo } => {
            println!("=== Harness Self-Test ===\n");
            println!("Repo: {repo}");
            println!("Generating standard mutations...\n");

            let mutations = harness::standard_rust_mutations();
            println!("Standard mutations ({}):", mutations.len());
            for m in &mutations {
                println!(
                    "  - {} (expected: {} / {})",
                    m.description, m.expected_gate, m.expected_check
                );
            }

            println!("\nNote: Full self-test execution requires running gate checks");
            println!("against mutated code. Use `thrum run` with self-test mode");
            println!("or run mutations manually and record results.\n");

            // Store a placeholder summary showing the available mutations
            let summary = SelfTestSummary::from_results(vec![]);
            let key = store.store_self_test(&summary)?;
            println!("Stored self-test plan: {key}");
            println!(
                "Mutation score: {:.1}% (no mutations tested yet)",
                summary.mutation_score * 100.0
            );
        }

        HarnessAction::SelfTestResults => {
            if let Some(latest) = store.latest_self_test()? {
                println!("=== Latest Self-Test Results ===\n");
                println!("Tested: {}", latest.tested_at);
                println!("Total mutations: {}", latest.total);
                println!("Caught: {}", latest.caught_count);
                println!("Missed: {}", latest.missed_count);
                println!("Mutation score: {:.1}%\n", latest.mutation_score * 100.0);

                if !latest.results.is_empty() {
                    println!("{:<40} {:<10} {:<20}", "MUTATION", "STATUS", "CAUGHT BY");
                    println!("{}", "-".repeat(70));
                    for r in &latest.results {
                        let status = if r.caught { "CAUGHT" } else { "MISSED" };
                        let caught_by = r.caught_by.as_deref().unwrap_or("-");
                        println!(
                            "{:<40} {:<10} {:<20}",
                            r.mutation.description, status, caught_by
                        );
                    }
                }

                let missed = latest.missed_mutations();
                if !missed.is_empty() {
                    println!("\nMissed mutations (harness gaps):");
                    for m in &missed {
                        println!("  - {}", m.mutation.description);
                    }
                }
            } else {
                println!(
                    "No self-test results found. Run `thrum harness self-test --repo <repo>` first."
                );
            }
        }
    }

    Ok(())
}

fn cmd_status(db: &redb::Database, config_path: &Path) -> Result<()> {
    let store = TaskStore::new(db);
    let counts = store.status_counts()?;

    println!("=== Automator Status ===\n");
    println!("Task counts:");
    for (status, count) in &counts {
        println!("  {status:<20} {count}");
    }
    let total: usize = counts.values().sum();
    println!("  {:<20} {total}", "total");

    if config_path.exists() {
        println!("\nConsistency: run `thrum check` for full report");
    }

    Ok(())
}

fn cmd_check(config_path: &Path) -> Result<()> {
    let repos_config = ReposConfig::load(config_path)?;
    let mut repo_paths: HashMap<RepoName, &std::path::Path> = HashMap::new();
    for repo in &repos_config.repo {
        repo_paths.insert(repo.name.clone(), &repo.path);
    }

    let report = check_consistency(&repo_paths)?;

    println!("=== Consistency Report ===\n");
    println!("wasmparser versions:");
    for (repo, ver) in &report.wasmparser_versions {
        println!("  {repo}: {ver}");
    }
    println!("\nRust editions:");
    for (repo, ed) in &report.rust_editions {
        println!("  {repo}: {ed}");
    }

    if report.issues.is_empty() {
        println!("\nNo issues found.");
    } else {
        println!("\nIssues ({}):", report.issues.len());
        for issue in &report.issues {
            println!("  - {issue}");
        }
    }

    Ok(())
}

fn cmd_trace(db: &redb::Database, action: TraceAction) -> Result<()> {
    let trace_store = TraceStore::new(db);

    match action {
        TraceAction::Export { output, version } => {
            let mut needs_json = NeedsJson::new("Thrum", &version);
            let task_store = TaskStore::new(db);
            for task in task_store.list(None, None)? {
                for record in trace_store.get_for_task(task.id.0)? {
                    for need in trace_record_to_needs(&record) {
                        needs_json.add(need);
                    }
                }
            }
            let json = needs_json.to_json()?;
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&output, &json)?;
            println!(
                "Exported {} needs to {}",
                needs_json.needs.len(),
                output.display()
            );
        }
        TraceAction::Rst { tool, output } => {
            let rst = thrum_core::sphinx_needs::generate_traceability_rst(&tool);
            let out_path =
                output.unwrap_or_else(|| PathBuf::from(format!("docs/traceability/{tool}.rst")));
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&out_path, &rst)?;
            println!("Generated RST at {}", out_path.display());
        }
        TraceAction::Gaps => {
            let task_store = TaskStore::new(db);
            println!("=== Traceability Gaps ===\n");
            let mut has_gaps = false;
            for task in task_store.list(None, None)? {
                if let Some(ref req_id) = task.requirement_id {
                    let records = trace_store.get_for_task(task.id.0)?;
                    let has_test = records.iter().any(|r| {
                        matches!(
                            r.artifact,
                            thrum_core::traceability::TraceArtifact::Test { .. }
                        )
                    });
                    let has_proof = records.iter().any(|r| {
                        matches!(
                            r.artifact,
                            thrum_core::traceability::TraceArtifact::Proof { .. }
                        )
                    });
                    let has_review = records.iter().any(|r| {
                        matches!(
                            r.artifact,
                            thrum_core::traceability::TraceArtifact::Review { .. }
                        )
                    });

                    let mut gaps = Vec::new();
                    if !has_test {
                        gaps.push("test");
                    }
                    if !has_proof {
                        gaps.push("proof");
                    }
                    if !has_review {
                        gaps.push("review");
                    }

                    if !gaps.is_empty() {
                        has_gaps = true;
                        println!("  {} ({}): missing {}", req_id, task.repo, gaps.join(", "));
                    }
                }
            }
            if !has_gaps {
                println!("  No gaps found.");
            }
        }
    }
    Ok(())
}

fn cmd_safety() -> Result<()> {
    use thrum_core::safety::*;

    println!("=== Tool Safety Classification ===\n");
    println!(
        "{:<8} {:<5} {:<5} {:<6} {:<10} QUALIFICATION",
        "TOOL", "TI", "TD", "TCL", "ASIL"
    );
    println!("{}", "-".repeat(70));

    let tools = [
        ("loom", ToolImpact::Ti2, ToolDetection::Td2, "ASIL B"),
        ("synth", ToolImpact::Ti2, ToolDetection::Td3, "ASIL D"),
        ("meld", ToolImpact::Ti2, ToolDetection::Td2, "QM"),
    ];

    for (name, ti, td, asil) in &tools {
        let tcl = determine_tcl(*ti, *td);
        let methods = qualification_methods(tcl);
        let method_str = if methods.is_empty() {
            "None required".to_string()
        } else {
            format!("{} methods", methods.len())
        };
        println!(
            "{:<8} {:<5} {:<5} {:<6} {:<10} {}",
            name,
            format!("{ti:?}"),
            format!("{td:?}"),
            tcl,
            asil,
            method_str,
        );
    }

    println!("\n=== Qualification Methods ===\n");
    for (name, ti, td, _) in &tools {
        let tcl = determine_tcl(*ti, *td);
        let methods = qualification_methods(tcl);
        if !methods.is_empty() {
            println!("{name} ({tcl}):");
            for m in methods {
                println!("  - {m}");
            }
            println!();
        }
    }

    println!("=== ASPICE Process Mapping ===\n");
    for (stage, process) in pipeline_aspice_mapping() {
        println!("  {stage:<40} → {process}");
    }

    Ok(())
}
