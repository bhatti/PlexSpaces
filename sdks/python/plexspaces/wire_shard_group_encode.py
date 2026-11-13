# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Request encoders for the shard group and collective host imports.
# Mirrors sdks/go/plexspaces/host_actor_api_wire_wasm.go.

"""Protobuf wire encoders for the shard group / collective host requests."""

import json
from typing import Any, Dict

from .wire_primitives import (
    _append_string_field,
    _append_string_map,
    _append_varint_field,
    _encode_common_message,
    _encode_duration_from_ms,
    _encode_length_delimited,
    _to_int,
)


def _partition_enum(s: str) -> int:
    s = s.lower().strip()
    if s in ('hash', 'partition_strategy_hash'):
        return 1
    if s == 'range':
        return 2
    if s in ('consistent_hash', 'consistent-hash'):
        return 3
    if s == 'custom':
        return 99
    return 0


def _rebalance_enum(s: str) -> int:
    s = s.lower().strip()
    if s in ('none', 'manual'):
        return 1
    if s in ('on_scale', 'on-scale'):
        return 2
    if s in ('load_based', 'load-based'):
        return 3
    return 0


def _node_placement_enum(s: str) -> int:
    s = s.lower().strip()
    if s in ('same_node', 'same-node'):
        return 1
    if s in ('from_registry', 'from-registry'):
        return 2
    if s in ('node_ids', 'node-ids'):
        return 3
    return 0


def _aggregation_enum(s: str) -> int:
    s = s.lower().strip()
    if s == 'concat':
        return 1
    if s == 'merge':
        return 2
    if s == 'first':
        return 3
    if s == 'majority':
        return 4
    return 0


def _reduction_enum(s: str) -> int:
    s = s.lower().strip()
    if s == 'sum':
        return 1
    if s == 'min':
        return 2
    if s == 'max':
        return 3
    if s == 'product':
        return 4
    if s == 'concat':
        return 5
    if s in ('bool_and', 'bool-and'):
        return 6
    if s in ('bool_or', 'bool-or'):
        return 7
    return 0


def _encode_node_placement(v: Any) -> bytes:
    """Encode NodePlacement proto message."""
    if not isinstance(v, dict) or not v:
        return b''
    p = b''
    strategy = _node_placement_enum(str(v.get('strategy', '')))
    p = _append_varint_field(p, 1, strategy)
    p = _append_string_field(p, 2, str(v.get('cluster', '')))
    for nid in v.get('node_ids', []):
        p = _append_string_field(p, 3, str(nid))
    rl = v.get('required_labels', {})
    if isinstance(rl, dict) and rl:
        p = _append_string_map(p, 4, {k: str(val) for k, val in rl.items()})
    for nid in v.get('avoid_node_ids', []):
        p = _append_string_field(p, 5, str(nid))
    al = v.get('affinity_labels', {})
    if isinstance(al, dict) and al:
        p = _append_string_map(p, 7, {k: str(val) for k, val in al.items()})
    return p


def _encode_data_parallel_config(
    group_id: str, shard_count: int, part: int, reb: int, placement: Any
) -> bytes:
    """Encode DataParallelConfig proto message."""
    c = b''
    c = _append_string_field(c, 1, group_id)
    c = _append_varint_field(c, 2, shard_count)
    c = _append_varint_field(c, 3, part)
    c = _append_varint_field(c, 4, reb)
    pb = _encode_node_placement(placement)
    if pb:
        c += _encode_length_delimited(5, pb)
    return c


def _cfg_get(m: Dict[str, Any], key: str) -> Any:
    """Get key from dict, falling back to m['config'][key]."""
    if key in m:
        return m[key]
    cfg = m.get('config', {})
    if isinstance(cfg, dict):
        return cfg.get(key)
    return None


# ---------------------------------------------------------------------------
# Shard group request encoders
# ---------------------------------------------------------------------------

