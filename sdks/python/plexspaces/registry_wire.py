# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Codecs for the object registry host imports. Kept apart from the other host payloads
# because they share only the low-level wire primitives with them.

"""Protobuf wire codecs for plexspaces.object_registry.v1 host payloads."""

from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional

from .wire_primitives import (
    _append_string_field,
    _append_varint_field,
    _decode_varint,
    _encode_length_delimited,
    _encode_varint,
    _parse_timestamp_ms,
    _read_length_delimited,
    _skip_field,
)


# ---------------------------------------------------------------------------
# Object registry (plexspaces.object_registry.v1)
# Mirrors sdks/go/plexspaces/registry_proto_wire.go and
# sdks/typescript/src/wire/registry-proto-wire.ts; field numbers come from
# proto/plexspaces/v1/registry/object_registry.proto. Byte-level agreement with the
# other SDKs is pinned by sdks/testdata/registry_golden.json.
# ---------------------------------------------------------------------------

_OBJECT_TYPES: Dict[str, int] = {
    'actor': 1,
    'tuplespace': 2,
    'service': 3,
    'vm': 4,
    'application': 5,
    'workflow': 6,
    'node': 7,
    'process_group': 8,
}
_OBJECT_TYPE_NAMES: Dict[int, str] = {v: k for k, v in _OBJECT_TYPES.items()}

_HEALTH_STATUSES: Dict[str, int] = {
    'unknown': 0,
    'healthy': 1,
    'degraded': 2,
    'dead': 3,
    'starting': 4,
    'stopping': 5,
}
_HEALTH_STATUS_NAMES: Dict[int, str] = {v: k for k, v in _HEALTH_STATUSES.items()}


def _enum_values(names: Dict[str, int], prefix: str) -> Dict[str, int]:
    """Accepted spellings: the lowercase name or the exact proto enum name, nothing else."""
    values = dict(names)
    values.update({prefix + name.upper(): value for name, value in names.items()})
    return values


_OBJECT_TYPE_VALUES = _enum_values(_OBJECT_TYPES, 'OBJECT_TYPE_')
_HEALTH_STATUS_VALUES = _enum_values(_HEALTH_STATUSES, 'HEALTH_STATUS_')


@dataclass(frozen=True)
class DiscoverPage:
    """One page of a registry discover result.

    ``has_more`` is True when the host holds more matches than this page returned, so a
    caller that ignores it silently drops results; ``next_page_token`` is what to send to
    fetch the next page. ``total_count`` is the number of registrations in this page, not of all matches.
    """

    registrations: List[Dict[str, Any]] = field(default_factory=list)
    next_page_token: str = ''
    has_more: bool = False
    total_count: int = 0


def registry_object_type_value(name: Optional[str]) -> int:
    """Map an object type name to its enum value.

    Accepts the lowercase names ("actor", "process_group") and the exact proto names
    ("OBJECT_TYPE_ACTOR"), the same set as the Go and TypeScript SDKs. Raises ValueError
    for empty or unknown names: the host refuses them, so fail before crossing the WASM
    boundary.
    """
    if not name:
        raise ValueError("registry: object_type is required")
    value = _OBJECT_TYPE_VALUES.get(name)
    if value is None:
        raise ValueError(
            f"registry: unknown object_type {name!r}; expected one of {sorted(_OBJECT_TYPES)}"
        )
    return value


def registry_health_status_value(name: str) -> int:
    """Map a health status name ("healthy" or "HEALTH_STATUS_HEALTHY") to its enum value."""
    value = _HEALTH_STATUS_VALUES.get(name)
    if value is None:
        raise ValueError(
            f"registry: unknown health_status {name!r}; expected one of {sorted(_HEALTH_STATUSES)}"
        )
    return value


def registry_health_status_name(name: str) -> str:
    """Normalize an accepted health status spelling to its lowercase name."""
    return _HEALTH_STATUS_NAMES[registry_health_status_value(name)]


def _append_repeated_string_field(buf: bytes, field_num: int, values: Optional[List[str]]) -> bytes:
    for v in values or []:
        buf += _encode_length_delimited(field_num, str(v).encode('utf-8'))
    return buf


