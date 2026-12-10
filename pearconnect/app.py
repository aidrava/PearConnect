"""PearConnect — Apple Continuity-inspired Desktop App for pearOS (GTK4 + Libadwaita)."""

from __future__ import annotations

import base64
import json
import os
import shutil
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("Adw", "1")
from gi.repository import Adw, Gdk, Gio, GLib, Gtk  # noqa: E402

from . import APP_ID, APP_NAME
from .cli import rpc_call as _raw_rpc_call
from .daemon import MAX_PAIRED_DEVICES as MAX_PAIRED, default_socket_path
from .media_continuity import enable_v4l2_commands


def rpc_call(method: str, params: dict[str, Any] | None = None, timeout: float = 10.0) -> Any:
    res = _raw_rpc_call(method, params, timeout=timeout)
    if isinstance(res, dict) and "ok" in res:
        if not res["ok"]:
            raise RuntimeError(res.get("error") or f"{method} failed")
        return res.get("result") if "result" in res else res
    return res


CSS = """
.pear-hero {
  border-radius: 18px;
  padding: 16px;
  background: alpha(@card_bg_color, 0.72);
  border: 1px solid alpha(@borders, 0.55);
}
.pear-bento {
  border-radius: 16px;
  padding: 14px;
  background: alpha(@card_bg_color, 0.68);
  border: 1px solid alpha(@borders, 0.45);
}
.pear-pill-badge {
  border-radius: 999px;
  padding: 3px 10px;
  font-size: 11px;
  font-weight: 700;
  background: alpha(#0A84FF, 0.16);
  color: #0A84FF;
}
.pear-pill-green {
  background: alpha(#30D158, 0.16);
  color: #30D158;
}
.pear-pill-orange {
  background: alpha(#FF9F0A, 0.18);
  color: #FF9F0A;
}
.pear-pill-gray {
  background: alpha(@window_fg_color, 0.10);
  color: alpha(@window_fg_color, 0.65);
}
.pear-action-tile {
  border-radius: 16px;
  padding: 12px 10px;
  background: alpha(@card_bg_color, 0.75);
  border: 1px solid alpha(@borders, 0.45);
}
.pear-action-tile-active {
  background: alpha(#0A84FF, 0.22);
  border-color: alpha(#0A84FF, 0.75);
  color: #0A84FF;
}
.pear-action-tile:hover {
  background: alpha(#0A84FF, 0.12);
}
.pear-dropzone {
  border-radius: 18px;
  border: 2px dashed alpha(#0A84FF, 0.45);
  background: alpha(#0A84FF, 0.06);
  padding: 24px;
}
.pear-bubble-in {
  border-radius: 16px;
  padding: 8px 12px;
  background: alpha(@window_fg_color, 0.10);
}
.pear-bubble-out {
  border-radius: 16px;
  padding: 8px 12px;
  background: #0A84FF;
  color: white;
}
.pear-msg-time { font-size: 0.78em; opacity: 0.55; margin-top: 8px; }
.pear-unread-dot { background: #0A84FF; border-radius: 99px; min-width: 9px; min-height: 9px; }
.pear-chat-header { font-weight: 700; font-size: 1.1em; }
.pear-preview-frame {
  border-radius: 18px;
  background: #111215;
  border: 1px solid alpha(white, 0.12);
}
.pear-nav-tile {
  border-radius: 7px;
  min-width: 28px;
  min-height: 28px;
  color: white;
}
.pear-nav-tile image { color: white; }
.pear-device-card {
  border-radius: 14px;
  padding: 10px 12px;
  background: alpha(@card_bg_color, 0.8);
  border: 1px solid alpha(@borders, 0.5);
}
.pear-nav-header {
  font-size: 0.78em;
  font-weight: 700;
  opacity: 0.55;
  margin: 12px 10px 4px 10px;
}
.pear-media-placeholder,
.pear-media-placeholder label {
  color: rgba(255, 255, 255, 0.92);
}
"""


def _fmt_bytes(n: int) -> str:
    val = float(max(0, n))
    for unit in ("B", "KB", "MB", "GB", "TB"):
        if val < 1024.0 or unit == "TB":
            return f"{val:.1f} {unit}" if unit != "B" else f"{int(val)} B"
        val /= 1024.0
    return f"{n} B"


def _fmt_msg_time(ms: int, long: bool = False) -> str:
    if not ms:
        return ""
    t = time.localtime(ms / 1000)
    now = time.localtime()
    if t.tm_year == now.tm_year and t.tm_yday == now.tm_yday:
        return time.strftime("Today %H:%M" if long else "%H:%M", t)
    if t.tm_year == now.tm_year and now.tm_yday - t.tm_yday == 1:
        return time.strftime("Yesterday %H:%M" if long else "Yesterday", t)
    if t.tm_year == now.tm_year and now.tm_yday - t.tm_yday < 7:
        return time.strftime("%A %H:%M" if long else "%a", t)
    return time.strftime("%d %b %Y, %H:%M" if long else "%d/%m/%y", t)


