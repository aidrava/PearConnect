"""PearConnect protocol, TLS identity, pairing & trusted device registry.

Compatible with KDE Connect's line-delimited JSON packet format and TLS pairing
flow while adding `pearconnect.*` capabilities for Continuity Camera/Mic,
cross-network mesh/relay metadata, device health telemetry, Wi-Fi sync,
Bluetooth proximity handoff, FileSync, and PearDrop.
"""

from __future__ import annotations

import hashlib
import json
import os
import socket
import ssl
import subprocess
import time
import uuid
from dataclasses import dataclass, field, asdict
from pathlib import Path
from typing import Any

from . import PROTOCOL_VERSION

CONFIG_DIR = Path.home() / ".config" / "pearconnect"
DATA_DIR = Path.home() / ".local" / "share" / "pearconnect"
CERTS_DIR = CONFIG_DIR / "certs"
DEVICES_FILE = CONFIG_DIR / "devices.json"
SETTINGS_FILE = CONFIG_DIR / "settings.json"
DEVICE_ID_FILE = CONFIG_DIR / "device_id"

# Standard KDE Connect packet types
PKT_IDENTITY = "kdeconnect.identity"
PKT_PAIR = "kdeconnect.pair"
PKT_PING = "kdeconnect.ping"
PKT_BATTERY = "kdeconnect.battery"
PKT_CONNECTIVITY = "kdeconnect.connectivity_report"
PKT_SHARE = "kdeconnect.share.request"
PKT_CLIPBOARD = "kdeconnect.clipboard"
PKT_CLIPBOARD_CONNECT = "kdeconnect.clipboard.connect"
PKT_NOTIFICATION = "kdeconnect.notification"
PKT_NOTIFICATION_REPLY = "kdeconnect.notification.reply"
PKT_PEAR_NOTIFICATION_OPEN = "pearconnect.notification.open"  # open what a notification points at, on the phone
PKT_NOTIFICATION_ACTION = "kdeconnect.notification.action"
PKT_FINDMYPHONE = "kdeconnect.findmyphone.request"
PKT_MPRIS = "kdeconnect.mpris"
PKT_MPRIS_REQUEST = "kdeconnect.mpris.request"
PKT_SMS_MESSAGES = "kdeconnect.sms.messages"
PKT_SMS_REQUEST = "kdeconnect.sms.request"
PKT_SMS_REQUEST_CONVERSATIONS = "kdeconnect.sms.request_conversations"
PKT_SMS_REQUEST_CONVERSATION = "kdeconnect.sms.request_conversation"
PKT_TELEPHONY = "kdeconnect.telephony"
PKT_RUNCOMMAND = "kdeconnect.runcommand"
PKT_RUNCOMMAND_REQUEST = "kdeconnect.runcommand.request"
PKT_MOUSEPAD = "kdeconnect.mousepad.request"
PKT_LOCK = "kdeconnect.lock.request"

