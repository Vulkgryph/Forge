// SPDX-License-Identifier: Apache-2.0
use crate::api::types::*;
use crate::config::{
    AgentConfig, ChatGptReasoningEffort, EndpointReasoningConfig, EndpointType, ModelEndpoint,
    ProviderToggle,
};
use reqwest::Client;
use std::time::Duration;
use tokio::sync::mpsc;

const ANTHROPIC_VERSION: &str = "2023-06-01";
const CHATGPT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

enum Backend {
    OpenAi {
        base_url: String,
        /// Bearer token for real cloud OpenAI-compatible providers (OpenAI
        /// itself, OpenRouter, xAI/Grok, …). `None` for local/self-hosted
        /// servers that don't require auth (LM Studio, llama.cpp, Oxide).
        api_key: Option<String>,
    },
    Anthropic {
        base_url: String,
        auth_token: String,
    },
    ChatGptCodex {
        base_url: String,
        access_token: String,
        account_id: Option<String>,
        /// Where `access_token` came from. Carried only so a failed request can
        /// say which of the several construction paths supplied the credential
        /// it just got rejected — a 401 that names the source is one step of
        /// diagnosis; one that does not cost a full re-trace of every caller.
        token_source: &'static str,
    },
}

#[derive(Clone)]
pub struct ApiClient {
    client: Client,
    backend: std::sync::Arc<Backend>,
    max_output_tokens: u32,
    reasoning: EndpointReasoningConfig,
    /// Forge session ID sent as X-Forge-Session header to Oxide, allowing the
    /// inference server to scope its KV cache to one conversation at a time.
    pub forge_session_id: Option<String>,
    /// True when this endpoint opted in to xAI's priority tier *and* its
    /// base URL actually looks like xAI's — see `ModelEndpoint::xai_priority_tier`.
    /// Adds `service_tier: "priority"` to every request when set.
    xai_priority: bool,
}

impl Clone for Backend {
    fn clone(&self) -> Self {
        match self {
            Backend::OpenAi { base_url, api_key } => Backend::OpenAi {
                base_url: base_url.clone(),
                api_key: api_key.clone(),
            },
            Backend::Anthropic {
                base_url,
                auth_token,
            } => Backend::Anthropic {
                base_url: base_url.clone(),
                auth_token: auth_token.clone(),
            },
            Backend::ChatGptCodex {
                base_url,
                access_token,
                account_id,
                token_source,
            } => Backend::ChatGptCodex {
                base_url: base_url.clone(),
                access_token: access_token.clone(),
                account_id: account_id.clone(),
                token_source,
            },
        }
    }
}

/// Events emitted by the streaming API methods.
/// What a ChatGPT subscription has left, as the Codex backend reports it on
/// every response it serves.
///
/// Two windows run at once. `primary` is the long one — 10080 minutes is a
/// week — and `secondary` is the short burst window. A plan may use only one,
/// in which case the other arrives as zeroes and is not worth showing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageLimits {
    pub primary: Option<UsageWindow>,
    pub secondary: Option<UsageWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsageWindow {
    pub used_percent: f32,
    pub window_minutes: u64,
    pub resets_in_seconds: u64,
}

impl UsageWindow {
    /// The window in the words a person uses for it. Codex bills a week and a
    /// five-hour burst; anything else is reported as the number of hours or
    /// minutes rather than invented a name for.
    pub fn window_name(&self) -> String {
        match self.window_minutes {
            10080 => "weekly".to_string(),
            1440 => "daily".to_string(),
            m if m >= 60 && m % 60 == 0 => format!("{}-hour", m / 60),
            m => format!("{m}-minute"),
        }
    }

    pub fn remaining_percent(&self) -> f32 {
        (100.0 - self.used_percent).clamp(0.0, 100.0)
    }
}

/// Roughly how long until a window resets, for a person reading it.
///
/// Deliberately coarse: "5 days" is what someone needs to decide whether to
/// wait, and a countdown to the second would be false precision on a figure
/// the server only refreshes each response.
pub fn humanise_duration(seconds: u64) -> String {
    match seconds {
        0 => "now".to_string(),
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => {
            let (h, m) = (s / 3600, (s % 3600) / 60);
            if m == 0 { format!("{h}h") } else { format!("{h}h {m}m") }
        }
        s => {
            let (d, h) = (s / 86_400, (s % 86_400) / 3600);
            if h == 0 { format!("{d}d") } else { format!("{d}d {h}h") }
        }
    }
}

/// Read the `x-codex-*` headers the backend attaches to every response.
pub fn parse_usage_limits(headers: &reqwest::header::HeaderMap) -> UsageLimits {
    let num = |name: &str| -> Option<f64> {
        headers.get(name)?.to_str().ok()?.trim().parse::<f64>().ok()
    };
    let window = |prefix: &str| -> Option<UsageWindow> {
        let minutes = num(&format!("x-codex-{prefix}-window-minutes"))? as u64;
        // A window of zero minutes is the backend saying this plan has no such
        // window, not a window that has just expired.
        if minutes == 0 {
            return None;
        }
        Some(UsageWindow {
            used_percent: num(&format!("x-codex-{prefix}-used-percent")).unwrap_or(0.0) as f32,
            window_minutes: minutes,
            resets_in_seconds: num(&format!("x-codex-{prefix}-reset-after-seconds"))
                .unwrap_or(0.0)
                .max(0.0) as u64,
        })
    };
    UsageLimits {
        primary: window("primary"),
        secondary: window("secondary"),
    }
}

/// The plain-language form of a refusal that is a spent allowance rather than
/// a fault. `body` is the provider's JSON error.
///
/// Worth its own message because the generic one — "Responses API error (429)"
/// wrapped around a JSON blob — reads as something broken, and this is not
/// broken. Nothing is wrong with the request, the key, or the connection: the
/// plan is used up until a date, and the only useful things to say are which
/// allowance, when it comes back, and that another endpoint still works.
pub fn describe_usage_limit(body: &str, limits: &UsageLimits) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = parsed.get("error")?;
    if error.get("type").and_then(|v| v.as_str()) != Some("usage_limit_reached") {
        return None;
    }

    let plan = error.get("plan_type").and_then(|v| v.as_str()).unwrap_or("ChatGPT");
    // The body names the window that was actually hit, which is the one to
    // report — the headers describe every window, spent or not.
    let minutes = error
        .get("limit_window_minutes")
        .and_then(|v| v.as_u64())
        .or_else(|| limits.primary.map(|w| w.window_minutes));
    let resets = error
        .get("resets_in_seconds")
        .and_then(|v| v.as_u64())
        .or_else(|| limits.primary.map(|w| w.resets_in_seconds));

    let which = match minutes {
        Some(m) => {
            let w = UsageWindow { used_percent: 100.0, window_minutes: m, resets_in_seconds: 0 };
            format!("{} limit", w.window_name())
        }
        None => "usage limit".to_string(),
    };
    let when = match resets {
        Some(s) if s > 0 => format!(" It resets in {}.", humanise_duration(s)),
        _ => String::new(),
    };
    Some(format!(
        "ChatGPT {plan} plan: the {which} is used up.{when} \
         Nothing is wrong with the connection or the login — this allowance is spent. \
         Switch to another model to keep working, or wait for the reset."
    ))
}

pub enum StreamEvent {
    /// A text token from the model.
    Token(String),
    /// Hidden provider reasoning was observed and intentionally not forwarded.
    Reasoning,
    /// Streamed reasoning text from an offline / OpenAI-compatible model.
    ReasoningToken(String),
    /// A complete tool call (assembled from streaming deltas).
    ToolCall(ToolCall),
    /// Stream finished successfully.
    Done { usage: Option<Usage> },
    /// Stream ended with an error.
    Error(String),
    /// What the subscription has left, as reported on this response.
    Limits(UsageLimits),
    /// The subscription's allowance is spent. Distinct from `Error` because
    /// the agent wraps errors with "API error:", and this is not one — the
    /// message is already the whole of what there is to say.
    LimitReached(String),
}

struct ThinkBlockFilter {
    in_think: bool,
    pending: String,
    /// What was inside the think block, kept rather than dropped.
    ///
    /// Stripping it was only ever half right. A model that reasons in the
    /// open puts that reasoning in the same channel as its answer, and the
    /// two are not the same thing: showing it reads as the model rambling
    /// at you, and deleting it loses the part that explains the answer.
    /// Held here so the caller can send it down the reasoning channel,
    /// where it is labelled as thinking and folded away like any other
    /// provider's.
    thought: String,
}

impl ThinkBlockFilter {
    fn new() -> Self {
        Self {
            in_think: false,
            pending: String::new(),
            thought: String::new(),
        }
    }

    /// Take the reasoning seen since this was last called.
    fn take_thinking(&mut self) -> String {
        std::mem::take(&mut self.thought)
    }

    fn push(&mut self, text: &str) -> String {
        self.pending.push_str(text);
        let mut output = String::new();

        loop {
            if self.in_think {
                if let Some(end) = find_ci(&self.pending, "</think>") {
                    let taken: String = self.pending.drain(..end + "</think>".len()).collect();
                    self.thought.push_str(&taken[..end]);
                    self.in_think = false;
                    continue;
                }
                // Hold back enough to recognise a terminator split across
                // chunks; everything before it is reasoning and is kept.
                let keep = self.pending.len().min("</think>".len() - 1);
                let drop_len = self.pending.len().saturating_sub(keep);
                let taken: String = self.pending.drain(..drop_len).collect();
                self.thought.push_str(&taken);
                break;
            }

            if let Some(start) = find_ci(&self.pending, "<think>") {
                output.push_str(&self.pending[..start]);
                self.pending.drain(..start + "<think>".len());
                self.in_think = true;
                continue;
            }

            let keep = longest_suffix_prefix(&self.pending, "<think>");
            let emit_len = self.pending.len().saturating_sub(keep);
            output.push_str(&self.pending[..emit_len]);
            self.pending.drain(..emit_len);
            break;
        }

        output
    }

    /// A stream that ended inside a think block never closed it. What was
    /// held back waiting for a terminator is reasoning, not an answer.
    fn finish(mut self) -> String {
        if self.in_think {
            self.thought.push_str(&std::mem::take(&mut self.pending));
            String::new()
        } else {
            std::mem::take(&mut self.pending)
        }
    }
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase())
}

fn longest_suffix_prefix(value: &str, pattern: &str) -> usize {
    let value_bytes = value.as_bytes();
    let pattern_bytes = pattern.as_bytes();
    let max = value_bytes.len().min(pattern_bytes.len().saturating_sub(1));
    for len in (1..=max).rev() {
        let suffix = &value_bytes[value_bytes.len() - len..];
        if pattern_bytes[..len].eq_ignore_ascii_case(suffix) {
            return len;
        }
    }
    0
}

fn strip_think_blocks(text: &str) -> String {
    let mut filter = ThinkBlockFilter::new();
    let mut out = filter.push(text);
    out.push_str(&filter.finish());
    out
}

/// Attaches `Authorization: Bearer <key>` when present — a no-op for local
/// self-hosted servers (LM Studio, llama.cpp, Oxide) that don't set one,
/// but required for any real cloud OpenAI-compatible provider (OpenAI
/// itself, OpenRouter, xAI/Grok, …), which previously never got the key
/// forwarded at all for the generic `open_ai` endpoint type.
fn with_openai_auth(
    req: reqwest::RequestBuilder,
    api_key: &Option<String>,
) -> reqwest::RequestBuilder {
    match api_key {
        Some(key) => req.bearer_auth(key),
        None => req,
    }
}

/// How long a model request may sit with nothing arriving. `None`: no limit
/// beyond the endpoint's `request_timeout_secs`, which is how a default build
/// has always behaved.
fn stream_idle_limit() -> Option<Duration> {
    #[cfg(feature = "bastion")]
    return crate::bastion_io::stream_idle_limit();
    #[cfg(not(feature = "bastion"))]
    return None;
}

/// `fut`, abandoned if it has not finished within the idle limit. The `Err`
/// carries the limit that was exceeded, for the message.
async fn within_idle_limit<F: std::future::Future>(fut: F) -> Result<F::Output, Duration> {
    match stream_idle_limit() {
        Some(limit) => tokio::time::timeout(limit, fut).await.map_err(|_| limit),
        None => Ok(fut.await),
    }
}

/// What a stalled model request reports.
///
/// Worded so the agent does not retry it — it matches none of the
/// `is_retryable_network_error` markers and none of the context-overflow
/// ones, which a test holds it to. A request that went silent once will most
/// likely go silent again, and ten automatic attempts at two minutes each is
/// the hang this exists to end, only longer. The turn ends instead, and the
/// user decides.
pub(crate) fn stalled_request_message(limit: Duration, waiting_for: &str) -> String {
    format!(
        "The model sent nothing for {}s while Forge waited for {waiting_for}, so the \
         request was abandoned and the turn ended. Send the message again to retry.",
        limit.as_secs()
    )
}

