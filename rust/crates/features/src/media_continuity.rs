//! Port of media_continuity.py: Continuity Camera (v4l2loopback via gst-launch, with a
//! "not connected" placeholder), recorder, virtual microphone (pactl null-sink + remap-source,
//! fed by pacat), phone-audio playback, and the TLS binary stream server on :1765.
//!
//! Bridges use std threads + blocking pipes exactly like the Python (worker threads feed gst/pacat).

use std::collections::VecDeque;
use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use crate::proc::{is_running, run, terminate, which};
use crate::pyval::{py_str, round_to};
use crate::BoxFuture;

pub use crate::packet::STREAM_PORT;

pub const FRAME_VIDEO_JPEG: u8 = 0x01;
pub const FRAME_VIDEO_H264: u8 = 0x02;
pub const FRAME_AUDIO_PCM: u8 = 0x03;
pub const FRAME_AUDIO_OPUS: u8 = 0x04;
pub const FRAME_PHONE_AUDIO_PCM: u8 = 0x05;
pub const FRAME_KINDS: [u8; 5] =
    [FRAME_VIDEO_JPEG, FRAME_VIDEO_H264, FRAME_AUDIO_PCM, FRAME_AUDIO_OPUS, FRAME_PHONE_AUDIO_PCM];

pub const MODPROBE_CONF: &str = "/etc/modprobe.d/pearconnect-camera.conf";
pub const MODULES_LOAD_CONF: &str = "/etc/modules-load.d/pearconnect-camera.conf";
pub const PLACEHOLDER_TEXT: &str = "Phone camera not connected";
pub const PLACEHOLDER_FPS: u32 = 2;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ------------------------------------------------------------------ v4l2 helpers

fn sorted_entries(dir: &str, prefix: &str) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// /dev/videoN of the PearConnect (or any v4l2loopback) camera, if loaded.
pub fn find_v4l2_device() -> Option<String> {
    let mut fallback = None;
    for dir in sorted_entries("/sys/class/video4linux", "video") {
        let Ok(label) = std::fs::read_to_string(dir.join("name")) else { continue };
        let label = label.trim().to_lowercase();
        let dev = format!("/dev/{}", dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        if label.contains("pearconnect") {
            return Some(dev);
        }
        if (label.contains("loopback") || label.contains("dummy")) && fallback.is_none() {
            fallback = Some(dev);
        }
    }
    fallback
}

pub fn v4l2_available() -> bool {
    find_v4l2_device().is_some()
}

/// Blocking (modprobe -n, 3 s).
pub fn v4l2_module_installed() -> bool {
    let modprobe = which("modprobe").map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "/usr/sbin/modprobe".into());
    if run(&[&modprobe, "-n", "v4l2loopback"], Duration::from_secs(3)).ok() {
        return true;
    }
    for kdir in sorted_entries("/lib/modules", "") {
        for sub in ["updates/dkms", "extra"] {
            let d = kdir.join(sub);
            if let Ok(rd) = std::fs::read_dir(&d) {
                if rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("v4l2loopback")) {
                    return true;
                }
            }
        }
    }
    false
}

/// Root shell commands (run under pkexec by the app) to enable Continuity Camera. Blocking.
pub fn enable_v4l2_commands() -> Vec<String> {
    let mut cmds = Vec::new();
    if !v4l2_module_installed() {
        cmds.push(
            "if command -v apt-get >/dev/null 2>&1; then \
             apt-get update && apt-get install -y v4l2loopback-dkms; \
             else echo 'Install v4l2loopback-dkms with this system package manager first.' >&2; exit 1; fi"
                .to_string(),
        );
    }
    cmds.push(format!("printf 'v4l2loopback\\n' > {MODULES_LOAD_CONF}"));
    cmds.push(format!(
        "printf 'options v4l2loopback video_nr=9 exclusive_caps=1 card_label=\"PearConnect Camera\"\\n' > {MODPROBE_CONF}"
    ));
    cmds.push("modprobe -r v4l2loopback 2>/dev/null || true".into());
    cmds.push("modprobe v4l2loopback video_nr=9 exclusive_caps=1 card_label=\"PearConnect Camera\"".into());
    cmds
}

/// Normalised [0, 1] RMS level of s16le PCM.
pub fn compute_pcm_rms(pcm: &[u8]) -> f64 {
    if pcm.len() < 2 {
        return 0.0;
    }
    let count = pcm.len() / 2;
    let acc: f64 = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            let s = f64::from(i16::from_le_bytes(*c));
            s * s
        })
        .sum();
    let rms = (acc / count.max(1) as f64).sqrt() / 32768.0;
    (rms * 2.5).clamp(0.0, 1.0)
}

fn parse_resolution(res: &str) -> (u32, u32) {
    let lower = res.to_lowercase();
    if let Some((w, h)) = lower.split_once('x') {
        if let (Ok(w), Ok(h)) = (w.trim().parse::<u32>(), h.trim().parse::<u32>()) {
            if (160..=3840).contains(&w) && (120..=2160).contains(&h) {
                return (w, h);
            }
        }
    }
    (1280, 720)
}

