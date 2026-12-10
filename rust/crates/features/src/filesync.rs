//! Port of filesync.py: PearDrop (AirDrop-style transfers over direct TCP or relay chunks) and
//! bidirectional folder sync (`~/PearSync`) with snapshot-based conflict handling.

use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;

use crate::packet::{
    build_packet, PKT_PEAR_AIRDROP_CHUNK, PKT_PEAR_AIRDROP_OFFER, PKT_PEAR_AIRDROP_RESP, PKT_PEAR_FILESYNC_GET,
    PKT_PEAR_FILESYNC_MANIFEST, PKT_PEAR_FILESYNC_PUT, PKT_SHARE, TRANSFER_PORT_RANGE,
};
use crate::pyval::{bool_or, get_truthy, py_int, py_str, round_to, truthy};
use crate::{PacketSink, SettingsFn};

pub const CHUNK_SIZE: usize = 65536;
const RELAY_CHUNK: usize = 32768;
const MAX_SYNC_FILE: u64 = 25 * 1024 * 1024;

pub fn sync_state_file() -> PathBuf {
    crate::paths::data_dir().join("filesync_state.json")
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

// ------------------------------------------------------------------ path helpers

/// `safe_filename(name)`.
pub fn safe_filename(name: &str) -> String {
    let name = if name.is_empty() { "file" } else { name };
    let base = name.rsplit('/').next().unwrap_or("");
    let mut out = String::with_capacity(base.len());
    let mut in_run = false;
    for ch in base.chars() {
        if (ch as u32) < 0x20 || ch == '/' || ch == '\\' {
            if !in_run {
                out.push('_');
                in_run = true;
            }
        } else {
            out.push(ch);
            in_run = false;
        }
    }
    let out = out.trim_matches('.');
    if out.is_empty() {
        "received_file".into()
    } else {
        out.to_string()
    }
}

/// `os.path.splitext` on a bare file name.
pub fn splitext(name: &str) -> (String, String) {
    if let Some(i) = name.rfind('.') {
        if name[..i].chars().any(|c| c != '.') {
            return (name[..i].to_string(), name[i..].to_string());
        }
    }
    (name.to_string(), String::new())
}

/// `unique_dest_path(folder, filename)` — blocking (mkdir/exists).
pub fn unique_dest_path(folder: &Path, filename: &str) -> PathBuf {
    let _ = std::fs::create_dir_all(folder);
    let clean = safe_filename(filename);
    let target = folder.join(&clean);
    if !target.exists() {
        return target;
    }
    let (stem, ext) = splitext(&clean);
    for i in 1..1000 {
        let cand = folder.join(format!("{stem} ({i}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    let hex = uuid::Uuid::new_v4().simple().to_string();
    folder.join(format!("{stem}-{}{ext}", &hex[..6]))
}

/// `sha256_file(path)` — blocking.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `Path.resolve()` (non-strict): canonicalise the longest existing prefix, append the rest.
fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map(|d| d.join(p)).unwrap_or_else(|_| p.to_path_buf())
    };
    let mut existing = abs.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = std::fs::canonicalize(&existing) {
            let mut out = c;
            for part in rest.iter().rev() {
                if part == ".." {
                    out.pop();
                } else {
                    out.push(part);
                }
            }
            return out;
        }
        match (existing.file_name().map(|s| s.to_os_string()), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return abs,
        }
    }
}

/// `safe_rel_path(sync_root, rel)`: resolve inside sync_root, rejecting traversal.
pub fn safe_rel_path(sync_root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() || Path::new(rel).components().any(|c| c == Component::ParentDir) {
        return None;
    }
    let resolved = resolve(&sync_root.join(rel));
    let root_res = resolve(sync_root);
    let prefix = format!("{}/", root_res.to_string_lossy());
    if resolved == root_res || !resolved.to_string_lossy().starts_with(&prefix) {
        return None;
    }
    Some(resolved)
}

fn mtime_f64(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn guess_mime(name: &str) -> String {
    mime_guess::from_path(name)
        .first_raw()
        .map(str::to_string)
        .unwrap_or_else(|| "application/octet-stream".into())
}

fn expand_user(p: &str) -> PathBuf {
    if p == "~" {
        return crate::paths::home_dir();
    }
    match p.strip_prefix("~/") {
        Some(rest) => crate::paths::home_dir().join(rest),
        None => PathBuf::from(p),
    }
}

// ------------------------------------------------------------------ PearDrop

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TransferRecord {
    pub transfer_id: String,
    pub device_id: String,
    pub device_name: String,
    pub filename: String,
    pub size: u64,
    /// "in" | "out"
    pub direction: String,
    /// pending | offered | transferring | done | declined | failed
    pub status: String,
    pub transferred: u64,
    pub sha256: String,
    pub mime: String,
    pub save_path: String,
    pub error: String,
    pub created_at: f64,
}

impl TransferRecord {
    pub fn to_dict(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

pub type PeerIpFn = Arc<dyn Fn(&str) -> String + Send + Sync>;
pub type BestTransportFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
pub type TransferUpdateFn = Arc<dyn Fn(&TransferRecord) + Send + Sync>;

#[derive(Debug, Clone)]
struct Incoming {
    port: u16,
    mode: String,
    tmp: PathBuf,
    dest: PathBuf,
    accepted: bool,
}

#[derive(Default)]
struct DropState {
    transfers: HashMap<String, TransferRecord>,
    incoming: HashMap<String, Incoming>,
    outgoing: HashMap<String, PathBuf>,
    servers: Vec<JoinHandle<()>>,
}

/// AirDrop-style offers, direct TCP streaming and relay chunks (`PearDropManager`).
pub struct PearDropManager {
    sink: Arc<dyn PacketSink>,
    peer_ip: PeerIpFn,
    best_transport: BestTransportFn,
    settings: SettingsFn,
    on_update: Option<TransferUpdateFn>,
    st: Mutex<DropState>,
}

impl PearDropManager {
    pub fn new(
        sink: Arc<dyn PacketSink>,
        peer_ip: PeerIpFn,
        best_transport: BestTransportFn,
        settings: SettingsFn,
        on_update: Option<TransferUpdateFn>,
    ) -> Arc<Self> {
        Arc::new(Self { sink, peer_ip, best_transport, settings, on_update, st: Mutex::new(DropState::default()) })
    }

    pub fn list_transfers(&self) -> Vec<Value> {
        let st = lock(&self.st);
        let mut items: Vec<&TransferRecord> = st.transfers.values().collect();
        items.sort_by(|a, b| b.created_at.total_cmp(&a.created_at));
        items.into_iter().take(50).map(TransferRecord::to_dict).collect()
    }

    pub fn get(&self, transfer_id: &str) -> Option<TransferRecord> {
        lock(&self.st).transfers.get(transfer_id).cloned()
    }

    /// Set a record's status and emit (the daemon's `transfers[tid].status = "declined"`).
    pub fn set_status(&self, transfer_id: &str, status: &str) -> Option<TransferRecord> {
        self.update(transfer_id, |r| r.status = status.to_string())
    }

    /// Stop all payload listeners (Python kept them open for the daemon's lifetime).
    pub fn shutdown(&self) {
        for h in lock(&self.st).servers.drain(..) {
            h.abort();
        }
    }

    fn emit(&self, rec: &TransferRecord) {
        if let Some(cb) = &self.on_update {
            cb(rec);
        }
    }

    /// Mutate a record under the lock, then emit a snapshot.
    fn update(&self, tid: &str, f: impl FnOnce(&mut TransferRecord)) -> Option<TransferRecord> {
        let snap = {
            let mut st = lock(&self.st);
            let rec = st.transfers.get_mut(tid)?;
            f(rec);
            rec.clone()
        };
        self.emit(&snap);
        Some(snap)
    }

    async fn send(&self, device_id: &str, pkt: Value) -> bool {
        self.sink.send_packet(device_id, pkt).await
    }

    async fn open_payload_server(self: &Arc<Self>, file_path: PathBuf, tid: String) -> std::io::Result<u16> {
        let mut listener = None;
        for port in TRANSFER_PORT_RANGE.0..=TRANSFER_PORT_RANGE.1 {
            if let Ok(l) = tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
                listener = Some(l);
                break;
            }
        }
        let listener = match listener {
            Some(l) => l,
            None => tokio::net::TcpListener::bind(("0.0.0.0", 0)).await?,
        };
        let port = listener.local_addr()?.port();
        let me = Arc::clone(self);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { continue };
                let me2 = Arc::clone(&me);
                let fp = file_path.clone();
                let tid2 = tid.clone();
                tokio::spawn(async move { me2.serve_payload(stream, fp, tid2).await });
            }
        });
        lock(&self.st).servers.push(handle);
        Ok(port)
    }

    async fn serve_payload(&self, mut stream: tokio::net::TcpStream, file_path: PathBuf, tid: String) {
        self.update(&tid, |r| r.status = "transferring".into());
        let res: std::io::Result<()> = async {
            let mut fh = tokio::fs::File::open(&file_path).await?;
            let mut buf = vec![0u8; CHUNK_SIZE];
            loop {
                let n = fh.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                stream.write_all(&buf[..n]).await?;
                self.update(&tid, |r| r.transferred += n as u64);
            }
            Ok(())
        }
        .await;
        match res {
            Ok(()) => self.update(&tid, |r| r.status = "done".into()),
            Err(e) => self.update(&tid, |r| {
                r.status = "failed".into();
                r.error = e.to_string();
            }),
        };
        let _ = stream.shutdown().await;
    }

    /// `send_file(device_id, device_name, file_path)`; Err = Python's FileNotFoundError.
    pub async fn send_file(
        self: &Arc<Self>,
        device_id: &str,
        device_name: &str,
        file_path: &str,
    ) -> anyhow::Result<TransferRecord> {
        let p = std::fs::canonicalize(expand_user(file_path)).unwrap_or_else(|_| expand_user(file_path));
        if !p.is_file() {
            anyhow::bail!("Not a file: {file_path}");
        }
        let size = std::fs::metadata(&p)?.len();
        let p2 = p.clone();
        let digest = tokio::task::spawn_blocking(move || sha256_file(&p2)).await??;
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mime = guess_mime(&name);
        let tid = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        let rec = TransferRecord {
            transfer_id: tid.clone(),
            device_id: device_id.into(),
            device_name: device_name.into(),
            filename: name.clone(),
            size,
            direction: "out".into(),
            status: "pending".into(),
            transferred: 0,
            sha256: digest.clone(),
            mime: mime.clone(),
            save_path: p.to_string_lossy().into_owned(),
            error: String::new(),
            created_at: crate::now_secs(),
        };
        {
            let mut st = lock(&self.st);
            st.transfers.insert(tid.clone(), rec.clone());
            st.outgoing.insert(tid.clone(), p.clone());
        }
        self.emit(&rec);

        let transport = (self.best_transport)(device_id);
        if matches!(transport.as_deref(), Some("lan") | Some("mesh")) {
            let port = self.open_payload_server(p.clone(), tid.clone()).await?;
            let offer = build_packet(
                PKT_PEAR_AIRDROP_OFFER,
                json!({"transferId": tid, "filename": name, "size": size, "sha256": digest, "mime": mime, "port": port}),
                None,
                None,
            );
            self.send(device_id, offer).await;
            // Also send standard KDE Connect share.request for stock KDE Connect compatibility
            let share = build_packet(PKT_SHARE, json!({"filename": name, "open": false}), Some(size), Some(json!({"port": port})));
            if !self.send(device_id, share).await {
                self.update(&tid, |r| {
                    r.status = "failed".into();
                    r.error = "Device unreachable".into();
                });
            }
        } else {
            let offer = build_packet(
                PKT_PEAR_AIRDROP_OFFER,
                json!({"transferId": tid, "filename": name, "size": size, "sha256": digest, "mime": mime, "mode": "relay_chunks"}),
                None,
                None,
            );
            if self.send(device_id, offer).await {
                let me = Arc::clone(self);
                let did = device_id.to_string();
                let tid2 = tid.clone();
                tokio::spawn(async move { me.send_relay_chunks(&did, &tid2, &p).await });
            } else {
                self.update(&tid, |r| {
                    r.status = "failed".into();
                    r.error = "Device unreachable".into();
                });
            }
        }
        Ok(self.get(&tid).unwrap_or(rec))
    }

    async fn send_relay_chunks(&self, device_id: &str, tid: &str, p: &Path) {
        self.update(tid, |r| r.status = "transferring".into());
        let res: anyhow::Result<()> = async {
            let mut fh = tokio::fs::File::open(p).await?;
            let mut buf = vec![0u8; RELAY_CHUNK];
            let mut seq: u64 = 0;
            loop {
                let n = read_full(&mut fh, &mut buf).await?;
                if n == 0 {
                    break;
                }
                let pkt = build_packet(
                    PKT_PEAR_AIRDROP_CHUNK,
                    json!({"transferId": tid, "seq": seq, "data": b64().encode(&buf[..n]), "eof": false}),
                    None,
                    None,
                );
                if !self.send(device_id, pkt).await {
                    anyhow::bail!("Relay disconnected during transfer");
                }
                seq += 1;
                self.update(tid, |r| r.transferred += n as u64);
            }
            self.send(
                device_id,
                build_packet(PKT_PEAR_AIRDROP_CHUNK, json!({"transferId": tid, "seq": seq, "data": "", "eof": true}), None, None),
            )
            .await;
            Ok(())
        }
        .await;
        match res {
            Ok(()) => self.update(tid, |r| r.status = "done".into()),
            Err(e) => self.update(tid, |r| {
                r.status = "failed".into();
                r.error = e.to_string();
            }),
        };
    }

    /// `handle_offer_or_share(device_id, device_name, pkt, trusted_auto)`.
    pub async fn handle_offer_or_share(
        self: &Arc<Self>,
        device_id: &str,
        device_name: &str,
        pkt: &Value,
        trusted_auto: bool,
    ) -> Option<TransferRecord> {
        let ptype = pkt.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let empty = json!({});
        let body = pkt.get("body").unwrap_or(&empty);
        if ptype == PKT_SHARE && (get_truthy(body, "text").is_some() || get_truthy(body, "url").is_some()) {
            return None; // Text/URL shares handled by clipboard/notifications
        }
        let tid = match get_truthy(body, "transferId") {
            Some(v) => py_str(v),
            None => {
                let id = match pkt.get("id") {
                    Some(v) => py_str(v),
                    None => uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
                };
                format!("kdec-{id}")
            }
        };
        let filename = safe_filename(&match get_truthy(body, "filename") {
            Some(v) => py_str(v),
            None => "shared_file".into(),
        });
        let size = get_truthy(body, "size")
            .or_else(|| get_truthy(pkt, "payloadSize"))
            .and_then(py_int)
            .unwrap_or(0)
            .max(0) as u64;
        let pti = pkt.get("payloadTransferInfo").filter(|v| truthy(v)).unwrap_or(&empty);
        let port = get_truthy(body, "port").or_else(|| get_truthy(pti, "port")).and_then(py_int).unwrap_or(0);
        let port = u16::try_from(port).unwrap_or(0);
        let mode = match get_truthy(body, "mode") {
            Some(v) => py_str(v),
            None => if port != 0 { "tcp" } else { "relay_chunks" }.to_string(),
        };
        let digest = body.get("sha256").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let mime = match get_truthy(body, "mime") {
            Some(v) => py_str(v),
            None => guess_mime(&filename),
        };
        if let Some(existing) = self.get(&tid) {
            return Some(existing);
        }
        let settings = (self.settings)();
        let dest_dir = match get_truthy(&settings, "downloads_folder") {
            Some(v) => PathBuf::from(py_str(v)),
            None => crate::paths::home_dir().join("Downloads"),
        };
        let dest_path = unique_dest_path(&dest_dir, &filename);
        let mut tmp = dest_path.clone().into_os_string();
        tmp.push(".pearpart");
        let rec = TransferRecord {
            transfer_id: tid.clone(),
            device_id: device_id.into(),
            device_name: device_name.into(),
            filename,
            size,
            direction: "in".into(),
            status: "offered".into(),
            transferred: 0,
            sha256: digest,
            mime,
            save_path: dest_path.to_string_lossy().into_owned(),
            error: String::new(),
            created_at: crate::now_secs(),
        };
        {
            let mut st = lock(&self.st);
            st.transfers.insert(tid.clone(), rec.clone());
            st.incoming.insert(
                tid.clone(),
                Incoming { port, mode, tmp: PathBuf::from(tmp), dest: dest_path, accepted: false },
            );
        }
        self.emit(&rec);
        if bool_or(&settings, "auto_accept_airdrop_trusted", true) && trusted_auto {
            self.accept_transfer(&tid).await;
        }
        Some(self.get(&tid).unwrap_or(rec))
    }

    pub async fn accept_transfer(self: &Arc<Self>, transfer_id: &str) -> bool {
        let (rec, info) = {
            let mut st = lock(&self.st);
            let Some(rec) = st.transfers.get(transfer_id).cloned() else { return false };
            let Some(info) = st.incoming.get_mut(transfer_id) else { return false };
            info.accepted = true;
            (rec, info.clone())
        };
        self.send(
            &rec.device_id,
            build_packet(PKT_PEAR_AIRDROP_RESP, json!({"transferId": transfer_id, "accepted": true}), None, None),
        )
        .await;
        if info.mode == "tcp" && info.port != 0 {
            let me = Arc::clone(self);
            let tid = transfer_id.to_string();
            tokio::spawn(async move { me.download_tcp(&tid, info).await });
        } else {
            self.update(transfer_id, |r| r.status = "transferring".into());
        }
        true
    }

    pub async fn decline_transfer(&self, transfer_id: &str) -> bool {
        let (rec, info) = {
            let mut st = lock(&self.st);
            let info = st.incoming.remove(transfer_id);
            let Some(rec) = st.transfers.get(transfer_id).cloned() else { return false };
            (rec, info)
        };
        self.update(transfer_id, |r| r.status = "declined".into());
        if let Some(info) = info {
            if info.tmp.exists() {
                let _ = std::fs::remove_file(&info.tmp);
            }
        }
        self.send(
            &rec.device_id,
            build_packet(PKT_PEAR_AIRDROP_RESP, json!({"transferId": transfer_id, "accepted": false}), None, None),
        )
        .await;
        true
    }

    async fn download_tcp(&self, tid: &str, info: Incoming) {
        let Some(rec) = self.get(tid) else { return };
        let ip = (self.peer_ip)(&rec.device_id);
        if let Some(parent) = info.tmp.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        self.update(tid, |r| r.status = "transferring".into());
        let res: anyhow::Result<()> = async {
            let mut stream = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::net::TcpStream::connect((ip.as_str(), info.port)),
            )
            .await
            .map_err(|_| anyhow::anyhow!("timed out"))??;
            let mut h = Sha256::new();
            let mut fh = tokio::fs::File::create(&info.tmp).await?;
            let mut buf = vec![0u8; CHUNK_SIZE];
            loop {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                fh.write_all(&buf[..n]).await?;
                h.update(&buf[..n]);
                self.update(tid, |r| r.transferred += n as u64);
            }
            fh.flush().await?;
            drop(fh);
            let got = hex(&h.finalize());
            if !rec.sha256.is_empty() && got.to_lowercase() != rec.sha256.to_lowercase() {
                anyhow::bail!("SHA-256 verification mismatch");
            }
            tokio::fs::rename(&info.tmp, &info.dest).await?;
            Ok(())
        }
        .await;
        match res {
            Ok(()) => {
                let dest = info.dest.to_string_lossy().into_owned();
                self.update(tid, |r| {
                    r.save_path = dest;
                    r.status = "done".into();
                });
            }
            Err(e) => {
                if info.tmp.exists() {
                    let _ = std::fs::remove_file(&info.tmp);
                }
                self.update(tid, |r| {
                    r.status = "failed".into();
                    r.error = e.to_string();
                });
            }
        }
    }

    /// `handle_relay_chunk(device_id, body)` — await it in packet order.
    pub async fn handle_relay_chunk(&self, device_id: &str, body: &Value) {
        let tid = body.get("transferId").map(py_str).unwrap_or_default();
        let (rec, info) = {
            let st = lock(&self.st);
            match (st.transfers.get(&tid), st.incoming.get(&tid)) {
                (Some(r), Some(i)) if r.device_id == device_id => (r.clone(), i.clone()),
                _ => return,
            }
        };
        if rec.status == "declined" {
            return;
        }
        if let Some(parent) = info.tmp.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        if let Some(data) = get_truthy(body, "data") {
            let Ok(raw) = b64().decode(py_str(data)) else { return };
            let res = async {
                let mut fh = tokio::fs::OpenOptions::new().create(true).append(true).open(&info.tmp).await?;
                fh.write_all(&raw).await?;
                fh.flush().await
            }
            .await;
            if res.is_err() {
                return;
            }
            self.update(&tid, |r| {
                r.transferred += raw.len() as u64;
                r.status = "transferring".into();
            });
        }
        if bool_or(body, "eof", false) {
            if info.tmp.exists() {
                let tmp = info.tmp.clone();
                let got = tokio::task::spawn_blocking(move || sha256_file(&tmp)).await.ok().and_then(|r| r.ok());
                let mismatch = !rec.sha256.is_empty()
                    && got.map(|g| g.to_lowercase()) != Some(rec.sha256.to_lowercase());
                if mismatch {
                    let _ = std::fs::remove_file(&info.tmp);
                    self.update(&tid, |r| {
                        r.status = "failed".into();
                        r.error = "SHA-256 verification mismatch".into();
                    });
                } else {
                    let ok = std::fs::rename(&info.tmp, &info.dest).is_ok();
                    let dest = info.dest.to_string_lossy().into_owned();
                    self.update(&tid, |r| {
                        if ok {
                            r.status = "done".into();
                            r.save_path = dest;
                        } else {
                            r.status = "failed".into();
                            r.error = "Couldn't save file".into();
                        }
                    });
                }
            } else {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&info.dest);
                self.update(&tid, |r| r.status = "done".into());
            }
        }
    }
}

