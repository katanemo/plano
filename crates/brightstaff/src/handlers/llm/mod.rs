use bytes::Bytes;
use common::configuration::{FilterPipeline, ModelAlias};
use common::consts::{
    ARCH_IS_STREAMING_HEADER, ARCH_PROVIDER_HINT_HEADER, MODEL_AFFINITY_HEADER, PLANO_CACHE_HEADER,
    PLANO_PREFIX_HASH_HEADER,
};
use common::llm_providers::LlmProviders;
use hermesllm::apis::openai::Message;
use hermesllm::apis::openai_responses::InputParam;
use hermesllm::clients::{SupportedAPIsFromClient, SupportedUpstreamAPIs};
use hermesllm::{ProviderRequest, ProviderRequestType};
use http_body_util::combinators::BoxBody;
use http_body_util::BodyExt;
use hyper::header::{self};
use hyper::{Request, Response, StatusCode};
use opentelemetry::global;
use opentelemetry::trace::get_active_span;
use opentelemetry_http::HeaderInjector;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, info, info_span, warn, Instrument};

pub(crate) mod model_selection;
pub(crate) mod prompt_caching;
pub(crate) mod session_router;

use crate::app_state::AppState;
use crate::handlers::agents::pipeline::PipelineProcessor;
use crate::handlers::extract_request_id;
use crate::handlers::full;
use crate::handlers::routing_budget_request;
use crate::metrics as bs_metrics;
use crate::metrics::labels as metric_labels;
use crate::state::response_state_processor::ResponsesStateProcessor;
use crate::state::{
    extract_input_items, retrieve_and_combine_input, StateStorage, StateStorageError,
};
use crate::streaming::{
    create_streaming_response, create_streaming_response_with_output_filter, truncate_message,
    LlmMetricsCtx, ObservableStreamProcessor, OutputFilterFailure, OutputRefusal, SessionUpdateCtx,
    StreamProcessor, TerminalErrorFormat, OUTPUT_FILTER_DENIED_MESSAGE,
};
use crate::tracing::{
    collect_custom_trace_attributes, llm as tracing_llm, operation_component,
    plano as tracing_plano, set_service_name,
};
use model_selection::router_chat_get_upstream_model;

const PERPLEXITY_PROVIDER_PREFIX: &str = "perplexity/";

pub async fn llm_chat(
    request: Request<hyper::body::Incoming>,
    state: Arc<AppState>,
) -> Result<Response<BoxBody<Bytes, hyper::Error>>, hyper::Error> {
    let request_path = request.uri().path().to_string();
    let request_headers = request.headers().clone();
    let request_id = extract_request_id(&request);
    let custom_attrs =
        collect_custom_trace_attributes(&request_headers, state.span_attributes.as_ref());

    // Create a span with request_id that will be included in all log lines
    let request_span = info_span!(
        "llm",
        component = "llm",
        request_id = %request_id,
        http.method = %request.method(),
        http.path = %request_path,
        llm.model = tracing::field::Empty,
        llm.tools = tracing::field::Empty,
        llm.user_message_preview = tracing::field::Empty,
        llm.temperature = tracing::field::Empty,
    );

    // Execute the rest of the handler inside the span
    llm_chat_inner(
        request,
        state,
        custom_attrs,
        request_id,
        request_path,
        request_headers,
    )
    .instrument(request_span)
    .await
}

