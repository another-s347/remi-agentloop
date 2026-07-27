use async_stream::stream;
use futures::{Stream, StreamExt};
use futures_timer::Delay;
use serde::Deserialize;
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use std::future::Future;
use std::time::{Duration, Instant};

use remi_core::agent::Agent;
#[cfg(feature = "http-client")]
use remi_core::config::AgentConfig;
pub use remi_core::config::{RateLimitRetryPolicy, RetryPolicy};
use remi_core::error::AgentError;
use remi_core::types::{
    ChatCtx, ChatResponseChunk, Content, ContentPart, Message, ModelRequest, Role,
};
use remi_transport::HttpTransport;

// ── OpenAI wire types (SSE payload parsing) ──────────────────────────────────

#[derive(Debug, Deserialize)]
struct OAIChatCompletionChunk {
    #[serde(default)]
    choices: Vec<OAIChoice>,
    usage: Option<OAIUsage>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct OAIChoice {
    #[serde(default)]
    index: usize,
    delta: OAIDelta,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OAIDelta {
    role: Option<String>,
    content: Option<String>,
    /// Thinking/reasoning content from models like Kimi K2.5 or DeepSeek-R1.
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<OAIToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct OAIToolCallDelta {
    index: usize,
    id: Option<String>,
    function: Option<OAIFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct OAIFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OAIUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(alias = "output_tokens", default)]
    completion_tokens: u32,
    #[serde(default)]
    total_tokens: u32,
}

// ── OpenAIClient ──────────────────────────────────────────────────────────────

/// OpenAI-compatible streaming chat client, generic over [`HttpTransport`].
///
/// On native targets with `http-client` feature, use [`OpenAIClient::new()`]
/// which automatically uses [`ReqwestTransport`](crate::http::ReqwestTransport).
///
/// For other targets (e.g. `wasm32-wasip2`), use [`OpenAIClient::with_transport()`]
/// to inject a host-provided transport.
pub struct OpenAIClient<T: HttpTransport> {
    transport: T,
    base_url: String,
    api_key: String,
    model: String,
    rate_limit_retry: Option<RateLimitRetryPolicy>,
}

impl<T: HttpTransport> Clone for OpenAIClient<T> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            rate_limit_retry: self.rate_limit_retry.clone(),
        }
    }
}

/// Convenience constructor for native targets (uses [`ReqwestTransport`]).
///
/// This preserves the original `OpenAIClient::new(api_key)` API so existing
/// code continues to work without changes.
#[cfg(feature = "http-client")]
impl OpenAIClient<remi_transport::ReqwestTransport> {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_transport(remi_transport::ReqwestTransport::new(), api_key)
    }

    pub fn from_config(config: &AgentConfig) -> Self {
        let mut client = Self::new(config.api_key.clone().unwrap_or_default());
        if let Some(url) = &config.base_url {
            client.base_url = url.clone();
        }
        if let Some(model) = &config.model {
            client.model = model.clone();
        }
        if let Some(policy) = &config.rate_limit_retry {
            client.rate_limit_retry = Some(policy.clone());
        }
        client
    }
}

