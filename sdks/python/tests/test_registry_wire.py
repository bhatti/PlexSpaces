# SPDX-License-Identifier: AGPL-3.0-or-later
"""Registry proto wire codecs: field numbers, object_type validation, host.registry real-WIT path."""

import importlib
import json
from pathlib import Path

import pytest

from plexspaces.registry_wire import (
    DiscoverPage,
    decode_registry_discover_response,
    decode_registry_lookup_response,
    encode_registry_discover_request,
    encode_registry_heartbeat_request,
    encode_registry_lookup_request,
    encode_registry_register_request,
    encode_registry_unregister_request,
    registry_object_type_value,
)

# `plexspaces.host` the attribute is the Host singleton; the module is needed to patch globals.
host_module = importlib.import_module("plexspaces.host")


def test_object_type_accepts_names_used_by_examples_and_enum_names():
    assert registry_object_type_value("actor") == 1
    assert registry_object_type_value("OBJECT_TYPE_PROCESS_GROUP") == 8


@pytest.mark.parametrize("bad", [None, "", "actr", "OBJECT_TYPE_UNSPECIFIED", "unspecified"])
def test_object_type_rejects_empty_and_unknown(bad):
    with pytest.raises(ValueError):
        registry_object_type_value(bad)


def test_register_request_field_numbers():
    wire = encode_registry_register_request(
        {"object_id": "a", "object_type": "actor", "object_category": "c"})
    assert wire == bytes([0x12, 0x08, 0x0A, 0x01, ord("a"), 0x18, 0x01, 0x4A, 0x01, ord("c")])


def test_register_request_requires_object_type():
    with pytest.raises(ValueError):
        encode_registry_register_request({"object_id": "a", "object_type": ""})


def test_unregister_and_heartbeat_field_numbers():
    want = bytes([0x12, 0x01, ord("a"), 0x18, 0x01, 0x22, 0x01, ord("t"), 0x2A, 0x01, ord("n")])
    assert encode_registry_unregister_request("a", "actor", "t", "n") == want
    assert encode_registry_heartbeat_request("a", "actor", "t", "n") == want
    assert encode_registry_lookup_request("a", "actor", "t", "n") == want


def test_discover_request_field_numbers_and_unfiltered_type():
    assert encode_registry_discover_request() == b""
    wire = encode_registry_discover_request(
        object_type="actor", object_category="c", capabilities=["p"], labels=["l"], page_size=5)
    assert wire == bytes([0x10, 0x01, 0x1A, 0x01, ord("c"), 0x3A, 0x01, ord("p"),
                          0x42, 0x01, ord("l"), 0x58, 0x05])
    with pytest.raises(ValueError):
        encode_registry_discover_request(object_type="actr")


_REG = bytes([0x0A, 0x01, ord("a"), 0x18, 0x01, 0x4A, 0x01, ord("c")])


def test_lookup_response_decodes_registration_dict():
    wire = bytes([0x0A, 0x01, ord("r"), 0x12, len(_REG)]) + _REG + bytes([0x18, 0x01])
    reg = decode_registry_lookup_response(wire)
    assert reg["object_id"] == "a"
    assert reg["object_type"] == "actor"
    assert reg["object_category"] == "c"
    assert reg["capabilities"] == []
    assert decode_registry_lookup_response(b"") is None
    assert decode_registry_lookup_response(bytes([0x12, len(_REG)]) + _REG) is None


def test_discover_response_decodes_repeated_registrations():
    wire = (bytes([0x12, len(_REG)]) + _REG) * 2 + bytes([0x18, 0x02])
    page = decode_registry_discover_response(wire)
    assert [r["object_id"] for r in page.registrations] == ["a", "a"]
    assert page.total_count == 2
    assert decode_registry_discover_response(b"") == DiscoverPage()


