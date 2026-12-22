use bytes::Bytes;
use common::configuration::{AgentFilterChain, ResolvedFilterChain};
use hermesllm::clients::SupportedAPIsFromClient;
use http_body_util::combinators::BoxBody;
use http_body_util::StreamBody;
use hyper::body::Frame;
use hyper::header::HeaderMap;
use opentelemetry::trace::TraceContextExt;
use opentelemetry::KeyValue;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;
use tracing::{debug, error, info, warn, Instrument};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::handlers::agents::pipeline::{PipelineError, PipelineProcessor};

const STREAM_BUFFER_SIZE: usize = 16;
/// Cap on accumulated response bytes kept for usage extraction.
/// Most chat responses are well under this; pathological ones are dropped without
/// affecting pass-through streaming to the client.
const USAGE_BUFFER_MAX: usize = 2 * 1024 * 1024;
use crate::metrics as bs_metrics;
use crate::metrics::labels as metric_labels;
use crate::router::model_metrics::ModelRates;
use crate::router::orchestrator::OrchestratorService;
use crate::session_cache::{record_route_visit, RouteVisit, SessionBinding};
use crate::signals::otel::emit_signals_to_span;
use crate::signals::{SignalAnalyzer, FLAG_MARKER};
use crate::tracing::{llm, plano, set_service_name};
use hermesllm::apis::openai::Message;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Parsed usage + resolved-model details from a provider response.
#[derive(Debug, Default, Clone)]
struct ExtractedUsage {
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    total_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    cache_creation_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    /// The model the upstream actually used. For router aliases (e.g.
    /// `router:software-engineering`), this differs from the request model.
    resolved_model: Option<String>,
    /// Provider convention for `prompt_tokens`: OpenAI-shape usage folds cached tokens
    /// *into* `prompt_tokens` (so uncached = prompt - cached), while Anthropic-shape
    /// reports uncached `input_tokens` separately from `cache_read`/`cache_creation`.
    /// Set at parse time from which field `prompt_tokens` was sourced. Drives cost math.
    prompt_includes_cached: bool,
}

impl ExtractedUsage {
    fn is_empty(&self) -> bool {
        self.prompt_tokens.is_none()
            && self.completion_tokens.is_none()
            && self.total_tokens.is_none()
            && self.resolved_model.is_none()
    }

    fn from_json(value: &serde_json::Value) -> Self {
        let mut out = Self::default();
        if let Some(model) = value.get("model").and_then(|v| v.as_str()) {
            if !model.is_empty() {
                out.resolved_model = Some(model.to_string());
            }
        }
        if let Some(u) = value.get("usage") {
            // OpenAI-shape usage: `prompt_tokens` includes the cached subset.
            out.prompt_tokens = u.get("prompt_tokens").and_then(|v| v.as_i64());
            out.prompt_includes_cached = out.prompt_tokens.is_some();
            out.completion_tokens = u.get("completion_tokens").and_then(|v| v.as_i64());
            out.total_tokens = u.get("total_tokens").and_then(|v| v.as_i64());
            out.cached_input_tokens = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(|v| v.as_i64());
            out.reasoning_tokens = u
                .get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(|v| v.as_i64());

            // Anthropic-shape fallbacks
            if out.prompt_tokens.is_none() {
                out.prompt_tokens = u.get("input_tokens").and_then(|v| v.as_i64());
            }
            if out.completion_tokens.is_none() {
                out.completion_tokens = u.get("output_tokens").and_then(|v| v.as_i64());
            }
            if out.total_tokens.is_none() {
                if let (Some(p), Some(c)) = (out.prompt_tokens, out.completion_tokens) {
                    out.total_tokens = Some(p + c);
                }
            }
            if out.cached_input_tokens.is_none() {
                out.cached_input_tokens = u.get("cache_read_input_tokens").and_then(|v| v.as_i64());
            }
            if out.cached_input_tokens.is_none() {
                out.cached_input_tokens =
                    u.get("cached_content_token_count").and_then(|v| v.as_i64());
            }
            out.cache_creation_tokens = u
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_i64());
            if out.reasoning_tokens.is_none() {
                out.reasoning_tokens = u.get("thoughts_token_count").and_then(|v| v.as_i64());
            }
        }
        out
    }
}

/// Try to pull usage out of an accumulated response body.
/// Handles both a single JSON object (non-streaming) and SSE streams where the
/// final `data: {...}` event carries the `usage` field.
fn extract_usage_from_bytes(buf: &[u8]) -> ExtractedUsage {
    if buf.is_empty() {
        return ExtractedUsage::default();
    }

    // Fast path: full-body JSON (non-streaming).
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(buf) {
        let u = ExtractedUsage::from_json(&value);
        if !u.is_empty() {
            return u;
        }
    }

    // SSE path: scan from the end for a `data:` line containing a usage object.
    let text = match std::str::from_utf8(buf) {
        Ok(t) => t,
        Err(_) => return ExtractedUsage::default(),
    };
    for line in text.lines().rev() {
        let trimmed = line.trim_start();
        let payload = match trimmed.strip_prefix("data:") {
            Some(p) => p.trim_start(),
            None => continue,
        };
        if payload == "[DONE]" || payload.is_empty() {
            continue;
        }
        if !payload.contains("\"usage\"") {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) {
            let u = ExtractedUsage::from_json(&value);
            if !u.is_empty() {
                return u;
            }
        }
    }

    ExtractedUsage::default()
}

/// Trait for processing streaming chunks
/// Implementors can inject custom logic during streaming (e.g., hallucination detection, logging)
pub trait StreamProcessor: Send + 'static {
    /// Process an incoming chunk of bytes
    fn process_chunk(&mut self, chunk: Bytes) -> Result<Option<Bytes>, String>;

    /// Called when the first bytes are received (for time-to-first-token tracking)
    fn on_first_bytes(&mut self) {}

    /// Called when streaming completes successfully
    fn on_complete(&mut self) {}

    /// Called when streaming encounters an error
    fn on_error(&mut self, _error: &str) {}
}

impl StreamProcessor for Box<dyn StreamProcessor> {
    fn process_chunk(&mut self, chunk: Bytes) -> Result<Option<Bytes>, String> {
        (**self).process_chunk(chunk)
    }
    fn on_first_bytes(&mut self) {
        (**self).on_first_bytes()
    }
    fn on_complete(&mut self) {
        (**self).on_complete()
    }
    fn on_error(&mut self, error: &str) {
        (**self).on_error(error)
    }
}

/// Optional Prometheus-metric context for an LLM upstream call. When present,
/// [`ObservableStreamProcessor`] emits `brightstaff_llm_*` metrics at
/// first-byte / complete / error callbacks.
#[derive(Debug, Clone)]
pub struct LlmMetricsCtx {
    pub provider: String,
    pub model: String,
    /// HTTP status of the upstream response. Used to pick `status_class` and
    /// `error_class` on `on_complete`.
    pub upstream_status: u16,
}

/// Response-side session-update context: refreshes the session binding once the real
/// response is in hand, so `last_used` and the context-size estimate (`cached_tokens`)
/// reflect the turn that just completed. The routing decision (model, budget, switches)
/// was already made and persisted on the request side by [`super::handlers::llm::session_router`];
/// this only refines the fields that need the response.
pub struct SessionUpdateCtx {
    pub orchestrator: Arc<OrchestratorService>,
    pub session_id: String,
    pub tenant_id: Option<String>,
    /// Provider-qualified model this request actually ran on (the router's final pick).
    pub anchor_model: String,
    /// The session's never-switch model for this episode — preserved across the refresh.
    pub default_model: String,
    /// The binding's model lane — preserved across the refresh.
    pub requested_model: String,
    pub route_name: Option<String>,
    pub prefix_hash: Option<u64>,
    /// Cumulative never-switch baseline from the decision — preserved across the refresh.
    pub baseline_usd: f64,
    /// Cumulative switch spend from the decision — preserved across the refresh.
    pub switch_spend_usd: f64,
    /// Cumulative switch count from the routing decision — preserved across the refresh.
    pub switches: u32,
    /// Per-model route history from the decision — preserved across the refresh, with
    /// the anchor's entry refined to the real prompt-token count.
    pub history: Vec<RouteVisit>,
    /// Cumulative actual conversation cost (USD) through prior turns. This turn's real
    /// cost is added on top once usage is known.
    pub session_cost_usd: f64,
    /// Catalog rates for the dispatched model, resolved request-side (the response path
    /// is synchronous). `None` when no cost source is configured → no cost is computed.
    pub cost_rates: Option<ModelRates>,
    /// Cached-read discount used to price cached input when the feed omits a cached rate.
    pub cache_read_discount: f64,
    /// Context-size count to fall back to when the response carries no usage block.
    pub context_tokens: u64,
    /// Canonical baseline request-side token count (`gpt-4o` BPE) for measuring
    /// cross-model tokenizer variance against real provider `prompt_tokens`.
    pub baseline_tokens: u64,
    /// GC bound to store the refreshed binding with.
    pub gc_ttl: Duration,
}

