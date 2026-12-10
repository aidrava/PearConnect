# pearconnect-features — public API (contract for pearconnect-core)

Crate `pearconnect-features` (rust/crates/features). Ports pearconnect/{telemetry,filesync,media_continuity,network_bluetooth,desktop_notify}.py.
`core` depends on this crate; this crate never depends on core.

Conventions
- JSON shapes are `serde_json::Value` (crate built with `preserve_order`) or `#[derive(Serialize)]` structs whose field names equal the Python dict keys — `serde_json::to_value(x)` gives the exact RPC/event payload.
- **Blocking** = does file/SQLite/subprocess work synchronously: call from `tokio::task::spawn_blocking` (Python used `asyncio.to_thread` or ran it inline). Everything `async` is safe on tokio workers.
- Callbacks are `Arc<dyn Fn(..) + Send + Sync>`; they may run on a worker thread (Python `_emit_threadsafe`), so they must only enqueue/broadcast.
- No method panics on bad input; errors are `anyhow::Result` / `bool` / `Option` exactly where Python returned/raised.

## crate root
```rust
pub mod paths;   // data_dir() = $HOME/.local/share/pearconnect, cache_dir() = $HOME/.cache/pearconnect
pub mod packet;  // build_packet() identical to protocol.build_packet + the packet-type consts used here
pub mod proc;    // which(), run(&[&str], Duration) -> RunOutput{code,stdout,stderr,failed,error}, terminate(Child, Duration)
pub mod pyval;   // Python truthiness / int() / str() helpers over serde_json::Value
pub mod telemetry; pub mod filesync; pub mod media_continuity; pub mod network_bluetooth; pub mod desktop_notify;

// shared host hooks (daemon implements)
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub trait PacketSink: Send + Sync {               // = transports.send_packet
    fn send_packet(&self, device_id: &str, pkt: Value) -> BoxFuture<'static, bool>;
}
pub type SettingsFn = Arc<dyn Fn() -> Value + Send + Sync>;   // snapshot of settings.json dict
```
`packet::build_packet(pkt_type: &str, body: Value, payload_size: Option<u64>, payload_info: Option<Value>) -> Value`
consts: `PKT_SHARE, PKT_PEAR_AIRDROP_OFFER, PKT_PEAR_AIRDROP_RESP, PKT_PEAR_AIRDROP_CHUNK ("pearconnect.airdrop.chunk"), PKT_PEAR_FILESYNC_{MANIFEST,GET,PUT,DEL}`, `TRANSFER_PORT_RANGE = (1739, 1764)`, `STREAM_PORT = 1765`.

