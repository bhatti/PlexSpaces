# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Response decoders for the shard group and collective host imports.
# Mirrors sdks/go/plexspaces/host_actor_api_wire_wasm.go.

"""Protobuf wire decoders for the shard group / collective host responses."""

from typing import Any, Dict, List, Optional

from .wire_primitives import (
    _decode_varint,
    _parse_common_message,
    _parse_duration_ms,
    _payload_to_any,
    _read_length_delimited,
    _skip_field,
)


def decode_bulk_update_shard_group_response(data: bytes) -> Dict[str, Any]:
    """
    Decode BulkUpdateShardGroupResponse proto.

    BulkUpdateShardGroupResponse {
        string request_id = 1;
        uint32 updates_sent = 2;
        uint32 updates_succeeded = 3;
        uint32 updates_failed = 4;
        repeated ShardUpdateStats shard_stats = 5;
        repeated string errors = 6;
    }
    """
    out: Dict[str, Any] = {
        'request_id': '',
        'updates_sent': 0,
        'updates_succeeded': 0,
        'updates_failed': 0,
        'shard_stats': [],
        'errors': [],
    }
    if not data:
        return out
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 1 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['request_id'] = chunk.decode('utf-8', errors='replace')
        elif fn == 2 and wt == 0:
            v, n = _decode_varint(data, pos)
            pos += n
            out['updates_sent'] = v
        elif fn == 3 and wt == 0:
            v, n = _decode_varint(data, pos)
            pos += n
            out['updates_succeeded'] = v
        elif fn == 4 and wt == 0:
            v, n = _decode_varint(data, pos)
            pos += n
            out['updates_failed'] = v
        elif fn == 5 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['shard_stats'].append(_parse_shard_update_stats(chunk))
        elif fn == 6 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['errors'].append(chunk.decode('utf-8', errors='replace'))
        else:
            pos = _skip_field(data, pos, wt)
    return out


def _parse_shard_update_stats(data: bytes) -> Dict[str, Any]:
    """Parse ShardUpdateStats proto: shard_id=1, actor_id=2, sent=3, succeeded=4, failed=5."""
    out: Dict[str, Any] = {'shard_id': 0, 'shard_actor_id': '', 'updates_sent': 0,
                            'updates_succeeded': 0, 'updates_failed': 0}
    if not data:
        return out
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 1 and wt == 0:
            v, n = _decode_varint(data, pos); pos += n; out['shard_id'] = v
        elif fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['shard_actor_id'] = chunk.decode('utf-8', errors='replace')
        elif fn == 3 and wt == 0:
            v, n = _decode_varint(data, pos); pos += n; out['updates_sent'] = v
        elif fn == 4 and wt == 0:
            v, n = _decode_varint(data, pos); pos += n; out['updates_succeeded'] = v
        elif fn == 5 and wt == 0:
            v, n = _decode_varint(data, pos); pos += n; out['updates_failed'] = v
        else:
            pos = _skip_field(data, pos, wt)
    return out


# ---------------------------------------------------------------------------
# Shard group response decoders
# ---------------------------------------------------------------------------

def _parse_scatter_gather_stats(data: Optional[bytes]) -> Dict[str, Any]:
    out: Dict[str, Any] = {'shards_queried': 0, 'shards_responded': 0, 'shards_failed': 0}
    if not data:
        return out
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 4 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['max_latency'] = {'ms': _parse_duration_ms(chunk)}
        elif wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            if fn == 1:
                out['shards_queried'] = val
            elif fn == 2:
                out['shards_responded'] = val
            elif fn == 3:
                out['shards_failed'] = val
        else:
            pos = _skip_field(data, pos, wt)
    return out


def _parse_shard_query_response(data: bytes) -> Dict[str, Any]:
    """Decode a ShardQueryResponse proto message.

    ShardQueryResponse {
        string request_id = 1;
        uint32 shard_id = 2;
        string shard_actor_id = 3;
        Message response = 4;
        Duration latency = 5;
        bool success = 6;
        string error = 7;
    }
    """
    out: Dict[str, Any] = {}
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 2 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            out['shard_id'] = val
        elif fn == 3 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['shard_actor_id'] = chunk.decode('utf-8', errors='replace')
        elif fn == 4 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            _, pl = _parse_common_message(chunk)
            p = _payload_to_any(pl)
            out['payload'] = p
            out['response'] = p
        elif fn == 5 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['latency_ms'] = _parse_duration_ms(chunk)
        elif fn == 6 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            out['success'] = val != 0
        elif fn == 7 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['error'] = chunk.decode('utf-8', errors='replace')
        else:
            pos = _skip_field(data, pos, wt)
    return out


def _parse_data_parallel_config(data: bytes) -> Dict[str, Any]:
    out: Dict[str, Any] = {}
    pos = 0
    partition_map = {1: 'PARTITION_STRATEGY_HASH', 2: 'PARTITION_STRATEGY_RANGE',
                     3: 'PARTITION_STRATEGY_CONSISTENT_HASH', 99: 'PARTITION_STRATEGY_CUSTOM'}
    rebalance_map = {1: 'REBALANCE_POLICY_NONE', 2: 'REBALANCE_POLICY_ON_SCALE',
                     3: 'REBALANCE_POLICY_LOAD_BASED'}
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 1 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['group_id'] = chunk.decode('utf-8', errors='replace')
        elif fn == 2 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            out['shard_count'] = val
        elif fn == 3 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            out['partition_strategy'] = partition_map.get(val, 'PARTITION_STRATEGY_UNSPECIFIED')
        elif fn == 4 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            out['rebalance_policy'] = rebalance_map.get(val, 'REBALANCE_POLICY_UNSPECIFIED')
        else:
            pos = _skip_field(data, pos, wt)
    return out