class _FakeWitRegistry:
    def __init__(self):
        self.calls = []

    def register(self, req):
        self.calls.append(("register", req))

    def unregister(self, req):
        self.calls.append(("unregister", req))

    def heartbeat(self, req):
        self.calls.append(("heartbeat", req))

    def lookup(self, req):
        self.calls.append(("lookup", req))
        return bytes([0x12, len(_REG)]) + _REG + bytes([0x18, 0x01])

    def lookup_by_alias(self, alias):
        self.calls.append(("lookup_by_alias", alias))
        return b""

    def discover(self, req):
        self.calls.append(("discover", req))
        return bytes([0x12, len(_REG)]) + _REG


@pytest.fixture
def wit_registry(monkeypatch):
    fake = _FakeWitRegistry()
    monkeypatch.setattr(host_module, "_registry_impl", fake)
    return fake


def test_real_wit_path_sends_protobuf(wit_registry):
    reg = host_module.Registry()
    reg.register({}, "a", "actor", "", object_category="c")
    reg.heartbeat({}, "actor", "a")
    reg.unregister({}, "actor", "a")
    assert wit_registry.calls[0] == (
        "register", encode_registry_register_request(
            {"object_id": "a", "object_type": "actor", "object_category": "c"}))
    assert wit_registry.calls[1] == ("heartbeat", encode_registry_heartbeat_request("a", "actor"))
    assert wit_registry.calls[2] == ("unregister", encode_registry_unregister_request("a", "actor"))

    assert reg.lookup({}, "actor", "a")["object_id"] == "a"
    assert reg.lookup_by_alias({}, "x") is None
    found = reg.discover({}, object_category="c", page_size=1)
    assert found.registrations[0]["object_category"] == "c"
    assert wit_registry.calls[-1] == (
        "discover", encode_registry_discover_request(object_category="c", page_size=1))


@pytest.mark.parametrize("bad", ["", None, "actr"])
def test_registry_methods_fail_early_on_bad_object_type(wit_registry, bad):
    reg = host_module.Registry()
    with pytest.raises(ValueError):
        reg.register({}, "a", bad, "")
    with pytest.raises(ValueError):
        reg.unregister({}, bad, "a")
    with pytest.raises(ValueError):
        reg.lookup({}, bad, "a")
    with pytest.raises(ValueError):
        reg.heartbeat({}, bad, "a")
    assert wit_registry.calls == []


def test_discover_without_object_type_is_unfiltered(wit_registry):
    host_module.Registry().discover({})
    assert wit_registry.calls[0][1] == b""


def test_decode_health_status():
    reg = b"\x0a\x01a\x60\x02"  # object_id="a", health_status=12 DEGRADED
    out = decode_registry_discover_response(b"\x12" + bytes([len(reg)]) + reg)
    assert out.registrations[0]["health_status"] == "degraded"


_HUGE = b"\xff" * 9 + b"\x01"


@pytest.mark.parametrize("bad", [
    b"\x12\x05\x0a\x01",        # registration shorter than its length prefix
    b"\x0f",                     # unknown wire type
    b"\x18\x80",                 # truncated varint
    b"\x09\x01\x02",             # truncated fixed64
    b"\x12" + _HUGE,             # overflowing length
    b"\x2a" + _HUGE,             # overflowing length in an unknown field
])
def test_decoders_reject_truncated_or_malformed_input(bad):
    with pytest.raises(ValueError):
        decode_registry_lookup_response(bad)
    with pytest.raises(ValueError):
        decode_registry_discover_response(bad)


@pytest.mark.parametrize("bad", ["ACTOR", "Actor", "object_type_actor", "OBJECT_TYPE_actor"])
def test_object_type_accepts_only_lowercase_or_exact_proto_names(bad):
    with pytest.raises(ValueError):
        registry_object_type_value(bad)


@pytest.mark.parametrize("bad", ["HEALTHY", "Healthy", "health_status_healthy", "sick"])
def test_health_status_accepts_only_lowercase_or_exact_proto_names(bad):
    with pytest.raises(ValueError):
        encode_registry_discover_request(health_status=bad)
    with pytest.raises(ValueError):
        encode_registry_discover_request(health_statuses=[bad])