impl ApiClient {
    /// Build an ApiClient from a config endpoint + optional auth token.
    /// `auth_token` carries the ChatGPT Codex subscription access token; Anthropic
    /// and OpenAI-compatible endpoints authenticate with the endpoint's API key.
    pub fn from_endpoint(endpoint: &ModelEndpoint, auth_token: Option<String>) -> Self {
        // Cap redirects at 3 hops. reqwest's default of 10 happily forwards
        // Authorization / x-api-key headers across hosts, so a malicious or
        // misconfigured endpoint could chain redirects to exfiltrate tokens.
        // We talk to known LLM APIs that don't legitimately need redirects,
        // but allow a small budget for benign rewrites (http→https, etc.).
        let client = crate::http_client_builder()
            .timeout(Duration::from_secs(endpoint.request_timeout_secs))
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .expect("Failed to build HTTP client");

        let backend = match endpoint.endpoint_type {
            EndpointType::Anthropic => {
                let token = auth_token
                    .or_else(|| endpoint.api_key.clone())
                    .unwrap_or_default();
                Backend::Anthropic {
                    base_url: endpoint.base_url.clone(),
                    auth_token: token,
                }
            }
            EndpointType::ChatGptCodex => {
                let loaded = crate::auth::load_chatgpt_tokens();
                let mut token_source = if loaded.is_some() {
                    "chatgpt_auth.json"
                } else {
                    "endpoint api_key (no usable token file)"
                };
                let mut tokens = loaded.unwrap_or(crate::auth::ChatGptTokens {
                        id_token: String::new(),
                        access_token: endpoint.api_key.clone().unwrap_or_default(),
                        refresh_token: String::new(),
                        api_key: endpoint.api_key.clone(),
                        account_id: None,
                        plan_type: None,
                        expires_at: None,
                        rate_limited_until: 0,
                    });
                if let Some(access_token) = auth_token {
                    tokens.access_token = access_token;
                    token_source = "caller-supplied OAuth token";
                }
                Backend::ChatGptCodex {
                    // The configured URL, not the constant. It is normally the
                    // real one and this changes nothing — but an agent running
                    // on someone else's machine is pointed at a tunnel back to
                    // the machine that holds the credentials, and hardcoding
                    // the destination made that impossible. Empty falls back,
                    // so a config that never named one still works.
                    base_url: if endpoint.base_url.trim().is_empty() {
                        CHATGPT_CODEX_BASE_URL.to_string()
                    } else {
                        endpoint.base_url.clone()
                    },
                    access_token: tokens.access_token,
                    account_id: tokens.account_id,
                    token_source,
                }
            }
            EndpointType::OpenAi => Backend::OpenAi {
                base_url: endpoint.base_url.clone(),
                api_key: endpoint.api_key.clone(),
            },
        };

        Self {
            client,
            backend: std::sync::Arc::new(backend),
            max_output_tokens: endpoint.max_output_tokens,
            reasoning: endpoint.reasoning.clone(),
            forge_session_id: None,
            xai_priority: endpoint.xai_priority_tier && endpoint.base_url.contains("x.ai"),
        }
    }

    pub fn apply_agent_reasoning_defaults(&mut self, agent_config: &AgentConfig) {
        if !agent_config.thinking_mode
            && self.reasoning.open_ai_compatible.thinking == ProviderToggle::ProviderDefault
        {
            self.reasoning.open_ai_compatible.thinking = ProviderToggle::Off;
        }
    }

    /// A client that may write a longer reply than a turn normally would.
    ///
    /// For compaction. Summarising a whole session is writing a document, not
    /// answering a question, and it was being given the endpoint's ordinary
    /// per-reply budget — so on a long conversation the JSON was cut off
    /// mid-field. That did not surface as an error: the parse falls back to a
    /// stub summary, and the user was told the context had been compacted
    /// while almost all of it had in fact been discarded.
    pub fn with_output_budget(mut self, tokens: u32) -> Self {
        self.max_output_tokens = tokens.max(self.max_output_tokens);
        self
    }

    pub fn without_forge_session(mut self) -> Self {
        self.forge_session_id = None;
        self
    }

    pub fn with_forge_session_suffix(mut self, suffix: &str) -> Self {
        if let Some(base) = &self.forge_session_id {
            self.forge_session_id = Some(format!("{base}:{suffix}"));
        }
        self
    }

