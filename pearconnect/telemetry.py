"""Device Health Metrics, Notifications Mirroring, SMS Sync, Clipboard & MPRIS."""

from __future__ import annotations

import json
import os
import shutil
import sqlite3
import subprocess
import time
from pathlib import Path
from typing import Any, Awaitable, Callable

from .protocol import DATA_DIR

MESSAGES_DB = DATA_DIR / "messages.db"
CALLLOG_DB = DATA_DIR / "calllog.db"


def collect_local_health() -> dict[str, Any]:
    """Collect local pearOS system health metrics to share with paired devices."""
    # RAM from /proc/meminfo
    mem_total_mb = 0
    mem_avail_mb = 0
    try:
        for line in Path("/proc/meminfo").read_text(encoding="utf-8").splitlines():
            if line.startswith("MemTotal:"):
                mem_total_mb = int(line.split()[1]) // 1024
            elif line.startswith("MemAvailable:"):
                mem_avail_mb = int(line.split()[1]) // 1024
    except OSError:
        pass
    mem_used_mb = max(0, mem_total_mb - mem_avail_mb)

    # Disk usage for $HOME
    du = shutil.disk_usage(Path.home())
    storage_total_gb = round(du.total / (1024 ** 3), 1)
    storage_used_gb = round(du.used / (1024 ** 3), 1)

    # Battery if laptop
    bat_pct = -1
    charging = False
    bat_temp = None
    for bat in Path("/sys/class/power_supply").glob("BAT*"):
        try:
            bat_pct = int((bat / "capacity").read_text().strip())
            st = (bat / "status").read_text().strip().lower()
            charging = st in ("charging", "full")
            tfile = bat / "temp"
            if tfile.exists():
                bat_temp = round(int(tfile.read_text().strip()) / 10.0, 1)
            break
        except (OSError, ValueError):
            pass

    # CPU thermal
    cpu_temp = None
    for tz in sorted(Path("/sys/class/thermal").glob("thermal_zone*/temp")):
        try:
            val = int(tz.read_text().strip())
            c = val / 1000.0 if val > 200 else float(val)
            if 5.0 <= c <= 125.0:
                cpu_temp = round(c, 1)
                break
        except (OSError, ValueError):
            pass

    return {
        "batteryLevel": bat_pct,
        "charging": charging,
        "batteryTempC": bat_temp,
        "cpuTempC": cpu_temp,
        "ramTotalMb": mem_total_mb,
        "ramUsedMb": mem_used_mb,
        "storageTotalGb": storage_total_gb,
        "storageUsedGb": storage_used_gb,
        "ts": int(time.time() * 1000),
    }


def normalize_health_payload(device_id: str, pkt_type: str, body: dict[str, Any],
                             prev: dict[str, Any] | None = None) -> dict[str, Any]:
    """Merge standard KDE Connect battery/connectivity packets & PearConnect health metrics."""
    out = dict(prev or {
        "device_id": device_id,
        "battery_level": None,
        "is_charging": False,
        "battery_health": "Good",
        "battery_temp_c": None,
        "cpu_temp_c": None,
        "voltage_mv": None,
        "current_ma": None,
        "wattage_w": None,
        "cycle_count": None,
        "ram_total_mb": None,
        "ram_used_mb": None,
        "storage_total_gb": None,
        "storage_used_gb": None,
        "network_type": "",
        "signal_strength": None,
        "signal_dbm": None,
        "wifi_ssid": "",
        "uptime_sec": None,
        "updated_at": 0.0,
    })
    out["updated_at"] = time.time()

    if pkt_type == "kdeconnect.battery":
        if "currentCharge" in body:
            out["battery_level"] = body["currentCharge"]
        if "isCharging" in body:
            out["is_charging"] = bool(body["isCharging"])
        return out

    if pkt_type == "kdeconnect.connectivity_report":
        sig = body.get("signalStrengths") or {}
        if isinstance(sig, dict) and sig:
            first_key = next(iter(sig))
            entry = sig[first_key] or {}
            out["network_type"] = entry.get("networkType") or first_key
            out["signal_strength"] = entry.get("signalStrength")
        return out

    # Full PearConnect telemetry packet (`pearconnect.health`)
    mapping = {
        "batteryLevel": "battery_level",
        "isCharging": "is_charging",
        "batteryHealth": "battery_health",
        "batteryTempC": "battery_temp_c",
        "cpuTempC": "cpu_temp_c",
        "voltageMv": "voltage_mv",
        "currentMa": "current_ma",
        "wattageW": "wattage_w",
        "cycleCount": "cycle_count",
        "ramTotalMb": "ram_total_mb",
        "ramUsedMb": "ram_used_mb",
        "storageTotalGb": "storage_total_gb",
        "storageUsedGb": "storage_used_gb",
        "networkType": "network_type",
        "signalStrength": "signal_strength",
        "signalDbm": "signal_dbm",
        "wifiSsid": "wifi_ssid",
        "uptimeSec": "uptime_sec",
    }
    for src, dst in mapping.items():
        if src in body and body[src] is not None:
            out[dst] = body[src]
    return out


