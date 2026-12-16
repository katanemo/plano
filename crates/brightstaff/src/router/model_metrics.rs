use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::configuration::{
    CostProvider, LatencyProvider, MetricsSource, SelectionPolicy, SelectionPreference,
};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use crate::metrics as bs_metrics;

const DO_PRICING_URL: &str = "https://api.digitalocean.com/v2/gen-ai/models/catalog";
const MODELS_DEV_URL: &str = "https://models.dev/api.json";

/// DigitalOcean publishes prices per token; scale to the per-million convention
/// that `ModelRates` and the absolute-USD consumers (switch-cost gate) expect.
const TOKENS_PER_MILLION: f64 = 1_000_000.0;

/// Structured per-million-token USD rates for one model, as published by the cost
/// feed. Kept alongside the blended ranking metric so cost-sensitive features (e.g.
/// the session-stickiness switch-cost gate) can reason about input vs cached-input
/// pricing without touching `rank_models`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelRates {
    pub input_per_million: f64,
    pub output_per_million: f64,
    /// Cached (prompt-cache read) input rate. Present when the feed publishes it
    /// (models.dev `cost.cache_read`, DO catalog `cache_read_input_price_per_million`
    /// / `input_cache_read`); absent for models the feed prices without a cache SKU.
    pub cache_read_per_million: Option<f64>,
}

impl ModelRates {
    /// Blended input+output metric used for `prefer: cheapest` ranking.
    fn blended(&self) -> f64 {
        self.input_per_million + self.output_per_million
    }

    /// Cached input rate, falling back to `input * cache_read_discount` when the
    /// feed doesn't publish a cached rate.
    pub fn cached_input_rate(&self, cache_read_discount: f64) -> f64 {
        self.cache_read_per_million
            .unwrap_or(self.input_per_million * cache_read_discount)
    }

    /// Actual USD cost of one request from observed token usage, split into
    /// `(input_cost, output_cost)`. Cache *creation* tokens are priced at the plain
    /// input rate (no write premium). Cache *read* tokens use the cached rate.
    ///
    /// `prompt_includes_cached` reflects the provider convention: OpenAI-shape usage
    /// folds cached tokens into `prompt_tokens` (uncached = prompt - cached), while
    /// Anthropic-shape reports uncached input separately (uncached = prompt_tokens).
    pub fn request_cost_usd(
        &self,
        prompt_tokens: u64,
        cached_input_tokens: u64,
        cache_creation_tokens: u64,
        completion_tokens: u64,
        prompt_includes_cached: bool,
        cache_read_discount: f64,
    ) -> (f64, f64) {
        let read_rate = self.cached_input_rate(cache_read_discount);
        let uncached = if prompt_includes_cached {
            prompt_tokens.saturating_sub(cached_input_tokens)
        } else {
            prompt_tokens
        };
        let input = (uncached as f64 * self.input_per_million
            + cached_input_tokens as f64 * read_rate
            + cache_creation_tokens as f64 * self.input_per_million)
            / TOKENS_PER_MILLION;
        let output = completion_tokens as f64 * self.output_per_million / TOKENS_PER_MILLION;
        (input, output)
    }
}

/// Derive the blended ranking map from the structured rates map.
fn blended_costs(rates: &HashMap<String, ModelRates>) -> HashMap<String, f64> {
    rates
        .iter()
        .map(|(k, r)| (k.clone(), r.blended()))
        .collect()
}

pub struct ModelMetricsService {
    cost: Arc<RwLock<HashMap<String, f64>>>,
    rates: Arc<RwLock<HashMap<String, ModelRates>>>,
    latency: Arc<RwLock<HashMap<String, f64>>>,
}

impl ModelMetricsService {
    pub async fn new(sources: &[MetricsSource], client: reqwest::Client) -> Self {
        let cost_data = Arc::new(RwLock::new(HashMap::new()));
        let rates_data = Arc::new(RwLock::new(HashMap::new()));
        let latency_data = Arc::new(RwLock::new(HashMap::new()));

        for source in sources {
            match source {
                MetricsSource::Cost(cfg) => {
                    let provider = cfg.provider.clone();
                    let url = cfg
                        .url
                        .clone()
                        .unwrap_or_else(|| default_cost_url(&provider).to_string());
                    let aliases = cfg.model_aliases.clone().unwrap_or_default();
                    let provider_name = cost_provider_name(&provider);

                    let data = fetch_cost_pricing(&provider, &url, &client, &aliases).await;
                    apply_cost_fetch(&cost_data, &rates_data, provider_name, &url, data, true)
                        .await;

                    if let Some(interval_secs) = cfg.refresh_interval {
                        let cost_clone = Arc::clone(&cost_data);
                        let rates_clone = Arc::clone(&rates_data);
                        let client_clone = client.clone();
                        let interval = Duration::from_secs(interval_secs);
                        tokio::spawn(async move {
                            loop {
                                tokio::time::sleep(interval).await;
                                let data =
                                    fetch_cost_pricing(&provider, &url, &client_clone, &aliases)
                                        .await;
                                apply_cost_fetch(
                                    &cost_clone,
                                    &rates_clone,
                                    provider_name,
                                    &url,
                                    data,
                                    false,
                                )
                                .await;
                            }
                        });
                    }
                }
                MetricsSource::Latency(cfg) => match cfg.provider {
                    LatencyProvider::Prometheus => {
                        let data = fetch_prometheus_metrics(&cfg.url, &cfg.query, &client).await;
                        info!(models = data.len(), url = %cfg.url, "fetched latency metrics");
                        *latency_data.write().await = data;

                        if let Some(interval_secs) = cfg.refresh_interval {
                            let latency_clone = Arc::clone(&latency_data);
                            let client_clone = client.clone();
                            let url = cfg.url.clone();
                            let query = cfg.query.clone();
                            let interval = Duration::from_secs(interval_secs);
                            tokio::spawn(async move {
                                loop {
                                    tokio::time::sleep(interval).await;
                                    let data =
                                        fetch_prometheus_metrics(&url, &query, &client_clone).await;
                                    info!(models = data.len(), url = %url, "refreshed latency metrics");
                                    *latency_clone.write().await = data;
                                }
                            });
                        }
                    }
                },
            }
        }

        ModelMetricsService {
            cost: cost_data,
            rates: rates_data,
            latency: latency_data,
        }
    }