async fn llm_chat_inner(
    request: Request<hyper::body::Incoming>,
    state: Arc<AppState>,
    custom_attrs: HashMap<String, String>,
    request_id: String,
    request_path: String,
    mut request_headers: hyper::HeaderMap,
) -> Result<Response<BoxBody<Bytes, hyper::Error>>, hyper::Error> {
    // Set service name for LLM operations
    set_service_name(operation_component::LLM);
    get_active_span(|span| {
        for (key, value) in &custom_attrs {
            span.set_attribute(opentelemetry::KeyValue::new(key.clone(), value.clone()));
        }
    });

    // Stamp the caller identity for downstream exporters (e.g. PostHog
    // `distinct_id`). Sourced from the configured `distinct_id_header`; when the
    // header is absent the event is exported anonymously.
    if let Some(header_name) = state.distinct_id_header.as_deref() {
        if let Some(distinct_id) = request_headers
            .get(header_name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            get_active_span(|span| {
                span.set_attribute(opentelemetry::KeyValue::new(
                    tracing_plano::DISTINCT_ID,
                    distinct_id.to_string(),
                ));
            });
        }
    }

    let explicit_session_id: Option<String> = request_headers
        .get(MODEL_AFFINITY_HEADER)
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string());
    let tenant_id: Option<String> = state
        .orchestrator_service
        .tenant_header()
        .and_then(|hdr| request_headers.get(hdr))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    // `X-Plano-Cache: off` disables implicit pinning + marker injection for one call.
    let cache_off_for_request = request_headers
        .get(PLANO_CACHE_HEADER)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("off"));

    let full_qualified_llm_provider_url = format!("{}{}", state.llm_provider_url, request_path);

    // --- Phase 1: Parse and validate the incoming request ---
    // (Parsing happens before session-key derivation: the implicit affinity key is
    // computed from the request body's stable prompt prefix.)
    let parsed = match parse_and_validate_request(
        request,
        &request_path,
        &state.model_aliases,
        &state.llm_providers,
        state.signals_enabled,
    )
    .await
    {
        Ok(p) => p,
        Err(response) => return Ok(*response),
    };

    let PreparedRequest {
        mut client_request,
        chat_request_bytes,
        model_from_request,
        alias_resolved_model,
        model_name_only,
        is_streaming_request,
        is_responses_api_client,
        messages_for_signals,
        temperature,
        tool_names,
        user_message_preview,
        inline_routing_preferences,
        client_api,
        provider_id,
    } = parsed;

    // Prompt caching is configured once for the whole instance and never influences
    // which model routing selects — it only keeps a conversation on the same
    // model/provider so the upstream prompt cache stays warm across turns. Note:
    // session affinity and pin lookup are derived later (Phase 2a), *after* input
    // filters and Responses-API state merge, so the prefix hash reflects the exact
    // stable prefix sent upstream rather than the pre-filter request body.
    let prompt_caching = state.prompt_caching;

    // Record LLM-specific span attributes
    let span = tracing::Span::current();
    if let Some(temp) = temperature {
        span.record(tracing_llm::TEMPERATURE, tracing::field::display(temp));
    }
    if let Some(tools) = &tool_names {
        let formatted_tools = tools
            .iter()
            .map(|name| format!("{}(...)", name))
            .collect::<Vec<_>>()
            .join("\n");
        span.record(tracing_llm::TOOLS, formatted_tools.as_str());
    }
    if let Some(preview) = &user_message_preview {
        span.record(tracing_llm::USER_MESSAGE_PREVIEW, preview.as_str());
    }

    // --- Phase 1b: Input filter processing for model listener ---
    if let Some(ref input_chain) = state.filter_pipeline.input {
        if !input_chain.is_empty() {
            debug!(input_filters = ?input_chain.filter_ids, "processing model listener input filters");
            let chain = input_chain.to_agent_filter_chain("model_listener");
            let mut pipeline_processor = PipelineProcessor::default();
            match pipeline_processor
                .process_raw_filter_chain(
                    &chat_request_bytes,
                    &chain,
                    &input_chain.agents,
                    &request_headers,
                    &request_path,
                )
                .await
            {
                Ok(filtered_bytes) => {
                    let api_type = SupportedAPIsFromClient::from_endpoint(request_path.as_str())
                        .expect("endpoint validated in parse_and_validate_request");
                    match ProviderRequestType::try_from((&filtered_bytes[..], &api_type)) {
                        Ok(updated_request) => {
                            client_request = updated_request;
                            info!("input filter chain processed successfully");
                        }
                        Err(parse_err) => {
                            warn!(error = %parse_err, "input filter returned invalid request JSON");
                            return Ok(common::errors::BrightStaffError::InvalidRequest(format!(
                                "Input filter returned invalid request: {}",
                                parse_err
                            ))
                            .into_response());
                        }
                    }
                }
                Err(super::agents::pipeline::PipelineError::ClientError {
                    agent,
                    status,
                    body,
                }) => {
                    warn!(agent = %agent, status = %status, body = %body, "client error from filter chain");
                    return Ok(filter_chain_denied_response(&agent, status, &body));
                }
                Err(err) => {
                    warn!(error = %err, "filter chain processing failed");
                    let mut internal_error =
                        Response::new(full(format!("Filter chain processing failed: {}", err)));
                    *internal_error.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                    return Ok(internal_error);
                }
            }
        }
    }

    // Normalize for upstream after input filters
    if let Some(ref client_api_kind) = client_api {
        let upstream_api =
            provider_id.compatible_api_for_client(client_api_kind, is_streaming_request);
        if let Err(e) = client_request.normalize_for_upstream(provider_id, &upstream_api) {
            warn!(
                "request_id={}: normalize_for_upstream failed: {}",
                request_id, e
            );
            let mut bad_request = Response::new(full(e.message));
            *bad_request.status_mut() = StatusCode::BAD_REQUEST;
            return Ok(bad_request);
        }

        // Auto-inject prompt-cache markers (grouped in `prompt_caching`). No-op unless
        // caching is enabled for this request and the model needs explicit markers.
        prompt_caching::inject_cache_markers(
            &mut client_request,
            provider_id,
            &model_name_only,
            &upstream_api,
            &prompt_caching,
            cache_off_for_request,
            &alias_resolved_model,
        );
    }

    // --- Phase 2: Resolve conversation state (v1/responses API) ---
    let state_ctx = match resolve_conversation_state(
        &mut client_request,
        is_responses_api_client,
        &state.state_storage,
        &state.llm_providers,
        &alias_resolved_model,
        &request_path,
        is_streaming_request,
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(response) => return Ok(*response),
    };

    // --- Phase 2a: Session affinity (see `session_router`) ---
    // Derived here, after input filters and Responses-API state merge, so the
    // implicit session key and prefix hash are computed over the exact stable
    // prefix (system + tools + first user message) that is actually sent upstream —
    // the same bytes the provider's prompt cache is keyed on. The prefix hash is
    // derived even when caching is off, so the `x-plano-prefix-hash` RING_HASH
    // replica-stickiness header still works.
    let routing_budget =
        routing_budget_request::routing_budget_for_request(state.routing_budget, &request_headers);
    // Derive the implicit session key when either prompt-caching affinity or the
    // routing budget is active — the budget needs a session anchor even with caching off.
    // Routing preferences need one too: they let the router dispatch somewhere other than
    // the model the client named, and later non-user turns have to be able to replay
    // that choice (see `session_router::reuse_prior_decision`).
    let routing_can_override_model = inline_routing_preferences.is_some()
        || state.orchestrator_service.has_routing_preferences();
    let implicit_affinity_enabled = prompt_caching.session_affinity
        || routing_budget.is_some()
        || (state.route_on_user_only && routing_can_override_model);
    let request_messages = client_request.get_messages();
    let session_router::SessionResolution {
        request_prefix_hash,
        session_id,
    } = session_router::resolve_session(
        explicit_session_id,
        &request_messages,
        tool_names.as_deref(),
        tenant_id.as_deref(),
        implicit_affinity_enabled,
        cache_off_for_request,
    );

    // Record session id on the LLM span for the observability console.
    if let Some(ref sid) = session_id {
        get_active_span(|span| {
            span.set_attribute(opentelemetry::KeyValue::new(
                tracing_plano::SESSION_ID,
                sid.clone(),
            ));
        });
    }

    // Serialize request for upstream BEFORE router consumes it
    let client_request_bytes_for_upstream: Bytes =
        match ProviderRequestType::to_bytes(&client_request) {
            Ok(bytes) => bytes.into(),
            Err(err) => {
                warn!(error = %err, "failed to serialize request for upstream");
                let mut r = Response::new(full(format!("Failed to serialize request: {}", err)));
                *r.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                return Ok(r);
            }
        };

    // Context size for the switch-cost estimate, computed before the router consumes
    // the request. Compute canonical baseline tokens whenever session_id is present so
    // response-side usage can refine empirical cross-model tokenizer scales.
    let baseline_tokens: u64 = if session_id.is_some() {
        session_router::baseline_context_tokens(&request_messages)
    } else {
        0
    };
    let context_tokens: u64 = if session_id.is_some() && routing_budget.is_some() {
        if common::tokenizer::has_dedicated_tokenizer(&model_name_only) {
            session_router::actual_context_tokens(&request_messages, &model_name_only)
        } else {
            baseline_tokens
        }
    } else {
        0
    };

    // --- Phase 3: Route the request (quality), then apply the session-cache decision ---
    // Routing stays cache-blind: the quality router always picks a candidate. The
    // session router then honors it or sticks to the warm anchor (see `session_router`).
    //
    // Opt-in (`routing.route_on_user_only`): routing runs only on a trailing user
    // message. Tool results and other non-user tails replay the prior decision.
    let loop_reuse =
        if session_router::should_reuse_prior_decision(state.route_on_user_only, &request_messages)
        {
            session_router::reuse_prior_decision(
                &state.orchestrator_service,
                session_id.as_deref(),
                tenant_id.as_deref(),
                request_prefix_hash,
                &alias_resolved_model,
            )
            .await
        } else {
            None
        };

    let (candidate_model, candidate_route) = match loop_reuse {
        Some(reuse) => {
            debug!(
                model = %reuse.model,
                "not a user turn — replaying the prior model instead of re-routing"
            );
            bs_metrics::record_routing_skip(metric_labels::ROUTING_SKIP_NOT_USER_TURN);
            get_active_span(|span| {
                span.set_attribute(opentelemetry::KeyValue::new(
                    tracing_plano::ROUTING_SKIPPED,
                    metric_labels::ROUTING_SKIP_NOT_USER_TURN,
                ));
            });
            (reuse.model, reuse.route_name)
        }
        None => {
            let routing_span = info_span!(
                "routing",
                component = "routing",
                http.method = "POST",
                http.target = %request_path,
                model.requested = %model_from_request,
                model.alias_resolved = %alias_resolved_model,
                route.selected_model = tracing::field::Empty,
                routing.determination_ms = tracing::field::Empty,
            );
            let routing_result = match async {
                set_service_name(operation_component::ROUTING);
                router_chat_get_upstream_model(
                    Arc::clone(&state.orchestrator_service),
                    client_request,
                    &request_path,
                    &request_id,
                    inline_routing_preferences,
                )
                .await
            }
            .instrument(routing_span)
            .await
            {
                Ok(result) => result,
                Err(err) => {
                    let mut internal_error = Response::new(full(err.message));
                    *internal_error.status_mut() = err.status_code;
                    return Ok(internal_error);
                }
            };

            let candidate_model = if routing_result.model_name != "none" {
                routing_result.model_name
            } else {
                alias_resolved_model.clone()
            };
            (candidate_model, routing_result.route_name)
        }
    };

    let candidate_context_tokens = if session_id.is_some() && routing_budget.is_some() {
        session_router::candidate_context_tokens_for_model(&request_messages, &candidate_model)
    } else {
        None
    };

    let decision = session_router::route(
        &state.orchestrator_service,
        routing_budget.as_ref(),
        session_router::RouteFacts {
            session_id: session_id.as_deref(),
            tenant_id: tenant_id.as_deref(),
            prefix_hash: request_prefix_hash,
            context_tokens,
            candidate_context_tokens,
            candidate_model: &candidate_model,
            candidate_route: candidate_route.as_deref(),
            requested_model: &alias_resolved_model,
        },
    )
    .await;

    let resolved_model = decision.model;
    let resolved_route_name = decision.route_name;

    // Record route name on the LLM span (only when a real route was produced).
    if let Some(ref rn) = resolved_route_name {
        if !rn.is_empty() && rn != "none" {
            get_active_span(|span| {
                span.set_attribute(opentelemetry::KeyValue::new(
                    tracing_plano::ROUTE_NAME,
                    rn.clone(),
                ));
            });
        }
    }

    tracing::Span::current().record(tracing_llm::MODEL_NAME, resolved_model.as_str());

    // Record the provider (derived from the `provider/model` prefix) so
    // observability exporters can populate provider fields (e.g. PostHog
    // `$ai_provider`).
    let (resolved_provider, _) = bs_metrics::split_provider_model(&resolved_model);
    if resolved_provider != "unknown" {
        get_active_span(|span| {
            span.set_attribute(opentelemetry::KeyValue::new(
                tracing_llm::PROVIDER,
                resolved_provider.to_string(),
            ));
        });
    }

    // Resolve the dispatched model's catalog rates now (this side is async; the
    // response path that prices the turn is synchronous). `None` when no cost feed is
    // configured → no per-request/session cost is computed.
    let cost_rates = if session_id.is_some() {
        state
            .orchestrator_service
            .model_rates(&resolved_model)
            .await
    } else {
        None
    };
    let cache_read_discount = routing_budget
        .as_ref()
        .map(|b| b.cache_read_discount)
        .unwrap_or(common::configuration::DEFAULT_CACHE_READ_DISCOUNT);

    // Response-side refresh: update `last_used` + the context-size estimate from the
    // real response. The routing decision itself was already persisted by `route()`.
    let session_update_ctx: Option<SessionUpdateCtx> =
        session_id.as_ref().map(|sid| SessionUpdateCtx {
            orchestrator: Arc::clone(&state.orchestrator_service),
            session_id: sid.clone(),
            tenant_id: tenant_id.clone(),
            anchor_model: resolved_model.clone(),
            default_model: decision.default_model.clone(),
            requested_model: decision.requested_model.clone(),
            route_name: resolved_route_name.clone(),
            prefix_hash: request_prefix_hash,
            baseline_usd: decision.baseline_usd,
            switch_spend_usd: decision.switch_spend_usd,
            switches: decision.switches,
            history: decision.history.clone(),
            session_cost_usd: decision.session_cost_usd,
            cost_rates,
            cache_read_discount,
            context_tokens: decision.cached_tokens,
            baseline_tokens,
            gc_ttl: decision.gc_ttl,
        });

    // Forward the prefix hash so self-hosted multi-replica backends can do
    // KV-aware replica stickiness (consistent-hash on this header at the
    // cluster layer).
    if let Some(hash) = request_prefix_hash {
        if let Ok(val) = header::HeaderValue::from_str(&format!("{hash:016x}")) {
            request_headers.insert(
                header::HeaderName::from_static(PLANO_PREFIX_HASH_HEADER),
                val,
            );
        }
    }

    // --- Phase 4: Forward to upstream and stream back ---
    send_upstream(
        &state.http_client,
        &full_qualified_llm_provider_url,
        &mut request_headers,
        client_request_bytes_for_upstream,
        &model_from_request,
        &alias_resolved_model,
        &resolved_model,
        &model_name_only,
        &request_path,
        is_streaming_request,
        messages_for_signals,
        state_ctx,
        state.state_storage.clone(),
        request_id,
        &state.filter_pipeline,
        session_update_ctx,
    )
    .await
}

