# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 PlexSpaces Contributors
#
# WsThinClient — Python thin-node WebSocket client.
"""Thin-node WebSocket client.

A thin node cannot accept inbound connections (a browser tab, a device behind NAT), so the
node routes tells and asks to it through the one WebSocket it opened. Every binary message is
one ``WsFrame`` (proto/plexspaces/v1/transport/websocket.proto).

Design (mirrors sdks/rust/plexspaces-sdk/src/ws_thin_client.rs):

- One reader task owns ``recv`` and resolves pending asks/pings by request id.
- Pending futures are removed on answer, on timeout and when the session ends: every waiter
  gets an error, never a hang.
- ``websockets`` (asyncio) handles ping/pong and the close handshake per RFC 6455.
- The server answers a ping with its own resource hints whatever node id is asked, hence
  ``ping_server`` and not a ping of an arbitrary node.
- Needs the optional extra ``plexspaces[ws]`` (``websockets`` + ``betterproto``); WASM guests
  never import this module, so the guest runtime stays dependency-free.
"""

from __future__ import annotations

import asyncio
import json
import os
from dataclasses import dataclass
from datetime import timedelta
from typing import Any, Callable, Dict, Optional
from urllib.parse import quote

from .ulid import new_ulid

REGISTRATION_TIMEOUT_S = 10.0
HEARTBEAT_INTERVAL_S = 25.0
PING_TIMEOUT_S = 5.0


@dataclass
class WsThinClientOptions:
    """Options for connecting a thin node via WebSocket."""
    ws_url: str
    """WebSocket URL, e.g. "ws://localhost:8091/ws"."""
    jwt_token: Optional[str] = None
    """JWT Bearer token. Appended as ?token=<jwt> if present."""
    node_id: Optional[str] = None
    """ULID preferred. Server assigns one if omitted or collision detected."""
    tenant: Optional[str] = None
    """Sent as capabilities["tenant"] and as the x-tenant-id upgrade header (the session tenant when the node runs without authentication)."""
    namespace: str = "default"
    """Sent as capabilities["namespace"]; the default namespace of local_actor_id."""


@dataclass
class ThinNodePingResult:
    """Resource hints from a PingResponse (proto fields 9–11 of PingResponse)."""
    node_id: str
    cpu_percent: float
    memory_available_mb: int
    available_cores: int


