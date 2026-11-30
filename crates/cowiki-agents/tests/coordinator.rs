//! End-to-end runs with a scripted model standing in for the LLM.
use cowiki_agents::coordinator::{run, Config, Mode, Report};
use cowiki_agents::ledger::Budget;
use cowiki_agents::llm::{call, Message, ScriptedModel};
use cowiki_agents::plan::{Request, Requirement};
use cowiki_agents::schedule::Status;
use cowiki_agents::wiki::StagedWiki;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;

fn page(title: &str, verified: bool, body: &str) -> String {
    format!(
        "---\ntype: guide\ntitle: \"{title}\"\nstatus: active\ntrust_tier: {}\nverified: {verified}\nscope: tool\nversion: \"2.0\"\n---\n\n# {title}\n\n{body}\n",
        if verified { "human_verified" } else { "editorial" }
    )
}

fn wiki() -> StagedWiki {
    StagedWiki::from_pages(
        BTreeMap::from([
            (
                "release-2.0.md".into(),
                page("Release 2.0", true, "The default timeout is 30 seconds."),
            ),
            (
                "timeouts.md".into(),
                page("Timeouts", false, "The default timeout is 10 seconds."),
            ),
            (
                "examples.md".into(),
                page(
                    "Examples",
                    false,
                    "Keep this sentence.\n\nSee [Timeouts](timeouts.md).",
                ),
            ),
        ]),
        "2026-11-29",
    )
    .unwrap()
}

fn request() -> Request {
    Request {
        id: "timeouts-2.0".into(),
        text: "Update the timeout pages for release 2.0.".into(),
        requirements: vec![
            Requirement {
                id: "R1".into(),
                text: "timeouts.md states the 2.0 default".into(),
            },
            Requirement {
                id: "R2".into(),
                text: "examples.md mentions the new default".into(),
            },
        ],
        permitted_targets: vec!["timeouts.md".into(), "examples.md".into()],
        protected: vec![],
        page_protected: BTreeMap::from([(
            "examples.md".to_string(),
            vec!["Keep this sentence.".to_string()],
        )]),
        sources: vec!["release-2.0.md".into()],
        as_of: "2026-11-29".into(),
    }
}

fn good_plan() -> Value {
    json!({"tasks": [
        {"id": "t1", "target": "timeouts.md", "instruction": "state the 30 second default",
         "requirements": ["R1"], "done_when": ["says 30 seconds"], "sources": ["release-2.0.md"]},
        {"id": "t2", "target": "examples.md", "instruction": "mention the default", "depends_on": ["t1"],
         "requirements": ["R2"], "done_when": ["mentions 30 seconds"]}
    ]})
}

fn edit(target: &str, text: &str) -> String {
    match target {
        "timeouts.md" => text.replace("10 seconds", "30 seconds"),
        _ => text.replace(
            "See [Timeouts]",
            "The examples use the 30 second default. See [Timeouts]",
        ),
    }
}

fn last_tool_text(messages: &[Message]) -> &str {
    messages
        .iter()
        .rev()
        .find(|m| m.role == "tool")
        .and_then(|m| m.content.as_deref())
        .unwrap_or("")
}

/// Editor script: read, write, check, finish — for each assigned target.
fn editor(messages: &[Message], briefs: &Mutex<Vec<String>>) -> Message {
    let brief = messages[1].content.clone().unwrap_or_default();
    let targets: Vec<&str> = if brief.contains("Work through every requirement") {
        vec!["timeouts.md", "examples.md"]
    } else {
        let line = brief
            .lines()
            .find(|l| l.starts_with("Target page: "))
            .unwrap();
        vec![line.trim_start_matches("Target page: ")]
    };
    let step = messages.iter().filter(|m| m.role == "assistant").count();
    if step == 0 {
        briefs.lock().unwrap().push(brief.clone());
    }
    let n = step / 2;
    if n < targets.len() {
        let target = targets[n];
        return if step % 2 == 0 {
            call(&format!("c{step}"), "read_page", json!({"path": target}))
        } else {
            let text = last_tool_text(messages);
            let rev = text
                .lines()
                .next()
                .unwrap()
                .trim_start_matches("revision: ");
            let body = text.split_once("\n\n").unwrap().1;
            call(
                &format!("c{step}"),
                "write_page",
                json!({"path": target, "content": edit(target, body), "revision": rev}),
            )
        };
    }
    if step == targets.len() * 2 {
        return call("check", "check_edits", json!({}));
    }
    // Agents sometimes echo the requirement text; the coordinator keeps the id.
    let done: Vec<String> = ["R1", "R2"]
        .into_iter()
        .filter(|r| brief.contains(&format!("- {r}:")))
        .map(|r| format!("{r}: done"))
        .collect();
    call(
        "fin",
        "finish",
        json!({"summary": format!("updated {}", targets.join(", ")), "requirements_done": done,
               "citations": ["[release-2.0.md:L12-L12]"]}),
    )
}