class NotificationStore:
    """Tracks mirrored phone notifications and posts them on desktop."""

    def __init__(self, max_items: int = 100):
        self.max_items = max_items
        # device_id -> [notif_dict]
        self.by_device: dict[str, list[dict[str, Any]]] = {}

    def ingest(self, device_id: str, device_name: str, body: dict[str, Any],
               show_desktop_popup: bool = True) -> dict[str, Any] | None:
        nid = str(body.get("id", ""))
        if not nid:
            return None
        items = self.by_device.setdefault(device_id, [])
        if body.get("isCancel"):
            self.by_device[device_id] = [n for n in items if n["id"] != nid]
            return {"id": nid, "cancelled": True, "device_id": device_id}

        entry = {
            "id": nid,
            "device_id": device_id,
            "device_name": device_name,
            "app_name": str(body.get("appName") or "Phone"),
            "title": str(body.get("title") or ""),
            "text": str(body.get("text") or ""),
            "reply_id": str(body.get("requestReplyId") or ""),
            "dismissable": bool(body.get("isClearable", True)),
            "silent": bool(body.get("silent", False)),
            "ts": int(body.get("time") or time.time() * 1000),
            "actions": list(body.get("actions") or []),
            "package": str(body.get("package") or ""),
            "icon_png": str(body.get("iconPng") or ""),
        }
        items = [n for n in items if n["id"] != nid]
        items.insert(0, entry)
        self.by_device[device_id] = items[: self.max_items]
        if show_desktop_popup and not entry["silent"]:
            self._desktop_notify(entry)
        return entry

    def dismiss(self, device_id: str, notif_id: str) -> None:
        if device_id in self.by_device:
            self.by_device[device_id] = [n for n in self.by_device[device_id] if n["id"] != notif_id]

    def list_for_device(self, device_id: str) -> list[dict[str, Any]]:
        return list(self.by_device.get(device_id, []))

    @staticmethod
    def _desktop_notify(entry: dict[str, Any]) -> None:
        try:
            from gi.repository import Gio, GLib
            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            title = f"{entry['app_name']}: {entry['title']}" if entry["title"] else entry["app_name"]
            bus.call(
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "Notify",
                GLib.Variant(
                    "(susssasa{sv}i)",
                    (
                        "PearConnect",
                        0,
                        "xyz.pearos.PearConnect",
                        title,
                        entry["text"],
                        [],
                        {"transient": GLib.Variant("b", False)},
                        5000,
                    ),
                ),
                None,
                0,
                2000,
                None,
                None,
            )
        except Exception:
            pass