/// A processor that tracks streaming metrics
pub struct ObservableStreamProcessor {
    service_name: String,
    operation_name: String,
    total_bytes: usize,
    chunk_count: usize,
    start_time: Instant,
    time_to_first_token: Option<u128>,
    messages: Option<Vec<Message>>,
    /// Accumulated response bytes used only for best-effort usage extraction
    /// on `on_complete`. Capped at `USAGE_BUFFER_MAX`; excess chunks are dropped
    /// from the buffer (they still pass through to the client).
    response_buffer: Vec<u8>,
    llm_metrics: Option<LlmMetricsCtx>,
    session_update: Option<SessionUpdateCtx>,
    metrics_recorded: bool,
}

impl ObservableStreamProcessor {
    /// Create a new passthrough processor
    ///
    /// # Arguments
    /// * `service_name` - The service name for this span (e.g., "plano(llm)")
    ///   This will be set as the `service.name.override` attribute on the current span,
    ///   allowing the ServiceNameOverrideExporter to route spans to different services.
    /// * `operation_name` - The current span operation name (e.g., "POST /v1/chat/completions gpt-4")
    ///   Used to append the flag marker when concerning signals are detected.
    /// * `start_time` - When the request started (for duration calculation)
    /// * `messages` - Optional conversation messages for signal analysis
    pub fn new(
        service_name: impl Into<String>,
        operation_name: impl Into<String>,
        start_time: Instant,
        messages: Option<Vec<Message>>,
    ) -> Self {
        let service_name = service_name.into();

        // Set the service name override on the current span for OpenTelemetry export
        // This allows the ServiceNameOverrideExporter to route this span to the correct service
        set_service_name(&service_name);

        Self {
            service_name,
            operation_name: operation_name.into(),
            total_bytes: 0,
            chunk_count: 0,
            start_time,
            time_to_first_token: None,
            messages,
            response_buffer: Vec::new(),
            llm_metrics: None,
            session_update: None,
            metrics_recorded: false,
        }
    }

    /// Attach LLM upstream metric context so the processor emits
    /// `brightstaff_llm_*` metrics on first-byte / complete / error.
    pub fn with_llm_metrics(mut self, ctx: LlmMetricsCtx) -> Self {
        self.llm_metrics = Some(ctx);
        self
    }

    /// Attach session-update context so the processor refreshes `last_used` and the
    /// context-size estimate from the real response once usage is known.
    pub fn with_session_update(mut self, ctx: SessionUpdateCtx) -> Self {
        self.session_update = Some(ctx);
        self
    }

    /// Refresh the session binding from the response so warmth (`last_used`) and the
    /// context-size estimate (`cached_tokens`) reflect the completed turn.
    fn handle_session_update(&mut self, usage: &ExtractedUsage) {
        let Some(update) = self.session_update.take() else {
            return;
        };
        let SessionUpdateCtx {
            orchestrator,
            session_id,
            tenant_id,
            anchor_model,
            default_model,
            requested_model,
            route_name,
            prefix_hash,
            baseline_usd,
            switch_spend_usd,
            switches,
            mut history,
            session_cost_usd,
            cost_rates,
            cache_read_discount,
            context_tokens,
            baseline_tokens,
            gc_ttl,
        } = update;

        // Prefer the real prompt-token count (the tokens a future switch would re-read)
        // over the request-side estimate; fall back to the estimate when absent.
        let observed_prompt = usage.prompt_tokens.filter(|&p| p > 0).map(|p| p as u64);
        let cached_tokens = observed_prompt.unwrap_or(context_tokens);

        if let Some(prompt_tokens) = observed_prompt {
            if let Some(ratio) = orchestrator.record_tokenizer_observation(
                &anchor_model,
                baseline_tokens,
                prompt_tokens,
            ) {
                let (provider, _) = bs_metrics::split_provider_model(&anchor_model);
                bs_metrics::record_tokenizer_scale_ratio(provider, &anchor_model, ratio);
                let span = tracing::Span::current();
                let otel_span = span.context();
                otel_span
                    .span()
                    .set_attribute(KeyValue::new(plano::TOKENIZER_SCALE_RATIO, ratio));
            }
        }

        // Refine the anchor's route-history entry with the real context size, so a later
        // return to this model prices its warm portion off actual usage.
        record_route_visit(
            &mut history,
            &anchor_model,
            SystemTime::now(),
            cached_tokens,
        );

        // Price this turn from the catalog rates and roll it into the conversation
        // total. Emit per-request cost on the (llm) span and carry the running total
        // into the binding so the next turn's routing span can surface it.
        let session_cost_usd = if let Some(rates) = cost_rates {
            let (input_cost, output_cost) = rates.request_cost_usd(
                usage.prompt_tokens.unwrap_or(0).max(0) as u64,
                usage.cached_input_tokens.unwrap_or(0).max(0) as u64,
                usage.cache_creation_tokens.unwrap_or(0).max(0) as u64,
                usage.completion_tokens.unwrap_or(0).max(0) as u64,
                usage.prompt_includes_cached,
                cache_read_discount,
            );
            let span = tracing::Span::current();
            let otel_span = span.context();
            let otel_span = otel_span.span();
            otel_span.set_attribute(KeyValue::new(llm::INPUT_COST_IN_USD, input_cost));
            otel_span.set_attribute(KeyValue::new(llm::OUTPUT_COST_IN_USD, output_cost));
            otel_span.set_attribute(KeyValue::new(
                llm::TOTAL_COST_IN_USD,
                input_cost + output_cost,
            ));
            session_cost_usd + input_cost + output_cost
        } else {
            session_cost_usd
        };

        bs_metrics::record_session_binding_event(metric_labels::BINDING_EVENT_REFRESH);
        let binding = SessionBinding {
            anchor_model,
            default_model,
            requested_model,
            route_name,
            prefix_hash,
            last_used: SystemTime::now(),
            cached_tokens,
            baseline_usd,
            switch_spend_usd,
            switches,
            session_cost_usd,
            history,
        };
        // Fire-and-forget: binding bookkeeping must not delay stream completion.
        tokio::spawn(async move {
            orchestrator
                .store_binding(&session_id, tenant_id.as_deref(), binding, Some(gc_ttl))
                .await;
        });
    }
}

impl StreamProcessor for ObservableStreamProcessor {
    fn process_chunk(&mut self, chunk: Bytes) -> Result<Option<Bytes>, String> {
        self.total_bytes += chunk.len();
        self.chunk_count += 1;
        // Accumulate for best-effort usage extraction; drop further chunks once
        // the cap is reached so we don't retain huge response bodies in memory.
        if self.response_buffer.len() < USAGE_BUFFER_MAX {
            let remaining = USAGE_BUFFER_MAX - self.response_buffer.len();
            let take = chunk.len().min(remaining);
            self.response_buffer.extend_from_slice(&chunk[..take]);
        }
        Ok(Some(chunk))
    }

    fn on_first_bytes(&mut self) {
        // Record time to first token (only for streaming)
        if self.time_to_first_token.is_none() {
            let elapsed = self.start_time.elapsed();
            self.time_to_first_token = Some(elapsed.as_millis());
            if let Some(ref ctx) = self.llm_metrics {
                bs_metrics::record_llm_ttft(&ctx.provider, &ctx.model, elapsed);
            }
        }
    }

