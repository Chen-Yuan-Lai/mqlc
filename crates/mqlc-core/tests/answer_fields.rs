//! Answer fields: the model lists which output fields answer the question,
//! and the query handed to the user returns only those (#26, ADR 0016).

mod support;

use std::fs;

use mongodb::bson::doc;
use mqlc_core::bench::{self, Options, Record};
use mqlc_core::testing::ScriptedLlm;
use mqlc_core::{Dataset, Engine, Query, Repair, RepairKind, Rules};
use support::{dataset_dir, mongo_with, reply};

fn cats() -> Vec<mongodb::bson::Document> {
    vec![
        doc! { "name": "Tom", "species": "cat", "age": 3 },
        doc! { "name": "Rex", "species": "dog", "age": 7 },
        doc! { "name": "Kit", "species": "cat", "age": 5 },
    ]
}

/// A reply in the official shape with an `ANSWER_FIELDS` line after the
/// pipeline.
fn reply_with_fields(pipeline: &str, fields: &str) -> String {
    format!(
        "```python\nfrom pymongo import MongoClient\n\nCOLLECTION = \"animals\"\nAGGREGATION_PIPELINE = {pipeline}\nANSWER_FIELDS = {fields}\n```"
    )
}

const NAMES_AND_AGES: &str =
    r#"[{"$match": {"species": "cat"}}, {"$project": {"_id": 0, "name": 1, "age": 1}}]"#;