    /// Resolve "auto" model IDs: query /v1/models and return the first model's ID.
    /// Returns None if the endpoint is unreachable or returns no models.
    /// Only applies to OpenAI-compatible endpoints (Anthropic uses its own detection).
    pub async fn resolve_auto_model_id(&self) -> Option<String> {
        let (base_url, api_key) = match self.backend.as_ref() {
            Backend::OpenAi { base_url, api_key } => (base_url, api_key),
            _ => return None,
        };
        let url = format!("{}/models", base_url);
        let req = with_openai_auth(self.client.get(&url), api_key);
        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), req.send())
            .await
            .ok()?
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let json: serde_json::Value = resp.json().await.ok()?;
        let first = json.get("data")?.as_array()?.first()?;
        first.get("id")?.as_str().map(|s| s.to_string())
    }

    /// Non-streaming chat — used by compaction, web summarizer, subagents.
    pub async fn chat(
        &self,
        model: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, String> {
        match self.backend.as_ref() {
            Backend::OpenAi { base_url, api_key } => {
                self.chat_openai(base_url, api_key, model, messages, tools)
                    .await
            }
            Backend::Anthropic {
                base_url,
                auth_token,
            } => {
                self.chat_anthropic(base_url, auth_token, model, messages, tools)
                    .await
            }
            Backend::ChatGptCodex {
                base_url,
                access_token,
                account_id,
                token_source,
            } => {
                self.chat_responses(
                    base_url,
                    access_token,
                    account_id.as_deref(),
                    token_source,
                    model,
                    messages,
                    tools,
                )
                .await
            }
        }
    }

    /// Streaming chat — sends `StreamEvent`s over `tx` as tokens arrive.
    /// Used by the main agent loop for the primary response.
    pub async fn chat_stream(
        &self,
        model: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) {
        match self.backend.as_ref() {
            Backend::OpenAi { base_url, api_key } => {
                self.chat_stream_openai(base_url, api_key, model, messages, tools, tx)
                    .await;
            }
            Backend::Anthropic {
                base_url,
                auth_token,
            } => {
                self.chat_stream_anthropic(base_url, auth_token, model, messages, tools, tx)
                    .await;
            }
            Backend::ChatGptCodex {
                base_url,
                access_token,
                account_id,
                token_source,
            } => {
                self.chat_stream_responses(
                    base_url,
                    access_token,
                    account_id.as_deref(),
                    token_source,
                    model,
                    messages,
                    tools,
                    tx,
                )
                .await;
            }
        }
    }

    fn apply_openai_compatible_reasoning(&self, body: &mut serde_json::Value) {
        let cfg = &self.reasoning.open_ai_compatible;
        let mut kwargs = serde_json::Map::new();

        match cfg.thinking {
            ProviderToggle::On => {
                kwargs.insert("enable_thinking".to_string(), serde_json::Value::Bool(true));
            }
            ProviderToggle::Off => {
                kwargs.insert(
                    "enable_thinking".to_string(),
                    serde_json::Value::Bool(false),
                );
            }
            ProviderToggle::ProviderDefault => {}
        }

        match cfg.preserve_thinking {
            ProviderToggle::On => {
                kwargs.insert(
                    "preserve_thinking".to_string(),
                    serde_json::Value::Bool(true),
                );
            }
            ProviderToggle::Off => {
                kwargs.insert(
                    "preserve_thinking".to_string(),
                    serde_json::Value::Bool(false),
                );
            }
            ProviderToggle::ProviderDefault => {}
        }

        if !kwargs.is_empty() {
            body["chat_template_kwargs"] = serde_json::Value::Object(kwargs);
        }
    }

    fn apply_anthropic_reasoning(&self, body: &mut serde_json::Value) {
        let cfg = &self.reasoning.anthropic;
        if cfg.thinking == ProviderToggle::On {
            if self.max_output_tokens <= 1024 {
                return;
            }
            let budget_tokens = cfg.budget_tokens.min(self.max_output_tokens - 1);
            body["thinking"] = serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget_tokens.max(1024),
            });
        }
    }

    // ── OpenAI-compatible backend ────────────────────────────────────────────

    async fn chat_openai(
        &self,
        base_url: &str,
        api_key: &Option<String>,
        model: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, String> {
        let mut request = serde_json::json!({
            "model": model,
            "messages": build_openai_messages(messages),
            "temperature": 0.7,
            "max_tokens": self.max_output_tokens,
            "stream": false,
        });
        if !tools.is_empty() {
            request["tools"] = serde_json::json!(tools);
            request["parallel_tool_calls"] = serde_json::json!(true);
        }
        if self.xai_priority {
            request["service_tier"] = serde_json::json!("priority");
        }
        self.apply_openai_compatible_reasoning(&mut request);

        let mut req = with_openai_auth(
            self.client.post(format!("{}/chat/completions", base_url)),
            api_key,
        )
        .json(&request);
        if let Some(sid) = &self.forge_session_id {
            req = req.header("x-forge-session", sid.as_str());
        }
        let response = req
            .send()
            .await
            .map_err(|e| format!("Network error: {}", e))?;

        if !response.status().is_success() {
            let status = response.status();
            let body_text = response.text().await.unwrap_or_default();
            return Err(format!(
                "API error ({}): {}{}",
                status,
                condense_error_body(&body_text),
                server_configuration_hint(&body_text)
                    .map(|h| format!("\n{h}"))
                    .unwrap_or_default(),
            ));
        }

        let json: serde_json::Value = response
            .json()
            .await
            .map_err(|e| format!("JSON error: {}", e))?;
        let mut chat_response: ChatResponse =
            serde_json::from_value(json).map_err(|e| format!("Parse error: {}", e))?;
        if self.reasoning.open_ai_compatible.preserve_thinking != ProviderToggle::On {
            for choice in &mut chat_response.choices {
                if let Some(content) = choice.message.content.as_mut() {
                    *content = strip_think_blocks(content);
                }
            }
        }

        Ok(chat_response)
    }

    async fn chat_stream_openai(
        &self,
        base_url: &str,
        api_key: &Option<String>,
        model: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) {
        use futures_util::StreamExt;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut body = serde_json::json!({
            "model": model,
            "messages": build_openai_messages(messages),
            "stream": true,
            // Ask for a final usage chunk. Without this, spec-compliant servers
            // (mlx_lm, vLLM, llama.cpp, LM Studio, OpenAI…) stream no token
            // counts, leaving last_prompt_tokens at 0 — which silently disables
            // auto-compaction and the context/usage readouts. The stream parser
            // already reads this usage chunk when present.
            "stream_options": { "include_usage": true },
            "temperature": 0.7,
            "max_tokens": self.max_output_tokens,
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
            body["parallel_tool_calls"] = serde_json::json!(true);
        }
        if self.xai_priority {
            body["service_tier"] = serde_json::json!("priority");
        }
        self.apply_openai_compatible_reasoning(&mut body);

        let mut req = with_openai_auth(
            self.client.post(format!("{}/chat/completions", base_url)),
            api_key,
        )
        .header("accept", "text/event-stream")
        .header("accept-encoding", "identity")
        .json(&body);
        if let Some(sid) = &self.forge_session_id {
            req = req.header("x-forge-session", sid.as_str());
        }
        let response = match within_idle_limit(req.send()).await {
            Err(limit) => {
                let _ = tx.send(StreamEvent::Error(stalled_request_message(limit, "a response")));
                return;
            }
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let _ = tx.send(StreamEvent::Error(format!("Network error: {}", e)));
                return;
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            let body_text = response.text().await.unwrap_or_default();
            let _ = tx.send(StreamEvent::Error(format!(
                "API error ({}): {}{}",
                status,
                condense_error_body(&body_text),
                server_configuration_hint(&body_text)
                    .map(|h| format!("\n{h}"))
                    .unwrap_or_default(),
            )));
            return;
        }

        // index → (id, name, accumulated_args)
        let mut tool_call_map: std::collections::HashMap<u32, (String, String, String)> =
            std::collections::HashMap::new();
        let mut usage: Option<Usage> = None;
        let mut think_filter = (self.reasoning.open_ai_compatible.preserve_thinking
            != ProviderToggle::On)
            .then(ThinkBlockFilter::new);
        let mut reasoning_emitted = false;
        // Defense-in-depth: some local OpenAI-compatible servers (e.g. mlx_lm at
        // high context) fail to parse a native `<tool_call>` block into structured
        // tool_calls and instead leak the raw text into the reasoning/content
        // channel, ending the turn with finish_reason=stop and no tool to run.
        // Buffer the raw text so we can recover such calls as a last resort.
        let mut reasoning_buf = String::new();
        let mut content_buf = String::new();
        let mut structured_tool_emitted = false;
        let mut saw_finish_stop = false;
        let mut completed = false;

        let stream = tokio_util::io::StreamReader::new(
            response
                .bytes_stream()
                .map(|r| r.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))),
        );
        let mut reader = BufReader::new(stream);
        let mut line = String::new();

        loop {
            line.clear();
            let read = match within_idle_limit(reader.read_line(&mut line)).await {
                Ok(read) => read,
                Err(limit) => {
                    let _ = tx.send(StreamEvent::Error(stalled_request_message(
                        limit,
                        "the rest of the stream",
                    )));
                    return;
                }
            };
            match read {
                Ok(0) => break,
                Err(e) => {
                    let _ = tx.send(StreamEvent::Error(format!(
                        "OpenAI-compatible stream read error: {}",
                        e
                    )));
                    return;
                }
                Ok(_) => {}
            }
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            let data = match trimmed.strip_prefix("data: ") {
                Some(d) => d,
                None => continue,
            };
            if data == "[DONE]" {
                completed = true;
                break;
            }

            let chunk: serde_json::Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            // Capture streaming usage if present
            if let Some(u) = chunk.get("usage").and_then(|v| v.as_object()) {
                usage = Some(Usage {
                    prompt_tokens: u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0)
                        as u32,
                    completion_tokens: u
                        .get("completion_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                    total_tokens: u.get("total_tokens").and_then(|v| v.as_u64()).unwrap_or(0)
                        as u32,
                });
            }

            if let Some(choices) = chunk.get("choices").and_then(|v| v.as_array()) {
                for choice in choices {
                    let delta = &choice["delta"];

                    // Some local OpenAI-compatible servers stream internal
                    // reasoning in separate fields. Forge deliberately ignores
                    // those fields and only forwards visible assistant content.
                    // Offline / OpenAI-compatible servers stream internal reasoning
                    // in a separate field. Forward it as ReasoningToken so headless
                    // clients can see and stream it (online paths are unchanged).
                    let reasoning_delta = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .or_else(|| delta.get("thinking"))
                        .and_then(|v| v.as_str());
                    if let Some(rtext) = reasoning_delta {
                        if !rtext.is_empty() {
                            reasoning_buf.push_str(rtext);
                            if !reasoning_emitted {
                                reasoning_emitted = true;
                                let _ = tx.send(StreamEvent::Reasoning);
                            }
                            let _ = tx.send(StreamEvent::ReasoningToken(rtext.to_string()));
                        }
                    }

                    // Text token
                    if let Some(text) = delta.get("content").and_then(|v| v.as_str()) {
                        content_buf.push_str(text);
                        let visible = if let Some(filter) = think_filter.as_mut() {
                            let out = filter.push(text);
                            // Reasoning written inline goes down the same
                            // channel as a provider that reports it properly,
                            // so it is labelled rather than discarded or read
                            // as part of the answer.
                            let thought = filter.take_thinking();
                            if !thought.is_empty() {
                                if !reasoning_emitted {
                                    reasoning_emitted = true;
                                    let _ = tx.send(StreamEvent::Reasoning);
                                }
                                reasoning_buf.push_str(&thought);
                                let _ = tx.send(StreamEvent::ReasoningToken(thought));
                            }
                            out
                        } else {
                            text.to_string()
                        };
                        if !visible.is_empty() {
                            let _ = tx.send(StreamEvent::Token(visible));
                        }
                    }

                    // Tool call deltas
                    if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                            let entry = tool_call_map
                                .entry(idx)
                                .or_insert_with(|| (String::new(), String::new(), String::new()));
                            if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                                entry.0 = id.to_string();
                            }
                            if let Some(name) =
                                tc.pointer("/function/name").and_then(|v| v.as_str())
                            {
                                entry.1 = name.to_string();
                            }
                            if let Some(args) =
                                tc.pointer("/function/arguments").and_then(|v| v.as_str())
                            {
                                entry.2.push_str(args);
                            }
                        }
                    }

                    // When finish_reason arrives, emit accumulated tool calls
                    if let Some(reason) = choice.get("finish_reason").and_then(|v| v.as_str()) {
                        if reason == "length" || reason == "content_filter" {
                            let _ = tx.send(StreamEvent::Error(format!(
                                "Provider response incomplete ({reason}); partial text was kept. Continue the response or adjust the output budget."
                            )));
                            return;
                        }
                        completed = matches!(reason, "stop" | "tool_calls" | "function_call");
                        if reason == "stop" {
                            saw_finish_stop = true;
                        }
                        if reason == "tool_calls" || reason == "stop" {
                            let mut indices: Vec<u32> = tool_call_map.keys().copied().collect();
                            indices.sort();
                            for i in indices {
                                if let Some((id, name, args)) = tool_call_map.remove(&i) {
                                    structured_tool_emitted = true;
                                    let _ = tx.send(StreamEvent::ToolCall(ToolCall {
                                        id,
                                        call_type: "function".to_string(),
                                        function: FunctionCall {
                                            name,
                                            arguments: args,
                                        },
                                    }));
                                }
                            }
                        }
                    }
                }
            }
        }
        if !completed {
            let _ = tx.send(StreamEvent::Error("OpenAI-compatible stream ended before completion".into()));
            return;
        }
        if let Some(filter) = think_filter {
            let visible = filter.finish();
            if !visible.is_empty() {
                let _ = tx.send(StreamEvent::Token(visible));
            }
        }

        // Emit any tool calls not yet emitted (safety net)
        let mut indices: Vec<u32> = tool_call_map.keys().copied().collect();
        indices.sort();
        for i in indices {
            if let Some((id, name, args)) = tool_call_map.remove(&i) {
                structured_tool_emitted = true;
                let _ = tx.send(StreamEvent::ToolCall(ToolCall {
                    id,
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name,
                        arguments: args,
                    },
                }));
            }
        }

        // Last-resort recovery for misbehaving OpenAI-compatible servers: if the
        // turn ended with finish_reason=stop, produced no structured tool_calls,
        // and no real visible content, but a complete `<tool_call>…</tool_call>`
        // block leaked into the reasoning (or content) channel, parse it and emit
        // it as a real tool call so the session does not silently stall. Gated so
        // a normal text answer or a properly-structured call never trips it.
        if saw_finish_stop && !structured_tool_emitted {
            let leaked = if reasoning_buf.contains("<tool_call>") {
                reasoning_buf.as_str()
            } else {
                content_buf.as_str()
            };
            let recovered = extract_leaked_tool_calls(leaked);
            if !recovered.is_empty() && !has_visible_text(&content_buf) {
                for (name, arguments) in recovered {
                    let _ = tx.send(StreamEvent::ToolCall(ToolCall {
                        id: uuid::Uuid::new_v4().to_string(),
                        call_type: "function".to_string(),
                        function: FunctionCall { name, arguments },
                    }));
                }
            }
        }

        let _ = tx.send(StreamEvent::Done { usage });
    }

    // ── Anthropic backend ────────────────────────────────────────────────────

    async fn chat_anthropic(
        &self,
        base_url: &str,
        auth_token: &str,
        model: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, String> {
        let (system_prompt, anthropic_messages) = convert_messages_to_anthropic(messages);
        let anthropic_tools = convert_tools_to_anthropic(tools);

        let mut body = serde_json::json!({
            "model": model,
            "max_tokens": self.max_output_tokens,
            "messages": anthropic_messages,
        });

        if let Some(sys) = system_prompt {
            body["system"] = serde_json::Value::String(sys);
        }
        if !anthropic_tools.is_empty() {
            body["tools"] = serde_json::Value::Array(anthropic_tools);
        }
        self.apply_anthropic_reasoning(&mut body);

        let response = self
            .anthropic_request(base_url, auth_token, &body)
            .await
            .map_err(|e| format!("Network error: {}", e))?;

        if !response.status().is_success() {
            let status = response.status();
            let err_body = response.text().await.unwrap_or_default();
            return Err(format!("Anthropic API error ({}): {}", status, err_body));
        }

        let json: serde_json::Value = response
            .json()
            .await
            .map_err(|e| format!("JSON error: {}", e))?;

        convert_anthropic_response(json)
    }

    async fn chat_stream_anthropic(
        &self,
        base_url: &str,
        auth_token: &str,
        model: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) {
        use futures_util::StreamExt;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (system_prompt, anthropic_messages) = convert_messages_to_anthropic(messages);
        let anthropic_tools = convert_tools_to_anthropic(tools);

        let mut body = serde_json::json!({
            "model": model,
            "max_tokens": self.max_output_tokens,
            "messages": anthropic_messages,
            "stream": true,
        });

        if let Some(sys) = system_prompt {
            body["system"] = serde_json::Value::String(sys);
        }
        if !anthropic_tools.is_empty() {
            body["tools"] = serde_json::Value::Array(anthropic_tools);
        }
        self.apply_anthropic_reasoning(&mut body);

        let response = {
            let req = self
                .client
                .post(format!("{}/v1/messages", base_url))
                .header("anthropic-version", ANTHROPIC_VERSION)
                .header("content-type", "application/json")
                .header("accept", "text/event-stream")
                .header("accept-encoding", "identity")
                .header("x-api-key", auth_token);

            let resp = match within_idle_limit(req.json(&body).send()).await {
                Err(limit) => {
                    let _ = tx.send(StreamEvent::Error(stalled_request_message(limit, "a response")));
                    return;
                }
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    let _ = tx.send(StreamEvent::Error(format!("Network error: {}", e)));
                    return;
                }
            };

            if !resp.status().is_success() {
                let status = resp.status();
                let err_body = resp.text().await.unwrap_or_default();
                let _ = tx.send(StreamEvent::Error(format!(
                    "Anthropic API error ({}): {}",
                    status, err_body
                )));
                return;
            }

            resp
        };

        // Parse Anthropic SSE stream
        let stream = tokio_util::io::StreamReader::new(
            response
                .bytes_stream()
                .map(|r| r.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))),
        );
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let mut event_type = String::new();

        // content_block_index → (id, name, accumulated_json_args)
        let mut tool_blocks: std::collections::HashMap<u64, (String, String, String)> =
            std::collections::HashMap::new();
        let mut input_tokens: u32 = 0;
        let mut output_tokens: u32 = 0;
        let mut reasoning_emitted = false;
        let mut completed = false;

        loop {
            line.clear();
            let read = match within_idle_limit(reader.read_line(&mut line)).await {
                Ok(read) => read,
                Err(limit) => {
                    let _ = tx.send(StreamEvent::Error(stalled_request_message(
                        limit,
                        "the rest of the stream",
                    )));
                    return;
                }
            };
            match read {
                Ok(0) => break,
                Err(e) => {
                    let _ = tx.send(StreamEvent::Error(format!(
                        "Anthropic stream read error: {}",
                        e
                    )));
                    return;
                }
                Ok(_) => {}
            }
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                event_type.clear();
                continue;
            }
            if let Some(ev) = trimmed.strip_prefix("event: ") {
                event_type = ev.to_string();
                continue;
            }
            let data = match trimmed.strip_prefix("data: ") {
                Some(d) => d,
                None => continue,
            };
            let json: serde_json::Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            match event_type.as_str() {
                "message_start" => {
                    if let Some(tok) = json
                        .pointer("/message/usage/input_tokens")
                        .and_then(|v| v.as_u64())
                    {
                        input_tokens = tok as u32;
                    }
                }
                "content_block_start" => {
                    let idx = json.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                    let block = &json["content_block"];
                    if block.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                        let id = block
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        tool_blocks.insert(idx, (id, name, String::new()));
                    }
                }
                "content_block_delta" => {
                    let idx = json.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                    let delta = &json["delta"];
                    match delta.get("type").and_then(|v| v.as_str()) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(|v| v.as_str()) {
                                if !text.is_empty() {
                                    let _ = tx.send(StreamEvent::Token(text.to_string()));
                                }
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(partial) =
                                delta.get("partial_json").and_then(|v| v.as_str())
                            {
                                if let Some(block) = tool_blocks.get_mut(&idx) {
                                    block.2.push_str(partial);
                                }
                            }
                        }
                        Some("thinking_delta") | Some("signature_delta") => {
                            if !reasoning_emitted {
                                reasoning_emitted = true;
                                let _ = tx.send(StreamEvent::Reasoning);
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    let idx = json.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                    if let Some((id, name, args)) = tool_blocks.remove(&idx) {
                        // Only emit if this was a tool_use block (has a name)
                        if !name.is_empty() {
                            let _ = tx.send(StreamEvent::ToolCall(ToolCall {
                                id,
                                call_type: "function".to_string(),
                                function: FunctionCall {
                                    name,
                                    arguments: args,
                                },
                            }));
                        }
                    }
                }
                "message_delta" => {
                    if json.pointer("/delta/stop_reason").and_then(|v| v.as_str()) == Some("max_tokens") {
                        let _ = tx.send(StreamEvent::Error("Anthropic response incomplete (max_tokens); partial text was kept. Continue the response or adjust the output budget.".into()));
                        return;
                    }
                    if let Some(tok) = json
                        .pointer("/usage/output_tokens")
                        .and_then(|v| v.as_u64())
                    {
                        output_tokens = tok as u32;
                    }
                }
                "message_stop" => {
                    completed = true;
                    break;
                }
                "error" => {
                    let _ = tx.send(StreamEvent::Error(format!("Anthropic stream error: {data}")));
                    return;
                }
                _ => {}
            }
        }

        if !completed {
            let _ = tx.send(StreamEvent::Error("Anthropic stream ended before completion".into()));
            return;
        }
        let usage = Some(Usage {
            prompt_tokens: input_tokens,
            completion_tokens: output_tokens,
            total_tokens: input_tokens + output_tokens,
        });
        let _ = tx.send(StreamEvent::Done { usage });
    }

    async fn anthropic_request(
        &self,
        base_url: &str,
        token: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let req = self
            .client
            .post(format!("{}/v1/messages", base_url))
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .header("x-api-key", token);

        req.json(body).send().await
    }

    // ── Responses API backend (ChatGPT/Codex subscription auth) ──────────────

    async fn chat_responses(
        &self,
        base_url: &str,
        access_token: &str,
        account_id: Option<&str>,
        token_source: &'static str,
        model: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ChatResponse, String> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.chat_stream_responses(
            base_url,
            access_token,
            account_id,
            token_source,
            model,
            messages,
            tools,
            tx,
        )
        .await;

        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let mut usage = None;

        while let Some(event) = rx.recv().await {
            match event {
                StreamEvent::Token(text) => content.push_str(&text),
                StreamEvent::Reasoning => {}
                StreamEvent::ReasoningToken(_) => {}
                StreamEvent::ToolCall(tc) => tool_calls.push(tc),
                StreamEvent::Done { usage: done_usage } => {
                    usage = done_usage;
                    break;
                }
                StreamEvent::Error(err) => return Err(err),
                // Non-streaming callers have no one to show this to.
                StreamEvent::Limits(_) => {}
                StreamEvent::LimitReached(msg) => return Err(msg),
            }
        }

        let message = if tool_calls.is_empty() {
            Message::assistant(&content)
        } else {
            Message::assistant_with_tools(
                if content.is_empty() {
                    None
                } else {
                    Some(content)
                },
                tool_calls,
            )
        };

        Ok(ChatResponse {
            id: String::new(),
            choices: vec![Choice {
                index: 0,
                message,
                finish_reason: Some("stop".to_string()),
            }],
            usage,
        })
    }

    async fn chat_stream_responses(
        &self,
        base_url: &str,
        access_token: &str,
        account_id: Option<&str>,
        token_source: &'static str,
        model: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) {
        use futures_util::StreamExt;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let body = build_responses_body(
            model,
            messages,
            tools,
            self.max_output_tokens,
            true,
            &self.reasoning,
        );
        let mut current = access_token.to_string();
        let mut source = token_source;
        if crate::auth::auth_debug() {
            eprintln!(
                "forge: responses request \u{2192} {} as {model}\n\
                 \u{2514} credential: {}, from {source}",
                base_url.trim_end_matches('/'),
                crate::auth::credential_shape(&current),
            );
        }
        let mut account = account_id.map(str::to_string);
        let mut auth_retry = true;
        let mut server_retries: u8 = 3; // retry transient 5xx errors up to 3 times

        let response = loop {
            let resp = match within_idle_limit(self.responses_request(
                base_url,
                &current,
                account.as_deref(),
                &body,
                true,
            ))
            .await
            {
                Err(limit) => {
                    let _ = tx.send(StreamEvent::Error(stalled_request_message(limit, "a response")));
                    return;
                }
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    let _ = tx.send(StreamEvent::Error(format!("Network error: {}", e)));
                    return;
                }
            };

            // bastion: never rotate the OAuth refresh token from inside the OS —
            // rotating it invalidates the copies on the user's host machines.
            // A 401 is reported as it came.
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED
                && auth_retry
                && !cfg!(feature = "bastion")
            {
                auth_retry = false;
                let http = crate::http_client();
                match crate::auth::get_valid_chatgpt_token_force_refresh(&http).await {
                    Ok(tokens) => {
                        current = tokens.access_token;
                        account = tokens.account_id;
                        source = "refreshed after a 401";
                        continue;
                    }
                    Err(e) => {
                        let _ = tx.send(StreamEvent::Error(format!("ChatGPT auth error: {}", e)));
                        return;
                    }
                }
            }

            // Retry transient server errors (500, 502, 503, 504)
            if resp.status().is_server_error() && server_retries > 0 {
                server_retries -= 1;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }

            // Only this backend reports what the subscription has left, and it
            // does so on every response — a success is when a budget is most
            // worth showing, since nothing has gone wrong yet.
            let limits = parse_usage_limits(resp.headers());
            if limits.primary.is_some() || limits.secondary.is_some() {
                let _ = tx.send(StreamEvent::Limits(limits.clone()));
            }

            if !resp.status().is_success() {
                let status = resp.status();
                let err_body = resp.text().await.unwrap_or_default();

                // A spent allowance is not a fault, and the diagnostic block
                // below is for faults. Nothing is wrong with the request, the
                // credential or the connection, so none of that is worth
                // printing: say which allowance, and when it returns.
                if let Some(plain) = describe_usage_limit(&err_body, &limits) {
                    let _ = tx.send(StreamEvent::LimitReached(plain));
                    return;
                }

                // The provider names the credential it rejected but nothing
                // about where it came from, and this backend has several
                // construction paths. Saying which one supplied the token
                // turns "some key is wrong" into a single place to look.
                let _ = tx.send(StreamEvent::Error(format!(
                    "Responses API error ({status}): {err_body}\n\
                     \u{2514} sent to {url}/responses as model {model}\n\
                     \u{2514} credential: {shape}, from {source}\n\
                     \u{2514} account header: {account_state}",
                    url = base_url.trim_end_matches('/'),
                    shape = crate::auth::credential_shape(&current),
                    account_state = if account.is_some() { "sent" } else { "absent" },
                )));
                return;
            }

            break resp;
        };

        let stream = tokio_util::io::StreamReader::new(
            response
                .bytes_stream()
                .map(|r| r.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))),
        );
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let mut event_type = String::new();
        let mut usage: Option<Usage> = None;
        let mut reasoning_emitted = false;
        let mut streamed_text = String::new();
        let mut completed = false;

        loop {
            line.clear();
            let read = match within_idle_limit(reader.read_line(&mut line)).await {
                Ok(read) => read,
                Err(limit) => {
                    let _ = tx.send(StreamEvent::Error(stalled_request_message(
                        limit,
                        "the rest of the stream",
                    )));
                    return;
                }
            };
            match read {
                Ok(0) => break,
                Err(e) => {
                    let _ = tx.send(StreamEvent::Error(format!(
                        "Responses API stream read error: {}",
                        e
                    )));
                    return;
                }
                Ok(_) => {}
            }
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                event_type.clear();
                continue;
            }
            if let Some(ev) = trimmed.strip_prefix("event: ") {
                event_type = ev.to_string();
                continue;
            }
            let data = match trimmed.strip_prefix("data: ") {
                Some(d) => d,
                None => continue,
            };
            if data == "[DONE]" {
                break;
            }
            let json: serde_json::Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            match event_type.as_str() {
                "response.output_text.delta" => {
                    if let Some(delta) = json.get("delta").and_then(|v| v.as_str()) {
                        if !delta.is_empty() {
                            streamed_text.push_str(delta);
                            let _ = tx.send(StreamEvent::Token(delta.to_string()));
                        }
                    }
                }
                "response.output_text.done" => {
                    if let Some(final_text) = json.get("text").and_then(|v| v.as_str()) {
                        if let Some(missing) =
                            missing_responses_text_suffix(&streamed_text, final_text)
                        {
                            streamed_text.push_str(&missing);
                            let _ = tx.send(StreamEvent::Token(missing));
                        }
                    }
                }
                "response.output_item.done" => {
                    let item = json.get("item").unwrap_or(&json);
                    if item.get("type").and_then(|v| v.as_str()) == Some("function_call") {
                        if let Some(tc) = response_item_to_tool_call(item) {
                            let _ = tx.send(StreamEvent::ToolCall(tc));
                        }
                    }
                }
                event if event.contains("reasoning") => {
                    if !reasoning_emitted {
                        reasoning_emitted = true;
                        let _ = tx.send(StreamEvent::Reasoning);
                    }
                }
                "response.completed" => {
                    let response = json.get("response").unwrap_or(&json);
                    usage = parse_responses_usage(response.get("usage"));
                    if let Some(final_text) = extract_responses_text(response) {
                        if let Some(missing) =
                            missing_responses_text_suffix(&streamed_text, &final_text)
                        {
                            streamed_text.push_str(&missing);
                            let _ = tx.send(StreamEvent::Token(missing));
                        }
                    }
                    let incomplete_details =
                        response.get("incomplete_details").filter(|v| !v.is_null());
                    if response.get("status").and_then(|v| v.as_str()) == Some("incomplete")
                        || incomplete_details.is_some()
                        || responses_output_has_incomplete_item(response)
                    {
                        let details = response
                            .get("incomplete_details")
                            .filter(|v| !v.is_null())
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "status=incomplete".to_string());
                        let _ = tx.send(StreamEvent::Error(format!(
                            "Responses API response incomplete: {}",
                            details
                        )));
                        return;
                    }
                    completed = true;
                    break;
                }
                "response.failed" | "response.incomplete" => {
                    let _ = tx.send(StreamEvent::Error(responses_failure_message(
                        &event_type, data,
                    )));
                    return;
                }
                _ => {}
            }
        }

        if !completed {
            let _ = tx.send(StreamEvent::Error("Responses API stream ended before completion".into()));
            return;
        }
        let _ = tx.send(StreamEvent::Done { usage });
    }

    fn responses_request(
        &self,
        base_url: &str,
        token: &str,
        account_id: Option<&str>,
        body: &serde_json::Value,
        stream: bool,
    ) -> impl std::future::Future<Output = Result<reqwest::Response, reqwest::Error>> + '_ {
        let url = format!("{}/responses", base_url.trim_end_matches('/'));
        let mut req = self
            .client
            .post(url)
            .bearer_auth(token)
            .header("content-type", "application/json");
        if stream {
            req = req
                .header("accept", "text/event-stream")
                .header("accept-encoding", "identity");
        }
        if let Some(account_id) = account_id {
            req = req.header("ChatGPT-Account-ID", account_id);
            req = req.header("chatgpt-account-id", account_id);
        }
        req.json(body).send()
    }

    // ── Context length probe ─────────────────────────────────────────────────

    /// Query the server's /models endpoint to detect the context window size.
    pub async fn fetch_context_length(&self, model_id: &str) -> Option<usize> {
        // bastion: the in-OS TCP backend is single-connection, and this probe
        // would race the turn's own request on a second one. The configured
        // max_context_tokens stands instead.
        #[cfg(feature = "bastion")]
        {
            let _ = model_id;
            return None;
        }
        #[allow(unreachable_code)]
        match self.backend.as_ref() {
            Backend::Anthropic {
                base_url,
                auth_token,
            } => {
                return self
                    .fetch_anthropic_context_length(base_url, auth_token, model_id)
                    .await;
            }
            Backend::ChatGptCodex { .. } => {
                return None;
            }
            Backend::OpenAi { .. } => {}
        }

        let (base_url, api_key) = match self.backend.as_ref() {
            Backend::OpenAi { base_url, api_key } => (base_url, api_key),
            Backend::ChatGptCodex { .. } => unreachable!(),
            Backend::Anthropic { .. } => unreachable!(),
        };

        let url = format!("{}/models", base_url);
        let req = with_openai_auth(self.client.get(&url), api_key);
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), req.send())
            .await
            .ok()?
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let json: serde_json::Value = response.json().await.ok()?;
        let data = json.get("data")?.as_array()?;

        let model_entry = data
            .iter()
            .find(|m| m.get("id").and_then(|v| v.as_str()) == Some(model_id));
        let entry = model_entry.or_else(|| data.first())?;

        for field in &[
            "loaded_context_length",
            "max_context_length",
            "max_model_len",
            "context_length",
        ] {
            if let Some(val) = entry.get(field).and_then(|v| v.as_u64()) {
                if val > 0 {
                    return Some(val as usize);
                }
            }
        }

        None
    }

    async fn fetch_anthropic_context_length(
        &self,
        base_url: &str,
        auth_token: &str,
        model_id: &str,
    ) -> Option<usize> {
        let url = format!("{}/v1/models/{}", base_url, model_id);
        let req = self
            .client
            .get(&url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("x-api-key", auth_token);
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), req.send())
            .await
            .ok()?
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let json: serde_json::Value = response.json().await.ok()?;
        // Anthropic model info: { "context_window": 200000, ... }
        json.get("context_window")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
    }

    pub async fn chat_simple(&self, model: &str, user_message: &str) -> Result<String, String> {
        let messages = vec![
            Message::system("You are a helpful assistant."),
            Message::user(user_message),
        ];

        let response = self.chat(model, &messages, &[]).await?;

        match response.choices.first() {
            Some(choice) => {
                if let Some(content) = &choice.message.content {
                    Ok(content.clone())
                } else {
                    Err("No content in response".to_string())
                }
            }
            None => Err("Empty response".to_string()),
        }
    }
}

