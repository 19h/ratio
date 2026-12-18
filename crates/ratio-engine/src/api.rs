use std::{
    future::pending,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use reqwest::{Client, RequestBuilder, Url, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    budget::{Budget, TokenProgress, TokenValues},
    codex,
    config::{Config, ModelSpec, Provider, ProviderApi},
    context::{clip, estimate},
    events::{Generation, Kind, LiveGeneration, Reporter, clean},
};

mod responses;
mod stream;

const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
static GENERATION_IDS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: Function,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Function {
    pub name: String,
    pub arguments: String,
}

pub(crate) fn tool_arguments<T: DeserializeOwned>(arguments: &str) -> Result<T> {
    ensure!(
        arguments.trim_start().starts_with('{'),
        "arguments must be a JSON object"
    );
    serde_json::from_str(arguments).context("invalid tool arguments")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        responses_items: Vec<Value>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System {
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            content: content.into(),
        }
    }
}

#[derive(Deserialize)]
struct Response {
    choices: Vec<Choice>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
    finish_reason: Option<String>,
}

#[derive(Clone, Deserialize)]
struct Usage {
    #[serde(alias = "input_tokens")]
    prompt_tokens: Option<usize>,
    #[serde(alias = "output_tokens")]
    completion_tokens: Option<usize>,
    total_tokens: Option<u64>,
    prompt_tokens_details: Option<UsageDetails>,
    input_tokens_details: Option<UsageDetails>,
    prompt_cache_hit_tokens: Option<u64>,
}

#[derive(Clone, Deserialize)]
struct UsageDetails {
    cached_tokens: Option<u64>,
}

