//! Core of mqlc: everything except the CLI and MCP front ends.

pub use mongodb;

mod answer;
pub mod bench;
pub mod dataset;
pub mod engine;
pub mod grounding;
pub mod ir;
pub mod llm;
pub mod mdl;
mod pricing;
pub mod profile;
mod reply;
mod review;
mod values;
pub mod vote;

#[cfg(feature = "testing")]
pub mod testing;

pub use dataset::{Dataset, DatasetError, Sample};
pub use engine::{
    Answer, AnswerError, Arm, AskError, Engine, Problem, Query, Repair, RepairKind, RepairRound,
    ReviewOutcome, Settings, Voted,
};
pub use llm::{
    AnthropicClient, BatchItem, BatchPoll, Effort, LlmClient, LlmError, LlmRequest, LlmResponse,
    OpenAiClient, Thinking, ThinkingKind, Turn, Usage, is_haiku_5_5,
};
pub use reply::ParseError;