    fn on_complete(&mut self) {
        // Record time-to-first-token as an OTel span attribute + event (streaming only)
        if let Some(ttft) = self.time_to_first_token {
            let span = tracing::Span::current();
            let otel_context = span.context();
            let otel_span = otel_context.span();
            otel_span.set_attribute(KeyValue::new(llm::TIME_TO_FIRST_TOKEN_MS, ttft as i64));
            otel_span.add_event(
                llm::TIME_TO_FIRST_TOKEN_MS,
                vec![KeyValue::new(llm::TIME_TO_FIRST_TOKEN_MS, ttft as i64)],
            );
        }

        // Record total duration on the span for the observability console.
        let duration_ms = self.start_time.elapsed().as_millis() as i64;
        {
            let span = tracing::Span::current();
            let otel_context = span.context();
            let otel_span = otel_context.span();
            otel_span.set_attribute(KeyValue::new(llm::DURATION_MS, duration_ms));
            otel_span.set_attribute(KeyValue::new(llm::RESPONSE_BYTES, self.total_bytes as i64));
        }

        // Best-effort usage extraction + emission (works for both streaming
        // SSE and non-streaming JSON responses that include a `usage` object).
        let usage = extract_usage_from_bytes(&self.response_buffer);
        if !usage.is_empty() {
            let span = tracing::Span::current();
            let otel_context = span.context();
            let otel_span = otel_context.span();
            if let Some(v) = usage.prompt_tokens {
                otel_span.set_attribute(KeyValue::new(llm::PROMPT_TOKENS, v));
            }
            if let Some(v) = usage.completion_tokens {
                otel_span.set_attribute(KeyValue::new(llm::COMPLETION_TOKENS, v));
            }
            if let Some(v) = usage.total_tokens {
                otel_span.set_attribute(KeyValue::new(llm::TOTAL_TOKENS, v));
            }
            if let Some(v) = usage.cached_input_tokens {
                otel_span.set_attribute(KeyValue::new(llm::CACHED_INPUT_TOKENS, v));
            }
            if let Some(v) = usage.cache_creation_tokens {
                otel_span.set_attribute(KeyValue::new(llm::CACHE_CREATION_TOKENS, v));
            }
            if let Some(v) = usage.reasoning_tokens {
                otel_span.set_attribute(KeyValue::new(llm::REASONING_TOKENS, v));
            }
            // Override `llm.model` with the model the upstream actually ran
            // (e.g. `openai-gpt-5.4` resolved from `router:software-engineering`).
            // Cost lookup keys off the real model, not the alias.
            if let Some(resolved) = usage.resolved_model.clone() {
                otel_span.set_attribute(KeyValue::new(llm::MODEL_NAME, resolved));
            }
        }

        // Emit LLM upstream prometheus metrics (duration + tokens) if wired.
        // The upstream responded (we have a status), so status_class alone
        // carries the non-2xx signal — error_class stays "none".
        if let Some(ref ctx) = self.llm_metrics {
            bs_metrics::record_llm_upstream(
                &ctx.provider,
                &ctx.model,
                ctx.upstream_status,
                metric_labels::LLM_ERR_NONE,
                self.start_time.elapsed(),
            );
            if let Some(v) = usage.prompt_tokens {
                bs_metrics::record_llm_tokens(
                    &ctx.provider,
                    &ctx.model,
                    metric_labels::TOKEN_KIND_PROMPT,
                    v.max(0) as u64,
                );
            }
            if let Some(v) = usage.completion_tokens {
                bs_metrics::record_llm_tokens(
                    &ctx.provider,
                    &ctx.model,
                    metric_labels::TOKEN_KIND_COMPLETION,
                    v.max(0) as u64,
                );
            }
            // Prompt-cache token counters + hit/miss baseline (cache-blindness is
            // invisible without these: a reroute that burns a warm cache shows up
            // here as a miss with zero cache_read tokens).
            if let Some(v) = usage.cached_input_tokens {
                bs_metrics::record_llm_tokens(
                    &ctx.provider,
                    &ctx.model,
                    metric_labels::TOKEN_KIND_CACHE_READ,
                    v.max(0) as u64,
                );
            }
            if let Some(v) = usage.cache_creation_tokens {
                bs_metrics::record_llm_tokens(
                    &ctx.provider,
                    &ctx.model,
                    metric_labels::TOKEN_KIND_CACHE_WRITE,
                    v.max(0) as u64,
                );
            }
            if usage.prompt_tokens.is_some() {
                let cache_active = usage.cached_input_tokens.unwrap_or(0) > 0
                    || usage.cache_creation_tokens.unwrap_or(0) > 0;
                bs_metrics::record_prompt_cache_outcome(
                    &ctx.provider,
                    &ctx.model,
                    if cache_active {
                        metric_labels::PROMPT_CACHE_HIT
                    } else {
                        metric_labels::PROMPT_CACHE_MISS
                    },
                );
            }
            if usage.prompt_tokens.is_none() && usage.completion_tokens.is_none() {
                bs_metrics::record_llm_tokens_usage_missing(&ctx.provider, &ctx.model);
            }
            self.metrics_recorded = true;
        }

        // Session-binding refresh: update `last_used` + the context-size estimate from
        // the completed turn (the routing decision itself was made request-side).
        self.handle_session_update(&usage);
        // Release the buffered bytes early; nothing downstream needs them.
        self.response_buffer.clear();
        self.response_buffer.shrink_to_fit();

        // Analyze signals if messages are available and record as span
        // attributes + per-signal events using the layered signal taxonomy.
        if let Some(ref messages) = self.messages {
            let analyzer = SignalAnalyzer::default();
            let report = analyzer.analyze_openai(messages);

            let span = tracing::Span::current();
            let otel_context = span.context();
            let otel_span = otel_context.span();

            let should_flag = emit_signals_to_span(&otel_span, &report);
            if should_flag {
                otel_span.update_name(format!("{} {}", self.operation_name, FLAG_MARKER));
            }
        }

        info!(
            service = %self.service_name,
            total_bytes = self.total_bytes,
            chunk_count = self.chunk_count,
            duration_ms = self.start_time.elapsed().as_millis(),
            time_to_first_token_ms = ?self.time_to_first_token,
            "streaming completed"
        );
    }

    fn on_error(&mut self, error_msg: &str) {
        warn!(
            service = %self.service_name,
            error = error_msg,
            duration_ms = self.start_time.elapsed().as_millis(),
            "stream error"
        );
        if let Some(ref ctx) = self.llm_metrics {
            if !self.metrics_recorded {
                bs_metrics::record_llm_upstream(
                    &ctx.provider,
                    &ctx.model,
                    ctx.upstream_status,
                    metric_labels::LLM_ERR_STREAM,
                    self.start_time.elapsed(),
                );
                self.metrics_recorded = true;
            }
        }
    }
}

/// Result of creating a streaming response
pub struct StreamingResponse {
    pub body: BoxBody<Bytes, hyper::Error>,
    pub processor_handle: tokio::task::JoinHandle<()>,
}

pub fn create_streaming_response<S, P>(mut byte_stream: S, mut processor: P) -> StreamingResponse
where
    S: StreamExt<Item = Result<Bytes, reqwest::Error>> + Send + Unpin + 'static,
    P: StreamProcessor,
{
    let (tx, rx) = mpsc::channel::<Bytes>(STREAM_BUFFER_SIZE);

    // Capture the current span so the spawned task inherits the request context
    let current_span = tracing::Span::current();

    // Spawn a task to process and forward chunks
    let processor_handle = tokio::spawn(
        async move {
            let mut is_first_chunk = true;

            while let Some(item) = byte_stream.next().await {
                let chunk = match item {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        let err_msg = format!("Error receiving chunk: {:?}", err);
                        warn!(error = %err_msg, "stream error");
                        processor.on_error(&err_msg);
                        break;
                    }
                };

                // Call on_first_bytes for the first chunk
                if is_first_chunk {
                    processor.on_first_bytes();
                    is_first_chunk = false;
                }

                // Process the chunk
                match processor.process_chunk(chunk) {
                    Ok(Some(processed_chunk)) => {
                        if tx.send(processed_chunk).await.is_err() {
                            warn!("receiver dropped");
                            break;
                        }
                    }
                    Ok(None) => {
                        // Skip this chunk
                        continue;
                    }
                    Err(err) => {
                        warn!("processor error: {}", err);
                        processor.on_error(&err);
                        break;
                    }
                }
            }

            processor.on_complete();
        }
        .instrument(current_span),
    );

    // Convert channel receiver to HTTP stream
    let stream = ReceiverStream::new(rx).map(|chunk| Ok::<_, hyper::Error>(Frame::data(chunk)));
    let stream_body = BoxBody::new(StreamBody::new(stream));

    StreamingResponse {
        body: stream_body,
        processor_handle,
    }
}

/// Why a model-listener output filter chain refused a chunk. Every variant fails closed: the
/// chunk that was refused, and everything after it, never reaches the client.
///
/// `Display` leaves out the filter's body and the error detail, which can contain the model
/// output being filtered; they are only in the fields (and `Debug`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutputFilterFailure {
    /// A filter answered 4xx: a deliberate policy denial.
    #[error("output filter '{agent}' denied the response (HTTP {status})")]
    Denied {
        agent: String,
        status: u16,
        body: String,
    },
    /// Anything else: 5xx, transport error or timeout, unknown agent, parse error.
    #[error("output filter chain failed")]
    Failed { error: String },
}

impl From<PipelineError> for OutputFilterFailure {
    fn from(err: PipelineError) -> Self {
        match err {
            PipelineError::ClientError {
                agent,
                status,
                body,
            } => Self::Denied {
                agent,
                status,
                body,
            },
            other => Self::Failed {
                error: other.to_string(),
            },
        }
    }
}

/// Why a response with output filters was answered with an HTTP error instead of being sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutputRefusal {
    /// The output filter chain refused it.
    #[error(transparent)]
    Filter(#[from] OutputFilterFailure),
    /// The upstream response broke off before any of it could be sent. Its partial body is
    /// neither filtered nor sent.
    #[error("upstream response ended before it was complete")]
    UpstreamIncomplete,
}

impl OutputFilterFailure {
    fn outcome_label(&self) -> &'static str {
        match self {
            Self::Denied { .. } => metric_labels::OUTPUT_FILTER_DENIED,
            Self::Failed { .. } => metric_labels::OUTPUT_FILTER_ERROR,
        }
    }
}

/// How to tell a client that is already receiving a response that it was cut off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalErrorFormat {
    /// Not an SSE body. There is nowhere to put an in-band marker, so the body just ends.
    Plain,
    /// `data: {"error":{...}}`, the error shape of an OpenAI Chat Completions stream. The OpenAI
    /// SDKs raise on an `error` key.
    OpenAiChatSse,
    /// `event: error` with a Responses-API `error` event (`type`, `code`, `message`) that also
    /// carries an `error` object, so both `type`-keyed clients and the OpenAI SDKs see an error.
    OpenAiResponsesSse,
    /// `event: error` followed by `data: {"type":"error","error":{...}}`. The Anthropic SDKs raise
    /// on this. They skip unnamed events, so the OpenAI shape would be ignored.
    AnthropicSse,
}

