"""Count a scored `mqlc bench` run's wrong answers by the classes #22 used.

Reads the run's `scores.jsonl` and `results.jsonl` only, so it needs no
MongoDB. Of a run that voted between candidates (ADR 0017), the candidate
voted for; records skipped for a context overflow are left out. Each wrong
answer (Soft-EX) falls in one class, checked in this order: the gold pipeline
failed, the predicted query failed to run, it ran and returned no rows, or it
ran and returned the wrong rows; of those, the ones where no field matches
the gold answer's are counted again.

    uv run --project scoring scoring/errors.py runs/<name>
"""

import argparse
import sys
from pathlib import Path

from score import counted, read_jsonl

NO_FIELD_MATCHES = "Could not find any matched columns"
GOLD_FAILS = "gold pipeline failed"
CLASSES = ("wrong_rows", "no_field_matches", "empty", "fails_to_run", "gold_fails")
LABELS = {"wrong_rows": "runs, wrong rows", "no_field_matches": "  of them no field matches gold",
          "empty": "empty result", "fails_to_run": "fails to run", "gold_fails": "gold fails"}


def error_classes(run: Path) -> dict:
    row_counts = {(r["sample_id"], r["candidate"]): r.get("row_count")
                  for r in read_jsonl(run / "results.jsonl")}
    scores = [s for s in read_jsonl(run / "scores.jsonl") if counted(s) and not s["skipped"]]
    result = {"questions": len(scores), "wrong": 0} | dict.fromkeys(CLASSES, 0)
    for s in scores:
        if s["soft_ex"]:
            continue
        result["wrong"] += 1
        if GOLD_FAILS in s["message"]:
            result["gold_fails"] += 1
        elif not s["exec_ok"]:
            result["fails_to_run"] += 1
        elif row_counts[(s["sample_id"], s["candidate"])] == 0:
            result["empty"] += 1
        else:
            result["wrong_rows"] += 1
            result["no_field_matches"] += NO_FIELD_MATCHES in s["message"]
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("run_dir", type=Path)
    args = parser.parse_args()

    r = error_classes(args.run_dir)
    n = r["questions"]
    print(f"{args.run_dir}: {r['wrong']} of {n} questions wrong")
    for cls in CLASSES:
        print(f"{LABELS[cls]:<32}{r[cls]:>6}{100 * r[cls] / n if n else 0:>7.1f}%")


if __name__ == "__main__":
    sys.exit(main())
