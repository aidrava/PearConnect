//! Host helpers from transports.py: subprocess with timeout, adb (USB), local IPs, mesh info,
//! local Bluetooth MAC. Everything here is blocking: call through `spawn_blocking`.

use serde_json::{json, Map, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct CmdOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// subprocess.run(capture_output=True, text=True, timeout=...) equivalent. None on spawn
/// failure or timeout (the child is killed).
pub fn run_cmd<S: AsRef<std::ffi::OsStr>>(prog: S, args: &[&str], timeout: Duration) -> Option<CmdOut> {
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_t = std::thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_end(&mut s);
        }
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_end(&mut s);
        }
        s
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(_) => break None,
        }
    };
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    let st = status?;
    Some(CmdOut {
        code: st.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| is_exec(p))
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

// ------------------------------------------------------------------ adb

pub const PHONE_PACKAGE: &str = "xyz.pearos.pearconnect";

pub fn adb_executable() -> Option<PathBuf> {
    let home = crate::protocol::home();
    let env_dir = |k: &str| std::env::var_os(k).map(|v| PathBuf::from(v).join("platform-tools").join("adb"));
    let candidates: Vec<Option<PathBuf>> = vec![
        which("adb"),
        env_dir("ANDROID_HOME"),
        env_dir("ANDROID_SDK_ROOT"),
        Some(home.join("Android/Sdk/platform-tools/adb")),
        Some(home.join(".local/share/android-build/sdk/platform-tools/adb")),
        Some(PathBuf::from("/opt/OpenMausBot/resources/android-platform-tools/linux/adb")),
    ];
    candidates.into_iter().flatten().find(|p| is_exec(p))
}

#[derive(Debug, Clone)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: String,
    pub product: String,
}

impl AdbDevice {
    pub fn to_value(&self) -> Value {
        json!({"serial": self.serial, "state": self.state, "model": self.model, "product": self.product})
    }
}

pub fn parse_adb_devices(stdout: &str) -> Vec<AdbDevice> {
    let mut out = vec![];
    for line in stdout.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 2 || fields[0].starts_with('*') {
            continue;
        }
        let mut info = std::collections::HashMap::new();
        for item in &fields[2..] {
            if let Some((k, v)) = item.split_once(':') {
                info.insert(k, v);
            }
        }
        out.push(AdbDevice {
            serial: fields[0].into(),
            state: fields[1].into(),
            model: info.get("model").copied().unwrap_or("Android device").replace('_', " "),
            product: info.get("product").copied().unwrap_or("").into(),
        });
    }
    out
}

pub fn adb_devices() -> Vec<AdbDevice> {
    let Some(adb) = adb_executable() else { return vec![] };
    match run_cmd(&adb, &["devices", "-l"], Duration::from_secs(8)) {
        Some(r) => parse_adb_devices(&r.stdout),
        None => vec![],
    }
}

/// Block/allow the phone camera or microphone over USB debugging. (ok, error)
pub fn adb_set_sensor_privacy(sensor: &str, blocked: bool) -> (bool, String) {
    let Some(adb) = adb_executable() else { return (false, "adb unavailable".into()) };
    if sensor != "camera" && sensor != "microphone" {
        return (false, "adb unavailable".into());
    }
    let ready: Vec<String> = adb_devices().into_iter().filter(|d| d.state == "device").map(|d| d.serial).collect();
    if ready.len() != 1 {
        return (false, "Connect exactly one phone with USB debugging allowed".into());
    }
    let action = if blocked { "enable" } else { "disable" };
    match run_cmd(&adb, &["-s", &ready[0], "shell", "cmd", "sensor_privacy", action, "0", sensor], Duration::from_secs(8)) {
        None => (false, "adb timed out".into()),
        Some(r) => {
            let err = if r.stderr.trim().is_empty() { r.stdout.trim().to_string() } else { r.stderr.trim().to_string() };
            let ok = r.code == 0 && !err.contains("Exception");
            (ok, err.lines().next().unwrap_or("").to_string())
        }
    }
}

