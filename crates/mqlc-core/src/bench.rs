//! `mqlc bench`: answer a set of samples and append one record per answer
//! to `results.jsonl` in a run directory, either one call at a time or
//! through the asynchronous batch API. [`replay`] feeds a finished run's
//! replies to an engine with other settings, and [`revote`] takes a finished
//! run's vote again with the current grouping; neither calls an LLM.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mongodb::bson::{Bson, Document};
use serde::{Deserialize, Serialize};

use crate::dataset::Sample;
use crate::engine::{
    Answer, AnswerError, AskError, Engine, Problem, Query, RepairKind, ReviewOutcome, Settings,
    Voted,
};
use crate::llm::{
    ANTHROPIC_CONTEXT_WINDOW, BatchPoll, LlmClient, LlmError, LlmRequest, LlmResponse, Usage,
    with_retries,
};
use crate::pricing;
use crate::vote::{self, Ballot};

const RESULTS: &str = "results.jsonl";
/// Written by `score.py`.
const SCORES: &str = "scores.jsonl";
const MANIFEST: &str = "manifest.json";
/// Batches submitted for the run, so a later invocation collects them.
const BATCHES: &str = "batches.json";

#[derive(Debug, thiserror::Error)]
pub enum BenchError {
    #[error("cannot use run directory {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "{path} was started with a different configuration; use a new run directory\n  was: {was}\n  now: {now}"
    )]
    ConfigMismatch {
        path: PathBuf,
        was: String,
        now: String,
    },
    #[error("{path} is not a valid manifest: {source}")]
    BadManifest {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{path} is not a valid batch list: {source}")]
    BadBatches {
        path: PathBuf,
        source: serde_json::Error,
    },
    /// The arm's knowledge is missing or broken, found before anything is asked.
    #[error(transparent)]
    Knowledge(#[from] AskError),
    /// A replay stopped: the database is unavailable or the knowledge broken.
    #[error("cannot replay: {0}")]
    Replay(AskError),
    /// A run whose answers were repaired, value-corrected or reviewed: its records and
    /// scores are of the last reply, not the first one a replay feeds in.
    #[error(
        "{path} was answered with repairs, value correction or result review; replay a run without them"
    )]
    RepairedRun { path: PathBuf },
    /// A revote stopped: the database is unavailable.
    #[error("cannot revote: {0}")]
    Revote(AskError),
    /// A run of one candidate per sample: it has no vote to take again.
    #[error("{path} has one candidate per sample: there is no vote to take again")]
    NoVote { path: PathBuf },
    /// A sample with fewer records than the run's candidates.
    #[error("{path} has {found} of {candidates} candidates of {sample_id}; finish the run first")]
    IncompleteRun {
        path: PathBuf,
        sample_id: String,
        found: usize,
        candidates: u32,
    },
    /// A recorded pipeline that is not an array of stages in Extended JSON.
    #[error("{path}: the pipeline of {sample_id} candidate {candidate} is not an array of stages")]
    BadPipeline {
        path: PathBuf,
        sample_id: String,
        candidate: u32,
    },
    /// A revote writes a new run directory, never into one in use.
    #[error("{path} already holds a run; revote into a new run directory")]
    RunExists { path: PathBuf },
    #[error("{path} line {line} is not a valid record: {source}")]
    Corrupt {
        path: PathBuf,
        line: usize,
        source: serde_json::Error,
    },
}

/// One line of `results.jsonl`: one candidate answer to one sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub arm: String,
    pub model: String,
    pub sample_id: String,
    pub candidate: u32,
    pub db_id: String,
    pub collection: Option<String>,
    /// Canonical Extended JSON, so scoring sees the exact BSON types.
    pub pipeline: Option<serde_json::Value>,
    pub row_count: Option<usize>,
    pub error: Option<RecordError>,
    /// Every call's, repairs included.
    pub usage: Usage,
    /// `None` for batch answers.
    pub latency_ms: Option<u64>,
    /// Answered through the batch API, at its discount.
    #[serde(default)]
    pub batch: bool,
    /// Every call's, repairs included.
    pub cost_usd: Option<f64>,
    /// The reply to the question. When repaired, `collection`, `pipeline`,
    /// `row_count` and `error` are of the last repair's reply, unless that
    /// is a result review that did not replace the pipeline.
    pub reply: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repairs: Vec<RepairRecord>,
    /// What the static check still found in the pipeline, which ran anyway.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_errors: Vec<RecordError>,
    /// Under the IR arm, the stages, operators and forms of the pipeline
    /// that the static check could not read, so did not check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchecked: Vec<String>,
    /// The answer fields the pipeline lists (#26). Absent when it lists
    /// none: every output field answers, and `pipeline` is the only output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_fields: Option<Vec<String>>,
    /// The query handed to the user: `pipeline` ending in a `$project` of
    /// the answer fields, scored beside it (ADR 0016).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_pipeline: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_row_count: Option<usize>,
    /// Whether the vote picked this candidate (#28, ADR 0017). Absent from
    /// runs of one candidate per sample, which have no vote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voted: Option<bool>,
    /// The candidate's group in the vote: candidates of one group delivered
    /// the same rows. Absent when it did not run, or the run has no vote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_group: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordError {
    /// `truncated`, `parse`, `write_stage` or `execution`; for a static
    /// check, `unknown_collection`, `unknown_field`, `type_mismatch` or
    /// `unwind_non_array`; for a value correction, `missing_value`.
    pub kind: String,
    /// For `execution`, the server's name for the error (`TypeMismatch`,
    /// ...). Absent from records written before #12.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
}

