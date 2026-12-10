"""PearConnect background daemon (`pearconnectd`).

Coordinates protocol, multi-transport networking (LAN / Mesh / Relay / BT),
Continuity Camera & Mic, Wi-Fi & Bluetooth sync, PearDrop & Folder FileSync,
Device Health telemetry, Notifications mirroring, and SMS Sync.
Exposes a local JSON-RPC UNIX socket for PearConnect UI, CLI, Pear Island,
and PearControlCentre.
"""

from __future__ import annotations

import asyncio
import base64
import ipaddress
import json
import os
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

from . import APP_ID, DBUS_IFACE, DBUS_NAME, DBUS_PATH, DEFAULT_PORT, STREAM_PORT
from .desktop_notify import DesktopNotifier
from .filesync import FolderSyncManager, PearDropManager
from .media_continuity import (
    CameraRecorder,
    PhoneAudioPlayer,
    StreamReceiverServer,
    VirtualCameraBridge,
    VirtualMicBridge,
    handle_packet_media,
    v4l2_available,
)
from .network_bluetooth import (
    ProximityMonitor,
    active_wifi_status,
    bluetooth_adapter_status,
    connect_wifi,
    list_bluetooth_devices,
    list_saved_wifi_profiles,
    block_bt_media_audio,
    pair_and_connect_bluetooth,
    provision_wifi_network,
)
from .protocol import (
    DEFAULT_MEDIA_PREFS,
    PHONE_ACTIONS,
    PHONE_TOGGLES,
    DeviceRecord,
    DeviceRegistry,
    PKT_BATTERY,
    PKT_CLIPBOARD,
    PKT_CLIPBOARD_CONNECT,
    PKT_CONNECTIVITY,
    PKT_FINDMYPHONE,
    PKT_LOCK,
    PKT_NOTIFICATION,
    PKT_NOTIFICATION_REPLY,
    PKT_PEAR_NOTIFICATION_OPEN,
    PKT_PAIR,
    PKT_PEAR_AIRDROP_OFFER,
    PKT_PEAR_AIRDROP_RESP,
    PKT_PEAR_BT_HANDOFF,
    PKT_PEAR_CAMERA_CTRL,
    PKT_PEAR_CAMERA_FRAME,
    PKT_PEAR_MEDIA_CONFIG,
    PKT_PEAR_PHONE_AUDIO,
    PKT_PEAR_PHONE_AUDIO_CTRL,
    PKT_PEAR_PHONE_CAPS,
    PKT_PEAR_PHONE_TOGGLE,
    PKT_PEAR_FILESYNC_DEL,
    PKT_PEAR_FILESYNC_GET,
    PKT_PEAR_FILESYNC_MANIFEST,
    PKT_PEAR_FILESYNC_PUT,
    PKT_PEAR_HEALTH,
    PKT_PEAR_HEALTH_REQ,
    PKT_PEAR_IDENTITY,
    PKT_PEAR_MESH,
    PKT_PEAR_MIC_AUDIO,
    PKT_PEAR_MIC_CTRL,
    PKT_PEAR_NOTIF_DISMISS,
    PKT_PEAR_SMS_SYNC,
    PKT_PEAR_CALLLOG,
    PKT_PEAR_CALLLOG_REQ,
    PKT_PEAR_WIFI_HOTSPOT,
    PKT_PEAR_WIFI_SYNC,
    PKT_PING,
    PKT_SHARE,
    PKT_SMS_MESSAGES,
    PKT_SMS_REQUEST,
    PKT_SMS_REQUEST_CONVERSATIONS,
    PKT_SMS_REQUEST_CONVERSATION,
    PKT_TELEPHONY,
    build_packet,
    cert_fingerprint_from_pem,
    ensure_tls_certs,
    get_or_create_device_id,
    load_settings,
    pairing_verification_code,
    pear_id_hash,
    save_settings,
)
from .telemetry import (
    NotificationStore,
    SmsStore,
    CallLogStore,
    collect_local_health,
    normalize_health_payload,
    set_system_clipboard,
)
from .transports import (
    TransportManager,
    adb_app_installed,
    adb_app_running,
    adb_devices,
    adb_executable,
    adb_launch_app,
    adb_forward_phone,
    adb_remove_phone_tunnels,
    adb_set_sensor_privacy,
    local_bluetooth_mac,
    local_ipv4_addresses,
    mesh_network_info,
)


MAX_PAIRED_DEVICES = 3
PAIR_LIMIT_MSG = ("PearConnect supports up to 3 paired devices. "
                  "Unpair one before pairing another.")


def default_socket_path() -> Path:
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime and Path(runtime).is_dir():
        return Path(runtime) / "pearconnect.sock"
    return Path(f"/tmp/pearconnect-{os.getuid()}.sock")


