//! Port of pearconnect/protocol.py: packet constants, capabilities, settings, device id,
//! TLS identity, verification code, packet codec and the trusted device registry.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const APP_NAME: &str = "PearConnect";
pub const APP_ID: &str = "xyz.pearos.PearConnect";
pub const DBUS_NAME: &str = "xyz.pearos.PearConnect.Daemon";
pub const DBUS_PATH: &str = "/xyz/pearos/PearConnect";
pub const DBUS_IFACE: &str = "xyz.pearos.PearConnect";
pub const PROTOCOL_VERSION: i64 = 8;
pub const DEFAULT_PORT: u16 = 1716;
pub const STREAM_PORT: u16 = 1765;
pub const MDNS_PEAR_TYPE: &str = "_pearconnect._tcp";
pub const MDNS_KDE_TYPE: &str = "_kdeconnect._tcp";

pub const PKT_IDENTITY: &str = "kdeconnect.identity";
pub const PKT_PAIR: &str = "kdeconnect.pair";
pub const PKT_PING: &str = "kdeconnect.ping";
pub const PKT_BATTERY: &str = "kdeconnect.battery";
pub const PKT_CONNECTIVITY: &str = "kdeconnect.connectivity_report";
pub const PKT_SHARE: &str = "kdeconnect.share.request";
pub const PKT_CLIPBOARD: &str = "kdeconnect.clipboard";
pub const PKT_CLIPBOARD_CONNECT: &str = "kdeconnect.clipboard.connect";
pub const PKT_NOTIFICATION: &str = "kdeconnect.notification";
pub const PKT_NOTIFICATION_REPLY: &str = "kdeconnect.notification.reply";
pub const PKT_PEAR_NOTIFICATION_OPEN: &str = "pearconnect.notification.open";
pub const PKT_NOTIFICATION_ACTION: &str = "kdeconnect.notification.action";
pub const PKT_FINDMYPHONE: &str = "kdeconnect.findmyphone.request";
pub const PKT_MPRIS: &str = "kdeconnect.mpris";
pub const PKT_MPRIS_REQUEST: &str = "kdeconnect.mpris.request";
pub const PKT_SMS_MESSAGES: &str = "kdeconnect.sms.messages";
pub const PKT_SMS_REQUEST: &str = "kdeconnect.sms.request";
pub const PKT_SMS_REQUEST_CONVERSATIONS: &str = "kdeconnect.sms.request_conversations";
pub const PKT_SMS_REQUEST_CONVERSATION: &str = "kdeconnect.sms.request_conversation";
pub const PKT_TELEPHONY: &str = "kdeconnect.telephony";
pub const PKT_RUNCOMMAND: &str = "kdeconnect.runcommand";
pub const PKT_RUNCOMMAND_REQUEST: &str = "kdeconnect.runcommand.request";
pub const PKT_MOUSEPAD: &str = "kdeconnect.mousepad.request";
pub const PKT_LOCK: &str = "kdeconnect.lock.request";

