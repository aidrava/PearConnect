//! Port of network_bluetooth.py: NetworkManager (nmcli) Wi-Fi sync/provisioning, BlueZ
//! (bluetoothctl / D-Bus) status, pairing, A2DP blocking, raw-SDP RFCOMM discovery, RFCOMM
//! sockets and the proximity monitor. Everything not `async` is blocking.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::proc::which;

/// `_run(*cmd, timeout)` → (rc, stdout.strip(), stderr.strip()); (1, "", error) when it can't run.
pub fn run_cmd(cmd: &[&str], timeout_s: u64) -> (i32, String, String) {
    let r = crate::proc::run(cmd, Duration::from_secs(timeout_s));
    if r.failed {
        return (1, String::new(), r.error);
    }
    (r.code, r.stdout_str().trim().to_string(), r.stderr_str().trim().to_string())
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap_or_else(|_| Regex::new("$^").unwrap_or_else(|_| unreachable!())))
}

fn mac_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^([0-9A-F]{2}:){5}[0-9A-F]{2}$")
}

// ------------------------------------------------------------------ Wi-Fi

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WifiProfile {
    pub ssid: String,
    pub name: String,
    pub security: String,
    pub autoconnect: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub psk: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WifiStatus {
    pub connected: bool,
    pub ssid: String,
    pub signal: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<String>,
}

/// Saved Wi-Fi profiles from NetworkManager.
pub fn list_saved_wifi_profiles(include_secrets: bool) -> Vec<WifiProfile> {
    if which("nmcli").is_none() {
        return Vec::new();
    }
    let (rc, out, _) = run_cmd(&["nmcli", "-t", "-f", "NAME,UUID,TYPE,AUTOCONNECT", "connection", "show"], 8);
    if rc != 0 {
        return Vec::new();
    }
    let mut profiles = Vec::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() < 4 || parts[2] != "802-11-wireless" {
            continue;
        }
        let (name, uid, autoconnect) = (parts[0], parts[1], parts[3]);
        let mut cmd = vec!["nmcli", "-t"];
        if include_secrets {
            cmd.push("-s");
        }
        cmd.extend([
            "-f",
            "802-11-wireless.ssid,802-11-wireless-security.key-mgmt,802-11-wireless-security.psk",
            "connection",
            "show",
            uid,
        ]);
        let (rc2, det, _) = run_cmd(&cmd, 8);
        let mut kv: HashMap<String, String> = HashMap::new();
        if rc2 == 0 {
            for dline in det.lines() {
                if let Some((k, v)) = dline.split_once(':') {
                    kv.insert(k.trim().into(), v.trim().into());
                }
            }
        }
        let nonempty = |k: &str| kv.get(k).filter(|v| !v.is_empty()).cloned();
        profiles.push(WifiProfile {
            ssid: nonempty("802-11-wireless.ssid").unwrap_or_else(|| name.to_string()),
            name: name.to_string(),
            security: nonempty("802-11-wireless-security.key-mgmt").unwrap_or_else(|| "open".into()),
            autoconnect: autoconnect.to_lowercase() == "yes",
            psk: include_secrets.then(|| kv.get("802-11-wireless-security.psk").cloned().unwrap_or_default()),
        });
    }
    profiles
}

pub fn active_wifi_status() -> WifiStatus {
    let none = WifiStatus { connected: false, ssid: String::new(), signal: 0, security: None };
    if which("nmcli").is_none() {
        return none;
    }
    let (rc, out, _) = run_cmd(&["nmcli", "-t", "-f", "ACTIVE,SSID,SIGNAL,SECURITY", "dev", "wifi"], 8);
    if rc == 0 {
        for line in out.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 4 && parts[0] == "yes" {
                let sig = if parts[2].is_empty() { 0 } else { parts[2].parse().unwrap_or(0) };
                return WifiStatus { connected: true, ssid: parts[1].into(), signal: sig, security: Some(parts[3].into()) };
            }
        }
    }
    none
}

