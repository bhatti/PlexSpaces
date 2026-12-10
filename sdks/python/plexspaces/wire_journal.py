# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Codec for the payload the host-durability journal-read import returns.

"""Protobuf wire codec for plexspaces.journaling.v1 JournalReadResponse / ActorEvent."""

from dataclasses import dataclass, field
from typing import Dict, List

from .wire_primitives import (
    _append_bytes_field,
    _append_string_field,
    _append_string_map,
    _append_varint_field,
    _decode_string_map_entry,
    _decode_varint,
    _encode_length_delimited,
    _parse_timestamp_ms,
    _read_length_delimited,
    _skip_field,
)


@dataclass
class ActorEvent:
    """One journaled event; ``timestamp_ms`` is the proto Timestamp in epoch milliseconds."""

    id: str = ""
    actor_id: str = ""
    sequence: int = 0
    event_type: str = ""
    event_data: bytes = b""
    timestamp_ms: int = 0
    caused_by: str = ""
    metadata: Dict[str, str] = field(default_factory=dict)


@dataclass
class JournalReadResponse:
    """One page of the event log; ``next_sequence`` is 0 when the log ends in this page."""

    events: List[ActorEvent] = field(default_factory=list)
    next_sequence: int = 0


def _decode_actor_event(data: bytes) -> ActorEvent:
    event = ActorEvent()
    pos = 0
    while pos < len(data):
        tag, n = _decode_varint(data, pos)
        pos += n
        number, wire_type = tag >> 3, tag & 7
        if wire_type == 0 and number == 3:
            event.sequence, n = _decode_varint(data, pos)
            pos += n
        elif wire_type == 2 and 1 <= number <= 8:
            chunk, pos = _read_length_delimited(data, pos)
            if number == 5:
                event.event_data = chunk
            elif number == 6:
                event.timestamp_ms = _parse_timestamp_ms(chunk)
            elif number == 8:
                key, value = _decode_string_map_entry(chunk)
                event.metadata[key] = value
            elif number in (1, 2, 4, 7):
                name = {1: "id", 2: "actor_id", 4: "event_type", 7: "caused_by"}[number]
                setattr(event, name, chunk.decode("utf-8"))
        else:
            pos = _skip_field(data, pos, wire_type)
    return event


def decode_journal_read_response(data: bytes) -> JournalReadResponse:
    """Decode the bytes `journal-read` returns."""
    response = JournalReadResponse()
    pos = 0
    while pos < len(data):
        tag, n = _decode_varint(data, pos)
        pos += n
        number, wire_type = tag >> 3, tag & 7
        if number == 1 and wire_type == 2:
            chunk, pos = _read_length_delimited(data, pos)
            response.events.append(_decode_actor_event(chunk))
        elif number == 2 and wire_type == 0:
            response.next_sequence, n = _decode_varint(data, pos)
            pos += n
        else:
            pos = _skip_field(data, pos, wire_type)
    return response


def _encode_timestamp(ms: int) -> bytes:
    return _append_varint_field(
        _append_varint_field(b"", 1, ms // 1000), 2, (ms % 1000) * 1_000_000
    )


def _encode_actor_event(event: ActorEvent) -> bytes:
    buf = _append_string_field(b"", 1, event.id)
    buf = _append_string_field(buf, 2, event.actor_id)
    buf = _append_varint_field(buf, 3, event.sequence)
    buf = _append_string_field(buf, 4, event.event_type)
    buf = _append_bytes_field(buf, 5, event.event_data)
    if event.timestamp_ms:
        buf += _encode_length_delimited(6, _encode_timestamp(event.timestamp_ms))
    buf = _append_string_field(buf, 7, event.caused_by)
    return _append_string_map(buf, 8, event.metadata)


def encode_journal_read_response(response: JournalReadResponse) -> bytes:
    """Encode a page the way the host does (for the mock host and tests)."""
    buf = b""
    for event in response.events:
        buf += _encode_length_delimited(1, _encode_actor_event(event))
    return _append_varint_field(buf, 2, response.next_sequence)
