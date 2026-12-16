//! LLM backends behind one trait.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq)]
pub struct LlmRequest {
    pub system: String,
    /// Start of the user turn shared by many requests (the schema block);
    /// backends that support prompt caching cache up to here.
    pub context: String,
    pub user: String,
    /// Exchanges after that first user turn, oldest first: each a reply of
    /// the model and what we said back (a repair's feedback).
    pub turns: Vec<Turn>,
    pub max_tokens: u32,
    /// `None` sends none, for models that refuse one (Claude Haiku 5.5).
    pub temperature: Option<f32>,
    /// Anthropic only.
    pub thinking: Thinking,
    /// Anthropic only; `None` sends none.
    pub effort: Option<Effort>,
}

impl LlmRequest {
    /// Bytes of the text the request sends, which make up nearly all of it.
    pub fn text_bytes(&self) -> usize {
        let turns: usize = self
            .turns
            .iter()
            .map(|t| t.reply.len() + t.feedback.len())
            .sum();
        self.system.len() + self.context.len() + self.user.len() + turns
    }
}

/// Claude Haiku 5.5, whose request rules (no temperature, adaptive or
/// disabled thinking), prices and context window differ from Claude 4.5's.
pub fn is_haiku_5_5(model: &str) -> bool {
    model.starts_with("claude-haiku-5-5")
}

/// What a request says about extended thinking.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Thinking {
    /// No `thinking` field: the model's own default, none on Claude 4.5 and
    /// adaptive on Claude Haiku 5.5.
    #[default]
    Default,
    /// `enabled` with this many tokens to think in (Claude 4.5).
    Budget(u32),
    /// `adaptive`: the model decides how much to think (Claude Haiku 5.5).
    Adaptive,
    /// `disabled` (Claude Haiku 5.5, at effort `high` or below).
    Disabled,
}

/// Room adaptive thinking gets on top of a reply's, since it sets no budget
/// of its own.
pub const ADAPTIVE_THINKING_TOKENS: u32 = 12_000;

impl Thinking {
    /// Tokens of `max_tokens` kept for thinking, on top of the reply's.
    pub fn tokens(self) -> u32 {
        match self {
            Self::Budget(budget) => budget,
            Self::Adaptive => ADAPTIVE_THINKING_TOKENS,
            Self::Default | Self::Disabled => 0,
        }
    }

    /// The `thinking.type` the request sends besides `enabled`, which goes
    /// with a budget.
    pub fn kind(self) -> Option<ThinkingKind> {
        match self {
            Self::Adaptive => Some(ThinkingKind::Adaptive),
            Self::Disabled => Some(ThinkingKind::Disabled),
            Self::Default | Self::Budget(_) => None,
        }
    }
}

/// `thinking.type` without a budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingKind {
    Adaptive,
    Disabled,
}

/// `output_config.effort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// An assistant turn.
    pub reply: String,
    /// The user turn after it.
    pub feedback: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
}

impl std::ops::Add for Usage {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            input_tokens: self.input_tokens + other.input_tokens,
            output_tokens: self.output_tokens + other.output_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens + other.cache_read_input_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens
                + other.cache_creation_input_tokens,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LlmResponse {
    pub text: String,
    pub usage: Usage,
    /// The reply stopped at `max_tokens`.
    pub truncated: bool,
    /// Set when the model answered as a host using tools (experiment E).
    pub host: Option<HostRun>,
}

/// What a host such as Claude Code did on its way to the reply.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HostRun {
    /// Calls per tool, by the name the host gave it (`mcp__mongodb__find`).
    pub tool_calls: BTreeMap<String, u32>,
    /// The host's own estimate of what every call cost, at list prices.
    pub cost_usd: f64,
    /// The host stopped at this many agent turns without a final reply.
    pub out_of_turns: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("API returned {status}: {body}")]
    Api {
        status: u16,
        body: String,
        /// The server's `retry-after`, if it sent one.
        retry_after: Option<Duration>,
    },
    #[error("{0}")]
    Other(String),
}

