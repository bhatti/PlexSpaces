# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Codec for the payload the host-tasks task-get import returns.

"""Protobuf wire codec for plexspaces.tasks.v1 TaskRecord / TaskResult.

``spec`` (field 2) is the caller's own submission and is neither decoded nor encoded.
"""

from dataclasses import dataclass
from typing import Optional

from .wire_primitives import (
    _append_bytes_field,
    _append_string_field,
    _append_varint_field,
    _decode_varint,
    _encode_length_delimited,
    _parse_timestamp_ms,
    _read_length_delimited,
    _skip_field,
)

# TaskStatus values of the proto enum.
TASK_PENDING = 1
TASK_RUNNING = 2
TASK_SUCCEEDED = 3
TASK_FAILED = 4
TASK_CANCELLED = 5


@dataclass
class TaskResult:
    """What a finished task returned (or why it failed)."""

    success: bool = False
    payload: bytes = b""
    error_message: str = ""


@dataclass
class TaskRecord:
    """A task as the host reports it; timestamps are epoch milliseconds (0 = unset)."""

    task_id: str = ""
    status: int = 0
    attempts: int = 0
    result: Optional[TaskResult] = None
    tenant_id: str = ""
    namespace: str = ""
    submitted_at_ms: int = 0
    started_at_ms: int = 0
    finished_at_ms: int = 0


def _decode_result(data: bytes) -> TaskResult:
    result = TaskResult()
    pos = 0
    while pos < len(data):
        tag, n = _decode_varint(data, pos)
        pos += n
        number, wire_type = tag >> 3, tag & 7
        if number == 1 and wire_type == 0:
            value, n = _decode_varint(data, pos)
            pos += n
            result.success = value != 0
        elif wire_type == 2 and number in (2, 3):
            chunk, pos = _read_length_delimited(data, pos)
            if number == 2:
                result.payload = chunk
            else:
                result.error_message = chunk.decode("utf-8")
        else:
            pos = _skip_field(data, pos, wire_type)
    return result


def decode_task_record(data: bytes) -> TaskRecord:
    """Decode the bytes `task-get` returns."""
    record = TaskRecord()
    pos = 0
    while pos < len(data):
        tag, n = _decode_varint(data, pos)
        pos += n
        number, wire_type = tag >> 3, tag & 7
        if wire_type == 0 and number in (3, 4):
            value, n = _decode_varint(data, pos)
            pos += n
            if number == 3:
                record.status = value
            else:
                record.attempts = value
        elif wire_type == 2 and 1 <= number <= 10:
            chunk, pos = _read_length_delimited(data, pos)
            if number == 5:
                record.result = _decode_result(chunk)
            elif number == 8:
                record.submitted_at_ms = _parse_timestamp_ms(chunk)
            elif number == 9:
                record.started_at_ms = _parse_timestamp_ms(chunk)
            elif number == 10:
                record.finished_at_ms = _parse_timestamp_ms(chunk)
            elif number in (1, 6, 7):
                name = {1: "task_id", 6: "tenant_id", 7: "namespace"}[number]
                setattr(record, name, chunk.decode("utf-8"))
        else:
            pos = _skip_field(data, pos, wire_type)
    return record


def _encode_timestamp(ms: int) -> bytes:
    return _append_varint_field(
        _append_varint_field(b"", 1, ms // 1000), 2, (ms % 1000) * 1_000_000
    )


def encode_task_record(record: TaskRecord) -> bytes:
    """Encode a record the way the host does (for the mock host and tests)."""
    buf = _append_string_field(b"", 1, record.task_id)
    buf = _append_varint_field(buf, 3, record.status)
    buf = _append_varint_field(buf, 4, record.attempts)
    if record.result is not None:
        inner = _append_varint_field(b"", 1, 1 if record.result.success else 0)
        inner = _append_bytes_field(inner, 2, record.result.payload)
        inner = _append_string_field(inner, 3, record.result.error_message)
        buf += _encode_length_delimited(5, inner)
    buf = _append_string_field(buf, 6, record.tenant_id)
    buf = _append_string_field(buf, 7, record.namespace)
    for number, ms in ((8, record.submitted_at_ms), (9, record.started_at_ms),
                       (10, record.finished_at_ms)):
        if ms:
            buf += _encode_length_delimited(number, _encode_timestamp(ms))
    return buf