def test_discover_request_encodes_paging_and_health_filters():
    wire = encode_registry_discover_request(
        health_status="HEALTH_STATUS_HEALTHY", health_statuses=["dead"], page_token="tok")
    assert wire == bytes([0x48, 0x01, 0x62, 0x03]) + b"tok" + bytes([0x7A, 0x01, 0x03])


def test_discover_request_sends_unknown_health_in_the_set():
    # UNKNOWN is 0 and a zero scalar is not sent, so only the packed set can carry it.
    assert encode_registry_discover_request(health_status="unknown") == bytes([0x7A, 0x01, 0x00])


def test_lookup_request_alias_without_object_type():
    assert encode_registry_lookup_request(alias="z") == bytes([0x32, 0x01, ord("z")])
    with pytest.raises(ValueError):
        encode_registry_lookup_request("a")


def _golden_vectors():
    path = Path(__file__).resolve().parents[2] / "testdata" / "registry_golden.json"
    return json.loads(path.read_text())["vectors"]


_ENCODERS = {
    "RegisterRequest": lambda f: encode_registry_register_request(f),
    "UnregisterRequest": lambda f: encode_registry_unregister_request(
        f["object_id"], f["object_type"], f.get("tenant_id", ""), f.get("namespace", "")),
    "HeartbeatRequest": lambda f: encode_registry_heartbeat_request(
        f["object_id"], f["object_type"], f.get("tenant_id", ""), f.get("namespace", "")),
    "LookupRequest": lambda f: encode_registry_lookup_request(
        f.get("object_id", ""), f.get("object_type"), f.get("tenant_id", ""),
        f.get("namespace", ""), f.get("alias", "")),
    "DiscoverRequest": lambda f: encode_registry_discover_request(**f),
}


def _assert_registration(got, want):
    for key, value in want.items():
        assert got[key] == value, key


@pytest.mark.parametrize("vector", [v for v in _golden_vectors() if v["kind"] == "request"],
                         ids=lambda v: v["name"])
def test_golden_requests_encode_to_prost_bytes(vector):
    assert _ENCODERS[vector["message"]](vector["fields"]).hex() == vector["hex"]


@pytest.mark.parametrize("vector", [v for v in _golden_vectors() if v["kind"] == "response"],
                         ids=lambda v: v["name"])
def test_golden_responses_decode_from_prost_bytes(vector):
    data = bytes.fromhex(vector["hex"])
    want = vector["fields"]
    if vector["message"] == "LookupResponse":
        got = decode_registry_lookup_response(data)
        if want["found"]:
            _assert_registration(got, want["registration"])
        else:
            assert got is None
        return
    page = decode_registry_discover_response(data)
    assert page.total_count == want["total_count"]
    assert page.next_page_token == want["next_page_token"]
    assert page.has_more == want["has_more"]
    assert len(page.registrations) == len(want["registrations"])
    for got, expected in zip(page.registrations, want["registrations"]):
        _assert_registration(got, expected)


def _page(object_ids, next_page_token="", has_more=False):
    wire = b""
    for object_id in object_ids:
        reg = bytes([0x0A, len(object_id)]) + object_id.encode() + bytes([0x18, 0x01])
        wire += bytes([0x12, len(reg)]) + reg
    if next_page_token:
        wire += bytes([0x22, len(next_page_token)]) + next_page_token.encode()
    if has_more:
        wire += bytes([0x28, 0x01])
    return wire


class _PagedWitRegistry:
    """Serves the pages in order and records the request each page was asked with."""

    def __init__(self, pages):
        self.pages = list(pages)
        self.requests = []

    def discover(self, req):
        self.requests.append(req)
        return self.pages.pop(0)


