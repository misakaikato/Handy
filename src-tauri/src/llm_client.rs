use crate::settings::{PostProcessApiFormat, PostProcessProvider, PostProcessThinking};
use futures_util::StreamExt;
use log::{debug, error, info};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::error::Error as StdError;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How often a streaming response is polled for cancellation while waiting
/// for the next chunk.
const STREAM_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct JsonSchema {
    name: String,
    strict: bool,
    schema: Value,
}

#[derive(Debug, Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    format_type: String,
    json_schema: JsonSchema,
}

/// Reasoning-effort request fields for endpoints that understand them.
#[derive(Debug, Serialize, Clone, Default, PartialEq)]
struct ReasoningParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
}

impl ReasoningParams {
    fn is_empty(&self) -> bool {
        self.reasoning_effort.is_none()
    }
}

/// The thinking-control request fields for one post-processing call: the
/// flattened `reasoning_effort` field plus any extra body such as
/// `chat_template_kwargs: {enable_thinking: false}`.
///
/// `Default` sends nothing - the endpoint decides. `Off` uses the
/// Qwen3/vLLM/SGLang `enable_thinking` switch (no empty-`<think>` prompt hint
/// is needed on endpoints that honor it). `Low`/`Medium`/`High` map onto
/// `reasoning_effort`.
#[derive(Debug, Clone, PartialEq, Default)]
struct ThinkingRequestFields {
    reasoning: ReasoningParams,
    extra_body: Option<serde_json::Map<String, Value>>,
}

fn thinking_request_fields(thinking: PostProcessThinking) -> ThinkingRequestFields {
    match thinking {
        PostProcessThinking::Default => ThinkingRequestFields::default(),
        PostProcessThinking::Off => {
            let mut extra_body = serde_json::Map::new();
            extra_body.insert(
                "chat_template_kwargs".to_string(),
                serde_json::json!({ "enable_thinking": false }),
            );
            ThinkingRequestFields {
                reasoning: ReasoningParams::default(),
                extra_body: Some(extra_body),
            }
        }
        PostProcessThinking::Low | PostProcessThinking::Medium | PostProcessThinking::High => {
            let effort = match thinking {
                PostProcessThinking::Low => "low",
                PostProcessThinking::Medium => "medium",
                PostProcessThinking::High => "high",
                PostProcessThinking::Default | PostProcessThinking::Off => {
                    unreachable!("handled in the arms above")
                }
            };
            ThinkingRequestFields {
                reasoning: ReasoningParams {
                    reasoning_effort: Some(effort.to_string()),
                },
                extra_body: None,
            }
        }
    }
}

/// Endpoints (base_url|model) that rejected the reasoning-disable fields with a
/// 4xx. Remembered for the lifetime of the process so every dictation after the
/// first skips the doomed attempt and goes straight to a plain request.
fn reasoning_rejections() -> &'static Mutex<HashSet<String>> {
    static REJECTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    REJECTED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn endpoint_key(provider: &PostProcessProvider, model: &str) -> String {
    format!("{}|{}", provider.base_url.trim_end_matches('/'), model)
}

fn is_known_rejected(key: &str) -> bool {
    reasoning_rejections()
        .lock()
        .map(|set| set.contains(key))
        .unwrap_or(false)
}

fn remember_rejection(key: String) {
    if let Ok(mut set) = reasoning_rejections().lock() {
        set.insert(key);
    }
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest {
    model: String,
    messages: Vec<ChatMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
    /// Additional top-level request fields (e.g. chat_template_kwargs).
    #[serde(skip_serializing_if = "Option::is_none", flatten)]
    extra_body: Option<serde_json::Map<String, Value>>,
    #[serde(flatten)]
    reasoning: ReasoningParams,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessageResponse,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatMessageResponse {
    content: Option<String>,
}

/// Output budget for Anthropic Messages requests, where `max_tokens` is
/// required. Ample for a cleaned-up dictation.
const ANTHROPIC_MAX_TOKENS: u32 = 4096;

#[derive(Debug, Serialize)]
struct AnthropicMessagesRequest {
    model: String,
    max_tokens: u32,
    messages: Vec<ChatMessage>,
}

#[derive(Debug, Deserialize)]
struct AnthropicMessagesResponse {
    content: Vec<AnthropicContentBlock>,
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum AnthropicContentBlock {
    Text {
        text: String,
    },
    /// Thinking and any other non-text blocks
    #[serde(other)]
    Other,
}

impl AnthropicMessagesResponse {
    fn into_text(self) -> Option<String> {
        let text: String = self
            .content
            .into_iter()
            .filter_map(|block| match block {
                AnthropicContentBlock::Text { text } => Some(text),
                AnthropicContentBlock::Other => None,
            })
            .collect();
        (!text.is_empty()).then_some(text)
    }
}

/// Build headers for API requests based on provider type
fn build_headers(provider: &PostProcessProvider, api_key: &str) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();

    // Common headers
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        REFERER,
        HeaderValue::from_static("https://github.com/cjpais/Handy"),
    );
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static("Handy/1.0 (+https://github.com/cjpais/Handy)"),
    );
    headers.insert("X-Title", HeaderValue::from_static("Handy"));

    // Provider-specific auth headers
    if !api_key.is_empty() {
        if provider.api_format == PostProcessApiFormat::Anthropic {
            headers.insert(
                "x-api-key",
                HeaderValue::from_str(api_key)
                    .map_err(|e| format!("Invalid API key header value: {}", e))?,
            );
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        } else {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {}", api_key))
                    .map_err(|e| format!("Invalid authorization header value: {}", e))?,
            );
        }
    }

    Ok(headers)
}

/// HTTP client with provider-specific headers. The headers are set per
/// request, so every instance can share one connection pool and consecutive
/// requests reuse an open connection instead of a new TCP + TLS handshake.
struct ProviderClient {
    client: &'static reqwest::Client,
    headers: HeaderMap,
    /// Bounds a whole request (connect + headers + body). Streaming requests
    /// leave it unset: the phased deadlines in `send_chat_completion_streaming`
    /// (first token, then per-chunk idle) govern them, so a productive stream
    /// is not cut off mid-typing.
    timeout: Option<Duration>,
}

impl ProviderClient {
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    fn post(&self, url: &str) -> reqwest::RequestBuilder {
        self.bounded(self.client.post(url))
    }

    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.bounded(self.client.get(url))
    }

    fn bounded(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let request = request.headers(self.headers.clone());
        match self.timeout {
            Some(timeout) => request.timeout(timeout),
            None => request,
        }
    }
}

