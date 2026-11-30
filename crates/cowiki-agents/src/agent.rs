//! The tool-calling loop shared by the planner and the editor workers.
use crate::ledger::{Ledger, Trace};
use crate::llm::{ChatModel, Message, ToolSpec};
use serde_json::{json, Value};
use std::collections::HashSet;

pub enum Outcome {
    /// Text returned to the model as the tool result.
    Continue(String),
    /// The agent is done; the value is its structured result.
    Finish(Value),
}

pub trait Toolbox {
    fn specs(&self) -> Vec<ToolSpec>;
    fn call(&mut self, name: &str, args: &Value) -> Outcome;
}

pub struct Run<'a> {
    pub model: &'a dyn ChatModel,
    pub ledger: &'a Ledger,
    pub trace: &'a Trace,
    pub actor: &'a str,
    /// Ledger phase and trace task: `planning` or a task id.
    pub phase: &'a str,
    pub max_steps: usize,
    /// Follow-up work may spend the ledger reserve.
    pub use_reserve: bool,
    /// The tool that ends the run (`submit_plan`, `finish`). Two steps before
    /// the limit the agent is told to call it.
    pub finish_tool: &'a str,
}

/// Why an agent stopped without finishing.
#[derive(Debug)]
pub struct Stopped {
    pub reason: String,
}

const MAX_NUDGES: usize = 2;
/// Identical repeated lookups after which an agent is stopped.
const MAX_REPEATS: usize = 3;

pub fn run(
    run: &Run<'_>,
    system: &str,
    user: &str,
    tools: &mut dyn Toolbox,
) -> Result<Value, Stopped> {
    let specs = tools.specs();
    let mut messages = vec![Message::system(system), Message::user(user)];
    let mut nudges = 0;
    // Lookups whose result cannot change during the run are answered once.
    let mut seen_lookups: HashSet<String> = HashSet::new();
    let mut repeats = 0;
    for step in 0..run.max_steps {
        if run.max_steps >= 4 && step == run.max_steps - 2 {
            messages.push(Message::user(format!(
                "Only 2 steps are left. Call `{}` now with your best result.",
                run.finish_tool
            )));
        }
        run.ledger
            .allows(run.use_reserve)
            .map_err(|reason| Stopped { reason })?;
        let reply = run.model.chat(&messages, &specs).map_err(|e| Stopped {
            reason: format!("model call failed: {e}"),
        })?;
        run.ledger.charge_model(
            run.actor,
            run.phase,
            reply.prompt_tokens,
            reply.completion_tokens,
            reply.cached_prompt_tokens,
        );
        let message = reply.message;
        let calls = message.tool_calls.clone();
        messages.push(message);
        if calls.is_empty() {
            if nudges == MAX_NUDGES {
                return Err(Stopped {
                    reason: "the agent stopped calling tools without finishing".into(),
                });
            }
            nudges += 1;
            messages.push(Message::user(
                "Continue by calling a tool. When the work is done, call the finishing tool.",
            ));
            continue;
        }
        let mut finished = None;
        for call in calls {
            run.ledger.charge_tool(run.actor, run.phase);
            let name = call.function.name.as_str();
            let result = match serde_json::from_str::<Value>(&call.function.arguments) {
                Ok(args) => {
                    let lookup = matches!(name, "search" | "list_pages" | "list_backlinks")
                        .then(|| format!("{name}:{args}"));
                    let outcome = if finished.is_some() {
                        Outcome::Continue("ignored: the agent already finished".into())
                    } else if lookup.as_ref().is_some_and(|k| seen_lookups.contains(k)) {
                        repeats += 1;
                        if repeats >= MAX_REPEATS {
                            // A model stuck in a loop: keep what it wrote and stop.
                            run.trace.record(
                                run.actor,
                                Some(run.phase),
                                "stuck",
                                json!({"repeats": repeats}),
                            );
                            Outcome::Finish(json!({
                                "summary": "stopped after repeating the same lookups",
                                "requirements_done": [],
                                "outstanding": ["the agent kept repeating identical lookups and was stopped"],
                            }))
                        } else {
                            Outcome::Continue(
                            "You already made this exact call; its result is above. Do not repeat it: \
                             write the page with what you have, or finish and list what is missing."
                                .into(),
                            )
                        }
                    } else {
                        if let Some(k) = lookup {
                            seen_lookups.insert(k);
                        }
                        tools.call(name, &args)
                    };
                    run.trace.record(
                        run.actor,
                        Some(run.phase),
                        "tool_call",
                        json!({"tool": name, "args": summarize(&args)}),
                    );
                    outcome
                }
                Err(e) => Outcome::Continue(format!("error: arguments are not valid JSON: {e}")),
            };
            let text = match result {
                Outcome::Continue(text) => text,
                Outcome::Finish(value) => {
                    finished = Some(value);
                    "finished".to_string()
                }
            };
            messages.push(Message::tool(&call.id, text));
        }
        if let Some(value) = finished {
            return Ok(value);
        }
    }
    Err(Stopped {
        reason: format!("step limit of {} reached", run.max_steps),
    })
}

