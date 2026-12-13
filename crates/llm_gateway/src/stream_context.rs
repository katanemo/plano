use hermesllm::clients::endpoints::SupportedUpstreamAPIs;
use http::StatusCode;
use log::{debug, error, info, warn};
use proxy_wasm::hostcalls::get_current_time;
use proxy_wasm::traits::*;
use proxy_wasm::types::*;
use std::num::NonZero;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::metrics::Metrics;
use common::configuration::{LlmProvider, LlmProviderType, Overrides};
use common::consts::{
    ARCH_IS_STREAMING_HEADER, ARCH_PROVIDER_HINT_HEADER, ARCH_ROUTING_HEADER, HEALTHZ_PATH,
    RATELIMIT_SELECTOR_HEADER_KEY, REQUEST_ID_HEADER, TRACE_PARENT_HEADER,
};
use common::errors::ServerError;
use common::llm_providers::LlmProviders;
use common::ratelimit::Header;
use common::stats::{IncrementingMetric, RecordingMetric};
use common::{ratelimit, routing, tokenizer};
use hermesllm::apis::streaming_shapes::amazon_bedrock_binary_frame::BedrockBinaryFrameDecoder;
use hermesllm::apis::streaming_shapes::sse::{SseEvent, SseStreamBuffer, SseStreamBufferTrait};
use hermesllm::apis::streaming_shapes::sse_chunk_processor::SseChunkProcessor;
use hermesllm::clients::endpoints::SupportedAPIsFromClient;
use hermesllm::providers::response::ProviderResponse;
use hermesllm::providers::streaming_response::ProviderStreamResponse;
use hermesllm::{
    DecodedFrame, ProviderId, ProviderRequest, ProviderRequestType, ProviderResponseType,
    ProviderStreamResponseType,
};

pub struct StreamContext {
    metrics: Rc<Metrics>,
    ratelimit_selector: Option<Header>,
    streaming_response: bool,
    response_tokens: usize,
    /// The API that is requested by the client (before compatibility mapping)
    client_api: Option<SupportedAPIsFromClient>,
    /// The API that should be used for the upstream provider (after compatibility mapping)
    resolved_api: Option<SupportedUpstreamAPIs>,
    llm_providers: Rc<LlmProviders>,
    llm_provider: Option<Arc<LlmProvider>>,
    request_id: Option<String>,
    start_time: SystemTime,
    ttft_duration: Option<Duration>,
    ttft_time: Option<u128>,
    traceparent: Option<String>,
    request_body_sent_time: Option<u128>,
    _overrides: Rc<Option<Overrides>>,
    user_message: Option<String>,
    upstream_status_code: Option<StatusCode>,
    binary_frame_decoder: Option<BedrockBinaryFrameDecoder<bytes::BytesMut>>,
    http_method: Option<String>,
    http_protocol: Option<String>,
    sse_buffer: Option<SseStreamBuffer>,
    sse_chunk_processor: Option<SseChunkProcessor>,
    /// When true, requests that arrive without the internal provider hint
    /// header are rejected instead of falling back to the default provider.
    /// Set on internal-only listeners that are expected to be reached only
    /// through brightstaff, which always sets the hint.
    require_provider_hint: bool,
}

/// Outcome of picking an upstream provider for a request.
#[derive(Debug)]
pub(crate) struct ProviderSelection {
    pub provider: Arc<LlmProvider>,
    pub used_default_fallback: bool,
}

/// Error returned when an internal listener receives a request with no
/// provider hint.
pub(crate) const MISSING_PROVIDER_HINT_ERROR: &str =
    "request is missing the internal provider hint";

/// Pick the upstream provider for a request.
///
/// * With a hint that matches a configured provider, that provider is used.
/// * With no hint, the request is rejected when `require_hint` is set.
///   Otherwise (and for a hint that matches no provider) the default provider
///   is used if one is configured. The fallback keeps prompt_gateway traffic
///   working, since prompt_gateway does not know the model configuration.
pub(crate) fn resolve_llm_provider(
    llm_providers: &LlmProviders,
    provider_hint: Option<String>,
    require_hint: bool,
) -> Result<ProviderSelection, String> {
    let provider_hint = provider_hint.filter(|hint| !hint.trim().is_empty());

    if require_hint && provider_hint.is_none() {
        return Err(MISSING_PROVIDER_HINT_ERROR.to_string());
    }

    match routing::get_llm_provider(llm_providers, provider_hint.map(Into::into)) {
        Ok(provider) => Ok(ProviderSelection {
            provider,
            used_default_fallback: false,
        }),
        Err(err) => match llm_providers.default() {
            Some(provider) => Ok(ProviderSelection {
                provider,
                used_default_fallback: true,
            }),
            None => Err(err),
        },
    }
}

impl StreamContext {
    pub fn new(
        metrics: Rc<Metrics>,
        llm_providers: Rc<LlmProviders>,
        overrides: Rc<Option<Overrides>>,
        require_provider_hint: bool,
    ) -> Self {
        StreamContext {
            metrics,
            _overrides: overrides,
            ratelimit_selector: None,
            streaming_response: false,
            response_tokens: 0,
            client_api: None,
            resolved_api: None,
            llm_providers,
            llm_provider: None,
            request_id: None,
            start_time: SystemTime::now(),
            ttft_duration: None,
            traceparent: None,
            ttft_time: None,
            request_body_sent_time: None,
            user_message: None,
            upstream_status_code: None,
            binary_frame_decoder: None,
            http_method: None,
            http_protocol: None,
            sse_buffer: None,
            sse_chunk_processor: None,
            require_provider_hint,
        }
    }

    /// Returns the appropriate request identifier for logging.
    /// Uses request_id (from x-request-id header) when available, otherwise returns a literal indicating no request ID.
    fn request_identifier(&self) -> String {
        self.request_id
            .as_ref()
            .filter(|id| !id.is_empty())
            .cloned()
            .unwrap_or_else(|| "no_request_id".to_string())
    }
    fn llm_provider(&self) -> &LlmProvider {
        self.llm_provider
            .as_ref()
            .expect("the provider should be set when asked for it")
    }

