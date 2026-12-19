# Public RAG Benchmark Prototype (`benchmarks/public-rag-bench`)

Standalone, stdlib-only Python benchmark harness and **research prototype** evaluating candidate retrieval and conflict-arbitration algorithms on **RAMDocs** and **MultiHop-RAG** across stratified development and held-out slices (`dev100`, `val100`, `ext100`/`ext200` → combined `med300`/`med400`).

> **Note**: This harness is a standalone Python prototype (`multihop_index.py`, `ramdocs_engine.py`) and does **not** invoke CoWiki's shipped Rust engine (`crates/cowiki-knowledge`). See **[`RESULTS.md`](RESULTS.md)** for the full methodology, shipped-vs-prototype feature mapping, chunk-size histogram, negative ablations, and limitations.

## Scoring version

New RAMDocs summaries use `normalized-set-v2`. Strict EM requires equality of the
normalized answer sets. Exact known-wrong predictions count as leakage even
when they are substrings of gold answers. Relaxed scores reserve exact matches
first and then use maximum one-to-one matching for the remaining candidates.

The checked-in tables and JSON summaries predate this correction. Treat the
RAMDocs numbers as historical until the original predictions are rescored.
The ignored per-method JSONL dumps contain the answers required for offline
rescoring. Aggregated JSON alone cannot recover them.

```bash
python3 -B scripts/rescore_ramdocs.py results/runs/ramdocs_ramdocs_med300_baseline_standard_rag_qwen-plus.jsonl
```

## Historical controlled results

### 1. RAMDocs (`qwen-plus`, `api_errors = 0`, all `300/300` rows complete)

| Python Prototype Method | `dev100` (100) `EM_strict` | `val100` (100) `EM_strict` | `ext100` (100) `EM_strict` | **Held-Out `val+ext` (200) `EM_strict`** | **`med300` (300) `EM_strict`** | `med300` `EM_paper` | `med300` F1 | MisinfoLeak | Calls/Q |
| --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `baseline_standard_rag` (control) | 35.00% | 40.00% | 47.00% | 43.50% | 40.67% | 45.00% | 0.7601 | 18.00% | 1.0 |
| `cowiki_compiled_arbiter_v5` | 45.00% | 50.00% | 47.00% | 48.50% | 47.33% | 49.33% | 0.7957 | 10.33% | 2.86 |
| **`cowiki_compiled_arbiter_v4`** | **51.00%** | **63.00%** | **65.00%** | **64.00%** | **59.67%** | **63.00%** | **0.8254** | **9.00%** | **2.0** |
| **Delta (`v4` vs `baseline`)** | **+16.00 pp** | **+23.00 pp** | **+18.00 pp** | **+20.50 pp** | **+19.00 pp** | **+18.00 pp** | **+0.0653** | **-9.00 pp** | +1.0 |

*Caveats*: `val100+ext100` served as a held-out selection set between `v4` and `v5`; `v4` prompts exploit RAMDocs's synthetic Wikipedia-fork tampering structure and should not be interpreted as general conflict arbitration (see [`RESULTS.md`](RESULTS.md#22-negative-ablations--methodology-disclosures)).

### 2. MultiHop-RAG Retrieval (`med400` = `352` Non-Null + `48` Null, Same Chunks Across All 8 Tiers)

