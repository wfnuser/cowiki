//! One shared budget for a whole request, and the execution trace.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Instant;

/// Model prices in USD per million tokens. Defaults are DeepSeek-V4.1-Flash
/// peak list prices (`deepseek-flash`, which also serves the legacy name
/// `deepseek-chat`); off-peak prices are half.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Prices {
    pub cache_hit: f64,
    pub cache_miss: f64,
    pub output: f64,
}

impl Default for Prices {
    fn default() -> Self {
        Self {
            cache_hit: 0.006,
            cache_miss: 0.30,
            output: 1.20,
        }
    }
}

impl Prices {
    pub fn cost(&self, usage: &Usage) -> f64 {
        let miss = usage
            .prompt_tokens
            .saturating_sub(usage.cached_prompt_tokens);
        (usage.cached_prompt_tokens as f64 * self.cache_hit
            + miss as f64 * self.cache_miss
            + usage.completion_tokens as f64 * self.output)
            / 1e6
    }
}

/// The budget is money, not raw tokens: a long conversation resends its
/// history on every call, and counting those cached tokens at full weight
/// would penalise one long conversation against many short ones.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Budget {
    pub max_cost_usd: f64,
    pub max_tool_calls: u64,
    /// Kept back for work that must still run (follow-ups).
    pub reserve_cost_usd: f64,
    pub prices: Prices,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_cost_usd: 0.30,
            max_tool_calls: 1_500,
            reserve_cost_usd: 0.02,
            prices: Prices::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    pub model_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub tool_calls: u64,
}

impl Usage {
    pub fn tokens(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }
    fn add(&mut self, other: &Usage) {
        self.model_calls += other.model_calls;
        self.prompt_tokens += other.prompt_tokens;
        self.completion_tokens += other.completion_tokens;
        self.cached_prompt_tokens += other.cached_prompt_tokens;
        self.tool_calls += other.tool_calls;
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LedgerSummary {
    pub budget: Budget,
    pub total: Usage,
    /// Keyed by actor: `planner`, `worker-0`, ...
    pub by_actor: BTreeMap<String, Usage>,
    /// Keyed by phase: `planning`, a task id, ...
    pub by_phase: BTreeMap<String, Usage>,
    pub cost_usd: f64,
    pub elapsed_ms: u128,
    pub exhausted: bool,
}

#[derive(Default)]
struct LedgerState {
    total: Usage,
    by_actor: BTreeMap<String, Usage>,
    by_phase: BTreeMap<String, Usage>,
    exhausted: bool,
}

pub struct Ledger {
    budget: Budget,
    started: Instant,
    state: Mutex<LedgerState>,
}

impl Ledger {
    pub fn new(budget: Budget) -> Self {
        Self {
            budget,
            started: Instant::now(),
            state: Mutex::new(Default::default()),
        }
    }

    fn charge(&self, actor: &str, phase: &str, usage: Usage) {
        let mut state = self.state.lock().unwrap();
        state.total.add(&usage);
        state
            .by_actor
            .entry(actor.to_string())
            .or_default()
            .add(&usage);
        state
            .by_phase
            .entry(phase.to_string())
            .or_default()
            .add(&usage);
    }

    pub fn charge_model(
        &self,
        actor: &str,
        phase: &str,
        prompt: u64,
        completion: u64,
        cached: u64,
    ) {
        self.charge(
            actor,
            phase,
            Usage {
                model_calls: 1,
                prompt_tokens: prompt,
                completion_tokens: completion,
                cached_prompt_tokens: cached,
                tool_calls: 0,
            },
        );
    }

    pub fn charge_tool(&self, actor: &str, phase: &str) {
        self.charge(
            actor,
            phase,
            Usage {
                tool_calls: 1,
                ..Default::default()
            },
        );
    }

    /// Whether another model call may start. Follow-up work may spend the
    /// reserve; ordinary work may not.
    pub fn allows(&self, use_reserve: bool) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let reserve = if use_reserve {
            0.0
        } else {
            self.budget.reserve_cost_usd
        };
        let limit = self.budget.max_cost_usd - reserve;
        let spent = self.budget.prices.cost(&state.total);
        let reason = if spent >= limit {
            Some(format!(
                "cost budget exhausted (${spent:.4} of ${limit:.4} usable)"
            ))
        } else if state.total.tool_calls >= self.budget.max_tool_calls {
            Some(format!(
                "tool-call budget exhausted ({} of {})",
                state.total.tool_calls, self.budget.max_tool_calls
            ))
        } else {
            None
        };
        match reason {
            Some(reason) => {
                state.exhausted = true;
                Err(reason)
            }
            None => Ok(()),
        }
    }

    pub fn summary(&self) -> LedgerSummary {
        let state = self.state.lock().unwrap();
        LedgerSummary {
            budget: self.budget,
            total: state.total.clone(),
            by_actor: state.by_actor.clone(),
            by_phase: state.by_phase.clone(),
            cost_usd: self.budget.prices.cost(&state.total),
            elapsed_ms: self.started.elapsed().as_millis(),
            exhausted: state.exhausted,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub t_ms: u128,
    pub actor: String,
    pub task: Option<String>,
    pub kind: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub detail: Value,
}

/// Append-only record of assignments, tool calls, handoffs and outcomes.
pub struct Trace {
    started: Instant,
    events: Mutex<Vec<Event>>,
}

impl Default for Trace {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            events: Mutex::new(Vec::new()),
        }
    }
}

impl Trace {
    pub fn record(&self, actor: &str, task: Option<&str>, kind: &str, detail: Value) {
        let event = Event {
            t_ms: self.started.elapsed().as_millis(),
            actor: actor.to_string(),
            task: task.map(str::to_string),
            kind: kind.to_string(),
            detail,
        };
        self.events.lock().unwrap().push(event);
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    pub fn count(&self, kind: &str) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.kind == kind)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One dollar per uncached or output token, ten cents per cached token.
    fn prices() -> Prices {
        Prices {
            cache_hit: 100_000.0,
            cache_miss: 1_000_000.0,
            output: 1_000_000.0,
        }
    }