// ── Format conversion: Forge ↔ Responses API ────────────────────────────────

fn build_responses_body(
    model: &str,
    messages: &[Message],
    tools: &[ToolDefinition],
    _max_output_tokens: u32,
    stream: bool,
    reasoning: &EndpointReasoningConfig,
) -> serde_json::Value {
    // Only the first system message — the base prompt. Every system message used
    // to be concatenated here, and `instructions` is the front of the request,
    // which is what OpenAI matches its prompt cache against. So each nudge,
    // notice and correction the agent injects mid-conversation was moved to the
    // front, invalidating the cache for everything behind it: in an active
    // session most turns re-billed the whole conversation.
    //
    // It also put them where they could not be read properly. "You have run this
    // command three times in a row" is written to land at the moment it
    // happened; hoisted into the system prompt it reads as a standing
    // instruction with no referent. Later system messages now stay in place.
    let instructions = messages
        .iter()
        .find(|m| m.role == "system")
        .and_then(|m| m.content.as_deref())
        .unwrap_or("")
        .to_string();

    let input = convert_messages_to_responses_input(messages);
    let response_tools = convert_tools_to_responses(tools);

    let mut body = serde_json::json!({
        "model": model,
        "input": input,
        "stream": stream,
        "store": false,
        "parallel_tool_calls": true,
    });
    if !instructions.is_empty() {
        body["instructions"] = serde_json::Value::String(instructions);
    }
    if !response_tools.is_empty() {
        body["tools"] = serde_json::Value::Array(response_tools);
    }
    let effort = match reasoning.chatgpt_codex.effort {
        ChatGptReasoningEffort::ProviderDefault => None,
        ChatGptReasoningEffort::None => Some("none"),
        ChatGptReasoningEffort::Minimal => Some("minimal"),
        ChatGptReasoningEffort::Low => Some("low"),
        ChatGptReasoningEffort::Medium => Some("medium"),
        ChatGptReasoningEffort::High => Some("high"),
        ChatGptReasoningEffort::Xhigh => Some("xhigh"),
    };
    if let Some(effort) = effort {
        body["reasoning"] = serde_json::json!({ "effort": effort });
    }
    body
}