    /// Build a service directly from a rates map (no network). Test-only: lets
    /// handler/router tests exercise switch-cost math with deterministic pricing.
    #[cfg(test)]
    pub fn from_rates_for_test(rates: HashMap<String, ModelRates>) -> Self {
        ModelMetricsService {
            cost: Arc::new(RwLock::new(blended_costs(&rates))),
            rates: Arc::new(RwLock::new(rates)),
            latency: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Structured per-million rates for a model, if the cost feed published them.
    /// Falls back to the bare model id (without `provider/` prefix) like the
    /// blended cost map does.
    pub async fn model_rates(&self, model: &str) -> Option<ModelRates> {
        let rates = self.rates.read().await;
        rates.get(model).copied().or_else(|| {
            model
                .split_once('/')
                .and_then(|(_, bare)| rates.get(bare).copied())
        })
    }

    /// Rank `models` by `policy`, returning them in preference order.
    /// Models with no metric data are appended at the end in their original order.
    pub async fn rank_models(&self, models: &[String], policy: &SelectionPolicy) -> Vec<String> {
        let cost_data = self.cost.read().await;
        let latency_data = self.latency.read().await;
        debug!(
            input_models = ?models,
            cost_data = ?cost_data.iter().collect::<Vec<_>>(),
            latency_data = ?latency_data.iter().collect::<Vec<_>>(),
            prefer = ?policy.prefer,
            "rank_models called"
        );

        match policy.prefer {
            SelectionPreference::Cheapest => {
                for m in models {
                    if !cost_data.contains_key(m.as_str()) {
                        warn!(model = %m, "no cost data for model — ranking last (prefer: cheapest)");
                    }
                }
                rank_by_ascending_metric(models, &cost_data)
            }
            SelectionPreference::Fastest => {
                for m in models {
                    if !latency_data.contains_key(m.as_str()) {
                        warn!(model = %m, "no latency data for model — ranking last (prefer: fastest)");
                    }
                }
                rank_by_ascending_metric(models, &latency_data)
            }
            SelectionPreference::None => models.to_vec(),
        }
    }

    /// Returns a snapshot of the current cost data. Used at startup to warn about unmatched models.
    pub async fn cost_snapshot(&self) -> HashMap<String, f64> {
        self.cost.read().await.clone()
    }

    /// Returns a snapshot of the current latency data. Used at startup to warn about unmatched models.
    pub async fn latency_snapshot(&self) -> HashMap<String, f64> {
        self.latency.read().await.clone()
    }
}

fn rank_by_ascending_metric(models: &[String], data: &HashMap<String, f64>) -> Vec<String> {
    let mut with_data: Vec<(&String, f64)> = models
        .iter()
        .filter_map(|m| {
            let v = *data.get(m.as_str())?;
            if v.is_nan() {
                None
            } else {
                Some((m, v))
            }
        })
        .collect();
    with_data.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

    let without_data: Vec<&String> = models
        .iter()
        .filter(|m| data.get(m.as_str()).is_none_or(|v| v.is_nan()))
        .collect();

    with_data
        .iter()
        .map(|(m, _)| (*m).clone())
        .chain(without_data.iter().map(|m| (*m).clone()))
        .collect()
}

#[derive(serde::Deserialize)]
struct DoModelList {
    data: Vec<DoModel>,
}

#[derive(serde::Deserialize)]
struct DoModel {
    model_id: String,
    pricing: Option<DoPricing>,
}

/// DigitalOcean catalog pricing. Despite the `_per_million` field names, the DO
/// API returns these as USD **per token** (e.g. gpt-4o input `2.5e-6`), so they
/// are scaled to per-million at ingestion to match `ModelRates`' convention.
///
/// The catalog publishes the cached-read rate under two names (a migration in
/// flight): `cache_read_input_price_per_million` and `input_cache_read`. Entries
/// may carry either or both; both are parsed and the explicit name wins.
#[derive(serde::Deserialize)]
struct DoPricing {
    input_price_per_million: Option<f64>,
    output_price_per_million: Option<f64>,
    cache_read_input_price_per_million: Option<f64>,
    input_cache_read: Option<f64>,
}

impl DoPricing {
    fn cache_read(&self) -> Option<f64> {
        self.cache_read_input_price_per_million
            .or(self.input_cache_read)
    }
}

#[derive(serde::Deserialize)]
struct ModelsDevProvider {
    #[serde(default)]
    models: HashMap<String, ModelsDevModel>,
}

#[derive(serde::Deserialize)]
struct ModelsDevModel {
    cost: Option<ModelsDevCost>,
}

#[derive(serde::Deserialize)]
struct ModelsDevCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
}

fn default_cost_url(provider: &CostProvider) -> &'static str {
    match provider {
        CostProvider::Digitalocean => DO_PRICING_URL,
        CostProvider::ModelsDev => MODELS_DEV_URL,
    }
}

