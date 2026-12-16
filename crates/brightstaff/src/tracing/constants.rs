/// OpenTelemetry Semantic Conventions
///
/// This module defines standard attribute keys following OTEL semantic conventions.
/// See: https://opentelemetry.io/docs/specs/semconv/
// =============================================================================
// Span Attributes - HTTP
// =============================================================================
/// Semantic conventions for HTTP-related span attributes
pub mod http {
    /// HTTP request method
    /// Example: "GET", "POST", "PUT"
    pub const METHOD: &str = "http.method";

    /// HTTP response status code
    /// Example: "200", "404", "500"
    pub const STATUS_CODE: &str = "http.status_code";

    /// Full HTTP request URL
    pub const URL: &str = "http.url";

    /// HTTP request target (path + query)
    /// Example: "/v1/chat/completions?stream=true"
    pub const TARGET: &str = "http.target";

    /// Upstream target path after routing transformation
    /// Example: "/api/paas/v4/chat/completions" (for Zhipu provider)
    pub const UPSTREAM_TARGET: &str = "http.upstream_target";

    /// HTTP request scheme
    /// Example: "http", "https"
    pub const SCHEME: &str = "http.scheme";

    /// Value of the HTTP User-Agent header
    pub const USER_AGENT: &str = "http.user_agent";

    /// Size of the request payload body in bytes
    pub const REQUEST_CONTENT_LENGTH: &str = "http.request_content_length";

    /// Size of the response payload body in bytes
    pub const RESPONSE_CONTENT_LENGTH: &str = "http.response_content_length";
}

// =============================================================================
// Span Attributes - LLM Specific
// =============================================================================

/// Custom attributes for LLM operations
/// These follow the emerging OTEL GenAI semantic conventions
pub mod llm {
    /// Name of the LLM model being called
    /// Example: "gpt-4", "claude-3-sonnet", "llama-2-70b"
    pub const MODEL_NAME: &str = "llm.model";

    /// Provider of the LLM
    /// Example: "openai", "anthropic", "azure-openai"
    pub const PROVIDER: &str = "llm.provider";

    /// Type of LLM operation
    /// Example: "chat", "completion", "embedding"
    pub const OPERATION_TYPE: &str = "llm.operation_type";

    /// Whether the request is streaming
    pub const IS_STREAMING: &str = "llm.is_streaming";

    /// Total bytes received in the response
    pub const RESPONSE_BYTES: &str = "llm.response_bytes";

    /// Duration of the LLM call in milliseconds
    pub const DURATION_MS: &str = "llm.duration_ms";

    /// Time to first token in milliseconds (streaming only)
    pub const TIME_TO_FIRST_TOKEN_MS: &str = "llm.time_to_first_token";

    /// Number of prompt tokens used
    pub const PROMPT_TOKENS: &str = "llm.usage.prompt_tokens";

    /// Number of completion tokens generated
    pub const COMPLETION_TOKENS: &str = "llm.usage.completion_tokens";

    /// Total tokens used (prompt + completion)
    pub const TOTAL_TOKENS: &str = "llm.usage.total_tokens";

    /// Tokens served from a prompt cache read
    /// (OpenAI `prompt_tokens_details.cached_tokens`, Anthropic `cache_read_input_tokens`,
    /// Google `cached_content_token_count`)
    pub const CACHED_INPUT_TOKENS: &str = "llm.usage.cached_input_tokens";

    /// Tokens used to write a prompt cache entry (Anthropic `cache_creation_input_tokens`)
    pub const CACHE_CREATION_TOKENS: &str = "llm.usage.cache_creation_tokens";

    /// Reasoning tokens for reasoning models
    /// (OpenAI `completion_tokens_details.reasoning_tokens`, Google `thoughts_token_count`)
    pub const REASONING_TOKENS: &str = "llm.usage.reasoning_tokens";

    /// This request's input-token cost (USD), priced from the catalog rates: uncached
    /// input at the input rate, cached reads at the cached rate, cache creation at the
    /// plain input rate. Present only when a cost source is configured.
    pub const INPUT_COST_IN_USD: &str = "llm.usage.input_cost_usd";

    /// This request's output-token cost (USD) = completion tokens x output rate.
    pub const OUTPUT_COST_IN_USD: &str = "llm.usage.output_cost_usd";