async fn read_full(fh: &mut tokio::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = fh.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

// ------------------------------------------------------------------ folder sync

/// Result of [`FolderSyncManager::compute_diff`].
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SyncDiff {
    pub pull: Vec<String>,
    pub push: Vec<String>,
    pub conflict: Vec<String>,
    pub delete_local: Vec<String>,
}

pub type SyncEventFn = Arc<dyn Fn(Value) + Send + Sync>;

/// Bidirectional continuity folder sync (`FolderSyncManager`).
pub struct FolderSyncManager {
    sink: Arc<dyn PacketSink>,
    settings: SettingsFn,
    on_sync_event: Option<SyncEventFn>,
    state_file: PathBuf,
    state: Mutex<Value>,
    last_sync_at: Mutex<f64>,
    synced_count: AtomicUsize,
}

fn load_state(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({"snapshots": {}}))
}

impl FolderSyncManager {
    pub fn new(sink: Arc<dyn PacketSink>, settings: SettingsFn, on_sync_event: Option<SyncEventFn>) -> Arc<Self> {
        Self::with_state_file(sink, settings, on_sync_event, sync_state_file())
    }

    pub fn with_state_file(
        sink: Arc<dyn PacketSink>,
        settings: SettingsFn,
        on_sync_event: Option<SyncEventFn>,
        state_file: PathBuf,
    ) -> Arc<Self> {
        let state = load_state(&state_file);
        Arc::new(Self {
            sink,
            settings,
            on_sync_event,
            state_file,
            state: Mutex::new(state),
            last_sync_at: Mutex::new(0.0),
            synced_count: AtomicUsize::new(0),
        })
    }

