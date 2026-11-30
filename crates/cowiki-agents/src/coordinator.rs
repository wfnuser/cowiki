//! The M3 coordinator: an LLM planner splits a request into tasks, and two
//! editor agents carry them out with M1 (query, read, write) and M2
//! (governance check) as tools.
use crate::agent::{self, arg_str, arg_strings, Outcome, Run, Stopped, Toolbox};
use crate::ledger::{Budget, Ledger, LedgerSummary, Trace};
use crate::llm::{ChatModel, ToolSpec};
use crate::plan::{validate, Plan, Request, Task};
use crate::schedule::{Policy, Scheduler, Status};
use crate::wiki::{Finding, StagedWiki, WriteError};
use cowiki_knowledge::governance::Severity;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{mpsc, Mutex};

/// The configurations compared in the evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// One editor handles the whole request; no planner.
    Single,
    /// Planner, then a fixed round-robin allocation to two editors.
    Static,
    /// Planner, dependency-aware ready queue, handoffs and follow-ups.
    Coordinated,
    /// Ablation: as `Coordinated`, but dependencies do not gate order.
    NoDependencies,
}

impl Mode {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "single" => Self::Single,
            "static" => Self::Static,
            "coordinated" | "dependency" => Self::Coordinated,
            "no-deps" | "no_dependencies" => Self::NoDependencies,
            _ => return None,
        })
    }
    fn policy(self) -> Policy {
        match self {
            Self::Single | Self::Coordinated => Policy::Dependency,
            Self::Static => Policy::Static,
            Self::NoDependencies => Policy::NoDependencies,
        }
    }
    fn handoffs(self) -> bool {
        matches!(self, Self::Coordinated | Self::NoDependencies)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Config {
    pub mode: Mode,
    pub workers: usize,
    pub budget: Budget,
    pub planner_steps: usize,
    pub worker_steps: usize,
    pub single_steps: usize,
    /// Extra attempts after a model or transport failure.
    pub max_retries: usize,
    /// Follow-up tasks per original task when its editor reports outstanding
    /// issues.
    pub max_follow_ups: usize,
    pub search_tokens: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Coordinated,
            workers: 2,
            budget: Budget::default(),
            planner_steps: 16,
            worker_steps: 24,
            single_steps: 60,
            max_retries: 1,
            max_follow_ups: 1,
            search_tokens: 800,
        }
    }
}

