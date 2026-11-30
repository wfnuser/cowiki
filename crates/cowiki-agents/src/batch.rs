//! Several team members' requests arriving together on one wiki, handled
//! three ways:
//!
//! - `Independent`: each member's own agent works on its own copy of the
//!   wiki at the same time (like one Agent Change per person); the copies are
//!   then three-way merged in arrival order. A conflicting page keeps what
//!   was merged first and drops the later change.
//! - `Queue`: each member's own agent runs in arrival order on the shared
//!   wiki, one after another. No conflicts, but nobody merges duplicate
//!   requests or reorders dependent ones.
//! - `Coordinated` (M3): one planner sees every request, builds one plan
//!   (merging duplicate work, ordering dependencies across members) and
//!   schedules several editors on the shared staged wiki.
use crate::coordinator::{run_shared, Config, Edit, Mode, Report};
use crate::ledger::{Event, Ledger, LedgerSummary, Trace};
use crate::llm::ChatModel;
use crate::plan::{Plan, Request};
use crate::wiki::{Finding, StagedWiki, WriteError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Batch {
    pub id: String,
    pub as_of: String,
    #[serde(default)]
    pub sources: Vec<String>,
    /// One request per member, in arrival order. Requirement ids must be
    /// unique across the batch (e.g. `U2.R1`).
    pub requests: Vec<Request>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchMode {
    Independent,
    Queue,
    Coordinated,
}

impl BatchMode {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "independent" => Self::Independent,
            "queue" => Self::Queue,
            "coordinated" => Self::Coordinated,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MergeConflict {
    pub page: String,
    /// The member whose change was dropped.
    pub request: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchReport {
    pub batch: String,
    pub mode: BatchMode,
    pub model: String,
    pub config: Config,
    pub arrival: Vec<String>,
    /// Per-member runs (independent, queue) or the single coordinated run.
    /// Their traces are folded into `trace`.
    pub runs: Vec<Report>,
    pub plan: Option<Plan>,
    pub plan_errors: Vec<String>,
    pub changed_pages: Vec<String>,
    pub edits: Vec<Edit>,
    pub merge_conflicts: Vec<MergeConflict>,
    pub write_conflicts: usize,
    /// Change sets a reviewer has to look at.
    pub change_sets: usize,
    pub final_findings: Vec<Finding>,
    pub protected_missing: Vec<String>,
    pub ledger: LedgerSummary,
    pub trace: Vec<Event>,
    #[serde(skip)]
    pub staged: BTreeMap<String, String>,
}

/// Every member's request as one request for the planner.
pub fn combined(batch: &Batch) -> Request {
    let mut text = format!(
        "{} team members sent these requests at the same time. Carry them out together:\n",
        batch.requests.len()
    );
    let mut requirements = Vec::new();
    let mut permitted: Vec<String> = Vec::new();
    let mut protected: Vec<String> = Vec::new();
    let mut page_protected: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut sources = batch.sources.clone();
    for r in &batch.requests {
        text.push_str(&format!("- {}: {}\n", r.id, r.text));
        requirements.extend(r.requirements.iter().cloned());
        for p in &r.permitted_targets {
            if !permitted.contains(p) {
                permitted.push(p.clone());
            }
        }
        for p in &r.protected {
            if !protected.contains(p) {
                protected.push(p.clone());
            }
        }
        for (page, strings) in &r.page_protected {
            let entry = page_protected.entry(page.clone()).or_default();
            for s in strings {
                if !entry.contains(s) {
                    entry.push(s.clone());
                }
            }
        }
        for s in &r.sources {
            if !sources.contains(s) {
                sources.push(s.clone());
            }
        }
    }
    Request {
        id: batch.id.clone(),
        text,
        requirements,
        permitted_targets: permitted,
        protected,
        page_protected,
        sources,
        as_of: batch.as_of.clone(),
    }
}

/// Three-way merge `theirs` into `ours` (both descended from `base`).
fn merge_page(base: &str, ours: &str, theirs: &str) -> Option<String> {
    if ours == theirs || theirs == base {
        return Some(ours.to_string());
    }
    if ours == base {
        return Some(theirs.to_string());
    }
    diffy::merge(base, ours, theirs).ok()
}

pub fn run_batch(
    batch: &Batch,
    base: &BTreeMap<String, String>,
    model: &dyn ChatModel,
    config: &Config,
    mode: BatchMode,
) -> Result<BatchReport, String> {
    let ledger = Ledger::new(config.budget);
    let trace = Trace::default();
    let single = Config {
        mode: Mode::Single,
        workers: 1,
        ..config.clone()
    };
    let mut final_pages = base.clone();
    let mut merge_conflicts = Vec::new();
    let mut runs: Vec<Report> = Vec::new();
    match mode {
        BatchMode::Independent => {
            let results: Vec<Result<Report, String>> = std::thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .requests
                    .iter()
                    .map(|r| {
                        let (single, ledger, trace) = (&single, &ledger, &trace);
                        scope.spawn(move || {
                            let wiki = StagedWiki::from_pages(base.clone(), &batch.as_of)?;
                            run_shared(r, wiki, model, single, ledger, trace, &format!("{}/", r.id))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err("a member's run panicked".into()))
                    })
                    .collect()
            });
            for (r, result) in batch.requests.iter().zip(results) {
                let report = result?;
                for (page, theirs) in &report.staged {
                    let b = base.get(page).map(String::as_str).unwrap_or("");
                    let ours = final_pages.get(page).cloned().unwrap_or_default();
                    match merge_page(b, &ours, theirs) {
                        Some(merged) => {
                            final_pages.insert(page.clone(), merged);
                        }
                        None => merge_conflicts.push(MergeConflict {
                            page: page.clone(),
                            request: r.id.clone(),
                        }),
                    }
                }
                runs.push(report);
            }
        }
        BatchMode::Queue => {
            for r in &batch.requests {
                let wiki = StagedWiki::from_pages(final_pages.clone(), &batch.as_of)?;
                let report = run_shared(
                    r,
                    wiki,
                    model,
                    &single,
                    &ledger,
                    &trace,
                    &format!("{}/", r.id),
                )?;
                final_pages.extend(report.staged.clone());
                runs.push(report);
            }
        }
        BatchMode::Coordinated => {
            let request = combined(batch);
            let wiki = StagedWiki::from_pages(base.clone(), &batch.as_of)?;
            let coordinated = Config {
                mode: Mode::Coordinated,
                ..config.clone()
            };
            let report = run_shared(&request, wiki, model, &coordinated, &ledger, &trace, "")?;
            final_pages.extend(report.staged.clone());
            runs.push(report);
        }
    }

    // Re-stage the final pages over the starting snapshot so every mode gets
    // the same final M2 check.
    let mut wiki = StagedWiki::from_pages(base.clone(), &batch.as_of)?;
    for (page, text) in &final_pages {
        if base.get(page) == Some(text) {
            continue;
        }
        let rev = wiki.read(page)?.map(|(_, rev)| rev);
        wiki.write(page, text, rev.as_deref())
            .map_err(|e| match e {
                WriteError::Conflict { current } => {
                    format!("final staging conflict on {page} ({current})")
                }
                WriteError::Rejected(e) => e,
            })?;
    }
    let changed_pages = wiki.changed_pages()?;
    let final_findings = wiki.check(&changed_pages)?;
    let all_pages = wiki.all_pages()?;
    let request = combined(batch);
    let mut protected_missing: Vec<String> = request
        .protected
        .iter()
        .filter(|p| !all_pages.values().any(|t| t.contains(p.as_str())))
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
    let (plan, plan_errors) = match mode {
        BatchMode::Coordinated => (runs[0].plan.clone(), runs[0].plan_errors.clone()),
        _ => (None, Vec::new()),
    };
    let edits = runs.iter().flat_map(|r| r.edits.clone()).collect();
    let write_conflicts = runs.iter().map(|r| r.write_conflicts).sum();
    for r in &mut runs {
        r.trace.clear();
    }
    Ok(BatchReport {
        batch: batch.id.clone(),
        mode,
        model: model.name(),
        config: config.clone(),
        arrival: batch.requests.iter().map(|r| r.id.clone()).collect(),
        runs,
        plan,
        plan_errors,
        changed_pages,
        edits,
        merge_conflicts,
        write_conflicts,
        change_sets: if mode == BatchMode::Coordinated {
            1
        } else {
            batch.requests.len()
        },
        final_findings,
        protected_missing,
        ledger: ledger.summary(),
        trace: trace.events(),
        staged: wiki.staged()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_disjoint_changes_and_rejects_overlaps() {
        let base = "a\nb\nc\n";
        assert_eq!(
            merge_page(base, "A\nb\nc\n", "a\nb\nC\n").as_deref(),
            Some("A\nb\nC\n")
        );
        assert_eq!(merge_page(base, "A\nb\nc\n", "X\nb\nc\n"), None);
        assert_eq!(merge_page(base, base, "x\n").as_deref(), Some("x\n"));
        assert_eq!(merge_page("", "new one\n", "new two\n"), None);
    }
}
