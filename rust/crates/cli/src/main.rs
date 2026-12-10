//! pearconnect-cli-rs: same flags and output as pearconnect/cli.py.

use clap::Parser;
use pearconnect_core::ipc::rpc_call;
use pearconnect_core::protocol::{as_int, py_dumps, py_str, truthy};
use serde_json::{json, Value};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(name = "pearconnect-cli", about = "PearConnect Continuity CLI")]
struct Args {
    /// List discovered and paired devices
    #[arg(short = 'l', long = "list")]
    list: bool,
    /// Show local PearConnect status JSON
    #[arg(long)]
    status: bool,
    /// Broadcast LAN discovery now
    #[arg(long)]
    refresh: bool,
    /// Target device ID
    #[arg(short = 'd', long = "device", default_value = "")]
    device: String,
    /// Pair with --device
    #[arg(long)]
    pair: bool,
    /// Unpair --device
    #[arg(long)]
    unpair: bool,
    /// Send ping
    #[arg(long, num_args = 0..=1, default_missing_value = "Ping from PearConnect")]
    ping: Option<String>,
    /// Ring --device
    #[arg(long)]
    ring: bool,
    /// Send file via PearDrop
    #[arg(long, value_name = "FILE")]
    share: Option<String>,
    /// Trigger FileSync with --device
    #[arg(long)]
    sync: bool,
    /// Request and display phone health metrics
    #[arg(long)]
    health: bool,
    /// Start/stop Continuity Camera
    #[arg(long, value_parser = ["start", "stop"])]
    camera: Option<String>,
    /// Start/stop Continuity Microphone
    #[arg(long, value_parser = ["start", "stop"])]
    mic: Option<String>,
    /// Sync saved Wi-Fi networks to --device
    #[arg(long = "sync-wifi")]
    sync_wifi: bool,
    /// Bluetooth pair & connect --device
    #[arg(long = "bt-pair")]
    bt_pair: bool,
    /// Show the last N saved calls
    #[arg(long, value_name = "N", num_args = 0..=1, default_missing_value = "50")]
    calls: Option<i64>,
    /// Send SMS via --device
    #[arg(long, num_args = 2, value_names = ["NUMBER", "MESSAGE"])]
    sms: Option<Vec<String>>,
    /// Connect directly to a LAN/Tailscale/WireGuard IP
    #[arg(long = "connect-ip", value_name = "IP")]
    connect_ip: Option<String>,
    /// Pair over USB debugging (optionally select adb serial)
    #[arg(long = "pair-usb", value_name = "SERIAL", num_args = 0..=1, default_missing_value = "")]
    pair_usb: Option<String>,
}

fn rpc(method: &str, params: Value) -> anyhow::Result<Value> {
    rpc_call(method, params, Duration::from_secs(5))
}

fn run(args: Args) -> anyhow::Result<i32> {
    let pretty = |v: Value| println!("{}", py_dumps(&v, Some(2)));
    let line = |v: Value| println!("{}", py_dumps(&v, None));
    if args.refresh {
        pretty(rpc("refresh", json!({}))?);
        return Ok(0);
    }
    if args.status {
        pretty(rpc("status", json!({}))?);
        return Ok(0);
    }
    if let Some(ip) = &args.connect_ip {
        pretty(rpc("connect_ip", json!({"ip": ip}))?);
        return Ok(0);
    }
    if let Some(serial) = &args.pair_usb {
        pretty(rpc("pair_usb", json!({"serial": serial}))?);
        return Ok(0);
    }
    if args.list {
        for d in rpc("list_devices", json!({}))?.as_array().cloned().unwrap_or_default() {
            let tr = match d.get("best_transport").filter(|v| truthy(v)) {
                Some(v) => py_str(v),
                None => if d.get("paired").is_some_and(truthy) { "paired".into() } else { "offline".into() },
            };
            let bat = d.get("health").and_then(|h| h.get("battery_level")).cloned();
            let bstr = match bat {
                Some(Value::Number(n)) if n.is_i64() && n.as_i64().unwrap_or(-1) >= 0 => format!(" | {}%", n),
                _ => String::new(),
            };
            let paired = if d.get("paired").is_some_and(truthy) { " [PAIRED]" } else { "" };
            let name = d.get("name").map(py_str).unwrap_or_default();
            let id = d.get("device_id").map(py_str).unwrap_or_default();
            println!("{name} ({id}) [{tr}]{paired}{bstr}");
        }
        return Ok(0);
    }

    let mut did = args.device.clone();
    if did.is_empty() {
        let devs = rpc("list_devices", json!({}))?.as_array().cloned().unwrap_or_default();
        let pick = devs.iter().find(|d| d.get("online").is_some_and(truthy)).or(devs.first());
        if let Some(d) = pick {
            did = d.get("device_id").map(py_str).unwrap_or_default();
        }
    }
    if did.is_empty() {
        eprintln!("No devices available. Pass --device ID or run --refresh.");
        return Ok(1);
    }

    if args.pair {
        line(rpc("pair", json!({"device_id": did, "accept": true}))?);
    } else if args.unpair {
        line(rpc("unpair", json!({"device_id": did}))?);
    } else if let Some(msg) = &args.ping {
        line(rpc("ping_device", json!({"device_id": did, "message": msg}))?);
    } else if args.ring {
        line(rpc("ring_device", json!({"device_id": did}))?);
    } else if let Some(path) = &args.share {
        line(rpc("send_file", json!({"device_id": did, "path": path}))?);
    } else if args.sync {
        line(rpc("trigger_filesync", json!({"device_id": did}))?);
    } else if args.health {
        pretty(rpc("request_health", json!({"device_id": did}))?);
    } else if args.camera.as_deref() == Some("start") {
        line(rpc("start_camera", json!({"device_id": did}))?);
    } else if args.camera.as_deref() == Some("stop") {
        line(rpc("stop_camera", json!({"device_id": did}))?);
    } else if args.mic.as_deref() == Some("start") {
        line(rpc("start_mic", json!({"device_id": did}))?);
    } else if args.mic.as_deref() == Some("stop") {
        line(rpc("stop_mic", json!({"device_id": did}))?);
    } else if args.sync_wifi {
        line(rpc("sync_wifi", json!({"device_id": did}))?);
    } else if args.bt_pair {
        line(rpc("bluetooth_pair", json!({"device_id": did}))?);
    } else if let Some(n) = args.calls.filter(|n| *n != 0) {
        let mut calls = rpc("call_log", json!({"device_id": did, "limit": n}))?.as_array().cloned().unwrap_or_default();
        calls.reverse();
        for c in calls {
            let ms = c.get("date_ms").and_then(as_int).unwrap_or(0);
            let when = chrono::DateTime::from_timestamp_millis(ms)
                .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_default();
            let kind = c.get("kind").map(py_str).unwrap_or_default();
            let dur = c.get("duration").map(py_str).unwrap_or_default();
            let name = c.get("name").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            let number = c.get("number").map(py_str).unwrap_or_default();
            println!("{when}  {kind:<10} {dur:>5}s  {name} {number}");
        }
    } else if let Some(sms) = &args.sms {
        line(rpc("send_sms", json!({"device_id": did, "address": sms[0], "body": sms[1]}))?);
    } else {
        use clap::CommandFactory;
        let _ = Args::command().print_help();
        println!();
    }
    Ok(0)
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(args) {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("pearconnect-cli: {e}");
            ExitCode::from(1)
        }
    }
}
