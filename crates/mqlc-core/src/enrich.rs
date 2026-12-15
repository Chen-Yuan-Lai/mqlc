//! Enriched MDL: an auto MDL plus instructions an LLM writes from the
//! profile and each collection's first documents, without seeing any question
//! (experiment F3, ADR 0019).

use std::fs;
use std::path::Path;

use futures_util::TryStreamExt;
use mongodb::Client;
use mongodb::bson::{Bson, Document, doc};
use serde::{Deserialize, Serialize};

use crate::bench::{now, version};
use crate::dataset::sha256;
use crate::llm::{
    Effort, LlmClient, LlmError, LlmRequest, Thinking, ThinkingKind, Usage, with_retries,
};
use crate::mdl::{Instruction, MdlError, MdlProject, read_json};
use crate::pricing;

/// Beside `mdl.json` and `instructions.json`: where the added instructions
/// came from.
const ENRICHMENT_FILE: &str = "enrichment.json";
/// Room for the reply itself; thinking gets its room on top.
const MAX_TOKENS: u32 = 8192;
/// Elements of an array, and characters of a string, a sampled document
/// keeps.
const MAX_ELEMENTS: usize = 3;
const MAX_CHARS: usize = 100;

const SYSTEM: &str = "\
# ROLE
You document MongoDB databases for an engineer who writes aggregation pipelines from natural-language requests.

