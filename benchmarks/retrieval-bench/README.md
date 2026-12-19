# CoWiki Retrieval & Governance Benchmark (`cowiki-retrieval-bench`)

Standalone, zero-GUI benchmark suite for CoWiki's production Rust knowledge engine ([`crates/cowiki-knowledge`](../../crates/cowiki-knowledge)).

It executes directly against the same `cowiki_knowledge::{okf, embeddings, citations, scorer, knowledge_index}` library compiled into CoWiki Desktop and CoWiki's embedded MCP server — never a mock or duplicate implementation — and serves as an automated CI regression gate.

## What It Measures

1. **Multi-Hop, Anchor, & Paraphrase Retrieval Ablations** (`N = 24`, strict `400` and `800` token budgets)
   - Evaluates 6 real engine configurations over a 40+ page OKF v0.3 engineering corpus with 2-hop Markdown/wikilink chains, `#section-anchor` deep links, a high-degree hub page (testing hub-degree dampening), morphological paraphrases, and retired/deprecated/redirected competitors:
     - `baseline_fts5`: lexical BM25 only (`max_hops=0`, no dense vectors, no OKF governance)
     - `hybrid_full`: BM25 + dense vector RRF + 2-hop anchor-aware link graph + OKF v0.3 governance
     - `hybrid_with_lexical_bridge`: `hybrid_full` plus query-time salient-term lexical bridge expansion
     - `ablation_no_graph`: BM25 + dense vector + governance, link expansion disabled
     - `ablation_no_vector`: BM25 + 2-hop link graph + governance, dense vectors disabled
     - `ablation_no_bm25`: dense vector + 2-hop link graph + governance, lexical BM25 disabled
   - **1b. Unlinked Multi-Hop Lexical Bridge Expansion** (`N = 7`, budget `600` tokens): 2-hop document pairs with **zero** Markdown links or wikilinks between hop-1 and hop-2 (covering CamelCase, kebab-case, and snake_case identifiers), verifying opt-in query-time salient-term bridging (`use_lexical_bridge: true`, backed by `fts5vocab`) lifts full multi-hop coverage from `0%` to `100%` without evicting direct top seeds. Note: lexical bridge is **opt-in (`default: false`)** and inherits FTS5 `unicode61` tokenization (unsegmented CJK clauses without spaces are not split into sub-terms, matching FTS5 itself).
   - **1c. Verifiable Citation Relocation & Live Freshness** (`5` anchored claims): zero-LLM SHA-256 + byte-span verification across `Intact` → `Moved` (relocation after edits above the span) → `Changed` (claim mutation detection, including CJK bigram Dice similarity) → `Missing` (file deletion), plus live disk drift detection (`verify_freshness: true`).
2. **OKF v0.3 Governance Correctness**
   - Retired leakage rate (`0%` invariant across both lexical and hybrid search)
   - 1-hop, 2-hop, and frontmatter-only stub `redirect_to` resolution (`100%` invariant)
   - Active `human_verified` outranking `deprecated` / expired `stale_after` pages (`100%` invariant)
   - Agent-Edit Trust Reset invariance (`verified: false`, `trust_tier: agent_draft`, `generated: true`, custom YAML preserved)
   - `okf::validate_bundle` precision and recall on seeded defects (`100% / 100%`)
3. **Corpus Scaling & Incremental Update Equivalence** (`100`, `500`, `1,000` Markdown pages; up to `4,000` embedded section units)
   - Cold `rebuild_space`, warm `refresh_space`, on-disk SQLite footprint, single-file `index_paths` add/edit/delete latency, query P50/P95 latency, and strict score/order equivalence against a fresh full rebuild.
4. **Multi-Threaded Read Throughput** (`1`, `4`, `8` concurrent OS threads on a 500-page SQLite WAL Space)
   - Measures sustained read QPS, P50/P95 latency, and zero lock errors under parallel `hybrid_search` load.
5. **Optional External Multi-Hop JSONL Evaluator** (`--dataset <path>`)
   - Evaluates CoWiki's production engine on external multi-hop QA datasets (such as HotpotQA or 2WikiMultiHopQA converted to JSONL with `{id, question, supporting_titles, paragraphs: [{title, text, links?}]}`), optionally with remote OpenAI-compatible embeddings (`--embedder remote`).

## Baseline Results

Recorded from [`results/baseline_results.json`](results/baseline_results.json) (OKF v0.3, Schema v5, deterministic offline `local-hash-proj-v1` 128-dim embedder, Apple Silicon release build):

### 1. Retrieval Ablations (Budget = 800 tokens, N = 24)