/// Create or update a NetworkManager Wi-Fi connection.
pub fn provision_wifi_network(ssid: &str, psk: &str, security: &str, autoconnect: bool) -> (bool, String) {
    if ssid.is_empty() {
        return (false, "Missing SSID".into());
    }
    if which("nmcli").is_none() {
        return (false, "nmcli not available".into());
    }
    let ac = if autoconnect { "yes" } else { "no" };
    if let Some(existing) = list_saved_wifi_profiles(false).into_iter().find(|p| p.ssid == ssid) {
        if !psk.is_empty() {
            let (rc, _, err) = run_cmd(
                &["nmcli", "connection", "modify", &existing.name, "wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", psk,
                  "connection.autoconnect", ac],
                8,
            );
            if rc != 0 {
                return (false, if err.is_empty() { "Failed to update Wi-Fi profile".into() } else { err });
            }
        }
        return (true, format!("Updated saved network {ssid}"));
    }
    let mut cmd = vec!["nmcli", "connection", "add", "type", "wifi", "con-name", ssid, "ssid", ssid, "autoconnect", ac];
    if !psk.is_empty() && !matches!(security, "open" | "none" | "") {
        cmd.extend(["wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", psk]);
    }
    let (rc, _, err) = run_cmd(&cmd, 15);
    if rc != 0 {
        return (false, if err.is_empty() { format!("Couldn't add Wi-Fi {ssid}") } else { err });
    }
    // Try connecting immediately if the SSID is visible
    run_cmd(&["nmcli", "device", "wifi", "connect", ssid], 12);
    (true, format!("Synced Wi-Fi network {ssid}"))
}

pub fn connect_wifi(ssid: &str) -> (bool, String) {
    if which("nmcli").is_none() {
        return (false, "nmcli not available".into());
    }
    let (mut rc, mut out, mut err) = run_cmd(&["nmcli", "connection", "up", ssid], 15);
    if rc != 0 {
        (rc, out, err) = run_cmd(&["nmcli", "device", "wifi", "connect", ssid], 15);
    }
    (rc == 0, if out.is_empty() { err } else { out })
}

// ------------------------------------------------------------------ Bluetooth: SDP / RFCOMM

pub const SPP_UUID: &str = "00001101-0000-1000-8000-00805F9B34FB";
/// Dedicated service record the Android companion registers.
pub const PEARCONNECT_BT_UUID: &str = "a6f1c0de-5e4a-4c4b-9d2a-70ea2c0ec7a1";
const BT_BASE: &str = "-0000-1000-8000-00805f9b34fb";
pub const A2DP_SOURCE_UUID: &str = "0000110a-0000-1000-8000-00805f9b34fb";
pub const A2DP_SINK_UUID: &str = "0000110b-0000-1000-8000-00805f9b34fb";

const AF_BLUETOOTH: libc::c_int = 31;
const BTPROTO_L2CAP: libc::c_int = 0;
const BTPROTO_RFCOMM: libc::c_int = 3;

#[repr(C)]
struct SockaddrL2 {
    l2_family: libc::sa_family_t,
    l2_psm: u16,
    l2_bdaddr: [u8; 6],
    l2_cid: u16,
    l2_bdaddr_type: u8,
}

#[repr(C)]
struct SockaddrRc {
    rc_family: libc::sa_family_t,
    rc_bdaddr: [u8; 6],
    rc_channel: u8,
}

fn normalize_mac(mac: &str) -> Option<String> {
    let m = mac.trim().to_uppercase();
    mac_re().is_match(&m).then_some(m)
}