pub const PKT_PEAR_IDENTITY: &str = "pearconnect.identity";
pub const PKT_PEAR_MESH: &str = "pearconnect.network.mesh";
pub const PKT_PEAR_HEALTH: &str = "pearconnect.health";
pub const PKT_PEAR_HEALTH_REQ: &str = "pearconnect.health.request";
pub const PKT_PEAR_CAMERA_CTRL: &str = "pearconnect.camera.control";
pub const PKT_PEAR_CAMERA_FRAME: &str = "pearconnect.camera.frame";
pub const PKT_PEAR_MIC_CTRL: &str = "pearconnect.mic.control";
pub const PKT_PEAR_MIC_AUDIO: &str = "pearconnect.mic.audio";
pub const PKT_PEAR_WIFI_SYNC: &str = "pearconnect.wifi.sync";
pub const PKT_PEAR_WIFI_HOTSPOT: &str = "pearconnect.wifi.hotspot";
pub const PKT_PEAR_BT_HANDOFF: &str = "pearconnect.bluetooth.handoff";
pub const PKT_PEAR_AIRDROP_OFFER: &str = "pearconnect.airdrop.offer";
pub const PKT_PEAR_AIRDROP_RESP: &str = "pearconnect.airdrop.response";
pub const PKT_PEAR_AIRDROP_CHUNK: &str = "pearconnect.airdrop.chunk";
pub const PKT_PEAR_FILESYNC_MANIFEST: &str = "pearconnect.filesync.manifest";
pub const PKT_PEAR_FILESYNC_GET: &str = "pearconnect.filesync.get";
pub const PKT_PEAR_FILESYNC_PUT: &str = "pearconnect.filesync.put";
pub const PKT_PEAR_FILESYNC_DEL: &str = "pearconnect.filesync.delete";
pub const PKT_PEAR_SMS_SYNC: &str = "pearconnect.sms.sync";
pub const PKT_PEAR_CALLLOG: &str = "pearconnect.calllog";
pub const PKT_PEAR_CALLLOG_REQ: &str = "pearconnect.calllog.request";
pub const PKT_PEAR_NOTIF_DISMISS: &str = "pearconnect.notification.dismiss";
pub const PKT_PEAR_PHONE_TOGGLE: &str = "pearconnect.phone.toggle";
pub const PKT_PEAR_PHONE_CAPS: &str = "pearconnect.phone.capabilities";
pub const PKT_PEAR_MEDIA_CONFIG: &str = "pearconnect.media.config";
pub const PKT_PEAR_PHONE_AUDIO_CTRL: &str = "pearconnect.phone_audio.control";
pub const PKT_PEAR_PHONE_AUDIO: &str = "pearconnect.phone_audio.audio";

pub const PHONE_TOGGLES: &[&str] = &[
    "hotspot", "wifi", "bluetooth", "mobile_data", "flashlight", "dnd", "airplane",
    "sensors_off", "camera_access", "mic_access",
];
pub const PHONE_ACTIONS: &[&str] = &[
    "lock", "screenshot", "notifications", "quick_settings", "home", "back", "recents",
    "power_dialog",
];

