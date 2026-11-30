//! Editing requests, task plans and the deterministic checks a plan must pass
//! before any worker runs.
use cowiki_knowledge::governance::eligible_concept;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// One stated requirement of a request. Agents see it; hidden evaluation
/// labels live outside this crate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Requirement {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    /// What the human asked for, in their words.
    pub text: String,
    pub requirements: Vec<Requirement>,
    /// Pages that may be written. Everything else in the wiki is read-only.
    pub permitted_targets: Vec<String>,
    /// Strings that must survive verbatim somewhere in the final wiki.
    #[serde(default)]
    pub protected: Vec<String>,
    /// Strings that must survive verbatim on a particular page.
    #[serde(default)]
    pub page_protected: BTreeMap<String, Vec<String>>,
    /// Pages the requester points to as sources of truth.
    #[serde(default)]
    pub sources: Vec<String>,
    /// ISO date used by M2 for expiry checks.
    pub as_of: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    /// The single page this task may write.
    pub target: String,
    #[serde(default)]
    pub section: Option<String>,
    pub instruction: String,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Ids of the request requirements this task serves.
    pub requirements: Vec<String>,
    /// Checkable conditions that mean the task is complete.
    pub done_when: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Plan {
    pub tasks: Vec<Task>,
}

impl Request {
    /// Protected strings an editor of `page` must keep.
    pub fn protected_on(&self, page: &str) -> Vec<&str> {
        self.protected
            .iter()
            .chain(self.page_protected.get(page).into_iter().flatten())
            .map(String::as_str)
            .collect()
    }

    /// Map whatever an agent reported (`"R1"`, `"R1: text"`, `"r1"`) to the
    /// request's requirement ids, dropping anything unknown.
    pub fn normalize_requirements(&self, reported: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for item in reported {
            let token: String = item
                .trim()
                .chars()
                .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
                .collect();
            if let Some(r) = self
                .requirements
                .iter()
                .find(|r| r.id.eq_ignore_ascii_case(&token))
            {
                if !out.contains(&r.id) {
                    out.push(r.id.clone());
                }
            }
        }
        out
    }
}

impl Plan {
    pub fn task(&self, id: &str) -> Option<&Task> {
        self.tasks.iter().find(|t| t.id == id)
    }
}