impl TerminalErrorFormat {
    /// Picks the format from the client API (`request_path`). The body counts as SSE when the
    /// upstream says `text/event-stream` or when a streaming request got a 2xx: translated
    /// streams (e.g. Bedrock ConverseStream) reach brightstaff as SSE but keep the provider's
    /// `Content-Type`.
    pub fn for_response(
        content_type: Option<&str>,
        is_streaming_success: bool,
        request_path: &str,
    ) -> Self {
        let is_sse = is_streaming_success
            || content_type.is_some_and(|ct| {
                ct.trim_start()
                    .to_ascii_lowercase()
                    .starts_with("text/event-stream")
            });
        if !is_sse {
            return Self::Plain;
        }
        match SupportedAPIsFromClient::from_endpoint(request_path) {
            Some(SupportedAPIsFromClient::AnthropicMessagesAPI(_)) => Self::AnthropicSse,
            Some(SupportedAPIsFromClient::OpenAIResponsesAPI(_)) => Self::OpenAiResponsesSse,
            _ => Self::OpenAiChatSse,
        }
    }
}

const OUTPUT_FILTER_FAILED_MESSAGE: &str = "output filter chain failed; response terminated";
pub(crate) const OUTPUT_FILTER_DENIED_MESSAGE: &str =
    "output filter denied the response; response terminated";

/// Builds the SSE event that ends a stream an output filter refused mid-way. Returns `None` for
/// plain bodies. Neither the filter's response body nor the error detail is included: both can
/// contain the model output that was being filtered (a 4xx from a filter framework often echoes
/// its input).
///
/// Filters see whole events (see [`SseEventBoundary`]), so what was forwarded before normally
/// ends on an event boundary; the leading blank line guards a filter output that does not.
fn terminal_error_event(
    format: TerminalErrorFormat,
    failure: &OutputFilterFailure,
) -> Option<Bytes> {
    // Anthropic clients and agent loops treat `api_error` as a transient server fault and may
    // retry; a denial is not one.
    let (message, code, anthropic_type) = match failure {
        OutputFilterFailure::Denied { .. } => (
            OUTPUT_FILTER_DENIED_MESSAGE,
            "output_filter_denied",
            "permission_error",
        ),
        OutputFilterFailure::Failed { .. } => (
            OUTPUT_FILTER_FAILED_MESSAGE,
            "output_filter_failed",
            "api_error",
        ),
    };
    let error = serde_json::json!({
        "message": message,
        "type": "output_filter_error",
        "code": code,
    });
    let event = match format {
        TerminalErrorFormat::Plain => return None,
        TerminalErrorFormat::OpenAiChatSse => {
            format!("\n\ndata: {}\n\n", serde_json::json!({ "error": error }))
        }
        TerminalErrorFormat::OpenAiResponsesSse => format!(
            "\n\nevent: error\ndata: {}\n\n",
            serde_json::json!({
                "type": "error",
                "code": code,
                "message": message,
                "param": null,
                "error": error,
            })
        ),
        TerminalErrorFormat::AnthropicSse => format!(
            "\n\nevent: error\ndata: {}\n\n",
            serde_json::json!({
                "type": "error",
                "error": {"type": anthropic_type, "message": message}
            })
        ),
    };
    Some(Bytes::from(event))
}

fn record_output_filter_failure(failure: &OutputFilterFailure, phase: &'static str) {
    let outcome = failure.outcome_label();
    // Filter bodies and error strings can contain the model output being filtered, so they stay
    // at debug level.
    match failure {
        OutputFilterFailure::Denied {
            agent,
            status,
            body,
        } => {
            warn!(
                agent = %agent,
                status = %status,
                outcome,
                phase,
                "output filter denied the response; unfiltered bytes withheld"
            );
            debug!(agent = %agent, body = %body, "output filter denial body");
        }
        OutputFilterFailure::Failed { error: err } => {
            error!(
                outcome,
                phase, "output filter chain failed; unfiltered bytes withheld"
            );
            debug!(error = %err, "output filter chain failure detail");
        }
    }
    bs_metrics::record_output_filter_failure(outcome, phase);
    let span = tracing::Span::current();
    let otel_context = span.context();
    let otel_span = otel_context.span();
    otel_span.set_attribute(KeyValue::new(plano::OUTPUT_FILTER_OUTCOME, outcome));
    otel_span.set_attribute(KeyValue::new(plano::OUTPUT_FILTER_PHASE, phase));
    otel_span.set_status(opentelemetry::trace::Status::error(
        "output filter refused the response",
    ));
}

/// Cap on a plain (non-SSE) response, or an unfinished SSE event, held for output filtering. A
/// larger one is withheld rather than forwarded.
const MAX_HELD_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Splits an SSE body on event boundaries, so output filters see only complete events. As long
/// as filters return complete events too, what reaches the client ends on an event boundary and
/// a terminal error event is parsed on its own instead of being glued to half an event.
struct SseEventBoundary {
    tail: Vec<u8>,
    max_tail: usize,
}

impl Default for SseEventBoundary {
    fn default() -> Self {
        Self {
            tail: Vec::new(),
            max_tail: MAX_HELD_OUTPUT_BYTES,
        }
    }
}

impl SseEventBoundary {
    /// Adds `chunk` and returns everything up to and including the last complete event. Errors
    /// once the complete events or the unfinished tail exceed the cap ([`MAX_HELD_OUTPUT_BYTES`]),
    /// so the tail [`finish`](Self::finish) returns is always within it.
    fn push(&mut self, chunk: Bytes) -> Result<Option<Bytes>, OutputFilterFailure> {
        let ready = if self.tail.is_empty() {
            match last_event_end(&chunk, 0) {
                Some(end) if end == chunk.len() => Some(chunk),
                Some(end) => {
                    self.tail.extend_from_slice(&chunk[end..]);
                    Some(chunk.slice(..end))
                }
                None => {
                    self.tail.extend_from_slice(&chunk);
                    None
                }
            }
        } else {
            // The held tail has no blank line, so only the new bytes (and the two before them,
            // which can start a `\n\r\n`) need scanning.
            let scan_from = self.tail.len().saturating_sub(2);
            self.tail.extend_from_slice(&chunk);
            last_event_end(&self.tail, scan_from).map(|end| {
                let rest = self.tail.split_off(end);
                Bytes::from(std::mem::replace(&mut self.tail, rest))
            })
        };
        let largest = ready.as_ref().map_or(0, Bytes::len).max(self.tail.len());
        if largest > self.max_tail {
            return Err(OutputFilterFailure::Failed {
                error: format!(
                    "SSE event exceeds {} bytes held for output filtering",
                    self.max_tail
                ),
            });
        }
        Ok(ready)
    }

    /// The held tail, sent when the stream ends cleanly.
    fn finish(self) -> Option<Bytes> {
        (!self.tail.is_empty()).then(|| Bytes::from(self.tail))
    }
}

/// The index just past the last blank line (`\n\n`, `\n\r\n`) in `buf[from..]`.
fn last_event_end(buf: &[u8], from: usize) -> Option<usize> {
    (from.max(1)..buf.len())
        .rev()
        .find(|&i| {
            buf[i] == b'\n'
                && (buf[i - 1] == b'\n' || (i >= 2 && buf[i - 1] == b'\r' && buf[i - 2] == b'\n'))
        })
        .map(|i| i + 1)
}

/// Outcome of filtering and forwarding one piece of the response.
enum Step {
    Continue,
    /// The client is gone or the inner processor failed; send nothing more.
    Stop,
    Refused(OutputFilterFailure),
}

/// The output-filter side of the response task: runs the filter chain on a piece of the
/// response and sends what it approves, committing the response head with the first byte sent.
struct FilterStage {
    pipeline: PipelineProcessor,
    chain: AgentFilterChain,
    output_chain: ResolvedFilterChain,
    request_headers: HeaderMap,
    request_path: String,
    /// `Some` until the response head has been decided.
    head_tx: Option<oneshot::Sender<Result<(), OutputRefusal>>>,
    tx: mpsc::Sender<Bytes>,
}

impl FilterStage {
    async fn forward<P: StreamProcessor>(&mut self, raw: &[u8], inner: &mut P) -> Step {
        let approved = match self
            .pipeline
            .process_raw_filter_chain(
                raw,
                &self.chain,
                &self.output_chain.agents,
                &self.request_headers,
                &self.request_path,
            )
            .await
        {
            Ok(approved) => approved,
            Err(err) => return Step::Refused(err.into()),
        };
        // The filter dropped this piece: nothing reaches the client, so nothing is counted.
        if approved.is_empty() {
            return Step::Continue;
        }
        let out = match inner.process_chunk(approved) {
            // The inner processor withheld it: nothing to send, so the head stays undecided.
            Ok(Some(out)) if !out.is_empty() => out,
            Ok(_) => return Step::Continue,
            Err(err) => {
                warn!("processor error: {}", err);
                inner.on_error(&err);
                return Step::Stop;
            }
        };
        self.decide_head(Ok(()));
        if self.tx.send(out).await.is_err() {
            warn!("receiver dropped");
            return Step::Stop;
        }
        Step::Continue
    }