## telemetry  (telemetry.py)
```rust
pub fn messages_db() -> PathBuf; pub fn calllog_db() -> PathBuf;  pub fn call_kind(call_type: i64) -> &'static str;
pub fn collect_local_health() -> Value;                                   // blocking (reads /proc,/sys, statvfs)
pub fn normalize_health_payload(device_id: &str, pkt_type: &str, body: &Value, prev: Option<&Value>) -> Value;
pub fn set_system_clipboard(text: &str);                                  // blocking (wl-copy, 2 s timeout); GDK fallback dropped

pub struct NotificationStore { .. }                                      // in-memory, not Sync: wrap in Mutex
impl NotificationStore {
    pub fn new(max_items: usize) -> Self;                                 // Python default 100 → NotificationStore::default()
    pub fn ingest(&mut self, device_id: &str, device_name: &str, body: &Value, show_desktop_popup: bool) -> Option<Value>;
        // None = no id; {"id","cancelled":true,"device_id"} on isCancel; else the entry dict.
        // show_desktop_popup && !silent → fire-and-forget org.freedesktop.Notifications.Notify (needs a tokio runtime)
    pub fn dismiss(&mut self, device_id: &str, notif_id: &str);
    pub fn list_for_device(&self, device_id: &str) -> Vec<Value>;
}

#[derive(Clone)] pub struct SmsStore { .. }                               // all methods blocking (SQLite)
impl SmsStore {
    pub fn open_default() -> anyhow::Result<Self>;                        // ~/.local/share/pearconnect/messages.db
    pub fn open(db_path: PathBuf) -> anyhow::Result<Self>;                // creates table/index (same schema)
    pub fn ingest_messages(&self, device_id: &str, messages: &[Value]) -> anyhow::Result<usize>;
    pub fn list_conversations(&self, device_id: &str) -> anyhow::Result<Vec<Value>>;
    pub fn get_thread(&self, device_id: &str, thread_id: &str, limit: i64) -> anyhow::Result<Vec<Value>>; // Python default 200
}
pub const CALL_TYPES: &[(i64, &str)];
#[derive(Clone)] pub struct CallLogStore { .. }                           // blocking (SQLite), append-only
impl CallLogStore {
    pub fn open_default() -> anyhow::Result<Self>;                        // ~/.local/share/pearconnect/calllog.db
    pub fn open(db_path: PathBuf) -> anyhow::Result<Self>;
    pub fn ingest(&self, device_id: &str, calls: &[Value]) -> anyhow::Result<usize>;   // rows newly added
    pub fn latest(&self, device_id: &str) -> anyhow::Result<i64>;
    pub fn list(&self, device_id: &str, limit: i64, query: &str) -> anyhow::Result<Vec<Value>>; // rows + "kind"
}
```
Difference: SmsStore fallback msg_id `"{tid}:{date}:{hash}"` uses a stable FNV hash instead of Python's per-process `hash()`.

## filesync  (filesync.py)
```rust
pub const CHUNK_SIZE: usize = 65536;
pub fn sync_state_file() -> PathBuf;  pub fn splitext(name: &str) -> (String, String);
pub fn safe_filename(name: &str) -> String;
pub fn unique_dest_path(folder: &Path, filename: &str) -> PathBuf;        // blocking (mkdir/exists)
pub fn sha256_file(path: &Path) -> std::io::Result<String>;               // blocking
pub fn safe_rel_path(sync_root: &Path, rel: &str) -> Option<PathBuf>;

#[derive(Clone, Serialize)] pub struct TransferRecord {                   // to_dict() == serde_json::to_value
    pub transfer_id, device_id, device_name, filename: String, pub size: u64, pub direction: String,
    pub status: String, pub transferred: u64, pub sha256, mime, save_path, error: String, pub created_at: f64 }

pub type PeerIpFn = Arc<dyn Fn(&str) -> String + Send + Sync>;            // transports.get_peer_ip
pub type BestTransportFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>; // transports.best_transport
pub type TransferUpdateFn = Arc<dyn Fn(&TransferRecord) + Send + Sync>;   // → broadcast "transfer_updated", rec.to_dict()

pub struct PearDropManager { .. }   // construct → Arc<PearDropManager>
impl PearDropManager {
    pub fn new(sink: Arc<dyn PacketSink>, peer_ip: PeerIpFn, best_transport: BestTransportFn,
               settings: SettingsFn, on_update: Option<TransferUpdateFn>) -> Arc<Self>;
    pub fn list_transfers(&self) -> Vec<Value>;                          // newest 50
    pub fn get(&self, transfer_id: &str) -> Option<TransferRecord>;      // replaces `tid in peardrop.transfers`
    pub fn set_status(&self, transfer_id: &str, status: &str) -> Option<TransferRecord>; // daemon's "declined" on airdrop.response
    pub async fn send_file(self: &Arc<Self>, device_id: &str, device_name: &str, file_path: &str) -> anyhow::Result<TransferRecord>;
    pub async fn handle_offer_or_share(self: &Arc<Self>, device_id: &str, device_name: &str, pkt: &Value, trusted_auto: bool) -> Option<TransferRecord>;
    pub async fn accept_transfer(self: &Arc<Self>, transfer_id: &str) -> bool;
    pub async fn decline_transfer(&self, transfer_id: &str) -> bool;
    pub async fn handle_relay_chunk(&self, device_id: &str, body: &Value);   // await in packet order
    pub fn shutdown(&self);                                               // closes payload listeners (Python never did)
}

pub type SyncEventFn = Arc<dyn Fn(Value) + Send + Sync>;                 // {"device_id","diff","ts"}
pub struct FolderSyncManager { .. }  // → Arc
impl FolderSyncManager {
    pub fn new(sink: Arc<dyn PacketSink>, settings: SettingsFn, on_sync_event: Option<SyncEventFn>) -> Arc<Self>;
                                       // state file ~/.local/share/pearconnect/filesync_state.json
    pub fn with_state_file(sink, settings, on_sync_event, state_file: PathBuf) -> Arc<Self>;
    pub fn sync_root(&self) -> PathBuf;                                    // blocking-light (mkdir)
    pub fn last_sync_at(&self) -> f64;  pub fn synced_count(&self) -> usize;
    pub fn build_manifest(&self) -> Map<String, Value>;                    // blocking
    pub fn compute_diff(&self, device_id: &str, remote: &Map<String,Value>, local: &Map<String,Value>) -> SyncDiff;
    pub async fn push_manifest(self: &Arc<Self>, device_id: &str) -> usize;
    pub async fn handle_remote_manifest(self: &Arc<Self>, device_id: &str, device_name: &str, remote: &Map<String, Value>);
    pub async fn send_file_entry(&self, device_id: &str, rel: &str) -> bool;
    pub async fn handle_file_put(&self, device_id: &str, body: &Value) -> bool;
    pub async fn handle_file_delete(&self, device_id: &str, rel: &str) -> bool;
}
#[derive(Serialize, Default)] pub struct SyncDiff { pub pull, push, conflict, delete_local: Vec<String> }
```

