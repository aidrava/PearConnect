"""Lightweight WebSocket/TLS Relay Server for PearConnect cross-network Continuity.

Enables paired PearConnect devices to discover reachability and exchange packets
plus binary payloads (PearDrop files, Continuity Camera/Mic streams, SMS,
notifications, health metrics) across different networks and NATs.

Zero external dependencies (pure Python asyncio + stdlib RFC 6455 WebSockets).
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import hmac
import json
import os
import ssl
import struct
import time
from pathlib import Path
from typing import Any

WS_MAGIC = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
DEFAULT_RELAY_PORT = 8765


async def ws_read_frame(reader: asyncio.StreamReader) -> tuple[int, bytes] | None:
    """Read a single RFC 6455 WebSocket frame. Returns (opcode, payload) or None on EOF."""
    try:
        hdr = await reader.readexactly(2)
    except (asyncio.IncompleteReadError, ConnectionResetError, OSError):
        return None
    b1, b2 = hdr[0], hdr[1]
    fin = (b1 & 0x80) != 0
    opcode = b1 & 0x0F
    masked = (b2 & 0x80) != 0
    length = b2 & 0x7F
    try:
        if length == 126:
            length = struct.unpack("!H", await reader.readexactly(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", await reader.readexactly(8))[0]
        mask = await reader.readexactly(4) if masked else b""
        data = await reader.readexactly(length) if length else b""
    except (asyncio.IncompleteReadError, ConnectionResetError, OSError):
        return None
    if masked and data:
        data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    if not fin:
        # Collect continuation frames up to 32 MB
        chunks = [data]
        total = len(data)
        while total < 32 * 1024 * 1024:
            nxt = await ws_read_frame(reader)
            if nxt is None:
                return None
            chunks.append(nxt[1])
            total += len(nxt[1])
            if nxt[0] == 0x0 or nxt[0] == opcode:
                break
        data = b"".join(chunks)
    return opcode, data


def ws_encode_frame(payload: bytes, opcode: int = 0x1, mask: bool = False) -> bytes:
    """Encode an RFC 6455 WebSocket frame (text=0x1, binary=0x2, close=0x8, ping=0x9, pong=0xA)."""
    first = 0x80 | (opcode & 0x0F)
    length = len(payload)
    mask_bit = 0x80 if mask else 0x00
    if length < 126:
        header = bytes([first, mask_bit | length])
    elif length < 65536:
        header = bytes([first, mask_bit | 126]) + struct.pack("!H", length)
    else:
        header = bytes([first, mask_bit | 127]) + struct.pack("!Q", length)
    if mask:
        m = os.urandom(4)
        masked = bytes(b ^ m[i % 4] for i, b in enumerate(payload))
        return header + m + masked
    return header + payload


async def ws_send_text(writer: asyncio.StreamWriter, text: str) -> None:
    writer.write(ws_encode_frame(text.encode("utf-8"), opcode=0x1, mask=False))
    await writer.drain()


async def ws_send_binary(writer: asyncio.StreamWriter, data: bytes) -> None:
    writer.write(ws_encode_frame(data, opcode=0x2, mask=False))
    await writer.drain()


class PearRelayServer:
    """In-memory room-based relay routing authenticated PearConnect sessions."""

    def __init__(self, host: str = "0.0.0.0", port: int = DEFAULT_RELAY_PORT,
                 ssl_ctx: ssl.SSLContext | None = None):
        self.host = host
        self.port = port
        self.ssl_ctx = ssl_ctx
        # room -> {device_id: (writer, room_auth_digest)}
        self.rooms: dict[str, dict[str, tuple[asyncio.StreamWriter, str]]] = {}
        self.server: asyncio.AbstractServer | None = None
        self.actual_port: int = port

    async def start(self) -> int:
        self.server = await asyncio.start_server(
            self._handle_client, self.host, self.port, ssl=self.ssl_ctx
        )
        sock = self.server.sockets[0]
        self.actual_port = sock.getsockname()[1]
        return self.actual_port

    async def stop(self) -> None:
        if self.server:
            self.server.close()
            await self.server.wait_closed()
            self.server = None

    async def _handle_client(self, reader: asyncio.StreamReader,
                             writer: asyncio.StreamWriter) -> None:
        room = ""
        device_id = ""
        try:
            req_lines = []
            while True:
                line = await asyncio.wait_for(reader.readline(), timeout=10)
                if not line or line in (b"\r\n", b"\n"):
                    break
                req_lines.append(line.decode("utf-8", errors="replace").strip())
            if not req_lines:
                writer.close()
                return
            headers = {}
            for line in req_lines[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()
            ws_key = headers.get("sec-websocket-key")
            if not ws_key:
                body = b'{"service":"PearConnect Relay","status":"ok"}\n'
                resp = (
                    "HTTP/1.1 200 OK\r\n"
                    "Content-Type: application/json\r\n"
                    f"Content-Length: {len(body)}\r\n"
                    "Connection: close\r\n\r\n"
                ).encode("utf-8") + body
                writer.write(resp)
                await writer.drain()
                writer.close()
                return

            accept = base64.b64encode(
                hashlib.sha1((ws_key + WS_MAGIC).encode("utf-8")).digest()
            ).decode("ascii")
            handshake = (
                "HTTP/1.1 101 Switching Protocols\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            writer.write(handshake.encode("utf-8"))
            await writer.drain()

            # First frame must be auth
            first = await asyncio.wait_for(ws_read_frame(reader), timeout=15)
            if not first or first[0] != 0x1:
                writer.close()
                return
            auth = json.loads(first[1].decode("utf-8"))
            if auth.get("action") != "auth":
                writer.close()
                return
            room = str(auth.get("room", ""))[:128]
            device_id = str(auth.get("device_id", ""))[:128]
            room_token = str(auth.get("room_token", ""))[:128]
            if not room or not device_id:
                writer.close()
                return

            peers = self.rooms.setdefault(room, {})
            # Verify room token matches existing peers in room if any
            for existing_id, (_, existing_tok) in list(peers.items()):
                if existing_tok and room_token and not hmac.compare_digest(existing_tok, room_token):
                    await ws_send_text(writer, json.dumps({"action": "error", "error": "unauthorized"}))
                    writer.close()
                    return

            peers[device_id] = (writer, room_token)
            await ws_send_text(writer, json.dumps({
                "action": "ready",
                "room": room,
                "peers": [pid for pid in peers if pid != device_id],
            }))
            await self._broadcast_presence(room, device_id, True)

            while True:
                frame = await ws_read_frame(reader)
                if frame is None:
                    break
                opcode, payload = frame
                if opcode == 0x8:  # close
                    break
                if opcode == 0x9:  # ping
                    writer.write(ws_encode_frame(payload, opcode=0xA, mask=False))
                    await writer.drain()
                    continue
                if opcode == 0xA:  # pong
                    continue
                if opcode not in (0x1, 0x2):
                    continue
                # Forward to target peer (or all other peers in room)
                target = ""
                if opcode == 0x1:
                    try:
                        msg = json.loads(payload.decode("utf-8"))
                        target = str(msg.get("to", ""))
                        msg["from"] = device_id
                        msg["ts"] = int(time.time() * 1000)
                        payload = json.dumps(msg, separators=(",", ":")).encode("utf-8")
                    except ValueError:
                        pass
                for pid, (pw, _) in list(peers.items()):
                    if pid == device_id:
                        continue
                    if target and pid != target:
                        continue
                    try:
                        pw.write(ws_encode_frame(payload, opcode=opcode, mask=False))
                        await pw.drain()
                    except OSError:
                        peers.pop(pid, None)
        except Exception:
            pass
        finally:
            if room and device_id and room in self.rooms:
                self.rooms[room].pop(device_id, None)
                await self._broadcast_presence(room, device_id, False)
                if not self.rooms[room]:
                    self.rooms.pop(room, None)
            try:
                writer.close()
            except OSError:
                pass

    async def _broadcast_presence(self, room: str, sender: str, online: bool) -> None:
        peers = self.rooms.get(room, {})
        msg = json.dumps({"action": "presence", "device_id": sender, "online": online})
        for pid, (pw, _) in list(peers.items()):
            if pid == sender:
                continue
            try:
                await ws_send_text(pw, msg)
            except OSError:
                peers.pop(pid, None)


def compute_room_token(room: str, secret: str) -> str:
    return hmac.new(secret.encode("utf-8"), room.encode("utf-8"), hashlib.sha256).hexdigest()


def run_relay_cli(host: str = "0.0.0.0", port: int = DEFAULT_RELAY_PORT,
                  cert: str = "", key: str = "") -> None:
    ssl_ctx = None
    if cert and key and Path(cert).exists() and Path(key).exists():
        ssl_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ssl_ctx.load_cert_chain(cert, key)

    async def main() -> None:
        srv = PearRelayServer(host=host, port=port, ssl_ctx=ssl_ctx)
        actual = await srv.start()
        proto = "wss" if ssl_ctx else "ws"
        print(f"PearConnect Relay listening on {proto}://{host}:{actual}", flush=True)
        try:
            await asyncio.Future()
        except asyncio.CancelledError:
            pass
        finally:
            await srv.stop()

    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        pass
