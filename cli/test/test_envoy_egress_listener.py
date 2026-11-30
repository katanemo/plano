"""Render the real Envoy template and check the internal LLM egress listener."""

import os
import shutil

import yaml

from planoai.config_generator import validate_and_render_schema

REPO_CONFIG_DIR = os.path.join(os.path.dirname(__file__), "..", "..", "config")

PLANO_CONFIG = """
version: v0.3.0

model_providers:
  - model: openai/gpt-4o-mini
    access_key: $OPENAI_API_KEY
    default: true
  - model: openai/gpt-4o
    access_key: $OPENAI_API_KEY

listeners:
  - name: llm
    type: model
    port: 12000
"""


def _render(tmp_path, monkeypatch):
    shutil.copy(os.path.join(REPO_CONFIG_DIR, "envoy.template.yaml"), tmp_path)
    schema = tmp_path / "plano_config_schema.yaml"
    shutil.copy(os.path.join(REPO_CONFIG_DIR, "plano_config_schema.yaml"), schema)
    config = tmp_path / "plano_config.yaml"
    config.write_text(PLANO_CONFIG)
    envoy_out = tmp_path / "envoy.yaml"

    monkeypatch.setenv("OPENAI_API_KEY", "test-key")
    monkeypatch.setenv("TEMPLATE_ROOT", str(tmp_path))
    monkeypatch.setenv("ENVOY_CONFIG_TEMPLATE_FILE", "envoy.template.yaml")
    monkeypatch.setenv("PLANO_CONFIG_FILE", str(config))
    monkeypatch.setenv("PLANO_CONFIG_SCHEMA_FILE", str(schema))
    monkeypatch.setenv("PLANO_CONFIG_FILE_RENDERED", str(tmp_path / "rendered.yaml"))
    monkeypatch.setenv("ENVOY_CONFIG_FILE_RENDERED", str(envoy_out))

    validate_and_render_schema()
    return yaml.safe_load(envoy_out.read_text())


def _listener(envoy, name):
    for listener in envoy["static_resources"]["listeners"]:
        if listener["name"] == name:
            return listener
    raise AssertionError(f"listener {name} not found")


def _llm_gateway_plugin_config(listener):
    hcm = listener["filter_chains"][0]["filters"][0]["typed_config"]
    for http_filter in hcm["http_filters"]:
        value = http_filter.get("typed_config", {}).get("value", {})
        config = value.get("config", {})
        if config.get("root_id") == "llm_gateway":
            return yaml.safe_load(config["configuration"]["value"])
    raise AssertionError("llm_gateway filter not found")


def test_internal_egress_listener_binds_to_loopback(tmp_path, monkeypatch):
    envoy = _render(tmp_path, monkeypatch)

    address = _listener(envoy, "egress_traffic_llm")["address"]["socket_address"]
    assert address["address"] == "127.0.0.1"
    assert address["port_value"] == 12001


def test_internal_egress_listener_requires_provider_hint(tmp_path, monkeypatch):
    envoy = _render(tmp_path, monkeypatch)

    plugin_config = _llm_gateway_plugin_config(_listener(envoy, "egress_traffic_llm"))
    assert plugin_config["require_provider_hint"] is True
    # The rest of the gateway config is still delivered to the filter.
    assert plugin_config["model_providers"]


def test_model_listener_stays_on_configured_address(tmp_path, monkeypatch):
    envoy = _render(tmp_path, monkeypatch)

    address = _listener(envoy, "egress_traffic")["address"]["socket_address"]
    assert address["address"] == "0.0.0.0"
    assert address["port_value"] == 12000
