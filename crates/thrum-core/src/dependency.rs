//! Task dependency graph, topological ordering, and conflict detection.
//!
//! Provides:
//! 1. **Dependency graph** — DAG of task prerequisites with cycle detection.
//! 2. **Topological ordering** — dispatch tasks in dependency order.
//! 3. **Batch barriers** — group tasks into batches that must all complete
//!    before the next batch starts.
//! 4. **Post-merge compilation checks** — verify the repo still compiles
//!    after parallel merges before dispatching the next batch.
//! 5. **Conflict analysis** — predict file-level conflicts between tasks
//!    based on their planned file lists (from specs/plans).

use crate::task::{Task, TaskId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

// ---------------------------------------------------------------------------
// Dependency types
// ---------------------------------------------------------------------------

/// The kind of dependency between two tasks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DependencyKind {
    /// Task B must not start until task A is merged.
    /// This is the default / most common kind.
    MustFinishBefore,
    /// Soft dependency: task B *should* run after A, but can proceed if A
    /// is stuck. The engine emits a warning but does not block dispatch.
    SoftOrder,
}

impl Default for DependencyKind {
    fn default() -> Self {
        Self::MustFinishBefore
    }
}

/// A single dependency edge: "this task depends on `prerequisite`".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskDependency {
    /// The prerequisite task that must finish first.
    pub prerequisite: TaskId,
    /// What kind of dependency this is.
    #[serde(default)]
    pub kind: DependencyKind,
}

impl TaskDependency {
    pub fn hard(prerequisite: TaskId) -> Self {
        Self {
            prerequisite,
            kind: DependencyKind::MustFinishBefore,
        }
    }

    pub fn soft(prerequisite: TaskId) -> Self {
        Self {
            prerequisite,
            kind: DependencyKind::SoftOrder,
        }
    }
}

// ---------------------------------------------------------------------------
// Batch barrier
// ---------------------------------------------------------------------------

/// A batch barrier groups tasks so that all tasks in a batch must complete
/// (reach Merged status) before tasks in the next batch are dispatched.
///
/// Barriers create sync points after parallel merges, enabling post-merge
/// compilation checks before the next wave of work.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchBarrier {
    /// Unique name for this barrier (e.g. "phase-1", "foundation").
    pub name: String,
    /// Ordering index: lower = earlier. Tasks in batch 0 must all finish
    /// before batch 1 starts.
    pub order: u32,
    /// When this barrier was created.
    pub created_at: DateTime<Utc>,
}

impl BatchBarrier {
    pub fn new(name: impl Into<String>, order: u32) -> Self {
        Self {
            name: name.into(),
            order,
            created_at: Utc::now(),
        }
    }
}

// ---------------------------------------------------------------------------
// Post-merge check result
// ---------------------------------------------------------------------------

/// Result of a post-merge compilation check between batch dispatches.
///
/// After a batch of parallel tasks is merged, the engine runs the repo's
/// build command to verify no cross-references are broken (e.g. the
/// convergence module issue from the task description).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostMergeCheck {
    /// Which repo was checked.
    pub repo: crate::task::RepoName,
    /// Whether the build succeeded.
    pub passed: bool,
    /// Stdout/stderr from the build.
    pub output: String,
    /// How long the check took.
    pub duration_secs: f64,
    /// Which batch just completed (if batch barriers are in use).
    pub after_batch: Option<String>,
    /// When the check ran.
    pub checked_at: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// Conflict prediction
// ---------------------------------------------------------------------------

/// A predicted file conflict between two tasks that haven't started yet.
///
/// Unlike [`FileConflict`](crate::coordination::FileConflict) which detects
/// conflicts at runtime between running agents, this predicts conflicts
/// based on planned file lists from task specs/plans.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictedConflict {
    /// The overlapping file path.
    pub path: std::path::PathBuf,
    /// First task that plans to touch this file.
    pub task_a: TaskId,
    /// Second task that plans to touch this file.
    pub task_b: TaskId,
    /// Severity: how likely is this to cause a real merge conflict?
    pub severity: ConflictSeverity,
}