| Python Prototype Method | Mode | `dev100` (88) `Hits@10` | `val100` (88) `Hits@10` | `ext200` (176) `Hits@10` | **Held-Out (264) `Hits@10`** | **`med400` (352) `Hits@10`** | `Hits@4` | `MAP@10` | `MRR@10` | `AllGold@10` | `EvRec@10` |
| --- | --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `bm25_raw` (control) | Offline CPU | 80.68% | 82.95% | 87.50% | 85.98% | 84.66% | 72.16% | 0.2930 | 0.5877 | 23.58% | 53.60% |
| `bm25_okf_meta` | Offline CPU | 88.64% | 90.91% | 89.77% | 90.15% | 89.77% | 80.68% | 0.3261 | 0.6537 | 27.27% | 57.60% |
| `bm25_okf_lexical_bridge` | Offline CPU | 84.09% | 88.64% | 89.77% | 89.39% | 88.07% | 79.26% | 0.3287 | 0.6500 | 27.56% | 56.94% |
| `bm25_okf_ppr_slots` | Offline CPU | 88.64% | 89.77% | 92.05% | 91.29% | 90.62% | 76.42% | 0.3020 | 0.5878 | 33.24% | 61.43% |
| `hybrid_dense_ppr` | + `text-embedding-v4` | 89.77% | 93.18% | 93.18% | 93.18% | 92.33% | 80.40% | 0.3230 | 0.6244 | 34.66% | 63.71% |
| `hybrid_dense_ppr_rerank` | + `gte-rerank-v2` | 90.91% | **96.59%** | 94.32% | 95.08% | 94.03% | 88.07% | 0.3878 | 0.7299 | 44.89% | 70.27% |
| `hybrid_multihop_decomposed_rerank` | + `qwen-flash` | **95.45%** | 94.32% | **97.16%** | **96.21%** | **96.02%** | 88.64% | 0.3902 | 0.7157 | 44.32% | 71.71% |
| **`hybrid_dual_rerank_fusion`** | **Dual RRF** | 93.18% | **96.59%** | 96.02% | **96.21%** | **95.45%** | **90.91%** | **0.4061** | **0.7445** | **47.73%** | **72.73%** |

- **Controlled delta (`hybrid_dual_rerank_fusion` vs `bm25_raw`)**: `+10.79 pp Hits@10`, `+18.75 pp Hits@4`, `+0.1131 MAP@10`, `+0.1568 MRR@10`, `+24.15 pp AllGold@10` (2.0×), `+19.13 pp EvRec@10`.
- **Negative finding**: `bm25_okf_lexical_bridge` showed no overall gain over `bm25_okf_meta` on MultiHop-RAG (`88.07%` vs `89.77% Hits@10`).
- **Chunking note**: `estimate_tokens` uses regex word/punctuation counting (`mean = 230.1` regex tokens ≈ `~269.5` approximate BPE tokens; see [`RESULTS.md`](RESULTS.md#1-evaluation-protocol-fairness-invariants--known-caveats)), so internal same-chunk deltas are the controlled comparison.
- **End-to-End QA (`dev100`, `qwen-plus` Reader, `n = 100` incl. 12 `null_query`)**: `bm25_raw` `68.00%` → `hybrid_multihop_decomposed_rerank` **`77.00% (+9.00 pp)`**, doubling `temporal_query` (`31.82% → 63.64%`) with `91.67%` `null_query` abstention and lower context tokens (`2,334 → 2,275`).

## Quickstart

```bash
# 1. Offline unit tests (0 API calls; executed in CI)
python3 -B -m unittest discover -s tests -v

# 2. Fetch datasets into data/ (gitignored)
python3 -B scripts/fetch_datasets.py --benchmarks ramdocs,multihop_rag

# 3. Generate deterministic stratified slices (checked-in under slices/)
python3 -B scripts/prepare_slices.py --n 100 --seed 42
python3 -B scripts/prepare_heldout_val.py --n 100 --seed 1337
python3 -B scripts/prepare_medium_slices.py

# 4. Run MultiHop-RAG med400 8-tier ablation
export COWIKI_BENCH_API_KEY=...
export COWIKI_BENCH_BASE_URL=https://dashscope.aliyuncs.com/compatible-mode/v1
python3 -B scripts/run_multihop_bench.py \
  --slice slices/multihop_med400.json \
  --methods bm25_raw,bm25_okf_meta,bm25_okf_lexical_bridge,bm25_okf_ppr_slots,hybrid_dense_ppr,hybrid_dense_ppr_rerank,hybrid_multihop_decomposed_rerank,hybrid_dual_rerank_fusion \
  --embed-model text-embedding-v4 --embed-dim 512 --rerank-model gte-rerank-v2 --decompose-model qwen-flash

# 5. Run MultiHop-RAG End-to-End QA
python3 -B scripts/run_multihop_qa_bench.py --slice slices/multihop_dev100.json --reader-model qwen-plus

# 6. Run RAMDocs med300 (same-backbone baseline vs v4 vs v5)
python3 -B scripts/run_ramdocs_bench.py \
  --slice slices/ramdocs_med300.json \
  --methods baseline_standard_rag,cowiki_compiled_arbiter_v4,cowiki_compiled_arbiter_v5 \
  --model qwen-plus
```