class SmsStore:
    """SQLite-backed SMS/Messages conversation store for Apple Messages-style view."""

    def __init__(self, db_path: Path = MESSAGES_DB):
        self.db_path = db_path
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self._init_db()

    def _conn(self) -> sqlite3.Connection:
        c = sqlite3.connect(str(self.db_path))
        c.row_factory = sqlite3.Row
        return c

    def _init_db(self) -> None:
        with self._conn() as c:
            c.execute(
                """
                CREATE TABLE IF NOT EXISTS sms_messages (
                    device_id TEXT NOT NULL,
                    thread_id TEXT NOT NULL,
                    msg_id TEXT NOT NULL,
                    address TEXT NOT NULL,
                    contact_name TEXT DEFAULT '',
                    body TEXT NOT NULL,
                    date_ms INTEGER NOT NULL,
                    msg_type INTEGER NOT NULL DEFAULT 1,
                    is_read INTEGER NOT NULL DEFAULT 1,
                    PRIMARY KEY (device_id, msg_id)
                )
                """
            )
            c.execute(
                "CREATE INDEX IF NOT EXISTS idx_sms_thread ON sms_messages(device_id, thread_id, date_ms)"
            )

    def ingest_messages(self, device_id: str, messages: list[dict[str, Any]]) -> int:
        if not messages:
            return 0
        count = 0
        with self._conn() as c:
            for m in messages:
                addrs = m.get("addresses") or []
                addr = (
                    addrs[0].get("address", "") if addrs and isinstance(addrs[0], dict)
                    else str(m.get("address") or "Unknown")
                )
                cname = str(m.get("contactName") or m.get("sender") or "")
                tid = str(m.get("thread_id") or m.get("threadId") or addr)
                mid = str(m.get("_id") or m.get("id") or f"{tid}:{m.get('date')}:{hash(m.get('body', ''))}")
                body = str(m.get("body") or "")
                date_ms = int(m.get("date") or time.time() * 1000)
                mtype = int(m.get("type") or 1)  # 1=incoming, 2=outgoing
                is_read = int(m.get("read", 1))
                c.execute(
                    """
                    INSERT OR REPLACE INTO sms_messages
                    (device_id, thread_id, msg_id, address, contact_name, body, date_ms, msg_type, is_read)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                    """,
                    (device_id, tid, mid, addr, cname, body, date_ms, mtype, is_read),
                )
                count += 1
                if mtype == 2 and not mid.startswith("pending:"):
                    # The phone echoed back a text we sent from the desktop: drop its placeholder.
                    c.execute(
                        "DELETE FROM sms_messages WHERE device_id = ? AND msg_id LIKE 'pending:%' AND body = ?",
                        (device_id, body),
                    )
        return count

    def list_conversations(self, device_id: str) -> list[dict[str, Any]]:
        with self._conn() as c:
            # Latest message per thread (body/address from that row), plus name and unread count.
            rows = c.execute(
                """
                SELECT m.thread_id, m.address, m.body, m.msg_type, m.date_ms AS last_date_ms,
                       (SELECT MAX(contact_name) FROM sms_messages n
                         WHERE n.device_id = m.device_id AND n.thread_id = m.thread_id) AS contact_name,
                       (SELECT COUNT(*) FROM sms_messages u
                         WHERE u.device_id = m.device_id AND u.thread_id = m.thread_id
                           AND u.is_read = 0 AND u.msg_type = 1) AS unread
                FROM sms_messages m
                WHERE m.device_id = ?
                  AND m.date_ms = (SELECT MAX(date_ms) FROM sms_messages x
                                    WHERE x.device_id = m.device_id AND x.thread_id = m.thread_id)
                GROUP BY m.thread_id
                ORDER BY last_date_ms DESC
                """,
                (device_id,),
            ).fetchall()
        return [dict(r) for r in rows]

    def get_thread(self, device_id: str, thread_id: str, limit: int = 200) -> list[dict[str, Any]]:
        with self._conn() as c:
            rows = c.execute(
                """
                SELECT * FROM (
                    SELECT thread_id, msg_id, address, contact_name, body, date_ms, msg_type, is_read
                    FROM sms_messages
                    WHERE device_id = ? AND thread_id = ?
                    ORDER BY date_ms DESC
                    LIMIT ?
                ) ORDER BY date_ms ASC
                """,
                (device_id, thread_id, limit),
            ).fetchall()
        return [dict(r) for r in rows]


