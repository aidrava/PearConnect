"""Auto Network Sync (Wi-Fi / Instant Hotspot) & Apple-style Bluetooth Continuity.

Provides:
  * NetworkManager (`nmcli`) saved Wi-Fi listing, secure credential sync, and
    auto-provisioning of synced Wi-Fi networks or Personal Hotspot auto-connect.
  * BlueZ (`bluetoothctl` / `org.bluez`) proximity scanning, paired device
    auto-trust/pairing, A2DP/HFP/PAN connection, and proximity card events.
"""

from __future__ import annotations

import asyncio
import json
import re
import shutil
import subprocess
import time
from typing import Any, Callable


def _run(*cmd: str, timeout: int = 8) -> tuple[int, str, str]:
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        return r.returncode, r.stdout.strip(), r.stderr.strip()
    except (OSError, subprocess.TimeoutExpired) as e:
        return 1, "", str(e)


# ------------------------------------------------------------ Wi-Fi Network Sync

def list_saved_wifi_profiles(include_secrets: bool = False) -> list[dict[str, Any]]:
    """Read saved Wi-Fi profiles from NetworkManager (`nmcli`)."""
    if not shutil.which("nmcli"):
        return []
    rc, out, _ = _run("nmcli", "-t", "-f", "NAME,UUID,TYPE,AUTOCONNECT", "connection", "show")
    if rc != 0:
        return []
    profiles: list[dict[str, Any]] = []
    for line in out.splitlines():
        parts = line.split(":")
        if len(parts) < 4 or parts[2] != "802-11-wireless":
            continue
        name, uid, _, autoconnect = parts[0], parts[1], parts[2], parts[3]
        cmd = ["nmcli", "-t", "-s" if include_secrets else "", "-f",
               "802-11-wireless.ssid,802-11-wireless-security.key-mgmt,802-11-wireless-security.psk",
               "connection", "show", uid]
        cmd = [c for c in cmd if c]
        rc2, det, _ = _run(*cmd)
        kv: dict[str, str] = {}
        if rc2 == 0:
            for dline in det.splitlines():
                if ":" in dline:
                    k, v = dline.split(":", 1)
                    kv[k.strip()] = v.strip()
        ssid = kv.get("802-11-wireless.ssid") or name
        security = kv.get("802-11-wireless-security.key-mgmt") or "open"
        entry: dict[str, Any] = {
            "ssid": ssid,
            "name": name,
            "security": security,
            "autoconnect": autoconnect.lower() == "yes",
        }
        if include_secrets:
            entry["psk"] = kv.get("802-11-wireless-security.psk", "")
        profiles.append(entry)
    return profiles


def active_wifi_status() -> dict[str, Any]:
    if not shutil.which("nmcli"):
        return {"connected": False, "ssid": "", "signal": 0}
    rc, out, _ = _run("nmcli", "-t", "-f", "ACTIVE,SSID,SIGNAL,SECURITY", "dev", "wifi")
    if rc == 0:
        for line in out.splitlines():
            parts = line.split(":")
            if len(parts) >= 4 and parts[0] == "yes":
                try:
                    sig = int(parts[2] or 0)
                except ValueError:
                    sig = 0
                return {"connected": True, "ssid": parts[1], "signal": sig, "security": parts[3]}
    return {"connected": False, "ssid": "", "signal": 0}


def provision_wifi_network(ssid: str, psk: str = "", security: str = "wpa-psk",
                           autoconnect: bool = True) -> tuple[bool, str]:
    """Create or update a NetworkManager Wi-Fi connection for auto-sync."""
    if not ssid:
        return False, "Missing SSID"
    if not shutil.which("nmcli"):
        return False, "nmcli not available"

    existing = [p for p in list_saved_wifi_profiles(False) if p["ssid"] == ssid]
    if existing:
        if psk:
            rc, _, err = _run("nmcli", "connection", "modify", existing[0]["name"],
                              "wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", psk,
                              "connection.autoconnect", "yes" if autoconnect else "no")
            if rc != 0:
                return False, err or "Failed to update Wi-Fi profile"
        return True, f"Updated saved network {ssid}"

    cmd = ["nmcli", "connection", "add", "type", "wifi", "con-name", ssid, "ssid", ssid,
           "autoconnect", "yes" if autoconnect else "no"]
    if psk and security not in ("open", "none", ""):
        cmd += ["wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", psk]
    rc, _, err = _run(*cmd, timeout=15)
    if rc != 0:
        return False, err or f"Couldn't add Wi-Fi {ssid}"
    # Try connecting immediately if SSID is currently visible
    _run("nmcli", "device", "wifi", "connect", ssid, timeout=12)
    return True, f"Synced Wi-Fi network {ssid}"