/// BlueZ bdaddr_t: little-endian (reversed) bytes.
fn bdaddr(mac: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let parts: Vec<&str> = mac.split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    for (i, p) in parts.iter().enumerate() {
        out[5 - i] = u8::from_str_radix(p, 16).ok()?;
    }
    Some(out)
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// Non-blocking socket + connect with a poll() timeout (Python `sock.settimeout(); connect()`).
fn bt_connect<A>(sock_type: libc::c_int, proto: libc::c_int, addr: &A, timeout: Duration) -> io::Result<OwnedFd> {
    // SAFETY: plain socket(2); the fd is owned immediately.
    let fd = cvt(unsafe { libc::socket(AF_BLUETOOTH, sock_type | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, proto) })?;
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let len = std::mem::size_of::<A>() as libc::socklen_t;
    // SAFETY: addr points to a properly laid out sockaddr_* of `len` bytes.
    let r = unsafe { libc::connect(fd.as_raw_fd(), (addr as *const A).cast(), len) };
    if r < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e);
        }
        let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        // SAFETY: one valid pollfd.
        let n = cvt(unsafe { libc::poll(&mut pfd, 1, ms) })?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        }
        let mut err: libc::c_int = 0;
        let mut elen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: SO_ERROR into an int.
        cvt(unsafe {
            libc::getsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, (&mut err as *mut libc::c_int).cast(), &mut elen)
        })?;
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err));
        }
    }
    Ok(fd)
}

fn set_blocking_with_timeout(fd: &OwnedFd, timeout: Duration) -> io::Result<()> {
    let raw = fd.as_raw_fd();
    // SAFETY: fcntl/setsockopt on an fd we own.
    unsafe {
        let flags = cvt(libc::fcntl(raw, libc::F_GETFL))?;
        cvt(libc::fcntl(raw, libc::F_SETFL, flags & !libc::O_NONBLOCK))?;
        let tv = libc::timeval { tv_sec: timeout.as_secs() as libc::time_t, tv_usec: timeout.subsec_micros() as libc::suseconds_t };
        let sz = std::mem::size_of::<libc::timeval>() as libc::socklen_t;
        cvt(libc::setsockopt(raw, libc::SOL_SOCKET, libc::SO_RCVTIMEO, (&tv as *const libc::timeval).cast(), sz))?;
        cvt(libc::setsockopt(raw, libc::SOL_SOCKET, libc::SO_SNDTIMEO, (&tv as *const libc::timeval).cast(), sz))?;
    }
    Ok(())
}

/// Decoded SDP data element.
#[derive(Debug, Clone, PartialEq)]
pub enum SdpValue {
    Nil,
    Int(i128),
    Uuid(String),
    Str(String),
    Bool(bool),
    Seq(Vec<SdpValue>),
    Bytes(Vec<u8>),
}

fn be_uint(b: &[u8]) -> u128 {
    b.iter().fold(0u128, |acc, x| (acc << 8) | u128::from(*x))
}

/// Decode one SDP data element (Bluetooth Core spec Vol 3 Part B §3). None on truncated input.
pub fn sdp_element(buf: &[u8], i: usize) -> Option<(SdpValue, usize)> {
    let head = *buf.get(i)?;
    let (kind, size_idx) = (head >> 3, head & 7);
    let mut i = i + 1;
    if kind == 0 {
        return Some((SdpValue::Nil, i));
    }
    let n = if size_idx < 5 {
        [1usize, 2, 4, 8, 16][size_idx as usize]
    } else {
        let k = [1usize, 2, 4][(size_idx - 5) as usize];
        let n = be_uint(buf.get(i..i + k)?) as usize;
        i += k;
        n
    };
    // Python slices silently truncate; mirror that.
    let end = i + n;
    let data = &buf[i.min(buf.len())..end.min(buf.len())];
    let v = match kind {
        1 => SdpValue::Int(be_uint(data) as i128),
        2 => {
            let u = be_uint(data);
            let bits = (data.len() * 8) as u32;
            let s = if bits > 0 && bits < 128 && (u >> (bits - 1)) & 1 == 1 {
                (u as i128) - (1i128 << bits)
            } else {
                u as i128
            };
            SdpValue::Int(s)
        }
        3 => {
            if n == 16 {
                let arr: [u8; 16] = data.try_into().ok()?;
                SdpValue::Uuid(uuid::Uuid::from_bytes(arr).hyphenated().to_string())
            } else {
                SdpValue::Uuid(format!("{:08x}{BT_BASE}", be_uint(data)))
            }
        }
        4 | 8 => SdpValue::Str(String::from_utf8_lossy(data).into_owned()),
        5 => SdpValue::Bool(*data.first()? != 0),
        6 | 7 => {
            let mut items = Vec::new();
            let mut j = 0;
            while j < n {
                let (v, nj) = sdp_element(data, j)?;
                items.push(v);
                j = nj;
            }
            SdpValue::Seq(items)
        }
        _ => SdpValue::Bytes(data.to_vec()),
    };
    Some((v, end))
}

