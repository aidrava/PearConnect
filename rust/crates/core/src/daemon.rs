//! Port of daemon.py: packet dispatch, JSON-RPC dispatch, events, presence, pairing,
//! auto-USB, hotspot join, media prefs, BT A2DP guard, popups.

use crate::events::EventHub;
use crate::protocol::*;
use crate::sys::{self, AdbDevice};
use crate::tls::TlsContexts;
use crate::transports::{setting_bool, setting_str, BoxFuture, SharedRegistry, SharedSettings, TransportHandler, TransportManager};
use crate::util::OnDrop;
use anyhow::anyhow;
use base64::Engine;
use pearconnect_features as feat;
use feat::desktop_notify::{DesktopNotifier, NotifyOptions};
use feat::filesync::{FolderSyncManager, PearDropManager};
use feat::media_continuity::{self as media, CameraRecorder, PhoneAudioPlayer, StreamReceiverServer, VirtualCameraBridge, VirtualMicBridge};
use feat::network_bluetooth as nb;
use feat::telemetry::{self, CallLogStore, NotificationStore, SmsStore};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

pub const MAX_PAIRED_DEVICES: usize = 3;
pub const PAIR_LIMIT_MSG: &str =
    "PearConnect supports up to 3 paired devices. Unpair one before pairing another.";

#[derive(Clone, Debug, Default)]
struct UsbState {
    model: String,
    installed: Option<bool>,
    checked_at: f64,
    running: Option<bool>,
    launched_at: f64,
}

struct UsbTask {
    gen: u64,
    handle: JoinHandle<()>,
}

pub struct Daemon {
    me: Weak<Daemon>,
    pub settings: SharedSettings,
    pub device_id: String,
    device_name: RwLock<String>,
    local_fp: String,
    pub registry: SharedRegistry,
    pub socket_path: PathBuf,
    pub transports: Arc<TransportManager>,
    pub events: Arc<EventHub>,
    health: Mutex<HashMap<String, Value>>,
    notifications: Mutex<NotificationStore>,
    notifier: Arc<DesktopNotifier>,
    thread_requested: Mutex<HashMap<String, f64>>,
    hotspot_tasks: Mutex<HashMap<String, JoinHandle<()>>>,
    sms: SmsStore,
    calllog: CallLogStore,
    pending_pair_in: Mutex<HashSet<String>>,
    pending_pair_out: Mutex<HashSet<String>>,
    bg_tasks: Mutex<Vec<JoinHandle<()>>>,
    usb_forwards: Mutex<HashMap<String, u16>>,
    usb_tasks: Mutex<HashMap<String, UsbTask>>,
    usb_gen: AtomicU64,
    usb_attached: Mutex<Vec<(String, UsbState)>>,
    usb_serial_dev: Mutex<HashMap<String, String>>,
    camera: Arc<VirtualCameraBridge>,
    recorder: Arc<CameraRecorder>,
    mic: Arc<VirtualMicBridge>,
    phone_audio: Arc<PhoneAudioPlayer>,
    stream_server: Arc<StreamReceiverServer>,
    peardrop: Arc<PearDropManager>,
    filesync: Arc<FolderSyncManager>,
    proximity: nb::ProximityMonitor,
    ipc_task: Mutex<Option<JoinHandle<()>>>,
}

/// features::PacketSink over the TransportManager.
struct Sink(Arc<TransportManager>);

impl feat::PacketSink for Sink {
    fn send_packet(&self, device_id: &str, pkt: Value) -> feat::BoxFuture<'static, bool> {
        let tm = self.0.clone();
        let id = device_id.to_string();
        Box::pin(async move {
            match pkt {
                Value::Object(m) => tm.send_packet(&id, &m).await,
                _ => false,
            }
        })
    }
}

struct Handler(Weak<Daemon>);

impl TransportHandler for Handler {
    fn on_packet(&self, device_id: String, pkt: Packet, transport: String) -> BoxFuture<()> {
        let d = self.0.clone();
        Box::pin(async move {
            if let Some(d) = d.upgrade() {
                d.on_packet(device_id, pkt, transport).await;
            }
        })
    }
    fn on_presence(&self, rec: DeviceRecord, transport: String, online: bool) -> BoxFuture<()> {
        let d = self.0.clone();
        Box::pin(async move {
            if let Some(d) = d.upgrade() {
                d.on_presence(rec, transport, online).await;
            }
        })
    }
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn merge(a: Value, b: Value) -> Value {
    let mut m = obj(a);
    for (k, v) in obj(b) {
        m.insert(k, v);
    }
    Value::Object(m)
}

/// `params.get(k, default)` raw.
fn pget(p: &Map<String, Value>, k: &str, default: Value) -> Value {
    p.get(k).cloned().unwrap_or(default)
}

/// `params.get(k, "")` as a string (device ids, ssids...).
fn pstr(p: &Map<String, Value>, k: &str) -> String {
    get_str(p, k)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| anyhow!("worker failed: {e}"))
}

