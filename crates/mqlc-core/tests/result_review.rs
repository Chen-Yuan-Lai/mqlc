//! Result review: a candidate that ran is shown its own result and asked
//! whether it answers the question, through the single-question API
//! (ADR 0007, ADR 0022).

mod support;

use mongodb::bson::{Document, doc};
use mqlc_core::testing::{Scripted, ScriptedLlm};
use mqlc_core::{Answer, Dataset, Engine, LlmRequest, Repair, RepairKind, ReviewOutcome, Usage};
use support::{dataset_dir, mongo_with, reply};

const COUNT_CATS: &str = r#"[{"$match": {"species": "cat"}}, {"$count": "count"}]"#;
const COUNT_ALL: &str = r#"[{"$count": "count"}]"#;

fn animals() -> Vec<Document> {
    vec![
        doc! { "name": "Tom", "species": "cat" },
        doc! { "name": "Rex", "species": "dog" },
        doc! { "name": "Kit", "species": "cat" },
    ]
}

/// Asks dev_7 with these replies, result review on, of `docs`.
async fn ask_reviewed<S: Into<Scripted>>(
    docs: Vec<Document>,
    replies: impl IntoIterator<Item = S>,
    set: impl FnOnce(Engine<ScriptedLlm>) -> Engine<ScriptedLlm>,
) -> (Answer, Vec<LlmRequest>) {
    let data = dataset_dir();
    let mongo = mongo_with(docs).await;
    let llm = ScriptedLlm::new(replies).with_usage(Usage {
        input_tokens: 1000,
        output_tokens: 100,
        ..Usage::default()
    });
    let engine = set(Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_result_review(true));
    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();
    (answer, engine.llm().requests())
}

#[tokio::test]
async fn a_candidate_that_ran_is_shown_its_result_and_may_be_replaced() {
    let first = reply("animals", COUNT_ALL);
    let (answer, requests) = ask_reviewed(
        animals(),
        [first.clone(), reply("animals", COUNT_CATS)],
        |e| e,
    )
    .await;

    assert_eq!(answer.rows.as_ref().unwrap(), &vec![doc! { "count": 2 }]);
    assert_eq!(answer.repairs.len(), 1);
    let round = &answer.repairs[0];
    assert_eq!(round.kind, RepairKind::ResultReview);
    assert!(round.problems.is_empty());
    let Some(ReviewOutcome::Replaced(before)) = &round.review else {
        panic!("{:?}", round.review);
    };
    assert_eq!(before.pipeline, vec![doc! { "$count": "count" }]);
    assert_eq!(answer.total_usage().input_tokens, 2000);
    // One review only: the new pipeline is not shown its result.
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].turns.len(), 1);
    assert_eq!(requests[1].turns[0].reply, first);
    assert_eq!(
        requests[1].turns[0].feedback,
        r#"The pipeline in your reply ran. Check whether its result answers the request.

Output fields: count
Number of documents: 1
First documents (at most 5; strings cut to 100 characters, arrays to 3 elements):
{"count":3}

If the result answers the request, reply with the same answer again. If it does not, correct the pipeline and reply with the whole answer again, in the same format."#
    );
}

