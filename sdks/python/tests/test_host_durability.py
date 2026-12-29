# SPDX-License-Identifier: AGPL-3.0-or-later
"""host-durability wrappers: journal calls, side effects and run_side_effect over the mock host."""

import importlib

import pytest

host_module = importlib.import_module("plexspaces.host")
wire = importlib.import_module("plexspaces.wire_journal")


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
def durability(mock):
    return host_module.host.durability


def _event(sequence, event_type, data):
    return wire.ActorEvent(
        id=f"01H{sequence}",
        actor_id="a//t::ns@n",
        sequence=sequence,
        event_type=event_type,
        event_data=data,
        timestamp_ms=1_700_000_000_123,
        caused_by="corr-1",
        metadata={"k": "v"},
    )


def test_read_response_roundtrip_with_two_events():
    response = wire.JournalReadResponse(
        events=[_event(1, "a", b"x"), _event(2, "b", b"")], next_sequence=3
    )
    decoded = wire.decode_journal_read_response(wire.encode_journal_read_response(response))
    assert decoded == response


def test_empty_read_response_decodes_to_no_events():
    decoded = wire.decode_journal_read_response(b"")
    assert decoded == wire.JournalReadResponse(events=[], next_sequence=0)


def test_append_returns_sequence_and_read_decodes_it(durability):
    assert durability.journal_append("first", b"one") == 1
    assert durability.journal_append("second", b"two") == 2
    page = durability.journal_read(1, 10)
    assert [(e.sequence, e.event_type, e.event_data) for e in page.events] == [
        (1, "first", b"one"),
        (2, "second", b"two"),
    ]
    assert page.next_sequence == 0


def test_read_pages_with_next_sequence(durability):
    durability.journal_append_batch([("a", b"1"), ("b", b"2"), ("c", b"3")])
    page = durability.journal_read(1, 2)
    assert [e.sequence for e in page.events] == [1, 2]
    assert page.next_sequence == 3


def test_append_batch_returns_last_sequence(durability):
    assert durability.journal_append("seed", b"") == 1
    assert durability.journal_append_batch([("a", b"1"), ("b", b"2")]) == 3
    assert durability.journal_last_sequence() == 3


def test_last_sequence_of_empty_log_is_zero(durability):
    assert durability.journal_last_sequence() == 0


def test_compact_returns_deleted_count_and_keeps_newest(durability):
    durability.journal_append_batch([("a", b""), ("b", b""), ("c", b"")])
    assert durability.journal_compact(2) == 2
    assert [e.sequence for e in durability.journal_read(1, 10).events] == [3]


def test_is_replaying_follows_the_host(mock, durability):
    assert durability.is_replaying() is False
    mock._replaying = True
    assert durability.is_replaying() is True


def test_append_while_replaying_is_a_noop_returning_last_sequence(mock, durability):
    durability.journal_append("a", b"")
    mock._replaying = True
    assert durability.journal_append("b", b"") == 1
    assert durability.journal_last_sequence() == 1


def test_lookup_is_none_before_a_record_and_some_after(durability):
    assert durability.side_effect_lookup("charge") is None
    durability.side_effect_record("charge", b"ok")
    assert durability.side_effect_lookup("charge") == b"ok"


def test_host_errors_pass_through_unchanged(mock, durability):
    mock._durability_error = "not-configured: the application did not declare the durability facet"
    with pytest.raises(Exception, match="^not-configured: "):
        durability.journal_append("a", b"")
    with pytest.raises(Exception, match="^not-configured: "):
        durability.journal_read(1, 1)


def test_run_side_effect_runs_once_and_records_the_outcome(durability):
    calls = []

    def effect():
        calls.append(1)
        return b"result"

    assert durability.run_side_effect("charge", effect) == b"result"
    assert calls == [1]
    assert durability.side_effect_lookup("charge") == b"result"


def test_run_side_effect_replayed_success_skips_the_function(durability):
    durability.side_effect_record("charge", b"journaled")

    def effect():
        raise AssertionError("must not run on replay")

    assert durability.run_side_effect("charge", effect) == b"journaled"


def test_mark_changed_reaches_the_host(durability, mock):
    durability.mark_changed()
    assert mock._changes == 1


def test_run_side_effect_failure_is_recorded_and_reraised(durability):
    def effect():
        raise ValueError("card declined")

    with pytest.raises(ValueError, match="card declined"):
        durability.run_side_effect("charge", effect)
    with pytest.raises(Exception, match="^side-effect-failed: card declined$"):
        durability.side_effect_lookup("charge")


def test_run_side_effect_replayed_failure_raises_without_running(durability):
    durability.side_effect_record_failure("charge", "card declined")

    def effect():
        raise AssertionError("must not run on replay")

    with pytest.raises(Exception, match="^side-effect-failed: card declined$"):
        durability.run_side_effect("charge", effect)


def test_run_side_effect_lookup_error_skips_the_function(mock, durability):
    mock._durability_error = "side-effect-diverged"

    def effect():
        raise AssertionError("must not run when the lookup fails")

    with pytest.raises(Exception, match="^side-effect-diverged$"):
        durability.run_side_effect("charge", effect)


def test_append_enforces_the_host_limits(mock):
    with pytest.raises(RuntimeError, match="no events"):
        mock.journal_append_batch([])
    with pytest.raises(RuntimeError, match="limit-exceeded"):
        mock.journal_append_batch([("x", b"")] * 101)
    with pytest.raises(RuntimeError, match="event-type"):
        mock.journal_append("", b"")
    with pytest.raises(RuntimeError, match="limit-exceeded"):
        mock.journal_append("x", b"0" * (256 * 1024 + 1))
    # The log holds at most 10,000 events until it is compacted.
    for _ in range(100):
        mock.journal_append_batch([("x", b"")] * 100)
    with pytest.raises(RuntimeError, match="compact it"):
        mock.journal_append("x", b"")
    mock.journal_compact(5000)
    mock.journal_append("x", b"")