fn cost_provider_name(provider: &CostProvider) -> &'static str {
    match provider {
        CostProvider::Digitalocean => "digitalocean",
        CostProvider::ModelsDev => "models.dev",
    }
}

fn unix_timestamp_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

async fn apply_cost_fetch(
    cost_data: &RwLock<HashMap<String, f64>>,
    rates_data: &RwLock<HashMap<String, ModelRates>>,
    provider_name: &'static str,
    url: &str,
    fetched: Option<HashMap<String, ModelRates>>,
    is_initial: bool,
) {
    match fetched {
        Some(data) if !data.is_empty() => {
            let count = data.len();
            if is_initial {
                info!(models = count, provider = provider_name, url = %url, "fetched cost pricing");
            } else {
                info!(models = count, provider = provider_name, url = %url, "refreshed cost pricing");
            }
            *cost_data.write().await = blended_costs(&data);
            *rates_data.write().await = data;
            bs_metrics::record_cost_feed_health(provider_name, count, Some(unix_timestamp_secs()));
        }
        outcome => {
            let is_empty = outcome.is_some();
            if is_initial {
                if is_empty {
                    warn!(
                        provider = provider_name,
                        url = %url,
                        "cost pricing catalog returned no models on startup; routing_budget switch checks will fail open (reason=\"no_pricing\")"
                    );
                }
                bs_metrics::record_cost_feed_health(provider_name, 0, Some(0.0));
            } else {
                let retained_models = rates_data.read().await.len();
                warn!(
                    provider = provider_name,
                    url = %url,
                    retained_models,
                    empty_catalog = is_empty,
                    "cost pricing refresh failed or returned empty catalog; retaining previously loaded rates"
                );
                bs_metrics::record_cost_feed_health(provider_name, retained_models, None);
            }
        }
    }
}

async fn fetch_cost_pricing(
    provider: &CostProvider,
    url: &str,
    client: &reqwest::Client,
    aliases: &HashMap<String, String>,
) -> Option<HashMap<String, ModelRates>> {
    match provider {
        CostProvider::Digitalocean => fetch_do_pricing(url, client, aliases).await,
        CostProvider::ModelsDev => fetch_models_dev_pricing(url, client, aliases).await,
    }
}

async fn fetch_do_pricing(
    url: &str,
    client: &reqwest::Client,
    aliases: &HashMap<String, String>,
) -> Option<HashMap<String, ModelRates>> {
    let resp = match client.get(url).send().await {
        Ok(resp) => match resp.error_for_status() {
            Ok(resp) => resp,
            Err(err) => {
                warn!(error = %err, url = %url, "digitalocean pricing returned error status");
                return None;
            }
        },
        Err(err) => {
            warn!(error = %err, url = %url, "failed to fetch digitalocean pricing");
            return None;
        }
    };
    match resp.json::<DoModelList>().await {
        Ok(list) => Some(parse_do_pricing(list, aliases)),
        Err(err) => {
            warn!(error = %err, url = %url, "failed to parse digitalocean pricing response");
            None
        }
    }
}

/// Map the DO catalog into `ModelRates`, scaling DO's per-token prices into the
/// per-million convention the rest of the router uses.
fn parse_do_pricing(
    list: DoModelList,
    aliases: &HashMap<String, String>,
) -> HashMap<String, ModelRates> {
    list.data
        .into_iter()
        .filter_map(|m| {
            let pricing = m.pricing?;
            let raw_key = m.model_id.clone();
            let key = aliases.get(&raw_key).cloned().unwrap_or(raw_key);
            // DO reports prices per token; scale to per-million so the
            // absolute-USD consumers (the switch-cost gate) are correct.
            // Relative ranking via `blended()` is unaffected either way.
            let rates = ModelRates {
                input_per_million: pricing.input_price_per_million.unwrap_or(0.0)
                    * TOKENS_PER_MILLION,
                output_per_million: pricing.output_price_per_million.unwrap_or(0.0)
                    * TOKENS_PER_MILLION,
                cache_read_per_million: pricing.cache_read().map(|r| r * TOKENS_PER_MILLION),
            };
            Some((key, rates))
        })
        .collect()
}