/// Whether the URL points at this machine. reqwest has no built-in proxy
/// bypass for loopback, so a system proxy would otherwise capture requests to
/// a local server.
fn is_loopback(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Process-wide clients, one that follows the system proxy and one that
/// connects directly for loopback providers. A short idle timeout and TCP
/// keepalive keep the pool from handing out connections that died during sleep
/// or a network change; the connect cap fails a host that never answers the
/// handshake long before any overall request deadline.
fn shared_client(base_url: &str) -> Result<&'static reqwest::Client, String> {
    static PROXIED: OnceLock<reqwest::Client> = OnceLock::new();
    static DIRECT: OnceLock<reqwest::Client> = OnceLock::new();
    let direct = is_loopback(base_url);
    let cell = if direct { &DIRECT } else { &PROXIED };
    if let Some(client) = cell.get() {
        return Ok(client);
    }
    let mut builder = reqwest::Client::builder()
        .pool_idle_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(10));
    if direct {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| report_reqwest_error("Failed to build HTTP client", &e))?;
    Ok(cell.get_or_init(|| client))
}

/// Create an HTTP client with provider-specific headers
fn create_client(provider: &PostProcessProvider, api_key: &str) -> Result<ProviderClient, String> {
    Ok(ProviderClient {
        client: shared_client(&provider.base_url)?,
        headers: build_headers(provider, api_key)?,
        timeout: None,
    })
}

/// Format a bounded error source chain.
///
/// `reqwest::Error`'s Display implementation intentionally gives only a short
/// summary. Nested causes contain the useful transport details, such as a
/// certificate validation failure, an HTTP/2 error, or a connection reset.
/// Callers must skip source types whose Display text can quote payload data.
fn error_source_chain(error: &(dyn StdError + 'static)) -> Vec<String> {
    let mut causes = Vec::new();
    let mut source = error.source();

    // Defensive cap in case a third-party error exposes a cyclic source chain.
    for _ in 0..16 {
        let Some(cause) = source else {
            break;
        };
        causes.push(cause.to_string());
        source = cause.source();
    }

    causes
}

fn reqwest_error_kinds(error: &reqwest::Error) -> String {
    let mut kinds = Vec::new();

    if error.is_builder() {
        kinds.push("builder");
    }
    if error.is_connect() {
        kinds.push("connect");
    }
    if error.is_request() {
        kinds.push("request");
    }
    if error.is_redirect() {
        kinds.push("redirect");
    }
    if error.is_timeout() {
        kinds.push("timeout");
    }
    if error.is_status() {
        kinds.push("status");
    }
    if error.is_body() {
        kinds.push("body");
    }
    if error.is_decode() {
        kinds.push("decode");
    }
    if error.is_upgrade() {
        kinds.push("upgrade");
    }

    if kinds.is_empty() {
        "unknown".to_string()
    } else {
        kinds.join(", ")
    }
}

fn sanitized_url(url: &reqwest::Url) -> String {
    let mut url = url.clone();

    // Custom endpoints should not contain credentials or query-string tokens,
    // but omit them from diagnostics in case one does.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);

    url.to_string()
}

fn sanitized_url_for_log(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|url| sanitized_url(&url))
        // Do not echo an invalid URL: the parse failure might have been caused
        // by sensitive data entered in the custom endpoint field.
        .unwrap_or_else(|_| "<invalid URL>".to_string())
}

fn report_reqwest_error(context: &str, error: &reqwest::Error) -> String {
    let kinds = reqwest_error_kinds(error);
    let url = error
        .url()
        .map(sanitized_url)
        .map(|url| format!(", url: {url}"))
        .unwrap_or_default();

    // serde_json's error text can quote values from a malformed response. That
    // response may contain transcription content, so retain the useful decode
    // classification but never put its nested source in logs or UI errors.
    let causes = if error.is_decode() {
        Vec::new()
    } else {
        error_source_chain(error)
    };
    let cause_details = if !causes.is_empty() {
        format!(": caused by: {}", causes.join(" -> "))
    } else if error.url().is_none() {
        // Reqwest's short Display text is safe when it cannot append a raw URL.
        format!(": {error}")
    } else {
        // The sanitized URL is already included above. Avoid formatting the
        // original error because its Display implementation includes the raw URL.
        String::new()
    };

    let details = format!("{context} (kind: {kinds}{url}){cause_details}");
    error!("{details}");
    details
}

/// Send a chat completion request to an OpenAI-compatible API
/// Returns Ok(Some(content)) on success, Ok(None) if response has no content,
/// or Err on actual errors (HTTP, parsing, timeout, etc.)
pub async fn send_chat_completion(
    provider: &PostProcessProvider,
    api_key: String,
    model: &str,
    prompt: String,
    thinking: PostProcessThinking,
    timeout: Duration,
) -> Result<Option<String>, String> {
    if provider.api_format == PostProcessApiFormat::Anthropic {
        return send_anthropic_message(provider, api_key, model, prompt, timeout).await;
    }

    send_chat_completion_with_schema(
        provider, api_key, model, prompt, None, None, thinking, timeout,
    )
    .await
}