pub struct Completion {
    pub message: Message,
    pub prompt_tokens: Option<usize>,
    pub finish_reason: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("model generation cancelled")]
    Cancelled,
    #[error("run budget exhausted: active time")]
    ActiveTimeBudget,
    #[error("provider returned empty assistant text")]
    EmptyAssistant,
    #[error("{0}")]
    Incomplete(&'static str),
    // reqwest reports interrupted HTTP body frames as decode errors.
    // Keep these distinct from errors parsing a fully received payload.
    #[error("interrupted model response: {0}")]
    InterruptedBody(#[source] reqwest::Error),
    #[error("provider stream error: {0}")]
    UpstreamTimeout(String),
    #[error("provider stream error ({code}): {detail}")]
    TransientStream { code: String, detail: String },
    #[error("provider rejected context (HTTP {status}): {detail}")]
    Context { status: u16, detail: String },
    #[error("provider returned HTTP {status}: {detail}")]
    Status {
        status: u16,
        detail: String,
        retry_after: Option<Duration>,
    },
    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

pub struct Api {
    client: Client,
    endpoint: Url,
    codex_auth: Option<codex::Auth>,
    secrets: Vec<String>,
    provider: Provider,
    legacy_max_tokens: bool,
    debug: bool,
    reporter: Reporter,
    budget: Budget,
}

impl Api {
    pub fn new(config: &Config, reporter: Reporter, budget: Budget) -> Result<Self> {
        let codex_auth = config.provider.kind.is_codex().then(|| {
            let fetch_catalog = config.provider.daybreak
                || config
                    .provider
                    .requested_service_tier()
                    .is_some_and(|tier| tier != "flex");
            codex::Auth::new(fetch_catalog)
        });
        ensure!(
            codex_auth.is_none()
                || (config.provider.headers.is_empty() && config.api_key.is_none()),
            "the Codex provider uses the system sign-in and does not accept custom headers"
        );
        let endpoint = completion_url(&config.endpoint, config.provider.api)?;
        let mut headers = header::HeaderMap::new();
        let mut secrets = Vec::new();
        if let Some(key) = &config.api_key {
            let mut value = header::HeaderValue::from_str(&format!("Bearer {key}"))
                .context("invalid API key header")?;
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
            secrets.push(key.clone());
        }
        for (name, value) in &config.provider.headers {
            let name = header::HeaderName::from_bytes(name.as_bytes())
                .context("invalid provider header name")?;
            ensure!(
                !matches!(
                    name.as_str(),
                    "accept"
                        | "connection"
                        | "content-length"
                        | "content-type"
                        | "expect"
                        | "host"
                        | "transfer-encoding"
                        | "upgrade"
                ),
                "provider header {name} is managed by Ratio or HTTP"
            );
            let mut encoded = header::HeaderValue::from_str(value)
                .with_context(|| format!("invalid value for provider header {name}"))?;
            encoded.set_sensitive(true);
            if redact_header_value(&name, value) {
                secrets.push(value.clone());
            }
            headers.insert(name, encoded);
        }
        secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
        let client = Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(
                config.orchestration.request_timeout_secs,
            ))
            .build()?;
        Ok(Self {
            client,
            endpoint,
            codex_auth,
            secrets,
            provider: config.provider.clone(),
            legacy_max_tokens: config.legacy_max_tokens,
            debug: config.debug,
            reporter,
            budget,
        })
    }

    pub async fn complete(
        &self,
        model: ModelSpec<'_>,
        messages: &[&Message],
        tools: &[Value],
        output_tokens: usize,
    ) -> Result<Completion, ApiError> {
        self.complete_for(model.model, model, messages, tools, output_tokens)
            .await
    }

    /// Send one small tool-calling request to each distinct configured model.
    /// Reports reachability, and whether the model answered with the tool call.
    pub async fn check(&self, config: &Config) -> Value {
        let mut specs = vec![config.reviewer_spec(), config.worker_spec()];
        specs.extend(
            config
                .workers
                .iter()
                .map(|worker| worker.spec(config.worker_spec())),
        );
        specs.extend(
            config
                .reviewers
                .iter()
                .chain(&config.stakeholders)
                .map(|agent| agent.spec(config.reviewer_spec())),
        );
        let mut seen = std::collections::BTreeSet::new();
        specs.retain(|spec| seen.insert(spec.model));
        let system = Message::system("Connectivity check. Call the ping tool once.");
        let request = Message::user("Call ping now.");
        let tools = [serde_json::json!({"type":"function","function":{
            "name":"ping","description":"Confirm that tool calls work.",
            "parameters":{"type":"object","properties":{},"additionalProperties":false}
        }})];
        let mut checks = Vec::new();
        for spec in specs {
            let started = std::time::Instant::now();
            let result = self
                .complete_with_retries(
                    ("Provider check", "Provider check"),
                    spec,
                    &[&system, &request],
                    &tools,
                    config.output_tokens.min(256),
                    Some(2),
                )
                .await;
            let (tool_call, error) = match &result {
                Ok(completion) => (
                    matches!(&completion.message, Message::Assistant { tool_calls, .. }
                        if tool_calls.iter().any(|call| call.function.name == "ping")),
                    None,
                ),
                Err(error) => (false, Some(self.redact(&error.to_string()))),
            };
            checks.push(serde_json::json!({
                "model": spec.model, "ok": result.is_ok(), "tool_call": tool_call,
                "latency_ms": started.elapsed().as_millis() as u64, "error": error,
            }));
        }
        serde_json::json!({ "checks": checks })
    }

    pub(crate) async fn wait_for_generation(&self) -> Result<()> {
        let Some(mut control) = self.reporter.generation_control() else {
            return Ok(());
        };
        if control.borrow().paused {
            let _pause = self.budget.pause()?;
            let state = control
                .wait_for(|state| !state.paused || state.checkpoint_and_exit)
                .await
                .context("generation controls closed")?;
            if state.checkpoint_and_exit {
                return Err(crate::events::CheckpointExit.into());
            }
        }
        Ok(())
    }

    pub async fn complete_for(
        &self,
        label: &str,
        model: ModelSpec<'_>,
        messages: &[&Message],
        tools: &[Value],
        output_tokens: usize,
    ) -> Result<Completion, ApiError> {
        self.complete_as(label, label, model, messages, tools, output_tokens)
            .await
    }

    pub(crate) async fn complete_as(
        &self,
        actor: &str,
        label: &str,
        model: ModelSpec<'_>,
        messages: &[&Message],
        tools: &[Value],
        output_tokens: usize,
    ) -> Result<Completion, ApiError> {
        self.complete_with_retries((actor, label), model, messages, tools, output_tokens, None)
            .await
    }

    async fn complete_with_retries(
        &self,
        (actor, label): (&str, &str),
        model: ModelSpec<'_>,
        messages: &[&Message],
        tools: &[Value],
        output_tokens: usize,
        retry_limit: Option<u32>,
    ) -> Result<Completion, ApiError> {
        let prompt = estimate(messages, tools);
        let mut last_http = None;
        let mut attempt = 0u32;
        let mut control = self.reporter.generation_control();
        let mut rejected_auth: Option<Arc<codex::Session>> = None;
        let mut retried_auth = false;
        loop {
            let state = control
                .as_ref()
                .map(|control| *control.borrow())
                .unwrap_or_default();
            if state.paused {
                return Err(ApiError::Cancelled);
            }
            let epoch = state.epoch;
            let tokens = self.budget.reserve_completion(prompt, output_tokens)?;
            let mut preview = Preview::new(self, actor, label);
            let cancelled = async {
                match &mut control {
                    Some(control) => {
                        let _ = control.wait_for(|state| state.epoch != epoch).await;
                    }
                    None => pending::<()>().await,
                }
            };
            tokio::pin!(cancelled);
            let mut used_auth = None;
            let completion = async {
                let request = match &self.codex_auth {
                    Some(auth) => {
                        let request = auth
                            .session(&self.client, rejected_auth.take().as_deref())
                            .await
                            .and_then(|session| {
                                let request = session.request(
                                    &self.client,
                                    model.model,
                                    self.provider.daybreak,
                                    self.provider.requested_service_tier(),
                                )?;
                                used_auth = Some(session);
                                Ok(request)
                            });
                        match request {
                            Ok(request) => request,
                            Err(error) => {
                                tokens.reject()?;
                                return Err(error.into());
                            }
                        }
                    }
                    None => self.client.post(self.endpoint.clone()),
                };
                let request =
                    self.completion_request(request, model, messages, tools, output_tokens);
                self.send_completion(request, &tokens, &mut preview).await
            };
            let result = tokio::select! {
                biased;
                () = &mut cancelled => return Err(ApiError::Cancelled),
                // Wait for the same deadline the run uses to classify exhaustion.
                () = self.budget.until_exhausted() => Err(ApiError::ActiveTimeBudget),
                result = completion => result,
            };
            drop(preview);
            drop(tokens);
            let error = match result {
                Ok(completion) => return Ok(completion),
                Err(error) => error,
            };
            if !retried_auth && matches!(error, ApiError::Status { status: 401, .. }) {
                if let Some(session) = used_auth {
                    rejected_auth = Some(session);
                    retried_auth = true;
                    continue;
                }
            }
            let backoff = Self::retry_backoff(attempt);
            let wait = match &error {
                ApiError::UpstreamTimeout(_)
                | ApiError::TransientStream { .. }
                | ApiError::Incomplete(_)
                | ApiError::EmptyAssistant
                | ApiError::InterruptedBody(_) => backoff,
                ApiError::Status {
                    status: 408 | 429 | 500 | 502 | 503 | 504,
                    retry_after,
                    ..
                } => backoff.max(retry_after.unwrap_or_default()),
                ApiError::Other(error)
                    if error.downcast_ref::<reqwest::Error>().is_some_and(|error| {
                        error.is_timeout()
                            || error.is_connect()
                            || error.is_body()
                            || error.is_request()
                            || error.status().is_some_and(|status| {
                                matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
                            })
                    }) =>
                {
                    backoff
                }
                _ => return Err(error),
            };
            if retry_limit.is_some_and(|limit| attempt >= limit || wait > Duration::from_secs(30)) {
                return Err(if matches!(error, ApiError::Status { .. }) {
                    error
                } else {
                    last_http.unwrap_or(error)
                });
            }
            self.budget
                .ensure_available(prompt.saturating_add(output_tokens) as u64)?;
            self.reporter.emit(
                Kind::Info,
                "Provider retry",
                format!("Waiting {} ms after {error}", wait.as_millis()),
            );
            if matches!(error, ApiError::Status { .. }) {
                last_http = Some(error);
            }
            tokio::select! {
                biased;
                () = &mut cancelled => return Err(ApiError::Cancelled),
                () = self.budget.until_exhausted() => return Err(ApiError::ActiveTimeBudget),
                () = tokio::time::sleep(wait) => {}
            }
            attempt = attempt.saturating_add(1);
        }
    }

    fn retry_backoff(attempt: u32) -> Duration {
        Duration::from_millis((250u64 << attempt.min(7)).min(30_000))
    }

    pub(crate) async fn wait_for_assignment_retry(&self, id: &str, attempt: u32) -> Result<()> {
        self.budget.ensure_available(0)?;
        let wait = Self::retry_backoff(attempt);
        self.reporter.emit(
            Kind::Info,
            "Assignment retry",
            format!("Waiting {} ms to correct {id}", wait.as_millis()),
        );
        let mut control = self.reporter.generation_control();
        tokio::select! {
            () = self.budget.until_exhausted() => return Err(ApiError::ActiveTimeBudget.into()),
            () = tokio::time::sleep(wait) => {},
            () = async {
                match &mut control {
                    Some(rx) => { let _ = rx.changed().await; }
                    None => pending::<()>().await,
                }
            } => {}
        }
        Ok(())
    }

    fn completion_request(
        &self,
        request: RequestBuilder,
        spec: ModelSpec<'_>,
        messages: &[&Message],
        tools: &[Value],
        output_tokens: usize,
    ) -> RequestBuilder {
        let model = spec.model;
        let responses = self.provider.api == ProviderApi::Responses;
        let codex = self.codex_auth.is_some();
        let mut payload = if responses {
            responses::payload(
                model,
                messages,
                tools,
                output_tokens,
                self.provider.stream,
                codex,
            )
        } else {
            let messages = messages
                .iter()
                .map(|message| chat_message(message))
                .collect::<Vec<_>>();
            serde_json::json!({"model": model, "messages": messages, "stream": self.provider.stream})
        };
        if !responses && self.provider.stream && self.provider.stream_usage {
            payload["stream_options"] = serde_json::json!({"include_usage": true});
        }
        if let Some(value) = self.provider.temperature {
            payload["temperature"] = serde_json::json!(value);
        }
        if let Some(value) = self.provider.top_p {
            payload["top_p"] = serde_json::json!(value);
        }
        if let Some(value) = self.provider.seed {
            payload["seed"] = serde_json::json!(value);
        }
        if let Some(effort) = spec.effort {
            if responses {
                payload["reasoning"] = serde_json::json!({"effort": effort});
            } else {
                payload["reasoning_effort"] = serde_json::json!(effort);
            }
        }
        if codex {
            payload["tool_choice"] = serde_json::json!("auto");
            payload["parallel_tool_calls"] = serde_json::json!(
                !tools.is_empty() && self.provider.parallel_tool_calls.unwrap_or(false)
            );
            if let Some(tier) = self.provider.requested_service_tier() {
                payload["service_tier"] = serde_json::json!(tier);
            }
            if self.provider.daybreak {
                payload["access_programs"] = serde_json::json!({"cyber": codex::DAYBREAK_BLUE});
            }
        } else if !tools.is_empty() {
            if !responses {
                payload["tools"] = serde_json::json!(tools);
            }
            if let Some(value) = self.provider.parallel_tool_calls {
                payload["parallel_tool_calls"] = serde_json::json!(value);
            }
        }
        if !responses {
            let limit = if self.legacy_max_tokens {
                "max_tokens"
            } else {
                "max_completion_tokens"
            };
            payload[limit] = serde_json::json!(output_tokens);
        }
        if self.debug {
            self.reporter.emit(
                Kind::Info,
                "API request",
                format!(
                    "{model}, {} messages, {} tools, {output_tokens} output tokens",
                    messages.len(),
                    tools.len()
                ),
            );
        }

        request
            .header(
                header::ACCEPT,
                if codex {
                    "text/event-stream"
                } else if self.provider.stream {
                    "text/event-stream, application/json"
                } else {
                    "application/json"
                },
            )
            .json(&payload)
    }

    async fn send_completion(
        &self,
        request: RequestBuilder,
        tokens: &TokenProgress<'_>,
        preview: &mut Preview<'_>,
    ) -> Result<Completion, ApiError> {
        let response = request.send().await.map_err(|error| {
            anyhow::Error::new(error.without_url()).context("send model completion")
        })?;
        let status = response.status();
        let is_sse = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"));
        // The Codex backend can omit Content-Type on a successful SSE reply.
        if status.is_success() && (self.codex_auth.is_some() || is_sse) {
            self.read_stream(response, tokens, preview).await
        } else {
            self.read_json(response, tokens).await
        }
    }

    async fn read_stream(
        &self,
        mut response: reqwest::Response,
        tokens: &TokenProgress<'_>,
        preview: &mut Preview<'_>,
    ) -> Result<Completion, ApiError> {
        let status = response.status().as_u16();
        let mut decoder = stream::Decoder::new(self.provider.api);
        let mut received = 0usize;
        let mut dirty = false;
        loop {
            let flush = async {
                if preview.id.is_some() && dirty {
                    tokio::time::sleep(
                        Duration::from_millis(50).saturating_sub(preview.last.elapsed()),
                    )
                    .await;
                } else {
                    pending::<()>().await;
                }
            };
            let chunk = tokio::select! {
                biased;
                () = flush => {
                    preview.update(decoder.content(), decoder.progress());
                    dirty = false;
                    continue;
                }
                result = response.chunk() => result,
            }
            .map_err(|error| ApiError::InterruptedBody(error.without_url()))?;
            let Some(chunk) = chunk else { break };
            received = received.saturating_add(chunk.len());
            ensure_response_size(received)?;
            decoder
                .push(&chunk)
                .map_err(|error| self.safe_error(error))?;
            tokens.observe(decoder.token_values(), decoder.output_tokens());
            dirty = true;
            if decoder.done() {
                break;
            }
        }
        decoder
            .finish_input()
            .map_err(|error| self.final_decode_error(error))?;
        tokens.observe(decoder.token_values(), decoder.output_tokens());
        if let Some((error, usage, choice_seen)) = decoder.take_error() {
            let code = error
                .get("code")
                .and_then(Value::as_str)
                .or_else(|| error.get("type").and_then(Value::as_str))
                .unwrap_or_default();
            let detail = error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
                .unwrap_or("unknown error");
            let context_rejection = is_context_error(code, detail);
            // LiteLLM can report an upstream socket timeout after opening
            // an HTTP 200 stream. The local transport completed normally.
            let upstream_timeout =
                matches!(code, "timeout" | "request_timeout" | "gateway_timeout")
                    || detail.starts_with("litellm.Timeout:")
                    || (detail.starts_with("litellm.APIConnectionError:")
                        && detail.contains("Timeout on reading data from socket"));
            let detail = clean(clip(&self.redact(detail), 1024));
            if let Some(usage) = usage.filter(|usage| usage.total().is_some()) {
                tokens.finish(usage.counts(), usage.total(), 0)?;
            } else if context_rejection && !choice_seen {
                tokens.reject()?;
            }
            return Err(if context_rejection {
                ApiError::Context { status, detail }
            } else if upstream_timeout {
                ApiError::UpstreamTimeout(detail)
            } else if matches!(
                code,
                "server_error" | "rate_limit_exceeded" | "overloaded_error" | "service_unavailable"
            ) {
                ApiError::TransientStream {
                    code: code.into(),
                    detail,
                }
            } else {
                anyhow::anyhow!("provider stream error: {detail}").into()
            });
        }
        let response = decoder
            .finish()
            .map_err(|error| self.final_decode_error(error))?;
        self.finish(response, tokens)
    }

    async fn read_json(
        &self,
        mut response: reqwest::Response,
        tokens: &TokenProgress<'_>,
    ) -> Result<Completion, ApiError> {
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok().and_then(retry_delay));
        let limit_bytes = if status.is_success() {
            MAX_RESPONSE_BYTES
        } else {
            32 * 1024
        };
        let mut bytes = Vec::new();
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) if status.is_success() => {
                    return Err(ApiError::InterruptedBody(error.without_url()));
                }
                Err(_) => {
                    // Ignore the partial error body. Classify by status and
                    // Retry-After below, including admission and budget rules.
                    bytes.clear();
                    break;
                }
            };
            let remaining = limit_bytes - bytes.len();
            if chunk.len() > remaining {
                if status.is_success() {
                    return Err(
                        anyhow::anyhow!("provider response exceeds {limit_bytes} bytes").into(),
                    );
                }
                bytes.extend_from_slice(&chunk[..remaining]);
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let code = body
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let raw = String::from_utf8_lossy(&bytes);
            let detail = body
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or(&raw);
            let context_rejection = status.as_u16() == 413
                || code == "context_length_exceeded"
                || (matches!(status.as_u16(), 400 | 422) && is_context_error(code, detail));
            let detail = self
                .redact(detail)
                .chars()
                .take(1000)
                .filter(|c| !c.is_control())
                .collect();
            let status = status.as_u16();
            let usage = serde_json::from_value::<Usage>(body["usage"].clone()).ok();
            if let Some(usage) = usage.filter(|usage| usage.total().is_some()) {
                tokens.finish(usage.counts(), usage.total(), 0)?;
            } else if status == 429
                || context_rejection
                || (status == 401 && self.codex_auth.is_some())
            {
                // The provider explicitly refused admission. Keep the attempt
                // charge, but release the token reservation.
                tokens.reject()?;
            }
            return if context_rejection {
                Err(ApiError::Context { status, detail })
            } else {
                Err(ApiError::Status {
                    status,
                    detail,
                    retry_after,
                })
            };
        }

        let response = match self.provider.api {
            ProviderApi::ChatCompletions => {
                serde_json::from_slice(&bytes).context("decode chat completion")
            }
            ProviderApi::Responses => serde_json::from_slice(&bytes)
                .context("decode Responses reply")
                .and_then(responses::decode),
        }
        .map_err(|error| self.final_decode_error(error))?;
        self.finish(response, tokens)
    }

    fn finish(
        &self,
        response: Response,
        tokens: &TokenProgress<'_>,
    ) -> Result<Completion, ApiError> {
        let prompt_tokens = response
            .usage
            .as_ref()
            .and_then(|usage| usage.prompt_tokens);
        let counts = response
            .usage
            .as_ref()
            .map(Usage::counts)
            .unwrap_or_default();
        let Some(choice) = response.choices.into_iter().next() else {
            tokens.finish(counts, response.usage.as_ref().and_then(Usage::total), 0)?;
            return Err(ApiError::Incomplete("provider returned no choices"));
        };
        let output_estimate = if counts.output.is_none() {
            estimate_output(&choice.message)
        } else {
            0
        };
        tokens.finish(
            counts,
            response.usage.as_ref().and_then(Usage::total),
            output_estimate,
        )?;
        if self.debug {
            self.reporter.emit(
                Kind::Info,
                "API usage",
                format!(
                    "prompt={prompt_tokens:?}, completion={:?}, finish={:?}",
                    response.usage.and_then(|usage| usage.completion_tokens),
                    choice.finish_reason
                ),
            );
        }
        // A completed request can consume tokens without producing a usable
        // turn. Retry before any caller records the empty turn in its history.
        if !matches!(
            choice.finish_reason.as_deref(),
            Some("length" | "content_filter")
        ) && matches!(&choice.message, Message::Assistant { content, tool_calls, .. }
                if tool_calls.is_empty() && content.as_deref().is_none_or(|text| text.trim().is_empty()))
        {
            return Err(ApiError::EmptyAssistant);
        }
        Ok(Completion {
            message: choice.message,
            prompt_tokens,
            finish_reason: choice.finish_reason,
        })
    }

    pub(crate) fn redact(&self, text: &str) -> String {
        let text = self.secrets.iter().fold(text.to_owned(), |text, secret| {
            text.replace(secret, "[redacted]")
        });
        match &self.codex_auth {
            Some(auth) => auth.redact(text),
            None => text,
        }
    }

    fn final_decode_error(&self, error: anyhow::Error) -> ApiError {
        if let Some(ApiError::Incomplete(reason)) = error.downcast_ref::<ApiError>() {
            return ApiError::Incomplete(reason);
        }
        if error
            .downcast_ref::<serde_json::Error>()
            .is_some_and(serde_json::Error::is_eof)
        {
            return ApiError::Incomplete("provider response ended inside JSON");
        }
        self.safe_error(error)
    }

    fn safe_error(&self, error: anyhow::Error) -> ApiError {
        anyhow::anyhow!("{}", clean(clip(&self.redact(&format!("{error:#}")), 1024))).into()
    }
}

