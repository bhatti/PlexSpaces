# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# Lightweight protobuf wire encoding/decoding for WASM host payloads.
# Matches:
#   - sdks/go/plexspaces/tuplespace_proto_wire.go
#   - sdks/go/plexspaces/host_actor_api_wire_wasm.go
#   - sdks/go/plexspaces/application_metrics_proto_wire.go
#   - sdks/typescript/src/wire/tuplespace-proto-wire.ts
#   - crates/wasm-runtime simple_component_host (prost)
#
# No external dependencies — works inside componentize-py WASM guests.

"""
Minimal protobuf wire encoding for PlexSpaces WASM host functions.

The WASM host functions (ts-write, ts-read, etc.) expect protobuf-encoded
bytes matching the proto definitions in proto/plexspaces/v1/tuplespace/.
This module encodes/decodes those messages using raw wire format so that
the Python SDK can call host functions without depending on betterproto
or protobuf libraries at runtime.

It re-exports the public codecs so ``host`` has one import point. Each codec
lives in one module per concern; private helpers are imported from the owning
module, never from here:

- ``wire_primitives``: varints, length-delimited fields, Duration/Timestamp/Message
- ``wire_tuplespace``: ts-write / ts-read
- ``wire_http_fetch``: host.http-fetch
- ``wire_journal``: host-durability journal-read
- ``wire_lock``: lock results
- ``wire_shard_group_encode`` / ``wire_shard_group_decode``: shard groups and collectives
- ``wire_application``: application metrics and status

Object registry codecs are in ``registry_wire``.
"""

# flake8: noqa: F401  (this module exists to re-export)

from .wire_tuplespace import (
    decode_read_response,
    decode_read_response_all,
    decode_read_response_first,
    encode_read_request,
    encode_write_request,
)
from .wire_http_fetch import (
    decode_http_fetch_response,
    encode_http_fetch_request,
    encode_http_fetch_response,
)
from .wire_journal import (
    ActorEvent,
    JournalReadResponse,
    decode_journal_read_response,
    encode_journal_read_response,
)
from .wire_lock import decode_lock_response
from .wire_shard_group_encode import (
    encode_all_reduce_shard_group_request,
    encode_barrier_shard_group_request,
    encode_broadcast_shard_group_request,
    encode_bulk_update_shard_group_request,
    encode_create_shard_group_request,
    encode_map_shard_group_request,
    encode_reduce_shard_group_request,
    encode_scatter_gather_request,
)
from .wire_shard_group_decode import (
    decode_all_reduce_shard_group_response,
    decode_barrier_shard_group_response,
    decode_broadcast_shard_group_response,
    decode_bulk_update_shard_group_response,
    decode_create_shard_group_response,
    decode_map_shard_group_response,
    decode_reduce_shard_group_response,
    decode_scatter_gather_response,
)
from .wire_application import (
    decode_application_get_status_response,
    decode_application_metrics_response,
    encode_application_metrics,
)