/// Send a chat completion request with structured output support.
/// When json_schema is provided, uses structured outputs mode.
/// system_prompt is used as the system message when provided.
///
/// `thinking` controls the reasoning-related request fields (see
/// [`thinking_request_fields`]). Not every OpenAI-compatible endpoint accepts
/// them (Gemini's compat layer and various self-hosted servers reject unknown
/// fields with 400), so a 400/422 answer to such a request triggers one retry
/// without the fields, and the rejection is remembered per (base_url, model)
/// so later requests skip the failing attempt entirely.
#[allow(clippy::too_many_arguments)]
pub async fn send_chat_completion_with_schema(
    provider: &PostProcessProvider,
    api_key: String,
    model: &str,
    user_content: String,
    system_prompt: Option<String>,
    json_schema: Option<Value>,
    thinking: PostProcessThinking,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let base_url = provider.base_url.trim_end_matches('/');
    let url = format!("{}/chat/completions", base_url);

    debug!(
        "Sending chat completion request to: {}",
        sanitized_url_for_log(&url)
    );

    let client = create_client(provider, &api_key)?.with_timeout(timeout);

    // Build messages vector
    let mut messages = Vec::new();

    // Add system prompt if provided
    if let Some(system) = system_prompt {
        messages.push(ChatMessage {
            role: "system".to_string(),
            content: system,
        });
    }

    // Add user message
    messages.push(ChatMessage {
        role: "user".to_string(),
        content: user_content,
    });

    // Build response_format if schema is provided
    let response_format = json_schema.map(|schema| ResponseFormat {
        format_type: "json_schema".to_string(),
        json_schema: JsonSchema {
            name: "transcription_output".to_string(),
            strict: true,
            schema,
        },
    });

    let key = endpoint_key(provider, model);
    let mut thinking_fields = if thinking == PostProcessThinking::Default || is_known_rejected(&key)
    {
        ThinkingRequestFields::default()
    } else {
        thinking_request_fields(thinking)
    };

    let mut request_body = ChatCompletionRequest {
        model: model.to_string(),
        messages,
        stream: false,
        response_format,
        extra_body: thinking_fields.extra_body.take(),
        reasoning: thinking_fields.reasoning,
    };

    let response = send_with_reasoning_retry(&client, &url, &mut request_body).await?;
    let status = response.status();

    if !status.is_success() {
        let error_text = response
            .text()
            .await
            .unwrap_or_else(|e| report_reqwest_error("Failed to read API error response", &e));
        return Err(format!(
            "API request failed with status {}: {}",
            status, error_text
        ));
    }

    let completion: ChatCompletionResponse = response
        .json()
        .await
        .map_err(|e| report_reqwest_error("Failed to parse API response", &e))?;

    let Some(choice) = completion.choices.into_iter().next() else {
        return Ok(None);
    };

    // A response cut off at the provider's output limit is incomplete; pasting
    // it would silently drop the end of the dictation (or, for structured
    // output, paste unparseable JSON).
    if choice.finish_reason.as_deref() == Some("length") {
        return Err("Response was truncated at the provider's output token limit".to_string());
    }

    Ok(choice.message.content)
}

/// Sends a chat-completions request, retrying once without the
/// reasoning-disable fields when the endpoint rejects them with a 400/422
/// (see `reasoning_disable_params`). Returns the final response whatever its
/// status; callers surface non-success statuses.
async fn send_with_reasoning_retry(
    client: &ProviderClient,
    url: &str,
    request_body: &mut ChatCompletionRequest,
) -> Result<reqwest::Response, String> {
    let mut response = client
        .post(url)
        .json(&request_body)
        .send()
        .await
        .map_err(|e| report_reqwest_error("HTTP request failed", &e))?;
    let mut status = response.status();
    debug!(
        "Chat completion response received with status {} over {:?} from {}",
        status,
        response.version(),
        sanitized_url(response.url())
    );

    // A 400/422 on a request carrying thinking-control fields is almost always
    // the endpoint rejecting those fields — retry once without them.
    if !status.is_success()
        && matches!(status.as_u16(), 400 | 422)
        && (!request_body.reasoning.is_empty() || request_body.extra_body.is_some())
    {
        let error_text = response.text().await.unwrap_or_else(|e| {
            report_reqwest_error("Failed to read reasoning rejection response", &e)
        });
        info!(
            "Endpoint rejected request with reasoning disabled (status {}): {}. Retrying without reasoning fields",
            status, error_text
        );

        request_body.reasoning = ReasoningParams::default();
        request_body.extra_body = None;
        response = client
            .post(url)
            .json(&request_body)
            .send()
            .await
            .map_err(|e| report_reqwest_error("HTTP retry failed", &e))?;
        status = response.status();
        debug!(
            "Chat completion retry response received with status {} over {:?} from {}",
            status,
            response.version(),
            sanitized_url(response.url())
        );

        if status.is_success() {
            info!(
                "Retry without reasoning fields succeeded; '{}' (model '{}') will skip them from now on",
                sanitized_url_for_log(url),
                request_body.model
            );
            remember_rejection(endpoint_key_from_url(url, &request_body.model));
        }
    }

    Ok(response)
}

/// Reconstructs the rejection-memo key for a retry that succeeded without
/// reasoning fields. The base_url in the key omits the trailing
/// `/chat/completions` so it matches keys built by `endpoint_key`.
fn endpoint_key_from_url(url: &str, model: &str) -> String {
    let base = url.strip_suffix("/chat/completions").unwrap_or(url);
    format!("{base}|{model}")
}

// ------------------------------------------------------------- streaming

/// Incremental server-sent-events parser for `text/event-stream` responses.
///
/// Fed arbitrary UTF-8 chunks, it yields the joined `data:` payload of every
/// completely received event. Non-data lines (`event:`, `id:`, comments) and
/// incomplete trailing lines are held back until more data arrives; [`SseParser::finish`]
/// flushes whatever remains when the stream ends.
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    buffer: String,
    current: Option<String>,
}

impl SseParser {
    pub(crate) fn push(&mut self, chunk: &str) -> Vec<String> {
        self.buffer.push_str(chunk);
        let mut events = Vec::new();
        while let Some(newline) = self.buffer.find('\n') {
            let mut line: String = self.buffer.drain(..=newline).collect();
            if line.ends_with('\n') {
                line.pop();
            }
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                if let Some(event) = self.current.take() {
                    events.push(event);
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                // A single space after the colon is optional per the SSE spec.
                let data = data.strip_prefix(' ').unwrap_or(data);
                let event = self.current.get_or_insert_with(String::new);
                if !event.is_empty() {
                    event.push('\n');
                }
                event.push_str(data);
            }
        }
        events
    }

    /// Flushes a trailing event that arrived without its terminating blank
    /// line before the stream closed.
    pub(crate) fn finish(&mut self) -> Vec<String> {
        let leftover = std::mem::take(&mut self.buffer);
        let mut events = if leftover.is_empty() {
            Vec::new()
        } else {
            self.push(&format!("{leftover}\n"))
        };
        if let Some(event) = self.current.take() {
            events.push(event);
        }
        events
    }
}

/// Extracts the visible text delta from one streamed chat-completions event.
/// Only `choices[0].delta.content` counts: `reasoning_content` deltas (the
/// thinking some models stream separately) are deliberately ignored.
fn extract_stream_delta(payload: &str) -> Option<String> {
    let value: Value = serde_json::from_str(payload).ok()?;
    let delta = value.get("choices")?.get(0)?.get("delta")?;
    let content = delta.get("content")?.as_str()?;
    (!content.is_empty()).then(|| content.to_string())
}

/// Extracts `choices[0].finish_reason` from a streamed event, when present.
fn extract_stream_finish_reason(payload: &str) -> Option<String> {
    let value: Value = serde_json::from_str(payload).ok()?;
    value
        .get("choices")?
        .get(0)?
        .get("finish_reason")?
        .as_str()
        .map(|reason| reason.to_string())
}