def connect_wifi(ssid: str) -> tuple[bool, str]:
    if not shutil.which("nmcli"):
        return False, "nmcli not available"
    rc, out, err = _run("nmcli", "connection", "up", ssid, timeout=15)
    if rc != 0:
        rc, out, err = _run("nmcli", "device", "wifi", "connect", ssid, timeout=15)
    return rc == 0, out or err


# ------------------------------------------------- Bluetooth Continuity & Pair

SPP_UUID = "00001101-0000-1000-8000-00805F9B34FB"
# Dedicated service record the Android companion registers; never collides with other SPP apps.
PEARCONNECT_BT_UUID = "a6f1c0de-5e4a-4c4b-9d2a-70ea2c0ec7a1"
_BT_BASE = "-0000-1000-8000-00805f9b34fb"
_MAC_RE = re.compile(r"([0-9A-F]{2}:){5}[0-9A-F]{2}")


def _sdp_element(buf: bytes, i: int = 0) -> tuple[Any, int]:
    """Decode one SDP data element (Bluetooth Core spec, Vol 3 Part B §3)."""
    head = buf[i]
    kind, size_idx = head >> 3, head & 7
    i += 1
    if kind == 0:
        return None, i
    if size_idx < 5:
        n = (1, 2, 4, 8, 16)[size_idx]
    else:
        k = (1, 2, 4)[size_idx - 5]
        n = int.from_bytes(buf[i:i + k], "big")
        i += k
    data, end = buf[i:i + n], i + n
    if kind in (1, 2):
        return int.from_bytes(data, "big", signed=kind == 2), end
    if kind == 3:
        if n == 16:
            import uuid
            return str(uuid.UUID(bytes=bytes(data))), end
        return f"{int.from_bytes(data, 'big'):08x}{_BT_BASE}", end
    if kind in (4, 8):
        return bytes(data).decode("utf-8", "replace"), end
    if kind == 5:
        return bool(data[0]), end
    if kind in (6, 7):
        items, j = [], 0
        while j < n:
            value, j = _sdp_element(data, j)
            items.append(value)
        return items, end
    return bytes(data), end


def sdp_rfcomm_channel(mac: str, service_uuid: str, timeout: float = 6.0) -> int | None:
    """Ask a peer's SDP server (L2CAP PSM 1) for the RFCOMM channel of a service UUID.

    Talks SDP directly, so it works on BlueZ 5 without `sdptool` or `bluetoothd --compat`.
    """
    import socket
    import struct
    import uuid

    mac = mac.strip().upper()
    if not _MAC_RE.fullmatch(mac):
        return None
    l2cap = getattr(socket, "BTPROTO_L2CAP", None)
    if l2cap is None or not hasattr(socket, "AF_BLUETOOTH"):
        return None
    pattern = b"\x35\x11\x1c" + uuid.UUID(service_uuid).bytes
    attrs = b"\x35\x03\x09\x00\x04"  # ProtocolDescriptorList only
    data, cont, tid = b"", b"\x00", 1
    sock = socket.socket(socket.AF_BLUETOOTH, socket.SOCK_SEQPACKET, l2cap)
    try:
        sock.settimeout(timeout)
        sock.connect((mac, 1))
        for _ in range(16):
            params = pattern + struct.pack(">H", 0xFFFF) + attrs + cont
            sock.send(struct.pack(">BHH", 0x06, tid, len(params)) + params)
            tid += 1
            resp = sock.recv(4096)
            if len(resp) < 8 or resp[0] != 0x07:
                return None
            count = struct.unpack(">H", resp[5:7])[0]
            data += resp[7:7 + count]
            clen = resp[7 + count]
            cont = resp[7 + count:8 + count + clen]
            if clen == 0:
                break
    except OSError:
        return None
    finally:
        sock.close()
    if not data:
        return None
    try:
        records, _ = _sdp_element(data)
    except (IndexError, ValueError):
        return None
    for rec in records or []:
        attrs_map = dict(zip(rec[::2], rec[1::2])) if isinstance(rec, list) else {}
        for proto in attrs_map.get(0x0004) or []:
            if (isinstance(proto, list) and len(proto) >= 2
                    and proto[0] == f"00000003{_BT_BASE}" and isinstance(proto[1], int)):
                return proto[1] if 1 <= proto[1] <= 30 else None
    return None


