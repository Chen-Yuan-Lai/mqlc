//! The single-question API: question → prompt → LLM → pipeline → rows.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::TryStreamExt;
use mongodb::Client;
use mongodb::bson::Document;
use serde::{Deserialize, Serialize};

use crate::answer;
use crate::dataset::{Dataset, DatasetError, Sample, sha256};
use crate::grounding::{Lookup, ValueIndex};
use crate::ir::{Pipeline, Schema};
use crate::llm::{
    Effort, LlmClient, LlmError, LlmRequest, LlmResponse, Thinking, ThinkingKind, Turn, Usage,
    with_retries,
};
use crate::mdl::{MdlError, MdlProject};
use crate::reply::{ParseError, parse_reply};
use crate::review;
use crate::values;
use crate::vote::{self, Vote};

/// Room for the reply itself; thinking gets its budget on top.
const MAX_TOKENS: u32 = 4096;
/// The temperature of every run unless `Engine::with_temperature` says otherwise.
pub const DEFAULT_TEMPERATURE: f32 = 0.0;
const WRITE_STAGES: [&str; 2] = ["$out", "$merge"];
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
/// Repairs of each kind a question gets at most (experiment B).
pub const MAX_REPAIRS: u32 = 2;
/// Value corrections a question gets at most, on top of its repairs.
pub const MAX_VALUE_CORRECTIONS: u32 = 2;

/// Heads the values value grounding found.
const GROUNDING_HEADER: &str = "Values in the database that match words in the question:";

/// Failures that leave no model answer to record.
#[derive(Debug, thiserror::Error)]
pub enum AskError {
    #[error(transparent)]
    Dataset(#[from] DatasetError),
    /// The arm's knowledge is missing or broken: a setup failure, like a
    /// missing dataset file.
    #[error("cannot load knowledge: {0}")]
    Knowledge(#[from] MdlError),
    #[error("LLM call failed: {0}")]
    Llm(#[from] LlmError),
    #[error("database unavailable: {0}")]
    Database(mongodb::error::Error),
}

/// Failures of the model's answer itself: these are recorded and scored as
/// wrong, not retried.
#[derive(Debug, thiserror::Error)]
pub enum AnswerError {
    #[error("reply was cut off at max_tokens ({0})")]
    Truncated(u32),
    #[error("cannot parse LLM reply: {0}")]
    Parse(#[from] ParseError),
    #[error("refusing to run a pipeline with a {0} stage: mqlc is read-only")]
    WriteStage(String),
    #[error("query failed: {0}")]
    Mongo(mongodb::error::Error),
    /// Not the model's failure: the prompt was never sent. Recorded so a
    /// rerun does not ask again, and left out of the scores.
    #[error(
        "prompt of about {estimated} tokens plus the reply does not fit the {window}-token context window"
    )]
    ContextOverflow { estimated: u64, window: u32 },
}

impl AnswerError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Truncated(_) => "truncated",
            Self::Parse(_) => "parse",
            Self::WriteStage(_) => "write_stage",
            Self::Mongo(_) => "execution",
            Self::ContextOverflow { .. } => "skipped_context_overflow",
        }
    }

    /// For an execution error, the server's name for it (`TypeMismatch`,
    /// `Location40324`, ...), which tells execution errors apart.
    pub fn code(&self) -> Option<String> {
        use mongodb::error::ErrorKind;
        let Self::Mongo(e) = self else { return None };
        match &*e.kind {
            ErrorKind::Command(c) if !c.code_name.is_empty() => Some(c.code_name.clone()),
            ErrorKind::Command(c) => Some(c.code.to_string()),
            _ => None,
        }
    }
}

/// Which errors are fed back to the model for another reply (experiment B).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Repair {
    #[default]
    Off,
    /// An execution error, up to `MAX_REPAIRS` times: the control arm.
    Execution,
    /// The IR arm: before a candidate runs, a static check against the
    /// official schema description, whose errors are repaired up to
    /// `MAX_REPAIRS` times; a candidate still failing it then runs anyway.
    /// Execution errors are repaired as in `Execution`, with their own
    /// `MAX_REPAIRS`.
    StaticCheck,
}

impl Repair {
    /// Execution repairs per question.
    fn max_repairs(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Execution | Self::StaticCheck => MAX_REPAIRS,
        }
    }

    /// Whether candidates are statically checked: the IR arm.
    fn checks(self) -> bool {
        self == Self::StaticCheck
    }

    fn static_repairs(self) -> u32 {
        if self.checks() { MAX_REPAIRS } else { 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairKind {
    StaticCheck,
    Execution,
    /// A literal no document has (`Engine::with_value_correction`).
    ValueCorrection,
    /// The result of a candidate that ran (`Engine::with_result_review`).
    ResultReview,
}

impl RepairKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::StaticCheck => "static_check",
            Self::Execution => "execution",
            Self::ValueCorrection => "value_correction",
            Self::ResultReview => "result_review",
        }
    }
}