/// Extracts a transport-level error object (`{"error":{...}}`) that some
/// endpoints deliver mid-stream instead of an HTTP error status.
fn extract_stream_error(payload: &str) -> Option<String> {
    let value: Value = serde_json::from_str(payload).ok()?;
    let message = value.get("error")?.get("message")?.as_str()?.to_string();
    (!message.is_empty()).then_some(message)
}

/// Longest suffix of `text` that is a proper prefix of `tag`, so a `<think>`
/// or `</think>` split across chunk boundaries is still recognized.
fn partial_tag_suffix(text: &str, tag: &str) -> usize {
    let bytes = text.as_bytes();
    let max = tag.len() - 1;
    for length in (1..=max).rev() {
        if length > bytes.len() {
            continue;
        }
        if text.as_bytes()[bytes.len() - length..] == tag.as_bytes()[..length] {
            return length;
        }
    }
    0
}

/// Streaming companion of the think stripping applied to complete responses:
/// feeds deltas in, gets the visible text out. A `<think>...</think>` block
/// split across any chunk boundaries is swallowed whole; the swallowed text
/// is kept until the block closes so a stream that ends inside an unterminated
/// block can still emit it verbatim (matching the non-streaming strip, which
/// leaves unclosed blocks untouched).
#[derive(Debug, Default)]
pub(crate) struct ThinkFilter {
    in_think: bool,
    think_text: String,
    /// Trailing partial tag held back until the next chunk resolves it.
    held: String,
}

impl ThinkFilter {
    pub(crate) fn push(&mut self, chunk: &str) -> String {
        let mut input = std::mem::take(&mut self.held);
        input.push_str(chunk);
        let mut visible = String::new();

        loop {
            if self.in_think {
                let Some(end) = input.find("</think>") else {
                    let hold = partial_tag_suffix(&input, "</think>");
                    let keep = input.len() - hold;
                    self.think_text.push_str(&input[..keep]);
                    self.held = input[keep..].to_string();
                    break;
                };
                self.think_text.push_str(&input[..end]);
                self.think_text.clear();
                input.drain(..end + "</think>".len());
                self.in_think = false;
            } else {
                let Some(start) = input.find("<think>") else {
                    let hold = partial_tag_suffix(&input, "<think>");
                    let keep = input.len() - hold;
                    visible.push_str(&input[..keep]);
                    self.held = input[keep..].to_string();
                    break;
                };
                visible.push_str(&input[..start]);
                input.drain(..start + "<think>".len());
                self.in_think = true;
            }
        }

        visible
    }

    /// Emits whatever a stream ending here leaves: a held partial tag outside
    /// a think block, or an unterminated think block kept verbatim.
    pub(crate) fn finish(&mut self) -> String {
        let held = std::mem::take(&mut self.held);
        let think_text = std::mem::take(&mut self.think_text);
        let in_think = self.in_think;
        self.in_think = false;
        if in_think {
            format!("<think>{think_text}{held}")
        } else {
            held
        }
    }
}

/// Outcome of a fully streamed rewrite. The visible text itself was already
/// delivered through `on_text` as it arrived; callers keep their own copy.
#[derive(Debug, Clone)]
pub(crate) struct StreamingOutcome {
    /// Time from request start to the first visible content token.
    pub first_token: Option<Duration>,
}

/// State accumulated while consuming one streaming response.
struct StreamAccumulator {
    filter: ThinkFilter,
    first_token: Option<Duration>,
    finish_reason: Option<String>,
    started: Instant,
}

impl StreamAccumulator {
    fn new(started: Instant) -> Self {
        Self {
            filter: ThinkFilter::default(),
            first_token: None,
            finish_reason: None,
            started,
        }
    }

    /// Processes one SSE payload. Returns `true` when the stream signaled
    /// `[DONE]`.
    fn on_event(&mut self, payload: &str, on_text: &mut impl FnMut(&str)) -> Result<bool, String> {
        if payload == "[DONE]" {
            return Ok(true);
        }
        if let Some(error) = extract_stream_error(payload) {
            return Err(format!("API stream error: {error}"));
        }
        if let Some(reason) = extract_stream_finish_reason(payload) {
            self.finish_reason = Some(reason);
        }
        if let Some(delta) = extract_stream_delta(payload) {
            if self.first_token.is_none() {
                self.first_token = Some(self.started.elapsed());
            }
            let visible = self.filter.push(&delta);
            if !visible.is_empty() {
                on_text(&visible);
            }
        }
        Ok(false)
    }

    /// Emits any text a closing stream still holds (a trailing event without
    /// its blank line, or an unterminated think block) into `on_text`.
    fn finish(&mut self, mut on_text: impl FnMut(&str)) {
        let tail = self.filter.finish();
        if !tail.is_empty() {
            on_text(&tail);
        }
    }

    fn into_outcome(self) -> Result<Option<StreamingOutcome>, String> {
        // A response cut off at the provider's output limit is incomplete;
        // surfacing it as an error lets the caller fall back to pasting the
        // remainder, exactly like the non-streaming path refuses truncated
        // output.
        if self.finish_reason.as_deref() == Some("length") {
            return Err("Response was truncated at the provider's output token limit".to_string());
        }
        Ok(Some(StreamingOutcome {
            first_token: self.first_token,
        }))
    }
}