    pub fn last_sync_at(&self) -> f64 {
        *lock(&self.last_sync_at)
    }

    pub fn synced_count(&self) -> usize {
        self.synced_count.load(Ordering::Relaxed)
    }

    fn enabled(&self) -> bool {
        bool_or(&(self.settings)(), "filesync_enabled", true)
    }

    fn save_state(&self) {
        let text = match serde_json::to_string_pretty(&*lock(&self.state)) {
            Ok(t) => t,
            Err(_) => return,
        };
        if let Some(parent) = self.state_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = self.state_file.with_extension("tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &self.state_file);
        }
    }

    /// Mutable access to `state["snapshots"][device_id]` (created on demand).
    fn with_snapshot<R>(&self, device_id: &str, f: impl FnOnce(&mut Map<String, Value>) -> R) -> R {
        let mut st = lock(&self.state);
        if !st.is_object() {
            *st = json!({});
        }
        let root = st.as_object_mut().map(|o| o.entry("snapshots").or_insert_with(|| json!({})));
        let mut fallback = Map::new();
        let snap = match root {
            Some(v) => {
                if !v.is_object() {
                    *v = json!({});
                }
                match v.as_object_mut().map(|o| o.entry(device_id).or_insert_with(|| json!({}))) {
                    Some(d) => {
                        if !d.is_object() {
                            *d = json!({});
                        }
                        d.as_object_mut()
                    }
                    None => None,
                }
            }
            None => None,
        };
        match snap {
            Some(m) => f(m),
            None => f(&mut fallback),
        }
    }

