//! Prometheus metrics for brightstaff.
//!
//! Installs the `metrics` global recorder backed by
//! `metrics-exporter-prometheus` and exposes a `/metrics` HTTP endpoint on a
//! dedicated admin port (default `0.0.0.0:9092`, overridable via
//! `METRICS_BIND_ADDRESS`).
//!
//! Emitted metric families (see `describe_all` for full list):
//! - HTTP RED: `brightstaff_http_requests_total`,
//!   `brightstaff_http_request_duration_seconds`,
//!   `brightstaff_http_in_flight_requests`.
//! - LLM upstream: `brightstaff_llm_upstream_requests_total`,
//!   `brightstaff_llm_upstream_duration_seconds`,
//!   `brightstaff_llm_time_to_first_token_seconds`,
//!   `brightstaff_llm_tokens_total`,
//!   `brightstaff_llm_tokens_usage_missing_total`.
//! - Routing: `brightstaff_router_decisions_total`,
//!   `brightstaff_router_decision_duration_seconds`,
//!   `brightstaff_routing_service_requests_total`,
//!   `brightstaff_session_cache_events_total`,
//!   `brightstaff_cost_feed_models_loaded`,
//!   `brightstaff_cost_feed_last_success_timestamp_seconds`,
//!   `brightstaff_routing_budget_cached_rate_fallbacks_total`.
//! - Prompt caching: `brightstaff_prompt_cache_requests_total`,
//!   `brightstaff_session_binding_events_total` (cache read/write tokens are emitted as
//!   `kind=cache_read|cache_write` on `brightstaff_llm_tokens_total`).
//! - Output filters: `brightstaff_output_filter_failures_total`.
//! - Process: via `metrics-process`.
//! - Build: `brightstaff_build_info`.

use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use metrics::{counter, describe_counter, describe_gauge, describe_histogram, gauge, histogram};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
use tracing::{info, warn};

pub mod labels;

/// Guard flag so tests don't re-install the global recorder.
static INIT: OnceLock<()> = OnceLock::new();

const DEFAULT_METRICS_BIND: &str = "0.0.0.0:9092";

/// HTTP request duration buckets (seconds). Capped at 60s.
const HTTP_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];

/// LLM upstream / TTFT buckets (seconds). Capped at 120s because provider
/// completions routinely run that long.
const LLM_BUCKETS: &[f64] = &[0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0];

/// Router decision buckets (seconds). The orchestrator call itself is usually
/// sub-second but bucketed generously in case of upstream slowness.
const ROUTER_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// Install the global recorder and spawn the `/metrics` HTTP listener.
///
/// Safe to call more than once; subsequent calls are no-ops so tests that
/// construct their own recorder still work.
pub fn init() {
    if INIT.get().is_some() {
        return;
    }

    let bind: SocketAddr = std::env::var("METRICS_BIND_ADDRESS")
        .unwrap_or_else(|_| DEFAULT_METRICS_BIND.to_string())
        .parse()
        .unwrap_or_else(|err| {
            warn!(error = %err, default = DEFAULT_METRICS_BIND, "invalid METRICS_BIND_ADDRESS, falling back to default");
            DEFAULT_METRICS_BIND.parse().expect("default bind parses")
        });

    let builder = PrometheusBuilder::new()
        .with_http_listener(bind)
        .set_buckets_for_metric(
            Matcher::Full("brightstaff_http_request_duration_seconds".to_string()),
            HTTP_BUCKETS,
        )
        .and_then(|b| {
            b.set_buckets_for_metric(Matcher::Prefix("brightstaff_llm_".to_string()), LLM_BUCKETS)
        })
        .and_then(|b| {
            b.set_buckets_for_metric(
                Matcher::Full("brightstaff_router_decision_duration_seconds".to_string()),
                ROUTER_BUCKETS,
            )
        });

    let builder = match builder {
        Ok(b) => b,
        Err(err) => {
            warn!(error = %err, "failed to configure metrics buckets, using defaults");
            PrometheusBuilder::new().with_http_listener(bind)
        }
    };

    if let Err(err) = builder.install() {
        warn!(error = %err, "failed to install Prometheus recorder; metrics disabled");
        return;
    }

    let _ = INIT.set(());

    describe_all();
    emit_build_info();

    // Register process-level collector (RSS, CPU, FDs).
    let collector = metrics_process::Collector::default();
    collector.describe();
    // Prime once at startup; subsequent scrapes refresh via the exporter's
    // per-scrape render, so we additionally refresh on a short interval to
    // keep gauges moving between scrapes without requiring client pull.
    collector.collect();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            collector.collect();
        }
    });

    info!(address = %bind, "metrics listener started");
}

