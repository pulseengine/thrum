# Plan: Thin Thrum — Pipeline Controller over Claude Code

## Executive Summary

Thrum is currently **40,340 lines of Rust** across 4 crates. Most of that code
reimplements things Claude Code 2.1.71 now does natively. The plan is to strip
Thrum down to a **thin pipeline controller** (~3-5K lines) that:

1. Manages a **durable task queue** with gated state machine
2. Spawns Claude Code sessions with **full real-time visibility**
3. Runs **deterministic gate checks** (cargo test, clippy, Z3, cross-repo)
4. Provides a **dashboard** showing what every agent is doing right now
5. Handles **human approval** checkpoints

Everything else — worktree management, sandbox, agent prompts, session
continuation, retry with memory, file operations — is Claude Code's job.

---

## The Visibility Problem (Solved)

**Current**: Thrum spawns `claude -p "prompt" --output-format json` and waits
for it to finish. You see nothing until the agent is done (or times out).

**New**: Use `claude -p "prompt" --output-format stream-json --include-partial-messages`
which emits **real-time NDJSON** with every event:

```jsonl
{"type":"system","subtype":"init","session_id":"...","tools":["Bash","Read","Edit",...]}
{"type":"stream_event",...}  // partial token chunks
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{...}}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"I'll fix the bug in..."}]}}
{"type":"result","total_cost_usd":0.0653,"num_turns":3,"duration_ms":45000}
```

Each `tool_use` event shows the tool name and input in real time. Each `text`
event shows what the agent is thinking/saying. The dashboard can render this
as live tool-call cards — the exact feature TASK-0053 was trying to build
manually, but now it's free from Claude Code itself.

**Alternative for full interactive visibility**: `claude remote-control --name "TASK-0051"`
starts a session visible at claude.ai/code. Thrum could open one per agent and
you'd watch them live in your browser.

---

## Architecture: What Stays, What Goes

### KEEP (Thrum's unique value)

| Component | Lines | Why |
|-----------|-------|-----|
| **Task state machine** | ~300 | `Pending→Implementing→Gate1→Reviewing→Gate2→AwaitingApproval→Approved→Integrating→Merged` — durable, survives restarts |
| **Task queue + DB** | ~700 | redb persistence, claim/dispatch, retry count, dependency tracking |
| **Gate runner** | ~400 | Run `cargo test`, `cargo clippy`, `cargo fmt`, Z3/Rocq, mutants — deterministic checks, no AI needed |
| **Integration gate** | ~200 | Cross-repo pipeline (meld→loom→synth), merge-to-main |
| **Budget tracker** | ~150 | Track spend per task from Claude Code's `total_cost_usd` in result events |
| **Dashboard + API** | ~1500 | Task list, approval UI, live agent activity from stream events, SSE push |
| **Pipeline orchestrator** | ~800 | Dispatch loop, claim priority, semaphore, sequential merge queue |
| **Traceability** | ~200 | Link tasks→branches→commits→gate results for audit |
| **Total** | **~4,350** | |

### REMOVE (Claude Code does it better)

