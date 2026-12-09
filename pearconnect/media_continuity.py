"""Continuity Camera & Continuity Microphone receiver for PearConnect.

Supports both:
  * Direct high-speed TCP binary stream (port 1765) on LAN / Mesh
  * Relay-friendly packet fallback (`pearconnect.camera.frame`, `pearconnect.mic.audio`)

Routes incoming video into v4l2loopback (`PearConnect Camera`) via GStreamer
while exposing live preview JPEG frames to the PearConnect UI, and routes
incoming audio into a PipeWire/PulseAudio virtual microphone (`PearConnect Microphone`).
Phone playback audio (frame 0x05 / `pearconnect.phone_audio.audio`) is played on the default output.
"""

from __future__ import annotations

import asyncio
import base64
import glob
import logging
import math
import os
import queue
import shutil
import struct
import subprocess
import threading
import time
from pathlib import Path
from typing import Any, Callable

from . import STREAM_PORT

FRAME_VIDEO_JPEG = 0x01
FRAME_VIDEO_H264 = 0x02
FRAME_AUDIO_PCM = 0x03
FRAME_AUDIO_OPUS = 0x04
FRAME_PHONE_AUDIO_PCM = 0x05
FRAME_KINDS = (FRAME_VIDEO_JPEG, FRAME_VIDEO_H264, FRAME_AUDIO_PCM, FRAME_AUDIO_OPUS,
               FRAME_PHONE_AUDIO_PCM)

MODPROBE_CONF = "/etc/modprobe.d/pearconnect-camera.conf"
MODULES_LOAD_CONF = "/etc/modules-load.d/pearconnect-camera.conf"
LOGGER = logging.getLogger(__name__)


def find_v4l2_device() -> str | None:
    """Return /dev/videoN path of the PearConnect or v4l2loopback camera, if loaded."""
    fallback = None
    for name_file in sorted(glob.glob("/sys/class/video4linux/video*/name")):
        try:
            label = Path(name_file).read_text(encoding="utf-8").strip()
        except OSError:
            continue
        dev = "/dev/" + Path(name_file).parent.name
        if "pearconnect" in label.lower():
            return dev
        if "loopback" in label.lower() or "dummy" in label.lower():
            fallback = fallback or dev
    return fallback


def v4l2_available() -> bool:
    return find_v4l2_device() is not None


def v4l2_module_installed() -> bool:
    modprobe = shutil.which("modprobe") or "/usr/sbin/modprobe"
    try:
        r = subprocess.run(
            [modprobe, "-n", "v4l2loopback"],
            capture_output=True,
            text=True,
            timeout=3,
        )
        if r.returncode == 0:
            return True
    except (OSError, subprocess.TimeoutExpired):
        pass
    return bool(glob.glob("/lib/modules/*/updates/dkms/v4l2loopback*") or
                glob.glob("/lib/modules/*/extra/v4l2loopback*"))


def enable_v4l2_commands() -> list[str]:
    """Root shell commands (compatible with PearTools Setup) to enable Continuity Camera."""
    cmds = []
    if not v4l2_module_installed():
        # This command is run under pkexec by the app, outside PearTools' setup
        # helper environment, so call the package manager directly.
        cmds.append(
            "if command -v apt-get >/dev/null 2>&1; then "
            "apt-get update && apt-get install -y v4l2loopback-dkms; "
            "else echo 'Install v4l2loopback-dkms with this system package manager first.' >&2; exit 1; fi"
        )
    cmds.append(
        f"printf 'v4l2loopback\\n' > {MODULES_LOAD_CONF}"
    )
    cmds.append(
        f"printf 'options v4l2loopback video_nr=9 exclusive_caps=1 card_label=\"PearConnect Camera\"\\n' > {MODPROBE_CONF}"
    )
    cmds.append("modprobe -r v4l2loopback 2>/dev/null || true")
    cmds.append('modprobe v4l2loopback video_nr=9 exclusive_caps=1 card_label="PearConnect Camera"')
    return cmds


