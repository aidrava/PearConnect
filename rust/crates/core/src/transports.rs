//! Port of transports.py: UDP discovery, TCP+TLS (KDE Connect role rules), LinkSession,
//! Bluetooth RFCOMM, relay links and the TransportManager watchdog.

use crate::protocol::*;
use crate::relay::{BoxFut, RelayClient};
use crate::sys;
use crate::tls::{peer_der, BoxIo, LineReader, TlsContexts};
use crate::util::OnDrop;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpSocket, UdpSocket};
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type SharedSettings = Arc<RwLock<Settings>>;
pub type SharedRegistry = Arc<Mutex<DeviceRegistry>>;

pub fn setting_bool(s: &SharedSettings, key: &str, default: bool) -> bool {
    s.read().map(|g| get_bool(&g, key, default)).unwrap_or(default)
}

pub fn setting_str(s: &SharedSettings, key: &str) -> String {
    s.read().map(|g| str_or(&g, key, "")).unwrap_or_default()
}

/// Daemon hooks (TransportManager on_packet / on_presence callbacks).
pub trait TransportHandler: Send + Sync + 'static {
    fn on_packet(&self, device_id: String, pkt: Packet, transport: String) -> BoxFuture<()>;
    fn on_presence(&self, rec: DeviceRecord, transport: String, online: bool) -> BoxFuture<()>;
}

pub fn transport_priority(t: &str) -> u32 {
    match t {
        "lan" => 0,
        "mesh" => 1,
        "relay" => 2,
        "bluetooth" => 3,
        _ => 99,
    }
}

type Writer = Box<dyn AsyncWrite + Send + Unpin>;
/// transport name -> session, in registration order.
type DeviceLinks = Vec<(String, Arc<LinkSession>)>;

enum LinkSender {
    Stream(tokio::sync::Mutex<Writer>),
    Relay(Arc<RelayClient>),
}

/// Active packet stream over TLS socket, relay or Bluetooth.
pub struct LinkSession {
    pub device_id: String,
    pub transport_name: String,
    pub peer_ip: String,
    pub connected_at: f64,
    alive: AtomicBool,
    sender: LinkSender,
    close_tx: watch::Sender<bool>,
}

impl LinkSession {
    fn new(device_id: &str, transport: &str, peer_ip: &str, sender: LinkSender) -> Arc<Self> {
        let (close_tx, _) = watch::channel(false);
        Arc::new(LinkSession {
            device_id: device_id.into(),
            transport_name: transport.into(),
            peer_ip: peer_ip.into(),
            connected_at: now_secs(),
            alive: AtomicBool::new(true),
            sender,
            close_tx,
        })
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub async fn send(&self, pkt: &Packet) -> bool {
        if !self.alive() {
            return false;
        }
        match &self.sender {
            LinkSender::Stream(w) => {
                let data = encode_packet(pkt);
                let res = tokio::time::timeout(Duration::from_secs(60), async {
                    let mut g = w.lock().await;
                    g.write_all(&data).await?;
                    g.flush().await
                })
                .await;
                match res {
                    Ok(Ok(())) => true,
                    _ => {
                        self.alive.store(false, Ordering::SeqCst);
                        let _ = self.close_tx.send(true);
                        false
                    }
                }
            }
            LinkSender::Relay(rc) => rc.send_packet(&self.device_id, pkt).await,
        }
    }

    pub async fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self.close_tx.send(true);
        if let LinkSender::Stream(w) = &self.sender {
            if let Ok(mut g) = tokio::time::timeout(Duration::from_secs(1), w.lock()).await {
                let _ = tokio::time::timeout(Duration::from_secs(1), g.shutdown()).await;
            }
        }
    }
}