# PearConnect Continuity extension packet types
PKT_PEAR_IDENTITY = "pearconnect.identity"
PKT_PEAR_MESH = "pearconnect.network.mesh"
PKT_PEAR_HEALTH = "pearconnect.health"
PKT_PEAR_HEALTH_REQ = "pearconnect.health.request"
PKT_PEAR_CAMERA_CTRL = "pearconnect.camera.control"
PKT_PEAR_CAMERA_FRAME = "pearconnect.camera.frame"
PKT_PEAR_MIC_CTRL = "pearconnect.mic.control"
PKT_PEAR_MIC_AUDIO = "pearconnect.mic.audio"
PKT_PEAR_WIFI_SYNC = "pearconnect.wifi.sync"
PKT_PEAR_WIFI_HOTSPOT = "pearconnect.wifi.hotspot"
PKT_PEAR_BT_HANDOFF = "pearconnect.bluetooth.handoff"
PKT_PEAR_AIRDROP_OFFER = "pearconnect.airdrop.offer"
PKT_PEAR_AIRDROP_RESP = "pearconnect.airdrop.response"
PKT_PEAR_FILESYNC_MANIFEST = "pearconnect.filesync.manifest"
PKT_PEAR_FILESYNC_GET = "pearconnect.filesync.get"
PKT_PEAR_FILESYNC_PUT = "pearconnect.filesync.put"
PKT_PEAR_FILESYNC_DEL = "pearconnect.filesync.delete"
PKT_PEAR_SMS_SYNC = "pearconnect.sms.sync"
PKT_PEAR_CALLLOG = "pearconnect.calllog"
PKT_PEAR_CALLLOG_REQ = "pearconnect.calllog.request"
PKT_PEAR_NOTIF_DISMISS = "pearconnect.notification.dismiss"
PKT_PEAR_PHONE_TOGGLE = "pearconnect.phone.toggle"
PKT_PEAR_PHONE_CAPS = "pearconnect.phone.capabilities"
PKT_PEAR_MEDIA_CONFIG = "pearconnect.media.config"
PKT_PEAR_PHONE_AUDIO_CTRL = "pearconnect.phone_audio.control"
PKT_PEAR_PHONE_AUDIO = "pearconnect.phone_audio.audio"

PHONE_TOGGLES = ("hotspot", "wifi", "bluetooth", "mobile_data", "flashlight", "dnd", "airplane",
                 "sensors_off", "camera_access", "mic_access")
PHONE_ACTIONS = ("lock", "screenshot", "notifications", "quick_settings", "home", "back",
                 "recents", "power_dialog")
DEFAULT_MEDIA_PREFS = {
    "camera": True, "lens": "back", "resolution": "1280x720", "fps": 30,
    "mic": True, "phone_audio": False, "always_listed": True,
}

INCOMING_CAPABILITIES = [
    PKT_PAIR,
    PKT_PING,
    PKT_BATTERY,
    PKT_CONNECTIVITY,
    PKT_SHARE,
    PKT_CLIPBOARD,
    PKT_CLIPBOARD_CONNECT,
    PKT_NOTIFICATION,
    PKT_MPRIS,
    PKT_MPRIS_REQUEST,
    PKT_SMS_MESSAGES,
    PKT_TELEPHONY,
    PKT_RUNCOMMAND_REQUEST,
    PKT_MOUSEPAD,
    PKT_LOCK,
    PKT_PEAR_IDENTITY,
    PKT_PEAR_MESH,
    PKT_PEAR_HEALTH,
    PKT_PEAR_HEALTH_REQ,
    PKT_PEAR_CAMERA_CTRL,
    PKT_PEAR_CAMERA_FRAME,
    PKT_PEAR_MIC_CTRL,
    PKT_PEAR_MIC_AUDIO,
    PKT_PEAR_WIFI_SYNC,
    PKT_PEAR_WIFI_HOTSPOT,
    PKT_PEAR_BT_HANDOFF,
    PKT_PEAR_AIRDROP_OFFER,
    PKT_PEAR_AIRDROP_RESP,
    PKT_PEAR_FILESYNC_MANIFEST,
    PKT_PEAR_FILESYNC_GET,
    PKT_PEAR_FILESYNC_PUT,
    PKT_PEAR_FILESYNC_DEL,
    PKT_PEAR_SMS_SYNC,
    PKT_PEAR_CALLLOG,
    PKT_PEAR_PHONE_TOGGLE,
    PKT_PEAR_PHONE_CAPS,
    PKT_PEAR_PHONE_AUDIO,
    PKT_PEAR_PHONE_AUDIO_CTRL,
]