    /// Resolves the response head if it is still undecided. Returns whether it was.
    fn decide_head(&mut self, decision: Result<(), OutputRefusal>) -> bool {
        match self.head_tx.take() {
            Some(head) => {
                let _ = head.send(decision);
                true
            }
            None => false,
        }
    }
}

/// Streams the upstream response through the model listener's output filter chain, failing
/// closed. Bytes the filter chain did not approve are never forwarded.
///
/// Filters see whole units regardless of how the response was split on the wire: the whole
/// body of a plain (non-SSE) response, and one or more complete events of an SSE response.
///
/// The returned future resolves once the response head can be decided, so a refusal before
/// anything was sent becomes a real HTTP error (`Err`) instead of an already-committed `200`:
/// - Plain responses: after the whole body is approved. Any refusal is an `Err`, and so is an
///   upstream that breaks off mid-body ([`OutputRefusal::UpstreamIncomplete`]).
/// - SSE responses: when the first complete event is approved and sent. A later refusal stops
///   reading upstream, ends the stream with an error event (see [`TerminalErrorFormat`]) and
///   closes it.
pub async fn create_streaming_response_with_output_filter<S, P>(
    mut byte_stream: S,
    mut inner_processor: P,
    output_chain: ResolvedFilterChain,
    request_headers: HeaderMap,
    request_path: String,
    error_format: TerminalErrorFormat,
) -> Result<StreamingResponse, OutputRefusal>
where
    S: StreamExt<Item = Result<Bytes, reqwest::Error>> + Send + Unpin + 'static,
    P: StreamProcessor,
{
    let (tx, rx) = mpsc::channel::<Bytes>(STREAM_BUFFER_SIZE);
    let (head_tx, head_rx) = oneshot::channel::<Result<(), OutputRefusal>>();
    let current_span = tracing::Span::current();

    let processor_handle = tokio::spawn(
        async move {
            let mut stage = FilterStage {
                pipeline: PipelineProcessor::default(),
                chain: output_chain.to_agent_filter_chain("output_filter"),
                output_chain,
                request_headers,
                request_path,
                head_tx: Some(head_tx),
                tx,
            };
            let is_plain = error_format == TerminalErrorFormat::Plain;
            // Plain: the whole body. SSE: the unfinished last event.
            let mut held: Vec<u8> = Vec::new();
            let mut sse = SseEventBoundary::default();
            let mut failure: Option<OutputFilterFailure> = None;
            let mut stopped = false;
            let mut upstream_failed = false;
            let mut is_first_chunk = true;

            loop {
                // Bytes may be held without being sent, so watch for a gone client directly,
                // also while the upstream is idle.
                let item = tokio::select! {
                    biased;
                    _ = stage.tx.closed() => {
                        warn!("receiver dropped");
                        stopped = true;
                        break;
                    }
                    item = byte_stream.next() => item,
                };
                let chunk = match item {
                    None => break,
                    Some(Ok(chunk)) => chunk,
                    Some(Err(err)) => {
                        let err_msg = format!("Error receiving chunk: {:?}", err);
                        warn!(error = %err_msg, "stream error");
                        inner_processor.on_error(&err_msg);
                        upstream_failed = true;
                        break;
                    }
                };

                if is_first_chunk {
                    inner_processor.on_first_bytes();
                    is_first_chunk = false;
                }

                if is_plain {
                    if held.len() + chunk.len() > MAX_HELD_OUTPUT_BYTES {
                        failure = Some(OutputFilterFailure::Failed {
                            error: format!(
                                "response exceeds {MAX_HELD_OUTPUT_BYTES} bytes held for output filtering"
                            ),
                        });
                        break;
                    }
                    held.extend_from_slice(&chunk);
                    continue;
                }

                let events = match sse.push(chunk) {
                    Ok(Some(events)) => events,
                    Ok(None) => continue,
                    Err(too_large) => {
                        failure = Some(too_large);
                        break;
                    }
                };
                match stage.forward(&events, &mut inner_processor).await {
                    Step::Continue => {}
                    Step::Stop => {
                        stopped = true;
                        break;
                    }
                    Step::Refused(refused) => {
                        failure = Some(refused);
                        break;
                    }
                }
            }

            // Stop reading upstream first, so a refused response cancels the provider request
            // instead of holding it open while the client is told.
            drop(byte_stream);

            // What is left on a clean end: the whole plain body, or an SSE stream's last event.
            // After an upstream error it is incomplete, so it is neither filtered nor sent.
            if failure.is_none() && !stopped && !upstream_failed {
                let rest = if is_plain {
                    held
                } else {
                    sse.finish().map(|b| b.to_vec()).unwrap_or_default()
                };
                if !rest.is_empty() {
                    if let Step::Refused(refused) =
                        stage.forward(&rest, &mut inner_processor).await
                    {
                        failure = Some(refused);
                    }
                }
            }

            match failure {
                Some(failure) if stage.head_tx.is_some() => {
                    record_output_filter_failure(
                        &failure,
                        metric_labels::OUTPUT_FILTER_PHASE_BEFORE_BODY,
                    );
                    stage.decide_head(Err(failure.into()));
                }
                Some(failure) => {
                    record_output_filter_failure(
                        &failure,
                        metric_labels::OUTPUT_FILTER_PHASE_MID_STREAM,
                    );
                    // Straight to the client: usage and state processors must not see
                    // synthetic bytes.
                    if let Some(event) = terminal_error_event(error_format, &failure) {
                        let _ = stage.tx.send(event).await;
                    }
                }
                None if upstream_failed => {
                    stage.decide_head(Err(OutputRefusal::UpstreamIncomplete));
                }
                None => {
                    stage.decide_head(Ok(()));
                }
            }
            inner_processor.on_complete();
            debug!("output filter streaming completed");
        }
        .instrument(current_span),
    );

    let stream = ReceiverStream::new(rx).map(|chunk| Ok::<_, hyper::Error>(Frame::data(chunk)));
    let stream_body = BoxBody::new(StreamBody::new(stream));

    match head_rx.await {
        Ok(Ok(())) => Ok(StreamingResponse {
            body: stream_body,
            processor_handle,
        }),
        Ok(Err(refusal)) => Err(refusal),
        Err(_) => {
            let failure = OutputFilterFailure::Failed {
                error: "output filter task ended before deciding the response head".to_string(),
            };
            record_output_filter_failure(&failure, metric_labels::OUTPUT_FILTER_PHASE_BEFORE_BODY);
            Err(failure.into())
        }
    }
}

/// Truncates a message to the specified maximum length, adding "..." if truncated.
pub fn truncate_message(message: &str, max_length: usize) -> String {
    if message.chars().count() > max_length {
        let truncated: String = message.chars().take(max_length).collect();
        format!("{}...", truncated)
    } else {
        message.to_string()
    }
}

#[cfg(test)]
mod usage_extraction_tests {
    use super::*;

    #[test]
    fn non_streaming_openai_with_cached() {
        let body = br#"{"id":"x","model":"gpt-4o","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34,"total_tokens":46,"prompt_tokens_details":{"cached_tokens":5}}}"#;
        let u = extract_usage_from_bytes(body);
        assert_eq!(u.prompt_tokens, Some(12));
        assert_eq!(u.completion_tokens, Some(34));
        assert_eq!(u.total_tokens, Some(46));
        assert_eq!(u.cached_input_tokens, Some(5));
        assert_eq!(u.reasoning_tokens, None);
        // OpenAI folds cached tokens into `prompt_tokens`.
        assert!(u.prompt_includes_cached);
    }

    #[test]
    fn non_streaming_anthropic_with_cache_creation() {
        let body = br#"{"id":"x","model":"claude","usage":{"input_tokens":100,"output_tokens":50,"cache_creation_input_tokens":20,"cache_read_input_tokens":30}}"#;
        let u = extract_usage_from_bytes(body);
        assert_eq!(u.prompt_tokens, Some(100));
        assert_eq!(u.completion_tokens, Some(50));
        assert_eq!(u.total_tokens, Some(150));
        assert_eq!(u.cached_input_tokens, Some(30));
        assert_eq!(u.cache_creation_tokens, Some(20));
        // Anthropic reports uncached `input_tokens` separately from cached reads.
        assert!(!u.prompt_includes_cached);
    }

    #[test]
    fn streaming_openai_final_chunk_has_usage() {
        let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}

data: {\"choices\":[{\"delta\":{}, \"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"total_tokens\":10}}

data: [DONE]

";
        let u = extract_usage_from_bytes(sse);
        assert_eq!(u.prompt_tokens, Some(7));
        assert_eq!(u.completion_tokens, Some(3));
        assert_eq!(u.total_tokens, Some(10));
    }

    #[test]
    fn empty_returns_default() {
        assert!(extract_usage_from_bytes(b"").is_empty());
    }