    #[test]
    fn reserve_is_kept_for_follow_ups() {
        let ledger = Ledger::new(Budget {
            max_cost_usd: 100.0,
            max_tool_calls: 10,
            reserve_cost_usd: 30.0,
            prices: prices(),
        });
        ledger.charge_model("worker-0", "t1", 60, 10, 0);
        assert!(ledger.allows(false).is_err());
        assert!(ledger.allows(true).is_ok());
        ledger.charge_model("worker-0", "t1-fix1", 30, 0, 0);
        assert!(ledger.allows(true).is_err());
        let summary = ledger.summary();
        assert_eq!(summary.total.tokens(), 100);
        assert!((summary.cost_usd - 100.0).abs() < 1e-9);
        assert_eq!(summary.by_phase["t1"].model_calls, 1);
        assert!(summary.exhausted);
    }

    #[test]
    fn cached_prompt_tokens_cost_less() {
        let ledger = Ledger::new(Budget {
            max_cost_usd: 50.0,
            max_tool_calls: 10,
            reserve_cost_usd: 0.0,
            prices: prices(),
        });
        // 400 resent history tokens at cache price plus 10 new ones.
        ledger.charge_model("single", "all", 410, 0, 400);
        assert!((ledger.summary().cost_usd - 50.0).abs() < 1e-9);
        assert!(ledger.allows(false).is_err());
    }

    #[test]
    fn tool_calls_are_capped() {
        let ledger = Ledger::new(Budget {
            max_cost_usd: 1_000.0,
            max_tool_calls: 2,
            reserve_cost_usd: 0.0,
            prices: prices(),
        });
        ledger.charge_tool("w", "t");
        assert!(ledger.allows(false).is_ok());
        ledger.charge_tool("w", "t");
        assert!(ledger.allows(false).is_err());
    }
}
