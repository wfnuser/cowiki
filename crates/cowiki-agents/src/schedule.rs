//! Task states and the choice of the next task for a free worker.
use crate::plan::{Plan, Task};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    Pending,
    Running { worker: usize },
    Completed,
    Blocked { reason: String },
    Failed { reason: String },
}

impl Status {
    pub fn is_open(&self) -> bool {
        matches!(self, Status::Pending | Status::Running { .. })
    }
}

/// How ready work is chosen. `Static` and `NoDependencies` are the
/// comparison baselines; the coordinator itself is `Dependency`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    /// Ready queue over explicit dependencies, page write locks and handoffs.
    Dependency,
    /// Ablation: the same queue and locks, but dependencies do not gate order.
    NoDependencies,
    /// Tasks are dealt round-robin to workers once; each worker runs its own
    /// list in order. No dependency gating, no locks, no handoffs.
    Static,
}

pub struct Scheduler {
    pub plan: Plan,
    pub policy: Policy,
    pub workers: usize,
    status: BTreeMap<String, Status>,
    order: Vec<String>,
    /// Static allocation: worker -> queue of task ids.
    queues: Vec<Vec<String>>,
    pub attempts: BTreeMap<String, usize>,
}

impl Scheduler {
    pub fn new(plan: Plan, policy: Policy, workers: usize) -> Self {
        let workers = workers.max(1);
        let order: Vec<String> = plan.tasks.iter().map(|t| t.id.clone()).collect();
        let mut queues = vec![Vec::new(); workers];
        for (i, id) in order.iter().enumerate() {
            queues[i % workers].push(id.clone());
        }
        let status = order
            .iter()
            .map(|id| (id.clone(), Status::Pending))
            .collect();
        Self {
            plan,
            policy,
            workers,
            status,
            order,
            queues,
            attempts: BTreeMap::new(),
        }
    }

    pub fn status(&self, id: &str) -> Option<&Status> {
        self.status.get(id)
    }

    pub fn statuses(&self) -> impl Iterator<Item = (&String, &Status)> {
        self.order.iter().map(|id| (id, &self.status[id]))
    }

    pub fn task(&self, id: &str) -> &Task {
        self.plan.task(id).expect("scheduled task exists")
    }

    pub fn running(&self) -> usize {
        self.status
            .values()
            .filter(|s| matches!(s, Status::Running { .. }))
            .count()
    }

    pub fn is_finished(&self) -> bool {
        !self.status.values().any(Status::is_open)
    }

    fn locked_targets(&self) -> BTreeSet<&str> {
        self.status
            .iter()
            .filter(|(_, s)| matches!(s, Status::Running { .. }))
            .map(|(id, _)| self.task(id).target.as_str())
            .collect()
    }

    fn dependencies_done(&self, task: &Task) -> bool {
        task.depends_on
            .iter()
            .all(|d| self.status.get(d) == Some(&Status::Completed))
    }

    /// The next task `worker` should start, if any.
    pub fn next_for(&self, worker: usize) -> Option<String> {
        match self.policy {
            Policy::Static => self.queues[worker % self.workers]
                .iter()
                .find(|id| self.status[*id] == Status::Pending)
                .filter(|_| {
                    // A static worker runs its own list strictly in order.
                    !self.queues[worker % self.workers]
                        .iter()
                        .any(|id| matches!(self.status[id], Status::Running { .. }))
                })
                .cloned(),
            Policy::Dependency | Policy::NoDependencies => {
                let locked = self.locked_targets();
                self.order
                    .iter()
                    .filter(|id| self.status[*id] == Status::Pending)
                    .map(|id| self.task(id))
                    .find(|t| {
                        !locked.contains(t.target.as_str())
                            && (self.policy == Policy::NoDependencies || self.dependencies_done(t))
                    })
                    .map(|t| t.id.clone())
            }
        }
    }

    pub fn start(&mut self, id: &str, worker: usize) {
        *self.attempts.entry(id.to_string()).or_default() += 1;
        self.status
            .insert(id.to_string(), Status::Running { worker });
    }

    pub fn complete(&mut self, id: &str) {
        self.status.insert(id.to_string(), Status::Completed);
    }

    /// Put a task back for another attempt.
    pub fn retry(&mut self, id: &str) {
        self.status.insert(id.to_string(), Status::Pending);
    }

    /// Fail a task and block everything that transitively depends on it.
    /// Returns the newly blocked task ids.
    pub fn fail(&mut self, id: &str, reason: &str) -> Vec<String> {
        self.status.insert(
            id.to_string(),
            Status::Failed {
                reason: reason.to_string(),
            },
        );
        if self.policy == Policy::Static {
            return Vec::new();
        }
        let mut blocked = Vec::new();
        let mut frontier = vec![id.to_string()];
        while let Some(failed) = frontier.pop() {
            for task in &self.plan.tasks {
                if task.depends_on.contains(&failed) && self.status[&task.id] == Status::Pending {
                    self.status.insert(
                        task.id.clone(),
                        Status::Blocked {
                            reason: format!("depends on {failed}, which did not complete"),
                        },
                    );
                    blocked.push(task.id.clone());
                    frontier.push(task.id.clone());
                }
            }
        }
        blocked
    }