/// One repair, value correction or result review: the errors fed back, if any,
/// and the reply. Always a synchronous call, at the full price.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepairRecord {
    /// `static_check`, `execution`, `value_correction` or `result_review`.
    pub kind: String,
    /// Empty for a result review.
    pub errors: Vec<RecordError>,
    pub usage: Usage,
    pub latency_ms: u64,
    pub cost_usd: Option<f64>,
    pub reply: String,
    /// What a result review did; absent from the other kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewRecord>,
}

/// What a result review did to the candidate (ADR 0022).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "lowercase")]
pub enum ReviewRecord {
    /// The reply had the same pipeline.
    Kept,
    /// The record's pipeline is the reply's; this is the one before it.
    Replaced {
        collection: String,
        /// Canonical Extended JSON, as `Record::pipeline`.
        pipeline: serde_json::Value,
    },
    /// The reply's pipeline did not run, or it had none: the record's is the
    /// one before it.
    Failed { error: RecordError },
}

impl ReviewRecord {
    fn of(outcome: &ReviewOutcome) -> Self {
        match outcome {
            ReviewOutcome::Kept => Self::Kept,
            ReviewOutcome::Replaced(before) => Self::Replaced {
                collection: before.collection.clone(),
                pipeline: canonical(&before.pipeline),
            },
            ReviewOutcome::Failed(e) => Self::Failed {
                error: RecordError::of(e),
            },
        }
    }
}

impl RecordError {
    fn of(e: &AnswerError) -> Self {
        Self {
            kind: e.kind().to_string(),
            code: e.code(),
            message: e.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    /// Answered in this invocation.
    pub completed: usize,
    /// Already answered by an earlier invocation.
    pub skipped: usize,
    /// Of the samples asked for, how many still have no answer.
    pub remaining: usize,
    /// Why the run stopped early, if it did.
    pub stopped: Option<String>,
    /// Cost of every record in the run so far, earlier invocations included.
    pub cost_usd: f64,
    /// Records in the run whose model has no known price, so are not in
    /// `cost_usd`.
    pub unpriced: usize,
    /// A submitted batch still processing; rerun to collect it.
    pub pending_batch: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// One call per sample, answered as it goes.
    #[default]
    Sync,
    /// Every unanswered sample in one batch, or several when they exceed the
    /// backend's size limit, at half price; answers arrive when the batches
    /// end (usually within an hour, at most 24).
    Batch,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub mode: Mode,
    /// Stop asking once the runs next to this one (every run directory under
    /// the same parent, this one included) have together cost this much.
    pub spend_limit_usd: Option<f64>,
    /// Stop asking once this run has cost this much, whatever the others did.
    pub budget_usd: Option<f64>,
    /// Batch mode: how often to check a pending batch until it ends. `None`
    /// returns after one check, with the batch in `Summary::pending_batch`.
    pub batch_poll: Option<Duration>,
    /// The draw `samples` came from, recorded in the manifest.
    pub draw: Option<Draw>,
}

/// Questions drawn at random from those a run selects: the
/// same seed draws the same questions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draw {
    pub size: usize,
    pub seed: u64,
}

impl Draw {
    /// `size` of `samples`, in the order drawn: a Fisher-Yates shuffle on
    /// SplitMix64, written out so that a seed draws the same questions
    /// whatever crate versions are in the lock file.
    pub fn apply(self, mut samples: Vec<Sample>) -> Vec<Sample> {
        let mut state = self.seed;
        let mut next = || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let n = self.size.min(samples.len());
        for i in 0..n {
            let j = i + (next() % (samples.len() - i) as u64) as usize;
            samples.swap(i, j);
        }
        samples.truncate(n);
        samples
    }
}

/// What `run` reports as it goes.
#[derive(Debug, Clone, Copy)]
pub enum Progress<'a> {
    Answered(&'a Record),
    /// The batch is still processing; `run` waits for it if asked to.
    BatchPending(&'a str),
}

/// `manifest.json`: what a run measures, fixed at its first invocation, plus
/// one entry per invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub config: RunConfig,
    pub invocations: Vec<Invocation>,
    /// For a run written by [`revote`]: the run its records were copied from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revote: Option<RevoteSource>,
}

/// Where a revoted run came from, and how it grouped the candidates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RevoteSource {
    /// The source run directory, as given.
    pub from: String,
    /// [`vote::GROUPING`]. It, not the copied `config.grouping`, is how the
    /// run's votes were taken.
    pub grouping: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunConfig {
    pub arm: String,
    pub model: String,
    /// Absent from manifests written before other backends existed.
    #[serde(default = "anthropic")]
    pub backend: String,
    #[serde(default = "anthropic_context_window")]
    pub context_window: u32,
    #[serde(flatten)]
    pub settings: Settings,
    pub prompt_hash: String,
    /// Hash of the arm's knowledge per database. A rerun may add databases
    /// but not change one. Absent from runs of the official description
    /// started before #10, which a rerun fills in.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub knowledge: BTreeMap<String, String>,
    /// The draw the run's questions came from, if any (`Options::draw`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw: Option<Draw>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Invocation {
    pub started_at: String,
    pub mqlc_version: String,
    /// The API's base URL, which may change between invocations (a local
    /// server on another port) without changing what the run measures.
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub mode: Mode,
    /// Where MDL projects and value indexes were read from, when the run
    /// uses any. Their content is fixed by `RunConfig::knowledge`; the directory may move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub knowledge_dir: Option<String>,
    pub samples: usize,
}

/// An entry of `batches.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SubmittedBatch {
    id: String,
    submitted_at: String,
    /// The samples asked, each with one request per candidate, named by
    /// `custom_id`.
    sample_ids: Vec<String>,
    collected_at: Option<String>,
}