/// Streams a chat completion from an OpenAI-compatible endpoint, invoking
/// `on_text` with each visible chunk (after think stripping) as it arrives.
///
/// Returns `Ok(Some(outcome))` when the stream completed, `Ok(None)` when
/// `is_cancelled` turned true before completion (nothing is typed after
/// that point), and `Err` on transport/HTTP/stream errors — including a
/// response truncated at the provider's output limit, which is surfaced as
/// an error after the already-delivered text, exactly like the
/// non-streaming path.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_chat_completion_streaming(
    provider: &PostProcessProvider,
    api_key: String,
    model: &str,
    system_prompt: Option<String>,
    user_content: String,
    thinking: PostProcessThinking,
    timeout: Duration,
    mut on_text: impl FnMut(&str),
    is_cancelled: impl Fn() -> bool,
) -> Result<Option<StreamingOutcome>, String> {
    if is_cancelled() {
        return Ok(None);
    }

    let base_url = provider.base_url.trim_end_matches('/');
    let url = format!("{base_url}/chat/completions");
    debug!(
        "Sending streaming chat completion request to: {}",
        sanitized_url_for_log(&url)
    );

    let client = create_client(provider, &api_key)?;

    let mut messages = Vec::new();
    if let Some(system) = system_prompt {
        messages.push(ChatMessage {
            role: "system".to_string(),
            content: system,
        });
    }
    messages.push(ChatMessage {
        role: "user".to_string(),
        content: user_content,
    });

    let key = endpoint_key(provider, model);
    let mut thinking_fields = if thinking == PostProcessThinking::Default || is_known_rejected(&key)
    {
        ThinkingRequestFields::default()
    } else {
        thinking_request_fields(thinking)
    };

    let mut request_body = ChatCompletionRequest {
        model: model.to_string(),
        messages,
        stream: true,
        response_format: None,
        extra_body: thinking_fields.extra_body.take(),
        reasoning: thinking_fields.reasoning,
    };

    let started = Instant::now();
    // Connect + response headers must arrive within the timeout; the retry
    // inside `send_with_reasoning_retry` shares the same budget so a slow
    // endpoint can never stall the paste pipeline indefinitely.
    let response = tokio::time::timeout(
        timeout,
        send_with_reasoning_retry(&client, &url, &mut request_body),
    )
    .await
    .map_err(|_| {
        format!(
            "request timed out after {:.1}s waiting for the stream to start",
            timeout.as_secs_f64()
        )
    })??;
    let status = response.status();
    if !status.is_success() {
        let error_text = response
            .text()
            .await
            .unwrap_or_else(|e| report_reqwest_error("Failed to read API error response", &e));
        return Err(format!(
            "API request failed with status {}: {}",
            status, error_text
        ));
    }

    let mut stream = response.bytes_stream();
    let mut parser = SseParser::default();
    let mut accumulator = StreamAccumulator::new(started);
    let mut done = false;
    // Idle tracking for the phased stream timeouts: the first visible-content
    // token must arrive within `timeout` of the request start, and once it
    // has, every following chunk within `timeout` of the previous one. A
    // productive stream keeps resetting its deadline, but a stalled one can
    // never hang the paste pipeline.
    let mut last_chunk_at = started;

    loop {
        if is_cancelled() {
            debug!("Streaming chat completion cancelled");
            return Ok(None);
        }

        let deadline = if accumulator.first_token.is_some() {
            last_chunk_at + timeout
        } else {
            started + timeout
        };
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(STREAM_CANCEL_POLL_INTERVAL);
        let chunk = match tokio::time::timeout(wait, stream.next()).await {
            Err(_) => {
                if Instant::now() >= deadline {
                    return Err(if accumulator.first_token.is_some() {
                        format!("stream stalled: no data for {:.1}s", timeout.as_secs_f64())
                    } else {
                        format!(
                            "request timed out after {:.1}s waiting for the first token",
                            timeout.as_secs_f64()
                        )
                    });
                }
                continue;
            }
            Ok(None) => break,
            Ok(Some(Ok(bytes))) => bytes,
            Ok(Some(Err(e))) => return Err(report_reqwest_error("Streaming response failed", &e)),
        };
        last_chunk_at = Instant::now();

        let chunk = String::from_utf8_lossy(&chunk);
        for payload in parser.push(&chunk) {
            if accumulator.on_event(&payload, &mut on_text)? {
                done = true;
                break;
            }
        }
        if done {
            break;
        }
    }

    if !done {
        for payload in parser.finish() {
            if accumulator.on_event(&payload, &mut on_text)? {
                break;
            }
        }
    }

    accumulator.finish(|visible| on_text(visible));
    accumulator.into_outcome()
}

/// Send a single-prompt request to an Anthropic Messages API (`/messages`).
/// Used by every provider with the Anthropic format (the built-in Anthropic
/// provider and a custom provider set to it). None of them use structured
/// output, and thinking is off unless requested, so no reasoning fields are
/// needed.
async fn send_anthropic_message(
    provider: &PostProcessProvider,
    api_key: String,
    model: &str,
    prompt: String,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let url = format!("{}/messages", provider.base_url.trim_end_matches('/'));

    debug!(
        "Sending Anthropic Messages request to: {}",
        sanitized_url_for_log(&url)
    );

    let request_body = AnthropicMessagesRequest {
        model: model.to_string(),
        max_tokens: ANTHROPIC_MAX_TOKENS,
        messages: vec![ChatMessage {
            role: "user".to_string(),
            content: prompt,
        }],
    };

    let response = create_client(provider, &api_key)?
        .with_timeout(timeout)
        .post(&url)
        .json(&request_body)
        .send()
        .await
        .map_err(|e| report_reqwest_error("HTTP request failed", &e))?;
    let status = response.status();
    debug!(
        "Anthropic Messages response received with status {} over {:?} from {}",
        status,
        response.version(),
        sanitized_url(response.url())
    );

    if !status.is_success() {
        let error_text = response
            .text()
            .await
            .unwrap_or_else(|e| report_reqwest_error("Failed to read API error response", &e));
        return Err(format!(
            "API request failed with status {}: {}",
            status, error_text
        ));
    }

    let message: AnthropicMessagesResponse = response
        .json()
        .await
        .map_err(|e| report_reqwest_error("Failed to parse API response", &e))?;

    // A response cut off at the token budget is incomplete; pasting it would
    // silently drop the end of the dictation.
    if message.stop_reason.as_deref() == Some("max_tokens") {
        return Err(format!(
            "Response was truncated at the {} token limit",
            ANTHROPIC_MAX_TOKENS
        ));
    }

    Ok(message.into_text())
}