    #[test]
    fn no_usage_in_body_returns_default() {
        assert!(extract_usage_from_bytes(br#"{"ok":true}"#).is_empty());
    }
}

#[cfg(test)]
mod output_filter_tests {
    use super::*;
    use common::configuration::Agent;
    use http_body_util::BodyExt;
    use mockito::Server;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const CHAT_PATH: &str = "/v1/chat/completions";
    const MESSAGES_PATH: &str = "/v1/messages";
    const RESPONSES_PATH: &str = "/v1/responses";

    struct PassThrough;

    impl StreamProcessor for PassThrough {
        fn process_chunk(&mut self, chunk: Bytes) -> Result<Option<Bytes>, String> {
            Ok(Some(chunk))
        }
    }

    /// Records every chunk it is given and whether it saw an error.
    #[derive(Clone, Default)]
    struct Recorder {
        seen: Arc<Mutex<Vec<Bytes>>>,
        errors: Arc<AtomicUsize>,
    }

    impl StreamProcessor for Recorder {
        fn process_chunk(&mut self, chunk: Bytes) -> Result<Option<Bytes>, String> {
            self.seen.lock().unwrap().push(chunk.clone());
            Ok(Some(chunk))
        }
        fn on_error(&mut self, _error: &str) {
            self.errors.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Panics;

    impl StreamProcessor for Panics {
        fn process_chunk(&mut self, _chunk: Bytes) -> Result<Option<Bytes>, String> {
            panic!("inner processor bug");
        }
    }

    fn chain_with(agent_type: Option<&str>, url: String) -> ResolvedFilterChain {
        let agent = Agent {
            id: "output_redactor".to_string(),
            transport: None,
            tool: None,
            url,
            agent_type: agent_type.map(str::to_string),
        };
        ResolvedFilterChain {
            filter_ids: vec![agent.id.clone()],
            agents: HashMap::from([(agent.id.clone(), agent)]),
        }
    }

    /// An upstream that counts how many chunks have been pulled from it.
    fn upstream(
        chunks: &[&'static str],
        pulled: Arc<AtomicUsize>,
    ) -> impl StreamExt<Item = Result<Bytes, reqwest::Error>> + Send + Unpin + 'static {
        let items: Vec<Result<Bytes, reqwest::Error>> = chunks
            .iter()
            .map(|c| Ok(Bytes::from_static(c.as_bytes())))
            .collect();
        tokio_stream::iter(items).map(move |item| {
            pulled.fetch_add(1, Ordering::SeqCst);
            item
        })
    }

    async fn run_with<P: StreamProcessor>(
        processor: P,
        chain: ResolvedFilterChain,
        chunks: &[&'static str],
        request_path: &str,
        format: TerminalErrorFormat,
    ) -> (Result<Bytes, OutputFilterFailure>, usize) {
        let pulled = Arc::new(AtomicUsize::new(0));
        let result = create_streaming_response_with_output_filter(
            upstream(chunks, pulled.clone()),
            processor,
            chain,
            HeaderMap::new(),
            request_path.to_string(),
            format,
        )
        .await;
        let body = match result {
            Ok(response) => {
                let body = response.body.collect().await.unwrap().to_bytes();
                response.processor_handle.await.unwrap();
                Ok(body)
            }
            Err(OutputRefusal::Filter(failure)) => Err(failure),
            Err(OutputRefusal::UpstreamIncomplete) => panic!("unexpected UpstreamIncomplete"),
        };
        (body, pulled.load(Ordering::SeqCst))
    }

    async fn run(
        filter_url: String,
        chunks: &[&'static str],
        request_path: &str,
        format: TerminalErrorFormat,
    ) -> (Result<Bytes, OutputFilterFailure>, usize) {
        run_with(
            PassThrough,
            chain_with(Some("http"), filter_url),
            chunks,
            request_path,
            format,
        )
        .await
    }

    /// Mocks the filter so that `chunk` is answered with `status` and `body`.
    async fn mock_chunk(
        server: &mut mockito::ServerGuard,
        path: &str,
        chunk: &'static str,
        status: usize,
        body: &'static str,
    ) -> mockito::Mock {
        server
            .mock("POST", path)
            .match_body(chunk)
            .with_status(status)
            .with_body(body)
            .create_async()
            .await
    }

    fn closed_port_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        format!("http://127.0.0.1:{port}")
    }

    /// Splits an SSE body into its single terminal event's JSON data, after `prefix`.
    fn terminal_event_json(body: &str, prefix: &str, event_line: &str) -> serde_json::Value {
        let data = body
            .strip_prefix(prefix)
            .and_then(|e| e.strip_prefix("\n\n"))
            .and_then(|e| e.strip_prefix(event_line))
            .and_then(|e| e.strip_prefix("data: "))
            .and_then(|e| e.strip_suffix("\n\n"))
            .unwrap_or_else(|| panic!("expected one terminal event after {prefix:?}: {body:?}"));
        serde_json::from_str(data).unwrap()
    }

    #[tokio::test]
    async fn approved_plain_body_is_filtered_whole() {
        let mut server = Server::new_async().await;
        // One filter call with the whole body, however the upstream split it.
        let whole = mock_chunk(&mut server, CHAT_PATH, "one two", 200, "ONE TWO").await;

        let (body, pulled) = run(
            server.url(),
            &["one ", "two"],
            CHAT_PATH,
            TerminalErrorFormat::Plain,
        )
        .await;

        assert_eq!(body.unwrap(), Bytes::from_static(b"ONE TWO"));
        assert_eq!(pulled, 2);
        whole.assert_async().await;
    }

    #[tokio::test]
    async fn approved_sse_stream_is_filtered_event_by_event() {
        let mut server = Server::new_async().await;
        // The second event arrives split across two chunks; the filter still sees it whole.
        mock_chunk(&mut server, CHAT_PATH, "data: 1\n\n", 200, "data: one\n\n").await;
        mock_chunk(&mut server, CHAT_PATH, "data: 2\n\n", 200, "data: two\n\n").await;

        let (body, _) = run(
            server.url(),
            &["data: 1\n\nda", "ta: 2\n\n"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        assert_eq!(
            body.unwrap(),
            Bytes::from_static(b"data: one\n\ndata: two\n\n")
        );
    }

    #[tokio::test]
    async fn first_event_server_error_rejects_before_body() {
        let mut server = Server::new_async().await;
        mock_chunk(
            &mut server,
            CHAT_PATH,
            "data: SECRET_TOKEN\n\n",
            500,
            "Traceback: SECRET_TOKEN",
        )
        .await;

        let (body, pulled) = run(
            server.url(),
            &[
                "data: SECRET_TOKEN\n\n",
                "data: more\n\n",
                "data: and more\n\n",
            ],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        assert!(matches!(body, Err(OutputFilterFailure::Failed { .. })));
        assert_eq!(
            pulled, 1,
            "upstream must not be read past the refused chunk"
        );
    }

    #[tokio::test]
    async fn first_chunk_denial_rejects_with_filter_status() {
        let mut server = Server::new_async().await;
        mock_chunk(
            &mut server,
            CHAT_PATH,
            "data: SECRET_TOKEN\n\n",
            403,
            "blocked",
        )
        .await;

        let (body, _) = run(
            server.url(),
            &["data: SECRET_TOKEN\n\n"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        assert_eq!(
            body,
            Err(OutputFilterFailure::Denied {
                agent: "output_redactor".to_string(),
                status: 403,
                body: "blocked".to_string(),
            })
        );
    }

    #[tokio::test]
    async fn unreachable_filter_rejects_before_body() {
        let (body, pulled) = run(
            closed_port_url(),
            &["data: SECRET_TOKEN\n\n", "more"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        assert!(matches!(body, Err(OutputFilterFailure::Failed { .. })));
        assert_eq!(pulled, 1);
    }

    #[tokio::test]
    async fn mcp_output_filter_refuses_sse_events() {
        // MCP filters parse their input as JSON, which an SSE event is not. That used to pass the
        // event through unfiltered; it must now refuse the response. The parse fails before any
        // request is made, so the URL is never used.
        let (body, _) = run_with(
            PassThrough,
            chain_with(None, closed_port_url()),
            &["data: {\"SECRET_TOKEN\":1}\n\n"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        match body {
            Err(OutputFilterFailure::Failed { error }) => {
                assert!(error.starts_with("Failed to parse response"), "{error}")
            }
            other => panic!("expected a parse failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn plain_body_refusal_is_an_http_error() {
        let mut server = Server::new_async().await;
        mock_chunk(
            &mut server,
            CHAT_PATH,
            "{\"a\":\"SECRET_TOKEN\"}",
            422,
            "input: SECRET_TOKEN",
        )
        .await;

        let (body, pulled) = run(
            server.url(),
            &["{\"a\":", "\"SECRET_TOKEN\"}"],
            CHAT_PATH,
            TerminalErrorFormat::Plain,
        )
        .await;

        assert!(matches!(
            body,
            Err(OutputFilterFailure::Denied { status: 422, .. })
        ));
        assert_eq!(pulled, 2);
    }

    #[tokio::test]
    async fn mid_stream_denial_ends_openai_chat_stream_with_error_event() {
        let mut server = Server::new_async().await;
        let first = "data: {\"n\":1}\n\n";
        mock_chunk(&mut server, CHAT_PATH, first, 200, first).await;
        mock_chunk(
            &mut server,
            CHAT_PATH,
            "data: SECRET_TOKEN\n\n",
            403,
            "found SECRET_TOKEN",
        )
        .await;

        let (body, pulled) = run(
            server.url(),
            &[first, "data: SECRET_TOKEN\n\n", "data: {\"n\":3}\n\n"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
        let json = terminal_event_json(&body, first, "");
        assert_eq!(json["error"]["message"], OUTPUT_FILTER_DENIED_MESSAGE);
        assert_eq!(json["error"]["type"], "output_filter_error");
        assert_eq!(json["error"]["code"], "output_filter_denied");
        assert!(
            !body.contains("SECRET_TOKEN"),
            "denial body must not be echoed"
        );
        assert!(!body.contains("\"n\":3"));
        assert_eq!(
            pulled, 2,
            "upstream must not be read past the refused chunk"
        );
    }

    #[tokio::test]
    async fn mid_stream_failure_ends_anthropic_stream_with_error_event() {
        let mut server = Server::new_async().await;
        let first = "event: message_start\ndata: {}\n\n";
        mock_chunk(&mut server, MESSAGES_PATH, first, 200, first).await;
        mock_chunk(
            &mut server,
            MESSAGES_PATH,
            "data: SECRET_TOKEN\n\n",
            500,
            "Traceback: SECRET_TOKEN",
        )
        .await;

        let (body, _) = run(
            server.url(),
            &[first, "data: SECRET_TOKEN\n\n"],
            MESSAGES_PATH,
            TerminalErrorFormat::AnthropicSse,
        )
        .await;

        let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
        let json = terminal_event_json(&body, first, "event: error\n");
        assert_eq!(json["type"], "error");
        assert_eq!(json["error"]["type"], "api_error");
        assert_eq!(json["error"]["message"], OUTPUT_FILTER_FAILED_MESSAGE);
        assert!(!body.contains("SECRET_TOKEN"));
    }

    #[tokio::test]
    async fn mid_stream_refusal_of_an_event_split_across_chunks() {
        let mut server = Server::new_async().await;
        mock_chunk(&mut server, CHAT_PATH, "data: 1\n\n", 200, "data: 1\n\n").await;
        // The secret is split across two chunks, but the filter sees the whole event.
        mock_chunk(&mut server, CHAT_PATH, "data: SECRET_TOKEN\n\n", 403, "").await;

        let (body, _) = run(
            server.url(),
            &["data: 1\n\ndata: SECRET_", "TOKEN\n\n"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
        let json = terminal_event_json(&body, "data: 1\n\n", "");
        assert_eq!(json["error"]["code"], "output_filter_denied");
        assert!(!body.contains("SECRET_"));
    }

    #[tokio::test]
    async fn inner_processor_never_sees_refused_or_synthetic_bytes() {
        let mut server = Server::new_async().await;
        let first = "data: {\"n\":1}\n\n";
        mock_chunk(&mut server, CHAT_PATH, first, 200, first).await;
        mock_chunk(&mut server, CHAT_PATH, "data: SECRET_TOKEN\n\n", 403, "").await;
        let recorder = Recorder::default();

        let (body, _) = run_with(
            recorder.clone(),
            chain_with(Some("http"), server.url()),
            &[first, "data: SECRET_TOKEN\n\n"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        assert!(body.unwrap().len() > first.len(), "terminal event was sent");
        assert_eq!(
            *recorder.seen.lock().unwrap(),
            vec![Bytes::from_static(first.as_bytes())]
        );
        assert_eq!(
            recorder.errors.load(Ordering::SeqCst),
            0,
            "a filter refusal is not an upstream stream error"
        );
    }

    #[tokio::test]
    async fn panicking_inner_processor_fails_closed() {
        let mut server = Server::new_async().await;
        mock_chunk(&mut server, CHAT_PATH, "SECRET_TOKEN", 200, "SECRET_TOKEN").await;

        let (body, _) = run_with(
            Panics,
            chain_with(Some("http"), server.url()),
            &["SECRET_TOKEN"],
            CHAT_PATH,
            TerminalErrorFormat::Plain,
        )
        .await;

        assert!(matches!(body, Err(OutputFilterFailure::Failed { .. })));
    }

    type UpstreamItem = Result<Bytes, reqwest::Error>;

    /// An upstream the test feeds by hand; the sender sees `closed()` once the task drops it.
    fn manual_upstream() -> (mpsc::Sender<UpstreamItem>, ReceiverStream<UpstreamItem>) {
        let (tx, rx) = mpsc::channel(4);
        (tx, ReceiverStream::new(rx))
    }

    async fn assert_upstream_released(up: &mpsc::Sender<UpstreamItem>) {
        tokio::time::timeout(std::time::Duration::from_secs(5), up.closed())
            .await
            .expect("the task must stop reading upstream once the client is gone");
    }

    #[tokio::test]
    async fn client_gone_while_plain_body_is_held_releases_upstream() {
        let (up, upstream) = manual_upstream();

        let call = tokio::spawn(create_streaming_response_with_output_filter(
            upstream,
            PassThrough,
            chain_with(Some("http"), closed_port_url()),
            HeaderMap::new(),
            CHAT_PATH.to_string(),
            TerminalErrorFormat::Plain,
        ));
        up.send(Ok(Bytes::from_static(b"part-1"))).await.unwrap();
        // Wait until the task has taken the chunk and is holding it.
        while up.capacity() < up.max_capacity() {
            tokio::task::yield_now().await;
        }
        // The client disconnects while the body is held and the upstream is idle.
        call.abort();
        let _ = call.await;

        assert_upstream_released(&up).await;
    }

    #[tokio::test]
    async fn client_gone_mid_sse_stream_releases_upstream() {
        let mut server = Server::new_async().await;
        mock_chunk(&mut server, CHAT_PATH, "data: 1\n\n", 200, "data: 1\n\n").await;
        let (up, upstream) = manual_upstream();
        up.send(Ok(Bytes::from_static(b"data: 1\n\n")))
            .await
            .unwrap();

        let response = create_streaming_response_with_output_filter(
            upstream,
            PassThrough,
            chain_with(Some("http"), server.url()),
            HeaderMap::new(),
            CHAT_PATH.to_string(),
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await
        .unwrap();
        // The client reads one event and goes away.
        let mut body = response.body;
        let frame = body.frame().await.unwrap().unwrap();
        assert_eq!(
            frame.into_data().unwrap(),
            Bytes::from_static(b"data: 1\n\n")
        );
        drop(body);
        // A partial event is held without being sent, so only the disconnect check notices.
        let _ = up.send(Ok(Bytes::from_static(b"data: par"))).await;

        assert_upstream_released(&up).await;
    }

    #[tokio::test]
    async fn plain_body_over_the_hold_cap_is_refused() {
        let mut server = Server::new_async().await;
        server
            .mock("POST", CHAT_PATH)
            .with_body_from_request(|request| request.body().unwrap().clone())
            .create_async()
            .await;
        let mib = Bytes::from(vec![b'a'; 1024 * 1024]);
        let chunks = MAX_HELD_OUTPUT_BYTES / mib.len() + 1;
        let pulled = Arc::new(AtomicUsize::new(0));
        let counter = pulled.clone();
        let items: Vec<Result<Bytes, reqwest::Error>> =
            (0..chunks + 3).map(|_| Ok(mib.clone())).collect();
        let upstream = tokio_stream::iter(items).map(move |item| {
            counter.fetch_add(1, Ordering::SeqCst);
            item
        });

        let result = create_streaming_response_with_output_filter(
            upstream,
            PassThrough,
            chain_with(Some("http"), server.url()),
            HeaderMap::new(),
            CHAT_PATH.to_string(),
            TerminalErrorFormat::Plain,
        )
        .await;

        assert!(matches!(
            result,
            Err(OutputRefusal::Filter(OutputFilterFailure::Failed { .. }))
        ));
        assert_eq!(pulled.load(Ordering::SeqCst), chunks);
    }

    /// A real `reqwest::Error`, for upstreams that break off.
    async fn upstream_error() -> reqwest::Error {
        reqwest::Client::new()
            .get(closed_port_url())
            .send()
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn plain_upstream_breaking_off_is_an_http_error_without_a_filter_call() {
        let mut server = Server::new_async().await;
        let filter = server
            .mock("POST", CHAT_PATH)
            .expect(0)
            .create_async()
            .await;
        let upstream = tokio_stream::iter(vec![
            Ok(Bytes::from_static(b"{\"a\":\"SECRET_")),
            Err(upstream_error().await),
        ]);

        let result = create_streaming_response_with_output_filter(
            upstream,
            PassThrough,
            chain_with(Some("http"), server.url()),
            HeaderMap::new(),
            CHAT_PATH.to_string(),
            TerminalErrorFormat::Plain,
        )
        .await;

        assert!(matches!(result, Err(OutputRefusal::UpstreamIncomplete)));
        filter.assert_async().await;
    }

    #[tokio::test]
    async fn sse_upstream_breaking_off_drops_the_unfinished_event() {
        let mut server = Server::new_async().await;
        mock_chunk(&mut server, CHAT_PATH, "data: 1\n\n", 200, "data: 1\n\n").await;
        let upstream = tokio_stream::iter(vec![
            Ok(Bytes::from_static(b"data: 1\n\ndata: SECRET_")),
            Err(upstream_error().await),
        ]);

        let response = create_streaming_response_with_output_filter(
            upstream,
            PassThrough,
            chain_with(Some("http"), server.url()),
            HeaderMap::new(),
            CHAT_PATH.to_string(),
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await
        .unwrap();

        let body = response.body.collect().await.unwrap().to_bytes();
        assert_eq!(body, Bytes::from_static(b"data: 1\n\n"));
    }

    #[tokio::test]
    async fn empty_filter_output_does_not_commit_the_head() {
        let mut server = Server::new_async().await;
        // The filter drops the first event, then refuses the second: nothing was sent yet, so
        // the refusal is still an HTTP error.
        mock_chunk(&mut server, CHAT_PATH, "data: 1\n\n", 200, "").await;
        mock_chunk(&mut server, CHAT_PATH, "data: SECRET_TOKEN\n\n", 403, "").await;

        let (body, _) = run(
            server.url(),
            &["data: 1\n\n", "data: SECRET_TOKEN\n\n"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        assert!(matches!(
            body,
            Err(OutputFilterFailure::Denied { status: 403, .. })
        ));
    }

    #[tokio::test]
    async fn empty_upstream_proceeds() {
        let (body, pulled) = run(
            closed_port_url(),
            &[],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        assert_eq!(body.unwrap(), Bytes::new());
        assert_eq!(pulled, 0);
    }

    #[test]
    fn terminal_error_format_selection() {
        use TerminalErrorFormat::*;
        let sse = Some("text/event-stream");
        assert_eq!(
            TerminalErrorFormat::for_response(sse, false, MESSAGES_PATH),
            AnthropicSse
        );
        assert_eq!(
            TerminalErrorFormat::for_response(sse, false, CHAT_PATH),
            OpenAiChatSse
        );
        assert_eq!(
            TerminalErrorFormat::for_response(sse, false, RESPONSES_PATH),
            OpenAiResponsesSse
        );
        assert_eq!(
            TerminalErrorFormat::for_response(
                Some("Text/Event-Stream; charset=utf-8"),
                false,
                CHAT_PATH
            ),
            OpenAiChatSse
        );
        // Translated streams keep the provider's content type.
        assert_eq!(
            TerminalErrorFormat::for_response(
                Some("application/vnd.amazon.eventstream"),
                true,
                MESSAGES_PATH
            ),
            AnthropicSse
        );
        assert_eq!(
            TerminalErrorFormat::for_response(Some("application/json"), false, CHAT_PATH),
            Plain
        );
        assert_eq!(
            TerminalErrorFormat::for_response(None, false, MESSAGES_PATH),
            Plain
        );
    }

    #[test]
    fn terminal_error_events_never_carry_filter_text() {
        let denied = OutputFilterFailure::Denied {
            agent: "guard".to_string(),
            status: 400,
            body: "input_value='SECRET_TOKEN'".to_string(),
        };
        let failed = OutputFilterFailure::Failed {
            error: "Server error: SECRET_TOKEN".to_string(),
        };
        for failure in [&denied, &failed] {
            for format in [
                TerminalErrorFormat::OpenAiChatSse,
                TerminalErrorFormat::OpenAiResponsesSse,
                TerminalErrorFormat::AnthropicSse,
            ] {
                let event = terminal_error_event(format, failure).unwrap();
                let event = std::str::from_utf8(&event).unwrap();
                assert!(!event.contains("SECRET_TOKEN"));
                assert_eq!(event.lines().filter(|l| l.starts_with("data: ")).count(), 1);
            }
            assert!(terminal_error_event(TerminalErrorFormat::Plain, failure).is_none());
        }
    }

    #[test]
    fn responses_error_event_is_typed_and_carries_an_error_object() {
        let failed = OutputFilterFailure::Failed {
            error: String::new(),
        };
        let event = terminal_error_event(TerminalErrorFormat::OpenAiResponsesSse, &failed).unwrap();
        let event = std::str::from_utf8(&event).unwrap();
        let json = terminal_event_json(event, "", "event: error\n");
        assert_eq!(json["type"], "error");
        assert_eq!(json["code"], "output_filter_failed");
        assert_eq!(json["error"]["code"], "output_filter_failed");
    }

    #[test]
    fn sse_event_boundary_holds_back_partial_events() {
        let mut sse = SseEventBoundary::default();
        let mut push = |b: &'static [u8]| sse.push(Bytes::from_static(b)).unwrap();
        assert_eq!(
            push(b"data: a\n\n"),
            Some(Bytes::from_static(b"data: a\n\n"))
        );
        assert_eq!(
            push(b"data: b\n\ndata: c"),
            Some(Bytes::from_static(b"data: b\n\n"))
        );
        assert_eq!(push(b" more\r"), None);
        // A blank line split across pushes is still found.
        assert_eq!(
            push(b"\n\r\nda"),
            Some(Bytes::from_static(b"data: c more\r\n\r\n"))
        );
        assert_eq!(sse.finish(), Some(Bytes::from_static(b"da")));
        assert_eq!(SseEventBoundary::default().finish(), None);
    }

    #[test]
    fn sse_event_boundary_refuses_an_oversized_unfinished_event() {
        let mut sse = SseEventBoundary {
            tail: Vec::new(),
            max_tail: 8,
        };
        assert_eq!(sse.push(Bytes::from_static(b"data: ")).unwrap(), None);
        assert!(matches!(
            sse.push(Bytes::from_static(b"no blank line")),
            Err(OutputFilterFailure::Failed { .. })
        ));
    }

    fn capped(max_tail: usize) -> SseEventBoundary {
        SseEventBoundary {
            tail: Vec::new(),
            max_tail,
        }
    }

    #[test]
    fn sse_event_boundary_caps_the_tail_left_after_a_complete_event() {
        // A complete event within the cap, then an unfinished one over it: refused at once, so
        // `finish` can never hand out more than the cap.
        assert!(capped(10)
            .push(Bytes::from_static(b"data: 1\n\ndata: 0123456789"))
            .is_err());
        let mut sse = capped(10);
        sse.push(Bytes::from_static(b"data: ")).unwrap();
        assert!(sse
            .push(Bytes::from_static(b"1\n\ndata: 0123456789"))
            .is_err());
    }

    #[test]
    fn sse_event_boundary_caps_a_complete_event_and_a_first_chunk() {
        // One complete event larger than the cap, whether it arrives whole or after a held tail.
        assert!(capped(8)
            .push(Bytes::from_static(b"data: 0123456789\n\n"))
            .is_err());
        let mut sse = capped(8);
        sse.push(Bytes::from_static(b"data")).unwrap();
        assert!(sse.push(Bytes::from_static(b": 0123456789\n\n")).is_err());
        // A first chunk with no boundary that is already over the cap.
        assert!(capped(8)
            .push(Bytes::from_static(b"data: 0123456789"))
            .is_err());
    }

    #[test]
    fn output_filter_errors_display_without_filter_text() {
        let denied = OutputFilterFailure::Denied {
            agent: "guard".to_string(),
            status: 403,
            body: "SECRET_TOKEN".to_string(),
        };
        let failed = OutputFilterFailure::Failed {
            error: "Traceback: SECRET_TOKEN".to_string(),
        };
        assert_eq!(
            denied.to_string(),
            "output filter 'guard' denied the response (HTTP 403)"
        );
        assert_eq!(failed.to_string(), "output filter chain failed");
        assert_eq!(
            OutputRefusal::from(failed.clone()).to_string(),
            failed.to_string()
        );
        let _: &dyn std::error::Error = &OutputRefusal::UpstreamIncomplete;
    }

    #[tokio::test]
    async fn dropped_events_never_reach_the_inner_processor() {
        let mut server = Server::new_async().await;
        mock_chunk(&mut server, CHAT_PATH, "data: 1\n\n", 200, "").await;
        mock_chunk(&mut server, CHAT_PATH, "data: 2\n\n", 200, "data: 2\n\n").await;
        let recorder = Recorder::default();

        let (body, _) = run_with(
            recorder.clone(),
            chain_with(Some("http"), server.url()),
            &["data: 1\n\n", "data: 2\n\n"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        assert_eq!(body.unwrap(), Bytes::from_static(b"data: 2\n\n"));
        assert_eq!(
            *recorder.seen.lock().unwrap(),
            vec![Bytes::from_static(b"data: 2\n\n")]
        );
    }

    #[tokio::test]
    async fn sse_refusal_before_the_first_complete_event_is_an_http_error() {
        let mut server = Server::new_async().await;
        mock_chunk(&mut server, CHAT_PATH, "data: {\"partial\":1}\n\n", 403, "").await;

        let (body, _) = run(
            server.url(),
            &["data: {\"par", "tial\":1}\n\n"],
            CHAT_PATH,
            TerminalErrorFormat::OpenAiChatSse,
        )
        .await;

        assert!(matches!(
            body,
            Err(OutputFilterFailure::Denied { status: 403, .. })
        ));
    }
}