def set_system_clipboard(text: str) -> None:
    if not text:
        return
    if shutil.which("wl-copy"):
        try:
            subprocess.Popen(["wl-copy"], stdin=subprocess.PIPE).communicate(text.encode("utf-8"), timeout=2)
            return
        except Exception:
            pass
    try:
        from gi.repository import Gdk
        disp = Gdk.Display.get_default()
        if disp:
            disp.get_clipboard().set(text)
    except Exception:
        pass


CALL_TYPES = {1: "incoming", 2: "outgoing", 3: "missed", 4: "voicemail", 5: "rejected", 6: "blocked", 7: "answered_elsewhere"}


class CallLogStore:
    """Append-only phone call history. Rows are never deleted when the phone's log is cleared."""

    def __init__(self, db_path: Path = CALLLOG_DB):
        self.db_path = db_path
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        with self._conn() as c:
            c.execute(
                """
                CREATE TABLE IF NOT EXISTS calls (
                    device_id TEXT NOT NULL,
                    date_ms INTEGER NOT NULL,
                    number TEXT NOT NULL,
                    name TEXT NOT NULL DEFAULT '',
                    duration INTEGER NOT NULL DEFAULT 0,
                    call_type INTEGER NOT NULL DEFAULT 1,
                    PRIMARY KEY (device_id, date_ms, number)
                )
                """
            )

    def _conn(self) -> sqlite3.Connection:
        c = sqlite3.connect(str(self.db_path))
        c.row_factory = sqlite3.Row
        return c

    def ingest(self, device_id: str, calls: list[dict[str, Any]]) -> int:
        """Insert new calls; refresh name/duration/type of known ones. Returns rows newly added."""
        added = 0
        with self._conn() as c:
            for k in calls:
                try:
                    row = (device_id, int(k["date"]), str(k.get("number") or ""), str(k.get("name") or ""),
                           int(k.get("duration") or 0), int(k.get("type") or 1))
                except (KeyError, TypeError, ValueError):
                    continue
                cur = c.execute("INSERT OR IGNORE INTO calls VALUES (?, ?, ?, ?, ?, ?)", row)
                if cur.rowcount:
                    added += 1
                else:
                    c.execute(
                        "UPDATE calls SET name = CASE WHEN ? != '' THEN ? ELSE name END, duration = ?, call_type = ? "
                        "WHERE device_id = ? AND date_ms = ? AND number = ?",
                        (row[3], row[3], row[4], row[5], device_id, row[1], row[2]),
                    )
        return added

    def latest(self, device_id: str) -> int:
        with self._conn() as c:
            r = c.execute("SELECT MAX(date_ms) FROM calls WHERE device_id = ?", (device_id,)).fetchone()
        return int(r[0] or 0)

    def list(self, device_id: str = "", limit: int = 500, query: str = "") -> list[dict[str, Any]]:
        sql, args = "SELECT * FROM calls WHERE 1=1", []
        if device_id:
            sql += " AND device_id = ?"; args.append(device_id)
        if query:
            sql += " AND (number LIKE ? OR name LIKE ?)"; args += [f"%{query}%"] * 2
        sql += " ORDER BY date_ms DESC LIMIT ?"; args.append(max(1, min(int(limit), 100_000)))
        with self._conn() as c:
            rows = c.execute(sql, args).fetchall()
        return [{**dict(r), "kind": CALL_TYPES.get(r["call_type"], "other")} for r in rows]
