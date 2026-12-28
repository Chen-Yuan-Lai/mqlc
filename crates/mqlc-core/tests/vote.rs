//! N candidates per sample and the vote between them (#28, ADR 0017).

mod support;

use std::fs;
use std::path::Path;

use mongodb::bson::{Document, doc};
use mqlc_core::bench::{self, Mode, Options, Record};
use mqlc_core::testing::ScriptedLlm;
use mqlc_core::{Dataset, Engine};
use support::{dataset_dir, mongo_with, reply};

fn pets() -> Vec<Document> {
    vec![
        doc! { "name": "Tom", "species": "cat", "age": 3 },
        doc! { "name": "Rex", "species": "dog", "age": 7 },
        doc! { "name": "Kit", "species": "cat", "age": 5 },
    ]
}

fn count(species: &str, field: &str) -> String {
    reply(
        "animals",
        &format!(r#"[{{"$match": {{"species": "{species}"}}}}, {{"$count": "{field}"}}]"#),
    )
}

#[tokio::test]
async fn the_vote_picks_the_largest_group_of_results_whatever_their_field_names() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    let llm = ScriptedLlm::new([count("dog", "n"), count("cat", "n"), count("cat", "cats")]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_candidates(3);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let voted = engine.ask_candidates(&sample).await.unwrap();

    assert_eq!(engine.llm().requests().len(), 3);
    assert_eq!(voted.answers.len(), 3);
    assert_eq!(voted.vote.groups, [Some(0), Some(1), Some(1)]);
    assert_eq!(voted.vote.chosen, 1);
    assert_eq!(
        voted.chosen().rows.as_ref().unwrap(),
        &vec![doc! { "n": 2 }]
    );
}

fn engine(
    mongo: &support::Mongo,
    data: &tempfile::TempDir,
    llm: ScriptedLlm,
) -> Engine<ScriptedLlm> {
    Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_candidates(2)
}

/// Names of the pets older than 4: right or wrong, a result unlike a count.
fn older_than_4(age_field: &str) -> String {
    reply(
        "animals",
        &format!(
            r#"[{{"$match": {{"{age_field}": {{"$gt": 4}}}}}}, {{"$project": {{"_id": 0, "name": 1}}}}]"#
        ),
    )
}

#[tokio::test]
async fn between_groups_of_one_the_vote_prefers_a_candidate_that_passes_the_static_check() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    // `age` is not in the official description: the first candidate fails
    // the check, and its two repairs give the same reply, so it runs anyway.
    let llm = ScriptedLlm::new([
        older_than_4("age"),
        older_than_4("age"),
        older_than_4("age"),
        count("cat", "n"),
    ]);
    let engine = engine(&mongo, &data, llm).with_repair(mqlc_core::Repair::StaticCheck);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let voted = engine.ask_candidates(&sample).await.unwrap();

    assert!(!voted.answers[0].check_problems.is_empty());
    assert_eq!(voted.vote.groups, [Some(0), Some(1)]);
    assert_eq!(voted.vote.chosen, 1);
}

#[tokio::test]
async fn then_one_no_value_correction_was_triggered_for() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    // "Cat" is not in the data; the corrected reply counts dogs instead.
    let llm = ScriptedLlm::new([count("Cat", "n"), count("dog", "n"), count("cat", "n")]);
    let engine = engine(&mongo, &data, llm).with_value_correction(true);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let voted = engine.ask_candidates(&sample).await.unwrap();

    assert_eq!(voted.answers[0].repairs.len(), 1);
    assert_eq!(voted.vote.groups, [Some(0), Some(1)]);
    assert_eq!(voted.vote.chosen, 1);
}

#[tokio::test]
async fn then_one_with_rows_and_a_candidate_that_did_not_run_is_in_no_group() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    let llm = ScriptedLlm::new([
        "I am not sure.".to_string(),
        count("bird", "n"),
        older_than_4("age"),
    ]);
    let engine = engine(&mongo, &data, llm).with_candidates(3);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let voted = engine.ask_candidates(&sample).await.unwrap();

    assert_eq!(voted.vote.groups, [None, Some(0), Some(1)]);
    assert_eq!(voted.vote.chosen, 2);
}

#[tokio::test]
async fn otherwise_the_lowest_candidate_and_when_none_ran_the_first() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    let llm = ScriptedLlm::new([
        count("dog", "n"),
        count("cat", "n"),
        "I am not sure.".to_string(),
        "Nor am I.".to_string(),
    ]);
    let engine = engine(&mongo, &data, llm);
    let sample = engine.dataset().sample("dev_7").unwrap().clone();

    let split = engine.ask_candidates(&sample).await.unwrap();
    let none_ran = engine.ask_candidates(&sample).await.unwrap();

    assert_eq!(split.vote.chosen, 0);
    assert_eq!(none_ran.vote.groups, [None, None]);
    assert_eq!(none_ran.vote.chosen, 0);
}