def encode_create_shard_group_request(request: Dict[str, Any]) -> bytes:
    """
    Encode CreateShardGroupRequest proto.

    CreateShardGroupRequest {
        string request_id = 1;
        DataParallelConfig config = 2;
        string actor_type = 3;
        ActorConfig shard_config = 4;  (not supported)
        bytes initial_state = 5;
        map<string, string> metadata = 6;
    }
    """
    m = request
    group_id = str(_cfg_get(m, 'group_id') or '')
    shard_count = _to_int(_cfg_get(m, 'shard_count'))
    part = _partition_enum(str(_cfg_get(m, 'partition_strategy') or ''))
    reb = _rebalance_enum(str(_cfg_get(m, 'rebalance_policy') or ''))
    cfg = _encode_data_parallel_config(group_id, shard_count, part, reb, _cfg_get(m, 'placement'))
    out = _encode_length_delimited(2, cfg)
    out = _append_string_field(out, 3, str(m.get('actor_type', '')))
    # initial_state (field 5, bytes)
    st = m.get('initial_state')
    if st is not None:
        if isinstance(st, (bytes, bytearray)):
            out += _encode_length_delimited(5, bytes(st))
        elif isinstance(st, str) and st:
            out += _encode_length_delimited(5, st.encode('utf-8'))
        elif isinstance(st, dict):
            out += _encode_length_delimited(5, json.dumps(st).encode('utf-8'))
    # metadata (field 6, map<string, string>)
    meta = m.get('metadata', {})
    if isinstance(meta, dict) and meta:
        out = _append_string_map(out, 6, {k: str(v) for k, v in meta.items()})
    return out


def encode_scatter_gather_request(request: Dict[str, Any]) -> bytes:
    """
    Encode ScatterGatherRequest proto.

    ScatterGatherRequest {
        string request_id = 1;
        string group_id = 2;
        Message query = 3;
        Duration timeout = 4;
        ShardGroupAggregationStrategy aggregation = 5;
        uint32 min_responses = 6;
    }
    """
    m = request
    mt = str(m.get('message_type', ''))
    query = m.get('query', {})
    if isinstance(query, dict):
        if not mt:
            mt = str(query.get('op', ''))
        payload = json.dumps(query).encode('utf-8')
    else:
        payload = b'{}'
    qm = _encode_common_message(mt, payload)
    req = b''
    req = _append_string_field(req, 2, str(m.get('group_id', '')))
    req += _encode_length_delimited(3, qm)
    d = _encode_duration_from_ms(_to_int(m.get('timeout_ms')))
    if d:
        req += _encode_length_delimited(4, d)
    req = _append_varint_field(req, 5, _aggregation_enum(str(m.get('aggregation', ''))))
    req = _append_varint_field(req, 6, _to_int(m.get('min_responses')))
    return req


def encode_broadcast_shard_group_request(request: Dict[str, Any]) -> bytes:
    """
    Encode BroadcastShardGroupRequest proto.

    BroadcastShardGroupRequest {
        string request_id = 1;
        string group_id = 2;
        Message message = 3;
        Duration timeout = 4;
        uint32 min_acks = 5;
    }
    """
    m = request
    body = m.get('message', {})
    if not isinstance(body, dict):
        body = {}
    mt = str(m.get('message_type', '') or body.get('op', ''))
    payload = json.dumps(body).encode('utf-8')
    msg = _encode_common_message(mt, payload)
    req = b''
    req = _append_string_field(req, 2, str(m.get('group_id', '')))
    req += _encode_length_delimited(3, msg)
    d = _encode_duration_from_ms(_to_int(m.get('timeout_ms')))
    if d:
        req += _encode_length_delimited(4, d)
    req = _append_varint_field(req, 5, _to_int(m.get('min_acks')))
    return req


def _encode_reduce_like_request(request: Dict[str, Any]) -> bytes:
    """
    Shared encoder for ReduceShardGroupRequest and AllReduceShardGroupRequest.

    Both have the same wire layout:
        string request_id = 1;
        string group_id = 2;
        Message map_function = 3;
        Duration timeout = 4;
        uint32 min_responses = 5;
        CollectiveReduction reduction = 6;
        CollectiveTargetField target = 7;
    """
    m = request
    mt = str(m.get('message_type', ''))
    body = m.get('map_function', m.get('query', {}))
    if not isinstance(body, dict):
        body = {}
    if not mt:
        mt = str(body.get('op', ''))
    payload = json.dumps(body).encode('utf-8')
    mf = _encode_common_message(mt, payload)
    req = b''
    req = _append_string_field(req, 2, str(m.get('group_id', '')))
    req += _encode_length_delimited(3, mf)
    d = _encode_duration_from_ms(_to_int(m.get('timeout_ms')))
    if d:
        req += _encode_length_delimited(4, d)
    req = _append_varint_field(req, 5, _to_int(m.get('min_responses')))
    reduction = str(m.get('reduction', ''))
    req = _append_varint_field(req, 6, _reduction_enum(reduction))
    target = str(m.get('target', ''))
    if target:
        tf = _encode_length_delimited(1, target.encode('utf-8'))
        req += _encode_length_delimited(7, tf)
    return req