impl<T: HttpTransport> OpenAIClient<T> {
    /// Create an OpenAI client with a custom [`HttpTransport`].
    ///
    /// Use this on `wasm32-wasip2` or other targets where reqwest is unavailable:
    ///
    /// ```ignore
    /// let transport = MyWasiHttpTransport::new();
    /// let client = OpenAIClient::with_transport(transport, "sk-...");
    /// ```
    pub fn with_transport(transport: T, api_key: impl Into<String>) -> Self {
        Self {
            transport,
            base_url: "https://api.openai.com/v1".into(),
            api_key: api_key.into(),
            model: "gpt-4o".into(),
            rate_limit_retry: Some(RetryPolicy::default()),
        }
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into();
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn with_rate_limit_retry(mut self, policy: RateLimitRetryPolicy) -> Self {
        self.rate_limit_retry = Some(policy);
        self
    }

    pub fn with_retry_policy(self, policy: RetryPolicy) -> Self {
        self.with_rate_limit_retry(policy)
    }

    pub fn with_default_rate_limit_retry(self) -> Self {
        self.with_rate_limit_retry(RateLimitRetryPolicy::default())
    }

    pub fn without_rate_limit_retry(mut self) -> Self {
        self.rate_limit_retry = None;
        self
    }

    pub fn without_retry(self) -> Self {
        self.without_rate_limit_retry()
    }
}

async fn read_response_body<S>(mut body_stream: S) -> String
where
    S: Stream<Item = Result<Vec<u8>, remi_transport::HttpTransportError>> + Unpin,
{
    let mut body_bytes = Vec::new();
    while let Some(chunk) = body_stream.next().await {
        if let Ok(bytes) = chunk {
            body_bytes.extend_from_slice(&bytes);
        }
    }
    String::from_utf8_lossy(&body_bytes).into_owned()
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn retry_after_delay(headers: &[(String, String)]) -> Option<Duration> {
    if let Some(value) = header_value(headers, "retry-after-ms") {
        if let Ok(ms) = value.trim().parse::<u64>() {
            return Some(Duration::from_millis(ms));
        }
    }
    header_value(headers, "retry-after")
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|secs| *secs >= 0.0)
        .map(Duration::from_secs_f64)
}

fn model_http_error(status: u16, body_text: &str, retries_used: usize) -> AgentError {
    if status == 429 && retries_used > 0 {
        return AgentError::model(format!(
            "HTTP {status} after {retries_used} retries: {body_text}"
        ));
    }
    AgentError::model(format!("HTTP {status}: {body_text}"))
}

fn is_retryable_http_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

fn chunk_has_ttft_signal(chunk: &OAIChatCompletionChunk) -> bool {
    chunk.choices.iter().any(|choice| {
        choice.delta.role.is_some()
            || choice
                .delta
                .content
                .as_ref()
                .is_some_and(|content| !content.is_empty())
            || choice
                .delta
                .reasoning_content
                .as_ref()
                .is_some_and(|content| !content.is_empty())
            || choice
                .delta
                .tool_calls
                .as_ref()
                .is_some_and(|tool_calls| !tool_calls.is_empty())
    })
}

fn content_to_openai_json(content: &Content) -> JsonValue {
    match content {
        Content::Text(text) => JsonValue::String(text.clone()),
        Content::Parts(parts) => JsonValue::Array(
            parts
                .iter()
                .map(content_part_to_openai_json)
                .collect::<Vec<_>>(),
        ),
    }
}

fn content_part_to_openai_json(part: &ContentPart) -> JsonValue {
    match part {
        ContentPart::Text { text } => json!({
            "type": "text",
            "text": text,
        }),
        ContentPart::ImageUrl { image_url } => {
            let mut value = json!({
                "type": "image_url",
                "image_url": {
                    "url": image_url.url,
                },
            });
            if let Some(detail) = &image_url.detail {
                value["image_url"]["detail"] = JsonValue::String(detail.clone());
            }
            value
        }
        ContentPart::ImageBase64 { media_type, data } => json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:{};base64,{}", media_type, data),
            },
        }),
        ContentPart::Audio { input_audio } => json!({
            "type": "input_audio",
            "input_audio": {
                "data": input_audio.data,
                "format": input_audio.format,
            },
        }),
        ContentPart::File {
            file_id,
            filename,
            media_type,
            data,
        } => {
            let mut file = JsonMap::new();
            if let Some(file_id) = file_id {
                file.insert("file_id".to_string(), JsonValue::String(file_id.clone()));
            }
            if let Some(filename) = filename {
                file.insert("filename".to_string(), JsonValue::String(filename.clone()));
            }
            if let Some(media_type) = media_type {
                file.insert(
                    "media_type".to_string(),
                    JsonValue::String(media_type.clone()),
                );
            }
            if let Some(data) = data {
                file.insert("data".to_string(), JsonValue::String(data.clone()));
            }

            let mut value = JsonMap::new();
            value.insert("type".to_string(), JsonValue::String("file".to_string()));
            value.insert("file".to_string(), JsonValue::Object(file));
            JsonValue::Object(value)
        }
    }
}