/// models.dev publishes a top-level object keyed by provider id; each provider
/// carries a `models` map whose keys are `creator/model` ids and whose `cost`
/// block holds per-million USD rates. We keep the structured rates (including
/// `cache_read` when published) and key the result by `creator/model_id` so it
/// lines up with Plano's `provider/model` routing names.
async fn fetch_models_dev_pricing(
    url: &str,
    client: &reqwest::Client,
    aliases: &HashMap<String, String>,
) -> Option<HashMap<String, ModelRates>> {
    let resp = match client.get(url).send().await {
        Ok(resp) => match resp.error_for_status() {
            Ok(resp) => resp,
            Err(err) => {
                warn!(error = %err, url = %url, "models.dev pricing returned error status");
                return None;
            }
        },
        Err(err) => {
            warn!(error = %err, url = %url, "failed to fetch models.dev pricing");
            return None;
        }
    };
    match resp.json::<HashMap<String, ModelsDevProvider>>().await {
        Ok(providers) => Some(parse_models_dev_pricing(providers, aliases)),
        Err(err) => {
            warn!(error = %err, url = %url, "failed to parse models.dev pricing response");
            None
        }
    }
}

fn parse_models_dev_pricing(
    providers: HashMap<String, ModelsDevProvider>,
    aliases: &HashMap<String, String>,
) -> HashMap<String, ModelRates> {
    let mut out = HashMap::new();
    for (provider_id, provider) in providers {
        for (model_key, model) in provider.models {
            let Some(cost) = model.cost else { continue };
            let (Some(input), Some(output)) = (cost.input, cost.output) else {
                continue;
            };
            // First-party providers use bare model keys (`claude-opus-4-5`),
            // so compose `provider/model` to line up with Plano routing names.
            let raw_key = format!("{provider_id}/{model_key}");
            let rates = ModelRates {
                input_per_million: input,
                output_per_million: output,
                cache_read_per_million: cost.cache_read,
            };
            let key = aliases.get(&raw_key).cloned().unwrap_or(raw_key);
            out.insert(key, rates);
            // Also register the bare model id as a fallback lookup.
            out.entry(model_key).or_insert(rates);
        }
    }
    out
}

#[derive(serde::Deserialize)]
struct PrometheusResponse {
    data: PrometheusData,
}

#[derive(serde::Deserialize)]
struct PrometheusData {
    result: Vec<PrometheusResult>,
}

#[derive(serde::Deserialize)]
struct PrometheusResult {
    metric: HashMap<String, String>,
    value: (f64, String), // (timestamp, value_str)
}