/// Render one dark JPEG with a centred message via gst-launch (blocking, ≤10 s per try).
pub fn render_placeholder_jpeg(width: u32, height: u32, text: &str) -> Vec<u8> {
    if which("gst-launch-1.0").is_none() {
        return Vec::new();
    }
    let caps = format!("video/x-raw,width={width},height={height}");
    let base = [
        "gst-launch-1.0".to_string(), "-q".into(), "videotestsrc".into(), "num-buffers=1".into(),
        "pattern=solid-color".into(), "foreground-color=0xff1c1c1e".into(), "!".into(), caps,
    ];
    let tail: Vec<String> =
        ["!", "videoconvert", "!", "jpegenc", "quality=80", "!", "fdsink", "fd=1"].iter().map(|s| s.to_string()).collect();
    let overlay = vec![
        "!".to_string(), "textoverlay".into(), format!("text={text}"), "valignment=center".into(),
        "halignment=center".into(), format!("font-desc=Sans {}", (height / 24).max(12)),
        "shaded-background=false".into(),
    ];
    let with_overlay: Vec<String> = base.iter().chain(&overlay).chain(&tail).cloned().collect();
    let plain: Vec<String> = base.iter().chain(&tail).cloned().collect();
    for cmd in [with_overlay, plain] {
        let argv: Vec<&str> = cmd.iter().map(String::as_str).collect();
        let r = run(&argv, Duration::from_secs(10));
        if r.ok() && r.stdout.starts_with(&[0xff, 0xd8]) {
            return r.stdout;
        }
    }
    Vec::new()
}