fn scripted(plans: Vec<Value>, briefs: &Mutex<Vec<String>>) -> impl Fn(&[Message]) -> Message + '_ {
    let plans = Mutex::new(plans.into_iter());
    move |messages: &[Message]| {
        let system = messages[0].content.as_deref().unwrap();
        if system.starts_with("You are the planner") {
            let plan = plans
                .lock()
                .unwrap()
                .next()
                .expect("planner asked for another plan");
            call("p", "submit_plan", plan)
        } else {
            editor(messages, briefs)
        }
    }
}

fn execute(mode: Mode, plans: Vec<Value>, budget: Option<Budget>) -> (Report, Vec<String>) {
    let briefs = Mutex::new(Vec::new());
    let model = ScriptedModel(scripted(plans, &briefs));
    let mut config = Config {
        mode,
        ..Config::default()
    };
    if let Some(budget) = budget {
        config.budget = budget;
    }
    let report = run(&request(), wiki(), &model, &config).unwrap();
    drop(model);
    (report, briefs.into_inner().unwrap())
}

fn kinds(report: &Report) -> Vec<String> {
    report
        .trace
        .iter()
        .map(|e| format!("{}:{}", e.kind, e.task.clone().unwrap_or_default()))
        .collect()
}

#[test]
fn coordinated_run_orders_dependencies_and_hands_off() {
    let (report, briefs) = execute(Mode::Coordinated, vec![good_plan()], None);
    let statuses: Vec<_> = report
        .requirements
        .iter()
        .map(|r| r.status.as_str())
        .collect();
    assert_eq!(statuses, ["claimed", "claimed"]);
    assert_eq!(report.changed_pages, ["examples.md", "timeouts.md"]);
    assert!(
        report.final_findings.is_empty(),
        "{:#?}",
        report.final_findings
    );
    assert!(report.protected_missing.is_empty());
    let events = kinds(&report);
    let t1_done = events
        .iter()
        .position(|e| e == "task_completed:t1")
        .unwrap();
    let t2_start = events.iter().position(|e| e == "task_started:t2").unwrap();
    assert!(t1_done < t2_start, "{events:?}");
    let t2_brief = briefs
        .iter()
        .find(|b| b.contains("Target page: examples.md"))
        .unwrap();
    assert!(t2_brief.contains("Handoffs from finished upstream tasks"));
    assert!(t2_brief.contains("t1 on timeouts.md"));
    assert!(report.ledger.total.tokens() > 0);
    assert_eq!(
        report.ledger.by_actor.len(),
        2,
        "planner plus one or two editors"
    );
    assert!(report.ledger.by_phase.contains_key("planning"));
}

#[test]
fn static_baseline_runs_without_handoffs() {
    let (report, briefs) = execute(Mode::Static, vec![good_plan()], None);
    assert!(report.tasks.iter().all(|t| t.status == Status::Completed));
    assert!(briefs.iter().all(|b| !b.contains("Handoffs")));
    let workers: Vec<_> = report
        .trace
        .iter()
        .filter(|e| e.kind == "task_started")
        .map(|e| e.actor.clone())
        .collect();
    assert_eq!(workers, ["worker-0", "worker-1"], "round-robin allocation");
}

#[test]
fn single_agent_baseline_needs_no_planner() {
    let (report, _) = execute(Mode::Single, vec![], None);
    assert_eq!(report.tasks.len(), 1);
    assert_eq!(report.changed_pages, ["examples.md", "timeouts.md"]);
    assert_eq!(report.writers["examples.md"], ["all"]);
    assert!(!report.ledger.by_phase.contains_key("planning"));
}

#[test]
fn rejected_plan_is_fixed_and_resubmitted() {
    let mut bad = good_plan();
    bad["tasks"][0]["depends_on"] = json!(["t2"]);
    let (report, _) = execute(Mode::Coordinated, vec![bad, good_plan()], None);
    let events = kinds(&report);
    assert!(events.contains(&"plan_rejected:planning".to_string()));
    assert!(events.contains(&"plan_accepted:planning".to_string()));
    assert!(report.tasks.iter().all(|t| t.status == Status::Completed));
}