    fn get_provider_id(&self) -> ProviderId {
        self.llm_provider().to_provider_id()
    }

    //This function assumes that the provider has been set.
    fn update_upstream_path(&mut self, request_path: &str) {
        let hermes_provider_id = self.llm_provider().to_provider_id();
        if let Some(api) = &self.client_api {
            let target_endpoint = api.target_endpoint_for_provider(
                &hermes_provider_id,
                request_path,
                self.llm_provider()
                    .model
                    .as_ref()
                    .unwrap_or(&"".to_string()),
                self.streaming_response,
                self.llm_provider().base_url_path_prefix.as_deref(),
                self.llm_provider().name.starts_with("perplexity/"),
            );
            if target_endpoint != request_path {
                self.set_http_request_header(":path", Some(&target_endpoint));
            }
        }
    }

    fn select_llm_provider(&mut self) -> Result<(), String> {
        let provider_hint = self.get_http_request_header(ARCH_PROVIDER_HINT_HEADER);

        let selection = resolve_llm_provider(
            &self.llm_providers,
            provider_hint.clone(),
            self.require_provider_hint,
        );

        let provider = match selection {
            Ok(ProviderSelection {
                provider,
                used_default_fallback,
            }) => {
                if used_default_fallback {
                    info!(
                        "request_id={}: provider selection failed, using default provider",
                        self.request_identifier()
                    );
                }
                provider
            }
            Err(err) => {
                if self.require_provider_hint && provider_hint.is_none() {
                    warn!(
                        "request_id={}: rejecting request without provider hint on internal listener",
                        self.request_identifier()
                    );
                } else {
                    error!(
                        "request_id={}: provider selection failed, error='{}' and no default provider configured",
                        self.request_identifier(),
                        err
                    );
                }
                return Err(err);
            }
        };

        self.llm_provider = Some(provider);

        info!(
            "request_id={}: provider selected, hint='{}' selected='{}'",
            self.request_identifier(),
            provider_hint.unwrap_or("none".to_string()),
            self.llm_provider.as_ref().unwrap().name
        );

        Ok(())
    }

    fn modify_auth_headers(&mut self) -> Result<(), ServerError> {
        // Determine the credential to forward upstream. Either the client
        // supplied one (passthrough_auth) or it's configured on the provider.
        let credential: String = if self.llm_provider().passthrough_auth == Some(true) {
            // Client auth may arrive in either Anthropic-style (`x-api-key`)
            // or OpenAI-style (`Authorization: Bearer ...`). Accept both so
            // clients using Anthropic SDKs (which default to `x-api-key`)
            // work when the upstream is OpenAI-compatible, and vice versa.
            let authorization = self.get_http_request_header("Authorization");
            let x_api_key = self.get_http_request_header("x-api-key");
            match extract_client_credential(authorization.as_deref(), x_api_key.as_deref()) {
                Some(key) => {
                    debug!(
                        "request_id={}: forwarding client credential to provider '{}'",
                        self.request_identifier(),
                        self.llm_provider().name
                    );
                    key
                }
                None => {
                    warn!(
                        "request_id={}: passthrough_auth enabled but no Authorization / x-api-key header present in client request",
                        self.request_identifier()
                    );
                    return Ok(());
                }
            }
        } else {
            self.llm_provider()
                .access_key
                .as_ref()
                .ok_or(ServerError::BadRequest {
                    why: format!(
                        "No access key configured for selected LLM Provider \"{}\"",
                        self.llm_provider()
                    ),
                })?
                .clone()
        };

        // Normalize the credential into whichever header the upstream expects.
        // This lets an Anthropic-SDK client reach an OpenAI-compatible upstream
        // (and vice versa) without the caller needing to know what format the
        // upstream uses.
        match self.resolved_api.as_ref() {
            Some(SupportedUpstreamAPIs::AnthropicMessagesAPI(_)) => {
                // Anthropic expects `x-api-key` + `anthropic-version`.
                self.remove_http_request_header("Authorization");
                self.set_http_request_header("x-api-key", Some(&credential));
                self.set_http_request_header("anthropic-version", Some("2023-06-01"));
            }
            Some(
                SupportedUpstreamAPIs::OpenAIChatCompletions(_)
                | SupportedUpstreamAPIs::AmazonBedrockConverse(_)
                | SupportedUpstreamAPIs::AmazonBedrockConverseStream(_)
                | SupportedUpstreamAPIs::OpenAIResponsesAPI(_),
            )
            | None => {
                // OpenAI (and default): `Authorization: Bearer ...`.
                self.remove_http_request_header("x-api-key");
                let authorization_header_value = format!("Bearer {}", credential);
                self.set_http_request_header("Authorization", Some(&authorization_header_value));
            }
        }

        // Apply any extra headers configured on the provider (e.g., ChatGPT-Account-Id, originator)
        let headers = self.llm_provider().headers.clone();
        if let Some(headers) = headers {
            for (key, value) in &headers {
                self.set_http_request_header(key, Some(value));
            }
        }

        Ok(())
    }

    fn delete_content_length_header(&mut self) {
        // Remove the Content-Length header because further body manipulations in the gateway logic will invalidate it.
        // Server's generally throw away requests whose body length do not match the Content-Length header.
        // However, a missing Content-Length header is not grounds for bad requests given that intermediary hops could
        // manipulate the body in benign ways e.g., compression.
        self.set_http_request_header("content-length", None);
    }

    fn save_ratelimit_header(&mut self) {
        self.ratelimit_selector = self
            .get_http_request_header(RATELIMIT_SELECTOR_HEADER_KEY)
            .and_then(|key| {
                self.get_http_request_header(&key)
                    .map(|value| Header { key, value })
            });
    }

    fn send_server_error(&self, error: ServerError, override_status_code: Option<StatusCode>) {
        warn!(
            "request_id={}: server error occurred: {}",
            self.request_identifier(),
            error
        );
        self.send_http_response(
            override_status_code
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
                .as_u16()
                .into(),
            vec![],
            Some(format!("{error}").as_bytes()),
        );
    }

