import json

import errors

NO_FIELD = "Could not find any matched columns between df_A and df_B."


def write_run(path, outcomes):
    """`outcomes` maps a sample id to (exec_ok, soft_ex, row_count, message),
    or to None when the record was skipped for a context overflow."""
    path.mkdir()
    scores, results = [], []
    for sample_id, outcome in outcomes.items():
        skipped = outcome is None
        exec_ok, soft, row_count, message = outcome or (False, False, None, "")
        scores.append({"sample_id": sample_id, "db_id": "pets", "candidate": 0,
                       "skipped": skipped, "exec_ok": exec_ok, "soft_ex": soft,
                       "strict_ex": False, "message": message})
        results.append({"sample_id": sample_id, "candidate": 0, "row_count": row_count})
    (path / "scores.jsonl").write_text("".join(json.dumps(s) + "\n" for s in scores))
    (path / "results.jsonl").write_text("".join(json.dumps(r) + "\n" for r in results))
    return path


def test_sorts_each_wrong_answer_into_the_classes_of_issue_22(tmp_path):
    run = write_run(tmp_path / "run", {
        "dev_1": (True, True, 1, "Found all matched columns"),
        "dev_2": (True, False, 3, "Row count mismatch: mdb_A result has 1 rows, mdb_B result has 3 rows."),
        "dev_3": (True, False, 1, NO_FIELD),
        "dev_4": (True, False, 2, NO_FIELD),
        "dev_5": (True, False, 0, "Row count mismatch: mdb_A result has 1 rows, mdb_B result has 0 rows."),
        "dev_6": (False, False, None, "execution: query failed"),
        "dev_7": (True, False, 1, "gold pipeline failed to execute"),
        "dev_8": None,
    })

    assert errors.error_classes(run) == {
        "questions": 7, "wrong": 6, "wrong_rows": 3, "no_field_matches": 2,
        "empty": 1, "fails_to_run": 1, "gold_fails": 1,
    }
