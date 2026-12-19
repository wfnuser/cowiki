# Check a policy field offline

This example explores a small part of [#169](https://github.com/CoWikiAI/cowiki/issues/169). It highlights different values for one named field across retrieved Markdown pages. The desktop app, MCP and Space files are unchanged.

## Try it

From the repository root, point the example at a local folder containing Markdown pages.

```bash
cargo run --manifest-path crates/cowiki-knowledge/Cargo.toml \
  --example field_conflicts -- /path/to/space "退款期限" "退款时限"
```

Supply one to eight names for **one field**. The caller decides which labels are equivalent. Use a specific name such as “Standard refund window” to avoid comparing unrelated rules that happen to use a generic “Limit” label.

For example, create a policy page with the following contents.

```markdown
---
type: Policy
verified: true
---

# 退款政策

退款期限：7 天
```

A separate page could contain the following text.

```markdown
# 售后说明

退款时限：14天
```

With both labels supplied, the report flags a possible conflict and cites lines 8 and 3 respectively. With only the first label, the second field is outside the comparison.

## Interpret the report

The example builds a disposable in-memory index using the local embedding provider even when remote embedding settings exist. It runs the production hybrid search once per label with default budgets, deduplicates hits and reads the corresponding Markdown from that same snapshot. The report groups claims by their declared OKF scope and unit.

| Outcome | Meaning |
| --- | --- |
| `possible_conflict` | A verified claim differs from a comparable claim on another page. Review both cited lines and their surrounding conditions. |
| `same_value` | Comparable claims across pages have the same normalized value. |
| `insufficient_evidence` | The group lacks a verified reference or a second comparable page. |

An empty `comparisons` array means no eligible field was found. Retrieval is budgeted, so a clean report cannot rule out conflicts elsewhere. Each group's citations refer to the indexed snapshot. Recheck the file before acting.

## Boundaries

- Use a standalone, single-line paragraph with an exact label followed by `:` or `：`. Matching ignores ASCII case. Headings, fenced and inline code examples, quotes, lists and YAML metadata are excluded.
- Supported values include unsigned numbers and decimals, percentages, hours, days, months, years, valid ISO dates, enabled/disabled and allowed/forbidden values in English or Chinese. The example keeps different units separate.
- Only current active pages participate. Each comparison requires at least one page with `verified: true` or `trust_tier: human_verified`. Stale pages and redirect stubs are excluded.
- The example skips ambiguous governance metadata. Scope, status, expiry, redirect and trust tier must be nonempty strings when supplied. Use YAML booleans for `verified` and `generated`. A generated or agent-draft page cannot also be marked human-verified.
- General prose, inferred synonyms, exceptions and retired-policy regression detection are outside this experiment. It never selects a winning policy or applies a repair.

Run the offline tests with `cargo test --manifest-path crates/cowiki-knowledge/Cargo.toml --example field_conflicts`.