fn redact_header_value(name: &header::HeaderName, value: &str) -> bool {
    !value.is_empty()
        && (value.len() >= 8
            || matches!(
                name.as_str(),
                "authorization" | "proxy-authorization" | "x-api-key" | "api-key"
            ))
}

fn estimate_output(message: &Message) -> u64 {
    let Message::Assistant {
        content,
        reasoning_content,
        tool_calls,
        ..
    } = message
    else {
        return 0;
    };
    let bytes = content.as_ref().map_or(0, String::len)
        + reasoning_content.as_ref().map_or(0, String::len)
        + tool_calls
            .iter()
            .map(|call| call.function.name.len() + call.function.arguments.len())
            .sum::<usize>();
    bytes.div_ceil(3) as u64
}

impl Usage {
    fn counts(&self) -> TokenValues {
        TokenValues {
            input: self.prompt_tokens.map(|tokens| tokens as u64),
            cached_input: self.cached_input(),
            output: self.completion_tokens.map(|tokens| tokens as u64),
        }
    }

    fn cached_input(&self) -> Option<u64> {
        self.prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens)
            .or_else(|| {
                self.input_tokens_details
                    .as_ref()
                    .and_then(|details| details.cached_tokens)
            })
            .or(self.prompt_cache_hit_tokens)
    }

    fn inherit_missing(&mut self, previous: &Self) {
        if self.prompt_tokens.is_none() && self.completion_tokens.is_none() {
            self.total_tokens = self.total_tokens.or(previous.total_tokens);
        }
        self.prompt_tokens = self.prompt_tokens.or(previous.prompt_tokens);
        self.completion_tokens = self.completion_tokens.or(previous.completion_tokens);
        self.prompt_cache_hit_tokens = self.cached_input().or_else(|| previous.cached_input());
    }

    fn total(&self) -> Option<u64> {
        self.total_tokens.or_else(|| {
            Some((self.prompt_tokens? as u64).saturating_add(self.completion_tokens? as u64))
        })
    }
}