// ---------------------------------------------------------------------------
// Phase 1 — Parse & validate the incoming request
// ---------------------------------------------------------------------------

/// All pre-validated request data extracted from the raw HTTP request.
struct PreparedRequest {
    client_request: ProviderRequestType,
    chat_request_bytes: Bytes,
    model_from_request: String,
    alias_resolved_model: String,
    model_name_only: String,
    is_streaming_request: bool,
    is_responses_api_client: bool,
    messages_for_signals: Option<Vec<Message>>,
    temperature: Option<f32>,
    tool_names: Option<Vec<String>>,
    user_message_preview: Option<String>,
    inline_routing_preferences: Option<Vec<common::configuration::TopLevelRoutingPreference>>,
    client_api: Option<SupportedAPIsFromClient>,
    provider_id: hermesllm::ProviderId,
}

/// Parse the body, resolve the model alias, and validate the model exists.
///
/// Returns `Err(Response)` for early-exit error responses (400 etc.).
async fn parse_and_validate_request(
    request: Request<hyper::body::Incoming>,
    request_path: &str,
    model_aliases: &Option<HashMap<String, ModelAlias>>,
    llm_providers: &Arc<RwLock<LlmProviders>>,
    signals_enabled: bool,
) -> Result<PreparedRequest, Box<Response<BoxBody<Bytes, hyper::Error>>>> {
    let raw_bytes = request
        .collect()
        .await
        .map_err(|_| {
            let mut r = Response::new(full("Failed to read request body"));
            *r.status_mut() = StatusCode::BAD_REQUEST;
            Box::new(r)
        })?
        .to_bytes();

    debug!(
        body = %String::from_utf8_lossy(&raw_bytes),
        "request body received"
    );

    // Extract routing_preferences from request body if present
    let (chat_request_bytes, inline_routing_preferences) =
        crate::handlers::routing_service::extract_routing_policy(&raw_bytes).map_err(|err| {
            warn!(error = %err, "failed to parse request JSON");
            let mut r = Response::new(full(format!("Failed to parse request: {}", err)));
            *r.status_mut() = StatusCode::BAD_REQUEST;
            Box::new(r)
        })?;

    let api_type = SupportedAPIsFromClient::from_endpoint(request_path).ok_or_else(|| {
        warn!(path = %request_path, "unsupported endpoint");
        let mut r = Response::new(full(format!("Unsupported endpoint: {}", request_path)));
        *r.status_mut() = StatusCode::BAD_REQUEST;
        Box::new(r)
    })?;

    let mut client_request = ProviderRequestType::try_from((&chat_request_bytes[..], &api_type))
        .map_err(|err| {
            warn!(error = %err, "failed to parse request as ProviderRequestType");
            let mut r = Response::new(full(format!("Failed to parse request: {}", err)));
            *r.status_mut() = StatusCode::BAD_REQUEST;
            Box::new(r)
        })?;

    let is_responses_api_client =
        matches!(api_type, SupportedAPIsFromClient::OpenAIResponsesAPI(_));
    let client_api = Some(api_type);

    let model_from_request = client_request.model().to_string();
    let temperature = client_request.get_temperature();
    let is_streaming_request = client_request.is_streaming();
    let alias_resolved_model = resolve_model_alias(&model_from_request, model_aliases);
    let (provider_id, _, _) = get_provider_info(llm_providers, &alias_resolved_model).await;

    // Validate model exists in configuration
    if llm_providers
        .read()
        .await
        .get(&alias_resolved_model)
        .is_none()
    {
        let err_msg = format!(
            "Model '{}' not found in configured providers",
            alias_resolved_model
        );
        warn!(model = %alias_resolved_model, "model not found in configured providers");
        let mut r = Response::new(full(err_msg));
        *r.status_mut() = StatusCode::BAD_REQUEST;
        return Err(Box::new(r));
    }

    // Strip provider prefix for upstream (e.g. "openai/gpt-4" → "gpt-4")
    let model_name_only = alias_resolved_model
        .split_once('/')
        .map(|(_, model)| model.to_string())
        .unwrap_or_else(|| alias_resolved_model.clone());

    // Extract span attributes and messages before mutating client_request
    let tool_names = client_request.get_tool_names();
    let user_message_preview = client_request
        .get_recent_user_message()
        .map(|msg| truncate_message(&msg, 50));
    let messages_for_signals = if signals_enabled {
        Some(client_request.get_messages())
    } else {
        None
    };

    // Set the upstream model name and strip routing metadata
    client_request.set_model(model_name_only.clone());
    if client_request.remove_metadata_key("archgw_preference_config") {
        debug!("removed archgw_preference_config from metadata");
    }
    if client_request.remove_metadata_key("plano_preference_config") {
        debug!("removed plano_preference_config from metadata");
    }

    Ok(PreparedRequest {
        client_request,
        chat_request_bytes,
        model_from_request,
        alias_resolved_model,
        model_name_only,
        is_streaming_request,
        is_responses_api_client,
        messages_for_signals,
        temperature,
        tool_names,
        user_message_preview,
        inline_routing_preferences,
        client_api,
        provider_id,
    })
}

