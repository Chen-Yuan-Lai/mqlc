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
use crate::enrich::{EnrichedBy, EnrichedMdl};
use crate::ir::{Pipeline, Schema};
use crate::llm::{
    Effort, HostRun, LlmClient, LlmError, LlmRequest, LlmResponse, Thinking, ThinkingKind, Turn,
    Usage, with_retries,
};
use crate::mdl::{MdlError, MdlProject};
use crate::reply::{ParseError, parse_reply};
use crate::rules::Rules;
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

/// Failures that leave no model answer to record.
#[derive(Debug, thiserror::Error)]
pub enum AskError {
    #[error(transparent)]
    Dataset(#[from] DatasetError),
    /// The arm's knowledge is missing or broken: a setup failure, like a
    /// missing dataset file.
    #[error("cannot load knowledge: {0}")]
    Knowledge(#[from] MdlError),
    /// A human MDL of a database outside the train split: human knowledge
    /// may only be written on train (ADR 0006).
    #[error(
        "refusing the human MDL of {db_id} ({split}): human knowledge may only be written for train databases"
    )]
    Leakage { db_id: String, split: String },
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
    /// The host used up its agent turns and never replied (experiment E).
    #[error("the host stopped at its limit of {0} turns without a reply")]
    HostOutOfTurns(u32),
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
            Self::HostOutOfTurns(_) => "max_turns",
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
}

impl RepairKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::StaticCheck => "static_check",
            Self::Execution => "execution",
            Self::ValueCorrection => "value_correction",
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

/// One repair: what was wrong with the candidate before it, and the reply
/// the feedback got.
#[derive(Debug, Clone)]
pub struct RepairRound {
    pub kind: RepairKind,
    pub problems: Vec<Problem>,
    pub reply: String,
    pub usage: Usage,
    pub latency: Duration,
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
    /// In order; the last one's reply is the candidate above.
    pub repairs: Vec<RepairRound>,
    /// What the static check still finds in the candidate above, which ran
    /// anyway once the static repairs were used up.
    pub check_problems: Vec<Problem>,
    /// Under the IR arm, what the check could not read in the candidate
    /// above (`Unsupported`, as in `ir-coverage`): it checked nothing there
    /// or after it.
    pub unchecked: Vec<String>,
    /// What the host did, when the model answered as one (experiment E).
    pub host: Option<HostRun>,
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
    /// Absent from manifests written before thinking could be turned on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<u32>,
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
    /// The system prompt opens the user turn instead of going as the system
    /// prompt (#19). Absent from manifests written before it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub single_message: bool,
    /// Whether literals no document has are fed back with the closest values
    /// (#13). Absent from manifests written before it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub value_correction: bool,
    /// The general rules that follow the system prompt (#24). Absent when
    /// there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Rules>,
    /// Whether the model lists its answer fields (#26). Absent from
    /// manifests written before it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub answer_fields: bool,
    /// Candidates per question, voted between when more than one (#28).
    /// Absent when 1, as in manifests written before it existed.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub candidates: u32,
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

/// An MDL rendered for the prompt, and who wrote its instructions if it is
/// an enriched MDL.
#[derive(Debug, Clone)]
struct LoadedMdl {
    text: String,
    enriched_by: Option<EnrichedBy>,
}

/// The MCP servers a host gets (the arms of experiment E).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTools {
    /// The official MongoDB MCP server, read-only.
    Official,
    /// The official server and `mqlc-mcp`.
    OfficialMqlc,
}

impl McpTools {
    /// The arm's name in records and manifests.
    pub fn name(self) -> &'static str {
        match self {
            Self::Official => "mcp-official",
            Self::OfficialMqlc => "mcp-official-mqlc",
        }
    }
}

/// Where the schema knowledge in the prompt comes from (experiment A).
#[derive(Debug, Clone, PartialEq)]
pub enum Arm {
    /// The official schema description, the paper's baseline.
    Official,
    /// The official schema description with each field rewritten to the keys
    /// the official prompt names (`data_type` as `data_format`, no
    /// `required`): a guess at how the paper sent it (#5).
    OfficialPromptKeys,
    /// The official schema description with each collection in a
    /// `<collection name="...">` tag instead of under a `Collection:` header
    /// (#19).
    OfficialTagged,
    /// The auto MDL that `mqlc profile` wrote to `dir/<db_id>/`, in place of
    /// the official description.
    AutoMdl { dir: PathBuf },
    /// The official schema description with that auto MDL merged into it
    /// field by field (`MdlProject::render_with_official`).
    OfficialAutoMdl { dir: PathBuf },
    /// A human MDL (an auto MDL a person added descriptions, formulas and
    /// instructions to) in `dir/<db_id>/`, in place of the official
    /// description. Train databases only.
    HumanMdl { dir: PathBuf },
    /// The official schema description with that human MDL merged into it.
    OfficialHumanMdl { dir: PathBuf },
    /// The official schema description with the enriched MDL that
    /// `mqlc enrich` wrote to `dir/<db_id>/` merged into it: an auto MDL plus
    /// instructions an LLM wrote without seeing any question (experiment F3).
    OfficialEnrichedMdl { dir: PathBuf },
    /// The official schema description with the sample's `mongodb_evidence`,
    /// the paper's "external knowledge": the upper bound of experiment A. A
    /// sample without evidence gets the official prompt unchanged.
    OfficialEvidence,
    /// The official schema description with the auto MDL in `dir/<db_id>/`
    /// merged into it, as `OfficialAutoMdl`, and the sample's
    /// `mongodb_evidence`, as `OfficialEvidence` (experiment F7).
    OfficialAutoMdlEvidence { dir: PathBuf },
    /// No schema knowledge in the prompt: a host looks the database up with
    /// these MCP tools (experiment E, ADR 0015).
    Mcp(McpTools),
}