/// How severe a predicted conflict is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictSeverity {
    /// Both tasks modify the same file — likely merge conflict.
    High,
    /// One task creates a file the other modifies — possible conflict.
    Medium,
    /// Both tasks read/reference the same file — probably fine.
    Low,
}

// ---------------------------------------------------------------------------
// Dependency graph
// ---------------------------------------------------------------------------

/// A directed acyclic graph of task dependencies.
///
/// Pure data structure — no async, no persistence. Built from a snapshot
/// of tasks and used for ordering decisions.
#[derive(Debug, Default)]
pub struct DependencyGraph {
    /// Adjacency list: task_id → set of tasks it depends on.
    deps: HashMap<i64, HashSet<i64>>,
    /// Reverse adjacency: task_id → set of tasks that depend on it.
    rdeps: HashMap<i64, HashSet<i64>>,
    /// All known task IDs.
    nodes: HashSet<i64>,
}

impl DependencyGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a dependency graph from a list of tasks.
    pub fn from_tasks(tasks: &[Task]) -> Self {
        let mut graph = Self::new();
        for task in tasks {
            graph.nodes.insert(task.id.0);
            for dep in &task.depends_on {
                graph.add_edge(task.id.0, dep.prerequisite.0);
            }
        }
        graph
    }

    /// Add a dependency edge: `dependent` depends on `prerequisite`.
    pub fn add_edge(&mut self, dependent: i64, prerequisite: i64) {
        self.nodes.insert(dependent);
        self.nodes.insert(prerequisite);
        self.deps.entry(dependent).or_default().insert(prerequisite);
        self.rdeps
            .entry(prerequisite)
            .or_default()
            .insert(dependent);
    }

    /// Check if a specific task has all its dependencies satisfied.
    ///
    /// A dependency is "satisfied" if the prerequisite task is in the
    /// `completed` set (i.e., it has reached Merged status).
    pub fn is_ready(&self, task_id: i64, completed: &HashSet<i64>) -> bool {
        match self.deps.get(&task_id) {
            None => true,
            Some(prerequisites) => prerequisites.iter().all(|p| completed.contains(p)),
        }
    }

    /// Get all tasks that are ready to run (all dependencies satisfied).
    pub fn ready_tasks(&self, completed: &HashSet<i64>) -> Vec<i64> {
        self.nodes
            .iter()
            .filter(|id| !completed.contains(id) && self.is_ready(**id, completed))
            .copied()
            .collect()
    }

    /// Detect cycles using DFS with coloring.
    ///
    /// Returns `Some(cycle)` with the cycle path if a cycle exists,
    /// or `None` if the graph is a valid DAG.
    pub fn find_cycle(&self) -> Option<Vec<i64>> {
        // 0 = white (unvisited), 1 = gray (in progress), 2 = black (done)
        let mut colors: HashMap<i64, u8> = self.nodes.iter().map(|&id| (id, 0u8)).collect();
        let mut path = Vec::new();

        for &node in &self.nodes {
            if colors[&node] == 0 && self.dfs_cycle(node, &mut colors, &mut path) {
                return Some(path);
            }
        }
        None
    }

    /// DFS helper for cycle detection.
    /// Colors: 0 = white (unvisited), 1 = gray (in progress), 2 = black (done).
    fn dfs_cycle(&self, node: i64, colors: &mut HashMap<i64, u8>, path: &mut Vec<i64>) -> bool {
        colors.insert(node, 1); // gray
        path.push(node);

        if let Some(deps) = self.deps.get(&node) {
            for &dep in deps {
                match colors.get(&dep).copied() {
                    Some(1) => {
                        // Found a back edge — cycle detected
                        path.push(dep);
                        return true;
                    }
                    Some(0) | None => {
                        if self.dfs_cycle(dep, colors, path) {
                            return true;
                        }
                    }
                    _ => {
                        // Already fully explored (black), no cycle through this node
                    }
                }
            }
        }

        colors.insert(node, 2); // black
        path.pop();
        false
    }

    /// Topological sort using Kahn's algorithm.
    ///
    /// Returns tasks in an order where all dependencies come before dependents.
    /// Returns `Err` with the remaining nodes if a cycle exists.
    pub fn topological_sort(&self) -> Result<Vec<i64>, Vec<i64>> {
        // In our model: deps[A] = {B, C} means A depends on B and C.
        // In topo sort terms, edges go B→A and C→A, so in_degree[A] += 1 for each.
        let mut in_degree: HashMap<i64, usize> = HashMap::new();
        for &node in &self.nodes {
            in_degree.entry(node).or_insert(0);
        }
        for (&dependent, prerequisites) in &self.deps {
            *in_degree.entry(dependent).or_insert(0) += prerequisites.len();
        }

        let mut queue: VecDeque<i64> = in_degree
            .iter()
            .filter(|&(_, &deg)| deg == 0)
            .map(|(&id, _)| id)
            .collect();

        // Sort the initial queue for deterministic ordering
        let mut sorted_queue: Vec<i64> = queue.drain(..).collect();
        sorted_queue.sort();
        queue.extend(sorted_queue);

        let mut result = Vec::new();

        while let Some(node) = queue.pop_front() {
            result.push(node);

            // For each task that depends on `node`, decrement its in-degree
            if let Some(dependents) = self.rdeps.get(&node) {
                let mut ready: Vec<i64> = Vec::new();
                for &dependent in dependents {
                    if let Some(deg) = in_degree.get_mut(&dependent) {
                        *deg -= 1;
                        if *deg == 0 {
                            ready.push(dependent);
                        }
                    }
                }
                // Sort for deterministic ordering
                ready.sort();
                queue.extend(ready);
            }
        }

        if result.len() == self.nodes.len() {
            Ok(result)
        } else {
            // Remaining nodes are in a cycle
            let in_result: HashSet<i64> = result.iter().copied().collect();
            let remaining: Vec<i64> = self
                .nodes
                .iter()
                .filter(|id| !in_result.contains(id))
                .copied()
                .collect();
            Err(remaining)
        }
    }

    /// Get the direct dependencies (prerequisites) for a task.
    pub fn prerequisites(&self, task_id: i64) -> Vec<i64> {
        self.deps
            .get(&task_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Get the direct dependents (tasks that depend on this one).
    pub fn dependents(&self, task_id: i64) -> Vec<i64> {
        self.rdeps
            .get(&task_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Number of tasks in the graph.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Number of dependency edges.
    pub fn edge_count(&self) -> usize {
        self.deps.values().map(|s| s.len()).sum()
    }
}

// ---------------------------------------------------------------------------
// Conflict predictor
// ---------------------------------------------------------------------------

/// Predicts file-level conflicts between tasks based on their planned file lists.
///
/// Uses the file lists from task specs/plans (if available) to detect
/// potential overlaps before tasks are dispatched.
pub fn predict_conflicts(tasks: &[Task]) -> Vec<PredictedConflict> {
    let mut file_to_tasks: HashMap<String, Vec<&Task>> = HashMap::new();

    for task in tasks {
        if let Some(ref spec) = task.spec {
            for file in &spec.design.affected_files {
                file_to_tasks.entry(file.clone()).or_default().push(task);
            }
        }
    }

    let mut conflicts = Vec::new();

    for (path, touching_tasks) in &file_to_tasks {
        if touching_tasks.len() < 2 {
            continue;
        }

        // Generate all pairs
        for i in 0..touching_tasks.len() {
            for j in (i + 1)..touching_tasks.len() {
                let a = touching_tasks[i];
                let b = touching_tasks[j];

                // Only flag conflicts for tasks in the same repo
                if a.repo != b.repo {
                    continue;
                }

                conflicts.push(PredictedConflict {
                    path: std::path::PathBuf::from(path),
                    task_a: a.id.clone(),
                    task_b: b.id.clone(),
                    severity: ConflictSeverity::High,
                });
            }
        }
    }

    conflicts
}

/// Check whether two tasks in the same batch should be serialized
/// because they have overlapping planned file lists.
pub fn tasks_have_file_overlap(task_a: &Task, task_b: &Task) -> bool {
    if task_a.repo != task_b.repo {
        return false;
    }

    let files_a: HashSet<_> = task_a
        .spec
        .as_ref()
        .map(|s| s.design.affected_files.iter().collect::<HashSet<_>>())
        .unwrap_or_default();

    let files_b: HashSet<_> = task_b
        .spec
        .as_ref()
        .map(|s| s.design.affected_files.iter().collect::<HashSet<_>>())
        .unwrap_or_default();

    !files_a.is_disjoint(&files_b)
}

// ---------------------------------------------------------------------------
// Batch scheduling
// ---------------------------------------------------------------------------

/// Given a set of tasks with batch barriers, return the tasks eligible
/// for dispatch in the current batch.
///
/// Tasks without a batch barrier are always eligible (they're "unbarriered").
/// Tasks with a barrier are only eligible if all tasks in earlier batches
/// have completed.
pub fn eligible_for_dispatch(tasks: &[Task], completed_ids: &HashSet<i64>) -> Vec<TaskId> {
    // Separate tasks by batch
    let mut unbatched = Vec::new();
    let mut batches: HashMap<u32, Vec<&Task>> = HashMap::new();

    for task in tasks {
        if completed_ids.contains(&task.id.0) {
            continue;
        }
        match &task.batch_barrier {
            Some(barrier) => {
                batches.entry(barrier.order).or_default().push(task);
            }
            None => unbatched.push(task.id.clone()),
        }
    }

    // Find the lowest incomplete batch
    let mut batch_orders: Vec<u32> = batches.keys().copied().collect();
    batch_orders.sort();

    let mut eligible = unbatched;

    for order in batch_orders {
        let batch_tasks = &batches[&order];

        // Check if all tasks in previous batches are complete
        let all_in_this_batch: Vec<i64> = batch_tasks.iter().map(|t| t.id.0).collect();

        // Check if any task in this batch is still incomplete
        let batch_incomplete = all_in_this_batch
            .iter()
            .any(|id| !completed_ids.contains(id));

        if batch_incomplete {
            // This batch is the current active one — add its tasks to eligible
            for task in batch_tasks {
                if !completed_ids.contains(&task.id.0) {
                    eligible.push(task.id.clone());
                }
            }
            // Don't include any later batches
            break;
        }
        // This batch is complete, move to the next one
    }

    eligible
}

// ---------------------------------------------------------------------------
// Display helpers
// ---------------------------------------------------------------------------

impl std::fmt::Display for DependencyKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DependencyKind::MustFinishBefore => write!(f, "hard"),
            DependencyKind::SoftOrder => write!(f, "soft"),
        }
    }
}