/// A batch to submit: its requests and the samples they ask.
type Chunk = (Vec<(String, LlmRequest)>, Vec<String>);

/// The batch request of `candidate` of `sample_id`: the sample id, as before
/// runs had candidates, then `-<candidate>` after the first.
fn custom_id(sample_id: &str, candidate: u32) -> String {
    match candidate {
        0 => sample_id.to_string(),
        k => format!("{sample_id}-{k}"),
    }
}

/// `mqlc-core` version and the git commit it was built from.
pub fn version() -> String {
    format!(
        "{}+{}",
        env!("CARGO_PKG_VERSION"),
        option_env!("MQLC_GIT_SHA").unwrap_or("unknown")
    )
}

/// Answers every sample of `samples` not answered yet. In batch mode it
/// collects the run's submitted batches once they have ended, then submits
/// the samples still unanswered as new batches and waits for those too (or,
/// without `batch_poll`, returns the first as pending).
pub async fn run<L: LlmClient>(
    engine: &Engine<L>,
    run_dir: &Path,
    samples: &[Sample],
    options: &Options,
    on_progress: impl FnMut(Progress),
) -> Result<Summary, BenchError> {
    let io = |source| BenchError::Io {
        path: run_dir.to_path_buf(),
        source,
    };
    fs::create_dir_all(run_dir).map_err(io)?;
    let model = engine.llm().model().to_string();
    let arm = engine.arm().name().to_string();
    record_invocation(
        &run_dir.join(MANIFEST),
        RunConfig {
            arm: arm.clone(),
            model: model.clone(),
            backend: engine.llm().backend().to_string(),
            context_window: engine.llm().context_window(),
            settings: engine.settings(),
            prompt_hash: engine.dataset().prompt().hash().to_string(),
            knowledge: engine.knowledge_hashes(samples.iter().map(|s| s.db_id.as_str()))?,
            draw: options.draw,
        },
        Invocation {
            started_at: now(),
            mqlc_version: version(),
            endpoint: Some(engine.llm().endpoint().to_string()),
            mode: options.mode,
            knowledge_dir: engine.knowledge_dir().map(|d| d.display().to_string()),
            samples: samples.len(),
        },
    )?;
    let results_path = run_dir.join(RESULTS);
    let earlier = load_records(&results_path, engine.candidates())?;
    let mut rec = Recorder {
        file: open_append(&results_path).map_err(io)?,
        path: run_dir.to_path_buf(),
        arm,
        model,
        candidates: engine.candidates(),
        done: earlier.iter().map(Key::of).collect(),
        on_progress,
        summary: Summary {
            completed: 0,
            skipped: 0,
            remaining: 0,
            stopped: None,
            // `0.0 +`: an empty f64 sum is -0.0.
            cost_usd: 0.0 + earlier.iter().filter_map(|r| r.cost_usd).sum::<f64>(),
            unpriced: earlier.iter().filter(|r| r.cost_usd.is_none()).count(),
            pending_batch: None,
        },
    };
    rec.summary.skipped = samples.iter().filter(|s| rec.is_done(s)).count();
    let budget = Budget::new(run_dir, options);
    let batches_path = run_dir.join(BATCHES);

    let stopped = match options.mode {
        Mode::Sync => run_sync(engine, samples, &batches_path, &budget, &mut rec).await?,
        Mode::Batch => {
            run_batch(engine, samples, &batches_path, options, &budget, &mut rec).await?
        }
    };
    rec.summary.stopped = stopped;
    rec.summary.remaining = samples.iter().filter(|s| !rec.is_done(s)).count();
    Ok(rec.summary)
}

/// Returns why the run stopped early, if it did.
async fn run_sync<L: LlmClient>(
    engine: &Engine<L>,
    samples: &[Sample],
    batches_path: &Path,
    budget: &Budget,
    rec: &mut Recorder<impl FnMut(Progress)>,
) -> Result<Option<String>, BenchError> {
    if let Some(batch) = load_batches(batches_path)?
        .into_iter()
        .find(|b| b.collected_at.is_none())
    {
        return Ok(Some(format!(
            "batch {} is still pending in this run; collect it in batch mode first, \
             or its samples would be paid for twice",
            batch.id
        )));
    }
    for sample in samples {
        if rec.is_done(sample) {
            continue;
        }
        if let Some(reason) = budget.exceeded(rec.summary.cost_usd) {
            return Ok(Some(reason));
        }
        match engine.ask_candidates(sample).await {
            Ok(voted) => rec.write(sample, voted, false)?,
            // No answer to record: the API or the database is unavailable, or
            // the dataset is broken. A rerun picks up from this sample.
            Err(e) => return Ok(Some(e.to_string())),
        }
    }
    Ok(None)
}

