# mqlc

Schema-aware, verifiable NL → MongoDB query compiler, evaluated on
[AptMQL-Bench](https://huggingface.co/datasets/MongoDB/AptMQL-Bench).

Workspace:

- `mqlc-core`: all logic (dataset access, schema profiler, prompt assembly, LLM backends, reply parsing, execution)
- `mqlc`: CLI
- `mqlc-mcp`: MCP server (`profile_schema`, `validate_pipeline`)

## Scores

Some arms and options these runs used were removed in #31, once they showed
no gain or another arm took their place: `official-prompt-keys`, `official-tagged`, `auto-mdl`,
`official-evidence`, `human-mdl`, `official-human-mdl`,
`official-enriched-mdl`, `mcp-official`, `mcp-official-mqlc`,
`--single-message`, `--thinking-budget`, `--rules`, `--backend claude-code`
and `mqlc enrich`. Each run's manifest records the commit it ran at, which
reproduces it.

Claude Haiku 4.5, the official prompt and schema description, temperature 0,
no thinking, no evidence. Dev is the reported score (ADR 0006); all 3,186
compares with the paper.

| Run | Split | n | Exec-Rate | Soft-EX | Strict-EX | Cost (USD) |
|---|---|--:|--:|--:|--:|--:|
| Paper (Haiku 4.5, no knowledge) | all | 3,186 | 98.34 | 47.71 | 23.79 | |
| [baseline](runs/baseline-all/manifest.json) | **dev** | 1,424 | 97.75 | **44.80** | 18.68 | |
| [baseline](runs/baseline-all/manifest.json) | train | 1,762 | 96.99 | 39.61 | 17.88 | |
| [baseline](runs/baseline-all/manifest.json) | all | 3,186 | 97.33 | 41.93 | 18.24 | 4.08 (batch) |
| [thinking](runs/thinking-all/manifest.json) (`--temperature 1 --thinking-budget 2048`) | dev | 1,424 | 99.30 | 45.72 | 22.19 | |
| [thinking](runs/thinking-all/manifest.json) | all | 3,186 | 98.31 | 42.91 | 20.21 | 10.18 (batch) |

Per-database scores are in each run's [`summary.json`](runs/baseline-all/summary.json).

The baseline is 5.8 points of Soft-EX under the paper, beyond the ±3 we
aimed for, and we could not find why (#5, #19). Strict-EX is as far under
(5.5) and Exec-Rate 1 point, so the model answers fewer questions right
rather than the scorer counting differently: the scorer gives the gold
pipelines [99.47%](runs/gold-as-pred/summary.json) Soft-EX against
themselves, 5 replies fail to parse and 4 queries time out. The dataset has
not changed since it was published, and `claude-haiku-4-5` has one snapshot
(`20251001`). The paper does not give its sampling settings, message layout
or how it joined the schema files; train runs test each (paired difference
from the baseline's train half, 95% interval):

| Run | Split | Soft-EX | vs baseline | Cost (USD) |
|---|---|--:|--:|--:|
| [`--arm official-prompt-keys`](runs/prompt-keys-train/manifest.json) | train | 39.33 | −0.28 ± 1.19 | 2.55 |
| [`--temperature 1`](runs/temp1-train/manifest.json) | train | 38.31 | −1.31 ± 1.06 | 2.71 |
| [`--arm official-tagged`](runs/tagged-train/manifest.json) | train | 39.33 | −0.28 ± 1.10 | 2.70 |
| [`--single-message`](runs/single-message-train/manifest.json) | train | 39.27 | −0.34 ± 0.96 | 2.70 |
| [`--temperature 1 --thinking-budget 2048`](runs/thinking-train/manifest.json) | train | 40.64 | +1.02 ± 1.66 | 6.08 |
| [sync instead of batch](runs/sync-train200/manifest.json) | first 200 of train | 35.00 | −0.50 ± 2.20 | 1.12 |

The tagged layout and the single message rule themselves out. Thinking does
not: against the same temperature without it, it gains 2.33 ± 1.68 on train,
and on all 3,186 it brings Exec-Rate to the paper's (98.31 against 98.34) and
gains 0.97 ± 1.23 Soft-EX and 1.98 ± 1.21 Strict-EX over the baseline. That
still leaves Soft-EX 4.8 points under the paper, beyond ±3. The baseline
stays temperature 0 without thinking, the paper's stated setting being
unknown either way. The sync run's 200 questions are all from works_cycles,
so it only shows that batch changes nothing there (5 of 200 changed). Rescoring the baseline's records on
`mongo:8.0` instead of 8.2 gives [42.12](runs/baseline-all-mongo80/summary.json)
on all, 44.80 on dev and 39.95 on train: 16 questions change Soft-EX (6 of
them on dev, cancelling out).

Later experiments compare with this baseline, not the paper. The baseline ran
at f8e38ab (its manifest says `-dirty` for an edit outside the code); the
train runs need the options added with them. The reproduction cost USD 9.34
(#5) and the investigation USD 16.89 (#19).

### Experiment A scores

Where the schema knowledge comes from ([arms](#experiment-a), ADR 0012),
on dev, each arm against the official one on the same model (paired
difference in Soft-EX, exact McNemar p over the questions only one got
right). Temperature 0, no thinking, batch; the auto MDL is the profile at
c094437 (#11).

| Model | `--arm` | Exec-Rate | Soft-EX | vs official | p | Strict-EX | Cost (USD) |
|---|---|--:|--:|--:|--:|--:|--:|
| Haiku 4.5 | [official](runs/baseline-all/manifest.json) (the baseline's dev half) | 97.75 | 44.80 | | | 18.68 | 1.37 |
| Haiku 4.5 | [auto-mdl](runs/expA-dev-auto-mdl/manifest.json) | 97.68 | 47.54 | +2.74 | 0.018 | 20.65 | 1.69 |
| Haiku 4.5 | [official-auto-mdl](runs/expA-dev-official-auto-mdl/manifest.json) | 97.61 | **49.65** | +4.85 | <0.001 | 20.29 | 1.69 |
| Haiku 4.5 | [official-auto-mdl](runs/c20-dev-official-auto-mdl/manifest.json), merge of #20 | 98.31 | **50.28** | +5.48 | <0.001 | 20.51 | 1.67 |
| Haiku 4.5 | [official-evidence](runs/expA-dev-official-evidence/manifest.json) (upper bound) | 97.47 | 61.24 | +16.44 | <0.001 | 25.91 | 1.37 |
| Sonnet 4.5 | [official](runs/sonnet-dev-official/manifest.json) | 98.53 | 50.07 | | | 27.39 | 3.91 |
| Sonnet 4.5 | [official-auto-mdl](runs/sonnet-dev-official-auto-mdl/manifest.json) | 99.30 | **54.56** | +4.49 | <0.001 | 31.46 | 4.80 |

The auto MDL in place of the official description is no worse (+2.74), and
merged into it gains clearly (+4.85), more than in place of it (+2.11,
p = 0.022). The gain is uneven across databases: merged, it gains 24 points
on debit_card_specializing and 16 on student_club but loses 7 on formula_1.
Evidence, written by hand for each question, is still 11.6 points above it.
Sonnet 4.5 gains about as much from the merged auto MDL as Haiku. The new
runs cost USD 13.46 (#11).

The merge of #20 (official fields named after their collection merged too;
`observed_type` only where it adds to the official type) was settled on
train, where it scored 48.01 against 47.67 for the merge before it (p =
0.637) and 39.61 for official. On dev it is +0.63 over the merge before it
(p = 0.356): no measurable gain, a shorter prompt (1,286 `observed_type`
lines across the 21 databases down to 368) and no contradicting types. It
regains 4.9 points on formula_1 and loses 4.8 on california_schools, the
database whose official fields it now matches (83 questions, so 4 of
them). The train and dev runs of #20 cost USD 10.71.

### Experiment B scores

What the static check adds to repairing ([arms](#experiment-b), ADR 0013),
on dev with Haiku 4.5 and `--arm official-auto-mdl` (the merge of #20),
temperature 0, no thinking, batch. Each `--repair` arm is compared with the
run without repairs (the `off` row, the merge of #20 above) and the IR arm
with the control arm. Both ran at ecca088-dirty, the code later committed as
8210699 (their records carry the `unchecked` and `code` fields it added);
value correction (#13) came later and is off.

| `--repair` | Exec-Rate | Soft-EX | vs off | p | vs execution | p | Strict-EX | Repaired questions | Repair cost (USD, included) | Cost (USD) |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| [off](runs/c20-dev-official-auto-mdl/manifest.json) | 98.31 | 50.28 | | | | | 20.51 | | | 1.67 |
| [execution](runs/expB-dev-execution/manifest.json) | 99.86 | 51.19 | +0.91 | 0.002 | | | 20.65 | 21 | 0.17 | 1.79 |
| [static-check](runs/expB-dev-static-check/manifest.json) | 99.86 | **51.40** | +1.12 | <0.001 | +0.21 | 0.250 | 20.72 | 44 | 0.22 | 1.87 |

Repairing execution errors gains 0.9 points (15 questions right against 2
lost, p = 0.002) for 7% more spend: 22 rounds on 21 questions, led by
`BadValue` and the `$cond` accumulator (`Location40237`, 4 each). The `off`
run is an earlier build in another batch, so not every flip is the repair's:
10 of the 15 gains were repaired and neither loss was; the other 7 got the
same reply scored differently or a different first reply (19 of the
unrepaired first replies differ). The repair itself is +10, none lost. The static
check adds 3 questions on top, none lost: no measurable gain (p = 0.250) for
another 5% of spend. Both arms end with the same two failures (one
`ConversionFailure`, one unparsable reply).

The check flagged 25 of the 1,423 first pipelines (it read 94.1% of them in
full; `$regex` with `$options` and `$substr` lead what it cannot read):
22 for `unknown_field`, 2 for `type_mismatch` and 1 for `unwind_non_array`.
Every path it flagged that we looked up in the database is absent there, so
none of the 25 looks like a false positive. What came of them, against the
control arm, which got the same first replies:

| Outcome | Questions | What the check found |
|---|--:|---|
| right only with the check | 3 | a field on the wrong collection (`userDisplayName` on `badges`), a field compared with the string `"$awayGoals"` in `$match`, a field no earlier stage made |
| right in both | 4 | errors that do not change the rows, such as a last `$sort` on a field projected away |
| wrong in both | 18 | 10 on thrombosis_prediction, 5 on toxicology, 3 elsewhere |

16 of the 18 pass the check after repairing and still answer wrong. On
toxicology, 3 read `atoms` after projecting it away and 2 read a field no
earlier stage made; the repaired pipelines run but return other rows. On
thrombosis_prediction, 9 look for lab results where they are not
(`examinations.igg`, `recentLabs.aclIgG`, `kct` at the top level): the
feedback says the field is missing but not where it is. The tenth compares
the string field `dna` with a number. The other 2 still fail the check after
both repairs. On dev, the static check helps only when the first pipeline is
wrong in a way the schema shows, under 2% of them; changing its feedback
would be tuned on train (ADR 0006). The two runs cost USD 3.66 (#14).

### Experiment E scores

What `mqlc-mcp` adds to the official MongoDB MCP server when Claude Code is
the host ([arms](#experiment-e), ADR 0015), on 300 dev questions drawn with
`--draw 300 --seed 16`, Claude Code with Haiku 4.5, no schema in the prompt.
Both ran at c217319 (`-dirty` for edits outside the code; the first 3
questions of each at the same code before its commit). Cost is Claude Code's
own list-price estimate; the runs used a Claude Code login, not the API. The
baseline and the merge of #20 are scored on the same 300 questions.

| Run | Exec-Rate | Soft-EX | vs mcp-official | p | Strict-EX | Tool calls per question | Cost (USD) |
|---|--:|--:|--:|--:|--:|--:|--:|
| [official](runs/baseline-all/manifest.json) (the baseline, schema in the prompt) | 97.33 | 46.00 | | | 16.67 | | |
| [official-auto-mdl](runs/c20-dev-official-auto-mdl/manifest.json) (the merge of #20) | 98.67 | 51.67 | | | 19.33 | | |
| [mcp-official](runs/expE-dev-mcp-official/manifest.json) | 96.33 | 48.00 | | | 22.00 | 6.14 | 11.33 |
| [mcp-official-mqlc](runs/expE-dev-mcp-official-mqlc/manifest.json) | 97.33 | **50.00** | +2.00 | 0.418 | 25.00 | 5.64 | 10.38 |

Adding `mqlc-mcp` gains 2 points of Soft-EX (22 questions right against 16
lost) and 3 of Strict-EX (p = 0.200): no measurable gain on 300 questions.
The host seldom calls it: `profile_schema` on 15 questions and
`validate_pipeline` once. It learns the schema from the official
`collection-schema` (on 288 questions) and `find` instead. 11 of the 15 are
right, against 10 in the other arm. Twice it called `profile_schema` under
the official server's name, a tool that does not exist. With the database's
own tools and no schema description, the host is 2 points of Soft-EX over
the baseline (p = 0.550) and 5.3 of Strict-EX (p = 0.040). It is 3.7 under
the merged auto MDL in the prompt (p = 0.200), for about 30 times the cost
per question (that run is batch, at half price). No question ran out of
turns; 8 and 3 replies did not parse, and 3 and 5 queries failed. The two runs cost USD 21.71 by that estimate
(#16).

### Experiment F scores

Raising Soft-EX on Claude Haiku 5.5 (#22): every direction is tuned on train
against the Haiku 5.5 baseline below, and dev runs once, at the end. Haiku
5.5 takes no temperature, so these runs send none. Batch, no repairs, at
3e1d774-dirty, the code later committed as 3ef8115. Each row is compared with the
one above it (paired difference in Soft-EX with its 95% interval, exact
McNemar p); the Haiku 4.5 rows are the earlier train runs at temperature 0.

| Model | Run | Exec-Rate | Soft-EX | vs above | p | Strict-EX | Cost (USD) |
|---|---|--:|--:|--:|--:|--:|--:|
| Haiku 4.5 | [official](runs/baseline-all/manifest.json) (the baseline's train half) | 96.99 | 39.61 | | | 17.88 | |
| Haiku 4.5 | [official-auto-mdl](runs/c20-train-types/manifest.json) (the merge of #20) | 98.52 | 48.01 | | | 21.85 | 3.25 |
| Haiku 5.5 | [official](runs/f1-train-official/manifest.json), `--thinking disabled` | 98.07 | 45.18 | | | 22.93 | 0.29 |
| Haiku 5.5 | [official-auto-mdl](runs/f1-train-official-auto-mdl/manifest.json), `--thinking disabled` | 98.98 | 50.96 | +5.79 ± 1.76 | <0.001 | 24.06 | 0.38 |
| Haiku 5.5 | [official-auto-mdl](runs/f1-train-official-auto-mdl-adaptive/manifest.json), adaptive thinking, effort `medium` | 99.66 | **54.09** | +3.12 ± 1.66 | <0.001 | 27.30 | 0.58 |

Haiku 5.5 without thinking is 5.6 points over Haiku 4.5 on the official
description and 3.0 on the merged auto MDL, for about a tenth of the cost.
The merged auto MDL gains on it as it did on 4.5 (179 questions right
against 77 lost). Adaptive thinking adds 3.1 points (140 against 85) and 3.2
of Strict-EX (p < 0.001) for half again the cost: it thinks in 691 output
tokens a question on average, and no reply reached the 16,096-token limit.
It clears the bar a direction needs (+1 point, p < 0.05), so the last row,
54.09, is the baseline the other directions of experiment F are compared
with. A 20-question smoke run and the three runs cost USD 1.27 (#23).

General rules (#24, ADR 0018): `--rules general` appends seven answering
conventions that name no database to the system prompt (a single item for a
superlative, values matched exactly as stored, percentages times 100, a
difference taken in the order named, no rounding, one row per item, string dates compared as ranges). They were
written from the baseline's 809 wrong answers on train and revised twice on
three different 400-question draws; the final text ran on all of train with
the baseline's settings.

| Run | Exec-Rate | Soft-EX | vs baseline | p | Strict-EX | vs baseline | p | Cost (USD) |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| [official-auto-mdl, `--rules general`](runs/f2-train-rules/manifest.json) | 99.32 | 53.41 | −0.68 ± 1.50 | 0.415 | 41.66 | +14.36 ± 2.00 | <0.001 | 0.61 |

The rules leave Soft-EX where it was (85 questions gained, 97 lost), so they
do not go into the final combination. Strict-EX rises by 14 points because
the model returns fewer fields it was not asked for, not because it answers
more questions right. The three draws and the full run cost USD 1.05.

Enriched MDL (#25, ADR 0019): `--arm official-enriched-mdl` merges the auto
MDL into the official description as the baseline does, with instructions
Claude Haiku 5.5 wrote for each database from its profile and first three
documents per collection, without seeing a question (`mqlc enrich`, 7 to 67
instructions a database). Baseline settings, on all of train.

| Run | Exec-Rate | Soft-EX | vs baseline | p | Strict-EX | vs baseline | p | Cost (USD) |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| [official-enriched-mdl](runs/f3-train-enriched/manifest.json) | 99.21 | 54.31 | +0.23 ± 1.33 | 0.801 | 26.33 | −0.96 ± 1.43 | 0.213 | 0.62 + 0.22 |

The instructions leave Soft-EX where it was (73 questions gained, 69 lost),
so they do not go into the final combination. Gains are on mondial_geo (16
against 4) and food_inspection_2 (9 against 5), losses on
public_review_platform (9 against 21), where several instructions misread
the value domains: binned-looking counts taken for buckets, an average of
0.0 for "no average", and city names to be trimmed before an exact match,
which the profile says must keep the whitespace. Exec-Rate falls by 8
questions (p = 0.008): three replies that are not JSON and three timeouts. The
cost is the run plus writing the instructions for all 21 databases; with a
20-question smoke run, F3 cost USD 0.87.

Answer fields (#26, ADR 0016): `--answer-fields` asks the model to list,
after the pipeline, the output fields that answer the question
(`ANSWER_FIELDS`); the query handed to the user ends in a `$project` of
those. Each question has two outputs, both scored: the wide one (the
pipeline as written) and the delivered one. Wide Soft-EX lets a prediction
return fields the question did not ask for; delivered Strict-EX is what a
user gets, with no extra field allowed. Baseline settings, on all of train;
the second run adds `--repair static-check`, under which a listed field the
pipeline's output cannot have is fed back.

| Run | Output | Exec-Rate | Soft-EX | vs baseline | p | Strict-EX | vs baseline | p | Cost (USD) |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|
| [official-auto-mdl, `--answer-fields`](runs/f4-train-answer-fields/manifest.json) | wide | 99.49 | **53.12** | −0.96 ± 1.28 | 0.165 | 40.12 | +12.83 ± 1.96 | <0.001 | 0.64 |
| | delivered | 99.49 | 52.33 | −1.76 ± 1.30 | 0.010 | **45.57** | +18.27 ± 2.01 | <0.001 | |
| [the same, `--repair static-check`](runs/f4-train-answer-fields-static-check/manifest.json) | wide | 99.77 | 52.55 | −1.53 ± 1.26 | 0.022 | 40.35 | +13.05 ± 1.91 | <0.001 | 0.66 |
| | delivered | 99.77 | 51.70 | −2.38 ± 1.31 | <0.001 | 45.23 | +17.93 ± 2.02 | <0.001 | |

The model listed answer fields for 1,761 of 1,762 questions, 1.43 on
average. Asking for them changes how it writes the pipeline: the wide output
already returns fewer extra fields (Strict-EX +12.8), and Soft-EX does not
move (58 questions gained, 75 lost). Dropping the incidental fields raises
Strict-EX by another 5.5 points and costs Soft-EX 0.8, 15 questions whose
dropped field was one the gold answer has (one question gained). Soft-EX does
not clear the bar a direction needs (+1 point, p < 0.05); delivered
Strict-EX is 18.3 points over the baseline.
Under the static check no listed field was ever missing from the output the
IR derives (it read 87.8% of the candidates in full); the run differs from
the first one in no score (p ≥ 0.27), and the baseline ran without repairs,
so its row against the baseline mixes both changes. With two 20-question
smoke runs, F4 cost USD 1.36.

Value correction and the static check (#27, ADRs 0013 and 0014): the
baseline's settings with `--repair static-check`, with and without
`--value-correction`, at 460bf88. Replaying the baseline's replies
(`mqlc replay`, no API calls), value correction would have fed back 24 of
its 1,762 candidates (1.4%; 5 of them right, 19 wrong), far fewer than the
10.5% of the Haiku 4.5 baseline's (#13). With the static check as well, 31
candidates would have got feedback: the same 24, one static check error
and six execution errors.

| Run | Exec-Rate | Soft-EX | vs baseline | p | Strict-EX | vs baseline | p | Cost (USD) |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| [official-auto-mdl, `--repair static-check`](runs/f5-train-static-check/manifest.json) | 99.89 | 54.37 | +0.28 ± 1.25 | 0.723 | 28.26 | +0.96 ± 1.38 | 0.196 | 0.61 |
| [the same, `--value-correction`](runs/f5-train-static-check-vc/manifest.json) | 99.89 | 55.11 | +1.02 ± 1.24 | 0.127 | 28.72 | +1.42 ± 1.37 | 0.052 | 0.62 |

Value correction fed back 19 candidates in its run. Scored before and after
their correction, 10 went from wrong to right, 2 stayed right and 7 stayed
wrong: it turned no right answer wrong. Against the static-check run it
gains 0.74 ± 1.26 (71 questions against 58, p = 0.291): 7 against 0 on the 19
corrected questions (the static-check run got 3 of the 10 corrected ones
right without help), and 64 against 58 on the others, where the model
simply answered differently. The static check led to 5 repair rounds in
the static-check run and 4 in the other, execution errors to 11 and 10. The
baseline ran without repairs, so both rows against it include the static
check. Neither run clears the bar a direction needs (+1 point, p < 0.05), so
neither goes into the final combination. With two 20-question smoke runs,
one on Haiku 5.5 (USD 0.03) and one sent to Haiku 4.5 by mistake (USD
0.23), F5 cost USD 1.50.

Candidates and a vote (#28, ADR 0017): `--candidates 5` asks each question
five times with the same request, corrects each candidate as F5 does
(`--repair static-check --value-correction`) and votes between their
delivered results; `--answer-fields` as in F4. On all of train, at 7ba75c1
and the batch split committed with these scores. The first row is the
voted candidate; the second is candidate 0 of the same run, a run with one
candidate at no extra cost.

| Run | Output | Exec-Rate | Soft-EX | vs baseline | p | Strict-EX | vs baseline | p | Cost (USD) |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|
| [official-auto-mdl, `--candidates 5`](runs/f6-train-n5/manifest.json), voted | wide | 100.00 | 54.09 | +0.00 ± 1.33 | 1.000 | 41.77 | +14.47 ± 1.95 | <0.001 | 3.26 |
| | delivered | 100.00 | 53.58 | −0.51 ± 1.37 | 0.515 | **47.05** | +19.75 ± 2.04 | <0.001 | |
| the same run, candidate 0 | wide | 99.83 | 54.43 | +0.34 ± 1.32 | 0.673 | 41.71 | +14.42 ± 1.94 | <0.001 | 0.66 |
| | delivered | 99.83 | 53.80 | −0.28 ± 1.34 | 0.740 | 46.88 | +19.58 ± 2.03 | <0.001 | |

The vote does not beat its own first candidate: Soft-EX −0.34 ± 0.80 (23
questions gained, 29 lost, p = 0.488), delivered Strict-EX +0.17 ± 0.81 (p =
0.784), for five times the cost. Five candidates agreed on 1,219 questions;
the oracle, a question counted right when any candidate is, reaches 60.61
Soft-EX and 53.52 delivered Strict-EX, so the candidates do hold 6.5 points
the vote misses: on 115 questions a candidate was right and the voted one
was not. On 116 questions the right candidates fell into more than one
group, on 110 of them because they delivered different numbers of fields:
the vote counts an extra field as a different result, which Soft-EX
forgives. Exec-Rate rises by 6 questions against the baseline (p = 0.031), as
repairs fix candidates that fail. Soft-EX does not clear the bar a direction
needs (+1 point, p < 0.05), so the vote does not go into the final
combination. The Strict-EX gain against the baseline is answer fields' (F4).
With a 20-question smoke run (USD 0.06), F6 cost USD 3.32.

The final combination (#29, ADR 0020): no direction of F2 to F6 cleared the
bar, so the combination is the baseline itself, `official-auto-mdl` with
adaptive thinking at effort `medium`, and its train run is the baseline's
(54.09). The baseline then ran once on dev, with and without each question's
`mongodb_evidence`: `--arm official-auto-mdl-evidence` sends the merged auto
MDL as the baseline does and adds the evidence as `official-evidence` does,
so the two runs differ in the evidence alone. The run without evidence is
also Haiku 5.5's dev baseline. Batch, no repairs, at 3062627; each row is
compared with the one named (paired difference in Soft-EX and Strict-EX
with its 95% interval, exact McNemar p).

| Model | Run | Exec-Rate | Soft-EX | vs | Δ Soft-EX | p | Strict-EX | Δ Strict-EX | p | Cost (USD) |
|---|---|--:|--:|---|--:|--:|--:|--:|--:|--:|
| Haiku 4.5 | [official-auto-mdl](runs/c20-dev-official-auto-mdl/manifest.json), merge of #20 | 98.31 | 50.28 | | | | 20.51 | | | 1.67 |
| Haiku 4.5 | [official-evidence](runs/expA-dev-official-evidence/manifest.json) (experiment A's upper bound) | 97.47 | 61.24 | | | | 25.91 | | | 1.37 |
| Haiku 5.5 | [official-auto-mdl](runs/f7-dev-official-auto-mdl/manifest.json), no evidence | 99.58 | **54.28** | Haiku 4.5, merge of #20 | +4.00 ± 2.17 | <0.001 | 28.44 | +7.94 ± 2.30 | <0.001 | 0.36 |
| Haiku 5.5 | [official-auto-mdl-evidence](runs/f7-dev-official-auto-mdl-evidence/manifest.json) | 99.58 | **66.57** | Haiku 5.5, no evidence | +12.29 ± 2.12 | <0.001 | 39.33 | +10.88 ± 2.23 | <0.001 | 0.33 |
| | | | | Haiku 4.5, official-evidence | +5.34 ± 2.07 | <0.001 | | +13.41 ± 2.54 | <0.001 | |

Neither target is met. Without evidence, dev is 54.28 against the 60 to 65
aimed for, 5.7 points short; with evidence it is 66.57 against 70 to 80, 3.4
points short. The dev score without evidence is close to train's (54.09), so
nothing tuned on train is lost on dev, and nothing gained either: Haiku 5.5
is 4.0 points over Haiku 4.5 on the same knowledge for a fifth of the cost,
and evidence adds 12.3 (217 questions gained, 42 lost). With evidence it is
5.3 over experiment A's upper bound, Haiku 4.5 with evidence on the official
description alone.

Where the gap is, by the classes #22 used for Haiku 4.5's wrong answers on
train:

| Run | Wrong | Runs, wrong rows | of them no field matches gold | Empty result | Fails to run | Gold fails |
|---|--:|--:|--:|--:|--:|--:|
| Haiku 4.5, merge of #20, train (#22) | 916 | 708 (40.2%) | 311 | 182 (10.3%) | 26 (1.5%) | |
| Haiku 5.5 baseline, train | 809 | 693 (39.3%) | 335 (19.0%) | 106 (6.0%) | 6 (0.3%) | 4 |
| Haiku 5.5, dev, no evidence | 651 | 561 (39.4%) | 259 (18.2%) | 82 (5.8%) | 6 (0.4%) | 2 |
| Haiku 5.5, dev, evidence | 476 | 412 (28.9%) | 155 (10.9%) | 56 (3.9%) | 6 (0.4%) | 2 |

What Haiku 5.5 gained over Haiku 4.5 is in empty results and failed
queries; the queries that run and return the wrong rows are as many as
before, 39% of train, and half of them return no field the gold answer has.
None of F2 to F6 reached them: general rules (F2) and answer fields (F4)
moved which fields come back, not whether the rows are right; the enriched
MDL (F3) guessed meanings the profile cannot show; value correction (F5)
fed back 1.4% of candidates; and the vote (F6) picked between candidates
that mostly agreed. Even a run with no empty result and no failure would be
6.3 points up on train, about where the target starts. Evidence is what
closes the gap: on dev, wrong-row answers fall from 561 to 412 and the ones
with no matching field nearly halve (259 to 155), which is the knowledge
(formulas, value mappings, definitions) #22 named as missing. The evidence
run still returns wrong rows on 28.9% of dev.

Haiku 5.5 runs are not exactly repeatable (it takes no temperature), and
each setting ran once, so the 1-to-2-point differences between runs of one
setting were not measured (G0, below, measures them). With a 20-question smoke run of the new arm (USD
0.004), F7 cost USD 0.69, and experiment F cost USD 10.06 in all: F1 1.27,
F2 1.05, F3 0.87, F4 1.36, F5 1.50, F6 3.32, F7 0.69.

### Experiment G scores

Experiment G (#30) works on the gap F7 found, mapping a question to the data
without evidence. Every direction is compared on train with the F1 baseline
above (54.09).

Run-to-run variance (G0, #32): the baseline's settings ran again on all of
train, unchanged (`official-auto-mdl`, Haiku 5.5, adaptive thinking at
effort `medium`, batch, no repairs, the same prompt hash), at 81abcb4 (the
working tree differed only in `GLOSSARY.md`). The
[rerun](runs/g0-train-official-auto-mdl-rerun/manifest.json) against the
baseline run (paired difference with its 95% interval, the questions only
one of them got right, exact McNemar p):

| Metric | Baseline | Rerun | Rerun − baseline | Only baseline | Only rerun | p |
|---|--:|--:|--:|--:|--:|--:|
| Exec-Rate | 99.66 | 99.15 | −0.51 ± 0.40 | 11 | 2 | 0.022 |
| Soft-EX | 54.09 | 54.82 | +0.74 ± 1.23 | 55 | 68 | 0.279 |
| Strict-EX | 27.30 | 27.07 | −0.23 ± 1.43 | 85 | 81 | 0.816 |

The same settings answer 123 questions differently and move Soft-EX by 0.74
points, inside its interval and short of the bar a direction needs (+1
point, p < 0.05). Per database, Soft-EX moves by up to 2.1 points
(mondial_geo). F5's +1.02 (p = 0.127) is of the size this rerun moves by, as
is F4's −0.96 (p = 0.165, the wide output). Exec-Rate falls by 9 questions
with p = 0.022, at the same settings: 15 queries failed against 6. Four
failed in both runs; of the other 11, three pipelines are not valid JSON,
three are new timeouts and five other execution errors, each from a
pipeline different from the baseline's. The model's own variance can thus
cross p < 0.05 on a metric with few disagreements, though this is one
rerun. The bar stays as #22 set it. The rerun cost USD 0.58; with a
one-question check of its prompt hash outside `runs/` (USD 0.01), G0 cost
USD 0.59.

Column-subset vote (G1, #33, ADR 0017): F6's five candidates per question,
voted again by `mqlc revote` at 51c8c06 with the grouping changed so that a
result whose fields all match fields of another, by value, is in its group
(`compare_fuzzy`'s `allow_column_subset`, the result with fewer fields
matched into the other's). Within the group the chosen candidate still
follows the tie rules, never the one with the most fields. Nothing was asked again: each candidate's delivered
query ran again on MongoDB, and the vote picked another candidate on 82
questions. The [revote](runs/g1-train-n5-revote/manifest.json), F6's own
vote and candidate 0 of the revoted run, each against the baseline:

| Run | Output | Exec-Rate | Soft-EX | vs baseline | p | Strict-EX | vs baseline | p |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| F6 revoted, column subset | wide | 100.00 | 54.31 | +0.23 ± 1.30 | 0.797 | 41.77 | +14.47 ± 1.95 | <0.001 |
| | delivered | 100.00 | 53.52 | −0.57 ± 1.32 | 0.447 | 46.88 | +19.58 ± 2.03 | <0.001 |
| F6, equal columns | wide | 100.00 | 54.09 | +0.00 ± 1.33 | 1.000 | 41.77 | +14.47 ± 1.95 | <0.001 |
| the revoted run, candidate 0 | wide | 99.83 | 54.43 | +0.34 ± 1.30 | 0.668 | 41.54 | +14.25 ± 1.94 | <0.001 |

Against F6's own vote, Soft-EX moves by +0.23 ± 0.57 (15 questions gained,
11 lost, p = 0.557); against candidate 0 of the same run, by −0.11 ± 0.70
(19 questions gained, 21 lost, p = 0.875). The oracle is 60.56 Soft-EX
(60.61 for F6: each scoring runs the pipelines again), so 6.25 points still
lie between the vote and the oracle, against F6's 6.52. G1 does not clear the bar (+1 point, p < 0.05) and does
not go into the combination. A `$limit` after a `$sort` on tied values can
return other rows when run again, so a few groups differ from F6's for that
alone (ADR 0017). G1 cost nothing; the USD 3.26 `score.py` reports for the
revoted run is F6's, whose records it copies.

Value grounding (G2, #34, ADR 0021): `--value-grounding` lists the database's
values that match the question's words, at most 10, with their fields before
the question. The baseline's settings otherwise, on all of train, at c056d8b
(its manifest says `-dirty` for edits to `CLAUDE.md` and `GLOSSARY.md`). The block was sent on
1,542 of the 1,762 questions, about 132 more input tokens each; the other 220
got the baseline's prompt unchanged. The [run](runs/g2-train-value-grounding/manifest.json)
against the [baseline](runs/f1-train-official-auto-mdl-adaptive/manifest.json),
on all questions and on each part:

| Questions | n | Exec-Rate | Soft-EX | vs baseline | gained / lost | p | Strict-EX | vs baseline | p | Cost (USD) |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| all | 1,762 | 99.38 | 55.05 | +0.96 ± 1.38 | 85 / 68 | 0.196 | 30.31 | +3.01 ± 1.51 | <0.001 | 0.59 |
| with the block | 1,542 | 99.35 | 54.41 | +1.43 ± 1.49 | 80 / 58 | 0.073 | 29.64 | +3.18 ± 1.62 | <0.001 | 0.53 |
| without | 220 | 99.55 | 59.55 | −2.27 ± 3.44 | 5 / 10 | 0.302 | 35.00 | +1.82 ± 4.17 | 0.523 | 0.06 |

G2 does not clear the bar (+1 point of Soft-EX, p < 0.05) and does not go
into the combination. The questions without the block differ only by the model
answering again. Against G0's rerun of the baseline, Soft-EX is
+0.23 ± 1.44 (p = 0.817) and Strict-EX +3.23 ± 1.64 (p < 0.001). From the
baseline to G2, empty results fall from 106 to 81, but answers that run and
return the wrong rows, the class the block was meant for, go from 693 to 696,
and queries that fail from 6 to 11 (Exec-Rate −0.28 ± 0.37, p = 0.227). With
a 20-question smoke run (USD 0.03), G2 cost USD 0.62.

Result review (G3, #35, ADR 0022): `--result-review` shows the model the
result of each pipeline that ran, once, and asks for the same answer or a
corrected one. The baseline's settings otherwise, on all of train, at
a7d2d6a. The run stopped once on a network error after 854 questions and was
resumed. The [run](runs/g3-train-result-review/manifest.json) against the
[baseline](runs/f1-train-official-auto-mdl-adaptive/manifest.json):

| Metric | Baseline | Result review | Review − baseline | Only baseline | Only review | p |
|---|--:|--:|--:|--:|--:|--:|
| Exec-Rate | 99.66 | 99.32 | −0.34 ± 0.35 | 8 | 2 | 0.109 |
| Soft-EX | 54.09 | 55.16 | +1.08 ± 1.39 | 69 | 88 | 0.151 |
| Strict-EX | 27.30 | 28.72 | +1.42 ± 1.50 | 79 | 104 | 0.076 |

G3 does not clear the bar (+1 point of Soft-EX, p < 0.05) and does not go
into the combination. Against G0's rerun of the baseline, Soft-EX is
+0.34 ± 1.40 (p = 0.691) and Strict-EX +1.65 ± 1.49 (p = 0.036; Strict-EX is
not the bar, and against the baseline its p is 0.076). The 12
queries that failed got no review; of the 1,750 others the review kept 1,465,
replaced 284 and failed on 1, which kept its first pipeline. Of the 284
replaced, `score.py` counts 55 wrong to right and 28 right to wrong on
Soft-EX, 33 and 12 on Strict-EX.

The baseline comparison also carries the variance of a second first reply.
To leave it out, the same run was scored again with each replaced pipeline
put back (`runs/g3-train-before-review`, no API call). This analysis was
added after the scores above were seen, so it does not decide the bar. The
run after its reviews against the run before them, on all questions and split
by whether the first pipeline returned documents (`compare.py --only` with
that run's `empty.ids` and `rest.ids`):

| First result | n | Soft-EX before | after | After − before | gained / lost | p | Strict-EX before | after | After − before | p |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| all | 1,762 | 53.75 | 55.16 | +1.42 ± 1.02 | 55 / 30 | 0.009 | 27.58 | 28.72 | +1.14 ± 0.75 | 0.005 |
| empty | 104 | 0.00 | 28.85 | +28.85 ± 8.71 | 30 / 0 | <0.001 | 0.00 | 20.19 | +20.19 ± 7.72 | <0.001 |
| not empty, or failed | 1,658 | 57.12 | 56.82 | −0.30 ± 0.88 | 25 / 30 | 0.590 | 29.31 | 29.25 | −0.06 ± 0.59 | 1.000 |

The gain comes from the empty results, all 104 of them wrong before, so the
review had nothing to lose there; on the others no net gain shows. The
split was chosen after seeing train, so its numbers are optimistic, and
reviewing only empty results was not tested. The class the review was meant
for does not shrink: from before the reviews to after, empty results fall
from 104 to 45, but answers that run and return the wrong rows go from 695 to
729, and those with no field matching gold from 332 to 355, mostly empty
results that now return wrong rows. (The lost count is 30 here and
28 above because each scoring runs the pipelines again, and two questions
the review kept scored differently.) The run cost USD 1.75, of which the
reviews, synchronous and at full price, are 1.17; with a 40-question smoke
run (USD 0.07), G3 cost USD 1.82.

Effort `high` (G4, #36): the baseline's settings with `--effort high` in
place of `medium`, on all of train, at 54c5336; the manifests' configurations
differ in the effort alone. The
[run](runs/g4-train-effort-high/manifest.json) against the
[baseline](runs/f1-train-official-auto-mdl-adaptive/manifest.json):

| Metric | Baseline (`medium`) | `high` | `high` − baseline | Only baseline | Only `high` | p |
|---|--:|--:|--:|--:|--:|--:|
| Exec-Rate | 99.66 | 99.38 | −0.28 ± 0.25 | 5 | 0 | 0.062 |
| Soft-EX | 54.09 | 54.14 | +0.06 ± 1.18 | 56 | 57 | 1.000 |
| Strict-EX | 27.30 | 28.32 | +1.02 ± 1.35 | 65 | 83 | 0.162 |
| Output tokens, mean (thinking included) | 691 | 855 | +24% | | | |
| Output tokens, highest | 4,429 | 5,638 | | | | |
| Truncated replies (`max_tokens` 16,096) | 0 | 0 | | | | |
| Cost (USD, batch) | 0.584 | 0.646 | +0.062 | | | |

G4 does not clear the bar (+1 point of Soft-EX, p < 0.05) and does not go
into the combination. Against G0's rerun of the baseline, Soft-EX is
−0.68 ± 1.29 (p = 0.342) and Strict-EX +1.25 ± 1.36 (p = 0.086). The two
efforts disagree on 113 questions on Soft-EX, no more than two runs at
`medium` do (123, G0). The classes of wrong answers stay close too: 694 run
and return the wrong rows (693 for the baseline), 330 of them with no field
matching gold (335), 99 return nothing (106) and 11 fail to run (6: the same
six and five more). Token counts are from each run's
`results.jsonl`; no reply came near the limit, so the limit did not hold
`high` back. Higher efforts (`xhigh`, `max`) were not measured. With a
100-question smoke run (USD 0.05), G4 cost USD 0.70.

The combination (G5, #37): no direction of G1 to G4 cleared the bar, so the
combination is still the F1 baseline (`official-auto-mdl`, Haiku 5.5,
adaptive thinking, effort `medium`, batch, no repairs), the same as F7's (ADR
0020). As #30 set for this case, dev did not run again, and its scores are
F7's: 54.28 Soft-EX [without
evidence](runs/f7-dev-official-auto-mdl/manifest.json) and 66.57 [with
it](runs/f7-dev-official-auto-mdl-evidence/manifest.json). Without evidence,
dev is 5.72 points short of the 60 experiment G aimed for. The directions
against the baseline on train, and their wrong answers by #22's classes:

| Run | Soft-EX | vs baseline | p | Wrong | Runs, wrong rows | of them no field matches gold | Empty result | Fails to run | Gold fails |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| [Baseline](runs/f1-train-official-auto-mdl-adaptive/manifest.json) | 54.09 | | | 809 | 693 (39.3%) | 335 (19.0%) | 106 (6.0%) | 6 (0.3%) | 4 |
| [G0](runs/g0-train-official-auto-mdl-rerun/manifest.json), the baseline again | 54.82 | +0.74 ± 1.23 | 0.279 | 796 | 677 (38.4%) | 327 (18.6%) | 101 (5.7%) | 15 (0.9%) | 3 |
| [G1](runs/g1-train-n5-revote/manifest.json), column-subset vote on F6's candidates, wide output | 54.31 | +0.23 ± 1.30 | 0.797 | 805 | 708 (40.2%) | 344 (19.5%) | 93 (5.3%) | 0 (0.0%) | 4 |
| [G2](runs/g2-train-value-grounding/manifest.json), value grounding | 55.05 | +0.96 ± 1.38 | 0.196 | 792 | 696 (39.5%) | 329 (18.7%) | 81 (4.6%) | 11 (0.6%) | 4 |
| [G3](runs/g3-train-result-review/manifest.json), result review | 55.16 | +1.08 ± 1.39 | 0.151 | 790 | 729 (41.4%) | 355 (20.1%) | 45 (2.6%) | 12 (0.7%) | 4 |
| [G4](runs/g4-train-effort-high/manifest.json), effort `high` | 54.14 | +0.06 ± 1.18 | 1.000 | 808 | 694 (39.4%) | 330 (18.7%) | 99 (5.6%) | 11 (0.6%) | 4 |

G1's row carries F6's other settings too (five candidates, answer fields,
static-check repairs, value correction), so its difference is not the vote's
alone. The class experiment G was after, queries that run and return the
wrong rows, is no smaller under any direction than in the baseline (693);
only the rerun with nothing changed has fewer (677). Of these, the ones with
no field matching gold fall by at most 6 (G2), less than in the rerun (8).
Empty results fall by 25 in G2 and 61 in G3, but wrong answers by only 17 and
19, against 13 in the rerun, so neither gain can be told from run-to-run
variance here. Each direction ran once, the baseline twice (G0). G5 cost
nothing, and experiment G cost USD 3.73 in all: G0 0.59, G1 0, G2 0.62, G3
1.82, G4 0.70, of the 20 set for it.

## Setup

Requirements: Rust (stable), Docker Engine with the compose plugin, and
[uv](https://docs.astral.sh/uv/) (downloads the dataset and runs the scorer).

### 1. Dataset and MongoDB

```bash
scripts/restore.sh
```

This downloads AptMQL-Bench (~2.6 GB, pinned to one dataset revision) into `data/AptMQL-Bench` if it is not
there yet, starts `mongo:8.2` from `compose.yaml` (data lives in the
`mongo-data` named volume), and restores all 21 databases by running the
dataset's own `restore.sh` inside the container, so no MongoDB tools are needed
on the host. It is safe to re-run.

On first start the container creates two users:

| User | Password | Role | Used by |
|---|---|---|---|
| `root` | `root` | root | restore only |
| `mqlc` | `mqlc` | `readAnyDatabase` | `mqlc` (default `MQLC_MONGO_URI`) |

MongoDB listens on `127.0.0.1:27017` only. These credentials are for local
development; do not expose this container.

### 2. Anthropic API key

Put it in a `.env` file at the repository root (gitignored), which `mqlc`
reads at startup:

```bash
echo 'ANTHROPIC_API_KEY=sk-ant-...' > .env
chmod 600 .env
```

A variable already set in the environment wins over `.env`. Never commit the
key.

## Usage

Answer one benchmark question with the official prompt and schema
description (Claude Haiku 4.5, temperature 0, no thinking):

```bash
cargo run -p mqlc -- ask dev_1471
```

It prints the starting collection, the generated aggregation pipeline
(relaxed Extended JSON) and the result rows. Pipelines with `$out` or `$merge`
are refused before they reach the database.

| Option | Env | Default |
|---|---|---|
| `--data-dir` | `MQLC_DATA_DIR` | `data/AptMQL-Bench` |
| `--mongo-uri` | `MQLC_MONGO_URI` | `mongodb://mqlc:mqlc@localhost:27017/?authSource=admin` |
| `--model` | `MQLC_MODEL` | `claude-haiku-4-5` |
| `--arm` | | `official` (or `official-auto-mdl`, `official-auto-mdl-evidence`, see [Experiment A](#experiment-a)) |
| `--repair` | | `off` (experiment B: `execution`, `static-check`, see [Experiment B](#experiment-b)) |
| `--candidates` | | `1` (experiment F6: N candidates and a vote between them, see [Benchmark runs](#benchmark-runs)) |
| `--value-grounding` | | off (experiment G2: values of the database that match the question's words, see [Auto MDL](#auto-mdl)) |
| `--result-review` | | off (experiment G3: show the model each result and ask for the same answer or a corrected one, ADR 0022) |
| `--temperature` | | `0` (none on `claude-haiku-5-5`) |
| `--thinking` | | `adaptive` (`claude-haiku-5-5` only; or `disabled`) |
| `--effort` | | `medium` (`claude-haiku-5-5` only; `low` to `max`) |
| `--mdl-dir` | `MQLC_MDL_DIR` | `mdl/auto` |
| `--max-rows` | | `20` |

`--model claude-haiku-5-5` (#23) takes no `--temperature`: the API refuses
one, so none is sent. It
thinks adaptively unless `--thinking disabled`, which the API allows only at
`--effort high` or below; adaptive thinking gets 12,000 tokens on top of the
reply's 4,096. The CLI sends the thinking type and the effort explicitly, and
the manifest records both (`thinking_type`, `effort`). Its prices are
$0.10/M input and $0.50/M output, rising to $0.50/M and $2.50/M for a call
whose prompt (cache reads and writes included) is over 100K tokens.

### Other backends

`--backend openai` talks to any OpenAI-compatible `/chat/completions`
endpoint (local Ollama, vLLM, OpenRouter) at `--base-url` (default
`http://localhost:11434/v1`, Ollama), with an optional `OPENAI_API_KEY`.
It needs `--context-window`, the tokens the served model accepts per prompt,
which must match the server: Ollama silently truncates prompts past its
`OLLAMA_CONTEXT_LENGTH`. All three settings can go in `.env` as
`MQLC_BACKEND`, `MQLC_BASE_URL` and `MQLC_CONTEXT_WINDOW`.

```bash
cargo run --release -p mqlc -- --backend openai --model qwen2.5-coder:3b \
  --context-window 8192 bench --out runs/ollama-restaurant --split train --db restaurant --limit 5
```

`--model` is required with it. Before sending, mqlc estimates the prompt at 3
bytes a token (an overestimate for English); a prompt that leaves no room for
the longest reply (4,096 tokens) in the context window is not sent and is
recorded as `skipped_context_overflow` (`mqlc ask` exits 3). The scorer leaves
those out of every share and reports their count. Each manifest invocation
records the endpoint. Anthropic models declare 200K tokens. The OpenAI backend
has no batch mode and no prices, so its calls count as unpriced and do not
add to the budget or the spend limit.

### Benchmark runs

```bash
cargo run --release -p mqlc -- bench --out runs/haiku-dev --split dev
uv run --project scoring scoring/score.py runs/haiku-dev
```

`mqlc bench` answers every question of a split (`train`, `dev` or `all`; add
`--db <name>` for one database, `--limit N` for the first N, or
`--draw N --seed S` for N drawn at random, the same N for the same seed and
recorded in the manifest) and appends one record per answer to
`runs/<name>/results.jsonl`. Records are keyed by
(arm, model, sample id, candidate): rerunning the same command skips answered
questions, so an interrupted run (killed, or stopped by an API error such as a
usage limit, exit code 2) is continued by running it again. A half-written
last line from a kill is discarded and that question is asked again.

`--mode batch` sends every unanswered question as one
[Message Batch](https://platform.claude.com/docs/en/build-with-claude/batch-processing)
at half price (cache multipliers included) and checks it every 60 seconds
until it ends, usually within an hour. Requests past half the API's 256 MB
limit (by their text, which JSON escaping enlarges) go into further
batches, a question's candidates always together. The batch id is kept in
`runs/<name>/batches.json`, so the command can be interrupted at any time:
rerunning it collects the same batch instead of submitting again. Requests
the batch did not answer (errored, expired, canceled) are not recorded; the
run stops (exit code 2) and a rerun submits them again. While a batch is
pending, a sync run of the same directory is refused, so no question is paid
for twice. Batch records have `"batch": true` and no latency.

Rate limits (429) and overloads (529), on calls and on batch submits and
checks, are retried up to three times, waiting for `retry-after` (5, 10 and
20 s without one, at most 60 s); any other API error, such as a credit
balance that is too low, stops the run at once. `--budget <USD>`
stops the run before the next call or batch once the run itself has cost that
much, earlier invocations included; `--spend-limit <USD>` (80 when there is
no `--budget`) once every run directory next to this one (all of `runs/`
here) together has. Review the spend, then rerun with a higher one to
continue. A batch can overshoot either by its own cost, since its cost is
known only when it ends.

`runs/<name>/manifest.json` fixes the run's configuration (arm, model,
temperature, thinking, knowledge mode, IR, prompt hash) at the first
invocation and lists every invocation with the mqlc version it ran. Resuming
with a different configuration is refused. Each record has the token usage
(input, output, cache read, cache write), latency and cost; the CLI prints the
running cost. The system prompt and the database's schema block are sent with
prompt caching, and questions are ordered by database so they share the cache.

`scoring/score.py` executes the gold and predicted pipelines and compares the
results with the official `eval_script.py`, writing `scores.jsonl` and
`summary.json` into the run directory:

- **Soft-EX**: `compare_fuzzy` with its defaults, the paper's proposed metric
  (columns matched by value, extra predicted columns allowed)
- **Strict-EX**: the same without extra columns
- **Exec-Rate**: predictions that parsed and executed without error

`summary.json` has the three shares overall, per split (`by_split`; dev is
the reported score, ADR 0006) and per database (`by_db`), and the run's
`cost_usd`.

To compare two scored runs, such as two arms on the same questions:

```bash
uv run --project scoring scoring/compare.py runs/<a> runs/<b>
uv run --project scoring scoring/compare.py runs/<a> runs/<b> --only ids.txt  # only these sample ids, one a line
```

It pairs the questions both runs answered, leaving out any that either run
skipped. For each metric it prints both shares, B's minus A's with the
half-width of its 95% interval, the number of questions only A or only B got
right, and the exact McNemar p-value over those disagreements. It also prints
the cost of the paired questions.

To count a scored run's wrong answers by the classes of #22 (the wrong rows,
of them the ones with no field the gold answer has, an empty result, a query
that fails to run, a gold pipeline that fails), without MongoDB:

```bash
uv run --project scoring scoring/errors.py runs/<name>
```

`--candidates N` (#28, ADR 0017) asks each question N times with the same
prompt. Each candidate is statically checked, repaired and value-corrected on
its own; then the candidates whose delivered rows match form a group, and
the vote picks a candidate of the largest group. Two results match as
`compare_fuzzy` with `allow_column_subset` compares them, tried both ways:
the same number of rows, and every field of one matched by value to a field
of the other, rows in any order, numbers within its tolerance (#33; before
it, the field counts had to be equal too). Ties go to one that passes the
static check, then one no value correction was triggered for, then one with
rows, then the lowest index, never to the one with the most fields.
Every candidate is recorded, with `voted` and `vote_group`; a question counts
as answered once all its candidates are. `score.py` scores every candidate
but counts only the one voted for, and adds under `vote` the shares of
candidate 0 alone (the same run with one candidate) and of the oracle (right
when any candidate is). `compare.py` pairs a voted run by its voted
candidate; `--a-candidate 0` or `--b-candidate 0` compares candidate 0
instead, so a voted run against itself with `--b-candidate 0` is the vote
against one candidate at no extra cost.

```bash
cargo run --release -p mqlc -- revote runs/<name> --out runs/<new>
```

`mqlc revote` takes a finished voted run's vote again with the current
grouping, at no API cost: it runs each candidate's delivered query on MongoDB
again and writes a new run whose records differ only in `voted` and
`vote_group`, with the source run and the grouping in its manifest. The
source run is left as it is; score the new one with `score.py`.

### Auto MDL

```bash
cargo run --release -p mqlc -- profile
cargo run --release -p mqlc -- --arm official-auto-mdl bench --out runs/official-auto-mdl-dev --split dev
```

`mqlc profile` reads up to the first 100,000 documents of every collection
in `_id` order (`--sample-size`), so the same data always gives the same
profile, and writes one
[Wren MDL](https://github.com/Canner/wren-engine) project per database to
`mdl/auto/<db_id>/` (`--mdl-dir`, gitignored): `mdl.json` with one model per
collection and one column per field path, and `instructions.json`. Field
types, presence, arrays, embedded documents and the array a field sits in are
column properties in the `mqlc.` namespace (ADR 0004), so `mdl.json` stays
valid Wren MDL. So are values: a field with at most 20 distinct values lists
them all, null included; one with more gets its most common repeated values,
min and max for numbers and dates, and a regex format most of its strings
follow. Strings with leading or trailing whitespace are counted. A field
whose values are `_id`s of another collection becomes an MDL relationship:
a key named for the collection (`accountId` for `accounts`, or its first
letters, `profId` for `professors`) when more than half of its values are,
any ObjectId when nine in ten are. The prompt says how many matched when
not all did. `--split` and `--db` choose the databases; all 21 take about
a minute, and rerunning overwrites them. On AptMQL-Bench, 100,000 documents
find every field a full scan finds.

```bash
cargo run --release -p mqlc -- profile --exclude financial.clients.birthDate
```

`--exclude <db>.<collection>.<path>` (repeatable) leaves a sensitive field and
everything under it out: MongoDB never returns its values, and the MDL keeps
only its path (`mqlc.excluded`), so neither its values nor the field reach
the prompt. Excluding a field that is not there is an error.

Rendered, the auto MDL of a database takes about 60% of the tokens of its
official schema description (126k against 211k over all 21; works_cycles,
the largest, 30k).

`--arm official-auto-mdl` (for `ask` and `bench`) merges the auto MDL into
the official schema description, in the same layout (`Collection: <name>`,
then one JSON line per field), followed by the instructions (see
[Experiment A](#experiment-a)). The run's records carry the arm, and the
manifest records a hash of each database's rendered MDL: a rerun may add
databases (a smoke run grown into a full split) but is refused once a
database's MDL has changed. A database with no MDL project stops the run
unrecorded.

`mqlc profile` also writes `values.json`, the value index of the database: the
distinct strings, up to 50,000 a field, of every field with more than 20
distinct values, prose (over 100 characters on average) and excluded fields
aside. `--value-grounding` (ADR 0021), with any `--arm`, looks up the
question's words there, one to four at a time, and lists up to 10 values
like them (Jaro-Winkler 0.9 or more, equal ones first) with their fields
before the question. A question nothing matches is sent as without the
flag. The lookup calls neither an LLM nor MongoDB; the index counts as
knowledge, so a run is not resumed once it has changed.

### Experiment A

Experiment A compares where the schema knowledge comes from (ADR 0012), on
dev:

| `--arm` | Knowledge in the prompt |
|---|---|
| `official` | the official schema description (the paper's baseline) |
| `official-auto-mdl` | the official description with the auto MDL merged into each field line |
| `official-auto-mdl-evidence` | that and each question's `mongodb_evidence` (experiment F7) |

Experiment A also ran `auto-mdl` (the auto MDL in place of the official
description) and `official-evidence` (the official description and each
question's evidence, its upper bound); #31 removed both.

`official-auto-mdl` keeps each official field line as written and appends
what the auto MDL says of the same path (`in_array`, `present`,
`references`, values, `untrimmed`), with the observed type as
`observed_type` where it adds to the official `data_type` (a type it does not
name, counting `Int32`, `Int64`, `Double` and `Float` as `Number` and
`Object` as `Document`; null where it does not allow
null; or an array's element types); an official field named after its
collection (`schools.cdsCode`) is matched without that prefix; fields only
the profile saw follow the official ones.

`--arm official-auto-mdl-evidence` sends what `official-auto-mdl` sends and
each question's `mongodb_evidence` as written, so it differs from the merged
auto MDL in the evidence alone. The 343 questions without evidence (140 on
dev) get the merged prompt unchanged and are scored like the rest.

Every MDL file is read strictly: a key
mqlc would not send, such as a misspelt one, is an error rather than
silently left out. Each manifest invocation records the MDL directory
(`knowledge_dir`). Every arm's manifest also has a per-database hash of the
knowledge it sent (the official description or the merged text, and for
`official-auto-mdl-evidence` each question's evidence too), so a run refuses to
resume once its dataset or MDL has changed.

### Experiment B

Experiment B measures what the static check adds to repairing (ADR 0013).
Both arms feed errors back to the model for another reply, at most twice for
each kind of error:

| `--repair` | Repairs |
|---|---|
| `execution` | an execution error (the control arm) |
| `static-check` | before a pipeline runs, what the static check finds; then execution errors as in `execution` (the IR arm) |

The static check reads the pipeline as IR and follows the documents through
it against the official schema description (whatever `--arm` puts in the
prompt): a field path the documents at that stage do not have
(`unknown_field`), a collection the description does not list
(`unknown_collection`), a value compared with a field that never holds its
type, such as a `Date` with a string (`type_mismatch`), and `$unwind` on a
field that is never an array (`unwind_non_array`; MongoDB passes such a
document through unchanged, and the feedback says so). A field described as
a document or array with nothing under it, and everything after a stage or
operator the IR does not know, is not checked; each IR-arm record lists those
constructs (`unchecked`). A pipeline still failing the check after two repairs runs
anyway. Repairs are synchronous calls even in batch mode, at the full price.
Each record lists its repairs (`repairs`: the errors fed back, the reply,
tokens and cost) and what the check still found (`check_errors`); its
`usage` and `cost_usd` include the repairs, and an execution error carries
the server's name for it (`code`, such as `TypeMismatch`). `score.py` adds
to `summary.json` the final errors by kind (`errors`, execution errors by
code), a `repairs` section (rounds and errors fed back per kind, execution
errors by code, the samples each error was fed back for, repair tokens and
cost, and the Soft-EX of the repaired samples) and, for the IR arm, a
`static_check` section (the share of candidates the check read in full, and
what it could not read).

`--result-review` (experiment G3, ADR 0022) shows the model the result of
every pipeline that ran, once, after its repairs and value corrections: the
output fields, the number of documents and the first 5. The model replies
with the same pipeline or a corrected one; a corrected one that does not run
is dropped and the first stands. The round is recorded in `repairs` with
kind `result_review`, and its `review` says whether the pipeline was `kept`,
`replaced` (with the one before it) or the correction `failed`. `score.py`
leaves it out of the `repairs` section and reports a `result_review` one: the
outcomes, their cost, and how many replaced candidates went from wrong to
right and from right to wrong, scoring the pipeline from before the review.

```bash
cargo run -p mqlc -- static-check    # train gold pipelines; anything flagged is a false positive
```

On the 1,762 train gold pipelines the check reports nothing. The IR knows the
train gold pipelines' operators only (ADR 0003): in earlier train runs,
93.7% (official) and 94.8% (`official-auto-mdl`) of the model's pipelines
needed no raw stage, the rest mostly for `$regex` with `$options`.

### Experiment E

Experiment E (ADR 0015) had Claude Code answer through `claude -p` with MCP
tools instead of a schema in the prompt (`--backend claude-code`, arms
`mcp-official` and `mcp-official-mqlc`). It gained nothing measurable at
about 30 times the cost per question, and #31 removed it; `mqlc-mcp` itself
stays (see [MCP server](#mcp-server)).

### IR coverage

```bash
cargo run -p mqlc -- ir-coverage
```

mqlc parses each pipeline into a typed IR (ADR 0003); a stage it cannot
represent is kept as written, as a raw stage. `ir-coverage` reports, per
split, how many gold pipelines need no raw stage, and the most common
constructs the rest need. The supported operators are exactly those the train
split uses, so train is fully covered:

| split | samples | covered | coverage |
|-------|--------:|--------:|---------:|
| train | 1,762 | 1,762 | 100.0% |
| dev | 1,424 | 1,376 | 96.6% |

The dev gaps are led by `$substr` (16 samples) and `$objectToArray` (14).

## MCP server

`mqlc-mcp` gives an MCP host the profiler and the static check on any MongoDB
database, not only the benchmark's; the host writes the MQL itself (ADR 0008).
It takes one connection string and calls no LLM. Register it with Claude Code:

```bash
cargo build --release -p mqlc-mcp
claude mcp add mqlc -- "$PWD/target/release/mqlc-mcp" \
  'mongodb://mqlc:mqlc@localhost:27017/?authSource=admin'
```

The connection string can come from `MQLC_MONGO_URI` instead
(`claude mcp add mqlc -e MQLC_MONGO_URI=... -- .../mqlc-mcp`). A read-only
user is enough.

| Tool | Arguments | Returns |
|---|---|---|
| `profile_schema` | `database` | the auto MDL as `mqlc profile` renders it, before it is merged into the official description |
| `validate_pipeline` | `database`, `collection`, `pipeline` (Extended JSON array) | `errors` (`kind`, `message`) and `unchecked`, as `--repair static-check` finds them |

`validate_pipeline` checks against the database's latest profile, profiling it
on first use; call `profile_schema` again after the data changes. Profiling
reads up to 100,000 documents per collection, and the profile shows the most
common values of each field, so the host sees the data, not only its shape:
do not point it at fields the host should not read.

## Tests

```bash
scripts/ci.sh                          # what CI runs: fmt, clippy, cargo test, the scorer test
git config core.hooksPath .githooks    # once: fmt and clippy on every commit
```

`scripts/ci.sh rust` and `scripts/ci.sh scoring` run one CI job each; on its
own, `cargo test` is:

```bash
cargo test
```

Integration tests start a throwaway `mongo:8.2` through testcontainers, so
Docker must be running. The LLM is replaced by a scripted fake; nothing else
is mocked. The IR tests need no database but read every gold pipeline, so
they need at least `scripts/fetch-data.sh aptmqlbench_data.jsonl
prompts/s51_text2mql_1time_completion.txt`. The scorer has its own test:

```bash
cd scoring && uv run pytest
```

## Data attribution

AptMQL-Bench © MongoDB, Inc., licensed under CC BY-SA 4.0. It is downloaded
at setup time, not redistributed here.
