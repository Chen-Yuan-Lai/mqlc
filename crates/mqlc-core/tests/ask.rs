mod support;

use std::fs;
use std::path::Path;

use mongodb::bson::{DateTime, doc};
use mqlc_core::profile::{self, ProfileOptions};
use mqlc_core::testing::ScriptedLlm;
use mqlc_core::{AnswerError, Arm, AskError, Dataset, Effort, Engine, LlmRequest, Query, Thinking};
use support::{DB_ID, dataset_dir, mongo_with, mongo_with_collections, reply};

#[tokio::test]
async fn answers_a_question_with_collection_pipeline_and_rows() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![
        doc! { "name": "Tom", "species": "cat" },
        doc! { "name": "Rex", "species": "dog" },
        doc! { "name": "Kit", "species": "cat" },
    ])
    .await;
    let llm = ScriptedLlm::new([reply(
        "animals",
        r#"[{"$match": {"species": "cat"}}, {"$count": "count"}]"#,
    )]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();

    assert_eq!(
        answer.query,
        Some(Query {
            collection: "animals".to_string(),
            pipeline: vec![
                doc! { "$match": { "species": "cat" } },
                doc! { "$count": "count" }
            ],
        })
    );
    assert_eq!(answer.rows.unwrap(), vec![doc! { "count": 2 }]);
}

#[tokio::test]
async fn sends_the_official_prompt_with_schema_and_question_but_no_evidence() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let llm = ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    engine.ask(&sample).await.unwrap();

    let requests = engine.llm().requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(
        request.system,
        "# ROLE\nYou are an expert MongoDB engineer."
    );
    assert_eq!(request.temperature, Some(0.0));
    assert!(request.context.starts_with(
        "<MongoDB Schema Description>\n\nCollection: animals\n{\"field_name\": \"name\""
    ));
    assert!(request.user.starts_with(
        "<Natural Language Request>\nHow many cats are there?\n</Natural Language Request>"
    ));
    assert!(!request.user.contains("Evidence"));
}

#[tokio::test]
async fn adaptive_thinking_sends_its_effort_and_no_temperature() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let llm = ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_temperature(None)
    .with_thinking(Thinking::Adaptive)
    .with_effort(Some(Effort::Medium));

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    engine.ask(&sample).await.unwrap();

    let request = &engine.llm().requests()[0];
    assert_eq!(request.temperature, None);
    assert_eq!(request.thinking, Thinking::Adaptive);
    assert_eq!(request.effort, Some(Effort::Medium));
    assert_eq!(request.max_tokens, 4096 + 12_000);
    let settings = serde_json::to_value(engine.settings()).unwrap();
    assert_eq!(settings["temperature"], serde_json::Value::Null);
    assert_eq!(settings["thinking"], true);
    assert_eq!(settings["thinking_type"], "adaptive");
    assert_eq!(settings["effort"], "medium");
    assert_eq!(settings["max_tokens"], 4096 + 12_000);
}

#[tokio::test]
async fn disabled_thinking_is_sent_and_recorded_as_no_thinking() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let llm = ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_temperature(None)
    .with_thinking(Thinking::Disabled)
    .with_effort(Some(Effort::High));

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    engine.ask(&sample).await.unwrap();

    let request = &engine.llm().requests()[0];
    assert_eq!(request.thinking, Thinking::Disabled);
    assert_eq!(request.effort, Some(Effort::High));
    assert_eq!(request.max_tokens, 4096);
    let settings = serde_json::to_value(engine.settings()).unwrap();
    assert_eq!(settings["thinking"], false);
    assert_eq!(settings["thinking_type"], "disabled");
    assert_eq!(settings["effort"], "high");
}

#[tokio::test]
async fn sends_the_temperature_it_was_given() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let llm = ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_temperature(1.0);

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    engine.ask(&sample).await.unwrap();

    assert_eq!(engine.llm().requests()[0].temperature, Some(1.0));
    assert_eq!(engine.settings().temperature, Some(1.0));
}