fn convert_tools_to_responses(tools: &[ToolDefinition]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "type": "function",
                "name": tool.function.name,
                "description": tool.function.description,
                "parameters": tool.function.parameters,
            })
        })
        .collect()
}

fn extract_responses_text(json: &serde_json::Value) -> Option<String> {
    if let Some(text) = json.get("output_text").and_then(|v| v.as_str()) {
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }

    let mut out = String::new();
    if let Some(items) = json.get("output").and_then(|v| v.as_array()) {
        for item in items {
            if let Some(content) = item.get("content").and_then(|v| v.as_array()) {
                for block in content {
                    let kind = block.get("type").and_then(|v| v.as_str());
                    if matches!(kind, Some("output_text") | Some("text")) {
                        if let Some(text) = block
                            .get("text")
                            .or_else(|| block.get("output_text"))
                            .and_then(|v| v.as_str())
                        {
                            out.push_str(text);
                        }
                    }
                }
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn missing_responses_text_suffix(current: &str, final_text: &str) -> Option<String> {
    if final_text.is_empty() || final_text == current {
        return None;
    }
    if current.is_empty() {
        return Some(final_text.to_string());
    }
    if let Some(missing) = final_text.strip_prefix(current) {
        return (!missing.is_empty()).then(|| missing.to_string());
    }

    // If a provider dropped or reordered a delta near the boundary, append only
    // the non-overlapping tail instead of duplicating the entire final text.
    let max_overlap = current.len().min(final_text.len());
    for overlap in (1..=max_overlap).rev() {
        if current.is_char_boundary(current.len() - overlap)
            && final_text.is_char_boundary(overlap)
            && current[current.len() - overlap..] == final_text[..overlap]
        {
            let missing = &final_text[overlap..];
            return (!missing.is_empty()).then(|| missing.to_string());
        }
    }

    None
}

fn responses_output_has_incomplete_item(response: &serde_json::Value) -> bool {
    response
        .get("output")
        .and_then(|v| v.as_array())
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("status").and_then(|v| v.as_str()) == Some("incomplete")
                    || item
                        .get("content")
                        .and_then(|v| v.as_array())
                        .is_some_and(|content| {
                            content.iter().any(|block| {
                                block.get("status").and_then(|v| v.as_str()) == Some("incomplete")
                            })
                        })
            })
        })
}

/// Build the OpenAI-compatible `messages` array from Forge history.
///
/// Forge injects mid-conversation `system`-role messages (continuation nudges,
/// loop reminders, plan-mode addenda, shell-repeat warnings, etc.). Permissive
/// servers (OpenAI, vLLM, llama.cpp) accept `system` anywhere, but stricter
/// ones — notably mlx_lm — reject any `system` message that isn't first
/// ("System message must be at the beginning."). We keep the leading system
/// prompt and demote every later `system` message to `user`, preserving its
/// text and tagging unmarked entries so the model still reads them as
/// directives.
fn build_openai_messages(messages: &[Message]) -> serde_json::Value {
    let mut leading_system_seen = false;
    let arr: Vec<serde_json::Value> = messages
        .iter()
        .map(|m| {
            let mut v = serde_json::to_value(m).unwrap_or(serde_json::Value::Null);
            if m.role == "system" {
                if leading_system_seen {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert(
                            "role".to_string(),
                            serde_json::Value::String("user".to_string()),
                        );
                        if let Some(c) = obj.get("content").and_then(|c| c.as_str()) {
                            if !c.trim_start().starts_with('[') {
                                let tagged = format!("[System] {}", c);
                                obj.insert(
                                    "content".to_string(),
                                    serde_json::Value::String(tagged),
                                );
                            }
                        }
                    }
                } else {
                    leading_system_seen = true;
                }
            }
            v
        })
        .collect();
    serde_json::Value::Array(arr)
}

/// True if `text`, after stripping `<think>` and `<tool_call>` blocks, still
/// contains a genuine textual answer. Used to gate the leaked-tool-call
/// recovery so it never fires when the model actually produced prose.
fn has_visible_text(text: &str) -> bool {
    let without_think = strip_think_blocks(text);
    let mut remaining = without_think.as_str();
    let mut cleaned = String::new();
    while let Some(start) = remaining.find("<tool_call>") {
        cleaned.push_str(&remaining[..start]);
        let after = &remaining[start + "<tool_call>".len()..];
        match after.find("</tool_call>") {
            Some(end) => remaining = &after[end + "</tool_call>".len()..],
            None => {
                remaining = "";
                break;
            }
        }
    }
    cleaned.push_str(remaining);
    !cleaned.trim().is_empty()
}

/// Extract leaked tool calls from raw model text that a server failed to parse
/// into structured `tool_calls`. Returns `(name, arguments_json)` pairs for each
/// complete `<tool_call>…</tool_call>` block, supporting both the JSON/Hermes
/// form (`{"name":…,"arguments":{…}}`) and Qwen3-Coder's native XML dialect
/// (`<function=name><parameter=key>value</parameter></function>`).
fn extract_leaked_tool_calls(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<tool_call>") {
        let after = &rest[start + "<tool_call>".len()..];
        let end = match after.find("</tool_call>") {
            Some(e) => e,
            None => break, // unbalanced/incomplete block — do not guess
        };
        let block = &after[..end];
        rest = &after[end + "</tool_call>".len()..];
        if let Some(tc) = parse_tool_call_block(block) {
            out.push(tc);
        }
    }
    out
}

/// Parse a single `<tool_call>` block body into `(name, arguments_json)`.
fn parse_tool_call_block(block: &str) -> Option<(String, String)> {
    let trimmed = block.trim();

    // JSON / Hermes form: { "name": "...", "arguments": { ... } }
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let name = v.get("name").and_then(|n| n.as_str())?.to_string();
            if name.is_empty() {
                return None;
            }
            let args = match v.get("arguments") {
                Some(a) if a.is_string() => a.as_str().unwrap_or("{}").to_string(),
                Some(a) => a.to_string(),
                None => "{}".to_string(),
            };
            return Some((name, args));
        }
    }

    // Qwen3-Coder XML dialect:
    // <function=NAME><parameter=KEY>VALUE</parameter>...</function>
    let fstart = trimmed.find("<function=")?;
    let after_fn = &trimmed[fstart + "<function=".len()..];
    let name_end = after_fn.find('>')?;
    let name = after_fn[..name_end].trim().to_string();
    if name.is_empty() {
        return None;
    }
    let mut body = &after_fn[name_end + 1..];
    let mut args = serde_json::Map::new();
    while let Some(ps) = body.find("<parameter=") {
        let after_p = &body[ps + "<parameter=".len()..];
        let key_end = match after_p.find('>') {
            Some(k) => k,
            None => break,
        };
        let key = after_p[..key_end].trim().to_string();
        let val_region = &after_p[key_end + 1..];
        let val_end = match val_region.find("</parameter>") {
            Some(v) => v,
            None => break,
        };
        let raw_val = val_region[..val_end].trim().to_string();
        body = &val_region[val_end + "</parameter>".len()..];
        // Preserve JSON numbers/bools; otherwise treat as a string.
        let jv = match serde_json::from_str::<serde_json::Value>(&raw_val) {
            Ok(v @ serde_json::Value::Number(_)) | Ok(v @ serde_json::Value::Bool(_)) => v,
            _ => serde_json::Value::String(raw_val),
        };
        if !key.is_empty() {
            args.insert(key, jv);
        }
    }
    let args_json = serde_json::Value::Object(args).to_string();
    Some((name, args_json))
}

fn convert_messages_to_responses_input(messages: &[Message]) -> Vec<serde_json::Value> {
    // The first system message went to `instructions`; the rest belong here, at
    // the point in the conversation where they were said.
    let mut base_taken = false;
    let non_system: Vec<&Message> = messages
        .iter()
        .filter(|m| {
            if m.role != "system" {
                return true;
            }
            if base_taken {
                return true;
            }
            base_taken = true;
            false
        })
        .collect();
    let mut emitted_function_call_ids = std::collections::HashSet::new();
    let mut input = Vec::new();
    for (idx, msg) in non_system.iter().enumerate() {
        match msg.role.as_str() {
            "user" => input.push(serde_json::json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": msg.content.as_deref().unwrap_or("")}],
            })),
            // `developer` is this API's name for an instruction that is not the
            // user speaking. Kept in sequence so it is read where it applies.
            "system" => input.push(serde_json::json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": msg.content.as_deref().unwrap_or("")}],
            })),
            "assistant" => {
                if let Some(content) = msg.content.as_deref().filter(|c| !c.is_empty()) {
                    input.push(serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": content}],
                    }));
                }
                if let Some(tool_calls) = &msg.tool_calls {
                    for tc in tool_calls {
                        if has_later_tool_output(&non_system, idx, &tc.id) {
                            emitted_function_call_ids.insert(tc.id.clone());
                            input.push(serde_json::json!({
                                "type": "function_call",
                                "call_id": tc.id,
                                "name": tc.function.name,
                                "arguments": tc.function.arguments,
                            }));
                        } else {
                            input.push(serde_json::json!({
                                "type": "message",
                                "role": "user",
                                "content": [{
                                    "type": "input_text",
                                    "text": format!(
                                        "[Prior assistant tool call preserved after context trimming]\nTool: {}\nCall ID: {}\nArguments:\n{}",
                                        tc.function.name,
                                        tc.id,
                                        tc.function.arguments
                                    ),
                                }],
                            }));
                        }
                    }
                }
            }
            "tool" => {
                let call_id = msg.tool_call_id.as_deref().unwrap_or("");
                if emitted_function_call_ids.contains(call_id) {
                    input.push(serde_json::json!({
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": msg.content.as_deref().unwrap_or(""),
                    }));
                } else {
                    let tool_name = msg.name.as_deref().unwrap_or("unknown");
                    input.push(serde_json::json!({
                        "type": "message",
                        "role": "user",
                        "content": [{
                            "type": "input_text",
                            "text": format!(
                                "[Prior tool result preserved after context trimming]\nTool: {}\nCall ID: {}\nOutput:\n{}",
                                tool_name,
                                call_id,
                                msg.content.as_deref().unwrap_or("")
                            ),
                        }],
                    }));
                }
            }
            _ => {}
        }
    }
    input
}

fn has_later_tool_output(messages: &[&Message], current_idx: usize, call_id: &str) -> bool {
    messages
        .iter()
        .skip(current_idx + 1)
        .any(|msg| msg.role == "tool" && msg.tool_call_id.as_deref() == Some(call_id))
}

fn response_item_to_tool_call(item: &serde_json::Value) -> Option<ToolCall> {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())?
        .to_string();
    let name = item.get("name").and_then(|v| v.as_str())?.to_string();
    let arguments = match item.get("arguments") {
        Some(v) if v.is_string() => v.as_str().unwrap_or("").to_string(),
        Some(v) => v.to_string(),
        None => "{}".to_string(),
    };
    Some(ToolCall {
        id: call_id,
        call_type: "function".to_string(),
        function: FunctionCall { name, arguments },
    })
}