fn describe_all() {
    describe_counter!(
        "brightstaff_http_requests_total",
        "Total HTTP requests served by brightstaff, by handler and status class."
    );
    describe_histogram!(
        "brightstaff_http_request_duration_seconds",
        "Wall-clock duration of HTTP requests served by brightstaff, by handler."
    );
    describe_gauge!(
        "brightstaff_http_in_flight_requests",
        "Number of HTTP requests currently being served by brightstaff, by handler."
    );

    describe_counter!(
        "brightstaff_llm_upstream_requests_total",
        "LLM upstream request outcomes, by provider, model, status class and error class."
    );
    describe_histogram!(
        "brightstaff_llm_upstream_duration_seconds",
        "Wall-clock duration of LLM upstream calls (stream close for streaming), by provider and model."
    );
    describe_histogram!(
        "brightstaff_llm_time_to_first_token_seconds",
        "Time from request start to first streamed byte, by provider and model (streaming only)."
    );
    describe_counter!(
        "brightstaff_llm_tokens_total",
        "Tokens reported in the provider `usage` field, by provider, model and kind (prompt/completion)."
    );
    describe_counter!(
        "brightstaff_llm_tokens_usage_missing_total",
        "LLM responses that completed without a usable `usage` block (so token counts are unknown)."
    );

    describe_counter!(
        "brightstaff_router_decisions_total",
        "Routing decisions made by the orchestrator, by route, selected model, and whether a fallback was used."
    );
    describe_histogram!(
        "brightstaff_router_decision_duration_seconds",
        "Time spent in the orchestrator deciding a route, by route."
    );
    describe_counter!(
        "brightstaff_routing_service_requests_total",
        "Outcomes of /routing/* decision requests: decision_served, no_candidates, policy_error."
    );
    describe_counter!(
        "brightstaff_session_cache_events_total",
        "Session affinity cache lookups and stores, by outcome: hit, miss, store, error \
         (lookup failed), store_error (binding not persisted). A rising store with no hit \
         means bindings are not surviving between turns."
    );
    describe_counter!(
        "brightstaff_prompt_cache_requests_total",
        "LLM responses with usage data, by provider, model and prompt-cache outcome \
         (hit = cache read/creation tokens reported, miss = none). The miss rate is \
         the silent cache-miss baseline."
    );
    describe_counter!(
        "brightstaff_session_binding_events_total",
        "Session binding lifecycle events, by event (currently: refresh)."
    );
    describe_gauge!(
        "brightstaff_cost_feed_models_loaded",
        "Number of entries currently loaded in the cost rates map, by provider. 0 indicates every routing-budget switch check fails open (reason=\"no_pricing\")."
    );
    describe_gauge!(
        "brightstaff_cost_feed_last_success_timestamp_seconds",
        "Unix epoch timestamp (seconds) of the last successful non-empty cost pricing fetch, by provider, or 0 if no fetch has succeeded since startup."
    );
    describe_counter!(
        "brightstaff_routing_budget_cached_rate_fallbacks_total",
        "Routing-budget cost evaluations that fell back to input_rate * cache_read_discount because the pricing feed omitted a cached-read rate, by provider, model, and kind (switch_cost|baseline)."
    );

    describe_counter!(
        "brightstaff_output_filter_failures_total",
        "Model-listener output filter chain failures. The unfiltered response was withheld. Labels: outcome (denied|error), phase (before_body|mid_stream)."
    );

    describe_gauge!(
        "brightstaff_build_info",
        "Build metadata. Always 1; labels carry version and git SHA."
    );
}

fn emit_build_info() {
    let version = env!("CARGO_PKG_VERSION");
    let git_sha = option_env!("GIT_SHA").unwrap_or("unknown");
    gauge!(
        "brightstaff_build_info",
        "version" => version.to_string(),
        "git_sha" => git_sha.to_string(),
    )
    .set(1.0);
}

/// Split a provider-qualified model id like `"openai/gpt-4o"` into
/// `(provider, model)`. Returns `("unknown", raw)` when there is no `/`.
pub fn split_provider_model(full: &str) -> (&str, &str) {
    match full.split_once('/') {
        Some((p, m)) => (p, m),
        None => ("unknown", full),
    }
}