| Component | Current Lines | Replacement |
|-----------|--------------|-------------|
| `subprocess.rs` | 550 | `claude -p --output-format stream-json` — parse NDJSON |
| `claude.rs` | 200 | Direct `claude` invocation with `--worktree`, `--resume`, `--max-budget-usd` |
| `worktree.rs` | 200 | `claude --worktree` creates + cleans up worktrees automatically |
| `sandbox.rs` | 781 | `claude` has built-in seatbelt sandbox |
| `shutdown.rs` | 695 | PID tracking unnecessary — `claude` manages its own processes |
| `sync.rs` | 687 | `git fetch/pull` can be simple bash calls, not a module |
| `coordination_hub.rs` | ~300 | File-lock awareness → Claude Code's hooks system |
| `watcher.rs` | ~200 | File system watching → unnecessary |
| `anthropic.rs` | ~300 | Direct API backend → use Claude Code as the only backend |
| `openai_compat.rs` | ~200 | OpenAI compat backend → remove |
| `cli_agent.rs` | ~150 | Generic CLI agent → remove |
| `backend.rs` | ~200 | Backend trait abstraction → single concrete implementation |
| `session_export.rs` (both) | ~200 | Claude Code has `--resume` and session persistence |
| `ci.rs` (runner) | 1209 | CI integration → out of scope for thin version |
| `a2a.rs` (both) | ~1540 | Agent-to-Agent protocol → premature, remove |
| `consistency.rs` | ~400 | Cross-repo checks → simplify to gate |
| `convergence.rs` | ~300 | Failure pattern detection → Claude Code's memory handles this |
| `harness.rs` | ~1100 | Self-improving harness → future work, not core |
| `safety.rs` | ~300 | TCL/ASIL classification → documentation, not runtime |
| `sphinx_needs.rs` | ~200 | Requirements tracing → remove |
| `trust.rs` | ~300 | Trust boundaries → keep as config, remove runtime |
| `verification.rs` | ~989 | Tag-based verification → simplify |
| `watch.rs` (cli) | 1392 | TUI dashboard → web dashboard is better |
| **Total removed** | **~11,000+** | |

### SIMPLIFY

| Component | From | To |
|-----------|------|-----|
| `event.rs` | 1251 lines, 30+ event kinds | ~100 lines, 5 events: TaskClaimed, GatePassed, GateFailed, AgentStream, TaskMerged |
| `gate.rs` | 1415 lines | ~400 lines — just run commands, collect pass/fail |
| `parallel.rs` | 3935 lines (!) | ~800 lines — dispatch loop, invoke claude, parse stream, run gates |
| `dashboard.rs` | 2620 lines | ~800 lines — task list, approval buttons, live stream viewer |
| `lib.rs` (api) | 2961 lines | ~500 lines — REST endpoints + SSE |
| `main.rs` (cli) | 2533 lines | ~400 lines — run, task add/list/approve/reject, status |
| `role.rs` | ~200 lines | Remove — Claude Code's `--agent` flag replaces role system |
| `agent.rs` | ~200 lines | Remove — agent prompts go in `.claude/agents/*.md` |
| `checkpoint.rs` | ~300 lines | Remove — Claude Code's session persistence replaces |

---

## New Claude Code Integration Layer

Replace the entire `backend` trait + `subprocess` + `claude` + `worktree` +
`sandbox` stack with a single module:

```rust
/// Spawn a Claude Code session and stream its output.
///
/// Returns a stream of AgentEvents parsed from NDJSON.
pub async fn spawn_agent(
    task: &Task,
    repo: &RepoConfig,
    prompt: &str,
    budget_usd: f64,
) -> Result<(JoinHandle<AgentResult>, mpsc::Receiver<AgentEvent>)> {
    let mut cmd = Command::new("claude");
    cmd.arg("-p").arg(prompt)
       .arg("--output-format").arg("stream-json")
       .arg("--include-partial-messages")
       .arg("--worktree")                    // Claude creates + cleans worktree
       .arg("--permission-mode").arg("auto") // or bypassPermissions in sandbox
       .arg("--max-budget-usd").arg(budget_usd.to_string())
       .arg("--model").arg("claude-opus-4-6")
       .current_dir(&repo.path)
       .env_remove("CLAUDECODE")
       .env_remove("CLAUDE_CODE_ENTRYPOINT")
       .stdout(Stdio::piped());

    // Optional: resume previous session on retry
    if let Some(session_id) = &task.session_id {
        cmd.arg("--resume").arg(session_id);
    }

    // Optional: use custom agent definition
    if let Some(agent) = &task.agent {
        cmd.arg("--agent").arg(agent);
    }

    let child = cmd.spawn()?;
    let stdout = BufReader::new(child.stdout.take().unwrap());

    // Parse NDJSON stream into typed events
    let (tx, rx) = mpsc::channel(256);
    let handle = tokio::spawn(async move {
        let mut lines = stdout.lines();
        while let Some(line) = lines.next_line().await? {
            if let Ok(event) = serde_json::from_str::<StreamEvent>(&line) {
                match &event {
                    StreamEvent::Init { session_id, .. } => {
                        // Store session_id for resume on retry
                        tx.send(AgentEvent::SessionStarted(session_id)).await;
                    }
                    StreamEvent::Assistant { message } => {
                        for content in &message.content {
                            match content {
                                Content::ToolUse { name, input } => {
                                    tx.send(AgentEvent::ToolCall {
                                        tool: name.clone(),
                                        input: input.clone(),
                                    }).await;
                                }
                                Content::Text { text } => {
                                    tx.send(AgentEvent::Text(text.clone())).await;
                                }
                            }
                        }
                    }
                    StreamEvent::Result { total_cost_usd, result, .. } => {
                        return Ok(AgentResult {
                            output: result.clone(),
                            cost_usd: *total_cost_usd,
                            session_id: event.session_id().cloned(),
                        });
                    }
                }
            }
        }
    });

    Ok((handle, rx))
}
```