fn spawn_piped(cmd: &[String]) -> Option<Child> {
    let (prog, args) = cmd.split_first()?;
    Command::new(prog)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Write + flush to a child's stdin; false on error.
fn write_child(child: &mut Child, data: &[u8]) -> bool {
    match child.stdin.as_mut() {
        Some(stdin) => stdin.write_all(data).and_then(|_| stdin.flush()).is_ok(),
        None => false,
    }
}

// ------------------------------------------------------------------ camera

pub type PreviewFn = Arc<dyn Fn(&str, &[u8]) + Send + Sync>;
pub type LevelFn = Arc<dyn Fn(&str, f64) + Send + Sync>;

struct CamState {
    active_device: String,
    lens: String,
    resolution: String,
    fps: u32,
    torch: bool,
    center_stage: bool,
    paused: bool,
    codec: String,
    frames_received: u64,
    last_frame_at: f64,
    latest_jpeg: Arc<Vec<u8>>,
    always_listed: bool,
    output_resolution: String,
    gst: Option<Child>,
    gst_codec: String,
    placeholder: Vec<u8>,
    placeholder_res: String,
}

/// Pushes camera frames into v4l2loopback + the preview callback (`VirtualCameraBridge`).
pub struct VirtualCameraBridge {
    on_preview: Option<PreviewFn>,
    st: Mutex<CamState>,
    idle_stop: Mutex<Option<mpsc::Sender<()>>>,
}

/// Seconds without phone frames before the placeholder resumes.
pub const STALE_AFTER: f64 = 1.5;

impl CamState {
    fn streaming(&self) -> bool {
        !self.active_device.is_empty() && (crate::now_secs() - self.last_frame_at) < STALE_AFTER
    }

    fn close_gst(&mut self) {
        self.gst_codec.clear();
        if let Some(child) = self.gst.take() {
            terminate(child, Duration::from_secs(2));
        }
    }

    fn start_v4l2_pipeline(&mut self, codec: &str) {
        self.codec = codec.to_string();
        let Some(dev) = find_v4l2_device() else { return };
        if which("gst-launch-1.0").is_none() {
            return;
        }
        let decoder: &[&str] = if codec == "h264" { &["h264parse", "!", "avdec_h264"] } else { &["jpegparse", "!", "jpegdec"] };
        let (w, h) = parse_resolution(&self.output_resolution);
        let mut cmd: Vec<String> = ["gst-launch-1.0", "-q", "fdsrc", "fd=0", "blocksize=262144", "!"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        cmd.extend(decoder.iter().map(|s| s.to_string()));
        cmd.extend(
            [
                "!".to_string(), "videoconvert".into(),
                "!".into(), "videoscale".into(), "add-borders=true".into(),
                "!".into(), format!("video/x-raw,format=YUY2,width={w},height={h},pixel-aspect-ratio=1/1"),
                // Keep only the newest frame: a slow consumer must drop frames, not add delay.
                "!".into(), "queue".into(), "max-size-buffers=1".into(), "max-size-bytes=0".into(),
                "max-size-time=0".into(), "leaky=downstream".into(),
                "!".into(), "v4l2sink".into(), format!("device={dev}"), "sync=false".into(), "qos=false".into(),
            ],
        );
        match spawn_piped(&cmd) {
            Some(c) => {
                self.gst = Some(c);
                self.gst_codec = codec.to_string();
            }
            None => {
                self.gst = None;
                self.gst_codec.clear();
            }
        }
    }

    fn write(&mut self, payload: &[u8]) {
        let Some(child) = self.gst.as_mut() else { return };
        if !is_running(child) {
            self.close_gst();
            return;
        }
        if !write_child(child, payload) {
            self.close_gst();
        }
    }
}

impl VirtualCameraBridge {
    pub fn new(on_preview: Option<PreviewFn>) -> Arc<Self> {
        Arc::new(Self {
            on_preview,
            st: Mutex::new(CamState {
                active_device: String::new(),
                lens: "back".into(),
                resolution: "1280x720".into(),
                fps: 30,
                torch: false,
                center_stage: false,
                paused: false,
                codec: "jpeg".into(),
                frames_received: 0,
                last_frame_at: 0.0,
                latest_jpeg: Arc::new(Vec::new()),
                always_listed: false,
                output_resolution: "1280x720".into(),
                gst: None,
                gst_codec: String::new(),
                placeholder: Vec::new(),
                placeholder_res: String::new(),
            }),
            idle_stop: Mutex::new(None),
        })
    }

    /// Keep the loopback device listed with a placeholder while no phone streams. Blocking.
    pub fn set_always_listed(self: &Arc<Self>, enabled: bool, resolution: Option<&str>) {
        {
            let mut st = lock(&self.st);
            if let Some(res) = resolution.filter(|r| !r.is_empty()) {
                if res != st.output_resolution && !st.streaming() {
                    st.output_resolution = res.to_string();
                    st.close_gst();
                }
            }
            st.always_listed = enabled;
        }
        if enabled {
            self.ensure_idle_thread();
        } else {
            self.stop_idle_thread();
            let mut st = lock(&self.st);
            if st.active_device.is_empty() {
                st.close_gst();
            }
        }
    }

    fn ensure_idle_thread(self: &Arc<Self>) {
        let mut slot = lock(&self.idle_stop);
        if slot.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel::<()>();
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("pearconnect-cam-idle".into()).spawn(move || {
            let period = Duration::from_millis(1000 / u64::from(PLACEHOLDER_FPS));
            while let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(period) {
                me.idle_tick();
            }
        });
        if spawned.is_ok() {
            *slot = Some(tx);
        }
    }

    fn stop_idle_thread(&self) {
        if let Some(tx) = lock(&self.idle_stop).take() {
            let _ = tx.send(());
        }
    }

    fn idle_tick(&self) {
        let mut st = lock(&self.st);
        if (crate::now_secs() - st.last_frame_at) < STALE_AFTER {
            return; // phone video is flowing
        }
        if st.placeholder_res != st.output_resolution {
            let (w, h) = parse_resolution(&st.output_resolution);
            st.placeholder = render_placeholder_jpeg(w, h, PLACEHOLDER_TEXT);
            st.placeholder_res = st.output_resolution.clone();
        }
        if st.placeholder.is_empty() {
            return;
        }
        if st.gst_codec != "jpeg" {
            st.close_gst();
            st.start_v4l2_pipeline("jpeg");
        }
        let ph = std::mem::take(&mut st.placeholder);
        st.write(&ph);
        st.placeholder = ph;
    }

    pub fn start(&self, device_id: &str, lens: &str, resolution: &str, fps: u32) -> Value {
        {
            let mut st = lock(&self.st);
            st.active_device = device_id.into();
            st.lens = lens.into();
            st.resolution = resolution.into();
            st.fps = fps;
            st.paused = false;
            st.frames_received = 0;
            if st.gst.is_none() {
                st.start_v4l2_pipeline("jpeg");
            }
        }
        self.status()
    }

    /// Feed one frame (codec "jpeg" | "h264"). Blocking pipe write.
    pub fn feed_frame(&self, device_id: &str, codec: &str, payload: &[u8]) {
        if payload.is_empty() {
            return;
        }
        {
            let mut st = lock(&self.st);
            if st.paused {
                return;
            }
            if st.active_device.is_empty() {
                st.active_device = device_id.into();
            }
            if st.gst.is_none() || st.gst_codec != codec {
                st.close_gst();
                st.start_v4l2_pipeline(codec);
            }
            st.frames_received += 1;
            st.last_frame_at = crate::now_secs();
            if codec == "jpeg" {
                st.latest_jpeg = Arc::new(payload.to_vec());
            }
            st.write(payload);
        }
        if codec == "jpeg" {
            if let Some(cb) = &self.on_preview {
                cb(device_id, payload);
            }
        }
    }

    /// Stop the phone stream; keep the placeholder running when always_listed. Blocking (≤2 s).
    pub fn stop(&self) {
        let mut st = lock(&self.st);
        st.active_device.clear();
        st.paused = false;
        st.last_frame_at = 0.0;
        if !st.always_listed {
            st.close_gst();
        }
    }

    pub fn shutdown(&self) {
        self.stop_idle_thread();
        self.stop();
        lock(&self.st).close_gst();
    }

    pub fn status(&self) -> Value {
        let st = lock(&self.st);
        json!({
            "active": !st.active_device.is_empty(),
            "device_id": st.active_device,
            "lens": st.lens,
            "resolution": st.resolution,
            "fps": st.fps,
            "torch": st.torch,
            "center_stage": st.center_stage,
            "paused": st.paused,
            "v4l2_device": find_v4l2_device().unwrap_or_default(),
            "v4l2_ready": v4l2_available(),
            "frames": st.frames_received,
            "last_frame_at": st.last_frame_at,
            "always_listed": st.always_listed,
            "placeholder": st.always_listed && !st.streaming(),
        })
    }

    pub fn active_device(&self) -> String {
        lock(&self.st).active_device.clone()
    }
    pub fn set_active_device(&self, id: &str) {
        lock(&self.st).active_device = id.into();
    }
    pub fn set_lens(&self, lens: &str) {
        lock(&self.st).lens = lens.into();
    }
    pub fn set_torch(&self, on: bool) {
        lock(&self.st).torch = on;
    }
    pub fn set_center_stage(&self, on: bool) {
        lock(&self.st).center_stage = on;
    }
    pub fn set_paused(&self, on: bool) {
        lock(&self.st).paused = on;
    }
    pub fn frames_received(&self) -> u64 {
        lock(&self.st).frames_received
    }
    /// Newest JPEG (empty when none). Cheap clone of an Arc.
    pub fn latest_jpeg(&self) -> Arc<Vec<u8>> {
        Arc::clone(&lock(&self.st).latest_jpeg)
    }
}

// ------------------------------------------------------------------ recorder

#[derive(Default)]
struct RecState {
    proc: Option<Child>,
    path: String,
    started_at: f64,
}

/// Records phone-camera JPEG frames to MP4 (x264) or WebM (vp8) via gst-launch.
#[derive(Default)]
pub struct CameraRecorder {
    st: Mutex<RecState>,
}

impl CameraRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    fn active_locked(st: &mut RecState) -> bool {
        st.proc.as_mut().map(is_running).unwrap_or(false)
    }

    pub fn active(&self) -> bool {
        Self::active_locked(&mut lock(&self.st))
    }

    /// Blocking. Returns the output path.
    pub fn start(&self, out_dir: &Path) -> anyhow::Result<String> {
        let mut st = lock(&self.st);
        if Self::active_locked(&mut st) {
            return Ok(st.path.clone());
        }
        let gst = which("gst-launch-1.0").ok_or_else(|| anyhow::anyhow!("gst-launch-1.0 is not installed"))?;
        std::fs::create_dir_all(out_dir)?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let enc = run(&["gst-inspect-1.0", "x264enc"], Duration::from_secs(10)).ok();
        let (path, tail): (std::path::PathBuf, Vec<String>) = if enc {
            let p = out_dir.join(format!("PearConnect-{stamp}.mp4"));
            let t = ["x264enc", "tune=zerolatency", "speed-preset=veryfast", "!", "h264parse", "!", "mp4mux", "!", "filesink"]
                .iter()
                .map(|s| s.to_string())
                .chain([format!("location={}", p.display())])
                .collect();
            (p, t)
        } else {
            let p = out_dir.join(format!("PearConnect-{stamp}.webm"));
            let t = ["vp8enc", "deadline=1", "!", "webmmux", "!", "filesink"]
                .iter()
                .map(|s| s.to_string())
                .chain([format!("location={}", p.display())])
                .collect();
            (p, t)
        };
        let mut cmd: Vec<String> = vec![gst.to_string_lossy().into_owned()];
        cmd.extend(
            ["-q", "-e", "fdsrc", "fd=0", "is-live=true", "do-timestamp=true", "!", "jpegparse", "!", "jpegdec", "!",
             "videoconvert", "!", "video/x-raw,format=I420", "!"]
                .iter()
                .map(|s| s.to_string()),
        );
        cmd.extend(tail);
        let child = spawn_piped(&cmd).ok_or_else(|| anyhow::anyhow!("Couldn't start gst-launch-1.0"))?;
        st.proc = Some(child);
        st.path = path.to_string_lossy().into_owned();
        st.started_at = crate::now_secs();
        Ok(st.path.clone())
    }

    pub fn feed(&self, jpeg: &[u8]) {
        if jpeg.is_empty() {
            return;
        }
        if let Some(child) = lock(&self.st).proc.as_mut() {
            let _ = write_child(child, jpeg);
        }
    }

    /// Close stdin (EOS → muxer finalises) and wait ≤8 s. Blocking. Returns the path.
    pub fn stop(&self) -> String {
        let (proc, path) = {
            let mut st = lock(&self.st);
            (st.proc.take(), st.path.clone())
        };
        if let Some(child) = proc {
            crate::proc::close_and_wait(child, Duration::from_secs(8));
        }
        path
    }

    pub fn status(&self) -> Value {
        let mut st = lock(&self.st);
        let active = Self::active_locked(&mut st);
        json!({
            "recording": active,
            "path": if active { st.path.clone() } else { String::new() },
            "started_at": if active { st.started_at } else { 0.0 },
        })
    }
}

// ------------------------------------------------------------------ virtual mic

struct MicState {
    active_device: String,
    muted: bool,
    sample_rate: u32,
    channels: u32,
    level: f64,
    packets_received: u64,
    sink_module_id: String,
    source_module_id: String,
    virtual_source_ready: bool,
}

/// PipeWire/PulseAudio virtual microphone fed by phone audio (`VirtualMicBridge`).
pub struct VirtualMicBridge {
    on_level: Option<LevelFn>,
    st: Mutex<MicState>,
    pacat: Mutex<Option<Child>>,
}

fn pactl(args: &[&str]) -> crate::proc::RunOutput {
    let mut argv = vec!["pactl"];
    argv.extend_from_slice(args);
    run(&argv, Duration::from_secs(5))
}

impl VirtualMicBridge {
    pub const SINK_NAME: &'static str = "pearconnect_mic_sink";
    pub const SOURCE_NAME: &'static str = "pearconnect_mic_source";
    pub const SINK_DESCRIPTION: &'static str = "PearConnect Microphone (internal)";
    pub const SOURCE_DESCRIPTION: &'static str = "PearConnect Microphone";

    pub fn new(on_level: Option<LevelFn>) -> Arc<Self> {
        Arc::new(Self {
            on_level,
            st: Mutex::new(MicState {
                active_device: String::new(),
                muted: false,
                sample_rate: 48000,
                channels: 1,
                level: 0.0,
                packets_received: 0,
                sink_module_id: String::new(),
                source_module_id: String::new(),
                virtual_source_ready: false,
            }),
            pacat: Mutex::new(None),
        })
    }

    fn source_has_description(&self) -> bool {
        let r = pactl(&["list", "sources"]);
        if !r.ok() {
            return false;
        }
        let out = r.stdout_str();
        let needle = format!("Name: {}", Self::SOURCE_NAME);
        let block = out.split("\n\n").find(|c| c.contains(&needle)).unwrap_or("");
        block.contains(&format!("Description: {}", Self::SOURCE_DESCRIPTION))
    }

    /// Drop PearConnect mic modules left by an older daemon.
    fn unload_stale_modules(&self) {
        let r = pactl(&["list", "short", "modules"]);
        if !r.ok() {
            return;
        }
        let out = r.stdout_str();
        let mut ids: Vec<(String, String)> = out
            .lines()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split('\t').collect();
                (parts.len() >= 3 && (parts[2].contains(Self::SINK_NAME) || parts[2].contains(Self::SOURCE_NAME)))
                    .then(|| (parts[1].to_string(), parts[0].to_string()))
            })
            .collect();
        // Remap source first, then the null sink it depends on.
        ids.sort_by_key(|(name, _)| name != "module-remap-source");
        for (_, mid) in ids {
            pactl(&["unload-module", &mid]);
        }
    }

    fn set_ready(&self, ready: bool) -> bool {
        lock(&self.st).virtual_source_ready = ready;
        ready
    }

    /// Create (once) the always-present "PearConnect Microphone" input. Blocking.
    pub fn ensure_virtual_source(&self) -> bool {
        if which("pactl").is_none() {
            return self.set_ready(false);
        }
        let sources = pactl(&["list", "short", "sources"]);
        if !sources.ok() {
            if sources.failed {
                self.set_ready(false);
            }
            return false;
        }
        if sources.stdout_str().contains(Self::SOURCE_NAME) && self.source_has_description() {
            return self.set_ready(true);
        }
        if lock(&self.pacat).is_none() {
            self.unload_stale_modules();
        }
        if !pactl(&["list", "short", "sinks"]).stdout_str().contains(Self::SINK_NAME) {
            let r1 = pactl(&[
                "load-module",
                "module-null-sink",
                &format!("sink_name={}", Self::SINK_NAME),
                &format!("sink_properties=\"device.description='{}'\"", Self::SINK_DESCRIPTION),
            ]);
            if r1.ok() {
                lock(&self.st).sink_module_id = r1.stdout_str().trim().to_string();
            }
        }
        if !pactl(&["list", "short", "sources"]).stdout_str().contains(Self::SOURCE_NAME) {
            let r2 = pactl(&[
                "load-module",
                "module-remap-source",
                &format!("master={}.monitor", Self::SINK_NAME),
                &format!("source_name={}", Self::SOURCE_NAME),
                &format!(
                    "source_properties=\"device.description='{}' media.class=Audio/Source device.icon_name=audio-input-microphone\"",
                    Self::SOURCE_DESCRIPTION
                ),
            ]);
            if r2.ok() {
                lock(&self.st).source_module_id = r2.stdout_str().trim().to_string();
            }
        }
        let verified = pactl(&["list", "short", "sources"]);
        self.set_ready(verified.ok() && verified.stdout_str().contains(Self::SOURCE_NAME))
    }

    /// Unload the modules this daemon created (daemon stop). Blocking.
    pub fn remove_virtual_source(&self) {
        if which("pactl").is_none() {
            return;
        }
        let (src, sink) = {
            let mut st = lock(&self.st);
            (std::mem::take(&mut st.source_module_id), std::mem::take(&mut st.sink_module_id))
        };
        for mid in [src, sink] {
            if !mid.is_empty() {
                pactl(&["unload-module", &mid]);
            }
        }
        self.set_ready(false);
    }

    /// Blocking (pactl). Python defaults: rate 48000, channels 1.
    pub fn start(&self, device_id: &str, rate: u32, channels: u32) -> Value {
        self.stop();
        {
            let mut st = lock(&self.st);
            st.active_device = device_id.into();
            st.sample_rate = rate;
            st.channels = channels;
            st.muted = false;
            st.packets_received = 0;
        }
        if self.ensure_virtual_source() && which("pacat").is_some() {
            let cmd: Vec<String> = vec![
                "pacat".into(), "--playback".into(), "--raw".into(), "--format=s16le".into(),
                format!("--rate={rate}"), format!("--channels={channels}"),
                format!("--device={}", Self::SINK_NAME), "--latency-msec=30".into(),
            ];
            *lock(&self.pacat) = spawn_piped(&cmd);
        }
        self.status()
    }

    pub fn feed_pcm(&self, device_id: &str, pcm: &[u8]) {
        if pcm.is_empty() {
            return;
        }
        let (muted, level) = {
            let mut st = lock(&self.st);
            if st.active_device.is_empty() {
                st.active_device = device_id.into();
            }
            st.packets_received += 1;
            st.level = if st.muted { 0.0 } else { compute_pcm_rms(pcm) };
            (st.muted, st.level)
        };
        if let Some(cb) = &self.on_level {
            cb(device_id, level);
        }
        let silence;
        let data = if muted {
            silence = vec![0u8; pcm.len()];
            &silence[..]
        } else {
            pcm
        };
        let mut slot = lock(&self.pacat);
        if let Some(child) = slot.as_mut() {
            if !write_child(child, data) {
                if let Some(c) = slot.take() {
                    terminate(c, Duration::from_secs(2));
                }
            }
        }
    }

    pub fn stop(&self) {
        {
            let mut st = lock(&self.st);
            st.active_device.clear();
            st.level = 0.0;
        }
        if let Some(c) = lock(&self.pacat).take() {
            terminate(c, Duration::from_secs(2));
        }
    }

    pub fn status(&self) -> Value {
        let st = lock(&self.st);
        json!({
            "active": !st.active_device.is_empty(),
            "device_id": st.active_device,
            "muted": st.muted,
            "sample_rate": st.sample_rate,
            "channels": st.channels,
            "level": round_to(st.level, 3),
            "packets": st.packets_received,
            "virtual_source": Self::SOURCE_NAME,
            "virtual_source_ready": st.virtual_source_ready,
        })
    }

    pub fn active_device(&self) -> String {
        lock(&self.st).active_device.clone()
    }
    pub fn set_active_device(&self, id: &str) {
        lock(&self.st).active_device = id.into();
    }
    pub fn muted(&self) -> bool {
        lock(&self.st).muted
    }
    pub fn set_muted(&self, m: bool) {
        lock(&self.st).muted = m;
    }
    pub fn packets_received(&self) -> u64 {
        lock(&self.st).packets_received
    }
}

