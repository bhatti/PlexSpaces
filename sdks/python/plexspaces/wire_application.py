# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Codecs for the application metrics and status payloads of the application host imports.
# Mirrors sdks/go/plexspaces/application_metrics_proto_wire.go.

"""Protobuf wire codecs for ApplicationMetrics and GetApplicationStatusResponse."""

from typing import Any, Dict, Tuple

from .wire_primitives import (
    _append_uint64_map,
    _append_varint_field,
    _decode_varint,
    _read_length_delimited,
    _skip_field,
    _to_int,
)


def encode_application_metrics(metrics: Dict[str, Any]) -> bytes:
    """
    Encode ApplicationMetrics proto.

    ApplicationMetrics {
        map<string, uint64> actor_counts = 1;
        uint32 supervisor_count = 2;
        uint64 uptime_seconds = 3;
        uint64 message_count = 4;
        uint64 error_count = 5;
        map<string, uint64> counter_metrics = 6;
        map<string, uint64> latency_totals_ms = 7;
        map<string, uint64> latency_max_ms = 8;
        map<string, uint64> latency_samples = 9;
    }
    """
    def _u64_map(m: Dict[str, Any]) -> Dict[str, int]:
        return {k: int(v) for k, v in m.items()} if isinstance(m, dict) else {}

    buf = b''
    buf = _append_uint64_map(buf, 1, _u64_map(metrics.get('actor_counts', {})))
    buf = _append_varint_field(buf, 2, _to_int(metrics.get('supervisor_count')))
    buf = _append_varint_field(buf, 3, _to_int(metrics.get('uptime_seconds')))
    buf = _append_varint_field(buf, 4, _to_int(metrics.get('message_count')))
    buf = _append_varint_field(buf, 5, _to_int(metrics.get('error_count')))
    buf = _append_uint64_map(buf, 6, _u64_map(metrics.get('counter_metrics', {})))
    buf = _append_uint64_map(buf, 7, _u64_map(metrics.get('latency_totals_ms', {})))
    buf = _append_uint64_map(buf, 8, _u64_map(metrics.get('latency_max_ms', {})))
    buf = _append_uint64_map(buf, 9, _u64_map(metrics.get('latency_samples', {})))
    return buf


# ---------------------------------------------------------------------------
# ApplicationMetrics response decoder
# ---------------------------------------------------------------------------

def _truncation_safe(fill, data: bytes) -> Dict[str, Any]:
    """Run ``fill(out, data)`` and return ``out``, keeping what it gathered if ``data`` ends in
    the middle of a field.

    Decision: a truncated field ends the decode with everything before it kept and nothing after
    it, and never raises. This is the result Go's decoders give (they return what they have), and
    the golden file ``sdks/testdata/application_status_golden.json`` pins it for every SDK.
    Rejected alternative: raising (the status of a running application would be lost for one bad
    trailing field).
    """
    out: Dict[str, Any] = {}
    try:
        fill(out, data)
    except ValueError:
        pass
    return out


def _parse_u64_map_entry(data: bytes) -> Tuple[str, int]:
    """Decode a map<string, uint64> entry."""
    key = ''
    val = 0
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 1 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            key = chunk.decode('utf-8', errors='replace')
        elif fn == 2 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
        else:
            pos = _skip_field(data, pos, wt)
    return key, val


def _merge_u64_map_field(out: Dict[str, Any], field: str, entry: bytes) -> None:
    k, v = _parse_u64_map_entry(entry)
    if not k:
        return
    acc = out.setdefault(field, {})
    acc[k] = v


def decode_application_metrics_response(data: bytes) -> Dict[str, Any]:
    """
    Decode ApplicationMetrics proto response.

    ApplicationMetrics {
        map<string, uint64> actor_counts = 1;
        uint32 supervisor_count = 2;
        uint64 uptime_seconds = 3;
        uint64 message_count = 4;
        uint64 error_count = 5;
        map<string, uint64> counter_metrics = 6;
        map<string, uint64> latency_totals_ms = 7;
        map<string, uint64> latency_max_ms = 8;
        map<string, uint64> latency_samples = 9;
    }

    Only the fields present on the wire appear in the result. A truncated field ends the decode
    with the fields before it kept.
    """
    return _truncation_safe(_fill_application_metrics, data)


def _fill_application_metrics(out: Dict[str, Any], data: bytes) -> None:
    pos = 0
    map_fields = {1: 'actor_counts', 6: 'counter_metrics', 7: 'latency_totals_ms',
                  8: 'latency_max_ms', 9: 'latency_samples'}
    scalar_fields = {2: 'supervisor_count', 3: 'uptime_seconds', 4: 'message_count',
                     5: 'error_count'}
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn in map_fields and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            _merge_u64_map_field(out, map_fields[fn], chunk)
        elif fn in scalar_fields and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            out[scalar_fields[fn]] = val
        else:
            pos = _skip_field(data, pos, wt)


def _parse_application_info(data: bytes) -> Dict[str, Any]:
    """Decode ApplicationInfo proto embedded in GetApplicationStatusResponse."""
    return _truncation_safe(_fill_application_info, data)


def _fill_application_info(out: Dict[str, Any], data: bytes) -> None:
    status_map = {0: 'APPLICATION_STATUS_UNSPECIFIED', 1: 'APPLICATION_STATUS_LOADING',
                  2: 'APPLICATION_STATUS_STARTING', 3: 'APPLICATION_STATUS_RUNNING',
                  4: 'APPLICATION_STATUS_STOPPING', 5: 'APPLICATION_STATUS_STOPPED',
                  6: 'APPLICATION_STATUS_FAILED'}
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 1 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['application_id'] = chunk.decode('utf-8', errors='replace')
        elif fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['name'] = chunk.decode('utf-8', errors='replace')
        elif fn == 3 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['tenant_id'] = chunk.decode('utf-8', errors='replace')
        elif fn == 4 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['version'] = chunk.decode('utf-8', errors='replace')
        elif fn == 5 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            out['status'] = status_map.get(val, f'APPLICATION_STATUS_{val}')
        elif fn == 7 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['metrics'] = decode_application_metrics_response(chunk)
        elif fn == 8 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['namespace'] = chunk.decode('utf-8', errors='replace')
        else:
            pos = _skip_field(data, pos, wt)


def decode_application_get_status_response(data: bytes) -> Dict[str, Any]:
    """
    Decode GetApplicationStatusResponse proto.

    GetApplicationStatusResponse {
        string request_id = 1;
        ApplicationInfo application = 2;
        ApplicationRuntimeState state = 3;
        string error = 4;
        string node_id = 5;
        string node_address = 6;
    }

    The result holds ``application`` (tenant_id, version, status as the enum name, namespace,
    metrics including supervisor_count; see ``_fill_application_info``), ``error``, ``node_id``
    and ``node_address``, each only when present on the wire. ``request_id``, ``state`` and
    ``deployed_at`` are skipped. A truncated field ends the decode with the fields before it
    kept (see ``_truncation_safe``).
    """
    return _truncation_safe(_fill_application_status, data)


def _fill_application_status(out: Dict[str, Any], data: bytes) -> None:
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['application'] = _parse_application_info(chunk)
        elif fn == 4 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['error'] = chunk.decode('utf-8', errors='replace')
        elif fn == 5 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['node_id'] = chunk.decode('utf-8', errors='replace')
        elif fn == 6 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['node_address'] = chunk.decode('utf-8', errors='replace')
        else:
            pos = _skip_field(data, pos, wt)