/// Every problem found, in a stable order, so the planner can fix all of them
/// in one retry.
pub fn validate(plan: &Plan, request: &Request) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if plan.tasks.is_empty() {
        errors.push("missing field: the plan has no tasks".to_string());
    }
    let permitted: BTreeSet<&str> = request
        .permitted_targets
        .iter()
        .map(String::as_str)
        .collect();
    let known_requirements: BTreeSet<&str> =
        request.requirements.iter().map(|r| r.id.as_str()).collect();
    let mut ids = BTreeSet::new();
    for task in &plan.tasks {
        let name = if task.id.trim().is_empty() {
            "<unnamed>"
        } else {
            &task.id
        };
        for (field, empty) in [
            ("id", task.id.trim().is_empty()),
            ("target", task.target.trim().is_empty()),
            ("instruction", task.instruction.trim().is_empty()),
            ("requirements", task.requirements.is_empty()),
            ("done_when", task.done_when.is_empty()),
        ] {
            if empty {
                errors.push(format!("missing field: task {name} has no {field}"));
            }
        }
        if !task.id.trim().is_empty() && !ids.insert(task.id.as_str()) {
            errors.push(format!("duplicate task id: {name}"));
        }
        if !task.target.trim().is_empty() {
            if !eligible_concept(&task.target) {
                errors.push(format!(
                    "invalid target: task {name} targets {} which is not a concept page path",
                    task.target
                ));
            } else if !permitted.contains(task.target.as_str()) {
                errors.push(format!(
                    "invalid target: task {name} targets {} which the request does not permit",
                    task.target
                ));
            }
        }
        for requirement in &task.requirements {
            if !known_requirements.contains(requirement.as_str()) {
                errors.push(format!(
                    "unknown requirement: task {name} names {requirement}"
                ));
            }
        }
    }
    for task in &plan.tasks {
        for dep in &task.depends_on {
            if dep == &task.id {
                errors.push(format!("dependency cycle: {} -> {}", task.id, task.id));
            } else if !ids.contains(dep.as_str()) {
                errors.push(format!(
                    "unknown dependency: task {} depends on {dep}",
                    task.id
                ));
            }
        }
    }
    // The same requirement on the same page assigned twice is duplicate work
    // unless one task explicitly builds on the other.
    let mut owners: BTreeMap<(&str, &str), Vec<&str>> = BTreeMap::new();
    for task in &plan.tasks {
        for requirement in &task.requirements {
            owners
                .entry((task.target.as_str(), requirement.as_str()))
                .or_default()
                .push(task.id.as_str());
        }
    }
    for ((target, requirement), tasks) in owners {
        for (i, a) in tasks.iter().enumerate() {
            for b in &tasks[i + 1..] {
                if !depends_transitively(plan, a, b) && !depends_transitively(plan, b, a) {
                    errors.push(format!(
                        "duplicate assignment: tasks {a} and {b} both serve {requirement} on {target}"
                    ));
                }
            }
        }
    }
    let covered: BTreeSet<&str> = plan
        .tasks
        .iter()
        .flat_map(|t| t.requirements.iter().map(String::as_str))
        .collect();
    for requirement in &request.requirements {
        if !covered.contains(requirement.id.as_str()) {
            errors.push(format!(
                "uncovered requirement: no task serves {}",
                requirement.id
            ));
        }
    }
    // A task whose requirements or instruction name another planned page
    // needs that page's result first: it must depend on the task writing it.
    let requirement_text: BTreeMap<&str, &str> = request
        .requirements
        .iter()
        .map(|r| (r.id.as_str(), r.text.as_str()))
        .collect();
    for task in &plan.tasks {
        let mut mentioned = task.instruction.clone();
        for id in &task.requirements {
            if let Some(text) = requirement_text.get(id.as_str()) {
                // A requirement names its own page first; only later mentions count.
                let rest = text.strip_prefix(task.target.as_str()).unwrap_or(text);
                mentioned.push(' ');
                mentioned.push_str(rest);
            }
        }
        for other in &plan.tasks {
            if other.id == task.id || other.target == task.target {
                continue;
            }
            if mentioned.contains(other.target.as_str())
                && !depends_transitively(plan, &task.id, &other.id)
                && !depends_transitively(plan, &other.id, &task.id)
            {
                errors.push(format!(
                    "missing dependency: task {} refers to {} which task {} writes; add {} to its depends_on",
                    task.id, other.target, other.id, other.id
                ));
            }
        }
    }
    if let Some(cycle) = find_cycle(plan) {
        errors.push(format!("dependency cycle: {}", cycle.join(" -> ")));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// True when `task` reaches `ancestor` through `depends_on` edges.
pub fn depends_transitively(plan: &Plan, task: &str, ancestor: &str) -> bool {
    let mut stack = vec![task];
    let mut seen = BTreeSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(t) = plan.task(id) else { continue };
        for dep in &t.depends_on {
            if dep == ancestor {
                return true;
            }
            stack.push(dep);
        }
    }
    false
}

