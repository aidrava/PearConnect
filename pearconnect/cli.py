"""PearConnect CLI (`pearconnect-cli`) & JSON-RPC client for pearconnectd."""

from __future__ import annotations

import argparse
import json
import time
import socket
import sys
from typing import Any

from .daemon import default_socket_path


def rpc_call(method: str, params: dict[str, Any] | None = None,
             timeout: float = 5.0, socket_path=None) -> Any:
    sp = socket_path or default_socket_path()
    req = json.dumps({"id": 1, "method": method, "params": params or {}}, separators=(",", ":")) + "\n"
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout)
        s.connect(str(sp))
        s.sendall(req.encode("utf-8"))
        buf = bytearray()
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf.extend(chunk)
            if b"\n" in buf:
                break
    raw = bytes(buf).split(b"\n", 1)[0].decode("utf-8")
    resp = json.loads(raw)
    if "error" in resp and resp["error"]:
        raise RuntimeError(str(resp["error"]))
    return resp.get("result")


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(prog="pearconnect-cli", description="PearConnect Continuity CLI")
    p.add_argument("-l", "--list", action="store_true", help="List discovered and paired devices")
    p.add_argument("--status", action="store_true", help="Show local PearConnect status JSON")
    p.add_argument("--refresh", action="store_true", help="Broadcast LAN discovery now")
    p.add_argument("-d", "--device", default="", help="Target device ID")
    p.add_argument("--pair", action="store_true", help="Pair with --device")
    p.add_argument("--unpair", action="store_true", help="Unpair --device")
    p.add_argument("--ping", nargs="?", const="Ping from PearConnect", help="Send ping")
    p.add_argument("--ring", action="store_true", help="Ring --device")
    p.add_argument("--share", metavar="FILE", help="Send file via PearDrop")
    p.add_argument("--sync", action="store_true", help="Trigger FileSync with --device")
    p.add_argument("--health", action="store_true", help="Request and display phone health metrics")
    p.add_argument("--camera", choices=["start", "stop"], help="Start/stop Continuity Camera")
    p.add_argument("--mic", choices=["start", "stop"], help="Start/stop Continuity Microphone")
    p.add_argument("--sync-wifi", action="store_true", help="Sync saved Wi-Fi networks to --device")
    p.add_argument("--bt-pair", action="store_true", help="Bluetooth pair & connect --device")
    p.add_argument("--calls", nargs="?", const=50, type=int, metavar="N", help="Show the last N saved calls")
    p.add_argument("--sms", nargs=2, metavar=("NUMBER", "MESSAGE"), help="Send SMS via --device")
    p.add_argument("--connect-ip", metavar="IP", help="Connect directly to a LAN/Tailscale/WireGuard IP")
    p.add_argument("--pair-usb", metavar="SERIAL", nargs="?", const="", help="Pair over USB debugging (optionally select adb serial)")
    args = p.parse_args(argv)

    try:
        if args.refresh:
            print(json.dumps(rpc_call("refresh"), indent=2))
            return 0
        if args.status:
            print(json.dumps(rpc_call("status"), indent=2))
            return 0
        if args.connect_ip:
            print(json.dumps(rpc_call("connect_ip", {"ip": args.connect_ip}), indent=2))
            return 0
        if args.pair_usb is not None:
            print(json.dumps(rpc_call("pair_usb", {"serial": args.pair_usb}), indent=2))
            return 0
        if args.list:
            devs = rpc_call("list_devices")
            for d in devs:
                tr = d.get("best_transport") or ("paired" if d.get("paired") else "offline")
                bat = (d.get("health") or {}).get("battery_level")
                bstr = f" | {bat}%" if isinstance(bat, int) and bat >= 0 else ""
                print(f"{d['name']} ({d['device_id']}) [{tr}]{' [PAIRED]' if d.get('paired') else ''}{bstr}")
            return 0

        did = args.device
        if not did:
            devs = rpc_call("list_devices")
            online = [d for d in devs if d.get("online")]
            if online:
                did = online[0]["device_id"]
            elif devs:
                did = devs[0]["device_id"]

        if not did:
            print("No devices available. Pass --device ID or run --refresh.", file=sys.stderr)
            return 1

        if args.pair:
            print(json.dumps(rpc_call("pair", {"device_id": did, "accept": True})))
        elif args.unpair:
            print(json.dumps(rpc_call("unpair", {"device_id": did})))
        elif args.ping is not None:
            print(json.dumps(rpc_call("ping_device", {"device_id": did, "message": args.ping})))
        elif args.ring:
            print(json.dumps(rpc_call("ring_device", {"device_id": did})))
        elif args.share:
            print(json.dumps(rpc_call("send_file", {"device_id": did, "path": args.share})))
        elif args.sync:
            print(json.dumps(rpc_call("trigger_filesync", {"device_id": did})))
        elif args.health:
            print(json.dumps(rpc_call("request_health", {"device_id": did}), indent=2))
        elif args.camera == "start":
            print(json.dumps(rpc_call("start_camera", {"device_id": did})))
        elif args.camera == "stop":
            print(json.dumps(rpc_call("stop_camera", {"device_id": did})))
        elif args.mic == "start":
            print(json.dumps(rpc_call("start_mic", {"device_id": did})))
        elif args.mic == "stop":
            print(json.dumps(rpc_call("stop_mic", {"device_id": did})))
        elif args.sync_wifi:
            print(json.dumps(rpc_call("sync_wifi", {"device_id": did})))
        elif args.bt_pair:
            print(json.dumps(rpc_call("bluetooth_pair", {"device_id": did})))
        elif args.calls:
            for c in reversed(rpc_call("call_log", {"device_id": did, "limit": args.calls})):
                when = time.strftime("%Y-%m-%d %H:%M", time.localtime(c["date_ms"] / 1000))
                print(f"{when}  {c['kind']:<10} {c['duration']:>5}s  {c['name'] or ''} {c['number']}")
        elif args.sms:
            print(json.dumps(rpc_call("send_sms", {
                "device_id": did, "address": args.sms[0], "body": args.sms[1],
            })))
        else:
            p.print_help()
        return 0
    except Exception as e:
        print(f"pearconnect-cli: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