    fn enforce_ratelimits(
        &mut self,
        model: &str,
        json_string: &str,
    ) -> Result<(), ratelimit::Error> {
        // Tokenize and record token count.
        let token_count = tokenizer::token_count(model, json_string).unwrap_or(0);

        debug!(
            "request_id={}: token count, model='{}' input_tokens={}",
            self.request_identifier(),
            model,
            token_count
        );

        // Record the token count to metrics.
        self.metrics
            .input_sequence_length
            .record(token_count as u64);

        // Check if rate limiting needs to be applied.
        if let Some(selector) = self.ratelimit_selector.take() {
            info!(
                "request_id={}: ratelimit check, model='{}' selector='{}:{}'",
                self.request_identifier(),
                model,
                selector.key,
                selector.value
            );
            ratelimit::ratelimits(None).read().unwrap().check_limit(
                model.to_owned(),
                selector,
                NonZero::new(token_count as u32).unwrap(),
            )?;
        } else {
            debug!(
                "request_id={}: ratelimit skip, model='{}' (no selector)",
                self.request_identifier(),
                model
            );
        }

        Ok(())
    }

    // === Helper methods extracted from on_http_response_body (no behavior change) ===
    #[inline]
    fn record_ttft_if_needed(&mut self) {
        if self.ttft_duration.is_none() {
            let current_time = get_current_time().unwrap();
            self.ttft_time = Some(current_time_ns());
            match current_time.duration_since(self.start_time) {
                Ok(duration) => {
                    let duration_ms = duration.as_millis();
                    info!(
                        "request_id={}: time to first token {}ms",
                        self.request_identifier(),
                        duration_ms
                    );
                    self.ttft_duration = Some(duration);
                    self.metrics.time_to_first_token.record(duration_ms as u64);
                }
                Err(e) => {
                    warn!(
                        "request_id={}: time measurement error: {:?}",
                        self.request_identifier(),
                        e
                    );
                }
            }
        }
    }
    fn handle_end_of_request_metrics_and_traces(&mut self, current_time: SystemTime) {
        // All streaming responses end with bytes=0 and end_stream=true
        // Record the latency for the request
        match current_time.duration_since(self.start_time) {
            Ok(duration) => {
                // Convert the duration to milliseconds
                let duration_ms = duration.as_millis();
                info!(
                    "request_id={}: request complete, latency={}ms tokens={}",
                    self.request_identifier(),
                    duration_ms,
                    self.response_tokens
                );
                // Record the latency to the latency histogram
                self.metrics.request_latency.record(duration_ms as u64);

                if self.response_tokens > 0 {
                    let (tpot, tokens_per_second) =
                        compute_token_throughput(duration_ms as u64, self.response_tokens as u64);

                    self.metrics.time_per_output_token.record(tpot);

                    match tokens_per_second {
                        Some(tokens_per_second) => {
                            info!(
                                "request_id={}: token throughput, time_per_token={}ms tokens_per_second={}",
                                self.request_identifier(),
                                tpot,
                                tokens_per_second
                            );
                            self.metrics.tokens_per_second.record(tokens_per_second);
                        }
                        None => {
                            // See compute_token_throughput: tpot==0 means we skip
                            // tokens_per_second rather than divide by zero.
                            debug!(
                                "request_id={}: token throughput, time_per_token=0ms, tokens_per_second skipped (tpot==0)",
                                self.request_identifier()
                            );
                        }
                    }
                }
            }
            Err(e) => {
                warn!(
                    "request_id={}: system time error: {:?}",
                    self.request_identifier(),
                    e
                );
            }
        }
        // Record the output sequence length
        self.metrics
            .output_sequence_length
            .record(self.response_tokens as u64);
    }

    fn read_raw_response_body(&mut self, body_size: usize) -> Result<Vec<u8>, Action> {
        if self.streaming_response {
            let chunk_size = body_size;
            debug!(
                "request_id={}: upstream response chunk, streaming=true chunk_size={}",
                self.request_identifier(),
                chunk_size
            );
            let streaming_chunk = match self.get_http_response_body(0, chunk_size) {
                Some(chunk) => chunk,
                None => {
                    warn!(
                        "request_id={}: upstream response error, empty chunk size={}",
                        self.request_identifier(),
                        chunk_size
                    );
                    return Err(Action::Continue);
                }
            };

            if streaming_chunk.len() != chunk_size {
                warn!(
                    "request_id={}: upstream response size mismatch, expected={} actual={}",
                    self.request_identifier(),
                    chunk_size,
                    streaming_chunk.len()
                );
            }
            Ok(streaming_chunk)
        } else {
            if body_size == 0 {
                return Err(Action::Continue);
            }
            debug!(
                "request_id={}: upstream response complete, streaming=false body_size={}",
                self.request_identifier(),
                body_size
            );
            match self.get_http_response_body(0, body_size) {
                Some(body) => Ok(body),
                None => {
                    warn!(
                        "request_id={}: non streaming response body empty",
                        self.request_identifier()
                    );
                    Err(Action::Continue)
                }
            }
        }
    }