def encode_reduce_shard_group_request(request: Dict[str, Any]) -> bytes:
    """Encode ReduceShardGroupRequest proto."""
    return _encode_reduce_like_request(request)


def encode_all_reduce_shard_group_request(request: Dict[str, Any]) -> bytes:
    """Encode AllReduceShardGroupRequest proto."""
    return _encode_reduce_like_request(request)


def encode_map_shard_group_request(request: Dict[str, Any]) -> bytes:
    """
    Encode MapShardGroupRequest proto.

    MapShardGroupRequest {
        string request_id = 1;
        string group_id = 2;
        Message map_function = 3;
        Duration timeout = 4;
        uint32 min_responses = 5;
    }
    """
    m = request
    mt = str(m.get('message_type', ''))
    body = m.get('map_function', {})
    if not isinstance(body, dict):
        body = {}
    if not mt:
        mt = str(body.get('op', ''))
    payload = json.dumps(body).encode('utf-8')
    mf = _encode_common_message(mt, payload)
    req = b''
    req = _append_string_field(req, 2, str(m.get('group_id', '')))
    req += _encode_length_delimited(3, mf)
    d = _encode_duration_from_ms(_to_int(m.get('timeout_ms')))
    if d:
        req += _encode_length_delimited(4, d)
    req = _append_varint_field(req, 5, _to_int(m.get('min_responses')))
    return req


def encode_barrier_shard_group_request(request: Dict[str, Any]) -> bytes:
    """
    Encode BarrierShardGroupRequest proto.

    BarrierShardGroupRequest {
        string request_id = 1;
        string group_id = 2;
        string barrier_id = 3;
        uint64 round = 4;
        Duration timeout = 5;
        uint32 min_acks = 6;
    }
    """
    m = request
    req = b''
    req = _append_string_field(req, 2, str(m.get('group_id', '')))
    req = _append_string_field(req, 3, str(m.get('barrier_id', '')))
    req = _append_varint_field(req, 4, _to_int(m.get('round')))
    d = _encode_duration_from_ms(_to_int(m.get('timeout_ms')))
    if d:
        req += _encode_length_delimited(5, d)
    req = _append_varint_field(req, 6, _to_int(m.get('min_acks')))
    return req


def encode_bulk_update_shard_group_request(request: Dict[str, Any]) -> bytes:
    """
    Encode BulkUpdateShardGroupRequest proto.

    BulkUpdateShardGroupRequest {
        string request_id = 1;
        string group_id = 2;
        map<string, Message> updates = 3;  // partition_key -> message
        ConsistencyLevel consistency_level = 4;
        Duration timeout = 5;
        bool wait_for_responses = 6;
    }

    Input dict shape:
        {
            "group_id": str,
            "updates": [{"key": str, "payload": dict}],  # list OR dict keyed by partition_key
            "timeout_ms": int,
            "wait_for_responses": bool,   # default True
            "consistency_level": int,     # default 0 (eventual)
        }
    """
    m = request
    req = b''
    req = _append_string_field(req, 1, str(m.get('request_id', '')))
    req = _append_string_field(req, 2, str(m.get('group_id', '')))

    updates = m.get('updates', [])
    if isinstance(updates, dict):
        items = [{"key": k, "payload": v} for k, v in updates.items()]
    else:
        items = list(updates)

    for entry in items:
        partition_key = str(entry.get('key', ''))
        payload_dict = entry.get('payload', {})
        if not isinstance(payload_dict, dict):
            payload_dict = {}
        msg_type = str(payload_dict.get('op', ''))
        payload_bytes = json.dumps(payload_dict).encode('utf-8')
        msg_bytes = _encode_common_message(msg_type, payload_bytes)
        map_entry = b''
        map_entry = _append_string_field(map_entry, 1, partition_key)
        map_entry += _encode_length_delimited(2, msg_bytes)
        req += _encode_length_delimited(3, map_entry)

    req = _append_varint_field(req, 4, _to_int(m.get('consistency_level', 0)))
    d = _encode_duration_from_ms(_to_int(m.get('timeout_ms', 5000)))
    if d:
        req += _encode_length_delimited(5, d)
    wait = m.get('wait_for_responses', True)
    if wait:
        req = _append_varint_field(req, 6, 1)
    return req