// ---------------------------------------------------------------------------
// Phase 2 — Resolve conversation state (v1/responses API)
// ---------------------------------------------------------------------------

/// Holds the state management context resolved from a v1/responses request.
struct ConversationStateContext {
    should_manage_state: bool,
    original_input_items: Vec<hermesllm::apis::openai_responses::InputItem>,
}

/// If the client uses the v1/responses API and the upstream provider doesn't
/// support it natively, we manage conversation state ourselves.
///
/// This resolves `previous_response_id`, merges conversation history, and
/// updates the request in place.
///
/// Returns `Err(Response)` for early-exit (e.g. 409 Conflict).
async fn resolve_conversation_state(
    client_request: &mut ProviderRequestType,
    is_responses_api_client: bool,
    state_storage: &Option<Arc<dyn StateStorage>>,
    llm_providers: &Arc<RwLock<LlmProviders>>,
    alias_resolved_model: &str,
    request_path: &str,
    is_streaming_request: bool,
) -> Result<ConversationStateContext, Box<Response<BoxBody<Bytes, hyper::Error>>>> {
    if !is_responses_api_client {
        return Ok(ConversationStateContext {
            should_manage_state: false,
            original_input_items: Vec::new(),
        });
    }

    let (responses_req, state_store) = match (client_request, state_storage) {
        (ProviderRequestType::ResponsesAPIRequest(ref mut req), Some(store)) => (req, store),
        _ => {
            return Ok(ConversationStateContext {
                should_manage_state: false,
                original_input_items: Vec::new(),
            });
        }
    };

    let mut original_input_items = extract_input_items(&responses_req.input);

    // Check whether the upstream supports v1/responses natively
    let upstream_path = get_upstream_path(
        llm_providers,
        alias_resolved_model,
        request_path,
        alias_resolved_model,
        is_streaming_request,
    )
    .await;

    let upstream_api = SupportedUpstreamAPIs::from_endpoint(&upstream_path);
    let should_manage_state = !matches!(
        upstream_api,
        Some(SupportedUpstreamAPIs::OpenAIResponsesAPI(_))
    );

    if !should_manage_state {
        debug!("upstream supports ResponsesAPI natively");
        return Ok(ConversationStateContext {
            should_manage_state: false,
            original_input_items,
        });
    }

    // Retrieve and combine conversation history if previous_response_id exists
    if let Some(ref prev_resp_id) = responses_req.previous_response_id {
        match retrieve_and_combine_input(state_store.clone(), prev_resp_id, original_input_items)
            .await
        {
            Ok(combined_input) => {
                responses_req.input = InputParam::Items(combined_input.clone());
                original_input_items = combined_input;
                info!(
                    items = original_input_items.len(),
                    "updated request with conversation history"
                );
            }
            Err(StateStorageError::NotFound(_)) => {
                warn!(previous_response_id = %prev_resp_id, "previous response_id not found");
                let err_msg = format!(
                    "Conversation state not found for previous_response_id: {}",
                    prev_resp_id
                );
                let mut r = Response::new(full(err_msg));
                *r.status_mut() = StatusCode::CONFLICT;
                return Err(Box::new(r));
            }
            Err(e) => {
                warn!(
                    previous_response_id = %prev_resp_id,
                    error = %e,
                    "failed to retrieve conversation state"
                );
                // Restore original_input_items since we passed ownership
                original_input_items = extract_input_items(&responses_req.input);
            }
        }
    }

    Ok(ConversationStateContext {
        should_manage_state,
        original_input_items,
    })
}