/// One request of a batch, by the id it was submitted under.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchItem {
    pub custom_id: String,
    /// `Err` for a request that errored, expired or was canceled: none of
    /// these is an answer, and none is billed.
    pub outcome: Result<LlmResponse, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BatchPoll {
    InProgress,
    Ended(Vec<BatchItem>),
}

pub trait LlmClient: Send + Sync {
    /// The model id, as recorded in results and manifests.
    fn model(&self) -> &str;

    /// Which kind of API this is (`anthropic`, `openai`), for manifests.
    fn backend(&self) -> &str;

    /// The API's base URL, for manifests.
    fn endpoint(&self) -> &str;

    /// Tokens the model accepts in one prompt. Longer prompts are not sent:
    /// servers would truncate them silently.
    fn context_window(&self) -> u32;

    fn complete(
        &self,
        request: &LlmRequest,
    ) -> impl Future<Output = Result<LlmResponse, LlmError>> + Send;

    /// Most [`LlmRequest::text_bytes`] one batch may carry in all; a larger
    /// set of requests is split between batches.
    fn batch_bytes(&self) -> usize {
        usize::MAX
    }

    /// Submits requests as one asynchronous batch and returns its id.
    fn submit_batch(
        &self,
        requests: &[(String, LlmRequest)],
    ) -> impl Future<Output = Result<String, LlmError>> + Send;

    fn poll_batch(&self, id: &str) -> impl Future<Output = Result<BatchPoll, LlmError>> + Send;
}

/// Retries of a call the API rejected as rate limited (429) or overloaded
/// (529). Any other API error, or running out of retries, is returned.
const MAX_RETRIES: u32 = 3;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

/// Calls `call`, waiting out rate limits and overloads: for the server's
/// `retry-after`, or 5, 10 and 20 s when it sends none, never over a minute.
pub async fn with_retries<T, Fut>(mut call: impl FnMut() -> Fut) -> Result<T, LlmError>
where
    Fut: Future<Output = Result<T, LlmError>>,
{
    let mut retries = 0;
    loop {
        match call().await {
            Err(LlmError::Api {
                status: 429 | 529,
                retry_after,
                ..
            }) if retries < MAX_RETRIES => {
                let backoff = Duration::from_secs(5 << retries);
                tokio::time::sleep(retry_after.unwrap_or(backoff).min(MAX_RETRY_WAIT)).await;
                retries += 1;
            }
            result => return result,
        }
    }
}

/// Synchronous calls to the Anthropic Messages API.
pub struct AnthropicClient {
    http: reqwest::Client,
    api_key: String,
    model: String,
    base_url: String,
}

impl AnthropicClient {
    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(300))
                .build()
                .expect("TLS backend available"),
            api_key: api_key.into(),
            model: model.into(),
            base_url: "https://api.anthropic.com".to_string(),
        }
    }
}

#[derive(Deserialize)]
struct MessagesResponse {
    content: Vec<ContentBlock>,
    stop_reason: Option<String>,
    usage: Usage,
}

impl From<MessagesResponse> for LlmResponse {
    fn from(m: MessagesResponse) -> Self {
        Self {
            text: m.content.into_iter().map(|b| b.text).collect(),
            usage: m.usage,
            truncated: m.stop_reason.as_deref() == Some("max_tokens"),
            host: None,
        }
    }
}