class WsThinClient:
    """WebSocket thin-node client; create it, ``await connect()``, then tell/ask."""

    def __init__(self, opts: WsThinClientOptions) -> None:
        # Imported here so the module itself loads without the optional extra.
        try:
            import websockets  # noqa: F401
            from .generated.plexspaces.actor import v1 as actor_v1
            from .generated.plexspaces.node import v1 as node_v1
            from .generated.plexspaces.transport.ws import v1 as ws_v1
        except ImportError as error:  # pragma: no cover - environment dependent
            raise ImportError(
                "WsThinClient needs the 'ws' extra: pip install 'plexspaces[ws]'"
            ) from error
        self._opts = opts
        self._actor, self._node, self._ws = actor_v1, node_v1, ws_v1
        self._socket: Any = None
        self._node_id = ""
        self._handler: Optional[Callable[[str, str, Any], None]] = None
        self._asks: Dict[str, asyncio.Future] = {}
        self._pings: Dict[str, asyncio.Future] = {}
        self._tasks: list[asyncio.Task] = []
        self._closed = False

    async def connect(self) -> str:
        """Open the WebSocket and complete the NodeRegistration handshake.

        Returns the server-assigned node_id.
        """
        import websockets

        try:
            # The node reads the tenant of a session from this header when authentication is off.
            headers = {"x-tenant-id": self._opts.tenant} if self._opts.tenant else None
            socket = await websockets.connect(
                url_with_token(self._opts.ws_url, self._opts.jwt_token),
                max_size=16 << 20,
                additional_headers=headers,
            )
        except Exception as error:
            raise ConnectionError(f"WebSocket connect failed: {error}") from error
        try:
            await socket.send(bytes(self._registration_frame(self._opts.node_id or new_ulid())))
            node_id = await asyncio.wait_for(self._registration_ack(socket), REGISTRATION_TIMEOUT_S)
        except asyncio.TimeoutError:
            await socket.close()
            raise ConnectionError("registration timed out") from None
        except Exception:
            await socket.close()
            raise
        self._socket, self._node_id, self._closed = socket, node_id, False
        self._tasks = [
            asyncio.create_task(self._read_loop(socket)),
            asyncio.create_task(self._heartbeat_loop()),
        ]
        return node_id

    async def tell(self, actor_id: str, msg_type: str, payload: Any) -> None:
        """Fire-and-forget tell to a canonical actor ID; payload is sent as JSON."""
        frame = self._ws.WsFrame(
            request_id=new_ulid(),
            tell=self._actor.SendMessageRequest(
                namespace=namespace_of(actor_id),
                actor_type=actor_id,
                message_type=msg_type,
                payload=json.dumps(payload).encode(),
            ),
        )
        await self._send(frame)

    async def ask(
        self,
        actor_id: str,
        msg_type: str,
        payload: Any,
        timeout_ms: int = 5000,
    ) -> Any:
        """Request-reply ask. Returns the response payload decoded from JSON.

        Fails when the server answers with an error, when the session ends, or when
        ``timeout_ms`` passes.
        """
        namespace = namespace_of(actor_id)
        request_id = new_ulid()
        frame = self._ws.WsFrame(
            request_id=request_id,
            ask=self._actor.AskReplyRequest(
                request_id=request_id,
                namespace=namespace,
                actor_type=actor_id,
                # POST makes the server pass the payload bytes through unchanged.
                http_method="POST",
                message_type=msg_type,
                payload=json.dumps(payload).encode(),
                timeout=timedelta(milliseconds=timeout_ms),
            ),
        )
        return await self._request(self._asks, request_id, frame, timeout_ms / 1000,
                                   f"ask timeout after {timeout_ms}ms for {actor_id}")

    def on_message(self, handler: Callable[[str, str, Any], None]) -> None:
        """Register a handler for incoming tell frames addressed to this thin node.

        It receives the target actor id, the message type and the JSON payload, replaces an
        earlier handler, and runs on the reader task, so it must not block.
        """
        self._handler = handler

    def node_id(self) -> str:
        """The server-assigned node_id (empty before connect())."""
        return self._node_id

    def local_actor_id(self, name: str, actor_type: str, namespace: Optional[str] = None) -> str:
        """Build a canonical actor ID on this thin node.

        Format: {name}//{type}::{namespace}@{nodeId}; no namespace uses the option's.
        """
        return f"{name}//{actor_type}::{namespace or self._opts.namespace}@{self._node_id}"

    async def ping_server(self) -> ThinNodePingResult:
        """Ping the node this session is connected to; returns the hints of its answer."""
        request_id = new_ulid()
        frame = self._ws.WsFrame(
            request_id=request_id,
            node_ping=self._node.PingRequest(request_id=request_id, source_node_id=self._node_id),
        )
        return await self._request(self._pings, request_id, frame, PING_TIMEOUT_S, "ping timeout")

    async def heartbeat(self) -> None:
        """Send a heartbeat frame to keep the WS session alive."""
        request_id = new_ulid()
        await self._send(self._ws.WsFrame(
            request_id=request_id,
            heartbeat=self._node.SendHeartbeatRequest(request_id=request_id, node_id=self._node_id),
        ))

    async def disconnect(self) -> None:
        """Close the session; pending asks fail with 'disconnected'. Safe to call twice."""
        socket, self._socket = self._socket, None
        if socket is None:
            return
        await socket.close()
        for task in self._tasks:
            task.cancel()
        await asyncio.gather(*self._tasks, return_exceptions=True)
        self._tasks = []
        self._fail_all("disconnected")

    # -- internals --------------------------------------------------------------------------

    async def _send(self, frame: Any) -> None:
        if self._socket is None or self._closed:
            raise ConnectionError("WsThinClient: not connected")
        try:
            await self._socket.send(bytes(frame))
        except Exception as error:
            raise ConnectionError(f"WsThinClient: send failed: {error}") from error

    async def _request(self, pending: Dict[str, asyncio.Future], request_id: str, frame: Any,
                       timeout_s: float, timeout_message: str) -> Any:
        if self._closed:
            raise ConnectionError("WebSocket closed")
        waiter = asyncio.get_running_loop().create_future()
        pending[request_id] = waiter
        try:
            await self._send(frame)
            return await asyncio.wait_for(waiter, timeout_s)
        except asyncio.TimeoutError:
            raise TimeoutError(timeout_message) from None
        finally:
            pending.pop(request_id, None)

    def _fail_all(self, reason: str) -> None:
        self._closed = True
        for pending in (self._asks, self._pings):
            for waiter in pending.values():
                if not waiter.done():
                    waiter.set_exception(ConnectionError(reason))
            pending.clear()

    def _registration_frame(self, node_id: str) -> Any:
        capabilities: Dict[str, str] = {}
        if self._opts.tenant:
            capabilities["tenant"] = self._opts.tenant
        if self._opts.namespace:
            capabilities["namespace"] = self._opts.namespace
        cores = os.cpu_count() or 1
        capabilities["cpu_cores"] = str(cores)
        return self._ws.WsFrame(
            request_id=new_ulid(),
            node_register=self._node.NodeRegistration(
                node_id=node_id,
                capabilities=capabilities,
                node_role=self._node.NodeRole.THIN,
                resource_hints=self._node.NodeResourceHints(available_cores=cores),
            ),
        )

    async def _registration_ack(self, socket: Any) -> str:
        """Reads frames until the registration answer; returns the node id the session got."""
        async for message in socket:
            if not isinstance(message, bytes):
                continue
            frame = self._ws.WsFrame().parse(message)
            if frame.is_set("node_register_ack"):
                ack = frame.node_register_ack
                if not ack.success:
                    raise ConnectionError(f"registration failed: {ack.error_message}")
                return ack.assigned_node_id
            if frame.is_set("error"):
                raise ConnectionError(
                    f"registration refused: {frame.error.message} ({frame.error.code})")
        raise ConnectionError("WebSocket closed during registration")

    async def _read_loop(self, socket: Any) -> None:
        try:
            async for message in socket:
                if isinstance(message, bytes):
                    self._dispatch(message)
        except Exception:
            pass  # a broken socket ends the session like a close does
        finally:
            self._fail_all("WebSocket closed")

    async def _heartbeat_loop(self) -> None:
        while True:
            await asyncio.sleep(HEARTBEAT_INTERVAL_S)
            try:
                await self.heartbeat()
            except ConnectionError:
                return

    def _dispatch(self, data: bytes) -> None:
        """Routes one frame to its waiter or the handler; an undecodable or unknown frame is
        skipped (forward compatible)."""
        try:
            frame = self._ws.WsFrame().parse(data)
        except Exception:
            return
        if frame.is_set("ask_response"):
            r = frame.ask_response
            self._resolve(self._asks, r.request_id or frame.request_id,
                          value=json_of(r.payload) if r.success else None,
                          error=None if r.success else (r.error_message or "ask failed"))
        elif frame.is_set("node_ping_response"):
            r = frame.node_ping_response
            hints = r.resources
            self._resolve(self._pings, r.request_id or frame.request_id, value=ThinNodePingResult(
                node_id=r.node_id, cpu_percent=hints.cpu_percent,
                memory_available_mb=hints.memory_available_mb, available_cores=hints.available_cores))
        elif frame.is_set("tell"):
            if self._handler is not None:
                t = frame.tell
                self._handler(t.actor_type, t.message_type, json_of(t.payload))
        elif frame.is_set("error"):
            e = frame.error
            error = f"server error {e.code}: {e.message}"
            if not self._resolve(self._asks, e.request_id, error=error):
                self._resolve(self._pings, e.request_id, error=error)

    @staticmethod
    def _resolve(pending: Dict[str, asyncio.Future], request_id: str, *,
                 value: Any = None, error: Optional[str] = None) -> bool:
        waiter = pending.pop(request_id, None)
        if waiter is None or waiter.done():
            return False
        if error is not None:
            waiter.set_exception(RuntimeError(error))
        else:
            waiter.set_result(value)
        return True


def url_with_token(url: str, token: Optional[str]) -> str:
    """The URL with the token as a percent-encoded query parameter."""
    if not token:
        return url
    return f"{url}{'&' if '?' in url else '?'}token={quote(token, safe='')}"


def namespace_of(actor_id: str) -> str:
    """The namespace of a canonical id ``{name}//{type}::{namespace}@{node}``."""
    _, sep, rest = actor_id.partition("::")
    namespace = rest.rpartition("@")[0] if sep else ""
    if not namespace:
        raise ValueError(f"'{actor_id}' is not a canonical actor id (name//type::namespace@node)")
    return namespace


def json_of(payload: bytes) -> Any:
    """A payload as JSON; text that is not JSON stays a string, an empty payload is None."""
    if not payload:
        return None
    try:
        return json.loads(payload)
    except ValueError:
        return payload.decode(errors="replace")