/// Find the RFCOMM channel in decoded ServiceSearchAttribute records.
pub fn rfcomm_channel_from_records(records: &SdpValue) -> Option<u8> {
    let SdpValue::Seq(recs) = records else { return None };
    let rfcomm = format!("00000003{BT_BASE}");
    for rec in recs {
        let SdpValue::Seq(items) = rec else { continue };
        // dict(zip(rec[::2], rec[1::2])) — later duplicates win
        let mut protos = None;
        for pair in items.as_chunks::<2>().0 {
            if pair[0] == SdpValue::Int(4) {
                protos = Some(&pair[1]);
            }
        }
        let Some(SdpValue::Seq(protos)) = protos else { continue };
        for proto in protos {
            if let SdpValue::Seq(p) = proto {
                if p.len() >= 2 && p[0] == SdpValue::Uuid(rfcomm.clone()) {
                    if let SdpValue::Int(ch) = p[1] {
                        return (1..=30).contains(&ch).then_some(ch as u8);
                    }
                }
            }
        }
    }
    None
}

/// Ask a peer's SDP server (L2CAP PSM 1) for a service's RFCOMM channel. Blocking.
pub fn sdp_rfcomm_channel(mac: &str, service_uuid: &str, timeout: Duration) -> Option<u8> {
    let mac = normalize_mac(mac)?;
    let svc = uuid::Uuid::parse_str(service_uuid).ok()?;
    let addr = SockaddrL2 {
        l2_family: AF_BLUETOOTH as libc::sa_family_t,
        l2_psm: 1u16.to_le(),
        l2_bdaddr: bdaddr(&mac)?,
        l2_cid: 0,
        l2_bdaddr_type: 0,
    };
    let fd = bt_connect(libc::SOCK_SEQPACKET, BTPROTO_L2CAP, &addr, timeout).ok()?;
    set_blocking_with_timeout(&fd, timeout).ok()?;
    let mut pattern = vec![0x35, 0x11, 0x1c];
    pattern.extend_from_slice(svc.as_bytes());
    let attrs = [0x35, 0x03, 0x09, 0x00, 0x04]; // ProtocolDescriptorList only
    let mut data: Vec<u8> = Vec::new();
    let mut cont: Vec<u8> = vec![0];
    let mut tid: u16 = 1;
    let mut resp = vec![0u8; 4096];
    for _ in 0..16 {
        let mut params = pattern.clone();
        params.extend_from_slice(&0xFFFFu16.to_be_bytes());
        params.extend_from_slice(&attrs);
        params.extend_from_slice(&cont);
        let mut pdu = vec![0x06];
        pdu.extend_from_slice(&tid.to_be_bytes());
        pdu.extend_from_slice(&(params.len() as u16).to_be_bytes());
        pdu.extend_from_slice(&params);
        tid = tid.wrapping_add(1);
        // SAFETY: send/recv on our fd with valid buffers.
        let s = unsafe { libc::send(fd.as_raw_fd(), pdu.as_ptr().cast(), pdu.len(), 0) };
        if s < 0 {
            return None;
        }
        let r = unsafe { libc::recv(fd.as_raw_fd(), resp.as_mut_ptr().cast(), resp.len(), 0) };
        if r < 8 {
            return None;
        }
        let resp = &resp[..r as usize];
        if resp[0] != 0x07 {
            return None;
        }
        let count = u16::from_be_bytes([resp[5], resp[6]]) as usize;
        data.extend_from_slice(resp.get(7..7 + count)?);
        let clen = *resp.get(7 + count)? as usize;
        cont = resp.get(7 + count..(8 + count + clen).min(resp.len()))?.to_vec();
        if clen == 0 {
            break;
        }
    }
    if data.is_empty() {
        return None;
    }
    let (records, _) = sdp_element(&data, 0)?;
    rfcomm_channel_from_records(&records)
}