# TASK
You are given the profile of one database (each collection's fields with their types, presence, references and values), then the first documents of each collection. Write instructions that tell the engineer what the data means where the profile alone does not:
- what a field means when its name does not make it clear, and its unit;
- what coded values stand for (for example \"M\" and \"F\", or 1 for yes and 0 for no);
- how to compute a quantity the fields imply, as a formula over named fields;
- how collections relate beyond the references the profile lists.

Rules:
- Write only what the field names, values and documents support. Leave out a field whose meaning you cannot tell.
- Do not repeat what the profile already says: types, presence, value lists, references.
- Name every field by its collection and path (`collection.path`), and write each value exactly as stored.
- Each instruction is one or two sentences and stands on its own.

Reply with a JSON array of strings, one per instruction, and nothing else.";

/// The default sends no `thinking` or effort; `mqlc enrich` sends Claude
/// Haiku 5.5 adaptive thinking at effort `medium`, as for questions.
#[derive(Debug, Clone, PartialEq)]
pub struct EnrichOptions {
    /// Documents shown per collection: the first ones in `_id` order.
    pub documents: usize,
    /// `None` sends none (Claude Haiku 5.5 refuses one).
    pub temperature: Option<f32>,
    pub thinking: Thinking,
    pub effort: Option<Effort>,
}

impl Default for EnrichOptions {
    fn default() -> Self {
        Self {
            documents: 3,
            temperature: None,
            thinking: Thinking::Default,
            effort: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EnrichError {
    #[error(transparent)]
    Mongo(#[from] mongodb::error::Error),
    #[error("LLM call failed: {0}")]
    Llm(#[from] LlmError),
    #[error("the reply is not a JSON array of instructions ({source}):\n{reply}")]
    Reply {
        reply: String,
        source: serde_json::Error,
    },
    #[error("the reply was cut off at max_tokens ({max_tokens}):\n{reply}")]
    Truncated { reply: String, max_tokens: u32 },
    #[error(transparent)]
    Mdl(#[from] MdlError),
}

/// An enriched MDL project: an auto MDL whose instructions end with the
/// model's, and where those came from.
#[derive(Debug, Clone, PartialEq)]
pub struct EnrichedMdl {
    pub project: MdlProject,
    pub enrichment: Enrichment,
}

/// Who wrote an enriched MDL's added instructions, from what, at what cost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Enrichment {
    /// The model that wrote them.
    pub model: String,
    pub generated_at: String,
    pub mqlc_version: String,
    /// Hash of the auto MDL project it was given.
    pub auto_mdl: String,
    /// Hash of the system prompt that asked for them.
    pub prompt_hash: String,
    /// Documents shown per collection.
    pub documents: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_type: Option<ThinkingKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    pub usage: Usage,
    /// `None` for a model without a known price.
    pub cost_usd: Option<f64>,
    /// The instructions the model wrote, as added to the project.
    pub instructions: Vec<String>,
}

/// What a run manifest records of an enriched MDL it sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnrichedBy {
    /// The model that wrote the added instructions.
    pub model: String,
    /// What writing them cost, once for every run that sends them.
    pub cost_usd: Option<f64>,
}

impl Enrichment {
    pub fn by(&self) -> EnrichedBy {
        EnrichedBy {
            model: self.model.clone(),
            cost_usd: self.cost_usd,
        }
    }
}

impl EnrichedMdl {
    /// Writes the MDL project and `enrichment.json` into `dir`.
    pub fn save(&self, dir: &Path) -> Result<(), MdlError> {
        self.project.save(dir)?;
        let path = dir.join(ENRICHMENT_FILE);
        let text = serde_json::to_string_pretty(&self.enrichment).expect("enrichment serializes");
        fs::write(&path, text + "\n").map_err(|source| MdlError::Io { path, source })
    }

    /// An enriched MDL project; one without `enrichment.json` is refused.
    pub fn load(dir: &Path) -> Result<Self, MdlError> {
        Ok(Self {
            project: MdlProject::load(dir)?,
            enrichment: read_json(&dir.join(ENRICHMENT_FILE))?,
        })
    }
}

/// Asks `llm` for instructions on the database `auto` profiles, given the
/// auto MDL as rendered for a prompt and each collection's first documents
/// (without the fields the profile excluded), and adds them after the
/// profiler's.
pub async fn enrich<L: LlmClient>(
    llm: &L,
    mongo: &Client,
    auto: &MdlProject,
    options: &EnrichOptions,
) -> Result<EnrichedMdl, EnrichError> {
    let db = mongo.database(&auto.mdl.schema);
    let mut collections = Vec::new();
    for model in &auto.mdl.models {
        let hidden: Document = model
            .properties
            .get("mqlc.excluded")
            .and_then(|e| e.as_array())
            .into_iter()
            .flatten()
            .filter_map(|p| Some((p.as_str()?.to_string(), Bson::Int32(0))))
            .collect();
        let docs: Vec<Document> = db
            .collection::<Document>(&model.table_reference.table)
            .find(doc! {})
            .projection(hidden)
            .sort(doc! { "_id": 1 })
            .limit(options.documents as i64)
            .await?
            .try_collect()
            .await?;
        let lines: Vec<String> = docs
            .into_iter()
            .map(|d| {
                shorten(Bson::Document(d))
                    .into_relaxed_extjson()
                    .to_string()
            })
            .collect();
        collections.push(format!("Collection: {}\n{}", model.name, lines.join("\n")));
    }
    let context = format!(
        "<Profile>\n{}\n</Profile>\n\n<Documents>\nThe first {} documents of each collection in _id order; arrays are cut to their first {MAX_ELEMENTS} elements and strings to their first {MAX_CHARS} characters.\n\n{}\n</Documents>",
        auto.render(),
        options.documents,
        collections.join("\n\n")
    );
    let max_tokens = MAX_TOKENS + options.thinking.tokens();
    let request = LlmRequest {
        system: SYSTEM.to_string(),
        context,
        user: format!(
            "Write the instructions for the database `{}`.",
            auto.mdl.schema
        ),
        turns: Vec::new(),
        max_tokens,
        temperature: options.temperature,
        thinking: options.thinking,
        effort: options.effort,
    };
    let response = with_retries(|| llm.complete(&request)).await?;
    if response.truncated {
        return Err(EnrichError::Truncated {
            reply: response.text,
            max_tokens,
        });
    }
    let added = parse_instructions(&response.text).map_err(|source| EnrichError::Reply {
        reply: response.text.clone(),
        source,
    })?;
    let mut project = auto.clone();
    project
        .instructions
        .extend(added.iter().map(|i| Instruction {
            instruction: i.clone(),
        }));
    let auto_json =
        serde_json::to_string(&(&auto.mdl, &auto.instructions)).expect("MDL serializes");
    Ok(EnrichedMdl {
        project,
        enrichment: Enrichment {
            model: llm.model().to_string(),
            generated_at: now(),
            mqlc_version: version(),
            auto_mdl: sha256(auto_json.as_bytes()),
            prompt_hash: sha256(SYSTEM.as_bytes()),
            documents: options.documents,
            temperature: options.temperature,
            thinking_type: options.thinking.kind(),
            effort: options.effort,
            usage: response.usage,
            cost_usd: pricing::cost_usd(llm.model(), &response.usage, false),
            instructions: added,
        },
    })
}

/// The JSON array of strings in `reply`, from its first `[` to its last `]`
/// (a code fence or a sentence around it is fine).
fn parse_instructions(reply: &str) -> Result<Vec<String>, serde_json::Error> {
    let start = reply.find('[').unwrap_or(reply.len());
    let end = reply.rfind(']').map_or(start, |e| e + 1).max(start);
    serde_json::from_str(&reply[start..end])
}

/// `value` with every array cut to `MAX_ELEMENTS` elements and every string
/// to `MAX_CHARS` characters.
fn shorten(value: Bson) -> Bson {
    match value {
        Bson::Document(d) => Bson::Document(d.into_iter().map(|(k, v)| (k, shorten(v))).collect()),
        Bson::Array(a) => Bson::Array(a.into_iter().take(MAX_ELEMENTS).map(shorten).collect()),
        Bson::String(s) if s.chars().count() > MAX_CHARS => {
            Bson::String(s.chars().take(MAX_CHARS).collect())
        }
        v => v,
    }
}