// ------------------------------------------------------------------ phone audio

struct PlayerState {
    active_device: String,
    sample_rate: u32,
    channels: u32,
    packets_received: u64,
    proc: Option<Child>,
}

/// Plays the phone's own playback audio on the default output (`PhoneAudioPlayer`).
pub struct PhoneAudioPlayer {
    st: Mutex<PlayerState>,
}

impl PlayerState {
    fn spawn(&mut self) {
        if which("pacat").is_none() {
            return;
        }
        let cmd: Vec<String> = vec![
            "pacat".into(), "--playback".into(), "--raw".into(), "--format=s16le".into(),
            format!("--rate={}", self.sample_rate), format!("--channels={}", self.channels),
            format!("--stream-name={}", PhoneAudioPlayer::STREAM_NAME),
            "--client-name=PearConnect".into(),
            "--property=media.role=music".into(),
            "--property=application.icon_name=phone".into(),
            "--latency-msec=60".into(),
        ];
        self.proc = spawn_piped(&cmd);
    }

    fn close(&mut self) {
        if let Some(c) = self.proc.take() {
            terminate(c, Duration::from_secs(2));
        }
    }
}

impl PhoneAudioPlayer {
    pub const STREAM_NAME: &'static str = "PearConnect Phone Audio";

    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            st: Mutex::new(PlayerState {
                active_device: String::new(),
                sample_rate: 48000,
                channels: 2,
                packets_received: 0,
                proc: None,
            }),
        })
    }

    /// Python defaults: rate 48000, channels 2. Blocking (≤2 s when replacing a stream).
    pub fn start(&self, device_id: &str, rate: u32, channels: u32) -> Value {
        self.stop();
        {
            let mut st = lock(&self.st);
            st.active_device = device_id.into();
            st.sample_rate = rate;
            st.channels = channels;
            st.packets_received = 0;
            st.spawn();
        }
        self.status()
    }

    pub fn feed_pcm(&self, device_id: &str, pcm: &[u8]) {
        if pcm.is_empty() {
            return;
        }
        let mut st = lock(&self.st);
        if st.active_device.is_empty() {
            st.active_device = device_id.into();
        }
        if !st.proc.as_mut().map(is_running).unwrap_or(false) {
            st.proc = None;
            st.spawn();
        }
        st.packets_received += 1;
        if let Some(child) = st.proc.as_mut() {
            if !write_child(child, pcm) {
                st.close();
            }
        }
    }

    pub fn stop(&self) {
        let mut st = lock(&self.st);
        st.active_device.clear();
        st.close();
    }

    pub fn status(&self) -> Value {
        let st = lock(&self.st);
        json!({
            "active": !st.active_device.is_empty(),
            "device_id": st.active_device,
            "sample_rate": st.sample_rate,
            "channels": st.channels,
            "packets": st.packets_received,
        })
    }

    pub fn active_device(&self) -> String {
        lock(&self.st).active_device.clone()
    }
}

