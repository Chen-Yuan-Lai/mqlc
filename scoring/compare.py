"""Compare two scored `mqlc bench` runs question by question.

Pairs the records of run A and run B by sample: of a run that voted between
candidates (ADR 0017), the one voted for unless `--a-candidate` or
`--b-candidate` names another (0 is the run with one candidate, at no extra
cost); of any other run, its only candidate. A record skipped for a context
overflow in either run is left out, as is one only one run answered. For each
metric it reports both shares over the paired questions, how many questions
only A or only B got right, B's share minus A's with the half-width of its
95% interval (the `± ` in the README's score tables), and the exact
two-sided McNemar p-value over those disagreements. The answer fields metrics
(ADR 0016) of a run scored before them are its only output's. Cost is summed
over the paired questions: of the candidate compared when one is named, of
every candidate otherwise. `--only` compares the questions whose sample ids a
file lists, one a line, as if the runs had asked no others.

    uv run --project scoring scoring/compare.py runs/<a> runs/<b> [--b-candidate 0]
        [--only ids.txt]
"""

import argparse
import sys
from collections import defaultdict
from math import comb, sqrt
from pathlib import Path

from score import counted, read_jsonl

METRICS = ("exec_ok", "soft_ex", "strict_ex", "answer_exec_ok", "answer_soft_ex",
           "answer_strict_ex")
LABELS = {"exec_ok": "Exec-Rate", "soft_ex": "Soft-EX", "strict_ex": "Strict-EX",
          "answer_exec_ok": "A-Exec", "answer_soft_ex": "A-Soft", "answer_strict_ex": "A-Strict"}


def scored(row: dict) -> dict:
    """`row` with the answer fields metrics of its only output when it has
    none of its own."""
    return {f"answer_{m}": row[m] for m in ("exec_ok", "soft_ex", "strict_ex")} | row


def picked(row: dict, candidate: int | None) -> bool:
    """Whether `row` stands for its sample: the candidate asked for, else
    the one voted for, else the only one."""
    if candidate is not None:
        return row["candidate"] == candidate
    return counted(row)


def rows(run: Path, candidate: int | None) -> dict:
    return {s["sample_id"]: scored(s) for s in read_jsonl(run / "scores.jsonl")
            if picked(s, candidate) and not s["skipped"]}


def mcnemar(only_a: int, only_b: int) -> float:
    n = only_a + only_b
    tail = sum(comb(n, i) for i in range(min(only_a, only_b) + 1)) / 2**n
    return min(1.0, 2 * tail)


def paired_difference(only_a: int, only_b: int, n: int) -> tuple[float, float]:
    """B's share minus A's, in points, and the half-width of its 95% interval
    (normal approximation for a paired difference of proportions)."""
    if not n:
        return 0.0, 0.0
    diff = (only_b - only_a) / n
    se = sqrt(only_a + only_b - (only_b - only_a) ** 2 / n) / n
    return 100 * diff, 100 * 1.96 * se


def compare_runs(run_a: Path, run_b: Path, a_candidate: int | None = None,
                 b_candidate: int | None = None, only: set[str] | None = None) -> dict:
    a, b = rows(run_a, a_candidate), rows(run_b, b_candidate)
    if only is not None:
        a, b = ({k: row for k, row in run.items() if k in only} for run in (a, b))
    paired = sorted(a.keys() & b.keys())
    n = len(paired)
    result = {"paired": n, "unpaired": {"a": len(a.keys() - b.keys()), "b": len(b.keys() - a.keys())}}
    for metric in METRICS:
        only_a = sum(a[k][metric] and not b[k][metric] for k in paired)
        only_b = sum(b[k][metric] and not a[k][metric] for k in paired)
        share = lambda run: 100 * sum(run[k][metric] for k in paired) / n if n else 0.0
        diff, half_width = paired_difference(only_a, only_b, n)
        result[metric] = {"a": share(a), "b": share(b), "only_a": only_a, "only_b": only_b,
                          "diff": diff, "half_width": half_width, "p": mcnemar(only_a, only_b)}
    result["cost_usd"] = {}
    for name, run, candidate in (("a", run_a, a_candidate), ("b", run_b, b_candidate)):
        costs = defaultdict(float)
        for r in read_jsonl(run / "results.jsonl"):
            if candidate is None or r["candidate"] == candidate:
                costs[r["sample_id"]] += r.get("cost_usd") or 0
        result["cost_usd"][name] = sum(costs[k] for k in paired)
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("run_a", type=Path)
    parser.add_argument("run_b", type=Path)
    for run in ("a", "b"):
        parser.add_argument(f"--{run}-candidate", type=int, metavar="N",
                            help=f"compare candidate N of run {run.upper()}, not the one voted for")
    parser.add_argument("--only", type=Path, metavar="FILE",
                        help="compare only the questions whose sample ids FILE lists, one a line")
    args = parser.parse_args()

    only = set(args.only.read_text().split()) if args.only else None
    r = compare_runs(args.run_a, args.run_b, args.a_candidate, args.b_candidate, only)
    print(f"A = {args.run_a}\nB = {args.run_b}")
    if only is not None:
        print(f"only the {len(only)} questions listed in {args.only}")
    print(f"{r['paired']} paired questions; unpaired: {r['unpaired']['a']} only in A, "
          f"{r['unpaired']['b']} only in B")
    print(f"{'metric':<11}{'A':>8}{'B':>8}{'B - A':>16}{'only A':>8}{'only B':>8}{'p':>8}")
    for metric in METRICS:
        m = r[metric]
        diff = f"{m['diff']:+.2f} ± {m['half_width']:.2f}"
        print(f"{LABELS[metric]:<11}{m['a']:>7.2f}%{m['b']:>7.2f}%{diff:>16}{m['only_a']:>8}{m['only_b']:>8}"
              f"{m['p']:>8.3f}")
    print(f"cost       ${r['cost_usd']['a']:.4f} vs ${r['cost_usd']['b']:.4f}")


if __name__ == "__main__":
    sys.exit(main())