class PearConnectDaemon:
    """Central Continuity daemon."""

    def __init__(
        self,
        port: int = DEFAULT_PORT,
        stream_port: int = STREAM_PORT,
        socket_path: Path | None = None,
        registry: DeviceRegistry | None = None,
    ):
        self.settings = load_settings()
        self.device_id = get_or_create_device_id()
        self.device_name = self.settings["device_name"]
        self.cert_path, self.key_path = ensure_tls_certs(self.device_id)
        self.local_fp = cert_fingerprint_from_pem(self.cert_path)
        self.registry = registry or DeviceRegistry()
        self.socket_path = socket_path or default_socket_path()

        self.health: dict[str, dict[str, Any]] = {}
        self.notifications = NotificationStore()
        self.notifier = DesktopNotifier(self._on_popup_event)
        self._thread_requested: dict[str, float] = {}
        self._hotspot_tasks: dict[str, asyncio.Task] = {}
        self.sms = SmsStore()
        self.calllog = CallLogStore()
        self.pending_pair_in: set[str] = set()
        self.pending_pair_out: set[str] = set()
        self._subscribers: set[asyncio.StreamWriter] = set()
        self._ipc_server: asyncio.AbstractServer | None = None
        self._bg_tasks: list[asyncio.Task] = []
        self._usb_forwards: dict[str, int] = {}
        self._usb_tasks: dict[str, asyncio.Task] = {}
        # Auto-USB: serial -> {model, installed, checked_at, running, launched_at}
        self._usb_attached: dict[str, dict[str, Any]] = {}
        self._usb_serial_dev: dict[str, str] = {}  # serial -> device_id learned on USB connect
        self._dbus_conn = None
        self._dbus_owner_id: int = 0
        self._dbus_loop = None
        self._loop: asyncio.AbstractEventLoop | None = None

        self.transports = TransportManager(
            device_id=self.device_id,
            device_name=self.device_name,
            cert_path=self.cert_path,
            key_path=self.key_path,
            registry=self.registry,
            settings_getter=lambda: self.settings,
            on_packet=self._on_packet,
            on_presence=self._on_presence,
            port=port,
        )

        self.camera = VirtualCameraBridge(on_preview=self._on_camera_preview)
        self.recorder = CameraRecorder()
        self.mic = VirtualMicBridge(on_level=self._on_mic_level)
        self.phone_audio = PhoneAudioPlayer()
        self.stream_server = StreamReceiverServer(
            self.camera,
            self.mic,
            ssl_context=self.transports.ssl_server_ctx,
            authorize_client=self._authorize_media_stream,
            port=stream_port,
            phone_audio=self.phone_audio,
        )

        self.peardrop = PearDropManager(
            send_pkt_fn=self.transports.send_packet,
            get_peer_ip_fn=self.transports.get_peer_ip,
            get_best_transport_fn=self.transports.best_transport,
            settings_getter=lambda: self.settings,
            on_update=lambda rec: self._emit_sync("transfer_updated", rec.to_dict()),
        )
        self.filesync = FolderSyncManager(
            send_pkt_fn=self.transports.send_packet,
            settings_getter=lambda: self.settings,
            on_sync_event=lambda ev: self._emit_sync("filesync_updated", ev),
        )
        self.proximity = ProximityMonitor(
            on_proximity=lambda d: self._emit_sync("bluetooth_proximity", d)
        )

    async def start(self) -> None:
        self._loop = asyncio.get_running_loop()
        await self.transports.start()
        await self.stream_server.start()
        self.proximity.start()
        self._bt_audio_task = asyncio.create_task(self._bt_audio_guard_loop())
        await self._start_ipc_server()
        self._register_dbus()
        self.notifier.start(self._loop)
        self._bg_tasks.append(asyncio.create_task(self._periodic_sync_loop()))
        self._bg_tasks.append(asyncio.create_task(self._apply_device_listing()))
        self._bg_tasks.append(asyncio.create_task(self._usb_watch_loop()))

    async def stop(self) -> None:
        for t in self._bg_tasks:
            t.cancel()
        self._bg_tasks.clear()
        usb_tasks = list(self._usb_tasks.values())
        for task in usb_tasks:
            task.cancel()
        for serial, port in tuple(self._usb_forwards.items()):
            await asyncio.to_thread(adb_remove_phone_tunnels, serial, port)
        self._usb_forwards.clear()
        await self.proximity.stop()
        if getattr(self, "_bt_audio_task", None):
            self._bt_audio_task.cancel()
        for t in self._hotspot_tasks.values():
            t.cancel()
        self._hotspot_tasks.clear()
        self.recorder.stop()
        self.camera.shutdown()
        self.mic.stop()
        self.phone_audio.stop()
        await asyncio.to_thread(self.mic.remove_virtual_source)
        await self.stream_server.stop()
        await self.transports.stop()
        if usb_tasks:
            try:
                await asyncio.wait_for(asyncio.gather(*usb_tasks, return_exceptions=True), timeout=2.0)
            except asyncio.TimeoutError:
                pass
        self._usb_tasks.clear()
        if self._ipc_server:
            self._ipc_server.close()
            try:  # Python 3.12+ waits for every open client (e.g. the GUI) here
                await asyncio.wait_for(self._ipc_server.wait_closed(), timeout=2.0)
            except asyncio.TimeoutError:
                pass
        if self.socket_path.exists():
            try:
                self.socket_path.unlink()
            except OSError:
                pass
        for w in list(self._subscribers):
            try:
                w.close()
            except OSError:
                pass
        self._subscribers.clear()
        if self._dbus_loop:
            try:
                self._dbus_loop.quit()
            except Exception:
                pass

    def _register_dbus(self) -> None:
        xml = f"""
        <node>
          <interface name='{DBUS_IFACE}'>
            <method name='GetState'>
              <arg type='s' name='json' direction='out'/>
            </method>
            <method name='Refresh'/>
            <method name='SendFile'>
              <arg type='s' name='device_id' direction='in'/>
              <arg type='s' name='path' direction='in'/>
              <arg type='b' name='ok' direction='out'/>
            </method>
            <method name='AcceptTransfer'>
              <arg type='s' name='transfer_id' direction='in'/>
              <arg type='b' name='ok' direction='out'/>
            </method>
            <method name='DeclineTransfer'>
              <arg type='s' name='transfer_id' direction='in'/>
              <arg type='b' name='ok' direction='out'/>
            </method>
            <method name='OpenApp'>
              <arg type='s' name='tab' direction='in'/>
            </method>
            <signal name='StateChanged'>
              <arg type='s' name='event_json'/>
            </signal>
          </interface>
        </node>
        """

        def _sync(coro):
            if not self._loop:
                return None
            fut = asyncio.run_coroutine_threadsafe(coro, self._loop)
            try:
                return fut.result(timeout=8)
            except Exception:
                return None

        def worker() -> None:
            try:
                import gi
                gi.require_version("Gio", "2.0")
                from gi.repository import Gio, GLib

                node = Gio.DBusNodeInfo.new_for_xml(xml)
                iface_info = node.interfaces[0]

                def on_call(_conn, _sender, _path, _iface, method, params, inv):
                    args = params.unpack() if params else ()
                    if method == "GetState":
                        st = _sync(self.dispatch_rpc("status", {})) or {}
                        devs = _sync(self.dispatch_rpc("list_devices", {})) or []
                        trs = _sync(self.dispatch_rpc("list_transfers", {})) or []
                        inv.return_value(GLib.Variant("(s)", (json.dumps({
                            "status": st, "devices": devs, "transfers": trs
                        }),)))
                    elif method == "Refresh":
                        _sync(self.dispatch_rpc("refresh", {}))
                        inv.return_value(None)
                    elif method == "SendFile":
                        res = _sync(self.dispatch_rpc("send_file", {"device_id": args[0], "path": args[1]})) or {}
                        inv.return_value(GLib.Variant("(b)", (bool(res.get("ok")),)))
                    elif method == "AcceptTransfer":
                        res = _sync(self.dispatch_rpc("accept_transfer", {"transfer_id": args[0]})) or {}
                        inv.return_value(GLib.Variant("(b)", (bool(res.get("ok")),)))
                    elif method == "DeclineTransfer":
                        res = _sync(self.dispatch_rpc("decline_transfer", {"transfer_id": args[0]})) or {}
                        inv.return_value(GLib.Variant("(b)", (bool(res.get("ok")),)))
                    elif method == "OpenApp":
                        tab = args[0] if args else "overview"
                        exe = os.path.expanduser("~/.local/bin/pearconnect")
                        cmd = [exe if os.path.exists(exe) else sys.executable, f"--tab={tab}"]
                        if cmd[0] == sys.executable:
                            cmd = [sys.executable, "-m", "pearconnect", f"--tab={tab}"]
                        try:
                            subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                             start_new_session=True)
                        except OSError:
                            pass
                        inv.return_value(None)

                bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
                bus.register_object(DBUS_PATH, iface_info, on_call, None, None)
                self._dbus_conn = bus
                self._dbus_owner_id = Gio.bus_own_name_on_connection(
                    bus, DBUS_NAME, Gio.BusNameOwnerFlags.NONE, None, None
                )
                self._dbus_loop = GLib.MainLoop()
                self._dbus_loop.run()
            except Exception:
                pass

        threading.Thread(target=worker, daemon=True).start()

    def _emit_sync(self, event: str, data: dict[str, Any]) -> None:
        try:
            loop = asyncio.get_running_loop()
            loop.create_task(self._broadcast_event(event, data))
        except RuntimeError:
            pass

    async def _request_calllog(self, device_id: str, full: bool = False) -> bool:
        """Ask the phone for calls newer than the newest one stored (all of them when full)."""
        since = 0 if full else max(0, self.calllog.latest(device_id) - 60_000)
        return await self.transports.send_packet(device_id, build_packet(PKT_PEAR_CALLLOG_REQ, {"since": since}))

    async def _broadcast_event(self, event: str, data: dict[str, Any]) -> None:
        payload = (json.dumps({"event": event, "data": data}, separators=(",", ":")) + "\n").encode("utf-8")
        dead: list[asyncio.StreamWriter] = []
        for w in list(self._subscribers):
            try:
                w.write(payload)
                await w.drain()
            except OSError:
                dead.append(w)
        for w in dead:
            self._subscribers.discard(w)
        if self._dbus_conn:
            try:
                from gi.repository import GLib
                self._dbus_conn.emit_signal(
                    None, DBUS_PATH, DBUS_IFACE, "StateChanged",
                    GLib.Variant("(s)", (json.dumps({"event": event, "data": data}, separators=(",", ":")),)),
                )
            except Exception:
                pass

    def _on_camera_preview(self, device_id: str, jpeg: bytes) -> None:
        self.recorder.feed(jpeg)
        if self.camera.frames_received % 15 == 1:
            self._emit_threadsafe("camera_status", self.camera.status())

    def _on_mic_level(self, device_id: str, level: float) -> None:
        if self.mic.packets_received % 8 == 1:
            self._emit_threadsafe("mic_level", {"device_id": device_id, "level": round(level, 3)})

    def _emit_threadsafe(self, event: str, data: dict[str, Any]) -> None:
        loop = self._loop
        if loop and not loop.is_closed():
            loop.call_soon_threadsafe(self._emit_sync, event, data)

    # ------------------------------------------------------------ periodic sync

    async def _periodic_sync_loop(self) -> None:
        while True:
            await asyncio.sleep(30.0)
            for dev in self.registry.paired_devices():
                if self.transports.best_transport(dev.device_id):
                    await self.transports.send_packet(dev.device_id, build_packet(PKT_PEAR_HEALTH_REQ, {}))
                    if self.settings.get("filesync_enabled", True):
                        await self.filesync.push_manifest(dev.device_id)

    # ------------------------------------------------------- incoming transport

    def _authorize_media_stream(self, device_id: str, peer_ip: str) -> bool:
        """Only accept TLS media streams from paired peers at their known IPs."""
        rec = self.registry.get(device_id)
        if not rec or not rec.paired or not peer_ip:
            return False
        try:
            parsed_peer = ipaddress.ip_address(peer_ip.split("%", 1)[0])
            if isinstance(parsed_peer, ipaddress.IPv6Address) and parsed_peer.ipv4_mapped:
                parsed_peer = parsed_peer.ipv4_mapped
            peer_ip = parsed_peer.compressed
        except ValueError:
            return False
        if peer_ip in {"127.0.0.1", "::1"}:
            # ADB reverse makes the phone's media socket arrive over loopback.
            # Require this exact paired ID to have an active USB packet session.
            return bool(
                self._usb_forwards
                and "usb" in self.transports.active_transports(device_id)
            )
        allowed_ips: set[str] = set()
        for address in [rec.lan_ip, *rec.mesh_ips]:
            if not address:
                continue
            try:
                parsed = ipaddress.ip_address(address.split("%", 1)[0])
                if isinstance(parsed, ipaddress.IPv6Address) and parsed.ipv4_mapped:
                    parsed = parsed.ipv4_mapped
                allowed_ips.add(parsed.compressed)
            except ValueError:
                continue
        return peer_ip in allowed_ips

    async def _usb_connect_retry_loop(self, serial: str, port: int) -> None:
        """Keep the USB packet session alive while its authorized ADB device exists."""
        try:
            while self._usb_forwards.get(serial) == port:
                devices = await asyncio.to_thread(adb_devices)
                device = next((d for d in devices if d["serial"] == serial), None)
                if not device or device["state"] != "device":
                    break
                # This may stay active until the phone disconnects. False means the
                # listener was not ready or the link dropped; retry below.
                try:
                    await self.transports.connect_direct("127.0.0.1", port, "usb")
                except Exception:
                    pass
                if self._usb_forwards.get(serial) != port:
                    break
                await asyncio.sleep(2.0)
        except asyncio.CancelledError:
            raise
        finally:
            if self._usb_forwards.get(serial) == port:
                self._usb_forwards.pop(serial, None)
                await asyncio.to_thread(adb_remove_phone_tunnels, serial, port)
            if self._usb_tasks.get(serial) is asyncio.current_task():
                self._usb_tasks.pop(serial, None)

    # ------------------------------------------------------------- auto USB

    async def _usb_watch_loop(self) -> None:
        """Bring up the USB tunnel on its own for attached phones with PearConnect installed."""
        await asyncio.sleep(2.0)
        while True:
            try:
                if await asyncio.to_thread(adb_executable):
                    await self._usb_watch_once()
            except asyncio.CancelledError:
                raise
            except Exception as e:
                print(f"PearConnect: USB watch failed: {e!r}", flush=True)
            await asyncio.sleep(5.0)

    async def _usb_watch_once(self) -> None:
        devices = await asyncio.to_thread(adb_devices)
        ready = {d["serial"]: d for d in devices if d["state"] == "device"}
        for serial in list(self._usb_attached):
            if serial not in ready:
                self._usb_attached.pop(serial, None)
                task = self._usb_tasks.get(serial)
                if task and not task.done():
                    task.cancel()
                print(f"PearConnect: USB device {serial} detached", flush=True)
        now = time.time()
        for serial, dev in ready.items():
            st = self._usb_attached.setdefault(serial, {
                "model": dev.get("model", ""), "installed": None, "checked_at": 0.0,
                "running": None, "launched_at": 0.0})
            if st["installed"] is not True and now - st["checked_at"] >= 30.0:
                st["installed"] = await asyncio.to_thread(adb_app_installed, serial)
                st["checked_at"] = now
            if st["installed"] is not True:
                continue
            running = await asyncio.to_thread(adb_app_running, serial)
            st["running"] = running
            if running is False and now - st["launched_at"] >= 60.0:
                st["launched_at"] = now
                ok = await asyncio.to_thread(adb_launch_app, serial)
                print(f"PearConnect: launched PearConnect on USB phone {serial}: {ok}", flush=True)
            task = self._usb_tasks.get(serial)
            if not task or task.done():
                res = await self.dispatch_rpc("pair_usb", {"serial": serial})
                if not (isinstance(res, dict) and res.get("ok")):
                    print(f"PearConnect: auto USB tunnel for {serial} failed: "
                          f"{(res or {}).get('error') if isinstance(res, dict) else res}", flush=True)
                else:
                    print(f"PearConnect: auto USB tunnel for {serial} on port {res.get('local_port')}",
                          flush=True)

    @staticmethod
    def _norm_model(m: str) -> str:
        return "".join(ch for ch in (m or "").lower() if ch.isalnum())

    def _usb_serials_for(self, rec: DeviceRecord) -> list[str]:
        """Attached adb serials that are (or may be) this phone."""
        attached = list(self._usb_attached)
        mapped = [s for s in attached if self._usb_serial_dev.get(s) == rec.device_id]
        if mapped:
            return mapped
        unmapped = [s for s in attached if s not in self._usb_serial_dev]
        model = self._norm_model(rec.model)
        if model:
            hits = [s for s in unmapped if self._norm_model(self._usb_attached[s].get("model", "")) == model]
            if hits:
                return hits
        paired = self.registry.paired_devices()
        if len(unmapped) == 1 and len(paired) == 1 and paired[0].device_id == rec.device_id:
            return unmapped
        return []

    def _device_status(self, rec: DeviceRecord, online: bool) -> tuple[str, str]:
        if online:
            return "online", ""
        if not rec.paired:
            return "offline", "not paired"
        for serial in self._usb_serials_for(rec):
            st = self._usb_attached.get(serial) or {}
            if st.get("installed") is False:
                continue
            if st.get("running") is False:
                return "offline", "PearConnect not open on phone"
            task = self._usb_tasks.get(serial)
            if task and not task.done():
                return "connecting", ""
        connecting = getattr(self.transports, "_connecting", set())
        targets = {f"{rec.lan_ip}:{rec.lan_port or DEFAULT_PORT}"} if rec.lan_ip else set()
        targets |= {f"{ip}:{rec.lan_port or DEFAULT_PORT}" for ip in rec.mesh_ips}
        if rec.bt_mac:
            targets.add(f"bluetooth:{rec.bt_mac}")
        if targets & set(connecting):
            return "connecting", ""
        return "offline", "phone not reachable"

    # --------------------------------------------------------- crash-safe hooks

    async def _on_presence(self, rec: DeviceRecord, transport_name: str, online: bool) -> None:
        if transport_name == "usb" and online:
            live = [s for s, t in self._usb_tasks.items() if not t.done()]
            unmapped = [s for s in live if s not in self._usb_serial_dev]
            if len(unmapped) == 1:
                self._usb_serial_dev[unmapped[0]] = rec.device_id
            for s in self._usb_serials_for(rec):
                self._usb_serial_dev.setdefault(s, rec.device_id)
                if s in self._usb_attached:
                    self._usb_attached[s]["running"] = True
        try:
            await self._on_presence_impl(rec, transport_name, online)
        except Exception as e:
            print(f"PearConnect: presence handler for {rec.device_id} failed: {e!r}", flush=True)

    async def _on_packet(self, device_id: str, pkt: dict[str, Any], transport_name: str) -> None:
        try:
            await self._on_packet_impl(device_id, pkt, transport_name)
        except asyncio.CancelledError:
            raise
        except Exception as e:
            print(f"PearConnect: packet {pkt.get('type')!r} from {device_id} failed: {e!r}", flush=True)

    def _is_online(self, device_id: str) -> bool:
        return bool(self.transports.active_transports(device_id))

    async def dispatch_rpc(self, method: str, params: dict[str, Any]) -> Any:
        params = params if isinstance(params, dict) else {}
        did = str(params.get("device_id") or "")
        offline = bool(did and self.registry.get(did) and not self._is_online(did))
        try:
            res = await self._dispatch_rpc_impl(method, params)
        except asyncio.CancelledError:
            raise
        except Exception as e:
            print(f"PearConnect: RPC {method} failed: {e!r}", flush=True)
            if offline:
                return {"ok": False, "error": "Phone is offline"}
            return {"ok": False, "error": f"{method} failed: {e}"}
        if offline and isinstance(res, dict) and res.get("ok") is False:
            if res.get("error") and res.get("error") != "Phone is offline":
                res.setdefault("detail", res["error"])
            res["error"] = "Phone is offline"
        return res

    async def _on_presence_impl(self, rec: DeviceRecord, transport_name: str, online: bool) -> None:
        await self._broadcast_event("presence", {
            "device": self._device_view(rec),
            "transport": transport_name,
            "online": online,
        })
        if online and rec.paired:
            # Refresh health + mesh + SMS + FileSync immediately upon connecting
            await self.transports.send_packet(rec.device_id, build_packet(PKT_PEAR_HEALTH_REQ, {}))
            if self.settings.get("sms_sync", True):
                await self.transports.send_packet(rec.device_id, build_packet(PKT_SMS_REQUEST_CONVERSATIONS, {}))
            if self.settings.get("calllog_sync", True):
                await self._request_calllog(rec.device_id)
            if self.settings.get("filesync_enabled", True):
                await self.filesync.push_manifest(rec.device_id)

    async def _on_packet_impl(self, device_id: str, pkt: dict[str, Any], transport_name: str) -> None:
        ptype = pkt.get("type", "")
        body = pkt.get("body", {})
        rec = self.registry.get(device_id)
        if not rec:
            return
        rec.last_seen = time.time()

        if ptype == PKT_PEAR_IDENTITY:
            rec.pear_connect = True
            rec.pear_id_fp = str(body.get("pearIdHash") or rec.pear_id_fp)
            rec.bt_mac = str(body.get("btMac") or rec.bt_mac).upper()
            rec.model = str(body.get("model") or rec.model)
            rec.os_version = str(body.get("os") or rec.os_version)
            if body.get("certFingerprint") and not rec.cert_fingerprint:
                rec.cert_fingerprint = str(body["certFingerprint"])
            for ip in body.get("meshIps") or []:
                if ip and ip not in rec.mesh_ips:
                    rec.mesh_ips.append(ip)
            self.registry.upsert(rec)
            # Auto-pair on same network / same Pear ID
            await self._maybe_auto_pair(rec, transport_name)
            if rec.paired:
                await self.transports.send_packet(device_id, build_packet(
                    PKT_PEAR_MEDIA_CONFIG, self._media_config_body(self._media_prefs(rec))))
            await self._broadcast_event("device_updated", self._device_view(rec))
            return

        if ptype == PKT_PAIR:
            want_pair = bool(body.get("pair"))
            if want_pair and not rec.paired and self._pair_limit_reached(device_id):
                await self._refuse_pairing(rec)
                return
            if want_pair:
                same_pear = bool(rec.pear_id_fp and rec.pear_id_fp == pear_id_hash())
                auto_ok = (
                    (transport_name == "usb")
                    or (transport_name in ("lan", "bluetooth") and self.settings.get("auto_pair_same_network", True))
                    or (same_pear and self.settings.get("auto_pair_pear_id", True))
                    or device_id in self.pending_pair_out
                )
                if auto_ok:
                    self.pending_pair_out.discard(device_id)
                    self.pending_pair_in.discard(device_id)
                    await self._complete_pairing(rec, auto=(device_id not in self.pending_pair_out))
                else:
                    self.pending_pair_in.add(device_id)
                    await self._broadcast_event("pair_request", self._device_view(rec))
            else:
                self.pending_pair_in.discard(device_id)
                self.pending_pair_out.discard(device_id)
                self.registry.unpair(device_id)
                await self._broadcast_event("device_updated", self._device_view(rec))
            return

        # All remaining packets require pairing
        if not rec.paired:
            return

        if ptype == PKT_PEAR_MESH:
            for ip in body.get("meshIps") or []:
                if ip and ip not in rec.mesh_ips:
                    rec.mesh_ips.append(ip)
            rec.wg_pubkey = str(body.get("wireguardPubkey") or rec.wg_pubkey)
            rec.relay_url = str(body.get("relayUrl") or rec.relay_url)
            rec.relay_room = str(body.get("relayRoom") or rec.relay_room)
            rec.relay_secret = str(body.get("relaySecret") or rec.relay_secret)
            if body.get("btMac"):
                rec.bt_mac = str(body["btMac"]).upper()
            self.registry.upsert(rec)
            self.transports.sync_relays()
            await self._broadcast_event("device_updated", self._device_view(rec))
            return

        if ptype in (PKT_BATTERY, PKT_CONNECTIVITY, PKT_PEAR_HEALTH):
            self.health[device_id] = normalize_health_payload(
                device_id, ptype, body, self.health.get(device_id)
            )
            await self._broadcast_event("health_updated", self.health[device_id])
            return

        if ptype == PKT_PEAR_HEALTH_REQ:
            await self.transports.send_packet(
                device_id, build_packet(PKT_PEAR_HEALTH, collect_local_health())
            )
            return

        if ptype in (PKT_PEAR_CAMERA_FRAME, PKT_PEAR_MIC_AUDIO, PKT_PEAR_PHONE_AUDIO):
            handle_packet_media(
                self.camera,
                self.mic,
                device_id,
                ptype,
                body,
                enqueue_frame=self.stream_server.queue_frame,
            )
            return

        if ptype == PKT_PEAR_CAMERA_CTRL:
            action = body.get("action")
            if action == "stopped":
                self.camera.stop()
            elif action == "started":
                self.camera.active_device = device_id
            await self._broadcast_event("camera_status", self.camera.status())
            return

        if ptype == PKT_PEAR_MIC_CTRL:
            action = body.get("action")
            if action == "stopped":
                self.mic.stop()
            elif action == "started":
                self.mic.active_device = device_id
            await self._broadcast_event("mic_status", self.mic.status())
            return

        if ptype == PKT_PEAR_PHONE_AUDIO_CTRL:
            action = body.get("action")
            if action in ("stopped", "error"):
                self.phone_audio.stop()
            elif action == "started":
                if not self.phone_audio.active_device:
                    self.phone_audio.start(device_id, int(body.get("rate") or 48000),
                                           int(body.get("channels") or 2))
            await self._broadcast_event("phone_audio_status", {
                **self.phone_audio.status(), "device_id": device_id,
                "action": action, "error": str(body.get("error") or ""),
            })
            return

        if ptype == PKT_PEAR_PHONE_CAPS:
            rec.phone_caps = {
                "accessibility": bool(body.get("accessibility")),
                "toggles": [str(t) for t in body.get("toggles") or []],
                "actions": [str(a) for a in body.get("actions") or []],
                "phone_audio": bool(body.get("phone_audio")),
                "updated_at": time.time(),
            }
            self.registry.upsert(rec)
            await self._broadcast_event("phone_capabilities", {
                "device_id": device_id, **rec.phone_caps,
            })
            await self._broadcast_event("device_updated", self._device_view(rec))
            return

        if ptype == PKT_PEAR_PHONE_TOGGLE:
            key = str(body.get("toggle") or body.get("action") or "")
            reply = {
                "device_id": device_id,
                "toggle": str(body.get("toggle") or ""),
                "action": str(body.get("action") or ""),
                "ok": bool(body.get("ok")),
                "error": str(body.get("error") or ""),
            }
            if "state" in body and body.get("state") is not None:
                reply["state"] = bool(body.get("state"))
                if body.get("toggle"):
                    rec.phone_state = {**rec.phone_state, key: reply["state"]}
                    self.registry.upsert(rec)
            await self._broadcast_event("phone_toggle_result", reply)
            await self._broadcast_event("device_updated", self._device_view(rec))
            return

        if ptype == PKT_PEAR_WIFI_SYNC and self.settings.get("auto_wifi_sync", True):
            nets = body.get("networks") or []
            synced = []
            for n in nets:
                ssid = str(n.get("ssid") or "")
                psk = str(n.get("psk") or "")
                sec = str(n.get("security") or "wpa-psk")
                if ssid:
                    ok, msg = await asyncio.to_thread(provision_wifi_network, ssid, psk, sec, True)
                    synced.append({"ssid": ssid, "ok": ok, "msg": msg})
            await self._broadcast_event("wifi_synced", {"device_id": device_id, "results": synced})
            return

        if ptype == PKT_PEAR_MEDIA_CONFIG:  # the phone changed its Media switches
            mrec = self.registry.get(device_id)
            if mrec:
                prefs = self._media_prefs(mrec)
                for key, default in DEFAULT_MEDIA_PREFS.items():
                    if key in body and key != "always_listed":
                        val = body[key]
                        prefs[key] = (bool(val) if isinstance(default, bool)
                                      else int(val) if isinstance(default, int) else str(val))
                mrec.media_prefs = prefs
                self.registry.upsert(mrec)
                if not prefs["phone_audio"] and self.phone_audio.active_device == device_id:
                    self.phone_audio.stop()
                    await self._broadcast_event("phone_audio_status", {
                        **self.phone_audio.status(), "device_id": device_id, "action": "stopped"})
                await self._enforce_bt_audio()
                await self._broadcast_event("device_updated", self._device_view(mrec))
            return

        if ptype == PKT_PEAR_WIFI_HOTSPOT:
            await self._on_hotspot_report(rec, body)
            return

        if ptype == PKT_PEAR_BT_HANDOFF:
            mac = str(body.get("mac") or "").upper()
            if mac:
                rec.bt_mac = mac
                self.registry.upsert(rec)
                if self.settings.get("auto_bluetooth_pair", True) and body.get("pairNow"):
                    ok, msg = await asyncio.to_thread(pair_and_connect_bluetooth, mac)
                    await self._broadcast_event("bluetooth_paired", {"device_id": device_id, "mac": mac, "ok": ok, "msg": msg})
                elif self.settings.get("bluetooth_proximity_popups", True):
                    await self._broadcast_event("bluetooth_proximity", {"device_id": device_id, "name": rec.name, "mac": mac})
            return

        if ptype in (PKT_SHARE, PKT_PEAR_AIRDROP_OFFER):
            if body.get("text") and self.settings.get("clipboard_sync", True):
                set_system_clipboard(str(body["text"]))
                return
            await self.peardrop.handle_offer_or_share(
                device_id, rec.name, pkt, trusted_auto=bool(rec.trusted_auto or rec.pear_connect)
            )
            return

        if ptype == "pearconnect.airdrop.chunk":
            self.peardrop.handle_relay_chunk(device_id, body)
            return

        if ptype == PKT_PEAR_AIRDROP_RESP:
            tid = str(body.get("transferId", ""))
            if tid in self.peardrop.transfers and not body.get("accepted"):
                self.peardrop.transfers[tid].status = "declined"
                await self._broadcast_event("transfer_updated", self.peardrop.transfers[tid].to_dict())
            return

        if ptype == PKT_PEAR_FILESYNC_MANIFEST:
            await self.filesync.handle_remote_manifest(device_id, rec.name, body.get("files") or {})
            return

        if ptype == PKT_PEAR_FILESYNC_GET:
            await self.filesync.send_file_entry(device_id, str(body.get("path", "")))
            return

        if ptype == PKT_PEAR_FILESYNC_PUT:
            await self.filesync.handle_file_put(device_id, body)
            return

        if ptype == PKT_PEAR_FILESYNC_DEL:
            await self.filesync.handle_file_delete(device_id, str(body.get("path", "")))
            return

        if ptype == PKT_NOTIFICATION:
            ev = self.notifications.ingest(device_id, rec.name, body, show_desktop_popup=False)
            if ev:
                try:
                    self._popup_notification(device_id, rec.name, ev, body)
                except Exception as e:  # a popup failure must never drop the packet
                    print(f"Desktop popup failed: {e!r}", flush=True)
                await self._broadcast_event("notification", ev)
            return

        if ptype in (PKT_SMS_MESSAGES, PKT_PEAR_SMS_SYNC):
            msgs = body.get("messages") or []
            n = self.sms.ingest_messages(device_id, msgs)
            if n:
                await self._broadcast_event("sms_updated", {"device_id": device_id, "count": n})
            return

        if ptype == PKT_PEAR_CALLLOG:
            if self.settings.get("calllog_sync", True):
                n = self.calllog.ingest(device_id, body.get("calls") or [])
                if n:
                    await self._broadcast_event("calllog_updated", {"device_id": device_id, "count": n})
            return

        if ptype == PKT_TELEPHONY:
            self._popup_call(device_id, rec.name, body)
            await self._broadcast_event("telephony", {
                "device_id": device_id,
                "device_name": rec.name,
                "event": body.get("event", ""),
                "phone_number": body.get("phoneNumber", ""),
                "contact_name": body.get("contactName", ""),
            })
            return

        if ptype in (PKT_CLIPBOARD, PKT_CLIPBOARD_CONNECT):
            if self.settings.get("clipboard_sync", True) and body.get("content"):
                set_system_clipboard(str(body["content"]))
            return

        if ptype == PKT_PING:
            await self._broadcast_event("ping", {
                "device_id": device_id,
                "device_name": rec.name,
                "message": body.get("message", "Ping!"),
            })

    async def _maybe_auto_pair(self, rec: DeviceRecord, transport_name: str) -> None:
        if rec.paired or self._pair_limit_reached(rec.device_id):
            return
        same_pear = bool(rec.pear_id_fp and rec.pear_id_fp == pear_id_hash())
        want = (
            (transport_name in ("lan", "bluetooth") and self.settings.get("auto_pair_same_network", True) and rec.pear_connect)
            or (same_pear and self.settings.get("auto_pair_pear_id", True))
        )
        if want and rec.device_id not in self.pending_pair_out:
            self.pending_pair_out.add(rec.device_id)
            await self.transports.send_packet(
                rec.device_id,
                build_packet(PKT_PAIR, {"pair": True, "autoPair": True}),
            )

    def _pair_limit_reached(self, device_id: str) -> bool:
        others = [d for d in self.registry.devices.values() if d.paired and d.device_id != device_id]
        return len(others) >= MAX_PAIRED_DEVICES

    async def _refuse_pairing(self, rec: DeviceRecord) -> None:
        self.pending_pair_in.discard(rec.device_id)
        self.pending_pair_out.discard(rec.device_id)
        await self.transports.send_packet(rec.device_id, build_packet(PKT_PAIR, {"pair": False}))
        await self._broadcast_event("pair_refused", {
            "device_id": rec.device_id, "device_name": rec.name, "msg": PAIR_LIMIT_MSG})

    async def _complete_pairing(self, rec: DeviceRecord, auto: bool = False) -> None:
        if not rec.paired and self._pair_limit_reached(rec.device_id):
            await self._refuse_pairing(rec)
            return
        self.registry.mark_paired(rec.device_id, rec.cert_fingerprint, auto=auto)
        await self.transports.send_packet(rec.device_id, build_packet(PKT_PAIR, {"pair": True}))
        mesh = mesh_network_info()
        await self.transports.send_packet(rec.device_id, build_packet(PKT_PEAR_MESH, {
            "meshIps": mesh["mesh_ips"],
            "tailscaleDns": mesh["tailscale_dns"],
            "wireguardPubkey": mesh["wireguard_pubkey"],
            "relayUrl": rec.relay_url or self.settings.get("relay_url", ""),
            "relayRoom": rec.relay_room,
            "relaySecret": rec.relay_secret,
            "btMac": local_bluetooth_mac(),
        }))
        self.transports.sync_relays()
        await self.transports.send_packet(rec.device_id, build_packet(PKT_PEAR_HEALTH_REQ, {}))
        if self.settings.get("sms_sync", True):
            await self.transports.send_packet(rec.device_id, build_packet(PKT_SMS_REQUEST_CONVERSATIONS, {}))
        if self.settings.get("calllog_sync", True):
            await self._request_calllog(rec.device_id)
        if self.settings.get("filesync_enabled", True):
            await self.filesync.push_manifest(rec.device_id)
        await self._broadcast_event("device_paired", self._device_view(rec))

    # ------------------------------------------------------ instant hotspot

    async def _on_hotspot_report(self, rec: DeviceRecord, body: dict[str, Any]) -> None:
        """Phone reported its hotspot state (spec §1)."""
        did = rec.device_id
        state = str(body.get("state") or "")
        if not state and body.get("ssid"):
            state = "on"  # legacy: a bare credentials push
        via = str(body.get("via") or ("bluetooth" if body.get("bluetooth") else "wifi"))
        if state in ("on", "off"):
            rec.phone_state = {**rec.phone_state, "hotspot": state == "on"}
        ssid = str(body.get("ssid") or "")
        psk = str(body.get("psk") or "")
        security = str(body.get("security") or "wpa-psk")
        if ssid:
            if ssid != rec.hotspot_ssid or (psk and psk != rec.hotspot_psk):
                rec.hotspot_ssid, rec.hotspot_psk = ssid, psk
        elif rec.hotspot_ssid:
            ssid, psk = rec.hotspot_ssid, rec.hotspot_psk
        self.registry.upsert(rec)
        await self._broadcast_event("hotspot_state", {
            "device_id": did, "state": state, "via": via, "ssid": ssid,
            "error": str(body.get("error") or ""),
        })
        await self._broadcast_event("device_updated", self._device_view(rec))

        task = self._hotspot_tasks.get(did)
        if state == "off":
            if task and not task.done():
                task.cancel()
            self.notifier.close(f"tether:{did}")
            return
        if state == "error":
            self.notifier.show(f"tether:{did}", f"Couldn't turn on {rec.name}'s hotspot",
                               str(body.get("error") or "Turn on Hotspot on your phone."),
                               category="network", context={"kind": "tether", "device_id": did})
            return
        if state != "on" or (task and not task.done()):
            return
        if via == "bluetooth":
            if rec.bt_mac:
                self._hotspot_tasks[did] = asyncio.create_task(self._join_phone_pan(rec))
            return
        if not ssid:
            await asyncio.to_thread(_nmcli_rescan)
            self.notifier.show(f"tether:{did}", f"{rec.name}'s hotspot is on",
                               "Set the hotspot name and password in PearConnect on your phone to "
                               "join automatically, or pick it in the network menu.",
                               category="network", context={"kind": "tether", "device_id": did})
            return
        self._hotspot_tasks[did] = asyncio.create_task(
            self._join_phone_hotspot(rec, ssid, psk, security))

    async def _join_phone_hotspot(self, rec: DeviceRecord, ssid: str, psk: str,
                                  security: str = "wpa-psk") -> None:
        """Instant Hotspot over Wi-Fi: save the phone's AP in NetworkManager and join it.

        The phone reports state=on as soon as tethering flips, but the AP can take a few
        seconds to beacon, so rescan and retry for ~30 s.
        """
        did = rec.device_id
        await asyncio.to_thread(provision_wifi_network, ssid, psk, security, True)
        deadline = time.monotonic() + 30
        msg = ""
        while time.monotonic() < deadline:
            if (await asyncio.to_thread(active_wifi_status)).get("ssid") == ssid:
                ok = True
            else:
                await asyncio.to_thread(_nmcli_rescan, ssid)
                ok, msg = await asyncio.to_thread(connect_wifi, ssid)
            if ok:
                self.notifier.show(f"tether:{did}", f"Connected to {rec.name}'s hotspot",
                                   f"Using your phone's internet over Wi-Fi ({ssid}).",
                                   category="network.connected",
                                   context={"kind": "tether", "device_id": did})
                await self._broadcast_event("hotspot_ready", {"device_id": did, "via": "wifi",
                                                              "ssid": ssid})
                return
            await asyncio.sleep(3)
        self.notifier.show(f"tether:{did}", f"Couldn't join {rec.name}'s hotspot",
                           f"{ssid} didn't appear. Check the hotspot name and password in "
                           "PearConnect on your phone.", category="network",
                           context={"kind": "tether", "device_id": did})
        await self._broadcast_event("hotspot_failed", {"device_id": did, "ssid": ssid, "msg": msg})

    async def _join_phone_pan(self, rec: DeviceRecord) -> None:
        """Legacy path: phone reported Bluetooth tethering (via=bluetooth); bring up the PAN link."""
        mac = rec.bt_mac.upper()

        def try_connect() -> bool:
            try:
                r = subprocess.run(["nmcli", "-w", "15", "device", "connect", mac],
                                   capture_output=True, text=True, timeout=25)
                return r.returncode == 0
            except (OSError, subprocess.TimeoutExpired):
                return False

        for _ in range(4):  # the PAN interface can take a moment to appear
            if await asyncio.to_thread(try_connect):
                self.notifier.show(f"tether:{rec.device_id}", f"Connected through {rec.name}",
                                   "Using your phone's internet.", category="network.connected",
                                   context={"kind": "tether", "device_id": rec.device_id})
                await self._broadcast_event("hotspot_ready", {"device_id": rec.device_id, "via": "bluetooth"})
                return
            await asyncio.sleep(4)

    # ------------------------------------------------------ media preferences

    def _media_prefs(self, rec: DeviceRecord | None) -> dict[str, Any]:
        prefs = dict(DEFAULT_MEDIA_PREFS)
        if rec and isinstance(rec.media_prefs, dict):
            prefs.update({k: v for k, v in rec.media_prefs.items() if k in DEFAULT_MEDIA_PREFS})
        return prefs

    async def _enforce_bt_audio(self) -> None:
        """Paired phones must not use the laptop as a Bluetooth speaker: that A2DP link plays the
        phone's sound here even with "Phone sound" off (and doubles it when on). Drop it whenever
        the phone (re)connects it; the PearConnect stream is the only phone-sound path."""
        macs = [d.bt_mac for d in self.registry.devices.values()
                if d.paired and d.bt_mac and not self.settings.get("allow_bt_media_audio", False)]
        if macs:
            await asyncio.to_thread(block_bt_media_audio, macs)

    async def _bt_audio_guard_loop(self) -> None:
        while True:
            try:
                await self._enforce_bt_audio()
            except Exception:
                pass
            await asyncio.sleep(3.0)

    def _always_listed(self) -> tuple[bool, str]:
        paired = [d for d in self.registry.devices.values() if d.paired]
        if not paired:
            return bool(DEFAULT_MEDIA_PREFS["always_listed"]), str(DEFAULT_MEDIA_PREFS["resolution"])
        prefs = [self._media_prefs(d) for d in paired]
        on = [p for p in prefs if p.get("always_listed")]
        return bool(on), str((on or prefs)[0].get("resolution") or "1280x720")

    async def _apply_device_listing(self) -> None:
        """Keep "PearConnect Camera"/"PearConnect Microphone" visible in apps' device pickers."""
        listed, res = self._always_listed()
        if listed:
            await asyncio.to_thread(self.mic.ensure_virtual_source)
        await asyncio.to_thread(self.camera.set_always_listed, listed, res)

    def _media_config_body(self, prefs: dict[str, Any]) -> dict[str, Any]:
        return {
            "camera": bool(prefs["camera"]), "lens": str(prefs["lens"]),
            "resolution": str(prefs["resolution"]), "fps": int(prefs["fps"]),
            "mic": bool(prefs["mic"]), "phone_audio": bool(prefs["phone_audio"]),
        }

    # ------------------------------------------------------ desktop popups

    def _popup_notification(self, device_id: str, device_name: str, ev: dict[str, Any],
                            body: dict[str, Any]) -> None:
        tag = f"n:{device_id}:{ev['id']}"
        if ev.get("cancelled"):
            self.notifier.close(tag)
            return
        if ev.get("silent") or not self.settings.get("notifications_sync", True):
            return
        actions: list[tuple[str, str]] = [("default", "Open")]
        if ev.get("reply_id"):
            actions.append(("inline-reply", "Reply"))
        actions += [(f"act:{a}", a) for a in ev.get("actions") or []]
        self.notifier.show(
            tag, ev["title"] or ev["app_name"], ev["text"],
            actions=actions, icon_png_b64=str(body.get("iconPng") or ""),
            app_name=f"{ev['app_name']} · {device_name}",
            reply_placeholder="Reply from your desktop…", category="im.received" if ev.get("reply_id") else "",
            context={"kind": "notification", "device_id": device_id, "key": ev["id"], "reply_id": ev.get("reply_id", "")},
        )

    def _popup_call(self, device_id: str, device_name: str, body: dict[str, Any]) -> None:
        tag = f"call:{device_id}"
        event = str(body.get("event") or "")
        who = str(body.get("contactName") or body.get("phoneNumber") or "Unknown caller")
        number = str(body.get("phoneNumber") or "")
        detail = f"{number} · {device_name}" if body.get("contactName") and number else device_name
        ctx = {"kind": "call", "device_id": device_id}
        if body.get("isCancel") or event == "talking":
            self.notifier.close(tag)
            return
        if event == "ringing":
            actions = [("silence", "Silence")]
            if body.get("canDecline", True):
                actions.insert(0, ("decline", "Decline"))
            self.notifier.show(tag, f"Incoming call · {who}", detail, actions=actions,
                               urgency=2, timeout_ms=0, category="call.incoming", context=ctx)
        elif event == "missedCall":
            self.notifier.show(f"missed:{device_id}:{time.time_ns()}", f"Missed call · {who}", detail,
                               actions=[("default", "Open")], category="call.unanswered", context=ctx)

    async def _on_popup_event(self, kind: str, ctx: dict[str, Any], value: str) -> None:
        did = ctx.get("device_id", "")
        if kind == "reply" and ctx.get("reply_id"):
            await self.transports.send_packet(did, build_packet(PKT_NOTIFICATION_REPLY, {
                "requestReplyId": ctx["reply_id"], "message": value,
            }))
        elif value.startswith("act:"):
            await self.transports.send_packet(did, build_packet("kdeconnect.notification.action", {
                "key": ctx.get("key", ""), "action": value[4:],
            }))
        elif value == "decline":
            await self.transports.send_packet(did, build_packet("pearconnect.telephony.decline", {}))
        elif value == "silence":
            await self.transports.send_packet(did, build_packet("kdeconnect.telephony.request_mute", {}))
        elif value == "default":
            # A click does what tapping it on the phone does: open that app/chat (or the call
            # log) on the phone. Desktop-only popups, or an unreachable phone, open PearConnect.
            kind = ctx.get("kind", "")
            sent = False
            if kind == "notification" and ctx.get("key"):
                sent = await self.transports.send_packet(did, build_packet(
                    PKT_PEAR_NOTIFICATION_OPEN, {"key": ctx["key"]}))
            elif kind == "call":
                sent = await self.transports.send_packet(did, build_packet(
                    PKT_PEAR_NOTIFICATION_OPEN, {"calls": True}))
            if not sent:
                tab = {"notification": "messages", "call": "messages"}.get(kind, "overview")
                self._open_app(tab)

    @staticmethod
    def _open_app(tab: str) -> None:
        exe = os.path.expanduser("~/.local/bin/pearconnect")
        cmd = [exe, f"--tab={tab}"] if os.path.exists(exe) else [sys.executable, "-m", "pearconnect", f"--tab={tab}"]
        try:
            subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                             start_new_session=True)
        except OSError:
            pass

    def _device_view(self, rec: DeviceRecord) -> dict[str, Any]:
        ts = self.transports.active_transports(rec.device_id)
        code = (
            pairing_verification_code(self.local_fp, rec.cert_fingerprint)
            if rec.cert_fingerprint else ""
        )
        status, reason = self._device_status(rec, bool(ts))
        return {
            **rec.to_dict(),
            "online": bool(ts),
            "active_transports": ts,
            "best_transport": ts[0] if ts else "",
            "pending_pair_in": rec.device_id in self.pending_pair_in,
            "pending_pair_out": rec.device_id in self.pending_pair_out,
            "verification_code": code,
            "health": self.health.get(rec.device_id) or {},
            "hotspot_psk": "",
            "hotspot_saved": bool(rec.hotspot_psk),
            "media_prefs": self._media_prefs(rec),
            "status": status,
            "offline_reason": reason,
        }

    # --------------------------------------------------------------- JSON-RPC IPC

    async def _start_ipc_server(self) -> None:
        self.socket_path.parent.mkdir(parents=True, exist_ok=True)
        if self.socket_path.exists():
            self.socket_path.unlink()
        self._ipc_server = await asyncio.start_unix_server(self._handle_ipc, str(self.socket_path))
        os.chmod(self.socket_path, 0o600)

    async def _handle_ipc(self, reader: asyncio.StreamReader,
                          writer: asyncio.StreamWriter) -> None:
        subscribed = False
        try:
            while True:
                line = await reader.readline()
                if not line:
                    break
                try:
                    req = json.loads(line.decode("utf-8"))
                except ValueError:
                    continue
                if not isinstance(req, dict):
                    continue
                if req.get("method") == "subscribe":
                    subscribed = True
                    self._subscribers.add(writer)
                    writer.write(b'{"id":0,"result":{"subscribed":true}}\n')
                    await writer.drain()
                    continue
                res = await self.dispatch_rpc(req.get("method", ""), req.get("params") or {})
                resp = {"id": req.get("id", 0), "result": res}
                writer.write((json.dumps(resp, separators=(",", ":")) + "\n").encode("utf-8"))
                await writer.drain()
        except (OSError, asyncio.CancelledError):
            pass
        finally:
            if subscribed:
                self._subscribers.discard(writer)
            try:
                writer.close()
            except OSError:
                pass

    async def _dispatch_rpc_impl(self, method: str, params: dict[str, Any]) -> Any:
        if method == "status":
            return {
                "service": "PearConnect",
                "app_id": APP_ID,
                "device_id": self.device_id,
                "device_name": self.device_name,
                "port": self.transports.port,
                "stream_port": self.stream_server.port,
                "usb_debugging_devices": sorted(self._usb_forwards),
                "local_ips": local_ipv4_addresses(),
                "mesh": mesh_network_info(),
                "bluetooth": bluetooth_adapter_status(),
                "wifi": active_wifi_status(),
                "v4l2_ready": v4l2_available(),
                "camera": {**self.camera.status(), **self.recorder.status()},
                "mic": self.mic.status(),
                "phone_audio": self.phone_audio.status(),
                "local_health": collect_local_health(),
            }
        if method == "list_devices":
            devs = sorted(
                self.registry.devices.values(),
                key=lambda d: (not bool(self.transports.active_transports(d.device_id)), not d.paired, d.name.lower()),
            )
            return [self._device_view(d) for d in devs]
        if method == "refresh":
            self.transports.broadcast_identity()
            for d in self.registry.paired_devices():
                if d.lan_ip:
                    asyncio.create_task(self.transports.connect_direct(d.lan_ip, d.lan_port or DEFAULT_PORT, "lan"))
                for mip in d.mesh_ips:
                    asyncio.create_task(self.transports.connect_direct(mip, d.lan_port or DEFAULT_PORT, "mesh"))
            return {"ok": True}
        if method == "connect_ip":
            ip = str(params.get("ip") or "").strip()
            port = int(params.get("port") or DEFAULT_PORT)
            kind = str(params.get("kind") or ("mesh" if ip.startswith("100.") else "lan"))
            if not ip:
                return {"ok": False, "error": "Missing IP"}
            ok = await self.transports.connect_direct(ip, port, kind)
            return {"ok": ok}
        if method == "adb_devices":
            return await asyncio.to_thread(adb_devices)
        if method == "pair_usb":
            serial = str(params.get("serial") or "").strip()
            devices = await asyncio.to_thread(adb_devices)
            authorized = [d for d in devices if d["state"] == "device"]
            if not serial and len(authorized) == 1:
                serial = authorized[0]["serial"]
            if not serial:
                return {"ok": False, "error": "Select an authorized USB debugging device", "devices": devices}
            previous_task = self._usb_tasks.get(serial)
            previous_port = self._usb_forwards.get(serial)
            if previous_task and not previous_task.done() and previous_port:
                return {"ok": True, "serial": serial, "local_port": previous_port,
                        "message": "USB pairing is already waiting for the PearConnect phone listener."}
            if previous_port:
                self._usb_forwards.pop(serial, None)
                await asyncio.to_thread(adb_remove_phone_tunnels, serial, previous_port)
            port, error = await asyncio.to_thread(adb_forward_phone, serial)
            if not port:
                return {"ok": False, "error": error, "devices": devices}
            self._usb_forwards[serial] = port
            self._usb_tasks[serial] = asyncio.create_task(self._usb_connect_retry_loop(serial, port))
            return {"ok": True, "serial": serial, "local_port": port,
                    "message": "USB tunnel started. Keep PearConnect open and tap Start LAN pairing; PearConnect will retry until the phone is ready."}
        if method == "pair":
            did = params.get("device_id", "")
            rec = self.registry.get(did)
            if not rec:
                return {"ok": False, "error": "Unknown device"}
            if params.get("accept", True):
                if not rec.paired and self._pair_limit_reached(did):
                    await self._refuse_pairing(rec)
                    return {"ok": False, "error": PAIR_LIMIT_MSG}
                if did in self.pending_pair_in:
                    self.pending_pair_in.discard(did)
                    await self._complete_pairing(rec, auto=False)
                else:
                    self.pending_pair_out.add(did)
                    await self.transports.send_packet(did, build_packet(PKT_PAIR, {"pair": True}))
                return {"ok": True}
            self.pending_pair_in.discard(did)
            await self.transports.send_packet(did, build_packet(PKT_PAIR, {"pair": False}))
            return {"ok": True}
        if method == "unpair":
            did = params.get("device_id", "")
            await self.transports.send_packet(did, build_packet(PKT_PAIR, {"pair": False}))
            self.registry.unpair(did)
            return {"ok": True}
        if method == "get_settings":
            return self.settings
        if method == "update_settings":
            self.settings = save_settings({**self.settings, **params})
            self.device_name = self.settings["device_name"]
            self.transports.device_name = self.device_name
            self.transports.sync_relays()
            return self.settings
        if method == "ping_device":
            did = params.get("device_id", "")
            ok = await self.transports.send_packet(
                did, build_packet(PKT_PING, {"message": params.get("message", "Ping from PearConnect")})
            )
            return {"ok": ok}
        if method == "ring_device":
            ok = await self.transports.send_packet(params.get("device_id", ""), build_packet(PKT_FINDMYPHONE, {}))
            return {"ok": ok}
        if method == "lock_device":
            ok = await self.transports.send_packet(params.get("device_id", ""), build_packet(PKT_LOCK, {}))
            return {"ok": ok}
        if method == "send_clipboard":
            ok = await self.transports.send_packet(
                params.get("device_id", ""),
                build_packet(PKT_CLIPBOARD, {"content": params.get("text", "")}),
            )
            return {"ok": ok}
        if method == "send_file":
            did = params.get("device_id", "")
            rec = self.registry.get(did)
            if not rec:
                return {"ok": False, "error": "Unknown device"}
            tr = await self.peardrop.send_file(did, rec.name, params.get("path", ""))
            return {"ok": True, "transfer": tr.to_dict()}
        if method == "list_transfers":
            return self.peardrop.list_transfers()
        if method == "accept_transfer":
            return {"ok": await self.peardrop.accept_transfer(params.get("transfer_id", ""))}
        if method == "decline_transfer":
            return {"ok": await self.peardrop.decline_transfer(params.get("transfer_id", ""))}
        if method == "trigger_filesync":
            did = params.get("device_id", "")
            n = await self.filesync.push_manifest(did)
            return {"ok": True, "files": n}
        if method == "filesync_status":
            return {
                "enabled": self.settings.get("filesync_enabled", True),
                "folder": str(self.filesync.sync_root()),
                "last_sync_at": self.filesync.last_sync_at,
                "synced_count": self.filesync.synced_count,
            }
        if method == "start_camera":
            did = params.get("device_id", "")
            prefs = self._media_prefs(self.registry.get(did))
            if not prefs.get("camera", True):
                return {"ok": False, "active": False,
                        "error": "Camera is turned off for this device in Device Media settings"}
            lens = params.get("lens", prefs.get("lens", "back"))
            res = params.get("resolution", prefs.get("resolution") or self.settings.get("camera_resolution", "1280x720"))
            fps = int(params.get("fps", prefs.get("fps") or self.settings.get("camera_fps", 30)))
            if self.transports.best_transport(did) == "bluetooth":
                # RFCOMM carries ~100-200 KB/s: frames ride the control link as packets.
                res, fps = "640x480", min(fps, 10)
            st = self.camera.start(did, lens=lens, resolution=res, fps=fps)
            await self.transports.send_packet(did, build_packet(PKT_PEAR_CAMERA_CTRL, {
                "action": "start", "lens": lens, "resolution": res, "fps": fps,
                "streamPort": self.stream_server.port,
            }))
            return st
        if method == "stop_camera":
            did = params.get("device_id", "") or self.camera.active_device
            await asyncio.to_thread(self.recorder.stop)
            self.camera.stop()
            if did:
                await self.transports.send_packet(did, build_packet(PKT_PEAR_CAMERA_CTRL, {"action": "stop"}))
            return self.camera.status()
        if method == "camera_control":
            did = params.get("device_id", "") or self.camera.active_device
            if "lens" in params:
                self.camera.lens = params["lens"]
            if "torch" in params:
                self.camera.torch = bool(params["torch"])
            if "center_stage" in params:
                self.camera.center_stage = bool(params["center_stage"])
            if "paused" in params:
                self.camera.paused = bool(params["paused"])
            if did:
                await self.transports.send_packet(did, build_packet(PKT_PEAR_CAMERA_CTRL, {
                    "action": "update", **params,
                }))
            return self.camera.status()
        if method == "camera_snapshot":
            raw = self.camera.latest_jpeg
            if not raw or not self.camera.active_device:
                return {"ok": False, "error": "No camera frame yet. Start the camera first."}
            out = Path.home() / "Pictures" / "PearConnect"
            out.mkdir(parents=True, exist_ok=True)
            path = out / f"PearConnect-{time.strftime('%Y%m%d-%H%M%S')}.jpg"
            path.write_bytes(raw)
            return {"ok": True, "path": str(path)}
        if method == "camera_record_start":
            if not self.camera.active_device:
                return {"ok": False, "error": "Start the camera before recording"}
            try:
                path = await asyncio.to_thread(self.recorder.start, Path.home() / "Videos" / "PearConnect")
            except (OSError, RuntimeError) as e:
                return {"ok": False, "error": f"Could not start recording: {e}"}
            return {"ok": True, "path": path, **self.recorder.status()}
        if method == "camera_record_stop":
            path = await asyncio.to_thread(self.recorder.stop)
            return {"ok": bool(path), "path": path, **self.recorder.status()}
        if method == "camera_preview_jpeg":
            raw = self.camera.latest_jpeg
            return {"jpeg_b64": base64.b64encode(raw).decode("ascii") if raw else ""}
        if method == "start_mic":
            did = params.get("device_id", "")
            if not self._media_prefs(self.registry.get(did)).get("mic", True):
                return {"ok": False, "active": False,
                        "error": "Microphone is turned off for this device in Device Media settings"}
            rate = 16000 if self.transports.best_transport(did) == "bluetooth" else 48000
            st = self.mic.start(did, rate=rate)
            await self.transports.send_packet(did, build_packet(PKT_PEAR_MIC_CTRL, {
                "action": "start", "sampleRate": rate, "channels": 1,
                "streamPort": self.stream_server.port,
            }))
            return st
        if method == "stop_mic":
            did = params.get("device_id", "") or self.mic.active_device
            self.mic.stop()
            if did:
                await self.transports.send_packet(did, build_packet(PKT_PEAR_MIC_CTRL, {"action": "stop"}))
            return self.mic.status()
        if method == "mic_mute":
            self.mic.muted = bool(params.get("muted", False))
            did = params.get("device_id", "") or self.mic.active_device
            if did:
                await self.transports.send_packet(did, build_packet(PKT_PEAR_MIC_CTRL, {
                    "action": "mute", "muted": self.mic.muted,
                }))
            return self.mic.status()
        if method == "request_health":
            did = params.get("device_id", "")
            await self.transports.send_packet(did, build_packet(PKT_PEAR_HEALTH_REQ, {}))
            return self.health.get(did) or {}
        if method == "list_wifi":
            return await asyncio.to_thread(list_saved_wifi_profiles, False)
        if method == "sync_wifi":
            did = params.get("device_id", "")
            nets = await asyncio.to_thread(list_saved_wifi_profiles, True)
            ok = await self.transports.send_packet(did, build_packet(PKT_PEAR_WIFI_SYNC, {"networks": nets}))
            return {"ok": ok, "count": len(nets)}
        if method == "connect_wifi":
            ok, msg = await asyncio.to_thread(connect_wifi, params.get("ssid", ""))
            return {"ok": ok, "msg": msg}
        if method == "request_hotspot":
            did = params.get("device_id", "")
            enable = bool(params.get("enable", True))
            ok = await self.transports.send_packet(did, build_packet(PKT_PEAR_WIFI_HOTSPOT, {
                "action": "enable" if enable else "disable"
            }))
            if not enable:
                task = self._hotspot_tasks.get(did)
                if task and not task.done():
                    task.cancel()
            # The phone reports back (pearconnect.wifi.hotspot state=on, via=wifi) once the AP is up.
            return {"ok": ok}
        if method == "phone_toggle":
            did = params.get("device_id", "")
            toggle = str(params.get("toggle") or "")
            action = str(params.get("action") or "")
            if toggle == "hotspot":
                return await self.dispatch_rpc("request_hotspot", {
                    "device_id": did, "enable": bool(params.get("enable", True))})
            if toggle in ("camera_access", "mic_access"):
                # USB debugging: set sensor privacy directly; else the phone flips the QS tile.
                enable = bool(params.get("enable", True))
                ok, _err = await asyncio.to_thread(
                    adb_set_sensor_privacy, "camera" if toggle == "camera_access" else "microphone", not enable)
                if ok:
                    rec = self.registry.get(did)
                    if rec:
                        rec.phone_state = {**rec.phone_state, toggle: enable}
                        self.registry.upsert(rec)
                    await self._broadcast_event("phone_toggle_result", {
                        "device_id": did, "toggle": toggle, "action": "", "ok": True, "error": "", "state": enable})
                    return {"ok": True, "via": "adb"}
            if toggle in PHONE_TOGGLES:
                body = {"toggle": toggle, "enable": bool(params.get("enable", True))}
            elif action in PHONE_ACTIONS:
                body = {"action": action}
            else:
                return {"ok": False, "error": "Unknown toggle or action"}
            ok = await self.transports.send_packet(did, build_packet(PKT_PEAR_PHONE_TOGGLE, body))
            return {"ok": ok}
        if method == "phone_capabilities":
            rec = self.registry.get(params.get("device_id", ""))
            return {"capabilities": rec.phone_caps if rec else {},
                    "state": rec.phone_state if rec else {}}
        if method == "get_media_config":
            return self._media_prefs(self.registry.get(params.get("device_id", "")))
        if method == "set_media_config":
            did = params.get("device_id", "")
            rec = self.registry.get(did)
            if not rec:
                return {"ok": False, "error": "Unknown device"}
            prefs = self._media_prefs(rec)
            for key, default in DEFAULT_MEDIA_PREFS.items():
                if key in params:
                    val = params[key]
                    prefs[key] = (bool(val) if isinstance(default, bool)
                                  else int(val) if isinstance(default, int) else str(val))
            rec.media_prefs = prefs
            self.registry.upsert(rec)
            ok = await self.transports.send_packet(did, build_packet(
                PKT_PEAR_MEDIA_CONFIG, self._media_config_body(prefs)))
            await self._apply_device_listing()
            await self._enforce_bt_audio()
            if "phone_audio" in params:
                await self.dispatch_rpc("start_phone_audio" if prefs["phone_audio"]
                                        else "stop_phone_audio", {"device_id": did})
            await self._broadcast_event("device_updated", self._device_view(rec))
            return {"ok": ok, "prefs": prefs}
        if method == "start_phone_audio":
            did = params.get("device_id", "")
            rate = int(params.get("rate") or 48000)
            channels = int(params.get("channels") or 2)
            if self.transports.best_transport(did) == "bluetooth":
                rate, channels = 16000, 1
            st = self.phone_audio.start(did, rate=rate, channels=channels)
            ok = await self.transports.send_packet(did, build_packet(PKT_PEAR_PHONE_AUDIO_CTRL, {
                "action": "start", "rate": rate, "channels": channels,
                "streamPort": self.stream_server.port,
            }))
            return {**st, "ok": ok}
        if method == "stop_phone_audio":
            did = params.get("device_id", "") or self.phone_audio.active_device
            self.phone_audio.stop()
            ok = False
            if did:
                ok = await self.transports.send_packet(did, build_packet(
                    PKT_PEAR_PHONE_AUDIO_CTRL, {"action": "stop"}))
            return {**self.phone_audio.status(), "ok": ok}
        if method == "bluetooth_devices":
            return await asyncio.to_thread(list_bluetooth_devices)
        if method == "bluetooth_pair":
            target = params.get("mac", "")
            did = params.get("device_id", "")
            if not target and did:
                rec = self.registry.get(did)
                target = rec.bt_mac if rec else ""
            if not target:
                return {"ok": False, "msg": "No Bluetooth address known for this device"}
            ok, msg = await asyncio.to_thread(pair_and_connect_bluetooth, target)
            if ok and did:
                rec = self.registry.get(did)
                if rec:
                    rec.bt_mac = target.strip().upper()
                    self.registry.upsert(rec)
            return {"ok": ok, "msg": msg}
        if method == "list_notifications":
            return self.notifications.list_for_device(params.get("device_id", ""))
        if method == "reply_notification":
            did = params.get("device_id", "")
            ok = await self.transports.send_packet(did, build_packet(PKT_NOTIFICATION_REPLY, {
                "requestReplyId": params.get("reply_id", ""),
                "message": params.get("message", ""),
            }))
            return {"ok": ok}
        if method == "notification_action":
            ok = await self.transports.send_packet(params.get("device_id", ""), build_packet(
                "kdeconnect.notification.action", {"key": params.get("key", ""), "action": params.get("action", "")}))
            return {"ok": ok}
        if method == "dismiss_notification":
            did = params.get("device_id", "")
            nid = params.get("notif_id", "")
            self.notifications.dismiss(did, nid)
            ok = await self.transports.send_packet(did, build_packet(PKT_PEAR_NOTIF_DISMISS, {"id": nid}))
            return {"ok": ok}
        if method == "list_conversations":
            return self.sms.list_conversations(params.get("device_id", ""))
        if method == "get_thread":
            did, tid = params.get("device_id", ""), params.get("thread_id", "")
            key = f"{did}|{tid}"
            if tid and time.time() - self._thread_requested.get(key, 0) > 60:
                # Pull older history from the phone; it arrives as sms.messages → sms_updated.
                self._thread_requested[key] = time.time()
                await self.transports.send_packet(did, build_packet(PKT_SMS_REQUEST_CONVERSATION, {
                    "threadID": tid, "numberToRequest": 300,
                }))
            return self.sms.get_thread(did, tid, limit=500)
        if method == "call_log":
            return self.calllog.list(params.get("device_id", ""), params.get("limit", 500), params.get("query", ""))
        if method == "sync_calllog":
            did = params.get("device_id", "")
            return {"ok": await self._request_calllog(did, full=bool(params.get("full")))}
        if method == "sync_sms":
            did = params.get("device_id", "")
            ok = await self.transports.send_packet(did, build_packet(PKT_SMS_REQUEST_CONVERSATIONS, {}))
            return {"ok": ok}
        if method == "send_sms":
            did = params.get("device_id", "")
            addr = params.get("address", "")
            text = params.get("body", "")
            ok = await self.transports.send_packet(did, build_packet(PKT_SMS_REQUEST, {
                "sendSms": True,
                "phoneNumber": addr,
                "messageBody": text,
                "addresses": [{"address": addr}],
            }))
            if ok:
                self.sms.ingest_messages(did, [{
                    "_id": f"pending:{time.time_ns()}",
                    "thread_id": params.get("thread_id") or addr,
                    "address": addr,
                    "body": text,
                    "date": int(time.time() * 1000),
                    "type": 2,
                    "read": 1,
                }])
                await self._broadcast_event("sms_updated", {"device_id": did, "count": 1})
            return {"ok": ok}
        return {"ok": False, "error": f"Unknown method: {method}"}


def _nmcli_rescan(ssid: str = "") -> None:
    cmd = ["nmcli", "device", "wifi", "rescan"] + (["ssid", ssid] if ssid else [])
    try:
        subprocess.run(cmd, capture_output=True, timeout=15)
    except (OSError, subprocess.TimeoutExpired):
        pass


def run_daemon() -> int:
    async def _main() -> None:
        daemon = PearConnectDaemon()
        await daemon.start()
        stop_ev = asyncio.Event()
        loop = asyncio.get_running_loop()
        for sig in (signal.SIGINT, signal.SIGTERM):
            try:
                loop.add_signal_handler(sig, stop_ev.set)
            except NotImplementedError:
                pass
        await stop_ev.wait()
        try:
            await asyncio.wait_for(daemon.stop(), timeout=10.0)
        except (asyncio.TimeoutError, Exception):
            pass

    try:
        asyncio.run(_main())
        return 0
    except KeyboardInterrupt:
        return 0
