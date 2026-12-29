mod support;

use std::fs;
use std::path::Path;

use mongodb::bson::doc;
use mqlc_core::bench::{self, Mode, Options, Progress, Record};
use mqlc_core::profile::{self, ProfileOptions};
use mqlc_core::testing::{Scripted, ScriptedLlm};
use mqlc_core::{Arm, Dataset, Engine, Repair, Usage};
use support::{DB_ID, dataset_dir, mongo_with, reply};

fn records(run_dir: &Path) -> Vec<Record> {
    fs::read_to_string(run_dir.join("results.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn records_every_sample_including_ones_whose_reply_cannot_be_parsed() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![
        doc! { "name": "Tom", "species": "cat" },
        doc! { "name": "Rex", "species": "dog" },
    ])
    .await;
    let llm = ScriptedLlm::new([
        reply(
            "animals",
            r#"[{"$match": {"species": "cat"}}, {"$count": "n"}]"#,
        ),
        "I am not sure.".to_string(),
    ]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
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

    assert_eq!(summary.completed, 2);
    assert!(summary.stopped.is_none());
    let records = records(run_dir.path());
    let ids: Vec<_> = records.iter().map(|r| r.sample_id.as_str()).collect();
    assert_eq!(ids, ["dev_7", "dev_8"]);
    let cats = &records[0];
    assert_eq!(
        (cats.arm.as_str(), cats.model.as_str(), cats.candidate),
        ("official", "scripted", 0)
    );
    assert_eq!(cats.collection.as_deref(), Some("animals"));
    assert_eq!(
        cats.pipeline,
        Some(serde_json::json!([{"$match": {"species": "cat"}}, {"$count": "n"}]))
    );
    assert_eq!(cats.row_count, Some(1));
    assert!(cats.error.is_none());
    let unparsed = &records[1];
    assert_eq!(unparsed.error.as_ref().unwrap().kind, "parse");
    assert_eq!(unparsed.reply, "I am not sure.");
    assert!(unparsed.pipeline.is_none());
}

#[tokio::test]
async fn a_rerun_after_an_interruption_only_answers_the_missing_samples() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let run_dir = tempfile::tempdir().unwrap();
    let cats = reply("animals", r#"[{"$match": {"species": "cat"}}]"#);
    let dogs = reply("animals", r#"[{"$match": {"species": "dog"}}]"#);

    // The LLM fails on the second sample, as when a usage limit is hit.
    let first = Engine::new(
        ScriptedLlm::new([cats]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let samples = first.dataset().samples().to_vec();
    let summary = bench::run(
        &first,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(summary.completed, 1);
    assert!(summary.stopped.is_some());

    // A kill in the middle of a write leaves half a line behind.
    let results = run_dir.path().join("results.jsonl");
    let mut text = fs::read_to_string(&results).unwrap();
    text.push_str(r#"{"arm":"official","model":"scr"#);
    fs::write(&results, text).unwrap();

    let second = Engine::new(
        ScriptedLlm::new([dogs]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let summary = bench::run(
        &second,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!((summary.completed, summary.skipped), (1, 1));
    assert!(summary.stopped.is_none());
    let asked: Vec<_> = second
        .llm()
        .requests()
        .iter()
        .map(|r| r.user.contains("dogs"))
        .collect();
    assert_eq!(asked, [true]);
    let ids: Vec<_> = records(run_dir.path())
        .into_iter()
        .map(|r| r.sample_id)
        .collect();
    assert_eq!(ids, ["dev_7", "dev_8"]);
}

#[tokio::test]
async fn haiku_5_5_costs_more_per_token_once_a_prompt_is_over_100k_tokens() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let cost_with = async |cache_read_input_tokens| {
        let run_dir = tempfile::tempdir().unwrap();
        let llm = ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)])
            .with_model("claude-haiku-5-5")
            .with_usage(Usage {
                input_tokens: 1000,
                output_tokens: 100,
                cache_read_input_tokens,
                cache_creation_input_tokens: 0,
            });
        let engine = Engine::new(
            llm,
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        );
        let samples = vec![engine.dataset().samples()[0].clone()];
        bench::run(
            &engine,
            run_dir.path(),
            &samples,
            &Options::default(),
            |_| {},
        )
        .await
        .unwrap()
        .cost_usd
    };

    // Up to 100K prompt tokens: $0.10/M input, $0.50/M output, cache reads
    // at $0.01/M.
    let short = cost_with(2000).await;
    assert!(
        (short - (0.0001 + 0.00005 + 0.00002)).abs() < 1e-12,
        "{short}"
    );
    // Over 100K, cache reads included: $0.50/M, $2.50/M and $0.05/M.
    let long = cost_with(100_000).await;
    assert!((long - (0.0005 + 0.00025 + 0.005)).abs() < 1e-12, "{long}");
}

#[tokio::test]
async fn writes_a_manifest_and_tracks_cost_and_refuses_to_mix_configurations() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let run_dir = tempfile::tempdir().unwrap();
    let usage = Usage {
        input_tokens: 1000,
        output_tokens: 100,
        cache_read_input_tokens: 2000,
        cache_creation_input_tokens: 0,
    };
    let llm = ScriptedLlm::new([
        reply("animals", r#"[{"$count": "n"}]"#),
        reply("animals", r#"[{"$count": "n"}]"#),
    ])
    .with_model("claude-haiku-4-5")
    .with_usage(usage);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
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

    // Haiku 4.5: $1/M input, $5/M output, cache reads at $0.10/M.
    let per_call = 0.001 + 0.0005 + 0.0002;
    assert!(
        (summary.cost_usd - 2.0 * per_call).abs() < 1e-12,
        "{}",
        summary.cost_usd
    );
    for record in records(run_dir.path()) {
        assert_eq!(record.usage, usage);
        assert!((record.cost_usd.unwrap() - per_call).abs() < 1e-12);
    }
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    let config = &manifest["config"];
    assert_eq!(config["arm"], "official");
    assert_eq!(config["model"], "claude-haiku-4-5");
    assert_eq!(config["temperature"], 0.0);
    assert_eq!(config["thinking"], false);
    assert_eq!(config["knowledge_mode"], "full");
    assert_eq!(config["ir"], false);
    assert!(
        config["prompt_hash"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(manifest["invocations"][0]["mqlc_version"].is_string());

    let other = Engine::new(
        ScriptedLlm::new(Vec::<String>::new()).with_model("claude-sonnet-4-5"),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let err = bench::run(
        &other,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, bench::BenchError::ConfigMismatch { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn a_reply_cut_off_at_max_tokens_is_recorded_and_the_run_goes_on() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let llm = ScriptedLlm::new([
        Scripted::Truncated("COLLECTION = \"animals\"\nAGGREGATION_PIPELINE = [{".to_string()),
        Scripted::Text(reply("animals", r#"[{"$count": "n"}]"#)),
    ]);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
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

    assert_eq!((summary.completed, summary.stopped), (2, None));
    let kinds: Vec<_> = records(run_dir.path())
        .into_iter()
        .map(|r| r.error.map(|e| e.kind))
        .collect();
    assert_eq!(kinds, [Some("truncated".to_string()), None]);
}

#[tokio::test]
async fn an_unreachable_database_stops_the_run_instead_of_failing_every_answer() {
    let data = dataset_dir();
    // Nothing listens on port 9; give up quickly.
    let client = mongodb::Client::with_uri_str(
        "mongodb://127.0.0.1:9/?serverSelectionTimeoutMS=300&connectTimeoutMS=300",
    )
    .await
    .unwrap();
    let llm = ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]);
    let engine = Engine::new(llm, client, Dataset::open(data.path()).unwrap());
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

    assert_eq!(summary.completed, 0);
    assert!(summary.stopped.unwrap().contains("database"));
    assert!(records(run_dir.path()).is_empty());
}

#[tokio::test]
async fn a_batch_submitted_before_an_interruption_is_collected_on_rerun_without_resubmitting() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![
        doc! { "name": "Tom", "species": "cat" },
        doc! { "name": "Rex", "species": "dog" },
    ])
    .await;
    let runs = tempfile::tempdir().unwrap();
    let run_dir = runs.path().join("batch");
    let usage = Usage {
        input_tokens: 1000,
        output_tokens: 100,
        cache_read_input_tokens: 2000,
        cache_creation_input_tokens: 0,
    };
    // One fake API shared by every invocation, as the real batch outlives them.
    let api = ScriptedLlm::new([
        reply(
            "animals",
            r#"[{"$match": {"species": "cat"}}, {"$count": "n"}]"#,
        ),
        reply(
            "animals",
            r#"[{"$match": {"species": "dog"}}, {"$count": "n"}]"#,
        ),
    ])
    .with_model("claude-haiku-4-5")
    .with_usage(usage);
    let engine = || {
        Engine::new(
            api.clone(),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
    };
    let samples = engine().dataset().samples().to_vec();
    let batch = Options {
        mode: Mode::Batch,
        ..Options::default()
    };

    let submitted = bench::run(&engine(), &run_dir, &samples, &batch, |_| {})
        .await
        .unwrap();
    assert_eq!(submitted.completed, 0);
    assert!(submitted.pending_batch.is_some());

    // Interrupted while the batch is still processing: the rerun waits on it.
    let waiting = bench::run(&engine(), &run_dir, &samples, &batch, |_| {})
        .await
        .unwrap();
    assert_eq!(waiting.pending_batch, submitted.pending_batch);

    api.finish_batches();
    let collected = bench::run(&engine(), &run_dir, &samples, &batch, |_| {})
        .await
        .unwrap();

    assert_eq!(collected.completed, 2);
    assert_eq!(collected.pending_batch, None);
    assert_eq!(api.batches().len(), 1, "the batch was submitted once");
    assert_eq!(api.batches()[0].len(), 2);
    assert!(api.requests().is_empty(), "nothing was asked synchronously");
    // Haiku 4.5 at the 50% batch discount: $0.50/M input, $2.50/M output,
    // cache reads at $0.05/M.
    let per_call = 0.0005 + 0.00025 + 0.0001;
    let records = records(&run_dir);
    let rows: Vec<_> = records
        .iter()
        .map(|r| (r.sample_id.as_str(), r.row_count, r.batch))
        .collect();
    assert_eq!(rows, [("dev_7", Some(1), true), ("dev_8", Some(1), true)]);
    for record in &records {
        assert!((record.cost_usd.unwrap() - per_call).abs() < 1e-12);
        assert_eq!(record.latency_ms, None);
    }
}

#[tokio::test]
async fn batch_requests_that_got_no_answer_stop_the_run_unrecorded_and_are_resubmitted_on_rerun() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let runs = tempfile::tempdir().unwrap();
    let run_dir = runs.path().join("batch");
    // One reply for two requests: the second request expires.
    let api = ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]);
    let engine = || {
        Engine::new(
            api.clone(),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
    };
    let samples = engine().dataset().samples().to_vec();
    let batch = Options {
        mode: Mode::Batch,
        ..Options::default()
    };
    bench::run(&engine(), &run_dir, &samples, &batch, |_| {})
        .await
        .unwrap();
    api.finish_batches();

    let collected = bench::run(&engine(), &run_dir, &samples, &batch, |_| {})
        .await
        .unwrap();

    assert_eq!(collected.completed, 1);
    assert!(collected.stopped.unwrap().contains("expired"));
    assert_eq!(collected.pending_batch, None);
    let ids: Vec<_> = records(&run_dir).into_iter().map(|r| r.sample_id).collect();
    assert_eq!(ids, ["dev_7"]);

    let resubmitted = bench::run(&engine(), &run_dir, &samples, &batch, |_| {})
        .await
        .unwrap();

    assert!(resubmitted.pending_batch.is_some());
    let batches = api.batches();
    assert_eq!(batches.len(), 2);
    let asked: Vec<_> = batches[1].iter().map(|r| r.user.contains("dogs")).collect();
    assert_eq!(asked, [true]);
}

#[tokio::test]
async fn stops_asking_once_every_run_under_the_same_root_has_spent_the_limit() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let runs = tempfile::tempdir().unwrap();
    // $50 a call on Haiku 4.5 ($1/M input).
    let usage = Usage {
        input_tokens: 50_000_000,
        ..Usage::default()
    };
    let api = ScriptedLlm::new(std::iter::repeat_n(
        reply("animals", r#"[{"$count": "n"}]"#),
        3,
    ))
    .with_model("claude-haiku-4-5")
    .with_usage(usage);
    let engine = || {
        Engine::new(
            api.clone(),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
    };
    let samples = engine().dataset().samples().to_vec();
    let limited = |mode| Options {
        mode,
        spend_limit_usd: Some(80.0),
        ..Options::default()
    };
    // An earlier run spent $50.
    bench::run(
        &engine(),
        &runs.path().join("earlier"),
        &samples[..1],
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    // $50 spent is under the limit, so one more call; then $100 is over it.
    let sync = bench::run(
        &engine(),
        &runs.path().join("sync"),
        &samples,
        &limited(Mode::Sync),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!(sync.completed, 1);
    assert!(sync.stopped.unwrap().contains("spend limit"));
    assert_eq!(api.requests().len(), 2);

    let batch = bench::run(
        &engine(),
        &runs.path().join("batch"),
        &samples,
        &limited(Mode::Batch),
        |_| {},
    )
    .await
    .unwrap();

    assert!(batch.stopped.unwrap().contains("spend limit"));
    assert!(api.batches().is_empty());
}

#[tokio::test]
async fn stops_asking_once_the_run_itself_has_spent_its_budget() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let runs = tempfile::tempdir().unwrap();
    // $50 a call on Haiku 4.5 ($1/M input).
    let api = ScriptedLlm::new(std::iter::repeat_n(
        reply("animals", r#"[{"$count": "n"}]"#),
        3,
    ))
    .with_model("claude-haiku-4-5")
    .with_usage(Usage {
        input_tokens: 50_000_000,
        ..Usage::default()
    });
    let run = async |dir: &str, budget_usd| {
        let engine = Engine::new(
            api.clone(),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        );
        let samples = engine.dataset().samples().to_vec();
        let options = Options {
            budget_usd,
            ..Options::default()
        };
        bench::run(&engine, &runs.path().join(dir), &samples, &options, |_| {})
            .await
            .unwrap()
    };

    // Another run's spend does not count: $50 of $60 leaves room for a second
    // call, $50 of $50 does not.
    let earlier = run("earlier", Some(60.0)).await;
    assert_eq!((earlier.completed, earlier.stopped), (2, None));
    let stopped = run("tight", Some(50.0)).await;
    assert_eq!(stopped.completed, 1);
    assert!(stopped.stopped.unwrap().contains("budget"));

    // A rerun has spent what the run already cost.
    let again = run("tight", Some(50.0)).await;
    assert_eq!(again.completed, 0);
    assert!(again.stopped.is_some());
    assert_eq!(api.requests().len(), 3);
}

#[tokio::test]
async fn retries_rate_limits_and_overloads_a_few_times_but_stops_at_once_when_credit_runs_out() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let runs = tempfile::tempdir().unwrap();
    let credit = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#;
    let api = ScriptedLlm::new([
        Scripted::api_error(429, "rate limited"),
        Scripted::api_error(529, "overloaded"),
        Scripted::Text(reply("animals", r#"[{"$count": "n"}]"#)),
        Scripted::api_error(400, credit),
    ]);
    let engine = Engine::new(
        api.clone(),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let samples = engine.dataset().samples().to_vec();

    let summary = bench::run(
        &engine,
        &runs.path().join("run"),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!(summary.completed, 1);
    assert!(
        summary
            .stopped
            .unwrap()
            .contains("credit balance is too low")
    );
    assert_eq!(api.requests().len(), 4, "the credit error was not retried");

    // Overloaded on every attempt: three retries, then the run stops.
    let overloaded = ScriptedLlm::new((0..5).map(|_| Scripted::api_error(529, "overloaded")));
    let engine = Engine::new(
        overloaded.clone(),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let summary = bench::run(
        &engine,
        &runs.path().join("run"),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!(summary.completed, 0);
    assert!(summary.stopped.unwrap().contains("529"));
    assert_eq!(overloaded.requests().len(), 4);
}

#[tokio::test]
async fn waits_for_a_pending_batch_in_one_invocation_and_refuses_a_sync_run_meanwhile() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let runs = tempfile::tempdir().unwrap();
    let run_dir = runs.path().join("batch");
    let api = ScriptedLlm::new(std::iter::repeat_n(
        reply("animals", r#"[{"$count": "n"}]"#),
        2,
    ));
    let engine = || {
        Engine::new(
            api.clone(),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
    };
    let samples = engine().dataset().samples().to_vec();
    bench::run(
        &engine(),
        &run_dir,
        &samples,
        &Options {
            mode: Mode::Batch,
            ..Options::default()
        },
        |_| {},
    )
    .await
    .unwrap();

    // A sync run would answer the samples the pending batch is paying for.
    let sync = bench::run(&engine(), &run_dir, &samples, &Options::default(), |_| {})
        .await
        .unwrap();
    assert!(sync.stopped.unwrap().contains("still pending"));
    assert!(api.requests().is_empty());

    let mut checks = 0;
    let waited = bench::run(
        &engine(),
        &run_dir,
        &samples,
        &Options {
            mode: Mode::Batch,
            batch_poll: Some(std::time::Duration::ZERO),
            ..Options::default()
        },
        |progress| {
            if let Progress::BatchPending(_) = progress {
                checks += 1;
                if checks == 2 {
                    api.finish_batches();
                }
            }
        },
    )
    .await
    .unwrap();

    assert_eq!((waited.completed, waited.remaining), (2, 0));
    assert_eq!((waited.pending_batch, waited.stopped), (None, None));
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
    let modes: Vec<_> = manifest["invocations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["mode"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(modes, ["batch", "sync", "batch"]);
}

#[tokio::test]
async fn questions_whose_prompt_exceeds_the_context_window_are_recorded_as_skipped_without_asking()
{
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let runs = tempfile::tempdir().unwrap();
    // The fixture prompt is a few hundred tokens: it fits 1,000 tokens, but
    // not with room for a 4,096-token reply.
    let api = ScriptedLlm::new(Vec::<String>::new()).with_context_window(1000);
    let engine = || {
        Engine::new(
            api.clone(),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
    };
    let samples = engine().dataset().samples().to_vec();

    for (dir, mode) in [("sync", Mode::Sync), ("batch", Mode::Batch)] {
        let run_dir = runs.path().join(dir);
        let summary = bench::run(
            &engine(),
            &run_dir,
            &samples,
            &Options {
                mode,
                ..Options::default()
            },
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!((summary.completed, summary.remaining), (2, 0), "{dir}");
        assert_eq!((summary.stopped, summary.pending_batch), (None, None));
        for record in records(&run_dir) {
            assert_eq!(record.error.unwrap().kind, "skipped_context_overflow");
            assert_eq!(record.usage, Usage::default());
        }
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["config"]["backend"], "scripted");
        assert_eq!(manifest["config"]["context_window"], 1000);
        assert_eq!(manifest["invocations"][0]["endpoint"], "scripted");
    }
    assert!(api.requests().is_empty() && api.batches().is_empty());
}

#[tokio::test]
async fn an_auto_mdl_run_records_its_arm_and_refuses_to_resume_once_the_mdl_changes() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let knowledge = tempfile::tempdir().unwrap();
    let save_profile = || async {
        profile::profile(&mongo.client, DB_ID, &ProfileOptions::default())
            .await
            .unwrap()
            .save(&knowledge.path().join(DB_ID))
            .unwrap();
    };
    save_profile().await;
    let arm = Arm::OfficialAutoMdl {
        dir: knowledge.path().to_path_buf(),
    };
    let engine = |replies: Vec<String>| {
        Engine::new(
            ScriptedLlm::new(replies),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
        .with_arm(arm.clone())
    };
    let run_dir = tempfile::tempdir().unwrap();
    let first = engine(vec![reply("animals", r#"[{"$count": "n"}]"#)]);
    let samples = first.dataset().samples()[..1].to_vec();

    bench::run(
        &first,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!(records(run_dir.path())[0].arm, "official-auto-mdl");
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["config"]["arm"], "official-auto-mdl");
    assert!(
        manifest["config"]["knowledge"][DB_ID]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );

    // An unchanged MDL resumes: the answered sample is skipped.
    let again = bench::run(
        &engine(Vec::new()),
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(again.skipped, 1);

    // A re-profile that sees a new field changes what the prompt says.
    mongo
        .client
        .database(DB_ID)
        .collection("animals")
        .insert_one(doc! { "name": "Rex", "chip": "A1" })
        .await
        .unwrap();
    save_profile().await;
    let err = bench::run(
        &engine(Vec::new()),
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, bench::BenchError::ConfigMismatch { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn an_auto_mdl_run_resumes_over_more_databases_than_it_started_with() {
    let data = dataset_dir();
    // A second database, profiled like the first.
    let zoo = r#"{"split": "dev", "db_id": "zoo", "question": "How many keepers?", "evidence": "", "mongodb_evidence": "", "question_id": 9, "sample_id": "dev_9", "SQL": "", "MQL": {"collection": "keepers", "aggregation_pipeline": [{"$count": "n"}]}}"#;
    let path = data.path().join("aptmqlbench_data.jsonl");
    fs::write(&path, fs::read_to_string(&path).unwrap() + zoo + "\n").unwrap();
    let description = data
        .path()
        .join("databases/dev/zoo/collections_description");
    fs::create_dir_all(&description).unwrap();
    fs::write(
        description.join("keepers.jsonl"),
        r#"{"field_name": "name", "field_description": "Keeper name", "data_type": "String", "required": true, "value_description": ""}"#,
    )
    .unwrap();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    mongo
        .client
        .database("zoo")
        .collection("keepers")
        .insert_one(doc! { "name": "Ann" })
        .await
        .unwrap();
    let knowledge = tempfile::tempdir().unwrap();
    for db_id in [DB_ID, "zoo"] {
        profile::profile(&mongo.client, db_id, &ProfileOptions::default())
            .await
            .unwrap()
            .save(&knowledge.path().join(db_id))
            .unwrap();
    }
    let engine = |replies: Vec<String>| {
        Engine::new(
            ScriptedLlm::new(replies),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
        .with_arm(Arm::OfficialAutoMdl {
            dir: knowledge.path().to_path_buf(),
        })
    };
    let run_dir = tempfile::tempdir().unwrap();
    let count = || reply("animals", r#"[{"$count": "n"}]"#);
    let smoke = engine(vec![count()]);
    let all = smoke.dataset().samples().to_vec();

    // A smoke run on the first database, then the whole set.
    bench::run(
        &smoke,
        run_dir.path(),
        &all[..1],
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    let summary = bench::run(
        &engine(vec![count(), reply("keepers", r#"[{"$count": "n"}]"#)]),
        run_dir.path(),
        &all,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!((summary.skipped, summary.completed), (1, 2));
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    let hashes = manifest["config"]["knowledge"].as_object().unwrap();
    assert_eq!(hashes.keys().collect::<Vec<_>>(), [DB_ID, "zoo"]);
}

#[tokio::test]
async fn a_run_records_which_knowledge_each_arm_sent() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let knowledge = tempfile::tempdir().unwrap();
    profile::profile(&mongo.client, DB_ID, &ProfileOptions::default())
        .await
        .unwrap()
        .save(&knowledge.path().join(DB_ID))
        .unwrap();
    let dir = knowledge.path().to_path_buf();
    let mut hashes = Vec::new();

    for (arm, name, mdl_dir) in [
        (Arm::Official, "official", None),
        (
            Arm::OfficialAutoMdl { dir: dir.clone() },
            "official-auto-mdl",
            Some(&dir),
        ),
        (
            Arm::OfficialAutoMdlEvidence { dir: dir.clone() },
            "official-auto-mdl-evidence",
            Some(&dir),
        ),
    ] {
        let engine = Engine::new(
            ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
        .with_arm(arm);
        let run_dir = tempfile::tempdir().unwrap();
        let samples = engine.dataset().samples()[..1].to_vec();

        bench::run(
            &engine,
            run_dir.path(),
            &samples,
            &Options::default(),
            |_| {},
        )
        .await
        .unwrap();

        let manifest: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(run_dir.path().join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["config"]["arm"], name);
        assert_eq!(records(run_dir.path())[0].arm, name);
        let invocation = &manifest["invocations"][0];
        match mdl_dir {
            Some(dir) => assert_eq!(invocation["knowledge_dir"], dir.display().to_string()),
            None => assert!(invocation.get("knowledge_dir").is_none(), "{name}"),
        }
        let hash = manifest["config"]["knowledge"][DB_ID].as_str().unwrap();
        assert!(hash.starts_with("sha256:"), "{name}");
        hashes.push(hash.to_string());
    }
    // Each arm sends different knowledge, evidence included.
    hashes.sort();
    hashes.dedup();
    assert_eq!(hashes.len(), 3);
}

#[tokio::test]
async fn an_official_run_refuses_to_resume_once_the_official_description_changes() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let engine = |replies: Vec<String>| {
        Engine::new(
            ScriptedLlm::new(replies),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
    };
    let run_dir = tempfile::tempdir().unwrap();
    let first = engine(vec![reply("animals", r#"[{"$count": "n"}]"#)]);
    let samples = first.dataset().samples()[..1].to_vec();
    bench::run(
        &first,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    let description = data
        .path()
        .join("databases/dev/pets/collections_description/animals.jsonl");
    let text = fs::read_to_string(&description).unwrap();
    fs::write(&description, text.replace("Pet name", "Name of the pet")).unwrap();
    let err = bench::run(
        &engine(Vec::new()),
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap_err();

    assert!(
        matches!(err, bench::BenchError::ConfigMismatch { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn an_auto_mdl_and_evidence_run_refuses_to_resume_once_an_evidence_changes() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let knowledge = tempfile::tempdir().unwrap();
    profile::profile(&mongo.client, DB_ID, &ProfileOptions::default())
        .await
        .unwrap()
        .save(&knowledge.path().join(DB_ID))
        .unwrap();
    let engine = |replies: Vec<String>| {
        Engine::new(
            ScriptedLlm::new(replies),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
        .with_arm(Arm::OfficialAutoMdlEvidence {
            dir: knowledge.path().to_path_buf(),
        })
    };
    let run_dir = tempfile::tempdir().unwrap();
    let first = engine(vec![reply("animals", r#"[{"$count": "n"}]"#)]);
    let samples = first.dataset().samples()[..1].to_vec();
    bench::run(
        &first,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();

    let path = data.path().join("aptmqlbench_data.jsonl");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replace("refers to species = 'cat'", "refers to species = 'Cat'"),
    )
    .unwrap();
    let err = bench::run(
        &engine(Vec::new()),
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap_err();

    assert!(
        matches!(err, bench::BenchError::ConfigMismatch { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn a_repaired_answer_records_each_repair_and_costs_every_call() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let run_dir = tempfile::tempdir().unwrap();
    let usage = Usage {
        input_tokens: 1000,
        output_tokens: 100,
        cache_read_input_tokens: 2000,
        cache_creation_input_tokens: 0,
    };
    let first = reply(
        "animals",
        r#"[{"$match": {"colour": "red"}}, {"$count": "n"}]"#,
    );
    let llm = ScriptedLlm::new([
        first.clone(),
        reply("animals", r#"[{"$cnt": "n"}]"#),
        reply("animals", r#"[{"$count": "n"}]"#),
        reply("animals", r#"[{"$count": "n"}]"#),
    ])
    .with_model("claude-haiku-4-5")
    .with_usage(usage);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_repair(Repair::StaticCheck);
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

    // Haiku 4.5: $1/M input, $5/M output, cache reads at $0.10/M.
    let per_call = 0.001 + 0.0005 + 0.0002;
    assert!(
        (summary.cost_usd - 4.0 * per_call).abs() < 1e-12,
        "{}",
        summary.cost_usd
    );
    let records = records(run_dir.path());
    let repaired = &records[0];
    assert_eq!(repaired.sample_id, "dev_7");
    assert_eq!(repaired.reply, first);
    assert_eq!(
        repaired.pipeline,
        Some(serde_json::json!([{"$count": "n"}]))
    );
    assert_eq!(repaired.row_count, Some(1));
    assert_eq!(repaired.usage.input_tokens, 3000);
    assert_eq!(repaired.usage.output_tokens, 300);
    assert!((repaired.cost_usd.unwrap() - 3.0 * per_call).abs() < 1e-12);
    let kinds: Vec<&str> = repaired.repairs.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(kinds, ["static_check", "execution"]);
    assert_eq!(repaired.repairs[0].errors[0].kind, "unknown_field");
    assert_eq!(repaired.repairs[1].errors[0].kind, "execution");
    assert_eq!(
        repaired.repairs[1].errors[0].code.as_deref(),
        Some("Location40324")
    );
    // The IR arm records what its check could not read, here nothing.
    assert!(repaired.unchecked.is_empty());
    assert_eq!(repaired.repairs[1].usage, usage);
    assert!((repaired.repairs[1].cost_usd.unwrap() - per_call).abs() < 1e-12);
    assert!(records[1].repairs.is_empty());

    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["config"]["ir"], true);
    assert_eq!(manifest["config"]["max_repairs"], 2);

    let control = Engine::new(
        ScriptedLlm::new(Vec::<String>::new()).with_model("claude-haiku-4-5"),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_repair(Repair::Execution);
    let err = bench::run(
        &control,
        run_dir.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, bench::BenchError::ConfigMismatch { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn the_control_arm_is_recorded_in_the_manifest_and_no_repair_leaves_it_as_before() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let manifest = |dir: &Path| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap()
    };
    let control_dir = tempfile::tempdir().unwrap();
    let plain_dir = tempfile::tempdir().unwrap();
    for (dir, repair) in [
        (control_dir.path(), Repair::Execution),
        (plain_dir.path(), Repair::Off),
    ] {
        let llm = ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]);
        let engine = Engine::new(
            llm,
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
        .with_repair(repair);
        let samples = engine.dataset().samples()[..1].to_vec();
        bench::run(&engine, dir, &samples, &Options::default(), |_| {})
            .await
            .unwrap();
    }

    let control = manifest(control_dir.path());
    assert_eq!(control["config"]["ir"], false);
    assert_eq!(control["config"]["max_repairs"], 2);
    let plain = manifest(plain_dir.path());
    assert_eq!(plain["config"]["ir"], false);
    assert!(plain["config"].get("max_repairs").is_none(), "{plain}");
    assert!(
        !fs::read_to_string(plain_dir.path().join("results.jsonl"))
            .unwrap()
            .contains("repairs")
    );
}

#[tokio::test]
async fn a_batch_answer_is_repaired_synchronously_at_the_full_price() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let run_dir = tempfile::tempdir().unwrap();
    let usage = Usage {
        input_tokens: 1000,
        output_tokens: 100,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
    };
    let api = ScriptedLlm::new([
        reply("animals", r#"[{"$cnt": "n"}]"#),
        reply("animals", r#"[{"$count": "n"}]"#),
        reply("animals", r#"[{"$count": "n"}]"#),
    ])
    .with_model("claude-haiku-4-5")
    .with_usage(usage);
    let engine = Engine::new(
        api.clone(),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_repair(Repair::Execution);
    let samples = engine.dataset().samples().to_vec();
    let batch = Options {
        mode: Mode::Batch,
        ..Options::default()
    };

    bench::run(&engine, run_dir.path(), &samples, &batch, |_| {})
        .await
        .unwrap();
    api.finish_batches();
    bench::run(&engine, run_dir.path(), &samples, &batch, |_| {})
        .await
        .unwrap();

    let records = records(run_dir.path());
    let repaired = records.iter().find(|r| r.sample_id == "dev_7").unwrap();
    assert_eq!(repaired.row_count, Some(1));
    assert_eq!(
        api.requests().len(),
        1,
        "the repair is one synchronous call"
    );
    // $1/M input and $5/M output: half that in the batch, full for the repair.
    let per_call = 0.001 + 0.0005;
    assert!((repaired.repairs[0].cost_usd.unwrap() - per_call).abs() < 1e-12);
    assert!((repaired.cost_usd.unwrap() - 1.5 * per_call).abs() < 1e-12);
}

#[tokio::test]
async fn a_value_correction_is_recorded_as_a_round_and_in_the_manifest() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let run_dir = tempfile::tempdir().unwrap();
    let usage = Usage {
        input_tokens: 1000,
        output_tokens: 100,
        ..Usage::default()
    };
    let llm = ScriptedLlm::new([
        reply(
            "animals",
            r#"[{"$match": {"species": "Cat"}}, {"$count": "n"}]"#,
        ),
        reply(
            "animals",
            r#"[{"$match": {"species": "cat"}}, {"$count": "n"}]"#,
        ),
        reply("animals", r#"[{"$count": "n"}]"#),
    ])
    .with_model("claude-haiku-4-5")
    .with_usage(usage);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_value_correction(true);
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

    // Haiku 4.5: $1/M input, $5/M output.
    let per_call = 0.001 + 0.0005;
    let records = records(run_dir.path());
    let corrected = &records[0];
    assert_eq!(corrected.row_count, Some(1));
    assert_eq!(corrected.repairs.len(), 1);
    assert_eq!(corrected.repairs[0].kind, "value_correction");
    assert_eq!(corrected.repairs[0].errors[0].kind, "missing_value");
    assert!((corrected.cost_usd.unwrap() - 2.0 * per_call).abs() < 1e-12);
    assert!(records[1].repairs.is_empty());
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["config"]["value_correction"], true);
}

#[tokio::test]
async fn a_result_review_is_recorded_with_what_it_did_and_in_the_manifest() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let run_dir = tempfile::tempdir().unwrap();
    let usage = Usage {
        input_tokens: 1000,
        output_tokens: 100,
        ..Usage::default()
    };
    let llm = ScriptedLlm::new([
        reply("animals", r#"[{"$match": {}}]"#),
        reply("animals", r#"[{"$count": "n"}]"#),
        reply("animals", r#"[{"$count": "n"}]"#),
        reply("animals", r#"[{"$cnt": "n"}]"#),
    ])
    .with_model("claude-haiku-4-5")
    .with_usage(usage);
    let engine = Engine::new(
        llm,
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_result_review(true);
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

    let written = fs::read_to_string(run_dir.path().join("results.jsonl")).unwrap();
    let records: Vec<serde_json::Value> = written
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let count = serde_json::json!([{"$count": "n"}]);
    let replaced = &records[0];
    assert_eq!(replaced["pipeline"], count);
    let round = &replaced["repairs"][0];
    assert_eq!(round["kind"], "result_review");
    assert_eq!(round["errors"], serde_json::json!([]));
    assert_eq!(
        round["review"],
        serde_json::json!({
            "outcome": "replaced",
            "collection": "animals",
            "pipeline": [{"$match": {}}],
        })
    );
    // Haiku 4.5: $1/M input, $5/M output, for both calls.
    assert!((replaced["cost_usd"].as_f64().unwrap() - 2.0 * (0.001 + 0.0005)).abs() < 1e-12);
    assert_eq!(replaced["usage"]["input_tokens"], 2000);

    let failed = &records[1];
    assert_eq!(failed["pipeline"], count);
    assert!(failed["error"].is_null());
    let review = &failed["repairs"][0]["review"];
    assert_eq!(review["outcome"], "failed");
    assert_eq!(review["error"]["kind"], "execution");

    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["config"]["result_review"], true);
}

#[tokio::test]
async fn a_drawn_run_records_its_draw_and_refuses_to_resume_with_another() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let run_dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(
        ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
        mongo.client.clone(),
        Dataset::open(data.path()).unwrap(),
    );
    let draw = bench::Draw { size: 1, seed: 16 };
    let samples = draw.apply(engine.dataset().samples().to_vec());
    let options = Options {
        draw: Some(draw),
        ..Options::default()
    };

    let summary = bench::run(&engine, run_dir.path(), &samples, &options, |_| {})
        .await
        .unwrap();

    assert_eq!(summary.completed, 1);
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(
        manifest["config"]["draw"],
        serde_json::json!({"size": 1, "seed": 16})
    );

    // Another seed draws other questions: mixing them in one run is refused.
    let reseeded = Options {
        draw: Some(bench::Draw { size: 1, seed: 17 }),
        ..Options::default()
    };
    let err = bench::run(&engine, run_dir.path(), &samples, &reseeded, |_| {})
        .await
        .unwrap_err();
    assert!(
        matches!(err, bench::BenchError::ConfigMismatch { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn a_value_grounding_run_records_it_and_refuses_to_resume_once_the_index_changes() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let knowledge = tempfile::tempdir().unwrap();
    let index = |value: &str| {
        let dir = knowledge.path().join(DB_ID);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("values.json"),
            format!(r#"[{{"collection": "animals", "field": "name", "values": ["{value}"]}}]"#),
        )
        .unwrap();
    };
    let engine = |grounding: bool| {
        Engine::new(
            ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
        .with_value_grounding(grounding.then(|| knowledge.path().to_path_buf()))
    };
    let run_dir = tempfile::tempdir().unwrap();
    let run = async |engine: Engine<ScriptedLlm>| {
        let samples = engine.dataset().samples()[..1].to_vec();
        bench::run(
            &engine,
            run_dir.path(),
            &samples,
            &Options::default(),
            |_| {},
        )
        .await
    };
    // No value matches: the question is asked as without the flag, but the
    // run still used the index.
    index("Tom");

    assert_eq!(run(engine(true)).await.unwrap().completed, 1);

    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["config"]["value_grounding"], true);
    assert_eq!(
        manifest["invocations"][0]["knowledge_dir"],
        knowledge.path().display().to_string()
    );
    // The same index resumes; without the flag, or with another, it is refused.
    assert_eq!(run(engine(true)).await.unwrap().completed, 0);
    let err = run(engine(false)).await.unwrap_err();
    assert!(
        matches!(err, bench::BenchError::ConfigMismatch { .. }),
        "{err}"
    );
    index("Rex");
    let err = run(engine(true)).await.unwrap_err();
    assert!(
        matches!(err, bench::BenchError::ConfigMismatch { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn a_voting_run_records_its_grouping_and_refuses_to_resume_one_voted_another_way() {
    let data = dataset_dir();
    let mongo = mongo_with(vec![doc! { "name": "Tom", "species": "cat" }]).await;
    let manifest = |dir: &Path| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap()
    };
    let engine = |candidates| {
        Engine::new(
            ScriptedLlm::new([reply("animals", r#"[{"$count": "n"}]"#)]),
            mongo.client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
        .with_candidates(candidates)
    };
    let samples = engine(1).dataset().samples()[..1].to_vec();

    let single = tempfile::tempdir().unwrap();
    bench::run(
        &engine(1),
        single.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    assert!(manifest(single.path())["config"].get("grouping").is_none());

    let voting = tempfile::tempdir().unwrap();
    bench::run(
        &engine(2),
        voting.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        manifest(voting.path())["config"]["grouping"],
        "column_subset"
    );

    // A run voted before #33 has no grouping: resuming it would mix two.
    let mut before = manifest(voting.path());
    before["config"].as_object_mut().unwrap().remove("grouping");
    fs::write(voting.path().join("manifest.json"), before.to_string()).unwrap();
    let err = bench::run(
        &engine(2),
        voting.path(),
        &samples,
        &Options::default(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, bench::BenchError::ConfigMismatch { .. }),
        "{err}"
    );
}