def _fmt_uptime(sec: int | None) -> str:
    if not sec:
        return "—"
    h, m = divmod(int(sec) // 60, 60)
    d, h = divmod(h, 24)
    if d:
        return f"{d}d {h}h"
    return f"{h}h {m}m"


def _ensure_daemon_running() -> bool:
    sock = default_socket_path()
    if sock.exists():
        try:
            if rpc_call("status", timeout=1.5):
                return True
        except OSError:
            pass
    installed_exe = Path.home() / ".local" / "bin" / "pearconnectd"
    source_exe = Path(__file__).resolve().parent.parent / "pearconnectd"
    exe = installed_exe if installed_exe.exists() else source_exe
    cmd = [str(exe)] if exe.exists() else [sys.executable, "-m", "pearconnect.daemon"]
    try:
        subprocess.Popen(cmd, start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    except OSError:
        return False
    for _ in range(25):
        time.sleep(0.15)
        try:
            if rpc_call("status", timeout=1.0):
                return True
        except OSError:
            continue
    return False


# (section, [(page name, title, icon, tile colour)]) — see docs/ui-spec.md
NAV: list[tuple[str, list[tuple[str, str, str, str]]]] = [
    ("", [("overview", "Home", "go-home-symbolic", "#8E8E93")]),
    ("Communicate", [
        ("messages", "Messages", "mail-message-new-symbolic", "#30D158"),
        ("calls", "Calls", "call-start-symbolic", "#30D158"),
        ("notifications", "Notifications", "preferences-system-notifications-symbolic", "#FF453A"),
    ]),
    ("Share", [
        ("peardrop", "PearDrop", "document-send-symbolic", "#0A84FF"),
        ("pearsync", "PearSync", "emblem-synchronizing-symbolic", "#5E5CE6"),
        ("clipboard", "Clipboard", "edit-paste-symbolic", "#64D2FF"),
    ]),
    ("Continuity", [
        ("camera", "Camera & Mic", "camera-web-symbolic", "#FF9F0A"),
        ("sound", "Phone Sound", "audio-speakers-symbolic", "#FF375F"),
        ("controls", "Phone Controls", "preferences-other-symbolic", "#8E8E93"),
        ("network", "Network & Bluetooth", "network-wireless-symbolic", "#0A84FF"),
    ]),
    ("", [("settings", "Settings", "preferences-system-symbolic", "#8E8E93")]),
]
# Old tab names (--tab=…, daemon popups) → new pages.
PAGE_ALIASES = {"files": "peardrop", "media": "camera", "netbt": "network"}
OFFLINE_MSG = "Phone is offline. Plug it in over USB or join the same Wi-Fi."


class PearConnectWindow(Adw.ApplicationWindow):
    """Main Apple Continuity-inspired PearConnect desktop window."""

    def __init__(self, app: Adw.Application, initial_tab: str = "overview"):
        super().__init__(application=app, title=APP_NAME, icon_name=APP_ID)
        self.set_default_size(1060, 740)
        self.selected_device_id: str = ""
        self.devices_cache: list[dict[str, Any]] = []
        self.status_cache: dict[str, Any] = {}
        self.selected_thread_id: str = ""
        self.selected_thread_addr: str = ""
        self.busy_settings = False

        self.toasts = Adw.ToastOverlay()
        self.split = Adw.NavigationSplitView()
        self.split.set_min_sidebar_width(270)
        self.split.set_max_sidebar_width(320)
        self._page_titles: dict[str, str] = {}

        # ---- Sidebar: device card, categorised navigation, settings
        sb_page = Adw.NavigationPage(title=APP_NAME)
        sb_tv = Adw.ToolbarView()
        sb_hb = Adw.HeaderBar()
        refresh_btn = Gtk.Button(icon_name="view-refresh-symbolic", tooltip_text="Look for devices")
        refresh_btn.connect("clicked", lambda *_: self._async_rpc("refresh", {}, lambda *_: self.reload_all()))
        sb_hb.pack_end(refresh_btn)
        sb_tv.add_top_bar(sb_hb)

        sb_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4,
                         margin_top=4, margin_bottom=8, margin_start=8, margin_end=8)
        sb_box.append(self._build_device_card())

        self.nav_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.SINGLE, css_classes=["navigation-sidebar"])
        self.nav_list.connect("row-selected", self._on_nav_selected)
        self.nav_list.set_header_func(self._nav_header)
        for section, items in NAV:
            for name, title, icon, colour in items:
                self.nav_list.append(self._nav_row(name, title, icon, colour, section))
                self._page_titles[name] = title
        sb_box.append(Gtk.ScrolledWindow(vexpand=True, child=self.nav_list,
                                         hscrollbar_policy=Gtk.PolicyType.NEVER))
        self.local_pill = Gtk.Label(label="Starting PearConnect…", xalign=0, ellipsize=3,
                                    css_classes=["caption", "dim-label"], margin_start=6)
        sb_box.append(self.local_pill)

        sb_tv.set_content(sb_box)
        sb_page.set_child(sb_tv)
        self.split.set_sidebar(sb_page)

        # ---- Content
        self.det_page = Adw.NavigationPage(title="Home")
        det_tv = Adw.ToolbarView()
        det_hb = Adw.HeaderBar()
        self.page_title = Adw.WindowTitle(title="Home", subtitle="")
        det_hb.set_title_widget(self.page_title)
        det_tv.add_top_bar(det_hb)
        self.detail_stack = Gtk.Stack(transition_type=Gtk.StackTransitionType.CROSSFADE, transition_duration=120)

        self.banner_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4,
                                  margin_start=14, margin_end=14, margin_top=6)
        self.banner_box.set_visible(False)
        self.offline_banner = Adw.Banner(title="Phone is offline. Plug it in over USB or join the same Wi-Fi.")

        det_root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        det_root.append(self.offline_banner)
        det_root.append(self.banner_box)
        det_root.append(self.detail_stack)
        det_tv.set_content(det_root)
        self.det_page.set_child(det_tv)
        self.split.set_content(self.det_page)

        self._build_overview_page()
        self._build_files_page()
        self._build_media_page()
        self._build_messages_page()
        self._build_calls_page()
        self._build_clipboard_page()
        self._build_netbt_page()
        self._build_settings_page()

        self.show_page(initial_tab)

        self.toasts.set_child(self.split)
        self.set_content(self.toasts)

        # Drag-and-drop PearDrop anywhere on window
        drop = Gtk.DropTarget.new(Gdk.FileList, Gdk.DragAction.COPY)
        drop.connect("drop", self.on_window_drop)
        self.add_controller(drop)

        self._start_boot()
        GLib.timeout_add(3000, self._periodic_poll)
        GLib.timeout_add(120, self._preview_tick)

    # ------------------------------------------------------------ navigation
    def _add_page(self, name: str, widget: Gtk.Widget) -> None:
        self.detail_stack.add_named(widget, name)

    def _scrolled_prefs(self) -> Adw.PreferencesPage:
        return Adw.PreferencesPage()

    def show_page(self, name: str) -> None:
        name = PAGE_ALIASES.get(name, name)
        if name not in self._page_titles:
            name = "overview"
        row = self.nav_list.get_first_child()
        while row:
            if getattr(row, "_page", None) == name:
                self.nav_list.select_row(row)
                break
            row = row.get_next_sibling()
        self.detail_stack.set_visible_child_name(name)

    def _on_nav_selected(self, _lb, row) -> None:
        name = getattr(row, "_page", None)
        if not name:
            return
        self.detail_stack.set_visible_child_name(name)
        self.page_title.set_title(self._page_titles.get(name, ""))
        self.det_page.set_title(self._page_titles.get(name, ""))
        self.split.set_show_content(True)

    def _nav_row(self, name: str, title: str, icon: str, colour: str, section: str) -> Gtk.ListBoxRow:
        row = Gtk.ListBoxRow()
        row._page = name  # type: ignore[attr-defined]
        row._section = section  # type: ignore[attr-defined]
        box = Gtk.Box(spacing=10, margin_top=3, margin_bottom=3)
        tile = Gtk.CenterBox(css_classes=["pear-nav-tile", f"pear-tile-{colour[1:].lower()}"],
                             valign=Gtk.Align.CENTER, hexpand=False)
        tile.set_center_widget(Gtk.Image(icon_name=icon, pixel_size=16))
        box.append(tile)
        box.append(Gtk.Label(label=title, xalign=0, hexpand=True, ellipsize=3))
        row.set_child(box)
        return row

    @staticmethod
    def _nav_header(row: Gtk.ListBoxRow, before: Gtk.ListBoxRow | None) -> None:
        sec = getattr(row, "_section", "")
        prev = getattr(before, "_section", None) if before else None
        if before is not None and sec != prev:
            hdr = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
            if sec:
                hdr.append(Gtk.Label(label=sec.upper(), xalign=0, css_classes=["pear-nav-header"]))
            else:
                hdr.append(Gtk.Separator(margin_top=8, margin_bottom=8, margin_start=10, margin_end=10))
            row.set_header(hdr)
        else:
            row.set_header(None)

    def _build_device_card(self) -> Gtk.Widget:
        """Selected phone: name, battery, connection pill. Click to switch or add devices."""
        content = Gtk.Box(spacing=10)
        self.card_icon = Gtk.Image(icon_name="phone-symbolic", pixel_size=30)
        content.append(self.card_icon)
        col = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=3, hexpand=True)
        self.card_name = Gtk.Label(label="No device", xalign=0, ellipsize=3, css_classes=["heading"],
                                   max_width_chars=18)
        self.card_pill = Gtk.Label(label="Looking for devices…", xalign=0, halign=Gtk.Align.START,
                                   ellipsize=3, css_classes=["pear-pill-badge", "pear-pill-gray"])
        col.append(self.card_name)
        col.append(self.card_pill)
        content.append(col)
        self.card_battery = Gtk.Label(label="", css_classes=["caption", "dim-label"], valign=Gtk.Align.START)
        content.append(self.card_battery)
        content.append(Gtk.Image(icon_name="pan-down-symbolic", css_classes=["dim-label"]))

        pop_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, margin_top=8, margin_bottom=8,
                          margin_start=8, margin_end=8, width_request=280)
        self.device_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.SINGLE, css_classes=["navigation-sidebar"])
        self.device_list.connect("row-selected", self.on_device_selected)
        pop_box.append(Gtk.ScrolledWindow(propagate_natural_height=True, max_content_height=320,
                                          hscrollbar_policy=Gtk.PolicyType.NEVER, child=self.device_list))
        self.pair_count_lbl = Gtk.Label(label="", xalign=0, css_classes=["caption", "dim-label"], margin_start=4)
        pop_box.append(self.pair_count_lbl)
        connect_btn = Gtk.Button(label="Connect a Device…", css_classes=["pill", "suggested-action"])
        connect_btn.connect("clicked", lambda b: (self.device_pop.popdown(), self.show_connect_dialog(b)))
        pop_box.append(connect_btn)
        self.device_pop = Gtk.Popover(child=pop_box)

        btn = Gtk.MenuButton(child=content, popover=self.device_pop, css_classes=["flat", "pear-device-card"],
                             tooltip_text="Switch or add a device", margin_bottom=6)
        return btn

    def _device_state(self, d: dict[str, Any] | None) -> tuple[str, str, str]:
        """(pill text, pill css, offline reason) per docs/ui-spec.md."""
        if not d:
            return "No device", "pear-pill-gray", "No phone connected yet"
        if d.get("online"):
            active = [t.lower() for t in (d.get("active_transports") or [])]
            t = next((x for x in ("usb", "lan", "mesh", "bluetooth", "relay") if x in active),
                     (d.get("best_transport") or "lan").lower())
            label = {"usb": "USB", "lan": "Wi-Fi", "mesh": "Wi-Fi", "bluetooth": "Bluetooth",
                     "relay": "Relay"}.get(t, t.upper())
            return f"Connected · {label}", "pear-pill-green", ""
        if d.get("status") == "connecting":
            return "Connecting…", "pear-pill-orange", ""
        if not d.get("paired"):
            return "Not paired", "pear-pill-gray", "not paired"
        reason = d.get("offline_reason") or "phone not reachable"
        return "Offline", "pear-pill-gray", reason

    def _update_device_card(self, d: dict[str, Any] | None) -> None:
        text, css, reason = self._device_state(d)
        self.card_name.set_label((d or {}).get("name") or "No device")
        self.card_pill.set_label(text)
        self.card_pill.set_css_classes(["pear-pill-badge", css])
        self.card_pill.set_tooltip_text(reason or None)
        bat = ((d or {}).get("health") or {}).get("battery_level")
        self.card_battery.set_label(f"{bat}%" if isinstance(bat, int) and bat >= 0 else "")
        self.page_title.set_subtitle((d or {}).get("name") or "")
        online = bool(d and d.get("online"))
        self.offline_banner.set_title(
            "Not paired yet. Open the device menu above to pair." if d and not d.get("paired")
            else f"Phone is offline ({reason}). Plug it in over USB or join the same Wi-Fi." if d
            else "No phone yet. Install PearConnect on your phone, then use Connect a Device.")
        self.offline_banner.set_revealed(not online)

    def _phone_ready(self) -> bool:
        d = self._current_device()
        if not d:
            self.toast("Connect a phone first")
            return False
        if not d.get("paired"):
            self.toast("Pair with this phone first")
            return False
        if not d.get("online"):
            self.toast(OFFLINE_MSG)
            return False
        return True

    def _empty(self, icon: str, title: str, desc: str = "") -> Adw.StatusPage:
        return Adw.StatusPage(icon_name=icon, title=title, description=desc, vexpand=True,
                              css_classes=["compact"])

    def toast(self, msg: str) -> None:
        self.toasts.add_toast(Adw.Toast(title=GLib.markup_escape_text(msg), timeout=4))

    def _async_rpc(self, method: str, params: dict[str, Any], cb=None) -> None:
        def work() -> None:
            try:
                res = rpc_call(method, params, timeout=10.0)
                err = None
            except Exception as e:
                res = None
                err = str(e)
            if cb:
                GLib.idle_add(self._run_cb, cb, res, err)

        threading.Thread(target=work, daemon=True).start()

    def _run_cb(self, cb, res: Any, err: str | None) -> bool:
        try:
            cb(res, err)
        except Exception as e:  # a UI callback must never take the window down
            print(f"PearConnect UI callback failed: {e!r}", file=sys.stderr, flush=True)
        return False

    def _start_boot(self) -> None:
        def work() -> None:
            _ensure_daemon_running()
            GLib.idle_add(lambda: (self.reload_all(), self._start_event_listener(), False)[2])

        threading.Thread(target=work, daemon=True).start()

    def _start_event_listener(self) -> None:
        def listen() -> None:
            sock_path = default_socket_path()
            while True:
                try:
                    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                        s.connect(str(sock_path))
                        s.sendall(b'{"id":0,"method":"subscribe","params":{}}\n')
                        f = s.makefile("r", encoding="utf-8", errors="replace")
                        for line in f:
                            line = line.strip()
                            if not line:
                                continue
                            try:
                                msg = json.loads(line)
                            except ValueError:
                                continue
                            if "event" in msg:
                                GLib.idle_add(self._run_cb, lambda m, _e: self._handle_event(m), msg, None)
                except OSError:
                    time.sleep(2.0)

        threading.Thread(target=listen, daemon=True).start()

    def _handle_event(self, msg: dict[str, Any]) -> None:
        ev = msg.get("event")
        data = msg.get("data") or {}
        if ev in ("presence", "device_updated", "device_paired", "pair_request", "health_updated"):
            self.reload_devices()
        elif ev == "transfer_updated":
            self.reload_transfers()
            if data.get("status") == "offered":
                self._show_offer_banner(data)
        elif ev == "bluetooth_proximity":
            self._show_proximity_banner(data)
        elif ev == "notification":
            self.reload_notifications()
        elif ev == "calllog_updated":
            self.reload_calls()
        elif ev == "sms_updated":
            self.reload_sms()
            if getattr(self, "selected_thread_id", ""):
                self._reload_thread()
        elif ev == "phone_toggle_result":
            if not data.get("ok"):
                what = data.get("toggle") or data.get("action") or "control"
                self.toast(f"Phone couldn't change {what}: {data.get('error') or 'not supported'}")
        elif ev == "hotspot_state" and data.get("state") == "error":
            self.toast(f"Hotspot: {data.get('error') or 'could not turn on'}")
        elif ev in ("hotspot_ready", "hotspot_failed"):
            self.toast(f"Joined hotspot {data.get('ssid') or ''}".strip()
                       if ev == "hotspot_ready" else "Couldn't join the phone's hotspot")
        elif ev == "pair_refused":
            self.toast(data.get("msg") or f"PearConnect supports up to {MAX_PAIRED} paired devices")
            self.reload_devices()
        elif ev == "camera_status":
            self._set_tile_active("Camera", bool(data.get("active")))
        elif ev == "hotspot_state" and data.get("state") in ("on", "off"):
            self.reload_devices()
        elif ev == "mic_level":
            self.mic_level_bar.set_value(float(data.get("level") or 0.0))

    def _periodic_poll(self) -> bool:
        self.reload_all()
        return True

    def _preview_tick(self) -> bool:
        if self.detail_stack.get_visible_child_name() == "camera":
            self._async_rpc("camera_preview_jpeg", {}, self._apply_preview_jpeg)
        return True

    def _apply_preview_jpeg(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, dict) or not res.get("jpeg_b64"):
            return
        try:
            raw = base64.b64decode(res["jpeg_b64"])
            tex = Gdk.Texture.new_from_bytes(GLib.Bytes.new(raw))
            self.cam_preview.set_paintable(tex)
            self.cam_placeholder.set_visible(False)
            self.cam_preview.set_visible(True)
        except Exception:
            pass

    def reload_status(self) -> None:
        self._async_rpc("status", {}, self._apply_status)

    def reload_all(self) -> None:
        self._async_rpc("status", {}, self._apply_status)
        self.reload_devices()
        self.reload_transfers()
        self._async_rpc("get_settings", {}, self._apply_settings)

    def reload_devices(self) -> None:
        self._async_rpc("list_devices", {}, self._apply_devices)

    def _apply_status(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, dict):
            self.local_pill.set_label("Daemon offline")
            return
        self.status_cache = res
        mesh = res.get("mesh") or {}
        parts = ["LAN"]
        if mesh.get("mesh_ips"):
            parts.append("Mesh")
        if (res.get("bluetooth") or {}).get("powered"):
            parts.append("BT")
        self.local_pill.set_label(f"{res.get('device_name', 'pearOS')} · {' · '.join(parts)}")
        v4l2_ok = bool(res.get("v4l2_ready"))
        cam = res.get("camera") or {}
        mic = res.get("mic") or {}
        self._set_tile_active("Camera", bool(cam.get("active")))
        self._set_tile_active("Mic", bool(mic.get("active")))
        recording = bool(cam.get("recording"))
        if self.rec_btn.get_active() != recording:
            self.rec_btn.handler_block(self._rec_handler)
            self.rec_btn.set_active(recording)
            self.rec_btn.handler_unblock(self._rec_handler)
        self.rec_btn.set_label("Stop Recording" if recording else "Record Video")
        self.v4l2_row.set_subtitle(
            f"Ready ({cam.get('v4l2_device')})" if v4l2_ok
            else "Virtual camera kernel driver not active (live preview still works)"
        )
        self.v4l2_enable_btn.set_visible(not v4l2_ok)
        self.mic_status_lbl.set_label(
            "Streaming phone audio to PearConnect Continuity Mic" if mic.get("active")
            else "Inactive — tap Start Mic to use your phone as a desktop microphone"
        )

    def _apply_devices(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, list):
            return
        self.devices_cache = res
        n_paired = sum(1 for d in res if d.get("paired"))
        self.pair_count_lbl.set_label(f"{n_paired} of {MAX_PAIRED} devices paired")
        while (row := self.device_list.get_first_child()):
            self.device_list.remove(row)
        target_row = None
        for dev in res:
            row = self._make_device_row(dev)
            self.device_list.append(row)
            if dev["device_id"] == self.selected_device_id:
                target_row = row
        if not res:
            empty = Gtk.Label(
                label="Searching for devices on Wi-Fi, Mesh & Bluetooth…",
                wrap=True,
                margin_top=24,
                margin_bottom=24,
                margin_start=12,
                margin_end=12,
            )
            empty.add_css_class("dim-label")
            self.device_list.append(empty)
        elif target_row:
            self.device_list.select_row(target_row)
        else:
            first = self.device_list.get_row_at_index(0)
            if first:
                self.device_list.select_row(first)
        self._refresh_selected_views()

    def _make_device_row(self, dev: dict[str, Any]) -> Gtk.ListBoxRow:
        row = Gtk.ListBoxRow()
        row._device_id = dev["device_id"]  # type: ignore[attr-defined]
        box = Gtk.Box(spacing=10, margin_top=8, margin_bottom=8, margin_start=8, margin_end=8)
        dtype = (dev.get("device_type") or "").lower()
        icon_name = (
            "computer-symbolic" if dtype in ("desktop", "laptop")
            else "tablet-symbolic" if dtype == "tablet"
            else "phone-symbolic"
        )
        box.append(Gtk.Image(icon_name=icon_name, pixel_size=26))

        col = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2, hexpand=True)
        col.append(Gtk.Label(label=dev.get("name") or dev["device_id"], xalign=0, ellipsize=3,
                             css_classes=["heading"]))
        h = dev.get("health") or {}
        bat = h.get("battery_level")
        tr = (dev.get("best_transport") or "").upper()
        sub_bits = []
        sub_bits.append(tr if dev.get("online") else "Offline")
        if dev.get("paired"):
            sub_bits.append("Paired")
        else:
            sub_bits.append("Tap to Pair")
        if isinstance(bat, int) and bat >= 0:
            sub_bits.append(f"{bat}%")
        sub = Gtk.Label(label=" · ".join(sub_bits), xalign=0, ellipsize=3, css_classes=["caption", "dim-label"])
        col.append(sub)
        box.append(col)

        dot = Gtk.Label(label="●")
        dot.add_css_class("success" if dev.get("online") else "dim-label")
        box.append(dot)
        row.set_child(box)
        return row

    def on_device_selected(self, _lb, row) -> None:
        if not row or not hasattr(row, "_device_id"):
            return
        self.selected_device_id = row._device_id
        self._refresh_selected_views()

    def _current_device(self) -> dict[str, Any] | None:
        for d in self.devices_cache:
            if d["device_id"] == self.selected_device_id:
                return d
        return None

    def _refresh_selected_views(self) -> None:
        d = self._current_device()
        self._update_device_card(d)
        if not d:
            self.hero_title.set_label("No Device Selected")
            self.hero_sub.set_label("Install PearConnect on your Android phone or connect on the same Wi-Fi.")
            self.hero_badge.set_label("Waiting")
            self.pair_btn.set_visible(False)
            self.unpair_btn.set_visible(False)
            self._set_tile_active("Hotspot", False)
            self._refresh_device_controls(None)
            return

        self.hero_title.set_label(d.get("name") or d["device_id"])
        model = d.get("model") or d.get("device_type", "Device").title()
        code = d.get("verification_code")
        code_txt = f" · Code {code}" if code else ""
        self.hero_sub.set_label(f"{model}{code_txt}")

        text, css, _reason = self._device_state(d)
        self.hero_badge.set_label(text)
        self.hero_badge.set_css_classes(["pear-pill-badge", css])

        self.pair_btn.set_visible(not d.get("paired"))
        self.unpair_btn.set_visible(bool(d.get("paired")))
        self._set_tile_active("Hotspot", bool((d.get("phone_state") or {}).get("hotspot")))
        self._refresh_device_controls(d)

        # Populate Health Bento Grid
        h = d.get("health") or {}
        bat = h.get("battery_level")
        chg = " · Charging" if h.get("is_charging") else ""
        self.h_bat_val.set_label(f"{bat}%{chg}" if isinstance(bat, int) and bat >= 0 else "—")
        bhealth = h.get("battery_health") or "Good"
        btemp = f"{h['battery_temp_c']} °C" if h.get("battery_temp_c") is not None else "—"
        watt = f" · {h['wattage_w']}W" if h.get("wattage_w") is not None else ""
        cyc = f" · {h['cycle_count']} cycles" if h.get("cycle_count") is not None else ""
        self.h_bat_sub.set_label(f"Health: {bhealth} · Temp: {btemp}{watt}{cyc}")

        rtot = h.get("ram_total_mb") or 0
        rused = h.get("ram_used_mb") or 0
        if rtot > 0:
            self.h_ram_val.set_label(f"{rused / 1024:.1f} / {rtot / 1024:.1f} GB")
            self.h_ram_bar.set_value(min(1.0, rused / rtot))
        else:
            self.h_ram_val.set_label("—")
            self.h_ram_bar.set_value(0.0)

        stot = h.get("storage_total_gb") or 0
        sused = h.get("storage_used_gb") or 0
        if stot > 0:
            self.h_sto_val.set_label(f"{sused:.1f} / {stot:.1f} GB")
            self.h_sto_bar.set_value(min(1.0, sused / stot))
        else:
            self.h_sto_val.set_label("—")
            self.h_sto_bar.set_value(0.0)

        ctemp = f"{h['cpu_temp_c']} °C" if h.get("cpu_temp_c") is not None else "—"
        self.h_cpu_val.set_label(ctemp)
        self.h_cpu_sub.set_label(f"Uptime: {_fmt_uptime(h.get('uptime_sec'))}")

        ntype = h.get("network_type") or "—"
        ssid = f" ({h['wifi_ssid']})" if h.get("wifi_ssid") else ""
        dbm = f" · {h['signal_dbm']} dBm" if h.get("signal_dbm") is not None else ""
        self.h_net_val.set_label(f"{ntype}{ssid}")
        self.h_net_sub.set_label(f"Signal: {h.get('signal_strength', '—')}{dbm}")

        mesh_ips = ", ".join(d.get("mesh_ips") or []) or "Not exchanged yet"
        active = d.get("active_transports") or []
        if "lan" in active or "mesh" in active or not active:
            self.h_mesh_val.set_label(d.get("lan_ip") or "No LAN IP")
        else:
            self.h_mesh_val.set_label(" + ".join("Bluetooth" if t == "bluetooth" else t.upper() for t in active))
        self.h_mesh_sub.set_label(f"Mesh: {mesh_ips} · BT: {d.get('bt_mac') or '—'}")

        self.reload_notifications()
        self.reload_sms()
        self.reload_calls()

    # -------------------------------------------------------------- Overview Page

    def _build_overview_page(self) -> None:
        page = Adw.PreferencesPage()
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=14,
                      margin_top=14, margin_bottom=18, margin_start=18, margin_end=18)

        hero = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10, css_classes=["pear-hero"])
        top = Gtk.Box(spacing=12)
        icon = Gtk.Image(icon_name="phone-symbolic", pixel_size=44)
        top.append(icon)
        tcol = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2, hexpand=True)
        self.hero_title = Gtk.Label(label="No Device Selected", xalign=0, css_classes=["title-2"])
        self.hero_sub = Gtk.Label(label="", xalign=0, css_classes=["dim-label"])
        tcol.append(self.hero_title)
        tcol.append(self.hero_sub)
        top.append(tcol)

        self.hero_badge = Gtk.Label(label="Offline", valign=Gtk.Align.CENTER, css_classes=["pear-pill-badge"])
        top.append(self.hero_badge)
        self.pair_btn = Gtk.Button(label="Pair", valign=Gtk.Align.CENTER, css_classes=["suggested-action", "pill"])
        self.pair_btn.connect("clicked", lambda *_: self._pair_selected())
        self.unpair_btn = Gtk.Button(label="Unpair", valign=Gtk.Align.CENTER, css_classes=["pill"])
        self.unpair_btn.connect("clicked", lambda *_: self._do_dev_rpc("unpair", {}, "Unpaired"))
        top.append(self.pair_btn)
        top.append(self.unpair_btn)
        hero.append(top)

        # Continuity quick action grid
        actions_grid = Gtk.FlowBox(selection_mode=Gtk.SelectionMode.NONE, min_children_per_line=4,
                                   max_children_per_line=4, column_spacing=10, row_spacing=10, homogeneous=True)
        quick_actions = [
            ("camera-video-symbolic", "Camera", lambda: self._toggle_cam()),
            ("audio-input-microphone-symbolic", "Mic", lambda: self._toggle_mic()),
            ("send-to-symbolic", "PearDrop", lambda: self._pick_and_send_file()),
            ("network-wireless-hotspot-symbolic", "Hotspot", lambda: self._toggle_hotspot()),
            ("bluetooth-symbolic", "Bluetooth", lambda: self._do_dev_rpc("bluetooth_pair", {}, "Bluetooth pairing triggered")),
            ("edit-paste-symbolic", "Clipboard", lambda: self._send_clipboard()),
            ("audio-volume-high-symbolic", "Find Phone", lambda: self._do_dev_rpc("ring_device", {}, "Ringing device")),
            ("system-lock-screen-symbolic", "Lock", lambda: self._do_dev_rpc("lock_device", {}, "Locked device")),
        ]
        self.action_tiles: dict[str, Gtk.Button] = {}
        for ico, lbl, fn in quick_actions:
            b = Gtk.Button(css_classes=["pear-action-tile"])
            self.action_tiles[lbl] = b
            inner = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6, halign=Gtk.Align.CENTER)
            inner.append(Gtk.Image(icon_name=ico, pixel_size=22))
            inner.append(Gtk.Label(label=lbl, css_classes=["caption-heading"]))
            b.set_child(inner)
            b.connect("clicked", lambda _b, f=fn: f())
            actions_grid.append(b)
        hero.append(actions_grid)
        box.append(hero)

        # Health Bento Grid
        hdr = Gtk.Label(label="Phone Status", xalign=0, css_classes=["title-4"])
        box.append(hdr)
        grid = Gtk.Grid(column_spacing=12, row_spacing=12, column_homogeneous=True)

        def card(title: str, icon_name: str, with_bar: bool = False):
            c = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6, css_classes=["pear-bento"])
            row = Gtk.Box(spacing=8)
            row.append(Gtk.Image(icon_name=icon_name, pixel_size=18))
            row.append(Gtk.Label(label=title, xalign=0, css_classes=["caption-heading", "dim-label"]))
            c.append(row)
            val = Gtk.Label(label="—", xalign=0, css_classes=["title-3"])
            c.append(val)
            bar = None
            if with_bar:
                bar = Gtk.LevelBar(min_value=0.0, max_value=1.0)
                c.append(bar)
                return c, val, bar
            sub = Gtk.Label(label="—", xalign=0, wrap=True, css_classes=["caption", "dim-label"])
            c.append(sub)
            return c, val, sub

        c_bat, self.h_bat_val, self.h_bat_sub = card("Battery & Health", "battery-good-symbolic")
        c_ram, self.h_ram_val, self.h_ram_bar = card("Memory (RAM)", "media-memory-symbolic", with_bar=True)
        c_sto, self.h_sto_val, self.h_sto_bar = card("Storage", "drive-harddisk-symbolic", with_bar=True)
        c_cpu, self.h_cpu_val, self.h_cpu_sub = card("Processor & Temp", "sensors-temperature-symbolic")
        c_net, self.h_net_val, self.h_net_sub = card("Signal & Network", "network-cellular-signal-excellent-symbolic")
        c_mesh, self.h_mesh_val, self.h_mesh_sub = card("Connection", "network-workgroup-symbolic")

        grid.attach(c_bat, 0, 0, 1, 1)
        grid.attach(c_ram, 1, 0, 1, 1)
        grid.attach(c_sto, 2, 0, 1, 1)
        grid.attach(c_cpu, 0, 1, 1, 1)
        grid.attach(c_net, 1, 1, 1, 1)
        grid.attach(c_mesh, 2, 1, 1, 1)
        box.append(grid)

        sc = Gtk.ScrolledWindow(vexpand=True, child=box)
        self._add_page("overview", sc)

    # -------------------------------------------------------- PearDrop & FileSync

    def _build_files_page(self) -> None:
        page = Adw.PreferencesPage()
        dz_grp = Adw.PreferencesGroup(title="Send to phone")
        dz = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, css_classes=["pear-dropzone"], halign=Gtk.Align.FILL)
        dz.append(Gtk.Image(icon_name="send-to-symbolic", pixel_size=36))
        dz.append(Gtk.Label(label="Drop files here to send them to your phone", css_classes=["title-4"]))
        pick = Gtk.Button(label="Choose Files…", halign=Gtk.Align.CENTER, css_classes=["suggested-action", "pill"])
        pick.connect("clicked", lambda *_: self._pick_and_send_file())
        dz.append(pick)
        dz_grp.add(dz)
        page.add(dz_grp)
        self.tr_grp = Adw.PreferencesGroup(title="Transfers")
        self.tr_rows: list[Gtk.Widget] = []
        page.add(self.tr_grp)
        self._add_page("peardrop", page)

        page = Adw.PreferencesPage()
        self.fs_grp = Adw.PreferencesGroup(title="Synced folder",
                                           description="Files in this folder stay the same on your PC and phone")
        self.fs_row = Adw.ActionRow(title="PearSync Folder", subtitle="~/PearSync")
        sync_now = Gtk.Button(label="Sync Now", valign=Gtk.Align.CENTER, css_classes=["pill"])
        sync_now.connect("clicked", lambda *_: self._do_dev_rpc("trigger_filesync", {}, "Syncing folder…"))
        open_fs = Gtk.Button(icon_name="folder-open-symbolic", valign=Gtk.Align.CENTER, tooltip_text="Open folder")
        open_fs.connect("clicked", lambda *_: self._open_pearsync())
        self.fs_row.add_suffix(open_fs)
        self.fs_row.add_suffix(sync_now)
        self.fs_grp.add(self.fs_row)
        page.add(self.fs_grp)
        self._add_page("pearsync", page)

    def reload_transfers(self) -> None:
        self._async_rpc("list_transfers", {}, self._apply_transfers)

    def _apply_transfers(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, list):
            return
        for r in self.tr_rows:
            self.tr_grp.remove(r)
        self.tr_rows.clear()
        if not res:
            empty = Adw.ActionRow(title="No transfers yet", subtitle="Files you send or receive show up here")
            self.tr_grp.add(empty)
            self.tr_rows.append(empty)
            return
        for t in res[:15]:
            arrow = "↓" if t["direction"] == "in" else "↑"
            pct = int(100 * t["transferred"] / max(1, t["size"])) if t["size"] else 100
            row = Adw.ActionRow(
                title=GLib.markup_escape_text(f"{arrow} {t['filename']}"),
                subtitle=GLib.markup_escape_text(f"{t['device_name']} · {_fmt_bytes(t['size'])} · {t['status']} ({pct}%)"),
            )
            if t["status"] == "offered":
                acc = Gtk.Button(label="Accept", valign=Gtk.Align.CENTER, css_classes=["suggested-action", "pill"])
                dec = Gtk.Button(label="Decline", valign=Gtk.Align.CENTER, css_classes=["pill"])
                acc.connect("clicked", lambda _b, tid=t["transfer_id"]: self._async_rpc("accept_transfer", {"transfer_id": tid}, lambda *_: self.reload_transfers()))
                dec.connect("clicked", lambda _b, tid=t["transfer_id"]: self._async_rpc("decline_transfer", {"transfer_id": tid}, lambda *_: self.reload_transfers()))
                row.add_suffix(acc)
                row.add_suffix(dec)
            self.tr_grp.add(row)
            self.tr_rows.append(row)

    # ------------------------------------------------------- Camera & Mic Studio

    def _build_media_page(self) -> None:
        page = Adw.PreferencesPage()
        prev_grp = Adw.PreferencesGroup(title="Camera")
        frame = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, css_classes=["pear-preview-frame"], overflow=Gtk.Overflow.HIDDEN)
        frame.set_size_request(-1, 290)
        self.cam_preview = Gtk.Picture(content_fit=Gtk.ContentFit.CONTAIN, vexpand=True)
        self.cam_preview.set_visible(False)
        self.cam_placeholder = Adw.StatusPage(
            icon_name="camera-web-symbolic",
            title="Phone camera as webcam",
            description="Works in any video app as “PearConnect Camera”",
            vexpand=True,
        )
        self.cam_placeholder.add_css_class("pear-media-placeholder")
        frame.append(self.cam_placeholder)
        frame.append(self.cam_preview)
        prev_grp.add(frame)

        ctrl_box = Gtk.Box(spacing=10, halign=Gtk.Align.CENTER, margin_top=10, margin_bottom=6)
        b_start = Gtk.Button(label="Start Camera", css_classes=["suggested-action", "pill"])
        b_start.connect("clicked", lambda *_: self._quick_cam(start=True))
        b_stop = Gtk.Button(label="Stop Camera", css_classes=["pill"])
        b_stop.connect("clicked", lambda *_: self._async_rpc("stop_camera", {}, lambda *_: (self.toast("Camera stopped"), self.reload_status())))
        b_lens = Gtk.Button(label="Switch Lens", css_classes=["pill"])
        b_lens.connect("clicked", lambda *_: self._toggle_lens())
        b_torch = Gtk.ToggleButton(label="Torch", css_classes=["pill"])
        b_torch.connect("toggled", lambda b: self._async_rpc("camera_control", {"torch": b.get_active()}))
        for b in (b_start, b_stop, b_lens, b_torch):
            ctrl_box.append(b)
        prev_grp.add(ctrl_box)

        cap_box = Gtk.Box(spacing=10, halign=Gtk.Align.CENTER, margin_bottom=6)
        b_photo = Gtk.Button(label="Take Photo", css_classes=["pill"])
        b_photo.connect("clicked", lambda *_: self._take_photo())
        self.rec_btn = Gtk.ToggleButton(label="Record Video", css_classes=["pill"])
        self._rec_handler = self.rec_btn.connect("toggled", self._on_record_toggled)
        cap_box.append(b_photo)
        cap_box.append(self.rec_btn)
        prev_grp.add(cap_box)

        self.v4l2_row = Adw.ActionRow(title="Virtual Camera (/dev/video9)")
        self.v4l2_enable_btn = Gtk.Button(label="Enable Driver…", valign=Gtk.Align.CENTER, css_classes=["suggested-action"])
        self.v4l2_enable_btn.connect("clicked", self._enable_v4l2_driver)
        self.v4l2_row.add_suffix(self.v4l2_enable_btn)
        prev_grp.add(self.v4l2_row)
        page.add(prev_grp)

        mic_grp = Adw.PreferencesGroup(title="Microphone")
        mic_row = Adw.ActionRow(title="Phone microphone")
        self.mic_status_lbl = Gtk.Label(label="Inactive", xalign=0, css_classes=["caption", "dim-label"])
        mic_row.set_subtitle("Shows up as “PearConnect Microphone”")
        m_start = Gtk.Button(label="Start Mic", valign=Gtk.Align.CENTER, css_classes=["suggested-action", "pill"])
        m_start.connect("clicked", lambda *_: self._quick_mic(start=True))
        m_stop = Gtk.Button(label="Stop", valign=Gtk.Align.CENTER, css_classes=["pill"])
        m_stop.connect("clicked", lambda *_: self._async_rpc("stop_mic", {}, lambda *_: (self.toast("Mic stopped"), self.reload_status())))
        m_mute = Gtk.ToggleButton(label="Mute", valign=Gtk.Align.CENTER, css_classes=["pill"])
        m_mute.connect("toggled", lambda b: self._async_rpc("mic_mute", {"muted": b.get_active()}))
        for w in (m_start, m_mute, m_stop):
            mic_row.add_suffix(w)
        mic_grp.add(mic_row)
        mic_grp.add(self.mic_status_lbl)
        self.mic_level_bar = Gtk.LevelBar(min_value=0.0, max_value=1.0, margin_top=6)
        mic_grp.add(self.mic_level_bar)
        page.add(mic_grp)

        self._add_page("camera", page)

    # ------------------------------------------------- Messages & Notifications

    def _build_messages_page(self) -> None:
        sms_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8,
                          margin_top=10, margin_bottom=8, margin_start=14, margin_end=14)
        left = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
        left.set_size_request(260, -1)
        lh = Gtk.Box(spacing=6)
        lh.append(Gtk.Label(label="Conversations", xalign=0, hexpand=True, css_classes=["heading"]))
        sync_btn = Gtk.Button(icon_name="view-refresh-symbolic", tooltip_text="Sync SMS threads", css_classes=["flat"])
        sync_btn.connect("clicked", lambda *_: self._do_dev_rpc("sync_sms", {}, "Syncing SMS…"))
        lh.append(sync_btn)
        left.append(lh)
        self.conv_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.SINGLE)
        self.conv_list.add_css_class("boxed-list")
        self.conv_list.connect("row-selected", self._on_conv_selected)
        self.conv_list.set_placeholder(self._empty("mail-message-new-symbolic", "No messages",
                                                   "Texts from your phone appear here"))
        left.append(Gtk.ScrolledWindow(vexpand=True, child=self.conv_list))
        sms_box.append(left)

        new_btn = Gtk.Button(icon_name="document-edit-symbolic", tooltip_text="New message", css_classes=["flat"])
        new_btn.connect("clicked", lambda *_: self._new_message())
        lh.append(new_btn)
        right = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, hexpand=True)
        self.chat_title = Gtk.Label(label="Messages", xalign=0, css_classes=["pear-chat-header"], margin_start=6)
        right.append(self.chat_title)
        self.chat_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4, margin_start=6, margin_end=6,
                                margin_bottom=6)
        self.chat_scroll = Gtk.ScrolledWindow(vexpand=True, child=self.chat_box)
        right.append(self.chat_scroll)
        compose = Gtk.Box(spacing=6)
        self.sms_to = Gtk.Entry(placeholder_text="Phone number", width_chars=14)
        self.sms_input = Gtk.Entry(placeholder_text="Text Message", hexpand=True)
        self.sms_input.connect("activate", lambda *_: self._send_sms())
        send_btn = Gtk.Button(label="Send", css_classes=["suggested-action", "pill"])
        send_btn.connect("clicked", lambda *_: self._send_sms())
        compose.append(self.sms_to)
        compose.append(self.sms_input)
        compose.append(send_btn)
        right.append(compose)
        sms_box.append(right)
        self._add_page("messages", sms_box)

        notif_page = Adw.PreferencesPage()
        self.notif_grp = Adw.PreferencesGroup(title="From your phone")
        clear_btn = Gtk.Button(icon_name="view-refresh-symbolic", css_classes=["flat"], tooltip_text="Refresh")
        clear_btn.connect("clicked", lambda *_: self.reload_notifications())
        self.notif_grp.set_header_suffix(clear_btn)
        self.notif_rows: list[Gtk.Widget] = []
        notif_page.add(self.notif_grp)
        self._add_page("notifications", notif_page)

    def reload_notifications(self) -> None:
        if not self.selected_device_id:
            return
        self._async_rpc("list_notifications", {"device_id": self.selected_device_id}, self._apply_notifications)

    def _apply_notifications(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, list):
            return
        for r in self.notif_rows:
            self.notif_grp.remove(r)
        self.notif_rows.clear()
        if not res:
            empty = Adw.ActionRow(title="No notifications", subtitle="You're all caught up")
            self.notif_grp.add(empty)
            self.notif_rows.append(empty)
            return
        for n in res[:25]:
            row = Adw.ActionRow(
                title=GLib.markup_escape_text(f"{n['app_name']} · {n['title'] or ''}"),
                subtitle=GLib.markup_escape_text(n["text"]),
                subtitle_lines=3,
            )
            if n.get("icon_png"):
                try:
                    tex = Gdk.Texture.new_from_bytes(GLib.Bytes.new(base64.b64decode(n["icon_png"])))
                    img = Gtk.Image.new_from_paintable(tex)
                    img.set_pixel_size(32)
                    row.add_prefix(img)
                except Exception:
                    pass
            for act in (n.get("actions") or [])[:2]:
                b = Gtk.Button(label=act, valign=Gtk.Align.CENTER, css_classes=["pill"])
                b.connect("clicked", lambda _b, key=n["id"], a=act: self._async_rpc(
                    "notification_action", {"device_id": self.selected_device_id, "key": key, "action": a},
                    lambda *_: self.toast(f"{a} sent to phone")))
                row.add_suffix(b)
            if n.get("reply_id"):
                re_entry = Gtk.Entry(placeholder_text="Reply…", valign=Gtk.Align.CENTER)
                re_entry.connect("activate", lambda e, nid=n["reply_id"]: self._reply_notif(nid, e))
                row.add_suffix(re_entry)
            dis = Gtk.Button(icon_name="window-close-symbolic", valign=Gtk.Align.CENTER, css_classes=["flat"])
            dis.connect("clicked", lambda _b, nid=n["id"]: self._async_rpc(
                "dismiss_notification", {"device_id": self.selected_device_id, "notif_id": nid},
                lambda *_: self.reload_notifications()
            ))
            row.add_suffix(dis)
            self.notif_grp.add(row)
            self.notif_rows.append(row)

    # ------------------------------------------------------------------ Calls
    CALL_ICONS = {"incoming": "call-incoming-symbolic", "outgoing": "call-outgoing-symbolic",
                  "missed": "call-missed-symbolic", "rejected": "call-stop-symbolic",
                  "blocked": "action-unavailable-symbolic", "voicemail": "audio-volume-high-symbolic"}

    def _build_calls_page(self) -> None:
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8,
                      margin_top=12, margin_bottom=12, margin_start=12, margin_end=12)
        head = Gtk.Box(spacing=8)
        head.append(Gtk.Label(label="Recent calls", xalign=0, hexpand=True, css_classes=["heading"]))
        self.calls_search = Gtk.SearchEntry(placeholder_text="Name or number")
        self.calls_search.connect("search-changed", lambda *_: self.reload_calls())
        head.append(self.calls_search)
        sync = Gtk.Button(icon_name="view-refresh-symbolic", tooltip_text="Fetch the phone's full call log")
        sync.connect("clicked", lambda *_: self._do_dev_rpc("sync_calllog", {"full": True}, "Syncing call history…"))
        head.append(sync)
        box.append(head)
        box.append(Gtk.Label(label="Saved on this PC — clearing the phone's call log doesn't remove it here.",
                             xalign=0, css_classes=["dim-label", "caption"]))
        self.calls_list = Gtk.ListBox(css_classes=["boxed-list"], selection_mode=Gtk.SelectionMode.NONE)
        self.calls_list.set_placeholder(self._empty("call-start-symbolic", "No calls yet",
                                                    "Calls from your phone are saved here"))
        box.append(Gtk.ScrolledWindow(child=self.calls_list, vexpand=True))
        self._add_page("calls", box)

    def reload_calls(self) -> None:
        if not self.selected_device_id or not hasattr(self, "calls_list"):
            return
        self._async_rpc("call_log", {"device_id": self.selected_device_id, "limit": 2000,
                                     "query": self.calls_search.get_text().strip()}, self._apply_calls)

    def _apply_calls(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, list):
            return
        self.calls_list.remove_all()
        for c in res:
            kind = c.get("kind", "")
            when = time.strftime("%d %b %Y, %H:%M", time.localtime(c["date_ms"] / 1000))
            dur = int(c.get("duration") or 0)
            sub = f"{kind.replace('_', ' ').capitalize()} · {when}" + (f" · {dur // 60}:{dur % 60:02d}" if dur else "")
            title = GLib.markup_escape_text(c.get("name") or c.get("number") or "Unknown")
            row = Adw.ActionRow(title=title, subtitle=sub)
            if c.get("name") and c.get("number"):
                row.set_subtitle(f"{c['number']} · {sub}")
            icon = Gtk.Image(icon_name=self.CALL_ICONS.get(kind, "call-start-symbolic"))
            if kind in ("missed", "rejected", "blocked"):
                icon.add_css_class("error")
            row.add_prefix(icon)
            self.calls_list.append(row)

    def reload_sms(self) -> None:
        if not self.selected_device_id:
            return
        self._async_rpc("list_conversations", {"device_id": self.selected_device_id}, self._apply_convs)

    def _apply_convs(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, list):
            return
        while (c := self.conv_list.get_first_child()):
            self.conv_list.remove(c)
        for conv in res:
            row = Gtk.ListBoxRow()
            row._thread_id = conv["thread_id"]  # type: ignore[attr-defined]
            row._address = conv["address"]      # type: ignore[attr-defined]
            row._name = conv.get("contact_name") or conv["address"]  # type: ignore[attr-defined]
            outer = Gtk.Box(spacing=8, margin_top=7, margin_bottom=7, margin_start=8, margin_end=8)
            dot = Gtk.Box(valign=Gtk.Align.CENTER, css_classes=["pear-unread-dot"] if conv.get("unread") else [])
            dot.set_size_request(9, 9)
            outer.append(dot)
            box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2, hexpand=True)
            top = Gtk.Box(spacing=6)
            top.append(Gtk.Label(label=row._name, xalign=0, hexpand=True, ellipsize=3, css_classes=["heading"]))
            top.append(Gtk.Label(label=_fmt_msg_time(conv.get("last_date_ms") or 0), css_classes=["caption", "dim-label"]))
            box.append(top)
            snippet = ("You: " if conv.get("msg_type") == 2 else "") + (conv.get("body") or "").replace("\n", " ")
            box.append(Gtk.Label(label=snippet, xalign=0, ellipsize=3, lines=2, wrap=True, css_classes=["caption", "dim-label"]))
            outer.append(box)
            row.set_child(outer)
            self.conv_list.append(row)
            if conv["thread_id"] == getattr(self, "selected_thread_id", None):
                self._suppress_conv_select = True
                self.conv_list.select_row(row)
                self._suppress_conv_select = False

    def _on_conv_selected(self, _lb, row) -> None:
        if getattr(self, "_suppress_conv_select", False):
            return
        if not row or not hasattr(row, "_thread_id"):
            return
        self.selected_thread_id = row._thread_id
        self.selected_thread_addr = row._address
        self.sms_to.set_text(self.selected_thread_addr)
        self.sms_to.set_visible(False)
        self.chat_title.set_label(row._name)
        self._reload_thread()

    def _reload_thread(self) -> None:
        self._async_rpc(
            "get_thread",
            {"device_id": self.selected_device_id, "thread_id": self.selected_thread_id},
            self._apply_thread,
        )

    def _new_message(self) -> None:
        self.selected_thread_id = ""
        self.conv_list.unselect_all()
        while (c := self.chat_box.get_first_child()):
            self.chat_box.remove(c)
        self.chat_title.set_label("New message")
        self.sms_to.set_text("")
        self.sms_to.set_visible(True)
        self.sms_to.grab_focus()

    def _apply_thread(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, list):
            return
        while (c := self.chat_box.get_first_child()):
            self.chat_box.remove(c)
        last_ts = 0
        for m in res:
            ts = int(m.get("date_ms") or 0)
            if ts - last_ts > 15 * 60 * 1000:  # iMessage-style time separators
                self.chat_box.append(Gtk.Label(label=_fmt_msg_time(ts, long=True), css_classes=["pear-msg-time"]))
            last_ts = ts
            out = m.get("msg_type") == 2
            lbl = Gtk.Label(
                label=m.get("body") or "",
                wrap=True,
                selectable=True,
                xalign=0,
                max_width_chars=48,
                halign=Gtk.Align.END if out else Gtk.Align.START,
                css_classes=["pear-bubble-out" if out else "pear-bubble-in"],
            )
            if str(m.get("msg_id", "")).startswith("pending:"):
                lbl.set_opacity(0.6)
            self.chat_box.append(lbl)
        # Stick to the newest message.
        GLib.idle_add(lambda: (self.chat_scroll.get_vadjustment().set_value(
            self.chat_scroll.get_vadjustment().get_upper()), False)[1])

    def _send_sms(self) -> None:
        addr = self.sms_to.get_text().strip()
        text = self.sms_input.get_text().strip()
        if not self.selected_device_id or not addr or not text:
            return
        self.sms_input.set_text("")
        self._async_rpc(
            "send_sms",
            {
                "device_id": self.selected_device_id,
                "address": addr,
                "body": text,
                "thread_id": self.selected_thread_id or addr,
            },
            lambda *_: (self.reload_sms(), self._async_rpc(
                "get_thread",
                {"device_id": self.selected_device_id, "thread_id": self.selected_thread_id or addr},
                self._apply_thread,
            )) if self.selected_thread_id else (setattr(self, "selected_thread_id", addr), self.reload_sms(),
                                                self._reload_thread()),
        )

    def _reply_notif(self, reply_id: str, entry: Gtk.Entry) -> None:
        msg = entry.get_text().strip()
        if not msg or not self.selected_device_id:
            return
        entry.set_text("")
        self._async_rpc(
            "reply_notification",
            {"device_id": self.selected_device_id, "reply_id": reply_id, "message": msg},
            lambda *_: self.toast("Reply sent"),
        )

    # ------------------------------------------------------ Network & Bluetooth

    def _build_clipboard_page(self) -> None:
        page = Adw.PreferencesPage()
        g = Adw.PreferencesGroup(title="Clipboard",
                                 description="Copy on one device, paste on the other. Turn automatic sync on or off in Settings.")
        row = Adw.ActionRow(title="Send this PC's clipboard to the phone")
        b = Gtk.Button(label="Send", valign=Gtk.Align.CENTER, css_classes=["suggested-action", "pill"])
        b.connect("clicked", lambda *_: self._send_clipboard())
        row.add_suffix(b)
        g.add(row)
        page.add(g)
        self._add_page("clipboard", page)

    def _build_netbt_page(self) -> None:
        page = Adw.PreferencesPage()
        wg = Adw.PreferencesGroup(title="Wi-Fi &amp; Hotspot")
        r_sync = Adw.ActionRow(title="Share saved Wi-Fi networks",
                               subtitle="Your phone learns the networks this PC knows")
        bs = Gtk.Button(label="Sync Now", valign=Gtk.Align.CENTER, css_classes=["suggested-action", "pill"])
        bs.connect("clicked", lambda *_: self._do_dev_rpc("sync_wifi", {}, "Synced Wi-Fi profiles"))
        r_sync.add_suffix(bs)
        r_hot = Adw.ActionRow(title="Phone hotspot",
                              subtitle="Turn on your phone's hotspot and join it")
        bh = Gtk.Button(label="Connect", valign=Gtk.Align.CENTER, css_classes=["pill"])
        bh.connect("clicked", lambda *_: self._do_dev_rpc("request_hotspot", {"enable": True}, "Requested Hotspot"))
        r_hot.add_suffix(bh)
        wg.add(r_sync)
        wg.add(r_hot)
        page.add(wg)
        sound_page = Adw.PreferencesPage()
        self._build_device_media_group(sound_page)
        self._add_page("sound", sound_page)
        controls_page = Adw.PreferencesPage()
        self._build_phone_controls_group(controls_page)
        self._add_page("controls", controls_page)

        bg = Adw.PreferencesGroup(title="Bluetooth")
        r_bt = Adw.ActionRow(title="Pair over Bluetooth",
                             subtitle="Pair and connect this phone to the PC")
        bbt = Gtk.Button(label="Pair", valign=Gtk.Align.CENTER, css_classes=["suggested-action", "pill"])
        bbt.connect("clicked", lambda *_: self._do_dev_rpc("bluetooth_pair", {}, "Bluetooth pairing requested"))
        r_bt.add_suffix(bbt)
        bg.add(r_bt)
        self.bt_scan_grp = Adw.PreferencesGroup(title="Nearby devices")
        scan_btn = Gtk.Button(icon_name="view-refresh-symbolic", css_classes=["flat"], tooltip_text="Scan again")
        scan_btn.connect("clicked", lambda *_: self._refresh_bt())
        self.bt_scan_grp.set_header_suffix(scan_btn)
        page.add(bg)
        page.add(self.bt_scan_grp)
        self.bt_rows: list[Gtk.Widget] = []

        self._add_page("network", page)

    # ------------------------------------------- per-device Media & Phone Controls

    _RESOLUTIONS = ("640x480", "1280x720", "1920x1080")
    _PHONE_TOGGLES = (
        ("hotspot", "Hotspot", "network-wireless-hotspot-symbolic"),
        ("wifi", "Wi-Fi", "network-wireless-symbolic"),
        ("bluetooth", "Bluetooth", "bluetooth-symbolic"),
        ("mobile_data", "Mobile Data", "network-cellular-symbolic"),
        ("flashlight", "Flashlight", "weather-clear-symbolic"),
        ("dnd", "Do Not Disturb", "notifications-disabled-symbolic"),
        ("airplane", "Airplane Mode", "airplane-mode-symbolic"),
        ("sensors_off", "Sensors Off", "sensors-proximity-symbolic"),
        ("camera_access", "Camera Access", "camera-web-symbolic"),
        ("mic_access", "Mic Access", "audio-input-microphone-symbolic"),
    )
    _PHONE_ACTIONS = (
        ("lock", "Lock"),
        ("screenshot", "Screenshot"),
        ("notifications", "Notifications"),
    )

    def _build_device_media_group(self, page: Adw.PreferencesPage) -> None:
        self._devctl_busy = False
        g = Adw.PreferencesGroup(title="Sound, camera &amp; mic",
                                 description="What this phone shares with this PC")
        self.media_rows: dict[str, Any] = {}
        cam = Adw.SwitchRow(title="Camera to this computer",
                            subtitle="Use the phone camera as the \u201cPearConnect Camera\u201d webcam")
        lens = Adw.ComboRow(title="Lens", model=Gtk.StringList.new(["Back", "Front"]))
        res = Adw.ComboRow(title="Resolution", model=Gtk.StringList.new(list(self._RESOLUTIONS)))
        mic = Adw.SwitchRow(title="Phone mic as this computer's microphone",
                            subtitle="Appears as \u201cPearConnect Microphone\u201d")
        aud = Adw.SwitchRow(title="Play phone sound on this computer",
                            subtitle="Videos and music from the phone play through these speakers")
        listed = Adw.SwitchRow(title="Always show PearConnect Camera &amp; Mic in device lists",
                               subtitle="Keep them selectable in apps even while the phone isn't streaming")
        for key, row in (("camera", cam), ("mic", mic), ("phone_audio", aud), ("always_listed", listed)):
            row.connect("notify::active", self._on_media_pref_changed, key)
            self.media_rows[key] = row
        lens.connect("notify::selected", self._on_media_pref_changed, "lens")
        res.connect("notify::selected", self._on_media_pref_changed, "resolution")
        self.media_rows["lens"] = lens
        self.media_rows["resolution"] = res
        for row in (cam, lens, res, mic, aud, listed):
            g.add(row)
        self.media_group = g
        page.add(g)

    def _build_phone_controls_group(self, page: Adw.PreferencesPage) -> None:
        g = Adw.PreferencesGroup(title="Quick settings", description="Changes apply on your phone")
        self.phone_toggle_rows: dict[str, Adw.SwitchRow] = {}
        for key, title, icon in self._PHONE_TOGGLES:
            row = Adw.SwitchRow(title=title)
            row.add_prefix(Gtk.Image.new_from_icon_name(icon))
            row.connect("notify::active", self._on_phone_toggle, key)
            self.phone_toggle_rows[key] = row
            g.add(row)
        act_row = Adw.ActionRow(title="Actions")
        box = Gtk.Box(spacing=6, valign=Gtk.Align.CENTER)
        self.phone_action_btns: dict[str, Gtk.Button] = {}
        for key, label in self._PHONE_ACTIONS:
            b = Gtk.Button(label=label, css_classes=["pill"])
            b.connect("clicked", lambda _b, k=key: self._do_dev_rpc(
                "phone_toggle", {"action": k}, f"Sent {k.replace('_', ' ')} to phone"))
            self.phone_action_btns[key] = b
            box.append(b)
        act_row.add_suffix(box)
        g.add(act_row)
        self.phone_controls_group = g
        page.add(g)

    def _refresh_device_controls(self, d: dict[str, Any] | None) -> None:
        if not hasattr(self, "media_rows"):
            return
        self._devctl_busy = True
        try:
            online = bool(d and d.get("online") and d.get("paired"))
            prefs = (d or {}).get("media_prefs") or {}
            for key in ("camera", "mic", "phone_audio", "always_listed"):
                self.media_rows[key].set_active(bool(prefs.get(key, key != "phone_audio")))
            self.media_rows["lens"].set_selected(1 if prefs.get("lens") == "front" else 0)
            res = str(prefs.get("resolution") or "1280x720")
            self.media_rows["resolution"].set_selected(
                self._RESOLUTIONS.index(res) if res in self._RESOLUTIONS else 1)
            self.media_group.set_sensitive(bool(d and d.get("paired")))

            caps = (d or {}).get("phone_caps") or {}
            state = (d or {}).get("phone_state") or {}
            access = bool(caps.get("accessibility"))
            supported = set(caps.get("toggles") or [])
            for key, row in self.phone_toggle_rows.items():
                row.set_active(bool(state.get(key, key in ("camera_access", "mic_access"))))
                # Hotspot falls back to a one-tap phone notification without accessibility;
                # camera/mic access also work over USB debugging (adb sensor_privacy).
                ok = online and (key in ("hotspot", "camera_access", "mic_access")
                                 or (access and (not supported or key in supported)))
                row.set_sensitive(ok)
            actions = set(caps.get("actions") or [])
            for key, btn in self.phone_action_btns.items():
                btn.set_sensitive(online and access and (not actions or key in actions))
            if not online:
                hint = "Connect your phone to use these controls."
            elif not access:
                hint = "Turn on PearConnect in Android Accessibility settings"
            else:
                hint = ""
            self.phone_controls_group.set_description(hint)
        finally:
            self._devctl_busy = False

    def _on_media_pref_changed(self, row, _pspec, key: str) -> None:
        if self._devctl_busy or not self.selected_device_id:
            return
        if key == "lens":
            val: Any = "front" if row.get_selected() == 1 else "back"
        elif key == "resolution":
            idx = row.get_selected()
            val = self._RESOLUTIONS[idx] if 0 <= idx < len(self._RESOLUTIONS) else "1280x720"
        else:
            val = row.get_active()
        self._async_rpc("set_media_config", {"device_id": self.selected_device_id, key: val},
                        lambda r, e: self.toast(e or ("Saved" if (r or {}).get("ok")
                                                      else "Saved; phone will update when connected")))

    def _on_phone_toggle(self, row: Adw.SwitchRow, _pspec, key: str) -> None:
        if self._devctl_busy or not self.selected_device_id:
            return
        on = row.get_active()
        self._async_rpc("phone_toggle", {"device_id": self.selected_device_id,
                                         "toggle": key, "enable": on},
                        lambda r, e: self.toast(e or (f"Asked phone to turn {'on' if on else 'off'} "
                                                      f"{row.get_title()}" if (r or {}).get("ok")
                                                      else "Phone not reachable")))

    def _refresh_bt(self) -> None:
        self._async_rpc("bluetooth_devices", {}, self._apply_bt_devices)

    def _apply_bt_devices(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, list):
            return
        for r in self.bt_rows:
            self.bt_scan_grp.remove(r)
        self.bt_rows.clear()
        for d in res:
            rssi = f" · {d['rssi']} dBm" if d.get("rssi") is not None else ""
            row = Adw.ActionRow(
                title=GLib.markup_escape_text(d["name"]),
                subtitle=GLib.markup_escape_text(f"{d['mac']} · {'Connected' if d['connected'] else 'Paired' if d['paired'] else 'Available'}{rssi}"),
            )
            btn = Gtk.Button(label="Connect" if d["paired"] else "Pair", valign=Gtk.Align.CENTER, css_classes=["pill"])
            btn.connect("clicked", lambda _b, mac=d["mac"]: self._async_rpc("bluetooth_pair", {"mac": mac}, lambda r, _e: self.toast((r or {}).get("msg", "Done"))))
            row.add_suffix(btn)
            self.bt_scan_grp.add(row)
            self.bt_rows.append(row)

    # ---------------------------------------------------------- Settings & Mesh

    def _build_settings_page(self) -> None:
        page = Adw.PreferencesPage()
        g1 = Adw.PreferencesGroup(title="Pairing &amp; sync")
        self.set_switches: dict[str, Adw.SwitchRow] = {}
        for key, title, sub in (
            ("auto_pair_same_network", "Auto-pair on same Wi-Fi network",
             "Automatically pair PearConnect devices discovered on the same LAN"),
            ("auto_pair_pear_id", "Auto-trust same Pear ID devices",
             "Skip manual confirmation when signed in with the same Pear ID"),
            ("auto_accept_airdrop_trusted", "Auto-accept PearDrop from trusted devices", None),
            ("auto_wifi_sync", "Auto network sync (Wi-Fi &amp; Hotspot)", None),
            ("auto_bluetooth_pair", "Seamless Bluetooth pairing", None),
            ("bluetooth_proximity_popups", "Apple-style Bluetooth proximity popups", None),
            ("clipboard_sync", "Universal Clipboard sync", None),
            ("notifications_sync", "Mirror phone notifications", None),
            ("sms_sync", "Sync SMS &amp; Messages", None),
            ("calllog_sync", "Keep call history on this PC",
             "Calls stay here even after you clear the phone's call log"),
            ("filesync_enabled", "Continuous PearSync folder sync", None),
        ):
            sw = Adw.SwitchRow(title=title, subtitle=sub or "")
            sw.connect("notify::active", self._on_setting_toggled, key)
            self.set_switches[key] = sw
            g1.add(sw)
        page.add(g1)

        g2 = Adw.PreferencesGroup(title="Advanced",
                                  description="Relay server for staying connected away from home, and the PearSync folder")
        self.relay_entry = Adw.EntryRow(title="Relay URL (e.g. wss://relay.example.com:8765)", show_apply_button=True)
        self.relay_entry.connect("apply", lambda r: self._save_setting({"relay_url": r.get_text().strip()}))
        self.folder_entry = Adw.EntryRow(title="PearSync Folder", show_apply_button=True)
        self.folder_entry.connect("apply", lambda r: self._save_setting({"filesync_folder": r.get_text().strip()}))
        g2.add(self.relay_entry)
        g2.add(self.folder_entry)
        page.add(g2)

        self._add_page("settings", page)

    def _apply_settings(self, res: Any, err: str | None) -> None:
        if err or not isinstance(res, dict):
            return
        self.busy_settings = True
        for k, sw in self.set_switches.items():
            if k in res:
                sw.set_active(bool(res[k]))
        self.relay_entry.set_text(res.get("relay_url") or "")
        self.folder_entry.set_text(res.get("filesync_folder") or "")
        self.busy_settings = False

    def _on_setting_toggled(self, sw: Adw.SwitchRow, _pspec, key: str) -> None:
        if not self.busy_settings:
            self._save_setting({key: sw.get_active()})

    def _save_setting(self, patch: dict[str, Any]) -> None:
        self._async_rpc("update_settings", patch, lambda *_: self.toast("Settings saved"))

    # --------------------------------------------------------- Helpers & Banners

    def _do_dev_rpc(self, method: str, extra: dict[str, Any], ok_msg: str) -> None:
        if method not in ("unpair", "pair") and not self._phone_ready():
            return

        def done(r: Any, e: str | None) -> None:
            if e or (isinstance(r, dict) and r.get("ok") is False):
                why = e or (r or {}).get("error") or ""
                if "offline" in why.lower() or why.endswith(" failed") or not why:
                    why = OFFLINE_MSG if "offline" in why.lower() or not why else f"Couldn't reach the phone ({method.replace('_', ' ')})"
                self.toast(why)
                return
            self.toast((r or {}).get("msg") if isinstance(r, dict) and r.get("msg") else ok_msg)

        self._async_rpc(method, {"device_id": self.selected_device_id, **extra}, done)

    def _set_tile_active(self, key: str, active: bool) -> None:
        tile = getattr(self, "action_tiles", {}).get(key)
        if not tile:
            return
        if active:
            tile.add_css_class("pear-action-tile-active")
        else:
            tile.remove_css_class("pear-action-tile-active")

    def _pair_selected(self) -> None:
        paired = [d for d in self.devices_cache if d.get("paired")]
        if len(paired) >= MAX_PAIRED:
            self.toast(f"PearConnect supports up to {MAX_PAIRED} paired devices. Unpair one first.")
            return
        self._do_dev_rpc("pair", {"accept": True}, "Pairing sent")

    def _toggle_cam(self) -> None:
        if not self.selected_device_id:
            self.toast("Select a device first")
            return
        if (self.status_cache.get("camera") or {}).get("active"):
            self._async_rpc("stop_camera", {}, lambda r, e: (
                self.toast(e or "Camera stopped"), self._set_tile_active("Camera", False), self.reload_status()))
        else:
            self._quick_cam(start=True)

    def _toggle_mic(self) -> None:
        if not self.selected_device_id:
            self.toast("Select a device first")
            return
        if (self.status_cache.get("mic") or {}).get("active"):
            self._async_rpc("stop_mic", {}, lambda r, e: (
                self.toast(e or "Mic stopped"), self._set_tile_active("Mic", False), self.reload_status()))
        else:
            self._quick_mic(start=True)

    def _toggle_hotspot(self) -> None:
        d = self._current_device()
        if not d:
            self.toast("Select a device first")
            return
        on = bool((d.get("phone_state") or {}).get("hotspot"))
        self._do_dev_rpc("request_hotspot", {"enable": not on},
                         "Turning off phone hotspot" if on else "Requested Instant Hotspot")
        self._set_tile_active("Hotspot", not on)

    def _media_result(self, kind: str, result: Any, err: str | None) -> None:
        if err or not isinstance(result, dict):
            self.toast(err or f"Could not start Continuity {kind}")
        elif result.get("error"):
            self.toast(result["error"])
        else:
            self.toast(f"Continuity {kind} started")
            self._set_tile_active(kind, bool(result.get("active", True)))
        self.reload_status()

    def _toast_open(self, msg: str, path: str) -> None:
        t = Adw.Toast(title=GLib.markup_escape_text(msg), timeout=6, button_label="Open")
        t.connect("button-clicked", lambda *_: Gio.AppInfo.launch_default_for_uri(
            Gio.File.new_for_path(path).get_uri(), None))
        self.toasts.add_toast(t)

    def _take_photo(self) -> None:
        def done(r, e):
            if e or not (r or {}).get("ok"):
                self.toast(e or (r or {}).get("error") or "Could not take photo")
            else:
                self._toast_open(f"Saved {os.path.basename(r['path'])}", r["path"])
        self._async_rpc("camera_snapshot", {}, done)

    def _on_record_toggled(self, btn: Gtk.ToggleButton) -> None:
        def reset(active: bool) -> None:
            btn.handler_block(self._rec_handler)
            btn.set_active(active)
            btn.handler_unblock(self._rec_handler)
            btn.set_label("Stop Recording" if active else "Record Video")

        if btn.get_active():
            def started(r, e):
                if e or not (r or {}).get("ok"):
                    reset(False)
                    self.toast(e or (r or {}).get("error") or "Could not start recording")
                else:
                    reset(True)
                    self.toast("Recording phone camera…")
            self._async_rpc("camera_record_start", {}, started)
        else:
            def stopped(r, e):
                reset(False)
                path = (r or {}).get("path") or ""
                if path and os.path.exists(path):
                    self._toast_open(f"Saved {os.path.basename(path)}", path)
                else:
                    self.toast(e or "Recording stopped")
            self._async_rpc("camera_record_stop", {}, stopped)

    def show_connect_dialog(self, *_args) -> None:
        dlg = Adw.Dialog(title="Connect a Device", content_width=420)
        tv = Adw.ToolbarView()
        tv.add_top_bar(Adw.HeaderBar())
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12,
                      margin_top=6, margin_bottom=18, margin_start=18, margin_end=18)
        n_paired = sum(1 for d in self.devices_cache if d.get("paired"))
        box.append(Gtk.Label(label=f"{n_paired} of {MAX_PAIRED} devices paired. Choose how to connect:",
                             xalign=0, wrap=True, css_classes=["dim-label"]))
        lb = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE, css_classes=["boxed-list"])
        for title, sub, icon, fn in (
            ("Show pairing QR", "Scan with PearConnect on your phone", "qr-code-symbolic", self.show_pair_qr),
            ("Connect by IP / Mesh", "LAN, Tailscale or WireGuard address", "network-workgroup-symbolic", self.ask_connect_ip),
            ("Pair via USB debugging", "Phone connected by USB cable with debugging on", "drive-removable-media-symbolic", self.ask_pair_usb),
        ):
            row = Adw.ActionRow(title=title, subtitle=sub, activatable=True)
            row.add_prefix(Gtk.Image(icon_name=icon))
            row.add_suffix(Gtk.Image(icon_name="go-next-symbolic"))
            row.connect("activated", lambda _r, f=fn: (dlg.close(), f()))
            lb.append(row)
        box.append(lb)
        tv.set_content(box)
        dlg.set_child(tv)
        dlg.present(self)

    def _quick_cam(self, start: bool = False) -> None:
        if not self._phone_ready():
            return
        self.show_page("camera")
        if start or not (self.status_cache.get("camera") or {}).get("active"):
            self._async_rpc("start_camera", {"device_id": self.selected_device_id},
                            lambda result, err: self._media_result("Camera", result, err))

    def _quick_mic(self, start: bool = False) -> None:
        if not self._phone_ready():
            return
        self.show_page("camera")
        if start or not (self.status_cache.get("mic") or {}).get("active"):
            self._async_rpc("start_mic", {"device_id": self.selected_device_id},
                            lambda result, err: self._media_result("Mic", result, err))

    def _toggle_lens(self) -> None:
        cur = (self.status_cache.get("camera") or {}).get("lens", "back")
        nxt = "front" if cur != "front" else "back"
        self._async_rpc("camera_control", {"lens": nxt}, lambda *_: self.toast(f"Lens: {nxt}"))

    def _enable_v4l2_driver(self, *_args) -> None:
        cmds = " && ".join(enable_v4l2_commands())
        subprocess.Popen(["pkexec", "/bin/bash", "-c", cmds])
        self.toast("Installing & loading PearConnect virtual camera driver…")

    def _send_clipboard(self) -> None:
        if not self.selected_device_id:
            self.toast("Select a device first")
            return
        disp = Gdk.Display.get_default()
        if not disp:
            return

        def got(cb, res):
            try:
                text = cb.read_text_finish(res) or ""
            except GLib.Error:
                text = ""
            if not text:
                self.toast("Clipboard is empty or not text")
                return
            self._do_dev_rpc("send_clipboard", {"text": text}, "Clipboard sent")
        disp.get_clipboard().read_text_async(None, got)

    def _pick_and_send_file(self) -> None:
        if not self.selected_device_id:
            self.toast("Select a device first")
            return
        dlg = Gtk.FileDialog(title="Send via PearDrop")
        dlg.open(self, None, self._on_file_picked)

    def _on_file_picked(self, dlg: Gtk.FileDialog, res: Gio.AsyncResult) -> None:
        try:
            f = dlg.open_finish(res)
        except GLib.Error:
            return
        path = f.get_path() if f else None
        if path:
            self._do_dev_rpc("send_file", {"path": path}, f"Sending {os.path.basename(path)}…")

    def on_window_drop(self, _target, val, _x, _y) -> bool:
        if not self.selected_device_id:
            self.toast("Select a device to send files to")
            return False
        for f in val.get_files():
            p = f.get_path()
            if p:
                self._do_dev_rpc("send_file", {"path": p}, f"PearDrop: sending {os.path.basename(p)}")
        return True

    def _open_pearsync(self) -> None:
        folder = self.folder_entry.get_text().strip() or str(Path.home() / "PearSync")
        Path(folder).mkdir(parents=True, exist_ok=True)
        Gio.AppInfo.launch_default_for_uri(Gio.File.new_for_path(folder).get_uri(), None)

    def ask_connect_ip(self, *_args) -> None:
        entry = Adw.EntryRow(title="LAN or Tailscale/WireGuard IP")
        lb = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE, css_classes=["boxed-list"])
        lb.append(entry)
        dlg = Adw.AlertDialog(heading="Connect Directly by IP", body="Works on LAN, Tailscale, or WireGuard Mesh.")
        dlg.set_extra_child(lb)
        dlg.add_response("cancel", "Cancel")
        dlg.add_response("go", "Connect")
        dlg.set_response_appearance("go", Adw.ResponseAppearance.SUGGESTED)

        def resp(_d, r):
            ip = entry.get_text().strip()
            if r == "go" and ip:
                self.toast(f"Probing {ip}…")
                self._async_rpc("connect_ip", {"ip": ip},
                                lambda result, error: self.toast(
                                    error or ("Device connected" if result and result.get("ok") else "No PearConnect device answered at that address")))
        dlg.connect("response", resp)
        dlg.present(self)

    def ask_pair_usb(self, *_args) -> None:
        self._async_rpc("adb_devices", {}, lambda devices, err: self._usb_devices_ready(devices, err))

    def _usb_devices_ready(self, devices, err) -> None:
        if err:
            self.toast(f"Could not check USB debugging: {err}")
            return
        devices = devices or []
        authorized = [d for d in devices if d.get("state") == "device"]
        if not authorized:
            self.toast("Connect and authorize a phone with USB debugging enabled")
            return
        choices = [f"{d.get('model', 'Android device')} · {d['serial']}" for d in authorized]
        model = Gtk.StringList.new(choices)
        dropdown = Gtk.DropDown(model=model)
        dlg = Adw.AlertDialog(heading="Pair via USB debugging",
                              body="Open PearConnect on the phone and tap Discover nearby devices.")
        dlg.set_extra_child(dropdown)
        dlg.add_response("cancel", "Cancel")
        dlg.add_response("pair", "Start pairing")
        dlg.set_response_appearance("pair", Adw.ResponseAppearance.SUGGESTED)
        def response(_dlg, response_id):
            if response_id == "pair":
                device = authorized[dropdown.get_selected()]
                self._async_rpc("pair_usb", {"serial": device["serial"]},
                                lambda result, error: self.toast(error or result.get("message", "USB pairing started")))
        dlg.connect("response", response)
        dlg.present(self)

    def show_pair_qr(self, *_args) -> None:
        self._async_rpc("status", {}, lambda state, err: self._show_pair_qr_ready(state, err))

    def _show_pair_qr_ready(self, state, err) -> None:
        if err or not state:
            self.toast(f"Could not prepare pairing QR: {err or 'PearConnect unavailable'}")
            return
        ips = [ip for ip in state.get("local_ips", []) if not ip.startswith("127.")]
        if not ips:
            self.toast("Connect this computer to Wi-Fi or Ethernet before showing a pairing QR")
            return
        device_id = state.get("device_id", "")
        payload = f"pearconnect://pair?host={ips[0]}&port={state.get('port', 1716)}&device_id={device_id}"
        path = Path(os.environ.get("XDG_RUNTIME_DIR", "/tmp")) / f"pearconnect-pair-{os.getuid()}.png"
        try:
            subprocess.run(["qrencode", "-o", str(path), "-s", "8", payload], check=True, timeout=5,
                           stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        except (OSError, subprocess.SubprocessError) as e:
            self.toast(f"QR generator unavailable: {e}")
            return
        image = Gtk.Picture.new_for_filename(str(path))
        image.set_size_request(300, 300)
        image.set_content_fit(Gtk.ContentFit.CONTAIN)
        dlg = Adw.AlertDialog(heading="Scan to pair with PearConnect",
                              body=f"Connect both devices to this network. Phone: {ips[0]} · TCP {state.get('port', 1716)}")
        dlg.set_extra_child(image)
        dlg.add_response("close", "Close")
        dlg.present(self)

    def _show_offer_banner(self, transfer: dict[str, Any]) -> None:
        self.banner_box.set_visible(True)
        b = Adw.Banner(
            title=f"PearDrop from {transfer['device_name']}: {transfer['filename']} ({_fmt_bytes(transfer['size'])})",
            button_label="Accept",
            revealed=True,
        )
        b.connect("button-clicked", lambda *_: (
            self._async_rpc("accept_transfer", {"transfer_id": transfer["transfer_id"]}, lambda *_: self.reload_transfers()),
            self.banner_box.remove(b),
        ))
        self.banner_box.append(b)

    def _show_proximity_banner(self, bt: dict[str, Any]) -> None:
        self.banner_box.set_visible(True)
        b = Adw.Banner(
            title=f"Nearby Bluetooth Device: {bt.get('name', bt.get('mac', ''))}",
            button_label="Connect",
            revealed=True,
        )
        b.connect("button-clicked", lambda *_: (
            self._async_rpc("bluetooth_pair", {"mac": bt.get("mac", "")}, lambda r, _e: self.toast((r or {}).get("msg", "Connected"))),
            self.banner_box.remove(b),
        ))
        self.banner_box.append(b)


class PearConnectApp(Adw.Application):
    def __init__(self):
        super().__init__(application_id=APP_ID, flags=Gio.ApplicationFlags.HANDLES_COMMAND_LINE)
        self.win: PearConnectWindow | None = None

    def do_startup(self) -> None:
        Adw.Application.do_startup(self)
        disp = Gdk.Display.get_default()
        if disp:
            css = Gtk.CssProvider()
            tiles = {c for _sec, items in NAV for *_x, c in items}
            css.load_from_string(CSS + "".join(
                f".pear-tile-{c[1:].lower()} {{ background: {c}; }}\n" for c in tiles))
            Gtk.StyleContext.add_provider_for_display(disp, css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)

    def do_command_line(self, cmdline) -> int:
        args = cmdline.get_arguments()[1:]
        tab = "overview"
        for a in args:
            if a.startswith("--tab="):
                tab = a.split("=", 1)[1]
            elif a == "--files":
                tab = "files"
            elif a == "--camera" or a == "--media":
                tab = "media"
            elif a == "--messages":
                tab = "messages"
            elif a == "--network":
                tab = "netbt"
            elif a == "--settings":
                tab = "settings"
        if not self.win:
            self.win = PearConnectWindow(self, initial_tab=tab)
        else:
            self.win.show_page(tab)
        self.win.present()
        for a in args:
            if a.startswith("--send-file="):
                path = a.split("=", 1)[1]
                GLib.timeout_add(800, lambda p=path: (
                    self.win and self.win._do_dev_rpc("send_file", {"path": p}, f"Sending {os.path.basename(p)}"),
                    False,
                )[1])
        return 0


def main(argv: list[str] | None = None) -> int:
    return PearConnectApp().run(argv if argv is not None else sys.argv)
