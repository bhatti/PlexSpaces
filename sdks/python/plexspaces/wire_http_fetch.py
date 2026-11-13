# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Codecs for the payloads the host.http-fetch import exchanges with the host.

"""Protobuf wire codecs for plexspaces.wasm.v1 HttpFetchRequest / HttpFetchResponse."""

from typing import Dict, Tuple

from .wire_primitives import (
    _append_string_map,
    _decode_string_map_entry,
    _decode_varint,
    _encode_length_delimited,
    _encode_varint,
    _read_length_delimited,
    _skip_field,
)


def encode_http_fetch_request(headers: Dict[str, str], body: bytes) -> bytes:
    """
    Encode plexspaces.wasm.v1.HttpFetchRequest for actor-world host.http-fetch.

    Link name, method, and path are WIT parameters; only headers and body are protobuf.
    """
    buf = _append_string_map(b"", 1, dict(headers))
    return buf + _encode_length_delimited(2, body)


def decode_http_fetch_response(data: bytes) -> Tuple[int, Dict[str, str], bytes]:
    """
    Decode plexspaces.wasm.v1.HttpFetchResponse from host.http-fetch result bytes.

    Returns:
        (status, headers, body_bytes)
    """
    status = 0
    headers: Dict[str, str] = {}
    body = b""
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 1 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            status = val
        elif fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            ek, ev = _decode_string_map_entry(chunk)
            headers[ek] = ev
        elif fn == 3 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            body = chunk
        else:
            pos = _skip_field(data, pos, wt)
    return status, headers, body


def encode_http_fetch_response(status: int, headers: Dict[str, str], body: bytes) -> bytes:
    """Encode HttpFetchResponse (for tests and tooling)."""
    out = b""
    if status:
        out += _encode_varint((1 << 3) | 0) + _encode_varint(int(status))
    out = _append_string_map(out, 2, dict(headers))
    return out + _encode_length_delimited(3, body)
