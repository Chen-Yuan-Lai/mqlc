//! `bench::revote`: the vote of a finished run taken again with the current
//! grouping, by running each candidate's delivered pipeline again, into a new
//! run directory, without calling an LLM.

mod support;

use std::fs;
use std::path::Path;

use mongodb::bson::{Document, doc};
use mqlc_core::bench::{self, Options, Record, ReplayLlm};
use mqlc_core::testing::ScriptedLlm;
use mqlc_core::{Dataset, Engine, Usage};
use support::{DB_ID, dataset_dir, mongo_with, reply};

fn records(run_dir: &Path) -> Vec<Record> {
    fs::read_to_string(run_dir.join("results.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn write_records(run_dir: &Path, records: &[Record]) {
    let lines: Vec<String> = records
        .iter()
        .map(|r| serde_json::to_string(r).unwrap())
        .collect();
    fs::write(run_dir.join("results.jsonl"), lines.join("\n") + "\n").unwrap();
}

/// (sample, candidate, voted, group) of each record.
fn votes(records: &[Record]) -> Vec<(&str, u32, Option<bool>, Option<u32>)> {
    records
        .iter()
        .map(|r| (r.sample_id.as_str(), r.candidate, r.voted, r.vote_group))
        .collect()
}

fn without_votes(records: &[Record]) -> Vec<Record> {
    records
        .iter()
        .map(|r| Record {
            voted: None,
            vote_group: None,
            ..r.clone()
        })
        .collect()
}

fn files(dir: &Path) -> Vec<(String, String)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let path = e.unwrap().path();
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read_to_string(&path).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn a_revote_groups_the_rerun_delivered_rows_again_and_changes_only_the_vote_in_a_new_run() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![
        doc! { "name": "Tom", "species": "cat", "age": 3 },
        doc! { "name": "Rex", "species": "dog", "age": 7 },
        doc! { "name": "Kit", "species": "cat", "age": 5 },
    ])
    .await;
    let source = tempfile::tempdir().unwrap();
    let recorded = Engine::new(
        ScriptedLlm::new([
            reply(
                "animals",
                r#"[{"$match": {"species": "dog"}}, {"$count": "n"}]"#,
            ),
            reply(
                "animals",
                r#"[{"$match": {"species": "cat"}}, {"$project": {"_id": 0, "name": 1}}]"#,
            ),
            reply(
                "animals",
                r#"[{"$match": {"species": "cat"}}, {"$project": {"_id": 0, "name": 1, "age": 1}}]"#,
            ),
            "I am not sure.".to_string(),
            reply(
                "animals",
                r#"[{"$match": {"species": "dog"}}, {"$count": "n"}]"#,
            ),
            reply(
                "animals",
                r#"[{"$project": {"_id": 0, "x": {"$divide": [1, "$age"]}}}]"#,
            ),
        ]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_candidates(3);
    let samples = recorded.dataset().samples().to_vec();
    bench::run(
        &recorded,
        source.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    // The vote as equal columns took it: three groups of one in dev_7.
    let mut written = records(source.path());
    for (record, (voted, group)) in written.iter_mut().zip([(true, 0), (false, 1), (false, 2)]) {
        record.voted = Some(voted);
        record.vote_group = Some(group);
    }
    write_records(source.path(), &written);
    fs::write(source.path().join("scores.jsonl"), "{}\n").unwrap();
    let before = files(source.path());
    // dev_8's last candidate now fails: no age divides by zero.
    mongo
        .client
        .database(DB_ID)
        .collection::<Document>("animals")
        .insert_one(doc! { "name": "Zed", "species": "fish", "age": 0 })
        .await
        .unwrap();

    let out = tempfile::tempdir().unwrap();
    let revoting = Engine::new(
        ReplayLlm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let report = bench::revote(&revoting, source.path(), &out.path().join("g1"))
        .await
        .unwrap();

    let revoted = records(&out.path().join("g1"));
    assert_eq!(
        votes(&revoted),
        [
            ("dev_7", 0, Some(false), Some(0)),
            ("dev_7", 1, Some(true), Some(1)),
            ("dev_7", 2, Some(false), Some(1)),
            ("dev_8", 0, Some(false), None),
            ("dev_8", 1, Some(true), Some(0)),
            ("dev_8", 2, Some(false), None),
        ]
    );
    assert_eq!(without_votes(&revoted), without_votes(&written));
    assert_eq!(files(source.path()), before);
    let manifest = |dir: &Path| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap()
    };
    let new = manifest(&out.path().join("g1"));
    let old = manifest(source.path());
    assert_eq!(new["config"], old["config"]);
    assert_eq!(new["invocations"], old["invocations"]);
    assert_eq!(
        new["revote"],
        serde_json::json!({
            "from": source.path().display().to_string(),
            "grouping": "column_subset",
        })
    );
    assert_eq!(
        files(&out.path().join("g1"))
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        ["manifest.json", "results.jsonl"]
    );
    assert_eq!(
        (report.samples, report.changed, report.failed_now),
        (2, 1, 1)
    );
}

#[tokio::test]
async fn a_run_of_one_candidate_or_into_a_run_directory_in_use_is_not_revoted() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let source = tempfile::tempdir().unwrap();
    let recorded = Engine::new(
        ScriptedLlm::new([
            reply("animals", r#"[{"$count": "n"}]"#),
            reply("animals", r#"[{"$count": "n"}]"#),
        ]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let samples = recorded.dataset().samples().to_vec();
    bench::run(
        &recorded,
        source.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    let revoting = Engine::new(
        ReplayLlm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let out = tempfile::tempdir().unwrap();

    let one_candidate = bench::revote(&revoting, source.path(), &out.path().join("g1")).await;
    let in_use = bench::revote(&revoting, source.path(), source.path()).await;

    assert!(
        matches!(one_candidate, Err(bench::BenchError::NoVote { .. })),
        "{one_candidate:?}"
    );
    assert!(
        matches!(in_use, Err(bench::BenchError::RunExists { .. })),
        "{in_use:?}"
    );
    assert!(!out.path().join("g1").exists());
}

#[tokio::test]
async fn a_revoted_run_does_not_count_its_source_s_cost_again_toward_the_spend_limit() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let runs = tempfile::tempdir().unwrap();
    // $50 a call on Haiku 4.5 ($1/M input).
    let api = ScriptedLlm::new(std::iter::repeat_n(
        reply("animals", r#"[{"$count": "n"}]"#),
        4,
    ))
    .with_model("claude-haiku-4-5")
    .with_usage(Usage {
        input_tokens: 50_000_000,
        ..Usage::default()
    });
    let engine = Engine::new(
        api.clone(),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_candidates(2);
    let samples = engine.dataset().samples().to_vec();
    // The source spent $100.
    bench::run(
        &engine,
        &runs.path().join("source"),
        &samples[..1],
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    let revoting = Engine::new(
        ReplayLlm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    bench::revote(
        &revoting,
        &runs.path().join("source"),
        &runs.path().join("revoted"),
    )
    .await
    .unwrap();

    // $100 spent is under the limit; $200 would not be.
    let next = bench::run(
        &engine,
        &runs.path().join("next"),
        &samples[1..],
        &Options {
            spend_limit_usd: Some(150.0),
            ..Options::default()
        },
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!((next.completed, next.stopped), (2, None));
}