// ------------------------------------------------------------------ stream server

/// Any readable TLS stream handed back by the daemon's acceptor.
pub trait MediaStream: AsyncRead + Unpin + Send {}
impl<T: AsyncRead + Unpin + Send> MediaStream for T {}

/// TLS acceptor supplied by the daemon (openssl, same server context as transports).
pub type TlsAcceptFn = Arc<dyn Fn(TcpStream) -> BoxFuture<'static, std::io::Result<Box<dyn MediaStream>>> + Send + Sync>;
/// `(device_id, peer_ip) -> allowed` (daemon `_authorize_media_stream`).
pub type AuthorizeFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

type Item = (u8, String, Vec<u8>);
const FEED_QUEUE_MAX: usize = 16;

/// TLS binary server for paired Continuity Camera / Mic / phone-audio streams (`StreamReceiverServer`).
/// Frame: kind u8 | did_len u32be | device_id | payload_len u32be | payload.
pub struct StreamReceiverServer {
    camera: Arc<VirtualCameraBridge>,
    mic: Arc<VirtualMicBridge>,
    phone_audio: Option<Arc<PhoneAudioPlayer>>,
    tls_accept: TlsAcceptFn,
    authorize: AuthorizeFn,
    port: AtomicU16,
    feed: (Mutex<VecDeque<Item>>, Condvar),
    video: (Mutex<Option<Item>>, Condvar),
    stop_flag: AtomicBool,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    dropped: AtomicU64,
}