def _encode_object_registration(reg: Dict[str, Any]) -> bytes:
    """ObjectRegistration: object_id=1, object_type=3, tenant_id=5, namespace=6,
    grpc_address=8, object_category=9, capabilities=10, labels=13, alias=18."""
    out = _append_string_field(b'', 1, reg.get('object_id') or '')
    out = _append_varint_field(out, 3, registry_object_type_value(reg.get('object_type')))
    out = _append_string_field(out, 5, reg.get('tenant_id') or '')
    out = _append_string_field(out, 6, reg.get('namespace') or '')
    out = _append_string_field(out, 8, reg.get('grpc_address') or '')
    out = _append_string_field(out, 9, reg.get('object_category') or '')
    out = _append_repeated_string_field(out, 10, reg.get('capabilities'))
    out = _append_repeated_string_field(out, 13, reg.get('labels'))
    out = _append_string_field(out, 18, reg.get('alias') or '')
    return out


def encode_registry_register_request(reg: Dict[str, Any]) -> bytes:
    """RegisterRequest: request_id=1, registration=2."""
    return _encode_length_delimited(2, _encode_object_registration(reg))


def _encode_registry_key_request(
    object_id: str, object_type: str, tenant_id: str, namespace: str,
) -> bytes:
    # Unregister and Heartbeat share: object_id=2, object_type=3, tenant_id=4, namespace=5.
    out = _append_string_field(b'', 2, object_id or '')
    out = _append_varint_field(out, 3, registry_object_type_value(object_type))
    out = _append_string_field(out, 4, tenant_id or '')
    return _append_string_field(out, 5, namespace or '')


def encode_registry_unregister_request(
    object_id: str, object_type: str, tenant_id: str = '', namespace: str = '',
) -> bytes:
    """UnregisterRequest: request_id=1, object_id=2, object_type=3, tenant_id=4, namespace=5."""
    return _encode_registry_key_request(object_id, object_type, tenant_id, namespace)


def encode_registry_heartbeat_request(
    object_id: str, object_type: str, tenant_id: str = '', namespace: str = '',
) -> bytes:
    """HeartbeatRequest: request_id=1, object_id=2, object_type=3, tenant_id=4, namespace=5."""
    return _encode_registry_key_request(object_id, object_type, tenant_id, namespace)


def encode_registry_lookup_request(
    object_id: str = '',
    object_type: Optional[str] = None,
    tenant_id: str = '',
    namespace: str = '',
    alias: str = '',
) -> bytes:
    """LookupRequest: request_id=1, object_id=2, object_type=3, tenant_id=4, namespace=5, alias=6.

    The host resolves an alias without an object type; an id lookup needs one.
    """
    out = _append_string_field(b'', 2, object_id or '')
    if object_type or not alias:
        out = _append_varint_field(out, 3, registry_object_type_value(object_type))
    out = _append_string_field(out, 4, tenant_id or '')
    out = _append_string_field(out, 5, namespace or '')
    return _append_string_field(out, 6, alias or '')


def encode_registry_discover_request(
    object_type: Optional[str] = None,
    object_category: Optional[str] = None,
    capabilities: Optional[List[str]] = None,
    labels: Optional[List[str]] = None,
    health_status: Optional[str] = None,
    page_size: int = 0,
    tenant_id: str = '',
    namespace: str = '',
    page_token: str = '',
    health_statuses: Optional[List[str]] = None,
) -> bytes:
    """DiscoverRequest: object_type=2, object_category=3, tenant_id=5, namespace=6,
    capabilities=7, labels=8, health_status=9, page_size=11, page_token=12,
    health_statuses=15 (packed).

    A None/empty object_type means no type filter; page_size 0 lets the host pick its
    default. ``health_status`` is equivalent to a one-element ``health_statuses``; the
    UNKNOWN status is 0 and a zero scalar is not sent, so it travels in the set.
    """
    out = b''
    if object_type:
        out = _append_varint_field(out, 2, registry_object_type_value(object_type))
    out = _append_string_field(out, 3, object_category or '')
    out = _append_string_field(out, 5, tenant_id or '')
    out = _append_string_field(out, 6, namespace or '')
    out = _append_repeated_string_field(out, 7, capabilities)
    out = _append_repeated_string_field(out, 8, labels)
    statuses = [registry_health_status_value(s) for s in health_statuses or []]
    if health_status:
        single = registry_health_status_value(health_status)
        if single:
            out = _append_varint_field(out, 9, single)
        else:
            statuses.append(single)
    out = _append_varint_field(out, 11, int(page_size) if page_size and page_size > 0 else 0)
    out = _append_string_field(out, 12, page_token or '')
    if statuses:
        out += _encode_length_delimited(15, b''.join(_encode_varint(s) for s in statuses))
    return out