This single function replaces:
- `subprocess.rs` (550 lines)
- `claude.rs` (200 lines)
- `worktree.rs` (200 lines)
- `sandbox.rs` (781 lines)
- `shutdown.rs` (695 lines)
- `backend.rs` (200 lines)
- Half of `parallel.rs` (~2000 lines)

**~4,600 lines → ~150 lines.**

---

## New Pipeline (simplified parallel.rs)

```
loop {
    // 1. Claim next task (priority: RetryableFailed > Approved > Pending)
    let task = claim_next(&db)?;

    match task.status {
        Pending | RetryableFailed => {
            // IMPLEMENT: spawn Claude Code agent
            let (handle, events) = spawn_agent(&task, &repo, &prompt, budget).await?;

            // Forward events to dashboard via SSE
            while let Some(event) = events.recv().await {
                event_bus.emit(AgentEvent(task.id, event));
            }

            let result = handle.await?;
            if !result.has_changes() {
                task.status = Gate1Failed("no changes");
                continue;
            }

            // GATE 1: cargo test + clippy + fmt (deterministic, no AI)
            let gate1 = run_gate_checks(&repo)?;
            if !gate1.passed {
                task.status = Gate1Failed(gate1);
                continue;
            }

            // REVIEW: spawn Claude Code with reviewer agent
            let review = spawn_agent(&task, &repo, &review_prompt, 1.0).await?;

            // GATE 2: proof checks if configured
            let gate2 = run_proof_checks(&repo)?;

            // → AwaitingApproval (human reviews in dashboard)
            task.status = AwaitingApproval { gate1, review, gate2 };
        }

        Approved => {
            // INTEGRATE: merge to main (no AI needed, pure git)
            merge_to_main(&repo, &task.branch())?;
            run_integration_gate(&repos)?;  // cross-repo if configured
            task.status = Merged;
        }
    }
}
```

---

## Dashboard: Real-Time Agent Visibility

The new dashboard gets **live tool-call streams** for free:

```
┌─────────────────────────────────────────────────────┐
│ TASK-0051: Add chat injection                       │
│ Status: Implementing (3m 22s)     Cost: $0.42       │
│                                                     │
│ ┌─ Agent Activity ────────────────────────────────┐ │
│ │ 🔧 Read crates/thrum-api/src/dashboard.rs       │ │
│ │ 🔧 Grep "SSE" --type rust                      │ │
│ │ 💬 "I'll add a POST endpoint that sends..."     │ │
│ │ 🔧 Edit crates/thrum-api/src/lib.rs  [lines 45] │ │
│ │ 🔧 Bash cargo test --package thrum-api          │ │
│ │ ✅ Test passed                                   │ │
│ │ 🔧 Edit crates/thrum-api/src/dashboard.rs       │ │
│ │ ...                                    ▼ live   │ │
│ └─────────────────────────────────────────────────┘ │
├─────────────────────────────────────────────────────┤
│ TASK-0053: Streaming tool cards          Pending    │
│ TASK-0054: Inline config editing         Pending    │
└─────────────────────────────────────────────────────┘
```

