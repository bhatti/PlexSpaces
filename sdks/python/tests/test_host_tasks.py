# SPDX-License-Identifier: AGPL-3.0-or-later
"""host-tasks wrappers: submit, get and cancel over the mock host, and the record codec."""

import importlib

import pytest

host_module = importlib.import_module("plexspaces.host")
wire = importlib.import_module("plexspaces.wire_task")


@pytest.fixture
def mock():
    stub = host_module._MockHost()
    previous = (
        host_module._host_impl,
        host_module._host_init_attempted,
        host_module._host_is_wit,
    )
    host_module._host_impl = stub
    host_module._host_init_attempted = True
    host_module._host_is_wit = False
    yield stub
    host_module._host_impl, host_module._host_init_attempted, host_module._host_is_wit = previous


@pytest.fixture
def tasks(mock):
    return host_module.host.tasks


def test_a_submitted_task_is_pending_and_can_be_cancelled(tasks):
    task_id = tasks.submit("jobs", "run", b"in")
    assert tasks.get(task_id).status == wire.TASK_PENDING
    tasks.cancel(task_id)
    assert tasks.get(task_id).status == wire.TASK_CANCELLED
    tasks.cancel(task_id)  # cancelling twice is not an error


def test_an_idempotency_key_returns_the_first_task(tasks):
    first = tasks.submit("jobs", "run", b"", idempotency_key="order-1")
    assert tasks.submit("jobs", "run", b"", idempotency_key="order-1") == first
    assert tasks.submit("jobs", "run", b"", idempotency_key="order-2") != first


def test_host_errors_keep_their_text(tasks, mock):
    with pytest.raises(RuntimeError, match="task not found"):
        tasks.get("missing")
    with pytest.raises(RuntimeError, match="task not found"):
        tasks.cancel("missing")
    with pytest.raises(RuntimeError, match="7 days"):
        tasks.submit("jobs", "run", b"", delay_ms=8 * 24 * 3600 * 1000)
    task_id = tasks.submit("jobs", "run", b"")
    mock._tasks[task_id].status = wire.TASK_RUNNING
    with pytest.raises(RuntimeError, match="already running or finished"):
        tasks.cancel(task_id)
    with pytest.raises(ValueError):
        tasks.submit("jobs", "run", b"", delay_ms=-1)


def test_the_record_codec_round_trips_a_finished_task():
    record = wire.TaskRecord(
        task_id="t-1", status=wire.TASK_SUCCEEDED, attempts=2,
        result=wire.TaskResult(success=True, payload=b"done"),
        tenant_id="t", namespace="ns", submitted_at_ms=1_700_000_000_123,
        finished_at_ms=1_700_000_001_000,
    )
    assert wire.decode_task_record(wire.encode_task_record(record)) == record


def test_the_decoder_skips_unknown_fields_and_an_empty_record():
    assert wire.decode_task_record(b"") == wire.TaskRecord()
    unknown = b"\x78\x01"  # field 15, varint 1
    assert wire.decode_task_record(unknown + wire.encode_task_record(
        wire.TaskRecord(task_id="x"))).task_id == "x"