impl std::fmt::Display for ConflictSeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConflictSeverity::High => write!(f, "high"),
            ConflictSeverity::Medium => write!(f, "medium"),
            ConflictSeverity::Low => write!(f, "low"),
        }
    }
}

impl std::fmt::Display for BatchBarrier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "batch[{}] order={}", self.name, self.order)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{RepoName, Task};

    fn make_task(id: i64) -> Task {
        let mut task = Task::new(RepoName::new("test"), format!("Task {id}"), "desc".into());
        task.id = TaskId(id);
        task
    }

    fn make_task_with_deps(id: i64, deps: Vec<i64>) -> Task {
        let mut task = make_task(id);
        task.depends_on = deps
            .into_iter()
            .map(|d| TaskDependency::hard(TaskId(d)))
            .collect();
        task
    }

    #[test]
    fn empty_graph_has_no_cycles() {
        let graph = DependencyGraph::new();
        assert!(graph.find_cycle().is_none());
    }

    #[test]
    fn linear_chain_no_cycle() {
        let tasks = vec![
            make_task(1),
            make_task_with_deps(2, vec![1]),
            make_task_with_deps(3, vec![2]),
        ];
        let graph = DependencyGraph::from_tasks(&tasks);
        assert!(graph.find_cycle().is_none());
        assert_eq!(graph.node_count(), 3);
        assert_eq!(graph.edge_count(), 2);
    }

    #[test]
    fn cycle_detected() {
        let mut graph = DependencyGraph::new();
        graph.add_edge(1, 2);
        graph.add_edge(2, 3);
        graph.add_edge(3, 1);
        assert!(graph.find_cycle().is_some());
    }

    #[test]
    fn topological_sort_linear() {
        let tasks = vec![
            make_task(1),
            make_task_with_deps(2, vec![1]),
            make_task_with_deps(3, vec![2]),
        ];
        let graph = DependencyGraph::from_tasks(&tasks);
        let order = graph.topological_sort().unwrap();
        assert_eq!(order, vec![1, 2, 3]);
    }

    #[test]
    fn topological_sort_diamond() {
        // 1 → 2, 1 → 3, 2 → 4, 3 → 4
        let tasks = vec![
            make_task(1),
            make_task_with_deps(2, vec![1]),
            make_task_with_deps(3, vec![1]),
            make_task_with_deps(4, vec![2, 3]),
        ];
        let graph = DependencyGraph::from_tasks(&tasks);
        let order = graph.topological_sort().unwrap();

        // 1 must come before 2 and 3; 2 and 3 must come before 4
        let pos = |id: i64| order.iter().position(|&x| x == id).unwrap();
        assert!(pos(1) < pos(2));
        assert!(pos(1) < pos(3));
        assert!(pos(2) < pos(4));
        assert!(pos(3) < pos(4));
    }

    #[test]
    fn topological_sort_cycle_returns_err() {
        let mut graph = DependencyGraph::new();
        graph.add_edge(1, 2);
        graph.add_edge(2, 1);
        assert!(graph.topological_sort().is_err());
    }

    #[test]
    fn is_ready_no_deps() {
        let graph = DependencyGraph::from_tasks(&[make_task(1)]);
        assert!(graph.is_ready(1, &HashSet::new()));
    }

    #[test]
    fn is_ready_deps_not_met() {
        let tasks = vec![make_task(1), make_task_with_deps(2, vec![1])];
        let graph = DependencyGraph::from_tasks(&tasks);
        assert!(!graph.is_ready(2, &HashSet::new()));
    }

    #[test]
    fn is_ready_deps_met() {
        let tasks = vec![make_task(1), make_task_with_deps(2, vec![1])];
        let graph = DependencyGraph::from_tasks(&tasks);
        let completed: HashSet<i64> = [1].into();
        assert!(graph.is_ready(2, &completed));
    }

    #[test]
    fn ready_tasks_filters_correctly() {
        let tasks = vec![make_task(1), make_task_with_deps(2, vec![1]), make_task(3)];
        let graph = DependencyGraph::from_tasks(&tasks);

        let ready = graph.ready_tasks(&HashSet::new());
        assert!(ready.contains(&1));
        assert!(ready.contains(&3));
        assert!(!ready.contains(&2));

        let ready_after = graph.ready_tasks(&[1].into());
        assert!(ready_after.contains(&2));
        assert!(ready_after.contains(&3));
    }

    #[test]
    fn prerequisites_and_dependents() {
        let tasks = vec![
            make_task(1),
            make_task_with_deps(2, vec![1]),
            make_task_with_deps(3, vec![1]),
        ];
        let graph = DependencyGraph::from_tasks(&tasks);

        assert!(graph.prerequisites(1).is_empty());
        let mut deps_of_2 = graph.prerequisites(2);
        deps_of_2.sort();
        assert_eq!(deps_of_2, vec![1]);

        let mut dependents_of_1 = graph.dependents(1);
        dependents_of_1.sort();
        assert_eq!(dependents_of_1, vec![2, 3]);
    }

    #[test]
    fn batch_barrier_display() {
        let barrier = BatchBarrier::new("phase-1", 0);
        let s = barrier.to_string();
        assert!(s.contains("phase-1"));
        assert!(s.contains("order=0"));
    }

    #[test]
    fn eligible_for_dispatch_unbatched() {
        let tasks = vec![make_task(1), make_task(2), make_task(3)];
        let eligible = eligible_for_dispatch(&tasks, &HashSet::new());
        assert_eq!(eligible.len(), 3);
    }

    #[test]
    fn eligible_for_dispatch_respects_batch_order() {
        let mut t1 = make_task(1);
        t1.batch_barrier = Some(BatchBarrier::new("batch-0", 0));
        let mut t2 = make_task(2);
        t2.batch_barrier = Some(BatchBarrier::new("batch-0", 0));
        let mut t3 = make_task(3);
        t3.batch_barrier = Some(BatchBarrier::new("batch-1", 1));

        let tasks = vec![t1, t2, t3];

        // Only batch-0 tasks should be eligible
        let eligible = eligible_for_dispatch(&tasks, &HashSet::new());
        let eligible_ids: HashSet<i64> = eligible.iter().map(|t| t.0).collect();
        assert!(eligible_ids.contains(&1));
        assert!(eligible_ids.contains(&2));
        assert!(!eligible_ids.contains(&3));

        // After batch-0 completes, batch-1 tasks become eligible
        let completed: HashSet<i64> = [1, 2].into();
        let eligible_after = eligible_for_dispatch(&tasks, &completed);
        let eligible_ids: HashSet<i64> = eligible_after.iter().map(|t| t.0).collect();
        assert!(eligible_ids.contains(&3));
    }

    #[test]
    fn predict_conflicts_same_file() {
        use std::path::PathBuf;

        let mut t1 = make_task(1);
        t1.spec = Some(crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/lib.rs".into(), "src/main.rs".into()],
                ..Default::default()
            },
            ..crate::spec::Spec::default()
        });

        let mut t2 = make_task(2);
        t2.spec = Some(crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/lib.rs".into(), "src/other.rs".into()],
                ..Default::default()
            },
            ..crate::spec::Spec::default()
        });

        let conflicts = predict_conflicts(&[t1, t2]);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, PathBuf::from("src/lib.rs"));
    }

    #[test]
    fn predict_conflicts_different_repos_no_conflict() {
        let mut t1 = Task::new(RepoName::new("loom"), "Task 1".into(), "d".into());
        t1.id = TaskId(1);
        t1.spec = Some(crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/lib.rs".into()],
                ..Default::default()
            },
            ..crate::spec::Spec::default()
        });

        let mut t2 = Task::new(RepoName::new("synth"), "Task 2".into(), "d".into());
        t2.id = TaskId(2);
        t2.spec = Some(crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/lib.rs".into()],
                ..Default::default()
            },
            ..crate::spec::Spec::default()
        });

        let conflicts = predict_conflicts(&[t1, t2]);
        assert!(conflicts.is_empty());
    }

    #[test]
    fn tasks_have_file_overlap_true() {
        let mut t1 = make_task(1);
        t1.spec = Some(crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/lib.rs".into()],
                ..Default::default()
            },
            ..crate::spec::Spec::default()
        });

        let mut t2 = make_task(2);
        t2.spec = Some(crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/lib.rs".into()],
                ..Default::default()
            },
            ..crate::spec::Spec::default()
        });

        assert!(tasks_have_file_overlap(&t1, &t2));
    }

    #[test]
    fn tasks_have_file_overlap_false() {
        let mut t1 = make_task(1);
        t1.spec = Some(crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/foo.rs".into()],
                ..Default::default()
            },
            ..crate::spec::Spec::default()
        });

        let mut t2 = make_task(2);
        t2.spec = Some(crate::spec::Spec {
            design: crate::spec::DesignSpec {
                affected_files: vec!["src/bar.rs".into()],
                ..Default::default()
            },
            ..crate::spec::Spec::default()
        });

        assert!(!tasks_have_file_overlap(&t1, &t2));
    }

    #[test]
    fn dependency_kind_display() {
        assert_eq!(DependencyKind::MustFinishBefore.to_string(), "hard");
        assert_eq!(DependencyKind::SoftOrder.to_string(), "soft");
    }

    #[test]
    fn conflict_severity_display() {
        assert_eq!(ConflictSeverity::High.to_string(), "high");
        assert_eq!(ConflictSeverity::Medium.to_string(), "medium");
        assert_eq!(ConflictSeverity::Low.to_string(), "low");
    }
}