# ObjectRegistration Timestamp fields, surfaced as Unix epoch milliseconds (the unit of every
# SDK time field). A key is present only when the host reported the timestamp; last_heartbeat_ms
# is therefore absent until the object has sent a heartbeat.
_TIMESTAMP_KEYS: Dict[int, str] = {
    15: 'last_heartbeat_ms',
    16: 'created_at_ms',
    17: 'updated_at_ms',
}


def _decode_object_registration(data: bytes) -> Dict[str, Any]:
    reg: Dict[str, Any] = {
        'object_id': '',
        'object_type': '',
        'grpc_address': '',
        'object_category': '',
        'tenant_id': '',
        'namespace': '',
        'capabilities': [],
        'labels': [],
        'health_status': '',
    }
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            text = chunk.decode('utf-8', errors='replace')
            if fn == 1:
                reg['object_id'] = text
            elif fn == 5:
                reg['tenant_id'] = text
            elif fn == 6:
                reg['namespace'] = text
            elif fn == 8:
                reg['grpc_address'] = text
            elif fn == 9:
                reg['object_category'] = text
            elif fn == 10:
                reg['capabilities'].append(text)
            elif fn == 13:
                reg['labels'].append(text)
            elif fn in _TIMESTAMP_KEYS:
                reg[_TIMESTAMP_KEYS[fn]] = _parse_timestamp_ms(chunk)
            elif fn == 18:
                reg['alias'] = text
        elif wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            if fn == 3:
                reg['object_type'] = _OBJECT_TYPE_NAMES.get(val, '')
            elif fn == 12:
                reg['health_status'] = _HEALTH_STATUS_NAMES.get(val, '')
        else:
            pos = _skip_field(data, pos, wt)
    return reg


def decode_registry_lookup_response(data: bytes) -> Optional[Dict[str, Any]]:
    """LookupResponse: request_id=1, registration=2, found=3. Returns None when not found."""
    if not data:
        return None
    reg_bytes: Optional[bytes] = None
    found = False
    pos = 0
    while pos < len(data):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 2 and wt == 2:
            reg_bytes, pos = _read_length_delimited(data, pos)
        elif fn == 3 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            found = val != 0
        else:
            pos = _skip_field(data, pos, wt)
    if not found or reg_bytes is None:
        return None
    return _decode_object_registration(reg_bytes)


def decode_registry_discover_response(data: bytes) -> DiscoverPage:
    """DiscoverResponse: request_id=1, registrations=2 (repeated), total_count=3,
    next_page_token=4, has_more=5."""
    registrations: List[Dict[str, Any]] = []
    total_count = 0
    next_page_token = ''
    has_more = False
    pos = 0
    while pos < len(data or b''):
        tag_val, n = _decode_varint(data, pos)
        pos += n
        fn = tag_val >> 3
        wt = tag_val & 7
        if fn == 2 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            registrations.append(_decode_object_registration(chunk))
        elif fn == 3 and wt == 0:
            total_count, m = _decode_varint(data, pos)
            pos += m
        elif fn == 4 and wt == 2:
            chunk, pos = _read_length_delimited(data, pos)
            next_page_token = chunk.decode('utf-8', errors='replace')
        elif fn == 5 and wt == 0:
            val, m = _decode_varint(data, pos)
            pos += m
            has_more = val != 0
        else:
            pos = _skip_field(data, pos, wt)
    return DiscoverPage(registrations, next_page_token, has_more, total_count)