// ---------------------------------------------------------------------------
// Phase 4 — Forward to upstream and stream the response back
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn send_upstream(
    http_client: &reqwest::Client,
    upstream_url: &str,
    request_headers: &mut hyper::HeaderMap,
    body: bytes::Bytes,
    model_from_request: &str,
    alias_resolved_model: &str,
    resolved_model: &str,
    model_name_only: &str,
    request_path: &str,
    is_streaming_request: bool,
    messages_for_signals: Option<Vec<Message>>,
    state_ctx: ConversationStateContext,
    state_storage: Option<Arc<dyn StateStorage>>,
    request_id: String,
    filter_pipeline: &Arc<FilterPipeline>,
    session_update_ctx: Option<SessionUpdateCtx>,
) -> Result<Response<BoxBody<Bytes, hyper::Error>>, hyper::Error> {
    let span_name = if model_from_request == resolved_model {
        format!("POST {} {}", request_path, resolved_model)
    } else {
        format!(
            "POST {} {} -> {}",
            request_path, model_from_request, resolved_model
        )
    };
    get_active_span(|span| {
        span.update_name(span_name.clone());
    });

    debug!(
        url = %upstream_url,
        provider_hint = %resolved_model,
        upstream_model = %model_name_only,
        "Routing to upstream"
    );

    if let Ok(val) = header::HeaderValue::from_str(resolved_model) {
        request_headers.insert(ARCH_PROVIDER_HINT_HEADER, val);
    }
    request_headers.insert(
        header::HeaderName::from_static(ARCH_IS_STREAMING_HEADER),
        header::HeaderValue::from_static(if is_streaming_request {
            "true"
        } else {
            "false"
        }),
    );
    request_headers.remove(header::CONTENT_LENGTH);
    // Output filters read the raw response bytes, so ask the internal egress hop for identity
    // encoding (the model listener's decompressor always advertises gzip/br here). A filter that
    // cannot read compressed bytes would otherwise pass them through unredacted. The model
    // listener's Envoy compressor still compresses the response for the client.
    if filter_pipeline.has_output_filters() {
        request_headers.remove(header::ACCEPT_ENCODING);
    }

    // Inject current span's trace context so upstream spans are children of plano(llm)
    global::get_text_map_propagator(|propagator| {
        let cx = tracing_opentelemetry::OpenTelemetrySpanExt::context(&tracing::Span::current());
        propagator.inject_context(&cx, &mut HeaderInjector(request_headers));
    });

    let request_start_time = std::time::Instant::now();

    // Labels for LLM upstream metrics. We prefer `resolved_model` (post-routing)
    // and derive the provider from its `provider/model` prefix. This matches the
    // same model id the cost/latency router keys off.
    let (metric_provider_raw, metric_model_raw) = bs_metrics::split_provider_model(resolved_model);
    let metric_provider = metric_provider_raw.to_string();
    let metric_model = metric_model_raw.to_string();

    let llm_response = match http_client
        .post(upstream_url)
        .headers(request_headers.clone())
        .body(body)
        .send()
        .await
    {
        Ok(res) => res,
        Err(err) => {
            let err_class = bs_metrics::llm_error_class_from_reqwest(&err);
            bs_metrics::record_llm_upstream(
                &metric_provider,
                &metric_model,
                0,
                err_class,
                request_start_time.elapsed(),
            );
            let err_msg = format!("Failed to send request: {}", err);
            let mut internal_error = Response::new(full(err_msg));
            *internal_error.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            return Ok(internal_error);
        }
    };

    // Propagate upstream headers and status
    let response_headers = llm_response.headers().clone();
    let upstream_status = llm_response.status();

    // Upstream routers (e.g. DigitalOcean Gradient) may return an
    // `x-model-router-selected-route` header indicating which task-level
    // route the request was classified into (e.g. "Code Generation"). Surface
    // it as `plano.route.name` so the obs console's Route hit % panel can
    // show the breakdown even when Plano's own orchestrator wasn't in the
    // routing path. Any value from Plano's orchestrator already set earlier
    // takes precedence — this only fires when the span doesn't already have
    // a route name.
    if let Some(upstream_route) = response_headers
        .get("x-model-router-selected-route")
        .and_then(|v| v.to_str().ok())
    {
        if !upstream_route.is_empty() {
            get_active_span(|span| {
                span.set_attribute(opentelemetry::KeyValue::new(
                    crate::tracing::plano::ROUTE_NAME,
                    upstream_route.to_string(),
                ));
            });
        }
    }
    // Record the upstream HTTP status on the span for the obs console.
    get_active_span(|span| {
        span.set_attribute(opentelemetry::KeyValue::new(
            crate::tracing::http::STATUS_CODE,
            upstream_status.as_u16() as i64,
        ));
    });

    let mut response = Response::builder().status(upstream_status);
    if let Some(headers) = response.headers_mut() {
        for (name, value) in response_headers.iter() {
            headers.insert(name, value.clone());
        }
        // A filtered (or cut-off) body no longer has the upstream length.
        if filter_pipeline.has_output_filters() {
            headers.remove(header::CONTENT_LENGTH);
        }
    }

    let byte_stream = llm_response.bytes_stream();

    // Create base processor for metrics and tracing
    let mut base_processor = ObservableStreamProcessor::new(
        operation_component::LLM,
        span_name,
        request_start_time,
        messages_for_signals,
    )
    .with_llm_metrics(LlmMetricsCtx {
        provider: metric_provider.clone(),
        model: metric_model.clone(),
        upstream_status: upstream_status.as_u16(),
    });
    // Only refresh the session binding for successful responses — errors carry no
    // usage block and shouldn't reset the warmth clock.
    if upstream_status.is_success() {
        if let Some(update_ctx) = session_update_ctx {
            base_processor = base_processor.with_session_update(update_ctx);
        }
    }

    let output_filter_request_headers = if filter_pipeline.has_output_filters() {
        Some(request_headers.clone())
    } else {
        None
    };

    // Pick the right processor: state-aware if needed, otherwise base metrics-only.
    let processor: Box<dyn StreamProcessor> = if let (true, false, Some(state_store)) = (
        state_ctx.should_manage_state,
        state_ctx.original_input_items.is_empty(),
        state_storage,
    ) {
        let content_encoding = response_headers
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        Box::new(ResponsesStateProcessor::new(
            base_processor,
            state_store,
            state_ctx.original_input_items,
            alias_resolved_model.to_string(),
            resolved_model.to_string(),
            is_streaming_request,
            false,
            content_encoding,
            request_id,
        ))
    } else {
        Box::new(base_processor)
    };

    let streaming_response = if let (Some(output_chain), Some(filter_headers)) = (
        filter_pipeline.output.as_ref().filter(|c| !c.is_empty()),
        output_filter_request_headers,
    ) {
        let error_format = TerminalErrorFormat::for_response(
            response_headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            is_streaming_request && upstream_status.is_success(),
            request_path,
        );
        match create_streaming_response_with_output_filter(
            byte_stream,
            processor,
            output_chain.clone(),
            filter_headers,
            request_path.to_string(),
            error_format,
        )
        .await
        {
            Ok(streaming_response) => streaming_response,
            Err(refusal) => {
                let error_response = output_refusal_response(&refusal);
                get_active_span(|span| {
                    span.set_attribute(opentelemetry::KeyValue::new(
                        crate::tracing::http::STATUS_CODE,
                        error_response.status().as_u16() as i64,
                    ));
                    span.set_status(opentelemetry::trace::Status::error(match refusal {
                        OutputRefusal::Filter(_) => "output filter refused the response",
                        OutputRefusal::UpstreamIncomplete => "upstream response incomplete",
                    }));
                });
                return Ok(error_response);
            }
        }
    } else {
        create_streaming_response(byte_stream, processor)
    };

    match response.body(streaming_response.body) {
        Ok(response) => Ok(response),
        Err(err) => {
            let err_msg = format!("Failed to create response: {}", err);
            let mut internal_error = Response::new(full(err_msg));
            *internal_error.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            Ok(internal_error)
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The response for a filter that denied a request or response (HTTP 4xx). Input and output
/// filter denials share this shape.
fn filter_chain_denied_response(
    agent: &str,
    status: u16,
    body: &str,
) -> Response<BoxBody<Bytes, hyper::Error>> {
    let error_json = serde_json::json!({
        "error": "FilterChainError",
        "agent": agent,
        "status": status,
        "agent_response": body
    });
    let mut error_response = Response::new(full(error_json.to_string()));
    *error_response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    error_response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    error_response
}

/// The response sent instead of the upstream one when it cannot be delivered with output filters.
fn output_refusal_response(refusal: &OutputRefusal) -> Response<BoxBody<Bytes, hyper::Error>> {
    match refusal {
        OutputRefusal::Filter(failure) => output_filter_error_response(failure),
        OutputRefusal::UpstreamIncomplete => {
            let error_json = serde_json::json!({
                "error": "UpstreamError",
                "message": "upstream response ended before it was complete"
            });
            let mut error_response = Response::new(full(error_json.to_string()));
            *error_response.status_mut() = StatusCode::BAD_GATEWAY;
            error_response.headers_mut().insert(
                hyper::header::CONTENT_TYPE,
                hyper::header::HeaderValue::from_static("application/json"),
            );
            error_response
        }
    }
}

/// The response sent instead of the upstream one when the output filter chain refuses it before
/// anything was sent. Unlike on the input side, neither the filter's response body nor the error
/// detail is echoed: both can contain the model output that was being filtered (a 4xx from a
/// filter framework often echoes its input).
fn output_filter_error_response(
    failure: &OutputFilterFailure,
) -> Response<BoxBody<Bytes, hyper::Error>> {
    match failure {
        OutputFilterFailure::Denied { agent, status, .. } => {
            let mut error_response =
                filter_chain_denied_response(agent, *status, OUTPUT_FILTER_DENIED_MESSAGE);
            // A denial is deterministic; don't let SDKs re-run the LLM call (they retry 408/409/429).
            error_response.headers_mut().insert(
                header::HeaderName::from_static("x-should-retry"),
                header::HeaderValue::from_static("false"),
            );
            error_response
        }
        OutputFilterFailure::Failed { .. } => {
            let error_json = serde_json::json!({
                "error": "FilterChainError",
                "message": "output filter chain failed"
            });
            let mut error_response = Response::new(full(error_json.to_string()));
            *error_response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            error_response.headers_mut().insert(
                hyper::header::CONTENT_TYPE,
                hyper::header::HeaderValue::from_static("application/json"),
            );
            error_response
        }
    }
}

/// Resolves model aliases by looking up the requested model in the model_aliases map.
/// Returns the target model if an alias is found, otherwise returns the original model.
pub(crate) fn resolve_model_alias(
    model_from_request: &str,
    model_aliases: &Option<HashMap<String, ModelAlias>>,
) -> String {
    if let Some(aliases) = model_aliases.as_ref() {
        if let Some(model_alias) = aliases.get(model_from_request) {
            debug!(
                "Model Alias: 'From {}' -> 'To {}'",
                model_from_request, model_alias.target
            );
            return model_alias.target.clone();
        }
    }
    model_from_request.to_string()
}

/// Calculates the upstream path for the provider based on the model name.
async fn get_upstream_path(
    llm_providers: &Arc<RwLock<LlmProviders>>,
    model_name: &str,
    request_path: &str,
    resolved_model: &str,
    is_streaming: bool,
) -> String {
    let (provider_id, base_url_path_prefix, use_unversioned_paths) =
        get_provider_info(llm_providers, model_name).await;

    let Some(client_api) = SupportedAPIsFromClient::from_endpoint(request_path) else {
        return request_path.to_string();
    };

    client_api.target_endpoint_for_provider(
        &provider_id,
        request_path,
        resolved_model,
        is_streaming,
        base_url_path_prefix.as_deref(),
        use_unversioned_paths,
    )
}

/// Helper to get provider info (ProviderId and base_url_path_prefix).
async fn get_provider_info(
    llm_providers: &Arc<RwLock<LlmProviders>>,
    model_name: &str,
) -> (hermesllm::ProviderId, Option<String>, bool) {
    let providers_lock = llm_providers.read().await;

    if let Some(provider) = providers_lock.get(model_name) {
        let provider_id = provider.provider_interface.to_provider_id();
        let prefix = provider.base_url_path_prefix.clone();
        let use_unversioned_paths = provider.name.starts_with(PERPLEXITY_PROVIDER_PREFIX);
        return (provider_id, prefix, use_unversioned_paths);
    }

    if let Some(provider) = providers_lock.default() {
        let provider_id = provider.provider_interface.to_provider_id();
        let prefix = provider.base_url_path_prefix.clone();
        let use_unversioned_paths = provider.name.starts_with(PERPLEXITY_PROVIDER_PREFIX);
        (provider_id, prefix, use_unversioned_paths)
    } else {
        warn!("No default provider found, falling back to OpenAI");
        (hermesllm::ProviderId::OpenAI, None, false)
    }
}

#[cfg(test)]
mod tests {
    use super::{get_provider_info, get_upstream_path};
    use common::configuration::{LlmProvider, LlmProviderType};
    use common::llm_providers::LlmProviders;
    use hermesllm::apis::OpenAIApi;
    use hermesllm::clients::SupportedAPIsFromClient;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    fn build_provider(name: &str, model: &str) -> LlmProvider {
        LlmProvider {
            name: name.to_string(),
            provider_interface: LlmProviderType::OpenAI,
            access_key: Some("test_key".to_string()),
            model: Some(model.to_string()),
            default: Some(false),
            ..Default::default()
        }
    }

    fn providers_lock(providers: Vec<LlmProvider>) -> Arc<RwLock<LlmProviders>> {
        Arc::new(RwLock::new(
            LlmProviders::try_from(providers).expect("test providers should be valid"),
        ))
    }

    #[tokio::test]
    async fn test_get_provider_info_marks_perplexity_as_unversioned() {
        let providers = providers_lock(vec![build_provider("perplexity/sonar-pro", "sonar-pro")]);

        let (provider_id, prefix, use_unversioned_paths) =
            get_provider_info(&providers, "perplexity/sonar-pro").await;

        assert_eq!(provider_id, hermesllm::ProviderId::OpenAI);
        assert_eq!(prefix, None);
        assert!(use_unversioned_paths);
    }

    #[tokio::test]
    async fn test_get_upstream_path_for_perplexity_uses_unversioned_chat_endpoint() {
        let providers = providers_lock(vec![build_provider("perplexity/sonar-pro", "sonar-pro")]);

        let upstream_path = get_upstream_path(
            &providers,
            "perplexity/sonar-pro",
            "/v1/chat/completions",
            "sonar-pro",
            false,
        )
        .await;

        assert_eq!(upstream_path, "/chat/completions");
    }

    #[tokio::test]
    async fn test_get_upstream_path_for_non_perplexity_keeps_v1_chat_endpoint() {
        let providers = providers_lock(vec![build_provider("openai/gpt-4o-mini", "gpt-4o-mini")]);

        let upstream_path = get_upstream_path(
            &providers,
            "openai/gpt-4o-mini",
            "/v1/chat/completions",
            "gpt-4o-mini",
            false,
        )
        .await;

        assert_eq!(upstream_path, "/v1/chat/completions");
    }

    #[tokio::test]
    async fn test_perplexity_with_and_without_versioning_paths() {
        let providers = providers_lock(vec![build_provider("perplexity/sonar-pro", "sonar-pro")]);

        // This is the path Plano should use for Perplexity (works).
        let success_path = get_upstream_path(
            &providers,
            "perplexity/sonar-pro",
            "/v1/chat/completions",
            "sonar-pro",
            false,
        )
        .await;
        assert_eq!(success_path, "/chat/completions");

        // This is the generic OpenAI default path; for Perplexity this would 404.
        let fail_path = SupportedAPIsFromClient::OpenAIChatCompletions(OpenAIApi::ChatCompletions)
            .target_endpoint_for_provider(
                &hermesllm::ProviderId::OpenAI,
                "/v1/chat/completions",
                "sonar-pro",
                false,
                None,
                false,
            );
        assert_eq!(fail_path, "/v1/chat/completions");
        assert_ne!(success_path, fail_path);
    }
}

#[cfg(test)]
mod output_filter_response_tests {
    use super::output_filter_error_response;
    use crate::streaming::{OutputFilterFailure, OUTPUT_FILTER_DENIED_MESSAGE};
    use http_body_util::BodyExt;
    use hyper::StatusCode;

    async fn body_json(
        response: hyper::Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>>,
    ) -> (StatusCode, Option<String>, serde_json::Value) {
        let status = response.status();
        let content_type = response
            .headers()
            .get(hyper::header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            content_type,
            serde_json::from_slice(&bytes).unwrap(),
        )
    }

    #[tokio::test]
    async fn denied_keeps_input_filter_shape_without_echoing_the_filter_body() {
        let response = output_filter_error_response(&OutputFilterFailure::Denied {
            agent: "output_redactor".to_string(),
            status: 403,
            body: "matched SECRET_TOKEN".to_string(),
        });
        assert_eq!(
            response
                .headers()
                .get("x-should-retry")
                .map(|v| v.to_str().unwrap()),
            Some("false")
        );
        let (status, content_type, json) = body_json(response).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(content_type.as_deref(), Some("application/json"));
        assert_eq!(
            json,
            serde_json::json!({
                "error": "FilterChainError",
                "agent": "output_redactor",
                "status": 403,
                "agent_response": OUTPUT_FILTER_DENIED_MESSAGE
            })
        );
    }

    #[tokio::test]
    async fn failed_is_a_generic_500() {
        let response = output_filter_error_response(&OutputFilterFailure::Failed {
            error: "Server error from agent 'x' (HTTP 500): SECRET_TOKEN".to_string(),
        });
        let (status, _, json) = body_json(response).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(json["error"], "FilterChainError");
        assert!(!json.to_string().contains("SECRET_TOKEN"));
    }

    mod send_upstream_with_output_filters {
        use super::super::{send_upstream, ConversationStateContext};
        use common::configuration::{Agent, FilterPipeline, ResolvedFilterChain};
        use http_body_util::BodyExt;
        use hyper::StatusCode;
        use mockito::{Matcher, Server};
        use std::collections::HashMap;
        use std::sync::Arc;

        const PATH: &str = "/v1/chat/completions";

        fn pipeline(filter_url: String) -> Arc<FilterPipeline> {
            let agent = Agent {
                id: "output_redactor".to_string(),
                transport: None,
                tool: None,
                url: filter_url,
                agent_type: Some("http".to_string()),
            };
            Arc::new(FilterPipeline {
                input: None,
                output: Some(ResolvedFilterChain {
                    filter_ids: vec![agent.id.clone()],
                    agents: HashMap::from([(agent.id.clone(), agent)]),
                }),
            })
        }

        async fn call(
            upstream: &mockito::ServerGuard,
            filters: &Arc<FilterPipeline>,
        ) -> hyper::Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>>
        {
            let mut headers = hyper::HeaderMap::new();
            headers.insert("accept-encoding", "gzip, br".parse().unwrap());
            send_upstream(
                &reqwest::Client::new(),
                &format!("{}{}", upstream.url(), PATH),
                &mut headers,
                bytes::Bytes::from_static(b"{}"),
                "gpt-4o-mini",
                "gpt-4o-mini",
                "gpt-4o-mini",
                "gpt-4o-mini",
                PATH,
                false,
                None,
                ConversationStateContext {
                    should_manage_state: false,
                    original_input_items: Vec::new(),
                },
                None,
                "test-request".to_string(),
                filters,
                None,
            )
            .await
            .unwrap()
        }

        async fn upstream_returning(body: &'static str) -> (mockito::ServerGuard, mockito::Mock) {
            let mut upstream = Server::new_async().await;
            let mock = upstream
                .mock("POST", PATH)
                .match_header("accept-encoding", Matcher::Missing)
                .with_header("content-type", "application/json")
                .with_body(body)
                .create_async()
                .await;
            (upstream, mock)
        }

        #[tokio::test]
        async fn denial_returns_the_filter_status_and_none_of_the_upstream_body() {
            let (upstream, upstream_mock) = upstream_returning(r#"{"x":"SECRET_TOKEN"}"#).await;
            let mut filter = Server::new_async().await;
            filter
                .mock("POST", PATH)
                .with_status(403)
                .with_body("found SECRET_TOKEN")
                .create_async()
                .await;

            let response = call(&upstream, &pipeline(filter.url())).await;

            upstream_mock.assert_async().await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert!(!String::from_utf8_lossy(&body).contains("SECRET_TOKEN"));
        }

        #[tokio::test]
        async fn filter_outage_returns_500_and_none_of_the_upstream_body() {
            let (upstream, _) = upstream_returning(r#"{"x":"SECRET_TOKEN"}"#).await;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);

            let response = call(&upstream, &pipeline(closed)).await;

            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert!(!String::from_utf8_lossy(&body).contains("SECRET_TOKEN"));
        }

        #[tokio::test]
        async fn approved_response_drops_the_stale_content_length() {
            let (upstream, upstream_mock) = upstream_returning(r#"{"x":"SECRET_TOKEN"}"#).await;
            let mut filter = Server::new_async().await;
            filter
                .mock("POST", PATH)
                .with_body(r#"{"x":"[REDACTED]"}"#)
                .create_async()
                .await;

            let response = call(&upstream, &pipeline(filter.url())).await;

            upstream_mock.assert_async().await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(response.headers().get("content-length").is_none());
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], br#"{"x":"[REDACTED]"}"#);
        }
    }
}