/// DEFAULT_MEDIA_PREFS, in Python's key order.
pub fn default_media_prefs() -> Map<String, Value> {
    let v = json!({
        "camera": true, "lens": "back", "resolution": "1280x720", "fps": 30,
        "mic": true, "phone_audio": false, "always_listed": true,
    });
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

pub const INCOMING_CAPABILITIES: &[&str] = &[
    PKT_PAIR, PKT_PING, PKT_BATTERY, PKT_CONNECTIVITY, PKT_SHARE, PKT_CLIPBOARD,
    PKT_CLIPBOARD_CONNECT, PKT_NOTIFICATION, PKT_MPRIS, PKT_MPRIS_REQUEST, PKT_SMS_MESSAGES,
    PKT_TELEPHONY, PKT_RUNCOMMAND_REQUEST, PKT_MOUSEPAD, PKT_LOCK, PKT_PEAR_IDENTITY,
    PKT_PEAR_MESH, PKT_PEAR_HEALTH, PKT_PEAR_HEALTH_REQ, PKT_PEAR_CAMERA_CTRL,
    PKT_PEAR_CAMERA_FRAME, PKT_PEAR_MIC_CTRL, PKT_PEAR_MIC_AUDIO, PKT_PEAR_WIFI_SYNC,
    PKT_PEAR_WIFI_HOTSPOT, PKT_PEAR_BT_HANDOFF, PKT_PEAR_AIRDROP_OFFER, PKT_PEAR_AIRDROP_RESP,
    PKT_PEAR_FILESYNC_MANIFEST, PKT_PEAR_FILESYNC_GET, PKT_PEAR_FILESYNC_PUT,
    PKT_PEAR_FILESYNC_DEL, PKT_PEAR_SMS_SYNC, PKT_PEAR_CALLLOG, PKT_PEAR_PHONE_TOGGLE,
    PKT_PEAR_PHONE_CAPS, PKT_PEAR_PHONE_AUDIO, PKT_PEAR_PHONE_AUDIO_CTRL,
];

pub const OUTGOING_CAPABILITIES: &[&str] = &[
    PKT_PEAR_NOTIFICATION_OPEN, PKT_PAIR, PKT_PING, PKT_BATTERY, PKT_CONNECTIVITY, PKT_SHARE,
    PKT_CLIPBOARD, PKT_CLIPBOARD_CONNECT, PKT_NOTIFICATION, PKT_NOTIFICATION_REPLY,
    PKT_NOTIFICATION_ACTION, PKT_FINDMYPHONE, PKT_MPRIS, PKT_MPRIS_REQUEST, PKT_SMS_REQUEST,
    PKT_SMS_REQUEST_CONVERSATIONS, PKT_SMS_REQUEST_CONVERSATION, PKT_RUNCOMMAND, PKT_LOCK,
    PKT_PEAR_IDENTITY, PKT_PEAR_MESH, PKT_PEAR_HEALTH, PKT_PEAR_HEALTH_REQ, PKT_PEAR_CAMERA_CTRL,
    PKT_PEAR_MIC_CTRL, PKT_PEAR_WIFI_SYNC, PKT_PEAR_WIFI_HOTSPOT, PKT_PEAR_BT_HANDOFF,
    PKT_PEAR_AIRDROP_OFFER, PKT_PEAR_AIRDROP_RESP, PKT_PEAR_FILESYNC_MANIFEST,
    PKT_PEAR_FILESYNC_GET, PKT_PEAR_FILESYNC_PUT, PKT_PEAR_FILESYNC_DEL, PKT_PEAR_SMS_SYNC,
    PKT_PEAR_CALLLOG_REQ, PKT_PEAR_NOTIF_DISMISS, PKT_PEAR_PHONE_TOGGLE, PKT_PEAR_MEDIA_CONFIG,
    PKT_PEAR_PHONE_AUDIO_CTRL,
];

// ------------------------------------------------------------------ paths

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
}
pub fn config_dir() -> PathBuf {
    home().join(".config").join("pearconnect")
}
pub fn data_dir() -> PathBuf {
    home().join(".local").join("share").join("pearconnect")
}
pub fn certs_dir() -> PathBuf {
    config_dir().join("certs")
}
pub fn devices_file() -> PathBuf {
    config_dir().join("devices.json")
}
pub fn settings_file() -> PathBuf {
    config_dir().join("settings.json")
}
pub fn device_id_file() -> PathBuf {
    config_dir().join("device_id")
}

pub fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}
pub fn now_ms() -> i64 {
    (now_secs() * 1000.0) as i64
}
pub fn now_ns() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

// ------------------------------------------------------------------ JSON helpers

/// Python truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(x)` for a JSON value (strings unquoted).
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// `str(d.get(k) or "")`.
pub fn str_or(m: &Map<String, Value>, k: &str, default: &str) -> String {
    match m.get(k) {
        Some(v) if truthy(v) => py_str(v),
        _ => default.to_string(),
    }
}

/// `d.get(k, default)` for str-ish params that Python passes straight through.
pub fn get_str(m: &Map<String, Value>, k: &str) -> String {
    match m.get(k) {
        Some(Value::Null) | None => String::new(),
        Some(v) => py_str(v),
    }
}

/// `bool(d.get(k, default))`.
pub fn get_bool(m: &Map<String, Value>, k: &str, default: bool) -> bool {
    m.get(k).map(truthy).unwrap_or(default)
}

/// `int(x)` that accepts numbers and numeric strings.
pub fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(*b as i64),
        _ => None,
    }
}

/// `int(d.get(k) or default)`.
pub fn int_or(m: &Map<String, Value>, k: &str, default: i64) -> i64 {
    match m.get(k) {
        Some(v) if truthy(v) => as_int(v).unwrap_or(default),
        _ => default,
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&openssl::sha::sha256(data))
}

pub fn random_hex16() -> String {
    let mut buf = [0u8; 16];
    if openssl::rand::rand_bytes(&mut buf).is_err() {
        let n = now_ns().to_le_bytes();
        buf.copy_from_slice(&n);
    }
    // uuid4 layout so the value looks like Python's uuid.uuid4().hex
    buf[6] = (buf[6] & 0x0f) | 0x40;
    buf[8] = (buf[8] & 0x3f) | 0x80;
    hex(&buf)
}