#[derive(Deserialize)]
struct ContentBlock {
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
struct BatchResponse {
    id: String,
    processing_status: String,
    results_url: Option<String>,
}

/// One line of a batch's results file.
#[derive(Deserialize)]
struct BatchResultLine {
    custom_id: String,
    result: BatchResult,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum BatchResult {
    Succeeded { message: MessagesResponse },
    Errored { error: serde_json::Value },
    Canceled,
    Expired,
}

impl AnthropicClient {
    fn params(&self, request: &LlmRequest) -> serde_json::Value {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": request.context,
                    "cache_control": { "type": "ephemeral" },
                },
                { "type": "text", "text": request.user },
            ],
        })];
        for turn in &request.turns {
            messages.push(serde_json::json!({ "role": "assistant", "content": turn.reply }));
            messages.push(serde_json::json!({ "role": "user", "content": turn.feedback }));
        }
        let mut params = serde_json::json!({
            "model": self.model,
            "max_tokens": request.max_tokens,
            "messages": messages,
        });
        if let Some(temperature) = request.temperature {
            params["temperature"] = temperature.into();
        }
        if let Thinking::Budget(budget) = request.thinking {
            params["thinking"] = serde_json::json!({ "type": "enabled", "budget_tokens": budget });
        } else if let Some(kind) = request.thinking.kind() {
            params["thinking"] = serde_json::json!({ "type": kind });
        }
        if let Some(effort) = request.effort {
            params["output_config"] = serde_json::json!({ "effort": effort });
        }
        // The API refuses an empty system text block.
        if !request.system.is_empty() {
            params["system"] = serde_json::json!([{
                "type": "text",
                "text": request.system,
                "cache_control": { "type": "ephemeral" },
            }]);
        }
        params
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response, LlmError> {
        let resp = request
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .send()
            .await?;
        checked(resp).await
    }
}

/// `resp` if it succeeded, otherwise its status, body and `retry-after`.
async fn checked(resp: reqwest::Response) -> Result<reqwest::Response, LlmError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs);
    Err(LlmError::Api {
        status: status.as_u16(),
        body: resp.text().await.unwrap_or_default(),
        retry_after,
    })
}

/// Claude Haiku, Sonnet and Opus 4.5 all take 200K tokens.
pub const ANTHROPIC_CONTEXT_WINDOW: u32 = 200_000;
/// Claude Haiku 5.5 takes 1M.
const HAIKU_5_5_CONTEXT_WINDOW: u32 = 1_000_000;
/// Half the Message Batches API's 256 MB: the JSON a batch is sent as
/// escapes the text and adds each request's parameters.
const ANTHROPIC_BATCH_BYTES: usize = 128 * 1024 * 1024;

impl LlmClient for AnthropicClient {
    fn model(&self) -> &str {
        &self.model
    }

    fn backend(&self) -> &str {
        "anthropic"
    }

    fn endpoint(&self) -> &str {
        &self.base_url
    }

    fn context_window(&self) -> u32 {
        if is_haiku_5_5(&self.model) {
            HAIKU_5_5_CONTEXT_WINDOW
        } else {
            ANTHROPIC_CONTEXT_WINDOW
        }
    }

    fn batch_bytes(&self) -> usize {
        ANTHROPIC_BATCH_BYTES
    }

    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        let url = format!("{}/v1/messages", self.base_url);
        let resp = self
            .send(self.http.post(url).json(&self.params(request)))
            .await?;
        Ok(resp.json::<MessagesResponse>().await?.into())
    }

    async fn submit_batch(&self, requests: &[(String, LlmRequest)]) -> Result<String, LlmError> {
        let requests: Vec<_> = requests
            .iter()
            .map(|(id, r)| serde_json::json!({ "custom_id": id, "params": self.params(r) }))
            .collect();
        let url = format!("{}/v1/messages/batches", self.base_url);
        let resp = self
            .send(
                self.http
                    .post(url)
                    .json(&serde_json::json!({ "requests": requests })),
            )
            .await?;
        Ok(resp.json::<BatchResponse>().await?.id)
    }

    async fn poll_batch(&self, id: &str) -> Result<BatchPoll, LlmError> {
        let url = format!("{}/v1/messages/batches/{id}", self.base_url);
        let batch: BatchResponse = self.send(self.http.get(url)).await?.json().await?;
        if batch.processing_status != "ended" {
            return Ok(BatchPoll::InProgress);
        }
        let url = batch
            .results_url
            .ok_or_else(|| LlmError::Other(format!("batch {} ended without results", batch.id)))?;
        let text = self.send(self.http.get(url)).await?.text().await?;
        let items = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                let line: BatchResultLine = serde_json::from_str(line)
                    .map_err(|e| LlmError::Other(format!("bad batch result line: {e}")))?;
                let outcome = match line.result {
                    BatchResult::Succeeded { message } => Ok(message.into()),
                    BatchResult::Errored { error } => Err(format!("errored: {error}")),
                    BatchResult::Canceled => Err("canceled".to_string()),
                    BatchResult::Expired => Err("expired".to_string()),
                };
                Ok(BatchItem {
                    custom_id: line.custom_id,
                    outcome,
                })
            })
            .collect::<Result<_, LlmError>>()?;
        Ok(BatchPoll::Ended(items))
    }
}