OUTGOING_CAPABILITIES = [
    PKT_PEAR_NOTIFICATION_OPEN,
    PKT_PAIR,
    PKT_PING,
    PKT_BATTERY,
    PKT_CONNECTIVITY,
    PKT_SHARE,
    PKT_CLIPBOARD,
    PKT_CLIPBOARD_CONNECT,
    PKT_NOTIFICATION,
    PKT_NOTIFICATION_REPLY,
    PKT_NOTIFICATION_ACTION,
    PKT_FINDMYPHONE,
    PKT_MPRIS,
    PKT_MPRIS_REQUEST,
    PKT_SMS_REQUEST,
    PKT_SMS_REQUEST_CONVERSATIONS,
    PKT_SMS_REQUEST_CONVERSATION,
    PKT_RUNCOMMAND,
    PKT_LOCK,
    PKT_PEAR_IDENTITY,
    PKT_PEAR_MESH,
    PKT_PEAR_HEALTH,
    PKT_PEAR_HEALTH_REQ,
    PKT_PEAR_CAMERA_CTRL,
    PKT_PEAR_MIC_CTRL,
    PKT_PEAR_WIFI_SYNC,
    PKT_PEAR_WIFI_HOTSPOT,
    PKT_PEAR_BT_HANDOFF,
    PKT_PEAR_AIRDROP_OFFER,
    PKT_PEAR_AIRDROP_RESP,
    PKT_PEAR_FILESYNC_MANIFEST,
    PKT_PEAR_FILESYNC_GET,
    PKT_PEAR_FILESYNC_PUT,
    PKT_PEAR_FILESYNC_DEL,
    PKT_PEAR_SMS_SYNC,
    PKT_PEAR_CALLLOG_REQ,
    PKT_PEAR_NOTIF_DISMISS,
    PKT_PEAR_PHONE_TOGGLE,
    PKT_PEAR_MEDIA_CONFIG,
    PKT_PEAR_PHONE_AUDIO_CTRL,
]


def default_settings() -> dict[str, Any]:
    return {
        "device_name": pretty_hostname(),
        "auto_pair_same_network": True,
        "auto_pair_pear_id": True,
        "auto_accept_airdrop_trusted": True,
        "auto_wifi_sync": True,
        "auto_bluetooth_pair": True,
        "bluetooth_proximity_popups": True,
        "clipboard_sync": True,
        "notifications_sync": True,
        "sms_sync": True,
        "calllog_sync": True,
        "filesync_enabled": True,
        "filesync_folder": str(Path.home() / "PearSync"),
        "downloads_folder": str(Path.home() / "Downloads"),
        "relay_url": "",
        "relay_enabled": True,
        "mesh_enabled": True,
        "bluetooth_fallback": True,
        "camera_resolution": "1280x720",
        "camera_fps": 30,
        "mic_enabled": True,
    }


def load_settings() -> dict[str, Any]:
    cfg = default_settings()
    try:
        data = json.loads(SETTINGS_FILE.read_text(encoding="utf-8"))
        if isinstance(data, dict):
            cfg.update(data)
    except (OSError, ValueError):
        pass
    return cfg


def save_settings(cfg: dict[str, Any]) -> dict[str, Any]:
    merged = default_settings()
    merged.update(cfg)
    CONFIG_DIR.mkdir(parents=True, exist_ok=True)
    tmp = SETTINGS_FILE.with_suffix(".tmp")
    tmp.write_text(json.dumps(merged, indent=2), encoding="utf-8")
    os.replace(tmp, SETTINGS_FILE)
    return merged


def pretty_hostname() -> str:
    try:
        r = subprocess.run(
            ["hostnamectl", "--pretty"],
            capture_output=True,
            text=True,
            timeout=3,
        )
        if r.returncode == 0 and r.stdout.strip():
            return r.stdout.strip()
    except OSError:
        pass
    return socket.gethostname() or "pearOS"


def get_or_create_device_id() -> str:
    CONFIG_DIR.mkdir(parents=True, exist_ok=True)
    if DEVICE_ID_FILE.exists():
        val = DEVICE_ID_FILE.read_text(encoding="utf-8").strip()
        if val:
            return val
    # Generate a KDE Connect compatible alphanumeric device ID (32 hex chars)
    val = uuid.uuid4().hex
    DEVICE_ID_FILE.write_text(val + "\n", encoding="utf-8")
    return val