fn write_atomic(path: &Path, data: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    if let Some(m) = mode {
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(m))?;
    }
    std::fs::rename(&tmp, path)
}

/// Python `json.dumps(obj, indent=2)` equivalent (non-ASCII escaped like ensure_ascii=True).
pub fn to_pretty_json(v: &Value) -> String {
    py_dumps(v, Some(2))
}

/// Python `json.dumps(obj, separators=(",", ":"))` equivalent.
pub fn to_compact_json(v: &Value) -> String {
    let s = serde_json::to_string(v).unwrap_or_else(|_| "null".into());
    ascii_escape(&s)
}

/// Python `json.dumps(v)` (indent None: ", " / ": " separators) or `json.dumps(v, indent=n)`.
pub fn py_dumps(v: &Value, indent: Option<usize>) -> String {
    fn rec(v: &Value, indent: Option<usize>, level: usize, out: &mut String) {
        let nl = |out: &mut String, lvl: usize| {
            if let Some(n) = indent {
                out.push('\n');
                out.push_str(&" ".repeat(n * lvl));
            }
        };
        let item_sep = if indent.is_some() { "," } else { ", " };
        match v {
            Value::Array(a) if !a.is_empty() => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push_str(item_sep);
                    }
                    nl(out, level + 1);
                    rec(x, indent, level + 1, out);
                }
                nl(out, level);
                out.push(']');
            }
            Value::Object(m) if !m.is_empty() => {
                out.push('{');
                for (i, (k, x)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push_str(item_sep);
                    }
                    nl(out, level + 1);
                    out.push_str(&serde_json::to_string(k).unwrap_or_default());
                    out.push_str(": ");
                    rec(x, indent, level + 1, out);
                }
                nl(out, level);
                out.push('}');
            }
            other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
        }
    }
    let mut out = String::new();
    rec(v, indent, 0, &mut out);
    ascii_escape(&out)
}

/// Escape non-ASCII as \uXXXX, matching Python's default ensure_ascii.
pub fn ascii_escape(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

// ------------------------------------------------------------------ settings

pub type Settings = Map<String, Value>;

pub fn default_settings() -> Settings {
    let h = home();
    let v = json!({
        "device_name": pretty_hostname(),
        "auto_pair_same_network": true,
        "auto_pair_pear_id": true,
        "auto_accept_airdrop_trusted": true,
        "auto_wifi_sync": true,
        "auto_bluetooth_pair": true,
        "bluetooth_proximity_popups": true,
        "clipboard_sync": true,
        "notifications_sync": true,
        "sms_sync": true,
        "calllog_sync": true,
        "filesync_enabled": true,
        "filesync_folder": h.join("PearSync").to_string_lossy(),
        "downloads_folder": h.join("Downloads").to_string_lossy(),
        "relay_url": "",
        "relay_enabled": true,
        "mesh_enabled": true,
        "bluetooth_fallback": true,
        "camera_resolution": "1280x720",
        "camera_fps": 30,
        "mic_enabled": true,
    });
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

pub fn load_settings_from(path: &Path) -> Settings {
    let mut cfg = default_settings();
    if let Ok(text) = std::fs::read_to_string(path) {
        if let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&text) {
            for (k, v) in data {
                cfg.insert(k, v);
            }
        }
    }
    cfg
}

pub fn load_settings() -> Settings {
    load_settings_from(&settings_file())
}

pub fn save_settings_to(path: &Path, cfg: &Settings) -> Settings {
    let mut merged = default_settings();
    for (k, v) in cfg {
        merged.insert(k.clone(), v.clone());
    }
    let text = to_pretty_json(&Value::Object(merged.clone()));
    if let Err(e) = write_atomic(path, text.as_bytes(), None) {
        tracing::warn!("could not save settings: {e}");
    }
    merged
}

pub fn save_settings(cfg: &Settings) -> Settings {
    save_settings_to(&settings_file(), cfg)
}

pub fn pretty_hostname() -> String {
    if let Ok(out) = Command::new("hostnamectl").arg("--pretty").output() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && !s.is_empty() {
            return s;
        }
    }
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for 256 bytes; gethostname NUL-terminates on success.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let s = String::from_utf8_lossy(&buf[..end]).to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "pearOS".into()
}