    /// Block every task that has not started, e.g. when the budget runs out.
    pub fn block_pending(&mut self, reason: &str) -> Vec<String> {
        let ids: Vec<String> = self
            .status
            .iter()
            .filter(|(_, s)| **s == Status::Pending)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            self.status.insert(
                id.clone(),
                Status::Blocked {
                    reason: reason.to_string(),
                },
            );
        }
        ids
    }

    /// Queue a bounded follow-up on the same page after `origin`. Pending
    /// dependents of `origin` wait for the follow-up as well.
    pub fn add_follow_up(&mut self, origin: &str, instruction: String) -> String {
        let source = self.task(origin).clone();
        let mut n = 1;
        let id = loop {
            let candidate = format!("{origin}-fix{n}");
            if !self.status.contains_key(&candidate) {
                break candidate;
            }
            n += 1;
        };
        for task in &mut self.plan.tasks {
            if task.depends_on.iter().any(|d| d == origin)
                && self.status.get(&task.id) == Some(&Status::Pending)
            {
                task.depends_on.push(id.clone());
            }
        }
        self.plan.tasks.push(Task {
            id: id.clone(),
            instruction,
            depends_on: vec![origin.to_string()],
            ..source
        });
        self.order.push(id.clone());
        let worker = self
            .queues
            .iter()
            .position(|q| q.iter().any(|t| t == origin))
            .unwrap_or(0);
        self.queues[worker].push(id.clone());
        self.status.insert(id.clone(), Status::Pending);
        id
    }

    /// Nothing can start and nothing is running, yet work remains.
    pub fn stalled(&self) -> bool {
        self.running() == 0
            && !self.is_finished()
            && (0..self.workers).all(|w| self.next_for(w).is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, target: &str, deps: &[&str]) -> Task {
        Task {
            id: id.into(),
            target: target.into(),
            section: None,
            instruction: "x".into(),
            sources: vec![],
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            requirements: vec!["R1".into()],
            done_when: vec!["x".into()],
        }
    }

    fn plan() -> Plan {
        // api -> {example, migration}; glossary is independent.
        Plan {
            tasks: vec![
                task("api", "api.md", &[]),
                task("example", "example.md", &["api"]),
                task("migration", "migration.md", &["api"]),
                task("glossary", "glossary.md", &[]),
            ],
        }
    }

    #[test]
    fn dependency_policy_waits_for_prerequisites_and_runs_independent_work() {
        let mut s = Scheduler::new(plan(), Policy::Dependency, 2);
        assert_eq!(s.next_for(0).as_deref(), Some("api"));
        s.start("api", 0);
        assert_eq!(s.next_for(1).as_deref(), Some("glossary"));
        s.start("glossary", 1);
        assert_eq!(s.next_for(0), None);
        s.complete("api");
        assert_eq!(s.next_for(0).as_deref(), Some("example"));
    }

    #[test]
    fn overlapping_writes_are_serialized() {
        let mut p = plan();
        p.tasks[3].target = "api.md".into();
        let mut s = Scheduler::new(p, Policy::Dependency, 2);
        s.start("api", 0);
        assert_eq!(s.next_for(1), None, "glossary writes api.md too");
    }

    #[test]
    fn failure_blocks_only_dependents() {
        let mut s = Scheduler::new(plan(), Policy::Dependency, 2);
        s.start("api", 0);
        let blocked = s.fail("api", "model error");
        assert_eq!(blocked, vec!["example", "migration"]);
        assert_eq!(s.next_for(0).as_deref(), Some("glossary"));
        s.start("glossary", 0);
        s.complete("glossary");
        assert!(s.is_finished());
    }

    #[test]
    fn no_dependency_ablation_ignores_order() {
        let mut s = Scheduler::new(plan(), Policy::NoDependencies, 2);
        s.start("api", 0);
        assert_eq!(s.next_for(1).as_deref(), Some("example"));
    }

    #[test]
    fn static_policy_runs_a_fixed_round_robin_allocation() {
        let mut s = Scheduler::new(plan(), Policy::Static, 2);
        // worker 0: api, migration; worker 1: example, glossary
        assert_eq!(s.next_for(0).as_deref(), Some("api"));
        assert_eq!(s.next_for(1).as_deref(), Some("example"));
        s.start("api", 0);
        assert_eq!(
            s.next_for(0),
            None,
            "a static worker runs one task at a time"
        );
        s.complete("api");
        assert_eq!(s.next_for(0).as_deref(), Some("migration"));
    }

    #[test]
    fn follow_up_holds_back_pending_dependents() {
        let mut s = Scheduler::new(plan(), Policy::Dependency, 2);
        s.start("api", 0);
        s.complete("api");
        let fix = s.add_follow_up("api", "repair".into());
        assert_eq!(fix, "api-fix1");
        assert_eq!(s.next_for(0).as_deref(), Some("glossary"));
        s.start("glossary", 0);
        assert_eq!(s.next_for(1).as_deref(), Some("api-fix1"), "example waits");
        s.start("api-fix1", 1);
        assert_eq!(s.next_for(0), None);
        s.complete("api-fix1");
        assert_eq!(s.next_for(0).as_deref(), Some("example"));
    }
}