def discover_spp_channel(mac: str, service_uuid: str = PEARCONNECT_BT_UUID) -> int | None:
    """Find a peer's PearConnect RFCOMM channel (raw SDP first, `sdptool` as a fallback)."""
    mac = mac.strip().upper()
    if not _MAC_RE.fullmatch(mac):
        return None
    channel = sdp_rfcomm_channel(mac, service_uuid)
    if channel is not None or not shutil.which("sdptool"):
        return channel
    rc, out, _ = _run("sdptool", "search", "--bdaddr", mac, service_uuid, timeout=12)
    match = re.search(r"\bChannel:\s*(\d+)\b", out, re.IGNORECASE) if rc == 0 else None
    channel = int(match.group(1)) if match else 0
    return channel if 1 <= channel <= 30 else None


def bonded_bluetooth_macs(phones_only: bool = False) -> list[str]:
    """MACs of devices this computer is Bluetooth-paired (bonded) with.

    With phones_only, skip headphones, mice, etc. so we never page them for SDP.
    """
    if not shutil.which("bluetoothctl"):
        return []
    rc, out, _ = _run("bluetoothctl", "devices", "Paired")
    if rc != 0 or not out.strip():
        rc, out, _ = _run("bluetoothctl", "paired-devices")
    macs = [m.group(1).upper() for m in re.finditer(r"Device\s+([0-9A-Fa-f:]{17})", out)]
    if not phones_only:
        return macs
    keep = []
    for mac in macs:
        _, info, _ = _run("bluetoothctl", "info", mac)
        icon = re.search(r"Icon:\s*(\S+)", info)
        if not icon or icon.group(1) in ("phone", "computer", "unknown"):
            keep.append(mac)
    return keep


def create_rfcomm_socket():
    """Create a Bluetooth RFCOMM socket, or raise if this platform lacks it."""
    import socket
    af_bluetooth = getattr(socket, "AF_BLUETOOTH", None)
    proto_rfcomm = getattr(socket, "BTPROTO_RFCOMM", None)
    if af_bluetooth is None or proto_rfcomm is None:
        raise OSError("This Python build does not support Bluetooth RFCOMM")
    return socket.socket(af_bluetooth, socket.SOCK_STREAM, proto_rfcomm)


def connect_rfcomm_socket(sock, mac: str, channel: int, timeout: float = 10.0) -> None:
    """Connect an RFCOMM socket to an SDP-discovered SPP peer."""
    mac = mac.strip().upper()
    if not re.fullmatch(r"([0-9A-F]{2}:){5}[0-9A-F]{2}", mac):
        raise ValueError("Invalid Bluetooth address")
    if not 1 <= int(channel) <= 30:
        raise ValueError("Invalid RFCOMM channel")
    try:
        sock.settimeout(timeout)
        sock.connect((mac, int(channel)))
        sock.setblocking(False)
    except Exception:
        sock.close()
        raise

def bluetooth_adapter_status() -> dict[str, Any]:
    if not shutil.which("bluetoothctl"):
        return {"available": False, "powered": False, "mac": "", "name": ""}
    rc, out, _ = _run("bluetoothctl", "show")
    if rc != 0 or not out:
        return {"available": False, "powered": False, "mac": "", "name": ""}
    mac_m = re.search(r"Controller\s+([0-9A-Fa-f:]{17})", out)
    name_m = re.search(r"Name:\s*(.+)", out)
    powered = "Powered: yes" in out
    discoverable = "Discoverable: yes" in out
    return {
        "available": True,
        "powered": powered,
        "discoverable": discoverable,
        "mac": mac_m.group(1).upper() if mac_m else "",
        "name": name_m.group(1).strip() if name_m else "",
    }


def list_bluetooth_devices() -> list[dict[str, Any]]:
    """Return known/paired/nearby Bluetooth devices via bluetoothctl."""
    if not shutil.which("bluetoothctl"):
        return []
    rc, out, _ = _run("bluetoothctl", "devices")
    if rc != 0:
        return []
    devices: list[dict[str, Any]] = []
    for line in out.splitlines():
        m = re.match(r"Device\s+([0-9A-Fa-f:]{17})\s+(.*)", line.strip())
        if not m:
            continue
        mac, name = m.group(1).upper(), m.group(2).strip()
        _, info, _ = _run("bluetoothctl", "info", mac)
        rssi_m = re.search(r"RSSI:\s*(-?\d+)", info)
        devices.append({
            "mac": mac,
            "name": name or mac,
            "paired": "Paired: yes" in info,
            "trusted": "Trusted: yes" in info,
            "connected": "Connected: yes" in info,
            "rssi": int(rssi_m.group(1)) if rssi_m else None,
        })
    return devices


