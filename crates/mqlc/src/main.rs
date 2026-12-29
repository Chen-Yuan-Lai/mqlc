use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use mqlc_core::engine;
use mqlc_core::mongodb::bson::{Bson, Document};
use mqlc_core::profile::{self, ProfileOptions};
use mqlc_core::{
    AnswerError, AnthropicClient, Arm, Dataset, Effort, Engine, LlmClient, OpenAiClient, Repair,
    ReviewOutcome, Sample, Thinking, bench, ir, is_haiku_5_5,
};

#[derive(Parser)]
#[command(version, about = "Schema-aware NL → MongoDB query compiler")]
struct Cli {
    /// AptMQL-Bench checkout (see scripts/fetch-data.sh).
    #[arg(
        long,
        env = "MQLC_DATA_DIR",
        default_value = "data/AptMQL-Bench",
        global = true
    )]
    data_dir: PathBuf,

    /// Read-only connection string (compose creates the `mqlc` user).
    #[arg(
        long,
        env = "MQLC_MONGO_URI",
        default_value = "mongodb://mqlc:mqlc@localhost:27017/?authSource=admin",
        global = true
    )]
    mongo_uri: String,

    /// Model id; defaults to claude-haiku-4-5 on the anthropic backend and
    /// is required with openai.
    #[arg(long, env = "MQLC_MODEL", global = true)]
    model: Option<String>,

    /// `openai` is any OpenAI-compatible endpoint (Ollama, vLLM,
    /// OpenRouter); it reads an optional OPENAI_API_KEY.
    #[arg(
        long,
        env = "MQLC_BACKEND",
        value_enum,
        default_value_t = BackendArg::Anthropic,
        global = true
    )]
    backend: BackendArg,

    /// Endpoint of the `openai` backend, up to `/chat/completions`.
    #[arg(
        long,
        env = "MQLC_BASE_URL",
        default_value = "http://localhost:11434/v1",
        global = true
    )]
    base_url: String,

    /// Tokens the `openai` backend's model accepts per prompt (required with
    /// it). Must match the server: Ollama truncates past its
    /// OLLAMA_CONTEXT_LENGTH without saying so.
    #[arg(long, env = "MQLC_CONTEXT_WINDOW", global = true)]
    context_window: Option<u32>,

    /// Knowledge in the prompt: the official schema description, the auto
    /// MDL that `mqlc profile` wrote to --mdl-dir merged into it field by
    /// field (`official-auto-mdl`), or that and each question's
    /// mongodb_evidence (`official-auto-mdl-evidence`).
    #[arg(long, value_enum, default_value_t = ArmArg::Official, global = true)]
    arm: ArmArg,

    /// Experiment B: feed errors back to the model for another reply, up to
    /// twice for each kind. `execution` repairs execution errors (the
    /// control arm); `static-check` first checks each pipeline against the
    /// official schema description before it runs and repairs what the check
    /// finds, then repairs execution errors too (the IR arm). Recorded in the
    /// run manifest.
    #[arg(long, value_enum, default_value_t = RepairArg::Off, global = true)]
    repair: RepairArg,

    /// Once a pipeline runs, check that each string its $match stages
    /// require a field to equal is in the data; when one is not, feed the
    /// closest values back for another reply, up to twice. Independent of
    /// --repair; recorded in the run manifest.
    #[arg(long, global = true)]
    value_correction: bool,

    /// Experiment G3: once a pipeline runs, and after its repairs and value
    /// corrections, show the model its result and ask for the same answer or
    /// a corrected one, once; a correction that does not run is dropped
    /// (ADR 0022). Independent of --repair; recorded in the run manifest. Not
    /// with replay, which has no reply to a review.
    #[arg(long, global = true)]
    result_review: bool,

    /// Experiment G2: before the question, list the database's values that
    /// match its words, from the values.json `mqlc profile` wrote to
    /// --mdl-dir (ADR 0021). Works with every --arm; recorded in the run
    /// manifest. Not with replay, which sends no prompt.
    #[arg(long, global = true)]
    value_grounding: bool,

    /// Experiment F4: ask the model to list the output fields that answer
    /// the question, and deliver a query that returns only those (ADR 0016).
    /// Under --repair static-check, a listed field the output cannot have is
    /// fed back. Recorded in the run manifest. Not with replay, which sends
    /// no prompt.
    #[arg(long, global = true)]
    answer_fields: bool,

    /// Experiment F6: answer each question N times, each candidate checked,
    /// repaired and value-corrected on its own, and vote between their
    /// results (ADR 0017). bench records every candidate; scoring counts the
    /// one voted for. Recorded in the run manifest. Not with replay.
    #[arg(long, value_name = "N", default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..), global = true)]
    candidates: u32,

    /// Sampling temperature, recorded in the run manifest; defaults to 0.
    /// claude-haiku-5-5 takes none and is sent none.
    #[arg(long, global = true)]
    temperature: Option<f32>,

    /// claude-haiku-5-5 only; defaults to adaptive. `disabled` needs
    /// --effort high or below.
    #[arg(long, value_enum, global = true)]
    thinking: Option<ThinkingArg>,

    /// claude-haiku-5-5 only; defaults to medium, the API's own default.
    #[arg(long, value_enum, global = true)]
    effort: Option<EffortArg>,

    /// Auto MDL projects and value indexes, one directory per database, as
    /// `mqlc profile` writes them.
    #[arg(long, env = "MQLC_MDL_DIR", default_value = "mdl/auto", global = true)]
    mdl_dir: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ArmArg {
    Official,
    OfficialAutoMdl,
    OfficialAutoMdlEvidence,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum RepairArg {
    Off,
    Execution,
    StaticCheck,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ThinkingArg {
    Adaptive,
    Disabled,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum EffortArg {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl From<ThinkingArg> for Thinking {
    fn from(thinking: ThinkingArg) -> Self {
        match thinking {
            ThinkingArg::Adaptive => Thinking::Adaptive,
            ThinkingArg::Disabled => Thinking::Disabled,
        }
    }
}

impl From<EffortArg> for Effort {
    fn from(effort: EffortArg) -> Self {
        match effort {
            EffortArg::Low => Effort::Low,
            EffortArg::Medium => Effort::Medium,
            EffortArg::High => Effort::High,
            EffortArg::Xhigh => Effort::Xhigh,
            EffortArg::Max => Effort::Max,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum BackendArg {
    Anthropic,
    Openai,
}

#[derive(Subcommand)]
enum Command {
    /// Answer one benchmark question and print the pipeline and its rows.
    Ask {
        /// e.g. dev_1471
        sample_id: String,

        /// How many result rows to print.
        #[arg(long, default_value_t = 20)]
        max_rows: usize,
    },
    /// Answer a batch of questions into a run directory (resumable).
    Bench {
        /// Run directory: results.jsonl and manifest.json go here. Rerunning
        /// with the same directory skips questions already answered.
        #[arg(long)]
        out: PathBuf,

        #[arg(long, value_enum, default_value_t = SplitArg::Dev)]
        split: SplitArg,

        /// Only questions on this database, e.g. restaurant.
        #[arg(long)]
        db: Option<String>,

        /// Only the first N questions of the split (in dataset order).
        #[arg(long)]
        limit: Option<usize>,

        /// Only N questions drawn at random (with --seed) from those --split
        /// and --db select, before --limit. Recorded in the run manifest.
        #[arg(long, value_name = "N")]
        draw: Option<usize>,

        /// Seed of --draw; the same seed draws the same questions.
        #[arg(long, default_value_t = 0)]
        seed: u64,

        /// `batch` submits every unanswered question as one Message Batch
        /// (several past the API's size limit) at half price and waits for
        /// it; interrupt at any time and rerun to collect it.
        #[arg(long, value_enum, default_value_t = ModeArg::Sync)]
        mode: ModeArg,

        /// Stop once this run has cost this many USD, earlier invocations
        /// included. Takes the place of the default --spend-limit.
        #[arg(long, value_name = "USD")]
        budget: Option<f64>,

        /// Stop once every run next to this one (all directories under the
        /// parent of --out) has together cost this many USD; defaults to 80
        /// without --budget, to no limit with it.
        #[arg(long, value_name = "USD")]
        spend_limit: Option<f64>,
    },
    /// Profile databases into auto MDL projects under --mdl-dir, one
    /// directory per database. Calls no LLM; rerunning overwrites them.
    Profile {
        #[arg(long, value_enum, default_value_t = SplitArg::All)]
        split: SplitArg,

        /// Only this database, e.g. restaurant.
        #[arg(long)]
        db: Option<String>,

        /// Documents read per collection, the first ones in `_id` order.
        #[arg(long, default_value_t = ProfileOptions::default().sample_size)]
        sample_size: usize,

        /// A sensitive field to leave out, as <db>.<collection>.<path>, with
        /// everything under it: its values are never read, and the MDL keeps
        /// only its path. Repeatable; naming a field that is not there is an
        /// error.
        #[arg(long, value_name = "DB.COLLECTION.PATH")]
        exclude: Vec<String>,
    },
    /// Report, per split, how many gold pipelines the IR represents without a
    /// raw stage, and what the rest need. Calls no LLM and no database.
    IrCoverage,
    /// Run the static check on gold pipelines against the official schema
    /// description: everything it reports is a false positive. Calls no LLM
    /// and no database.
    /// Train only: tuning the check on dev would leak (ADR 0006).
    StaticCheck {
        /// Only questions on this train database, e.g. restaurant.
        #[arg(long)]
        db: Option<String>,
    },
    /// Feed a run's recorded replies to the engine as --repair,
    /// --value-correction and --arm now set it, and list the candidates it
    /// would give feedback to, with how they scored (`score.py`). Calls no LLM.
    /// Takes runs without repairs, of train only (ADR 0006).
    Replay {
        /// A run directory written by `mqlc bench`; only read.
        run_dir: PathBuf,

        /// Only questions on this train database, e.g. restaurant.
        #[arg(long)]
        db: Option<String>,
    },
    /// Take a finished run's vote between candidates again with the current
    /// grouping (ADR 0017): run each candidate's delivered query on MongoDB
    /// again and write a new run whose records differ only in the vote.
    /// Calls no LLM; generation flags have no effect.
    Revote {
        /// A run directory written by `mqlc bench` with --candidates above 1;
        /// only read.
        run_dir: PathBuf,

        /// The new run directory, which must not hold a run yet.
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ModeArg {
    Sync,
    Batch,
}

/// USD, over every run next to this one, when `bench` gets no --budget.
const DEFAULT_SPEND_LIMIT: f64 = 80.0;
/// The model of the anthropic backend unless --model says otherwise.
const DEFAULT_MODEL: &str = "claude-haiku-4-5";

/// How often a pending batch is checked.
const BATCH_POLL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum SplitArg {
    Train,
    Dev,
    All,
}

impl SplitArg {
    fn includes(self, split: &str) -> bool {
        match self {
            Self::Train => split == "train",
            Self::Dev => split == "dev",
            Self::All => true,
        }
    }
}

/// The databases of `split`, or only `db`, in name order.
fn db_ids<'a>(dataset: &'a Dataset, split: SplitArg, db: Option<&str>) -> Result<Vec<&'a str>> {
    let mut db_ids: Vec<&str> = dataset
        .samples()
        .iter()
        .filter(|s| split.includes(&s.split))
        .filter(|s| db.is_none_or(|db| s.db_id == db))
        .map(|s| s.db_id.as_str())
        .collect();
    db_ids.sort();
    db_ids.dedup();
    anyhow::ensure!(!db_ids.is_empty(), "no database matches");
    Ok(db_ids)
}

#[tokio::main]
async fn main() -> Result<()> {
    // `.env` (gitignored) may hold ANTHROPIC_API_KEY and MQLC_* settings;
    // variables already set in the environment win.
    dotenvy::dotenv().ok();
    let cli = Cli::parse();
    let dataset = Dataset::open(&cli.data_dir)
        .with_context(|| format!("opening dataset at {}", cli.data_dir.display()))?;
    if let Command::IrCoverage = cli.command {
        print!("{}", ir::Coverage::of(dataset.samples())?);
        return Ok(());
    }
    if let Command::StaticCheck { db } = &cli.command {
        print!("{}", ir::GoldCheck::of(&dataset, db.as_deref())?);
        return Ok(());
    }
    let mongo = mqlc_core::mongodb::Client::with_uri_str(&cli.mongo_uri).await?;
    if let Command::Revote { run_dir, out } = &cli.command {
        let engine = Engine::new(bench::ReplayLlm, mongo, dataset);
        let revote = bench::revote(&engine, run_dir, out).await?;
        print!("{revote}");
        eprintln!(
            "score it with: uv run --project scoring scoring/score.py {}",
            out.display()
        );
        return Ok(());
    }
    if let Command::Profile {
        split,
        db,
        sample_size,
        exclude,
    } = &cli.command
    {
        let db_ids = db_ids(&dataset, *split, db.as_deref())?;
        let mut excluded: HashMap<&str, Vec<String>> = HashMap::new();
        for e in exclude {
            let (db_id, field) = e
                .split_once('.')
                .with_context(|| format!("--exclude {e}: expected <db>.<collection>.<path>"))?;
            anyhow::ensure!(
                dataset.samples().iter().any(|s| s.db_id == db_id),
                "--exclude {e}: no database {db_id}"
            );
            excluded.entry(db_id).or_default().push(field.to_string());
        }
        for db_id in db_ids {
            let options = ProfileOptions {
                sample_size: *sample_size,
                exclude: excluded.get(db_id).cloned().unwrap_or_default(),
            };
            let profile = profile::profile(&mongo, db_id, &options)
                .await
                .with_context(|| format!("profiling {db_id}"))?;
            let dir = cli.mdl_dir.join(db_id);
            profile.save(&dir)?;
            let project = &profile.project;
            let columns: usize = project.mdl.models.iter().map(|m| m.columns.len()).sum();
            eprintln!(
                "{db_id:<24} {:>3} collections {columns:>5} fields  ~{} prompt tokens  -> {}",
                project.mdl.models.len(),
                engine::estimate_tokens(&project.render()),
                dir.display()
            );
        }
        return Ok(());
    }
    let arm = match cli.arm {
        ArmArg::Official => Arm::Official,
        ArmArg::OfficialAutoMdl => Arm::OfficialAutoMdl {
            dir: cli.mdl_dir.clone(),
        },
        ArmArg::OfficialAutoMdlEvidence => Arm::OfficialAutoMdlEvidence {
            dir: cli.mdl_dir.clone(),
        },
    };
    let repair = match cli.repair {
        RepairArg::Off => Repair::Off,
        RepairArg::Execution => Repair::Execution,
        RepairArg::StaticCheck => Repair::StaticCheck,
    };
    if let Command::Replay { run_dir, db } = &cli.command {
        anyhow::ensure!(
            !cli.answer_fields,
            "replay feeds recorded replies and sends no prompt: --answer-fields cannot change them"
        );
        anyhow::ensure!(
            !cli.value_grounding,
            "replay feeds recorded replies and sends no prompt: --value-grounding cannot change them"
        );
        anyhow::ensure!(
            !cli.result_review,
            "replay calls no LLM: --result-review would review every candidate that ran"
        );
        anyhow::ensure!(
            cli.candidates == 1,
            "replay feeds recorded replies and asks for none: --candidates cannot change them"
        );
        let samples: Vec<Sample> = dataset
            .samples()
            .iter()
            .filter(|s| s.split == "train")
            .filter(|s| db.as_ref().is_none_or(|db| &s.db_id == db))
            .cloned()
            .collect();
        anyhow::ensure!(!samples.is_empty(), "no train question matches");
        let engine = Engine::new(bench::ReplayLlm, mongo, dataset)
            .with_arm(arm)
            .with_repair(repair)
            .with_value_correction(cli.value_correction);
        let replay = bench::replay(&engine, run_dir, &samples).await?;
        anyhow::ensure!(
            !replay.candidates.is_empty(),
            "no train candidate in {}: replay takes train runs only",
            run_dir.display()
        );
        print!("{replay}");
        return Ok(());
    }
    // Claude Haiku 5.5 refuses a temperature; it thinks adaptively unless
    // told not to, which it allows at effort high or below.
    let model = cli
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    let haiku_5_5 = cli.backend == BackendArg::Anthropic && is_haiku_5_5(&model);
    let (temperature, thinking, effort) = if haiku_5_5 {
        anyhow::ensure!(
            cli.temperature.is_none(),
            "claude-haiku-5-5 takes no --temperature (the API refuses one)"
        );
        let effort = cli.effort.unwrap_or(EffortArg::Medium);
        let thinking = cli.thinking.unwrap_or(ThinkingArg::Adaptive);
        anyhow::ensure!(
            thinking == ThinkingArg::Adaptive
                || !matches!(effort, EffortArg::Xhigh | EffortArg::Max),
            "--thinking disabled needs --effort high or below (the API refuses it above)"
        );
        (None, thinking.into(), Some(effort.into()))
    } else {
        anyhow::ensure!(
            cli.thinking.is_none() && cli.effort.is_none(),
            "--thinking and --effort need --backend anthropic with --model claude-haiku-5-5"
        );
        (
            Some(cli.temperature.unwrap_or(engine::DEFAULT_TEMPERATURE)),
            Thinking::Default,
            None,
        )
    };
    // Candidates sampled at temperature 0 are nearly the same reply: their
    // vote would decide nothing (ADR 0017).
    anyhow::ensure!(
        cli.candidates == 1 || temperature != Some(0.0),
        "--candidates above 1 needs a sampling temperature above 0, or claude-haiku-5-5 (sent none)"
    );
    let value_grounding = cli.value_grounding.then(|| cli.mdl_dir.clone());
    match cli.backend {
        BackendArg::Anthropic => {
            let key = std::env::var("ANTHROPIC_API_KEY").context("ANTHROPIC_API_KEY is not set")?;
            let llm = AnthropicClient::new(key, model);
            run(
                cli.command,
                Engine::new(llm, mongo, dataset)
                    .with_arm(arm)
                    .with_temperature(temperature)
                    .with_thinking(thinking)
                    .with_effort(effort)
                    .with_repair(repair)
                    .with_value_correction(cli.value_correction)
                    .with_result_review(cli.result_review)
                    .with_value_grounding(value_grounding)
                    .with_answer_fields(cli.answer_fields)
                    .with_candidates(cli.candidates),
            )
            .await
        }
        BackendArg::Openai => {
            let window = cli
                .context_window
                .context("--context-window is required with --backend openai")?;
            let model = cli
                .model
                .clone()
                .context("--model is required with --backend openai")?;
            let key = std::env::var("OPENAI_API_KEY").ok();
            let llm = OpenAiClient::new(cli.base_url, key, model, window);
            run(
                cli.command,
                Engine::new(llm, mongo, dataset)
                    .with_arm(arm)
                    .with_temperature(temperature)
                    .with_thinking(thinking)
                    .with_effort(effort)
                    .with_repair(repair)
                    .with_value_correction(cli.value_correction)
                    .with_result_review(cli.result_review)
                    .with_value_grounding(value_grounding)
                    .with_answer_fields(cli.answer_fields)
                    .with_candidates(cli.candidates),
            )
            .await
        }
    }
}

async fn run<L: LlmClient>(command: Command, engine: Engine<L>) -> Result<()> {
    let dataset = engine.dataset();
    match command {
        Command::Ask {
            sample_id,
            max_rows,
        } => {
            let sample = dataset
                .sample(&sample_id)
                .with_context(|| format!("no sample {sample_id}"))?
                .clone();
            let voted = engine.ask_candidates(&sample).await?;
            let answer = voted.chosen();

            println!("sample:     {} ({})", sample.sample_id, sample.db_id);
            println!("question:   {}", sample.question);
            if voted.answers.len() > 1 {
                let groups: Vec<String> = voted
                    .vote
                    .groups
                    .iter()
                    .map(|g| g.map_or("-".to_string(), |g| g.to_string()))
                    .collect();
                println!(
                    "vote:       candidate {} of {} (groups {})",
                    voted.vote.chosen,
                    voted.answers.len(),
                    groups.join(" ")
                );
            }
            match answer.delivered_query() {
                Some(query) => {
                    println!("collection: {}", query.collection);
                    if let Some(fields) = &answer.answer_fields {
                        println!("answer fields: {}", fields.join(", "));
                    }
                    println!("pipeline:\n{}", pretty(&query.pipeline));
                }
                None => println!("reply:\n{}", answer.reply),
            }
            match answer.delivered_rows() {
                Ok(rows) => {
                    println!(
                        "rows: {} total, showing {}",
                        rows.len(),
                        rows.len().min(max_rows)
                    );
                    for row in rows.iter().take(max_rows) {
                        println!("{}", Bson::Document(row.clone()).into_relaxed_extjson());
                    }
                }
                Err(e) => println!("error: {e}"),
            }
            for (i, r) in answer.repairs.iter().enumerate() {
                let outcome = match &r.review {
                    None => String::new(),
                    Some(ReviewOutcome::Kept) => " kept the pipeline".to_string(),
                    Some(ReviewOutcome::Replaced(_)) => " replaced the pipeline".to_string(),
                    Some(ReviewOutcome::Failed(e)) => format!(" failed, pipeline kept: {e}"),
                };
                println!("round {} ({}):{outcome}", i + 1, r.kind.name());
                for p in &r.problems {
                    println!("  {}: {}", p.kind, p.message);
                }
            }
            for p in &answer.check_problems {
                println!("still failing the static check: {}: {}", p.kind, p.message);
            }
            let u = voted.total_usage();
            println!(
                "tokens: in={} out={} cache_read={} cache_write={}  latency: {} ms",
                u.input_tokens,
                u.output_tokens,
                u.cache_read_input_tokens,
                u.cache_creation_input_tokens,
                answer.latency.unwrap_or_default().as_millis()
            );
            match &answer.rows {
                // Not sent, so neither right nor wrong.
                Err(AnswerError::ContextOverflow { .. }) => std::process::exit(3),
                Err(_) => std::process::exit(1),
                Ok(_) => {}
            }
        }
        Command::Bench {
            out,
            split,
            db,
            limit,
            draw,
            seed,
            mode,
            budget,
            spend_limit,
        } => {
            let mut samples: Vec<Sample> = dataset
                .samples()
                .iter()
                .filter(|s| split.includes(&s.split))
                .filter(|s| db.as_ref().is_none_or(|db| &s.db_id == db))
                .cloned()
                .collect();
            let draw = draw.map(|size| bench::Draw { size, seed });
            if let Some(draw) = draw {
                samples = draw.apply(samples);
            }
            samples.truncate(limit.unwrap_or(usize::MAX));
            // Questions on the same database share a cached prompt prefix.
            samples.sort_by(|a, b| a.db_id.cmp(&b.db_id));

            let options = bench::Options {
                mode: match mode {
                    ModeArg::Sync => bench::Mode::Sync,
                    ModeArg::Batch => bench::Mode::Batch,
                },
                spend_limit_usd: spend_limit.or(budget.is_none().then_some(DEFAULT_SPEND_LIMIT)),
                budget_usd: budget,
                batch_poll: Some(BATCH_POLL),
                draw,
            };

            let total = samples.len();
            let mut seen = 0;
            let summary = bench::run(&engine, &out, &samples, &options, |progress| match progress {
                bench::Progress::Answered(r) => {
                    seen += 1;
                    let status = r.error.as_ref().map_or("ok", |e| e.kind.as_str());
                    let cost = r.cost_usd.map_or("?".to_string(), |c| format!("${c:.4}"));
                    let latency = match (r.latency_ms, r.batch) {
                        (Some(ms), _) => format!("{ms} ms"),
                        (None, true) => "batch".to_string(),
                        (None, false) => "not sent".to_string(),
                    };
                    // Padded so the columns after it line up.
                    let candidate = match r.voted {
                        Some(true) => format!(" {:<8}", format!("#{} voted", r.candidate)),
                        Some(false) => format!(" {:<8}", format!("#{}", r.candidate)),
                        None => String::new(),
                    };
                    eprintln!(
                        "[{seen}] {}{candidate} {:<24} {:<11} {cost:>8}  {latency}",
                        r.sample_id, r.db_id, status
                    );
                }
                bench::Progress::BatchPending(id) => eprintln!(
                    "batch {id} is processing; checking again in {}s (safe to interrupt and rerun)",
                    BATCH_POLL.as_secs()
                ),
            })
            .await?;

            let unpriced = match summary.unpriced {
                0 => String::new(),
                n => format!(" plus {n} calls with no known price"),
            };
            eprintln!(
                "{} answered, {} already done, {} of {total} remaining; run cost so far ${:.4}{unpriced}",
                summary.completed, summary.skipped, summary.remaining, summary.cost_usd
            );
            if let Some(reason) = summary.stopped {
                eprintln!("stopped early: {reason}\nrerun the same command to continue");
                std::process::exit(2);
            }
        }
        Command::IrCoverage
        | Command::StaticCheck { .. }
        | Command::Profile { .. }
        | Command::Replay { .. }
        | Command::Revote { .. } => {
            unreachable!("handled before choosing a backend")
        }
    }
    Ok(())
}

fn pretty(pipeline: &[Document]) -> String {
    let stages: Vec<_> = pipeline
        .iter()
        .map(|d| Bson::Document(d.clone()).into_relaxed_extjson())
        .collect();
    serde_json::to_string_pretty(&stages).unwrap()
}
