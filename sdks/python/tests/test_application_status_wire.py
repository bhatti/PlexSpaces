# SPDX-License-Identifier: AGPL-3.0-or-later
"""GetApplicationStatusResponse decoding against the golden vectors shared with the Go and
TypeScript SDKs (sdks/testdata/application_status_golden.json, verified against prost by
crates/wasm-runtime/tests/suite/application_status_golden_wire_tests.rs)."""

import json
from pathlib import Path

import pytest

from plexspaces.wire_application import (
    decode_application_get_status_response,
    decode_application_metrics_response,
)

_METRIC_MAPS = (
    "actor_counts", "counter_metrics", "latency_totals_ms", "latency_max_ms", "latency_samples",
)
_METRIC_SCALARS = ("supervisor_count", "uptime_seconds", "message_count", "error_count")
_UNSPECIFIED = "APPLICATION_STATUS_UNSPECIFIED"


def _golden_vectors():
    path = Path(__file__).resolve().parents[2] / "testdata" / "application_status_golden.json"
    return json.loads(path.read_text())["vectors"]


def _metrics_view(metrics):
    """The metrics fields every SDK surfaces; an absent field holds its default."""
    if metrics is None:
        return None
    view = {name: metrics.get(name, {}) for name in _METRIC_MAPS}
    view.update({name: metrics.get(name, 0) for name in _METRIC_SCALARS})
    return view


def _application_view(application):
    if application is None:
        return None
    return {
        "application_id": application.get("application_id", ""),
        "name": application.get("name", ""),
        "tenant_id": application.get("tenant_id", ""),
        "version": application.get("version", ""),
        "status": application.get("status", _UNSPECIFIED),
        "namespace": application.get("namespace", ""),
        "metrics": _metrics_view(application.get("metrics")),
    }


def _view(response):
    """What a decoded response (or a vector's ``fields``) says, with defaults filled in."""
    return {
        "application": _application_view(response.get("application")),
        "error": response.get("error", ""),
        "node_id": response.get("node_id", ""),
        "node_address": response.get("node_address", ""),
    }


@pytest.mark.parametrize("vector", _golden_vectors(), ids=lambda v: v["name"])
def test_golden_responses_decode_from_prost_bytes(vector):
    decoded = decode_application_get_status_response(bytes.fromhex(vector["hex"]))

    assert _view(decoded) == _view(vector["fields"])


def test_the_application_carries_tenant_version_status_namespace_and_supervisor_count():
    full = next(v for v in _golden_vectors() if v["name"] == "full_response_with_state")

    application = decode_application_get_status_response(bytes.fromhex(full["hex"]))["application"]

    assert application["tenant_id"] == "acme"
    assert application["version"] == "1.0.0"
    assert application["status"] == "APPLICATION_STATUS_RUNNING"
    assert application["namespace"] == "app"
    assert application["metrics"]["supervisor_count"] == 1


def test_bytes_that_put_the_application_at_field_one_do_not_produce_one():
    vector = next(
        v for v in _golden_vectors() if v["name"] == "application_at_field_one_is_not_the_application")

    decoded = decode_application_get_status_response(bytes.fromhex(vector["hex"]))

    assert "application" not in decoded


def test_a_truncated_field_keeps_what_came_before_it_and_never_raises():
    vector = next(v for v in _golden_vectors() if v["name"] == "truncated_field_keeps_the_prefix")
    data = bytes.fromhex(vector["hex"])

    assert decode_application_get_status_response(data) == {"error": "bad"}
    # Every cut of a valid payload decodes without an exception.
    full = bytes.fromhex(
        next(v for v in _golden_vectors() if v["name"] == "full_response_with_state")["hex"])
    for cut in range(len(full) + 1):
        assert isinstance(decode_application_get_status_response(full[:cut]), dict)
    assert decode_application_metrics_response(b"\x0a\x09abc") == {}