## media_continuity  (media_continuity.py) — same gst-launch / pactl / pacat argv
```rust
pub const FRAME_VIDEO_JPEG: u8 = 1, FRAME_VIDEO_H264 = 2, FRAME_AUDIO_PCM = 3, FRAME_AUDIO_OPUS = 4, FRAME_PHONE_AUDIO_PCM = 5;
pub fn find_v4l2_device() -> Option<String>;  pub fn v4l2_available() -> bool;
pub fn v4l2_module_installed() -> bool;       pub fn enable_v4l2_commands() -> Vec<String>;   // blocking
pub fn compute_pcm_rms(pcm: &[u8]) -> f64;
pub fn render_placeholder_jpeg(w: u32, h: u32, text: &str) -> Vec<u8>;                     // blocking
pub const PLACEHOLDER_TEXT, PLACEHOLDER_FPS, STALE_AFTER, MODPROBE_CONF, MODULES_LOAD_CONF; pub use STREAM_PORT;

pub type PreviewFn = Arc<dyn Fn(&str, &[u8]) + Send + Sync>;   // (device_id, jpeg) — daemon _on_camera_preview
pub type LevelFn   = Arc<dyn Fn(&str, f64) + Send + Sync>;     // (device_id, level) — daemon _on_mic_level

pub struct VirtualCameraBridge { .. }   // Arc; all methods &self (internal Mutex)
impl VirtualCameraBridge {
    pub fn new(on_preview: Option<PreviewFn>) -> Arc<Self>;
    pub fn set_always_listed(self: &Arc<Self>, enabled: bool, resolution: Option<&str>); // blocking (may stop gst)
    pub fn start(&self, device_id: &str, lens: &str, resolution: &str, fps: u32) -> Value;  // status()
    pub fn feed_frame(&self, device_id: &str, codec: &str, payload: &[u8]);               // blocking (pipe write)
    pub fn stop(&self);  pub fn shutdown(&self);                                         // blocking (≤2 s gst wait)
    pub fn status(&self) -> Value;
    // attribute access the daemon did directly:
    pub fn active_device(&self) -> String;  pub fn set_active_device(&self, id: &str);
    pub fn set_lens(&self, lens: &str); pub fn set_torch(&self, on: bool);
    pub fn set_center_stage(&self, on: bool); pub fn set_paused(&self, on: bool);
    pub fn frames_received(&self) -> u64;  pub fn latest_jpeg(&self) -> Arc<Vec<u8>>;   // empty = none
}
pub struct CameraRecorder { .. }   // Default
impl CameraRecorder { pub fn new() -> Self; pub fn active(&self) -> bool;
    pub fn start(&self, out_dir: &Path) -> anyhow::Result<String>;   // blocking
    pub fn feed(&self, jpeg: &[u8]); pub fn stop(&self) -> String;   // stop blocking ≤8 s
    pub fn status(&self) -> Value; }
pub struct VirtualMicBridge { .. }      // Arc
impl VirtualMicBridge {
    pub const SINK_NAME = "pearconnect_mic_sink"; SOURCE_NAME = "pearconnect_mic_source";
    pub fn new(on_level: Option<LevelFn>) -> Arc<Self>;
    pub fn ensure_virtual_source(&self) -> bool;  pub fn remove_virtual_source(&self);    // blocking
    pub fn start(&self, device_id: &str, rate: u32, channels: u32) -> Value;            // blocking; Python defaults 48000, 1
    pub fn feed_pcm(&self, device_id: &str, pcm: &[u8]);  pub fn stop(&self);  pub fn status(&self) -> Value;
    pub fn active_device(&self) -> String; pub fn set_active_device(&self, id: &str);
    pub fn muted(&self) -> bool; pub fn set_muted(&self, m: bool); pub fn packets_received(&self) -> u64;
}
pub struct PhoneAudioPlayer { .. }      // Arc
impl PhoneAudioPlayer { pub fn new() -> Arc<Self>;
    pub fn start(&self, device_id: &str, rate: u32, channels: u32) -> Value;  // defaults 48000, 2
    pub fn feed_pcm(&self, device_id: &str, pcm: &[u8]); pub fn stop(&self); pub fn status(&self) -> Value;
    pub fn active_device(&self) -> String; }

// TLS is the daemon's (openssl): it hands in an acceptor. Stream must be the TLS stream.
pub trait MediaStream: AsyncRead + Unpin + Send {}  impl<T: AsyncRead + Unpin + Send> MediaStream for T {}
pub type TlsAcceptFn = Arc<dyn Fn(TcpStream) -> BoxFuture<'static, std::io::Result<Box<dyn MediaStream>>> + Send + Sync>;
pub type AuthorizeFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;   // (device_id, peer_ip) = _authorize_media_stream
pub struct StreamReceiverServer { .. }  // Arc
impl StreamReceiverServer {
    pub fn new(camera: Arc<VirtualCameraBridge>, mic: Arc<VirtualMicBridge>, phone_audio: Option<Arc<PhoneAudioPlayer>>,
               tls_accept: TlsAcceptFn, authorize: AuthorizeFn, port: u16) -> Arc<Self>;
    pub async fn start(self: &Arc<Self>) -> std::io::Result<u16>;   // binds 0.0.0.0:port, 10 s handshake timeout
    pub async fn stop(&self);
    pub fn port(&self) -> u16;  pub fn dropped_frames(&self) -> u64;
    pub fn queue_frame(&self, kind: u8, device_id: &str, payload: Vec<u8>);   // non-blocking
}
pub fn handle_packet_media(camera: &VirtualCameraBridge, mic: &VirtualMicBridge, device_id: &str,
                           pkt_type: &str, body: &Value, server: Option<&StreamReceiverServer>);
                           // server = Python's enqueue_frame=stream_server.queue_frame; None → feed directly (blocking)
```

