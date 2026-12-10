# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# ULID generator shared by the agent loop and the thin client (stdlib only, so it also works
# inside WASM guests).
"""ULID generation without dependencies."""

import secrets
import time

_CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"


def new_ulid() -> str:
    """A 26-character ULID (48-bit millisecond time + 80 random bits). Request ids need only
    be unique per session, so no monotonic counter is kept."""
    value = (int(time.time() * 1000) << 80) | secrets.randbits(80)
    return "".join(_CROCKFORD[(value >> shift) & 31] for shift in range(125, -1, -5))