/// One error found in a candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    /// `execution`, `missing_value`, or a static check's `CheckKind` name.
    pub kind: String,
    /// An execution error's `AnswerError::code`.
    pub code: Option<String>,
    pub message: String,
}

/// One exchange after the first reply: a repair, a value correction or a
/// result review. What was wrong with the candidate before it, if anything,
/// and the reply the feedback got.
#[derive(Debug)]
pub struct RepairRound {
    pub kind: RepairKind,
    /// Empty for a result review, which found no error.
    pub problems: Vec<Problem>,
    pub reply: String,
    pub usage: Usage,
    pub latency: Duration,
    /// What a result review did to the candidate; `None` for other kinds.
    pub review: Option<ReviewOutcome>,
}

/// What a result review did to the candidate it showed the result of.
#[derive(Debug)]
pub enum ReviewOutcome {
    /// The reply has the same pipeline.
    Kept,
    /// The reply's pipeline ran and is the answer; the one before it.
    Replaced(Query),
    /// The reply has no pipeline that runs, so the candidate before it
    /// stands.
    Failed(AnswerError),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub collection: String,
    pub pipeline: Vec<Document>,
}

#[derive(Debug)]
pub struct Answer {
    /// The reply to the question; a repaired answer's later replies are in
    /// `repairs`.
    pub reply: String,
    /// Of the first call only; repairs have their own.
    pub usage: Usage,
    /// `None` for batch answers, which have no per-request latency.
    pub latency: Option<Duration>,
    /// The last candidate's, `None` when it could not be parsed.
    pub query: Option<Query>,
    pub rows: Result<Vec<Document>, AnswerError>,
    /// In order; the last one's reply is the candidate above, unless it is a
    /// result review that kept the candidate before it or failed.
    pub repairs: Vec<RepairRound>,
    /// What the static check still finds in the candidate above, which ran
    /// anyway once the static repairs were used up, or came from a result
    /// review, whose pipeline gets no repair.
    pub check_problems: Vec<Problem>,
    /// Under the IR arm, what the check could not read in the candidate
    /// above (`Unsupported`, as in `ir-coverage`): it checked nothing there
    /// or after it.
    pub unchecked: Vec<String>,
    /// Under `Engine::with_answer_fields`, the fields the candidate above
    /// lists as its answer; `None` when it lists none, so every output field
    /// is one.
    pub answer_fields: Option<Vec<String>>,
    /// The rows of `delivered_query`, when it differs from the candidate
    /// and the candidate ran.
    pub answer_rows: Option<Result<Vec<Document>, AnswerError>>,
}

impl Answer {
    /// The query handed to the user: the candidate, ending in a `$project`
    /// of its answer fields when it lists any.
    pub fn delivered_query(&self) -> Option<Query> {
        let query = self.query.as_ref()?;
        Some(match &self.answer_fields {
            Some(fields) => answer::deliver(query, fields),
            None => query.clone(),
        })
    }

    /// The rows of `delivered_query`.
    pub fn delivered_rows(&self) -> &Result<Vec<Document>, AnswerError> {
        self.answer_rows.as_ref().unwrap_or(&self.rows)
    }

    /// Every call's usage, repairs included.
    pub fn total_usage(&self) -> Usage {
        self.repairs
            .iter()
            .fold(self.usage, |total, r| total + r.usage)
    }
}

/// Generation settings, recorded in run manifests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// `None` when none was sent (Claude Haiku 5.5 refuses one).
    pub temperature: Option<f32>,
    pub max_tokens: u32,
    /// Whether the model was told to think: a budget or adaptive thinking.
    pub thinking: bool,
    /// `adaptive` or `disabled` when the request said so (#23); absent
    /// otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_type: Option<ThinkingKind>,
    /// Absent when none was sent (#23).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Only `full` until retrieval lands.
    pub knowledge_mode: String,
    /// Whether candidates are statically checked (and repaired) before they
    /// run.
    pub ir: bool,
    /// Repairs of each kind per question; 0 when repair is off. Absent from
    /// manifests written before repair existed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub max_repairs: u32,
    /// Whether literals no document has are fed back with the closest values
    /// (#13). Absent from manifests written before it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub value_correction: bool,
    /// Whether each candidate that ran is shown its result (#35). Absent
    /// from manifests written before it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub result_review: bool,
    /// Whether the prompt lists the database's values that match words of
    /// the question (#34). Absent from manifests written before it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub value_grounding: bool,
    /// Whether the model lists its answer fields (#26). Absent from
    /// manifests written before it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub answer_fields: bool,
    /// Candidates per question, voted between when more than one (#28).
    /// Absent when 1, as in manifests written before it existed.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub candidates: u32,
    /// How the vote grouped the candidates ([`vote::GROUPING`]) when there
    /// was one. Absent from runs voted before #33, which grouped by equal
    /// columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grouping: Option<String>,
}