fn parse_responses_usage(value: Option<&serde_json::Value>) -> Option<Usage> {
    let u = value?;
    let input = u
        .get("input_tokens")
        .or_else(|| u.get("prompt_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let output = u
        .get("output_tokens")
        .or_else(|| u.get("completion_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    // What the provider says it served from cache. Nothing read this, so whether
    // caching worked has never been observable — which is how a prefix being
    // invalidated every turn could go unnoticed indefinitely.
    let cached = u
        .get("input_tokens_details")
        .or_else(|| u.get("prompt_tokens_details"))
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let _ = cached;
    let total = u
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or((input + output) as u64) as u32;
    Some(Usage {
        prompt_tokens: input,
        completion_tokens: output,
        total_tokens: total,
    })
}

// ── Format conversion: Forge ↔ Anthropic ────────────────────────────────────

/// Split out system messages; convert the rest to Anthropic message format.
/// Consecutive tool results are batched into a single user message.
fn convert_messages_to_anthropic(messages: &[Message]) -> (Option<String>, Vec<serde_json::Value>) {
    let system = messages
        .iter()
        .filter(|m| m.role == "system")
        .filter_map(|m| m.content.as_deref())
        .collect::<Vec<_>>()
        .join("\n\n");
    let system = if system.is_empty() {
        None
    } else {
        Some(system)
    };

    let mut result: Vec<serde_json::Value> = Vec::new();
    let mut i = 0;
    let non_system = sanitize_anthropic_message_sequence(messages);

    while i < non_system.len() {
        let msg = &non_system[i];

        if msg.role == "tool" {
            // Batch consecutive tool results into one user message
            let mut tool_results = vec![forge_tool_result_to_anthropic(msg)];
            i += 1;
            while i < non_system.len() && non_system[i].role == "tool" {
                tool_results.push(forge_tool_result_to_anthropic(&non_system[i]));
                i += 1;
            }
            result.push(serde_json::json!({
                "role": "user",
                "content": tool_results,
            }));
        } else if msg.role == "assistant" {
            result.push(forge_assistant_to_anthropic(msg));
            i += 1;
        } else {
            // user message
            result.push(serde_json::json!({
                "role": "user",
                "content": msg.content.as_deref().unwrap_or(""),
            }));
            i += 1;
        }
    }

    if result.is_empty() {
        result.push(serde_json::json!({
            "role": "user",
            "content": "Continue from the retained context.",
        }));
    } else if result
        .last()
        .and_then(|msg| msg.get("role"))
        .and_then(|role| role.as_str())
        == Some("assistant")
    {
        result.push(serde_json::json!({
            "role": "user",
            "content": "Continue from the retained context.",
        }));
    }

    (system, result)
}

fn sanitize_anthropic_message_sequence(messages: &[Message]) -> Vec<Message> {
    let non_system: Vec<&Message> = messages.iter().filter(|m| m.role != "system").collect();
    let mut sanitized: Vec<Message> = Vec::new();
    let mut i = 0;

    while i < non_system.len() {
        let msg = non_system[i];

        if msg.role == "tool" {
            i += 1;
            continue;
        }

        if let Some(tool_calls) = msg.tool_calls.as_ref().filter(|calls| !calls.is_empty()) {
            let mut j = i + 1;
            let mut result_ids = std::collections::HashSet::new();
            while j < non_system.len() && non_system[j].role == "tool" {
                if let Some(id) = non_system[j].tool_call_id.as_deref() {
                    result_ids.insert(id);
                }
                j += 1;
            }

            let has_all_results = tool_calls
                .iter()
                .all(|tc| result_ids.contains(tc.id.as_str()));
            if has_all_results {
                sanitized.push(msg.clone());
                sanitized.extend(non_system[i + 1..j].iter().map(|m| (*m).clone()));
                i = j;
                continue;
            }

            let mut text_only = msg.clone();
            text_only.tool_calls = None;
            if text_only
                .content
                .as_deref()
                .is_some_and(|content| !content.is_empty())
            {
                sanitized.push(text_only);
            }
            i += 1;
            continue;
        }

        sanitized.push(msg.clone());
        i += 1;
    }

    sanitized
}

fn forge_tool_result_to_anthropic(msg: &Message) -> serde_json::Value {
    serde_json::json!({
        "type": "tool_result",
        "tool_use_id": msg.tool_call_id.as_deref().unwrap_or(""),
        "content": msg.content.as_deref().unwrap_or(""),
    })
}

fn forge_assistant_to_anthropic(msg: &Message) -> serde_json::Value {
    let mut content: Vec<serde_json::Value> = Vec::new();

    if let Some(text) = &msg.content {
        if !text.is_empty() {
            content.push(serde_json::json!({"type": "text", "text": text}));
        }
    }

    if let Some(tool_calls) = &msg.tool_calls {
        for tc in tool_calls {
            let input: serde_json::Value =
                serde_json::from_str(&tc.function.arguments).unwrap_or(serde_json::json!({}));
            content.push(serde_json::json!({
                "type": "tool_use",
                "id": tc.id,
                "name": tc.function.name,
                "input": input,
            }));
        }
    }

    if content.is_empty() {
        content.push(serde_json::json!({"type": "text", "text": ""}));
    }

    serde_json::json!({ "role": "assistant", "content": content })
}

fn convert_tools_to_anthropic(tools: &[ToolDefinition]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.function.name,
                "description": t.function.description,
                "input_schema": t.function.parameters,
            })
        })
        .collect()
}

/// Convert an Anthropic /v1/messages response into Forge's ChatResponse.
fn convert_anthropic_response(json: serde_json::Value) -> Result<ChatResponse, String> {
    let id = json["id"].as_str().unwrap_or("").to_string();

    // Collect text content
    let mut text_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();

    if let Some(content) = json["content"].as_array() {
        for block in content {
            match block["type"].as_str() {
                Some("text") => {
                    if let Some(t) = block["text"].as_str() {
                        text_parts.push(t.to_string());
                    }
                }
                Some("tool_use") => {
                    let tc_id = block["id"].as_str().unwrap_or("").to_string();
                    let name = block["name"].as_str().unwrap_or("").to_string();
                    let input = &block["input"];
                    let arguments =
                        serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string());
                    tool_calls.push(ToolCall {
                        id: tc_id,
                        call_type: "function".to_string(),
                        function: FunctionCall { name, arguments },
                    });
                }
                _ => {}
            }
        }
    }

    let text_content = if text_parts.is_empty() {
        None
    } else {
        Some(text_parts.join(""))
    };
    let stop_reason = json["stop_reason"].as_str().map(|s| s.to_string());

    let message = if tool_calls.is_empty() {
        Message {
            role: "assistant".to_string(),
            content: text_content,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    } else {
        Message {
            role: "assistant".to_string(),
            content: text_content,
            tool_calls: Some(tool_calls),
            tool_call_id: None,
            name: None,
        }
    };

    let usage = json["usage"].as_object().map(|u| Usage {
        prompt_tokens: u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        completion_tokens: u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        total_tokens: (u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0)
            + u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0))
            as u32,
    });

    let finish_reason = stop_reason.map(|r| match r.as_str() {
        "tool_use" => "tool_calls".to_string(),
        "end_turn" => "stop".to_string(),
        other => other.to_string(),
    });

    Ok(ChatResponse {
        id,
        choices: vec![Choice {
            index: 0,
            message,
            finish_reason,
        }],
        usage,
    })
}

/// A provider's error body, reduced to something a person can read.
///
/// What arrives here is whatever the server felt like sending. One 501 produced
/// a complete HTML page: 21 lines and 571 characters of `<!DOCTYPE html>` and
/// CSS, rendered verbatim into the chat, observed by driving the real terminal
/// UI. Others send a JSON object. Neither belongs in a sentence.
///
/// The useful part is almost always a `message` field or the first line of
/// prose, so that is what is kept, capped. The full body still reaches the
/// session log, which is where something this size belongs.
/// One sentence of advice for a failure caused by how the server was
/// started, or `None` when the error is not one of those.
///
/// Narrow on purpose. This is for faults that no retry can clear and that
/// name a *setting* rather than a mistake in the request — the case where
/// the person reading the error is also the one who launched the server, so
/// the fix is a flag on a command they ran. Everything else is left to say
/// what the provider said; a guess appended to an error is worse than no
/// guess, because it sends someone to look in the wrong place.
pub fn server_configuration_hint(body: &str) -> Option<&'static str> {
    let lower = body.to_lowercase();
    // vLLM refuses `tool_choice: "auto"` unless it was launched to support
    // it. Forge never sends that field — the server applies it as the
    // default once a request carries tools at all — so nothing about the
    // request can be changed to avoid this, which is exactly why the error
    // needs to say where to go.
    if lower.contains("enable-auto-tool-choice") || lower.contains("tool-call-parser") {
        return Some(
            "This server was started without tool support. Restart it with \
             --enable-auto-tool-choice and --tool-call-parser set to the parser \
             for the model being served; until then it can answer but cannot \
             use any tool.",
        );
    }
    None
}

pub fn condense_error_body(body: &str) -> String {
    const LIMIT: usize = 200;

    // A JSON error object: the provider has already picked out the sentence.
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        let picked = v
            .get("error")
            .and_then(|e| e.get("message"))
            .or_else(|| v.get("message"))
            .or_else(|| v.get("detail"))
            .and_then(|m| m.as_str());
        if let Some(msg) = picked {
            return truncate_for_display(msg, LIMIT);
        }
    }

    // Markup is a page, not a message. Say what it was rather than printing it.
    let head = body.trim_start();
    if head.starts_with("<!DOCTYPE") || head.starts_with("<html") || head.starts_with('<') {
        let title = body
            .split_once("<title>")
            .and_then(|(_, rest)| rest.split_once("</title>"))
            .map(|(t, _)| t.trim().to_string());
        return match title {
            Some(t) if !t.is_empty() => {
                format!("an HTML error page ({})", truncate_for_display(&t, 80))
            }
            _ => format!("an HTML error page, {} bytes", body.len()),
        };
    }

    let first = body.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    truncate_for_display(first, LIMIT)
}

/// `text`, or its first `limit` characters with an ellipsis.
///
/// Counted in characters rather than bytes: slicing a UTF-8 string at a byte
/// offset panics mid-character, and an error path is the worst place to learn
/// that.
fn truncate_for_display(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let kept: String = text.chars().take(limit).collect();
    format!("{}…", kept.trim_end())
}

/// Whether an error is the provider refusing the content, rather than failing.
///
/// Returns the code it was recognised by, so a caller can name it.
///
/// This distinction was missing, and its absence cost more than a bad message.
/// A refusal used to arrive as the whole SSE payload pasted into one string —
/// and that payload embeds every tool definition, one of which describes a
/// parameter as "Maximum number of results". The caller's context-overflow test
/// asks whether the error text contains "maximum". So a moderation cut was read
/// as an oversized request, which trims the conversation to fit and carries on:
/// the thread was silently deleted and the block never reported. Measured
/// against the real payload from a report, not supposed.
///
/// A refusal is terminal. Retrying the same content gets refused again, and
/// shrinking the history does not make forbidden content allowed.
pub fn provider_refusal(error: &str) -> Option<&'static str> {
    // Codes first: they are unambiguous, where prose is a guess.
    const CODES: &[&str] = &[
        "cyber_policy",
        "content_policy",
        "content_filter",
        "safety_violation",
        "moderation_blocked",
    ];
    let lower = error.to_lowercase();
    for code in CODES {
        if lower.contains(code) {
            return Some(code);
        }
    }
    // Prose, for providers that send no code. Kept narrow: a phrase a refusal
    // uses and an ordinary failure does not.
    const PHRASES: &[(&str, &str)] = &[
        ("flagged for possible", "flagged"),
        ("violates our", "policy"),
        ("against our usage policies", "usage_policy"),
    ];
    for (phrase, name) in PHRASES {
        if lower.contains(phrase) {
            return Some(name);
        }
    }
    None
}

