//! WebSocket relay client (transports.RelayClient + relay_server frame helpers).

use crate::protocol::{hex, Packet};
use base64::Engine;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::JoinHandle;

pub const WS_MAGIC: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub type BoxFut = Pin<Box<dyn Future<Output = ()> + Send>>;
pub type RelayPacketFn = Arc<dyn Fn(Packet, String) -> BoxFut + Send + Sync>;
pub type RelayPresenceFn = Arc<dyn Fn(String, bool) -> BoxFut + Send + Sync>;

pub fn compute_room_token(room: &str, secret: &str) -> String {
    use openssl::{hash::MessageDigest, pkey::PKey, sign::Signer};
    let Ok(key) = PKey::hmac(secret.as_bytes()) else { return String::new() };
    let Ok(mut signer) = Signer::new(MessageDigest::sha256(), &key) else { return String::new() };
    if signer.update(room.as_bytes()).is_err() {
        return String::new();
    }
    signer.sign_to_vec().map(|v| hex(&v)).unwrap_or_default()
}

pub fn ws_encode_frame(payload: &[u8], opcode: u8, mask: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | (opcode & 0x0f));
    let mbit = if mask { 0x80 } else { 0 };
    let len = payload.len();
    if len < 126 {
        out.push(mbit | len as u8);
    } else if len < 65536 {
        out.push(mbit | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(mbit | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    if mask {
        let mut m = [0u8; 4];
        let _ = openssl::rand::rand_bytes(&mut m);
        out.extend_from_slice(&m);
        out.extend(payload.iter().enumerate().map(|(i, b)| b ^ m[i % 4]));
    } else {
        out.extend_from_slice(payload);
    }
    out
}

/// Read one frame (continuations joined, capped at 32 MB). None on EOF/error.
pub async fn ws_read_frame<R: AsyncRead + Unpin + Send>(r: &mut R) -> Option<(u8, Vec<u8>)> {
    let (opcode, fin, mut data) = read_raw(r).await?;
    if fin {
        return Some((opcode, data));
    }
    loop {
        if data.len() >= 32 * 1024 * 1024 {
            break;
        }
        let (op, fin2, more) = read_raw(r).await?;
        data.extend_from_slice(&more);
        if op == 0 || op == opcode || fin2 {
            break;
        }
    }
    Some((opcode, data))
}

async fn read_raw<R: AsyncRead + Unpin>(r: &mut R) -> Option<(u8, bool, Vec<u8>)> {
    let mut hdr = [0u8; 2];
    r.read_exact(&mut hdr).await.ok()?;
    let fin = hdr[0] & 0x80 != 0;
    let opcode = hdr[0] & 0x0f;
    let masked = hdr[1] & 0x80 != 0;
    let mut len = (hdr[1] & 0x7f) as u64;
    if len == 126 {
        let mut b = [0u8; 2];
        r.read_exact(&mut b).await.ok()?;
        len = u16::from_be_bytes(b) as u64;
    } else if len == 127 {
        let mut b = [0u8; 8];
        r.read_exact(&mut b).await.ok()?;
        len = u64::from_be_bytes(b);
    }
    if len > 64 * 1024 * 1024 {
        return None;
    }
    let mut mask = [0u8; 4];
    if masked {
        r.read_exact(&mut mask).await.ok()?;
    }
    let mut data = vec![0u8; len as usize];
    r.read_exact(&mut data).await.ok()?;
    if masked {
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Some((opcode, fin, data))
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

type Writer = tokio::io::WriteHalf<Box<dyn Io>>;

pub struct RelayClient {
    pub url: String,
    pub device_id: String,
    pub room: String,
    pub secret: String,
    on_packet: RelayPacketFn,
    on_presence: RelayPresenceFn,
    running: AtomicBool,
    connected: AtomicBool,
    writer: tokio::sync::Mutex<Option<Writer>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl RelayClient {
    pub fn new(url: &str, device_id: &str, room: &str, secret: &str, on_packet: RelayPacketFn,
               on_presence: RelayPresenceFn) -> Arc<Self> {
        Arc::new(RelayClient {
            url: url.into(),
            device_id: device_id.into(),
            room: room.into(),
            secret: secret.into(),
            on_packet,
            on_presence,
            running: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            writer: tokio::sync::Mutex::new(None),
            task: Mutex::new(None),
        })
    }

    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn start(self: &Arc<Self>) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        let h = tokio::spawn(async move { me.run_loop().await });
        if let Ok(mut t) = self.task.lock() {
            *t = Some(h);
        }
    }

    pub async fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
        if let Some(mut w) = self.writer.lock().await.take() {
            let _ = w.shutdown().await;
        }
        let h = self.task.lock().ok().and_then(|mut t| t.take());
        if let Some(h) = h {
            h.abort();
            let _ = h.await;
        }
    }

    async fn run_loop(self: Arc<Self>) {
        let mut backoff = 1.5f64;
        while self.running.load(Ordering::SeqCst) {
            match self.connect_once().await {
                Ok(()) => backoff = 1.5,
                Err(e) => tracing::debug!("relay {}: {e}", self.url),
            }
            self.connected.store(false, Ordering::SeqCst);
            *self.writer.lock().await = None;
            tokio::time::sleep(Duration::from_secs_f64(backoff)).await;
            backoff = (backoff * 1.6).min(30.0);
        }
    }

    fn parse_url(&self) -> anyhow::Result<(bool, String, u16, String)> {
        let url = self.url.trim();
        let (scheme, rest) = url.split_once("://").ok_or_else(|| anyhow::anyhow!("bad relay url"))?;
        let tls = scheme.eq_ignore_ascii_case("wss");
        let (hostport, path) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, "/".to_string()),
        };
        let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
        let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
            let (h, p) = h.split_once(']').unwrap_or((h, ""));
            (h.to_string(), p.trim_start_matches(':').parse().ok())
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), p.parse().ok()),
                None => (hostport.to_string(), None),
            }
        };
        let host = if host.is_empty() { "127.0.0.1".to_string() } else { host.to_lowercase() };
        let path = path.split(['?', '#']).next().unwrap_or("/").to_string();
        let path = if path.is_empty() { "/".into() } else { path };
        Ok((tls, host, port.unwrap_or(if tls { 443 } else { 8765 }), path))
    }

    async fn connect_once(&self) -> anyhow::Result<()> {
        let (tls, host, port, path) = self.parse_url()?;
        let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
        let stream: Box<dyn Io> = if tls {
            let connector = openssl::ssl::SslConnector::builder(openssl::ssl::SslMethod::tls())?.build();
            let ssl = connector.configure()?.into_ssl(&host)?;
            let mut s = tokio_openssl::SslStream::new(ssl, tcp)?;
            Pin::new(&mut s).connect().await?;
            Box::new(s)
        } else {
            Box::new(tcp)
        };
        let (mut rd, mut wr) = tokio::io::split(stream);
        let mut keyb = [0u8; 16];
        let _ = openssl::rand::rand_bytes(&mut keyb);
        let b64 = base64::engine::general_purpose::STANDARD;
        let ws_key = b64.encode(keyb);
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        wr.write_all(req.as_bytes()).await?;
        // Read the HTTP response head byte by byte (it is tiny) so no frame bytes are lost.
        let mut head = Vec::new();
        let read_head = async {
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && !head.ends_with(b"\n\n") {
                if rd.read(&mut b).await? == 0 || head.len() > 16384 {
                    anyhow::bail!("relay closed during handshake");
                }
                head.push(b[0]);
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(10), read_head).await??;
        let text = String::from_utf8_lossy(&head).to_string();
        let mut lines = text.lines();
        let status = lines.next().unwrap_or("");
        if !status.contains("101") {
            anyhow::bail!("Relay handshake failed: {status:?}");
        }
        let mut accept = String::new();
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                    accept = v.trim().to_string();
                }
            }
        }
        let expected = b64.encode(openssl::sha::sha1(format!("{ws_key}{WS_MAGIC}").as_bytes()));
        if accept != expected {
            anyhow::bail!("Invalid Sec-WebSocket-Accept from relay");
        }
        let auth = json!({
            "action": "auth", "room": self.room, "device_id": self.device_id,
            "room_token": compute_room_token(&self.room, &self.secret),
        });
        wr.write_all(&ws_encode_frame(auth.to_string().as_bytes(), 0x1, true)).await?;
        *self.writer.lock().await = Some(wr);
        self.connected.store(true, Ordering::SeqCst);

        while self.running.load(Ordering::SeqCst) {
            let Some((opcode, payload)) = ws_read_frame(&mut rd).await else { break };
            match opcode {
                0x8 => break,
                0x9 => {
                    if let Some(w) = self.writer.lock().await.as_mut() {
                        w.write_all(&ws_encode_frame(&payload, 0xA, true)).await?;
                    }
                }
                0x1 => {
                    let Ok(Value::Object(msg)) = serde_json::from_slice::<Value>(&payload) else { continue };
                    match msg.get("action").and_then(Value::as_str) {
                        Some("ready") => {
                            for pid in msg.get("peers").and_then(Value::as_array).cloned().unwrap_or_default() {
                                if let Some(pid) = pid.as_str() {
                                    (self.on_presence)(pid.to_string(), true).await;
                                }
                            }
                        }
                        Some("presence") => {
                            let pid = msg.get("device_id").and_then(Value::as_str).unwrap_or("");
                            if !pid.is_empty() {
                                let online = msg.get("online").map(crate::protocol::truthy).unwrap_or(false);
                                (self.on_presence)(pid.to_string(), online).await;
                            }
                        }
                        Some("packet") => {
                            let sender = msg.get("from").and_then(Value::as_str).unwrap_or("").to_string();
                            if let Some(Value::Object(pkt)) = msg.get("packet") {
                                if !sender.is_empty() {
                                    (self.on_packet)(pkt.clone(), sender).await;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub async fn send_packet(&self, target: &str, pkt: &Packet) -> bool {
        if !self.connected() {
            return false;
        }
        let env = json!({"action": "packet", "to": target, "packet": pkt});
        let frame = ws_encode_frame(env.to_string().as_bytes(), 0x1, true);
        let mut guard = self.writer.lock().await;
        let Some(w) = guard.as_mut() else { return false };
        if w.write_all(&frame).await.is_err() {
            self.connected.store(false, Ordering::SeqCst);
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_token_is_hmac_sha256() {
        // python3 -c "import hmac,hashlib;print(hmac.new(b'secret',b'room',hashlib.sha256).hexdigest())"
        assert_eq!(compute_room_token("room", "secret"),
                   "1f472eb4d4563f45a9c5f97b225ebbb38f39a760ebd63b32db803cc2f3eab116");
    }

    #[tokio::test]
    async fn frame_roundtrip() {
        for size in [0usize, 5, 200, 70000] {
            let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            for mask in [false, true] {
                let enc = ws_encode_frame(&payload, 0x1, mask);
                let mut cur = std::io::Cursor::new(enc);
                let (op, data) = ws_read_frame(&mut cur).await.unwrap();
                assert_eq!(op, 1);
                assert_eq!(data, payload);
            }
        }
    }
}