/// PearConnect RFCOMM channel (raw SDP first, `sdptool` fallback). Blocking.
pub fn discover_spp_channel(mac: &str, service_uuid: &str) -> Option<u8> {
    let mac = normalize_mac(mac)?;
    let channel = sdp_rfcomm_channel(&mac, service_uuid, Duration::from_secs(6));
    if channel.is_some() || which("sdptool").is_none() {
        return channel;
    }
    let (rc, out, _) = run_cmd(&["sdptool", "search", "--bdaddr", &mac, service_uuid], 12);
    static R: OnceLock<Regex> = OnceLock::new();
    let ch: u32 = if rc == 0 {
        re(&R, r"(?i)\bChannel:\s*(\d+)\b").captures(&out).and_then(|c| c[1].parse().ok()).unwrap_or(0)
    } else {
        0
    };
    (1..=30).contains(&ch).then_some(ch as u8)
}

/// MACs this computer is bonded with; `phones_only` skips headsets, mice, … Blocking.
pub fn bonded_bluetooth_macs(phones_only: bool) -> Vec<String> {
    if which("bluetoothctl").is_none() {
        return Vec::new();
    }
    let (rc, mut out, _) = run_cmd(&["bluetoothctl", "devices", "Paired"], 8);
    if rc != 0 || out.trim().is_empty() {
        out = run_cmd(&["bluetoothctl", "paired-devices"], 8).1;
    }
    static R: OnceLock<Regex> = OnceLock::new();
    let macs: Vec<String> =
        re(&R, r"Device\s+([0-9A-Fa-f:]{17})").captures_iter(&out).map(|c| c[1].to_uppercase()).collect();
    if !phones_only {
        return macs;
    }
    static ICON: OnceLock<Regex> = OnceLock::new();
    macs.into_iter()
        .filter(|mac| {
            let info = run_cmd(&["bluetoothctl", "info", mac], 8).1;
            match re(&ICON, r"Icon:\s*(\S+)").captures(&info) {
                None => true,
                Some(c) => matches!(&c[1], "phone" | "computer" | "unknown"),
            }
        })
        .collect()
}

/// `create_rfcomm_socket()` + `connect_rfcomm_socket()`: returns a connected, non-blocking fd. Blocking.
pub fn connect_rfcomm(mac: &str, channel: u8, timeout: Duration) -> io::Result<OwnedFd> {
    let mac = normalize_mac(mac).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid Bluetooth address"))?;
    if !(1..=30).contains(&channel) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid RFCOMM channel"));
    }
    let addr = SockaddrRc {
        rc_family: AF_BLUETOOTH as libc::sa_family_t,
        rc_bdaddr: bdaddr(&mac).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid Bluetooth address"))?,
        rc_channel: channel,
    };
    bt_connect(libc::SOCK_STREAM, BTPROTO_RFCOMM, &addr, timeout)
}

/// Async RFCOMM stream (tokio `AsyncFd` over the raw socket).
pub struct RfcommStream {
    inner: AsyncFd<OwnedFd>,
}

impl RfcommStream {
    /// Wrap a connected non-blocking fd (from [`connect_rfcomm`]). Needs a tokio runtime.
    pub fn from_fd(fd: OwnedFd) -> io::Result<Self> {
        // SAFETY: OwnedFd is a valid open fd owned by the AsyncFd for its whole life; never replaced.
        Ok(Self { inner: unsafe { AsyncFd::register(fd)? } })
    }

    pub async fn connect(mac: &str, channel: u8, timeout: Duration) -> io::Result<Self> {
        let mac = mac.to_string();
        let fd = tokio::task::spawn_blocking(move || connect_rfcomm(&mac, channel, timeout))
            .await
            .map_err(io::Error::other)??;
        Self::from_fd(fd)
    }
}