/// What a `response.failed` or `response.incomplete` event actually says.
///
/// The whole SSE payload used to be pasted into the error. That payload is a
/// JSON object hundreds of characters wide whose first field is `"type"`, so
/// anything that clips a long error showed `{"type":"resp…` and stopped before
/// the reason — which is the only part worth reading. Reported from use exactly
/// that way: an error nobody could act on.
///
/// The reason lives in `response.error.message` for a failure and in
/// `response.incomplete_details.reason` for an incomplete one. Both are pulled
/// out here, with the status and error code when present, and the raw payload
/// is kept only when nothing could be parsed out of it — in which case saying
/// so is better than implying the text was chosen.
fn responses_failure_message(event_type: &str, data: &str) -> String {
    let parsed: Option<serde_json::Value> = serde_json::from_str(data).ok();
    // Either the event wrapper `{"type":..,"response":{..}}` or, defensively, a
    // bare response object.
    let response = parsed.as_ref().and_then(|v| {
        v.get("response").filter(|r| !r.is_null()).or(Some(v))
    });

    let field = |obj: Option<&serde_json::Value>, path: &[&str]| -> Option<String> {
        let mut cur = obj?;
        for key in path {
            cur = cur.get(*key)?;
        }
        cur.as_str().map(str::to_string)
    };

    let mut parts: Vec<String> = Vec::new();
    if let Some(message) = field(response, &["error", "message"]) {
        parts.push(message);
    }
    if let Some(reason) = field(response, &["incomplete_details", "reason"]) {
        parts.push(format!("reason: {reason}"));
    }
    if let Some(code) = field(response, &["error", "code"]) {
        parts.push(format!("code: {code}"));
    }
    if let Some(status) = field(response, &["status"]) {
        parts.push(format!("status: {status}"));
    }

    if parts.is_empty() {
        // Nothing recognisable. The payload is all there is, so it travels —
        // but labelled as unparsed rather than presented as an explanation.
        return format!("{event_type} with no error detail; raw payload: {data}");
    }
    format!("{event_type}: {}", parts.join(" — "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GLM pre-opens its think block in the *prompt*, so the model never
    /// writes an opening tag and this filter never enters think mode.
    ///
    /// Read from the chat template of the model being served
    /// (`/checkpoint/chat_template.jinja`), which ends its generation prompt
    /// with `<|assistant|>{{- '<think>' -}}`. The completion is therefore
    /// `…reasoning…</think>…answer…` with no `<think>` in it, so the
    /// reasoning is emitted as the answer and the stray `</think>` is
    /// printed along with it. That is what a GLM endpoint looks like in the
    /// panel, and it is this filter's fault, not the server's.
    ///
    /// Ignored because the obvious fix is wrong. Holding the start of the
    /// stream back until a `</think>` either arrives or cannot be coming
    /// does separate them — and loses that held text on every stream that is
    /// cut off first, which the resilience suite catches in five places at
    /// once: incomplete EOF, broken transport, cancellation, a stall, and an
    /// output limit. Partial output surviving truncation matters more than
    /// this does.
    ///
    /// The fix that does not trade one for the other is server-side:
    /// `--reasoning-parser` puts the reasoning in `reasoning_content`, which
    /// is already handled above and labelled correctly. A client-side answer
    /// needs to know the model pre-opens the block *before* the stream
    /// starts, rather than inferring it from content that may never arrive.
    #[test]
    #[ignore = "known: GLM opens its think block in the prompt — see comment"]
    fn a_stream_that_opens_inside_a_think_block_is_still_separated() {
        let mut f = ThinkBlockFilter::new();
        let visible = f.push("count the sheep: 9 stay</think>Nine are left.");
        assert_eq!(visible, "Nine are left.");
        assert_eq!(f.take_thinking(), "count the sheep: 9 stay");
    }

    /// A model that reasons in the open writes its thinking into the same
    /// channel as its answer, wrapped in `<think>`. It used to be stripped
    /// and thrown away, or — with `preserve_thinking` on — left in the
    /// answer, where it reads as the model rambling at you. Neither labels
    /// it. It is reasoning, and now leaves by the reasoning door.
    #[test]
    fn inline_thinking_is_kept_and_separated_from_the_answer() {
        let mut f = ThinkBlockFilter::new();
        let visible = f.push("<think>the user wants the file read</think>Here is the file.");
        assert_eq!(visible, "Here is the file.");
        assert_eq!(f.take_thinking(), "the user wants the file read");
    }

    /// Taken once: a second call must not resend what was already sent, or
    /// the reasoning panel repeats itself for the length of the turn.
    #[test]
    fn thinking_is_handed_over_once() {
        let mut f = ThinkBlockFilter::new();
        f.push("<think>abc</think>answer");
        assert_eq!(f.take_thinking(), "abc");
        assert_eq!(f.take_thinking(), "");
    }

    /// Streamed a token at a time, which is how it actually arrives — and
    /// with the tags split across chunk boundaries, which is the case that
    /// breaks naive matching.
    #[test]
    fn thinking_split_across_chunks_is_reassembled() {
        let mut f = ThinkBlockFilter::new();
        let mut visible = String::new();
        let mut thought = String::new();
        for chunk in ["<thi", "nk>wei", "gh the options</thi", "nk>The ans", "wer."] {
            visible.push_str(&f.push(chunk));
            thought.push_str(&f.take_thinking());
        }
        visible.push_str(&f.finish());
        assert_eq!(visible, "The answer.");
        assert_eq!(thought, "weigh the options");
    }

    /// A turn that ends mid-thought — the model was cut off, or the stream
    /// dropped. What was held back is reasoning, and must not be flushed
    /// into the answer as if it were one.
    #[test]
    fn an_unterminated_think_block_does_not_become_the_answer() {
        let mut f = ThinkBlockFilter::new();
        let visible = f.push("<think>still working it out");
        assert_eq!(visible, "");
        assert_eq!(f.finish(), "", "unfinished reasoning leaked into the answer");
    }

    /// Text with no thinking in it is untouched.
    #[test]
    fn an_ordinary_answer_passes_through_whole() {
        let mut f = ThinkBlockFilter::new();
        let mut visible = f.push("Just an answer, no tags.");
        visible.push_str(&f.finish());
        assert_eq!(visible, "Just an answer, no tags.");
    }

    /// Several blocks in one turn, which GLM does when it reconsiders.
    #[test]
    fn more_than_one_think_block_is_all_collected() {
        let mut f = ThinkBlockFilter::new();
        let mut visible = f.push("<think>first</think>A<think>second</think>B");
        let thought = f.take_thinking();
        visible.push_str(&f.finish());
        assert_eq!(visible, "AB");
        assert_eq!(thought, "firstsecond");
    }

    /// The exact body a vLLM server returns when it was started without tool
    /// support, reported from a local model running under skip-all.
    const VLLM_NO_TOOL_SUPPORT: &str = r#"{"error":{"message":"\"auto\" tool choice requires --enable-auto-tool-choice and --tool-call-parser to be set","type":"BadRequestError","param":null,"code":400}}"#;

    /// What reached the chat was the whole JSON object. The sentence inside
    /// it is the only part anyone can act on.
    #[test]
    fn the_vllm_tool_support_error_condenses_to_its_sentence() {
        let out = condense_error_body(VLLM_NO_TOOL_SUPPORT);
        assert_eq!(
            out,
            "\"auto\" tool choice requires --enable-auto-tool-choice and \
             --tool-call-parser to be set",
        );
        assert!(!out.contains('{'), "the JSON object survived: {out}");
    }

    /// And it says where to go. Forge never sends `tool_choice` — the server
    /// applies `auto` itself once a request carries tools — so there is
    /// nothing about the request to change, and an error naming two flags
    /// without saying they belong on the server's own command line sends
    /// someone looking through Forge's settings for them.
    #[test]
    fn the_vllm_tool_support_error_says_what_to_do_about_it() {
        let hint = server_configuration_hint(VLLM_NO_TOOL_SUPPORT)
            .expect("no advice offered for a server started without tool support");
        assert!(hint.contains("--enable-auto-tool-choice"), "{hint}");
        assert!(hint.contains("--tool-call-parser"), "{hint}");
        assert!(hint.to_lowercase().contains("restart"), "{hint}");
    }

    /// Only that fault. An ordinary bad request gets the provider's own words
    /// and no invented advice.
    #[test]
    fn an_unrelated_failure_gets_no_advice() {
        for body in [
            r#"{"error":{"message":"context length exceeded","code":400}}"#,
            r#"{"error":{"message":"invalid api key","code":401}}"#,
            "Internal Server Error",
        ] {
            assert_eq!(server_configuration_hint(body), None, "{body}");
        }
    }

    /// The 501 observed by driving the real terminal UI: a whole HTML page, 21
    /// lines and 571 characters, rendered into the chat.
    #[test]
    fn an_html_error_page_is_described_not_printed() {
        let body = "<!DOCTYPE HTML>\n<html lang=\"en\">\n<head>\n<title>Error response</title>\n\
                    <style type=\"text/css\">:root { color-scheme: light dark; }</style>\n\
                    </head>\n<body>\n<h1>501 Not Implemented</h1>\n</body>\n</html>";
        let out = condense_error_body(body);
        assert!(out.contains("HTML error page"), "{out}");
        assert!(out.contains("Error response"), "the title is the useful part: {out}");
        assert!(!out.contains("<"), "markup survived: {out}");
        assert!(out.chars().count() < 80, "{} chars: {out}", out.chars().count());
    }

    /// A JSON body has already picked out the sentence; use it.
    #[test]
    fn a_json_error_body_keeps_only_its_message() {
        let out = condense_error_body(
            r#"{"error":{"code":"rate_limit","message":"Rate limit reached for requests."}}"#,
        );
        assert_eq!(out, "Rate limit reached for requests.");
    }

    /// The discriminating case: a short plain message must survive untouched.
    /// A function that always summarised would pass the two above and throw
    /// away every error worth reading.
    #[test]
    fn a_plain_message_is_left_alone() {
        assert_eq!(condense_error_body("upstream connect error"), "upstream connect error");
    }

    /// And anything enormous is cut on a character boundary, not a byte one.
    #[test]
    fn a_huge_body_is_truncated_without_splitting_a_character() {
        let out = condense_error_body(&"日本語のエラー".repeat(200));
        assert!(out.chars().count() <= 201, "{} chars", out.chars().count());
        assert!(out.ends_with('…'), "{out}");
    }

    /// The refusal from the report is recognised as one.
    #[test]
    fn a_policy_refusal_is_recognised() {
        let msg = "response.failed: This content was flagged for possible cybersecurity \
                   risk. — code: cyber_policy — status: failed";
        assert_eq!(provider_refusal(msg), Some("cyber_policy"));
    }

    /// And the thing that actually went wrong: the raw payload a refusal used to
    /// produce contains "Maximum" from a tool description, so the caller's
    /// context-overflow test matched it and trimmed the conversation. Whatever
    /// the text looks like, a refusal must be classified as a refusal first.
    #[test]
    fn a_refusal_is_not_mistaken_for_an_oversized_request() {
        let raw = "Responses API stream ended with event response.failed: \
                   {\"error\":{\"code\":\"cyber_policy\"},\"max_results\":{\"description\":\
                   \"Maximum number of results to return.\"}}";
        assert!(raw.to_lowercase().contains("maximum"), "the hazard is gone from the fixture");
        assert_eq!(
            provider_refusal(raw),
            Some("cyber_policy"),
            "a refusal that happens to contain 'maximum' must still read as a refusal"
        );
    }

    /// The discriminating half. An ordinary failure must not be called a refusal,
    /// or every transient error would end the turn instead of being retried.
    #[test]
    fn an_ordinary_failure_is_not_a_refusal() {
        for benign in [
            "error sending request for url: connection refused",
            "context_length_exceeded: maximum context length is 128000 tokens",
            "429 resource-exhausted: at capacity",
            "Responses API stream ended before completion",
            "503 Service Unavailable",
        ] {
            assert_eq!(provider_refusal(benign), None, "{benign}");
        }
    }

    /// The cache argument, as an assertion rather than a story.
    ///
    /// `instructions` is the front of the request and OpenAI matches its prompt
    /// cache on an exact prefix. Every system message used to be concatenated
    /// into it, so a nudge injected on turn nine changed the prefix and
    /// re-billed turns one through eight. The base prompt must be all that
    /// lands there, no matter what else the agent has said since.
    #[test]
    fn an_injected_notice_does_not_change_the_cached_prefix() {
        let base = Message::system("BASE PROMPT");
        let before = vec![base.clone(), Message::user("do the thing")];
        let after = vec![
            base.clone(),
            Message::user("do the thing"),
            Message::system("[System: you have run `ls` 3 times in a row.]"),
            Message::user("carry on"),
        ];

        let tools: Vec<ToolDefinition> = vec![];
        let r = EndpointReasoningConfig::default();
        let a = build_responses_body("m", &before, &tools, 1024, false, &r);
        let b = build_responses_body("m", &after, &tools, 1024, false, &r);

        assert_eq!(a["instructions"], b["instructions"], "the cached prefix moved");
        assert_eq!(a["instructions"].as_str().unwrap(), "BASE PROMPT");
    }

    /// And it has to still reach the model — in sequence, where it applies.
    /// Dropping it would keep the prefix stable and lose the correction.
    #[test]
    fn an_injected_notice_is_still_sent_in_its_place() {
        let msgs = vec![
            Message::system("BASE PROMPT"),
            Message::user("first"),
            Message::system("[System: a correction]"),
            Message::user("second"),
        ];
        let tools: Vec<ToolDefinition> = vec![];
        let body = build_responses_body("m", &msgs, &tools, 1024, false, &EndpointReasoningConfig::default());
        let input = body["input"].as_array().expect("input is a list");

        let roles: Vec<&str> = input.iter().filter_map(|i| i["role"].as_str()).collect();
        assert_eq!(roles, vec!["user", "developer", "user"], "{roles:?}");
        let text = serde_json::to_string(input).unwrap();
        assert!(text.contains("a correction"), "the correction was dropped: {text}");
        assert!(!text.contains("BASE PROMPT"), "the base prompt is duplicated into input");
    }

    /// The reported case, from the payload a user pasted out of the UI.
    ///
    /// What they saw was `{"type":"resp…` — the whole SSE event went into the
    /// error, and the first field of that object is `"type"`, so every display
    /// that clips a long error cut it off before the reason. The reason was
    /// `cyber_policy`: OpenAI's classifier refusing the request. Nothing in the
    /// message a person actually read told them that.
    #[test]
    fn a_failed_response_reports_the_reason_not_the_envelope() {
        let data = r#"{"type":"response.failed","sequence_number":41,"response":{
            "id":"resp_abc","status":"failed","output":[],
            "error":{"code":"cyber_policy","message":"This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request."},
            "incomplete_details":null}}"#;
        let msg = responses_failure_message("response.failed", data);
        assert!(msg.contains("flagged for possible cybersecurity risk"), "{msg}");
        assert!(msg.contains("cyber_policy"), "the code is what to search for: {msg}");
        assert!(msg.contains("response.failed"), "{msg}");
        // The envelope must not be what a reader gets first.
        assert!(!msg.starts_with('{'), "still leading with raw JSON: {msg}");
        assert!(!msg.contains("sequence_number"), "envelope noise survived: {msg}");
    }

    /// An incomplete response says why somewhere else entirely.
    #[test]
    fn an_incomplete_response_reports_its_reason() {
        let data = r#"{"type":"response.incomplete","response":{"status":"incomplete",
            "incomplete_details":{"reason":"max_output_tokens"}}}"#;
        let msg = responses_failure_message("response.incomplete", data);
        assert!(msg.contains("max_output_tokens"), "{msg}");
    }

    /// And the discriminating case: when there is nothing to extract, the
    /// payload still has to travel — labelled as unparsed rather than presented
    /// as an explanation. A function that always returned a tidy sentence would
    /// pass the tests above while throwing away the only evidence.
    #[test]
    fn an_unrecognisable_payload_is_passed_through_and_labelled() {
        let msg = responses_failure_message("response.failed", "not json at all");
        assert!(msg.contains("not json at all"), "the evidence was dropped: {msg}");
        assert!(msg.contains("no error detail"), "it did not admit it could not parse: {msg}");
    }

    #[tokio::test]
    async fn responses_stream_requires_explicit_success() {
        use std::io::{BufRead, Read, Write};
        for (ending, success) in [
            ("", false),
            ("event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\"}}\n\n", false),
            ("event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n", true),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" { break; }
                    if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                let body = format!("event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}}\n\n{ending}");
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let client = ApiClient {
                client: Client::builder().timeout(Duration::from_secs(5)).build().unwrap(),
                backend: std::sync::Arc::new(Backend::OpenAi { base_url: String::new(), api_key: None }),
                max_output_tokens: 64, reasoning: EndpointReasoningConfig::default(),
                forge_session_id: None, xai_priority: false,
            };
            let (tx, mut rx) = mpsc::unbounded_channel();
            client.chat_stream_responses(&format!("http://{address}"), "fixture", None,
                "test fixture", "fixture", &[Message::user("test")], &[], tx).await;
            let mut done = 0;
            let mut errors = 0;
            let mut text = String::new();
            while let Some(event) = rx.recv().await {
                match event {
                    StreamEvent::Done { .. } => done += 1,
                    StreamEvent::Error(_) => errors += 1,
                    StreamEvent::Token(token) => text.push_str(&token),
                    _ => {},
                }
            }
            assert_eq!(text, "partial");
            assert_eq!((done, errors), if success { (1, 0) } else { (0, 1) });
            server.join().unwrap();
        }
    }

    #[test]
    fn extract_leaked_tool_calls_parses_qwen_xml_dialect() {
        // The exact shape mlx_lm leaked into `reasoning` at high context.
        let leaked = "<tool_call>\n<function=read_file>\n<parameter=path>\nsrc/agent/core.rs\n</parameter>\n<parameter=start_line>\n1\n</parameter>\n<parameter=end_line>\n100\n</parameter>\n</function>\n</tool_call>";
        let calls = extract_leaked_tool_calls(leaked);
        assert_eq!(calls.len(), 1);
        let (name, args) = &calls[0];
        assert_eq!(name, "read_file");
        let v: serde_json::Value = serde_json::from_str(args).unwrap();
        assert_eq!(v["path"], "src/agent/core.rs");
        assert_eq!(v["start_line"], 1); // numbers preserved
        assert_eq!(v["end_line"], 100);
    }

    #[test]
    fn extract_leaked_tool_calls_parses_json_hermes_form() {
        let leaked =
            "<tool_call>{\"name\": \"search\", \"arguments\": {\"query\": \"foo\"}}</tool_call>";
        let calls = extract_leaked_tool_calls(leaked);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "search");
        let v: serde_json::Value = serde_json::from_str(&calls[0].1).unwrap();
        assert_eq!(v["query"], "foo");
    }

    #[test]
    fn extract_leaked_tool_calls_handles_multiple_and_ignores_incomplete() {
        let leaked = "<tool_call>\n<function=a>\n<parameter=x>1</parameter>\n</function>\n</tool_call> junk <tool_call>\n<function=b>\n</function>\n</tool_call> <tool_call><function=c>"; // last is unbalanced
        let calls = extract_leaked_tool_calls(leaked);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "a");
        assert_eq!(calls[1].0, "b");
    }

    #[test]
    fn extract_leaked_tool_calls_empty_when_no_block() {
        assert!(extract_leaked_tool_calls("just a normal answer, no calls").is_empty());
    }

    #[test]
    fn has_visible_text_gates_recovery() {
        // Pure leaked tool call → no real text → recovery allowed.
        assert!(!has_visible_text(
            "<tool_call><function=read_file><parameter=path>x</parameter></function></tool_call>"
        ));
        // Whitespace around a tool call → still no real text.
        assert!(!has_visible_text(
            "  \n <tool_call>{\"name\":\"a\",\"arguments\":{}}</tool_call>\n "
        ));
        // Genuine prose answer → has visible text → recovery suppressed.
        assert!(has_visible_text("Here is the summary of the file."));
        // Prose plus a tool-call block → still counts as visible prose.
        assert!(has_visible_text(
            "Sure, reading it now. <tool_call><function=a></function></tool_call>"
        ));
    }

    #[test]
    fn build_openai_messages_demotes_trailing_system() {
        // First system stays; later system messages become `user` (mlx_lm rejects
        // a system message that isn't first). Unmarked text is tagged "[System]";
        // already-bracketed text is left as-is.
        let msgs = vec![
            Message::system("You are Forge."),
            Message::user("hi"),
            Message::assistant("Let me work through this."),
            Message::system(
                "Your last response described a next action but returned no tool calls.",
            ),
            Message::system("[System: you have run `ls` 3 times.]"),
        ];
        let v = build_openai_messages(&msgs);
        let arr = v.as_array().unwrap();
        let role = |i: usize| arr[i]["role"].as_str().unwrap();
        let content = |i: usize| arr[i]["content"].as_str().unwrap();

        assert_eq!(role(0), "system", "leading system prompt preserved");
        assert_eq!(role(1), "user");
        assert_eq!(role(2), "assistant");
        assert_eq!(role(3), "user", "trailing system demoted to user");
        assert_eq!(role(4), "user", "trailing system demoted to user");
        assert!(
            content(3).starts_with("[System] "),
            "unmarked nudge gets tagged"
        );
        assert_eq!(
            content(4),
            "[System: you have run `ls` 3 times.]",
            "already-bracketed left as-is"
        );
        // No system message after index 0.
        assert!(
            arr.iter()
                .skip(1)
                .all(|m| m["role"].as_str() != Some("system")),
            "no system message may follow the first"
        );
    }

    fn tool_call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: FunctionCall {
                name: "search".to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    #[test]
    fn strip_think_blocks_removes_local_reasoning() {
        assert_eq!(
            strip_think_blocks("visible <think>private reasoning</think> answer"),
            "visible  answer"
        );
        assert_eq!(
            strip_think_blocks("<THINK>private</THINK>visible"),
            "visible"
        );
    }

    #[test]
    fn think_block_filter_handles_split_tags_and_unicode() {
        let mut filter = ThinkBlockFilter::new();
        let mut visible = String::new();
        for chunk in ["hello é <thi", "nk>secret", "</thi", "nk> world"] {
            visible.push_str(&filter.push(chunk));
        }
        visible.push_str(&filter.finish());

        assert_eq!(visible, "hello é  world");
    }

    #[test]
    fn think_block_filter_drops_unclosed_reasoning() {
        let mut filter = ThinkBlockFilter::new();
        let mut visible = filter.push("shown <think>hidden forever");
        visible.push_str(&filter.finish());

        assert_eq!(visible, "shown ");
    }

    #[test]
    fn responses_final_text_reconciliation_appends_missing_tail() {
        assert_eq!(
            missing_responses_text_suffix("Scope", "Scope notes:\n- Done").as_deref(),
            Some(" notes:\n- Done")
        );
        assert_eq!(
            missing_responses_text_suffix("abcXYZ", "XYZ123").as_deref(),
            Some("123")
        );
        assert!(missing_responses_text_suffix("complete", "complete").is_none());
    }

    #[test]
    fn responses_incomplete_output_item_is_detected() {
        let response = serde_json::json!({
            "status": "completed",
            "incomplete_details": null,
            "output": [{
                "type": "message",
                "status": "incomplete",
                "content": [{ "type": "output_text", "text": "partial" }]
            }]
        });

        assert!(responses_output_has_incomplete_item(&response));
    }

    #[test]
    fn anthropic_sanitizer_drops_orphan_tool_result() {
        let messages = vec![
            Message::system("system"),
            Message::tool_result("missing-tool-use", "search", "orphan"),
            Message::user("continue"),
        ];

        let sanitized = sanitize_anthropic_message_sequence(&messages);

        assert_eq!(sanitized.len(), 1);
        assert_eq!(sanitized[0].role, "user");
    }

    #[test]
    fn anthropic_conversion_inserts_fallback_when_history_has_no_valid_messages() {
        let messages = vec![
            Message::system("system"),
            Message::tool_result("missing-tool-use", "search", "orphan"),
        ];

        let (_system, anthropic_messages) = convert_messages_to_anthropic(&messages);

        assert_eq!(anthropic_messages.len(), 1);
        assert_eq!(anthropic_messages[0]["role"].as_str(), Some("user"));
    }

    #[test]
    fn anthropic_conversion_appends_user_when_history_ends_with_assistant() {
        let messages = vec![
            Message::user("do the task"),
            Message::assistant("partial answer"),
        ];

        let (_system, anthropic_messages) = convert_messages_to_anthropic(&messages);

        assert_eq!(anthropic_messages.len(), 3);
        assert_eq!(anthropic_messages[0]["role"].as_str(), Some("user"));
        assert_eq!(anthropic_messages[1]["role"].as_str(), Some("assistant"));
        assert_eq!(anthropic_messages[2]["role"].as_str(), Some("user"));
    }

    #[test]
    fn anthropic_sanitizer_preserves_complete_tool_exchange() {
        let messages = vec![
            Message::assistant_with_tools(None, vec![tool_call("tool-1")]),
            Message::tool_result("tool-1", "search", "result"),
        ];

        let sanitized = sanitize_anthropic_message_sequence(&messages);

        assert_eq!(sanitized.len(), 2);
        assert_eq!(sanitized[0].role, "assistant");
        assert_eq!(sanitized[1].role, "tool");
    }

    #[test]
    fn anthropic_sanitizer_removes_incomplete_tool_call() {
        let messages = vec![
            Message::assistant_with_tools(Some("text".to_string()), vec![tool_call("tool-1")]),
            Message::user("continue"),
        ];

        let sanitized = sanitize_anthropic_message_sequence(&messages);

        assert_eq!(sanitized.len(), 2);
        assert_eq!(sanitized[0].role, "assistant");
        assert!(sanitized[0].tool_calls.is_none());
        assert_eq!(sanitized[0].content.as_deref(), Some("text"));
    }
}