/// Fetch available models from an OpenAI-compatible API
/// Returns a list of model IDs
pub async fn fetch_models(
    provider: &PostProcessProvider,
    api_key: String,
) -> Result<Vec<String>, String> {
    let base_url = provider.base_url.trim_end_matches('/');
    let url = format!("{}/models", base_url);

    debug!("Fetching models from: {}", sanitized_url_for_log(&url));

    // Model listing is interactive (refresh button); a fixed, generous bound
    // keeps it from hanging without coupling it to the dictation timeout.
    let client = create_client(provider, &api_key)?.with_timeout(Duration::from_secs(20));

    let response = client
        .get(&url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| report_reqwest_error("Failed to fetch models", &e))?;

    let status = response.status();
    debug!(
        "Model list response received with status {} over {:?} from {}",
        status,
        response.version(),
        sanitized_url(response.url())
    );
    if !status.is_success() {
        let error_text = response
            .text()
            .await
            .unwrap_or_else(|e| report_reqwest_error("Failed to read model list error", &e));
        return Err(format!(
            "Model list request failed ({}): {}",
            status, error_text
        ));
    }

    let parsed: serde_json::Value = response
        .json()
        .await
        .map_err(|e| report_reqwest_error("Failed to parse model list response", &e))?;

    let mut models = Vec::new();

    // Handle OpenAI format: { data: [ { id: "..." }, ... ] }
    if let Some(data) = parsed.get("data").and_then(|d| d.as_array()) {
        for entry in data {
            if let Some(id) = entry.get("id").and_then(|i| i.as_str()) {
                models.push(id.to_string());
            } else if let Some(name) = entry.get("name").and_then(|n| n.as_str()) {
                models.push(name.to_string());
            }
        }
    }
    // Handle array format: [ "model1", "model2", ... ]
    else if let Some(array) = parsed.as_array() {
        for entry in array {
            if let Some(model) = entry.as_str() {
                models.push(model.to_string());
            }
        }
    }

    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug)]
    struct TestError {
        message: &'static str,
        source: Option<Box<TestError>>,
    }

    impl fmt::Display for TestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(self.message)
        }
    }

    impl StdError for TestError {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.source
                .as_deref()
                .map(|source| source as &(dyn StdError + 'static))
        }
    }

    fn provider(id: &str, base_url: &str) -> PostProcessProvider {
        PostProcessProvider {
            id: id.to_string(),
            label: id.to_string(),
            base_url: base_url.to_string(),
            allow_base_url_edit: true,
            models_endpoint: None,
            supports_structured_output: false,
            api_format: PostProcessApiFormat::OpenAi,
        }
    }

    fn anthropic_format_provider(base_url: &str) -> PostProcessProvider {
        PostProcessProvider {
            api_format: PostProcessApiFormat::Anthropic,
            ..provider("custom", base_url)
        }
    }

    fn request_json(thinking: PostProcessThinking) -> Value {
        let fields = thinking_request_fields(thinking);
        let request = ChatCompletionRequest {
            model: "test-model".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: "hi".to_string(),
            }],
            stream: false,
            response_format: None,
            extra_body: fields.extra_body,
            reasoning: fields.reasoning,
        };
        serde_json::to_value(&request).unwrap()
    }

    async fn serve_one_response(status: &str, body: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await.unwrap();
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        format!("http://{address}")
    }

    #[test]
    fn error_source_chain_includes_all_nested_causes() {
        let error = TestError {
            message: "request failed",
            source: Some(Box::new(TestError {
                message: "TLS handshake failed",
                source: Some(Box::new(TestError {
                    message: "unknown certificate authority",
                    source: None,
                })),
            })),
        };

        assert_eq!(
            error_source_chain(&error),
            vec!["TLS handshake failed", "unknown certificate authority"]
        );
    }

    #[test]
    fn log_url_sanitization_removes_credentials_and_tokens() {
        let url = "https://user:password@example.com/v1/models?api_key=secret#private";
        assert_eq!(sanitized_url_for_log(url), "https://example.com/v1/models");
    }

    #[test]
    fn loopback_base_urls_bypass_the_proxy() {
        for url in [
            "http://localhost:8080/v1",
            "http://LOCALHOST:8080/v1",
            "http://llm.localhost/v1",
            "http://127.0.0.1:8080/v1",
            "http://127.1.2.3/v1",
            "http://[::1]:8080/v1",
        ] {
            assert!(is_loopback(url), "{url} should be loopback");
        }
        for url in [
            "https://api.openai.com/v1",
            "http://192.168.1.5:8080/v1",
            "http://localhost.example.com/v1",
            "not a URL",
        ] {
            assert!(!is_loopback(url), "{url} should not be loopback");
        }
    }

    #[test]
    fn invalid_log_urls_are_not_echoed() {
        assert_eq!(
            sanitized_url_for_log("not a URL containing secret"),
            "<invalid URL>"
        );
    }

    #[tokio::test]
    async fn decode_error_does_not_echo_response_values() {
        let base_url =
            serve_one_response("200 OK", r#"{"choices":"PRIVATE TRANSCRIPTION CONTENT"}"#).await;
        let error = reqwest::get(base_url)
            .await
            .unwrap()
            .json::<ChatCompletionResponse>()
            .await
            .unwrap_err();

        let details = report_reqwest_error("Failed to parse API response", &error);
        assert!(details.contains("kind: decode"));
        assert!(!details.contains("PRIVATE TRANSCRIPTION CONTENT"));
    }

    #[tokio::test]
    async fn raw_error_url_is_not_reintroduced_without_a_source() {
        let base_url = serve_one_response("400 Bad Request", "bad request").await;
        let error = reqwest::get(format!(
            "{base_url}/private?api_key=SECRET_QUERY_TOKEN#private"
        ))
        .await
        .unwrap()
        .error_for_status()
        .unwrap_err();

        let details = report_reqwest_error("Request failed", &error);
        assert!(details.contains(&format!("url: {base_url}/private")));
        assert!(!details.contains("SECRET_QUERY_TOKEN"));
        assert!(!details.contains("#private"));
    }

    #[test]
    fn requests_explicitly_disable_streaming() {
        let json = request_json(PostProcessThinking::Default);
        assert_eq!(json["stream"], false);
    }

    #[test]
    fn default_thinking_sends_no_fields() {
        let json = request_json(PostProcessThinking::Default);
        assert!(json.get("reasoning_effort").is_none());
        assert!(json.get("chat_template_kwargs").is_none());
    }

    #[test]
    fn off_thinking_uses_the_enable_thinking_switch() {
        let json = request_json(PostProcessThinking::Off);
        assert!(json.get("reasoning_effort").is_none());
        assert_eq!(json["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[test]
    fn effort_levels_map_onto_reasoning_effort() {
        for (setting, effort) in [
            (PostProcessThinking::Low, "low"),
            (PostProcessThinking::Medium, "medium"),
            (PostProcessThinking::High, "high"),
        ] {
            let json = request_json(setting);
            assert_eq!(json["reasoning_effort"], effort, "for {setting:?}");
            assert!(json.get("chat_template_kwargs").is_none());
        }
    }

    #[test]
    fn thinking_request_fields_is_empty_only_for_default() {
        let is_empty = |fields: &ThinkingRequestFields| {
            fields.reasoning.is_empty() && fields.extra_body.is_none()
        };
        assert!(is_empty(&thinking_request_fields(
            PostProcessThinking::Default
        )));
        assert!(!is_empty(&thinking_request_fields(
            PostProcessThinking::Off
        )));
        assert!(!is_empty(&thinking_request_fields(
            PostProcessThinking::Low
        )));
    }

    #[tokio::test]
    async fn rejected_thinking_fields_are_retried_without_them() {
        // First server answers 400 to the enable_thinking request; the retry
        // (a second connection) succeeds.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let ok_body = r#"{"choices":[{"message":{"content":"ok"}}"#;
        let ok_body = format!("{ok_body}]}}");
        tokio::spawn(async move {
            let responses = [
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 9\r\nConnection: close\r\n\r\nbad field"
                    .to_string(),
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
                    ok_body.len()
                ),
            ];
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).await.unwrap();
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let result = send_chat_completion(
            &provider("custom", &format!("http://{address}")),
            "key".to_string(),
            "test-model",
            "raw text".to_string(),
            PostProcessThinking::Off,
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(result, Ok(Some("ok".to_string())));
    }

    #[test]
    fn rejection_memo_is_keyed_by_base_url_and_model() {
        let deepseek = provider("custom", "https://api.deepseek.com/");
        let key = endpoint_key(&deepseek, "deepseek-chat");
        assert_eq!(key, "https://api.deepseek.com|deepseek-chat");
        assert!(!is_known_rejected(&key));
        remember_rejection(key.clone());
        assert!(is_known_rejected(&key));
        // A different model on the same endpoint is tracked separately
        assert!(!is_known_rejected(&endpoint_key(&deepseek, "other-model")));
    }

    #[test]
    fn anthropic_format_uses_api_key_headers() {
        let headers = build_headers(
            &anthropic_format_provider("https://example.com/anthropic/v1"),
            "key",
        )
        .unwrap();
        assert_eq!(headers["x-api-key"], "key");
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert!(headers.get(AUTHORIZATION).is_none());

        let headers =
            build_headers(&provider("custom", "http://localhost:11434/v1"), "key").unwrap();
        assert_eq!(headers[AUTHORIZATION], "Bearer key");
        assert!(headers.get("x-api-key").is_none());
    }

    #[test]
    fn anthropic_request_carries_required_max_tokens() {
        let request = AnthropicMessagesRequest {
            model: "claude-haiku".to_string(),
            max_tokens: ANTHROPIC_MAX_TOKENS,
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: "hi".to_string(),
            }],
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["max_tokens"], ANTHROPIC_MAX_TOKENS);
        assert_eq!(json["messages"][0]["role"], "user");
        assert!(json.get("stream").is_none());
        assert!(json.get("reasoning_effort").is_none());
    }

    // ------------------------------------------------------- streaming

    /// Serves a raw SSE-style response body and closes the connection.
    async fn serve_sse_response(body: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        );
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{address}")
    }

    #[test]
    fn sse_parser_emits_complete_events() {
        let mut parser = SseParser::default();
        // Two events arrive in one chunk.
        let events = parser.push("data: {\"a\":1}\n\ndata: [DONE]\n\n");
        assert_eq!(events, vec![r#"{"a":1}"#, "[DONE]"]);
    }

    #[test]
    fn sse_parser_handles_split_chunks_and_crlf() {
        let mut parser = SseParser::default();
        let mut events = Vec::new();
        events.extend(parser.push("data: {\"a\":"));
        events.extend(parser.push("1}\r"));
        events.extend(parser.push("\n\r\n"));
        events.extend(parser.push("data: [DONE]\r\n\r\n"));
        assert_eq!(events, vec![r#"{"a":1}"#, "[DONE]"]);
    }

    #[test]
    fn sse_parser_ignores_comments_and_non_data_lines() {
        let mut parser = SseParser::default();
        let events = parser.push(": keep-alive\nevent: chunk\nid: 7\ndata: payload\n\n");
        assert_eq!(events, vec!["payload"]);
    }

    #[test]
    fn sse_parser_finish_flushes_unterminated_event() {
        let mut parser = SseParser::default();
        assert!(parser.push("data: tail").is_empty());
        assert_eq!(parser.finish(), vec!["tail"]);
    }

    #[test]
    fn stream_delta_takes_only_content() {
        let payload = r#"{"choices":[{"delta":{"content":"Hello"}}]}"#;
        assert_eq!(extract_stream_delta(payload).as_deref(), Some("Hello"));

        // reasoning_content deltas must never surface as text
        let reasoning = r#"{"choices":[{"delta":{"reasoning_content":"thinking..."}}]}"#;
        assert_eq!(extract_stream_delta(reasoning), None);

        // both present: only content counts
        let mixed = r#"{"choices":[{"delta":{"reasoning_content":"hmm","content":"!"}}]}"#;
        assert_eq!(extract_stream_delta(mixed).as_deref(), Some("!"));

        // empty content, role-only deltas, and non-choices frames
        assert_eq!(
            extract_stream_delta(r#"{"choices":[{"delta":{"content":""}}]}"#),
            None
        );
        assert_eq!(
            extract_stream_delta(r#"{"choices":[{"delta":{"role":"assistant"}}]}"#),
            None
        );
        assert_eq!(extract_stream_delta("{}"), None);
    }

    #[test]
    fn stream_finish_reason_and_errors_are_extracted() {
        assert_eq!(
            extract_stream_finish_reason(r#"{"choices":[{"finish_reason":"stop"}]}"#).as_deref(),
            Some("stop")
        );
        assert_eq!(extract_stream_finish_reason(r#"{"choices":[{}]}"#), None);

        assert_eq!(
            extract_stream_error(r#"{"error":{"message":"rate limited"}}"#).as_deref(),
            Some("rate limited")
        );
        assert_eq!(extract_stream_error(r#"{"choices":[]}"#), None);
    }

    #[test]
    fn think_filter_strips_blocks_across_arbitrary_chunk_boundaries() {
        // For every possible split point of this stream, the visible output
        // must reconstruct exactly the non-think text.
        let full = "<think>reasoning 123</think>Hello, world!<think>more</think> Bye.";
        for split in 0..full.len() {
            let (head, tail) = full.split_at(split);
            let mut filter = ThinkFilter::default();
            let mut visible = filter.push(head);
            visible.push_str(&filter.push(tail));
            visible.push_str(&filter.finish());
            assert_eq!(visible, "Hello, world! Bye.", "split at {split}");
        }
    }

    #[test]
    fn think_filter_preserves_text_mentioning_tags() {
        let mut filter = ThinkFilter::default();
        let visible = filter.push("a < thinker> b </thinkable> c");
        assert_eq!(visible, "a < thinker> b </thinkable> c");
    }

    #[test]
    fn think_filter_unterminated_block_is_kept_verbatim() {
        let mut filter = ThinkFilter::default();
        let visible = filter.push("<think>never closed");
        assert_eq!(visible, "");
        assert_eq!(filter.finish(), "<think>never closed");
    }

    #[test]
    fn streaming_request_sets_stream_true() {
        let request = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![],
            stream: true,
            response_format: None,
            extra_body: None,
            reasoning: ReasoningParams::default(),
        };
        assert_eq!(serde_json::to_value(&request).unwrap()["stream"], true);
    }

    #[tokio::test]
    async fn streaming_delivers_text_and_first_token() {
        let base_url = serve_sse_response(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"ignore me\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\" world\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;

        let mut seen = String::new();
        let result = send_chat_completion_streaming(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            None,
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_secs(15),
            |delta| seen.push_str(delta),
            || false,
        )
        .await
        .unwrap()
        .expect("stream should complete");

        assert_eq!(seen, "Hello world");
        assert!(result.first_token.is_some(), "first token must be recorded");
    }

    #[tokio::test]
    async fn streaming_strips_think_blocks_from_typed_text() {
        let base_url = serve_sse_response(
            "data: {\"choices\":[{\"delta\":{\"content\":\"<think>sec\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"ret\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"</think>Clean\"}}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;

        let mut seen = String::new();
        send_chat_completion_streaming(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            None,
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_secs(15),
            |delta| seen.push_str(delta),
            || false,
        )
        .await
        .unwrap()
        .expect("stream should complete");

        assert_eq!(seen, "Clean");
    }

    #[tokio::test]
    async fn streaming_surfaces_truncated_responses_as_errors() {
        let base_url = serve_sse_response(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;

        let result = send_chat_completion_streaming(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            None,
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_secs(15),
            |delta| {
                let _ = delta;
            },
            || false,
        )
        .await;

        assert!(result.unwrap_err().contains("truncated"));
    }

    #[tokio::test]
    async fn streaming_cancellation_returns_none_without_typing() {
        let base_url =
            serve_sse_response("data: {\"choices\":[{\"delta\":{\"content\":\"too late\"}}]}\n\n")
                .await;

        let mut seen = String::new();
        let result = send_chat_completion_streaming(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            None,
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_secs(15),
            |delta| seen.push_str(delta),
            || true,
        )
        .await;

        assert!(result.unwrap().is_none());
        assert!(seen.is_empty(), "nothing may be typed after cancellation");
    }

    #[tokio::test]
    async fn streaming_mid_stream_error_object_fails_the_call() {
        let base_url =
            serve_sse_response("data: {\"error\":{\"message\":\"upstream exploded\"}}\n\n").await;

        let result = send_chat_completion_streaming(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            None,
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_secs(15),
            |delta| {
                let _ = delta;
            },
            || false,
        )
        .await;

        assert_eq!(result.unwrap_err(), "API stream error: upstream exploded");
    }

    #[test]
    fn anthropic_response_keeps_only_text_blocks() {
        let response: AnthropicMessagesResponse = serde_json::from_str(
            r#"{"content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Hello"},{"type":"text","text":" world"}]}"#,
        )
        .unwrap();
        assert_eq!(response.into_text().as_deref(), Some("Hello world"));

        let empty: AnthropicMessagesResponse = serde_json::from_str(r#"{"content":[]}"#).unwrap();
        assert_eq!(empty.into_text(), None);
    }

    #[tokio::test]
    async fn anthropic_format_parses_messages_response() {
        let base_url = serve_one_response(
            "200 OK",
            r#"{"type":"message","role":"assistant","content":[{"type":"text","text":"Cleaned text"}]}"#,
        )
        .await;
        let result = send_chat_completion(
            &anthropic_format_provider(&base_url),
            "key".to_string(),
            "claude-haiku",
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(result, Ok(Some("Cleaned text".to_string())));
    }

    #[tokio::test]
    async fn chat_completion_rejects_truncated_response() {
        let base_url = serve_one_response(
            "200 OK",
            r#"{"choices":[{"message":{"content":"Cut off"},"finish_reason":"length"}]}"#,
        )
        .await;
        let result = send_chat_completion(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_secs(15),
        )
        .await;
        assert!(result.unwrap_err().contains("truncated"));
    }

    #[tokio::test]
    async fn anthropic_format_rejects_truncated_response() {
        let base_url = serve_one_response(
            "200 OK",
            r#"{"type":"message","stop_reason":"max_tokens","content":[{"type":"text","text":"Cut off"}]}"#,
        )
        .await;
        let result = send_chat_completion(
            &anthropic_format_provider(&base_url),
            "key".to_string(),
            "claude-haiku",
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_secs(15),
        )
        .await;
        assert!(result.unwrap_err().contains("truncated"));
    }

    // ---------------------------------------------------------- timeouts

    /// Accepts one connection, reads the request, then never answers — the
    /// "LM Studio is not running" / dead-endpoint shape.
    async fn serve_stalled_endpoint() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            futures_util::future::pending::<()>().await;
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn chat_completion_times_out_against_a_stalled_endpoint() {
        let base_url = serve_stalled_endpoint().await;
        let result = send_chat_completion(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_millis(400),
        )
        .await;
        let error = result.unwrap_err();
        assert!(error.contains("timeout"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn streaming_times_out_waiting_for_headers() {
        let base_url = serve_stalled_endpoint().await;
        let result = send_chat_completion_streaming(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            None,
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_millis(400),
            |delta| {
                let _ = delta;
            },
            || false,
        )
        .await;
        let error = result.unwrap_err();
        assert!(
            error.contains("timed out") && error.contains("stream to start"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn streaming_times_out_waiting_for_the_first_token() {
        // Headers arrive, the stream opens, but no content event ever follows.
        let base_url = serve_stalled_stream().await;
        let result = send_chat_completion_streaming(
            &provider("custom", &base_url),
            "key".to_string(),
            "test-model",
            None,
            "raw text".to_string(),
            PostProcessThinking::Default,
            Duration::from_millis(400),
            |delta| {
                let _ = delta;
            },
            || false,
        )
        .await;
        let error = result.unwrap_err();
        assert!(error.contains("first token"), "unexpected error: {error}");
    }

    /// Sends the SSE response headers, then keeps the connection open without
    /// ever delivering an event.
    async fn serve_stalled_stream() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let response =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\n";
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream.write_all(response.as_bytes()).await.unwrap();
            futures_util::future::pending::<()>().await;
        });
        format!("http://{address}")
    }
}
