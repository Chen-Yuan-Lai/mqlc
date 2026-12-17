# Coding standards

Rules for reviewing a change, each a judgement call that no check can make.

## Glossary words keep their meaning

An identifier, comment or record key that uses a word `GLOSSARY.md` defines means exactly that: a `candidate` is a pipeline the model generated, a `repair` feeds an execution or static check error back, a `sample` is one benchmark question. A new concept gets a word the glossary leaves free. For example, the distinct values value correction reads were first named `CANDIDATES` and became `MAX_VALUES`.

## Every score in the README is a tool's output

A share, a paired difference with its interval, a p-value, a count of questions gained or lost, or an error class count in a README scores paragraph is what `scoring/score.py`, `scoring/compare.py` or `scoring/errors.py` printed for the runs named beside it, and a comparison names both of its runs. A sentence that compares two numbers compares the two the table shows. For example, F7's first draft said evidence added 5.3 points "more than it added to Haiku 4.5's official description", where 5.3 was the gap to experiment A's upper bound and evidence had added 16.44.

## Text the model reads is quoted in its ADR

A prompt, a repair or value correction feedback, or any other text sent to the model changes scores. The ADR that decides it quotes it word for word (see ADR 0013 and 0014), so a later change to the text is a visible change to a decision.