/// Keep traces readable: long strings (page bodies) become their length.
fn summarize(args: &Value) -> Value {
    match args {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = match v {
                        Value::String(s) if s.len() > 200 => json!(format!("<{} chars>", s.len())),
                        other => other.clone(),
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A string argument, or an error message for the model.
pub fn arg_str<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    args.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("error: missing string argument `{name}`"))
}

pub fn arg_strings(args: &Value, name: &str) -> Vec<String> {
    args.get(name)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Budget;
    use crate::llm::{call, ScriptedModel};
    use std::sync::Mutex;

    struct Counter(usize);

    impl Toolbox for Counter {
        fn specs(&self) -> Vec<ToolSpec> {
            Vec::new()
        }
        fn call(&mut self, name: &str, _args: &Value) -> Outcome {
            if name == "finish" {
                return Outcome::Finish(json!({}));
            }
            self.0 += 1;
            Outcome::Continue("result".into())
        }
    }

    #[test]
    fn repeated_lookups_are_not_executed_again() {
        let step = Mutex::new(0);
        let model = ScriptedModel(|_: &[Message]| {
            let mut n = step.lock().unwrap();
            *n += 1;
            match *n {
                1..=3 => call("s", "search", json!({"query": "same"})),
                4 => call("s", "search", json!({"query": "other"})),
                _ => call("f", "finish", json!({})),
            }
        });
        let (ledger, trace) = (Ledger::new(Budget::default()), Trace::default());
        let run_cfg = Run {
            model: &model,
            ledger: &ledger,
            trace: &trace,
            actor: "a",
            phase: "p",
            max_steps: 10,
            use_reserve: false,
            finish_tool: "finish",
        };
        let mut tools = Counter(0);
        run(&run_cfg, "system", "user", &mut tools).unwrap();
        assert_eq!(
            tools.0, 2,
            "two distinct searches ran; two repeats were answered from memory"
        );
    }

    #[test]
    fn an_agent_stuck_repeating_a_lookup_is_stopped() {
        let model = ScriptedModel(|_: &[Message]| call("s", "search", json!({"query": "same"})));
        let (ledger, trace) = (Ledger::new(Budget::default()), Trace::default());
        let run_cfg = Run {
            model: &model,
            ledger: &ledger,
            trace: &trace,
            actor: "a",
            phase: "p",
            max_steps: 50,
            use_reserve: false,
            finish_tool: "finish",
        };
        let value = run(&run_cfg, "system", "user", &mut Counter(0)).unwrap();
        assert_eq!(value["summary"], "stopped after repeating the same lookups");
        assert_eq!(ledger.summary().total.model_calls, 4);
        assert_eq!(trace.count("stuck"), 1);
    }
}
