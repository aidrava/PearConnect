"""Interactive desktop notifications for mirrored phone notifications, messages and calls.

Uses org.freedesktop.Notifications directly so popups can carry action buttons and, on KDE Plasma,
an inline reply field (the `inline-reply` action + `NotificationReplied` signal). Button presses are
delivered back to the daemon's asyncio loop through `on_event(kind, ctx, value)`.
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import logging
from pathlib import Path
from typing import Any, Callable

LOGGER = logging.getLogger("pearconnect.notify")
ICON_DIR = Path.home() / ".cache" / "pearconnect" / "icons"
_IFACE = "org.freedesktop.Notifications"
_PATH = "/org/freedesktop/Notifications"


class DesktopNotifier:
    def __init__(self, on_event: Callable[[str, dict[str, Any], str], Any]):
        self.on_event = on_event
        self.loop: asyncio.AbstractEventLoop | None = None
        self._bus = None
        self._ids: dict[str, int] = {}               # tag -> server notification id
        self._ctx: dict[int, tuple[str, dict[str, Any]]] = {}  # server id -> (tag, context)
        self._caps: set[str] = set()

    def start(self, loop: asyncio.AbstractEventLoop) -> None:
        self.loop = loop
        try:
            import gi
            gi.require_version("Gio", "2.0")
            from gi.repository import Gio, GLib
            self._GLib = GLib
            self._bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            for member in ("ActionInvoked", "NotificationReplied", "NotificationClosed"):
                # Delivered on the GLib main loop the daemon already runs for its own D-Bus service.
                self._bus.signal_subscribe(None, _IFACE, member, _PATH, None, 0, self._on_signal, None)
            caps = self._bus.call_sync(_IFACE, _PATH, _IFACE, "GetCapabilities", None, None, 0, 2000, None)
            self._caps = set(caps.unpack()[0])
        except Exception:
            LOGGER.warning("Desktop notifications unavailable", exc_info=True)
            self._bus = None

    @property
    def supports_inline_reply(self) -> bool:
        return "inline-reply" in self._caps

    def show(self, tag: str, summary: str, body: str, *, actions: list[tuple[str, str]] | None = None,
             icon_png_b64: str = "", app_name: str = "PearConnect", urgency: int = 1,
             timeout_ms: int = -1, reply_placeholder: str = "", category: str = "",
             context: dict[str, Any] | None = None) -> None:
        if not self._bus:
            return
        GLib = self._GLib
        flat: list[str] = []
        acts = list(actions or [])
        if not any(k == "default" for k, _ in acts):
            # every popup is clickable: Plasma only reacts to a click when "default" is offered
            # (an empty label keeps it out of the button row)
            acts.insert(0, ("default", ""))
        for key, label in acts:
            if key == "inline-reply" and not self.supports_inline_reply:
                continue
            flat += [key, label]
        hints: dict[str, Any] = {
            "urgency": GLib.Variant("y", urgency),
            "desktop-entry": GLib.Variant("s", "xyz.pearos.PearConnect"),
        }
        if category:
            hints["category"] = GLib.Variant("s", category)
        if reply_placeholder:
            hints["x-kde-reply-placeholder-text"] = GLib.Variant("s", reply_placeholder)
        icon_path = self._icon_file(icon_png_b64)
        if icon_path:
            hints["image-path"] = GLib.Variant("s", icon_path)
        try:
            res = self._bus.call_sync(
                _IFACE, _PATH, _IFACE, "Notify",
                GLib.Variant("(susssasa{sv}i)", (
                    app_name, self._ids.get(tag, 0), "xyz.pearos.PearConnect",
                    summary, GLib.markup_escape_text(body), flat, hints, timeout_ms,
                )),
                GLib.VariantType.new("(u)"), 0, 3000, None,
            )
            nid = int(res.unpack()[0])
            old = self._ids.get(tag)
            if old and old != nid:
                self._ctx.pop(old, None)
            self._ids[tag] = nid
            self._ctx[nid] = (tag, dict(context or {}))
        except Exception:
            LOGGER.warning("Desktop notification failed", exc_info=True)

    def close(self, tag: str) -> None:
        nid = self._ids.pop(tag, None)
        if not nid or not self._bus:
            return
        self._ctx.pop(nid, None)
        try:
            self._bus.call_sync(_IFACE, _PATH, _IFACE, "CloseNotification",
                                self._GLib.Variant("(u)", (nid,)), None, 0, 2000, None)
        except Exception:
            pass

    def close_prefix(self, prefix: str) -> None:
        for tag in [t for t in self._ids if t.startswith(prefix)]:
            self.close(tag)

    # ------------------------------------------------------------------ internals

    def _on_signal(self, _conn, _sender, _path, _iface, member, params, _data) -> None:
        args = params.unpack()
        nid = int(args[0])
        entry = self._ctx.get(nid)
        if member == "NotificationClosed":
            if entry:
                self._ctx.pop(nid, None)
                if self._ids.get(entry[0]) == nid:
                    self._ids.pop(entry[0], None)
            return
        if not entry or not self.loop:
            return
        kind = "reply" if member == "NotificationReplied" else "action"
        value = str(args[1])
        self.loop.call_soon_threadsafe(self._dispatch, kind, entry[1], value)

    def _dispatch(self, kind: str, ctx: dict[str, Any], value: str) -> None:
        res = self.on_event(kind, ctx, value)
        if asyncio.iscoroutine(res):
            asyncio.ensure_future(res)

    @staticmethod
    def _icon_file(png_b64: str) -> str:
        if not png_b64:
            return ""
        try:
            raw = base64.b64decode(png_b64)
            ICON_DIR.mkdir(parents=True, exist_ok=True)
            path = ICON_DIR / f"{hashlib.sha1(raw).hexdigest()[:16]}.png"
            if not path.exists():
                path.write_bytes(raw)
            return str(path)
        except Exception:
            return ""
