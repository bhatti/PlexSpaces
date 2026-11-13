# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Protobuf wire primitives shared by every host payload codec (tuplespace, http fetch,
# locks, shard groups, application metrics, object registry), so each codec module
# depends on this one instead of on its siblings.
#
# No external dependencies — works inside componentize-py WASM guests.

"""Raw protobuf wire primitives and the well-known types every codec shares."""

import json
from typing import Any, Dict, Tuple


# ---------------------------------------------------------------------------
# Protobuf wire primitives
# ---------------------------------------------------------------------------

def _encode_varint(value: int) -> bytes:
    """Encode a non-negative integer as a protobuf varint."""
    if value < 0:
        # Signed varint (two's complement, 10 bytes)
        value = value & 0xFFFFFFFFFFFFFFFF
    parts = []
    while value > 0x7F:
        parts.append((value & 0x7F) | 0x80)
        value >>= 7
    parts.append(value & 0x7F)
    return bytes(parts)


def _decode_varint(data: bytes, pos: int) -> Tuple[int, int]:
    """Decode a varint from data at pos. Returns (value, bytes_consumed)."""
    result = 0
    shift = 0
    start = pos
    for _ in range(10):
        if pos >= len(data):
            raise ValueError("varint buffer underflow")
        b = data[pos]
        pos += 1
        result |= (b & 0x7F) << shift
        if b < 0x80:
            return result, pos - start
        shift += 7
    raise ValueError("varint too long")


def _encode_length_delimited(field_num: int, inner: bytes) -> bytes:
    """Encode a length-delimited protobuf field (wire type 2)."""
    tag = _encode_varint((field_num << 3) | 2)
    length = _encode_varint(len(inner))
    return tag + length + inner


def _skip_fixed(data: bytes, pos: int, length: int) -> int:
    """Advance pos by length bytes, rejecting fields that run past the buffer."""
    if pos + length > len(data):
        raise ValueError("field underflow")
    return pos + length


def _skip_field(data: bytes, pos: int, wire_type: int) -> int:
    """Skip an unknown field in the wire data."""
    if wire_type == 0:  # varint
        _, n = _decode_varint(data, pos)
        return pos + n
    elif wire_type == 1:  # fixed64
        return _skip_fixed(data, pos, 8)
    elif wire_type == 2:  # length-delimited
        length, n = _decode_varint(data, pos)
        return _skip_fixed(data, pos + n, length)
    elif wire_type == 5:  # fixed32
        return _skip_fixed(data, pos, 4)
    else:
        raise ValueError(f"unknown wire type {wire_type}")


def _read_length_delimited(data: bytes, pos: int) -> Tuple[bytes, int]:
    """Read a length-delimited field. Returns (chunk, new_pos)."""
    length, n = _decode_varint(data, pos)
    pos += n
    end = pos + length
    if end > len(data):
        raise ValueError("length-delimited underflow")
    return data[pos:end], end


# ---------------------------------------------------------------------------
# Shared wire encoding helpers for shard group / application messages
# (Mirrors sdks/go/plexspaces/host_actor_api_wire_wasm.go)
# ---------------------------------------------------------------------------

def _append_string_field(buf: bytes, field_num: int, s: str) -> bytes:
    if not s:
        return buf
    return buf + _encode_length_delimited(field_num, s.encode('utf-8'))


def _append_bytes_field(buf: bytes, field_num: int, b: bytes) -> bytes:
    if not b:
        return buf
    return buf + _encode_length_delimited(field_num, b)


def _append_varint_field(buf: bytes, field_num: int, v: int) -> bytes:
    """Encode a uint32/uint64/enum varint field. Skips if v == 0."""
    if v == 0:
        return buf
    return buf + _encode_varint((field_num << 3) | 0) + _encode_varint(v)


def _append_uint64_map(buf: bytes, field_num: int, m: Dict[str, int]) -> bytes:
    """Encode a map<string, uint64> proto field."""
    for k, v in m.items():
        entry = _encode_length_delimited(1, k.encode('utf-8'))
        entry += _encode_varint((2 << 3) | 0) + _encode_varint(int(v))
        buf += _encode_length_delimited(field_num, entry)
    return buf


def _append_string_map(buf: bytes, field_num: int, m: Dict[str, str]) -> bytes:
    """Encode a map<string, string> proto field."""
    for k, v in m.items():
        entry = _encode_length_delimited(1, k.encode('utf-8'))
        entry += _encode_length_delimited(2, str(v).encode('utf-8'))
        buf += _encode_length_delimited(field_num, entry)
    return buf


def _decode_string_map_entry(entry: bytes) -> Tuple[str, str]:
    """Decode one protobuf map<string,string> entry message."""
    key = ""
    value = ""
    pos = 0
    while pos < len(entry):
        tag_val, n = _decode_varint(entry, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 1 and wt == 2:
            chunk, pos = _read_length_delimited(entry, pos)
            key = chunk.decode("utf-8", errors="replace")
        elif fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(entry, pos)
            value = chunk.decode("utf-8", errors="replace")
        else:
            pos = _skip_field(entry, pos, wt)
    return key, value


def _to_int(v: Any, default: int = 0) -> int:
    if v is None:
        return default
    try:
        return int(v)
    except (TypeError, ValueError):
        return default


# ---------------------------------------------------------------------------
# Well-known and common types (Duration, Timestamp, common.v1.Message)
# ---------------------------------------------------------------------------

def _encode_duration_from_ms(ms: int) -> bytes:
    """Encode google.protobuf.Duration from milliseconds."""
    if not ms:
        return b''
    sec = ms // 1000
    nanos = (ms % 1000) * 1_000_000
    d = b''
    if sec:
        d += _encode_varint((1 << 3) | 0) + _encode_varint(sec)
    if nanos:
        d += _encode_varint((2 << 3) | 0) + _encode_varint(nanos)
    return d


def _encode_common_message(message_type: str, payload: bytes) -> bytes:
    """Encode a plexspaces.common.v1.Message (message_type=field5, payload=field6)."""
    m = b''
    if message_type:
        m += _encode_length_delimited(5, message_type.encode('utf-8'))
    if payload:
        m += _encode_length_delimited(6, payload)
    return m


def _parse_duration_ms(data: bytes) -> int:
    """Decode google.protobuf.Duration to milliseconds."""
    pos = 0
    sec = 0
    nanos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            if fn == 1:
                sec = val
            elif fn == 2:
                nanos = val
        else:
            pos = _skip_field(data, pos, wt)
    return sec * 1000 + nanos // 1_000_000


def _parse_timestamp_ms(data: bytes) -> int:
    """Decode google.protobuf.Timestamp to Unix epoch milliseconds."""
    pos = 0
    sec = 0
    nanos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            if fn == 1:
                sec = val
            elif fn == 2:
                nanos = val
        else:
            pos = _skip_field(data, pos, wt)
    return sec * 1000 + nanos // 1_000_000


def _parse_common_message(data: bytes) -> Tuple[str, bytes]:
    """Decode a plexspaces.common.v1.Message, returning (message_type, payload)."""
    pos = 0
    msg_type = ''
    payload = b''
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 5 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            msg_type = chunk.decode('utf-8', errors='replace')
        elif fn == 6 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            payload = chunk
        else:
            pos = _skip_field(data, pos, wt)
    return msg_type, payload


def _payload_to_any(payload: bytes) -> Any:
    if not payload:
        return None
    try:
        return json.loads(payload.decode('utf-8'))
    except Exception:
        return payload.decode('utf-8', errors='replace')