fn is_context_error(code: &str, detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    code == "context_length_exceeded"
        || [
            "maximum context length",
            "context window",
            "context length exceeded",
            "context size",
        ]
        .iter()
        .any(|phrase| detail.contains(phrase))
}

fn ensure_response_size(received: usize) -> Result<()> {
    ensure!(
        received <= MAX_RESPONSE_BYTES,
        "provider response exceeds {MAX_RESPONSE_BYTES} bytes"
    );
    Ok(())
}

struct Preview<'a> {
    api: &'a Api,
    id: Option<usize>,
    actor: &'a str,
    label: &'a str,
    last: Instant,
}

impl<'a> Preview<'a> {
    fn new(api: &'a Api, actor: &'a str, label: &'a str) -> Self {
        api.reporter.request_started(actor, label);
        let id = api
            .reporter
            .observes_generation()
            .then(|| GENERATION_IDS.fetch_add(1, Ordering::Relaxed));
        if let Some(id) = id {
            api.reporter.generation(Generation::Preview(LiveGeneration {
                id,
                actor: actor.into(),
                label: clean(clip(label, 240)),
                text: "Waiting for provider…".into(),
            }));
        }
        Self {
            api,
            id,
            actor,
            label,
            last: Instant::now(),
        }
    }

    fn update(&mut self, content: &str, progress: &str) {
        let Some(id) = self.id else { return };
        self.last = Instant::now();
        let text = self.api.redact(content);
        let mut end = text.len();
        // A credential can span two deltas. Withhold a matching prefix.
        for secret in &self.api.secrets {
            for (length, _) in secret.char_indices().rev() {
                if length > 0 && text.ends_with(&secret[..length]) {
                    end = end.min(text.len() - length);
                    break;
                }
            }
        }
        let text = &text[..end];
        let text = if text.trim().is_empty() {
            progress
        } else {
            text
        };
        let mut start = text.len().saturating_sub(2048);
        while !text.is_char_boundary(start) {
            start += 1;
        }
        self.api
            .reporter
            .generation(Generation::Preview(LiveGeneration {
                id,
                actor: self.actor.into(),
                label: clean(clip(self.label, 240)),
                text: clean(text[start..].to_owned()),
            }));
    }
}