def compute_pcm_rms(pcm_s16le: bytes) -> float:
    """Compute normalized [0.0, 1.0] RMS volume level from 16-bit signed LE PCM."""
    if len(pcm_s16le) < 2:
        return 0.0
    count = len(pcm_s16le) // 2
    samples = struct.unpack(f"<{count}h", pcm_s16le[: count * 2])
    acc = sum(s * s for s in samples)
    rms = math.sqrt(acc / max(1, count)) / 32768.0
    return min(1.0, max(0.0, rms * 2.5))


PLACEHOLDER_TEXT = "Phone camera not connected"
PLACEHOLDER_FPS = 2


def _parse_resolution(res: str) -> tuple[int, int]:
    try:
        w, h = (int(x) for x in str(res).lower().split("x", 1))
        if 160 <= w <= 3840 and 120 <= h <= 2160:
            return w, h
    except ValueError:
        pass
    return 1280, 720


def render_placeholder_jpeg(width: int, height: int, text: str = PLACEHOLDER_TEXT) -> bytes:
    """Render a single dark JPEG frame with a centred message using GStreamer."""
    if not shutil.which("gst-launch-1.0"):
        return b""
    base = ["gst-launch-1.0", "-q", "videotestsrc", "num-buffers=1", "pattern=solid-color",
            "foreground-color=0xff1c1c1e", "!",
            f"video/x-raw,width={width},height={height}"]
    tail = ["!", "videoconvert", "!", "jpegenc", "quality=80", "!", "fdsink", "fd=1"]
    overlay = ["!", "textoverlay", f"text={text}", "valignment=center", "halignment=center",
               f"font-desc=Sans {max(12, height // 24)}", "shaded-background=false"]
    for cmd in (base + overlay + tail, base + tail):
        try:
            r = subprocess.run(cmd, capture_output=True, timeout=10)
        except (OSError, subprocess.SubprocessError):
            continue
        if r.returncode == 0 and r.stdout.startswith(b"\xff\xd8"):
            return r.stdout
    return b""