def _parse_shard_group(data: bytes) -> Dict[str, Any]:
    """Decode a ShardGroup proto message."""
    out: Dict[str, Any] = {'metadata': {}, 'rebalance_status': None}
    shard_ids: List[str] = []
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 1 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            cfg = _parse_data_parallel_config(chunk)
            out.update(cfg)
        elif fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['actor_type'] = chunk.decode('utf-8', errors='replace')
        elif fn == 3 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            shard_ids.append(chunk.decode('utf-8', errors='replace'))
        else:
            pos = _skip_field(data, pos, wt)
    out['shard_actor_ids'] = shard_ids
    return out


def decode_create_shard_group_response(data: bytes) -> Dict[str, Any]:
    """
    Decode CreateShardGroupResponse proto.

    CreateShardGroupResponse { string request_id = 1; ShardGroup group = 2; }
    Returns a dict with shard_actor_ids, group_id, shard_count, etc.
    """
    if not data:
        return {}
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 2 and wt == 2:
            chunk, _ = _read_length_delimited(data, pos)
            return _parse_shard_group(chunk)
        pos = _skip_field(data, pos, wt)
    return {}


def decode_scatter_gather_response(data: bytes) -> Dict[str, Any]:
    """
    Decode ScatterGatherResponse proto.

    ScatterGatherResponse {
        string request_id = 1;
        Message result = 2;
        repeated ShardQueryResponse shard_responses = 3;
        ScatterGatherStats stats = 4;
    }
    """
    out: Dict[str, Any] = {'shard_responses': []}
    if not data:
        out['stats'] = _parse_scatter_gather_stats(None)
        return out
    shards = []
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            _, pl = _parse_common_message(chunk)
            out['result'] = _payload_to_any(pl)
        elif fn == 3 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            shards.append(_parse_shard_query_response(chunk))
        elif fn == 4 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['stats'] = _parse_scatter_gather_stats(chunk)
        else:
            pos = _skip_field(data, pos, wt)
    out['shard_responses'] = shards
    if 'stats' not in out:
        out['stats'] = _parse_scatter_gather_stats(None)
    return out


def _decode_shards_and_stats_response(data: bytes, result_field: bool = False) -> Dict[str, Any]:
    """
    Shared decoder for broadcast/barrier (request_id=1, shards=2, stats=3)
    and reduce/all-reduce (request_id=1, result=2, shards=3, stats=4).
    """
    out: Dict[str, Any] = {}
    shards = []
    if not data:
        out['shard_responses'] = shards
        out['stats'] = _parse_scatter_gather_stats(None)
        return out
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if result_field and fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            _, pl = _parse_common_message(chunk)
            out['result'] = _payload_to_any(pl)
        elif fn == (3 if result_field else 2) and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            shards.append(_parse_shard_query_response(chunk))
        elif fn == (4 if result_field else 3) and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['stats'] = _parse_scatter_gather_stats(chunk)
        else:
            pos = _skip_field(data, pos, wt)
    out['shard_responses'] = shards
    if 'stats' not in out:
        out['stats'] = _parse_scatter_gather_stats(None)
    return out


def decode_broadcast_shard_group_response(data: bytes) -> Dict[str, Any]:
    """Decode BroadcastShardGroupResponse proto (request_id=1, shards=2, stats=3)."""
    return _decode_shards_and_stats_response(data, result_field=False)


def decode_barrier_shard_group_response(data: bytes) -> Dict[str, Any]:
    """Decode BarrierShardGroupResponse proto.

    Fields: request_id=1, shards=2, stats=3, round=4, arrived_shards=5, missing_shard_ids=6.
    """
    out = _decode_shards_and_stats_response(data, result_field=False)
    out['round'] = 0
    out['arrived_shards'] = 0
    missing: List[str] = []
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn in (4, 5) and wt == 0:
            value, n = _decode_varint(data, pos)
            pos += n
            out['round' if fn == 4 else 'arrived_shards'] = value
        elif fn == 6 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            missing.append(chunk.decode('utf-8'))
        else:
            pos = _skip_field(data, pos, wt)
    out['missing_shard_ids'] = missing
    return out


def decode_reduce_shard_group_response(data: bytes) -> Dict[str, Any]:
    """Decode ReduceShardGroupResponse proto (request_id=1, result=2, shards=3, stats=4)."""
    return _decode_shards_and_stats_response(data, result_field=True)


def decode_all_reduce_shard_group_response(data: bytes) -> Dict[str, Any]:
    """Decode AllReduceShardGroupResponse proto (request_id=1, result=2, shards=3, stats=4)."""
    return _decode_shards_and_stats_response(data, result_field=True)


def decode_map_shard_group_response(data: bytes) -> Dict[str, Any]:
    """
    Decode MapShardGroupResponse proto.

    MapShardGroupResponse {
        string request_id = 1;
        repeated ShardQueryResponse shard_results = 2;
        ScatterGatherStats stats = 3;
    }
    """
    out: Dict[str, Any] = {}
    shards = []
    if not data:
        out['shard_results'] = shards
        out['stats'] = _parse_scatter_gather_stats(None)
        return out
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            shards.append(_parse_shard_query_response(chunk))
        elif fn == 3 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            out['stats'] = _parse_scatter_gather_stats(chunk)
        else:
            pos = _skip_field(data, pos, wt)
    out['shard_results'] = shards
    if 'stats' not in out:
        out['stats'] = _parse_scatter_gather_stats(None)
    return out