#[cfg(test)]
mod usage_limit_tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

    /// Exactly what chatgpt.com returned on a pro account that had spent its
    /// week, captured from a live 429 rather than invented.
    fn spent_week() -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("x-codex-active-limit", "premium"),
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-secondary-used-percent", "0"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-secondary-window-minutes", "0"),
            ("x-codex-primary-reset-after-seconds", "486090"),
            ("x-codex-secondary-reset-after-seconds", "0"),
        ] {
            h.insert(
                HeaderName::from_static(k),
                HeaderValue::from_static(v),
            );
        }
        h
    }

    #[test]
    fn the_weekly_window_is_read_and_the_unused_one_is_not_invented() {
        let limits = parse_usage_limits(&spent_week());
        let primary = limits.primary.expect("a weekly window was reported");
        assert_eq!(primary.window_minutes, 10080);
        assert_eq!(primary.used_percent, 100.0);
        assert_eq!(primary.remaining_percent(), 0.0);
        assert_eq!(primary.window_name(), "weekly");

        // The backend sends a zero-minute secondary window for a plan that has
        // none. Reporting that as "0% of a 0-minute window" would put a second
        // meaningless figure in front of the user.
        assert!(
            limits.secondary.is_none(),
            "a zero-length window is absent, not empty"
        );
    }

    #[test]
    fn windows_are_named_the_way_people_say_them() {
        let named = |m| UsageWindow { used_percent: 0.0, window_minutes: m, resets_in_seconds: 0 }.window_name();
        assert_eq!(named(10080), "weekly");
        assert_eq!(named(1440), "daily");
        assert_eq!(named(300), "5-hour");
        assert_eq!(named(45), "45-minute");
    }

    #[test]
    fn a_reset_is_described_coarsely_enough_to_act_on() {
        assert_eq!(humanise_duration(486_090), "5d 15h");
        assert_eq!(humanise_duration(7_200), "2h");
        assert_eq!(humanise_duration(5_400), "1h 30m");
        assert_eq!(humanise_duration(90), "1m");
        assert_eq!(humanise_duration(0), "now");
    }

    /// The live body, verbatim.
    const SPENT: &str = r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"pro","resets_at":1791047084,"limit_window_minutes":10080,"resets_in_seconds":486090}}"#;

    #[test]
    fn a_spent_allowance_is_explained_not_reported_as_a_fault() {
        let message = describe_usage_limit(SPENT, &parse_usage_limits(&spent_week()))
            .expect("a usage_limit_reached body is recognised");

        // Which allowance, and when it comes back — the two things that decide
        // whether to wait or switch.
        assert!(message.contains("weekly"), "{message}");
        assert!(message.contains("5d 15h"), "{message}");
        assert!(message.contains("pro"), "{message}");

        // And it must not read like something is broken, because nothing is.
        for alarming in ["429", "error", "failed", "Unauthorized"] {
            assert!(
                !message.to_lowercase().contains(&alarming.to_lowercase()),
                "reads as a fault ({alarming}): {message}"
            );
        }
    }

    #[test]
    fn an_unrelated_failure_is_left_alone() {
        // Only a spent allowance gets the gentle treatment; a real fault must
        // still surface as itself.
        let other = r#"{"error":{"type":"invalid_request_error","message":"bad model"}}"#;
        assert!(describe_usage_limit(other, &UsageLimits::default()).is_none());
        assert!(describe_usage_limit("not json at all", &UsageLimits::default()).is_none());
    }
}
