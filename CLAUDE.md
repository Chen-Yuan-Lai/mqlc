# mqlc

## 語言

回答使用者一律使用繁體中文。

## Agent skills

### Issue tracker

Issues and specs live in GitHub Issues on Chen-Yuan-Lai/mqlc (via `gh`). See `docs/agents/issue-tracker.md`.

### Triage labels

Default five-role vocabulary: needs-triage, needs-info, ready-for-agent, ready-for-human, wontfix. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` + `docs/adr/` at the repo root. See `docs/agents/domain.md`.

### Ponytail

Do not write `shortcut:` comments; name a deferred shortcut in the completion record instead. `/ponytail-task-to-pr` is not part of delivery: tickets ship by the steps below, straight to `main`, never through its branch-and-PR loop.

## Delivering a ticket

A ticket is done when CI is green on the pushed commit and the issue is closed with a completion record:

1. Before every commit, documentation-only included, run `scripts/ci.sh` (what CI runs; Docker must be running). Commit with `Refs #<n>`.
2. Push, then wait on the run with `gh run watch <run-id> --exit-status`.
3. Comment the completion record on the issue. It is the only shared record of the work: `runs/` is gitignored and review findings otherwise live only in the session transcript. It covers:
   - what was delivered;
   - every live run: configuration, Soft-EX / Strict-EX / Exec-Rate, cost, and what the sample can and cannot show;
   - every code-review finding with its fix, or the reason it was left. A review runs both `/mattpocock-skills:code-review` and `/ponytail-review` on the same diff; list each finding once, tagged with the review(s) that raised it;
   - every deviation from an acceptance criterion, stated before ticking it.

   The commit that writes a run's scores into the README is reviewed too, after the runs.

4. Tick the acceptance criteria and close the issue.

## Live runs

Numbers for a scores paragraph come from `scoring/compare.py` (paired difference ± 95% interval, McNemar p) and `scoring/errors.py` (wrong answers by #22's classes); both read a scored run without MongoDB.

`mqlc ask` and `mqlc bench` spend real API credit. Smoke-test with `bench --limit 20` and run a full split only when the user asks for it. The first 20 dev questions are all one database (toxicology), so a smoke run checks the pipeline, never the baseline. mqlc loads `ANTHROPIC_API_KEY` from `.env`; leave `.env` unread. `--spend-limit` caps the total of every run under `runs/`, not this run: pass the current total plus this run's budget.

To measure a new setting before paying for it, `mqlc replay <run-dir>` feeds a recorded train run's replies to the engine at no API cost. Replays and live runs query the local MongoDB under time limits, so keep everything else off MongoDB while one runs, `scripts/ci.sh` included.

## Failures in a run

When adding an LLM backend or any new failure path, classify each failure per `docs/adr/0011-infrastructure-failures-stop-the-run.md`: unavailable infrastructure stops the run unrecorded; anything the model produced is recorded and scores as wrong.