impl StreamReceiverServer {
    pub fn new(
        camera: Arc<VirtualCameraBridge>,
        mic: Arc<VirtualMicBridge>,
        phone_audio: Option<Arc<PhoneAudioPlayer>>,
        tls_accept: TlsAcceptFn,
        authorize: AuthorizeFn,
        port: u16,
    ) -> Arc<Self> {
        Arc::new(Self {
            camera,
            mic,
            phone_audio,
            tls_accept,
            authorize,
            port: AtomicU16::new(port),
            feed: (Mutex::new(VecDeque::new()), Condvar::new()),
            video: (Mutex::new(None), Condvar::new()),
            stop_flag: AtomicBool::new(false),
            workers: Mutex::new(Vec::new()),
            tasks: Mutex::new(Vec::new()),
            dropped: AtomicU64::new(0),
        })
    }

    pub fn port(&self) -> u16 {
        self.port.load(Ordering::Relaxed)
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub async fn start(self: &Arc<Self>) -> std::io::Result<u16> {
        self.stop_flag.store(false, Ordering::SeqCst);
        {
            let mut w = lock(&self.workers);
            let me = Arc::clone(self);
            if let Ok(h) = std::thread::Builder::new().name("pearconnect-media-feed".into()).spawn(move || me.feed_loop()) {
                w.push(h);
            }
            let me = Arc::clone(self);
            if let Ok(h) = std::thread::Builder::new().name("pearconnect-video-feed".into()).spawn(move || me.video_loop()) {
                w.push(h);
            }
        }
        let listener = match tokio::net::TcpListener::bind(("0.0.0.0", self.port())).await {
            Ok(l) => l,
            Err(e) => {
                self.stop_workers().await;
                return Err(e);
            }
        };
        let port = listener.local_addr()?.port();
        self.port.store(port, Ordering::Relaxed);
        let me = Arc::clone(self);
        let accept = tokio::spawn(async move {
            loop {
                let Ok((tcp, peer)) = listener.accept().await else { continue };
                let me2 = Arc::clone(&me);
                let h = tokio::spawn(async move { me2.handle(tcp, peer.ip().to_string()).await });
                let mut tasks = lock(&me.tasks);
                tasks.retain(|t| !t.is_finished());
                tasks.push(h.abort_handle());
            }
        });
        lock(&self.tasks).push(accept.abort_handle());
        Ok(port)
    }

    pub async fn stop(&self) {
        for t in lock(&self.tasks).drain(..) {
            t.abort();
        }
        self.stop_workers().await;
    }

    async fn stop_workers(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.video.1.notify_all();
        self.feed.1.notify_all();
        let workers: Vec<_> = lock(&self.workers).drain(..).collect();
        for w in workers {
            let _ = tokio::time::timeout(Duration::from_secs(1), tokio::task::spawn_blocking(move || w.join())).await;
        }
    }

    fn stopped(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }

    fn video_loop(&self) {
        while !self.stopped() {
            let item = {
                let mut slot = lock(&self.video.0);
                while slot.is_none() && !self.stopped() {
                    slot = match self.video.1.wait_timeout(slot, Duration::from_millis(500)) {
                        Ok((g, _)) => g,
                        Err(e) => e.into_inner().0,
                    };
                }
                slot.take()
            };
            let Some((kind, did, payload)) = item else { continue };
            let codec = if kind == FRAME_VIDEO_H264 { "h264" } else { "jpeg" };
            self.camera.feed_frame(&did, codec, &payload);
        }
    }

    /// Non-blocking: JPEG replaces the single pending video slot; others go to a bounded queue
    /// that drops the oldest item when full.
    pub fn queue_frame(&self, kind: u8, device_id: &str, payload: Vec<u8>) {
        let item = (kind, device_id.to_string(), payload);
        if kind == FRAME_VIDEO_JPEG {
            let mut slot = lock(&self.video.0);
            if slot.is_some() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            *slot = Some(item);
            self.video.1.notify_one();
            return;
        }
        let mut q = lock(&self.feed.0);
        if q.len() >= FEED_QUEUE_MAX {
            q.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        q.push_back(item);
        self.feed.1.notify_one();
    }

    fn feed_loop(&self) {
        loop {
            let item = {
                let mut q = lock(&self.feed.0);
                if q.is_empty() {
                    if self.stopped() {
                        return;
                    }
                    q = match self.feed.1.wait_timeout(q, Duration::from_millis(200)) {
                        Ok((g, _)) => g,
                        Err(e) => e.into_inner().0,
                    };
                }
                q.pop_front()
            };
            let Some((kind, did, payload)) = item else { continue };
            match kind {
                FRAME_VIDEO_JPEG => self.camera.feed_frame(&did, "jpeg", &payload),
                FRAME_VIDEO_H264 => self.camera.feed_frame(&did, "h264", &payload),
                FRAME_AUDIO_PCM => self.mic.feed_pcm(&did, &payload),
                FRAME_PHONE_AUDIO_PCM => {
                    if let Some(pa) = &self.phone_audio {
                        pa.feed_pcm(&did, &payload);
                    }
                }
                _ => {}
            }
        }
    }

    async fn handle(&self, tcp: TcpStream, peer_ip: String) {
        let stream = match tokio::time::timeout(Duration::from_secs(10), (self.tls_accept)(tcp)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                warn!("Closed non-TLS PearConnect media stream from {peer_ip}: {e}");
                return;
            }
            Err(_) => {
                warn!("PearConnect media TLS handshake timed out from {peer_ip}");
                return;
            }
        };
        info!("PearConnect media TLS accepted from {peer_ip}");
        if let Err(e) = self.read_frames(stream, &peer_ip).await {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                debug!("Media stream ended from {peer_ip}");
            } else {
                debug!("Media stream closed from {peer_ip}: {e}");
            }
        }
    }