/// Bucket an HTTP status code into `"2xx"` / `"4xx"` / `"5xx"` / `"1xx"` / `"3xx"`.
pub fn status_class(status: u16) -> &'static str {
    match status {
        100..=199 => "1xx",
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

// ---------------------------------------------------------------------------
// HTTP RED helpers
// ---------------------------------------------------------------------------

/// RAII guard that increments the in-flight gauge on construction and
/// decrements on drop. Pair with [`HttpTimer`] in the `route()` wrapper so the
/// gauge drops even on error paths.
pub struct InFlightGuard {
    handler: &'static str,
}

impl InFlightGuard {
    pub fn new(handler: &'static str) -> Self {
        gauge!(
            "brightstaff_http_in_flight_requests",
            "handler" => handler,
        )
        .increment(1.0);
        Self { handler }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        gauge!(
            "brightstaff_http_in_flight_requests",
            "handler" => self.handler,
        )
        .decrement(1.0);
    }
}

/// Record the HTTP request counter + duration histogram.
pub fn record_http(handler: &'static str, method: &'static str, status: u16, started: Instant) {
    let class = status_class(status);
    counter!(
        "brightstaff_http_requests_total",
        "handler" => handler,
        "method" => method,
        "status_class" => class,
    )
    .increment(1);
    histogram!(
        "brightstaff_http_request_duration_seconds",
        "handler" => handler,
    )
    .record(started.elapsed().as_secs_f64());
}

// ---------------------------------------------------------------------------
// LLM upstream helpers
// ---------------------------------------------------------------------------

/// Classify an outcome of an LLM upstream call for the `error_class` label.
pub fn llm_error_class_from_reqwest(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect"
    } else if err.is_decode() {
        "parse"
    } else {
        "other"
    }
}

/// Record the outcome of an LLM upstream call. `status` is the HTTP status
/// the upstream returned (0 if the call never produced one, e.g. send failure).
/// `error_class` is `"none"` on success, or a discriminated error label.
pub fn record_llm_upstream(
    provider: &str,
    model: &str,
    status: u16,
    error_class: &str,
    duration: Duration,
) {
    let class = if status == 0 {
        "error"
    } else {
        status_class(status)
    };
    counter!(
        "brightstaff_llm_upstream_requests_total",
        "provider" => provider.to_string(),
        "model" => model.to_string(),
        "status_class" => class,
        "error_class" => error_class.to_string(),
    )
    .increment(1);
    histogram!(
        "brightstaff_llm_upstream_duration_seconds",
        "provider" => provider.to_string(),
        "model" => model.to_string(),
    )
    .record(duration.as_secs_f64());
}

pub fn record_llm_ttft(provider: &str, model: &str, ttft: Duration) {
    histogram!(
        "brightstaff_llm_time_to_first_token_seconds",
        "provider" => provider.to_string(),
        "model" => model.to_string(),
    )
    .record(ttft.as_secs_f64());
}

pub fn record_llm_tokens(provider: &str, model: &str, kind: &'static str, count: u64) {
    counter!(
        "brightstaff_llm_tokens_total",
        "provider" => provider.to_string(),
        "model" => model.to_string(),
        "kind" => kind,
    )
    .increment(count);
}

pub fn record_llm_tokens_usage_missing(provider: &str, model: &str) {
    counter!(
        "brightstaff_llm_tokens_usage_missing_total",
        "provider" => provider.to_string(),
        "model" => model.to_string(),
    )
    .increment(1);
}

// ---------------------------------------------------------------------------
// Router helpers
// ---------------------------------------------------------------------------

pub fn record_router_decision(
    route: &'static str,
    selected_model: &str,
    fallback: bool,
    duration: Duration,
) {
    counter!(
        "brightstaff_router_decisions_total",
        "route" => route,
        "selected_model" => selected_model.to_string(),
        "fallback" => if fallback { "true" } else { "false" },
    )
    .increment(1);
    histogram!(
        "brightstaff_router_decision_duration_seconds",
        "route" => route,
    )
    .record(duration.as_secs_f64());
}

/// A model-listener output filter refused a response, which was withheld from the client.
pub fn record_output_filter_failure(outcome: &'static str, phase: &'static str) {
    counter!(
        "brightstaff_output_filter_failures_total",
        "outcome" => outcome,
        "phase" => phase,
    )
    .increment(1);
}

/// A request that bypassed quality routing and replayed an existing decision instead.
pub fn record_routing_skip(reason: &'static str) {
    counter!(
        "brightstaff_router_skips_total",
        "reason" => reason,
    )
    .increment(1);
}

pub fn record_routing_service_outcome(outcome: &'static str) {
    counter!(
        "brightstaff_routing_service_requests_total",
        "outcome" => outcome,
    )
    .increment(1);
}

pub fn record_session_cache_event(outcome: &'static str) {
    counter!(
        "brightstaff_session_cache_events_total",
        "outcome" => outcome,
    )
    .increment(1);
}