| Config | Page Recall | Full Multi-Hop | MRR | 2-Hop Full | Paraphrase Recall | Gov MRR | Avg Tokens | Violations | P50 (ms) | P95 (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `baseline_fts5` | 68.75% | 45.83% | 0.8125 | 0.00% | 33.33% | 0.8750 | 111.2 | 0 | 0.12 | 0.16 |
| `ablation_no_graph` | 80.56% | 54.17% | 0.9688 | 12.50% | 100.00% | 1.0000 | 121.7 | 0 | 0.19 | 0.24 |
| `ablation_no_vector` | 83.33% | 83.33% | 0.7917 | 100.00% | 33.33% | 0.8750 | 352.8 | 0 | 0.67 | 0.78 |
| `ablation_no_bm25` | 100.00% | 100.00% | 0.8889 | 100.00% | 100.00% | 0.8333 | 509.7 | 0 | 0.69 | 0.88 |
| **`hybrid_full`** | **100.00%** | **100.00%** | **0.9167** | **100.00%** | **100.00%** | **1.0000** | **505.8** | **0** | **0.75** | **0.87** |
| **`hybrid_with_lexical_bridge`** | **100.00%** | **100.00%** | **0.9167** | **100.00%** | **100.00%** | **1.0000** | **522.6** | **0** | **1.21** | **1.37** |

> At a tighter `400`-token budget, both `hybrid_full` and `hybrid_with_lexical_bridge` preserve **100.00%** page recall, **100.00%** full multi-hop coverage, **0.9167** MRR, and **0** budget violations.

### 1b. Unlinked Multi-Hop Lexical Bridge Expansion (Budget = 600 tokens, N = 7)

| Config | Page Recall | Full Multi-Hop | MRR | Avg Tokens | Violations | P50 (ms) |
|---|---:|---:|---:|---:|---:|---:|
| `explicit_graph_only` | 50.00% | 0.00% | 1.0000 | 41.7 | 0 | 0.15 |
| **`with_lexical_bridge`** | **100.00%** | **100.00%** | **1.0000** | **69.4** | **0** | **0.31** |

### 1c. Verifiable Citation Relocation & Live Freshness (5 anchors, avg ~50 us/check)

| Lifecycle Check | Pass Rate |
|---|---:|
| Intact byte/hash match | **100.00%** |
| Moved span relocation | **100.00%** |
| Changed content detection | **100.00%** |
| Missing file detection | **100.00%** |
| Live disk drift guard (`verify_freshness`) | **PASS** |

### 2. OKF v0.3 Governance Correctness

| Check | Result |
|---|---:|
| Retired leakage rate (6 queries, lexical + hybrid) | **0.00%** |
| Redirect resolution rate (1-hop, 2-hop, frontmatter-only stub) | **100.00%** |
| Fresh `human_verified` > `deprecated` / expired `stale_after` | **100.00%** |
| Agent-Edit Trust Reset pass rate (custom YAML preserved) | **100.00%** |
| `validate_bundle` precision / recall (6/6 seeded defects) | **100.00% / 100.00%** |

### 3. Corpus Scaling & Incremental Equivalence

| Pages | Units | Links | Rebuild (ms) | Warm Refresh (ms) | DB Size (KB) | Inc Add / Edit / Del (ms) | Equiv vs Full | Query P50 / P95 (ms) |
|---:|---:|---:|---:|---:|---:|---:|:---:|---:|
| 100 | 400 | 200 | 23.8 | 0.4 | 1,272.0 | 0.39 / 0.36 / 0.19 | PASS | 1.69 / 1.91 |
| 500 | 2,000 | 1,000 | 131.2 | 1.5 | 5,872.0 | 0.61 / 0.44 / 0.25 | PASS | 5.51 / 5.90 |
| 1,000 | 4,000 | 2,000 | 273.0 | 2.9 | 11,604.0 | 0.42 / 0.40 / 0.21 | PASS | 10.10 / 10.31 |

### 4. Concurrent Read Throughput (SQLite WAL, 500-page Space)

| Threads | Queries | Wall (ms) | Throughput (QPS) | P50 (ms) | P95 (ms) | Errors |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 40 | 220.1 | 181.8 | 5.45 | 5.85 | 0 |
| 4 | 160 | 620.2 | 258.0 | 14.90 | 19.14 | 0 |
| 8 | 320 | 2,376.6 | 134.7 | 58.46 | 67.28 | 0 |

## How to Run

### Default Offline Benchmark (Zero API Keys Required)

```bash
cargo run --manifest-path benchmarks/retrieval-bench/Cargo.toml --release --locked \
  -- --out benchmarks/retrieval-bench/results/baseline_results.json
```

### Remote Dense Embeddings (OpenAI-Compatible API)

```bash
export COWIKI_EMBEDDING_URL="https://api.openai.com/v1/embeddings"
export COWIKI_EMBEDDING_API_KEY="your-key"
export COWIKI_EMBEDDING_MODEL="text-embedding-3-small"

cargo run --manifest-path benchmarks/retrieval-bench/Cargo.toml --release --locked \
  -- --embedder remote --scale-pages 100 --queries-per-thread 10 \
  --out /tmp/cowiki-remote-bench.json
```

### External Multi-Hop Dataset (JSONL)

Each line in the JSONL file should contain:

```json
{"id":"q1","question":"...","supporting_titles":["Page A","Page B"],"paragraphs":[{"title":"Page A","text":"...","links":["Page B"]},{"title":"Page B","text":"..."}]}
```

Run:

```bash
cargo run --manifest-path benchmarks/retrieval-bench/Cargo.toml --release --locked \
  -- --dataset /path/to/multihop.jsonl --out /tmp/cowiki-ext-bench.json
```

### Unit Tests

```bash
cargo test --manifest-path benchmarks/retrieval-bench/Cargo.toml --locked
```