pub fn get_or_create_device_id() -> String {
    let _ = std::fs::create_dir_all(config_dir());
    let f = device_id_file();
    if let Ok(v) = std::fs::read_to_string(&f) {
        let v = v.trim();
        if !v.is_empty() {
            return v.to_string();
        }
    }
    let val = random_hex16();
    let _ = std::fs::write(&f, format!("{val}\n"));
    val
}

/// Non-reversible fingerprint of the signed-in Pear ID account (secret-tool, then ~/.pearid_token).
pub fn pear_id_hash() -> String {
    let mut token = String::new();
    if let Ok(out) = Command::new("timeout")
        .args(["5", "secret-tool", "lookup", "service", "pearid", "key", "token"])
        .output()
    {
        if out.status.success() {
            token = String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
    }
    if token.is_empty() {
        token = std::fs::read_to_string(home().join(".pearid_token"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
    }
    if token.is_empty() {
        return String::new();
    }
    sha256_hex(format!("pearconnect-id:{token}").as_bytes())[..24].to_string()
}

// ------------------------------------------------------------------ certificates

pub fn ensure_tls_certs(device_id: &str) -> anyhow::Result<(PathBuf, PathBuf)> {
    use std::os::unix::fs::PermissionsExt;
    let dir = certs_dir();
    std::fs::create_dir_all(&dir)?;
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    if cert.exists() && key.exists() {
        return Ok((cert, key));
    }
    let subj = format!("/CN={device_id}/O=pearOS/OU=PearConnect");
    let run = |newkey: &[&str]| -> bool {
        let mut args: Vec<String> = vec!["req".into(), "-x509".into(), "-newkey".into()];
        args.extend(newkey.iter().map(|s| s.to_string()));
        args.extend([
            "-keyout".into(), key.to_string_lossy().into_owned(),
            "-out".into(), cert.to_string_lossy().into_owned(),
            "-days".into(), "3650".into(), "-nodes".into(), "-subj".into(), subj.clone(),
        ]);
        Command::new("openssl").args(&args).output().map(|o| o.status.success()).unwrap_or(false)
    };
    if !run(&["ec", "-pkeyopt", "ec_paramgen_curve:prime256v1"]) && !run(&["rsa:2048"]) {
        anyhow::bail!("Failed to generate PearConnect TLS cert");
    }
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;
    std::fs::set_permissions(&cert, std::fs::Permissions::from_mode(0o644))?;
    Ok((cert, key))
}

pub fn cert_fingerprint_from_der(der: &[u8]) -> String {
    sha256_hex(der)
}

pub fn cert_fingerprint_from_pem(path: &Path) -> String {
    std::fs::read(path)
        .ok()
        .and_then(|pem| openssl::x509::X509::from_pem(&pem).ok())
        .and_then(|c| c.to_der().ok())
        .map(|der| cert_fingerprint_from_der(&der))
        .unwrap_or_default()
}

/// Deterministic 6-digit verification code from both cert fingerprints.
pub fn pairing_verification_code(local_fp: &str, remote_fp: &str) -> String {
    let mut pair = [local_fp.to_lowercase(), remote_fp.to_lowercase()];
    pair.sort();
    let digest = openssl::sha::sha256(pair.concat().as_bytes());
    let num = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{num:06}")
}

// ------------------------------------------------------------------ packets

pub type Packet = Map<String, Value>;

pub fn build_packet(pkt_type: &str, body: Value) -> Packet {
    let mut p = Map::new();
    p.insert("id".into(), json!(now_ms()));
    p.insert("type".into(), json!(pkt_type));
    p.insert("body".into(), if body.is_object() { body } else { json!({}) });
    p
}

pub fn build_packet_payload(pkt_type: &str, body: Value, payload_size: Option<i64>,
                            payload_info: Option<Value>) -> Packet {
    let mut p = build_packet(pkt_type, body);
    if let Some(sz) = payload_size {
        p.insert("payloadSize".into(), json!(sz));
    }
    if let Some(info) = payload_info {
        p.insert("payloadTransferInfo".into(), info);
    }
    p
}

pub fn encode_packet(pkt: &Packet) -> Vec<u8> {
    let mut s = serde_json::to_string(pkt).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s.into_bytes()
}

pub fn decode_packet(raw: &[u8]) -> Option<Packet> {
    let text = String::from_utf8_lossy(raw);
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(t) {
        Ok(Value::Object(mut obj)) if obj.contains_key("type") => {
            obj.entry("body").or_insert_with(|| json!({}));
            Some(obj)
        }
        _ => None,
    }
}

pub fn pkt_type(p: &Packet) -> &str {
    p.get("type").and_then(Value::as_str).unwrap_or("")
}

/// Packet body as a map (non-object bodies read as empty).
pub fn pkt_body(p: &Packet) -> Map<String, Value> {
    match p.get("body") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

pub fn make_identity_packet(device_id: &str, device_name: &str, tcp_port: u16) -> Packet {
    build_packet(PKT_IDENTITY, json!({
        "deviceId": device_id,
        "deviceName": device_name,
        "deviceType": "desktop",
        "protocolVersion": PROTOCOL_VERSION,
        "tcpPort": tcp_port,
        "incomingCapabilities": INCOMING_CAPABILITIES,
        "outgoingCapabilities": OUTGOING_CAPABILITIES,
        "pearConnect": true,
        "pearConnectVersion": "1.0",
    }))
}

// ------------------------------------------------------------------ device registry

fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let v = Value::deserialize(d)?;
    Ok(serde_json::from_value(v).unwrap_or_default())
}

fn default_port() -> i64 {
    DEFAULT_PORT as i64
}
fn default_phone() -> String {
    "phone".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceRecord {
    #[serde(default, deserialize_with = "lenient")]
    pub device_id: String,
    #[serde(default, deserialize_with = "lenient")]
    pub name: String,
    #[serde(default = "default_phone", deserialize_with = "lenient")]
    pub device_type: String,
    #[serde(default, deserialize_with = "lenient")]
    pub paired: bool,
    #[serde(default, deserialize_with = "lenient")]
    pub trusted_auto: bool,
    #[serde(default, deserialize_with = "lenient")]
    pub cert_fingerprint: String,
    #[serde(default, deserialize_with = "lenient")]
    pub pear_id_fp: String,
    #[serde(default, deserialize_with = "lenient")]
    pub lan_ip: String,
    #[serde(default = "default_port", deserialize_with = "lenient")]
    pub lan_port: i64,
    #[serde(default, deserialize_with = "lenient")]
    pub mesh_ips: Vec<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub wg_pubkey: String,
    #[serde(default, deserialize_with = "lenient")]
    pub wg_endpoint: String,
    #[serde(default, deserialize_with = "lenient")]
    pub relay_url: String,
    #[serde(default, deserialize_with = "lenient")]
    pub relay_room: String,
    #[serde(default, deserialize_with = "lenient")]
    pub relay_secret: String,
    #[serde(default, deserialize_with = "lenient")]
    pub bt_mac: String,
    #[serde(default, deserialize_with = "lenient")]
    pub capabilities_in: Vec<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub capabilities_out: Vec<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub last_seen: f64,
    #[serde(default, deserialize_with = "lenient")]
    pub last_transport: String,
    #[serde(default, deserialize_with = "lenient")]
    pub pear_connect: bool,
    #[serde(default, deserialize_with = "lenient")]
    pub model: String,
    #[serde(default, deserialize_with = "lenient")]
    pub os_version: String,
    #[serde(default, deserialize_with = "lenient")]
    pub hotspot_ssid: String,
    #[serde(default, deserialize_with = "lenient")]
    pub hotspot_psk: String,
    #[serde(default, deserialize_with = "lenient")]
    pub media_prefs: Map<String, Value>,
    #[serde(default, deserialize_with = "lenient")]
    pub phone_caps: Map<String, Value>,
    #[serde(default, deserialize_with = "lenient")]
    pub phone_state: Map<String, Value>,
}

impl DeviceRecord {
    pub fn new(device_id: &str, name: &str) -> Self {
        DeviceRecord {
            device_id: device_id.into(),
            name: name.into(),
            device_type: "phone".into(),
            paired: false,
            trusted_auto: false,
            cert_fingerprint: String::new(),
            pear_id_fp: String::new(),
            lan_ip: String::new(),
            lan_port: DEFAULT_PORT as i64,
            mesh_ips: vec![],
            wg_pubkey: String::new(),
            wg_endpoint: String::new(),
            relay_url: String::new(),
            relay_room: String::new(),
            relay_secret: String::new(),
            bt_mac: String::new(),
            capabilities_in: vec![],
            capabilities_out: vec![],
            last_seen: 0.0,
            last_transport: String::new(),
            pear_connect: false,
            model: String::new(),
            os_version: String::new(),
            hotspot_ssid: String::new(),
            hotspot_psk: String::new(),
            media_prefs: Map::new(),
            phone_caps: Map::new(),
            phone_state: Map::new(),
        }
    }

    pub fn to_dict(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        }
    }
}

/// Persistent paired & discovered device registry (devices.json, mode 600).
#[derive(Debug)]
pub struct DeviceRegistry {
    pub path: PathBuf,
    /// Insertion-ordered like Python's dict.
    pub devices: Vec<(String, DeviceRecord)>,
}

impl DeviceRegistry {
    pub fn open(path: PathBuf) -> Self {
        let mut r = DeviceRegistry { path, devices: vec![] };
        r.load();
        r
    }

    pub fn open_default() -> Self {
        Self::open(devices_file())
    }

    pub fn load(&mut self) {
        self.devices.clear();
        let Ok(text) = std::fs::read_to_string(&self.path) else { return };
        let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(&text) else { return };
        for (did, item) in raw {
            if let Value::Object(mut m) = item {
                m.entry("device_id").or_insert_with(|| json!(did.clone()));
                if let Ok(rec) = serde_json::from_value::<DeviceRecord>(Value::Object(m)) {
                    self.devices.push((did, rec));
                }
            }
        }
    }

    pub fn save(&self) {
        let mut payload = Map::new();
        for (did, rec) in &self.devices {
            payload.insert(did.clone(), Value::Object(rec.to_dict()));
        }
        let text = to_pretty_json(&Value::Object(payload));
        if let Err(e) = write_atomic(&self.path, text.as_bytes(), Some(0o600)) {
            tracing::warn!("could not save devices.json: {e}");
        }
    }

    pub fn get(&self, device_id: &str) -> Option<&DeviceRecord> {
        self.devices.iter().find(|(d, _)| d == device_id).map(|(_, r)| r)
    }

    pub fn get_mut(&mut self, device_id: &str) -> Option<&mut DeviceRecord> {
        self.devices.iter_mut().find(|(d, _)| d == device_id).map(|(_, r)| r)
    }

    pub fn upsert(&mut self, rec: DeviceRecord) -> DeviceRecord {
        let id = rec.device_id.clone();
        match self.get_mut(&id) {
            Some(slot) => *slot = rec.clone(),
            None => self.devices.push((id, rec.clone())),
        }
        self.save();
        rec
    }

    pub fn mark_paired(&mut self, device_id: &str, cert_fp: &str, auto: bool) -> Option<DeviceRecord> {
        let rec = self.get_mut(device_id)?;
        rec.paired = true;
        rec.trusted_auto = auto || rec.trusted_auto;
        if !cert_fp.is_empty() {
            rec.cert_fingerprint = cert_fp.into();
        }
        if rec.relay_room.is_empty() {
            rec.relay_room = sha256_hex(format!("pearconnect-room:{device_id}").as_bytes())[..24].into();
        }
        if rec.relay_secret.is_empty() {
            rec.relay_secret = random_hex16();
        }
        let out = rec.clone();
        self.save();
        Some(out)
    }

    pub fn unpair(&mut self, device_id: &str) {
        if let Some(rec) = self.get_mut(device_id) {
            rec.paired = false;
            rec.trusted_auto = false;
            rec.relay_secret.clear();
            self.save();
        }
    }

    pub fn paired_devices(&self) -> Vec<DeviceRecord> {
        self.devices.iter().filter(|(_, d)| d.paired).map(|(_, d)| d.clone()).collect()
    }

    pub fn all(&self) -> Vec<DeviceRecord> {
        self.devices.iter().map(|(_, d)| d.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_roundtrip() {
        let p = build_packet(PKT_PING, json!({"message": "hi"}));
        let raw = encode_packet(&p);
        assert_eq!(*raw.last().unwrap(), b'\n');
        let d = decode_packet(&raw).unwrap();
        assert_eq!(pkt_type(&d), PKT_PING);
        assert_eq!(pkt_body(&d)["message"], "hi");
        assert!(decode_packet(b"  ").is_none());
        assert!(decode_packet(b"{\"id\":1}").is_none());
        assert!(decode_packet(b"garbage\n").is_none());
        let d = decode_packet(b"{\"type\":\"x\"}\n").unwrap();
        assert_eq!(d["body"], json!({}));
    }

    #[test]
    fn identity_packet_shape() {
        let p = make_identity_packet("abc", "Desk", 1716);
        let b = pkt_body(&p);
        assert_eq!(b["deviceType"], "desktop");
        assert_eq!(b["protocolVersion"], 8);
        assert_eq!(b["incomingCapabilities"].as_array().unwrap().len(), INCOMING_CAPABILITIES.len());
    }

    #[test]
    fn verification_code_matches_python() {
        // python3: pairing_verification_code("AA", "bb")
        let c = pairing_verification_code("AA", "bb");
        let c2 = pairing_verification_code("bb", "aa");
        assert_eq!(c, c2);
        assert_eq!(c.len(), 6);
        let digest = openssl::sha::sha256(b"aabb");
        let n = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
        assert_eq!(c, format!("{n:06}"));
    }

    #[test]
    fn registry_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        std::fs::write(&path, r#"{"p1": {"name": "Phone", "lan_port": "bad", "extra": 1, "paired": true}}"#).unwrap();
        let mut reg = DeviceRegistry::open(path.clone());
        let r = reg.get("p1").unwrap().clone();
        assert_eq!(r.device_id, "p1");
        assert_eq!(r.lan_port, 0); // wrong type falls back, record kept
        assert!(r.paired);
        let mut r2 = DeviceRecord::new("p2", "Two");
        r2.mesh_ips.push("100.1.2.3".into());
        reg.upsert(r2);
        reg.mark_paired("p2", "fp", true);
        let reg2 = DeviceRegistry::open(path.clone());
        let p2 = reg2.get("p2").unwrap();
        assert!(p2.paired && p2.trusted_auto);
        assert_eq!(p2.relay_room.len(), 24);
        assert_eq!(p2.relay_secret.len(), 32);
        assert_eq!(reg2.paired_devices().len(), 2);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let keys: Vec<String> = reg2.get("p1").unwrap().to_dict().keys().cloned().collect();
        assert_eq!(keys[0], "device_id");
        assert_eq!(keys.last().unwrap(), "phone_state");
    }

    #[test]
    fn settings_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut cfg = load_settings_from(&path);
        assert_eq!(cfg["calllog_sync"], true);
        cfg.insert("sms_sync".into(), json!(false));
        cfg.insert("custom".into(), json!("é"));
        save_settings_to(&path, &cfg);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\\u00e9"));
        let back = load_settings_from(&path);
        assert_eq!(back["sms_sync"], false);
        assert_eq!(back["custom"], "é");
    }

    #[test]
    fn py_dumps_matches_python() {
        let v = json!({"ok": true, "a": [1, "x"], "e": {}});
        assert_eq!(py_dumps(&v, None), r#"{"ok": true, "a": [1, "x"], "e": {}}"#);
        assert_eq!(py_dumps(&v, Some(2)), "{\n  \"ok\": true,\n  \"a\": [\n    1,\n    \"x\"\n  ],\n  \"e\": {}\n}");
    }

    #[test]
    fn truthiness() {
        assert!(!truthy(&json!(0)));
        assert!(!truthy(&json!("")));
        assert!(truthy(&json!("x")));
        assert!(!truthy(&json!([])));
        assert_eq!(int_or(&json!({"a": "7"}).as_object().unwrap().clone(), "a", 1), 7);
    }
}
