# Local MCP contract

CoWiki's current MCP server is embedded in the CoWiki desktop app. It gives an
Agent read-only retrieval over one local Space while Markdown remains the
source of truth.

There is no account, API key, HTTP server, or separate MCP process to configure.
When Codex or Claude Code is started from the Agent panel, CoWiki launches its
own executable in stdio MCP mode and scopes it to the selected Space.

```text
Agent ──stdio──> CoWiki desktop executable ──> local SQLite index
  │                                                │
  └──────────────── edits Markdown files directly ┘
```

SQLite accelerates retrieval and can be rebuilt from the files. MCP does not
own writes, Git history, or review state.

## Read-only tools

| Tool | Purpose |
| --- | --- |
| `get_space_context` | Return the selected Space root and OKF context (`0.1` / `0.2` / `0.3`). |
| `search_pages` | Search indexed titles and Markdown bodies with OKF v0.3 governance filtering and redirect resolution. |
| `hybrid_search` | Run budgeted section-level BM25 retrieval with hub-dampened 1-hop/2-hop link-graph expansion and line-range citations. |
| `get_page` | Read a page and its parsed OKF v0.3 metadata by its Space-relative path. |
| `list_backlinks` | Find pages that link to a document. |
| `list_broken_links` | List unresolved internal Markdown links and wikilinks in the Space. |
| `validate_okf` | Run read-only OKF v0.3 conformance, staleness, trust-reset, redirect, and link diagnostics. |

With `check_links` enabled (the default), `validate_okf` reports a
`broken_source` warning on each page that references a missing or unreadable
local Markdown Source. References in `sources` may use `.cowiki/sources/`,
the legacy `sources/` prefix, or a filename relative to the Source folder.
Prefer a YAML list with one path per item. Repeated references to the same
file produce a single warning per page. Pages without Sources are fine.
The check does not follow symlinks, fetch external URLs, or modify files.

The embedded server deliberately has no write, ingest, commit, branch, merge,
or review tools. Agents edit ordinary Markdown with their filesystem tools.
The desktop app owns Live versus Background mode, Agent Changes, checkpoints,
merge, and discard.

## Agent workflow

The authoritative workflow is distributed as the
[`cowiki-space` skill](../skills/cowiki-space/SKILL.md):

- search and read before making knowledge claims;
- preserve the Space's arbitrary OKF hierarchy and unknown frontmatter;
- edit Markdown directly and never edit the derived SQLite database;
- treat `.cowiki/sources/` as immutable raw evidence;
- re-read before writes in Live mode;
- leave Git and review operations to CoWiki in Background mode.

Codex and Claude Code receive the embedded MCP configuration automatically.
Agents without MCP access can still work directly in the selected folder and
use normal file search, following the same skill contract.

## Manual development launch

The app normally supplies these arguments. For protocol testing, run the built
desktop executable over stdio:

```bash
web/src-tauri/target/debug/cowiki-desktop --mcp --space <local-space-slug>
```

For an installed app, the binary is
`CoWiki.app/Contents/MacOS/cowiki-desktop`. The executable resolves the Space
through CoWiki's local metadata directory. This interface is an implementation
detail for local Agent integration, not a general-purpose CLI.

## Check which terms appear in the evidence

When a question has a specific subject and fact to check, pass them separately
in `evidence_terms`. For example, to check whether a meeting room offers drinks,
send these arguments to `hybrid_search`.

```json
{"query":"会议室", "evidence_terms":["会议室","饮料"]}
```

Search still uses only `query`. The optional `evidenceCoverage` field examines
`evidence[].text` after filtering, ranking and token budgeting. It does not
search extra pages, count metadata or change which passages are returned.
Omitting the argument keeps the original response shape.

| `evidenceCoverage.status` | What to do |
| --- | --- |
| `no_evidence` | No passage was returned. Check the query, filters or budget. |
| `missing_terms` | Check `missingTerms`. Try synonyms or read the source before answering. |
| `split_across_passages` | All terms appear, but in separate passages. Verify the relationship between them. |
| `same_passage` | Read the passages in `jointEvidenceIndices` and check the claim in context. |

Each entry in `terms` lists the original trimmed term and its zero-based
`evidenceIndices`. Use the corresponding `evidence[i].citation` when citing
the text. A booking page and an unrelated café menu could give a split match.
Even “会议室不提供饮料” contains both terms while explicitly denying availability.
If the passages leave the fact unresolved, say what information is missing.

Supply 1–8 distinct, non-blank strings of up to 80 Unicode characters each.
Matching trims the terms, ignores ASCII case, respects ASCII identifier
boundaries and avoids matching part of a decimal number. Han phrases can
match inside unsegmented text. Internal whitespace is literal.

## Cloud MCP

A future remote MCP may expose authenticated shared-Space capabilities, but it
will be a different contract. It must not replace local file editing or make a
local Space depend on a backend.

The top-level `cowiki-mcp-server/` crate is a legacy REST-proxy experiment. It
is not the current desktop MCP and should not be used for local Spaces.