#[test]
fn exhausted_budget_returns_partial_work_with_reasons() {
    let budget = Budget {
        max_cost_usd: 100.0,
        max_tool_calls: 3,
        reserve_cost_usd: 0.0,
        prices: Default::default(),
    };
    let (report, _) = execute(Mode::Coordinated, vec![good_plan()], Some(budget));
    assert!(report.ledger.exhausted);
    let t1 = &report.tasks[0];
    assert!(
        matches!(&t1.status, Status::Failed { reason } if reason.contains("budget")),
        "{t1:?}"
    );
    assert!(matches!(&report.tasks[1].status, Status::Blocked { .. }));
    assert_eq!(report.requirements[1].status, "blocked");
}

#[test]
fn a_failing_task_blocks_only_its_dependents() {
    let briefs = Mutex::new(Vec::new());
    let independent = json!({"tasks": [
        {"id": "t1", "target": "timeouts.md", "instruction": "x", "requirements": ["R1"], "done_when": ["x"]},
        {"id": "t2", "target": "examples.md", "instruction": "x", "requirements": ["R2"], "done_when": ["x"]}
    ]});
    let plans = Mutex::new(vec![independent].into_iter());
    let model = ScriptedModel(|messages: &[Message]| {
        let system = messages[0].content.as_deref().unwrap();
        let brief = messages[1].content.as_deref().unwrap_or("");
        if system.starts_with("You are the planner") {
            call("p", "submit_plan", plans.lock().unwrap().next().unwrap())
        } else if brief.contains("Target page: timeouts.md") {
            Message::assistant("I give up.")
        } else {
            editor(messages, &briefs)
        }
    });
    let report = run(&request(), wiki(), &model, &Config::default()).unwrap();
    assert!(matches!(report.tasks[0].status, Status::Failed { .. }));
    assert_eq!(
        report.tasks[0].attempts, 1,
        "giving up is not a transient failure"
    );
    assert_eq!(report.tasks[1].status, Status::Completed);
    assert_eq!(report.changed_pages, ["examples.md"]);
}

#[test]
fn m2_findings_on_a_finished_page_get_one_follow_up() {
    let briefs = Mutex::new(Vec::new());
    let one = json!({"tasks": [
        {"id": "t1", "target": "timeouts.md", "instruction": "x", "requirements": ["R1", "R2"], "done_when": ["x"]}
    ]});
    let mut request = request();
    request.permitted_targets = vec!["timeouts.md".into()];
    let plans = Mutex::new(vec![one].into_iter());
    let model = ScriptedModel(|messages: &[Message]| {
        let system = messages[0].content.as_deref().unwrap();
        if system.starts_with("You are the planner") {
            return call("p", "submit_plan", plans.lock().unwrap().next().unwrap());
        }
        let brief = messages[1].content.as_deref().unwrap_or("");
        let step = messages.iter().filter(|m| m.role == "assistant").count();
        match step {
            0 => call("r", "read_page", json!({"path": "timeouts.md"})),
            1 => {
                let text = last_tool_text(messages);
                let rev = text
                    .lines()
                    .next()
                    .unwrap()
                    .trim_start_matches("revision: ");
                let body = text.split_once("\n\n").unwrap().1;
                // The first attempt contradicts the verified release page.
                let value = if brief.contains("Follow up") {
                    "30"
                } else {
                    "60"
                };
                let body = body
                    .replace("10 seconds", &format!("{value} seconds"))
                    .replace("60 seconds", &format!("{value} seconds"));
                call(
                    "w",
                    "write_page",
                    json!({"path": "timeouts.md", "content": body, "revision": rev}),
                )
            }
            _ => {
                briefs.lock().unwrap().push(brief.to_string());
                call(
                    "f",
                    "finish",
                    json!({"summary": "done", "requirements_done": ["R1", "R2"]}),
                )
            }
        }
    });
    let report = run(&request, wiki(), &model, &Config::default()).unwrap();
    let ids: Vec<&str> = report.tasks.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["t1", "t1-fix1"]);
    let follow_up = report.trace.iter().find(|e| e.kind == "follow_up").unwrap();
    assert!(follow_up.detail["m2"][0]
        .as_str()
        .unwrap()
        .starts_with("contradicts_verified"));
    assert!(
        report.final_findings.is_empty(),
        "{:#?}",
        report.final_findings
    );
}