class VirtualCameraBridge:
    """Receives camera frames and pushes them into v4l2loopback + UI callback.

    With ``always_listed`` on, a single JPEG->v4l2sink pipeline stays open and is fed a
    low-fps "Phone camera not connected" frame while no phone stream is active, so the
    exclusive_caps=1 loopback device keeps advertising itself as a capture device. Real
    JPEG frames go into the same pipeline (scaled to the same caps), so switching between
    placeholder and phone video does not reopen the device.
    """

    STALE_AFTER = 1.5  # seconds without phone frames before the placeholder resumes

    def __init__(self, on_preview: Callable[[str, bytes], None] | None = None):
        self.on_preview = on_preview
        self.active_device: str = ""
        self.lens: str = "back"
        self.resolution: str = "1280x720"
        self.fps: int = 30
        self.torch: bool = False
        self.center_stage: bool = False
        self.paused: bool = False
        self.codec: str = "jpeg"
        self.frames_received: int = 0
        self.last_frame_at: float = 0.0
        self.latest_jpeg: bytes = b""
        self.always_listed: bool = False
        self.output_resolution: str = "1280x720"
        self._gst_proc: subprocess.Popen | None = None
        self._gst_codec: str = ""
        self._lock = threading.RLock()
        self._placeholder: bytes = b""
        self._placeholder_res: str = ""
        self._idle_stop = threading.Event()
        self._idle_thread: threading.Thread | None = None

    # ---------------------------------------------------------------- placeholder
    def set_always_listed(self, enabled: bool, resolution: str | None = None) -> None:
        with self._lock:
            if resolution and resolution != self.output_resolution and not self._streaming():
                self.output_resolution = resolution
                self._close_gst()
            self.always_listed = bool(enabled)
        if self.always_listed:
            self._ensure_idle_thread()
        else:
            self._stop_idle_thread()
            with self._lock:
                if not self.active_device:
                    self._close_gst()

    def _streaming(self) -> bool:
        return bool(self.active_device) and (time.time() - self.last_frame_at) < self.STALE_AFTER

    def _ensure_idle_thread(self) -> None:
        if self._idle_thread and self._idle_thread.is_alive():
            return
        self._idle_stop.clear()
        self._idle_thread = threading.Thread(target=self._idle_loop, name="pearconnect-cam-idle",
                                             daemon=True)
        self._idle_thread.start()

    def _stop_idle_thread(self) -> None:
        self._idle_stop.set()
        t = self._idle_thread
        if t and t.is_alive() and t is not threading.current_thread():
            t.join(2.0)
        self._idle_thread = None

    def _idle_loop(self) -> None:
        while not self._idle_stop.wait(1.0 / PLACEHOLDER_FPS):
            if (time.time() - self.last_frame_at) < self.STALE_AFTER:
                continue  # phone video is flowing
            with self._lock:
                if self._placeholder_res != self.output_resolution:
                    w, h = _parse_resolution(self.output_resolution)
                    self._placeholder = render_placeholder_jpeg(w, h)
                    self._placeholder_res = self.output_resolution
                if not self._placeholder:
                    continue
                if self._gst_codec != "jpeg":
                    self._close_gst()
                    self._start_v4l2_pipeline("jpeg")
                self._write(self._placeholder)

    # ---------------------------------------------------------------- stream
    def start(self, device_id: str, lens: str = "back", resolution: str = "1280x720",
              fps: int = 30) -> dict[str, Any]:
        with self._lock:
            self.active_device = device_id
            self.lens = lens
            self.resolution = resolution
            self.fps = fps
            self.paused = False
            self.frames_received = 0
            if self._gst_proc is None:
                self._start_v4l2_pipeline("jpeg")
        return self.status()

    def _start_v4l2_pipeline(self, codec: str) -> None:
        self.codec = codec
        v4l2_dev = find_v4l2_device()
        if not v4l2_dev or not shutil.which("gst-launch-1.0"):
            return
        if codec == "h264":
            decoder = ["h264parse", "!", "avdec_h264"]
        else:
            decoder = ["jpegparse", "!", "jpegdec"]
        w, h = _parse_resolution(self.output_resolution)
        cmd = [
            "gst-launch-1.0", "-q",
            "fdsrc", "fd=0", "blocksize=262144",
            "!", *decoder,
            "!", "videoconvert",
            "!", "videoscale", "add-borders=true",
            "!", f"video/x-raw,format=YUY2,width={w},height={h},pixel-aspect-ratio=1/1",
            # Keep only the newest frame: a slow consumer must drop frames, not add delay.
            "!", "queue", "max-size-buffers=1", "max-size-bytes=0", "max-size-time=0", "leaky=downstream",
            "!", "v4l2sink", f"device={v4l2_dev}", "sync=false", "qos=false",
        ]
        try:
            self._gst_proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            self._gst_codec = codec
        except OSError:
            self._gst_proc = None
            self._gst_codec = ""

    def _write(self, payload: bytes) -> None:
        proc = self._gst_proc
        if proc is None or proc.stdin is None:
            return
        if proc.poll() is not None:
            self._close_gst()
            return
        try:
            proc.stdin.write(payload)
            proc.stdin.flush()
        except OSError:
            self._close_gst()

    def feed_frame(self, device_id: str, codec: str, payload: bytes) -> None:
        if self.paused or not payload:
            return
        with self._lock:
            if not self.active_device:
                self.active_device = device_id
            if self._gst_proc is None or self._gst_codec != codec:
                self._close_gst()
                self._start_v4l2_pipeline(codec)
            self.frames_received += 1
            self.last_frame_at = time.time()
            if codec == "jpeg":
                self.latest_jpeg = payload
            self._write(payload)
        if codec == "jpeg" and self.on_preview:
            self.on_preview(device_id, payload)

    def _close_gst(self) -> None:
        with self._lock:
            proc, self._gst_proc = self._gst_proc, None
            self._gst_codec = ""
        if proc:
            try:
                if proc.stdin:
                    proc.stdin.close()
                proc.terminate()
                proc.wait(timeout=2)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass

    def stop(self) -> None:
        """Stop the phone stream; keep the placeholder running when always_listed."""
        with self._lock:
            self.active_device = ""
            self.paused = False
            self.last_frame_at = 0.0
            if not self.always_listed:
                self._close_gst()

    def shutdown(self) -> None:
        self._stop_idle_thread()
        self.stop()
        self._close_gst()

    def status(self) -> dict[str, Any]:
        return {
            "active": bool(self.active_device),
            "device_id": self.active_device,
            "lens": self.lens,
            "resolution": self.resolution,
            "fps": self.fps,
            "torch": self.torch,
            "center_stage": self.center_stage,
            "paused": self.paused,
            "v4l2_device": find_v4l2_device() or "",
            "v4l2_ready": v4l2_available(),
            "frames": self.frames_received,
            "last_frame_at": self.last_frame_at,
            "always_listed": self.always_listed,
            "placeholder": self.always_listed and not self._streaming(),
        }