fn norm_model(m: &str) -> String {
    m.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

fn coerce_pref(default: &Value, val: &Value) -> anyhow::Result<Value> {
    Ok(match default {
        Value::Bool(_) => json!(truthy(val)),
        Value::Number(_) => json!(as_int(val).ok_or_else(|| anyhow!("invalid literal for int(): {}", py_str(val)))?),
        _ => json!(py_str(val)),
    })
}

fn nmcli_rescan(ssid: &str) {
    let mut args = vec!["device", "wifi", "rescan"];
    if !ssid.is_empty() {
        args.extend(["ssid", ssid]);
    }
    let _ = sys::run_cmd("nmcli", &args, Duration::from_secs(15));
}

pub fn open_app(tab: &str) {
    let exe = home().join(".local/bin/pearconnect");
    let mut cmd = if exe.exists() {
        let mut c = std::process::Command::new(exe);
        c.arg(format!("--tab={tab}"));
        c
    } else {
        let mut c = std::process::Command::new("python3");
        c.args(["-m", "pearconnect", &format!("--tab={tab}")]);
        c
    };
    use std::os::unix::process::CommandExt;
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

impl Daemon {
    pub fn new(port: u16, stream_port: u16, socket_path: Option<PathBuf>) -> anyhow::Result<Arc<Self>> {
        let settings = load_settings();
        let device_id = get_or_create_device_id();
        let device_name = str_or(&settings, "device_name", "pearOS");
        let (cert, key) = ensure_tls_certs(&device_id)?;
        let local_fp = cert_fingerprint_from_pem(&cert);
        let tls = TlsContexts::load(&cert, &key)?;
        let registry: SharedRegistry = Arc::new(Mutex::new(DeviceRegistry::open_default()));
        let settings: SharedSettings = Arc::new(RwLock::new(settings));
        let sms = SmsStore::open_default()?;
        let calllog = CallLogStore::open_default()?;
        let events = EventHub::new();
        let transports = TransportManager::new(&device_id, &device_name, &local_fp, tls.clone(), registry.clone(), settings.clone(), port);
        let socket_path = socket_path.unwrap_or_else(crate::ipc::default_socket_path);

        let daemon = Arc::new_cyclic(|me: &Weak<Daemon>| {
            let w = me.clone();
            let camera = VirtualCameraBridge::new(Some(Arc::new(move |did: &str, jpeg: &[u8]| {
                if let Some(d) = w.upgrade() {
                    d.on_camera_preview(did, jpeg);
                }
            })));
            let w = me.clone();
            let mic = VirtualMicBridge::new(Some(Arc::new(move |did: &str, level: f64| {
                if let Some(d) = w.upgrade() {
                    if d.mic.packets_received() % 8 == 1 {
                        let level = (level * 1000.0).round() / 1000.0;
                        d.events.emit("mic_level", json!({"device_id": did, "level": level}));
                    }
                }
            })));
            let phone_audio = PhoneAudioPlayer::new();
            let tls_server = tls.server.clone();
            let tls_accept: media::TlsAcceptFn = Arc::new(move |tcp: tokio::net::TcpStream| {
                let ctx = tls_server.clone();
                Box::pin(async move {
                    let ssl = openssl::ssl::Ssl::new(&ctx).map_err(std::io::Error::other)?;
                    let mut s = tokio_openssl::SslStream::new(ssl, tcp).map_err(std::io::Error::other)?;
                    std::pin::Pin::new(&mut s).accept().await.map_err(|e| std::io::Error::other(e.to_string()))?;
                    Ok(Box::new(s) as Box<dyn media::MediaStream>)
                })
            });
            let w = me.clone();
            let authorize: media::AuthorizeFn = Arc::new(move |did: &str, ip: &str| {
                w.upgrade().map(|d| d.authorize_media_stream(did, ip)).unwrap_or(false)
            });
            let stream_server = StreamReceiverServer::new(camera.clone(), mic.clone(), Some(phone_audio.clone()), tls_accept, authorize, stream_port);
            let sink: Arc<dyn feat::PacketSink> = Arc::new(Sink(transports.clone()));
            let st = settings.clone();
            let settings_fn: feat::SettingsFn = Arc::new(move || Value::Object(st.read().map(|g| g.clone()).unwrap_or_default()));
            let tm = transports.clone();
            let peer_ip: feat::filesync::PeerIpFn = Arc::new(move |did: &str| tm.get_peer_ip(did));
            let tm = transports.clone();
            let best: feat::filesync::BestTransportFn = Arc::new(move |did: &str| tm.best_transport(did));
            let ev = events.clone();
            let on_update: feat::filesync::TransferUpdateFn = Arc::new(move |rec: &feat::filesync::TransferRecord| {
                ev.emit("transfer_updated", serde_json::to_value(rec).unwrap_or(Value::Null));
            });
            let peardrop = PearDropManager::new(sink.clone(), peer_ip, best, settings_fn.clone(), Some(on_update));
            let ev = events.clone();
            let filesync = FolderSyncManager::new(sink, settings_fn, Some(Arc::new(move |e: Value| ev.emit("filesync_updated", e))));
            let ev = events.clone();
            let proximity = nb::ProximityMonitor::new(Arc::new(move |d: nb::BtDevice| {
                ev.emit("bluetooth_proximity", serde_json::to_value(d).unwrap_or(Value::Null));
            }));
            let w = me.clone();
            let notifier = DesktopNotifier::new(Arc::new(move |kind: String, ctx: Value, value: String| {
                if let Some(d) = w.upgrade() {
                    tokio::spawn(async move { d.on_popup_event(&kind, &ctx, &value).await });
                }
            }));
            Daemon {
                me: me.clone(),
                settings,
                device_id,
                device_name: RwLock::new(device_name),
                local_fp,
                registry,
                socket_path,
                transports: transports.clone(),
                events,
                health: Mutex::new(HashMap::new()),
                notifications: Mutex::new(NotificationStore::default()),
                notifier,
                thread_requested: Mutex::new(HashMap::new()),
                hotspot_tasks: Mutex::new(HashMap::new()),
                sms,
                calllog,
                pending_pair_in: Mutex::new(HashSet::new()),
                pending_pair_out: Mutex::new(HashSet::new()),
                bg_tasks: Mutex::new(vec![]),
                usb_forwards: Mutex::new(HashMap::new()),
                usb_tasks: Mutex::new(HashMap::new()),
                usb_gen: AtomicU64::new(1),
                usb_attached: Mutex::new(vec![]),
                usb_serial_dev: Mutex::new(HashMap::new()),
                camera,
                recorder: Arc::new(CameraRecorder::new()),
                mic,
                phone_audio,
                stream_server,
                peardrop,
                filesync,
                proximity,
                ipc_task: Mutex::new(None),
            }
        });
        daemon.transports.set_handler(Arc::new(Handler(Arc::downgrade(&daemon))));
        Ok(daemon)
    }

    fn arc(&self) -> Option<Arc<Daemon>> {
        self.me.upgrade()
    }

    fn device_name(&self) -> String {
        self.device_name.read().map(|g| g.clone()).unwrap_or_default()
    }

    fn setting(&self, key: &str, default: bool) -> bool {
        setting_bool(&self.settings, key, default)
    }

    fn settings_snapshot(&self) -> Settings {
        self.settings.read().map(|g| g.clone()).unwrap_or_default()
    }

    fn bg<F: std::future::Future<Output = ()> + Send + 'static>(&self, f: F) {
        if let Ok(mut g) = self.bg_tasks.lock() {
            g.push(tokio::spawn(f));
        }
    }

    pub async fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        self.transports.start().await?;
        if let Err(e) = self.stream_server.start().await {
            tracing::warn!("media stream server unavailable: {e}");
        }
        self.proximity.start();
        let me = self.clone();
        self.bg(async move { me.bt_audio_guard_loop().await });
        let ipc = crate::ipc::start_ipc_server(self.clone()).await?;
        if let Ok(mut g) = self.ipc_task.lock() {
            *g = Some(ipc);
        }
        let me = self.clone();
        tokio::spawn(async move { crate::dbus::register(me).await });
        self.notifier.start().await;
        let me = self.clone();
        self.bg(async move { me.periodic_sync_loop().await });
        let me = self.clone();
        self.bg(async move { me.apply_device_listing().await });
        let me = self.clone();
        self.bg(async move { me.usb_watch_loop().await });
        tracing::info!("pearconnectd-rs ready: device {} port {}", self.device_id, self.transports.port());
        Ok(())
    }

    pub async fn stop(self: &Arc<Self>) {
        let tasks: Vec<JoinHandle<()>> = self.bg_tasks.lock().map(|mut g| g.drain(..).collect()).unwrap_or_default();
        for t in tasks {
            t.abort();
        }
        let usb: Vec<UsbTask> = self.usb_tasks.lock().map(|mut g| g.drain().map(|(_, t)| t).collect()).unwrap_or_default();
        for t in &usb {
            t.handle.abort();
        }
        let fwds: Vec<(String, u16)> = self.usb_forwards.lock().map(|mut g| g.drain().collect()).unwrap_or_default();
        for (serial, port) in fwds {
            let _ = blocking(move || sys::adb_remove_phone_tunnels(&serial, port)).await;
        }
        self.proximity.stop().await;
        let hs: Vec<JoinHandle<()>> = self.hotspot_tasks.lock().map(|mut g| g.drain().map(|(_, t)| t).collect()).unwrap_or_default();
        for t in hs {
            t.abort();
        }
        let (rec, cam, mic, pa) = (self.recorder.clone(), self.camera.clone(), self.mic.clone(), self.phone_audio.clone());
        let _ = blocking(move || {
            rec.stop();
            cam.shutdown();
            mic.stop();
            pa.stop();
            mic.remove_virtual_source();
        })
        .await;
        self.stream_server.stop().await;
        self.peardrop.shutdown();
        self.transports.stop().await;
        if let Some(t) = self.ipc_task.lock().ok().and_then(|mut g| g.take()) {
            t.abort();
        }
        let _ = std::fs::remove_file(&self.socket_path);
        self.events.close_all();
    }

    // ------------------------------------------------------------ events

    fn emit(&self, event: &str, data: Value) {
        self.events.emit(event, data);
    }

    fn on_camera_preview(&self, _did: &str, jpeg: &[u8]) {
        self.recorder.feed(jpeg);
        if self.camera.frames_received() % 15 == 1 {
            self.emit("camera_status", self.camera.status());
        }
    }

    async fn request_calllog(&self, device_id: &str, full: bool) -> bool {
        let since = if full {
            0
        } else {
            let store = self.calllog.clone();
            let did = device_id.to_string();
            let latest = blocking(move || store.latest(&did)).await.ok().and_then(|r| r.ok()).unwrap_or(0);
            (latest - 60_000).max(0)
        };
        self.send(device_id, PKT_PEAR_CALLLOG_REQ, json!({"since": since})).await
    }

    async fn send(&self, device_id: &str, ptype: &str, body: Value) -> bool {
        self.transports.send_packet(device_id, &build_packet(ptype, body)).await
    }

    async fn periodic_sync_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let paired = self.registry.lock().map(|r| r.paired_devices()).unwrap_or_default();
            for dev in paired {
                if self.transports.best_transport(&dev.device_id).is_some() {
                    self.send(&dev.device_id, PKT_PEAR_HEALTH_REQ, json!({})).await;
                    if self.setting("filesync_enabled", true) {
                        self.filesync.push_manifest(&dev.device_id).await;
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ media auth

    fn authorize_media_stream(&self, device_id: &str, peer_ip: &str) -> bool {
        use std::net::IpAddr;
        let rec = self.registry.lock().ok().and_then(|r| r.get(device_id).cloned());
        let Some(rec) = rec else { return false };
        if !rec.paired || peer_ip.is_empty() {
            return false;
        }
        let norm = |s: &str| -> Option<String> {
            let ip: IpAddr = s.split('%').next().unwrap_or("").parse().ok()?;
            Some(match ip {
                IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                    Some(v4) => v4.to_string(),
                    None => v6.to_string(),
                },
                IpAddr::V4(v4) => v4.to_string(),
            })
        };
        let Some(peer) = norm(peer_ip) else { return false };
        if peer == "127.0.0.1" || peer == "::1" {
            let has_fwd = self.usb_forwards.lock().map(|g| !g.is_empty()).unwrap_or(false);
            return has_fwd && self.transports.active_transports(device_id).iter().any(|t| t == "usb");
        }
        std::iter::once(&rec.lan_ip).chain(rec.mesh_ips.iter()).filter(|a| !a.is_empty()).filter_map(|a| norm(a)).any(|a| a == peer)
    }

    // ------------------------------------------------------------ USB

    async fn usb_connect_retry_loop(self: Arc<Self>, serial: String, port: u16, gen: u64) {
        let w = self.me.clone();
        let (s2, handle) = (serial.clone(), tokio::runtime::Handle::current());
        let _guard = OnDrop::new(move || {
            let Some(d) = w.upgrade() else { return };
            let ours = d.usb_forwards.lock().map(|g| g.get(&s2) == Some(&port)).unwrap_or(false);
            if ours {
                if let Ok(mut g) = d.usb_forwards.lock() {
                    g.remove(&s2);
                }
                let s3 = s2.clone();
                handle.spawn_blocking(move || sys::adb_remove_phone_tunnels(&s3, port));
            }
            let removed = match d.usb_tasks.lock() {
                Ok(mut g) if g.get(&s2).map(|t| t.gen) == Some(gen) => g.remove(&s2),
                _ => None,
            };
            drop(removed);
        });
        loop {
            let current = self.usb_forwards.lock().map(|g| g.get(&serial) == Some(&port)).unwrap_or(false);
            if !current {
                break;
            }
            let devices = blocking(sys::adb_devices).await.unwrap_or_default();
            if !devices.iter().any(|d| d.serial == serial && d.state == "device") {
                break;
            }
            self.transports.connect_direct("127.0.0.1", port, "usb").await;
            let current = self.usb_forwards.lock().map(|g| g.get(&serial) == Some(&port)).unwrap_or(false);
            if !current {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    fn usb_task_live(&self, serial: &str) -> bool {
        self.usb_tasks.lock().map(|g| g.get(serial).is_some_and(|t| !t.handle.is_finished())).unwrap_or(false)
    }

    async fn usb_watch_loop(self: Arc<Self>) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        loop {
            if blocking(sys::adb_executable).await.ok().flatten().is_some() {
                if let Err(e) = self.usb_watch_once().await {
                    tracing::warn!("USB watch failed: {e}");
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn usb_watch_once(self: &Arc<Self>) -> anyhow::Result<()> {
        let devices = blocking(sys::adb_devices).await?;
        let ready: Vec<AdbDevice> = devices.into_iter().filter(|d| d.state == "device").collect();
        let gone: Vec<String> = self
            .usb_attached
            .lock()
            .map(|g| g.iter().map(|(s, _)| s.clone()).filter(|s| !ready.iter().any(|d| &d.serial == s)).collect())
            .unwrap_or_default();
        for serial in gone {
            if let Ok(mut g) = self.usb_attached.lock() {
                g.retain(|(s, _)| *s != serial);
            }
            let task = self.usb_tasks.lock().ok().and_then(|g| g.get(&serial).map(|t| t.handle.abort_handle()));
            if let Some(t) = task {
                t.abort();
            }
            tracing::info!("USB device {serial} detached");
        }
        let now = now_secs();
        for dev in ready {
            let serial = dev.serial.clone();
            let mut st = {
                let Ok(mut g) = self.usb_attached.lock() else { continue };
                match g.iter().find(|(s, _)| *s == serial) {
                    Some((_, st)) => st.clone(),
                    None => {
                        let st = UsbState { model: dev.model.clone(), ..Default::default() };
                        g.push((serial.clone(), st.clone()));
                        st
                    }
                }
            };
            if st.installed != Some(true) && now - st.checked_at >= 30.0 {
                let s = serial.clone();
                st.installed = blocking(move || sys::adb_app_installed(&s)).await?;
                st.checked_at = now;
            }
            if st.installed == Some(true) {
                let s = serial.clone();
                st.running = blocking(move || sys::adb_app_running(&s)).await?;
                if st.running == Some(false) && now - st.launched_at >= 60.0 {
                    st.launched_at = now;
                    let s = serial.clone();
                    let ok = blocking(move || sys::adb_launch_app(&s)).await?;
                    tracing::info!("launched PearConnect on USB phone {serial}: {ok}");
                }
            }
            if let Ok(mut g) = self.usb_attached.lock() {
                if let Some((_, slot)) = g.iter_mut().find(|(s, _)| *s == serial) {
                    *slot = st.clone();
                }
            }
            if st.installed != Some(true) {
                continue;
            }
            if !self.usb_task_live(&serial) {
                let res = self.dispatch_rpc("pair_usb".into(), json!({"serial": serial})).await;
                if res.get("ok").map(truthy).unwrap_or(false) {
                    let port = res.get("local_port").map(py_str).unwrap_or_default();
                    tracing::info!("auto USB tunnel for {serial} on port {port}");
                } else {
                    tracing::info!("auto USB tunnel for {serial} failed: {}", res.get("error").map(py_str).unwrap_or_default());
                }
            }
        }
        Ok(())
    }

    fn usb_serials_for(&self, rec: &DeviceRecord) -> Vec<String> {
        let attached: Vec<(String, UsbState)> = self.usb_attached.lock().map(|g| g.clone()).unwrap_or_default();
        let map = self.usb_serial_dev.lock().map(|g| g.clone()).unwrap_or_default();
        let mapped: Vec<String> = attached.iter().filter(|(s, _)| map.get(s) == Some(&rec.device_id)).map(|(s, _)| s.clone()).collect();
        if !mapped.is_empty() {
            return mapped;
        }
        let unmapped: Vec<&(String, UsbState)> = attached.iter().filter(|(s, _)| !map.contains_key(s)).collect();
        let model = norm_model(&rec.model);
        if !model.is_empty() {
            let hits: Vec<String> = unmapped.iter().filter(|(_, st)| norm_model(&st.model) == model).map(|(s, _)| s.clone()).collect();
            if !hits.is_empty() {
                return hits;
            }
        }
        let paired = self.registry.lock().map(|r| r.paired_devices()).unwrap_or_default();
        if unmapped.len() == 1 && paired.len() == 1 && paired[0].device_id == rec.device_id {
            return unmapped.iter().map(|(s, _)| s.clone()).collect();
        }
        vec![]
    }

    fn device_status(&self, rec: &DeviceRecord, online: bool) -> (&'static str, &'static str) {
        if online {
            return ("online", "");
        }
        if !rec.paired {
            return ("offline", "not paired");
        }
        let attached: Vec<(String, UsbState)> = self.usb_attached.lock().map(|g| g.clone()).unwrap_or_default();
        for serial in self.usb_serials_for(rec) {
            let st = attached.iter().find(|(s, _)| *s == serial).map(|(_, st)| st.clone()).unwrap_or_default();
            if st.installed == Some(false) {
                continue;
            }
            if st.running == Some(false) {
                return ("offline", "PearConnect not open on phone");
            }
            if self.usb_task_live(&serial) {
                return ("connecting", "");
            }
        }
        let connecting = self.transports.connecting_snapshot();
        let port = if rec.lan_port != 0 { rec.lan_port } else { DEFAULT_PORT as i64 };
        let mut targets: Vec<String> = vec![];
        if !rec.lan_ip.is_empty() {
            targets.push(format!("{}:{port}", rec.lan_ip));
        }
        targets.extend(rec.mesh_ips.iter().map(|ip| format!("{ip}:{port}")));
        if !rec.bt_mac.is_empty() {
            targets.push(format!("bluetooth:{}", rec.bt_mac));
        }
        if targets.iter().any(|t| connecting.contains(t)) {
            return ("connecting", "");
        }
        ("offline", "phone not reachable")
    }

    // ------------------------------------------------------------ hooks

    async fn on_presence(self: Arc<Self>, rec: DeviceRecord, transport: String, online: bool) {
        if transport == "usb" && online {
            let live: Vec<String> = self
                .usb_tasks
                .lock()
                .map(|g| g.iter().filter(|(_, t)| !t.handle.is_finished()).map(|(s, _)| s.clone()).collect())
                .unwrap_or_default();
            let serials = self.usb_serials_for(&rec);
            if let Ok(mut map) = self.usb_serial_dev.lock() {
                let unmapped: Vec<&String> = live.iter().filter(|s| !map.contains_key(*s)).collect();
                if unmapped.len() == 1 {
                    let s = unmapped[0].clone();
                    map.insert(s, rec.device_id.clone());
                }
            }
            let serials2 = self.usb_serials_for(&rec);
            for s in serials.into_iter().chain(serials2) {
                if let Ok(mut map) = self.usb_serial_dev.lock() {
                    map.entry(s.clone()).or_insert_with(|| rec.device_id.clone());
                }
                if let Ok(mut g) = self.usb_attached.lock() {
                    if let Some((_, st)) = g.iter_mut().find(|(x, _)| *x == s) {
                        st.running = Some(true);
                    }
                }
            }
        }
        self.emit("presence", json!({"device": self.device_view(&rec), "transport": transport, "online": online}));
        if online && rec.paired {
            let did = rec.device_id.clone();
            self.send(&did, PKT_PEAR_HEALTH_REQ, json!({})).await;
            if self.setting("sms_sync", true) {
                self.send(&did, PKT_SMS_REQUEST_CONVERSATIONS, json!({})).await;
            }
            if self.setting("calllog_sync", true) {
                self.request_calllog(&did, false).await;
            }
            if self.setting("filesync_enabled", true) {
                self.filesync.push_manifest(&did).await;
            }
        }
    }

    async fn on_packet(self: Arc<Self>, device_id: String, pkt: Packet, transport: String) {
        let ptype = pkt_type(&pkt).to_string();
        if let Err(e) = self.on_packet_impl(&device_id, &pkt, &transport).await {
            tracing::warn!("packet {ptype:?} from {device_id} failed: {e}");
        }
    }

    fn is_online(&self, device_id: &str) -> bool {
        !self.transports.active_transports(device_id).is_empty()
    }

    fn get_rec(&self, device_id: &str) -> Option<DeviceRecord> {
        self.registry.lock().ok().and_then(|r| r.get(device_id).cloned())
    }

    /// Mutate a registry record in place and save (Python mutated the shared object + upsert).
    fn update_rec(&self, device_id: &str, f: impl FnOnce(&mut DeviceRecord)) -> Option<DeviceRecord> {
        let mut reg = self.registry.lock().ok()?;
        let r = reg.get_mut(device_id)?;
        f(r);
        let out = r.clone();
        reg.save();
        Some(out)
    }

    async fn on_packet_impl(self: &Arc<Self>, did: &str, pkt: &Packet, transport: &str) -> anyhow::Result<()> {
        let ptype = pkt_type(pkt);
        let body = pkt_body(pkt);
        let body_v = Value::Object(body.clone());
        let rec = {
            let Ok(mut reg) = self.registry.lock() else { return Ok(()) };
            let Some(r) = reg.get_mut(did) else { return Ok(()) };
            r.last_seen = now_secs();
            r.clone()
        };

        if ptype == PKT_PEAR_IDENTITY {
            let rec = self
                .update_rec(did, |r| {
                    r.pear_connect = true;
                    r.pear_id_fp = str_or(&body, "pearIdHash", &r.pear_id_fp);
                    r.bt_mac = str_or(&body, "btMac", &r.bt_mac).to_uppercase();
                    r.model = str_or(&body, "model", &r.model);
                    r.os_version = str_or(&body, "os", &r.os_version);
                    if get_bool(&body, "certFingerprint", false) && r.cert_fingerprint.is_empty() {
                        r.cert_fingerprint = get_str(&body, "certFingerprint");
                    }
                    for ip in body.get("meshIps").and_then(Value::as_array).cloned().unwrap_or_default() {
                        let ip = py_str(&ip);
                        if !ip.is_empty() && !r.mesh_ips.contains(&ip) {
                            r.mesh_ips.push(ip);
                        }
                    }
                })
                .unwrap_or(rec);
            self.maybe_auto_pair(&rec, transport).await;
            let rec = self.get_rec(did).unwrap_or(rec);
            if rec.paired {
                let body = media_config_body(&media_prefs(Some(&rec)));
                self.send(did, PKT_PEAR_MEDIA_CONFIG, body).await;
            }
            self.emit("device_updated", self.device_view(&rec));
            return Ok(());
        }

        if ptype == PKT_PAIR {
            let want = get_bool(&body, "pair", false);
            if want && !rec.paired && self.pair_limit_reached(did) {
                self.refuse_pairing(&rec).await;
                return Ok(());
            }
            if want {
                let my_hash = self.transports.pear_id_hash().await;
                let same_pear = !rec.pear_id_fp.is_empty() && rec.pear_id_fp == my_hash;
                let out = self.pending_pair_out.lock().map(|g| g.contains(did)).unwrap_or(false);
                let auto_ok = transport == "usb"
                    || ((transport == "lan" || transport == "bluetooth") && self.setting("auto_pair_same_network", true))
                    || (same_pear && self.setting("auto_pair_pear_id", true))
                    || out;
                if auto_ok {
                    self.pending_out_remove(did);
                    self.pending_in_remove(did);
                    self.complete_pairing(&rec, true).await;
                } else {
                    if let Ok(mut g) = self.pending_pair_in.lock() {
                        g.insert(did.to_string());
                    }
                    self.emit("pair_request", self.device_view(&rec));
                }
            } else {
                self.pending_in_remove(did);
                self.pending_out_remove(did);
                if let Ok(mut r) = self.registry.lock() {
                    r.unpair(did);
                }
                let rec = self.get_rec(did).unwrap_or(rec);
                self.emit("device_updated", self.device_view(&rec));
            }
            return Ok(());
        }

        if !rec.paired {
            return Ok(());
        }

        match ptype {
            PKT_PEAR_MESH => {
                let rec = self
                    .update_rec(did, |r| {
                        for ip in body.get("meshIps").and_then(Value::as_array).cloned().unwrap_or_default() {
                            let ip = py_str(&ip);
                            if !ip.is_empty() && !r.mesh_ips.contains(&ip) {
                                r.mesh_ips.push(ip);
                            }
                        }
                        r.wg_pubkey = str_or(&body, "wireguardPubkey", &r.wg_pubkey);
                        r.relay_url = str_or(&body, "relayUrl", &r.relay_url);
                        r.relay_room = str_or(&body, "relayRoom", &r.relay_room);
                        r.relay_secret = str_or(&body, "relaySecret", &r.relay_secret);
                        if get_bool(&body, "btMac", false) {
                            r.bt_mac = get_str(&body, "btMac").to_uppercase();
                        }
                    })
                    .unwrap_or(rec);
                self.transports.sync_relays();
                self.emit("device_updated", self.device_view(&rec));
            }
            PKT_BATTERY | PKT_CONNECTIVITY | PKT_PEAR_HEALTH => {
                let h = {
                    let mut g = self.health.lock().map_err(|_| anyhow!("health lock"))?;
                    let prev = g.get(did).cloned();
                    let h = telemetry::normalize_health_payload(did, ptype, &body_v, prev.as_ref());
                    g.insert(did.to_string(), h.clone());
                    h
                };
                self.emit("health_updated", h);
            }
            PKT_PEAR_HEALTH_REQ => {
                let h = blocking(telemetry::collect_local_health).await?;
                self.send(did, PKT_PEAR_HEALTH, h).await;
            }
            PKT_PEAR_CAMERA_FRAME | PKT_PEAR_MIC_AUDIO | PKT_PEAR_PHONE_AUDIO => {
                media::handle_packet_media(&self.camera, &self.mic, did, ptype, &body_v, Some(&self.stream_server));
            }
            PKT_PEAR_CAMERA_CTRL => {
                match body.get("action").and_then(Value::as_str) {
                    Some("stopped") => {
                        let cam = self.camera.clone();
                        blocking(move || cam.stop()).await?;
                    }
                    Some("started") => self.camera.set_active_device(did),
                    _ => {}
                }
                self.emit("camera_status", self.camera.status());
            }
            PKT_PEAR_MIC_CTRL => {
                match body.get("action").and_then(Value::as_str) {
                    Some("stopped") => {
                        let mic = self.mic.clone();
                        blocking(move || mic.stop()).await?;
                    }
                    Some("started") => self.mic.set_active_device(did),
                    _ => {}
                }
                self.emit("mic_status", self.mic.status());
            }
            PKT_PEAR_PHONE_AUDIO_CTRL => {
                let action = body.get("action").cloned().unwrap_or(Value::Null);
                match action.as_str() {
                    Some("stopped") | Some("error") => {
                        let pa = self.phone_audio.clone();
                        blocking(move || pa.stop()).await?;
                    }
                    Some("started") if self.phone_audio.active_device().is_empty() => {
                        let rate = int_or(&body, "rate", 48000) as u32;
                        let ch = int_or(&body, "channels", 2) as u32;
                        let (pa, d) = (self.phone_audio.clone(), did.to_string());
                        blocking(move || pa.start(&d, rate, ch)).await?;
                    }
                    _ => {}
                }
                let extra = json!({"device_id": did, "action": action, "error": str_or(&body, "error", "")});
                self.emit("phone_audio_status", merge(self.phone_audio.status(), extra));
            }
            PKT_PEAR_PHONE_CAPS => {
                let strs = |k: &str| -> Vec<String> {
                    body.get(k).and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default()
                };
                let caps = obj(json!({
                    "accessibility": get_bool(&body, "accessibility", false),
                    "toggles": strs("toggles"),
                    "actions": strs("actions"),
                    "phone_audio": get_bool(&body, "phone_audio", false),
                    "updated_at": now_secs(),
                }));
                let rec = self.update_rec(did, |r| r.phone_caps = caps.clone()).unwrap_or(rec);
                let mut ev = Map::new();
                ev.insert("device_id".into(), json!(did));
                ev.extend(caps);
                self.emit("phone_capabilities", Value::Object(ev));
                self.emit("device_updated", self.device_view(&rec));
            }
            PKT_PEAR_PHONE_TOGGLE => {
                let toggle = str_or(&body, "toggle", "");
                let key = if toggle.is_empty() { str_or(&body, "action", "") } else { toggle.clone() };
                let mut reply = obj(json!({
                    "device_id": did,
                    "toggle": toggle,
                    "action": str_or(&body, "action", ""),
                    "ok": get_bool(&body, "ok", false),
                    "error": str_or(&body, "error", ""),
                }));
                let mut rec = rec;
                if let Some(state) = body.get("state").filter(|v| !v.is_null()) {
                    let state = truthy(state);
                    reply.insert("state".into(), json!(state));
                    if !toggle.is_empty() {
                        rec = self.update_rec(did, |r| {
                            r.phone_state.insert(key.clone(), json!(state));
                        }).unwrap_or(rec);
                    }
                }
                self.emit("phone_toggle_result", Value::Object(reply));
                self.emit("device_updated", self.device_view(&rec));
            }
            PKT_PEAR_WIFI_SYNC if self.setting("auto_wifi_sync", true) => {
                let mut synced = vec![];
                for n in body.get("networks").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let n = obj(n);
                    let ssid = str_or(&n, "ssid", "");
                    let psk = str_or(&n, "psk", "");
                    let sec = str_or(&n, "security", "wpa-psk");
                    if !ssid.is_empty() {
                        let s2 = ssid.clone();
                        let (ok, msg) = blocking(move || nb::provision_wifi_network(&s2, &psk, &sec, true)).await?;
                        synced.push(json!({"ssid": ssid, "ok": ok, "msg": msg}));
                    }
                }
                self.emit("wifi_synced", json!({"device_id": did, "results": synced}));
            }
            PKT_PEAR_MEDIA_CONFIG => {
                let mut prefs = media_prefs(Some(&rec));
                for (key, default) in default_media_prefs() {
                    if key != "always_listed" {
                        if let Some(val) = body.get(&key) {
                            prefs.insert(key.clone(), coerce_pref(&default, val)?);
                        }
                    }
                }
                let p2 = prefs.clone();
                let rec = self.update_rec(did, |r| r.media_prefs = p2).unwrap_or(rec);
                if !truthy(&prefs["phone_audio"]) && self.phone_audio.active_device() == did {
                    let pa = self.phone_audio.clone();
                    blocking(move || pa.stop()).await?;
                    self.emit("phone_audio_status", merge(self.phone_audio.status(), json!({"device_id": did, "action": "stopped"})));
                }
                self.enforce_bt_audio().await;
                self.emit("device_updated", self.device_view(&rec));
            }
            PKT_PEAR_WIFI_HOTSPOT => self.on_hotspot_report(&rec, &body).await,
            PKT_PEAR_BT_HANDOFF => {
                let mac = str_or(&body, "mac", "").to_uppercase();
                if !mac.is_empty() {
                    let m2 = mac.clone();
                    let rec = self.update_rec(did, |r| r.bt_mac = m2).unwrap_or(rec);
                    if self.setting("auto_bluetooth_pair", true) && get_bool(&body, "pairNow", false) {
                        let m2 = mac.clone();
                        let (ok, msg) = blocking(move || nb::pair_and_connect_bluetooth(&m2)).await?;
                        self.emit("bluetooth_paired", json!({"device_id": did, "mac": mac, "ok": ok, "msg": msg}));
                    } else if self.setting("bluetooth_proximity_popups", true) {
                        self.emit("bluetooth_proximity", json!({"device_id": did, "name": rec.name, "mac": mac}));
                    }
                }
            }
            PKT_SHARE | PKT_PEAR_AIRDROP_OFFER => {
                if get_bool(&body, "text", false) && self.setting("clipboard_sync", true) {
                    let text = get_str(&body, "text");
                    blocking(move || telemetry::set_system_clipboard(&text)).await?;
                    return Ok(());
                }
                let trusted = rec.trusted_auto || rec.pear_connect;
                self.peardrop.handle_offer_or_share(did, &rec.name, &Value::Object(pkt.clone()), trusted).await;
            }
            PKT_PEAR_AIRDROP_CHUNK => self.peardrop.handle_relay_chunk(did, &body_v).await,
            PKT_PEAR_AIRDROP_RESP => {
                let tid = body.get("transferId").map(py_str).unwrap_or_default();
                if self.peardrop.get(&tid).is_some() && !get_bool(&body, "accepted", false) {
                    if let Some(tr) = self.peardrop.set_status(&tid, "declined") {
                        self.emit("transfer_updated", serde_json::to_value(tr)?);
                    }
                }
            }
            PKT_PEAR_FILESYNC_MANIFEST => {
                let files = body.get("files").filter(|v| truthy(v)).and_then(Value::as_object).cloned().unwrap_or_default();
                self.filesync.handle_remote_manifest(did, &rec.name, &files).await;
            }
            PKT_PEAR_FILESYNC_GET => {
                self.filesync.send_file_entry(did, &get_str(&body, "path")).await;
            }
            PKT_PEAR_FILESYNC_PUT => {
                self.filesync.handle_file_put(did, &body_v).await;
            }
            PKT_PEAR_FILESYNC_DEL => {
                self.filesync.handle_file_delete(did, &get_str(&body, "path")).await;
            }
            PKT_NOTIFICATION => {
                let ev = self
                    .notifications
                    .lock()
                    .map_err(|_| anyhow!("notifications lock"))?
                    .ingest(did, &rec.name, &body_v, false);
                if let Some(ev) = ev {
                    self.popup_notification(did, &rec.name, &ev, &body);
                    self.emit("notification", ev);
                }
            }
            PKT_SMS_MESSAGES | PKT_PEAR_SMS_SYNC => {
                let msgs = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
                let (store, d) = (self.sms.clone(), did.to_string());
                let n = blocking(move || store.ingest_messages(&d, &msgs)).await??;
                if n > 0 {
                    self.emit("sms_updated", json!({"device_id": did, "count": n}));
                }
            }
            PKT_PEAR_CALLLOG => {
                if self.setting("calllog_sync", true) {
                    let calls = body.get("calls").and_then(Value::as_array).cloned().unwrap_or_default();
                    let (store, d) = (self.calllog.clone(), did.to_string());
                    let n = blocking(move || store.ingest(&d, &calls)).await??;
                    if n > 0 {
                        self.emit("calllog_updated", json!({"device_id": did, "count": n}));
                    }
                }
            }
            PKT_TELEPHONY => {
                self.popup_call(did, &rec.name, &body);
                self.emit("telephony", json!({
                    "device_id": did,
                    "device_name": rec.name,
                    "event": pget(&body, "event", json!("")),
                    "phone_number": pget(&body, "phoneNumber", json!("")),
                    "contact_name": pget(&body, "contactName", json!("")),
                }));
            }
            PKT_CLIPBOARD | PKT_CLIPBOARD_CONNECT => {
                if self.setting("clipboard_sync", true) && get_bool(&body, "content", false) {
                    let text = get_str(&body, "content");
                    blocking(move || telemetry::set_system_clipboard(&text)).await?;
                }
            }
            PKT_PING => {
                self.emit("ping", json!({
                    "device_id": did,
                    "device_name": rec.name,
                    "message": pget(&body, "message", json!("Ping!")),
                }));
            }
            _ => {}
        }
        Ok(())
    }

    fn pending_in_remove(&self, did: &str) {
        if let Ok(mut g) = self.pending_pair_in.lock() {
            g.remove(did);
        }
    }

    fn pending_out_remove(&self, did: &str) {
        if let Ok(mut g) = self.pending_pair_out.lock() {
            g.remove(did);
        }
    }

    async fn maybe_auto_pair(&self, rec: &DeviceRecord, transport: &str) {
        if rec.paired || self.pair_limit_reached(&rec.device_id) {
            return;
        }
        let my_hash = self.transports.pear_id_hash().await;
        let same_pear = !rec.pear_id_fp.is_empty() && rec.pear_id_fp == my_hash;
        let want = ((transport == "lan" || transport == "bluetooth") && self.setting("auto_pair_same_network", true) && rec.pear_connect)
            || (same_pear && self.setting("auto_pair_pear_id", true));
        let inserted = want && self.pending_pair_out.lock().map(|mut g| g.insert(rec.device_id.clone())).unwrap_or(false);
        if inserted {
            self.send(&rec.device_id, PKT_PAIR, json!({"pair": true, "autoPair": true})).await;
        }
    }

    fn pair_limit_reached(&self, device_id: &str) -> bool {
        let n = self
            .registry
            .lock()
            .map(|r| r.devices.iter().filter(|(_, d)| d.paired && d.device_id != device_id).count())
            .unwrap_or(0);
        n >= MAX_PAIRED_DEVICES
    }

    async fn refuse_pairing(&self, rec: &DeviceRecord) {
        self.pending_in_remove(&rec.device_id);
        self.pending_out_remove(&rec.device_id);
        self.send(&rec.device_id, PKT_PAIR, json!({"pair": false})).await;
        self.emit("pair_refused", json!({"device_id": rec.device_id, "device_name": rec.name, "msg": PAIR_LIMIT_MSG}));
    }

    async fn mesh_body(&self, rec: &DeviceRecord) -> Value {
        let (mesh, btmac) = blocking(|| (sys::mesh_network_info(), sys::local_bluetooth_mac())).await.unwrap_or_default();
        let relay_url = if rec.relay_url.is_empty() { setting_str(&self.settings, "relay_url") } else { rec.relay_url.clone() };
        json!({
            "meshIps": mesh.get("mesh_ips").cloned().unwrap_or(json!([])),
            "tailscaleDns": mesh.get("tailscale_dns").cloned().unwrap_or(json!("")),
            "wireguardPubkey": mesh.get("wireguard_pubkey").cloned().unwrap_or(json!("")),
            "relayUrl": relay_url,
            "relayRoom": rec.relay_room,
            "relaySecret": rec.relay_secret,
            "btMac": btmac,
        })
    }

    async fn complete_pairing(&self, rec: &DeviceRecord, auto: bool) {
        if !rec.paired && self.pair_limit_reached(&rec.device_id) {
            self.refuse_pairing(rec).await;
            return;
        }
        let did = rec.device_id.clone();
        let marked = self.registry.lock().ok().and_then(|mut r| r.mark_paired(&did, &rec.cert_fingerprint, auto));
        let rec = marked.unwrap_or_else(|| rec.clone());
        self.send(&did, PKT_PAIR, json!({"pair": true})).await;
        let mesh = self.mesh_body(&rec).await;
        self.send(&did, PKT_PEAR_MESH, mesh).await;
        self.transports.sync_relays();
        self.send(&did, PKT_PEAR_HEALTH_REQ, json!({})).await;
        if self.setting("sms_sync", true) {
            self.send(&did, PKT_SMS_REQUEST_CONVERSATIONS, json!({})).await;
        }
        if self.setting("calllog_sync", true) {
            self.request_calllog(&did, false).await;
        }
        if self.setting("filesync_enabled", true) {
            self.filesync.push_manifest(&did).await;
        }
        self.emit("device_paired", self.device_view(&rec));
    }

    // ------------------------------------------------------------ instant hotspot

    fn notify(&self, tag: String, summary: String, body: String, opts: NotifyOptions) {
        let n = self.notifier.clone();
        tokio::spawn(async move { n.show(&tag, &summary, &body, opts).await });
    }

    fn notify_close(&self, tag: String) {
        let n = self.notifier.clone();
        tokio::spawn(async move { n.close(&tag).await });
    }

    fn tether_opts(&self, did: &str, category: &str) -> NotifyOptions {
        NotifyOptions {
            category: category.into(),
            context: json!({"kind": "tether", "device_id": did}),
            ..Default::default()
        }
    }

    async fn on_hotspot_report(self: &Arc<Self>, rec: &DeviceRecord, body: &Map<String, Value>) {
        let did = rec.device_id.clone();
        let mut state = str_or(body, "state", "");
        if state.is_empty() && get_bool(body, "ssid", false) {
            state = "on".into();
        }
        let via = match body.get("via").filter(|v| truthy(v)) {
            Some(v) => py_str(v),
            None => if get_bool(body, "bluetooth", false) { "bluetooth".into() } else { "wifi".into() },
        };
        let mut ssid = str_or(body, "ssid", "");
        let mut psk = str_or(body, "psk", "");
        let security = str_or(body, "security", "wpa-psk");
        let (s2, p2, st2) = (ssid.clone(), psk.clone(), state.clone());
        let rec = self
            .update_rec(&did, |r| {
                if st2 == "on" || st2 == "off" {
                    r.phone_state.insert("hotspot".into(), json!(st2 == "on"));
                }
                if !s2.is_empty() && (s2 != r.hotspot_ssid || (!p2.is_empty() && p2 != r.hotspot_psk)) {
                    r.hotspot_ssid = s2.clone();
                    r.hotspot_psk = p2.clone();
                }
            })
            .unwrap_or_else(|| rec.clone());
        if ssid.is_empty() && !rec.hotspot_ssid.is_empty() {
            ssid = rec.hotspot_ssid.clone();
            psk = rec.hotspot_psk.clone();
        }
        self.emit("hotspot_state", json!({
            "device_id": did, "state": state, "via": via, "ssid": ssid, "error": str_or(body, "error", ""),
        }));
        self.emit("device_updated", self.device_view(&rec));

        let task_live = self.hotspot_tasks.lock().map(|g| g.get(&did).is_some_and(|t| !t.is_finished())).unwrap_or(false);
        let name = rec.name.clone();
        if state == "off" {
            if let Some(t) = self.hotspot_tasks.lock().ok().and_then(|mut g| g.remove(&did)) {
                t.abort();
            }
            self.notify_close(format!("tether:{did}"));
            return;
        }
        if state == "error" {
            self.notify(format!("tether:{did}"), format!("Couldn't turn on {name}'s hotspot"),
                        str_or(body, "error", "Turn on Hotspot on your phone."), self.tether_opts(&did, "network"));
            return;
        }
        if state != "on" || task_live {
            return;
        }
        if via == "bluetooth" {
            if !rec.bt_mac.is_empty() {
                let (me, r) = (self.clone(), rec.clone());
                let h = tokio::spawn(async move { me.join_phone_pan(r).await });
                if let Ok(mut g) = self.hotspot_tasks.lock() {
                    g.insert(did, h);
                }
            }
            return;
        }
        if ssid.is_empty() {
            let _ = blocking(|| nmcli_rescan("")).await;
            self.notify(format!("tether:{did}"), format!("{name}'s hotspot is on"),
                        "Set the hotspot name and password in PearConnect on your phone to join automatically, or pick it in the network menu.".into(),
                        self.tether_opts(&did, "network"));
            return;
        }
        let (me, r) = (self.clone(), rec.clone());
        let h = tokio::spawn(async move { me.join_phone_hotspot(r, ssid, psk, security).await });
        if let Ok(mut g) = self.hotspot_tasks.lock() {
            g.insert(did, h);
        }
    }

    async fn join_phone_hotspot(self: Arc<Self>, rec: DeviceRecord, ssid: String, psk: String, security: String) {
        let did = rec.device_id.clone();
        let (s, p, sec) = (ssid.clone(), psk.clone(), security.clone());
        let _ = blocking(move || nb::provision_wifi_network(&s, &p, &sec, true)).await;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut msg = String::new();
        while Instant::now() < deadline {
            let active = blocking(nb::active_wifi_status).await.ok().and_then(|s| serde_json::to_value(s).ok()).unwrap_or(Value::Null);
            let ok = if active.get("ssid").and_then(Value::as_str) == Some(ssid.as_str()) {
                true
            } else {
                let s = ssid.clone();
                let (ok, m) = blocking(move || {
                    nmcli_rescan(&s);
                    nb::connect_wifi(&s)
                })
                .await
                .unwrap_or((false, String::new()));
                msg = m;
                ok
            };
            if ok {
                self.notify(format!("tether:{did}"), format!("Connected to {}'s hotspot", rec.name),
                            format!("Using your phone's internet over Wi-Fi ({ssid})."), self.tether_opts(&did, "network.connected"));
                self.emit("hotspot_ready", json!({"device_id": did, "via": "wifi", "ssid": ssid}));
                return;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        self.notify(format!("tether:{did}"), format!("Couldn't join {}'s hotspot", rec.name),
                    format!("{ssid} didn't appear. Check the hotspot name and password in PearConnect on your phone."),
                    self.tether_opts(&did, "network"));
        self.emit("hotspot_failed", json!({"device_id": did, "ssid": ssid, "msg": msg}));
    }

    async fn join_phone_pan(self: Arc<Self>, rec: DeviceRecord) {
        let mac = rec.bt_mac.to_uppercase();
        for _ in 0..4 {
            let m = mac.clone();
            let ok = blocking(move || {
                sys::run_cmd("nmcli", &["-w", "15", "device", "connect", &m], Duration::from_secs(25)).map(|r| r.code == 0).unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            if ok {
                self.notify(format!("tether:{}", rec.device_id), format!("Connected through {}", rec.name),
                            "Using your phone's internet.".into(), self.tether_opts(&rec.device_id, "network.connected"));
                self.emit("hotspot_ready", json!({"device_id": rec.device_id, "via": "bluetooth"}));
                return;
            }
            tokio::time::sleep(Duration::from_secs(4)).await;
        }
    }

    // ------------------------------------------------------------ media prefs

    async fn enforce_bt_audio(&self) {
        let allow = self.setting("allow_bt_media_audio", false);
        let macs: Vec<String> = self
            .registry
            .lock()
            .map(|r| r.devices.iter().filter(|(_, d)| d.paired && !d.bt_mac.is_empty() && !allow).map(|(_, d)| d.bt_mac.clone()).collect())
            .unwrap_or_default();
        if !macs.is_empty() {
            nb::block_bt_media_audio(&macs).await;
        }
    }

    async fn bt_audio_guard_loop(self: Arc<Self>) {
        loop {
            self.enforce_bt_audio().await;
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }

    fn always_listed(&self) -> (bool, String) {
        let paired = self.registry.lock().map(|r| r.paired_devices()).unwrap_or_default();
        let defaults = default_media_prefs();
        if paired.is_empty() {
            return (truthy(&defaults["always_listed"]), py_str(&defaults["resolution"]));
        }
        let prefs: Vec<Map<String, Value>> = paired.iter().map(|d| media_prefs(Some(d))).collect();
        let on: Vec<&Map<String, Value>> = prefs.iter().filter(|p| p.get("always_listed").is_some_and(truthy)).collect();
        let first = on.first().copied().or(prefs.first());
        let res = first.map(|p| str_or(p, "resolution", "1280x720")).unwrap_or_else(|| "1280x720".into());
        (!on.is_empty(), res)
    }

    async fn apply_device_listing(&self) {
        let (listed, res) = self.always_listed();
        if listed {
            let mic = self.mic.clone();
            let _ = blocking(move || mic.ensure_virtual_source()).await;
        }
        let cam = self.camera.clone();
        let _ = blocking(move || cam.set_always_listed(listed, Some(&res))).await;
    }

    // ------------------------------------------------------------ popups

    fn popup_notification(&self, did: &str, device_name: &str, ev: &Value, body: &Map<String, Value>) {
        let id = ev.get("id").map(py_str).unwrap_or_default();
        let tag = format!("n:{did}:{id}");
        if ev.get("cancelled").is_some_and(truthy) {
            self.notify_close(tag);
            return;
        }
        if ev.get("silent").is_some_and(truthy) || !self.setting("notifications_sync", true) {
            return;
        }
        let s = |k: &str| ev.get(k).map(py_str).unwrap_or_default();
        let reply_id = ev.get("reply_id").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let mut actions = vec![("default".to_string(), "Open".to_string())];
        if !reply_id.is_empty() {
            actions.push(("inline-reply".into(), "Reply".into()));
        }
        for a in ev.get("actions").and_then(Value::as_array).cloned().unwrap_or_default() {
            let a = py_str(&a);
            actions.push((format!("act:{a}"), a));
        }
        let title = s("title");
        let summary = if title.is_empty() { s("app_name") } else { title };
        let opts = NotifyOptions {
            actions,
            icon_png_b64: str_or(body, "iconPng", ""),
            app_name: Some(format!("{} · {device_name}", s("app_name"))),
            reply_placeholder: "Reply from your desktop…".into(),
            category: if reply_id.is_empty() { String::new() } else { "im.received".into() },
            context: json!({"kind": "notification", "device_id": did, "key": id, "reply_id": reply_id}),
            ..Default::default()
        };
        self.notify(tag, summary, s("text"), opts);
    }

    fn popup_call(&self, did: &str, device_name: &str, body: &Map<String, Value>) {
        let tag = format!("call:{did}");
        let event = str_or(body, "event", "");
        let number = str_or(body, "phoneNumber", "");
        let who = {
            let c = str_or(body, "contactName", "");
            if !c.is_empty() { c } else if !number.is_empty() { number.clone() } else { "Unknown caller".into() }
        };
        let detail = if get_bool(body, "contactName", false) && !number.is_empty() {
            format!("{number} · {device_name}")
        } else {
            device_name.to_string()
        };
        let ctx = json!({"kind": "call", "device_id": did});
        if get_bool(body, "isCancel", false) || event == "talking" {
            self.notify_close(tag);
            return;
        }
        if event == "ringing" {
            let mut actions = vec![("silence".to_string(), "Silence".to_string())];
            if get_bool(body, "canDecline", true) {
                actions.insert(0, ("decline".into(), "Decline".into()));
            }
            let opts = NotifyOptions { actions, urgency: Some(2), timeout_ms: Some(0), category: "call.incoming".into(), context: ctx, ..Default::default() };
            self.notify(tag, format!("Incoming call · {who}"), detail, opts);
        } else if event == "missedCall" {
            let opts = NotifyOptions {
                actions: vec![("default".into(), "Open".into())],
                category: "call.unanswered".into(),
                context: ctx,
                ..Default::default()
            };
            self.notify(format!("missed:{did}:{}", now_ns()), format!("Missed call · {who}"), detail, opts);
        }
    }

    async fn on_popup_event(&self, kind: &str, ctx: &Value, value: &str) {
        let c = |k: &str| ctx.get(k).map(py_str).unwrap_or_default();
        let did = c("device_id");
        if kind == "reply" && ctx.get("reply_id").is_some_and(truthy) {
            self.send(&did, PKT_NOTIFICATION_REPLY, json!({"requestReplyId": ctx["reply_id"], "message": value})).await;
        } else if let Some(action) = value.strip_prefix("act:") {
            self.send(&did, PKT_NOTIFICATION_ACTION, json!({"key": c("key"), "action": action})).await;
        } else if value == "decline" {
            self.send(&did, "pearconnect.telephony.decline", json!({})).await;
        } else if value == "silence" {
            self.send(&did, "kdeconnect.telephony.request_mute", json!({})).await;
        } else if value == "default" {
            let k = c("kind");
            let mut sent = false;
            if k == "notification" && ctx.get("key").is_some_and(truthy) {
                sent = self.send(&did, PKT_PEAR_NOTIFICATION_OPEN, json!({"key": ctx["key"]})).await;
            } else if k == "call" {
                sent = self.send(&did, PKT_PEAR_NOTIFICATION_OPEN, json!({"calls": true})).await;
            }
            if !sent {
                let tab = if k == "notification" || k == "call" { "messages" } else { "overview" };
                open_app(tab);
            }
        }
    }

    pub fn device_view(&self, rec: &DeviceRecord) -> Value {
        let ts = self.transports.active_transports(&rec.device_id);
        let code = if rec.cert_fingerprint.is_empty() {
            String::new()
        } else {
            pairing_verification_code(&self.local_fp, &rec.cert_fingerprint)
        };
        let (status, reason) = self.device_status(rec, !ts.is_empty());
        let mut m = rec.to_dict();
        let pin = self.pending_pair_in.lock().map(|g| g.contains(&rec.device_id)).unwrap_or(false);
        let pout = self.pending_pair_out.lock().map(|g| g.contains(&rec.device_id)).unwrap_or(false);
        let health = self.health.lock().ok().and_then(|g| g.get(&rec.device_id).cloned()).filter(truthy).unwrap_or(json!({}));
        m.insert("online".into(), json!(!ts.is_empty()));
        m.insert("active_transports".into(), json!(ts));
        m.insert("best_transport".into(), json!(ts.first().cloned().unwrap_or_default()));
        m.insert("pending_pair_in".into(), json!(pin));
        m.insert("pending_pair_out".into(), json!(pout));
        m.insert("verification_code".into(), json!(code));
        m.insert("health".into(), health);
        m.insert("hotspot_psk".into(), json!(""));
        m.insert("hotspot_saved".into(), json!(!rec.hotspot_psk.is_empty()));
        m.insert("media_prefs".into(), Value::Object(media_prefs(Some(rec))));
        m.insert("status".into(), json!(status));
        m.insert("offline_reason".into(), json!(reason));
        Value::Object(m)
    }

    // ------------------------------------------------------------ RPC

    pub fn dispatch_rpc(self: &Arc<Self>, method: String, params: Value) -> BoxFuture<Value> {
        let me = self.clone();
        Box::pin(async move {
            let params = obj(params);
            let did = get_str(&params, "device_id");
            let offline = !did.is_empty() && me.get_rec(&did).is_some() && !me.is_online(&did);
            let res = me.dispatch_rpc_impl(&method, &params).await;
            match res {
                Err(e) => {
                    tracing::warn!("RPC {method} failed: {e}");
                    if offline {
                        json!({"ok": false, "error": "Phone is offline"})
                    } else {
                        json!({"ok": false, "error": format!("{method} failed: {e}")})
                    }
                }
                Ok(Value::Object(mut m)) if offline && m.get("ok") == Some(&Value::Bool(false)) => {
                    let err = m.get("error").cloned().unwrap_or(Value::Null);
                    if truthy(&err) && err != json!("Phone is offline") && !m.contains_key("detail") {
                        m.insert("detail".into(), err);
                    }
                    m.insert("error".into(), json!("Phone is offline"));
                    Value::Object(m)
                }
                Ok(v) => v,
            }
        })
    }

    fn require_arc(&self) -> anyhow::Result<Arc<Daemon>> {
        self.arc().ok_or_else(|| anyhow!("daemon stopping"))
    }

    async fn dispatch_rpc_impl(self: &Arc<Self>, method: &str, p: &Map<String, Value>) -> anyhow::Result<Value> {
        let did = pstr(p, "device_id");
        Ok(match method {
            "status" => {
                let (ips, mesh, bt, wifi, v4l2, health) = blocking(|| {
                    (
                        sys::local_ipv4_addresses(),
                        sys::mesh_network_info(),
                        serde_json::to_value(nb::bluetooth_adapter_status()).unwrap_or(Value::Null),
                        serde_json::to_value(nb::active_wifi_status()).unwrap_or(Value::Null),
                        media::v4l2_available(),
                        telemetry::collect_local_health(),
                    )
                })
                .await?;
                let mut usb: Vec<String> = self.usb_forwards.lock().map(|g| g.keys().cloned().collect()).unwrap_or_default();
                usb.sort();
                json!({
                    "service": "PearConnect",
                    "app_id": APP_ID,
                    "device_id": self.device_id,
                    "device_name": self.device_name(),
                    "port": self.transports.port(),
                    "stream_port": self.stream_server.port(),
                    "usb_debugging_devices": usb,
                    "local_ips": ips,
                    "mesh": mesh,
                    "bluetooth": bt,
                    "wifi": wifi,
                    "v4l2_ready": v4l2,
                    "camera": merge(self.camera.status(), self.recorder.status()),
                    "mic": self.mic.status(),
                    "phone_audio": self.phone_audio.status(),
                    "local_health": health,
                })
            }
            "list_devices" => {
                let mut devs = self.registry.lock().map(|r| r.all()).unwrap_or_default();
                devs.sort_by_cached_key(|d| (!self.is_online(&d.device_id), !d.paired, d.name.to_lowercase()));
                Value::Array(devs.iter().map(|d| self.device_view(d)).collect())
            }
            "refresh" => {
                self.transports.broadcast_identity().await;
                for d in self.registry.lock().map(|r| r.paired_devices()).unwrap_or_default() {
                    let port = if d.lan_port > 0 { d.lan_port as u16 } else { DEFAULT_PORT };
                    if !d.lan_ip.is_empty() {
                        self.transports.spawn_connect(d.lan_ip.clone(), port, "lan");
                    }
                    for m in &d.mesh_ips {
                        self.transports.spawn_connect(m.clone(), port, "mesh");
                    }
                }
                json!({"ok": true})
            }
            "connect_ip" => {
                let ip = str_or(p, "ip", "").trim().to_string();
                let port = u16::try_from(int_or(p, "port", DEFAULT_PORT as i64)).unwrap_or(DEFAULT_PORT);
                let kind = match p.get("kind").filter(|v| truthy(v)) {
                    Some(v) => py_str(v),
                    None => if ip.starts_with("100.") { "mesh".into() } else { "lan".into() },
                };
                if ip.is_empty() {
                    return Ok(json!({"ok": false, "error": "Missing IP"}));
                }
                let kind: &'static str = match kind.as_str() {
                    "mesh" => "mesh",
                    "usb" => "usb",
                    "bluetooth" => "bluetooth",
                    _ => "lan",
                };
                // Python awaited the whole session; answer once the link is up (or failed) instead.
                let tm = self.transports.clone();
                let ip2 = ip.clone();
                let task = tokio::spawn(async move { tm.connect_direct(&ip2, port, kind).await });
                let deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    if task.is_finished() {
                        break json!({"ok": task.await.unwrap_or(false)});
                    }
                    let up = self.registry.lock().ok().map(|r| {
                        r.devices.iter().any(|(id, d)| (d.lan_ip == ip || d.mesh_ips.contains(&ip)) && self.transports.active_transports(id).iter().any(|t| t == kind))
                    });
                    if up == Some(true) || Instant::now() > deadline {
                        break json!({"ok": up == Some(true)});
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            "adb_devices" => {
                let d = blocking(sys::adb_devices).await?;
                Value::Array(d.iter().map(AdbDevice::to_value).collect())
            }
            "pair_usb" => self.rpc_pair_usb(p).await?,
            "pair" => {
                let Some(rec) = self.get_rec(&did) else { return Ok(json!({"ok": false, "error": "Unknown device"})) };
                if get_bool(p, "accept", true) {
                    if !rec.paired && self.pair_limit_reached(&did) {
                        self.refuse_pairing(&rec).await;
                        return Ok(json!({"ok": false, "error": PAIR_LIMIT_MSG}));
                    }
                    let was_in = self.pending_pair_in.lock().map(|mut g| g.remove(&did)).unwrap_or(false);
                    if was_in {
                        self.complete_pairing(&rec, false).await;
                    } else {
                        if let Ok(mut g) = self.pending_pair_out.lock() {
                            g.insert(did.clone());
                        }
                        self.send(&did, PKT_PAIR, json!({"pair": true})).await;
                    }
                    return Ok(json!({"ok": true}));
                }
                self.pending_in_remove(&did);
                self.send(&did, PKT_PAIR, json!({"pair": false})).await;
                json!({"ok": true})
            }
            "unpair" => {
                self.send(&did, PKT_PAIR, json!({"pair": false})).await;
                if let Ok(mut r) = self.registry.lock() {
                    r.unpair(&did);
                }
                json!({"ok": true})
            }
            "get_settings" => Value::Object(self.settings_snapshot()),
            "update_settings" => {
                let mut merged = self.settings_snapshot();
                for (k, v) in p {
                    merged.insert(k.clone(), v.clone());
                }
                let saved = blocking(move || save_settings(&merged)).await?;
                let name = str_or(&saved, "device_name", "");
                if let Ok(mut g) = self.settings.write() {
                    *g = saved.clone();
                }
                if let Ok(mut g) = self.device_name.write() {
                    *g = name.clone();
                }
                self.transports.set_device_name(&name);
                self.transports.sync_relays();
                Value::Object(saved)
            }
            "ping_device" => {
                let msg = pget(p, "message", json!("Ping from PearConnect"));
                json!({"ok": self.send(&did, PKT_PING, json!({"message": msg})).await})
            }
            "ring_device" => json!({"ok": self.send(&did, PKT_FINDMYPHONE, json!({})).await}),
            "lock_device" => json!({"ok": self.send(&did, PKT_LOCK, json!({})).await}),
            "send_clipboard" => {
                let text = pget(p, "text", json!(""));
                json!({"ok": self.send(&did, PKT_CLIPBOARD, json!({"content": text})).await})
            }
            "send_file" => {
                let Some(rec) = self.get_rec(&did) else { return Ok(json!({"ok": false, "error": "Unknown device"})) };
                let tr = self.peardrop.send_file(&did, &rec.name, &pstr(p, "path")).await?;
                json!({"ok": true, "transfer": serde_json::to_value(tr)?})
            }
            "list_transfers" => Value::Array(self.peardrop.list_transfers()),
            "accept_transfer" => json!({"ok": self.peardrop.accept_transfer(&pstr(p, "transfer_id")).await}),
            "decline_transfer" => json!({"ok": self.peardrop.decline_transfer(&pstr(p, "transfer_id")).await}),
            "trigger_filesync" => {
                let n = self.filesync.push_manifest(&did).await;
                json!({"ok": true, "files": n})
            }
            "filesync_status" => {
                let enabled = self.settings.read().ok().and_then(|g| g.get("filesync_enabled").cloned()).unwrap_or(json!(true));
                let fs = self.filesync.clone();
                let root = blocking(move || fs.sync_root()).await?;
                json!({
                    "enabled": enabled,
                    "folder": root.to_string_lossy(),
                    "last_sync_at": self.filesync.last_sync_at(),
                    "synced_count": self.filesync.synced_count(),
                })
            }
            "start_camera" => {
                let prefs = media_prefs(self.get_rec(&did).as_ref());
                if !prefs.get("camera").is_none_or(truthy) {
                    return Ok(json!({"ok": false, "active": false, "error": "Camera is turned off for this device in Device Media settings"}));
                }
                let cfg = self.settings_snapshot();
                let lens = py_str(&pget(p, "lens", prefs.get("lens").cloned().unwrap_or(json!("back"))));
                let res_default = prefs.get("resolution").filter(|v| truthy(v)).cloned()
                    .unwrap_or_else(|| cfg.get("camera_resolution").cloned().unwrap_or(json!("1280x720")));
                let mut res = py_str(&pget(p, "resolution", res_default));
                let fps_default = prefs.get("fps").filter(|v| truthy(v)).cloned()
                    .unwrap_or_else(|| cfg.get("camera_fps").cloned().unwrap_or(json!(30)));
                let fps_v = pget(p, "fps", fps_default);
                let mut fps = as_int(&fps_v).ok_or_else(|| anyhow!("invalid literal for int(): {}", py_str(&fps_v)))?;
                if self.transports.best_transport(&did).as_deref() == Some("bluetooth") {
                    res = "640x480".into();
                    fps = fps.min(10);
                }
                let (cam, d, l, r) = (self.camera.clone(), did.clone(), lens.clone(), res.clone());
                let st = blocking(move || cam.start(&d, &l, &r, fps.max(1) as u32)).await?;
                self.send(&did, PKT_PEAR_CAMERA_CTRL, json!({
                    "action": "start", "lens": lens, "resolution": res, "fps": fps,
                    "streamPort": self.stream_server.port(),
                })).await;
                st
            }
            "stop_camera" => {
                let d = if did.is_empty() { self.camera.active_device() } else { did.clone() };
                let (rec, cam) = (self.recorder.clone(), self.camera.clone());
                blocking(move || {
                    rec.stop();
                    cam.stop();
                })
                .await?;
                if !d.is_empty() {
                    self.send(&d, PKT_PEAR_CAMERA_CTRL, json!({"action": "stop"})).await;
                }
                self.camera.status()
            }
            "camera_control" => {
                let d = if did.is_empty() { self.camera.active_device() } else { did.clone() };
                if let Some(v) = p.get("lens") {
                    self.camera.set_lens(&py_str(v));
                }
                if let Some(v) = p.get("torch") {
                    self.camera.set_torch(truthy(v));
                }
                if let Some(v) = p.get("center_stage") {
                    self.camera.set_center_stage(truthy(v));
                }
                if let Some(v) = p.get("paused") {
                    self.camera.set_paused(truthy(v));
                }
                if !d.is_empty() {
                    let mut body = Map::new();
                    body.insert("action".into(), json!("update"));
                    for (k, v) in p {
                        body.insert(k.clone(), v.clone());
                    }
                    self.send(&d, PKT_PEAR_CAMERA_CTRL, Value::Object(body)).await;
                }
                self.camera.status()
            }
            "camera_snapshot" => {
                let raw = self.camera.latest_jpeg();
                if raw.is_empty() || self.camera.active_device().is_empty() {
                    return Ok(json!({"ok": false, "error": "No camera frame yet. Start the camera first."}));
                }
                let out = home().join("Pictures").join("PearConnect");
                let path = out.join(format!("PearConnect-{}.jpg", chrono::Local::now().format("%Y%m%d-%H%M%S")));
                let p2 = path.clone();
                blocking(move || {
                    std::fs::create_dir_all(&out)?;
                    std::fs::write(&p2, raw.as_slice())
                })
                .await??;
                json!({"ok": true, "path": path.to_string_lossy()})
            }
            "camera_record_start" => {
                if self.camera.active_device().is_empty() {
                    return Ok(json!({"ok": false, "error": "Start the camera before recording"}));
                }
                let rec = self.recorder.clone();
                let out = home().join("Videos").join("PearConnect");
                match blocking(move || rec.start(&out)).await? {
                    Err(e) => json!({"ok": false, "error": format!("Could not start recording: {e}")}),
                    Ok(path) => merge(json!({"ok": true, "path": path}), self.recorder.status()),
                }
            }
            "camera_record_stop" => {
                let rec = self.recorder.clone();
                let path = blocking(move || rec.stop()).await?;
                merge(json!({"ok": !path.is_empty(), "path": path}), self.recorder.status())
            }
            "camera_preview_jpeg" => {
                let raw = self.camera.latest_jpeg();
                json!({"jpeg_b64": base64::engine::general_purpose::STANDARD.encode(raw.as_slice())})
            }
            "start_mic" => {
                if !media_prefs(self.get_rec(&did).as_ref()).get("mic").is_none_or(truthy) {
                    return Ok(json!({"ok": false, "active": false, "error": "Microphone is turned off for this device in Device Media settings"}));
                }
                let rate = if self.transports.best_transport(&did).as_deref() == Some("bluetooth") { 16000 } else { 48000 };
                let (mic, d) = (self.mic.clone(), did.clone());
                let st = blocking(move || mic.start(&d, rate, 1)).await?;
                self.send(&did, PKT_PEAR_MIC_CTRL, json!({
                    "action": "start", "sampleRate": rate, "channels": 1, "streamPort": self.stream_server.port(),
                })).await;
                st
            }
            "stop_mic" => {
                let d = if did.is_empty() { self.mic.active_device() } else { did.clone() };
                let mic = self.mic.clone();
                blocking(move || mic.stop()).await?;
                if !d.is_empty() {
                    self.send(&d, PKT_PEAR_MIC_CTRL, json!({"action": "stop"})).await;
                }
                self.mic.status()
            }
            "mic_mute" => {
                self.mic.set_muted(get_bool(p, "muted", false));
                let d = if did.is_empty() { self.mic.active_device() } else { did.clone() };
                if !d.is_empty() {
                    self.send(&d, PKT_PEAR_MIC_CTRL, json!({"action": "mute", "muted": self.mic.muted()})).await;
                }
                self.mic.status()
            }
            "request_health" => {
                self.send(&did, PKT_PEAR_HEALTH_REQ, json!({})).await;
                self.health.lock().ok().and_then(|g| g.get(&did).cloned()).filter(truthy).unwrap_or(json!({}))
            }
            "list_wifi" => serde_json::to_value(blocking(|| nb::list_saved_wifi_profiles(false)).await?)?,
            "sync_wifi" => {
                let nets = serde_json::to_value(blocking(|| nb::list_saved_wifi_profiles(true)).await?)?;
                let count = nets.as_array().map(Vec::len).unwrap_or(0);
                let ok = self.send(&did, PKT_PEAR_WIFI_SYNC, json!({"networks": nets})).await;
                json!({"ok": ok, "count": count})
            }
            "connect_wifi" => {
                let ssid = pstr(p, "ssid");
                let (ok, msg) = blocking(move || nb::connect_wifi(&ssid)).await?;
                json!({"ok": ok, "msg": msg})
            }
            "request_hotspot" => {
                let enable = get_bool(p, "enable", true);
                let ok = self.send(&did, PKT_PEAR_WIFI_HOTSPOT, json!({"action": if enable { "enable" } else { "disable" }})).await;
                if !enable {
                    if let Some(t) = self.hotspot_tasks.lock().ok().and_then(|mut g| g.remove(&did)) {
                        t.abort();
                    }
                }
                json!({"ok": ok})
            }
            "phone_toggle" => {
                let toggle = str_or(p, "toggle", "");
                let action = str_or(p, "action", "");
                let enable = get_bool(p, "enable", true);
                if toggle == "hotspot" {
                    return Ok(self.dispatch_rpc("request_hotspot".into(), json!({"device_id": did, "enable": enable})).await);
                }
                if toggle == "camera_access" || toggle == "mic_access" {
                    let sensor = if toggle == "camera_access" { "camera" } else { "microphone" };
                    let (ok, _err) = blocking(move || sys::adb_set_sensor_privacy(sensor, !enable)).await?;
                    if ok {
                        let t2 = toggle.clone();
                        self.update_rec(&did, |r| {
                            r.phone_state.insert(t2, json!(enable));
                        });
                        self.emit("phone_toggle_result", json!({
                            "device_id": did, "toggle": toggle, "action": "", "ok": true, "error": "", "state": enable,
                        }));
                        return Ok(json!({"ok": true, "via": "adb"}));
                    }
                }
                let body = if PHONE_TOGGLES.contains(&toggle.as_str()) {
                    json!({"toggle": toggle, "enable": enable})
                } else if PHONE_ACTIONS.contains(&action.as_str()) {
                    json!({"action": action})
                } else {
                    return Ok(json!({"ok": false, "error": "Unknown toggle or action"}));
                };
                json!({"ok": self.send(&did, PKT_PEAR_PHONE_TOGGLE, body).await})
            }
            "phone_capabilities" => {
                let rec = self.get_rec(&did);
                json!({
                    "capabilities": rec.as_ref().map(|r| Value::Object(r.phone_caps.clone())).unwrap_or(json!({})),
                    "state": rec.as_ref().map(|r| Value::Object(r.phone_state.clone())).unwrap_or(json!({})),
                })
            }
            "get_media_config" => Value::Object(media_prefs(self.get_rec(&did).as_ref())),
            "set_media_config" => {
                let Some(rec) = self.get_rec(&did) else { return Ok(json!({"ok": false, "error": "Unknown device"})) };
                let mut prefs = media_prefs(Some(&rec));
                for (key, default) in default_media_prefs() {
                    if let Some(val) = p.get(&key) {
                        prefs.insert(key.clone(), coerce_pref(&default, val)?);
                    }
                }
                let p2 = prefs.clone();
                let rec = self.update_rec(&did, |r| r.media_prefs = p2).unwrap_or(rec);
                let ok = self.send(&did, PKT_PEAR_MEDIA_CONFIG, media_config_body(&prefs)).await;
                self.apply_device_listing().await;
                self.enforce_bt_audio().await;
                if p.contains_key("phone_audio") {
                    let m = if truthy(&prefs["phone_audio"]) { "start_phone_audio" } else { "stop_phone_audio" };
                    self.dispatch_rpc(m.into(), json!({"device_id": did})).await;
                }
                self.emit("device_updated", self.device_view(&rec));
                json!({"ok": ok, "prefs": prefs})
            }
            "start_phone_audio" => {
                let mut rate = int_or(p, "rate", 48000);
                let mut channels = int_or(p, "channels", 2);
                if self.transports.best_transport(&did).as_deref() == Some("bluetooth") {
                    rate = 16000;
                    channels = 1;
                }
                let (pa, d) = (self.phone_audio.clone(), did.clone());
                let st = blocking(move || pa.start(&d, rate.max(1) as u32, channels.max(1) as u32)).await?;
                let ok = self.send(&did, PKT_PEAR_PHONE_AUDIO_CTRL, json!({
                    "action": "start", "rate": rate, "channels": channels, "streamPort": self.stream_server.port(),
                })).await;
                merge(st, json!({"ok": ok}))
            }
            "stop_phone_audio" => {
                let d = if did.is_empty() { self.phone_audio.active_device() } else { did.clone() };
                let pa = self.phone_audio.clone();
                blocking(move || pa.stop()).await?;
                let ok = if d.is_empty() { false } else { self.send(&d, PKT_PEAR_PHONE_AUDIO_CTRL, json!({"action": "stop"})).await };
                merge(self.phone_audio.status(), json!({"ok": ok}))
            }
            "bluetooth_devices" => serde_json::to_value(blocking(nb::list_bluetooth_devices).await?)?,
            "bluetooth_pair" => {
                let mut target = pstr(p, "mac");
                if target.is_empty() && !did.is_empty() {
                    target = self.get_rec(&did).map(|r| r.bt_mac).unwrap_or_default();
                }
                if target.is_empty() {
                    return Ok(json!({"ok": false, "msg": "No Bluetooth address known for this device"}));
                }
                let t2 = target.clone();
                let (ok, msg) = blocking(move || nb::pair_and_connect_bluetooth(&t2)).await?;
                if ok && !did.is_empty() {
                    let mac = target.trim().to_uppercase();
                    self.update_rec(&did, |r| r.bt_mac = mac);
                }
                json!({"ok": ok, "msg": msg})
            }
            "list_notifications" => {
                Value::Array(self.notifications.lock().map(|n| n.list_for_device(&did)).unwrap_or_default())
            }
            "reply_notification" => {
                let ok = self.send(&did, PKT_NOTIFICATION_REPLY, json!({
                    "requestReplyId": pget(p, "reply_id", json!("")),
                    "message": pget(p, "message", json!("")),
                })).await;
                json!({"ok": ok})
            }
            "notification_action" => {
                let ok = self.send(&did, PKT_NOTIFICATION_ACTION, json!({
                    "key": pget(p, "key", json!("")), "action": pget(p, "action", json!("")),
                })).await;
                json!({"ok": ok})
            }
            "dismiss_notification" => {
                let nid = pstr(p, "notif_id");
                if let Ok(mut n) = self.notifications.lock() {
                    n.dismiss(&did, &nid);
                }
                json!({"ok": self.send(&did, PKT_PEAR_NOTIF_DISMISS, json!({"id": pget(p, "notif_id", json!(""))})).await})
            }
            "list_conversations" => {
                let (s, d) = (self.sms.clone(), did.clone());
                Value::Array(blocking(move || s.list_conversations(&d)).await??)
            }
            "get_thread" => {
                let tid = pstr(p, "thread_id");
                let key = format!("{did}|{tid}");
                let now = now_secs();
                let due = !tid.is_empty()
                    && self.thread_requested.lock().map(|mut g| {
                        let last = g.get(&key).copied().unwrap_or(0.0);
                        if now - last > 60.0 {
                            g.insert(key.clone(), now);
                            true
                        } else {
                            false
                        }
                    }).unwrap_or(false);
                if due {
                    self.send(&did, PKT_SMS_REQUEST_CONVERSATION, json!({
                        "threadID": pget(p, "thread_id", json!("")), "numberToRequest": 300,
                    })).await;
                }
                let (s, d) = (self.sms.clone(), did.clone());
                Value::Array(blocking(move || s.get_thread(&d, &tid, 500)).await??)
            }
            "call_log" => {
                let limit = p.get("limit").and_then(as_int).unwrap_or(500);
                let query = pstr(p, "query");
                let (s, d) = (self.calllog.clone(), did.clone());
                Value::Array(blocking(move || s.list(&d, limit, &query)).await??)
            }
            "sync_calllog" => json!({"ok": self.request_calllog(&did, get_bool(p, "full", false)).await}),
            "sync_sms" => json!({"ok": self.send(&did, PKT_SMS_REQUEST_CONVERSATIONS, json!({})).await}),
            "send_sms" => {
                let addr = pget(p, "address", json!(""));
                let text = pget(p, "body", json!(""));
                let ok = self.send(&did, PKT_SMS_REQUEST, json!({
                    "sendSms": true, "phoneNumber": addr, "messageBody": text, "addresses": [{"address": addr}],
                })).await;
                if ok {
                    let thread = p.get("thread_id").filter(|v| truthy(v)).cloned().unwrap_or_else(|| addr.clone());
                    let msg = json!({
                        "_id": format!("pending:{}", now_ns()),
                        "thread_id": thread, "address": addr, "body": text,
                        "date": now_ms(), "type": 2, "read": 1,
                    });
                    let (s, d) = (self.sms.clone(), did.clone());
                    blocking(move || s.ingest_messages(&d, &[msg])).await??;
                    self.emit("sms_updated", json!({"device_id": did, "count": 1}));
                }
                json!({"ok": ok})
            }
            _ => json!({"ok": false, "error": format!("Unknown method: {method}")}),
        })
    }

    async fn rpc_pair_usb(self: &Arc<Self>, p: &Map<String, Value>) -> anyhow::Result<Value> {
        let mut serial = str_or(p, "serial", "").trim().to_string();
        let devices = blocking(sys::adb_devices).await?;
        let dev_json: Vec<Value> = devices.iter().map(AdbDevice::to_value).collect();
        let authorized: Vec<&AdbDevice> = devices.iter().filter(|d| d.state == "device").collect();
        if serial.is_empty() && authorized.len() == 1 {
            serial = authorized[0].serial.clone();
        }
        if serial.is_empty() {
            return Ok(json!({"ok": false, "error": "Select an authorized USB debugging device", "devices": dev_json}));
        }
        let prev_port = self.usb_forwards.lock().ok().and_then(|g| g.get(&serial).copied());
        if let Some(pp) = prev_port {
            if self.usb_task_live(&serial) {
                return Ok(json!({"ok": true, "serial": serial, "local_port": pp,
                    "message": "USB pairing is already waiting for the PearConnect phone listener."}));
            }
            if let Ok(mut g) = self.usb_forwards.lock() {
                g.remove(&serial);
            }
            let s = serial.clone();
            blocking(move || sys::adb_remove_phone_tunnels(&s, pp)).await?;
        }
        let s = serial.clone();
        let (port, error) = blocking(move || sys::adb_forward_phone(&s)).await?;
        let Some(port) = port else {
            return Ok(json!({"ok": false, "error": error, "devices": dev_json}));
        };
        if let Ok(mut g) = self.usb_forwards.lock() {
            g.insert(serial.clone(), port);
        }
        let gen = self.usb_gen.fetch_add(1, Ordering::SeqCst);
        let me = self.require_arc()?;
        if let Ok(mut g) = self.usb_tasks.lock() {
            let s = serial.clone();
            let handle = tokio::spawn(async move { me.usb_connect_retry_loop(s, port, gen).await });
            g.insert(serial.clone(), UsbTask { gen, handle });
        }
        Ok(json!({"ok": true, "serial": serial, "local_port": port,
            "message": "USB tunnel started. Keep PearConnect open and tap Start LAN pairing; PearConnect will retry until the phone is ready."}))
    }
}

pub fn media_prefs(rec: Option<&DeviceRecord>) -> Map<String, Value> {
    let mut prefs = default_media_prefs();
    if let Some(r) = rec {
        for (k, v) in &r.media_prefs {
            if prefs.contains_key(k) {
                prefs.insert(k.clone(), v.clone());
            }
        }
    }
    prefs
}

pub fn media_config_body(prefs: &Map<String, Value>) -> Value {
    let g = |k: &str| prefs.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "camera": truthy(&g("camera")),
        "lens": py_str(&g("lens")),
        "resolution": py_str(&g("resolution")),
        "fps": as_int(&g("fps")).unwrap_or(30),
        "mic": truthy(&g("mic")),
        "phone_audio": truthy(&g("phone_audio")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_prefs_merge_and_coerce() {
        let mut r = DeviceRecord::new("x", "X");
        r.media_prefs.insert("fps".into(), json!(15));
        r.media_prefs.insert("bogus".into(), json!(1));
        let p = media_prefs(Some(&r));
        assert_eq!(p["fps"], 15);
        assert!(!p.contains_key("bogus"));
        assert_eq!(coerce_pref(&json!(30), &json!("24")).unwrap(), json!(24));
        assert_eq!(coerce_pref(&json!(true), &json!(0)).unwrap(), json!(false));
        assert_eq!(coerce_pref(&json!("back"), &json!(5)).unwrap(), json!("5"));
        assert!(coerce_pref(&json!(30), &json!("abc")).is_err());
        let b = media_config_body(&p);
        assert_eq!(b["fps"], 15);
        assert_eq!(b.as_object().unwrap().len(), 6);
    }
}
