"""Multi-transport Continuity networking for PearConnect.

Priority order for every paired device:
  1. LAN Direct TLS (UDP 1716 discovery + Avahi mDNS + TCP/TLS)
  2. Tailscale / WireGuard Peer Mesh (direct encrypted P2P across networks)
  3. PearConnect WebSocket/TLS Relay (internet NAT traversal fallback)
  4. USB ADB forwarding (explicit first-pairing path)
  5. Bluetooth RFCOMM / BlueZ fallback (offline proximity fallback)

Compatible with KDE Connect's UDP/TCP/TLS identity handshake (`server_side=True`
on TCP connector, `server_side=False` on TCP acceptor) so both stock KDE Connect
and upgraded PearConnect Android/Desktop apps connect cleanly.
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import os
import re
import socket
import ssl
import subprocess
import time
import shutil
from pathlib import Path
from typing import Any, Awaitable, Callable
from urllib.parse import urlparse

from . import DEFAULT_PORT, MDNS_KDE_TYPE, MDNS_PEAR_TYPE
from .protocol import (
    DeviceRecord,
    DeviceRegistry,
    PKT_IDENTITY,
    PKT_PEAR_IDENTITY,
    PKT_PEAR_MESH,
    build_packet,
    cert_fingerprint_from_der,
    cert_fingerprint_from_pem,
    decode_packet,
    encode_packet,
    make_identity_packet,
    pear_id_hash,
)
from .network_bluetooth import (
    bonded_bluetooth_macs,
    connect_rfcomm_socket,
    create_rfcomm_socket,
    discover_spp_channel,
)
from .relay_server import WS_MAGIC, compute_room_token, ws_encode_frame, ws_read_frame

PacketCallback = Callable[[str, dict[str, Any], str], Awaitable[None]]
PresenceCallback = Callable[[DeviceRecord, str, bool], Awaitable[None]]


def adb_executable() -> str | None:
    """Find Android Debug Bridge without requiring it to be on PATH."""
    candidates = [
        shutil.which("adb"),
        str(Path(os.environ.get("ANDROID_HOME", "")) / "platform-tools" / "adb"),
        str(Path(os.environ.get("ANDROID_SDK_ROOT", "")) / "platform-tools" / "adb"),
        str(Path.home() / "Android" / "Sdk" / "platform-tools" / "adb"),
        str(Path.home() / ".local" / "share" / "android-build" / "sdk" / "platform-tools" / "adb"),
        "/opt/OpenMausBot/resources/android-platform-tools/linux/adb",
    ]
    for candidate in candidates:
        if candidate and Path(candidate).is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


def adb_devices() -> list[dict[str, str]]:
    """List ADB devices and clearly mark unauthorized/offline devices."""
    adb = adb_executable()
    if not adb:
        return []
    try:
        result = subprocess.run(
            [adb, "devices", "-l"], capture_output=True, text=True, timeout=8, check=False
        )
    except (OSError, subprocess.TimeoutExpired):
        return []
    devices: list[dict[str, str]] = []
    for line in result.stdout.splitlines()[1:]:
        fields = line.split()
        if len(fields) < 2 or fields[0].startswith("*"):
            continue
        info = {k: v for item in fields[2:] if ":" in item for k, v in [item.split(":", 1)]}
        devices.append({
            "serial": fields[0], "state": fields[1],
            "model": info.get("model", "Android device").replace("_", " "),
            "product": info.get("product", ""),
        })
    return devices


def adb_set_sensor_privacy(sensor: str, blocked: bool) -> tuple[bool, str]:
    """Block/allow the phone's camera or microphone (Android 12+ sensor privacy) over USB
    debugging. Uses the only authorized adb device; returns (ok, error)."""
    adb = adb_executable()
    if not adb or sensor not in ("camera", "microphone"):
        return False, "adb unavailable"
    ready = [d["serial"] for d in adb_devices() if d["state"] == "device"]
    if len(ready) != 1:
        return False, "Connect exactly one phone with USB debugging allowed"
    try:
        r = subprocess.run([adb, "-s", ready[0], "shell", "cmd", "sensor_privacy",
                            "enable" if blocked else "disable", "0", sensor],
                           capture_output=True, text=True, timeout=8, check=False)
    except (OSError, subprocess.TimeoutExpired) as e:
        return False, str(e)
    err = (r.stderr or r.stdout).strip()
    return (r.returncode == 0 and "Exception" not in err), err.splitlines()[0] if err else ""


def adb_forward_phone(serial: str) -> tuple[int | None, str]:
    """Forward a free localhost port to the PearConnect Android listener."""
    adb = adb_executable()
    if not adb:
        return None, "Android Debug Bridge (adb) was not found"
    devices = {d["serial"]: d for d in adb_devices()}
    if serial not in devices:
        return None, "Android device is not listed by adb"
    if devices[serial]["state"] != "device":
        return None, f"adb device is {devices[serial]['state']}; unlock it and authorize USB debugging"

    for _ in range(12):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
            probe.bind(("127.0.0.1", 0))
            port = int(probe.getsockname()[1])
        try:
            result = subprocess.run(
                [adb, "-s", serial, "forward", "--no-rebind", f"tcp:{port}", "tcp:1716"],
                capture_output=True, text=True, timeout=8, check=False,
            )
        except (OSError, subprocess.TimeoutExpired) as e:
            return None, str(e)
        if result.returncode == 0:
            try:
                reverse = subprocess.run(
                    [adb, "-s", serial, "reverse", "tcp:1765", "tcp:1765"],
                    capture_output=True, text=True, timeout=8, check=False,
                )
            except (OSError, subprocess.TimeoutExpired) as e:
                reverse = None
                reverse_error = str(e)
            else:
                reverse_error = reverse.stderr.strip() or reverse.stdout.strip()
            if reverse is None or reverse.returncode != 0:
                adb_remove_phone_tunnels(serial, port)
                return None, reverse_error or "Could not configure ADB reverse for media"
            return port, ""
    return None, "Could not allocate a local ADB forwarding port"


PHONE_PACKAGE = "xyz.pearos.pearconnect"


def _adb_shell(serial: str, *args: str, timeout: float = 6) -> subprocess.CompletedProcess | None:
    adb = adb_executable()
    if not adb:
        return None
    try:
        return subprocess.run([adb, "-s", serial, "shell", *args], capture_output=True,
                              text=True, timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return None


def adb_app_installed(serial: str, package: str = PHONE_PACKAGE) -> bool | None:
    """True/False if adb could answer, None when the query failed."""
    r = _adb_shell(serial, "pm", "path", package)
    if r is None:
        return None
    return "package:" in r.stdout


def adb_app_running(serial: str, package: str = PHONE_PACKAGE) -> bool | None:
    """True/False if adb could answer, None when the query failed."""
    r = _adb_shell(serial, "pidof", package)
    if r is None:
        return None
    return bool(r.stdout.strip())


def adb_launch_app(serial: str, package: str = PHONE_PACKAGE) -> bool:
    r = _adb_shell(serial, "monkey", "-p", package, "-c",
                   "android.intent.category.LAUNCHER", "1", timeout=10)
    return bool(r and r.returncode == 0)


def adb_remove_phone_tunnels(serial: str, port: int) -> None:
    """Remove the ADB forward and reverse mappings used by a USB peer."""
    adb = adb_executable()
    if not adb:
        return
    for args in (
        ["forward", "--remove", f"tcp:{port}"],
        ["reverse", "--remove", "tcp:1765"],
    ):
        try:
            subprocess.run(
                [adb, "-s", serial, *args],
                capture_output=True,
                text=True,
                timeout=4,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired):
            pass


def local_ipv4_addresses() -> list[str]:
    """Return non-loopback IPv4 addresses on this machine."""
    ips: list[str] = []
    try:
        r = subprocess.run(
            ["ip", "-4", "-j", "addr", "show"],
            capture_output=True,
            text=True,
            timeout=3,
        )
        if r.returncode == 0 and r.stdout.strip():
            data = json.loads(r.stdout)
            for iface in data:
                ifname = iface.get("ifname", "")
                if ifname == "lo":
                    continue
                for addr in iface.get("addr_info", []):
                    ip = addr.get("local")
                    if ip and not ip.startswith("127."):
                        ips.append(ip)
    except Exception:
        pass
    if not ips:
        try:
            s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            s.connect(("10.255.255.255", 1))
            ips.append(s.getsockname()[0])
            s.close()
        except OSError:
            pass
    return list(dict.fromkeys(ips))


def mesh_network_info() -> dict[str, Any]:
    """Inspect active Tailscale / WireGuard mesh interfaces on this host."""
    info: dict[str, Any] = {
        "mesh_ips": [],
        "tailscale_online": False,
        "tailscale_ip": "",
        "tailscale_dns": "",
        "wireguard_ifaces": [],
        "wireguard_pubkey": "",
    }
    try:
        r = subprocess.run(
            ["ip", "-4", "-j", "addr", "show"],
            capture_output=True,
            text=True,
            timeout=3,
        )
        if r.returncode == 0 and r.stdout.strip():
            for iface in json.loads(r.stdout):
                name = iface.get("ifname", "")
                for addr in iface.get("addr_info", []):
                    ip = addr.get("local", "")
                    if not ip:
                        continue
                    if name.startswith("tailscale") or ip.startswith("100."):
                        info["mesh_ips"].append(ip)
                        if not info["tailscale_ip"]:
                            info["tailscale_ip"] = ip
                    elif name.startswith("wg"):
                        info["mesh_ips"].append(ip)
                        info["wireguard_ifaces"].append(name)
    except Exception:
        pass

    try:
        r = subprocess.run(
            ["tailscale", "status", "--json"],
            capture_output=True,
            text=True,
            timeout=3,
        )
        if r.returncode == 0 and r.stdout.strip():
            ts = json.loads(r.stdout)
            self_node = ts.get("Self") or {}
            info["tailscale_online"] = ts.get("BackendState") == "Running"
            for ip in self_node.get("TailscaleIPs") or []:
                if ":" not in ip and ip not in info["mesh_ips"]:
                    info["mesh_ips"].append(ip)
                    if not info["tailscale_ip"]:
                        info["tailscale_ip"] = ip
            dns = self_node.get("DNSName") or ""
            if dns:
                info["tailscale_dns"] = dns.rstrip(".")
    except (OSError, ValueError, subprocess.TimeoutExpired):
        pass

    try:
        r = subprocess.run(
            ["wg", "show", "all", "public-key"],
            capture_output=True,
            text=True,
            timeout=3,
        )
        if r.returncode == 0 and r.stdout.strip():
            first = r.stdout.strip().splitlines()[0].split()
            if first:
                info["wireguard_pubkey"] = first[-1]
    except (OSError, subprocess.TimeoutExpired):
        pass

    info["mesh_ips"] = list(dict.fromkeys(info["mesh_ips"]))
    return info


def local_bluetooth_mac() -> str:
    try:
        r = subprocess.run(["bluetoothctl", "show"], capture_output=True, text=True, timeout=3)
        if r.returncode == 0:
            m = re.search(r"Controller\s+([0-9A-Fa-f:]{17})", r.stdout)
            if m:
                return m.group(1).upper()
    except (OSError, subprocess.TimeoutExpired):
        pass
    return ""


class UdpDiscoveryProtocol(asyncio.DatagramProtocol):
    def __init__(self, on_datagram):
        self.on_datagram = on_datagram
        self.transport = None

    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, data, addr):
        asyncio.create_task(self.on_datagram(data, addr))


class LinkSession:
    """Active packet stream over TLS socket, Relay, or Bluetooth."""

    def __init__(self, device_id: str, transport_name: str,
                 send_fn: Callable[[dict[str, Any]], Awaitable[bool]],
                 close_fn: Callable[[], Awaitable[None]],
                 peer_ip: str = ""):
        self.device_id = device_id
        self.transport_name = transport_name  # "lan" | "mesh" | "relay" | "bluetooth"
        self.send_fn = send_fn
        self.close_fn = close_fn
        self.peer_ip = peer_ip
        self.connected_at = time.time()
        self.alive = True

    async def send(self, pkt: dict[str, Any]) -> bool:
        if not self.alive:
            return False
        try:
            return await self.send_fn(pkt)
        except Exception:
            self.alive = False
            return False

    async def close(self) -> None:
        self.alive = False
        try:
            await self.close_fn()
        except Exception:
            pass


async def start_tls_keeping_buffer(loop: asyncio.AbstractEventLoop, transport: asyncio.Transport,
                                   proto: "_TcpTlsProto", ctx: ssl.SSLContext, server_side: bool,
                                   timeout: float) -> asyncio.Transport:
    """Upgrade to TLS without losing bytes that arrived right after the plaintext identity line.

    The peer may send its identity and its TLS ClientHello back to back; if both land in one read, the
    ClientHello sits in proto.buf where the TLS layer would never see it and the handshake stalls.
    """
    leftover = bytes(proto.buf)
    proto.buf.clear()
    task = asyncio.ensure_future(loop.start_tls(transport, proto, ctx, server_side=server_side))
    if leftover:
        await asyncio.sleep(0)  # start_tls installs its SSL protocol on the transport synchronously
        ssl_proto = transport.get_protocol()
        if hasattr(ssl_proto, "get_buffer"):
            view = ssl_proto.get_buffer(len(leftover))
            n = min(len(view), len(leftover))
            view[:n] = leftover[:n]
            ssl_proto.buffer_updated(n)
        else:
            ssl_proto.data_received(leftover)
    return await asyncio.wait_for(task, timeout=timeout)


class _TcpTlsProto(asyncio.Protocol):
    """Stream reader/writer adapter supporting asyncio.start_tls upgrades."""

    def __init__(self):
        self.transport: asyncio.Transport | None = None
        self.buf = bytearray()
        self.line_event = asyncio.Event()
        self.closed_event = asyncio.Event()
        # Backpressure: slow links (Bluetooth RFCOMM) must not buffer whole files in memory.
        self.can_write = asyncio.Event()
        self.can_write.set()

    def connection_made(self, transport):
        self.transport = transport

    def data_received(self, data):
        self.buf.extend(data)
        self.line_event.set()

    def eof_received(self):
        self.closed_event.set()
        self.line_event.set()
        return False

    def connection_lost(self, exc):
        self.closed_event.set()
        self.line_event.set()
        self.can_write.set()

    def pause_writing(self):
        self.can_write.clear()

    def resume_writing(self):
        self.can_write.set()

    async def readline(self, timeout: float = 15.0) -> bytes | None:
        while True:
            idx = self.buf.find(b"\n")
            if idx >= 0:
                line = bytes(self.buf[: idx + 1])
                del self.buf[: idx + 1]
                return line
            if self.closed_event.is_set():
                if self.buf:
                    line = bytes(self.buf)
                    self.buf.clear()
                    return line
                return None
            self.line_event.clear()
            try:
                await asyncio.wait_for(self.line_event.wait(), timeout=timeout)
            except asyncio.TimeoutError:
                return None

    async def write_bytes(self, data: bytes) -> None:
        if not self.transport or self.transport.is_closing():
            raise ConnectionError("transport closed")
        self.transport.write(data)
        if not self.can_write.is_set():
            try:
                await asyncio.wait_for(self.can_write.wait(), timeout=60.0)
            except asyncio.TimeoutError:
                raise ConnectionError("peer stopped reading") from None

    def peer_der_cert(self) -> bytes | None:
        if not self.transport:
            return None
        ssl_obj = self.transport.get_extra_info("ssl_object")
        if ssl_obj is None:
            return None
        try:
            return ssl_obj.getpeercert(binary_form=True)
        except Exception:
            return None


class RelayClient:
    """Async WebSocket client connecting to a PearConnect Relay server."""

    def __init__(self, url: str, device_id: str, room: str, secret: str,
                 on_packet: Callable[[dict[str, Any], str], Awaitable[None]],
                 on_presence: Callable[[str, bool], Awaitable[None]]):
        self.url = url
        self.device_id = device_id
        self.room = room
        self.secret = secret
        self.on_packet = on_packet
        self.on_presence = on_presence
        self.reader: asyncio.StreamReader | None = None
        self.writer: asyncio.StreamWriter | None = None
        self.running = False
        self.connected = False
        self._task: asyncio.Task | None = None

    def start(self) -> None:
        if self.running:
            return
        self.running = True
        self._task = asyncio.create_task(self._run_loop())

    async def stop(self) -> None:
        self.running = False
        self.connected = False
        if self.writer:
            try:
                self.writer.close()
            except OSError:
                pass
        if self._task:
            self._task.cancel()
            try:
                await self._task
            except asyncio.CancelledError:
                pass

    async def _connect_once(self) -> None:
        parsed = urlparse(self.url)
        use_tls = parsed.scheme == "wss"
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or (443 if use_tls else 8765)
        path = parsed.path or "/"
        ssl_ctx = ssl.create_default_context() if use_tls else None
        self.reader, self.writer = await asyncio.open_connection(host, port, ssl=ssl_ctx)

        ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {ws_key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self.writer.write(req.encode("utf-8"))
        await self.writer.drain()

        status = await asyncio.wait_for(self.reader.readline(), timeout=10)
        if b"101" not in status:
            raise ConnectionError(f"Relay handshake failed: {status!r}")
        headers: dict[str, str] = {}
        while True:
            line = await asyncio.wait_for(self.reader.readline(), timeout=10)
            if not line or line in (b"\r\n", b"\n"):
                break
            if b":" in line:
                k, v = line.decode("utf-8", errors="replace").split(":", 1)
                headers[k.strip().lower()] = v.strip()

        expected = base64.b64encode(
            hashlib.sha1((ws_key + WS_MAGIC).encode("utf-8")).digest()
        ).decode("ascii")
        if headers.get("sec-websocket-accept") != expected:
            raise ConnectionError("Invalid Sec-WebSocket-Accept from relay")

        auth = json.dumps({
            "action": "auth",
            "room": self.room,
            "device_id": self.device_id,
            "room_token": compute_room_token(self.room, self.secret),
        })
        self.writer.write(ws_encode_frame(auth.encode("utf-8"), opcode=0x1, mask=True))
        await self.writer.drain()
        self.connected = True

        while self.running:
            frame = await ws_read_frame(self.reader)
            if frame is None:
                break
            opcode, payload = frame
            if opcode == 0x8:
                break
            if opcode == 0x9:
                self.writer.write(ws_encode_frame(payload, opcode=0xA, mask=True))
                await self.writer.drain()
                continue
            if opcode == 0x1:
                try:
                    msg = json.loads(payload.decode("utf-8"))
                except ValueError:
                    continue
                action = msg.get("action")
                if action == "ready":
                    for pid in msg.get("peers", []):
                        await self.on_presence(pid, True)
                elif action == "presence":
                    pid = msg.get("device_id", "")
                    if pid:
                        await self.on_presence(pid, bool(msg.get("online")))
                elif action == "packet":
                    pkt = msg.get("packet")
                    sender = msg.get("from", "")
                    if isinstance(pkt, dict) and sender:
                        try:
                            await self.on_packet(pkt, sender)
                        except Exception as e:
                            print(f"PearConnect: relay packet handler failed: {e!r}", flush=True)

    async def _run_loop(self) -> None:
        backoff = 1.5
        while self.running:
            try:
                await self._connect_once()
                backoff = 1.5
            except asyncio.CancelledError:
                raise
            except Exception:
                pass
            finally:
                self.connected = False
                if self.writer:
                    try:
                        self.writer.close()
                    except OSError:
                        pass
                self.reader = self.writer = None
            await asyncio.sleep(backoff)
            backoff = min(backoff * 1.6, 30.0)

    async def send_packet(self, target_device_id: str, pkt: dict[str, Any]) -> bool:
        if not self.connected or not self.writer:
            return False
        env = json.dumps({
            "action": "packet",
            "to": target_device_id,
            "packet": pkt,
        }, separators=(",", ":"))
        try:
            self.writer.write(ws_encode_frame(env.encode("utf-8"), opcode=0x1, mask=True))
            await self.writer.drain()
            return True
        except OSError:
            self.connected = False
            return False


class TransportManager:
    """Manages LAN, Tailscale/WireGuard Mesh, Relay, and Bluetooth transports."""

    PRIORITY = {"lan": 0, "mesh": 1, "relay": 2, "bluetooth": 3}

    def __init__(
        self,
        device_id: str,
        device_name: str,
        cert_path: Path,
        key_path: Path,
        registry: DeviceRegistry,
        settings_getter: Callable[[], dict[str, Any]],
        on_packet: PacketCallback,
        on_presence: PresenceCallback,
        port: int = DEFAULT_PORT,
    ):
        self.device_id = device_id
        self.device_name = device_name
        self.cert_path = cert_path
        self.key_path = key_path
        self.registry = registry
        self.get_settings = settings_getter
        self.on_packet = on_packet
        self.on_presence = on_presence
        self.port = port

        # device_id -> {transport_name: LinkSession}
        self.links: dict[str, dict[str, LinkSession]] = {}
        self.tcp_server: asyncio.AbstractServer | None = None
        self.udp_transport: asyncio.DatagramTransport | None = None
        self.mdns_procs: list[subprocess.Popen] = []
        self.relay_clients: dict[str, RelayClient] = {}
        self._tasks: list[asyncio.Task] = []
        self._running = False
        self._connecting: set[str] = set()
        self._bt_retry_after: dict[str, float] = {}
        self._bt_tasks: set[asyncio.Task] = set()
        self._bt_pending_sockets: dict[str, socket.socket] = {}

        self.ssl_server_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.ssl_server_ctx.load_cert_chain(str(cert_path), str(key_path))
        self.ssl_server_ctx.verify_mode = ssl.CERT_NONE

        self.ssl_client_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        self.ssl_client_ctx.load_cert_chain(str(cert_path), str(key_path))
        self.ssl_client_ctx.check_hostname = False
        self.ssl_client_ctx.verify_mode = ssl.CERT_NONE

    async def start(self) -> int:
        self._running = True
        loop = asyncio.get_running_loop()

        def proto_factory():
            p = _TcpTlsProto()
            asyncio.create_task(self._handle_incoming_tcp(p))
            return p

        self.tcp_server = await loop.create_server(
            proto_factory, "0.0.0.0", self.port, reuse_address=True
        )
        sock = self.tcp_server.sockets[0]
        self.port = sock.getsockname()[1]

        # UDP discovery socket
        try:
            t, _ = await loop.create_datagram_endpoint(
                lambda: UdpDiscoveryProtocol(self._handle_udp_datagram),
                local_addr=("0.0.0.0", self.port),
                allow_broadcast=True,
            )
            self.udp_transport = t
        except OSError:
            self.udp_transport = None

        self._start_mdns()
        self.sync_relays()
        self._tasks.append(asyncio.create_task(self._discovery_loop()))
        self._tasks.append(asyncio.create_task(self._watchdog_loop()))
        return self.port

    async def stop(self) -> None:
        self._running = False
        for t in self._tasks:
            t.cancel()
        self._tasks.clear()
        for sock in tuple(self._bt_pending_sockets.values()):
            try:
                sock.close()
            except OSError:
                pass
        self._bt_pending_sockets.clear()
        for t in tuple(self._bt_tasks):
            t.cancel()
        if self._bt_tasks:
            await asyncio.gather(*self._bt_tasks, return_exceptions=True)
        self._bt_tasks.clear()
        for rc in self.relay_clients.values():
            await rc.stop()
        self.relay_clients.clear()
        for per_dev in list(self.links.values()):
            for link in list(per_dev.values()):
                await link.close()
        self.links.clear()
        if self.udp_transport:
            self.udp_transport.close()
        if self.tcp_server:
            self.tcp_server.close()
            try:
                await asyncio.wait_for(self.tcp_server.wait_closed(), timeout=2.0)
            except asyncio.TimeoutError:
                pass
        for p in self.mdns_procs:
            try:
                p.terminate()
            except OSError:
                pass
        self.mdns_procs.clear()

    def _start_mdns(self) -> None:
        for svc_type in (MDNS_PEAR_TYPE, MDNS_KDE_TYPE):
            try:
                p = subprocess.Popen(
                    [
                        "avahi-publish-service",
                        self.device_name,
                        svc_type,
                        str(self.port),
                        f"id={self.device_id}",
                        "type=desktop",
                        f"protocol={8}",
                    ],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                self.mdns_procs.append(p)
            except OSError:
                pass

    def broadcast_identity(self) -> None:
        if not self.udp_transport:
            return
        pkt = encode_packet(make_identity_packet(self.device_id, self.device_name, self.port))
        targets = {"255.255.255.255"}
        for ip in local_ipv4_addresses():
            parts = ip.split(".")
            if len(parts) == 4:
                targets.add(f"{parts[0]}.{parts[1]}.{parts[2]}.255")
        for target in targets:
            try:
                self.udp_transport.sendto(pkt, (target, DEFAULT_PORT))
            except OSError:
                pass

    async def _discovery_loop(self) -> None:
        while self._running:
            self.broadcast_identity()
            await asyncio.sleep(8.0)

    async def _watchdog_loop(self) -> None:
        """Continuously keeps paired devices connected across LAN, Mesh, Relay, and Bluetooth."""
        while self._running:
            cfg = self.get_settings()
            self.sync_relays()
            need_bt_scan = False
            for dev in self.registry.paired_devices():
                if self.best_transport(dev.device_id) in ("lan", "mesh"):
                    continue
                if cfg.get("mesh_enabled", True):
                    for mip in dev.mesh_ips:
                        if self._running:
                            asyncio.create_task(self.connect_direct(mip, dev.lan_port or DEFAULT_PORT, "mesh"))
                if dev.lan_ip:
                    asyncio.create_task(self.connect_direct(dev.lan_ip, dev.lan_port or DEFAULT_PORT, "lan"))
                if cfg.get("bluetooth_fallback", True) and self.best_transport(dev.device_id) is None:
                    if dev.bt_mac:
                        self._probe_bluetooth(dev.bt_mac)
                    else:
                        need_bt_scan = True
            # Phones can't report their own Bluetooth address, so look for the PearConnect
            # service on every Bluetooth-paired device that isn't already linked.
            if need_bt_scan or (cfg.get("bluetooth_fallback", True) and not self.registry.paired_devices()):
                linked = {
                    s.peer_ip for per in self.links.values()
                    for t, s in per.items() if t == "bluetooth" and s.alive
                }
                for mac in await asyncio.to_thread(bonded_bluetooth_macs, True):
                    if mac not in linked:
                        self._probe_bluetooth(mac)
            await asyncio.sleep(10.0)

    def _probe_bluetooth(self, mac: str) -> None:
        mac = mac.strip().upper()
        now = time.monotonic()
        if not mac or now < self._bt_retry_after.get(mac, 0.0):
            return
        if f"bluetooth:{mac}" in self._connecting:
            return
        self._bt_retry_after[mac] = now + 20.0
        task = asyncio.create_task(self.connect_bluetooth(mac))
        self._bt_tasks.add(task)
        task.add_done_callback(self._bt_tasks.discard)

    async def connect_bluetooth(self, mac: str) -> bool:
        """Connect to a nearby PearConnect phone over RFCOMM + TLS (works without any shared network)."""
        mac = mac.strip().upper()
        key = f"bluetooth:{mac}"
        if not self._running or not mac or key in self._connecting:
            return False
        self._connecting.add(key)
        proto = _TcpTlsProto()
        try:
            channel = await asyncio.to_thread(discover_spp_channel, mac)
            if channel is None or not self._running:
                # Not running PearConnect (or out of range): back off longer.
                self._bt_retry_after[mac] = time.monotonic() + 30.0
                return False
            sock = create_rfcomm_socket()
            self._bt_pending_sockets[mac] = sock
            try:
                await asyncio.to_thread(connect_rfcomm_socket, sock, mac, channel)
                if not self._running:
                    sock.close()
                    return False
                loop = asyncio.get_running_loop()
                transport, _ = await asyncio.wait_for(
                    loop.create_connection(lambda: proto, sock=sock), timeout=5.0
                )
            except BaseException:
                sock.close()
                raise
            finally:
                self._bt_pending_sockets.pop(mac, None)

            # Match the LAN client: exchange identity in clear, then pin TLS identity.
            await proto.write_bytes(encode_packet(
                make_identity_packet(self.device_id, self.device_name, self.port)
            ))
            raw_ident = await proto.readline(timeout=8.0)
            peer_pkt = decode_packet(raw_ident) if raw_ident else None
            if not peer_pkt or peer_pkt.get("type") != PKT_IDENTITY:
                transport.close()
                return False
            tls_transport = await start_tls_keeping_buffer(
                loop, transport, proto, self.ssl_server_ctx, True, timeout=10.0)
            proto.transport = tls_transport
            self._bt_retry_after[mac] = time.monotonic() + 5.0
            await self._run_session(proto, peer_pkt, mac, "bluetooth")
            return True
        except Exception as e:
            print(f"Bluetooth link to {mac} failed: {e!r}", flush=True)
            return False
        finally:
            self._connecting.discard(key)
            if proto.transport and not proto.transport.is_closing():
                proto.transport.close()

    def sync_relays(self) -> None:
        cfg = self.get_settings()
        if not cfg.get("relay_enabled", True):
            return
        default_relay = (cfg.get("relay_url") or "").strip()
        for dev in self.registry.paired_devices():
            url = (dev.relay_url or default_relay).strip()
            if not url or not dev.relay_room or not dev.relay_secret:
                continue
            key = f"{url}|{dev.relay_room}"
            if key in self.relay_clients:
                continue

            async def on_pkt(pkt: dict[str, Any], sender_id: str) -> None:
                await self.on_packet(sender_id, pkt, "relay")

            async def on_pres(sender_id: str, online: bool) -> None:
                rec = self.registry.get(sender_id)
                if not rec:
                    return
                if online:
                    rc = self.relay_clients.get(key)
                    if rc:
                        sess = LinkSession(
                            sender_id,
                            "relay",
                            lambda p, r=rc, sid=sender_id: r.send_packet(sid, p),
                            lambda: asyncio.sleep(0),
                        )
                        await self._register_link(rec, sess)
                else:
                    await self._remove_link(sender_id, "relay")

            rc = RelayClient(url, self.device_id, dev.relay_room, dev.relay_secret, on_pkt, on_pres)
            self.relay_clients[key] = rc
            rc.start()

    async def _handle_udp_datagram(self, data: bytes, addr: tuple[str, int]) -> None:
        pkt = decode_packet(data)
        if not pkt or pkt.get("type") != PKT_IDENTITY:
            return
        body = pkt.get("body", {})
        did = body.get("deviceId", "")
        if not did or did == self.device_id:
            return
        tcp_port = int(body.get("tcpPort") or DEFAULT_PORT)
        ip = addr[0]
        kind = "mesh" if ip.startswith("100.") else "lan"
        await self.connect_direct(ip, tcp_port, kind)

    async def connect_direct(self, ip: str, port: int, kind: str = "lan") -> bool:
        target_key = f"{ip}:{port}"
        if target_key in self._connecting:
            return False
        self._connecting.add(target_key)
        proto = _TcpTlsProto()
        try:
            loop = asyncio.get_running_loop()
            try:
                transport, _ = await asyncio.wait_for(
                    loop.create_connection(lambda: proto, ip, port), timeout=4.0
                )
            except (OSError, asyncio.TimeoutError):
                return False

            # KDE Connect protocol: TCP connector sends identity, then upgrades to TLS server
            ident = make_identity_packet(self.device_id, self.device_name, self.port)
            await proto.write_bytes(encode_packet(ident))

            raw_ident = await proto.readline(timeout=6.0)
            if not raw_ident:
                transport.close()
                return False
            peer_pkt = decode_packet(raw_ident)
            if not peer_pkt or peer_pkt.get("type") != PKT_IDENTITY:
                transport.close()
                return False

            try:
                tls_transport = await start_tls_keeping_buffer(
                    loop, transport, proto, self.ssl_server_ctx, True, timeout=8.0)
                proto.transport = tls_transport
            except Exception:
                # Some peers act as TLS server on incoming; fall back gracefully
                transport.close()
                return False

            await self._run_session(proto, peer_pkt, ip, kind)
            return True
        finally:
            self._connecting.discard(target_key)
            if proto.transport and not proto.transport.is_closing():
                proto.transport.close()

    async def _handle_incoming_tcp(self, proto: _TcpTlsProto) -> None:
        raw_ident = await proto.readline(timeout=8.0)
        if not raw_ident or not proto.transport:
            if proto.transport:
                proto.transport.close()
            return
        peer_pkt = decode_packet(raw_ident)
        if not peer_pkt or peer_pkt.get("type") != PKT_IDENTITY:
            proto.transport.close()
            return

        # Reply with our identity then upgrade as TLS Client (matching KDE Connect acceptor)
        ident = make_identity_packet(self.device_id, self.device_name, self.port)
        try:
            await proto.write_bytes(encode_packet(ident))
            loop = asyncio.get_running_loop()
            tls_transport = await start_tls_keeping_buffer(
                loop, proto.transport, proto, self.ssl_client_ctx, False, timeout=8.0)
            proto.transport = tls_transport
        except Exception:
            if proto.transport:
                proto.transport.close()
            return

        peer_info = proto.transport.get_extra_info("peername")
        ip = peer_info[0] if peer_info else ""
        kind = "mesh" if ip.startswith("100.") else "lan"
        await self._run_session(proto, peer_pkt, ip, kind)

    async def _run_session(self, proto: _TcpTlsProto, peer_pkt: dict[str, Any],
                           peer_ip: str, kind: str) -> None:
        body = peer_pkt.get("body", {})
        did = str(body.get("deviceId", ""))
        if not did or did == self.device_id:
            if proto.transport:
                proto.transport.close()
            return

        der = proto.peer_der_cert()
        fp = cert_fingerprint_from_der(der) if der else ""

        rec = self.registry.get(did) or DeviceRecord(device_id=did, name=body.get("deviceName", did))
        if rec.paired and rec.cert_fingerprint and fp and fp != rec.cert_fingerprint:
            # Reject mismatched TLS cert for already-paired device
            if proto.transport:
                proto.transport.close()
            return
        rec.name = body.get("deviceName") or rec.name
        rec.device_type = body.get("deviceType") or rec.device_type
        rec.capabilities_in = list(body.get("incomingCapabilities") or rec.capabilities_in)
        rec.capabilities_out = list(body.get("outgoingCapabilities") or rec.capabilities_out)
        rec.pear_connect = bool(body.get("pearConnect") or any(
            c.startswith("pearconnect.") for c in rec.capabilities_in + rec.capabilities_out
        ))
        if kind == "lan" and peer_ip and not peer_ip.startswith("127."):
            rec.lan_ip = peer_ip
            rec.lan_port = int(body.get("tcpPort") or rec.lan_port or DEFAULT_PORT)
        elif kind == "usb" and rec.lan_ip.startswith("127."):
            rec.lan_ip = ""
        elif kind == "mesh" and peer_ip and peer_ip not in rec.mesh_ips:
            rec.mesh_ips.append(peer_ip)
        elif kind == "bluetooth" and peer_ip:
            rec.bt_mac = peer_ip.upper()
        if fp and not rec.cert_fingerprint:
            rec.cert_fingerprint = fp
        rec.last_seen = time.time()
        rec.last_transport = kind
        self.registry.upsert(rec)

        async def send_pkt(pkt: dict[str, Any]) -> bool:
            await proto.write_bytes(encode_packet(pkt))
            return True

        async def close_sess() -> None:
            if proto.transport and not proto.transport.is_closing():
                proto.transport.close()

        sess = LinkSession(did, kind, send_pkt, close_sess, peer_ip=peer_ip)
        await self._register_link(rec, sess)
        try:
            # Send PearConnect enrichment + mesh metadata
            mesh = mesh_network_info()
            cfg = self.get_settings()
            await sess.send(build_packet(PKT_PEAR_IDENTITY, {
                "deviceId": self.device_id,
                "deviceName": self.device_name,
                "deviceType": "desktop",
                "os": "pearOS",
                "pearIdHash": pear_id_hash(),
                "certFingerprint": cert_fingerprint_from_pem(self.cert_path),
                "btMac": local_bluetooth_mac(),
                "meshIps": mesh["mesh_ips"],
            }))
            if rec.paired:
                await sess.send(build_packet(PKT_PEAR_MESH, {
                    "meshIps": mesh["mesh_ips"],
                    "tailscaleDns": mesh["tailscale_dns"],
                    "wireguardPubkey": mesh["wireguard_pubkey"],
                    "relayUrl": rec.relay_url or cfg.get("relay_url", ""),
                    "relayRoom": rec.relay_room,
                    "relaySecret": rec.relay_secret,
                    "btMac": local_bluetooth_mac(),
                }))

            while self._running and sess.alive:
                line = await proto.readline(timeout=90.0)
                if line is None:
                    break
                pkt = decode_packet(line)
                if pkt:
                    try:
                        await self.on_packet(did, pkt, kind)
                    except Exception as e:  # never let one bad packet drop the link
                        print(f"PearConnect: packet {pkt.get('type')!r} from {did} failed: {e!r}",
                              flush=True)
        finally:
            await self._remove_link(did, kind, sess)
            await sess.close()

    async def _register_link(self, rec: DeviceRecord, sess: LinkSession) -> None:
        per = self.links.setdefault(rec.device_id, {})
        old = per.get(sess.transport_name)
        if old and old is not sess:
            await old.close()
        per[sess.transport_name] = sess
        rec.last_seen = time.time()
        rec.last_transport = self.best_transport(rec.device_id) or sess.transport_name
        self.registry.upsert(rec)
        await self.on_presence(rec, sess.transport_name, True)

    async def _remove_link(self, device_id: str, transport_name: str,
                           expected: LinkSession | None = None) -> None:
        per = self.links.get(device_id, {})
        cur = per.get(transport_name)
        if expected and cur is not expected:
            return
        if transport_name in per:
            per.pop(transport_name, None)
            rec = self.registry.get(device_id)
            if rec:
                rec.last_transport = self.best_transport(device_id) or ""
                self.registry.save()
                await self.on_presence(rec, transport_name, False)

    def active_transports(self, device_id: str) -> list[str]:
        per = self.links.get(device_id, {})
        return sorted(
            [t for t, s in per.items() if s.alive],
            key=lambda x: self.PRIORITY.get(x, 99),
        )

    def best_transport(self, device_id: str) -> str | None:
        ts = self.active_transports(device_id)
        return ts[0] if ts else None

    def get_peer_ip(self, device_id: str) -> str:
        per = self.links.get(device_id, {})
        for t in ("lan", "mesh"):
            s = per.get(t)
            if s and s.alive and s.peer_ip:
                return s.peer_ip
        rec = self.registry.get(device_id)
        return rec.lan_ip if rec else ""

    async def send_packet(self, device_id: str, pkt: dict[str, Any]) -> bool:
        per = self.links.get(device_id, {})
        for t in self.active_transports(device_id):
            sess = per.get(t)
            if sess and await sess.send(pkt):
                return True
        return False