/// Returns why the run stopped early, if it did.
async fn run_batch<L: LlmClient>(
    engine: &Engine<L>,
    samples: &[Sample],
    batches_path: &Path,
    options: &Options,
    budget: &Budget,
    rec: &mut Recorder<impl FnMut(Progress)>,
) -> Result<Option<String>, BenchError> {
    let mut batches = load_batches(batches_path)?;
    'pass: loop {
        let mut unanswered = Vec::new();
        for i in 0..batches.len() {
            if batches[i].collected_at.is_some() {
                continue;
            }
            let id = batches[i].id.clone();
            let items = match with_retries(|| engine.llm().poll_batch(&id)).await {
                Ok(BatchPoll::Ended(items)) => items,
                Ok(BatchPoll::InProgress) => {
                    (rec.on_progress)(Progress::BatchPending(&id));
                    match options.batch_poll {
                        Some(interval) => {
                            tokio::time::sleep(interval).await;
                            continue 'pass;
                        }
                        None => {
                            rec.summary.pending_batch = Some(id);
                            return Ok(None);
                        }
                    }
                }
                Err(e) => return Ok(Some(e.to_string())),
            };
            let mut outcomes: HashMap<_, _> = items
                .into_iter()
                .map(|i| (i.custom_id, i.outcome))
                .collect();
            'sample: for sample_id in &batches[i].sample_ids {
                let Some(sample) = engine.dataset().sample(sample_id) else {
                    continue;
                };
                if rec.is_done(sample) {
                    continue;
                }
                // A sample is recorded with all its candidates or not at all.
                let mut responses = Vec::new();
                for candidate in 0..engine.candidates() {
                    let id = custom_id(sample_id, candidate);
                    match outcomes.remove(&id) {
                        Some(Ok(response)) => responses.push(response),
                        Some(Err(reason)) => {
                            unanswered.push(format!("{id}: {reason}"));
                            continue 'sample;
                        }
                        None => {
                            unanswered.push(format!("{id}: missing from the results"));
                            continue 'sample;
                        }
                    }
                }
                let mut answers = Vec::new();
                for response in responses {
                    match engine.answer(sample, response, None).await {
                        Ok(answer) => answers.push(answer),
                        // A database failure leaves the batch uncollected, so
                        // a rerun answers from its results again.
                        Err(e) => return Ok(Some(e.to_string())),
                    }
                }
                rec.write(sample, Voted::of(answers), true)?;
            }
            batches[i].collected_at = Some(now());
            save_batches(batches_path, &batches)?;
        }
        // Like a failed call: nothing recorded, and a rerun asks again.
        if let Some(first) = unanswered.first() {
            return Ok(Some(format!(
                "{} batch requests got no answer (first: {first}); rerun to resubmit them",
                unanswered.len()
            )));
        }

        let unanswered: Vec<&Sample> = samples.iter().filter(|s| !rec.is_done(s)).collect();
        if unanswered.is_empty() {
            return Ok(None);
        }
        if let Some(reason) = budget.exceeded(rec.summary.cost_usd) {
            return Ok(Some(reason));
        }
        // Each batch within the backend's size limit, a sample's candidates
        // always in the same one.
        let limit = engine.llm().batch_bytes();
        let mut chunks: Vec<Chunk> = Vec::new();
        let mut bytes = 0;
        for sample in unanswered {
            let request = match engine.request(sample) {
                Ok(request) => request,
                Err(e) => return Ok(Some(e.to_string())),
            };
            // Every candidate is asked the same request, so all or none fit.
            if let Some(skipped) = engine.overflow_answer(&request) {
                let mut answers = vec![skipped];
                answers.extend(
                    (1..engine.candidates()).filter_map(|_| engine.overflow_answer(&request)),
                );
                rec.write(sample, Voted::of(answers), false)?;
                continue;
            }
            let size = request.text_bytes() * engine.candidates() as usize;
            if chunks.is_empty() || bytes + size > limit {
                chunks.push((Vec::new(), Vec::new()));
                bytes = 0;
            }
            bytes += size;
            let (requests, sample_ids) = chunks.last_mut().expect("a chunk was pushed");
            for candidate in 0..engine.candidates() {
                requests.push((custom_id(&sample.sample_id, candidate), request.clone()));
            }
            sample_ids.push(sample.sample_id.clone());
        }
        if chunks.is_empty() {
            return Ok(None);
        }
        // Each batch is saved once submitted, so a failure here leaves the
        // earlier ones to collect and the rest to submit on a rerun.
        for (requests, sample_ids) in chunks {
            let id = match with_retries(|| engine.llm().submit_batch(&requests)).await {
                Ok(id) => id,
                Err(e) => return Ok(Some(e.to_string())),
            };
            batches.push(SubmittedBatch {
                id,
                submitted_at: now(),
                sample_ids,
                collected_at: None,
            });
            save_batches(batches_path, &batches)?;
        }
    }
}

/// Appends records to `results.jsonl` and keeps the run's totals.
struct Recorder<F> {
    file: File,
    path: PathBuf,
    arm: String,
    model: String,
    /// Candidates per sample: a sample is done once all are recorded.
    candidates: u32,
    done: HashSet<Key>,
    on_progress: F,
    summary: Summary,
}

impl<F: FnMut(Progress)> Recorder<F> {
    /// Whether every candidate of `sample` is recorded.
    fn is_done(&self, sample: &Sample) -> bool {
        (0..self.candidates).all(|candidate| {
            self.done.contains(&Key {
                arm: self.arm.clone(),
                model: self.model.clone(),
                sample_id: sample.sample_id.clone(),
                candidate,
            })
        })
    }