impl Drop for Preview<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.api.reporter.generation(Generation::End(id));
        }
    }
}

fn retry_delay(value: &str) -> Option<Duration> {
    use std::time::{SystemTime, UNIX_EPOCH};
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    // Retry-After permits an IMF-fixdate in UTC.
    let mut fields = value.split_ascii_whitespace();
    fields.next()?.strip_suffix(',')?;
    let day = fields.next()?.parse::<u64>().ok()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|month| Some(*month) == fields.clone().next())?;
    fields.next();
    let year = fields.next()?.parse::<u64>().ok()?;
    let mut clock = fields.next()?.split(':');
    let hours = clock.next()?.parse::<u64>().ok()?;
    let minutes = clock.next()?.parse::<u64>().ok()?;
    let seconds = clock.next()?.parse::<u64>().ok()?;
    if !(1970..=9999).contains(&year)
        || hours >= 24
        || minutes >= 60
        || seconds >= 60
        || clock.next().is_some()
        || fields.next()? != "GMT"
        || fields.next().is_some()
    {
        return None;
    }
    let leap = |year: u64| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_before_year = |year: u64| {
        let last = year - 1;
        365 * last + last / 4 - last / 100 + last / 400
    };
    let lengths = [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=lengths[month]).contains(&day) {
        return None;
    }
    let days = days_before_year(year) - days_before_year(1970)
        + lengths[..month].iter().sum::<u64>()
        + day
        - 1;
    let date =
        UNIX_EPOCH + Duration::from_secs(days * 86400 + hours * 3600 + minutes * 60 + seconds);
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}