    /// This request's total cost (USD) = input + output. Sum across a session's turns
    /// (group by `plano.session_id`) for the conversation total.
    pub const TOTAL_COST_IN_USD: &str = "llm.usage.total_cost_usd";

    /// Temperature parameter used
    pub const TEMPERATURE: &str = "llm.temperature";

    /// Max tokens parameter used
    pub const MAX_TOKENS: &str = "llm.max_tokens";

    /// Top-p parameter used
    pub const TOP_P: &str = "llm.top_p";

    /// List of tool names provided in the request
    pub const TOOLS: &str = "llm.tools";

    /// Preview of the user message (truncated)
    pub const USER_MESSAGE_PREVIEW: &str = "llm.user_message_preview";
}

// =============================================================================
// Span Attributes - Routing & Gateway
// =============================================================================

/// Attributes specific to LLM routing and gateway operations
pub mod routing {
    /// Strategy used to select the LLM endpoint
    /// Example: "round-robin", "least-latency", "cost-optimized"
    pub const STRATEGY: &str = "routing.strategy";

    /// Selected upstream endpoint
    pub const UPSTREAM_ENDPOINT: &str = "routing.upstream_endpoint";

    /// Time taken to determine the route in milliseconds
    pub const ROUTE_DETERMINATION_MS: &str = "routing.determination_ms";

    /// Whether a fallback endpoint was used
    pub const IS_FALLBACK: &str = "routing.is_fallback";

    /// Reason for route selection
    pub const SELECTION_REASON: &str = "routing.selection_reason";
}

// =============================================================================
// Span Attributes - Plano-specific
// =============================================================================

/// Attributes specific to Plano (session affinity, routing decisions).
pub mod plano {
    /// Session identifier propagated via the `x-model-affinity` header.
    /// Absent when the client did not send the header.
    pub const SESSION_ID: &str = "plano.session_id";

    /// Matched route name from routing (e.g. "code", "summarization",
    /// "software-engineering"). Absent when the client routed directly
    /// to a concrete model.
    pub const ROUTE_NAME: &str = "plano.route.name";

    /// Caller identity used to populate downstream observability `distinct_id`
    /// fields (e.g. PostHog). Sourced from the configured
    /// `tracing.exporters[].distinct_id_header`. Absent for anonymous calls.
    pub const DISTINCT_ID: &str = "plano.distinct_id";

    /// Whether the session's provider cache was inferred warm at decision time
    /// (from the idle gap vs. the provider's cache window).
    pub const CACHE_WARM: &str = "plano.cache.warm";

    /// Why quality routing was skipped for this request (e.g. the last message was not
    /// a user turn, so the prior decision was replayed). Absent when the router ran
    /// normally.
    pub const ROUTING_SKIPPED: &str = "plano.routing.skipped";

    /// How long (ms) since the session was last used — the idle gap warmth is measured
    /// against.
    pub const CACHE_IDLE_MS: &str = "plano.cache.idle_ms";

    /// Cumulative switching overhead consumed this session, as a percentage of the
    /// never-switch baseline (`100 * switch_spend / baseline`). Directly comparable to
    /// the configured `routing.routing_budget.max_switch_spend_pct`.
    pub const SESSION_OVERHEAD_PCT: &str = "plano.session.overhead_pct";

    /// Cumulative overhead (USD) actually spent on paid switches this session — the
    /// numerator behind `plano.session.overhead_pct`.
    pub const SESSION_SWITCH_SPEND_IN_USD: &str = "plano.session.switch_spend_in_usd";

    /// Cumulative never-switch baseline (USD) — what staying on the anchor would have
    /// cost so far. The denominator behind `plano.session.overhead_pct`.
    pub const SESSION_BASELINE_IN_USD: &str = "plano.session.baseline_in_usd";

    /// Whether this warm turn's never-switch baseline read cost fell back to
    /// `input_rate * cache_read_discount` because the pricing feed omitted `cache_read`
    /// for the session's default model. Emitted on warm turns when `routing_budget` is
    /// active and the default model's baseline read cost was priced.
    pub const SESSION_BASELINE_CACHED_RATE_FALLBACK: &str =
        "plano.session.baseline_cached_rate_fallback";

    /// Cumulative number of model switches taken during this warm session.
    pub const SESSION_SWITCHES: &str = "plano.session.switches";

