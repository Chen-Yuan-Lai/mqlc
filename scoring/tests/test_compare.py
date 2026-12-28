import json

import pytest

import compare


def write_run(path, outcomes, cost=0.001):
    """`outcomes` maps a sample id to (soft_ex, strict_ex), or to None when
    the record was skipped for a context overflow."""
    path.mkdir()
    scores, results = [], []
    for sample_id, outcome in outcomes.items():
        skipped = outcome is None
        soft, strict = outcome or (False, False)
        scores.append({"sample_id": sample_id, "db_id": "pets", "candidate": 0,
                       "skipped": skipped, "exec_ok": not skipped, "soft_ex": soft,
                       "strict_ex": strict, "message": ""})
        results.append({"sample_id": sample_id, "candidate": 0,
                        "cost_usd": None if skipped else cost})
    (path / "scores.jsonl").write_text("".join(json.dumps(s) + "\n" for s in scores))
    (path / "results.jsonl").write_text("".join(json.dumps(r) + "\n" for r in results))
    return path


def test_compares_two_runs_question_by_question(tmp_path):
    # Soft-EX: A alone is right on q1..q6, B alone on none -> 6 vs 0.
    # Strict-EX: A alone on q1, B alone on q7..q15 -> 1 vs 9.
    a, b = {}, {}
    for i in range(1, 7):
        a[f"dev_{i}"], b[f"dev_{i}"] = (True, i == 1), (False, False)
    for i in range(7, 16):
        a[f"dev_{i}"], b[f"dev_{i}"] = (True, False), (True, True)
    a["dev_16"], b["dev_16"] = (True, True), (True, True)
    # Skipped in one run, or answered in only one: not paired.
    a["dev_17"], b["dev_17"] = (True, True), None
    a["dev_18"] = (True, True)
    b["dev_19"] = (False, False)

    result = compare.compare_runs(write_run(tmp_path / "a", a, cost=0.002),
                                  write_run(tmp_path / "b", b, cost=0.001))

    assert result["paired"] == 16
    assert result["unpaired"] == {"a": 2, "b": 1}
    soft, strict = result["soft_ex"], result["strict_ex"]
    assert (soft["a"], soft["b"]) == (pytest.approx(100), pytest.approx(10 / 16 * 100))
    assert (soft["only_a"], soft["only_b"]) == (6, 0)
    # Exact two-sided McNemar, by hand: 2 * (1/2)^6, and 2 * (1 + 10) / 2^10.
    assert soft["p"] == pytest.approx(0.03125)
    assert (strict["only_a"], strict["only_b"]) == (1, 9)
    assert strict["p"] == pytest.approx(0.021484375)
    # Cost over the paired questions only.
    assert result["cost_usd"] == {"a": pytest.approx(0.032), "b": pytest.approx(0.016)}


def test_runs_that_never_disagree_have_p_of_one(tmp_path):
    same = {"dev_1": (True, False), "dev_2": (False, False)}
    result = compare.compare_runs(write_run(tmp_path / "a", same), write_run(tmp_path / "b", same))
    assert (result["soft_ex"]["only_a"], result["soft_ex"]["only_b"]) == (0, 0)
    assert result["soft_ex"]["p"] == 1.0


def test_compares_the_answer_fields_outputs_and_takes_a_run_without_them_as_wide(tmp_path):
    # A scored its answer fields output; B is a run from before answer fields.
    a = write_run(tmp_path / "a", {"dev_1": (True, False), "dev_2": (True, False)})
    scores = [json.loads(l) for l in (a / "scores.jsonl").read_text().splitlines()]
    for s in scores:
        s |= {"answer_exec_ok": True, "answer_soft_ex": True, "answer_strict_ex": True}
    (a / "scores.jsonl").write_text("".join(json.dumps(s) + "\n" for s in scores))
    b = write_run(tmp_path / "b", {"dev_1": (True, False), "dev_2": (False, False)})

    result = compare.compare_runs(a, b)

    strict = result["answer_strict_ex"]
    assert (strict["a"], strict["b"]) == (pytest.approx(100), 0)
    assert (strict["only_a"], strict["only_b"]) == (2, 0)
    soft = result["answer_soft_ex"]
    assert (soft["only_a"], soft["only_b"]) == (1, 0)