pub(crate) fn chat_message(message: &Message) -> Value {
    let mut value = serde_json::to_value(message).expect("serializable model message");
    if let Some(fields) = value.as_object_mut() {
        fields.remove("responses_items");
    }
    value
}

fn completion_url(endpoint: &str, api: ProviderApi) -> Result<Url> {
    let mut url = Url::parse(endpoint).context("invalid API endpoint URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        "API endpoint must be an HTTP(S) URL"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
        "API endpoint cannot contain user info or a fragment"
    );
    let path = url.path().trim_end_matches('/');
    let suffix = match api {
        ProviderApi::ChatCompletions => "/chat/completions",
        ProviderApi::Responses => "/responses",
    };
    if !path.ends_with(suffix) {
        let path = format!("{path}{suffix}");
        url.set_path(&path);
    } else if path.len() != url.path().len() {
        let path = path.to_owned();
        url.set_path(&path);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Cli;
    use clap::Parser;

    #[test]
    fn codex_request_sends_the_configured_daybreak_and_ultrafast_options() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("ratio.toml");
        std::fs::write(
            &profile,
            "[provider]\nkind = \"codex\"\ndaybreak = true\nservice_tier = \"ultrafast\"\n",
        )
        .unwrap();
        let cli = Cli::parse_from([
            "ra",
            "--config",
            profile.to_str().unwrap(),
            "--provider",
            "codex",
            "--model",
            "test-model",
            "--context-window",
            "32768",
        ]);
        let config = Config::load(cli).unwrap();
        let api = Api::new(&config, Reporter::Silent, Budget::new(&config)).unwrap();
        let request = api
            .completion_request(
                api.client.post(api.endpoint.clone()),
                config.worker_spec(),
                &[],
                &[],
                config.output_tokens,
            )
            .build()
            .unwrap();
        let payload: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(payload["model"], "test-model");
        assert_eq!(payload["service_tier"], "ultrafast");
        assert_eq!(payload["access_programs"]["cyber"], "daybreak_blue");
    }
}