impl AsyncRead for RfcommStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        loop {
            let mut guard = ready!(self.inner.poll_read_ready(cx))?;
            let unfilled = buf.initialize_unfilled();
            let res = guard.try_io(|inner| {
                // SAFETY: read into an initialised, exclusively borrowed buffer.
                let n = unsafe { libc::read(inner.as_raw_fd(), unfilled.as_mut_ptr().cast(), unfilled.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match res {
                Ok(Ok(n)) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Ok(Err(e)) => return Poll::Ready(Err(e)),
                Err(_would_block) => continue,
            }
        }
    }
}

impl AsyncWrite for RfcommStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        loop {
            let mut guard = ready!(self.inner.poll_write_ready(cx))?;
            let res = guard.try_io(|inner| {
                // SAFETY: write from a valid slice.
                let n = unsafe { libc::write(inner.as_raw_fd(), data.as_ptr().cast(), data.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match res {
                Ok(r) => return Poll::Ready(r),
                Err(_would_block) => continue,
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // SAFETY: shutdown(2) on our fd.
        let r = unsafe { libc::shutdown(self.inner.get_ref().as_raw_fd(), libc::SHUT_WR) };
        Poll::Ready(cvt(r).map(|_| ()))
    }
}

// ------------------------------------------------------------------ Bluetooth: bluetoothctl

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BtAdapterStatus {
    pub available: bool,
    pub powered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discoverable: Option<bool>,
    pub mac: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BtDevice {
    pub mac: String,
    pub name: String,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub rssi: Option<i64>,
}

pub fn bluetooth_adapter_status() -> BtAdapterStatus {
    let none = BtAdapterStatus { available: false, powered: false, discoverable: None, mac: String::new(), name: String::new() };
    if which("bluetoothctl").is_none() {
        return none;
    }
    let (rc, out, _) = run_cmd(&["bluetoothctl", "show"], 8);
    if rc != 0 || out.is_empty() {
        return none;
    }
    static MAC: OnceLock<Regex> = OnceLock::new();
    static NAME: OnceLock<Regex> = OnceLock::new();
    BtAdapterStatus {
        available: true,
        powered: out.contains("Powered: yes"),
        discoverable: Some(out.contains("Discoverable: yes")),
        mac: re(&MAC, r"Controller\s+([0-9A-Fa-f:]{17})").captures(&out).map(|c| c[1].to_uppercase()).unwrap_or_default(),
        name: re(&NAME, r"Name:\s*(.+)").captures(&out).map(|c| c[1].trim().to_string()).unwrap_or_default(),
    }
}

/// Known/paired/nearby devices via bluetoothctl. Blocking.
pub fn list_bluetooth_devices() -> Vec<BtDevice> {
    if which("bluetoothctl").is_none() {
        return Vec::new();
    }
    let (rc, out, _) = run_cmd(&["bluetoothctl", "devices"], 8);
    if rc != 0 {
        return Vec::new();
    }
    static DEV: OnceLock<Regex> = OnceLock::new();
    static RSSI: OnceLock<Regex> = OnceLock::new();
    let mut devices = Vec::new();
    for line in out.lines() {
        let Some(c) = re(&DEV, r"^Device\s+([0-9A-Fa-f:]{17})\s+(.*)").captures(line.trim()) else { continue };
        let mac = c[1].to_uppercase();
        let name = c[2].trim().to_string();
        let info = run_cmd(&["bluetoothctl", "info", &mac], 8).1;
        devices.push(BtDevice {
            name: if name.is_empty() { mac.clone() } else { name },
            paired: info.contains("Paired: yes"),
            trusted: info.contains("Trusted: yes"),
            connected: info.contains("Connected: yes"),
            rssi: re(&RSSI, r"RSSI:\s*(-?\d+)").captures(&info).and_then(|c| c[1].parse().ok()),
            mac,
        });
    }
    devices
}

/// Pair + trust + connect. Blocking (up to ~30 s).
pub fn pair_and_connect_bluetooth(mac: &str) -> (bool, String) {
    let Some(mac) = normalize_mac(mac) else { return (false, "Invalid Bluetooth MAC address".into()) };
    if which("bluetoothctl").is_none() {
        return (false, "bluetoothctl not available".into());
    }
    run_cmd(&["bluetoothctl", "power", "on"], 8);
    run_cmd(&["bluetoothctl", "trust", &mac], 8);
    let (rc_pair, out_p, err_p) = run_cmd(&["bluetoothctl", "pair", &mac], 15);
    let (rc_conn, out_c, err_c) = run_cmd(&["bluetoothctl", "connect", &mac], 12);
    if rc_conn == 0 || run_cmd(&["bluetoothctl", "info", &mac], 8).1.contains("Connected: yes") {
        return (true, format!("Bluetooth connected to {mac}"));
    }
    if rc_pair == 0 {
        return (true, format!("Bluetooth paired with {mac}"));
    }
    let msg = [err_c, err_p, out_c, out_p].into_iter().find(|s| !s.is_empty());
    (false, msg.unwrap_or_else(|| "Bluetooth pairing failed".into()))
}

fn zstr(v: &zbus::zvariant::Value<'_>) -> Option<String> {
    match v {
        zbus::zvariant::Value::Str(s) => Some(s.as_str().to_string()),
        zbus::zvariant::Value::Value(inner) => zstr(inner),
        _ => None,
    }
}

fn zbool(v: &zbus::zvariant::Value<'_>) -> bool {
    match v {
        zbus::zvariant::Value::Bool(b) => *b,
        zbus::zvariant::Value::Value(inner) => zbool(inner),
        _ => false,
    }
}

/// Drop the A2DP profile of these phones if BlueZ has it up (Android falls back to its speaker).
/// Leaves HFP and the RFCOMM link alone. Returns the MACs that were disconnected.
pub async fn block_bt_media_audio(macs: &[String]) -> Vec<String> {
    let want: std::collections::HashSet<String> = macs.iter().filter(|m| !m.is_empty()).map(|m| m.to_uppercase()).collect();
    if want.is_empty() {
        return Vec::new();
    }
    let objs = match tokio::time::timeout(Duration::from_secs(3), async {
        let conn = zbus::Connection::system().await?;
        let om = zbus::fdo::ObjectManagerProxy::builder(&conn).destination("org.bluez")?.path("/")?.build().await?;
        let objs = om.get_managed_objects().await?;
        Ok::<_, zbus::Error>((conn, objs))
    })
    .await
    {
        Ok(Ok(x)) => x,
        _ => return Vec::new(),
    };
    let (conn, objs) = objs;
    let mut dropped = Vec::new();
    for (path, ifaces) in &objs {
        let Some(dev) = ifaces.iter().find(|(k, _)| k.as_str() == "org.bluez.Device1").map(|(_, v)| v) else { continue };
        let addr = dev.get("Address").and_then(|v| zstr(v)).unwrap_or_default();
        if !want.contains(&addr.to_uppercase()) || !dev.get("Connected").map(|v| zbool(v)).unwrap_or(false) {
            continue;
        }
        let prefix = format!("{}/", path.as_str());
        let a2dp_up = objs.iter().any(|(p, i)| {
            p.as_str().starts_with(&prefix)
                && i.iter().any(|(k, props)| {
                    k.as_str() == "org.bluez.MediaTransport1"
                        && props.get("UUID").and_then(|v| zstr(v)).map(|u| u.to_lowercase()) == Some(A2DP_SINK_UUID.into())
                })
        });
        if !a2dp_up {
            continue;
        }
        let call = conn.call_method(
            Some("org.bluez"),
            path.as_str(),
            Some("org.bluez.Device1"),
            "DisconnectProfile",
            &(A2DP_SOURCE_UUID,),
        );
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(5), call).await {
            dropped.push(addr);
        }
    }
    dropped
}

// ------------------------------------------------------------------ proximity

pub type ProximityFn = Arc<dyn Fn(BtDevice) + Send + Sync>;

/// Emits a device (rssi ≥ −65, at most once per 60 s per MAC) every 8 s scan (`ProximityMonitor`).
pub struct ProximityMonitor {
    on_proximity: ProximityFn,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ProximityMonitor {
    pub fn new(on_proximity: ProximityFn) -> Self {
        Self { on_proximity, task: Mutex::new(None) }
    }

    /// Needs a tokio runtime.
    pub fn start(&self) {
        let mut slot = self.task.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let cb = Arc::clone(&self.on_proximity);
        *slot = Some(tokio::spawn(async move {
            let mut seen: HashMap<String, f64> = HashMap::new();
            loop {
                if let Ok(devs) = tokio::task::spawn_blocking(list_bluetooth_devices).await {
                    let now = crate::now_secs();
                    for d in devs {
                        if d.rssi.is_some_and(|r| r >= -65) {
                            let last = seen.get(&d.mac).copied().unwrap_or(0.0);
                            if now - last > 60.0 {
                                seen.insert(d.mac.clone(), now);
                                cb(d);
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(8)).await;
            }
        }));
    }

    pub async fn stop(&self) {
        let task = self.task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = task {
            t.abort();
            let _ = t.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_and_bdaddr() {
        assert_eq!(normalize_mac(" aa:bb:cc:dd:ee:ff "), Some("AA:BB:CC:DD:EE:FF".into()));
        assert_eq!(normalize_mac("nope"), None);
        assert_eq!(bdaddr("01:02:03:04:05:06"), Some([6, 5, 4, 3, 2, 1]));
        assert_eq!(std::mem::size_of::<SockaddrL2>(), 14);
        assert_eq!(std::mem::size_of::<SockaddrRc>(), 10);
        assert!(connect_rfcomm("bad", 1, Duration::from_secs(1)).is_err());
        assert!(connect_rfcomm("AA:BB:CC:DD:EE:FF", 31, Duration::from_secs(1)).is_err());
    }

    #[test]
    fn sdp_decode_finds_rfcomm_channel() {
        // records: seq{ seq{ uint16 0x0004, seq{ seq{uuid16 0x0100}, seq{uuid16 0x0003, uint8 5} } } }
        let proto_l2 = [0x35, 0x03, 0x19, 0x01, 0x00];
        let proto_rf = [0x35, 0x05, 0x19, 0x00, 0x03, 0x08, 0x05];
        let mut plist = vec![0x35, (proto_l2.len() + proto_rf.len()) as u8];
        plist.extend_from_slice(&proto_l2);
        plist.extend_from_slice(&proto_rf);
        let mut rec = vec![0x09, 0x00, 0x04];
        rec.extend_from_slice(&plist);
        let mut rec_seq = vec![0x35, rec.len() as u8];
        rec_seq.extend_from_slice(&rec);
        let mut all = vec![0x35, rec_seq.len() as u8];
        all.extend_from_slice(&rec_seq);
        let (v, end) = sdp_element(&all, 0).unwrap();
        assert_eq!(end, all.len());
        assert_eq!(rfcomm_channel_from_records(&v), Some(5));
        let (u, _) = sdp_element(&[0x19, 0x01, 0x00], 0).unwrap();
        assert_eq!(u, SdpValue::Uuid(format!("00000100{BT_BASE}")));
        assert!(sdp_element(&[], 0).is_none());
        let (neg, _) = sdp_element(&[0x10, 0xff], 0).unwrap();
        assert_eq!(neg, SdpValue::Int(-1));
    }

    #[test]
    fn wifi_serialisation_shapes() {
        let s = WifiStatus { connected: false, ssid: String::new(), signal: 0, security: None };
        assert_eq!(serde_json::to_value(&s).unwrap(), serde_json::json!({"connected": false, "ssid": "", "signal": 0}));
        let d = BtDevice { mac: "M".into(), name: "N".into(), paired: true, trusted: false, connected: false, rssi: None };
        assert!(serde_json::to_value(&d).unwrap()["rssi"].is_null());
    }
}
