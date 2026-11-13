# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Codecs for the tuplespace host imports (ts-write, ts-read).
# Matches sdks/go/plexspaces/tuplespace_proto_wire.go and
# sdks/typescript/src/wire/tuplespace-proto-wire.ts.

"""Protobuf wire codecs for the tuplespace host functions (ts-write, ts-read)."""

import struct
from typing import Any, List, Optional

from .wire_primitives import (
    _decode_varint,
    _encode_length_delimited,
    _encode_varint,
    _skip_field,
)


# ---------------------------------------------------------------------------
# TupleField encoding (matches proto TupleField oneof)
# ---------------------------------------------------------------------------
# TupleField proto layout:
#   integer = 1 (int64, varint)
#   float   = 2 (double, fixed64)
#   string  = 3 (string, length-delimited)
#   boolean = 4 (bool, varint)
#   binary  = 5 (bytes, length-delimited)
#   null    = 6 (bool, varint)
#   wildcard= 7 (bool, varint)

def _encode_tuple_field(value: Any, allow_wildcard: bool = False) -> bytes:
    """Encode a single value as a TupleField protobuf message body."""
    if value is None:
        if allow_wildcard:
            # wildcard field (field 7, bool=true) — matches any value in patterns
            return b'\x38' + _encode_varint(1)  # tag=7<<3|0=56=0x38
        # null field (field 6, bool=true) — actual null value in writes
        return b'\x30' + _encode_varint(1)  # tag=6<<3|0=48=0x30

    if allow_wildcard and value == "*":
        # wildcard field (field 7, bool=true)
        return b'\x38' + _encode_varint(1)  # tag=7<<3|0=56=0x38

    if isinstance(value, bool):
        # boolean field (field 4)
        return b'\x20' + _encode_varint(1 if value else 0)  # tag=4<<3|0=32=0x20

    if isinstance(value, int) and not isinstance(value, bool):
        # integer field (field 1, int64 varint)
        return b'\x08' + _encode_varint(value)  # tag=1<<3|0=8=0x08

    if isinstance(value, float):
        if value == int(value) and -2**63 <= int(value) <= 2**63 - 1:
            # Integer-valued float → encode as int64
            return b'\x08' + _encode_varint(int(value))
        # double field (field 2, fixed64 LE)
        return b'\x11' + struct.pack('<d', value)  # tag=2<<3|1=17=0x11

    if isinstance(value, str):
        # string field (field 3, length-delimited)
        encoded = value.encode('utf-8')
        return b'\x1a' + _encode_varint(len(encoded)) + encoded  # tag=3<<3|2=26=0x1a

    if isinstance(value, (bytes, bytearray)):
        # binary field (field 5, length-delimited)
        return b'\x2a' + _encode_varint(len(value)) + bytes(value)  # tag=5<<3|2=42=0x2a

    raise ValueError(f"unsupported tuple field type: {type(value).__name__}")


def _encode_tuple_fields(values: list, allow_wildcard: bool = False) -> bytes:
    """Encode a list of values as repeated TupleField (Tuple.fields = field 2)."""
    out = b''
    for v in values:
        tf = _encode_tuple_field(v, allow_wildcard)
        out += _encode_length_delimited(2, tf)  # Tuple.fields = field 2
    return out


# ---------------------------------------------------------------------------
# WriteRequest / ReadRequest / ReadResponse encoding
# ---------------------------------------------------------------------------

def encode_write_request(tuple_values: list) -> bytes:
    """
    Encode a list of values as a tuplespace WriteRequest protobuf.

    WriteRequest { string request_id = 1; repeated Tuple tuples = 2; }
    Tuple { repeated TupleField fields = 2; }
    """
    tuple_body = _encode_tuple_fields(tuple_values, allow_wildcard=False)
    return _encode_length_delimited(2, tuple_body)  # WriteRequest.tuples = field 2


def encode_read_request(
    pattern: list,
    take: bool = False,
    max_results: int = 100,
) -> bytes:
    """
    Encode a pattern as a tuplespace ReadRequest protobuf.

    ReadRequest {
        string request_id = 1;
        Tuple template = 2;
        Duration timeout = 3;
        bool blocking = 4;
        bool take = 5;
        int32 max_results = 6;
    }

    Pattern values: use None or "*" for wildcards.
    """
    template_body = _encode_tuple_fields(pattern, allow_wildcard=True)
    out = _encode_length_delimited(2, template_body)  # ReadRequest.template = field 2
    if take:
        out += b'\x28\x01'  # field 5 (take) = true: tag=5<<3|0=40=0x28, value=1
    out += b'\x30' + _encode_varint(max_results)  # field 6 (max_results): tag=6<<3|0=48=0x30
    return out


# ---------------------------------------------------------------------------
# ReadResponse decoding
# ---------------------------------------------------------------------------

def _decode_tuple_field_msg(data: bytes) -> Any:
    """Decode a TupleField message body into a Python value."""
    pos = 0
    last = None
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        field_num = tag_val >> 3
        wire_type = tag_val & 7

        if wire_type == 0:  # varint
            val, n = _decode_varint(data, pos)
            pos += n
            if field_num == 1:  # integer
                # Decode as signed int64
                if val > 0x7FFFFFFFFFFFFFFF:
                    val -= 0x10000000000000000
                last = val
            elif field_num == 4:  # boolean
                last = val != 0
            elif field_num in (6, 7):  # null or wildcard
                last = None
        elif wire_type == 1:  # fixed64 (double)
            if pos + 8 > len(data):
                raise ValueError("double underflow")
            last = struct.unpack('<d', data[pos:pos + 8])[0]
            pos += 8
        elif wire_type == 2:  # length-delimited
            length, n = _decode_varint(data, pos)
            pos += n
            chunk = data[pos:pos + length]
            pos += length
            if field_num in (3, 5):  # string or binary
                last = chunk.decode('utf-8', errors='replace')
        else:
            pos = _skip_field(data, pos, wire_type)
    return last


def _decode_tuple_msg(data: bytes) -> list:
    """Decode a Tuple message body into a list of field values."""
    fields = []
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        field_num = tag_val >> 3
        wire_type = tag_val & 7
        if field_num == 2 and wire_type == 2:  # Tuple.fields
            length, n = _decode_varint(data, pos)
            pos += n
            sub = data[pos:pos + length]
            pos += length
            fields.append(_decode_tuple_field_msg(sub))
        else:
            pos = _skip_field(data, pos, wire_type)
    return fields


def decode_read_response(data: bytes) -> List[list]:
    """
    Decode a ReadResponse protobuf into a list of tuples.

    ReadResponse { string request_id = 1; repeated Tuple tuples = 2; }
    """
    if not data:
        return []
    tuples = []
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        field_num = tag_val >> 3
        wire_type = tag_val & 7
        if field_num == 2 and wire_type == 2:  # ReadResponse.tuples
            length, n = _decode_varint(data, pos)
            pos += n
            sub = data[pos:pos + length]
            pos += length
            tuples.append(_decode_tuple_msg(sub))
        else:
            pos = _skip_field(data, pos, wire_type)
    return tuples


def decode_read_response_first(data: bytes) -> Optional[list]:
    """Decode ReadResponse and return the first tuple, or None."""
    tuples = decode_read_response(data)
    return tuples[0] if tuples else None


def decode_read_response_all(data: bytes) -> List[list]:
    """Decode ReadResponse and return all tuples."""
    return decode_read_response(data)