#[tokio::test]
async fn the_feedback_cuts_long_results_and_lists_every_field() {
    let mut docs: Vec<_> = (0..7)
        .map(|i| {
            doc! { "_id": i, "note": "é".repeat(120), "tags": ["a", "b", "c", "d"],
            "nested": { "list": [1, 2, 3, 4], "text": "y".repeat(101) } }
        })
        .collect();
    docs[6].insert("late", true);
    let all = reply("animals", r#"[{"$sort": {"_id": 1}}]"#);
    let (_, requests) = ask_reviewed(docs, [all.clone(), all], |e| e).await;

    let feedback = &requests[1].turns[0].feedback;
    assert!(
        feedback.contains("Output fields: _id, note, tags, nested, late\nNumber of documents: 7\n"),
        "{feedback}"
    );
    let rows: Vec<_> = feedback.lines().filter(|l| l.starts_with('{')).collect();
    assert_eq!(rows.len(), 5, "{feedback}");
    assert_eq!(
        rows[0],
        format!(
            r#"{{"_id":0,"note":"{}","tags":["a","b","c"],"nested":{{"list":[1,2,3],"text":"{}"}}}}"#,
            "é".repeat(100),
            "y".repeat(100)
        )
    );
}

#[tokio::test]
async fn an_empty_result_is_said_to_be_empty() {
    let none = reply("animals", r#"[{"$match": {"species": "Cat"}}]"#);
    let (answer, requests) =
        ask_reviewed(animals(), [none, reply("animals", COUNT_CATS)], |e| e).await;

    let feedback = &requests[1].turns[0].feedback;
    assert!(
        feedback.contains("\n\nThe pipeline returned no documents.\n\n"),
        "{feedback}"
    );
    assert!(!feedback.contains("Output fields"), "{feedback}");
    assert_eq!(answer.rows.unwrap(), vec![doc! { "count": 2 }]);
}

#[tokio::test]
async fn a_reply_with_the_same_pipeline_keeps_the_candidate() {
    let same = reply("animals", COUNT_CATS);
    let (answer, requests) = ask_reviewed(animals(), [same.clone(), same], |e| e).await;

    assert_eq!(requests.len(), 2);
    assert!(matches!(
        answer.repairs[0].review,
        Some(ReviewOutcome::Kept)
    ));
    assert_eq!(answer.rows.unwrap(), vec![doc! { "count": 2 }]);
}

#[tokio::test]
async fn a_changed_sort_order_is_another_pipeline() {
    let sort = |by: &str| {
        let pipeline = format!(
            r#"[{{"$sort": {{{by}}}}}, {{"$limit": 1}}, {{"$project": {{"_id": 0, "name": 1}}}}]"#
        );
        reply("animals", &pipeline)
    };
    let (answer, _) = ask_reviewed(
        animals(),
        [
            sort(r#""name": 1, "species": -1"#),
            sort(r#""species": -1, "name": 1"#),
        ],
        |e| e,
    )
    .await;

    assert!(matches!(
        answer.repairs[0].review,
        Some(ReviewOutcome::Replaced(_))
    ));
    assert_eq!(answer.rows.unwrap(), vec![doc! { "name": "Rex" }]);
}

#[tokio::test]
async fn a_replacement_with_an_empty_result_is_adopted() {
    let (answer, _) = ask_reviewed(
        animals(),
        [
            reply("animals", COUNT_CATS),
            reply("animals", r#"[{"$match": {"species": "fox"}}]"#),
        ],
        |e| e,
    )
    .await;

    assert_eq!(answer.rows.unwrap(), vec![]);
    assert!(matches!(
        answer.repairs[0].review,
        Some(ReviewOutcome::Replaced(_))
    ));
}

#[tokio::test]
async fn a_replacement_that_fails_leaves_the_candidate_and_is_not_repaired() {
    let failing: [(Scripted, &str); 4] = [
        (
            reply("animals", r#"[{"$cnt": "count"}]"#).into(),
            "execution",
        ),
        ("It looks right to me.".into(), "parse"),
        (Scripted::Truncated("COLLECTION".into()), "truncated"),
        (
            reply("animals", r#"[{"$out": "stolen"}]"#).into(),
            "write_stage",
        ),
    ];
    let asked = failing.map(|(replacement, kind)| async move {
        let first: Scripted = reply("animals", COUNT_CATS).into();
        let (answer, requests) = ask_reviewed(animals(), [first, replacement], |e| {
            e.with_repair(Repair::Execution)
        })
        .await;
        (answer, requests, kind)
    });
    for (answer, requests, kind) in futures_util::future::join_all(asked).await {
        assert_eq!(requests.len(), 2, "{kind}");
        assert_eq!(answer.rows.unwrap(), vec![doc! { "count": 2 }], "{kind}");
        assert_eq!(answer.query.unwrap().pipeline.len(), 2, "{kind}");
        let Some(ReviewOutcome::Failed(e)) = &answer.repairs[0].review else {
            panic!("{kind}: {:?}", answer.repairs[0].review);
        };
        assert_eq!(e.kind(), kind);
    }
}

#[tokio::test]
async fn a_candidate_that_failed_is_not_reviewed() {
    let (answer, requests) =
        ask_reviewed(animals(), [reply("animals", r#"[{"$cnt": "n"}]"#)], |e| e).await;

    assert_eq!(requests.len(), 1);
    assert_eq!(answer.rows.unwrap_err().kind(), "execution");
    assert!(answer.repairs.is_empty());
}

#[tokio::test]
async fn the_review_comes_after_every_other_round_and_its_pipeline_gets_none() {
    let count = |species: &str| {
        reply(
            "animals",
            &format!(r#"[{{"$match": {{"species": "{species}"}}}}, {{"$count": "count"}}]"#),
        )
    };
    let (answer, requests) = ask_reviewed(
        animals(),
        [
            reply("animals", r#"[{"$match": {"specie": "cat"}}]"#),
            reply("animals", r#"[{"$cnt": "n"}]"#),
            count("Cat"),
            count("cat"),
            // Value correction has a round left, but this is the review's.
            count("Dog"),
        ],
        |e| {
            e.with_repair(Repair::StaticCheck)
                .with_value_correction(true)
        },
    )
    .await;

    let kinds: Vec<_> = answer.repairs.iter().map(|r| r.kind).collect();
    assert_eq!(
        kinds,
        [
            RepairKind::StaticCheck,
            RepairKind::Execution,
            RepairKind::ValueCorrection,
            RepairKind::ResultReview
        ]
    );
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[4].turns.len(), 4);
    assert_eq!(answer.rows.unwrap(), vec![]);
}

#[tokio::test]
async fn a_review_that_does_not_fit_the_context_window_is_not_sent() {
    let long = reply(
        "animals",
        &format!("{COUNT_CATS}\n# {}", "x".repeat(30_000)),
    );
    let data = dataset_dir();
    let mongo = mongo_with(animals()).await;
    // Room for the question and a reply, not for the long reply sent back.
    let engine = Engine::new(
        ScriptedLlm::new([long]).with_context_window(10_000),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_result_review(true);
    let sample = engine.dataset().sample("dev_7").unwrap().clone();

    let answer = engine.ask(&sample).await.unwrap();

    assert_eq!(engine.llm().requests().len(), 1);
    assert_eq!(answer.rows.unwrap(), vec![doc! { "count": 2 }]);
    assert!(answer.repairs.is_empty());
}

#[tokio::test]
async fn what_the_static_check_finds_in_a_replacement_is_recorded_not_repaired() {
    let (answer, requests) = ask_reviewed(
        animals(),
        [
            reply("animals", COUNT_CATS),
            reply("animals", r#"[{"$match": {"specie": "cat"}}]"#),
        ],
        |e| e.with_repair(Repair::StaticCheck),
    )
    .await;

    assert_eq!(requests.len(), 2);
    assert_eq!(answer.rows.unwrap(), vec![]);
    assert_eq!(answer.check_problems.len(), 1);
    assert_eq!(answer.check_problems[0].kind, "unknown_field");
}

#[tokio::test]
async fn new_answer_fields_on_the_same_pipeline_change_nothing() {
    let with_fields = |fields: &str| {
        reply(
            "animals",
            &format!("{COUNT_CATS}\nANSWER_FIELDS = [{fields}]"),
        )
    };
    let (answer, _) = ask_reviewed(
        animals(),
        [with_fields(r#""count""#), with_fields(r#""_id""#)],
        |e| e.with_answer_fields(true),
    )
    .await;

    assert!(matches!(
        answer.repairs[0].review,
        Some(ReviewOutcome::Kept)
    ));
    assert_eq!(answer.answer_fields, Some(vec!["count".to_string()]));
}