#[tokio::test]
async fn groups_compare_the_delivered_rows_in_any_order_and_numbers_within_the_scoring_tolerance() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    let cats = |sort: i32, fields: &str| {
        format!(
            "```python\nCOLLECTION = \"animals\"\nAGGREGATION_PIPELINE = [{{\"$match\": {{\"species\": \"cat\"}}}}, {{\"$sort\": {{\"name\": {sort}}}}}, {{\"$project\": {{\"_id\": 0, {fields}}}}}]\nANSWER_FIELDS = [\"name\"]\n```"
        )
    };
    let mean_age = |plus: f64| {
        reply(
            "animals",
            &format!(
                r#"[{{"$group": {{"_id": null, "a": {{"$avg": "$age"}}}}}}, {{"$project": {{"_id": 0, "a": {{"$add": ["$a", {plus}]}}}}}}]"#
            ),
        )
    };
    let llm = ScriptedLlm::new([
        cats(1, r#""name": 1, "age": 1"#),
        cats(-1, r#""name": 1"#),
        mean_age(0.0),
        mean_age(0.03),
        mean_age(0.2),
    ]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_answer_fields(true);
    let sample = engine.dataset().sample("dev_7").unwrap().clone();

    let names = engine.with_candidates(2);
    let voted = names.ask_candidates(&sample).await.unwrap();
    assert_eq!(voted.vote.groups, [Some(0), Some(0)]);

    let ages = names.with_candidates(3);
    let voted = ages.ask_candidates(&sample).await.unwrap();
    assert_eq!(voted.vote.groups, [Some(0), Some(0), Some(1)]);
}

/// The names of the cats, with the other fields `fields` projects.
fn cat_names(fields: &str) -> String {
    reply(
        "animals",
        &format!(
            r#"[{{"$match": {{"species": "cat"}}}}, {{"$project": {{"_id": 0, "name": 1{fields}}}}}]"#
        ),
    )
}

#[tokio::test]
async fn a_result_whose_columns_are_all_in_another_joins_its_group_and_ties_break_as_before() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    let llm = ScriptedLlm::new([
        // Narrower first, then wider first.
        count("dog", "n"),
        cat_names(""),
        cat_names(r#", "age": 1"#),
        cat_names(r#", "age": 1"#),
        cat_names(""),
        // The ages of the cats are not their names.
        cat_names(""),
        reply(
            "animals",
            r#"[{"$match": {"species": "cat"}}, {"$project": {"_id": 0, "age": 1}}]"#,
        ),
        // Two names are not three.
        cat_names(r#", "species": 1"#),
        reply(
            "animals",
            r#"[{"$match": {"species": "cat"}}, {"$limit": 1}, {"$project": {"_id": 0, "name": 1}}]"#,
        ),
    ]);
    let engine = engine(&mongo, &data, llm).with_candidates(3);
    let sample = engine.dataset().sample("dev_7").unwrap().clone();

    let narrower_first = engine.ask_candidates(&sample).await.unwrap();
    assert_eq!(narrower_first.vote.groups, [Some(0), Some(1), Some(1)]);
    assert_eq!(narrower_first.vote.chosen, 1);

    let pairs = engine.with_candidates(2);
    let wider_first = pairs.ask_candidates(&sample).await.unwrap();
    assert_eq!(wider_first.vote.groups, [Some(0), Some(0)]);
    assert_eq!(wider_first.vote.chosen, 0);

    let other_values = pairs.ask_candidates(&sample).await.unwrap();
    assert_eq!(other_values.vote.groups, [Some(0), Some(1)]);

    let other_rows = pairs.ask_candidates(&sample).await.unwrap();
    assert_eq!(other_rows.vote.groups, [Some(0), Some(1)]);
}

fn records(run_dir: &Path) -> Vec<Record> {
    fs::read_to_string(run_dir.join("results.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// (sample, candidate, voted, group) of each record.
fn votes(records: &[Record]) -> Vec<(&str, u32, Option<bool>, Option<u32>)> {
    records
        .iter()
        .map(|r| (r.sample_id.as_str(), r.candidate, r.voted, r.vote_group))
        .collect()
}

#[tokio::test]
async fn a_run_records_every_candidate_with_the_vote_and_n_in_its_manifest() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    let llm = ScriptedLlm::new([
        count("dog", "n"),
        count("cat", "n"),
        count("dog", "n"),
        "I am not sure.".to_string(),
    ]);
    let engine = engine(&mongo, &data, llm);
    let run_dir = tempfile::tempdir().unwrap();
    let samples = engine.dataset().samples().to_vec();

    let summary = bench::run(
        &engine,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!(summary.completed, 4);
    assert_eq!(
        votes(&records(run_dir.path())),
        [
            ("dev_7", 0, Some(true), Some(0)),
            ("dev_7", 1, Some(false), Some(1)),
            ("dev_8", 0, Some(true), Some(0)),
            ("dev_8", 1, Some(false), None),
        ]
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["config"]["candidates"], 2);

    // Every candidate is answered: a rerun asks nothing.
    let rerun = bench::run(
        &engine,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!((rerun.completed, rerun.skipped), (0, 2));
}

#[tokio::test]
async fn a_batch_asks_every_candidate_and_records_a_sample_only_once_all_its_candidates_answered() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    // The fourth request, the second candidate of dev_8, gets no answer.
    let llm = ScriptedLlm::new([count("dog", "n"), count("cat", "n"), count("dog", "n")]);
    let engine = engine(&mongo, &data, llm.clone());
    let run_dir = tempfile::tempdir().unwrap();
    let samples = engine.dataset().samples().to_vec();
    let options = Options {
        mode: Mode::Batch,
        ..Options::default()
    };

    let submitted = bench::run(&engine, run_dir.path(), &samples, &options, |_| {})
        .await
        .unwrap();
    assert!(submitted.pending_batch.is_some());
    llm.finish_batches();
    let collected = bench::run(&engine, run_dir.path(), &samples, &options, |_| {})
        .await
        .unwrap();

    assert_eq!(llm.batches()[0].len(), 4);
    assert!(collected.stopped.unwrap().contains("dev_8-1"));
    assert_eq!(
        votes(&records(run_dir.path())),
        [
            ("dev_7", 0, Some(true), Some(0)),
            ("dev_7", 1, Some(false), Some(1)),
        ]
    );

    let resubmitted = bench::run(&engine, run_dir.path(), &samples, &options, |_| {})
        .await
        .unwrap();
    assert!(resubmitted.pending_batch.is_some());
    assert_eq!(llm.batches()[1].len(), 2);
}

#[tokio::test]
async fn a_sample_a_kill_left_incomplete_is_answered_again_with_all_its_candidates() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    let llm = ScriptedLlm::new([
        count("cat", "n"),
        count("cat", "n"),
        count("dog", "n"),
        count("dog", "n"),
        count("dog", "n"),
        count("dog", "n"),
    ]);
    let engine = engine(&mongo, &data, llm);
    let run_dir = tempfile::tempdir().unwrap();
    let samples = engine.dataset().samples().to_vec();
    bench::run(
        &engine,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    // A kill after the first candidate of dev_8 was written.
    let results = run_dir.path().join("results.jsonl");
    let text = fs::read_to_string(&results).unwrap();
    let kept: Vec<&str> = text.lines().take(3).collect();
    fs::write(&results, kept.join("\n") + "\n").unwrap();

    let rerun = bench::run(
        &engine,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!((rerun.completed, rerun.skipped), (2, 1));
    let ids: Vec<_> = records(run_dir.path())
        .iter()
        .map(|r| (r.sample_id.clone(), r.candidate))
        .collect();
    assert_eq!(
        ids,
        [
            ("dev_7".to_string(), 0),
            ("dev_7".to_string(), 1),
            ("dev_8".to_string(), 0),
            ("dev_8".to_string(), 1),
        ]
    );
}

#[tokio::test]
async fn a_batch_too_large_for_the_api_is_split_between_samples() {
    let data = dataset_dir();
    let mongo = mongo_with(pets()).await;
    let dataset = Dataset::open(data.path()).unwrap();
    let probe = engine(&mongo, &data, ScriptedLlm::new(Vec::<String>::new()));
    let largest = dataset
        .samples()
        .iter()
        .map(|s| probe.request(s).unwrap().text_bytes())
        .max()
        .unwrap();
    // Room for one sample's two requests, not for both samples' four.
    let llm = ScriptedLlm::new([
        count("dog", "n"),
        count("dog", "n"),
        count("cat", "n"),
        count("cat", "n"),
    ])
    .with_batch_bytes(3 * largest);
    let engine = engine(&mongo, &data, llm.clone());
    let run_dir = tempfile::tempdir().unwrap();
    let samples = engine.dataset().samples().to_vec();
    let options = Options {
        mode: Mode::Batch,
        ..Options::default()
    };

    bench::run(&engine, run_dir.path(), &samples, &options, |_| {})
        .await
        .unwrap();
    assert_eq!(
        llm.batches().iter().map(Vec::len).collect::<Vec<_>>(),
        [2, 2]
    );
    llm.finish_batches();
    let collected = bench::run(&engine, run_dir.path(), &samples, &options, |_| {})
        .await
        .unwrap();

    assert_eq!(collected.stopped, None);
    assert_eq!(
        votes(&records(run_dir.path())),
        [
            ("dev_7", 0, Some(true), Some(0)),
            ("dev_7", 1, Some(false), Some(0)),
            ("dev_8", 0, Some(true), Some(0)),
            ("dev_8", 1, Some(false), Some(0)),
        ]
    );
}
