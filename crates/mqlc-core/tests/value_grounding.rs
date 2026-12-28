//! Value grounding: the values of the database that match a question's words
//! are put before it, through the single-question API (ADR 0007). The replies
//! hold no pipeline, so nothing is asked of the database.

mod support;

use std::fs;

use mongodb::Client;
use mqlc_core::testing::ScriptedLlm;
use mqlc_core::{AskError, Dataset, Engine, LlmRequest, Sample};
use serde_json::json;
use support::{DB_ID, dataset_dir};

const HEADER: &str = "Values in the database that match words in the question:\n";

/// The requests sent for `question` with value grounding on, over an index
/// of these fields of `animals`, and with it off.
async fn requests(question: &str, fields: &[(&str, &[&str])]) -> (LlmRequest, LlmRequest) {
    let data = dataset_dir();
    let knowledge = tempfile::tempdir().unwrap();
    let dir = knowledge.path().join(DB_ID);
    fs::create_dir(&dir).unwrap();
    let index: Vec<_> = fields
        .iter()
        .map(|(field, values)| json!({"collection": "animals", "field": field, "values": values}))
        .collect();
    fs::write(dir.join("values.json"), json!(index).to_string()).unwrap();
    // Never connects: a reply without a pipeline is not executed.
    let client = Client::with_uri_str("mongodb://127.0.0.1:1").await.unwrap();
    let engine = |on: bool| {
        Engine::new(
            ScriptedLlm::new(["no pipeline".to_string()]),
            client.clone(),
            Dataset::open(data.path()).unwrap(),
        )
        .with_value_grounding(on.then(|| knowledge.path().to_path_buf()))
    };
    let sample = Sample {
        question: question.to_string(),
        ..engine(true).dataset().sample("dev_7").unwrap().clone()
    };
    let ask = async |engine: Engine<ScriptedLlm>| {
        engine.ask(&sample).await.unwrap();
        engine.llm().requests().remove(0)
    };
    (ask(engine(true)).await, ask(engine(false)).await)
}

/// The lines of the block of values, none when there is no block.
async fn matches(question: &str, fields: &[(&str, &[&str])]) -> Vec<String> {
    let (request, _) = requests(question, fields).await;
    let Some(block) = request.user.strip_prefix(HEADER) else {
        return Vec::new();
    };
    let (lines, _) = block.split_once("\n\n").unwrap();
    lines.lines().map(str::to_string).collect()
}

#[tokio::test]
async fn values_matching_the_questions_words_are_listed_before_it_with_their_fields() {
    let (request, without) = requests(
        "How old is the cat of alice smith?",
        &[
            ("name", &["Rex", "Tom"]),
            ("owner.name", &["Alice Smith", "Bob \"B\" Jones"]),
        ],
    )
    .await;

    assert_eq!(
        request.user,
        format!(
            "Values in the database that match words in the question:\n\
             animals.owner.name: \"Alice Smith\"\n\n{}",
            without.user
        )
    );
    assert_eq!(request.system, without.system);
    assert_eq!(request.context, without.context);
}

#[tokio::test]
async fn a_question_no_value_matches_gets_the_prompt_unchanged() {
    let (request, without) = requests("How many cats are there?", &[("name", &["Rex"])]).await;

    assert_eq!(request, without);
}

#[tokio::test]
async fn values_equal_but_for_case_come_first_then_the_most_similar() {
    // The textbook examples of Jaro-Winkler: 0.961 for MARTHA and MARHTA,
    // 0.813 for DIXON and DICKSONX.
    assert_eq!(
        matches(
            "Which animals does martha or dixon own?",
            &[("owner", &["DICKSONX", "MARHTA"]), ("vet", &["MARTHA"])],
        )
        .await,
        [r#"animals.vet: "MARTHA""#, r#"animals.owner: "MARHTA""#]
    );
}

#[tokio::test]
async fn up_to_four_words_match_as_written_punctuation_between_them_included() {
    assert_eq!(
        matches(
            "Who owns \"Smith, Alice\" of the Isle of Man, please?",
            &[("owner", &["Isle of Man", "Smith, Alice"])],
        )
        .await,
        [
            r#"animals.owner: "Smith, Alice""#,
            r#"animals.owner: "Isle of Man""#,
        ]
    );
}

#[tokio::test]
async fn stop_words_and_numbers_match_nothing_by_themselves() {
    assert_eq!(
        matches(
            "Which of them were in 2008 or in Division 2?",
            &[("name", &["2008", "Division 2", "Of", "Which", "in 2008"])],
        )
        .await,
        [r#"animals.name: "Division 2""#]
    );
}

#[tokio::test]
async fn at_most_ten_values_are_listed() {
    let names: Vec<String> = (0..12).map(|i| format!("Whiskers{i:02}")).collect();
    let mut names: Vec<&str> = names.iter().map(String::as_str).collect();
    names.push("whiskers");

    let lines = matches("Who owns Whiskers?", &[("name", &names)]).await;

    assert_eq!(lines.len(), 10);
    assert_eq!(lines[0], r#"animals.name: "whiskers""#);
}

#[tokio::test]
async fn a_database_with_no_value_index_is_an_error_not_an_answer() {
    let data = dataset_dir();
    let knowledge = tempfile::tempdir().unwrap();
    let engine = Engine::new(
        ScriptedLlm::new(Vec::<String>::new()),
        Client::with_uri_str("mongodb://127.0.0.1:1").await.unwrap(),
        Dataset::open(data.path()).unwrap(),
    )
    .with_value_grounding(Some(knowledge.path().to_path_buf()));
    let sample = engine.dataset().sample("dev_7").unwrap().clone();

    let err = engine.ask(&sample).await.unwrap_err();

    assert!(matches!(err, AskError::Knowledge(_)), "{err}");
}
