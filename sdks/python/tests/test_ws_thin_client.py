# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# WsThinClient tests against an in-process server speaking the thin-node protocol, the same
# scenarios as the Rust client's tests (sdks/rust/plexspaces-sdk/src/ws_thin_client.rs).
# Needs the 'ws' extra (websockets + betterproto); skipped without it.

import asyncio
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent.parent))

pytest.importorskip("websockets")
pytest.importorskip("betterproto")

from websockets.asyncio.server import serve  # noqa: E402

from plexspaces.generated.plexspaces.actor import v1 as actor_v1  # noqa: E402
from plexspaces.generated.plexspaces.node import v1 as node_v1  # noqa: E402
from plexspaces.generated.plexspaces.transport.ws import v1 as ws_v1  # noqa: E402
from plexspaces.ws_thin_client import (  # noqa: E402
    ThinNodePingResult,
    WsThinClient,
    WsThinClientOptions,
    json_of,
    namespace_of,
    new_ulid,
    url_with_token,
)

ROOM = "room//ChatRoom::chat@server-node"


class Server:
    """A one-session server; frames it receives are queued in ``seen``. It pushes one incoming
    tell for every heartbeat it receives. ``on_ask``: answer | fail | ignore | close."""

    def __init__(self, on_ask: str = "answer", accept: bool = True) -> None:
        self.on_ask, self.accept = on_ask, accept
        self.seen: asyncio.Queue = asyncio.Queue()
        self.url = ""
        self._server = None

    async def __aenter__(self) -> "Server":
        self._server = await serve(self._session, "127.0.0.1", 0)
        port = self._server.sockets[0].getsockname()[1]
        self.url = f"ws://127.0.0.1:{port}/ws"
        return self

    async def __aexit__(self, *exc) -> None:
        self._server.close()
        await self._server.wait_closed()

    async def _session(self, socket) -> None:
        async for data in socket:
            frame = ws_v1.WsFrame().parse(data)
            self.seen.put_nowait(frame)
            reply = None
            if frame.is_set("node_register"):
                reply = ws_v1.WsFrame(node_register_ack=ws_v1.WsNodeRegisterAck(
                    success=self.accept, assigned_node_id="assigned-1",
                    error_message="" if self.accept else "full"))
            elif frame.is_set("ask"):
                if self.on_ask == "answer":
                    reply = ws_v1.WsFrame(ask_response=actor_v1.AskReplyResponse(
                        request_id=frame.ask.request_id, success=True, payload=b'{"echo":"pong"}'))
                elif self.on_ask == "fail":
                    reply = ws_v1.WsFrame(error=ws_v1.WsError(
                        request_id=frame.ask.request_id, code=5, message="no such actor"))
                elif self.on_ask == "close":
                    await socket.close()
                    return
            elif frame.is_set("heartbeat"):
                reply = ws_v1.WsFrame(tell=actor_v1.SendMessageRequest(
                    actor_type="me//Client::chat@assigned-1", message_type="notice",
                    payload=b'{"n":1}'))
            elif frame.is_set("node_ping"):
                reply = ws_v1.WsFrame(node_ping_response=node_v1.PingResponse(
                    request_id=frame.node_ping.request_id, node_id="server-node",
                    resources=node_v1.NodeResourceHints(
                        cpu_percent=12.5, memory_available_mb=2048, available_cores=8)))
            if reply is not None:
                reply.request_id = frame.request_id
                await socket.send(bytes(reply))


def options(url: str) -> WsThinClientOptions:
    return WsThinClientOptions(ws_url=url, tenant="acme", namespace="chat")


async def test_connect_registers_as_thin_node_and_takes_assigned_id():
    async with Server() as server:
        client = WsThinClient(options(server.url))
        assert await client.connect() == "assigned-1"
        reg = (await server.seen.get()).node_register
        assert reg.node_role == node_v1.NodeRole.THIN
        assert reg.capabilities["tenant"] == "acme" and reg.capabilities["namespace"] == "chat"
        assert client.local_actor_id("me", "Client") == "me//Client::chat@assigned-1"
        await client.disconnect()