/// A sample's candidates and how they voted.
#[derive(Debug)]
pub struct Voted {
    pub answers: Vec<Answer>,
    pub vote: Vote,
}

impl Voted {
    /// The vote between `answers`, the candidates of one sample.
    pub fn of(answers: Vec<Answer>) -> Self {
        let vote = vote::vote(&answers);
        Self { answers, vote }
    }

    /// Every candidate's usage, repairs included.
    pub fn total_usage(&self) -> Usage {
        self.answers
            .iter()
            .fold(Usage::default(), |total, a| total + a.total_usage())
    }

    /// The answer the vote picked.
    pub fn chosen(&self) -> &Answer {
        &self.answers[self.vote.chosen]
    }
}

/// Where the schema knowledge in the prompt comes from (experiment A).
#[derive(Debug, Clone, PartialEq)]
pub enum Arm {
    /// The official schema description, the paper's baseline.
    Official,
    /// The official schema description with the auto MDL that `mqlc profile`
    /// wrote to `dir/<db_id>/` merged into it field by field
    /// (`MdlProject::render_with_official`).
    OfficialAutoMdl { dir: PathBuf },
    /// That merged MDL and the sample's `mongodb_evidence`, the paper's
    /// "external knowledge" (experiment F7). A sample without evidence gets
    /// the `OfficialAutoMdl` prompt unchanged.
    OfficialAutoMdlEvidence { dir: PathBuf },
}

impl Arm {
    /// The directory of the arm's MDL projects, if it uses any.
    pub fn mdl_dir(&self) -> Option<&Path> {
        match self {
            Self::OfficialAutoMdl { dir } | Self::OfficialAutoMdlEvidence { dir } => Some(dir),
            Self::Official => None,
        }
    }

    /// Whether the arm sends each sample's `mongodb_evidence`.
    fn sends_evidence(&self) -> bool {
        matches!(self, Self::OfficialAutoMdlEvidence { .. })
    }

    /// The arm's name in records and manifests.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Official => "official",
            Self::OfficialAutoMdl { .. } => "official-auto-mdl",
            Self::OfficialAutoMdlEvidence { .. } => "official-auto-mdl-evidence",
        }
    }
}

pub struct Engine<L> {
    llm: L,
    mongo: Client,
    dataset: Dataset,
    arm: Arm,
    temperature: Option<f32>,
    thinking: Thinking,
    effort: Option<Effort>,
    repair: Repair,
    value_correction: bool,
    result_review: bool,
    /// Where value grounding reads its indexes, when on.
    value_grounding: Option<PathBuf>,
    answer_fields: bool,
    candidates: u32,
    /// Rendered MDL per database, loaded once so every prompt of a run
    /// matches the hash in its manifest.
    mdl: Mutex<HashMap<String, String>>,
    /// Value grounding's index per database, loaded once like `mdl`.
    lookups: Mutex<HashMap<String, Arc<Lookup>>>,
    /// The static check's schema per database.
    schemas: Mutex<HashMap<String, Arc<Schema>>>,
}

impl<L: LlmClient> Engine<L> {
    pub fn new(llm: L, mongo: Client, dataset: Dataset) -> Self {
        Self {
            llm,
            mongo,
            dataset,
            arm: Arm::Official,
            temperature: Some(DEFAULT_TEMPERATURE),
            thinking: Thinking::Default,
            effort: None,
            repair: Repair::Off,
            value_correction: false,
            result_review: false,
            value_grounding: None,
            answer_fields: false,
            candidates: 1,
            mdl: Mutex::default(),
            lookups: Mutex::default(),
            schemas: Mutex::default(),
        }
    }

    pub fn with_arm(mut self, arm: Arm) -> Self {
        self.arm = arm;
        self
    }

    /// `None` sends no temperature, for models that refuse one.
    pub fn with_temperature(mut self, temperature: impl Into<Option<f32>>) -> Self {
        self.temperature = temperature.into();
        self
    }