#[tokio::test]
async fn accepts_python_literals_and_extended_json_dates() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![
        doc! { "name": "Tom", "species": "cat", "vaccinated": true, "born": DateTime::parse_rfc3339_str("2020-05-01T00:00:00Z").unwrap() },
        doc! { "name": "Kit", "species": "cat", "vaccinated": true, "born": DateTime::parse_rfc3339_str("2018-01-01T00:00:00Z").unwrap() },
        doc! { "name": "Rex", "species": "dog", "vaccinated": false, "born": DateTime::parse_rfc3339_str("2021-01-01T00:00:00Z").unwrap() },
    ])
    .await;
    let llm = ScriptedLlm::new([reply(
        "animals",
        r#"[
        # the pet's vaccination [status] and birth date
        {"$match": {"vaccinated": True, "chip": None, "born": {"$gte": {"$date": "2019-01-01T00:00:00Z"}}}},
        {"$match": {"name": {"$regex": "^T\w+$"}, "species": {"$regex": r"^c\w+"}}},
        {"$project": {"_id": 0, "name": 1},},
    ]"#,
    )]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let answer = engine.ask(&sample).await.unwrap();

    assert_eq!(answer.rows.unwrap(), vec![doc! { "name": "Tom" }]);
}

#[tokio::test]
async fn refuses_pipelines_that_write() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let llm = ScriptedLlm::new([
        reply("animals", r#"[{"$match": {}}, {"$out": "copied"}]"#),
        reply("animals", r#"[{"$merge": {"into": "merged"}}]"#),
    ]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let sample = engine.dataset().sample("dev_7").unwrap().clone();

    for stage in ["$out", "$merge"] {
        let err = engine.ask(&sample).await.unwrap().rows.unwrap_err();
        assert!(
            matches!(&err, AnswerError::WriteStage(s) if s == stage),
            "{err}"
        );
    }
    let collections = mongo
        .client
        .database(support::DB_ID)
        .list_collection_names()
        .await
        .unwrap();
    assert_eq!(collections, ["animals"]);
}

#[tokio::test]
async fn the_auto_mdl_says_how_many_values_of_a_reference_have_nothing_to_refer_to() {
    let data = dataset_dir();
    let mongo = mongo_with_collections([
        (
            "animals",
            vec![
                doc! { "ownerId": "o1" },
                doc! { "ownerId": "o2" },
                doc! { "ownerId": "o9" },
            ],
        ),
        ("owners", vec![doc! { "_id": "o1" }, doc! { "_id": "o2" }]),
    ])
    .await;
    let knowledge = tempfile::tempdir().unwrap();
    profile::profile(&mongo.client, DB_ID, &ProfileOptions::default())
        .await
        .unwrap()
        .save(&knowledge.path().join(DB_ID))
        .unwrap();
    let engine = Engine::new(
        ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_arm(Arm::OfficialAutoMdl {
        dir: knowledge.path().to_path_buf(),
    });

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    engine.ask(&sample).await.unwrap();

    let context = &engine.llm().requests()[0].context;
    let line = r#"{"field_name": "ownerId", "data_type": "String", "references": "owners._id", "references_matched": "2/3"}"#;
    assert!(context.contains(line), "{line} not in {context}");
    let instructions = context.split("Instructions:").nth(1).unwrap();
    assert!(
        instructions.contains("references_matched"),
        "{instructions}"
    );
}

#[tokio::test]
async fn the_auto_mdl_summarizes_fields_with_too_many_values_to_list() {
    let data = dataset_dir();
    let mongo = mongo_with(
        (1..=30)
            .map(|i| {
                let name = match i {
                    1..=5 => "Tom".to_string(),
                    6..=8 => "Kit".to_string(),
                    _ => format!("Pet {i}"),
                };
                doc! {
                    "_id": i, "name": name, "chip": format!("CH-{i:04}"), "weight": i * 2,
                    "born": DateTime::from_millis(i64::from(i) * 86_400_000),
                    "breed": if i <= 2 { format!("Breed {i} ") } else { format!("Breed {i}") },
                }
            })
            .collect(),
    )
    .await;
    let knowledge = tempfile::tempdir().unwrap();
    profile::profile(&mongo.client, DB_ID, &ProfileOptions::default())
        .await
        .unwrap()
        .save(&knowledge.path().join(DB_ID))
        .unwrap();
    let engine = Engine::new(
        ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_arm(Arm::OfficialAutoMdl {
        dir: knowledge.path().to_path_buf(),
    });

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    engine.ask(&sample).await.unwrap();

    let context = &engine.llm().requests()[0].context;
    for line in [
        r#"{"field_name": "name", "field_description": "Pet name", "data_type": "String", "required": true, "value_description": "", "common_values": ["Tom","Kit"]}"#,
        r#"{"field_name": "chip", "data_type": "String", "format": "[A-Z]{2}-\\d{4}"}"#,
        r#"{"field_name": "weight", "data_type": "Int32", "min": 2, "max": 60}"#,
        r#"{"field_name": "born", "data_type": "Date", "min": "1970-01-02T00:00:00Z", "max": "1970-01-31T00:00:00Z"}"#,
        r#"{"field_name": "breed", "data_type": "String", "format": "[A-Z]+[a-z]+ \\d+", "untrimmed": 2}"#,
    ] {
        assert!(context.contains(line), "{line} not in {context}");
    }
    let instructions = context.split("Instructions:").nth(1).unwrap();
    assert!(instructions.contains("untrimmed"), "{instructions}");
}

#[tokio::test]
async fn a_database_with_no_auto_mdl_is_an_error_not_an_answer() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let empty = tempfile::tempdir().unwrap();
    let engine = Engine::new(
        ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_arm(Arm::OfficialAutoMdl {
        dir: empty.path().to_path_buf(),
    });

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let err = engine.ask(&sample).await.unwrap_err();

    assert!(matches!(err, AskError::Knowledge(_)), "{err}");
    assert!(engine.llm().requests().is_empty());
}

/// The requests `official-auto-mdl-evidence` and `official-auto-mdl` send for
/// `dev_7`, the auto MDL profiled from the fixture's database.
async fn with_evidence_and_merged(data: &Path) -> (LlmRequest, LlmRequest) {
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let knowledge = tempfile::tempdir().unwrap();
    profile::profile(&mongo.client, DB_ID, &ProfileOptions::default())
        .await
        .unwrap()
        .save(&knowledge.path().join(DB_ID))
        .unwrap();
    let dir = knowledge.path().to_path_buf();
    let ask = |arm: Arm| {
        let engine = Engine::new(
            ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
            mongo.client.clone(),
            Dataset::open(data).unwrap(),
        )
        .with_arm(arm);
        async move {
            let sample = engine.dataset().sample("dev_7").unwrap().clone();
            engine.ask(&sample).await.unwrap();
            engine.llm().requests()[0].clone()
        }
    };
    (
        ask(Arm::OfficialAutoMdlEvidence { dir: dir.clone() }).await,
        ask(Arm::OfficialAutoMdl { dir }).await,
    )
}

#[tokio::test]
async fn the_auto_mdl_and_evidence_arm_adds_the_samples_evidence_to_the_merged_auto_mdl() {
    let data = dataset_dir();
    let (with_evidence, merged) = with_evidence_and_merged(data.path()).await;

    assert_eq!(with_evidence.context, merged.context);
    assert!(with_evidence.context.contains(r#""values": ["Tom"]"#));
    assert!(!merged.user.contains("Evidence"));
    assert!(with_evidence.user.ends_with(
        "</Natural Language Request>\n\n-----------------------------\n\n\
         <Evidence>\ncats refers to species = 'cat'\n</Evidence>"
    ));
}

#[tokio::test]
async fn the_auto_mdl_and_evidence_arm_sends_a_sample_without_evidence_the_merged_prompt_unchanged()
{
    let data = dataset_dir();
    let path = data.path().join("aptmqlbench_data.jsonl");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("cats refers to species = 'cat'", "")).unwrap();
    let (with_evidence, merged) = with_evidence_and_merged(data.path()).await;

    assert_eq!(with_evidence, merged);
}

#[tokio::test]
async fn the_official_and_auto_mdl_arm_merges_the_auto_mdl_into_each_official_field_line() {
    let context = &merged_context(
        &[
            r#"{"field_name": "name", "field_description": "Pet name", "data_type": "String", "required": true, "value_description": ""}"#,
            r#"{"field_name": "species", "field_description": "Kind of animal", "data_type": "String", "required": true, "value_description": "cat, dog"}"#,
            r#"{"field_name": "visits", "field_description": "Vet visits", "data_type": "Array", "required": false, "value_description": ""}"#,
        ],
        vec![
            doc! { "name": "Tom", "species": "cat", "visits": [{ "vet": "V1" }] },
            doc! { "name": "Rex", "species": "dog" },
        ],
    )
    .await;
    // Official fields first, in the official order, each with what the
    // profile adds; then the fields only the profile saw.
    let expected_start = concat!(
        "<MongoDB Schema Description>\n\n",
        "Collection: animals\n",
        r#"{"field_name": "name", "field_description": "Pet name", "data_type": "String", "required": true, "value_description": "", "values": ["Tom","Rex"]}"#,
        "\n",
        r#"{"field_name": "species", "field_description": "Kind of animal", "data_type": "String", "required": true, "value_description": "cat, dog", "values": ["cat","dog"]}"#,
        "\n",
        r#"{"field_name": "visits", "field_description": "Vet visits", "data_type": "Array", "required": false, "value_description": "", "observed_type": "Array<Document>", "present": "50%"}"#,
        "\n",
        r#"{"field_name": "_id", "data_type": "ObjectId"}"#,
        "\n",
        r#"{"field_name": "visits.vet", "data_type": "String", "in_array": "visits", "values": ["V1"]}"#,
        "\n\nInstructions:\n- field_name is",
    );
    assert!(context.starts_with(expected_start), "{context}");
    assert!(
        context.contains("\n- In a field with a field_description, data_type is the official"),
        "{context}"
    );
    assert_eq!(context.matches("Collection: animals").count(), 1);
}

#[tokio::test]
async fn an_official_field_named_with_its_collection_is_merged_with_the_same_path() {
    let context = merged_context(
        &[
            r#"{"field_name": "animals._id", "field_description": "Id", "data_type": "ObjectId", "required": true, "value_description": ""}"#,
            r#"{"field_name": "animals.name", "field_description": "Pet name", "data_type": "String", "required": true, "value_description": ""}"#,
        ],
        vec![doc! { "name": "Tom" }, doc! { "name": "Rex" }],
    )
    .await;

    let expected = concat!(
        "Collection: animals\n",
        r#"{"field_name": "animals._id", "field_description": "Id", "data_type": "ObjectId", "required": true, "value_description": ""}"#,
        "\n",
        r#"{"field_name": "animals.name", "field_description": "Pet name", "data_type": "String", "required": true, "value_description": "", "values": ["Tom","Rex"]}"#,
        "\n\nInstructions:",
    );
    assert!(context.contains(expected), "{context}");
}

#[tokio::test]
async fn an_observed_type_is_added_only_where_the_data_adds_to_the_official_type() {
    let context = merged_context(
        &[
            r#"{"field_name": "age", "field_description": "Age", "data_type": "Number", "required": true, "value_description": ""}"#,
            r#"{"field_name": "chip", "field_description": "Chip", "data_type": "Null, String", "required": true, "value_description": ""}"#,
            r#"{"field_name": "owner", "field_description": "Owner", "data_type": "String", "required": true, "value_description": ""}"#,
            r#"{"field_name": "tag", "field_description": "Tag", "data_type": "Number", "required": true, "value_description": ""}"#,
        ],
        vec![
            doc! { "age": 3, "chip": "c1", "owner": "Ann", "tag": "t1" },
            doc! { "age": 4, "chip": null, "owner": null, "tag": "t2" },
        ],
    )
    .await;

    let expected = concat!(
        r#"{"field_name": "age", "field_description": "Age", "data_type": "Number", "required": true, "value_description": "", "values": [3,4]}"#,
        "\n",
        r#"{"field_name": "chip", "field_description": "Chip", "data_type": "Null, String", "required": true, "value_description": "", "values": ["c1",null]}"#,
        "\n",
        r#"{"field_name": "owner", "field_description": "Owner", "data_type": "String", "required": true, "value_description": "", "observed_type": "String | Null", "values": ["Ann",null]}"#,
        "\n",
        r#"{"field_name": "tag", "field_description": "Tag", "data_type": "Number", "required": true, "value_description": "", "observed_type": "String", "values": ["t1","t2"]}"#,
    );
    assert!(context.contains(expected), "{context}");
}

/// The prompt `Arm::OfficialAutoMdl` sends for the fixture's database with
/// `official` as its description and holding `docs`.
async fn merged_context(official: &[&str], docs: Vec<mongodb::bson::Document>) -> String {
    let data = dataset_dir();
    fs::write(
        data.path()
            .join("databases/dev/pets/collections_description/animals.jsonl"),
        official.join("\n") + "\n",
    )
    .unwrap();
    let mongo = mongo_with(docs).await;
    let knowledge = tempfile::tempdir().unwrap();
    profile::profile(&mongo.client, DB_ID, &ProfileOptions::default())
        .await
        .unwrap()
        .save(&knowledge.path().join(DB_ID))
        .unwrap();
    let engine = Engine::new(
        ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_arm(Arm::OfficialAutoMdl {
        dir: knowledge.path().to_path_buf(),
    });
    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    engine.ask(&sample).await.unwrap();
    assert_eq!(engine.arm().name(), "official-auto-mdl");
    engine.llm().requests()[0].context.clone()
}

/// Profiles the fixture database into `knowledge/<DB_ID>/` and applies
/// `edit` to its `mdl.json` and `instructions.json`.
async fn profile_and_edit(
    mongo: &support::Mongo,
    knowledge: &Path,
    edit: impl FnOnce(&mut serde_json::Value, &mut serde_json::Value),
) {
    let dir = knowledge.join(DB_ID);
    profile::profile(&mongo.client, DB_ID, &ProfileOptions::default())
        .await
        .unwrap()
        .save(&dir)
        .unwrap();
    let read = |file: &str| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(dir.join(file)).unwrap()).unwrap()
    };
    let (mut mdl, mut instructions) = (read("mdl.json"), read("instructions.json"));
    edit(&mut mdl, &mut instructions);
    fs::write(dir.join("mdl.json"), mdl.to_string()).unwrap();
    fs::write(dir.join("instructions.json"), instructions.to_string()).unwrap();
}

#[tokio::test]
async fn an_mdl_key_that_mqlc_would_not_send_is_an_error_not_silently_dropped() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let knowledge = tempfile::tempdir().unwrap();
    profile_and_edit(&mongo, knowledge.path(), |mdl, _| {
        mdl["models"][0]["columns"][1]["expresion"] = "misspelt".into();
    })
    .await;
    let engine = Engine::new(
        ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_arm(Arm::OfficialAutoMdl {
        dir: knowledge.path().to_path_buf(),
    });

    let sample = engine.dataset().sample("dev_7").unwrap().clone();
    let err = engine.ask(&sample).await.unwrap_err();

    assert!(err.to_string().contains("expresion"), "{err}");
    assert!(engine.llm().requests().is_empty());
}