#[tokio::test]
async fn the_delivered_query_projects_the_answer_fields_and_the_candidate_stays_wide() {
    let data = dataset_dir();
    let mongo = mongo_with(cats()).await;
    let llm = ScriptedLlm::new([reply_with_fields(NAMES_AND_AGES, r#"["name"]"#)]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_answer_fields(true);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();

    let wide = vec![
        doc! { "$match": { "species": "cat" } },
        doc! { "$project": { "_id": 0, "name": 1, "age": 1 } },
    ];
    assert_eq!(answer.query.as_ref().unwrap().pipeline, wide);
    assert_eq!(
        answer.rows.as_ref().unwrap(),
        &vec![
            doc! { "name": "Tom", "age": 3 },
            doc! { "name": "Kit", "age": 5 }
        ]
    );
    assert_eq!(answer.answer_fields, Some(vec!["name".to_string()]));
    let mut delivered = wide.clone();
    delivered.push(doc! { "$project": { "_id": 0, "name": 1 } });
    assert_eq!(
        answer.delivered_query(),
        Some(Query {
            collection: "animals".to_string(),
            pipeline: delivered,
        })
    );
    assert_eq!(
        answer.delivered_rows().as_ref().unwrap(),
        &vec![doc! { "name": "Tom" }, doc! { "name": "Kit" }]
    );
}

#[tokio::test]
async fn the_answer_fields_prompt_follows_the_rules_and_is_recorded() {
    let data = dataset_dir();
    let mongo = mongo_with(cats()).await;
    let llm = ScriptedLlm::new([reply_with_fields(NAMES_AND_AGES, r#"["name"]"#)]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_rules(Some(Rules::General))
    .with_answer_fields(true);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    engine.ask(&sample).await.unwrap();

    let system = &engine.llm().requests()[0].system;
    let rules = system.find("# ANSWERING CONVENTIONS\n").unwrap();
    let fields = system
        .find("\n\n# ANSWER FIELDS\n\nAfter AGGREGATION_PIPELINE")
        .unwrap();
    assert!(rules < fields, "{system}");
    assert!(
        system.ends_with("only the fields in ANSWER_FIELDS are returned to the user."),
        "{system}"
    );
    let settings = serde_json::to_value(engine.settings()).unwrap();
    assert_eq!(settings["answer_fields"], true);
}

#[tokio::test]
async fn without_answer_fields_the_prompt_and_manifest_do_not_mention_them() {
    let data = dataset_dir();
    let mongo = mongo_with(cats()).await;
    let llm = ScriptedLlm::new([reply_with_fields(NAMES_AND_AGES, r#"["name"]"#)]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();

    assert!(!engine.llm().requests()[0].system.contains("ANSWER_FIELDS"));
    let settings = serde_json::to_value(engine.settings()).unwrap();
    assert!(settings.get("answer_fields").is_none());
    // A list the prompt did not ask for changes nothing.
    assert_eq!(answer.answer_fields, None);
    assert_eq!(answer.delivered_query(), answer.query);
}

#[tokio::test]
async fn a_reply_that_lists_no_answer_fields_delivers_every_output_field() {
    let data = dataset_dir();
    let mongo = mongo_with(cats()).await;
    let llm = ScriptedLlm::new([reply("animals", NAMES_AND_AGES)]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_answer_fields(true);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();

    assert_eq!(answer.answer_fields, None);
    assert_eq!(answer.delivered_query(), answer.query);
    assert!(answer.answer_rows.is_none());
    assert_eq!(
        answer.delivered_rows().as_ref().unwrap(),
        &vec![
            doc! { "name": "Tom", "age": 3 },
            doc! { "name": "Kit", "age": 5 }
        ]
    );
}

#[tokio::test]
async fn answer_fields_are_read_as_leniently_as_the_pipeline() {
    let data = dataset_dir();
    let mongo = mongo_with(cats()).await;
    // Single quotes, a `$`, a repeat, a comment and a trailing comma.
    let llm = ScriptedLlm::new([reply_with_fields(
        r#"[{"$match": {"species": "cat"}}, {"$group": {"_id": "$name", "age": {"$max": "$age"}}}]"#,
        "['$_id', 'age', '_id',  # the name\n]",
    )]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_answer_fields(true);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();

    assert_eq!(
        answer.answer_fields,
        Some(vec!["_id".to_string(), "age".to_string()])
    );
    // `_id` is an answer field here, so it stays.
    assert_eq!(
        answer.delivered_query().unwrap().pipeline.last(),
        Some(&doc! { "$project": { "_id": 1, "age": 1 } })
    );
}

#[tokio::test]
async fn an_answer_field_missing_from_the_output_is_a_static_check_error_fed_back() {
    let data = dataset_dir();
    let mongo = mongo_with(cats()).await;
    let count = r#"[{"$group": {"_id": "$species", "n": {"$sum": 1}}}]"#;
    let llm = ScriptedLlm::new([
        reply_with_fields(count, r#"["species", "n"]"#),
        reply_with_fields(count, r#"["_id", "n"]"#),
    ]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_repair(Repair::StaticCheck)
    .with_answer_fields(true);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();

    assert_eq!(answer.repairs.len(), 1);
    assert_eq!(answer.repairs[0].kind, RepairKind::StaticCheck);
    let problems = &answer.repairs[0].problems;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].kind, "unknown_answer_field");
    assert_eq!(
        problems[0].message,
        "ANSWER_FIELDS lists `species`, but `species` does not exist in the documents after stage 1 ($group)"
    );
    assert!(
        engine.llm().requests()[1].turns[0]
            .feedback
            .contains("- ANSWER_FIELDS lists `species`")
    );
    assert_eq!(
        answer.answer_fields,
        Some(vec!["_id".to_string(), "n".to_string()])
    );
    assert!(answer.check_problems.is_empty());
}

#[tokio::test]
async fn answer_fields_are_not_checked_where_the_output_is_unknown() {
    let data = dataset_dir();
    let mongo = mongo_with(cats()).await;
    // `$sample` is a stage the IR does not read.
    let llm = ScriptedLlm::new([reply_with_fields(
        r#"[{"$sample": {"size": 1}}]"#,
        r#"["anything"]"#,
    )]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_repair(Repair::StaticCheck)
    .with_answer_fields(true);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();

    assert!(answer.repairs.is_empty(), "{:?}", answer.repairs);
    assert_eq!(answer.delivered_rows().as_ref().unwrap(), &vec![doc! {}]);
}

#[tokio::test]
async fn a_run_records_both_outputs_and_the_setting() {
    let data = dataset_dir();
    let mongo = mongo_with(cats()).await;
    let llm = ScriptedLlm::new([
        reply_with_fields(NAMES_AND_AGES, r#"["name"]"#),
        reply("animals", NAMES_AND_AGES),
    ]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_answer_fields(true);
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

    let records: Vec<Record> = fs::read_to_string(run_dir.path().join("results.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let listed = &records[0];
    assert_eq!(
        listed.pipeline,
        Some(serde_json::json!([
            {"$match": {"species": "cat"}},
            {"$project": {"_id": {"$numberInt": "0"}, "name": {"$numberInt": "1"}, "age": {"$numberInt": "1"}}}
        ]))
    );
    assert_eq!(listed.row_count, Some(2));
    assert_eq!(listed.answer_fields, Some(vec!["name".to_string()]));
    assert_eq!(
        listed.answer_pipeline,
        Some(serde_json::json!([
            {"$match": {"species": "cat"}},
            {"$project": {"_id": {"$numberInt": "0"}, "name": {"$numberInt": "1"}, "age": {"$numberInt": "1"}}},
            {"$project": {"_id": {"$numberInt": "0"}, "name": {"$numberInt": "1"}}}
        ]))
    );
    assert_eq!(listed.answer_row_count, Some(2));
    // Listing none, every output field answers: one output, recorded once.
    let unlisted = &records[1];
    assert_eq!(unlisted.answer_fields, None);
    assert_eq!(unlisted.answer_pipeline, None);
    let line = fs::read_to_string(run_dir.path().join("results.jsonl")).unwrap();
    assert!(!line.lines().nth(1).unwrap().contains("answer_"));

    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["config"]["answer_fields"], true);
}

#[tokio::test]
async fn an_answer_field_naming_an_array_position_is_fed_back() {
    let data = dataset_dir();
    let mongo = mongo_with(cats()).await;
    let names = r#"[{"$group": {"_id": null, "names": {"$push": "$name"}}}]"#;
    let llm = ScriptedLlm::new([
        reply_with_fields(names, r#"["names.0"]"#),
        reply_with_fields(names, r#"["names"]"#),
    ]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_repair(Repair::StaticCheck)
    .with_answer_fields(true);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();

    assert_eq!(answer.repairs.len(), 1, "{:?}", answer.repairs);
    assert_eq!(
        answer.repairs[0].problems[0].message,
        "ANSWER_FIELDS lists `names.0`, but `$project` cannot pick an array element by its position"
    );
}