/// Any OpenAI-compatible `/chat/completions` endpoint: local Ollama, vLLM,
/// OpenRouter. The context window must match what the server is configured
/// for (for Ollama, `OLLAMA_CONTEXT_LENGTH`), since servers truncate longer
/// prompts without saying so.
pub struct OpenAiClient {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    model: String,
    context_window: u32,
}

impl OpenAiClient {
    /// `base_url` ends before `/chat/completions`, e.g.
    /// `http://localhost:11434/v1`.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        model: impl Into<String>,
        context_window: u32,
    ) -> Self {
        Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                // Local models on a CPU are slow.
                .timeout(Duration::from_secs(900))
                .build()
                .expect("TLS backend available"),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            model: model.into(),
            context_window,
        }
    }
}

const NO_BATCH_MODE: &str = "the OpenAI-compatible backend has no batch mode; use --mode sync";

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: ChatUsage,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChatMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Deserialize, Default)]
struct ChatUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

impl LlmClient for OpenAiClient {
    fn model(&self) -> &str {
        &self.model
    }

    fn backend(&self) -> &str {
        "openai"
    }

    fn endpoint(&self) -> &str {
        &self.base_url
    }

    fn context_window(&self) -> u32 {
        self.context_window
    }

    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        let user = format!("{}\n\n{}", request.context, request.user);
        let mut messages = vec![serde_json::json!({ "role": "user", "content": user })];
        if !request.system.is_empty() {
            messages.insert(
                0,
                serde_json::json!({ "role": "system", "content": request.system }),
            );
        }
        for turn in &request.turns {
            messages.push(serde_json::json!({ "role": "assistant", "content": turn.reply }));
            messages.push(serde_json::json!({ "role": "user", "content": turn.feedback }));
        }
        let mut body = serde_json::json!({
            "model": self.model,
            "max_tokens": request.max_tokens,
            "messages": messages,
        });
        if let Some(temperature) = request.temperature {
            body["temperature"] = temperature.into();
        }
        let mut http = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .json(&body);
        if let Some(key) = &self.api_key {
            http = http.bearer_auth(key);
        }
        let parsed: ChatResponse = checked(http.send().await?).await?.json().await?;
        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| LlmError::Other("response has no choices".into()))?;
        Ok(LlmResponse {
            text: choice.message.content.unwrap_or_default(),
            usage: Usage {
                input_tokens: parsed.usage.prompt_tokens,
                output_tokens: parsed.usage.completion_tokens,
                ..Usage::default()
            },
            truncated: choice.finish_reason.as_deref() == Some("length"),
            host: None,
        })
    }

    async fn submit_batch(&self, _requests: &[(String, LlmRequest)]) -> Result<String, LlmError> {
        Err(LlmError::Other(NO_BATCH_MODE.into()))
    }

    async fn poll_batch(&self, _id: &str) -> Result<BatchPoll, LlmError> {
        Err(LlmError::Other(NO_BATCH_MODE.into()))
    }
}