/// The first cycle found, as a closed path such as `a -> b -> a`. Self loops
/// and unknown dependencies are reported separately.
pub fn find_cycle(plan: &Plan) -> Option<Vec<String>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        New,
        Open,
        Done,
    }
    let index: BTreeMap<&str, usize> = plan
        .tasks
        .iter()
        .enumerate()
        .map(|(i, t)| (t.id.as_str(), i))
        .collect();
    let mut marks = vec![Mark::New; plan.tasks.len()];
    fn visit(
        plan: &Plan,
        index: &BTreeMap<&str, usize>,
        marks: &mut Vec<Mark>,
        path: &mut Vec<usize>,
        node: usize,
    ) -> Option<Vec<String>> {
        marks[node] = Mark::Open;
        path.push(node);
        for dep in &plan.tasks[node].depends_on {
            let Some(&next) = index.get(dep.as_str()) else {
                continue;
            };
            if next == node {
                continue;
            }
            match marks[next] {
                Mark::Open => {
                    let start = path.iter().position(|&n| n == next).unwrap_or(0);
                    let mut cycle: Vec<String> = path[start..]
                        .iter()
                        .map(|&n| plan.tasks[n].id.clone())
                        .collect();
                    cycle.push(plan.tasks[next].id.clone());
                    return Some(cycle);
                }
                Mark::New => {
                    if let Some(cycle) = visit(plan, index, marks, path, next) {
                        return Some(cycle);
                    }
                }
                Mark::Done => {}
            }
        }
        path.pop();
        marks[node] = Mark::Done;
        None
    }
    for start in 0..plan.tasks.len() {
        if marks[start] == Mark::New {
            if let Some(cycle) = visit(plan, &index, &mut marks, &mut Vec::new(), start) {
                return Some(cycle);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn request() -> Request {
        Request {
            id: "r".into(),
            text: "Update the guide".into(),
            requirements: vec![
                Requirement {
                    id: "R1".into(),
                    text: "api".into(),
                },
                Requirement {
                    id: "R2".into(),
                    text: "example".into(),
                },
            ],
            permitted_targets: vec!["api.md".into(), "example.md".into()],
            protected: vec![],
            page_protected: BTreeMap::new(),
            sources: vec![],
            as_of: "2026-11-29".into(),
        }
    }

    fn task(id: &str, target: &str, req: &str, deps: &[&str]) -> Task {
        Task {
            id: id.into(),
            target: target.into(),
            section: None,
            instruction: "do it".into(),
            sources: vec![],
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            requirements: vec![req.into()],
            done_when: vec!["done".into()],
        }
    }

    #[test]
    fn normalizes_reported_requirements() {
        let reported = [
            "R1: api.md: text".to_string(),
            "r2".into(),
            "R1".into(),
            "R9".into(),
        ];
        assert_eq!(request().normalize_requirements(&reported), ["R1", "R2"]);
    }

    #[test]
    fn accepts_a_linked_plan() {
        let plan = Plan {
            tasks: vec![
                task("t1", "api.md", "R1", &[]),
                task("t2", "example.md", "R2", &["t1"]),
            ],
        };
        assert_eq!(validate(&plan, &request()), Ok(()));
    }

    #[test]
    fn reports_every_defect() {
        let mut bad = task("t3", "secret.md", "R9", &["nope"]);
        bad.done_when.clear();
        let plan = Plan {
            tasks: vec![
                task("t1", "api.md", "R1", &[]),
                task("t2", "api.md", "R1", &[]),
                bad,
                task("t4", "../escape.md", "R1", &["t1"]),
            ],
        };
        let errors = validate(&plan, &request()).unwrap_err().join("\n");
        for needle in [
            "missing field: task t3 has no done_when",
            "invalid target: task t3 targets secret.md which the request does not permit",
            "invalid target: task t4 targets ../escape.md which is not a concept page path",
            "unknown requirement: task t3 names R9",
            "unknown dependency: task t3 depends on nope",
            "duplicate assignment: tasks t1 and t2 both serve R1 on api.md",
            "uncovered requirement: no task serves R2",
        ] {
            assert!(errors.contains(needle), "missing {needle:?} in\n{errors}");
        }
    }

    #[test]
    fn repeated_work_with_a_dependency_is_a_follow_up_not_a_duplicate() {
        let plan = Plan {
            tasks: vec![
                task("t1", "api.md", "R1", &[]),
                task("t2", "example.md", "R2", &["t1"]),
                task("t3", "api.md", "R1", &["t2"]),
            ],
        };
        assert_eq!(validate(&plan, &request()), Ok(()));
    }

    #[test]
    fn a_task_that_names_another_planned_page_must_depend_on_it() {
        let mut req = request();
        req.requirements[1].text = "example.md: quote the Key rule of api.md".into();
        let mut plan = Plan {
            tasks: vec![
                task("t1", "api.md", "R1", &[]),
                task("t2", "example.md", "R2", &[]),
            ],
        };
        let errors = validate(&plan, &req).unwrap_err();
        assert_eq!(
            errors,
            ["missing dependency: task t2 refers to api.md which task t1 writes; add t1 to its depends_on"]
        );
        plan.tasks[1].depends_on.push("t1".into());
        assert_eq!(validate(&plan, &req), Ok(()));
    }

    #[test]
    fn names_the_cycle() {
        let plan = Plan {
            tasks: vec![
                task("a", "api.md", "R1", &["c"]),
                task("b", "example.md", "R2", &["a"]),
                task("c", "example.md", "R2", &["b"]),
            ],
        };
        let errors = validate(&plan, &request()).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e == "dependency cycle: a -> c -> b -> a"),
            "{errors:?}"
        );
    }
}