/// Forward a free localhost port to the phone listener and reverse 1765 for media. (port, error)
pub fn adb_forward_phone(serial: &str) -> (Option<u16>, String) {
    let Some(adb) = adb_executable() else {
        return (None, "Android Debug Bridge (adb) was not found".into());
    };
    let devices = adb_devices();
    let Some(dev) = devices.iter().find(|d| d.serial == serial) else {
        return (None, "Android device is not listed by adb".into());
    };
    if dev.state != "device" {
        return (None, format!("adb device is {}; unlock it and authorize USB debugging", dev.state));
    }
    for _ in 0..12 {
        let port = match std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()) {
            Ok(a) => a.port(),
            Err(e) => return (None, e.to_string()),
        };
        let fwd = format!("tcp:{port}");
        let Some(r) = run_cmd(&adb, &["-s", serial, "forward", "--no-rebind", &fwd, "tcp:1716"], Duration::from_secs(8)) else {
            return (None, "adb forward timed out".into());
        };
        if r.code == 0 {
            let rev = run_cmd(&adb, &["-s", serial, "reverse", "tcp:1765", "tcp:1765"], Duration::from_secs(8));
            let (ok, err) = match &rev {
                None => (false, "adb reverse timed out".to_string()),
                Some(r) => {
                    let e = if r.stderr.trim().is_empty() { r.stdout.trim() } else { r.stderr.trim() };
                    (r.code == 0, e.to_string())
                }
            };
            if !ok {
                adb_remove_phone_tunnels(serial, port);
                let msg = if err.is_empty() { "Could not configure ADB reverse for media".to_string() } else { err };
                return (None, msg);
            }
            return (Some(port), String::new());
        }
    }
    (None, "Could not allocate a local ADB forwarding port".into())
}

fn adb_shell(serial: &str, args: &[&str], timeout: Duration) -> Option<CmdOut> {
    let adb = adb_executable()?;
    let mut full = vec!["-s", serial, "shell"];
    full.extend_from_slice(args);
    run_cmd(&adb, &full, timeout)
}

pub fn adb_app_installed(serial: &str) -> Option<bool> {
    adb_shell(serial, &["pm", "path", PHONE_PACKAGE], Duration::from_secs(6)).map(|r| r.stdout.contains("package:"))
}

pub fn adb_app_running(serial: &str) -> Option<bool> {
    adb_shell(serial, &["pidof", PHONE_PACKAGE], Duration::from_secs(6)).map(|r| !r.stdout.trim().is_empty())
}

pub fn adb_launch_app(serial: &str) -> bool {
    adb_shell(serial, &["monkey", "-p", PHONE_PACKAGE, "-c", "android.intent.category.LAUNCHER", "1"], Duration::from_secs(10))
        .map(|r| r.code == 0)
        .unwrap_or(false)
}

pub fn adb_remove_phone_tunnels(serial: &str, port: u16) {
    let Some(adb) = adb_executable() else { return };
    let fwd = format!("tcp:{port}");
    let _ = run_cmd(&adb, &["-s", serial, "forward", "--remove", &fwd], Duration::from_secs(4));
    let _ = run_cmd(&adb, &["-s", serial, "reverse", "--remove", "tcp:1765"], Duration::from_secs(4));
}

// ------------------------------------------------------------------ local network

fn ip_addr_json() -> Vec<Value> {
    match run_cmd("ip", &["-4", "-j", "addr", "show"], Duration::from_secs(3)) {
        Some(r) if r.code == 0 && !r.stdout.trim().is_empty() => match serde_json::from_str::<Value>(&r.stdout) {
            Ok(Value::Array(a)) => a,
            _ => vec![],
        },
        _ => vec![],
    }
}