Each `AgentEvent::ToolCall` from the stream-json output renders as a card.
Each `AgentEvent::Text` renders as agent commentary. No custom parsing of
Claude's internal format needed — the stream-json protocol gives us structured
events.

**Alternative**: For even richer visibility, use `claude remote-control`
per-agent and embed the claude.ai/code URLs in the dashboard as iframes
or links. You'd see the full Claude Code UI per agent.

---

## Migration Path

### Phase 1: Stream visibility (immediate value, ~2 days)

1. Change `claude.rs` to use `--output-format stream-json --include-partial-messages`
2. Parse NDJSON stream, extract tool_use/text/result events
3. Forward to event bus → SSE → dashboard
4. Dashboard renders live tool-call cards per agent
5. **Result**: You can see what every agent is doing in real-time

### Phase 2: Delegate worktree + sandbox (~1 day)

1. Add `--worktree` flag to claude invocation
2. Remove `worktree.rs`, `sandbox.rs`
3. Remove seatbelt profile generation
4. Claude Code manages worktree lifecycle

### Phase 3: Simplify pipeline (~3 days)

1. Remove `backend.rs` trait, `anthropic.rs`, `openai_compat.rs`, `cli_agent.rs`
2. Inline claude invocation directly in pipeline
3. Remove `shutdown.rs` PID tracking (Claude manages its own)
4. Remove agent prompt loading (use `--agent` flag or `.claude/agents/*.md`)
5. Add `--max-budget-usd` per task instead of manual budget tracking
6. Use Claude Code's `session_id` from init event for `--resume` on retries

### Phase 4: Cut dead weight (~2 days)

1. Remove `a2a.rs` (both crates), `ci.rs`, `sphinx_needs.rs`
2. Remove `harness.rs`, `convergence.rs`, `safety.rs`
3. Remove `consistency.rs` (fold into gate if needed)
4. Remove `coordination_hub.rs`, `watcher.rs`
5. Simplify `event.rs` to 5 core events
6. Remove `watch.rs` TUI (web dashboard is primary)

### Phase 5: Leverage Claude Code plugins (~1 day)

1. Create a `.claude/agents/implementer.md` with Thrum's agent prompt
2. Create a `.claude/agents/reviewer.md` with Thrum's reviewer prompt
3. Use `--agent implementer` and `--agent reviewer` instead of
   loading prompt files and `--system-prompt`
4. Consider creating a Thrum plugin for Claude Code's plugin system

---

## Ultra-Thin Variant: Agent Teams

Claude Code's agent teams (`CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1`) combine
tmux + worktree isolation to run multiple agents concurrently. Each teammate
gets its own tmux pane, its own git worktree, and coordination via hooks
(`TeammateIdle`, `TaskCompleted`).

This means Thrum's parallel dispatch engine (`parallel.rs` at ~3,935 lines)
can be replaced by a **task feeder** that:
1. Pops tasks from the durable queue
2. Invokes `claude -p --output-format stream-json --worktree` per task
3. Parses the stream for visibility
4. Runs deterministic gates after agent completion
5. Feeds approval results back

Both Thrum and agent teams are experimental — no reason to avoid the leaner
path. If agent teams stabilize (expected soon), Thrum can optionally delegate
concurrency entirely. Until then, Thrum manages its own tokio-spawned agents
using the same `claude -p` invocation.

### Line Count Projection (Ultra-Thin)

| Component | Original | Current | Thin | Ultra-Thin |
|-----------|----------|---------|------|------------|
| thrum-core | 13,977 | 13,859 | ~1,500 | ~1,200 |
| thrum-db | 4,130 | 2,647 | ~1,200 | ~800 |
| thrum-runner | 11,321 | 10,301 | ~1,200 | ~600 |
| thrum-api | 6,904 | 6,848 | ~1,800 | ~1,200 |
| thrum-cli | 4,008 | 3,879 | ~400 | ~300 |
| **Total** | **40,340** | **39,202** | **~6,100** | **~4,100** |

---

## Execution Progress

The migration happens by **rewriting the core**, then **deleting** what becomes
unreferenced. Not the reverse — removing modules first would break compilation.