def test_discover_returns_page_with_truncation_visible(monkeypatch):
    fake = _PagedWitRegistry([_page(["a"], "tok", True)])
    monkeypatch.setattr(host_module, "_registry_impl", fake)
    page = host_module.Registry().discover({}, page_size=1)
    assert page.has_more is True
    assert page.next_page_token == "tok"
    assert [r["object_id"] for r in page.registrations] == ["a"]


def test_discover_all_follows_page_tokens(monkeypatch):
    fake = _PagedWitRegistry([_page(["a"], "t1", True), _page(["b"], "t2", True), _page(["c"])])
    monkeypatch.setattr(host_module, "_registry_impl", fake)
    regs = host_module.Registry().discover_all({}, object_type="actor", page_size=1)
    assert [r["object_id"] for r in regs] == ["a", "b", "c"]
    assert fake.requests == [
        encode_registry_discover_request(object_type="actor", page_size=1),
        encode_registry_discover_request(object_type="actor", page_size=1, page_token="t1"),
        encode_registry_discover_request(object_type="actor", page_size=1, page_token="t2"),
    ]


def test_discover_all_fails_instead_of_truncating(monkeypatch):
    reg = host_module.Registry()
    monkeypatch.setattr(host_module, "_registry_impl",
                        _PagedWitRegistry([_page(["a"], "t1", True)] * 3))
    with pytest.raises(RuntimeError, match="more than 2 pages"):
        reg.discover_all({}, max_pages=2)
    monkeypatch.setattr(host_module, "_registry_impl", _PagedWitRegistry([_page(["a"], "", True)]))
    with pytest.raises(RuntimeError, match="has_more"):
        reg.discover_all({})
    with pytest.raises(TypeError):
        reg.discover_all({}, page_token="x")


def test_real_wit_path_sends_tenant_namespace_and_alias(wit_registry):
    reg = host_module.Registry()
    reg.register({}, "a", "actor", "g", tenant_id="t", namespace="n", alias="z")
    reg.lookup({}, "actor", "a", "t", "n")
    reg.unregister({}, "actor", "a", "t", "n")
    reg.heartbeat({}, "actor", "a", "t", "n")
    reg.discover({}, tenant_id="t", namespace="n")
    assert [c[1] for c in wit_registry.calls] == [
        encode_registry_register_request({
            "object_id": "a", "object_type": "actor", "grpc_address": "g",
            "tenant_id": "t", "namespace": "n", "alias": "z"}),
        encode_registry_lookup_request("a", "actor", "t", "n"),
        encode_registry_unregister_request("a", "actor", "t", "n"),
        encode_registry_heartbeat_request("a", "actor", "t", "n"),
        encode_registry_discover_request(tenant_id="t", namespace="n"),
    ]


@pytest.fixture
def mock_registry(monkeypatch):
    monkeypatch.setattr(host_module, "_registry_impl", None)
    monkeypatch.setattr(host_module, "_host_impl", host_module._MockHost())
    return host_module.Registry()


def test_mock_path_pages_like_the_real_host(mock_registry):
    for object_id in ("a", "b", "c"):
        mock_registry.register({}, object_id, "actor", "g", alias="al-" + object_id)
    first = mock_registry.discover({}, object_type="actor", page_size=2)
    assert [r["object_id"] for r in first.registrations] == ["a", "b"]
    assert (first.has_more, first.total_count) == (True, 2)
    last = mock_registry.discover({}, object_type="actor", page_size=2, page_token=first.next_page_token)
    assert [r["object_id"] for r in last.registrations] == ["c"]
    assert (last.has_more, last.next_page_token, last.total_count) == (False, "", 1)
    assert [r["object_id"] for r in mock_registry.discover_all({}, page_size=1)] == ["a", "b", "c"]
    assert mock_registry.lookup_by_alias({}, "al-b")["object_id"] == "b"
    assert mock_registry.discover({}, health_statuses=["HEALTH_STATUS_DEAD"]).registrations == []
    assert len(mock_registry.discover({}, health_status="healthy").registrations) == 3