def pair_and_connect_bluetooth(mac: str) -> tuple[bool, str]:
    """Apple-style seamless pair + trust + connect for a verified Continuity device."""
    mac = mac.strip().upper()
    if not re.fullmatch(r"([0-9A-F]{2}:){5}[0-9A-F]{2}", mac):
        return False, "Invalid Bluetooth MAC address"
    if not shutil.which("bluetoothctl"):
        return False, "bluetoothctl not available"
    _run("bluetoothctl", "power", "on")
    _run("bluetoothctl", "trust", mac)
    rc_pair, out_p, err_p = _run("bluetoothctl", "pair", mac, timeout=15)
    rc_conn, out_c, err_c = _run("bluetoothctl", "connect", mac, timeout=12)
    if rc_conn == 0 or "Connected: yes" in _run("bluetoothctl", "info", mac)[1]:
        return True, f"Bluetooth connected to {mac}"
    if rc_pair == 0:
        return True, f"Bluetooth paired with {mac}"
    return False, err_c or err_p or out_c or out_p or "Bluetooth pairing failed"


A2DP_SOURCE_UUID = "0000110a-0000-1000-8000-00805f9b34fb"  # phone's role (DisconnectProfile takes the remote UUID)
A2DP_SINK_UUID = "0000110b-0000-1000-8000-00805f9b34fb"    # laptop's role, as MediaTransport1.UUID reports it


def block_bt_media_audio(macs: list[str]) -> list[str]:
    """Disconnect the A2DP (media audio) profile of these phones if BlueZ has it up, so Android
    falls back to its own speaker. Leaves calls (HFP) and the PearConnect RFCOMM link alone.
    Returns the MACs that were disconnected."""
    want = {m.upper() for m in macs if m}
    if not want:
        return []
    try:
        from gi.repository import Gio, GLib
        bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
        objs = bus.call_sync("org.bluez", "/", "org.freedesktop.DBus.ObjectManager",
                             "GetManagedObjects", None, None, Gio.DBusCallFlags.NONE, 3000, None).unpack()[0]
    except Exception:
        return []
    dropped: list[str] = []
    for path, ifaces in objs.items():
        dev = ifaces.get("org.bluez.Device1")
        if not dev or str(dev.get("Address", "")).upper() not in want or not dev.get("Connected"):
            continue
        # A MediaTransport1 under the device = an A2DP/HFP audio link is up; only A2DP is dropped.
        a2dp_up = any(p.startswith(path + "/") and "org.bluez.MediaTransport1" in i
                      and str(i["org.bluez.MediaTransport1"].get("UUID", "")).lower() == A2DP_SINK_UUID
                      for p, i in objs.items())
        if not a2dp_up:
            continue
        try:
            bus.call_sync("org.bluez", path, "org.bluez.Device1", "DisconnectProfile",
                          GLib.Variant("(s)", (A2DP_SOURCE_UUID,)), None, Gio.DBusCallFlags.NONE, 5000, None)
            dropped.append(str(dev["Address"]))
        except Exception:
            pass
    return dropped


class ProximityMonitor:
    """Monitors BlueZ devices and emits proximity events for Apple-style popup sheets."""

    def __init__(self, on_proximity: Callable[[dict[str, Any]], None]):
        self.on_proximity = on_proximity
        self._seen_recent: dict[str, float] = {}
        self._running = False
        self._task: asyncio.Task | None = None

    def start(self) -> None:
        if self._running:
            return
        self._running = True
        self._task = asyncio.create_task(self._loop())

    async def stop(self) -> None:
        self._running = False
        if self._task:
            self._task.cancel()
            try:
                await self._task
            except asyncio.CancelledError:
                pass

    async def _loop(self) -> None:
        while self._running:
            try:
                devs = await asyncio.to_thread(list_bluetooth_devices)
                now = time.time()
                for d in devs:
                    rssi = d.get("rssi")
                    if rssi is not None and rssi >= -65:
                        last = self._seen_recent.get(d["mac"], 0.0)
                        if now - last > 60.0:
                            self._seen_recent[d["mac"]] = now
                            self.on_proximity(d)
            except Exception:
                pass
            await asyncio.sleep(8.0)