### Step 1: ✅ New `claude_code.rs` integration (DONE)

Created `crates/thrum-runner/src/claude_code.rs` (~390 lines) with:
- `AgentConfig`, `AgentEvent`, `AgentResult`, `AgentHandle`, `AiResponse` types
- `spawn_agent()`: invokes `claude -p` with `--output-format stream-json`,
  parses NDJSON, streams typed events via mpsc channel
- `invoke_streaming()`: bridge that returns `AiResponse` for pipeline compat
- `load_agent_prompt()`: reads agent .md files, replaces `{{CLAUDE_MD}}`
- `health_check()`: runs `claude --version`

### Step 2: ✅ Delete old backend stack (DONE)

Deleted 5 modules (1,578 lines):
- `backend.rs` (618 LOC) — AiBackend trait, BackendRegistry, AiRequest
- `claude.rs` (385 LOC) — Claude CLI wrapper via subprocess
- `anthropic.rs` (193 LOC) — Anthropic Messages API
- `openai_compat.rs` (191 LOC) — OpenAI/Mistral/custom providers
- `cli_agent.rs` (191 LOC) — generic CLI agent wrapper

Also migrated `ci.rs::dispatch_ci_fixer()` and `main.rs::invoke_planner()`
to use `claude_code::invoke_streaming()`. Removed unused `async-openai` and
`reqwest` dependencies.

**Current LOC**: 39,202 (down from 40,340 — net -1,138)

### Step 3: Simplify deeply-integrated modules (IN PROGRESS)

Analysis revealed most thrum-core modules are deeply woven into the pipeline:
- `spec.rs`, `verification.rs`, `convergence.rs`, `harness.rs` → used by
  gate execution and task state
- `trust.rs`, `traceability.rs`, `memory.rs` → used by task, API, dashboard
- `telemetry.rs`, `a2a.rs` → used by CLI, API
- `subsample.rs` → used by gate.rs

Only `consistency.rs` and `safety.rs` are truly isolated (CLI-only). Mass
deletion would require cascading changes across all crates.

**Next actions**:
1. Simplify `parallel.rs` — remove sandbox profile creation, observer mode,
   and watcher setup that are no longer needed in the thin architecture
2. Remove `consistency.rs` and `safety.rs` with their CLI commands
3. Simplify `shutdown.rs` — the old ProcessTracker was designed for managing
   ClaudeCliBackend subprocesses; now it just needs startup recovery
4. Make `a2a.rs`, `sphinx_needs.rs`, `harness.rs` optional (feature-gated)

### Step 4: Simplify what remains (TODO)

- `event.rs`: 1,251 → ~100 lines (5 events)
- `gate.rs`: 1,415 → ~400 lines (just run commands)
- `dashboard.rs`: 2,620 → ~800 lines (task list, approval, live stream)
- `main.rs`: 2,533 → ~300 lines (run, task, status)

---

## What You Gain

1. **Visibility**: See every tool call, every file edit, every bash command
   in real-time on the dashboard
2. **Reliability**: Claude Code's worktree/sandbox/session management is
   battle-tested across millions of users. Our custom implementations had
   bugs (empty-branch false positive, stuck integrating, merge conflicts)
3. **Free upgrades**: Every Claude Code release improves your agents —
   memory, plugins, better prompting, performance
4. **Less maintenance**: 90% less code = 90% fewer bugs to fix
5. **Plugin ecosystem**: Use `/code-review`, `/feature-dev`, `security-guidance`
   hooks — all free
6. **Budget accuracy**: `total_cost_usd` from stream-json is the real cost,
   not our estimates

## What You Lose

1. **Backend flexibility**: No more swapping to OpenAI/Anthropic API directly.
   Claude Code is the only backend. (Acceptable — it's better anyway)
2. **Fine-grained process control**: Claude Code manages its own processes.
   Less control over timeout behavior. (Mitigated by `--max-budget-usd`)
3. **A2A protocol**: The agent-to-agent protocol gets removed. (Premature
   anyway — revisit when Claude Code's agent teams mature)
