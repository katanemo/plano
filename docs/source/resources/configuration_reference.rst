.. _configuration_reference:

Configuration Reference
=======================

The following is a complete reference of the ``plano_config.yml`` that controls the behavior of a single instance of
the Plano gateway. This where you enable capabilities like routing to upstream LLm providers, defining prompt_targets
where prompts get routed to, apply guardrails, and enable critical agent observability features.

Model provider headers
----------------------

Each entry under ``model_providers`` (or the legacy ``llm_providers`` alias) may include a ``headers`` map of extra
HTTP headers that Plano adds to upstream LLM requests. Plano applies these headers after it sets authentication from
``access_key`` or ``passthrough_auth``, so you can supply provider-specific metadata without replacing the configured
credentials.

- **Type:** map of strings (header name → value)
- **Optional:** yes
- **Common uses:** required ``User-Agent`` values, organization or account identifiers, or other headers some APIs expect

.. code-block:: yaml

    model_providers:
      - model: moonshotai/kimi-for-coding
        access_key: $MOONSHOTAI_API_KEY
        base_url: https://api.kimi.com/coding/v1
        headers:
          User-Agent: "KimiCLI/1.3"

Routing budget
--------------

The optional ``routing.routing_budget`` block enables a per-session cost gate on model switching while a session's
upstream prompt cache is plausibly warm. Presence of this block turns the gate on and requires a ``type: cost`` entry
under ``model_metrics_sources``.

- ``max_switch_spend_pct`` (required, ``0``–``100``) — cap on cumulative switching overhead as a percentage of the
  session's running never-switch baseline (``0`` allows only outright-cheaper switches; typical range ``10``–``30``).
- ``replenish_on_rebind`` (optional, default ``true``) — reset running baseline and switch-spend totals when a cold
  session re-binds.
- ``cache_read_discount`` (optional, ``0``–``1``, default ``0.1``) — fallback multiplier
  (``input_rate × cache_read_discount``) used when the pricing feed omits a model's cached-read rate. Applies to both
  switch-cost estimates (the warm anchor and any warm return candidate) and the never-switch baseline read cost.
- ``record_counterfactual`` (optional, default ``false``) — record ``plano.switch.counterfactual_route`` on vetoed
  switches for offline evaluation.

.. code-block:: yaml

    routing:
      routing_budget:
        max_switch_spend_pct: 20
        replenish_on_rebind: true
        cache_read_discount: 0.1
        record_counterfactual: false

**Pricing-feed degradation modes and telemetry:**

1. **Unreachable or empty pricing feed:** If the configured cost feed fails or returns an empty catalog at startup,
   no rates are loaded (``brightstaff_cost_feed_models_loaded == 0`` and
   ``brightstaff_cost_feed_last_success_timestamp_seconds == 0``) and every routing-budget switch check fails open
   (``brightstaff_session_switch_decisions_total{decision="allowed",reason="no_pricing"}``). If a periodic refresh fails
   or returns an empty catalog, Plano retains the previously loaded rates so transient outages do not disable active
   budgets, while ``brightstaff_cost_feed_last_success_timestamp_seconds`` stops advancing so staleness alerts
   (``time() - brightstaff_cost_feed_last_success_timestamp_seconds > ...``) fire.
2. **Missing cached-read rates:** When a model's catalog entry omits a cached-read rate, Plano estimates it as
   ``input_rate × cache_read_discount``, affecting both the switch cost and the never-switch baseline. Monitor
   ``brightstaff_routing_budget_cached_rate_fallbacks_total{provider,model,kind}``
   (``kind="switch_cost"`` or ``kind="baseline"``) and the OpenTelemetry routing-span attributes
   ``plano.switch.cached_rate_fallback`` and ``plano.session.baseline_cached_rate_fallback``.

The example below includes this and other provider options in context.

.. literalinclude:: includes/plano_config_full_reference.yaml
    :language: yaml
    :linenos:
    :caption: :download:`Plano Configuration - Full Reference <includes/plano_config_full_reference.yaml>`