    async fn read_frames(&self, mut r: Box<dyn MediaStream>, peer_ip: &str) -> std::io::Result<()> {
        let mut authorized_id = String::new();
        let mut logged = false;
        loop {
            let mut hdr = [0u8; 5];
            r.read_exact(&mut hdr).await?;
            let kind = hdr[0];
            let did_len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
            if !FRAME_KINDS.contains(&kind) {
                warn!("Rejected media frame kind={kind} from {peer_ip}");
                return Ok(());
            }
            if !(1..=256).contains(&did_len) {
                warn!("Rejected media device ID length={did_len} from {peer_ip}");
                return Ok(());
            }
            let mut did = vec![0u8; did_len as usize];
            r.read_exact(&mut did).await?;
            let device_id = String::from_utf8_lossy(&did).into_owned();
            if authorized_id.is_empty() {
                if device_id.is_empty() || !(self.authorize)(&device_id, peer_ip) {
                    warn!("Rejected media stream device={device_id:?} peer={peer_ip}");
                    return Ok(());
                }
                authorized_id = device_id.clone();
                info!("Authorized media peer {device_id} from {peer_ip}");
            } else if device_id != authorized_id {
                warn!("Rejected media stream device change from {authorized_id:?} to {device_id:?}");
                return Ok(());
            }
            let mut lb = [0u8; 4];
            r.read_exact(&mut lb).await?;
            let plen = u32::from_be_bytes(lb) as usize;
            if plen > 16 * 1024 * 1024 {
                warn!("Rejected oversized media frame ({plen} bytes)");
                return Ok(());
            }
            let mut payload = vec![0u8; plen];
            r.read_exact(&mut payload).await?;
            if !logged {
                info!("Receiving media kind={kind} size={plen} from {device_id}");
                logged = true;
            }
            self.queue_frame(kind, &device_id, payload);
        }
    }
}