    pub fn sync_root(&self) -> PathBuf {
        let s = (self.settings)();
        let root = match get_truthy(&s, "filesync_folder") {
            Some(v) => PathBuf::from(py_str(v)),
            None => crate::paths::home_dir().join("PearSync"),
        };
        let _ = std::fs::create_dir_all(&root);
        root
    }

    /// `build_manifest()` — blocking: {rel: {"size", "mtime", "sha256"}}.
    pub fn build_manifest(&self) -> Map<String, Value> {
        let root = self.sync_root();
        let mut manifest = Map::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let name = e.file_name().to_string_lossy().into_owned();
                let Ok(ft) = e.file_type() else { continue };
                let path = e.path();
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    if !name.starts_with('.') {
                        stack.push(path);
                    }
                    continue;
                }
                if name.starts_with('.') || name.ends_with(".pearpart") || !ft.is_file() {
                    continue;
                }
                let Ok(meta) = std::fs::metadata(&path) else { continue };
                let Ok(digest) = sha256_file(&path) else { continue };
                let Ok(rel) = path.strip_prefix(&root) else { continue };
                let rel = rel.to_string_lossy().replace('\\', "/");
                manifest.insert(
                    rel,
                    json!({"size": meta.len(), "mtime": round_to(mtime_f64(&meta), 3), "sha256": digest}),
                );
            }
        }
        manifest
    }

    async fn build_manifest_async(self: &Arc<Self>) -> Map<String, Value> {
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || me.build_manifest()).await.unwrap_or_default()
    }

    pub async fn push_manifest(self: &Arc<Self>, device_id: &str) -> usize {
        if !self.enabled() {
            return 0;
        }
        let manifest = self.build_manifest_async().await;
        let n = manifest.len();
        self.sink
            .send_packet(device_id, build_packet(PKT_PEAR_FILESYNC_MANIFEST, json!({"files": manifest}), None, None))
            .await;
        n
    }

    pub fn compute_diff(&self, device_id: &str, remote: &Map<String, Value>, local: &Map<String, Value>) -> SyncDiff {
        let prev: Map<String, Value> = lock(&self.state)
            .get("snapshots")
            .and_then(|s| s.get(device_id))
            .and_then(|d| d.as_object())
            .cloned()
            .unwrap_or_default();
        let all: BTreeSet<&String> = local.keys().chain(remote.keys()).chain(prev.keys()).collect();
        let mut d = SyncDiff::default();
        let present = |m: &Map<String, Value>, p: &str| m.get(p).filter(|v| truthy(v)).cloned();
        let sha = |v: &Value| v.get("sha256").cloned().unwrap_or(Value::Null);
        let mtime = |v: &Value| v.get("mtime").and_then(|m| m.as_f64()).unwrap_or(0.0);
        for path in all {
            let loc = present(local, path);
            let rem = present(remote, path);
            let old = present(&prev, path);
            match (loc, rem) {
                (Some(l), Some(r)) => {
                    if sha(&l) == sha(&r) {
                        continue;
                    }
                    if old.as_ref().is_some_and(|o| sha(&l) == sha(o)) {
                        d.pull.push(path.clone());
                    } else if old.as_ref().is_some_and(|o| sha(&r) == sha(o)) {
                        d.push.push(path.clone());
                    } else if mtime(&r) >= mtime(&l) {
                        d.conflict.push(path.clone());
                    } else {
                        d.push.push(path.clone());
                    }
                }
                (None, Some(r)) => {
                    // Unchanged remote file deleted locally -> leave it (caller may delete remote).
                    if !old.as_ref().is_some_and(|o| sha(&r) == sha(o)) {
                        d.pull.push(path.clone());
                    }
                }
                (Some(l), None) => {
                    if old.as_ref().is_some_and(|o| sha(&l) == sha(o)) {
                        d.delete_local.push(path.clone());
                    } else {
                        d.push.push(path.clone());
                    }
                }
                (None, None) => {}
            }
        }
        d
    }

    pub async fn handle_remote_manifest(self: &Arc<Self>, device_id: &str, device_name: &str, remote: &Map<String, Value>) {
        if !self.enabled() {
            return;
        }
        let local = self.build_manifest_async().await;
        let mut diff = self.compute_diff(device_id, remote, &local);
        let root = self.sync_root();

        for rel in &diff.delete_local {
            if let Some(t) = safe_rel_path(&root, rel) {
                if t.exists() {
                    let _ = std::fs::remove_file(&t);
                }
            }
        }
        for rel in diff.conflict.clone() {
            if let Some(t) = safe_rel_path(&root, &rel) {
                if t.exists() {
                    let name = t.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let (stem, ext) = splitext(&name);
                    let copy = t.with_file_name(format!("{stem} (conflict {}){ext}", safe_filename(device_name)));
                    let _ = std::fs::rename(&t, copy);
                }
            }
            diff.pull.push(rel);
        }
        for rel in &diff.pull {
            self.sink
                .send_packet(device_id, build_packet(PKT_PEAR_FILESYNC_GET, json!({"path": rel}), None, None))
                .await;
        }
        for rel in &diff.push {
            self.send_file_entry(device_id, rel).await;
        }

        let ts = crate::now_secs();
        *lock(&self.last_sync_at) = ts;
        self.synced_count.store(local.len(), Ordering::Relaxed);
        let mut merged = local;
        for (k, v) in remote {
            merged.insert(k.clone(), v.clone());
        }
        self.with_snapshot(device_id, |snap| *snap = merged);
        self.save_state();
        if let Some(cb) = &self.on_sync_event {
            cb(json!({"device_id": device_id, "diff": diff, "ts": ts}));
        }
    }

    pub async fn send_file_entry(&self, device_id: &str, rel: &str) -> bool {
        let root = self.sync_root();
        let Some(target) = safe_rel_path(&root, rel) else { return false };
        if !target.is_file() {
            return false;
        }
        let Ok(meta) = tokio::fs::metadata(&target).await else { return false };
        if meta.len() > MAX_SYNC_FILE {
            return false;
        }
        let Ok(data) = tokio::fs::read(&target).await else { return false };
        if data.len() as u64 > MAX_SYNC_FILE {
            return false;
        }
        let pkt = build_packet(
            PKT_PEAR_FILESYNC_PUT,
            json!({
                "path": rel,
                "mtime": mtime_f64(&meta),
                "sha256": hex(&Sha256::digest(&data)),
                "data": b64().encode(&data),
            }),
            None,
            None,
        );
        self.sink.send_packet(device_id, pkt).await
    }

    pub async fn handle_file_put(&self, device_id: &str, body: &Value) -> bool {
        let root = self.sync_root();
        let rel = body.get("path").map(py_str).unwrap_or_default();
        let Some(target) = safe_rel_path(&root, &rel) else { return false };
        let data = body.get("data").map(py_str).unwrap_or_default();
        let Ok(raw) = b64().decode(data) else { return false };
        let digest = hex(&Sha256::digest(&raw));
        let expected = body.get("sha256").map(py_str).unwrap_or_default();
        if !expected.is_empty() && digest != expected.to_lowercase() {
            return false;
        }
        let write = || -> std::io::Result<f64> {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let tmp = target.with_file_name(format!(".{name}.pearpart"));
            std::fs::write(&tmp, &raw)?;
            std::fs::rename(&tmp, &target)?;
            if let Some(m) = body.get("mtime").and_then(|m| m.as_f64()).filter(|m| *m > 0.0) {
                let t = std::time::UNIX_EPOCH + Duration::from_secs_f64(m);
                if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&target) {
                    let _ = f.set_times(std::fs::FileTimes::new().set_accessed(t).set_modified(t));
                }
            }
            Ok(round_to(mtime_f64(&std::fs::metadata(&target)?), 3))
        };
        let Ok(mtime) = write() else { return false };
        let size = raw.len();
        self.with_snapshot(device_id, |snap| {
            snap.insert(rel.clone(), json!({"size": size, "mtime": mtime, "sha256": digest}));
        });
        self.save_state();
        *lock(&self.last_sync_at) = crate::now_secs();
        true
    }

    pub async fn handle_file_delete(&self, device_id: &str, rel: &str) -> bool {
        let root = self.sync_root();
        let Some(target) = safe_rel_path(&root, rel) else { return false };
        if !target.exists() || std::fs::remove_file(&target).is_err() {
            return false;
        }
        self.with_snapshot(device_id, |snap| {
            snap.remove(rel);
        });
        self.save_state();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxFuture;

    #[derive(Default)]
    struct Sink(Mutex<Vec<(String, Value)>>);
    impl PacketSink for Sink {
        fn send_packet(&self, device_id: &str, pkt: Value) -> BoxFuture<'static, bool> {
            lock(&self.0).push((device_id.to_string(), pkt));
            Box::pin(async { true })
        }
    }

    #[test]
    fn names_and_paths() {
        assert_eq!(safe_filename("../x/\u{1}\u{2}a.txt."), "_a.txt");
        assert_eq!(safe_filename(""), "file");
        assert_eq!(safe_filename("..."), "received_file");
        assert_eq!(splitext("a.tar.gz"), ("a.tar".into(), ".gz".into()));
        assert_eq!(splitext(".rc"), (".rc".into(), "".into()));
        let d = tempfile::tempdir().unwrap();
        let p1 = unique_dest_path(d.path(), "f.txt");
        std::fs::write(&p1, b"x").unwrap();
        assert_eq!(unique_dest_path(d.path(), "f.txt").file_name().unwrap(), "f (1).txt");
        assert!(safe_rel_path(d.path(), "../etc/passwd").is_none());
        assert!(safe_rel_path(d.path(), "").is_none());
        assert!(safe_rel_path(d.path(), "/a/b").unwrap().ends_with("a/b"));
    }

    #[tokio::test]
    async fn folder_sync_put_diff_delete() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("sync");
        let root_s = root.to_string_lossy().into_owned();
        let sink = Arc::new(Sink::default());
        let settings: SettingsFn = Arc::new(move || json!({"filesync_folder": root_s}));
        let fs = FolderSyncManager::with_state_file(sink.clone(), settings, None, d.path().join("state.json"));
        let raw = b"hello";
        let body = json!({"path": "sub/a.txt", "data": b64().encode(raw), "sha256": hex(&Sha256::digest(raw)), "mtime": 1000.0});
        assert!(fs.handle_file_put("dev", &body).await);
        let bad = json!({"path": "../x", "data": ""});
        assert!(!fs.handle_file_put("dev", &bad).await);
        let local = fs.build_manifest();
        assert_eq!(local["sub/a.txt"]["size"], 5);
        assert_eq!(local["sub/a.txt"]["mtime"], 1000.0);
        // remote matches -> nothing; remote has unknown new file -> pull
        let mut remote = local.clone();
        remote.insert("b.txt".into(), json!({"size": 1, "mtime": 1.0, "sha256": "zz"}));
        let diff = fs.compute_diff("dev", &remote, &local);
        assert_eq!(diff.pull, vec!["b.txt".to_string()]);
        // snapshot has a.txt unchanged locally and remote lacks it -> delete_local
        let diff = fs.compute_diff("dev", &Map::new(), &local);
        assert_eq!(diff.delete_local, vec!["sub/a.txt".to_string()]);
        fs.handle_remote_manifest("dev", "Phone", &remote).await;
        assert!(lock(&sink.0).iter().any(|(_, p)| p["type"] == PKT_PEAR_FILESYNC_GET && p["body"]["path"] == "b.txt"));
        assert!(fs.last_sync_at() > 0.0);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(d.path().join("state.json")).unwrap()).unwrap();
        assert!(saved["snapshots"]["dev"]["b.txt"].is_object());
        assert!(fs.handle_file_delete("dev", "sub/a.txt").await);
        assert!(!root.join("sub/a.txt").exists());
        assert!(!fs.send_file_entry("dev", "nope").await);
    }

    #[tokio::test]
    async fn peardrop_relay_receive() {
        let d = tempfile::tempdir().unwrap();
        let dl = d.path().to_string_lossy().into_owned();
        let sink = Arc::new(Sink::default());
        let updates = Arc::new(Mutex::new(0usize));
        let u2 = updates.clone();
        let pd = PearDropManager::new(
            sink.clone(),
            Arc::new(|_| "127.0.0.1".into()),
            Arc::new(|_| None),
            Arc::new(move || json!({"downloads_folder": dl})),
            Some(Arc::new(move |_r: &TransferRecord| *lock(&u2) += 1)),
        );
        let data = b"payload bytes";
        let pkt = json!({"id": 1, "type": PKT_PEAR_AIRDROP_OFFER,
            "body": {"transferId": "t1", "filename": "x.bin", "size": data.len(), "sha256": hex(&Sha256::digest(data)), "mode": "relay_chunks"}});
        let rec = pd.handle_offer_or_share("dev", "Phone", &pkt, true).await.unwrap();
        assert_eq!(rec.status, "transferring");
        pd.handle_relay_chunk("dev", &json!({"transferId": "t1", "data": b64().encode(data)})).await;
        pd.handle_relay_chunk("other", &json!({"transferId": "t1", "data": "AAAA"})).await;
        pd.handle_relay_chunk("dev", &json!({"transferId": "t1", "eof": true})).await;
        let rec = pd.get("t1").unwrap();
        assert_eq!(rec.status, "done");
        assert_eq!(std::fs::read(d.path().join("x.bin")).unwrap(), data);
        assert!(*lock(&updates) >= 3);
        assert_eq!(pd.list_transfers().len(), 1);
        assert!(lock(&sink.0).iter().any(|(_, p)| p["type"] == PKT_PEAR_AIRDROP_RESP));
        // text shares are not transfers
        let share = json!({"type": PKT_SHARE, "body": {"text": "hi"}});
        assert!(pd.handle_offer_or_share("dev", "Phone", &share, true).await.is_none());
    }

    #[tokio::test]
    async fn peardrop_tcp_send_and_receive() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src.txt");
        std::fs::write(&src, b"over tcp").unwrap();
        let dl = d.path().join("dl").to_string_lossy().into_owned();
        let sink = Arc::new(Sink::default());
        let pd = PearDropManager::new(
            sink.clone(),
            Arc::new(|_| "127.0.0.1".into()),
            Arc::new(|_| Some("lan".into())),
            Arc::new(move || json!({"downloads_folder": dl, "auto_accept_airdrop_trusted": true})),
            None,
        );
        let out = pd.send_file("dev", "Phone", src.to_str().unwrap()).await.unwrap();
        let offer = lock(&sink.0).iter().find(|(_, p)| p["type"] == PKT_PEAR_AIRDROP_OFFER).map(|x| x.1.clone()).unwrap();
        assert_eq!(offer["body"]["transferId"], out.transfer_id.as_str());
        // loop the offer back in as an incoming transfer from the "phone"
        let mut incoming = offer.clone();
        incoming["body"]["transferId"] = json!("in1");
        pd.handle_offer_or_share("dev", "Phone", &incoming, true).await.unwrap();
        for _ in 0..200 {
            if pd.get("in1").map(|r| r.status == "done" || r.status == "failed").unwrap_or(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let r = pd.get("in1").unwrap();
        assert_eq!(r.status, "done", "{}", r.error);
        assert_eq!(std::fs::read(&r.save_path).unwrap(), b"over tcp");
        pd.shutdown();
    }
}