def pear_id_hash() -> str:
    """Return a non-reversible fingerprint of the signed-in Pear ID account (if any)."""
    try:
        import sys
        parent = str(Path(__file__).resolve().parent.parent)
        if parent not in sys.path:
            sys.path.insert(0, parent)
        import account_core as ac
        tok = ac.get_token()
        if not tok:
            return ""
        return hashlib.sha256(("pearconnect-id:" + tok).encode("utf-8")).hexdigest()[:24]
    except Exception:
        return ""


def ensure_tls_certs(device_id: str) -> tuple[Path, Path]:
    """Ensure self-signed ECDSA/RSA X.509 certificate and private key exist."""
    CERTS_DIR.mkdir(parents=True, exist_ok=True)
    cert_path = CERTS_DIR / "cert.pem"
    key_path = CERTS_DIR / "key.pem"
    if cert_path.exists() and key_path.exists():
        return cert_path, key_path
    cmd = [
        "openssl", "req", "-x509", "-newkey", "ec",
        "-pkeyopt", "ec_paramgen_curve:prime256v1",
        "-keyout", str(key_path),
        "-out", str(cert_path),
        "-days", "3650",
        "-nodes",
        "-subj", f"/CN={device_id}/O=pearOS/OU=PearConnect",
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
    if res.returncode != 0:
        # Fallback to RSA 2048 if EC fails on older openssl
        cmd = [
            "openssl", "req", "-x509", "-newkey", "rsa:2048",
            "-keyout", str(key_path),
            "-out", str(cert_path),
            "-days", "3650",
            "-nodes",
            "-subj", f"/CN={device_id}/O=pearOS/OU=PearConnect",
        ]
        res2 = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
        if res2.returncode != 0:
            raise RuntimeError(f"Failed to generate PearConnect TLS cert: {res2.stderr}")
    os.chmod(key_path, 0o600)
    os.chmod(cert_path, 0o644)
    return cert_path, key_path


def cert_fingerprint_from_der(der: bytes) -> str:
    return hashlib.sha256(der).hexdigest()


def cert_fingerprint_from_pem(cert_path: Path) -> str:
    data = cert_path.read_text(encoding="utf-8")
    der = ssl.PEM_cert_to_DER_cert(data)
    return cert_fingerprint_from_der(der)


def pairing_verification_code(local_fp: str, remote_fp: str) -> str:
    """Deterministic 6-digit Apple-style verification code from both cert fingerprints."""
    pair = "".join(sorted([local_fp.lower(), remote_fp.lower()]))
    digest = hashlib.sha256(pair.encode("utf-8")).digest()
    num = int.from_bytes(digest[:4], "big") % 1_000_000
    return f"{num:06d}"


def build_packet(pkt_type: str, body: dict[str, Any] | None = None,
                 payload_size: int | None = None,
                 payload_info: dict[str, Any] | None = None) -> dict[str, Any]:
    pkt: dict[str, Any] = {
        "id": int(time.time() * 1000),
        "type": pkt_type,
        "body": body or {},
    }
    if payload_size is not None:
        pkt["payloadSize"] = payload_size
    if payload_info is not None:
        pkt["payloadTransferInfo"] = payload_info
    return pkt


def encode_packet(pkt: dict[str, Any]) -> bytes:
    return (json.dumps(pkt, separators=(",", ":")) + "\n").encode("utf-8")


def decode_packet(raw: bytes | str) -> dict[str, Any] | None:
    try:
        if isinstance(raw, bytes):
            raw = raw.decode("utf-8", errors="replace")
        raw = raw.strip()
        if not raw:
            return None
        obj = json.loads(raw)
        if isinstance(obj, dict) and "type" in obj:
            obj.setdefault("body", {})
            return obj
    except (ValueError, TypeError):
        return None
    return None


def make_identity_packet(device_id: str, device_name: str, tcp_port: int = 1716) -> dict[str, Any]:
    return build_packet(
        PKT_IDENTITY,
        {
            "deviceId": device_id,
            "deviceName": device_name,
            "deviceType": "desktop",
            "protocolVersion": PROTOCOL_VERSION,
            "tcpPort": tcp_port,
            "incomingCapabilities": INCOMING_CAPABILITIES,
            "outgoingCapabilities": OUTGOING_CAPABILITIES,
            "pearConnect": True,
            "pearConnectVersion": "1.0",
        },
    )


@dataclass
class DeviceRecord:
    device_id: str
    name: str
    device_type: str = "phone"
    paired: bool = False
    trusted_auto: bool = False
    cert_fingerprint: str = ""
    pear_id_fp: str = ""
    lan_ip: str = ""
    lan_port: int = 1716
    mesh_ips: list[str] = field(default_factory=list)
    wg_pubkey: str = ""
    wg_endpoint: str = ""
    relay_url: str = ""
    relay_room: str = ""
    relay_secret: str = ""
    bt_mac: str = ""
    capabilities_in: list[str] = field(default_factory=list)
    capabilities_out: list[str] = field(default_factory=list)
    last_seen: float = 0.0
    last_transport: str = ""
    pear_connect: bool = False
    model: str = ""
    os_version: str = ""
    hotspot_ssid: str = ""
    hotspot_psk: str = ""
    media_prefs: dict[str, Any] = field(default_factory=dict)
    phone_caps: dict[str, Any] = field(default_factory=dict)
    phone_state: dict[str, Any] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> "DeviceRecord":
        valid = {k: v for k, v in data.items() if k in cls.__dataclass_fields__}
        return cls(**valid)


class DeviceRegistry:
    """Persistent paired & discovered device registry."""

    def __init__(self, path: Path = DEVICES_FILE):
        self.path = path
        self.devices: dict[str, DeviceRecord] = {}
        self.load()

    def load(self) -> None:
        self.devices.clear()
        try:
            raw = json.loads(self.path.read_text(encoding="utf-8"))
            if isinstance(raw, dict):
                for did, item in raw.items():
                    if isinstance(item, dict):
                        item.setdefault("device_id", did)
                        self.devices[did] = DeviceRecord.from_dict(item)
        except (OSError, ValueError):
            pass

    def save(self) -> None:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        payload = {did: rec.to_dict() for did, rec in self.devices.items()}
        tmp = self.path.with_suffix(".tmp")
        tmp.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        os.chmod(tmp, 0o600)  # holds relay secrets and remembered hotspot passwords
        os.replace(tmp, self.path)

    def get(self, device_id: str) -> DeviceRecord | None:
        return self.devices.get(device_id)

    def upsert(self, rec: DeviceRecord) -> DeviceRecord:
        self.devices[rec.device_id] = rec
        self.save()
        return rec

    def mark_paired(self, device_id: str, cert_fp: str = "", auto: bool = False) -> DeviceRecord | None:
        rec = self.devices.get(device_id)
        if not rec:
            return None
        rec.paired = True
        rec.trusted_auto = auto or rec.trusted_auto
        if cert_fp:
            rec.cert_fingerprint = cert_fp
        if not rec.relay_room:
            rec.relay_room = hashlib.sha256(
                f"pearconnect-room:{device_id}".encode("utf-8")
            ).hexdigest()[:24]
        if not rec.relay_secret:
            rec.relay_secret = uuid.uuid4().hex
        self.save()
        return rec

    def unpair(self, device_id: str) -> None:
        rec = self.devices.get(device_id)
        if rec:
            rec.paired = False
            rec.trusted_auto = False
            rec.relay_secret = ""
            self.save()

    def paired_devices(self) -> list[DeviceRecord]:
        return [d for d in self.devices.values() if d.paired]