impl Arm {
    /// The directory of the arm's MDL projects, if it uses any.
    pub fn mdl_dir(&self) -> Option<&Path> {
        match self {
            Self::AutoMdl { dir }
            | Self::OfficialAutoMdl { dir }
            | Self::OfficialAutoMdlEvidence { dir }
            | Self::HumanMdl { dir }
            | Self::OfficialHumanMdl { dir }
            | Self::OfficialEnrichedMdl { dir } => Some(dir),
            _ => None,
        }
    }

    /// Whether the arm sends each sample's `mongodb_evidence`.
    fn sends_evidence(&self) -> bool {
        matches!(
            self,
            Self::OfficialEvidence | Self::OfficialAutoMdlEvidence { .. }
        )
    }

    /// The arm's name in records and manifests.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Official => "official",
            Self::OfficialPromptKeys => "official-prompt-keys",
            Self::OfficialTagged => "official-tagged",
            Self::AutoMdl { .. } => "auto-mdl",
            Self::OfficialAutoMdl { .. } => "official-auto-mdl",
            Self::HumanMdl { .. } => "human-mdl",
            Self::OfficialHumanMdl { .. } => "official-human-mdl",
            Self::OfficialEnrichedMdl { .. } => "official-enriched-mdl",
            Self::OfficialEvidence => "official-evidence",
            Self::OfficialAutoMdlEvidence { .. } => "official-auto-mdl-evidence",
            Self::Mcp(tools) => tools.name(),
        }
    }
}

pub struct Engine<L> {
    llm: L,
    mongo: Client,
    dataset: Dataset,
    arm: Arm,
    temperature: Option<f32>,
    single_message: bool,
    thinking: Thinking,
    effort: Option<Effort>,
    repair: Repair,
    value_correction: bool,
    rules: Option<Rules>,
    answer_fields: bool,
    candidates: u32,
    /// Rendered MDL per database, loaded once so every prompt of a run
    /// matches the hash in its manifest.
    mdl: Mutex<HashMap<String, LoadedMdl>>,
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
            single_message: false,
            thinking: Thinking::Default,
            effort: None,
            repair: Repair::Off,
            value_correction: false,
            rules: None,
            answer_fields: false,
            candidates: 1,
            mdl: Mutex::default(),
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

    /// Sends the system prompt at the start of the user turn, before the
    /// schema block, and no system prompt.
    pub fn with_single_message(mut self, single_message: bool) -> Self {
        self.single_message = single_message;
        self
    }

    /// A budget gets its tokens on top of the reply's own room, and
    /// adaptive thinking `llm::ADAPTIVE_THINKING_TOKENS`.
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

