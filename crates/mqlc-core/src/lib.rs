//! Core of mqlc: everything except the CLI and MCP front ends.

pub use mongodb;

mod answer;
pub mod bench;
mod claude_code;
pub mod dataset;
pub mod engine;
pub mod enrich;
pub mod ir;
pub mod llm;
pub mod mdl;
mod pricing;
pub mod profile;
mod reply;
mod rules;
mod values;
pub mod vote;

#[cfg(feature = "testing")]
pub mod testing;

pub use claude_code::{ClaudeCodeClient, McpServers};
pub use dataset::{Dataset, DatasetError, Sample};
pub use engine::{
    Answer, AnswerError, Arm, AskError, Engine, McpTools, Problem, Query, Repair, RepairKind,
    RepairRound, Settings, Voted,
};
pub use llm::{
    AnthropicClient, BatchItem, BatchPoll, Effort, HostRun, LlmClient, LlmError, LlmRequest,
    LlmResponse, OpenAiClient, Thinking, ThinkingKind, Turn, Usage, is_haiku_5_5,
};
pub use reply::ParseError;
pub use rules::Rules;