    /// Records every candidate of `sample` in one write, so a kill leaves at
    /// most the last sample incomplete (see `load_records`).
    fn write(&mut self, sample: &Sample, voted: Voted, batch: bool) -> Result<(), BenchError> {
        let vote = (self.candidates > 1).then_some(&voted.vote);
        let records: Vec<Record> = voted
            .answers
            .into_iter()
            .enumerate()
            .map(|(i, answer)| {
                let mut record = self.record(sample, answer, i as u32, batch);
                if let Some(vote) = vote {
                    record.voted = Some(vote.chosen == i);
                    record.vote_group = vote.groups[i];
                }
                record
            })
            .collect();
        // One write per sample, flushed, so a kill loses at most the sample in
        // flight.
        let lines = lines(&records);
        let io = |source| BenchError::Io {
            path: self.path.clone(),
            source,
        };
        self.file.write_all(lines.as_bytes()).map_err(io)?;
        self.file.flush().map_err(io)?;
        for record in &records {
            match record.cost_usd {
                Some(c) => self.summary.cost_usd += c,
                None => self.summary.unpriced += 1,
            }
            self.done.insert(Key::of(record));
            (self.on_progress)(Progress::Answered(record));
            self.summary.completed += 1;
        }
        Ok(())
    }

    fn record(&self, sample: &Sample, answer: Answer, candidate: u32, batch: bool) -> Record {
        let problems = |problems: &[Problem]| -> Vec<RecordError> {
            problems
                .iter()
                .map(|p| RecordError {
                    kind: p.kind.clone(),
                    code: p.code.clone(),
                    message: p.message.clone(),
                })
                .collect()
        };
        let repairs: Vec<RepairRecord> = answer
            .repairs
            .iter()
            .map(|r| RepairRecord {
                kind: r.kind.name().to_string(),
                errors: problems(&r.problems),
                usage: r.usage,
                latency_ms: r.latency.as_millis() as u64,
                cost_usd: pricing::cost_usd(&self.model, &r.usage, false),
                reply: r.reply.clone(),
                review: r.review.as_ref().map(ReviewRecord::of),
            })
            .collect();
        // Nothing used costs nothing, priced model or not (a prompt that
        // was never sent).
        let first_cost = if answer.usage == Usage::default() {
            Some(0.0)
        } else {
            pricing::cost_usd(&self.model, &answer.usage, batch)
        };
        let cost_usd = first_cost.and_then(|first| {
            repairs
                .iter()
                .try_fold(first, |total, r| Some(total + r.cost_usd?))
        });
        Record {
            arm: self.arm.clone(),
            model: self.model.clone(),
            sample_id: sample.sample_id.clone(),
            candidate,
            db_id: sample.db_id.clone(),
            collection: answer.query.as_ref().map(|q| q.collection.clone()),
            pipeline: answer.query.as_ref().map(|q| canonical(&q.pipeline)),
            answer_pipeline: answer
                .answer_fields
                .as_ref()
                .and(answer.delivered_query())
                .map(|q| canonical(&q.pipeline)),
            answer_row_count: answer
                .answer_rows
                .as_ref()
                .and_then(|rows| rows.as_ref().ok().map(Vec::len)),
            answer_fields: answer.answer_fields.clone(),
            row_count: answer.rows.as_ref().ok().map(Vec::len),
            error: answer.rows.as_ref().err().map(RecordError::of),
            usage: answer.total_usage(),
            latency_ms: answer.latency.map(|l| l.as_millis() as u64),
            batch,
            cost_usd,
            check_errors: problems(&answer.check_problems),
            unchecked: answer.unchecked,
            reply: answer.reply,
            repairs,
            voted: None,
            vote_group: None,
        }
    }
}

/// `records` as lines of `results.jsonl`.
fn lines(records: &[Record]) -> String {
    let mut lines = String::new();
    for record in records {
        lines.push_str(&serde_json::to_string(record).expect("records serialize"));
        lines.push('\n');
    }
    lines
}

/// Canonical Extended JSON, so scoring sees the exact BSON types.
fn canonical(pipeline: &[Document]) -> serde_json::Value {
    Bson::Array(pipeline.iter().cloned().map(Bson::Document).collect()).into_canonical_extjson()
}

/// The spend limit over every run directory next to this one, and this run's
/// own budget.
struct Budget {
    root: PathBuf,
    /// What the other runs had cost when this invocation started.
    others_usd: f64,
    limit_usd: Option<f64>,
    run_budget_usd: Option<f64>,
}

impl Budget {
    fn new(run_dir: &Path, options: &Options) -> Self {
        let root = match run_dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        Self {
            others_usd: spent_by_other_runs(&root, run_dir),
            root,
            limit_usd: options.spend_limit_usd,
            run_budget_usd: options.budget_usd,
        }
    }

    /// Why the run must stop, if this run's cost reaches its budget or brings
    /// the total to the limit.
    fn exceeded(&self, run_cost_usd: f64) -> Option<String> {
        if let Some(budget) = self.run_budget_usd.filter(|budget| run_cost_usd >= *budget) {
            return Some(format!(
                "budget reached: this run has cost ${run_cost_usd:.2} (budget ${budget:.2}); \
                 review the spend, then raise the budget to continue"
            ));
        }
        let spent = self.others_usd + run_cost_usd;
        let limit = self.limit_usd.filter(|limit| spent >= *limit)?;
        Some(format!(
            "spend limit reached: runs under {} have cost ${spent:.2} (limit ${limit:.2}); \
             review the spend, then raise the limit to continue",
            self.root.display()
        ))
    }
}

fn anthropic() -> String {
    "anthropic".to_string()
}

fn anthropic_context_window() -> u32 {
    ANTHROPIC_CONTEXT_WINDOW
}