fn message_to_openai_json(message: &Message) -> JsonValue {
    let mut out = JsonMap::new();
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    out.insert("role".to_string(), JsonValue::String(role.to_string()));

    let content = match message.role {
        Role::Assistant
            if message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty()) =>
        {
            match &message.content {
                Content::Text(text) if text.is_empty() => JsonValue::Null,
                _ => content_to_openai_json(&message.content),
            }
        }
        _ => content_to_openai_json(&message.content),
    };
    out.insert("content".to_string(), content);

    if let Some(tool_calls) = &message.tool_calls {
        out.insert(
            "tool_calls".to_string(),
            JsonValue::Array(
                tool_calls
                    .iter()
                    .map(|tool_call| {
                        json!({
                            "id": tool_call.id,
                            "type": tool_call.call_type,
                            "function": {
                                "name": tool_call.function.name,
                                "arguments": tool_call.function.arguments,
                            },
                        })
                    })
                    .collect::<Vec<_>>(),
            ),
        );
    }

    if let Some(tool_call_id) = &message.tool_call_id {
        out.insert(
            "tool_call_id".to_string(),
            JsonValue::String(tool_call_id.clone()),
        );
    }
    if let Some(name) = &message.name {
        out.insert("name".to_string(), JsonValue::String(name.clone()));
    }
    if let Some(reasoning_content) = &message.reasoning_content {
        out.insert(
            "reasoning_content".to_string(),
            JsonValue::String(reasoning_content.clone()),
        );
    }

    JsonValue::Object(out)
}

fn model_request_body(req: &ModelRequest) -> Result<Vec<u8>, AgentError> {
    let mut body = JsonMap::new();
    body.insert("model".to_string(), JsonValue::String(req.model.clone()));
    body.insert(
        "messages".to_string(),
        JsonValue::Array(
            req.messages
                .iter()
                .map(message_to_openai_json)
                .collect::<Vec<_>>(),
        ),
    );

    if let Some(tools) = &req.tools {
        body.insert(
            "tools".to_string(),
            serde_json::to_value(tools).map_err(|e| {
                AgentError::model(format!("failed to serialize tool definitions: {e}"))
            })?,
        );
    }
    if let Some(temperature) = req.temperature {
        body.insert("temperature".to_string(), json!(temperature));
    }
    if let Some(max_tokens) = req.max_tokens {
        body.insert("max_tokens".to_string(), json!(max_tokens));
    }
    body.insert("stream".to_string(), JsonValue::Bool(req.stream));
    if let Some(stream_options) = &req.stream_options {
        body.insert(
            "stream_options".to_string(),
            serde_json::to_value(stream_options).map_err(|e| {
                AgentError::model(format!("failed to serialize stream options: {e}"))
            })?,
        );
    }
    if let Some(metadata) = &req.metadata {
        body.insert("metadata".to_string(), metadata.clone());
    }
    body.extend(req.extra_body.clone());

    serde_json::to_vec(&JsonValue::Object(body))
        .map_err(|e| AgentError::model(format!("failed to serialize chat request body: {e}")))
}

impl<T: HttpTransport> Agent for OpenAIClient<T> {
    type Request = ModelRequest;
    type Response = ChatResponseChunk;
    type Error = AgentError;