    fn handle_streaming_response(
        &mut self,
        body: &[u8],
        provider_id: ProviderId,
    ) -> Result<Vec<u8>, Action> {
        debug!(
            "request_id={}: streaming process, client={:?} provider_id={:?} chunk_size={}",
            self.request_identifier(),
            self.client_api,
            provider_id,
            body.len()
        );
        match self.client_api.as_ref() {
            Some(client_api) => {
                let client_api = client_api.clone(); // Clone to avoid borrowing issues
                let upstream_api =
                    provider_id.compatible_api_for_client(&client_api, self.streaming_response);

                // Check if this is Bedrock binary stream
                if matches!(
                    upstream_api,
                    SupportedUpstreamAPIs::AmazonBedrockConverseStream(_)
                ) {
                    return self.handle_bedrock_binary_stream(body, &client_api, &upstream_api);
                }

                // Initialize SSE chunk processor if not present
                if self.sse_chunk_processor.is_none() {
                    self.sse_chunk_processor = Some(SseChunkProcessor::new());
                }

                // Initialize SSE buffer if not present
                if self.sse_buffer.is_none() {
                    self.sse_buffer = match SseStreamBuffer::try_from((&client_api, &upstream_api))
                    {
                        Ok(buffer) => Some(buffer),
                        Err(e) => {
                            warn!(
                                "request_id={}: failed to create sse buffer: {}",
                                self.request_identifier(),
                                e
                            );
                            return Err(Action::Continue);
                        }
                    };
                }

                // Process chunk through SSE processor (handles incomplete events)
                let transformed_events = match self.sse_chunk_processor.as_mut() {
                    Some(processor) => {
                        let result = processor.process_chunk(body, &client_api, &upstream_api);
                        let has_buffered = processor.has_buffered_data();
                        let buffered_size = processor.buffered_size();

                        match result {
                            Ok(events) => {
                                if has_buffered {
                                    debug!(
                                        "request_id={}: sse incomplete buffered, {} bytes buffered for next chunk",
                                        self.request_identifier(),
                                        buffered_size
                                    );
                                }
                                events
                            }
                            Err(e) => {
                                warn!(
                                    "request_id={}: sse chunk process error: {}",
                                    self.request_identifier(),
                                    e
                                );
                                return Err(Action::Continue);
                            }
                        }
                    }
                    None => {
                        warn!(
                            "request_id={}: sse chunk processor unexpectedly missing",
                            self.request_identifier()
                        );
                        return Err(Action::Continue);
                    }
                };

                // Process each successfully transformed SSE event
                for transformed_event in transformed_events {
                    // Extract ProviderStreamResponse for processing (token counting, etc.)
                    if !transformed_event.is_done() && !transformed_event.is_event_only() {
                        match transformed_event.provider_response() {
                            Ok(provider_response) => {
                                self.record_ttft_if_needed();

                                if provider_response.is_final() {
                                    debug!(
                                        "request_id={}: streaming final chunk, total_tokens={}",
                                        self.request_identifier(),
                                        self.response_tokens
                                    );
                                }

                                if let Some(content) = provider_response.content_delta() {
                                    let estimated_tokens = content.len() / 4;
                                    self.response_tokens += estimated_tokens.max(1);
                                    debug!(
                                        "request_id={}: streaming token update, delta_chars={} estimated_tokens={} total_tokens={}",
                                        self.request_identifier(),
                                        content.len(),
                                        estimated_tokens.max(1),
                                        self.response_tokens
                                    );
                                }
                            }
                            Err(e) => {
                                // Provider response could not be parsed (e.g. an
                                // unmodeled upstream SSE event). Don't abort the
                                // whole chunk: skip token-counting/TTFT for this
                                // event and fall through so it still reaches the
                                // client via buffer.add_transformed_event() below.
                                debug!(
                                    "request_id={}: streaming chunk unparsed, forwarding raw event: {}",
                                    self.request_identifier(),
                                    e
                                );
                            }
                        }
                    }

                    // Add transformed event to buffer (buffer may inject lifecycle events)
                    if let Some(buffer) = self.sse_buffer.as_mut() {
                        buffer.add_transformed_event(transformed_event);
                    }
                }

                // Get accumulated bytes from buffer and return
                match self.sse_buffer.as_mut() {
                    Some(buffer) => {
                        let bytes = buffer.to_bytes();
                        if !bytes.is_empty() {
                            let content = String::from_utf8_lossy(&bytes);
                            debug!(
                                "request_id={}: upstream transformed client response, size={} content={}",
                                self.request_identifier(),
                                bytes.len(),
                                content
                            );
                        }
                        Ok(bytes)
                    }
                    None => {
                        warn!(
                            "request_id={}: sse buffer unexpectedly missing after initialization",
                            self.request_identifier()
                        );
                        Err(Action::Continue)
                    }
                }
            }
            None => {
                warn!(
                    "request_id={}: missing client_api for non-streaming response",
                    self.request_identifier()
                );
                Err(Action::Continue)
            }
        }
    }

    fn handle_bedrock_binary_stream(
        &mut self,
        body: &[u8],
        client_api: &SupportedAPIsFromClient,
        upstream_api: &SupportedUpstreamAPIs,
    ) -> Result<Vec<u8>, Action> {
        // Initialize decoder if not present
        if self.binary_frame_decoder.is_none() {
            self.binary_frame_decoder = Some(BedrockBinaryFrameDecoder::from_bytes(&[]));
        }

        // Initialize SSE buffer if not present
        if self.sse_buffer.is_none() {
            self.sse_buffer = match SseStreamBuffer::try_from((client_api, upstream_api)) {
                Ok(buffer) => Some(buffer),
                Err(e) => {
                    warn!(
                        "request_id={}: bedrock buffer init error: {}",
                        self.request_identifier(),
                        e
                    );
                    return Err(Action::Continue);
                }
            };
        }

        // Add incoming bytes to decoder buffer
        let decoder = self.binary_frame_decoder.as_mut().unwrap();
        decoder.buffer_mut().extend_from_slice(body);

        // Process all complete frames
        loop {
            let decoded_frame = self.binary_frame_decoder.as_mut().unwrap().decode_frame();
            match decoded_frame {
                Some(DecodedFrame::Complete(ref frame_ref)) => {
                    let frame = DecodedFrame::Complete(frame_ref.clone());

                    // Convert frame to provider response type
                    match ProviderStreamResponseType::try_from((&frame, client_api, upstream_api)) {
                        Ok(provider_response) => {
                            self.record_ttft_if_needed();

                            // Track token usage
                            if let Some(content) = provider_response.content_delta() {
                                let estimated_tokens = content.len() / 4;
                                self.response_tokens += estimated_tokens.max(1);
                                debug!(
                                    "request_id={}: bedrock token update, delta_chars={} estimated_tokens={} total_tokens={}",
                                    self.request_identifier(),
                                    content.len(),
                                    estimated_tokens.max(1),
                                    self.response_tokens
                                );
                            }

                            // Create SseEvent from provider response
                            let event = SseEvent::from_provider_response(provider_response);

                            // Add to buffer (buffer handles all shim logic including ContentBlockStart injection)
                            if let Some(buffer) = self.sse_buffer.as_mut() {
                                buffer.add_transformed_event(event);
                            }
                        }
                        Err(e) => {
                            warn!(
                                "request_id={}: bedrock frame conversion error: {}",
                                self.request_identifier(),
                                e
                            );
                        }
                    }
                }
                Some(DecodedFrame::Incomplete) => {
                    // Incomplete frame - buffer retains partial data, wait for more bytes
                    debug!(
                        "request_id={}: bedrock incomplete frame, waiting for more data",
                        self.request_identifier()
                    );
                    break;
                }
                None => {
                    // Decode error
                    warn!(
                        "request_id={}: bedrock decode error",
                        self.request_identifier()
                    );
                    return Err(Action::Continue);
                }
            }
        }

        // Get accumulated bytes from buffer and return
        match self.sse_buffer.as_mut() {
            Some(buffer) => {
                let bytes = buffer.to_bytes();
                if !bytes.is_empty() {
                    let content = String::from_utf8_lossy(&bytes);
                    debug!(
                        "request_id={}: upstream transformed client response, size={} content={}",
                        self.request_identifier(),
                        bytes.len(),
                        content
                    );
                }
                Ok(bytes)
            }
            None => {
                warn!(
                    "request_id={}: bedrock buffer missing",
                    self.request_identifier()
                );
                Err(Action::Continue)
            }
        }
    }