/// Record whether a completed LLM response reported prompt-cache activity.
/// `hit` means the provider billed cache-read or cache-creation tokens.
pub fn record_prompt_cache_outcome(provider: &str, model: &str, outcome: &'static str) {
    counter!(
        "brightstaff_prompt_cache_requests_total",
        "provider" => provider.to_string(),
        "model" => model.to_string(),
        "outcome" => outcome,
    )
    .increment(1);
}

/// Record a session binding lifecycle event (see `metrics::labels::BINDING_EVENT_*`).
pub fn record_session_binding_event(event: &'static str) {
    counter!(
        "brightstaff_session_binding_events_total",
        "event" => event,
    )
    .increment(1);
}

/// Record a session-stickiness decision on a proposed model switch. `decision` is the
/// coarse outcome (`allowed`/`retained`, see `metrics::labels::SWITCH_DECISION_*`) and
/// `reason` explains why (`same_anchor`/`free`/`within_cap`/`over_cap`/`no_pricing`,
/// see `metrics::labels::SWITCH_REASON_*`).
pub fn record_session_switch_decision(decision: &'static str, reason: &'static str) {
    counter!(
        "brightstaff_session_switch_decisions_total",
        "decision" => decision,
        "reason" => reason,
    )
    .increment(1);
}

/// Record cost-feed health gauges for a pricing provider (`"digitalocean"` | `"models.dev"`).
/// Always updates `brightstaff_cost_feed_models_loaded`; updates
/// `brightstaff_cost_feed_last_success_timestamp_seconds` only when `Some(ts)` is provided
/// (passing `None` on a failed/empty refresh preserves the prior timestamp so staleness alerts
/// fire).
pub fn record_cost_feed_health(
    provider: &'static str,
    models_loaded: usize,
    last_success_timestamp_secs: Option<f64>,
) {
    gauge!(
        "brightstaff_cost_feed_models_loaded",
        "provider" => provider,
    )
    .set(models_loaded as f64);
    if let Some(ts) = last_success_timestamp_secs {
        gauge!(
            "brightstaff_cost_feed_last_success_timestamp_seconds",
            "provider" => provider,
        )
        .set(ts);
    }
}

/// Record that a routing-budget cost evaluation fell back to
/// `input_rate * cache_read_discount` because the pricing feed omitted a published
/// cached-read rate. `kind` is `"switch_cost"` or `"baseline"` (see
/// `metrics::labels::CACHED_RATE_FALLBACK_*`).
pub fn record_routing_budget_cached_rate_fallback(provider: &str, model: &str, kind: &'static str) {
    counter!(
        "brightstaff_routing_budget_cached_rate_fallbacks_total",
        "provider" => provider.to_string(),
        "model" => model.to_string(),
        "kind" => kind,
    )
    .increment(1);
}

#[cfg(test)]
pub(crate) async fn run_with_local_recorder<R, F>(recorder: &R, future: F) -> F::Output
where
    R: metrics::Recorder,
    F: std::future::Future,
{
    struct WithLocalRecorder<'a, R, Fut> {
        recorder: &'a R,
        future: std::pin::Pin<Box<Fut>>,
    }

    impl<R: metrics::Recorder, Fut: std::future::Future> std::future::Future
        for WithLocalRecorder<'_, R, Fut>
    {
        type Output = Fut::Output;

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            let recorder = self.recorder;
            metrics::with_local_recorder(recorder, || self.future.as_mut().poll(cx))
        }
    }

    WithLocalRecorder {
        recorder,
        future: Box::pin(future),
    }
    .await
}

#[cfg(test)]
pub(crate) fn find_prom_metric(
    rendered: &str,
    name: &str,
    expected_labels: &[(&str, &str)],
) -> Option<f64> {
    for line in rendered.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix(name) else {
            continue;
        };
        if expected_labels.is_empty() {
            if let Some(val_str) = rest.strip_prefix(' ') {
                return val_str.trim().parse::<f64>().ok();
            }
            continue;
        }
        let Some(after_open) = rest.strip_prefix('{') else {
            continue;
        };
        let Some((labels_str, val_part)) = after_open.split_once('}') else {
            continue;
        };
        let parsed_labels: Vec<(&str, &str)> = labels_str
            .split(',')
            .filter_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                Some((k.trim(), v.trim().trim_matches('"')))
            })
            .collect();
        if parsed_labels.len() != expected_labels.len() {
            continue;
        }
        if expected_labels.iter().all(|exp| parsed_labels.contains(exp)) {
            return val_part.trim().parse::<f64>().ok();
        }
    }
    None
}