class CameraRecorder:
    """Records incoming phone-camera JPEG frames to a video file via GStreamer."""

    def __init__(self) -> None:
        self._proc: subprocess.Popen | None = None
        self._lock = threading.Lock()
        self.path: str = ""
        self.started_at: float = 0.0

    @property
    def active(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    def start(self, out_dir: Path) -> str:
        with self._lock:
            if self.active:
                return self.path
            gst = shutil.which("gst-launch-1.0")
            if not gst:
                raise RuntimeError("gst-launch-1.0 is not installed")
            out_dir.mkdir(parents=True, exist_ok=True)
            stamp = time.strftime("%Y%m%d-%H%M%S")
            enc = subprocess.run(["gst-inspect-1.0", "x264enc"], stdout=subprocess.DEVNULL,
                                 stderr=subprocess.DEVNULL).returncode == 0
            if enc:
                path = out_dir / f"PearConnect-{stamp}.mp4"
                tail = ["x264enc", "tune=zerolatency", "speed-preset=veryfast", "!", "h264parse",
                        "!", "mp4mux", "!", "filesink", f"location={path}"]
            else:
                path = out_dir / f"PearConnect-{stamp}.webm"
                tail = ["vp8enc", "deadline=1", "!", "webmmux", "!", "filesink", f"location={path}"]
            cmd = [gst, "-q", "-e", "fdsrc", "fd=0", "is-live=true", "do-timestamp=true", "!", "jpegparse", "!",
                   "jpegdec", "!", "videoconvert", "!", "video/x-raw,format=I420", "!", *tail]
            self._proc = subprocess.Popen(cmd, stdin=subprocess.PIPE,
                                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            self.path = str(path)
            self.started_at = time.time()
            return self.path

    def feed(self, jpeg: bytes) -> None:
        proc = self._proc
        if proc is None or proc.stdin is None or not jpeg:
            return
        try:
            proc.stdin.write(jpeg)
            proc.stdin.flush()
        except (OSError, ValueError):
            pass

    def stop(self) -> str:
        with self._lock:
            proc, self._proc = self._proc, None
            path = self.path
        if proc:
            try:
                if proc.stdin:
                    proc.stdin.close()  # EOS -> muxer finalizes the file
                proc.wait(timeout=8)
            except Exception:
                proc.kill()
        return path

    def status(self) -> dict[str, Any]:
        return {"recording": self.active, "path": self.path if self.active else "",
                "started_at": self.started_at if self.active else 0.0}


class VirtualMicBridge:
    """Creates a PipeWire/PulseAudio virtual microphone fed by phone audio."""

    SINK_NAME = "pearconnect_mic_sink"
    SOURCE_NAME = "pearconnect_mic_source"

    def __init__(self, on_level: Callable[[str, float], None] | None = None):
        self.on_level = on_level
        self.active_device: str = ""
        self.muted: bool = False
        self.sample_rate: int = 48000
        self.channels: int = 1
        self.level: float = 0.0
        self.packets_received: int = 0
        self._sink_module_id: str = ""
        self._source_module_id: str = ""
        self._pacat_proc: subprocess.Popen | None = None
        self.virtual_source_ready = False

    SINK_DESCRIPTION = "PearConnect Microphone (internal)"
    SOURCE_DESCRIPTION = "PearConnect Microphone"

    @staticmethod
    def _pactl(*args: str) -> subprocess.CompletedProcess:
        return subprocess.run(["pactl", *args], capture_output=True, text=True, timeout=5)

    def _source_has_description(self) -> bool:
        r = self._pactl("list", "sources")
        if r.returncode != 0:
            return False
        block = ""
        for chunk in r.stdout.split("\n\n"):
            if f"Name: {self.SOURCE_NAME}" in chunk:
                block = chunk
                break
        return f"Description: {self.SOURCE_DESCRIPTION}" in block

    def _unload_stale_modules(self) -> None:
        """Drop PearConnect mic modules left by an older daemon (e.g. with the old description)."""
        r = self._pactl("list", "short", "modules")
        if r.returncode != 0:
            return
        ids = []
        for line in r.stdout.splitlines():
            parts = line.split("\t")
            if len(parts) >= 3 and (self.SINK_NAME in parts[2] or self.SOURCE_NAME in parts[2]):
                ids.append((parts[1], parts[0]))
        # Remap source first, then the null sink it depends on.
        for _name, mid in sorted(ids, key=lambda x: x[0] != "module-remap-source"):
            self._pactl("unload-module", mid)

    def ensure_virtual_source(self) -> bool:
        """Create (once) the always-present "PearConnect Microphone" input device."""
        if not shutil.which("pactl"):
            self.virtual_source_ready = False
            return False
        try:
            sources = self._pactl("list", "short", "sources")
            if sources.returncode != 0:
                return False
            if self.SOURCE_NAME in sources.stdout and self._source_has_description():
                self.virtual_source_ready = True
                return True
            if self._pacat_proc is None:
                self._unload_stale_modules()
            sinks = self._pactl("list", "short", "sinks")
            if self.SINK_NAME not in sinks.stdout:
                r1 = self._pactl(
                    "load-module", "module-null-sink",
                    f"sink_name={self.SINK_NAME}",
                    f"sink_properties=\"device.description='{self.SINK_DESCRIPTION}'\"",
                )
                if r1.returncode == 0:
                    self._sink_module_id = r1.stdout.strip()
            sources = self._pactl("list", "short", "sources")
            if self.SOURCE_NAME not in sources.stdout:
                r2 = self._pactl(
                    "load-module", "module-remap-source",
                    f"master={self.SINK_NAME}.monitor",
                    f"source_name={self.SOURCE_NAME}",
                    "source_properties=\"device.description='" + self.SOURCE_DESCRIPTION
                    + "' media.class=Audio/Source device.icon_name=audio-input-microphone\"",
                )
                if r2.returncode == 0:
                    self._source_module_id = r2.stdout.strip()
            verified = self._pactl("list", "short", "sources")
            self.virtual_source_ready = (
                verified.returncode == 0 and self.SOURCE_NAME in verified.stdout
            )
            return self.virtual_source_ready
        except (OSError, subprocess.SubprocessError):
            self.virtual_source_ready = False
            return False

    def remove_virtual_source(self) -> None:
        """Unload the modules this daemon created (called on daemon stop)."""
        if not shutil.which("pactl"):
            return
        for mid in (self._source_module_id, self._sink_module_id):
            if mid:
                try:
                    self._pactl("unload-module", mid)
                except (OSError, subprocess.SubprocessError):
                    pass
        self._source_module_id = self._sink_module_id = ""
        self.virtual_source_ready = False

    def start(self, device_id: str, rate: int = 48000, channels: int = 1) -> dict[str, Any]:
        self.stop()
        self.active_device = device_id
        self.sample_rate = rate
        self.channels = channels
        self.muted = False
        self.packets_received = 0
        if self.ensure_virtual_source() and shutil.which("pacat"):
            try:
                self._pacat_proc = subprocess.Popen(
                    [
                        "pacat", "--playback", "--raw",
                        "--format=s16le",
                        f"--rate={rate}",
                        f"--channels={channels}",
                        f"--device={self.SINK_NAME}",
                        "--latency-msec=30",
                    ],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
            except OSError:
                self._pacat_proc = None
        return self.status()

    def feed_pcm(self, device_id: str, pcm_bytes: bytes) -> None:
        if not pcm_bytes:
            return
        if not self.active_device:
            self.active_device = device_id
        self.packets_received += 1
        if self.muted:
            self.level = 0.0
            pcm_bytes = b"\x00" * len(pcm_bytes)
        else:
            self.level = compute_pcm_rms(pcm_bytes)
        if self.on_level:
            self.on_level(device_id, self.level)
        if self._pacat_proc and self._pacat_proc.stdin:
            try:
                self._pacat_proc.stdin.write(pcm_bytes)
                self._pacat_proc.stdin.flush()
            except OSError:
                self._close_pacat()

    def _close_pacat(self) -> None:
        if self._pacat_proc:
            try:
                if self._pacat_proc.stdin:
                    self._pacat_proc.stdin.close()
                self._pacat_proc.terminate()
                self._pacat_proc.wait(timeout=2)
            except Exception:
                pass
            self._pacat_proc = None

    def stop(self) -> None:
        self.active_device = ""
        self.level = 0.0
        self._close_pacat()

    def status(self) -> dict[str, Any]:
        return {
            "active": bool(self.active_device),
            "device_id": self.active_device,
            "muted": self.muted,
            "sample_rate": self.sample_rate,
            "channels": self.channels,
            "level": round(self.level, 3),
            "packets": self.packets_received,
            "virtual_source": self.SOURCE_NAME,
            "virtual_source_ready": self.virtual_source_ready,
        }


class PhoneAudioPlayer:
    """Plays the phone's own playback audio (videos, music) on this computer's default output."""

    STREAM_NAME = "PearConnect Phone Audio"

    def __init__(self) -> None:
        self.active_device: str = ""
        self.sample_rate: int = 48000
        self.channels: int = 2
        self.packets_received: int = 0
        self._proc: subprocess.Popen | None = None
        self._lock = threading.Lock()

    def start(self, device_id: str, rate: int = 48000, channels: int = 2) -> dict[str, Any]:
        self.stop()
        with self._lock:
            self.active_device = device_id
            self.sample_rate = rate
            self.channels = channels
            self.packets_received = 0
            self._spawn()
        return self.status()

    def _spawn(self) -> None:
        if not shutil.which("pacat"):
            return
        try:
            self._proc = subprocess.Popen(
                [
                    "pacat", "--playback", "--raw", "--format=s16le",
                    f"--rate={self.sample_rate}", f"--channels={self.channels}",
                    f"--stream-name={self.STREAM_NAME}",
                    "--client-name=PearConnect",
                    "--property=media.role=music",
                    "--property=application.icon_name=phone",
                    "--latency-msec=60",
                ],
                stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
        except OSError:
            self._proc = None

    def feed_pcm(self, device_id: str, pcm_bytes: bytes) -> None:
        if not pcm_bytes:
            return
        with self._lock:
            if not self.active_device:
                self.active_device = device_id
            if self._proc is None or self._proc.poll() is not None:
                self._proc = None
                self._spawn()
            self.packets_received += 1
            proc = self._proc
            if proc and proc.stdin:
                try:
                    proc.stdin.write(pcm_bytes)
                    proc.stdin.flush()
                except OSError:
                    self._close()

    def _close(self) -> None:
        proc, self._proc = self._proc, None
        if proc:
            try:
                if proc.stdin:
                    proc.stdin.close()
                proc.terminate()
                proc.wait(timeout=2)
            except Exception:
                pass

    def stop(self) -> None:
        with self._lock:
            self.active_device = ""
            self._close()

    def status(self) -> dict[str, Any]:
        return {
            "active": bool(self.active_device),
            "device_id": self.active_device,
            "sample_rate": self.sample_rate,
            "channels": self.channels,
            "packets": self.packets_received,
        }


class StreamReceiverServer:
    """TLS-protected binary server for paired Continuity Camera & Mic streams."""

    def __init__(self, camera: VirtualCameraBridge, mic: VirtualMicBridge,
                 ssl_context, authorize_client: Callable[[str, str], bool],
                 port: int = STREAM_PORT, phone_audio: PhoneAudioPlayer | None = None):
        self.camera = camera
        self.mic = mic
        self.phone_audio = phone_audio
        self.ssl_context = ssl_context
        self.authorize_client = authorize_client
        self.port = port
        self.server: asyncio.AbstractServer | None = None
        self._feed_queue: queue.Queue[tuple[int, str, bytes]] = queue.Queue(maxsize=16)
        # Video: one slot holding the newest frame (older unsent frames are dropped).
        self._video_slot: tuple[int, str, bytes] | None = None
        self._video_cv = threading.Condition()
        self._video_worker: threading.Thread | None = None
        self._worker_stop = threading.Event()
        self._feed_worker: threading.Thread | None = None
        self._writers: set[asyncio.StreamWriter] = set()
        self.dropped_frames = 0

    async def start(self) -> int:
        self._worker_stop.clear()
        self._feed_worker = threading.Thread(
            target=self._feed_loop, name="pearconnect-media-feed", daemon=True
        )
        self._feed_worker.start()
        self._video_worker = threading.Thread(
            target=self._video_loop, name="pearconnect-video-feed", daemon=True
        )
        self._video_worker.start()
        try:
            self.server = await asyncio.start_server(
                self._handle,
                "0.0.0.0",
                self.port,
                ssl=self.ssl_context,
                ssl_handshake_timeout=10.0,
            )
        except Exception:
            self._worker_stop.set()
            await asyncio.to_thread(self._feed_worker.join, 1.0)
            self._feed_worker = None
            raise
        self.port = self.server.sockets[0].getsockname()[1]
        return self.port

    async def stop(self) -> None:
        if self.server:
            self.server.close()
            try:
                await asyncio.wait_for(self.server.wait_closed(), timeout=2.0)
            except asyncio.TimeoutError:
                pass
            self.server = None
        writers = tuple(self._writers)
        for writer in writers:
            writer.close()
        if writers:
            await asyncio.gather(*(
                asyncio.wait_for(w.wait_closed(), timeout=1.0) for w in writers
            ), return_exceptions=True)
        self._writers.clear()
        self._worker_stop.set()
        with self._video_cv:
            self._video_cv.notify_all()
        if self._feed_worker:
            await asyncio.to_thread(self._feed_worker.join, 1.0)
            self._feed_worker = None
        if self._video_worker:
            await asyncio.to_thread(self._video_worker.join, 1.0)
            self._video_worker = None

    def _video_loop(self) -> None:
        while not self._worker_stop.is_set():
            with self._video_cv:
                while self._video_slot is None and not self._worker_stop.is_set():
                    self._video_cv.wait(0.5)
                item, self._video_slot = self._video_slot, None
            if item is None:
                continue
            kind, device_id, payload = item
            try:
                self.camera.feed_frame(device_id, "h264" if kind == FRAME_VIDEO_H264 else "jpeg", payload)
            except Exception:
                LOGGER.exception("Error while feeding PearConnect video frame")

    def queue_frame(self, kind: int, device_id: str, payload: bytes) -> None:
        item = (kind, device_id, payload)
        if kind == FRAME_VIDEO_JPEG:
            # MJPEG frames are independent: replace any frame still waiting.
            with self._video_cv:
                if self._video_slot is not None:
                    self.dropped_frames += 1
                self._video_slot = item
                self._video_cv.notify()
            return
        try:
            self._feed_queue.put_nowait(item)
            return
        except queue.Full:
            pass
        # Keep recent media and bound memory when PipeWire/GStreamer is slow.
        try:
            self._feed_queue.get_nowait()
        except queue.Empty:
            pass
        try:
            self._feed_queue.put_nowait(item)
            self.dropped_frames += 1
        except queue.Full:
            self.dropped_frames += 1

    def _feed_loop(self) -> None:
        while not self._worker_stop.is_set() or not self._feed_queue.empty():
            try:
                kind, device_id, payload = self._feed_queue.get(timeout=0.2)
            except queue.Empty:
                continue
            try:
                if kind == FRAME_VIDEO_JPEG:
                    self.camera.feed_frame(device_id, "jpeg", payload)
                elif kind == FRAME_VIDEO_H264:
                    self.camera.feed_frame(device_id, "h264", payload)
                elif kind == FRAME_AUDIO_PCM:
                    self.mic.feed_pcm(device_id, payload)
                elif kind == FRAME_PHONE_AUDIO_PCM and self.phone_audio:
                    self.phone_audio.feed_pcm(device_id, payload)
            except Exception:
                LOGGER.exception("Error while feeding PearConnect media frame")

    async def _handle(self, reader: asyncio.StreamReader,
                      writer: asyncio.StreamWriter) -> None:
        self._writers.add(writer)
        peer = writer.get_extra_info("peername")
        peer_ip = str(peer[0]) if isinstance(peer, tuple) and peer else ""
        authorized_id = ""
        logged_frame = False
        try:
            LOGGER.info("PearConnect media TLS accepted from %s", peer_ip)
            # asyncio only invokes this handler after TLS negotiation succeeds.
            if writer.get_extra_info("ssl_object") is None:
                LOGGER.warning("Closed non-TLS PearConnect media stream from %s", peer_ip)
                return
            while True:
                hdr = await reader.readexactly(5)
                kind, did_len = struct.unpack("!BI", hdr)
                if kind not in FRAME_KINDS:
                    LOGGER.warning("Rejected media frame kind=%d from %s", kind, peer_ip)
                    break
                if not 1 <= did_len <= 256:
                    LOGGER.warning("Rejected media device ID length=%d from %s", did_len, peer_ip)
                    break
                device_id = (await reader.readexactly(did_len)).decode("utf-8", errors="replace")
                if not authorized_id:
                    if not device_id or not self.authorize_client(device_id, peer_ip):
                        LOGGER.warning(
                            "Rejected media stream device=%r peer=%s", device_id, peer_ip
                        )
                        break
                    authorized_id = device_id
                    LOGGER.info("Authorized media peer %s from %s", device_id, peer_ip)
                elif device_id != authorized_id:
                    LOGGER.warning(
                        "Rejected media stream device change from %r to %r",
                        authorized_id,
                        device_id,
                    )
                    break
                (plen,) = struct.unpack("!I", await reader.readexactly(4))
                if plen > 16 * 1024 * 1024:
                    LOGGER.warning("Rejected oversized media frame (%d bytes)", plen)
                    break
                payload = await reader.readexactly(plen)
                if not logged_frame:
                    LOGGER.info("Receiving media kind=%d size=%d from %s", kind, plen, device_id)
                    logged_frame = True
                self.queue_frame(kind, device_id, payload)
        except asyncio.IncompleteReadError as e:
            if e.partial:
                LOGGER.warning(
                    "Media stream ended mid-frame from %s (%d bytes partial)",
                    peer_ip,
                    len(e.partial),
                )
        except (ConnectionResetError, OSError):
            LOGGER.debug("Media stream closed from %s", peer_ip, exc_info=True)
        finally:
            self._writers.discard(writer)
            try:
                writer.close()
                await writer.wait_closed()
            except OSError:
                pass


def handle_packet_media(camera: VirtualCameraBridge, mic: VirtualMicBridge,
                        device_id: str, pkt_type: str, body: dict[str, Any],
                        enqueue_frame: Callable[[int, str, bytes], None] | None = None) -> None:
    """Process relay/packet-based camera or mic frames."""
    data_b64 = body.get("data", "")
    if not data_b64:
        return
    try:
        raw = base64.b64decode(data_b64)
    except Exception:
        return
    if pkt_type.endswith("camera.frame"):
        codec = body.get("codec", "jpeg")
        if enqueue_frame:
            kind = FRAME_VIDEO_H264 if codec == "h264" else FRAME_VIDEO_JPEG
            enqueue_frame(kind, device_id, raw)
        else:
            camera.feed_frame(device_id, codec, raw)
    elif pkt_type.endswith("phone_audio.audio"):
        if enqueue_frame:
            enqueue_frame(FRAME_PHONE_AUDIO_PCM, device_id, raw)
    elif pkt_type.endswith("mic.audio"):
        if enqueue_frame:
            enqueue_frame(FRAME_AUDIO_PCM, device_id, raw)
        else:
            mic.feed_pcm(device_id, raw)
