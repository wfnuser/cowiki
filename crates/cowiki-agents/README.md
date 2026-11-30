# cowiki-agents (M3: multi-agent task orchestration)

An LLM planner turns a wiki editing request into a validated task plan, and
two editor agents carry the tasks out. The editors use CoWiki's other modules
as tools:

| Tool | Module | What it does |
|---|---|---|
| `search` | M1 | Hybrid lexical, vector and link-graph search with cited passages (`knowledge_index::hybrid_search`) |
| `read_page`, `list_pages`, `list_backlinks` | M1 | Read the staged wiki |
| `write_page` | M1 | Optimistic write: the editor passes the revision it read; a stale revision is rejected as a conflict and the index is updated incrementally |
| `check_edits` | M2 | Governance check of the editor's own edits: structural issues they introduced (`audit_space`) and rule conflicts against the starting snapshot (`RuleConflictDetector`) |
| `finish` | M3 | Handoff: summary, satisfied requirements, outstanding issues, citations |

The crate has no Tauri or GUI dependency. Edits are staged in a temporary copy
of the wiki and returned for human review; nothing is written back.

## Coordination

1. **Plan.** The planner inspects the wiki and calls `submit_plan`. Each task has
   an id, one target page, an instruction, sources, `depends_on`, the
   requirement ids it serves and `done_when` conditions. Validation rejects
   missing fields, targets outside the permitted pages, unknown requirements
   or dependencies, duplicate assignments (same requirement on the same page
   without a dependency between the tasks), uncovered requirements, tasks that name another planned page without
   depending on its task, and cycles
   (reported as a path); the planner gets every error back and resubmits.
2. **Schedule.** A ready queue feeds two editors. A task starts when its
   dependencies have completed; two tasks never write the same page at the
   same time. States are pending, running, completed, blocked and failed,
   each non-completed state with a reason. A failure blocks only its
   transitive dependents.
3. **Hand off.** A started task receives its upstream tasks' handoffs: target
   revision, summary, satisfied requirements, citations and outstanding issues.
4. **Follow up.** When a task finishes, the coordinator runs the M2 check on
   its page. If critical or warning issues remain, one bounded follow-up task
   on the same page receives them; pending dependents wait for it.
5. **Budget.** One ledger per request (or batch) counts model calls, prompt,
   completion and cached tokens, cost, tool calls and time, by actor and by
   phase. Ordinary work stops before the cost reserve; follow-ups may spend it. On exhaustion the
   run returns the partial change set and marks the rest blocked.

## Configurations

`--mode` selects the configuration; everything else (model, prompts, tools,
M1, M2, budget) stays the same.

| Mode | Planner | Allocation | Dependencies | Handoffs, follow-ups |
|---|---|---|---|---|
| `single` | no | one editor does the whole request | – | – |
| `static` | yes | fixed round-robin to two editors | ignored | no |
| `coordinated` | yes | ready queue, two editors | gate start | yes |
| `no-deps` (ablation) | yes | ready queue, two editors | ignored | yes |

## Team batches

`cowiki-agents batch` handles several team members' requests that arrive
together on one wiki (`batch.json`: `id`, `as_of`, `sources`, and one
`Request` per member in arrival order, with batch-unique requirement ids such
as `U2.R1`).

| Mode | What happens |
|---|---|
| `independent` | Each member's own agent works on its own copy at the same time (like one Agent Change each); copies are three-way merged in arrival order, and a conflicting page keeps the first change |
| `queue` | Each member's own agent runs in arrival order on the shared wiki |
| `coordinated` | One planner sees every request, merges duplicate work into one task, orders dependencies across members and schedules one editor per member on the shared wiki |

The batch report adds merge conflicts, every page edit with the page before
and after it (for lost-update and duplicate-work analysis), and the number of
change sets a reviewer must open.

## Budget

The budget is money (`--max-cost`, USD at DeepSeek-V4.1-Flash peak list
prices: cache hit $0.006, miss $0.30, output $1.20 per million tokens), not
raw tokens: a long conversation resends its history on every call, and
counting those cached tokens at full price would penalise one long
conversation against many short ones. `--max-tool-calls` caps tool calls.
Two steps before an agent's step limit it is told to call its finishing tool.

## Running

```sh
export DEEPSEEK_API_KEY=...            # optional: DEEPSEEK_MODEL (default deepseek-chat), DEEPSEEK_BASE_URL
cargo run --release -- run \
  --wiki path/to/wiki --request request.json --out out/ \
  --mode coordinated --max-cost 0.30 --max-tool-calls 1500 \
  --cache cache/ --cache-mode record
```

`request.json`:

```json
{
  "id": "release-update",
  "text": "Bring the guide pages up to date with the 3.28 release pages.",
  "requirements": [{"id": "R1", "text": "api.md: describe the new default"}],
  "permitted_targets": ["api.md"],
  "protected": ["A sentence that must survive verbatim."],
  "sources": ["release-3.28.md"],
  "as_of": "2026-11-29"
}
```

The run writes `out/report.json` (plan, task states and handoffs,
requirement status, pages written per task, write conflicts, the final M2
check on every changed page, missing protected strings, the ledger and the
full trace) and the changed pages under `out/staged/`.

With `--cache-mode record`, every model reply is stored by a hash of its
request; rerunning replays it without spending tokens (the ledger still
reports the original usage). `--cache-mode replay` needs no API key.

## Tests

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The end-to-end tests drive the coordinator with a scripted model: dependency
order and handoffs, the static and single-agent baselines, a rejected and
resubmitted plan, budget exhaustion and failure isolation.