    /// Appends the rules' text to the system prompt, after a blank line.
    pub fn with_rules(mut self, rules: Option<Rules>) -> Self {
        self.rules = rules;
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
            thinking: matches!(self.thinking, Thinking::Budget(_) | Thinking::Adaptive),
            thinking_budget: match self.thinking {
                Thinking::Budget(budget) => Some(budget),
                _ => None,
            },
            thinking_type: self.thinking.kind(),
            effort: self.effort,
            knowledge_mode: "full".to_string(),
            ir: self.repair.checks(),
            max_repairs: self.repair.max_repairs(),
            single_message: self.single_message,
            value_correction: self.value_correction,
            rules: self.rules,
            answer_fields: self.answer_fields,
            candidates: self.candidates,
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
            host: None,
            answer_fields: None,
            answer_rows: None,
        })
    }

    /// A hash per database of the knowledge the arm sends for it, recorded in
    /// run manifests so a run does not resume on different knowledge: the
    /// schema knowledge as sent, plus each question's evidence for the
    /// evidence arm and the official description the IR arm checks against.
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
                if self.repair.checks() {
                    knowledge.push_str("\n\nStatic check:\n");
                    knowledge.push_str(&self.dataset.schema_description(split, db_id)?);
                }
                Ok((db_id.to_string(), sha256(knowledge.as_bytes())))
            })
            .collect()
    }

    /// Who wrote the instructions of the enriched MDL sent for each database,
    /// and at what cost; empty unless the arm sends an enriched MDL.
    pub fn enrichments<'a>(
        &self,
        db_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeMap<String, EnrichedBy>, AskError> {
        if !matches!(self.arm, Arm::OfficialEnrichedMdl { .. }) {
            return Ok(BTreeMap::new());
        }
        db_ids
            .into_iter()
            .map(|db_id| {
                let by = self.loaded_mdl(db_id)?.enriched_by;
                Ok((
                    db_id.to_string(),
                    by.expect("an enriched MDL loads with its record"),
                ))
            })
            .collect()
    }

    /// The schema knowledge the arm sends for every question on `db_id`.
    fn schema(&self, split: &str, db_id: &str) -> Result<String, AskError> {
        Ok(match &self.arm {
            Arm::Official | Arm::OfficialEvidence => {
                self.dataset.schema_description(split, db_id)?
            }
            Arm::OfficialPromptKeys => self.dataset.prompt_keys_schema_description(split, db_id)?,
            Arm::OfficialTagged => self.dataset.tagged_schema_description(split, db_id)?,
            Arm::AutoMdl { .. }
            | Arm::OfficialAutoMdl { .. }
            | Arm::OfficialAutoMdlEvidence { .. }
            | Arm::HumanMdl { .. }
            | Arm::OfficialHumanMdl { .. }
            | Arm::OfficialEnrichedMdl { .. } => self.mdl(db_id)?,
            Arm::Mcp(_) => format!(
                "The MongoDB Schema Description is not given: look up the collections and \
                 fields of the database `{db_id}` with your tools."
            ),
        })
    }

    /// The MDL of `db_id`, rendered for the prompt as the arm sends it.
    fn mdl(&self, db_id: &str) -> Result<String, AskError> {
        Ok(self.loaded_mdl(db_id)?.text)
    }

    /// The MDL of `db_id` as the arm sends it, loaded once.
    fn loaded_mdl(&self, db_id: &str) -> Result<LoadedMdl, AskError> {
        let dir = self.arm.mdl_dir().expect("only an MDL arm renders an MDL");
        let mut cache = self.mdl.lock().unwrap();
        if let Some(loaded) = cache.get(db_id) {
            return Ok(loaded.clone());
        }
        let split = self.dataset.split_of(db_id).unwrap_or_default();
        if matches!(
            self.arm,
            Arm::HumanMdl { .. } | Arm::OfficialHumanMdl { .. }
        ) && split != "train"
        {
            return Err(AskError::Leakage {
                db_id: db_id.to_string(),
                split: split.to_string(),
            });
        }
        let (project, enriched_by) = match self.arm {
            Arm::OfficialEnrichedMdl { .. } => {
                let enriched = EnrichedMdl::load(&dir.join(db_id))?;
                (enriched.project, Some(enriched.enrichment.by()))
            }
            _ => (MdlProject::load(&dir.join(db_id))?, None),
        };
        let text = match &self.arm {
            Arm::OfficialAutoMdl { .. }
            | Arm::OfficialAutoMdlEvidence { .. }
            | Arm::OfficialHumanMdl { .. }
            | Arm::OfficialEnrichedMdl { .. } => {
                project.render_with_official(&self.dataset.official_fields(split, db_id)?)
            }
            _ => project.render(),
        };
        let loaded = LoadedMdl { text, enriched_by };
        cache.insert(db_id.to_string(), loaded.clone());
        Ok(loaded)
    }

    /// The LLM request that `ask` sends for `sample`.
    pub fn request(&self, sample: &Sample) -> Result<LlmRequest, AskError> {
        let prompt = self.dataset.prompt();
        let schema = self.schema(&sample.split, &sample.db_id)?;
        // Sent as written: 48 evidences start or end with whitespace.
        let evidence = Some(sample.mongodb_evidence.as_str())
            .filter(|e| self.arm.sends_evidence() && !e.trim().is_empty());
        let mut system = prompt.system.clone();
        if let Some(rules) = self.rules {
            system = format!("{system}\n\n{}", rules.text());
        }
        if self.answer_fields {
            system = format!("{system}\n\n{}", answer::PROMPT);
        }
        let (system, context) = if let Arm::Mcp(_) = self.arm {
            // No schema block: the note in its place says where to look.
            (system, schema)
        } else if self.single_message {
            (
                String::new(),
                format!("{system}\n\n{}", prompt.schema_block(&schema)),
            )
        } else {
            (system, prompt.schema_block(&schema))
        };
        Ok(LlmRequest {
            system,
            context,
            user: prompt.question_block(&sample.question, evidence),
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
        let mut out_of_turns = response.host.as_ref().and_then(|h| h.out_of_turns);
        // The candidate's, below.
        let mut answer_fields;
        let (query, rows, check_problems) = loop {
            let candidate = match out_of_turns.take() {
                Some(turns) => Err(AnswerError::HostOutOfTurns(turns)),
                None => self.parse(&text, truncated),
            };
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
            });
        };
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
            host: response.host,
            answer_fields,
            answer_rows,
        })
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
    async fn execute(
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
