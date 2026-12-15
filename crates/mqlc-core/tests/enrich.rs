mod support;

use mongodb::bson::{doc, oid::ObjectId};
use mqlc_core::enrich::{self, EnrichError, EnrichOptions, EnrichedMdl};
use mqlc_core::mdl::MdlProject;
use mqlc_core::profile::{self, ProfileOptions};
use mqlc_core::testing::{Scripted, ScriptedLlm};
use mqlc_core::{LlmClient, Usage};
use support::{DB_ID, mongo_with_collections};

/// The WrenAI MDL JSON schema (Canner/wren-engine, mcp-server/mdl.schema.json).
const WREN_MDL_SCHEMA: &str = include_str!("fixtures/wren-mdl.schema.json");

fn animals() -> Vec<mongodb::bson::Document> {
    vec![
        doc! { "_id": 3, "name": "Kit", "sex": "F", "neutered": 0 },
        doc! { "_id": 1, "name": "Tom", "sex": "M", "neutered": 1,
        "tags": ["a", "b", "c", "d", "e"] },
        doc! { "_id": 2, "name": "Rex", "sex": "M", "neutered": 1,
        "note": "x".repeat(150) },
        doc! { "_id": 4, "name": "Zed", "sex": "F", "neutered": 0 },
    ]
}

const INSTRUCTIONS: &str = r#"Here they are:
```json
["animals.sex is \"M\" for male and \"F\" for female.", "animals.neutered is 1 for yes and 0 for no."]
```"#;

async fn auto_mdl(mongo: &support::Mongo, exclude: &[&str]) -> MdlProject {
    let options = ProfileOptions {
        exclude: exclude.iter().map(|e| e.to_string()).collect(),
        ..ProfileOptions::default()
    };
    profile::profile(&mongo.client, DB_ID, &options)
        .await
        .unwrap()
}

fn haiku() -> ScriptedLlm {
    ScriptedLlm::new([INSTRUCTIONS])
        .with_model("claude-haiku-5-5")
        .with_usage(Usage {
            input_tokens: 10_000,
            output_tokens: 2_000,
            ..Usage::default()
        })
}

#[tokio::test]
async fn the_llm_reads_the_auto_mdl_and_the_first_documents_and_its_instructions_follow_the_profilers()
 {
    let mongo = mongo_with_collections([
        ("animals", animals()),
        (
            "shelters",
            vec![doc! { "_id": ObjectId::new(), "city": "Oslo" }],
        ),
    ])
    .await;
    let auto = auto_mdl(&mongo, &[]).await;
    let llm = haiku();
    let options = EnrichOptions {
        documents: 2,
        ..EnrichOptions::default()
    };

    let enriched = enrich::enrich(&llm, &mongo.client, &auto, &options)
        .await
        .unwrap();

    let request = &llm.requests()[0];
    // Everything the profile says, value domains included.
    assert!(
        request.context.contains(&auto.render()),
        "{}",
        request.context
    );
    // The first documents in `_id` order, arrays and long strings cut short.
    let documents = &request.context[request.context.find("Documents").unwrap()..];
    for expected in [
        "Collection: animals",
        r#"{"_id":1,"name":"Tom","sex":"M","neutered":1,"tags":["a","b","c"]}"#,
        &format!(r#""note":"{}""#, "x".repeat(100)),
        "Collection: shelters",
        r#""city":"Oslo""#,
    ] {
        assert!(
            documents.contains(expected),
            "{expected} not in {documents}"
        );
    }
    assert!(!documents.contains("Kit"), "{documents}");
    // The auto MDL with the model's instructions after the profiler's.
    assert_eq!(enriched.project.mdl, auto.mdl);
    let instructions: Vec<_> = enriched
        .project
        .instructions
        .iter()
        .map(|i| i.instruction.as_str())
        .collect();
    let added = [
        "animals.sex is \"M\" for male and \"F\" for female.",
        "animals.neutered is 1 for yes and 0 for no.",
    ];
    let profilers: Vec<_> = auto
        .instructions
        .iter()
        .map(|i| i.instruction.as_str())
        .collect();
    assert_eq!(instructions, [profilers.as_slice(), &added].concat());
    // Where the added instructions came from, and what they cost.
    let source = &enriched.enrichment;
    assert_eq!(source.model, "claude-haiku-5-5");
    assert_eq!(source.instructions, added);
    assert_eq!(source.documents, 2);
    assert_eq!(source.usage.output_tokens, 2_000);
    // 10k in at $0.10/M, 2k out at $0.50/M.
    assert!((source.cost_usd.unwrap() - 0.002).abs() < 1e-9);
    assert!(source.auto_mdl.starts_with("sha256:"));
    assert_eq!(llm.model(), source.model);
}

#[tokio::test]
async fn an_enriched_mdl_is_valid_wren_mdl_and_reloads_unchanged() {
    let mongo = mongo_with_collections([("animals", animals())]).await;
    let auto = auto_mdl(&mongo, &[]).await;
    let enriched = enrich::enrich(&haiku(), &mongo.client, &auto, &EnrichOptions::default())
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();

    enriched.save(dir.path()).unwrap();

    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("mdl.json")).unwrap())
            .unwrap();
    let schema: serde_json::Value = serde_json::from_str(WREN_MDL_SCHEMA).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<_> = validator
        .iter_errors(&written)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:#?}");
    assert_eq!(MdlProject::load(dir.path()).unwrap(), enriched.project);
    assert_eq!(EnrichedMdl::load(dir.path()).unwrap(), enriched);
}

#[tokio::test]
async fn excluded_fields_are_never_shown_to_the_llm() {
    let mongo = mongo_with_collections([("animals", animals())]).await;
    let auto = auto_mdl(&mongo, &["animals.name"]).await;
    let llm = haiku();

    enrich::enrich(&llm, &mongo.client, &auto, &EnrichOptions::default())
        .await
        .unwrap();

    let context = &llm.requests()[0].context;
    for name in ["Kit", "Tom", "Rex"] {
        assert!(!context.contains(name), "{name} in {context}");
    }
}

#[tokio::test]
async fn a_reply_without_a_list_of_instructions_or_cut_off_saves_nothing() {
    let mongo = mongo_with_collections([("animals", animals())]).await;
    let auto = auto_mdl(&mongo, &[]).await;

    for reply in [
        Scripted::Text("animals.sex is M or F.".into()),
        Scripted::Text(r#"[{"instruction": "not a string"}]"#.into()),
        Scripted::Truncated(r#"["animals.sex is"#.into()),
    ] {
        let llm = ScriptedLlm::new([reply]);
        let err = enrich::enrich(&llm, &mongo.client, &auto, &EnrichOptions::default())
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                EnrichError::Reply { .. } | EnrichError::Truncated { .. }
            ),
            "{err}"
        );
    }
}