    fn handle_non_streaming_response(
        &mut self,
        body: &[u8],
        provider_id: ProviderId,
    ) -> Result<Vec<u8>, Action> {
        debug!(
            "request_id={}: non-streaming process, provider_id={:?} body_size={}",
            self.request_identifier(),
            provider_id,
            body.len()
        );

        let response: ProviderResponseType = match self.client_api.as_ref() {
            Some(client_api) => {
                match ProviderResponseType::try_from((body, client_api, &provider_id)) {
                    Ok(response) => response,
                    Err(e) => {
                        warn!(
                            "request_id={}: upstream response parse error: {} | body: {}",
                            self.request_identifier(),
                            e,
                            String::from_utf8_lossy(body)
                        );
                        self.send_server_error(
                            ServerError::LogicError(format!("Response parsing error: {}", e)),
                            Some(StatusCode::BAD_REQUEST),
                        );
                        return Err(Action::Continue);
                    }
                }
            }
            None => {
                warn!(
                    "request_id={}: upstream response error, missing client_api",
                    self.request_identifier()
                );
                return Err(Action::Continue);
            }
        };

        // Use provider interface to extract usage information
        if let Some((prompt_tokens, completion_tokens, total_tokens)) =
            response.extract_usage_counts()
        {
            debug!(
                "request_id={}: response usage, prompt_tokens={} completion_tokens={} total_tokens={}",
                self.request_identifier(),
                prompt_tokens,
                completion_tokens,
                total_tokens
            );
            self.response_tokens = completion_tokens;
        } else {
            warn!(
                "request_id={}: response usage, no usage information found",
                self.request_identifier()
            );
        }
        // Serialize the normalized response back to JSON bytes
        match serde_json::to_vec(&response) {
            Ok(bytes) => {
                debug!(
                    "request_id={}: client response payload: {}",
                    self.request_identifier(),
                    String::from_utf8_lossy(&bytes)
                );
                Ok(bytes)
            }
            Err(e) => {
                warn!(
                    "request_id={}: failed to serialize normalized response: {}",
                    self.request_identifier(),
                    e
                );
                self.send_server_error(
                    ServerError::LogicError(format!("Response serialization error: {}", e)),
                    Some(StatusCode::INTERNAL_SERVER_ERROR),
                );
                Err(Action::Continue)
            }
        }
    }
}