fn dedup(v: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(v.len());
    for s in v {
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// Non-loopback IPv4 addresses on this machine.
pub fn local_ipv4_addresses() -> Vec<String> {
    let mut ips = vec![];
    for iface in ip_addr_json() {
        if iface.get("ifname").and_then(Value::as_str) == Some("lo") {
            continue;
        }
        for addr in iface.get("addr_info").and_then(Value::as_array).cloned().unwrap_or_default() {
            if let Some(ip) = addr.get("local").and_then(Value::as_str) {
                if !ip.is_empty() && !ip.starts_with("127.") {
                    ips.push(ip.to_string());
                }
            }
        }
    }
    if ips.is_empty() {
        if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if s.connect("10.255.255.255:1").is_ok() {
                if let Ok(a) = s.local_addr() {
                    ips.push(a.ip().to_string());
                }
            }
        }
    }
    dedup(ips)
}

/// Active Tailscale / WireGuard mesh interfaces on this host.
pub fn mesh_network_info() -> Map<String, Value> {
    let mut mesh_ips: Vec<String> = vec![];
    let mut tailscale_online = false;
    let mut tailscale_ip = String::new();
    let mut tailscale_dns = String::new();
    let mut wg_ifaces: Vec<String> = vec![];
    let mut wg_pub = String::new();
    for iface in ip_addr_json() {
        let name = iface.get("ifname").and_then(Value::as_str).unwrap_or("").to_string();
        for addr in iface.get("addr_info").and_then(Value::as_array).cloned().unwrap_or_default() {
            let ip = addr.get("local").and_then(Value::as_str).unwrap_or("");
            if ip.is_empty() {
                continue;
            }
            if name.starts_with("tailscale") || ip.starts_with("100.") {
                mesh_ips.push(ip.into());
                if tailscale_ip.is_empty() {
                    tailscale_ip = ip.into();
                }
            } else if name.starts_with("wg") {
                mesh_ips.push(ip.into());
                wg_ifaces.push(name.clone());
            }
        }
    }
    if which("tailscale").is_some() {
        if let Some(r) = run_cmd("tailscale", &["status", "--json"], Duration::from_secs(3)) {
            if r.code == 0 {
                if let Ok(ts) = serde_json::from_str::<Value>(&r.stdout) {
                    let self_node = ts.get("Self").cloned().unwrap_or(json!({}));
                    tailscale_online = ts.get("BackendState").and_then(Value::as_str) == Some("Running");
                    for ip in self_node.get("TailscaleIPs").and_then(Value::as_array).cloned().unwrap_or_default() {
                        if let Some(ip) = ip.as_str() {
                            if !ip.contains(':') && !mesh_ips.iter().any(|m| m == ip) {
                                mesh_ips.push(ip.into());
                                if tailscale_ip.is_empty() {
                                    tailscale_ip = ip.into();
                                }
                            }
                        }
                    }
                    if let Some(dns) = self_node.get("DNSName").and_then(Value::as_str) {
                        if !dns.is_empty() {
                            tailscale_dns = dns.trim_end_matches('.').into();
                        }
                    }
                }
            }
        }
    }
    if which("wg").is_some() {
        if let Some(r) = run_cmd("wg", &["show", "all", "public-key"], Duration::from_secs(3)) {
            if r.code == 0 {
                if let Some(first) = r.stdout.trim().lines().next() {
                    if let Some(last) = first.split_whitespace().last() {
                        wg_pub = last.into();
                    }
                }
            }
        }
    }
    let mut m = Map::new();
    m.insert("mesh_ips".into(), json!(dedup(mesh_ips)));
    m.insert("tailscale_online".into(), json!(tailscale_online));
    m.insert("tailscale_ip".into(), json!(tailscale_ip));
    m.insert("tailscale_dns".into(), json!(tailscale_dns));
    m.insert("wireguard_ifaces".into(), json!(wg_ifaces));
    m.insert("wireguard_pubkey".into(), json!(wg_pub));
    m
}

pub fn local_bluetooth_mac() -> String {
    if which("bluetoothctl").is_none() {
        return String::new();
    }
    let Some(r) = run_cmd("bluetoothctl", &["show"], Duration::from_secs(3)) else { return String::new() };
    if r.code != 0 {
        return String::new();
    }
    for line in r.stdout.lines() {
        if let Some(rest) = line.trim().strip_prefix("Controller") {
            if let Some(mac) = rest.split_whitespace().next() {
                if mac.len() == 17 && mac.chars().all(|c| c.is_ascii_hexdigit() || c == ':') {
                    return mac.to_uppercase();
                }
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_parse() {
        let out = "List of devices attached\n986f74ff83a5   device usb:1-2 product:foo model:Pixel_7 device:x transport_id:1\nZZ unauthorized usb:1\n* daemon started\n\n";
        let d = parse_adb_devices(out);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].serial, "986f74ff83a5");
        assert_eq!(d[0].model, "Pixel 7");
        assert_eq!(d[0].product, "foo");
        assert_eq!(d[1].state, "unauthorized");
        assert_eq!(d[1].model, "Android device");
    }

    #[test]
    fn run_cmd_timeout() {
        let r = run_cmd("sh", &["-c", "echo hi; echo err >&2"], Duration::from_secs(3)).unwrap();
        assert_eq!(r.stdout.trim(), "hi");
        assert_eq!(r.stderr.trim(), "err");
        assert!(run_cmd("sleep", &["5"], Duration::from_millis(200)).is_none());
    }
}
