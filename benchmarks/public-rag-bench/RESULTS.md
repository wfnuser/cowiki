# Public RAG Benchmark Evaluation Report (`RAMDocs` & `MultiHop-RAG`)

> **Historical measurements.** These runs predate the corrected RAMDocs scorer
> and the hard limit for individual unbroken words. The original per-row
> predictions are required to recompute scores. See [offline rescoring](README.md#scoring-version).

This report documents our standalone Python retrieval and conflict-arbitration **prototype** (`benchmarks/public-rag-bench/`) evaluated on two public RAG benchmarks — **RAMDocs** and **MultiHop-RAG** — using controlled same-backbone ablations across stratified development and held-out slices.

> **Scope & Product Boundary**: `multihop_index.py` and `ramdocs_engine.py` are standalone stdlib Python prototypes (SQLite FTS5 + HTTP API clients) and **do not call `crates/cowiki-knowledge`**. Section 4 explicitly maps which components exist in CoWiki's shipped Rust engine versus which remain Python-only research prototypes.

All runs were executed locally on an **Apple M4 (16 GB, zero local GPU)** using standard OpenAI-compatible APIs (`qwen-plus`, `qwen-flash`, `text-embedding-v4`, `gte-rerank-v2`) with local SQLite response caching and zero fine-tuning.

---

## 1. Evaluation Protocol, Fairness Invariants & Known Caveats

Every run enforces four testable harness invariants (verified offline by `tests/test_harness.py`, executed in CI via `.github/workflows/ci.yml`):

1. **Same-Backbone Controlled Baselines**: Every headline gain is measured against an internal baseline using the **exact same LLM backbone, chunker, and dataset slice**. Published academic paper numbers are cited strictly as uncontrolled reference context (different backbones, full vs stratified subsets, and different tokenizers).
2. **Official Scoring Parity**:
   - **MultiHop-RAG**: Implements `yixuantt/MultiHop-RAG`'s `retrieval_evaluate.py` metrics (`Hits@10`, `Hits@4`, `MAP@10`, `MRR@10` over non-null queries) plus stricter multi-hop completeness (`AllGold@10`: all gold facts covered in top-10; `EvidenceRecall@10`: mean fraction of gold facts covered) and End-to-End QA including `null_query` abstention. Returned payloads contain only the clean body chunk (no injected metadata wrappers or full-article inflation).
   - **RAMDocs**: Computes strict set exact match (`EM_strict`: exact match against the gold answer set with zero misinformation leak), paper-style match (`EM_paper`), token/answer `F1`, `MisinfoLeakRate`, `FullGoldRecallRate`, and LLM calls per query.
3. **Zero Silent Filtering**: Every API-errored row remains in the denominator and is scored as `0`, with `api_errors` reported explicitly. All medium-batch results below completed with **`api_errors = 0`** across all `300/300` RAMDocs queries and all `352/352` non-null MultiHop-RAG queries.
4. **Approximate Chunk-Size Parity (MultiHop-RAG)**: To keep the harness stdlib-only, `estimate_tokens()` (`src/cowiki_bench/metrics.py`) counts regex word/punctuation spans capped at `<= 256` rather than running LlamaIndex's default `tiktoken` BPE tokenizer. Measuring all `6,203` indexed chunks offline:

   | Length Metric (`N = 6,203` chunks) | Min | P50 | Mean | P90 | P95 | Max |
   | --- | ---: | ---: | ---: | ---: | ---: | ---: |
   | `estimate_tokens` (regex) | 13 | 241 | 230.1 | 254 | 255 | 256 |
   | Whitespace words | 8 | 191 | 183.0 | 208 | 212 | 231 |
   | Characters | 44 | 1,116 | 1,077.8 | 1,247 | 1,282 | 1,460 |
   | Approximate BPE tokens (`chars / 4.0`) | 11 | 279 | 269.5 | 312 | 320 | 365 |

   Roughly `75.6%` of chunks exceed `256` approximate BPE tokens (~10–15% larger on average than strict `tiktoken` 256-token chunks). Larger chunks hold more co-occurring evidence sentences, which elevates absolute `Hits@K` — this partly explains why even plain `bm25_raw` scores `84.66%` against the MultiHop-RAG paper's `74.67%` dense+rerank baseline. Accordingly, **only same-chunk internal deltas across our 8 retrieval tiers are controlled comparisons**.

---

## 2. RAMDocs: Synthetic Conflict & Misinformation Resolution (Python Prototype)

### 2.1 Controlled Same-Backbone Results (`qwen-plus`, `api_errors = 0` on all 300 rows)

We report the held-out selection set (`val100 + ext100`, `n = 200`, never used for prompt authoring) **separately** from the combined `med300` slice (`300 / 500 = 60%`, which includes `dev100`):

| Prototype Method (`qwen-plus`) | `dev100` (`n=100`, tuned) `EM_strict` | `val100` (`n=100`) `EM_strict` | `ext100` (`n=100`) `EM_strict` | **Held-Out `val100+ext100` (`n=200`) `EM_strict`** | **`med300` (`n=300`) `EM_strict`** | `med300` `EM_paper` | `med300` F1 | `med300` MisinfoLeak | `med300` FullGold | Calls/Q |
| --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `baseline_standard_rag` (same-backbone control) | 35.00% | 40.00% | 47.00% | 43.50% | 40.67% | 45.00% | 0.7601 | 18.00% | 56.00% | 1.0 |
| `cowiki_compiled_arbiter_v5` (parametric elicitation) | 45.00% | 50.00% | 47.00% | 48.50% | 47.33% | 49.33% | 0.7957 | 10.33% | 55.67% | 2.86 |
| **`cowiki_compiled_arbiter_v4` (fork-diff arbiter)** | **51.00%** | **63.00%** | **65.00%** | **64.00%** | **59.67%** | **63.00%** | **0.8254** | **9.00%** | **67.67%** | **2.0** |
| **Controlled Delta (`v4` vs `baseline_standard_rag`)** | **+16.00 pp** | **+23.00 pp** | **+18.00 pp** | **+20.50 pp** | **+19.00 pp** | **+18.00 pp** | **+0.0653** | **-9.00 pp (-50% rel.)** | **+11.67 pp** | +1.0 |

*Uncontrolled academic context (full 500, Llama-3.3-70B, MADAM-RAG COLM 2025)*: Standard RAG `32.60%` (1 call/q), MADAM-RAG `34.40%` (~18 calls/q). Note that our same-backbone `qwen-plus` Standard RAG baseline already scores `40.67%` on `med300` (~8 pp above Llama-3.3-70B Standard RAG), so cross-paper deltas are not controlled.

Source JSONs (all `api_errors = 0`): [`ramdocs_dev100_qwen-plus_v4.json`](results/ramdocs_dev100_qwen-plus_v4.json), [`ramdocs_val100_blind_qwen-plus_v4.json`](results/ramdocs_val100_blind_qwen-plus_v4.json), [`ramdocs_ext100_blind_qwen-plus.json`](results/ramdocs_ext100_blind_qwen-plus.json), [`ramdocs_med300_qwen-plus.json`](results/ramdocs_med300_qwen-plus.json).

### 2.2 Negative Ablations & Methodology Disclosures

- **`v3` (Stage-1 identity-collision alerts)**: Regressed `dev100` `EM_strict` from `50.0%` (`v2`) to `44.0%` (`FullGold` `57% → 45%`) due to over-pruning distinct homonymous entities.
- **`v5` (parametric internal-knowledge elicitation)**: Completed across all `n = 300/300` queries (`api_errors = 0`) and underperformed `v4` on every slice (`dev100`: `45.0%` vs `51.0%`; `val100`: `50.0%` vs `63.0%`; `ext100`: `47.0%` vs `65.0%`; `med300`: `47.33%` vs `59.67%`) while consuming `2.86` calls/query. On ambiguous multi-entity questions, eliciting parametric internal knowledge caused the arbiter to drop valid minority entities or override document-grounded diffs.
- **Selection-set disclosure**: Because `v5` was evaluated on `val100` and `ext100` alongside `v4` and rejected in favor of `v4`, `val100 + ext100` functioned as a **held-out model-selection set** rather than an untouched final test set.
- **Dataset-construction limitation (do not interpret as general conflict arbitration)**: `ramdocs_engine.py`'s `v4` prompt rules explicitly encode structural properties of how RAMDocs constructs synthetic misinformation from Wikipedia passages (e.g. Wikipedia UI chrome stripping at `ramdocs_engine.py`, treating single-fact edits or appended contradictory sentences in verbatim copies as tampered forks, and preserving single-document secondary entities). Because `val100` and `ext100` come from the same synthetic generator, strong scores on those slices rule out overfitting to individual `dev100` examples, **not** overfitting to RAMDocs's misinformation-generation pattern. Real-world enterprise or scientific contradictions rarely take the form of verbatim-fork tampering.

---

## 3. MultiHop-RAG: Multi-Hop Retrieval & End-to-End QA (Python Prototype)

### 3.1 Controlled 8-Tier Retrieval Ablation (`med400` = `352` Non-Null + `48` Null, Same Chunks Across All Tiers)

| Tier / Prototype Method | Mode / Models | `dev100` (88) `Hits@10` | `val100` (88) `Hits@10` | `ext200` (176) `Hits@10` | **Held-Out `val+ext` (264) `Hits@10`** | **`med400` (352) `Hits@10`** | `med400` `Hits@4` | `med400` `MAP@10` | `med400` `MRR@10` | `med400` `AllGold@10` | `med400` `EvRec@10` |
| --- | --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| 1. `bm25_raw` (control) | Offline CPU (SQLite FTS5) | 80.68% | 82.95% | 87.50% | 85.98% | 84.66% | 72.16% | 0.2930 | 0.5877 | 23.58% | 53.60% |
| 2. `bm25_okf_meta` | Offline CPU (+ metadata col) | 88.64% | 90.91% | 89.77% | 90.15% | 89.77% | 80.68% | 0.3261 | 0.6537 | 27.27% | 57.60% |
| 3. `bm25_okf_lexical_bridge` | Offline CPU (+ bridge terms) | 84.09% | 88.64% | 89.77% | 89.39% | 88.07% | 79.26% | 0.3287 | 0.6500 | 27.56% | 56.94% |
| 4. `bm25_okf_ppr_slots` | Offline CPU (+ Slots + PPR) | 88.64% | 89.77% | 92.05% | 91.29% | 90.62% | 76.42% | 0.3020 | 0.5878 | 33.24% | 61.43% |
| 5. `hybrid_dense_ppr` | + `text-embedding-v4` (512d) | 89.77% | 93.18% | 93.18% | 93.18% | 92.33% | 80.40% | 0.3230 | 0.6244 | 34.66% | 63.71% |
| 6. `hybrid_dense_ppr_rerank` | + `gte-rerank-v2` | 90.91% | **96.59%** | 94.32% | 95.08% | 94.03% | 88.07% | 0.3878 | 0.7299 | 44.89% | 70.27% |
| 7. `hybrid_multihop_decomposed_rerank` | + `qwen-flash` sub-queries | **95.45%** | 94.32% | **97.16%** | **96.21%** | **96.02%** | 88.64% | 0.3902 | 0.7157 | 44.32% | 71.71% |
| **8. `hybrid_dual_rerank_fusion`** | **Full + Decomposed RRF** | 93.18% | **96.59%** | 96.02% | **96.21%** | **95.45%** | **90.91%** | **0.4061** | **0.7445** | **47.73%** | **72.73%** |
| **Controlled Delta (Tier 8 vs `bm25_raw`)** | — | **+12.50 pp** | **+13.64 pp** | **+8.52 pp** | **+10.23 pp** | **+10.79 pp** | **+18.75 pp** | **+0.1131** | **+0.1568** | **+24.15 pp (2.0×)** | **+19.13 pp** |

*Uncontrolled academic context (full 2,256 non-null, MultiHop-RAG COLM 2024, `tiktoken` 256-token `SentenceSplitter`)*: best reported dense + `bge-reranker-large` is `74.67% Hits@10`, `~0.54 MRR@10`. See §1 item 4 on chunk-size differences before interpreting absolute gaps.

Source JSONs: [`multihop_dev100_final_7tier.json`](results/multihop_dev100_final_7tier.json), [`multihop_val100_blind_final_7tier.json`](results/multihop_val100_blind_final_7tier.json), [`multihop_ext200_blind_ablation.json`](results/multihop_ext200_blind_ablation.json), [`multihop_med400_ablation.json`](results/multihop_med400_ablation.json).

**Honest reading of `bm25_okf_lexical_bridge` (Tier 3)**: On MultiHop-RAG `med400`, adding query-time lexical bridge terms **produced no overall gain** over `bm25_okf_meta` (`88.07%` vs `89.77% Hits@10`, `79.26%` vs `80.68% Hits@4`, `0.6500` vs `0.6537 MRR@10`, `56.94%` vs `57.60% EvRec@10`, with tiny `+0.0026 MAP@10` / `+0.29 pp AllGold@10`). This empirical negative result is why lexical bridging remains **opt-in (`default: false`)** in CoWiki's Rust engine (`crates/cowiki-knowledge`).

### 3.2 MultiHop-RAG End-to-End QA (`dev100`, `n = 100` incl. 12 `null_query`, `qwen-plus` Reader)

| Retrieval Tier (Same Reader Model) | Overall Official Acc | `inference_query` (32) | `comparison_query` (34) | `temporal_query` (22) | `null_query` Abstention (12) | Avg Context Tokens |
| --- | :---: | :---: | :---: | :---: | :---: | :---: |
| `bm25_raw` | 68.00% | 96.88% | 55.88% | 31.82% | 91.67% | 2,334 |
| **`hybrid_multihop_decomposed_rerank`** | **77.00% (+9.00 pp)** | **96.88%** | **61.76% (+5.88 pp)** | **63.64% (+31.82 pp, 2×)** | **91.67%** | **2,275 (-2.5%)** |

Source JSON: [`multihop_qa_dev100_qwen-plus.json`](results/multihop_qa_dev100_qwen-plus.json).

---

## 4. Product Mapping: Shipped `crates/cowiki-knowledge` vs Python Prototype

| Capability Evaluated Here | Shipped in `crates/cowiki-knowledge` (Rust)? | Notes |
| --- | :---: | --- |
| SQLite FTS5 lexical BM25 + OKF v0.3 metadata weighting | **Yes** | Core production search & governance engine |
| Cached dense embeddings (local hash + OpenAI-compatible remote) | **Yes** | Content-addressed `embedding_cache` in SQLite |
| Explicit 1-hop/2-hop Markdown & wikilink `#anchor` graph | **Yes** | Not exercised by MultiHop-RAG (no internal links in news articles) |
| Query-time salient-term lexical bridge expansion | **Opt-in (`default: false`)** | Separate PR (`#183`); kept opt-in given no gain on MultiHop-RAG |
| Passage-Entity bipartite PPR (`bm25_okf_ppr_slots`) | **No (Python prototype only)** | Candidate for future Rust porting based on `+5.97 pp AllGold@10` offline lift |
| Rule / LLM multi-slot query decomposition | **No (Python prototype only)** | Used in Tiers 4, 7, 8 |
| Cross-encoder reranker (`gte-rerank-v2`) & dual-granularity RRF | **No (Python prototype only)** | Highest single retrieval lift (`+10.23 pp AllGold@10` on `med400`) |
| 2-call Fork-Diff Compiled Arbiter (`ramdocs_engine.py`) | **No (Python prototype only)** | Experimental prototype; prompts tailored to RAMDocs fork structure |

---

## 5. How to Reproduce

```bash
cd benchmarks/public-rag-bench

# 1. Offline unit tests (0 API calls; also run in CI)
python3 -B -m unittest discover -s tests -v

# 2. Download public datasets into data/ (gitignored)
python3 -B scripts/fetch_datasets.py --benchmarks ramdocs,multihop_rag

# 3. Run RAMDocs med300 (same-backbone baseline vs v4 vs v5)
export COWIKI_BENCH_API_KEY=...
export COWIKI_BENCH_BASE_URL=https://dashscope.aliyuncs.com/compatible-mode/v1
python3 -B scripts/run_ramdocs_bench.py \
  --slice slices/ramdocs_med300.json \
  --methods baseline_standard_rag,cowiki_compiled_arbiter_v4,cowiki_compiled_arbiter_v5 \
  --model qwen-plus

# 4. Run MultiHop-RAG med400 8-tier ablation
python3 -B scripts/run_multihop_bench.py \
  --slice slices/multihop_med400.json \
  --methods bm25_raw,bm25_okf_meta,bm25_okf_lexical_bridge,bm25_okf_ppr_slots,hybrid_dense_ppr,hybrid_dense_ppr_rerank,hybrid_multihop_decomposed_rerank,hybrid_dual_rerank_fusion \
  --embed-model text-embedding-v4 --embed-dim 512 --rerank-model gte-rerank-v2 --decompose-model qwen-flash
```