    /// Cumulative *actual* cost (USD, input + output) of the whole conversation, priced
    /// from the configured catalog rates and refined from real usage each turn. Emitted
    /// on the routing span; reflects cost through the previous turn (this turn isn't
    /// billed yet at decision time). Full-proxy path only.
    pub const SESSION_TOTAL_COST_IN_USD: &str = "plano.session.total_cost_in_usd";

    /// Actual input-cost (USD) of the proposed model switch — computed from input-token
    /// pricing only, output-token cost deliberately excluded. Negative when the candidate
    /// is outright cheaper than staying on the warm anchor.
    pub const SWITCH_COST_IN_USD: &str = "plano.switch.cost_in_usd";

    /// Whether the switch-cost estimate fell back to `input_rate * cache_read_discount`
    /// for the anchor or a warm candidate because the pricing feed omitted `cache_read`.
    /// Emitted alongside `plano.switch.cost_in_usd` when a switch cost is evaluated.
    pub const SWITCH_CACHED_RATE_FALLBACK: &str = "plano.switch.cached_rate_fallback";

    /// Tokens the switch candidate still has cached from an earlier visit this session
    /// (a return to a still-warm model). These re-read at the candidate's cached rate
    /// instead of its uncached rate, which is why the switch cost can be far below a
    /// full re-ingest. Zero for a first-time (cold) switch.
    pub const SWITCH_CANDIDATE_WARM_TOKENS: &str = "plano.switch.candidate_warm_tokens";

    /// The overhead ceiling (USD) available when the switch was evaluated —
    /// `max_switch_spend_pct% * baseline`. A paid switch is allowed while cumulative spend
    /// plus this switch's cost stays under it. Directly comparable to `cost_in_usd`.
    pub const SWITCH_OVERHEAD_CEILING_IN_USD: &str = "plano.switch.overhead_ceiling_in_usd";

    /// Switch outcome: "allowed" or "retained".
    pub const SWITCH_DECISION: &str = "plano.switch.decision";

    /// The route (`provider/model`, plus route name when routed) the routing-budget gate
    /// *would* have selected had the switch been allowed. Recorded only on a `retained`
    /// decision when `routing.routing_budget.record_counterfactual` is enabled.
    /// Telemetry only — the counterfactual model is never dispatched.
    pub const SWITCH_COUNTERFACTUAL_ROUTE: &str = "plano.switch.counterfactual_route";

    /// Set when a model-listener output filter refused the response and it was withheld:
    /// `denied` (filter answered 4xx) or `error` (any other failure).
    pub const OUTPUT_FILTER_OUTCOME: &str = "plano.output_filter.outcome";

    /// Where the response was when the output filter refused it: `before_body` (the client
    /// got an HTTP error) or `mid_stream` (the stream was cut off).
    pub const OUTPUT_FILTER_PHASE: &str = "plano.output_filter.phase";
}

// =============================================================================
// Span Attributes - Error Handling
// =============================================================================

/// Attributes for error and exception tracking
pub mod error {
    /// Whether an error occurred
    pub const ERROR: &str = "error";

    /// Type/class of the error
    /// Example: "TimeoutError", "AuthenticationError"
    pub const TYPE: &str = "error.type";

    /// Error message
    pub const MESSAGE: &str = "error.message";

    /// Stack trace of the error
    pub const STACK_TRACE: &str = "error.stack_trace";
}

// =============================================================================
// Span Attributes - Agentic Signals
// =============================================================================

/// Behavioral quality indicators for agent interactions
/// These signals are computed automatically from conversation patterns
pub mod signals {
    /// Overall quality assessment
    /// Values: "Excellent", "Good", "Neutral", "Poor", "Severe"
    pub const QUALITY: &str = "signals.quality";

    /// Total number of turns in the conversation
    pub const TURN_COUNT: &str = "signals.turn_count";

    /// Efficiency score (0.0-1.0)
    pub const EFFICIENCY_SCORE: &str = "signals.efficiency_score";
}

// =============================================================================
// Operation Names
// =============================================================================

/// Canonical operation name components for Plano Gateway
pub mod operation_component {
    /// Inbound request handling
    pub const INBOUND: &str = "plano(inbound)";

    /// Orchestrator for llm route selection
    pub const ROUTING: &str = "plano(routing)";

    /// Orchestrator for agent selection
    pub const ORCHESTRATOR: &str = "plano(orchestrator)";

    /// Handoff to upstream service
    pub const HANDOFF: &str = "plano(handoff)";