/// What a finished task hands to the tasks that depend on it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handoff {
    pub task: String,
    pub target: String,
    pub summary: String,
    pub requirements_done: Vec<String>,
    pub outstanding: Vec<String>,
    pub citations: Vec<String>,
    /// Revision of the target page when the task finished.
    pub revision: Option<String>,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskReport {
    pub id: String,
    pub target: String,
    pub requirements: Vec<String>,
    pub depends_on: Vec<String>,
    pub status: Status,
    pub attempts: usize,
    pub handoff: Option<Handoff>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RequirementReport {
    pub id: String,
    /// `claimed`, `blocked`, `failed` or `missing`. Correctness is judged
    /// outside the coordinator against hidden labels.
    pub status: String,
    pub tasks: Vec<String>,
}

/// One task's change to one page: the page as the task found it and as it
/// left it. Used to measure lost updates and duplicate work.
#[derive(Debug, Clone, Serialize)]
pub struct Edit {
    pub task: String,
    pub actor: String,
    pub requirements: Vec<String>,
    pub page: String,
    pub before: Option<String>,
    pub after: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub request: String,
    pub mode: Mode,
    pub model: String,
    pub config: Config,
    pub plan: Option<Plan>,
    pub plan_errors: Vec<String>,
    pub tasks: Vec<TaskReport>,
    pub requirements: Vec<RequirementReport>,
    pub changed_pages: Vec<String>,
    /// Tasks that wrote each page (more than one may signal duplicate work).
    pub writers: BTreeMap<String, Vec<String>>,
    pub write_conflicts: usize,
    pub edits: Vec<Edit>,
    /// The same M2 check, run on the final staged wiki for every mode.
    pub final_findings: Vec<Finding>,
    pub protected_missing: Vec<String>,
    pub ledger: LedgerSummary,
    pub trace: Vec<crate::ledger::Event>,
    #[serde(skip)]
    pub staged: BTreeMap<String, String>,
}

const PLANNER_SYSTEM: &str = "You are the planner for a team of two wiki editors working on a Markdown knowledge base \
(Open Knowledge Format: YAML frontmatter with status, trust_tier, verified, scope, version, sources).\n\
Turn the editing request into a small task plan. Rules:\n\
- One task per page to change. A task writes only its `target`, which must be one of the permitted targets.\n\
- Only plan tasks for pages that actually need a change to satisfy a requirement.\n\
- Every requirement id must be served by at least one task. Do not give two independent tasks the same requirement on the same page.\n\
- Use `depends_on` when a task needs another task's result first, e.g. an example, summary, index or reference page that must reflect \
another page's updated content. Independent pages must not depend on each other, so they can run in parallel.\n\
- `instruction` tells the editor exactly what to change; `done_when` lists checkable conditions; `sources` lists the evidence pages.\n\
Inspect the wiki with the tools first, then call submit_plan. If the plan is rejected, fix every listed problem and submit again.";

const EDITOR_SYSTEM: &str = "You are a wiki editor in a team. You edit Markdown pages in Open Knowledge Format \
(YAML frontmatter followed by the body).\n\
Tools: list_pages, search (M1 hybrid search over the wiki), read_page, list_backlinks, write_page, check_edits (M2 governance check), finish.\n\
Rules:\n\
- Ground every changed statement in evidence from the wiki, preferring active, human_verified pages. Search results marked \
staged_edit come from other editors in this run, not from sources.\n\
- Write only the pages you are assigned. write_page replaces the whole page: keep the frontmatter and all unrelated text, and \
pass the revision you got from read_page. On a conflict, read the page again and reapply your change.\n\
- Keep every protected string verbatim. Do not change retired or redirect pages unless assigned.\n\
- If something you need does not exist in the wiki yet, do not keep searching for it: do what you can and list \
what is missing as outstanding.\n\
- After writing, call check_edits. Fix critical and warning findings you introduced where the evidence allows; list the rest \
as outstanding.\n\
- Finish with a short summary, the requirement ids you satisfied, outstanding issues, and the citations ([page.md:Lx-Ly]) you relied on.";

fn spec(name: &'static str, description: &'static str, parameters: Value) -> ToolSpec {
    ToolSpec {
        name,
        description,
        parameters,
    }
}

fn read_specs() -> Vec<ToolSpec> {
    vec![
        spec(
            "list_pages",
            "List every page path and title in the wiki.",
            json!({"type": "object", "properties": {}}),
        ),
        spec(
            "search",
            "M1 hybrid (lexical, vector and link-graph) search. Returns cited passages with page status and trust tier.",
            json!({"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}),
        ),
        spec(
            "read_page",
            "Read a page. Returns its revision and full text.",
            json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        ),
        spec(
            "list_backlinks",
            "List pages that link to a page.",
            json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        ),
    ]
}

/// The read-only M1 tools shared by planner and editors.
fn read_tool(
    wiki: &Mutex<StagedWiki>,
    search_tokens: usize,
    name: &str,
    args: &Value,
) -> Option<String> {
    let wiki = wiki.lock().unwrap();
    let result = match name {
        "list_pages" => wiki.list_pages().map(|pages| {
            pages
                .into_iter()
                .map(|(p, t)| format!("{p} — {t}"))
                .collect::<Vec<_>>()
                .join("\n")
        }),
        "search" => match arg_str(args, "query") {
            Err(e) => Ok(e),
            Ok(query) => wiki.search(query, search_tokens).map(|hits| {
                if hits.is_empty() {
                    return "no results".to_string();
                }
                hits.into_iter()
                    .map(|h| {
                        format!(
                            "{} ({}, {}{}) {}\n{}",
                            h.citation,
                            h.status,
                            h.trust_tier,
                            if h.staged_edit { ", staged_edit" } else { "" },
                            h.heading,
                            h.text
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            }),
        },
        "read_page" => match arg_str(args, "path") {
            Err(e) => Ok(e),
            Ok(path) => wiki.read(path).map(|page| match page {
                Some((text, rev)) => format!("revision: {rev}\n\n{text}"),
                None => {
                    format!("{path} does not exist (create it with write_page and no revision)")
                }
            }),
        },
        "list_backlinks" => match arg_str(args, "path") {
            Err(e) => Ok(e),
            Ok(path) => wiki.backlinks(path).map(|links| {
                if links.is_empty() {
                    "no backlinks".into()
                } else {
                    links.join("\n")
                }
            }),
        },
        _ => return None,
    };
    Some(result.unwrap_or_else(|e| format!("error: {e}")))
}

struct PlannerTools<'a> {
    wiki: &'a Mutex<StagedWiki>,
    request: &'a Request,
    trace: &'a Trace,
    search_tokens: usize,
    last_errors: Vec<String>,
}

impl Toolbox for PlannerTools<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = read_specs();
        specs.push(spec(
            "submit_plan",
            "Submit the task plan. It is validated; errors come back for you to fix.",
            json!({"type": "object", "properties": {"tasks": {"type": "array", "items": {
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "target": {"type": "string", "description": "the one page this task writes"},
                    "section": {"type": "string"},
                    "instruction": {"type": "string"},
                    "sources": {"type": "array", "items": {"type": "string"}},
                    "depends_on": {"type": "array", "items": {"type": "string"}},
                    "requirements": {"type": "array", "items": {"type": "string"}},
                    "done_when": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["id", "target", "instruction", "requirements", "done_when"]
            }}}, "required": ["tasks"]}),
        ));
        specs
    }

    fn call(&mut self, name: &str, args: &Value) -> Outcome {
        if let Some(text) = read_tool(self.wiki, self.search_tokens, name, args) {
            return Outcome::Continue(text);
        }
        if name != "submit_plan" {
            return Outcome::Continue(format!("error: unknown tool {name}"));
        }
        let plan: Plan = match serde_json::from_value(args.clone()) {
            Ok(plan) => plan,
            Err(e) => {
                self.last_errors = vec![format!("malformed plan: {e}")];
                return Outcome::Continue(format!("plan rejected: malformed plan: {e}"));
            }
        };
        match validate(&plan, self.request) {
            Ok(()) => {
                self.last_errors.clear();
                self.trace
                    .record("planner", Some("planning"), "plan_accepted", json!(plan));
                Outcome::Finish(json!(plan))
            }
            Err(errors) => {
                self.trace.record(
                    "planner",
                    Some("planning"),
                    "plan_rejected",
                    json!({"errors": errors}),
                );
                let text = format!("plan rejected:\n- {}", errors.join("\n- "));
                self.last_errors = errors;
                Outcome::Continue(text)
            }
        }
    }
}

struct EditorTools<'a> {
    wiki: &'a Mutex<StagedWiki>,
    trace: &'a Trace,
    actor: &'a str,
    task: &'a str,
    targets: BTreeSet<String>,
    search_tokens: usize,
    written: BTreeSet<String>,
}

impl Toolbox for EditorTools<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = read_specs();
        specs.extend([
            spec(
                "write_page",
                "Replace a page you are assigned with new full text. Pass the revision from read_page (omit only to create a new page).",
                json!({"type": "object", "properties": {
                    "path": {"type": "string"}, "content": {"type": "string"}, "revision": {"type": "string"}
                }, "required": ["path", "content"]}),
            ),
            spec(
                "check_edits",
                "M2 governance check of the pages you wrote: contradictions with verified pages, reintroduced retired claims, broken links and other issues your edits introduced.",
                json!({"type": "object", "properties": {}}),
            ),
            spec(
                "finish",
                "Report the task result.",
                json!({"type": "object", "properties": {
                    "summary": {"type": "string"},
                    "requirements_done": {"type": "array", "items": {"type": "string"}},
                    "outstanding": {"type": "array", "items": {"type": "string"}},
                    "citations": {"type": "array", "items": {"type": "string"}}
                }, "required": ["summary", "requirements_done"]}),
            ),
        ]);
        specs
    }

    fn call(&mut self, name: &str, args: &Value) -> Outcome {
        if let Some(text) = read_tool(self.wiki, self.search_tokens, name, args) {
            return Outcome::Continue(text);
        }
        match name {
            "write_page" => {
                let (path, content) = match (arg_str(args, "path"), arg_str(args, "content")) {
                    (Ok(p), Ok(c)) => (p, c),
                    (Err(e), _) | (_, Err(e)) => return Outcome::Continue(e),
                };
                if !self.targets.contains(path) {
                    return Outcome::Continue(format!(
                        "error: you may only write {}",
                        self.targets.iter().cloned().collect::<Vec<_>>().join(", ")
                    ));
                }
                let revision = args.get("revision").and_then(Value::as_str);
                let result = self.wiki.lock().unwrap().write(path, content, revision);
                match result {
                    Ok(rev) => {
                        self.written.insert(path.to_string());
                        self.trace.record(
                            self.actor,
                            Some(self.task),
                            "page_written",
                            json!({"path": path, "revision": rev}),
                        );
                        Outcome::Continue(format!("written; new revision {rev}"))
                    }
                    Err(WriteError::Conflict { current }) => {
                        self.trace.record(
                            self.actor,
                            Some(self.task),
                            "write_conflict",
                            json!({"path": path, "expected": revision, "current": current}),
                        );
                        Outcome::Continue(format!(
                            "conflict: {path} changed since you read it (current revision {current}). Read it again and reapply your change."
                        ))
                    }
                    Err(WriteError::Rejected(e)) => Outcome::Continue(format!("error: {e}")),
                }
            }
            "check_edits" => {
                let paths: Vec<String> = self.written.iter().cloned().collect();
                if paths.is_empty() {
                    return Outcome::Continue("you have not written any page yet".into());
                }
                let result = self.wiki.lock().unwrap().check(&paths);
                match result {
                    Ok(findings) => {
                        self.trace.record(
                            self.actor,
                            Some(self.task),
                            "m2_check",
                            json!({"paths": paths, "findings": findings.len()}),
                        );
                        if findings.is_empty() {
                            "no issues found".into()
                        } else {
                            findings
                                .iter()
                                .map(|f| {
                                    format!(
                                        "{:?} {} {}:{} {}{}",
                                        f.severity,
                                        f.code,
                                        f.path,
                                        f.line.unwrap_or(0),
                                        f.message,
                                        f.evidence
                                            .as_ref()
                                            .map(|e| format!(" (evidence {e})"))
                                            .unwrap_or_default()
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        }
                    }
                    Err(e) => format!("error: {e}"),
                }
                .into_continue()
            }
            "finish" => Outcome::Finish(args.clone()),
            other => Outcome::Continue(format!("error: unknown tool {other}")),
        }
    }
}

trait IntoContinue {
    fn into_continue(self) -> Outcome;
}

impl IntoContinue for String {
    fn into_continue(self) -> Outcome {
        Outcome::Continue(self)
    }
}

fn request_brief(request: &Request) -> String {
    let mut text = format!("Request: {}\n\nRequirements:\n", request.text);
    for r in &request.requirements {
        text.push_str(&format!("- {}: {}\n", r.id, r.text));
    }
    text.push_str(&format!(
        "\nPermitted targets: {}\n",
        request.permitted_targets.join(", ")
    ));
    if !request.sources.is_empty() {
        text.push_str(&format!("Source pages: {}\n", request.sources.join(", ")));
    }
    if !request.protected.is_empty() || !request.page_protected.is_empty() {
        text.push_str("Protected strings (keep verbatim, on their own page only):\n");
        for p in &request.protected {
            text.push_str(&format!("- {p}\n"));
        }
        for (page, strings) in &request.page_protected {
            for p in strings {
                text.push_str(&format!("- on {page}: {p}\n"));
            }
        }
    }
    text
}

fn task_brief(request: &Request, task: &Task, handoffs: &[Handoff]) -> String {
    let mut text = format!(
        "Overall request: {}\n\nYour task {}: {}\nTarget page: {}\n",
        request.text, task.id, task.instruction, task.target
    );
    if let Some(section) = &task.section {
        text.push_str(&format!("Section: {section}\n"));
    }
    text.push_str("Requirements served:\n");
    for id in &task.requirements {
        let detail = request
            .requirements
            .iter()
            .find(|r| &r.id == id)
            .map_or("", |r| r.text.as_str());
        text.push_str(&format!("- {id}: {detail}\n"));
    }
    text.push_str("Done when:\n");
    for c in &task.done_when {
        text.push_str(&format!("- {c}\n"));
    }
    if !task.sources.is_empty() {
        text.push_str(&format!("Evidence pages: {}\n", task.sources.join(", ")));
    }
    let protected = request.protected_on(&task.target);
    if !protected.is_empty() {
        text.push_str(&format!(
            "Protected strings on {} (keep verbatim):\n",
            task.target
        ));
        for p in protected {
            text.push_str(&format!("- {p}\n"));
        }
    }
    if !handoffs.is_empty() {
        text.push_str("\nHandoffs from finished upstream tasks:\n");
        for h in handoffs {
            text.push_str(&format!(
                "- {} on {} (revision {}): {}\n  satisfied: {}\n  citations: {}\n  outstanding: {}\n",
                h.task,
                h.target,
                h.revision.as_deref().unwrap_or("none"),
                h.summary,
                h.requirements_done.join(", "),
                h.citations.join(" "),
                if h.outstanding.is_empty() {
                    "none".to_string()
                } else {
                    h.outstanding.join("; ")
                }
            ));
        }
    }
    text
}

struct Job {
    worker: usize,
    task: String,
    result: Result<Value, Stopped>,
}

pub fn run(
    request: &Request,
    wiki: StagedWiki,
    model: &dyn ChatModel,
    config: &Config,
) -> Result<Report, String> {
    let ledger = Ledger::new(config.budget);
    let trace = Trace::default();
    run_shared(request, wiki, model, config, &ledger, &trace, "")
}

/// Run one request against a ledger and trace that may be shared with other
/// requests of a batch. `prefix` (e.g. `U2/`) names this request's actors
/// and tasks.
pub fn run_shared(
    request: &Request,
    wiki: StagedWiki,
    model: &dyn ChatModel,
    config: &Config,
    ledger: &Ledger,
    trace: &Trace,
    prefix: &str,
) -> Result<Report, String> {
    let (ledger, trace) = (ledger, trace);
    let wiki = Mutex::new(wiki);
    let planner_actor = format!("{prefix}planner");
    let planning_phase = format!("{prefix}planning");
    let mut plan_errors = Vec::new();

    let plan = if config.mode == Mode::Single {
        Some(Plan {
            tasks: vec![Task {
                id: format!("{prefix}all"),
                target: request
                    .permitted_targets
                    .first()
                    .cloned()
                    .unwrap_or_default(),
                section: None,
                instruction:
                    "Carry out the whole request: change every permitted page that needs it.".into(),
                sources: request.sources.clone(),
                depends_on: vec![],
                requirements: request.requirements.iter().map(|r| r.id.clone()).collect(),
                done_when: vec!["every requirement is satisfied".into()],
            }],
        })
    } else {
        let mut tools = PlannerTools {
            wiki: &wiki,
            request,
            trace,
            search_tokens: config.search_tokens,
            last_errors: Vec::new(),
        };
        let run = Run {
            model,
            ledger,
            trace,
            actor: &planner_actor,
            phase: &planning_phase,
            max_steps: config.planner_steps,
            use_reserve: false,
            finish_tool: "submit_plan",
        };
        match agent::run(&run, PLANNER_SYSTEM, &request_brief(request), &mut tools) {
            Ok(value) => serde_json::from_value(value).ok(),
            Err(stopped) => {
                trace.record(
                    &planner_actor,
                    Some(&planning_phase),
                    "planning_failed",
                    json!({"reason": stopped.reason}),
                );
                plan_errors = tools.last_errors.clone();
                plan_errors.push(stopped.reason);
                None
            }
        }
    };

    let mut scheduler = plan.clone().map(|p| {
        Scheduler::new(
            p,
            config.mode.policy(),
            if config.mode == Mode::Single {
                1
            } else {
                config.workers
            },
        )
    });
    let mut handoffs: BTreeMap<String, Handoff> = BTreeMap::new();
    let mut follow_ups: BTreeMap<String, usize> = BTreeMap::new();
    // Pages each running task may write, as they were when it started.
    let mut before: BTreeMap<String, BTreeMap<String, Option<String>>> = BTreeMap::new();
    let mut edits: Vec<Edit> = Vec::new();

    if let Some(scheduler) = scheduler.as_mut() {
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel::<Job>();
            let mut idle: Vec<usize> = (0..scheduler.workers).collect();
            loop {
                // Hand ready work to idle editors.
                let mut i = 0;
                while i < idle.len() {
                    let worker = idle[i];
                    let Some(id) = scheduler.next_for(worker) else {
                        i += 1;
                        continue;
                    };
                    idle.remove(i);
                    scheduler.start(&id, worker);
                    let task = scheduler.task(&id).clone();
                    let upstream: Vec<Handoff> = if config.mode.handoffs() {
                        task.depends_on
                            .iter()
                            .filter_map(|d| handoffs.get(d).cloned())
                            .collect()
                    } else {
                        Vec::new()
                    };
                    trace.record(
                        &format!("{prefix}worker-{worker}"),
                        Some(&id),
                        "task_started",
                        json!({"target": task.target, "handoffs": upstream.iter().map(|h| &h.task).collect::<Vec<_>>()}),
                    );
                    let targets: BTreeSet<String> = if config.mode == Mode::Single {
                        request.permitted_targets.iter().cloned().collect()
                    } else {
                        BTreeSet::from([task.target.clone()])
                    };
                    {
                        let w = wiki.lock().unwrap();
                        before.insert(
                            id.clone(),
                            targets
                                .iter()
                                .map(|p| (p.clone(), w.read(p).ok().flatten().map(|(t, _)| t)))
                                .collect(),
                        );
                    }
                    let brief = if config.mode == Mode::Single {
                        format!(
                            "{}\nWork through every requirement yourself.",
                            request_brief(request)
                        )
                    } else {
                        task_brief(request, &task, &upstream)
                    };
                    let tx = tx.clone();
                    let wiki = &wiki;
                    let use_reserve = id.contains("-fix");
                    let max_steps = if config.mode == Mode::Single {
                        config.single_steps
                    } else {
                        config.worker_steps
                    };
                    let search_tokens = config.search_tokens;
                    scope.spawn(move || {
                        let actor = format!("{prefix}worker-{worker}");
                        let mut tools = EditorTools {
                            wiki,
                            trace,
                            actor: &actor,
                            task: &id,
                            targets,
                            search_tokens,
                            written: BTreeSet::new(),
                        };
                        let run = Run {
                            model,
                            ledger,
                            trace,
                            actor: &actor,
                            phase: &id,
                            max_steps,
                            use_reserve,
                            finish_tool: "finish",
                        };
                        let result = agent::run(&run, EDITOR_SYSTEM, &brief, &mut tools);
                        let _ = tx.send(Job {
                            worker,
                            task: id,
                            result,
                        });
                    });
                }
                if scheduler.running() == 0 {
                    if !scheduler.is_finished() {
                        let blocked = scheduler
                            .block_pending("no task can start (unmet dependencies or budget)");
                        trace.record(
                            &format!("{prefix}coordinator"),
                            None,
                            "stalled",
                            json!({"blocked": blocked}),
                        );
                    }
                    break;
                }
                let job = rx.recv().expect("a running task reports back");
                idle.push(job.worker);
                idle.sort_unstable();
                let actor = format!("{prefix}worker-{}", job.worker);
                if let Some(pages) = before.remove(&job.task) {
                    let w = wiki.lock().unwrap();
                    let requirements = scheduler.task(&job.task).requirements.clone();
                    for (page, old) in pages {
                        if let Some((now, _)) = w.read(&page).ok().flatten() {
                            if old.as_deref() != Some(now.as_str()) {
                                edits.push(Edit {
                                    task: job.task.clone(),
                                    actor: actor.clone(),
                                    requirements: requirements.clone(),
                                    page,
                                    before: old,
                                    after: now,
                                });
                            }
                        }
                    }
                }
                match job.result {
                    Ok(value) => {
                        let task = scheduler.task(&job.task).clone();
                        let current = wiki.lock().unwrap().read(&task.target).ok().flatten();
                        let changed = wiki.lock().unwrap().base_text(&task.target)
                            != current.as_ref().map(|(t, _)| t.as_str());
                        let handoff = Handoff {
                            task: job.task.clone(),
                            target: task.target.clone(),
                            summary: value
                                .get("summary")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            requirements_done: request
                                .normalize_requirements(&arg_strings(&value, "requirements_done")),
                            outstanding: arg_strings(&value, "outstanding"),
                            citations: arg_strings(&value, "citations"),
                            revision: current.map(|(_, rev)| rev),
                            changed,
                        };
                        trace.record(&actor, Some(&job.task), "task_completed", json!(handoff));
                        scheduler.complete(&job.task);
                        let origin = job
                            .task
                            .split("-fix")
                            .next()
                            .unwrap_or(&job.task)
                            .to_string();
                        // Route M2 findings back to the page's task: a bounded
                        // follow-up runs only when the edited page still has
                        // critical or warning issues.
                        let unresolved: Vec<String> = if config.mode.handoffs() {
                            wiki.lock()
                                .unwrap()
                                .check(std::slice::from_ref(&task.target))
                                .unwrap_or_default()
                                .into_iter()
                                .filter(|f| f.severity != Severity::Info)
                                .map(|f| {
                                    format!(
                                        "{} at {}:{}: {}",
                                        f.code,
                                        f.path,
                                        f.line.unwrap_or(0),
                                        f.message
                                    )
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let used = follow_ups.entry(origin.clone()).or_default();
                        if !unresolved.is_empty() && *used < config.max_follow_ups {
                            *used += 1;
                            let instruction = format!(
                                "Follow up on {} for {}: the M2 governance check still reports these issues on the page. \
                                 Fix them where the verified pages support a fix; otherwise list them as outstanding: {}",
                                job.task,
                                task.target,
                                unresolved.join("; ")
                            );
                            let fix = scheduler.add_follow_up(&job.task, instruction);
                            trace.record(
                                "coordinator",
                                Some(&fix),
                                "follow_up",
                                json!({"from": job.task, "m2": unresolved}),
                            );
                        }
                        handoffs.insert(job.task, handoff);
                    }
                    Err(stopped) => {
                        let budget = stopped.reason.contains("budget exhausted");
                        // Only transient model or transport errors are retried.
                        let transient = stopped.reason.starts_with("model call failed");
                        let attempts = scheduler.attempts.get(&job.task).copied().unwrap_or(0);
                        if transient && attempts <= config.max_retries {
                            trace.record(
                                &actor,
                                Some(&job.task),
                                "task_retry",
                                json!({"reason": stopped.reason}),
                            );
                            scheduler.retry(&job.task);
                        } else {
                            trace.record(
                                &actor,
                                Some(&job.task),
                                "task_failed",
                                json!({"reason": stopped.reason}),
                            );
                            let blocked = scheduler.fail(&job.task, &stopped.reason);
                            if !blocked.is_empty() {
                                trace.record(
                                    "coordinator",
                                    None,
                                    "blocked",
                                    json!({"tasks": blocked, "by": job.task}),
                                );
                            }
                            if budget {
                                let blocked = scheduler.block_pending(&stopped.reason);
                                trace.record(
                                    "coordinator",
                                    None,
                                    "budget_exhausted",
                                    json!({"blocked": blocked}),
                                );
                            }
                        }
                    }
                }
            }
        });
    }

    let wiki = wiki.into_inner().unwrap();
    let changed_pages = wiki.changed_pages()?;
    let final_findings = wiki.check(&changed_pages)?;
    let all_pages = wiki.all_pages()?;
    let mut protected_missing: Vec<String> = request
        .protected
        .iter()
        .filter(|p| !all_pages.values().any(|text| text.contains(p.as_str())))
        .cloned()
        .collect();
    for (page, strings) in &request.page_protected {
        let text = all_pages.get(page).map(String::as_str).unwrap_or("");
        protected_missing.extend(
            strings
                .iter()
                .filter(|p| !text.contains(p.as_str()))
                .map(|p| format!("{page}: {p}")),
        );
    }

    let mut tasks = Vec::new();
    let mut requirements = Vec::new();
    if let Some(scheduler) = &scheduler {
        for (id, status) in scheduler.statuses() {
            let task = scheduler.task(id);
            tasks.push(TaskReport {
                id: id.clone(),
                target: task.target.clone(),
                requirements: task.requirements.clone(),
                depends_on: task.depends_on.clone(),
                status: status.clone(),
                attempts: scheduler.attempts.get(id).copied().unwrap_or(0),
                handoff: handoffs.get(id).cloned(),
            });
        }
    }
    for r in &request.requirements {
        let serving: Vec<&TaskReport> = tasks
            .iter()
            .filter(|t| t.requirements.contains(&r.id))
            .collect();
        let status = if serving.iter().any(|t| {
            t.status == Status::Completed
                && t.handoff
                    .as_ref()
                    .is_some_and(|h| h.requirements_done.contains(&r.id))
        }) {
            "claimed"
        } else if serving
            .iter()
            .any(|t| matches!(t.status, Status::Blocked { .. }))
        {
            "blocked"
        } else if serving
            .iter()
            .any(|t| matches!(t.status, Status::Failed { .. }))
        {
            "failed"
        } else {
            "missing"
        };
        requirements.push(RequirementReport {
            id: r.id.clone(),
            status: status.into(),
            tasks: serving.iter().map(|t| t.id.clone()).collect(),
        });
    }
    let events = trace.events();
    let mut writers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for e in events.iter().filter(|e| e.kind == "page_written") {
        let path = e.detail["path"].as_str().unwrap_or_default().to_string();
        let task = e.task.clone().unwrap_or_default();
        let entry = writers.entry(path).or_default();
        if !entry.contains(&task) {
            entry.push(task);
        }
    }
    Ok(Report {
        request: request.id.clone(),
        mode: config.mode,
        model: model.name(),
        config: config.clone(),
        plan: scheduler.map(|s| s.plan),
        plan_errors,
        tasks,
        requirements,
        changed_pages,
        writers,
        write_conflicts: events.iter().filter(|e| e.kind == "write_conflict").count(),
        edits,
        final_findings,
        protected_missing,
        ledger: ledger.summary(),
        trace: events,
        staged: wiki.staged()?,
    })
}
