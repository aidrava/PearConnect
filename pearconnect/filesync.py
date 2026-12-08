"""PearDrop (AirDrop-style transfer) & Bidirectional Folder FileSync for PearConnect.

Supports:
  * Direct TCP stream transfers on LAN / Tailscale-WireGuard Mesh (port 1739-1764)
  * Chunked packet transfers over PearConnect Relay across any network
  * Safe path traversal guarding, atomic writes, SHA-256 verification
  * Bidirectional folder sync (`~/PearSync`) with snapshot-based conflict handling
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import mimetypes
import os
import re
import time
import uuid
from dataclasses import dataclass, field, asdict
from pathlib import Path
from typing import Any, Awaitable, Callable

from . import TRANSFER_PORT_RANGE
from .protocol import (
    DATA_DIR,
    PKT_PEAR_AIRDROP_OFFER,
    PKT_PEAR_AIRDROP_RESP,
    PKT_PEAR_FILESYNC_DEL,
    PKT_PEAR_FILESYNC_GET,
    PKT_PEAR_FILESYNC_MANIFEST,
    PKT_PEAR_FILESYNC_PUT,
    PKT_SHARE,
    build_packet,
)

SYNC_STATE_FILE = DATA_DIR / "filesync_state.json"
CHUNK_SIZE = 65536


def safe_filename(name: str) -> str:
    base = os.path.basename(name or "file")
    base = re.sub(r"[\x00-\x1f/\\]+", "_", base).strip(".")
    return base or "received_file"


def unique_dest_path(folder: Path, filename: str) -> Path:
    folder.mkdir(parents=True, exist_ok=True)
    clean = safe_filename(filename)
    target = folder / clean
    if not target.exists():
        return target
    stem, ext = os.path.splitext(clean)
    for i in range(1, 1000):
        cand = folder / f"{stem} ({i}){ext}"
        if not cand.exists():
            return cand
    return folder / f"{stem}-{uuid.uuid4().hex[:6]}{ext}"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def safe_rel_path(sync_root: Path, rel: str) -> Path | None:
    """Resolve a relative sync path inside sync_root, rejecting any traversal."""
    rel = (rel or "").replace("\\", "/").lstrip("/")
    if not rel or ".." in Path(rel).parts:
        return None
    resolved = (sync_root / rel).resolve()
    root_res = sync_root.resolve()
    if resolved == root_res or not str(resolved).startswith(str(root_res) + os.sep):
        return None
    return resolved


@dataclass
class TransferRecord:
    transfer_id: str
    device_id: str
    device_name: str
    filename: str
    size: int
    direction: str  # "in" | "out"
    status: str = "pending"  # pending | offered | transferring | done | declined | failed
    transferred: int = 0
    sha256: str = ""
    mime: str = ""
    save_path: str = ""
    error: str = ""
    created_at: float = field(default_factory=time.time)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


class PearDropManager:
    """Manages AirDrop-style file offers, direct TCP streaming, and relay chunks."""

    def __init__(
        self,
        send_pkt_fn: Callable[[str, dict[str, Any]], Awaitable[bool]],
        get_peer_ip_fn: Callable[[str], str],
        get_best_transport_fn: Callable[[str], str | None],
        settings_getter: Callable[[], dict[str, Any]],
        on_update: Callable[[TransferRecord], None] | None = None,
    ):
        self.send_pkt = send_pkt_fn
        self.get_peer_ip = get_peer_ip_fn
        self.get_best_transport = get_best_transport_fn
        self.get_settings = settings_getter
        self.on_update = on_update

        self.transfers: dict[str, TransferRecord] = {}
        self._incoming_buffers: dict[str, dict[str, Any]] = {}
        self._outgoing_files: dict[str, Path] = {}
        self._servers: list[asyncio.AbstractServer] = []

    def list_transfers(self) -> list[dict[str, Any]]:
        items = sorted(self.transfers.values(), key=lambda x: x.created_at, reverse=True)
        return [t.to_dict() for t in items[:50]]

    def _emit(self, rec: TransferRecord) -> None:
        if self.on_update:
            self.on_update(rec)

    async def _open_payload_server(self, file_path: Path, transfer_id: str) -> int:
        async def handle_client(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
            rec = self.transfers.get(transfer_id)
            try:
                if rec:
                    rec.status = "transferring"
                    self._emit(rec)
                with file_path.open("rb") as fh:
                    while True:
                        chunk = fh.read(CHUNK_SIZE)
                        if not chunk:
                            break
                        writer.write(chunk)
                        await writer.drain()
                        if rec:
                            rec.transferred += len(chunk)
                            self._emit(rec)
                if rec:
                    rec.status = "done"
                    self._emit(rec)
            except Exception as e:
                if rec:
                    rec.status = "failed"
                    rec.error = str(e)
                    self._emit(rec)
            finally:
                try:
                    writer.close()
                except OSError:
                    pass

        for port in range(TRANSFER_PORT_RANGE[0], TRANSFER_PORT_RANGE[1] + 1):
            try:
                srv = await asyncio.start_server(handle_client, "0.0.0.0", port)
                self._servers.append(srv)
                return port
            except OSError:
                continue
        srv = await asyncio.start_server(handle_client, "0.0.0.0", 0)
        self._servers.append(srv)
        return srv.sockets[0].getsockname()[1]

    async def send_file(self, device_id: str, device_name: str, file_path: str) -> TransferRecord:
        p = Path(file_path).expanduser().resolve()
        if not p.is_file():
            raise FileNotFoundError(f"Not a file: {file_path}")
        size = p.stat().st_size
        digest = await asyncio.to_thread(sha256_file, p)
        mime = mimetypes.guess_type(p.name)[0] or "application/octet-stream"
        tid = uuid.uuid4().hex[:16]

        rec = TransferRecord(
            transfer_id=tid,
            device_id=device_id,
            device_name=device_name,
            filename=p.name,
            size=size,
            direction="out",
            status="pending",
            sha256=digest,
            mime=mime,
            save_path=str(p),
        )
        self.transfers[tid] = rec
        self._outgoing_files[tid] = p
        self._emit(rec)

        transport = self.get_best_transport(device_id)
        if transport in ("lan", "mesh"):
            port = await self._open_payload_server(p, tid)
            offer = build_packet(
                PKT_PEAR_AIRDROP_OFFER,
                {
                    "transferId": tid,
                    "filename": p.name,
                    "size": size,
                    "sha256": digest,
                    "mime": mime,
                    "port": port,
                },
            )
            await self.send_pkt(device_id, offer)
            # Also send standard KDE Connect share.request for stock KDE Connect compatibility
            share_pkt = build_packet(
                PKT_SHARE,
                {"filename": p.name, "open": False},
                payload_size=size,
                payload_info={"port": port},
            )
            ok = await self.send_pkt(device_id, share_pkt)
            if not ok:
                rec.status = "failed"
                rec.error = "Device unreachable"
                self._emit(rec)
        else:
            # Relay / non-direct fallback: send offer + stream chunks over relay packets
            offer = build_packet(
                PKT_PEAR_AIRDROP_OFFER,
                {
                    "transferId": tid,
                    "filename": p.name,
                    "size": size,
                    "sha256": digest,
                    "mime": mime,
                    "mode": "relay_chunks",
                },
            )
            ok = await self.send_pkt(device_id, offer)
            if ok:
                asyncio.create_task(self._send_relay_chunks(device_id, tid, p))
            else:
                rec.status = "failed"
                rec.error = "Device unreachable"
                self._emit(rec)
        return rec

    async def _send_relay_chunks(self, device_id: str, tid: str, p: Path) -> None:
        rec = self.transfers[tid]
        rec.status = "transferring"
        self._emit(rec)
        try:
            seq = 0
            with p.open("rb") as fh:
                while True:
                    chunk = fh.read(32768)
                    if not chunk:
                        break
                    pkt = build_packet(
                        "pearconnect.airdrop.chunk",
                        {
                            "transferId": tid,
                            "seq": seq,
                            "data": base64.b64encode(chunk).decode("ascii"),
                            "eof": False,
                        },
                    )
                    if not await self.send_pkt(device_id, pkt):
                        raise ConnectionError("Relay disconnected during transfer")
                    rec.transferred += len(chunk)
                    seq += 1
                    self._emit(rec)
            await self.send_pkt(
                device_id,
                build_packet(
                    "pearconnect.airdrop.chunk",
                    {"transferId": tid, "seq": seq, "data": "", "eof": True},
                ),
            )
            rec.status = "done"
        except Exception as e:
            rec.status = "failed"
            rec.error = str(e)
        self._emit(rec)

    async def handle_offer_or_share(self, device_id: str, device_name: str,
                                    pkt: dict[str, Any], trusted_auto: bool) -> TransferRecord | None:
        ptype = pkt.get("type")
        body = pkt.get("body", {})
        if ptype == PKT_SHARE and body.get("text"):
            return None  # Text shares handled by clipboard/notifications
        if ptype == PKT_SHARE and body.get("url"):
            return None

        tid = str(body.get("transferId") or f"kdec-{pkt.get('id', uuid.uuid4().hex[:8])}")
        filename = safe_filename(body.get("filename") or "shared_file")
        size = int(body.get("size") or pkt.get("payloadSize") or 0)
        port = int(body.get("port") or (pkt.get("payloadTransferInfo") or {}).get("port") or 0)
        mode = body.get("mode") or ("tcp" if port else "relay_chunks")
        digest = str(body.get("sha256") or "")
        mime = str(body.get("mime") or mimetypes.guess_type(filename)[0] or "application/octet-stream")

        if tid in self.transfers:
            return self.transfers[tid]

        dest_dir = Path(self.get_settings().get("downloads_folder") or str(Path.home() / "Downloads"))
        dest_path = unique_dest_path(dest_dir, filename)

        rec = TransferRecord(
            transfer_id=tid,
            device_id=device_id,
            device_name=device_name,
            filename=filename,
            size=size,
            direction="in",
            status="offered",
            sha256=digest,
            mime=mime,
            save_path=str(dest_path),
        )
        self.transfers[tid] = rec
        self._incoming_buffers[tid] = {
            "port": port,
            "mode": mode,
            "tmp": dest_path.with_suffix(dest_path.suffix + ".pearpart"),
            "dest": dest_path,
            "accepted": False,
        }
        self._emit(rec)

        if self.get_settings().get("auto_accept_airdrop_trusted", True) and trusted_auto:
            await self.accept_transfer(tid)
        return rec

    async def accept_transfer(self, transfer_id: str) -> bool:
        rec = self.transfers.get(transfer_id)
        info = self._incoming_buffers.get(transfer_id)
        if not rec or not info:
            return False
        info["accepted"] = True
        await self.send_pkt(
            rec.device_id,
            build_packet(PKT_PEAR_AIRDROP_RESP, {"transferId": transfer_id, "accepted": True}),
        )
        if info["mode"] == "tcp" and info["port"]:
            asyncio.create_task(self._download_tcp(rec, info))
        else:
            rec.status = "transferring"
            self._emit(rec)
        return True

    async def decline_transfer(self, transfer_id: str) -> bool:
        rec = self.transfers.get(transfer_id)
        info = self._incoming_buffers.pop(transfer_id, None)
        if not rec:
            return False
        rec.status = "declined"
        self._emit(rec)
        if info and info["tmp"].exists():
            try:
                info["tmp"].unlink()
            except OSError:
                pass
        await self.send_pkt(
            rec.device_id,
            build_packet(PKT_PEAR_AIRDROP_RESP, {"transferId": transfer_id, "accepted": False}),
        )
        return True

    async def _download_tcp(self, rec: TransferRecord, info: dict[str, Any]) -> None:
        ip = self.get_peer_ip(rec.device_id)
        port = info["port"]
        tmp: Path = info["tmp"]
        dest: Path = info["dest"]
        tmp.parent.mkdir(parents=True, exist_ok=True)
        rec.status = "transferring"
        self._emit(rec)
        try:
            reader, writer = await asyncio.wait_for(asyncio.open_connection(ip, port), timeout=10)
            h = hashlib.sha256()
            with tmp.open("wb") as fh:
                while True:
                    chunk = await reader.read(CHUNK_SIZE)
                    if not chunk:
                        break
                    fh.write(chunk)
                    h.update(chunk)
                    rec.transferred += len(chunk)
                    self._emit(rec)
            writer.close()
            if rec.sha256 and h.hexdigest().lower() != rec.sha256.lower():
                raise ValueError("SHA-256 verification mismatch")
            os.replace(tmp, dest)
            rec.save_path = str(dest)
            rec.status = "done"
        except Exception as e:
            rec.status = "failed"
            rec.error = str(e)
            if tmp.exists():
                try:
                    tmp.unlink()
                except OSError:
                    pass
        self._emit(rec)

    def handle_relay_chunk(self, device_id: str, body: dict[str, Any]) -> None:
        tid = str(body.get("transferId", ""))
        rec = self.transfers.get(tid)
        info = self._incoming_buffers.get(tid)
        if not rec or not info or rec.device_id != device_id:
            return
        if rec.status == "declined":
            return
        tmp: Path = info["tmp"]
        dest: Path = info["dest"]
        tmp.parent.mkdir(parents=True, exist_ok=True)
        if body.get("data"):
            raw = base64.b64decode(body["data"])
            with tmp.open("ab") as fh:
                fh.write(raw)
            rec.transferred += len(raw)
            rec.status = "transferring"
            self._emit(rec)
        if body.get("eof"):
            if tmp.exists():
                if rec.sha256 and sha256_file(tmp).lower() != rec.sha256.lower():
                    rec.status = "failed"
                    rec.error = "SHA-256 verification mismatch"
                    tmp.unlink(missing_ok=True)
                else:
                    os.replace(tmp, dest)
                    rec.status = "done"
                    rec.save_path = str(dest)
            else:
                dest.touch()
                rec.status = "done"
            self._emit(rec)


class FolderSyncManager:
    """Bidirectional Continuity Folder Sync (like iCloud Drive / PearSync)."""

    def __init__(
        self,
        send_pkt_fn: Callable[[str, dict[str, Any]], Awaitable[bool]],
        settings_getter: Callable[[], dict[str, Any]],
        on_sync_event: Callable[[dict[str, Any]], None] | None = None,
    ):
        self.send_pkt = send_pkt_fn
        self.get_settings = settings_getter
        self.on_sync_event = on_sync_event
        self.state = self._load_state()
        self.last_sync_at: float = 0.0
        self.synced_count: int = 0

    def _load_state(self) -> dict[str, Any]:
        try:
            data = json.loads(SYNC_STATE_FILE.read_text(encoding="utf-8"))
            if isinstance(data, dict):
                return data
        except (OSError, ValueError):
            pass
        return {"snapshots": {}}

    def _save_state(self) -> None:
        SYNC_STATE_FILE.parent.mkdir(parents=True, exist_ok=True)
        tmp = SYNC_STATE_FILE.with_suffix(".tmp")
        tmp.write_text(json.dumps(self.state, indent=2), encoding="utf-8")
        os.replace(tmp, SYNC_STATE_FILE)

    def sync_root(self) -> Path:
        root = Path(self.get_settings().get("filesync_folder") or str(Path.home() / "PearSync"))
        root.mkdir(parents=True, exist_ok=True)
        return root

    def build_manifest(self) -> dict[str, dict[str, Any]]:
        root = self.sync_root()
        manifest: dict[str, dict[str, Any]] = {}
        for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
            dirnames[:] = [d for d in dirnames if not d.startswith(".")]
            for fn in filenames:
                if fn.startswith(".") or fn.endswith(".pearpart"):
                    continue
                fp = Path(dirpath) / fn
                if fp.is_symlink():
                    continue
                rel = str(fp.relative_to(root)).replace("\\", "/")
                st = fp.stat()
                manifest[rel] = {
                    "size": st.st_size,
                    "mtime": round(st.st_mtime, 3),
                    "sha256": sha256_file(fp),
                }
        return manifest

    async def push_manifest(self, device_id: str) -> int:
        if not self.get_settings().get("filesync_enabled", True):
            return 0
        manifest = await asyncio.to_thread(self.build_manifest)
        await self.send_pkt(
            device_id,
            build_packet(PKT_PEAR_FILESYNC_MANIFEST, {"files": manifest}),
        )
        return len(manifest)

    def compute_diff(
        self,
        device_id: str,
        remote_manifest: dict[str, dict[str, Any]],
        local_manifest: dict[str, dict[str, Any]],
    ) -> dict[str, list[str]]:
        """Return {'pull': [...], 'push': [...], 'conflict': [...], 'delete_local': [...]}."""
        prev: dict[str, dict[str, Any]] = self.state.get("snapshots", {}).get(device_id, {})
        all_paths = sorted(set(local_manifest) | set(remote_manifest) | set(prev))
        pull, push, conflict, delete_local = [], [], [], []
        for path in all_paths:
            loc = local_manifest.get(path)
            rem = remote_manifest.get(path)
            old = prev.get(path)
            if loc and rem:
                if loc["sha256"] == rem["sha256"]:
                    continue
                if old and loc["sha256"] == old["sha256"]:
                    pull.append(path)
                elif old and rem["sha256"] == old["sha256"]:
                    push.append(path)
                elif rem["mtime"] >= loc["mtime"]:
                    conflict.append(path)
                else:
                    push.append(path)
            elif rem and not loc:
                if old and rem["sha256"] == old["sha256"]:
                    pass  # Deleted locally -> caller can delete remote if desired
                else:
                    pull.append(path)
            elif loc and not rem:
                if old and loc["sha256"] == old["sha256"]:
                    delete_local.append(path)
                else:
                    push.append(path)
        return {"pull": pull, "push": push, "conflict": conflict, "delete_local": delete_local}

    async def handle_remote_manifest(self, device_id: str, device_name: str,
                                     remote_manifest: dict[str, dict[str, Any]]) -> None:
        if not self.get_settings().get("filesync_enabled", True):
            return
        local_manifest = await asyncio.to_thread(self.build_manifest)
        diff = self.compute_diff(device_id, remote_manifest, local_manifest)
        root = self.sync_root()

        for rel in diff["delete_local"]:
            target = safe_rel_path(root, rel)
            if target and target.exists():
                target.unlink()

        for rel in diff["conflict"]:
            target = safe_rel_path(root, rel)
            if target and target.exists():
                stem, ext = os.path.splitext(target.name)
                conflict_copy = target.with_name(f"{stem} (conflict {safe_filename(device_name)}){ext}")
                os.replace(target, conflict_copy)
            diff["pull"].append(rel)

        for rel in diff["pull"]:
            await self.send_pkt(device_id, build_packet(PKT_PEAR_FILESYNC_GET, {"path": rel}))

        for rel in diff["push"]:
            await self.send_file_entry(device_id, rel)

        self.last_sync_at = time.time()
        self.synced_count = len(local_manifest)
        merged_snap = dict(local_manifest)
        merged_snap.update(remote_manifest)
        self.state.setdefault("snapshots", {})[device_id] = merged_snap
        self._save_state()
        if self.on_sync_event:
            self.on_sync_event({"device_id": device_id, "diff": diff, "ts": self.last_sync_at})

    async def send_file_entry(self, device_id: str, rel: str) -> bool:
        root = self.sync_root()
        target = safe_rel_path(root, rel)
        if not target or not target.is_file():
            return False
        data = await asyncio.to_thread(target.read_bytes)
        if len(data) > 25 * 1024 * 1024:
            return False
        pkt = build_packet(
            PKT_PEAR_FILESYNC_PUT,
            {
                "path": rel,
                "mtime": target.stat().st_mtime,
                "sha256": hashlib.sha256(data).hexdigest(),
                "data": base64.b64encode(data).decode("ascii"),
            },
        )
        return await self.send_pkt(device_id, pkt)

    async def handle_file_put(self, device_id: str, body: dict[str, Any]) -> bool:
        root = self.sync_root()
        rel = str(body.get("path", ""))
        target = safe_rel_path(root, rel)
        if not target:
            return False
        raw = base64.b64decode(body.get("data", ""))
        expected = str(body.get("sha256", ""))
        if expected and hashlib.sha256(raw).hexdigest().lower() != expected.lower():
            return False
        target.parent.mkdir(parents=True, exist_ok=True)
        tmp = target.with_name(f".{target.name}.pearpart")
        tmp.write_bytes(raw)
        os.replace(tmp, target)
        mtime = body.get("mtime")
        if isinstance(mtime, (int, float)) and mtime > 0:
            try:
                os.utime(target, (mtime, mtime))
            except OSError:
                pass
        self.state.setdefault("snapshots", {}).setdefault(device_id, {})[rel] = {
            "size": len(raw),
            "mtime": round(target.stat().st_mtime, 3),
            "sha256": hashlib.sha256(raw).hexdigest(),
        }
        self._save_state()
        self.last_sync_at = time.time()
        return True

    async def handle_file_delete(self, device_id: str, rel: str) -> bool:
        root = self.sync_root()
        target = safe_rel_path(root, rel)
        if not target or not target.exists():
            return False
        target.unlink()
        self.state.setdefault("snapshots", {}).setdefault(device_id, {}).pop(rel, None)
        self._save_state()
        return True