    /// Agent filter execution
    pub const AGENT_FILTER: &str = "plano(filter)";

    /// Agent execution
    pub const AGENT: &str = "plano(agent)";

    /// LLM call
    pub const LLM: &str = "plano(llm)";
}

/// Builder for constructing standardized operation names
///
/// Format: `{method} {path} {target}`
///
/// The operation component (e.g., "plano(llm)") is now part of the service name,
/// so the operation name focuses on the HTTP request details and target.
///
/// # Examples
/// ```
/// use brightstaff::tracing::OperationNameBuilder;
///
/// // LLM call operation: "POST /v1/chat/completions gpt-4"
/// // (service name will be "plano(llm)")
/// let op = OperationNameBuilder::new()
///     .with_method("POST")
///     .with_path("/v1/chat/completions")
///     .with_target("gpt-4")
///     .build();
///
/// // Agent filter operation: "POST /agents/v1/chat/completions hallucination-detector"
/// // (service name will be "plano(agent filter)")
/// let op = OperationNameBuilder::new()
///     .with_method("POST")
///     .with_path("/agents/v1/chat/completions")
///     .with_target("hallucination-detector")
///     .build();
///
/// // Routing operation: "POST /v1/chat/completions"
/// // (service name will be "plano(routing)")
/// let op = OperationNameBuilder::new()
///     .with_method("POST")
///     .with_path("/v1/chat/completions")
///     .build();
/// ```
pub struct OperationNameBuilder {
    method: Option<String>,
    path: Option<String>,
    operation: Option<String>,
    target: Option<String>,
}

impl OperationNameBuilder {
    /// Create a new operation name builder
    pub fn new() -> Self {
        Self {
            method: None,
            path: None,
            operation: None,
            target: None,
        }
    }

    /// Set the HTTP method
    ///
    /// # Arguments
    /// * `method` - HTTP method (e.g., "GET", "POST", "PUT")
    pub fn with_method(mut self, method: impl Into<String>) -> Self {
        self.method = Some(method.into());
        self
    }

    /// Set the request path
    ///
    /// # Arguments
    /// * `path` - Request path (e.g., "/v1/chat/completions", "/agents/v1/chat/completions")
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Set the operation type (optional, for MCP operations)
    ///
    /// # Arguments
    /// * `operation` - Operation type (e.g., "tool_call", "session_init", "notification")
    pub fn with_operation(mut self, operation: impl Into<String>) -> Self {
        self.operation = Some(operation.into());
        self
    }

    /// Set the target (model name, agent name, or filter name)
    ///
    /// # Arguments
    /// * `target` - Target identifier (e.g., "gpt-4", "my-agent", "hallucination-detector")
    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }

    /// Build the operation name string
    ///
    /// # Format
    /// - With all components: `{method} {path} ({operation}) {target}`
    /// - Without operation: `{method} {path} {target}`
    /// - Without target: `{method} {path}`
    /// - Without path: `{method}`
    /// - Empty: returns empty string
    pub fn build(self) -> String {
        let mut parts = Vec::new();

        if let Some(method) = self.method {
            parts.push(method);
        }

        if let Some(path) = self.path {
            if let Some(operation) = self.operation {
                parts.push(format!("{} ({})", path, operation));
            } else {
                parts.push(path);
            }
        }

        if let Some(target) = self.target {
            parts.push(target);
        }

        parts.join(" ")
    }
}

impl Default for OperationNameBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_operation_name_full() {
        let op = OperationNameBuilder::new()
            .with_method("POST")
            .with_path("/v1/chat/completions")
            .with_target("gpt-4")
            .build();

        assert_eq!(op, "POST /v1/chat/completions gpt-4");
    }

    #[test]
    fn test_operation_name_no_target() {
        let op = OperationNameBuilder::new()
            .with_method("POST")
            .with_path("/v1/chat/completions")
            .build();

        assert_eq!(op, "POST /v1/chat/completions");
    }

    #[test]
    fn test_operation_name_agent_filter() {
        let op = OperationNameBuilder::new()
            .with_method("POST")
            .with_path("/agents/v1/chat/completions")
            .with_target("content-filter")
            .build();

        assert_eq!(op, "POST /agents/v1/chat/completions content-filter");
    }

    #[test]
    fn test_operation_name_minimal() {
        let op = OperationNameBuilder::new().build();
        assert_eq!(op, "");
    }
}