    fn chat(
        &self,
        ctx: ChatCtx,
        req: ModelRequest,
    ) -> impl Future<Output = Result<impl Stream<Item = ChatResponseChunk>, AgentError>> {
        let transport = self.transport.clone();
        let url = format!("{}/chat/completions", self.base_url);
        let api_key = self.api_key.clone();
        let model = self.model.clone();
        let client_rate_limit_retry = self.rate_limit_retry.clone();

        async move {
            let mut req = req;
            if req.model.is_empty() {
                req.model = model;
            }
            let rate_limit_retry = req.rate_limit_retry.clone().or(client_rate_limit_retry);
            req.stream = true;
            req.stream_options = Some(remi_core::types::StreamOptions {
                include_usage: true,
            });

            let request_model = req.model.clone();
            let request_base_url = self.base_url.clone();

            let body = model_request_body(&req).map_err(|e| {
                AgentError::model(format!(
                    "failed to serialize chat request model={} base_url={} error={} debug={:?}",
                    request_model, request_base_url, e, e
                ))
            })?;

            let headers = vec![
                ("Authorization".into(), format!("Bearer {api_key}")),
                ("Content-Type".into(), "application/json".into()),
            ];

            Ok(stream! {
                let mut retries_used = 0usize;
                'attempt: loop {
                    if ctx.is_cancelled() {
                        return;
                    }

                    let request_started_at = Instant::now();
                    let response = match transport
                        .post_streaming(url.clone(), headers.clone(), body.clone())
                        .await
                    {
                        Ok(response) => response,
                        Err(error) => {
                            if let Some(policy) = &rate_limit_retry {
                                if retries_used < policy.max_retries {
                                    let delay = policy.delay_for_retry(retries_used, None);
                                    retries_used += 1;
                                    if !delay.is_zero() {
                                        Delay::new(delay).await;
                                    }
                                    continue 'attempt;
                                }
                            }
                            yield ChatResponseChunk::Error(AgentError::model(format!(
                                "streaming request failed model={} base_url={} after {} retries: {}",
                                request_model,
                                request_base_url,
                                retries_used,
                                error,
                            )));
                            return;
                        }
                    };

                    if !(200..300).contains(&response.status) {
                        let status = response.status;
                        let retry_after = retry_after_delay(&response.headers);
                        let body_text = read_response_body(response.body).await;
                        if is_retryable_http_status(status) {
                            if let Some(policy) = &rate_limit_retry {
                                if retries_used < policy.max_retries {
                                    let delay = policy.delay_for_retry(retries_used, retry_after);
                                    retries_used += 1;
                                    if !delay.is_zero() {
                                        Delay::new(delay).await;
                                    }
                                    continue 'attempt;
                                }
                            }
                        }
                        yield ChatResponseChunk::Error(AgentError::model(format!(
                            "{} model={} base_url={}",
                            model_http_error(status, &body_text, retries_used),
                            request_model,
                            request_base_url
                        )));
                        return;
                    }

                    let lines = remi_transport::http::sse_lines(response.body);
                    let mut lines = std::pin::pin!(lines);
                    let mut ttft_logged = false;
                    let mut emitted_output = false;
                    let mut saw_terminal = false;
                    let mut stream_error = None;

                    while let Some(line) = lines.next().await {
                        if ctx.is_cancelled() {
                            return;
                        }
                        let line = match line {
                            Ok(line) => line,
                            Err(error) => {
                                stream_error = Some(error.to_string());
                                break;
                            }
                        };
                        if line.is_empty() || line.starts_with(':') {
                            continue;
                        }
                        if let Some(data) = line
                            .strip_prefix("data: ")
                            .or_else(|| line.strip_prefix("data:"))
                        {
                            let data = data.trim_start();
                            if data == "[DONE]" {
                                saw_terminal = true;
                                // Keep reading: some APIs send a usage chunk after [DONE].
                                continue;
                            }
                            match serde_json::from_str::<OAIChatCompletionChunk>(data) {
                                Err(_) => continue,
                                Ok(chunk) => {
                                    if chunk.choices.iter().any(|choice| {
                                        choice
                                            .finish_reason
                                            .as_deref()
                                            .is_some_and(|reason| !reason.is_empty())
                                    }) {
                                        saw_terminal = true;
                                    }
                                    if !ttft_logged && chunk_has_ttft_signal(&chunk) {
                                        ttft_logged = true;
                                        tracing::info!(
                                            model = %request_model,
                                            base_url = %request_base_url,
                                            retries_used,
                                            ttft_ms = request_started_at.elapsed().as_millis(),
                                            "Model TTFT"
                                        );
                                    }
                                    if let Some(usage) = chunk.usage {
                                        emitted_output = true;
                                        yield ChatResponseChunk::Usage {
                                            prompt_tokens: usage.prompt_tokens,
                                            completion_tokens: usage.completion_tokens,
                                            total_tokens: usage.total_tokens,
                                        };
                                    }
                                    for choice in &chunk.choices {
                                        if let Some(rc) = &choice.delta.reasoning_content {
                                            if !rc.is_empty() {
                                                emitted_output = true;
                                                yield ChatResponseChunk::ReasoningDelta { content: rc.clone() };
                                            }
                                        }
                                        if let Some(content) = &choice.delta.content {
                                            if !content.is_empty() {
                                                emitted_output = true;
                                                let role = choice.delta.role.as_deref().map(|r| match r {
                                                    "user" => Role::User,
                                                    "system" => Role::System,
                                                    "tool" => Role::Tool,
                                                    _ => Role::Assistant,
                                                });
                                                yield ChatResponseChunk::Delta { content: content.clone(), role };
                                            }
                                        }
                                        if let Some(tool_calls) = &choice.delta.tool_calls {
                                            for tc in tool_calls {
                                                if let Some(func) = &tc.function {
                                                    if let (Some(id), Some(name)) = (&tc.id, &func.name) {
                                                        emitted_output = true;
                                                        yield ChatResponseChunk::ToolCallStart {
                                                            index: tc.index,
                                                            id: id.clone(),
                                                            name: name.clone(),
                                                        };
                                                    }
                                                    if let Some(args_delta) = &func.arguments {
                                                        if !args_delta.is_empty() {
                                                            emitted_output = true;
                                                            yield ChatResponseChunk::ToolCallDelta {
                                                                index: tc.index,
                                                                arguments_delta: args_delta.clone(),
                                                            };
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if saw_terminal {
                        yield ChatResponseChunk::Done;
                        return;
                    }

                    let error = stream_error.unwrap_or_else(|| {
                        "model event stream ended without [DONE] or finish_reason".to_string()
                    });
                    if !emitted_output {
                        if let Some(policy) = &rate_limit_retry {
                            if retries_used < policy.max_retries {
                                let delay = policy.delay_for_retry(retries_used, None);
                                retries_used += 1;
                                if !delay.is_zero() {
                                    Delay::new(delay).await;
                                }
                                continue 'attempt;
                            }
                        }
                    }
                    yield ChatResponseChunk::Error(AgentError::model(format!(
                        "model stream failed model={} base_url={} after {} retries: {}",
                        request_model,
                        request_base_url,
                        retries_used,
                        error,
                    )));
                    return;
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use remi_core::types::{Message, ModelRequest};
    use remi_transport::{HttpStreamingResponse, HttpTransport, HttpTransportError};

    #[derive(Clone)]
    struct TestTransport {
        responses: Arc<Mutex<VecDeque<TestResponse>>>,
        call_count: Arc<Mutex<usize>>,
    }

    #[derive(Clone)]
    struct TestResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
        transport_error: Option<String>,
        body_error: Option<String>,
    }

    impl TestTransport {
        fn new(responses: Vec<TestResponse>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(VecDeque::from(responses))),
                call_count: Arc::new(Mutex::new(0)),
            }
        }

        fn call_count(&self) -> usize {
            *self.call_count.lock().expect("call_count lock poisoned")
        }
    }

    impl HttpTransport for TestTransport {
        fn post_streaming(
            &self,
            _url: String,
            _headers: Vec<(String, String)>,
            _body: Vec<u8>,
        ) -> impl Future<Output = Result<HttpStreamingResponse, HttpTransportError>> + Send
        {
            let response = self
                .responses
                .lock()
                .expect("responses lock poisoned")
                .pop_front()
                .expect("missing test response");
            let call_count = self.call_count.clone();

            async move {
                *call_count.lock().expect("call_count lock poisoned") += 1;
                if let Some(error) = response.transport_error {
                    return Err(HttpTransportError::new(error));
                }
                let mut chunks = vec![Ok(response.body.into_bytes())];
                if let Some(error) = response.body_error {
                    chunks.push(Err(HttpTransportError::new(error)));
                }
                Ok(HttpStreamingResponse {
                    status: response.status,
                    headers: response.headers,
                    body: Box::pin(futures::stream::iter(chunks)),
                })
            }
        }
    }

    fn request() -> ModelRequest {
        ModelRequest {
            model: String::new(),
            messages: vec![Message::user("hello")],
            tools: None,
            temperature: None,
            max_tokens: None,
            stream: true,
            stream_options: None,
            metadata: None,
            rate_limit_retry: None,
            extra_body: serde_json::Map::new(),
        }
    }

    fn sse_ok_body() -> String {
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n".to_string()
    }

    #[test]
    fn model_request_body_uses_openai_message_shapes_for_tool_history() {
        let request = ModelRequest {
            model: "kimi-k2.6-base".to_string(),
            messages: vec![
                Message::user("read the target agent"),
                Message::assistant_with_tool_calls(
                    "",
                    vec![remi_core::types::ToolCallMessage {
                        id: "call_1".to_string(),
                        call_type: "function".to_string(),
                        function: remi_core::types::FunctionCall {
                            name: "agent_doc_read".to_string(),
                            arguments: "{\"agent_id\":\"manager\"}".to_string(),
                        },
                    }],
                    None,
                ),
                Message::tool_result("call_1", "# manager\n..."),
            ],
            tools: None,
            temperature: None,
            max_tokens: None,
            stream: true,
            stream_options: None,
            metadata: None,
            rate_limit_retry: None,
            extra_body: serde_json::Map::new(),
        };

        let body = serde_json::from_slice::<JsonValue>(
            &model_request_body(&request).expect("serialize request"),
        )
        .expect("parse request body json");
        let messages = body["messages"].as_array().expect("messages array");

        assert_eq!(messages[0]["role"], JsonValue::String("user".to_string()));
        assert_eq!(
            messages[0]["content"],
            JsonValue::String("read the target agent".to_string())
        );
        assert_eq!(
            messages[1]["role"],
            JsonValue::String("assistant".to_string())
        );
        assert!(messages[1]["content"].is_null());
        assert_eq!(
            messages[1]["tool_calls"][0]["id"],
            JsonValue::String("call_1".to_string())
        );
        assert_eq!(
            messages[1]["tool_calls"][0]["function"]["name"],
            JsonValue::String("agent_doc_read".to_string())
        );
        assert_eq!(messages[2]["role"], JsonValue::String("tool".to_string()));
        assert_eq!(
            messages[2]["tool_call_id"],
            JsonValue::String("call_1".to_string())
        );
        assert_eq!(
            messages[2]["content"],
            JsonValue::String("# manager\n...".to_string())
        );
    }

    #[test]
    fn respects_server_retry_after_when_enabled() {
        let policy = RateLimitRetryPolicy {
            initial_delay_ms: 500,
            max_delay_ms: 2_000,
            multiplier: 2.0,
            respect_retry_after: true,
            ..RateLimitRetryPolicy::default()
        };

        assert_eq!(
            policy.delay_for_retry(0, Some(Duration::from_secs(3))),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn retries_429_then_succeeds() {
        let transport = TestTransport::new(vec![
            TestResponse {
                status: 429,
                headers: vec![("retry-after-ms".into(), "0".into())],
                body: "rate limited".into(),
                transport_error: None,
                body_error: None,
            },
            TestResponse {
                status: 200,
                headers: Vec::new(),
                body: sse_ok_body(),
                transport_error: None,
                body_error: None,
            },
        ]);

        let client = OpenAIClient::with_transport(transport.clone(), "test-key")
            .with_rate_limit_retry(RateLimitRetryPolicy {
                max_retries: 1,
                initial_delay_ms: 0,
                max_delay_ms: 0,
                multiplier: 2.0,
                respect_retry_after: true,
            });

        let result = futures::executor::block_on(async {
            let stream = client
                .chat(ChatCtx::default(), request())
                .await
                .expect("chat should succeed");
            futures::pin_mut!(stream);

            let mut chunks = Vec::new();
            while let Some(chunk) = stream.next().await {
                chunks.push(chunk);
            }
            chunks
        });

        assert!(
            matches!(result.first(), Some(ChatResponseChunk::Delta { content, .. }) if content == "hi")
        );
        assert!(matches!(result.last(), Some(ChatResponseChunk::Done)));
        assert_eq!(transport.call_count(), 2);
    }

    #[test]
    fn stops_after_retry_budget_is_exhausted() {
        let transport = TestTransport::new(vec![
            TestResponse {
                status: 429,
                headers: vec![("retry-after-ms".into(), "0".into())],
                body: "rate limited".into(),
                transport_error: None,
                body_error: None,
            },
            TestResponse {
                status: 429,
                headers: vec![("retry-after-ms".into(), "0".into())],
                body: "still rate limited".into(),
                transport_error: None,
                body_error: None,
            },
        ]);

        let client = OpenAIClient::with_transport(transport.clone(), "test-key")
            .with_rate_limit_retry(RateLimitRetryPolicy {
                max_retries: 1,
                initial_delay_ms: 0,
                max_delay_ms: 0,
                multiplier: 2.0,
                respect_retry_after: true,
            });

        let chunks = futures::executor::block_on(async {
            let stream = client
                .chat(ChatCtx::default(), request())
                .await
                .expect("chat stream should start");
            stream.collect::<Vec<_>>().await
        });
        assert!(matches!(
            chunks.as_slice(),
            [ChatResponseChunk::Error(AgentError::Model(message))]
                if message.contains("HTTP 429 after 1 retries")
        ));
        assert_eq!(transport.call_count(), 2);
    }

    #[test]
    fn retries_body_error_before_visible_output() {
        let transport = TestTransport::new(vec![
            TestResponse {
                status: 200,
                headers: Vec::new(),
                body: String::new(),
                transport_error: None,
                body_error: Some("connection reset".into()),
            },
            TestResponse {
                status: 200,
                headers: Vec::new(),
                body: sse_ok_body(),
                transport_error: None,
                body_error: None,
            },
        ]);
        let client = OpenAIClient::with_transport(transport.clone(), "test-key").with_retry_policy(
            RetryPolicy {
                max_retries: 1,
                initial_delay_ms: 0,
                max_delay_ms: 0,
                multiplier: 2.0,
                respect_retry_after: true,
            },
        );

        let chunks = futures::executor::block_on(async {
            client
                .chat(ChatCtx::default(), request())
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await
        });

        assert!(matches!(
            chunks.first(),
            Some(ChatResponseChunk::Delta { content, .. }) if content == "hi"
        ));
        assert!(matches!(chunks.last(), Some(ChatResponseChunk::Done)));
        assert_eq!(transport.call_count(), 2);
    }

    #[test]
    fn retries_request_transport_error() {
        let transport = TestTransport::new(vec![
            TestResponse {
                status: 0,
                headers: Vec::new(),
                body: String::new(),
                transport_error: Some("dns lookup failed".into()),
                body_error: None,
            },
            TestResponse {
                status: 200,
                headers: Vec::new(),
                body: sse_ok_body(),
                transport_error: None,
                body_error: None,
            },
        ]);
        let client = OpenAIClient::with_transport(transport.clone(), "test-key").with_retry_policy(
            RetryPolicy {
                max_retries: 1,
                initial_delay_ms: 0,
                max_delay_ms: 0,
                multiplier: 2.0,
                respect_retry_after: true,
            },
        );

        let chunks = futures::executor::block_on(async {
            client
                .chat(ChatCtx::default(), request())
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await
        });

        assert!(matches!(chunks.last(), Some(ChatResponseChunk::Done)));
        assert_eq!(transport.call_count(), 2);
    }

    #[test]
    fn does_not_retry_non_retryable_http_status() {
        let transport = TestTransport::new(vec![
            TestResponse {
                status: 401,
                headers: Vec::new(),
                body: "invalid token".into(),
                transport_error: None,
                body_error: None,
            },
            TestResponse {
                status: 200,
                headers: Vec::new(),
                body: sse_ok_body(),
                transport_error: None,
                body_error: None,
            },
        ]);
        let client = OpenAIClient::with_transport(transport.clone(), "test-key");

        let chunks = futures::executor::block_on(async {
            client
                .chat(ChatCtx::default(), request())
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await
        });

        assert!(matches!(
            chunks.as_slice(),
            [ChatResponseChunk::Error(AgentError::Model(message))]
                if message.contains("HTTP 401")
        ));
        assert_eq!(transport.call_count(), 1);
    }

    #[test]
    fn does_not_retry_body_error_after_visible_output() {
        let transport = TestTransport::new(vec![
            TestResponse {
                status: 200,
                headers: Vec::new(),
                body: "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n".into(),
                transport_error: None,
                body_error: Some("connection reset".into()),
            },
            TestResponse {
                status: 200,
                headers: Vec::new(),
                body: sse_ok_body(),
                transport_error: None,
                body_error: None,
            },
        ]);
        let client = OpenAIClient::with_transport(transport.clone(), "test-key")
            .with_default_rate_limit_retry();

        let chunks = futures::executor::block_on(async {
            client
                .chat(ChatCtx::default(), request())
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await
        });

        assert!(matches!(
            chunks.first(),
            Some(ChatResponseChunk::Delta { content, .. }) if content == "partial"
        ));
        assert!(matches!(
            chunks.last(),
            Some(ChatResponseChunk::Error(AgentError::Model(message)))
                if message.contains("connection reset")
        ));
        assert_eq!(transport.call_count(), 1);
    }
}