## network_bluetooth  (network_bluetooth.py) — all blocking unless async
```rust
pub fn run_cmd(cmd: &[&str], timeout_s: u64) -> (i32, String, String);   // = _run
pub fn list_saved_wifi_profiles(include_secrets: bool) -> Vec<WifiProfile>;  // {ssid,name,security,autoconnect[,psk]}
pub fn active_wifi_status() -> WifiStatus;                                   // {connected,ssid,signal[,security]}
pub fn provision_wifi_network(ssid: &str, psk: &str, security: &str, autoconnect: bool) -> (bool, String);
pub fn connect_wifi(ssid: &str) -> (bool, String);
pub const SPP_UUID, PEARCONNECT_BT_UUID, A2DP_SOURCE_UUID, A2DP_SINK_UUID: &str;
pub fn sdp_rfcomm_channel(mac: &str, service_uuid: &str, timeout: Duration) -> Option<u8>;  // raw L2CAP SDP (Python default 6 s)
pub enum SdpValue; pub fn sdp_element(buf, i) -> Option<(SdpValue, usize)>; pub fn rfcomm_channel_from_records(&SdpValue) -> Option<u8>;
pub fn discover_spp_channel(mac: &str, service_uuid: &str) -> Option<u8>;    // + sdptool fallback
pub fn bonded_bluetooth_macs(phones_only: bool) -> Vec<String>;
pub fn connect_rfcomm(mac: &str, channel: u8, timeout: Duration) -> std::io::Result<OwnedFd>; // = create_rfcomm_socket+connect_rfcomm_socket; fd non-blocking
pub struct RfcommStream;  impl RfcommStream { pub fn from_fd(fd: OwnedFd) -> io::Result<Self>;
    pub async fn connect(mac: &str, channel: u8, timeout: Duration) -> io::Result<Self>; } // AsyncRead + AsyncWrite (tokio AsyncFd); Python timeout 10 s
pub fn bluetooth_adapter_status() -> BtAdapterStatus;   // {available,powered,mac,name[,discoverable]}
pub fn list_bluetooth_devices() -> Vec<BtDevice>;       // {mac,name,paired,trusted,connected,rssi|null}
pub fn pair_and_connect_bluetooth(mac: &str) -> (bool, String);
pub async fn block_bt_media_audio(macs: &[String]) -> Vec<String>;          // zbus system bus (async!)
pub type ProximityFn = Arc<dyn Fn(BtDevice) + Send + Sync>;
pub struct ProximityMonitor;  impl ProximityMonitor {
    pub fn new(on_proximity: ProximityFn) -> Self;
    pub fn start(&self);  /* needs tokio runtime */  pub async fn stop(&self); }
```

