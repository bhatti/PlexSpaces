# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Decoder for the Lock message the lock host imports return.

"""Protobuf wire decoder for plexspaces.locks.prv.Lock host results."""

from typing import Any, Dict

from .wire_primitives import (
    _decode_string_map_entry,
    _decode_varint,
    _parse_timestamp_ms,
    _read_length_delimited,
    _skip_field,
)


def decode_lock_response(data: bytes) -> Dict[str, Any]:
    """
    Decode a plexspaces.locks.prv.Lock protobuf into the JSON-friendly shape
    expected by Python lock helpers and examples.
    """
    if not data:
        return {}
    result: Dict[str, Any] = {
        "lock_key": "",
        "holder_id": "",
        "version": "",
        "expires_at_ms": 0,
        "lease_duration_secs": 0,
        "last_heartbeat_ms": 0,
        "metadata": {},
        "locked": False,
    }
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn in (1, 2, 3) and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            value = chunk.decode("utf-8", errors="replace")
            if fn == 1:
                result["lock_key"] = value
            elif fn == 2:
                result["holder_id"] = value
            else:
                result["version"] = value
        elif fn in (4, 6) and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            ts_ms = _parse_timestamp_ms(chunk)
            if fn == 4:
                result["expires_at_ms"] = ts_ms
            else:
                result["last_heartbeat_ms"] = ts_ms
        elif fn == 5 and wt == 0:
            value, n = _decode_varint(data, pos)
            pos += n
            result["lease_duration_secs"] = value
        elif fn == 7 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            key, value = _decode_string_map_entry(chunk)
            result["metadata"][key] = value
        elif fn == 8 and wt == 0:
            value, n = _decode_varint(data, pos)
            pos += n
            result["locked"] = value != 0
        else:
            pos = _skip_field(data, pos, wt)
    return result