pub struct TransportManager {
    pub device_id: String,
    device_name: RwLock<String>,
    cert_fp: String,
    pub registry: SharedRegistry,
    settings: SharedSettings,
    pub tls: TlsContexts,
    handler: OnceLock<Arc<dyn TransportHandler>>,
    port: AtomicU16,
    running: AtomicBool,
    links: Mutex<HashMap<String, DeviceLinks>>,
    connecting: Mutex<HashSet<String>>,
    bt_retry_after: Mutex<HashMap<String, Instant>>,
    relay_clients: Mutex<HashMap<String, Arc<RelayClient>>>,
    udp: Mutex<Option<Arc<UdpSocket>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    mdns: Mutex<Vec<tokio::process::Child>>,
    pear_id_cache: Mutex<Option<(Instant, String)>>,
}

impl TransportManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(device_id: &str, device_name: &str, cert_fp: &str, tls: TlsContexts,
               registry: SharedRegistry, settings: SharedSettings, port: u16) -> Arc<Self> {
        Arc::new(TransportManager {
            device_id: device_id.into(),
            device_name: RwLock::new(device_name.into()),
            cert_fp: cert_fp.into(),
            registry,
            settings,
            tls,
            handler: OnceLock::new(),
            port: AtomicU16::new(port),
            running: AtomicBool::new(false),
            links: Mutex::new(HashMap::new()),
            connecting: Mutex::new(HashSet::new()),
            bt_retry_after: Mutex::new(HashMap::new()),
            relay_clients: Mutex::new(HashMap::new()),
            udp: Mutex::new(None),
            tasks: Mutex::new(vec![]),
            mdns: Mutex::new(vec![]),
            pear_id_cache: Mutex::new(None),
        })
    }

    pub fn set_handler(&self, h: Arc<dyn TransportHandler>) {
        let _ = self.handler.set(h);
    }

    pub fn port(&self) -> u16 {
        self.port.load(Ordering::SeqCst)
    }

    pub fn device_name(&self) -> String {
        self.device_name.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn set_device_name(&self, name: &str) {
        if let Ok(mut g) = self.device_name.write() {
            *g = name.into();
        }
    }

    fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn identity(&self) -> Packet {
        make_identity_packet(&self.device_id, &self.device_name(), self.port())
    }

    pub fn connecting_snapshot(&self) -> HashSet<String> {
        self.connecting.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn try_mark_connecting(&self, key: &str) -> bool {
        self.connecting.lock().map(|mut g| g.insert(key.to_string())).unwrap_or(false)
    }

    fn unmark_guard(self: &Arc<Self>, key: &str) -> OnDrop<impl FnOnce()> {
        let (me, key) = (Arc::downgrade(self), key.to_string());
        OnDrop::new(move || {
            if let Some(me) = me.upgrade() {
                if let Ok(mut g) = me.connecting.lock() {
                    g.remove(&key);
                }
            }
        })
    }

    /// Cached Pear ID hash (secret-tool can be slow; refreshed every 10 min).
    pub async fn pear_id_hash(&self) -> String {
        if let Ok(g) = self.pear_id_cache.lock() {
            if let Some((at, v)) = g.as_ref() {
                if at.elapsed() < Duration::from_secs(600) {
                    return v.clone();
                }
            }
        }
        let v = tokio::task::spawn_blocking(pear_id_hash).await.unwrap_or_default();
        if let Ok(mut g) = self.pear_id_cache.lock() {
            *g = Some((Instant::now(), v.clone()));
        }
        v
    }

    fn spawn_task<F: Future<Output = ()> + Send + 'static>(&self, f: F) {
        let h = tokio::spawn(f);
        if let Ok(mut t) = self.tasks.lock() {
            t.retain(|h| !h.is_finished());
            t.push(h);
        }
    }

    pub async fn start(self: &Arc<Self>) -> anyhow::Result<u16> {
        self.running.store(true, Ordering::SeqCst);
        let sock = TcpSocket::new_v4()?;
        sock.set_reuseaddr(true)?;
        sock.bind(std::net::SocketAddr::from(([0, 0, 0, 0], self.port())))?;
        let listener = sock.listen(100)?;
        let port = listener.local_addr()?.port();
        self.port.store(port, Ordering::SeqCst);

        let me = self.clone();
        self.spawn_task(async move {
            loop {
                match listener.accept().await {
                    Ok((tcp, addr)) => {
                        let me2 = me.clone();
                        tokio::spawn(async move { me2.handle_incoming_tcp(tcp, addr.ip().to_string()).await });
                    }
                    Err(e) => {
                        tracing::warn!("accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        });

        match UdpSocket::bind(("0.0.0.0", port)).await {
            Ok(u) => {
                let _ = u.set_broadcast(true);
                let u = Arc::new(u);
                if let Ok(mut g) = self.udp.lock() {
                    *g = Some(u.clone());
                }
                let me = self.clone();
                self.spawn_task(async move {
                    let mut buf = vec![0u8; 65536];
                    loop {
                        match u.recv_from(&mut buf).await {
                            Ok((n, addr)) => me.handle_udp_datagram(&buf[..n], addr.ip().to_string()),
                            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                        }
                    }
                });
            }
            Err(e) => tracing::warn!("UDP discovery unavailable: {e}"),
        }

        self.start_mdns();
        self.sync_relays();
        let me = self.clone();
        self.spawn_task(async move {
            while me.running() {
                me.broadcast_identity().await;
                tokio::time::sleep(Duration::from_secs(8)).await;
            }
        });
        let me = self.clone();
        self.spawn_task(async move { me.watchdog_loop().await });
        Ok(port)
    }

    pub async fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        let tasks: Vec<JoinHandle<()>> = self.tasks.lock().map(|mut t| t.drain(..).collect()).unwrap_or_default();
        for t in tasks {
            t.abort();
        }
        let relays: Vec<Arc<RelayClient>> = self.relay_clients.lock().map(|mut g| g.drain().map(|(_, v)| v).collect()).unwrap_or_default();
        for rc in relays {
            rc.stop().await;
        }
        let links: Vec<Arc<LinkSession>> = self
            .links
            .lock()
            .map(|mut g| g.drain().flat_map(|(_, v)| v.into_iter().map(|(_, s)| s)).collect())
            .unwrap_or_default();
        for l in links {
            l.close().await;
        }
        if let Ok(mut g) = self.udp.lock() {
            *g = None;
        }
        let kids: Vec<tokio::process::Child> = self.mdns.lock().map(|mut g| g.drain(..).collect()).unwrap_or_default();
        for mut k in kids {
            let _ = k.start_kill();
        }
    }

    fn start_mdns(&self) {
        for svc in [MDNS_PEAR_TYPE, MDNS_KDE_TYPE] {
            let child = tokio::process::Command::new("avahi-publish-service")
                .args([
                    self.device_name(),
                    svc.to_string(),
                    self.port().to_string(),
                    format!("id={}", self.device_id),
                    "type=desktop".into(),
                    "protocol=8".into(),
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn();
            if let (Ok(c), Ok(mut g)) = (child, self.mdns.lock()) {
                g.push(c);
            }
        }
    }

    pub async fn broadcast_identity(&self) {
        let udp = self.udp.lock().ok().and_then(|g| g.clone());
        let Some(udp) = udp else { return };
        let pkt = encode_packet(&self.identity());
        let mut targets: Vec<String> = vec!["255.255.255.255".into()];
        let ips = tokio::task::spawn_blocking(sys::local_ipv4_addresses).await.unwrap_or_default();
        for ip in ips {
            let p: Vec<&str> = ip.split('.').collect();
            if p.len() == 4 {
                let t = format!("{}.{}.{}.255", p[0], p[1], p[2]);
                if !targets.contains(&t) {
                    targets.push(t);
                }
            }
        }
        for t in targets {
            let _ = udp.send_to(&pkt, (t.as_str(), DEFAULT_PORT)).await;
        }
    }

    async fn watchdog_loop(self: Arc<Self>) {
        while self.running() {
            self.sync_relays();
            let mesh_on = setting_bool(&self.settings, "mesh_enabled", true);
            let bt_on = setting_bool(&self.settings, "bluetooth_fallback", true);
            let paired = self.registry.lock().map(|r| r.paired_devices()).unwrap_or_default();
            let mut need_bt_scan = false;
            for dev in &paired {
                let best = self.best_transport(&dev.device_id);
                if matches!(best.as_deref(), Some("lan") | Some("mesh")) {
                    continue;
                }
                let port = if dev.lan_port > 0 { dev.lan_port as u16 } else { DEFAULT_PORT };
                if mesh_on {
                    for mip in &dev.mesh_ips {
                        if self.running() {
                            self.spawn_connect(mip.clone(), port, "mesh");
                        }
                    }
                }
                if !dev.lan_ip.is_empty() {
                    self.spawn_connect(dev.lan_ip.clone(), port, "lan");
                }
                if bt_on && self.best_transport(&dev.device_id).is_none() {
                    if !dev.bt_mac.is_empty() {
                        self.probe_bluetooth(&dev.bt_mac);
                    } else {
                        need_bt_scan = true;
                    }
                }
            }
            if need_bt_scan || (bt_on && paired.is_empty()) {
                let linked: HashSet<String> = self
                    .links
                    .lock()
                    .map(|g| {
                        g.values()
                            .flat_map(|v| v.iter())
                            .filter(|(t, s)| t == "bluetooth" && s.alive())
                            .map(|(_, s)| s.peer_ip.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let macs = tokio::task::spawn_blocking(|| {
                    pearconnect_features::network_bluetooth::bonded_bluetooth_macs(true)
                })
                .await
                .unwrap_or_default();
                for mac in macs {
                    if !linked.contains(&mac) {
                        self.probe_bluetooth(&mac);
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }

    pub fn spawn_connect(self: &Arc<Self>, ip: String, port: u16, kind: &'static str) {
        let me = self.clone();
        tokio::spawn(async move {
            me.connect_direct(&ip, port, kind).await;
        });
    }

    fn probe_bluetooth(self: &Arc<Self>, mac: &str) {
        let mac = mac.trim().to_uppercase();
        if mac.is_empty() {
            return;
        }
        let now = Instant::now();
        {
            let Ok(mut g) = self.bt_retry_after.lock() else { return };
            if g.get(&mac).is_some_and(|t| now < *t) {
                return;
            }
            if self.connecting_snapshot().contains(&format!("bluetooth:{mac}")) {
                return;
            }
            g.insert(mac.clone(), now + Duration::from_secs(20));
        }
        let me = self.clone();
        self.spawn_task(async move {
            me.connect_bluetooth(&mac).await;
        });
    }

    fn set_bt_retry(&self, mac: &str, secs: u64) {
        if let Ok(mut g) = self.bt_retry_after.lock() {
            g.insert(mac.to_string(), Instant::now() + Duration::from_secs(secs));
        }
    }

    /// RFCOMM + TLS link to a nearby PearConnect phone (no shared network needed).
    pub async fn connect_bluetooth(self: &Arc<Self>, mac: &str) -> bool {
        use pearconnect_features::network_bluetooth as nb;
        let mac = mac.trim().to_uppercase();
        let key = format!("bluetooth:{mac}");
        if !self.running() || mac.is_empty() || !self.try_mark_connecting(&key) {
            return false;
        }
        let _unmark = self.unmark_guard(&key);
        let res: anyhow::Result<bool> = async {
            let m2 = mac.clone();
            let channel = tokio::task::spawn_blocking(move || nb::discover_spp_channel(&m2, nb::PEARCONNECT_BT_UUID))
                .await
                .ok()
                .flatten();
            let Some(channel) = channel else {
                self.set_bt_retry(&mac, 30);
                return Ok(false);
            };
            if !self.running() {
                return Ok(false);
            }
            let stream = nb::RfcommStream::connect(&mac, channel, Duration::from_secs(10)).await?;
            let mut io: BoxIo = Box::new(stream);
            io.write_all(&encode_packet(&self.identity())).await?;
            let mut lr = LineReader::new(io);
            let raw = lr.read_line(Duration::from_secs(8)).await;
            let peer = raw.as_deref().and_then(decode_packet);
            let Some(peer) = peer.filter(|p| pkt_type(p) == PKT_IDENTITY) else { return Ok(false) };
            let (io, left) = lr.into_parts();
            let tls = self.tls.accept(io, left, Duration::from_secs(10)).await?;
            self.set_bt_retry(&mac, 5);
            self.run_session(tls, peer, &mac, "bluetooth").await;
            Ok(true)
        }
        .await;
        match res {
            Ok(v) => v,
            Err(e) => {
                tracing::info!("Bluetooth link to {mac} failed: {e}");
                false
            }
        }
    }

    pub fn sync_relays(self: &Arc<Self>) {
        if !setting_bool(&self.settings, "relay_enabled", true) {
            return;
        }
        let default_relay = setting_str(&self.settings, "relay_url").trim().to_string();
        let paired = self.registry.lock().map(|r| r.paired_devices()).unwrap_or_default();
        for dev in paired {
            let url = if dev.relay_url.is_empty() { default_relay.clone() } else { dev.relay_url.trim().to_string() };
            if url.is_empty() || dev.relay_room.is_empty() || dev.relay_secret.is_empty() {
                continue;
            }
            let key = format!("{url}|{}", dev.relay_room);
            let Ok(mut clients) = self.relay_clients.lock() else { return };
            if clients.contains_key(&key) {
                continue;
            }
            let me = Arc::downgrade(self);
            let on_pkt: crate::relay::RelayPacketFn = Arc::new(move |pkt: Packet, sender: String| -> BoxFut {
                let me = me.clone();
                Box::pin(async move {
                    let handler = me.upgrade().and_then(|m| m.handler.get().cloned());
                    if let Some(handler) = handler {
                        handler.on_packet(sender, pkt, "relay".into()).await;
                    }
                })
            });
            let me = Arc::downgrade(self);
            let key2 = key.clone();
            let on_pres: crate::relay::RelayPresenceFn = Arc::new(move |sender: String, online: bool| -> BoxFut {
                let me = me.clone();
                let key = key2.clone();
                Box::pin(async move {
                    let Some(me) = me.upgrade() else { return };
                    let rec = me.registry.lock().ok().and_then(|r| r.get(&sender).cloned());
                    let Some(rec) = rec else { return };
                    if online {
                        let rc = me.relay_clients.lock().ok().and_then(|g| g.get(&key).cloned());
                        if let Some(rc) = rc {
                            let sess = LinkSession::new(&sender, "relay", "", LinkSender::Relay(rc));
                            me.register_link(rec, sess).await;
                        }
                    } else {
                        me.remove_link(&sender, "relay", None).await;
                    }
                })
            });
            let rc = RelayClient::new(&url, &self.device_id, &dev.relay_room, &dev.relay_secret, on_pkt, on_pres);
            clients.insert(key, rc.clone());
            rc.start();
        }
    }

    fn handle_udp_datagram(self: &Arc<Self>, data: &[u8], ip: String) {
        let Some(pkt) = decode_packet(data) else { return };
        if pkt_type(&pkt) != PKT_IDENTITY {
            return;
        }
        let body = pkt_body(&pkt);
        let did = str_or(&body, "deviceId", "");
        if did.is_empty() || did == self.device_id {
            return;
        }
        let port = int_or(&body, "tcpPort", DEFAULT_PORT as i64);
        let port = u16::try_from(port).unwrap_or(DEFAULT_PORT);
        let kind = if ip.starts_with("100.") { "mesh" } else { "lan" };
        self.spawn_connect(ip, port, kind);
    }

    /// We connect: send identity, read theirs, then act as TLS *server* (KDE Connect rule).
    pub async fn connect_direct(self: &Arc<Self>, ip: &str, port: u16, kind: &str) -> bool {
        let target = format!("{ip}:{port}");
        if !self.try_mark_connecting(&target) {
            return false;
        }
        let _unmark = self.unmark_guard(&target);
        let res: anyhow::Result<bool> = async {
            let tcp = match tokio::time::timeout(Duration::from_secs(4), tokio::net::TcpStream::connect((ip, port))).await {
                Ok(Ok(t)) => t,
                _ => return Ok(false),
            };
            let _ = tcp.set_nodelay(true);
            let mut io: BoxIo = Box::new(tcp);
            io.write_all(&encode_packet(&self.identity())).await?;
            let mut lr = LineReader::new(io);
            let Some(raw) = lr.read_line(Duration::from_secs(6)).await else { return Ok(false) };
            let Some(peer) = decode_packet(&raw).filter(|p| pkt_type(p) == PKT_IDENTITY) else { return Ok(false) };
            let (io, left) = lr.into_parts();
            let Ok(tls) = self.tls.accept(io, left, Duration::from_secs(8)).await else { return Ok(false) };
            self.run_session(tls, peer, ip, kind).await;
            Ok(true)
        }
        .await;
        res.unwrap_or(false)
    }

    /// They connect: read identity, reply with ours, then act as TLS *client*.
    async fn handle_incoming_tcp(self: Arc<Self>, tcp: tokio::net::TcpStream, ip: String) {
        let _ = tcp.set_nodelay(true);
        let io: BoxIo = Box::new(tcp);
        let mut lr = LineReader::new(io);
        let Some(raw) = lr.read_line(Duration::from_secs(8)).await else { return };
        let Some(peer) = decode_packet(&raw).filter(|p| pkt_type(p) == PKT_IDENTITY) else { return };
        let (mut io, left) = lr.into_parts();
        if io.write_all(&encode_packet(&self.identity())).await.is_err() {
            return;
        }
        let Ok(tls) = self.tls.connect(io, left, Duration::from_secs(8)).await else { return };
        let kind = if ip.starts_with("100.") { "mesh" } else { "lan" };
        self.run_session(tls, peer, &ip, kind).await;
    }

    async fn run_session<S: crate::tls::IoStream>(self: &Arc<Self>, tls: tokio_openssl::SslStream<S>, peer_pkt: Packet,
                                                  peer_ip: &str, kind: &str) {
        let body = pkt_body(&peer_pkt);
        let did = body.get("deviceId").map(py_str).unwrap_or_default();
        if did.is_empty() || did == self.device_id {
            return;
        }
        let fp = peer_der(&tls).map(|d| cert_fingerprint_from_der(&d)).unwrap_or_default();
        let rec = {
            let Ok(mut reg) = self.registry.lock() else { return };
            let mut rec = reg
                .get(&did)
                .cloned()
                .unwrap_or_else(|| DeviceRecord::new(&did, &str_or(&body, "deviceName", &did)));
            if rec.paired && !rec.cert_fingerprint.is_empty() && !fp.is_empty() && fp != rec.cert_fingerprint {
                tracing::warn!("rejecting {did}: TLS certificate changed");
                return;
            }
            rec.name = str_or(&body, "deviceName", &rec.name);
            rec.device_type = str_or(&body, "deviceType", &rec.device_type);
            let caps = |k: &str, old: &Vec<String>| -> Vec<String> {
                match body.get(k) {
                    Some(Value::Array(a)) if !a.is_empty() => a.iter().map(py_str).collect(),
                    _ => old.clone(),
                }
            };
            rec.capabilities_in = caps("incomingCapabilities", &rec.capabilities_in);
            rec.capabilities_out = caps("outgoingCapabilities", &rec.capabilities_out);
            rec.pear_connect = get_bool(&body, "pearConnect", false)
                || rec.capabilities_in.iter().chain(rec.capabilities_out.iter()).any(|c| c.starts_with("pearconnect."));
            if kind == "lan" && !peer_ip.is_empty() && !peer_ip.starts_with("127.") {
                rec.lan_ip = peer_ip.into();
                let fallback = if rec.lan_port != 0 { rec.lan_port } else { DEFAULT_PORT as i64 };
                rec.lan_port = int_or(&body, "tcpPort", fallback);
            } else if kind == "usb" && rec.lan_ip.starts_with("127.") {
                rec.lan_ip.clear();
            } else if kind == "mesh" && !peer_ip.is_empty() && !rec.mesh_ips.iter().any(|m| m == peer_ip) {
                rec.mesh_ips.push(peer_ip.into());
            } else if kind == "bluetooth" && !peer_ip.is_empty() {
                rec.bt_mac = peer_ip.to_uppercase();
            }
            if !fp.is_empty() && rec.cert_fingerprint.is_empty() {
                rec.cert_fingerprint = fp.clone();
            }
            rec.last_seen = now_secs();
            rec.last_transport = kind.into();
            reg.upsert(rec)
        };

        let (rd, wr) = tokio::io::split(tls);
        let sess = LinkSession::new(&did, kind, peer_ip, LinkSender::Stream(tokio::sync::Mutex::new(Box::new(wr))));
        let mut close_rx = sess.close_tx.subscribe();
        // If this future is aborted (USB detach, shutdown) still unregister the link.
        let guard = {
            let (tm, d, k, s) = (Arc::downgrade(self), did.clone(), kind.to_string(), sess.clone());
            OnDrop::new(move || {
                if let (Some(tm), Ok(h)) = (tm.upgrade(), tokio::runtime::Handle::try_current()) {
                    h.spawn(async move {
                        tm.remove_link(&d, &k, Some(&s)).await;
                        s.close().await;
                    });
                }
            })
        };
        self.register_link(rec.clone(), sess.clone()).await;

        // PearConnect enrichment + mesh metadata
        let (mesh, btmac) = tokio::task::spawn_blocking(|| (sys::mesh_network_info(), sys::local_bluetooth_mac()))
            .await
            .unwrap_or_default();
        let pear_id = self.pear_id_hash().await;
        sess.send(&build_packet(PKT_PEAR_IDENTITY, json!({
            "deviceId": self.device_id,
            "deviceName": self.device_name(),
            "deviceType": "desktop",
            "os": "pearOS",
            "pearIdHash": pear_id,
            "certFingerprint": self.cert_fp,
            "btMac": btmac,
            "meshIps": mesh.get("mesh_ips").cloned().unwrap_or(json!([])),
        }))).await;
        if rec.paired {
            let relay_url = if rec.relay_url.is_empty() { setting_str(&self.settings, "relay_url") } else { rec.relay_url.clone() };
            sess.send(&build_packet(PKT_PEAR_MESH, json!({
                "meshIps": mesh.get("mesh_ips").cloned().unwrap_or(json!([])),
                "tailscaleDns": mesh.get("tailscale_dns").cloned().unwrap_or(json!("")),
                "wireguardPubkey": mesh.get("wireguard_pubkey").cloned().unwrap_or(json!("")),
                "relayUrl": relay_url,
                "relayRoom": rec.relay_room,
                "relaySecret": rec.relay_secret,
                "btMac": btmac,
            }))).await;
        }

        let mut reader = LineReader::new(rd);
        while self.running() && sess.alive() {
            let line = tokio::select! {
                l = reader.read_line(Duration::from_secs(90)) => l,
                _ = close_rx.changed() => None,
            };
            let Some(line) = line else { break };
            if let Some(pkt) = decode_packet(&line) {
                if let Some(h) = self.handler.get().cloned() {
                    // never let one bad packet drop the link: the handler catches its own errors,
                    // and a panic inside it is contained by running it as a task.
                    let did2 = did.clone();
                    let kind2 = kind.to_string();
                    let t = tokio::spawn(async move { h.on_packet(did2, pkt, kind2).await });
                    if let Err(e) = t.await {
                        tracing::warn!("packet handler for {did} panicked: {e}");
                    }
                }
            }
        }
        guard.disarm();
        self.remove_link(&did, kind, Some(&sess)).await;
        sess.close().await;
    }

    async fn register_link(&self, rec: DeviceRecord, sess: Arc<LinkSession>) {
        let old = {
            let Ok(mut links) = self.links.lock() else { return };
            let per = links.entry(rec.device_id.clone()).or_default();
            let old = per.iter().position(|(t, _)| *t == sess.transport_name).map(|i| per.remove(i).1);
            per.push((sess.transport_name.clone(), sess.clone()));
            old
        };
        if let Some(old) = old {
            if !Arc::ptr_eq(&old, &sess) {
                old.close().await;
            }
        }
        let best = self.best_transport(&rec.device_id).unwrap_or_else(|| sess.transport_name.clone());
        let rec = {
            let Ok(mut reg) = self.registry.lock() else { return };
            let mut r = reg.get(&rec.device_id).cloned().unwrap_or(rec);
            r.last_seen = now_secs();
            r.last_transport = best;
            reg.upsert(r)
        };
        if let Some(h) = self.handler.get().cloned() {
            h.on_presence(rec, sess.transport_name.clone(), true).await;
        }
    }

    pub async fn remove_link(&self, device_id: &str, transport: &str, expected: Option<&Arc<LinkSession>>) {
        let removed = {
            let Ok(mut links) = self.links.lock() else { return };
            let Some(per) = links.get_mut(device_id) else { return };
            let Some(i) = per.iter().position(|(t, _)| t == transport) else { return };
            if let Some(exp) = expected {
                if !Arc::ptr_eq(&per[i].1, exp) {
                    return;
                }
            }
            per.remove(i);
            true
        };
        if !removed {
            return;
        }
        let best = self.best_transport(device_id).unwrap_or_default();
        let rec = {
            let Ok(mut reg) = self.registry.lock() else { return };
            let Some(r) = reg.get_mut(device_id) else { return };
            r.last_transport = best;
            let r = r.clone();
            reg.save();
            r
        };
        if let Some(h) = self.handler.get().cloned() {
            h.on_presence(rec, transport.into(), false).await;
        }
    }

    pub fn active_transports(&self, device_id: &str) -> Vec<String> {
        let mut ts: Vec<String> = self
            .links
            .lock()
            .ok()
            .and_then(|g| g.get(device_id).map(|per| per.iter().filter(|(_, s)| s.alive()).map(|(t, _)| t.clone()).collect()))
            .unwrap_or_default();
        ts.sort_by_key(|t| transport_priority(t));
        ts
    }

    pub fn best_transport(&self, device_id: &str) -> Option<String> {
        self.active_transports(device_id).into_iter().next()
    }

    pub fn get_peer_ip(&self, device_id: &str) -> String {
        if let Ok(g) = self.links.lock() {
            if let Some(per) = g.get(device_id) {
                for t in ["lan", "mesh"] {
                    if let Some((_, s)) = per.iter().find(|(n, _)| n == t) {
                        if s.alive() && !s.peer_ip.is_empty() {
                            return s.peer_ip.clone();
                        }
                    }
                }
            }
        }
        self.registry.lock().ok().and_then(|r| r.get(device_id).map(|d| d.lan_ip.clone())).unwrap_or_default()
    }

    pub async fn send_packet(&self, device_id: &str, pkt: &Packet) -> bool {
        let sessions: Vec<Arc<LinkSession>> = {
            let Ok(g) = self.links.lock() else { return false };
            let Some(per) = g.get(device_id) else { return false };
            let mut v: Vec<Arc<LinkSession>> = per.iter().filter(|(_, s)| s.alive()).map(|(_, s)| s.clone()).collect();
            v.sort_by_key(|s| transport_priority(&s.transport_name));
            v
        };
        for s in sessions {
            if s.send(pkt).await {
                return true;
            }
        }
        false
    }
}