// HttpContext is the trait that allows the Rust code to interact with HTTP objects.
impl HttpContext for StreamContext {
    // Envoy's HTTP model is event driven. The WASM ABI has given implementors events to hook onto
    // the lifecycle of the http request and response.
    fn on_http_request_headers(&mut self, _num_headers: usize, _end_of_stream: bool) -> Action {
        let request_path = self.get_http_request_header(":path").unwrap_or_default();
        if request_path == HEALTHZ_PATH {
            self.send_http_response(200, vec![], None);
            return Action::Continue;
        }

        // Capture request ID and traceparent early so all subsequent log messages include them
        self.request_id = self.get_http_request_header(REQUEST_ID_HEADER);
        self.traceparent = self.get_http_request_header(TRACE_PARENT_HEADER);

        // Capture HTTP method and protocol for tracing
        self.http_method = self.get_http_request_header(":method");
        self.http_protocol = self.get_http_request_header(":scheme");

        self.streaming_response = self
            .get_http_request_header(ARCH_IS_STREAMING_HEADER)
            .map(|val| val == "true")
            .unwrap_or(false);

        // let routing_header_value = self.get_http_request_header(ARCH_ROUTING_HEADER);

        if let Err(err) = self.select_llm_provider() {
            self.send_http_response(
                400,
                vec![],
                Some(format!(r#"{{"error": "{}"}}"#, err).as_bytes()),
            );
            return Action::Continue;
        }

        // Check if this is a supported API endpoint
        if SupportedAPIsFromClient::from_endpoint(&request_path).is_none() {
            self.send_http_response(404, vec![], Some(b"Unsupported endpoint"));
            return Action::Continue;
        }

        // Get the SupportedApi for routing decisions
        let supported_api: Option<SupportedAPIsFromClient> =
            SupportedAPIsFromClient::from_endpoint(&request_path);
        self.client_api = supported_api;

        // Debug: log provider, client API, resolved API, and request path
        if let (Some(api), Some(provider)) = (self.client_api.as_ref(), self.llm_provider.as_ref())
        {
            let provider_id = provider.to_provider_id();
            self.resolved_api =
                Some(provider_id.compatible_api_for_client(api, self.streaming_response));

            debug!(
                "request_id={}: routing info, provider='{}' client_api={:?} resolved_api={:?} request_path='{}'",
                self.request_identifier(),
                provider.to_provider_id(),
                api,
                self.resolved_api,
                request_path
            );

            //We need to update the upstream path if there is a variation for a provider like Gemini/Groq, etc.
            self.update_upstream_path(&request_path);

            // Clone cluster_name to avoid borrowing self while calling add_http_request_header (which requires mut self)
            let cluster_name_opt = self.llm_provider().cluster_name.clone();

            if let Some(cluster_name) = cluster_name_opt {
                self.add_http_request_header(ARCH_ROUTING_HEADER, &cluster_name);
            } else {
                self.add_http_request_header(
                    ARCH_ROUTING_HEADER,
                    &self.llm_provider().provider_interface.to_string(),
                );
            }
            if let Err(error) = self.modify_auth_headers() {
                // ensure that the provider has an endpoint if the access key is missing else return a bad request
                if self.llm_provider.as_ref().unwrap().endpoint.is_none()
                    && self.llm_provider.as_ref().unwrap().provider_interface
                        != LlmProviderType::Plano
                {
                    self.send_server_error(error, Some(StatusCode::BAD_REQUEST));
                }
            }
        }

        self.delete_content_length_header();
        self.save_ratelimit_header();

        Action::Continue
    }

    fn on_http_request_body(&mut self, body_size: usize, end_of_stream: bool) -> Action {
        debug!(
            "request_id={}: request body chunk, bytes={} end_stream={}",
            self.request_identifier(),
            body_size,
            end_of_stream
        );

        // Let the client send the gateway all the data before sending to the LLM_provider.
        // TODO: consider a streaming API.

        if self.request_body_sent_time.is_none() {
            self.request_body_sent_time = Some(current_time_ns());
        }

        if !end_of_stream {
            return Action::Pause;
        }

        if body_size == 0 {
            return Action::Continue;
        }

        let body_bytes = match self.get_http_request_body(0, body_size) {
            Some(body_bytes) => body_bytes,
            None => {
                self.send_server_error(
                    ServerError::LogicError(format!(
                        "Failed to obtain body bytes even though body_size is {}",
                        body_size
                    )),
                    None,
                );
                return Action::Pause;
            }
        };

        //We need to deserialize the request body based on the resolved API
        let mut deserialized_client_request: ProviderRequestType = match self.client_api.as_ref() {
            Some(the_client_api) => {
                info!(
                    "request_id={}: client request received, api={:?} body_size={}",
                    self.request_identifier(),
                    the_client_api,
                    body_bytes.len()
                );

                debug!(
                    "request_id={}: client request payload: {}",
                    self.request_identifier(),
                    String::from_utf8_lossy(&body_bytes)
                );

                match ProviderRequestType::try_from((&body_bytes[..], the_client_api)) {
                    Ok(deserialized) => deserialized,
                    Err(e) => {
                        warn!(
                            "request_id={}: client request parse error: {}",
                            self.request_identifier(),
                            e
                        );
                        self.send_server_error(
                            ServerError::LogicError(format!("Request parsing error: {}", e)),
                            Some(StatusCode::BAD_REQUEST),
                        );
                        return Action::Pause;
                    }
                }
            }
            None => {
                self.send_server_error(
                    ServerError::LogicError("No resolved API for provider".to_string()),
                    Some(StatusCode::BAD_REQUEST),
                );
                return Action::Pause;
            }
        };

        let model_name = match self.llm_provider.as_ref() {
            Some(llm_provider) => llm_provider.model.clone(),
            None => None,
        };

        // Store the original model for logging
        let model_requested = deserialized_client_request.model().to_string();

        // Apply model name resolution logic using the trait method
        let resolved_model = match model_name {
            Some(model_name) => model_name,
            None => {
                warn!(
                    "request_id={}: model resolution error, no model specified | req_model='{}' provider='{}' config_model={:?}",
                    self.request_identifier(),
                    model_requested,
                    self.llm_provider().name,
                    self.llm_provider().model
                );
                self.send_server_error(
                    ServerError::BadRequest {
                        why: format!(
                            "No model specified in request and couldn't determine model name from plano_config. Model name in req: {}, plano_config, provider: {}, model: {:?}",
                            model_requested,
                            self.llm_provider().name,
                            self.llm_provider().model
                        ),
                    },
                    Some(StatusCode::BAD_REQUEST),
                );
                return Action::Continue;
            }
        };

        // Set the resolved model using the trait method
        deserialized_client_request.set_model(resolved_model.clone());

        // Extract user message for tracing
        self.user_message = deserialized_client_request.get_recent_user_message();

        info!(
            "request_id={}: model resolved, req_model='{}' -> resolved_model='{}' provider='{}' streaming={}",
            self.request_identifier(),
            model_requested,
            resolved_model,
            self.llm_provider().name,
            deserialized_client_request.is_streaming()
        );

        // Use provider interface for streaming detection and setup
        // If streaming_response is not already set from headers, get it from the parsed request
        if !self.streaming_response {
            self.streaming_response = deserialized_client_request.is_streaming();
        }

        // Use provider interface for text extraction (after potential mutation)
        let input_tokens_str = deserialized_client_request.extract_messages_text();
        // enforce ratelimits on ingress
        if let Err(e) = self.enforce_ratelimits(&resolved_model, input_tokens_str.as_str()) {
            self.send_server_error(
                ServerError::ExceededRatelimit(e),
                Some(StatusCode::TOO_MANY_REQUESTS),
            );
            self.metrics.ratelimited_rq.increment(1);
            return Action::Continue;
        }

        // Convert chat completion request to llm provider specific request using provider interface
        let serialized_body_bytes_upstream = match self.resolved_api.as_ref() {
            Some(upstream) => {
                info!(
                    "request_id={}: upstream transform, client_api={:?} -> upstream_api={:?}",
                    self.request_identifier(),
                    self.client_api,
                    upstream
                );

                match ProviderRequestType::try_from((deserialized_client_request, upstream)) {
                    Ok(mut request) => {
                        if let Err(e) =
                            request.normalize_for_upstream(self.get_provider_id(), upstream)
                        {
                            warn!(
                                "request_id={}: normalize_for_upstream failed: {}",
                                self.request_identifier(),
                                e
                            );
                            self.send_server_error(
                                ServerError::LogicError(e.message),
                                Some(StatusCode::BAD_REQUEST),
                            );
                            return Action::Pause;
                        }
                        debug!(
                            "request_id={}: upstream request payload: {}",
                            self.request_identifier(),
                            String::from_utf8_lossy(&request.to_bytes().unwrap_or_default())
                        );

                        match request.to_bytes() {
                            Ok(bytes) => bytes,
                            Err(e) => {
                                warn!(
                                    "request_id={}: failed to serialize request body: {}",
                                    self.request_identifier(),
                                    e
                                );
                                self.send_server_error(
                                    ServerError::LogicError(format!(
                                        "Request serialization error: {}",
                                        e
                                    )),
                                    Some(StatusCode::BAD_REQUEST),
                                );
                                return Action::Pause;
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            "request_id={}: failed to create provider request: {}",
                            self.request_identifier(),
                            e
                        );
                        self.send_server_error(
                            ServerError::LogicError(format!("Provider request error: {}", e)),
                            Some(StatusCode::BAD_REQUEST),
                        );
                        return Action::Pause;
                    }
                }
            }
            None => {
                warn!(
                    "request_id={}: no upstream api resolved",
                    self.request_identifier()
                );
                self.send_server_error(
                    ServerError::LogicError("No upstream API resolved".into()),
                    Some(StatusCode::BAD_REQUEST),
                );
                return Action::Pause;
            }
        };

        self.set_http_request_body(0, body_size, &serialized_body_bytes_upstream);
        Action::Continue
    }

    fn on_http_response_headers(&mut self, _num_headers: usize, _end_of_stream: bool) -> Action {
        // Capture the upstream response status code to handle errors appropriately
        if let Some(status_str) = self.get_http_response_header(":status") {
            if let Ok(status_code) = status_str.parse::<u16>() {
                self.upstream_status_code = StatusCode::from_u16(status_code).ok();

                debug!(
                    "request_id={}: upstream response status: {}",
                    self.request_identifier(),
                    status_code
                );
            }
        }

        self.remove_http_response_header("content-length");
        self.remove_http_response_header("content-encoding");

        self.set_property(
            vec!["metadata", "filter_metadata", "llm_filter", "user_prompt"],
            Some("hello world from filter".as_bytes()),
        );

        Action::Continue
    }

    fn on_http_response_body(&mut self, body_size: usize, end_of_stream: bool) -> Action {
        if self.request_body_sent_time.is_none() {
            debug!(
                "request_id={}: request body not sent, skipping processing in llm filter",
                self.request_identifier()
            );
            return Action::Continue;
        }

        let current_time = get_current_time().unwrap();
        if end_of_stream && body_size == 0 {
            debug!(
                "request_id={}: response body complete, total_bytes={}",
                self.request_identifier(),
                body_size
            );
            self.handle_end_of_request_metrics_and_traces(current_time);
            return Action::Continue;
        }

        // Check if this is an error response from upstream
        if let Some(status_code) = &self.upstream_status_code {
            if status_code.is_client_error() || status_code.is_server_error() {
                info!(
                    "request_id={}: upstream error response, status={} body_size={}",
                    self.request_identifier(),
                    status_code.as_u16(),
                    body_size
                );

                // For error responses, forward the upstream error directly without parsing
                if body_size > 0 {
                    if let Ok(body) = self.read_raw_response_body(body_size) {
                        debug!(
                            "request_id={}: upstream error body: {}",
                            self.request_identifier(),
                            String::from_utf8_lossy(&body)
                        );
                        // Forward the error response as-is
                        self.set_http_response_body(0, body_size, &body);
                    }
                }
                return Action::Continue;
            }
        }

        match self.client_api {
            Some(SupportedAPIsFromClient::OpenAIChatCompletions(_)) => {}
            Some(SupportedAPIsFromClient::AnthropicMessagesAPI(_)) => {}
            Some(SupportedAPIsFromClient::OpenAIResponsesAPI(_)) => {}
            _ => {
                let api_info = match &self.client_api {
                    Some(api) => format!("{}", api),
                    None => "None".to_string(),
                };
                info!(
                    "request_id={}: unsupported api: {}",
                    self.request_identifier(),
                    api_info
                );
                return Action::Continue;
            }
        }

        let body = match self.read_raw_response_body(body_size) {
            Ok(bytes) => bytes,
            Err(action) => return action,
        };

        debug!(
            "request_id={}: upstream raw response, body_size={} content={}",
            self.request_identifier(),
            body.len(),
            String::from_utf8_lossy(&body)
        );

        let provider_id = self.get_provider_id();
        if self.streaming_response {
            match self.handle_streaming_response(&body, provider_id) {
                Ok(serialized_body) => {
                    self.set_http_response_body(0, body_size, &serialized_body);
                }
                Err(action) => return action,
            }
        } else {
            match self.handle_non_streaming_response(&body, provider_id) {
                Ok(serialized_body) => {
                    self.set_http_response_body(0, body_size, &serialized_body);
                }
                Err(action) => return action,
            }
        }

        Action::Continue
    }
}

fn current_time_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

impl Context for StreamContext {}

/// Extract the credential a client sent in either an OpenAI-style
/// `Authorization` header or an Anthropic-style `x-api-key` header.
///
/// Returns `None` when neither header is present or both are empty/whitespace.
/// The `Bearer ` prefix on the `Authorization` value is stripped if present;
/// otherwise the value is taken verbatim (some clients send a raw token).
fn extract_client_credential(
    authorization: Option<&str>,
    x_api_key: Option<&str>,
) -> Option<String> {
    // Strip the optional "Bearer " / "Bearer" prefix (case-sensitive, matches
    // OpenAI SDK behavior) and trim surrounding whitespace before validating
    // non-empty.
    let from_authorization = authorization
        .map(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("Bearer"))
                .unwrap_or(v)
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty());
    if from_authorization.is_some() {
        return from_authorization;
    }
    x_api_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Computes time-per-output-token (`tpot`, ms/token) and tokens-per-second for a
/// completed streaming response.
///
/// `tpot` is always returned, defaulting to `0` if `response_tokens` is `0`.
/// `tokens_per_second` is only meaningful when `tpot > 0`; a fast response can make
/// `tpot` round down to `0` (see GitHub issue #999), where `1000 / tpot` would
/// divide by zero, so `checked_div` returns `None` for that case instead.
fn compute_token_throughput(duration_ms: u64, response_tokens: u64) -> (u64, Option<u64>) {
    let tpot = duration_ms.checked_div(response_tokens).unwrap_or(0);
    (tpot, 1000u64.checked_div(tpot))
}

#[cfg(test)]
mod tests {
    use super::{compute_token_throughput, extract_client_credential};

    #[test]
    fn authorization_bearer_strips_prefix() {
        assert_eq!(
            extract_client_credential(Some("Bearer sk-abc"), None),
            Some("sk-abc".to_string())
        );
    }

    #[test]
    fn authorization_raw_token_preserved() {
        // Some clients send the raw token without "Bearer " — accept it.
        assert_eq!(
            extract_client_credential(Some("sk-abc"), None),
            Some("sk-abc".to_string())
        );
    }

    #[test]
    fn x_api_key_used_when_authorization_absent() {
        assert_eq!(
            extract_client_credential(None, Some("sk-ant-api-key")),
            Some("sk-ant-api-key".to_string())
        );
    }

    #[test]
    fn authorization_wins_when_both_present() {
        // If a client is particularly exotic and sends both, prefer the
        // OpenAI-style Authorization header.
        assert_eq!(
            extract_client_credential(Some("Bearer openai-key"), Some("anthropic-key")),
            Some("openai-key".to_string())
        );
    }

    #[test]
    fn returns_none_when_neither_present() {
        assert!(extract_client_credential(None, None).is_none());
    }

    #[test]
    fn empty_and_whitespace_headers_are_ignored() {
        assert!(extract_client_credential(Some(""), None).is_none());
        assert!(extract_client_credential(Some("Bearer "), None).is_none());
        assert!(extract_client_credential(Some("   "), Some("   ")).is_none());
    }

    #[test]
    fn token_throughput_happy_path() {
        // Normal, slower-than-1-token-per-ms case: unchanged arithmetic.
        assert_eq!(compute_token_throughput(1000, 10), (100, Some(10)));
    }

    #[test]
    fn token_throughput_regression_issue_999() {
        // The exact divide-by-zero regression from GitHub issue #999: a fast
        // streaming response produces more tokens than elapsed milliseconds,
        // so tpot truncates to 0. Must not panic, and tpot (0) is still
        // returned so time_per_output_token can still be recorded.
        assert_eq!(compute_token_throughput(790, 982), (0, None));
    }

    #[test]
    fn token_throughput_boundary_tpot_exactly_one() {
        assert_eq!(compute_token_throughput(1, 1), (1, Some(1000)));
    }

    #[test]
    fn token_throughput_zero_duration_does_not_panic() {
        assert_eq!(compute_token_throughput(0, 5), (0, None));
    }

    #[test]
    fn token_throughput_zero_response_tokens_does_not_panic() {
        // Not reachable via the current caller (guarded by response_tokens > 0
        // before the call), but the helper itself must not panic if invoked
        // directly with response_tokens == 0.
        assert_eq!(compute_token_throughput(1000, 0), (0, None));
    }
}

#[cfg(test)]
mod provider_selection_tests {
    use super::{resolve_llm_provider, MISSING_PROVIDER_HINT_ERROR};
    use common::configuration::LlmProvider;
    use common::llm_providers::LlmProviders;

    fn provider(name: &str, default: bool) -> LlmProvider {
        serde_yaml::from_str(&format!(
            "name: {name}\nmodel: {name}\nprovider_interface: openai\ndefault: {default}\n"
        ))
        .expect("valid provider yaml")
    }

    fn providers(with_default: bool) -> LlmProviders {
        LlmProviders::try_from(vec![
            provider("openai/gpt-4o-mini", with_default),
            provider("openai/gpt-4o", false),
        ])
        .expect("valid providers")
    }

    #[test]
    fn hint_selects_named_provider() {
        for require_hint in [false, true] {
            let selection = resolve_llm_provider(
                &providers(true),
                Some("openai/gpt-4o".to_string()),
                require_hint,
            )
            .unwrap();
            assert_eq!(selection.provider.name, "openai/gpt-4o");
            assert!(!selection.used_default_fallback);
        }
    }

    #[test]
    fn missing_hint_falls_back_to_default_when_not_required() {
        let selection = resolve_llm_provider(&providers(true), None, false).unwrap();
        assert_eq!(selection.provider.name, "openai/gpt-4o-mini");
        assert!(selection.used_default_fallback);
    }

    #[test]
    fn missing_hint_is_rejected_when_required() {
        let err = resolve_llm_provider(&providers(true), None, true).unwrap_err();
        assert_eq!(err, MISSING_PROVIDER_HINT_ERROR);
    }

    #[test]
    fn blank_hint_is_treated_as_missing_when_required() {
        for hint in ["", "   "] {
            let err =
                resolve_llm_provider(&providers(true), Some(hint.to_string()), true).unwrap_err();
            assert_eq!(err, MISSING_PROVIDER_HINT_ERROR);
        }
    }

    #[test]
    fn missing_hint_without_default_is_an_error() {
        assert!(resolve_llm_provider(&providers(false), None, false).is_err());
    }
}