/// Relay/packet camera, mic and phone-audio frames (`handle_packet_media`).
/// `server` = Python's `enqueue_frame=stream_server.queue_frame`; `None` feeds directly (blocking).
pub fn handle_packet_media(
    camera: &VirtualCameraBridge,
    mic: &VirtualMicBridge,
    device_id: &str,
    pkt_type: &str,
    body: &Value,
    server: Option<&StreamReceiverServer>,
) {
    let data = body.get("data").filter(|v| crate::pyval::truthy(v)).map(py_str).unwrap_or_default();
    if data.is_empty() {
        return;
    }
    let engine = base64::engine::general_purpose::STANDARD;
    let raw = match engine.decode(data.as_bytes()) {
        Ok(r) => r,
        Err(_) => {
            let cleaned: String = data.chars().filter(|c| !c.is_whitespace()).collect();
            match engine.decode(cleaned.as_bytes()) {
                Ok(r) => r,
                Err(_) => return,
            }
        }
    };
    if pkt_type.ends_with("camera.frame") {
        let codec = body.get("codec").map(py_str).unwrap_or_else(|| "jpeg".into());
        match server {
            Some(s) => {
                let kind = if codec == "h264" { FRAME_VIDEO_H264 } else { FRAME_VIDEO_JPEG };
                s.queue_frame(kind, device_id, raw);
            }
            None => camera.feed_frame(device_id, &codec, &raw),
        }
    } else if pkt_type.ends_with("phone_audio.audio") {
        if let Some(s) = server {
            s.queue_frame(FRAME_PHONE_AUDIO_PCM, device_id, raw);
        }
    } else if pkt_type.ends_with("mic.audio") {
        match server {
            Some(s) => s.queue_frame(FRAME_AUDIO_PCM, device_id, raw),
            None => mic.feed_pcm(device_id, &raw),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn rms_and_resolution() {
        assert_eq!(compute_pcm_rms(&[]), 0.0);
        assert_eq!(compute_pcm_rms(&[0, 0, 0, 0]), 0.0);
        let loud: Vec<u8> = std::iter::repeat_n([0xff, 0x7f], 10).flatten().collect();
        assert_eq!(compute_pcm_rms(&loud), 1.0);
        assert_eq!(parse_resolution("1920x1080"), (1920, 1080));
        assert_eq!(parse_resolution("bogus"), (1280, 720));
        assert_eq!(parse_resolution("10x10"), (1280, 720));
        assert!(enable_v4l2_commands().last().unwrap().contains("video_nr=9"));
    }

    #[tokio::test]
    async fn stream_server_accepts_authorised_frames() {
        let cam = VirtualCameraBridge::new(None);
        let levels = Arc::new(Mutex::new(Vec::<f64>::new()));
        let l2 = levels.clone();
        let mic = VirtualMicBridge::new(Some(Arc::new(move |_d: &str, l: f64| lock(&l2).push(l))));
        // plain TCP stands in for TLS in the test
        let accept: TlsAcceptFn =
            Arc::new(|tcp| Box::pin(async move { Ok(Box::new(tcp) as Box<dyn MediaStream>) }));
        let auth: AuthorizeFn = Arc::new(|d, _ip| d == "phone1");
        let srv = StreamReceiverServer::new(cam.clone(), mic.clone(), None, accept, auth, 0);
        let port = srv.start().await.unwrap();
        assert!(port > 0);
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let did = b"phone1";
        let pcm = [0u8, 0x40, 0, 0x40];
        let mut frame = vec![FRAME_AUDIO_PCM];
        frame.extend_from_slice(&(did.len() as u32).to_be_bytes());
        frame.extend_from_slice(did);
        frame.extend_from_slice(&(pcm.len() as u32).to_be_bytes());
        frame.extend_from_slice(&pcm);
        c.write_all(&frame).await.unwrap();
        for _ in 0..100 {
            if mic.packets_received() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(mic.packets_received(), 1);
        assert_eq!(mic.active_device(), "phone1");
        assert!(lock(&levels)[0] > 0.0);
        srv.stop().await;
        mic.stop();
        cam.shutdown();
    }
}
