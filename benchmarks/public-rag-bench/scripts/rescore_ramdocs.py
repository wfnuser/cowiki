#!/usr/bin/env python3
"""Rescore one saved RAMDocs prediction JSONL file locally, ignoring old scores."""

import argparse
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from cowiki_bench.metrics import RAMDOCS_SCORER, aggregate_ramdocs_scores, score_ramdocs_instance


def rescore(path: Path) -> dict:
    seen = set()
    scores = []
    with path.open(encoding="utf-8") as stream:
        for line, raw in enumerate(stream, 1):
            row = json.loads(raw)
            if row.get("error"):
                raise ValueError(f"Failed prediction at line {line}. Retry it before scoring.")
            if row["idx"] in seen:
                raise ValueError(f"Duplicate index at line {line}")
            seen.add(row["idx"])
            answers = [row[key] for key in ("predicted_answers", "gold_answers", "wrong_answers")]
            if not all(isinstance(items, list) for items in answers):
                raise ValueError(f"Expected lists of answers at line {line}")
            scores.append(score_ramdocs_instance(*answers))
    if not scores:
        raise ValueError("No predictions found")
    return {"scorer": RAMDOCS_SCORER, **aggregate_ramdocs_scores(scores)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("predictions", type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(rescore(args.predictions), indent=2))
    except (OSError, ValueError, KeyError, TypeError) as exc:
        parser.error(str(exc))
