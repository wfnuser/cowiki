//! Two members ask for the same fix at the same time.
use cowiki_agents::batch::{run_batch, Batch, BatchMode, BatchReport};
use cowiki_agents::coordinator::Config;
use cowiki_agents::llm::{call, Message, ScriptedModel};
use cowiki_agents::plan::{Request, Requirement};
use serde_json::json;
use std::collections::BTreeMap;

fn page(title: &str, verified: bool, body: &str) -> String {
    format!(
        "---\ntype: guide\ntitle: \"{title}\"\nstatus: active\ntrust_tier: {}\nverified: {verified}\nscope: tool\nversion: \"2.0\"\n---\n\n# {title}\n\n{body}\n",
        if verified { "human_verified" } else { "editorial" }
    )
}

fn base() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "release-2.0.md".to_string(),
            page("Release 2.0", true, "The default timeout is 30 seconds."),
        ),
        (
            "timeouts.md".to_string(),
            page("Timeouts", false, "The default timeout is 10 seconds."),
        ),
    ])
}

fn member(id: &str, text: &str) -> Request {
    Request {
        id: id.into(),
        text: text.into(),
        requirements: vec![Requirement {
            id: format!("{id}.R1"),
            text: "timeouts.md: state the 2.0 default timeout".into(),
        }],
        permitted_targets: vec!["timeouts.md".into()],
        protected: vec![],
        page_protected: BTreeMap::new(),
        sources: vec!["release-2.0.md".into()],
        as_of: "2026-11-29".into(),
    }
}

fn batch() -> Batch {
    Batch {
        id: "b1".into(),
        as_of: "2026-11-29".into(),
        sources: vec!["release-2.0.md".into()],
        requests: vec![
            member("U1", "Fix the timeout page."),
            member("U2", "The timeout page is wrong, please correct it."),
        ],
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

/// U1's editor writes "30 seconds"; U2's editor, working alone, words the
/// same fix differently. The planner merges both requirements into one task.
fn script(messages: &[Message]) -> Message {
    let system = messages[0].content.as_deref().unwrap();
    let brief = messages[1].content.as_deref().unwrap_or("");
    if system.starts_with("You are the planner") {
        return call(
            "p",
            "submit_plan",
            json!({"tasks": [{"id": "t1", "target": "timeouts.md", "instruction": "state the 30 second default",
                "requirements": ["U1.R1", "U2.R1"], "done_when": ["says 30 seconds"]}]}),
        );
    }
    let alone_u2 = brief.contains("U2.R1") && !brief.contains("U1.R1");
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
            let fixed = if alone_u2 {
                "The timeout defaults to 30 seconds since 2.0."
            } else {
                "The default timeout is 30 seconds."
            };
            let body = body.replace("The default timeout is 10 seconds.", fixed);
            call(
                "w",
                "write_page",
                json!({"path": "timeouts.md", "content": body, "revision": rev}),
            )
        }
        _ => {
            let done: Vec<&str> = ["U1.R1", "U2.R1"]
                .into_iter()
                .filter(|r| brief.contains(r))
                .collect();
            call(
                "f",
                "finish",
                json!({"summary": "fixed", "requirements_done": done}),
            )
        }
    }
}

fn execute(mode: BatchMode) -> BatchReport {
    let model = ScriptedModel(script);
    let config = Config {
        workers: 2,
        ..Config::default()
    };
    run_batch(&batch(), &base(), &model, &config, mode).unwrap()
}

#[test]
fn independent_agents_collide_on_the_same_line() {
    let report = execute(BatchMode::Independent);
    assert_eq!(report.edits.len(), 2, "both members edited the page");
    assert_eq!(report.merge_conflicts.len(), 1);
    assert_eq!(report.merge_conflicts[0].request, "U2");
    assert!(report.staged["timeouts.md"].contains("The default timeout is 30 seconds."));
    assert_eq!(report.change_sets, 2);
    let actors: Vec<&str> = report.edits.iter().map(|e| e.actor.as_str()).collect();
    assert_eq!(actors, ["U1/worker-0", "U2/worker-0"]);
}

#[test]
fn a_queue_avoids_the_conflict_but_still_runs_both_members() {
    let report = execute(BatchMode::Queue);
    assert!(report.merge_conflicts.is_empty());
    assert_eq!(report.runs.len(), 2);
    assert_eq!(report.edits[0].requirements, ["U1.R1"]);
    // U2's editor found the fix already applied, so its rewrite changed nothing.
    assert_eq!(report.edits.len(), 1);
    assert!(report.ledger.by_actor.contains_key("U2/worker-0"));
}

#[test]
fn the_planner_merges_duplicate_requests_into_one_task() {
    let report = execute(BatchMode::Coordinated);
    let plan = report.plan.as_ref().unwrap();
    assert_eq!(plan.tasks.len(), 1);
    assert_eq!(report.edits.len(), 1);
    assert_eq!(report.edits[0].requirements, ["U1.R1", "U2.R1"]);
    assert!(report.merge_conflicts.is_empty());
    assert_eq!(report.change_sets, 1);
    assert!(
        report.final_findings.is_empty(),
        "{:#?}",
        report.final_findings
    );
}