async fn fetch_prometheus_metrics(
    url: &str,
    query: &str,
    client: &reqwest::Client,
) -> HashMap<String, f64> {
    let query_url = format!("{}/api/v1/query", url.trim_end_matches('/'));
    match client
        .get(&query_url)
        .query(&[("query", query)])
        .send()
        .await
    {
        Ok(resp) => match resp.json::<PrometheusResponse>().await {
            Ok(prom) => prom
                .data
                .result
                .into_iter()
                .filter_map(|r| {
                    let model_name = r.metric.get("model_name")?.clone();
                    let value: f64 = r.value.1.parse().ok()?;
                    Some((model_name, value))
                })
                .collect(),
            Err(err) => {
                warn!(error = %err, url = %query_url, "failed to parse prometheus response");
                HashMap::new()
            }
        },
        Err(err) => {
            warn!(error = %err, url = %query_url, "failed to fetch prometheus metrics");
            HashMap::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::configuration::SelectionPreference;

    fn make_policy(prefer: SelectionPreference) -> SelectionPolicy {
        SelectionPolicy { prefer }
    }

    fn service_with(
        cost: HashMap<String, f64>,
        latency: HashMap<String, f64>,
    ) -> ModelMetricsService {
        ModelMetricsService {
            cost: Arc::new(RwLock::new(cost)),
            rates: Arc::new(RwLock::new(HashMap::new())),
            latency: Arc::new(RwLock::new(latency)),
        }
    }

    #[test]
    fn request_cost_openai_convention_subtracts_cached_from_prompt() {
        // input $3/M, output $15/M, cached read $0.30/M. prompt_tokens (=1000) INCLUDES
        // the 400 cached tokens → uncached = 600.
        let rates = ModelRates {
            input_per_million: 3.0,
            output_per_million: 15.0,
            cache_read_per_million: Some(0.30),
        };
        let (input, output) = rates.request_cost_usd(1000, 400, 0, 200, true, 0.1);
        // 600*3 + 400*0.30 = 1800 + 120 = 1920 micro-$/M → /1e6
        assert!((input - (1920.0 / 1_000_000.0)).abs() < 1e-12);
        assert!((output - (200.0 * 15.0 / 1_000_000.0)).abs() < 1e-12);
    }

    #[test]
    fn request_cost_anthropic_convention_prices_uncached_and_creation() {
        // Anthropic: prompt_tokens (=input_tokens=100) EXCLUDES cached read (30) and
        // creation (20). No published cached rate → falls back to input*discount.
        let rates = ModelRates {
            input_per_million: 3.0,
            output_per_million: 15.0,
            cache_read_per_million: None,
        };
        let (input, _output) = rates.request_cost_usd(100, 30, 20, 50, false, 0.1);
        // uncached 100*3 + cached 30*(3*0.1=0.3) + creation 20*3 = 300 + 9 + 60 = 369
        assert!((input - (369.0 / 1_000_000.0)).abs() < 1e-12);
    }

    #[test]
    fn test_rank_by_ascending_metric_picks_lowest_first() {
        let models = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let mut data = HashMap::new();
        data.insert("a".to_string(), 0.01);
        data.insert("b".to_string(), 0.005);
        data.insert("c".to_string(), 0.02);
        assert_eq!(
            rank_by_ascending_metric(&models, &data),
            vec!["b", "a", "c"]
        );
    }

    #[test]
    fn test_rank_by_ascending_metric_no_data_preserves_order() {
        let models = vec!["x".to_string(), "y".to_string()];
        let data = HashMap::new();
        assert_eq!(rank_by_ascending_metric(&models, &data), vec!["x", "y"]);
    }

    #[test]
    fn test_rank_by_ascending_metric_partial_data() {
        let models = vec!["a".to_string(), "b".to_string()];
        let mut data = HashMap::new();
        data.insert("b".to_string(), 100.0);
        assert_eq!(rank_by_ascending_metric(&models, &data), vec!["b", "a"]);
    }

    #[tokio::test]
    async fn test_rank_models_cheapest() {
        let service = service_with(
            {
                let mut m = HashMap::new();
                m.insert("gpt-4o".to_string(), 0.005);
                m.insert("gpt-4o-mini".to_string(), 0.0001);
                m
            },
            HashMap::new(),
        );
        let models = vec!["gpt-4o".to_string(), "gpt-4o-mini".to_string()];
        let result = service
            .rank_models(&models, &make_policy(SelectionPreference::Cheapest))
            .await;
        assert_eq!(result, vec!["gpt-4o-mini", "gpt-4o"]);
    }

    #[tokio::test]
    async fn test_rank_models_fastest() {
        let service = service_with(HashMap::new(), {
            let mut m = HashMap::new();
            m.insert("gpt-4o".to_string(), 200.0);
            m.insert("claude-sonnet".to_string(), 120.0);
            m
        });
        let models = vec!["gpt-4o".to_string(), "claude-sonnet".to_string()];
        let result = service
            .rank_models(&models, &make_policy(SelectionPreference::Fastest))
            .await;
        assert_eq!(result, vec!["claude-sonnet", "gpt-4o"]);
    }

    #[tokio::test]
    async fn test_rank_models_fallback_no_metrics() {
        let service = service_with(HashMap::new(), HashMap::new());
        let models = vec!["model-a".to_string(), "model-b".to_string()];
        let result = service
            .rank_models(&models, &make_policy(SelectionPreference::Cheapest))
            .await;
        assert_eq!(result, vec!["model-a", "model-b"]);
    }

    #[tokio::test]
    async fn test_rank_models_partial_data_appended_last() {
        let service = service_with(
            {
                let mut m = HashMap::new();
                m.insert("gpt-4o".to_string(), 0.005);
                m
            },
            HashMap::new(),
        );
        let models = vec!["gpt-4o-mini".to_string(), "gpt-4o".to_string()];
        let result = service
            .rank_models(&models, &make_policy(SelectionPreference::Cheapest))
            .await;
        assert_eq!(result, vec!["gpt-4o", "gpt-4o-mini"]);
    }

    #[tokio::test]
    async fn test_rank_models_none_preserves_order() {
        let service = service_with(
            {
                let mut m = HashMap::new();
                m.insert("gpt-4o-mini".to_string(), 0.0001);
                m.insert("gpt-4o".to_string(), 0.005);
                m
            },
            HashMap::new(),
        );
        let models = vec!["gpt-4o".to_string(), "gpt-4o-mini".to_string()];
        let result = service
            .rank_models(&models, &make_policy(SelectionPreference::None))
            .await;
        // none → original order, despite gpt-4o-mini being cheaper
        assert_eq!(result, vec!["gpt-4o", "gpt-4o-mini"]);
    }

    #[test]
    fn test_parse_do_pricing_scales_per_token_to_per_million() {
        // DO's catalog returns USD *per token* despite the `_per_million` names.
        // These are the real values from the live catalog.
        let json = r#"{
            "data": [
                {
                    "model_id": "digitalocean/anthropic-claude-4.6-sonnet",
                    "pricing": {
                        "input_price_per_million": 3e-6,
                        "output_price_per_million": 15e-6,
                        "cache_read_input_price_per_million": 3e-7
                    }
                },
                {
                    "model_id": "digitalocean/openai-gpt-4o",
                    "pricing": {
                        "input_price_per_million": 2.5e-6,
                        "output_price_per_million": 10e-6
                    }
                }
            ]
        }"#;
        let list: DoModelList = serde_json::from_str(json).unwrap();
        let rates = parse_do_pricing(list, &HashMap::new());

        // Scaled to per-million so the switch-cost gate compares real dollars.
        let sonnet = rates
            .get("digitalocean/anthropic-claude-4.6-sonnet")
            .unwrap();
        assert!((sonnet.input_per_million - 3.0).abs() < 1e-9);
        assert!((sonnet.output_per_million - 15.0).abs() < 1e-9);
        // DO *does* publish a cached-read rate — it must be captured, not dropped.
        assert_eq!(sonnet.cache_read_per_million, Some(0.3));

        let gpt4o = rates.get("digitalocean/openai-gpt-4o").unwrap();
        assert!((gpt4o.input_per_million - 2.5).abs() < 1e-9);
        assert_eq!(gpt4o.cache_read_per_million, None);

        // Regression: a ~5k-token switch off warm sonnet to cold gpt-4o must now
        // cost real dollars, not ~1e-8. This is the bug the live gate test caught.
        let switch_cost =
            5_000.0 / 1_000_000.0 * (gpt4o.input_per_million - sonnet.cached_input_rate(0.1));
        assert!(
            switch_cost > 0.01,
            "expected ~$0.011 of switch cost, got {switch_cost}"
        );
    }

    #[test]
    fn test_parse_do_pricing_reads_cache_rate_from_either_field_name() {
        // Real catalog shape (Jul 2026): DO publishes the cached-read rate under
        // both `cache_read_input_price_per_million` and `input_cache_read` for
        // some models, and only one of the two for others. All variants must
        // resolve; the explicit name wins when both are present.
        let json = r#"{
            "data": [
                {
                    "model_id": "kimi-k2.5",
                    "pricing": {
                        "input_price_per_million": 3.75e-7,
                        "output_price_per_million": 2.025e-6,
                        "cache_read_input_price_per_million": 2.03e-7,
                        "input_cache_read": 2.03e-7
                    }
                },
                {
                    "model_id": "glm-5",
                    "pricing": {
                        "input_price_per_million": 6e-7,
                        "output_price_per_million": 2.2e-6,
                        "input_cache_read": 1.1e-7
                    }
                },
                {
                    "model_id": "legacy-model",
                    "pricing": {
                        "input_price_per_million": 5e-7,
                        "output_price_per_million": 1e-6
                    }
                }
            ]
        }"#;
        let list: DoModelList = serde_json::from_str(json).unwrap();
        let rates = parse_do_pricing(list, &HashMap::new());

        // Both names present -> parsed (and scaled per-token -> per-million).
        let kimi = rates.get("kimi-k2.5").unwrap();
        assert!((kimi.input_per_million - 0.375).abs() < 1e-9);
        assert!((kimi.cache_read_per_million.unwrap() - 0.203).abs() < 1e-9);

        // Only the new `input_cache_read` name -> still parsed.
        let glm = rates.get("glm-5").unwrap();
        assert!((glm.cache_read_per_million.unwrap() - 0.11).abs() < 1e-9);

        // Neither -> None, so the budget falls back to input x cache_read_discount.
        let legacy = rates.get("legacy-model").unwrap();
        assert_eq!(legacy.cache_read_per_million, None);
        assert!((legacy.cached_input_rate(0.1) - 0.05).abs() < 1e-9);
    }

    #[test]
    fn test_parse_models_dev_pricing_composes_provider_keys() {
        let json = r#"{
            "anthropic": {
                "models": {
                    "claude-opus-4-5": {"cost": {"input": 5.0, "output": 25.0, "cache_read": 0.5}}
                }
            },
            "groq": {
                "models": {
                    "llama-3.3-70b-versatile": {"cost": {"input": 0.59, "output": 0.79}},
                    "whisper-large-v3-turbo": {"cost": null}
                }
            }
        }"#;
        let providers: HashMap<String, ModelsDevProvider> = serde_json::from_str(json).unwrap();
        let aliases = HashMap::new();
        let rates = parse_models_dev_pricing(providers, &aliases);

        let opus = rates.get("anthropic/claude-opus-4-5").unwrap();
        assert_eq!(opus.blended(), 30.0);
        assert_eq!(opus.cache_read_per_million, Some(0.5));
        let llama = rates.get("groq/llama-3.3-70b-versatile").unwrap();
        assert_eq!(llama.blended(), 1.38);
        assert_eq!(llama.cache_read_per_million, None);
        // bare fallback also registered
        assert_eq!(
            rates.get("claude-opus-4-5").map(|r| r.blended()),
            Some(30.0)
        );
        // models with no cost block are skipped
        assert!(!rates.contains_key("groq/whisper-large-v3-turbo"));
    }

    #[test]
    fn test_parse_models_dev_pricing_applies_aliases() {
        let json = r#"{
            "openai": {"models": {"gpt-oss-120b": {"cost": {"input": 1.0, "output": 2.0}}}}
        }"#;
        let providers: HashMap<String, ModelsDevProvider> = serde_json::from_str(json).unwrap();
        let mut aliases = HashMap::new();
        aliases.insert(
            "openai/gpt-oss-120b".to_string(),
            "openai/gpt-4o".to_string(),
        );
        let rates = parse_models_dev_pricing(providers, &aliases);

        assert_eq!(rates.get("openai/gpt-4o").map(|r| r.blended()), Some(3.0));
        assert!(!rates.contains_key("openai/gpt-oss-120b"));
    }

    #[test]
    fn test_cached_input_rate_prefers_published_rate() {
        let with_feed = ModelRates {
            input_per_million: 3.0,
            output_per_million: 15.0,
            cache_read_per_million: Some(0.3),
        };
        // Published cache_read wins; the discount is ignored.
        assert_eq!(with_feed.cached_input_rate(0.5), 0.3);

        let without_feed = ModelRates {
            input_per_million: 3.0,
            output_per_million: 15.0,
            cache_read_per_million: None,
        };
        // Falls back to input * discount.
        assert!((without_feed.cached_input_rate(0.1) - 0.3).abs() < 1e-9);
    }

    #[tokio::test]
    async fn test_model_rates_falls_back_to_bare_model_id() {
        let service = ModelMetricsService {
            cost: Arc::new(RwLock::new(HashMap::new())),
            rates: Arc::new(RwLock::new({
                let mut m = HashMap::new();
                m.insert(
                    "claude-sonnet-4-5".to_string(),
                    ModelRates {
                        input_per_million: 3.0,
                        output_per_million: 15.0,
                        cache_read_per_million: Some(0.3),
                    },
                );
                m
            })),
            latency: Arc::new(RwLock::new(HashMap::new())),
        };
        // provider-prefixed lookup falls back to the bare id
        let rates = service.model_rates("vercel/claude-sonnet-4-5").await;
        assert_eq!(rates.map(|r| r.input_per_million), Some(3.0));
        assert!(service.model_rates("unknown/model").await.is_none());
    }

    #[test]
    fn test_rank_by_ascending_metric_nan_treated_as_missing() {
        let models = vec![
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
            "d".to_string(),
        ];
        let mut data = HashMap::new();
        data.insert("a".to_string(), f64::NAN);
        data.insert("b".to_string(), 0.5);
        data.insert("c".to_string(), 0.1);
        // "d" has no entry at all
        let result = rank_by_ascending_metric(&models, &data);
        // c (0.1) < b (0.5), then NaN "a" and missing "d" appended in original order
        assert_eq!(result, vec!["c", "b", "a", "d"]);
    }

    // ---- cost-feed health gauges & refresh retention ----

    fn cost_source(provider: CostProvider, url: String) -> MetricsSource {
        MetricsSource::Cost(common::configuration::CostMetricsConfig {
            provider,
            url: Some(url),
            refresh_interval: None,
            model_aliases: None,
        })
    }

    #[tokio::test]
    async fn healthy_startup_fetch_publishes_models_loaded_and_timestamp() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/api.json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "anthropic": {
                        "models": {
                            "claude-sonnet-4-5": {"cost": {"input": 3.0, "output": 15.0, "cache_read": 0.3}}
                        }
                    }
                }"#,
            )
            .create_async()
            .await;

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let sources = vec![cost_source(
            CostProvider::ModelsDev,
            format!("{}/api.json", server.url()),
        )];

        let svc = bs_metrics::run_with_local_recorder(
            &recorder,
            ModelMetricsService::new(&sources, reqwest::Client::new()),
        )
        .await;

        // models.dev registers both `anthropic/claude-sonnet-4-5` and bare `claude-sonnet-4-5`
        assert!(svc.model_rates("anthropic/claude-sonnet-4-5").await.is_some());
        let rendered = handle.render();
        let loaded = bs_metrics::find_prom_metric(
            &rendered,
            "brightstaff_cost_feed_models_loaded",
            &[("provider", "models.dev")],
        )
        .expect("brightstaff_cost_feed_models_loaded gauge should exist");
        let last_ok = bs_metrics::find_prom_metric(
            &rendered,
            "brightstaff_cost_feed_last_success_timestamp_seconds",
            &[("provider", "models.dev")],
        )
        .expect("brightstaff_cost_feed_last_success_timestamp_seconds gauge should exist");

        assert_eq!(loaded, 2.0);
        assert!(
            last_ok > 0.0,
            "expected positive Unix timestamp, got {last_ok}"
        );
    }

    #[tokio::test]
    async fn failed_startup_fetch_http_500_publishes_zero_gauges() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/catalog")
            .with_status(500)
            .with_body("internal server error")
            .create_async()
            .await;

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let sources = vec![cost_source(
            CostProvider::Digitalocean,
            format!("{}/catalog", server.url()),
        )];

        let svc = bs_metrics::run_with_local_recorder(
            &recorder,
            ModelMetricsService::new(&sources, reqwest::Client::new()),
        )
        .await;

        assert!(svc.cost_snapshot().await.is_empty());
        let rendered = handle.render();
        assert_eq!(
            bs_metrics::find_prom_metric(
                &rendered,
                "brightstaff_cost_feed_models_loaded",
                &[("provider", "digitalocean")],
            ),
            Some(0.0)
        );
        assert_eq!(
            bs_metrics::find_prom_metric(
                &rendered,
                "brightstaff_cost_feed_last_success_timestamp_seconds",
                &[("provider", "digitalocean")],
            ),
            Some(0.0)
        );
    }

    #[tokio::test]
    async fn empty_catalog_on_startup_publishes_zero_gauges_for_both_providers() {
        let mut server = mockito::Server::new_async().await;
        let _m_dev = server
            .mock("GET", "/models-dev")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("{}")
            .create_async()
            .await;
        let _m_do = server
            .mock("GET", "/do")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":[]}"#)
            .create_async()
            .await;

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let sources = vec![
            cost_source(
                CostProvider::ModelsDev,
                format!("{}/models-dev", server.url()),
            ),
            cost_source(CostProvider::Digitalocean, format!("{}/do", server.url())),
        ];

        let _svc = bs_metrics::run_with_local_recorder(
            &recorder,
            ModelMetricsService::new(&sources, reqwest::Client::new()),
        )
        .await;

        let rendered = handle.render();
        for provider in ["models.dev", "digitalocean"] {
            assert_eq!(
                bs_metrics::find_prom_metric(
                    &rendered,
                    "brightstaff_cost_feed_models_loaded",
                    &[("provider", provider)],
                ),
                Some(0.0),
                "models_loaded should be 0 for empty {provider} catalog"
            );
            assert_eq!(
                bs_metrics::find_prom_metric(
                    &rendered,
                    "brightstaff_cost_feed_last_success_timestamp_seconds",
                    &[("provider", provider)],
                ),
                Some(0.0),
                "last_success_timestamp_seconds should be 0 for empty {provider} catalog"
            );
        }
    }

    #[tokio::test]
    async fn failed_or_empty_refresh_retains_rates_and_preserves_last_success_timestamp() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let cost_data = RwLock::new(HashMap::new());
        let rates_data = RwLock::new(HashMap::new());

        let initial_rates = HashMap::from([(
            "anthropic/claude-sonnet-4-5".to_string(),
            ModelRates {
                input_per_million: 3.0,
                output_per_million: 15.0,
                cache_read_per_million: Some(0.3),
            },
        )]);

        // Initial healthy load
        bs_metrics::run_with_local_recorder(
            &recorder,
            apply_cost_fetch(
                &cost_data,
                &rates_data,
                "models.dev",
                "https://models.dev/api.json",
                Some(initial_rates),
                true,
            ),
        )
        .await;

        let rendered_initial = handle.render();
        assert_eq!(
            bs_metrics::find_prom_metric(
                &rendered_initial,
                "brightstaff_cost_feed_models_loaded",
                &[("provider", "models.dev")],
            ),
            Some(1.0)
        );
        let ts_initial = bs_metrics::find_prom_metric(
            &rendered_initial,
            "brightstaff_cost_feed_last_success_timestamp_seconds",
            &[("provider", "models.dev")],
        )
        .unwrap();
        assert!(ts_initial > 0.0);

        tokio::time::sleep(Duration::from_millis(20)).await;

        // Failed refresh (None): retains rates, keeps prior timestamp unchanged.
        bs_metrics::run_with_local_recorder(
            &recorder,
            apply_cost_fetch(
                &cost_data,
                &rates_data,
                "models.dev",
                "https://models.dev/api.json",
                None,
                false,
            ),
        )
        .await;

        let retained = rates_data.read().await;
        assert_eq!(retained.len(), 1);
        assert!(retained.contains_key("anthropic/claude-sonnet-4-5"));
        drop(retained);
        let rendered_after_fail = handle.render();
        assert_eq!(
            bs_metrics::find_prom_metric(
                &rendered_after_fail,
                "brightstaff_cost_feed_models_loaded",
                &[("provider", "models.dev")],
            ),
            Some(1.0)
        );
        let ts_after_fail = bs_metrics::find_prom_metric(
            &rendered_after_fail,
            "brightstaff_cost_feed_last_success_timestamp_seconds",
            &[("provider", "models.dev")],
        )
        .unwrap();
        assert_eq!(ts_after_fail, ts_initial);

        // Empty catalog refresh (Some(empty)): still retains rates and keeps prior timestamp.
        bs_metrics::run_with_local_recorder(
            &recorder,
            apply_cost_fetch(
                &cost_data,
                &rates_data,
                "models.dev",
                "https://models.dev/api.json",
                Some(HashMap::new()),
                false,
            ),
        )
        .await;

        assert_eq!(rates_data.read().await.len(), 1);
        let rendered_after_empty = handle.render();
        assert_eq!(
            bs_metrics::find_prom_metric(
                &rendered_after_empty,
                "brightstaff_cost_feed_models_loaded",
                &[("provider", "models.dev")],
            ),
            Some(1.0)
        );
        let ts_after_empty = bs_metrics::find_prom_metric(
            &rendered_after_empty,
            "brightstaff_cost_feed_last_success_timestamp_seconds",
            &[("provider", "models.dev")],
        )
        .unwrap();
        assert_eq!(ts_after_empty, ts_initial);

        tokio::time::sleep(Duration::from_millis(20)).await;

        // Subsequent successful refresh updates both rates and timestamp.
        let updated_rates = HashMap::from([
            (
                "anthropic/claude-sonnet-4-5".to_string(),
                ModelRates {
                    input_per_million: 3.0,
                    output_per_million: 15.0,
                    cache_read_per_million: Some(0.3),
                },
            ),
            (
                "openai/gpt-4o".to_string(),
                ModelRates {
                    input_per_million: 2.5,
                    output_per_million: 10.0,
                    cache_read_per_million: Some(1.25),
                },
            ),
        ]);
        bs_metrics::run_with_local_recorder(
            &recorder,
            apply_cost_fetch(
                &cost_data,
                &rates_data,
                "models.dev",
                "https://models.dev/api.json",
                Some(updated_rates),
                false,
            ),
        )
        .await;

        assert_eq!(rates_data.read().await.len(), 2);
        let rendered_after_recover = handle.render();
        assert_eq!(
            bs_metrics::find_prom_metric(
                &rendered_after_recover,
                "brightstaff_cost_feed_models_loaded",
                &[("provider", "models.dev")],
            ),
            Some(2.0)
        );
        let ts_after_recover = bs_metrics::find_prom_metric(
            &rendered_after_recover,
            "brightstaff_cost_feed_last_success_timestamp_seconds",
            &[("provider", "models.dev")],
        )
        .unwrap();
        assert!(
            ts_after_recover > ts_initial,
            "expected timestamp to advance on recovery ({ts_after_recover} <= {ts_initial})"
        );
    }
}