    /// Adaptive thinking gets `llm::ADAPTIVE_THINKING_TOKENS` on top of the
    /// reply's own room.
    pub fn with_thinking(mut self, thinking: Thinking) -> Self {
        self.thinking = thinking;
        self
    }

    /// `None` sends no effort, the model's own default.
    pub fn with_effort(mut self, effort: Option<Effort>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_repair(mut self, repair: Repair) -> Self {
        self.repair = repair;
        self
    }

    /// Once a candidate runs, checks that each string its `$match` stages
    /// require a field to equal is in the data; when one is not, but values
    /// like it are, feeds them back for another reply, up to
    /// `MAX_VALUE_CORRECTIONS` times. An empty result is never corrected by
    /// itself.
    pub fn with_value_correction(mut self, on: bool) -> Self {
        self.value_correction = on;
        self
    }

    /// Once a candidate runs and its repairs and value corrections are done,
    /// shows the model its result and asks for the same answer or a corrected
    /// one, once. A correction that does not run leaves the candidate as it
    /// was (ADR 0022).
    pub fn with_result_review(mut self, on: bool) -> Self {
        self.result_review = on;
        self
    }

    /// Lists the values of the database that match words of the question
    /// before it, looked up in the index `mqlc profile` wrote to
    /// `dir/<db_id>/values.json` (ADR 0021). A question no value matches gets
    /// the prompt it would get without. `None` turns it off.
    pub fn with_value_grounding(mut self, dir: Option<PathBuf>) -> Self {
        self.value_grounding = dir;
        self
    }

    /// Asks the model to list its answer fields after the pipeline, checks
    /// them against the pipeline's output under the static check, and
    /// delivers a query that returns only them (ADR 0016).
    pub fn with_answer_fields(mut self, on: bool) -> Self {
        self.answer_fields = on;
        self
    }

    /// Answers each question `n` times, each candidate repaired and
    /// value-corrected on its own, and votes between them (ADR 0017).
    pub fn with_candidates(mut self, n: u32) -> Self {
        self.candidates = n.max(1);
        self
    }

    pub fn candidates(&self) -> u32 {
        self.candidates
    }

    fn max_tokens(&self) -> u32 {
        MAX_TOKENS + self.thinking.tokens()
    }

    pub fn arm(&self) -> &Arm {
        &self.arm
    }

    /// The directory knowledge is read from besides the dataset, if any.
    pub fn knowledge_dir(&self) -> Option<&Path> {
        self.arm.mdl_dir().or(self.value_grounding.as_deref())
    }

    pub fn dataset(&self) -> &Dataset {
        &self.dataset
    }

    pub fn llm(&self) -> &L {
        &self.llm
    }

    pub fn settings(&self) -> Settings {
        Settings {
            temperature: self.temperature,
            max_tokens: self.max_tokens(),
            thinking: self.thinking == Thinking::Adaptive,
            thinking_type: self.thinking.kind(),
            effort: self.effort,
            knowledge_mode: "full".to_string(),
            ir: self.repair.checks(),
            max_repairs: self.repair.max_repairs(),
            value_correction: self.value_correction,
            result_review: self.result_review,
            value_grounding: self.value_grounding.is_some(),
            answer_fields: self.answer_fields,
            candidates: self.candidates,
            grouping: (self.candidates > 1).then(|| vote::GROUPING.to_string()),
        }
    }

    /// Answers one question with the official prompt and the arm's knowledge,
    /// at temperature 0 unless `with_temperature` says otherwise.
    pub async fn ask(&self, sample: &Sample) -> Result<Answer, AskError> {
        let request = self.request(sample)?;
        if let Some(skipped) = self.overflow_answer(&request) {
            return Ok(skipped);
        }
        let (response, latency) = self.call(&request).await?;
        self.answer(sample, response, Some(latency)).await
    }

    /// Asks `sample` once per candidate, then votes.
    pub async fn ask_candidates(&self, sample: &Sample) -> Result<Voted, AskError> {
        let mut answers = Vec::new();
        for _ in 0..self.candidates {
            answers.push(self.ask(sample).await?);
        }
        Ok(Voted::of(answers))
    }

    async fn call(&self, request: &LlmRequest) -> Result<(LlmResponse, Duration), LlmError> {
        with_retries(|| async {
            let started = Instant::now();
            let response = self.llm.complete(request).await?;
            Ok((response, started.elapsed()))
        })
        .await
    }

    /// The answer for a request whose prompt, with room for the longest
    /// reply, does not fit the backend's context window; such a request is
    /// not sent (see `estimate_tokens`).
    pub fn overflow_answer(&self, request: &LlmRequest) -> Option<Answer> {
        let turns = request.turns.iter().flat_map(|t| [&t.reply, &t.feedback]);
        let estimated = [&request.system, &request.context, &request.user]
            .into_iter()
            .chain(turns)
            .map(|text| estimate_tokens(text))
            .sum();
        let window = self.llm.context_window();
        (estimated + u64::from(request.max_tokens) > u64::from(window)).then(|| Answer {
            reply: String::new(),
            usage: Usage::default(),
            latency: None,
            query: None,
            rows: Err(AnswerError::ContextOverflow { estimated, window }),
            repairs: Vec::new(),
            check_problems: Vec::new(),
            unchecked: Vec::new(),
            answer_fields: None,
            answer_rows: None,
        })
    }

    /// A hash per database of the knowledge the arm sends for it, recorded in
    /// run manifests so a run does not resume on different knowledge: the
    /// schema knowledge as sent, plus each question's evidence for the
    /// evidence arm, value grounding's index and the official description the
    /// IR arm checks against.
    pub fn knowledge_hashes<'a>(
        &self,
        db_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeMap<String, String>, AskError> {
        db_ids
            .into_iter()
            .map(|db_id| {
                let split = self.dataset.split_of(db_id).unwrap_or_default();
                let mut knowledge = self.schema(split, db_id)?;
                if self.arm.sends_evidence() {
                    for sample in self.dataset.samples().iter().filter(|s| s.db_id == db_id) {
                        knowledge.push_str(&format!(
                            "\n\n{}\n{}",
                            sample.sample_id, sample.mongodb_evidence
                        ));
                    }
                }
                if let Some(lookup) = self.lookup(db_id)? {
                    knowledge.push_str("\n\nValue index:\n");
                    knowledge.push_str(
                        &serde_json::to_string(lookup.index()).expect("knowledge serializes"),
                    );
                }
                if self.repair.checks() {
                    knowledge.push_str("\n\nStatic check:\n");
                    knowledge.push_str(&self.dataset.schema_description(split, db_id)?);
                }
                Ok((db_id.to_string(), sha256(knowledge.as_bytes())))
            })
            .collect()
    }

    /// The schema knowledge the arm sends for every question on `db_id`.
    fn schema(&self, split: &str, db_id: &str) -> Result<String, AskError> {
        match self.arm {
            Arm::Official => Ok(self.dataset.schema_description(split, db_id)?),
            Arm::OfficialAutoMdl { .. } | Arm::OfficialAutoMdlEvidence { .. } => self.mdl(db_id),
        }
    }

    /// The MDL of `db_id` merged into the official description, loaded once.
    fn mdl(&self, db_id: &str) -> Result<String, AskError> {
        let dir = self.arm.mdl_dir().expect("only an MDL arm renders an MDL");
        let mut cache = self.mdl.lock().unwrap();
        if let Some(text) = cache.get(db_id) {
            return Ok(text.clone());
        }
        let split = self.dataset.split_of(db_id).unwrap_or_default();
        let project = MdlProject::load(&dir.join(db_id))?;
        let text = project.render_with_official(&self.dataset.official_fields(split, db_id)?);
        cache.insert(db_id.to_string(), text.clone());
        Ok(text)
    }

    /// Value grounding's index of `db_id`, loaded once; `None` when it is off.
    fn lookup(&self, db_id: &str) -> Result<Option<Arc<Lookup>>, AskError> {
        let Some(dir) = &self.value_grounding else {
            return Ok(None);
        };
        let mut cache = self.lookups.lock().unwrap();
        if let Some(lookup) = cache.get(db_id) {
            return Ok(Some(lookup.clone()));
        }
        let lookup = Arc::new(Lookup::new(ValueIndex::load(&dir.join(db_id))?));
        cache.insert(db_id.to_string(), lookup.clone());
        Ok(Some(lookup))
    }

    /// The values of the sample's database that match words of its question,
    /// as the text put before it; "" when there are none or value grounding
    /// is off.
    fn grounding(&self, sample: &Sample) -> Result<String, AskError> {
        let Some(lookup) = self.lookup(&sample.db_id)? else {
            return Ok(String::new());
        };
        let lines: Vec<String> = lookup
            .matches(&sample.question)
            .into_iter()
            .map(|m| format!("{}.{}: {}\n", m.collection, m.field, quote(m.value)))
            .collect();
        if lines.is_empty() {
            return Ok(String::new());
        }
        Ok(format!("{GROUNDING_HEADER}\n{}\n", lines.concat()))
    }

    /// The LLM request that `ask` sends for `sample`.
    pub fn request(&self, sample: &Sample) -> Result<LlmRequest, AskError> {
        let prompt = self.dataset.prompt();
        let schema = self.schema(&sample.split, &sample.db_id)?;
        // Sent as written: 48 evidences start or end with whitespace.
        let evidence = Some(sample.mongodb_evidence.as_str())
            .filter(|e| self.arm.sends_evidence() && !e.trim().is_empty());
        let mut system = prompt.system.clone();
        if self.answer_fields {
            system = format!("{system}\n\n{}", answer::PROMPT);
        }
        Ok(LlmRequest {
            system,
            context: prompt.schema_block(&schema),
            user: self.grounding(sample)? + &prompt.question_block(&sample.question, evidence),
            turns: Vec::new(),
            max_tokens: self.max_tokens(),
            temperature: self.temperature,
            thinking: self.thinking,
            effort: self.effort,
        })
    }

    /// Parses and executes the reply to `sample`'s request, however it was
    /// obtained (synchronously or from a batch), and repairs it as the
    /// engine's `Repair` says. Repairs are always synchronous calls.
    pub async fn answer(
        &self,
        sample: &Sample,
        response: LlmResponse,
        latency: Option<Duration>,
    ) -> Result<Answer, AskError> {
        let mut static_left = self.repair.static_repairs();
        let mut execution_left = self.repair.max_repairs();
        // The last candidate whose values were fed back.
        let mut corrected: Option<Query> = None;
        let mut values_left = if self.value_correction {
            MAX_VALUE_CORRECTIONS
        } else {
            0
        };
        // Built at the first repair: most answers need none.
        let mut request: Option<LlmRequest> = None;
        let mut repairs = Vec::new();
        let mut text = response.text.clone();
        let mut truncated = response.truncated;
        // The candidate's, below.
        let mut answer_fields;
        let (mut query, mut rows, mut check_problems) = loop {
            let candidate = self.parse(&text, truncated);
            answer_fields = match &candidate {
                Ok((_, fields)) if self.answer_fields => fields.clone(),
                _ => None,
            };
            let candidate = candidate.map(|(query, _)| query);
            let check_problems = match &candidate {
                Ok(query) if self.repair.checks() => {
                    self.check(sample, query, answer_fields.as_deref())?
                }
                _ => Vec::new(),
            };
            // The candidate's outcome, once it has run.
            let mut ran = None;
            let (kind, problems) = if !check_problems.is_empty() && static_left > 0 {
                static_left -= 1;
                (RepairKind::StaticCheck, check_problems)
            } else {
                let (query, rows) = match candidate {
                    Ok(query) => {
                        let rows = self.execute(&sample.db_id, &query).await?;
                        (Some(query), rows)
                    }
                    Err(e) => (None, Err(e)),
                };
                let repair = match (&query, &rows) {
                    (_, Err(e @ AnswerError::Mongo(_))) if execution_left > 0 => {
                        execution_left -= 1;
                        let problem = Problem {
                            kind: RepairKind::Execution.name().to_string(),
                            code: e.code(),
                            message: e.to_string(),
                        };
                        (RepairKind::Execution, vec![problem])
                    }
                    // The same pipeline again: the model kept the value, as
                    // the feedback allows.
                    (Some(query), Ok(_))
                        if values_left > 0 && corrected.as_ref() != Some(query) =>
                    {
                        let missing = self.missing_values(&sample.db_id, query).await?;
                        if missing.is_empty() {
                            break (Some(query.clone()), rows, check_problems);
                        }
                        values_left -= 1;
                        corrected = Some(query.clone());
                        (RepairKind::ValueCorrection, missing)
                    }
                    _ => break (query, rows, check_problems),
                };
                ran = Some((query, rows, check_problems));
                repair
            };
            if request.is_none() {
                request = Some(self.request(sample)?);
            }
            let request = request.as_mut().expect("just built");
            request.turns.push(Turn {
                reply: text.clone(),
                feedback: feedback(kind, &problems),
            });
            // No room for another exchange: the candidate stands as it is.
            if self.overflow_answer(request).is_some() {
                request.turns.pop();
                match ran {
                    Some(outcome) => break outcome,
                    None => {
                        (static_left, execution_left, values_left) = (0, 0, 0);
                        continue;
                    }
                }
            }
            let (repaired, latency) = self.call(request).await?;
            text = repaired.text.clone();
            truncated = repaired.truncated;
            repairs.push(RepairRound {
                kind,
                problems,
                reply: repaired.text,
                usage: repaired.usage,
                latency,
                review: None,
            });
        };
        if self.result_review
            && let (Some(reviewed), Ok(result)) = (&query, &rows)
        {
            let request = match request {
                Some(request) => request,
                None => self.request(sample)?,
            };
            if let Some((round, replacement)) =
                self.review(sample, request, text, reviewed, result).await?
            {
                repairs.push(round);
                if let Some(new) = replacement {
                    // Not repaired: what the check finds is recorded.
                    if self.repair.checks() {
                        check_problems =
                            self.check(sample, &new.query, new.answer_fields.as_deref())?;
                    }
                    query = Some(new.query);
                    rows = Ok(new.rows);
                    answer_fields = new.answer_fields;
                }
            }
        }
        let unchecked = match &query {
            Some(query) if self.repair.checks() => Pipeline::parse(&query.pipeline).unchecked(),
            _ => Vec::new(),
        };
        let answer_rows = match (&query, &rows, &answer_fields) {
            (Some(query), Ok(_), Some(fields)) => Some(
                self.execute(&sample.db_id, &answer::deliver(query, fields))
                    .await?,
            ),
            _ => None,
        };
        Ok(Answer {
            reply: response.text,
            usage: response.usage,
            latency,
            query,
            rows,
            repairs,
            check_problems,
            unchecked,
            answer_fields,
            answer_rows,
        })
    }

    /// Shows the model the `result` of `reviewed`, the candidate `text` holds,
    /// and runs the pipeline it replies with, if that is another one. The
    /// round, with the replacement when there is one; `None` when there is
    /// no room for another exchange.
    async fn review(
        &self,
        sample: &Sample,
        mut request: LlmRequest,
        text: String,
        reviewed: &Query,
        result: &[Document],
    ) -> Result<Option<(RepairRound, Option<Replacement>)>, AskError> {
        request.turns.push(Turn {
            reply: text,
            feedback: review::feedback(result),
        });
        if self.overflow_answer(&request).is_some() {
            return Ok(None);
        }
        let (response, latency) = self.call(&request).await?;
        let (outcome, replacement) = match self.parse(&response.text, response.truncated) {
            Err(e) => (ReviewOutcome::Failed(e), None),
            Ok((query, _)) if same_query(&query, reviewed) => (ReviewOutcome::Kept, None),
            Ok((query, fields)) => match self.execute(&sample.db_id, &query).await? {
                Err(e) => (ReviewOutcome::Failed(e), None),
                Ok(rows) => {
                    let replacement = Replacement {
                        query,
                        rows,
                        answer_fields: fields.filter(|_| self.answer_fields),
                    };
                    (ReviewOutcome::Replaced(reviewed.clone()), Some(replacement))
                }
            },
        };
        let round = RepairRound {
            kind: RepairKind::ResultReview,
            problems: Vec::new(),
            reply: response.text,
            usage: response.usage,
            latency,
            review: Some(outcome),
        };
        Ok(Some((round, replacement)))
    }

    /// The candidate in `text`, with the answer fields it lists.
    fn parse(
        &self,
        text: &str,
        truncated: bool,
    ) -> Result<(Query, Option<Vec<String>>), AnswerError> {
        if truncated {
            return Err(AnswerError::Truncated(self.max_tokens()));
        }
        let parsed = parse_reply(text)?;
        let query = Query {
            collection: parsed.collection,
            pipeline: parsed.pipeline,
        };
        Ok((query, parsed.answer_fields))
    }

    /// The static check of `query` against the official description of the
    /// sample's database, then of the answer fields it lists against its
    /// output.
    fn check(
        &self,
        sample: &Sample,
        query: &Query,
        answer_fields: Option<&[String]>,
    ) -> Result<Vec<Problem>, AskError> {
        let schema = {
            let mut cache = self.schemas.lock().unwrap();
            match cache.get(&sample.db_id) {
                Some(schema) => schema.clone(),
                None => {
                    let fields = self
                        .dataset
                        .official_field_types(&sample.split, &sample.db_id)?;
                    let schema = Arc::new(Schema::from_official(&fields));
                    cache.insert(sample.db_id.clone(), schema.clone());
                    schema
                }
            }
        };
        let pipeline = Pipeline::parse(&query.pipeline);
        let mut errors = pipeline.check(&query.collection, &schema);
        if let Some(fields) = answer_fields {
            errors.extend(pipeline.check_answer_fields(&query.collection, &schema, fields));
        }
        Ok(errors
            .into_iter()
            .map(|e| Problem {
                kind: e.kind.name().to_string(),
                code: None,
                message: e.message,
            })
            .collect())
    }

    /// The literals of `query` that no document has, each with the values
    /// closest to it.
    async fn missing_values(&self, db_id: &str, query: &Query) -> Result<Vec<Problem>, AskError> {
        let literals = values::literals(&query.collection, &Pipeline::parse(&query.pipeline));
        let missing = values::missing(&self.mongo.database(db_id), literals)
            .await
            .map_err(AskError::Database)?;
        Ok(missing
            .into_iter()
            .map(|m| {
                let quoted: Vec<String> = m.closest.iter().map(|v| quote(v)).collect();
                Problem {
                    kind: "missing_value".to_string(),
                    code: None,
                    message: format!(
                        "no {} document has {} in {}; the closest values there are {}",
                        m.literal.collection,
                        quote(&m.literal.value),
                        m.literal.path,
                        quoted.join(", ")
                    ),
                }
            })
            .collect())
    }

    /// The outer error is the database failing; the inner one is the query
    /// failing, which is the model's answer being wrong.
    pub(crate) async fn execute(
        &self,
        db_id: &str,
        query: &Query,
    ) -> Result<Result<Vec<Document>, AnswerError>, AskError> {
        // The `mqlc` database user is read-only too; this check fails fast and
        // also covers connections made with a more privileged user.
        if let Some(stage) = query
            .pipeline
            .iter()
            .flat_map(|s| s.keys())
            .find(|k| WRITE_STAGES.contains(&k.as_str()))
        {
            return Ok(Err(AnswerError::WriteStage(stage.clone())));
        }
        let rows = async {
            self.mongo
                .database(db_id)
                .collection::<Document>(&query.collection)
                .aggregate(query.pipeline.clone())
                .max_time(QUERY_TIMEOUT)
                .await?
                .try_collect()
                .await
        }
        .await;
        match rows {
            Ok(rows) => Ok(Ok(rows)),
            Err(e) if is_unavailable(&e) => Err(AskError::Database(e)),
            Err(e) => Ok(Err(AnswerError::Mongo(e))),
        }
    }
}

/// A candidate that ran and takes the place of the one reviewed.
struct Replacement {
    query: Query,
    rows: Vec<Document>,
    answer_fields: Option<Vec<String>>,
}

/// Whether two queries are written the same, key order included: `Document`'s
/// own equality ignores it, but a `$sort` does not.
fn same_query(a: &Query, b: &Query) -> bool {
    a.collection == b.collection
        && a.pipeline.len() == b.pipeline.len()
        && a.pipeline
            .iter()
            .zip(&b.pipeline)
            .all(|(a, b)| a.to_string() == b.to_string())
}

/// The user turn that asks for a repair.
fn feedback(kind: RepairKind, problems: &[Problem]) -> String {
    let correct = "Correct it and reply with the whole answer again, in the same format.";
    let (what, ask) = match kind {
        RepairKind::StaticCheck => (
            "The pipeline in your reply does not fit the MongoDB schema description",
            correct,
        ),
        RepairKind::Execution => ("Running the pipeline in your reply failed", correct),
        RepairKind::ValueCorrection => (
            "Values in the pipeline in your reply do not occur in the database",
            "If the question means one of these values, use it and reply with the whole answer \
             again, in the same format. If it means a value that is not in the data, reply with \
             the same answer again.",
        ),
        RepairKind::ResultReview => unreachable!("a review's feedback is `review::feedback`"),
    };
    let list: Vec<String> = problems
        .iter()
        .map(|p| format!("- {}", p.message))
        .collect();
    format!("{what}:\n{}\n\n{ask}", list.join("\n"))
}

/// `value` as a JSON string, the way the pipeline writes it.
fn quote(value: &str) -> String {
    serde_json::Value::from(value).to_string()
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn one() -> u32 {
    1
}

fn is_one(n: &u32) -> bool {
    *n == 1
}

/// Tokens of prompt text, at 3 bytes a token. That overestimates (English
/// runs near 4), so a prompt near the context limit is skipped rather than
/// silently truncated.
pub fn estimate_tokens(text: &str) -> u64 {
    text.len().div_ceil(3) as u64
}

/// Errors that say nothing about the query: the server is unreachable or
/// rejects our credentials.
pub(crate) fn is_unavailable(e: &mongodb::error::Error) -> bool {
    use mongodb::error::ErrorKind;
    matches!(
        *e.kind,
        ErrorKind::ServerSelection { .. }
            | ErrorKind::Io(_)
            | ErrorKind::ConnectionPoolCleared { .. }
            | ErrorKind::Authentication { .. }
            | ErrorKind::DnsResolve { .. }
    )
}