def write_voted_run(path, candidates, cost=0.001):
    """`candidates` maps a sample id to the soft_ex of each candidate and
    the index of the one voted for."""
    path.mkdir()
    scores, results = [], []
    for sample_id, (outcomes, voted) in candidates.items():
        for n, soft in enumerate(outcomes):
            scores.append({"sample_id": sample_id, "db_id": "pets", "candidate": n,
                           "voted": n == voted, "skipped": False, "exec_ok": True,
                           "soft_ex": soft, "strict_ex": False, "message": ""})
            results.append({"sample_id": sample_id, "candidate": n, "cost_usd": cost})
    (path / "scores.jsonl").write_text("".join(json.dumps(s) + "\n" for s in scores))
    (path / "results.jsonl").write_text("".join(json.dumps(r) + "\n" for r in results))
    return path


def test_a_voted_run_compares_by_its_voted_candidate_or_by_the_candidate_asked_for(tmp_path):
    voted = write_voted_run(tmp_path / "voted", {
        "dev_1": ([False, True, True], 1),
        "dev_2": ([True, False, False], 1),
        "dev_3": ([False, True, True], 2),
    })
    single = write_run(tmp_path / "single", {f"dev_{i}": (False, False) for i in (1, 2, 3)})

    by_vote = compare.compare_runs(voted, single)
    first = compare.compare_runs(voted, voted, b_candidate=0)

    assert by_vote["paired"] == 3
    assert (by_vote["soft_ex"]["only_a"], by_vote["soft_ex"]["only_b"]) == (2, 0)
    # Every candidate of a voted sample costs.
    assert by_vote["cost_usd"] == {"a": pytest.approx(0.009), "b": pytest.approx(0.003)}
    assert (first["soft_ex"]["only_a"], first["soft_ex"]["only_b"]) == (2, 1)
    assert first["cost_usd"]["b"] == pytest.approx(0.003)


def test_reports_the_paired_difference_with_its_95_percent_interval(tmp_path):
    # F1's merged auto MDL against official on train (README): 179 questions
    # only B got right and 77 only A did, of 1,762: +5.79 ± 1.76.
    a, b = {}, {}
    for i in range(1762):
        a[f"train_{i}"], b[f"train_{i}"] = (i < 77, False), (77 <= i < 256, False)

    soft = compare.compare_runs(write_run(tmp_path / "a", a), write_run(tmp_path / "b", b))["soft_ex"]

    assert round(soft["diff"], 2) == 5.79
    assert round(soft["half_width"], 2) == 1.76


def test_runs_that_never_disagree_have_no_difference_and_no_interval(tmp_path):
    same = {"dev_1": (True, False), "dev_2": (False, False)}
    soft = compare.compare_runs(write_run(tmp_path / "a", same),
                                write_run(tmp_path / "b", same))["soft_ex"]
    assert (soft["diff"], soft["half_width"]) == (0.0, 0.0)


def test_compares_only_the_questions_listed(tmp_path):
    a = write_run(tmp_path / "a", {"dev_1": (True, False), "dev_2": (True, False),
                                   "dev_3": (False, False), "dev_4": (True, True)}, cost=0.002)
    b = write_run(tmp_path / "b", {"dev_1": (False, False), "dev_2": (True, False),
                                   "dev_3": (True, True)})

    result = compare.compare_runs(a, b, only={"dev_2", "dev_3"})

    # dev_1, lost, and dev_4, only in A, are not listed.
    assert result["paired"] == 2
    assert result["unpaired"] == {"a": 0, "b": 0}
    assert (result["soft_ex"]["only_a"], result["soft_ex"]["only_b"]) == (0, 1)
    assert result["cost_usd"] == {"a": pytest.approx(0.004), "b": pytest.approx(0.002)}