async def test_refused_registration_fails_connect_with_reason():
    async with Server(accept=False) as server:
        with pytest.raises(ConnectionError, match="registration failed: full"):
            await WsThinClient(options(server.url)).connect()


async def test_ask_returns_json_and_carries_routing_fields():
    async with Server() as server:
        client = WsThinClient(options(server.url))
        await client.connect()
        assert await client.ask(ROOM, "ping", {"n": 1}) == {"echo": "pong"}
        await server.seen.get()  # registration
        ask = (await server.seen.get()).ask
        assert (ask.namespace, ask.actor_type, ask.message_type) == ("chat", ROOM, "ping")
        assert ask.http_method == "POST" and ask.payload == b'{"n": 1}'
        await client.disconnect()


async def test_error_frame_fails_the_ask_it_names():
    async with Server("fail") as server:
        client = WsThinClient(options(server.url))
        await client.connect()
        with pytest.raises(RuntimeError, match="server error 5: no such actor"):
            await client.ask(ROOM, "ping", {})
        await client.disconnect()


async def test_unanswered_ask_times_out_and_leaves_nothing_pending():
    async with Server("ignore") as server:
        client = WsThinClient(options(server.url))
        await client.connect()
        with pytest.raises(TimeoutError, match="ask timeout"):
            await client.ask(ROOM, "ping", {}, timeout_ms=50)
        assert client._asks == {}
        await client.disconnect()


async def test_ask_to_non_canonical_id_is_refused_before_sending():
    async with Server() as server:
        client = WsThinClient(options(server.url))
        await client.connect()
        with pytest.raises(ValueError, match="not a canonical actor id"):
            await client.ask("room", "ping", {})
        await client.disconnect()


async def test_pushed_tell_reaches_the_handler():
    async with Server() as server:
        client = WsThinClient(options(server.url))
        await client.connect()
        got: asyncio.Queue = asyncio.Queue()
        client.on_message(lambda actor, kind, payload: got.put_nowait((actor, kind, payload)))
        # The server pushes a tell for each heartbeat, so the handler is set before it.
        await client.heartbeat()
        assert await asyncio.wait_for(got.get(), 30) == (
            "me//Client::chat@assigned-1", "notice", {"n": 1})
        await client.disconnect()


async def test_ping_server_returns_resource_hints():
    async with Server() as server:
        client = WsThinClient(options(server.url))
        await client.connect()
        assert await client.ping_server() == ThinNodePingResult("server-node", 12.5, 2048, 8)
        await client.disconnect()


async def test_ended_session_fails_asks_in_flight():
    async with Server("close") as server:
        client = WsThinClient(options(server.url))
        await client.connect()
        with pytest.raises(ConnectionError, match="WebSocket closed"):
            await client.ask(ROOM, "ping", {}, timeout_ms=30000)


async def test_operations_before_connect_fail_with_not_connected():
    client = WsThinClient(WsThinClientOptions(ws_url="ws://127.0.0.1:0/ws"))
    with pytest.raises(ConnectionError, match="not connected"):
        await client.tell(ROOM, "x", {})
    await client.disconnect()  # a no-op


def test_token_is_percent_encoded_into_the_query():
    assert url_with_token("ws://h/ws", None) == "ws://h/ws"
    assert url_with_token("ws://h/ws", "a.b-c_d") == "ws://h/ws?token=a.b-c_d"
    assert url_with_token("ws://h/ws?x=1", "a b+") == "ws://h/ws?x=1&token=a%20b%2B"


def test_namespace_comes_from_the_canonical_id():
    assert namespace_of(ROOM) == "chat"
    for bad in ("room", "room//T::@node"):
        with pytest.raises(ValueError):
            namespace_of(bad)


def test_json_of_and_ulid():
    assert json_of(b"") is None and json_of(b"hi") == "hi" and json_of(b"[1]") == [1]
    assert len(new_ulid()) == 26 and new_ulid() != new_ulid()


def test_options_defaults():
    opts = WsThinClientOptions(ws_url="ws://localhost:8091/ws")
    assert opts.jwt_token is None and opts.node_id is None and opts.namespace == "default"