## desktop_notify  (desktop_notify.py) — zbus session bus
```rust
pub type PopupEventFn = Arc<dyn Fn(String /*kind: "action"|"reply"*/, Value /*ctx*/, String /*value*/) + Send + Sync>;
pub struct DesktopNotifier { .. }   // Arc
impl DesktopNotifier {
    pub fn new(on_event: PopupEventFn) -> Arc<Self>;
    pub async fn start(self: &Arc<Self>);                 // connects, subscribes ActionInvoked/NotificationReplied/NotificationClosed, GetCapabilities
    pub fn supports_inline_reply(&self) -> bool;
    pub async fn show(&self, tag: &str, summary: &str, body: &str, opts: NotifyOptions);
    pub async fn close(&self, tag: &str);
    pub async fn close_prefix(&self, prefix: &str);
}
pub fn icon_file(png_b64: &str) -> String;  pub fn markup_escape(s: &str) -> String;  pub fn icon_dir() -> PathBuf;
#[derive(Default)] pub struct NotifyOptions { pub actions: Vec<(String,String)>, pub icon_png_b64: String,
    pub app_name: Option<String> /*"PearConnect"*/, pub urgency: Option<u8> /*1*/, pub timeout_ms: Option<i32> /*-1*/,
    pub reply_placeholder: String, pub category: String, pub context: Value /*Null → {}*/ }
```
on_event is called from the notifier's signal task; spawn async work from it (Python `_dispatch`).