/// Total cost recorded by every run directory under `root` except
/// `run_dir`. Read-only, and lenient: another run may be writing its last line.
/// A revoted run's records are copies of its source's, so are not counted
/// again.
fn spent_by_other_runs(root: &Path, run_dir: &Path) -> f64 {
    #[derive(Deserialize)]
    struct Cost {
        cost_usd: Option<f64>,
    }
    let Ok(entries) = fs::read_dir(root) else {
        return 0.0;
    };
    entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name() != run_dir.file_name())
        .filter(|p| !read_manifest(p).is_ok_and(|m| m.revote.is_some()))
        .filter_map(|p| fs::read_to_string(p.join(RESULTS)).ok())
        .flat_map(|text| {
            text.lines()
                .filter_map(|l| serde_json::from_str::<Cost>(l).ok()?.cost_usd)
                .collect::<Vec<_>>()
        })
        .sum()
}

pub(crate) fn now() -> String {
    mongodb::bson::DateTime::now()
        .try_to_rfc3339_string()
        .expect("now is representable")
}

fn load_batches(path: &Path) -> Result<Vec<SubmittedBatch>, BenchError> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|source| BenchError::BadBatches {
            path: path.to_path_buf(),
            source,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(source) => Err(BenchError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn save_batches(path: &Path, batches: &[SubmittedBatch]) -> Result<(), BenchError> {
    let text = serde_json::to_string_pretty(batches).expect("batches serialize");
    fs::write(path, text + "\n").map_err(|source| BenchError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Creates the manifest, or checks that `config` matches the one the run was
/// started with, and appends this invocation.
fn record_invocation(
    path: &Path,
    config: RunConfig,
    invocation: Invocation,
) -> Result<(), BenchError> {
    let io = |source| BenchError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut manifest = match fs::read_to_string(path) {
        Ok(text) => {
            let manifest: Manifest =
                serde_json::from_str(&text).map_err(|source| BenchError::BadManifest {
                    path: path.to_path_buf(),
                    source,
                })?;
            let changed_knowledge = config
                .knowledge
                .iter()
                .any(|(db, hash)| manifest.config.knowledge.get(db).is_some_and(|h| h != hash));
            let without_knowledge = |c: &RunConfig| RunConfig {
                knowledge: BTreeMap::new(),
                ..c.clone()
            };
            if changed_knowledge
                || without_knowledge(&manifest.config) != without_knowledge(&config)
            {
                let show = |c: &RunConfig| serde_json::to_string(c).expect("config serializes");
                return Err(BenchError::ConfigMismatch {
                    path: path.to_path_buf(),
                    was: show(&manifest.config),
                    now: show(&config),
                });
            }
            let mut manifest = manifest;
            manifest.config.knowledge.extend(config.knowledge);
            manifest
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Manifest {
            config,
            invocations: Vec::new(),
            revote: None,
        },
        Err(e) => return Err(io(e)),
    };
    manifest.invocations.push(invocation);
    write_manifest(path, &manifest)
}

fn write_manifest(path: &Path, manifest: &Manifest) -> Result<(), BenchError> {
    let text = serde_json::to_string_pretty(manifest).expect("manifest serializes");
    fs::write(path, text + "\n").map_err(|source| BenchError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// The identity of a record: a rerun skips every key already in the file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    arm: String,
    model: String,
    sample_id: String,
    candidate: u32,
}

impl Key {
    fn of(r: &Record) -> Self {
        Self {
            arm: r.arm.clone(),
            model: r.model.clone(),
            sample_id: r.sample_id.clone(),
            candidate: r.candidate,
        }
    }
}

/// Reads every record in `path` (none if it does not exist yet). A final line
/// without its newline, or a last sample with fewer than `candidates`
/// records, is what a kill mid-write leaves behind: it is cut off so the
/// sample is answered again. Any other bad line is an error.
fn load_records(path: &Path, candidates: u32) -> Result<Vec<Record>, BenchError> {
    let (mut records, mut complete) = read_records(path)?;
    let last = records.last().map(|r| r.sample_id.clone());
    let incomplete = records
        .iter()
        .rev()
        .take_while(|r| Some(&r.sample_id) == last.as_ref())
        .count();
    if incomplete > 0 && incomplete < candidates as usize {
        records.truncate(records.len() - incomplete);
        let text = fs::read_to_string(path).map_err(|source| BenchError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let kept: usize = text
            .split_inclusive('\n')
            .take(records.len())
            .map(str::len)
            .sum();
        complete = Some(kept as u64);
    }
    if let Some(complete) = complete {
        OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|file| file.set_len(complete))
            .map_err(|source| BenchError::Io {
                path: path.to_path_buf(),
                source,
            })?;
    }
    Ok(records)
}

/// The complete records in `path`, and the length of its complete lines when
/// a final line is cut off.
fn read_records(path: &Path) -> Result<(Vec<Record>, Option<u64>), BenchError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), None)),
        Err(source) => {
            return Err(BenchError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let complete = text.rfind('\n').map_or(0, |i| i + 1);
    let cut = (complete < text.len()).then_some(complete as u64);
    let records = text[..complete]
        .lines()
        .enumerate()
        .map(|(i, line)| {
            serde_json::from_str(line).map_err(|source| BenchError::Corrupt {
                path: path.to_path_buf(),
                line: i + 1,
                source,
            })
        })
        .collect::<Result<_, _>>()?;
    Ok((records, cut))
}

fn open_append(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// The LLM of a replay: answers every repair with an empty reply, which
/// fails to parse and so ends the answer there. The first repair or value
/// correction is decided before any call, and is all a replay reports. Its
/// context window is unbounded, so a repair that a backend with a small
/// window would not send is reported anyway.
pub struct ReplayLlm;

impl LlmClient for ReplayLlm {
    fn model(&self) -> &str {
        "replay"
    }

    fn backend(&self) -> &str {
        "replay"
    }

    fn endpoint(&self) -> &str {
        "replay"
    }

    fn context_window(&self) -> u32 {
        u32::MAX
    }

    async fn complete(&self, _: &LlmRequest) -> Result<LlmResponse, LlmError> {
        Ok(LlmResponse {
            text: String::new(),
            usage: Usage::default(),
            truncated: false,
        })
    }

    async fn submit_batch(&self, _: &[(String, LlmRequest)]) -> Result<String, LlmError> {
        Err(LlmError::Other("a replay submits no batch".into()))
    }

    async fn poll_batch(&self, _: &str) -> Result<BatchPoll, LlmError> {
        Err(LlmError::Other("a replay submits no batch".into()))
    }
}

/// What a replay found: one entry per recorded candidate.
#[derive(Debug)]
pub struct Replay {
    pub candidates: Vec<Replayed>,
}

/// One recorded candidate, replayed.
#[derive(Debug)]
pub struct Replayed {
    pub sample_id: String,
    pub db_id: String,
    pub candidate: u32,
    /// The first repair or value correction the engine asks for, if any.
    pub first_round: Option<(RepairKind, Vec<Problem>)>,
    /// The candidate's Soft-EX in the run's `scores.jsonl`, if scored.
    pub soft_ex: Option<bool>,
}

/// One line per candidate that would get feedback, with its score, kind and
/// first error, then the totals by kind and score.
impl std::fmt::Display for Replay {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let score = |s: Option<bool>| match s {
            Some(true) => "right",
            Some(false) => "wrong",
            None => "unscored",
        };
        let mut totals: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for r in &self.candidates {
            let Some((kind, problems)) = &r.first_round else {
                continue;
            };
            *totals.entry((kind.name(), score(r.soft_ex))).or_default() += 1;
            // Execution errors carry the whole server response.
            let first: String = problems
                .first()
                .map_or("", |p| p.message.as_str())
                .chars()
                .take(200)
                .collect();
            writeln!(
                f,
                "{}\t{}\t{}\t{}\t{first}",
                r.sample_id,
                r.db_id,
                score(r.soft_ex),
                kind.name()
            )?;
        }
        let fed_back: usize = totals.values().sum();
        writeln!(
            f,
            "\n{} candidates replayed, {fed_back} would get feedback",
            self.candidates.len()
        )?;
        for ((kind, score), n) in totals {
            writeln!(f, "  {kind:<17} {score:<9} {n}")?;
        }
        Ok(())
    }
}

/// Feeds each recorded reply to `samples` in `run_dir` to `engine`, as if
/// the LLM had just given it, and reports what the engine's settings would
/// feed back first. Candidates that were never sent (context overflow) are
/// left out. Reads the run directory and writes nothing to it.
pub async fn replay(
    engine: &Engine<ReplayLlm>,
    run_dir: &Path,
    samples: &[Sample],
) -> Result<Replay, BenchError> {
    let manifest = read_manifest(run_dir)?;
    let (records, _) = read_records(&run_dir.join(RESULTS))?;
    let settings = &manifest.config.settings;
    if settings.max_repairs > 0
        || settings.value_correction
        || settings.result_review
        || records.iter().any(|r| !r.repairs.is_empty())
    {
        return Err(BenchError::RepairedRun {
            path: run_dir.to_path_buf(),
        });
    }
    let scores = read_scores(&run_dir.join(SCORES))?;
    let by_id: HashMap<&str, &Sample> = samples.iter().map(|s| (s.sample_id.as_str(), s)).collect();
    let mut candidates = Vec::new();
    for record in records {
        let Some(sample) = by_id.get(record.sample_id.as_str()) else {
            continue;
        };
        // Record error kinds are a stored format (`AnswerError::kind`).
        let kind = record.error.as_ref().map(|e| e.kind.as_str());
        if kind == Some("skipped_context_overflow") {
            continue;
        }
        let response = LlmResponse {
            text: record.reply,
            usage: Usage::default(),
            truncated: kind == Some("truncated"),
        };
        let answer = engine
            .answer(sample, response, None)
            .await
            .map_err(BenchError::Replay)?;
        candidates.push(Replayed {
            soft_ex: scores
                .get(&(record.sample_id.clone(), record.candidate))
                .copied(),
            sample_id: record.sample_id,
            db_id: record.db_id,
            candidate: record.candidate,
            first_round: answer
                .repairs
                .into_iter()
                .next()
                .map(|r| (r.kind, r.problems)),
        });
    }
    Ok(Replay { candidates })
}

fn read_manifest(run_dir: &Path) -> Result<Manifest, BenchError> {
    let path = run_dir.join(MANIFEST);
    let text = fs::read_to_string(&path).map_err(|source| BenchError::Io {
        path: path.clone(),
        source,
    })?;
    serde_json::from_str(&text).map_err(|source| BenchError::BadManifest { path, source })
}

/// What a revote did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Revote {
    pub samples: usize,
    /// Samples whose vote picked another candidate than the source run's.
    pub changed: usize,
    /// Candidates whose delivered query ran in the source run but failed
    /// when run again (a time limit under load, say): in no group now.
    pub failed_now: usize,
}

impl std::fmt::Display for Revote {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        writeln!(
            f,
            "{} samples revoted, {} picked another candidate",
            self.samples, self.changed
        )?;
        if self.failed_now > 0 {
            writeln!(
                f,
                "{} candidates that ran in the source run failed this time and are in no group",
                self.failed_now
            )?;
        }
        Ok(())
    }
}

/// Takes the vote of the finished run in `from` again, with the current
/// grouping (ADR 0017): runs each candidate's delivered query on MongoDB
/// again, groups the rows, and writes a new run to `to` whose records are
/// the source's with only `voted` and `vote_group` changed, and whose
/// manifest is the source's plus where it came from. Leaves `from` as it is.
pub async fn revote<L: LlmClient>(
    engine: &Engine<L>,
    from: &Path,
    to: &Path,
) -> Result<Revote, BenchError> {
    if to.join(RESULTS).exists() || to.join(MANIFEST).exists() {
        return Err(BenchError::RunExists {
            path: to.to_path_buf(),
        });
    }
    let mut manifest = read_manifest(from)?;
    let candidates = manifest.config.settings.candidates;
    if candidates < 2 {
        return Err(BenchError::NoVote {
            path: from.to_path_buf(),
        });
    }
    let (mut records, _) = read_records(&from.join(RESULTS))?;
    let mut report = Revote::default();
    // A sample's records are written together, in candidate order.
    for of_sample in records.chunk_by_mut(|a, b| a.sample_id == b.sample_id) {
        if of_sample.len() != candidates as usize {
            return Err(BenchError::IncompleteRun {
                path: from.to_path_buf(),
                sample_id: of_sample[0].sample_id.clone(),
                found: of_sample.len(),
                candidates,
            });
        }
        let mut rows = Vec::with_capacity(of_sample.len());
        for record in of_sample.iter() {
            let Some(query) = delivered(from, record)? else {
                rows.push(None);
                continue;
            };
            match engine
                .execute(&record.db_id, &query)
                .await
                .map_err(BenchError::Revote)?
            {
                Ok(delivered) => rows.push(Some(delivered)),
                Err(_) => {
                    report.failed_now += 1;
                    rows.push(None);
                }
            }
        }
        let ballots: Vec<Ballot> = of_sample
            .iter()
            .zip(&rows)
            .map(|(record, delivered)| record.ballot(delivered.as_deref()))
            .collect();
        let vote = vote::tally(&ballots);
        report.samples += 1;
        if of_sample[vote.chosen].voted != Some(true) {
            report.changed += 1;
        }
        for (i, record) in of_sample.iter_mut().enumerate() {
            record.voted = Some(i == vote.chosen);
            record.vote_group = vote.groups[i];
        }
    }
    let io = |source| BenchError::Io {
        path: to.to_path_buf(),
        source,
    };
    fs::create_dir_all(to).map_err(io)?;
    fs::write(to.join(RESULTS), lines(&records)).map_err(io)?;
    manifest.revote = Some(RevoteSource {
        from: from.display().to_string(),
        grouping: vote::GROUPING.to_string(),
    });
    write_manifest(&to.join(MANIFEST), &manifest)?;
    Ok(report)
}

/// The query `record` handed to the user, when it ran.
fn delivered(run_dir: &Path, record: &Record) -> Result<Option<Query>, BenchError> {
    // The answer fields' query did not run when it has no row count.
    if record.error.is_some()
        || (record.answer_pipeline.is_some() && record.answer_row_count.is_none())
    {
        return Ok(None);
    }
    let (Some(collection), Some(pipeline)) = (
        &record.collection,
        record.answer_pipeline.as_ref().or(record.pipeline.as_ref()),
    ) else {
        return Ok(None);
    };
    let bad = || BenchError::BadPipeline {
        path: run_dir.join(RESULTS),
        sample_id: record.sample_id.clone(),
        candidate: record.candidate,
    };
    let Ok(Bson::Array(stages)) = Bson::try_from(pipeline.clone()) else {
        return Err(bad());
    };
    let pipeline = stages
        .into_iter()
        .map(|stage| match stage {
            Bson::Document(stage) => Ok(stage),
            _ => Err(bad()),
        })
        .collect::<Result<_, _>>()?;
    Ok(Some(Query {
        collection: collection.clone(),
        pipeline,
    }))
}

impl Record {
    /// What the vote reads of this candidate, given its delivered rows.
    fn ballot<'a>(&self, rows: Option<&'a [Document]>) -> Ballot<'a> {
        Ballot {
            rows,
            fails_check: !self.check_errors.is_empty(),
            corrected: self
                .repairs
                .iter()
                .any(|r| r.kind == RepairKind::ValueCorrection.name()),
        }
    }
}

/// Soft-EX per (sample, candidate) in `path`, none if it does not exist.
fn read_scores(path: &Path) -> Result<HashMap<(String, u32), bool>, BenchError> {
    #[derive(Deserialize)]
    struct Score {
        sample_id: String,
        candidate: u32,
        soft_ex: bool,
    }
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(source) => {
            return Err(BenchError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    text.lines()
        .enumerate()
        .map(|(i, line)| {
            let score: Score =
                serde_json::from_str(line).map_err(|source| BenchError::Corrupt {
                    path: path.to_path_buf(),
                    line: i + 1,
                    source,
                })?;
            Ok(((score.sample_id, score.candidate), score.soft_ex))
        })
        .collect()
}
