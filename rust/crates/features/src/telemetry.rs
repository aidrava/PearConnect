//! Port of telemetry.py: device health metrics, notification mirroring store, SMS store,
//! call-log store and clipboard.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, Row};
use serde_json::{json, Map, Value};

use crate::pyval::{bool_or, get_truthy, int_or, py_int, round_to, str_or, truthy};

pub fn messages_db() -> PathBuf {
    crate::paths::data_dir().join("messages.db")
}

pub fn calllog_db() -> PathBuf {
    crate::paths::data_dir().join("calllog.db")
}

// ------------------------------------------------------------------ health

fn read_trim(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn disk_usage(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs writes into a zeroed struct; c is a valid NUL-terminated path.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let frsize = st.f_frsize as u64;
    let total = st.f_blocks as u64 * frsize;
    let used = (st.f_blocks as u64).saturating_sub(st.f_bfree as u64) * frsize;
    Some((total, used))
}

fn sorted_glob(dir: &str, prefix: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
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

/// `collect_local_health()` — blocking.
pub fn collect_local_health() -> Value {
    let mut mem_total_mb: i64 = 0;
    let mut mem_avail_mb: i64 = 0;
    if let Ok(txt) = std::fs::read_to_string("/proc/meminfo") {
        for line in txt.lines() {
            let val = || line.split_whitespace().nth(1).and_then(|x| x.parse::<i64>().ok());
            if line.starts_with("MemTotal:") {
                mem_total_mb = val().unwrap_or(0) / 1024;
            } else if line.starts_with("MemAvailable:") {
                mem_avail_mb = val().unwrap_or(0) / 1024;
            }
        }
    }
    let mem_used_mb = (mem_total_mb - mem_avail_mb).max(0);

    let gib = 1024f64.powi(3);
    let (tot, used) = disk_usage(&crate::paths::home_dir()).unwrap_or((0, 0));
    let storage_total_gb = round_to(tot as f64 / gib, 1);
    let storage_used_gb = round_to(used as f64 / gib, 1);

    let mut bat_pct: i64 = -1;
    let mut charging = false;
    let mut bat_temp: Option<f64> = None;
    // Python's glob order is unsorted directory order; take entries in that order too.
    let bats: Vec<PathBuf> = std::fs::read_dir("/sys/class/power_supply")
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("BAT"))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    for bat in bats {
        let Some(pct) = read_trim(&bat.join("capacity")).and_then(|s| s.parse::<i64>().ok()) else {
            continue;
        };
        let Some(st) = read_trim(&bat.join("status")) else { continue };
        bat_pct = pct;
        let st = st.to_lowercase();
        charging = st == "charging" || st == "full";
        let tfile = bat.join("temp");
        if tfile.exists() {
            match read_trim(&tfile).and_then(|s| s.parse::<i64>().ok()) {
                Some(t) => bat_temp = Some(round_to(t as f64 / 10.0, 1)),
                None => continue,
            }
        }
        break;
    }

    let mut cpu_temp: Option<f64> = None;
    for tz in sorted_glob("/sys/class/thermal", "thermal_zone") {
        let Some(val) = read_trim(&tz.join("temp")).and_then(|s| s.parse::<i64>().ok()) else {
            continue;
        };
        let c = if val > 200 { val as f64 / 1000.0 } else { val as f64 };
        if (5.0..=125.0).contains(&c) {
            cpu_temp = Some(round_to(c, 1));
            break;
        }
    }

    json!({
        "batteryLevel": bat_pct,
        "charging": charging,
        "batteryTempC": bat_temp,
        "cpuTempC": cpu_temp,
        "ramTotalMb": mem_total_mb,
        "ramUsedMb": mem_used_mb,
        "storageTotalGb": storage_total_gb,
        "storageUsedGb": storage_used_gb,
        "ts": crate::now_ms(),
    })
}

/// `normalize_health_payload(device_id, pkt_type, body, prev)`.
pub fn normalize_health_payload(device_id: &str, pkt_type: &str, body: &Value, prev: Option<&Value>) -> Value {
    let mut out: Map<String, Value> = match prev.and_then(|p| p.as_object()).filter(|p| !p.is_empty()) {
        Some(p) => p.clone(),
        None => match json!({
            "device_id": device_id,
            "battery_level": null,
            "is_charging": false,
            "battery_health": "Good",
            "battery_temp_c": null,
            "cpu_temp_c": null,
            "voltage_mv": null,
            "current_ma": null,
            "wattage_w": null,
            "cycle_count": null,
            "ram_total_mb": null,
            "ram_used_mb": null,
            "storage_total_gb": null,
            "storage_used_gb": null,
            "network_type": "",
            "signal_strength": null,
            "signal_dbm": null,
            "wifi_ssid": "",
            "uptime_sec": null,
            "updated_at": 0.0,
        }) {
            Value::Object(m) => m,
            _ => Map::new(),
        },
    };
    out.insert("updated_at".into(), json!(crate::now_secs()));
    let empty = Map::new();
    let b = body.as_object().unwrap_or(&empty);

    if pkt_type == "kdeconnect.battery" {
        if let Some(v) = b.get("currentCharge") {
            out.insert("battery_level".into(), v.clone());
        }
        if let Some(v) = b.get("isCharging") {
            out.insert("is_charging".into(), json!(truthy(v)));
        }
        return Value::Object(out);
    }

    if pkt_type == "kdeconnect.connectivity_report" {
        if let Some(sig) = b.get("signalStrengths").and_then(|s| s.as_object()).filter(|s| !s.is_empty()) {
            if let Some((first_key, entry)) = sig.iter().next() {
                let entry = if truthy(entry) { entry.clone() } else { json!({}) };
                let nt = get_truthy(&entry, "networkType").cloned().unwrap_or_else(|| json!(first_key));
                out.insert("network_type".into(), nt);
                out.insert("signal_strength".into(), entry.get("signalStrength").cloned().unwrap_or(Value::Null));
            }
        }
        return Value::Object(out);
    }

    const MAPPING: &[(&str, &str)] = &[
        ("batteryLevel", "battery_level"),
        ("isCharging", "is_charging"),
        ("batteryHealth", "battery_health"),
        ("batteryTempC", "battery_temp_c"),
        ("cpuTempC", "cpu_temp_c"),
        ("voltageMv", "voltage_mv"),
        ("currentMa", "current_ma"),
        ("wattageW", "wattage_w"),
        ("cycleCount", "cycle_count"),
        ("ramTotalMb", "ram_total_mb"),
        ("ramUsedMb", "ram_used_mb"),
        ("storageTotalGb", "storage_total_gb"),
        ("storageUsedGb", "storage_used_gb"),
        ("networkType", "network_type"),
        ("signalStrength", "signal_strength"),
        ("signalDbm", "signal_dbm"),
        ("wifiSsid", "wifi_ssid"),
        ("uptimeSec", "uptime_sec"),
    ];
    for (src, dst) in MAPPING {
        if let Some(v) = b.get(*src).filter(|v| !v.is_null()) {
            out.insert((*dst).into(), v.clone());
        }
    }
    Value::Object(out)
}

// ------------------------------------------------------------------ notifications

/// In-memory mirrored-notification store (`NotificationStore`).
pub struct NotificationStore {
    pub max_items: usize,
    by_device: HashMap<String, Vec<Value>>,
}

impl Default for NotificationStore {
    fn default() -> Self {
        Self::new(100)
    }
}

fn entry_id(n: &Value) -> &str {
    n.get("id").and_then(|v| v.as_str()).unwrap_or("")
}

impl NotificationStore {
    pub fn new(max_items: usize) -> Self {
        Self { max_items, by_device: HashMap::new() }
    }

    pub fn ingest(&mut self, device_id: &str, device_name: &str, body: &Value, show_desktop_popup: bool) -> Option<Value> {
        let nid = match body.get("id") {
            None | Some(Value::Null) => String::new(),
            Some(v) => crate::pyval::py_str(v),
        };
        if nid.is_empty() {
            return None;
        }
        let items = self.by_device.entry(device_id.to_string()).or_default();
        if bool_or(body, "isCancel", false) {
            items.retain(|n| entry_id(n) != nid);
            return Some(json!({"id": nid, "cancelled": true, "device_id": device_id}));
        }
        let actions = match body.get("actions") {
            Some(Value::Array(a)) => Value::Array(a.clone()),
            _ => json!([]),
        };
        let ts = int_or(body, "time", crate::now_ms()).unwrap_or_else(crate::now_ms);
        let entry = json!({
            "id": nid,
            "device_id": device_id,
            "device_name": device_name,
            "app_name": str_or(body, "appName", "Phone"),
            "title": str_or(body, "title", ""),
            "text": str_or(body, "text", ""),
            "reply_id": str_or(body, "requestReplyId", ""),
            "dismissable": bool_or(body, "isClearable", true),
            "silent": bool_or(body, "silent", false),
            "ts": ts,
            "actions": actions,
            "package": str_or(body, "package", ""),
            "icon_png": str_or(body, "iconPng", ""),
        });
        items.retain(|n| entry_id(n) != nid);
        items.insert(0, entry.clone());
        items.truncate(self.max_items);
        if show_desktop_popup && !bool_or(&entry, "silent", false) {
            desktop_notify_simple(&entry);
        }
        Some(entry)
    }

    pub fn dismiss(&mut self, device_id: &str, notif_id: &str) {
        if let Some(items) = self.by_device.get_mut(device_id) {
            items.retain(|n| entry_id(n) != notif_id);
        }
    }

    pub fn list_for_device(&self, device_id: &str) -> Vec<Value> {
        self.by_device.get(device_id).cloned().unwrap_or_default()
    }
}

/// `NotificationStore._desktop_notify`: fire-and-forget Notify (no-op without a tokio runtime).
fn desktop_notify_simple(entry: &Value) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    let app = str_or(entry, "app_name", "");
    let title_s = str_or(entry, "title", "");
    let title = if title_s.is_empty() { app } else { format!("{app}: {title_s}") };
    let text = str_or(entry, "text", "");
    handle.spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(2), async move {
            let conn = zbus::Connection::session().await?;
            let mut hints: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
            hints.insert("transient", false.into());
            conn.call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &("PearConnect", 0u32, "xyz.pearos.PearConnect", title.as_str(), text.as_str(),
                  Vec::<&str>::new(), hints, 5000i32),
            )
            .await?;
            Ok::<(), zbus::Error>(())
        })
        .await;
    });
}

// ------------------------------------------------------------------ SQLite helpers

fn row_to_value(row: &Row<'_>) -> rusqlite::Result<Value> {
    let stmt = row.as_ref();
    let mut m = Map::new();
    for i in 0..stmt.column_count() {
        let name = stmt.column_name(i)?.to_string();
        let v = match row.get_ref(i)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n) => json!(n),
            ValueRef::Real(f) => json!(f),
            ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
            ValueRef::Blob(b) => json!(String::from_utf8_lossy(b)),
        };
        m.insert(name, v);
    }
    Ok(Value::Object(m))
}

fn open_conn(path: &Path) -> anyhow::Result<Connection> {
    Connection::open(path).with_context(|| format!("open {}", path.display()))
}

/// Stable 64-bit FNV-1a (stands in for Python's per-process `hash()`).
fn fnv1a(s: &str) -> i64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h as i64
}

// ------------------------------------------------------------------ SMS

/// SQLite-backed SMS store (`SmsStore`), same schema as messages.db. Blocking.
#[derive(Clone, Debug)]
pub struct SmsStore {
    pub db_path: PathBuf,
}

impl SmsStore {
    pub fn open_default() -> anyhow::Result<Self> {
        Self::open(messages_db())
    }

    pub fn open(db_path: PathBuf) -> anyhow::Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let s = Self { db_path };
        let c = open_conn(&s.db_path)?;
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS sms_messages (
                    device_id TEXT NOT NULL,
                    thread_id TEXT NOT NULL,
                    msg_id TEXT NOT NULL,
                    address TEXT NOT NULL,
                    contact_name TEXT DEFAULT '',
                    body TEXT NOT NULL,
                    date_ms INTEGER NOT NULL,
                    msg_type INTEGER NOT NULL DEFAULT 1,
                    is_read INTEGER NOT NULL DEFAULT 1,
                    PRIMARY KEY (device_id, msg_id)
                );
             CREATE INDEX IF NOT EXISTS idx_sms_thread ON sms_messages(device_id, thread_id, date_ms);",
        )?;
        Ok(s)
    }

    pub fn ingest_messages(&self, device_id: &str, messages: &[Value]) -> anyhow::Result<usize> {
        if messages.is_empty() {
            return Ok(0);
        }
        let mut c = open_conn(&self.db_path)?;
        let tx = c.transaction()?;
        let mut count = 0;
        for m in messages {
            let first = m.get("addresses").filter(|a| truthy(a)).and_then(|a| a.as_array()).and_then(|a| a.first());
            let addr = match first {
                Some(Value::Object(o)) => o.get("address").map(crate::pyval::py_str).unwrap_or_default(),
                _ => str_or(m, "address", "Unknown"),
            };
            let cname = match get_truthy(m, "contactName").or_else(|| get_truthy(m, "sender")) {
                Some(v) => crate::pyval::py_str(v),
                None => String::new(),
            };
            let tid = match get_truthy(m, "thread_id").or_else(|| get_truthy(m, "threadId")) {
                Some(v) => crate::pyval::py_str(v),
                None => addr.clone(),
            };
            let mid = match get_truthy(m, "_id").or_else(|| get_truthy(m, "id")) {
                Some(v) => crate::pyval::py_str(v),
                None => {
                    let date = m.get("date").map(crate::pyval::py_str).unwrap_or_else(|| "None".into());
                    let body = m.get("body").map(crate::pyval::py_str).unwrap_or_default();
                    format!("{tid}:{date}:{}", fnv1a(&body))
                }
            };
            let body = str_or(m, "body", "");
            let date_ms = int_or(m, "date", crate::now_ms()).unwrap_or_else(crate::now_ms);
            let mtype = int_or(m, "type", 1).unwrap_or(1);
            let is_read = m.get("read").and_then(py_int).unwrap_or(1);
            tx.execute(
                "INSERT OR REPLACE INTO sms_messages
                 (device_id, thread_id, msg_id, address, contact_name, body, date_ms, msg_type, is_read)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![device_id, tid, mid, addr, cname, body, date_ms, mtype, is_read],
            )?;
            count += 1;
            if mtype == 2 && !mid.starts_with("pending:") {
                // The phone echoed back a text we sent from the desktop: drop its placeholder.
                tx.execute(
                    "DELETE FROM sms_messages WHERE device_id = ? AND msg_id LIKE 'pending:%' AND body = ?",
                    params![device_id, body],
                )?;
            }
        }
        tx.commit()?;
        Ok(count)
    }

    pub fn list_conversations(&self, device_id: &str) -> anyhow::Result<Vec<Value>> {
        let c = open_conn(&self.db_path)?;
        let mut st = c.prepare(
            "SELECT m.thread_id, m.address, m.body, m.msg_type, m.date_ms AS last_date_ms,
                    (SELECT MAX(contact_name) FROM sms_messages n
                      WHERE n.device_id = m.device_id AND n.thread_id = m.thread_id) AS contact_name,
                    (SELECT COUNT(*) FROM sms_messages u
                      WHERE u.device_id = m.device_id AND u.thread_id = m.thread_id
                        AND u.is_read = 0 AND u.msg_type = 1) AS unread
             FROM sms_messages m
             WHERE m.device_id = ?
               AND m.date_ms = (SELECT MAX(date_ms) FROM sms_messages x
                                 WHERE x.device_id = m.device_id AND x.thread_id = m.thread_id)
             GROUP BY m.thread_id
             ORDER BY last_date_ms DESC",
        )?;
        let rows = st.query_map(params![device_id], row_to_value)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn get_thread(&self, device_id: &str, thread_id: &str, limit: i64) -> anyhow::Result<Vec<Value>> {
        let c = open_conn(&self.db_path)?;
        let mut st = c.prepare(
            "SELECT * FROM (
                 SELECT thread_id, msg_id, address, contact_name, body, date_ms, msg_type, is_read
                 FROM sms_messages
                 WHERE device_id = ? AND thread_id = ?
                 ORDER BY date_ms DESC
                 LIMIT ?
             ) ORDER BY date_ms ASC",
        )?;
        let rows = st.query_map(params![device_id, thread_id, limit], row_to_value)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

// ------------------------------------------------------------------ clipboard

/// `set_system_clipboard(text)` via wl-copy (blocking, 2 s). The Python GDK fallback needs GTK and is dropped.
pub fn set_system_clipboard(text: &str) {
    if text.is_empty() || crate::proc::which("wl-copy").is_none() {
        return;
    }
    let _ = crate::proc::run_with_stdin(&["wl-copy"], Some(text.as_bytes()), Duration::from_secs(2));
}

// ------------------------------------------------------------------ call log

pub const CALL_TYPES: &[(i64, &str)] = &[
    (1, "incoming"),
    (2, "outgoing"),
    (3, "missed"),
    (4, "voicemail"),
    (5, "rejected"),
    (6, "blocked"),
    (7, "answered_elsewhere"),
];

pub fn call_kind(t: i64) -> &'static str {
    CALL_TYPES.iter().find(|(k, _)| *k == t).map(|(_, v)| *v).unwrap_or("other")
}

/// Append-only phone call history (`CallLogStore`). Rows are never deleted. Blocking.
#[derive(Clone, Debug)]
pub struct CallLogStore {
    pub db_path: PathBuf,
}

impl CallLogStore {
    pub fn open_default() -> anyhow::Result<Self> {
        Self::open(calllog_db())
    }

    pub fn open(db_path: PathBuf) -> anyhow::Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let s = Self { db_path };
        open_conn(&s.db_path)?.execute_batch(
            "CREATE TABLE IF NOT EXISTS calls (
                    device_id TEXT NOT NULL,
                    date_ms INTEGER NOT NULL,
                    number TEXT NOT NULL,
                    name TEXT NOT NULL DEFAULT '',
                    duration INTEGER NOT NULL DEFAULT 0,
                    call_type INTEGER NOT NULL DEFAULT 1,
                    PRIMARY KEY (device_id, date_ms, number)
                )",
        )?;
        Ok(s)
    }

    /// Insert new calls; refresh name/duration/type of known ones. Returns rows newly added.
    pub fn ingest(&self, device_id: &str, calls: &[Value]) -> anyhow::Result<usize> {
        let mut c = open_conn(&self.db_path)?;
        let tx = c.transaction()?;
        let mut added = 0;
        for k in calls {
            let Some(date) = k.get("date").and_then(py_int) else { continue };
            let number = str_or(k, "number", "");
            let name = str_or(k, "name", "");
            let (Some(duration), Some(ctype)) = (int_or(k, "duration", 0), int_or(k, "type", 1)) else {
                continue;
            };
            let n = tx.execute(
                "INSERT OR IGNORE INTO calls VALUES (?, ?, ?, ?, ?, ?)",
                params![device_id, date, number, name, duration, ctype],
            )?;
            if n > 0 {
                added += 1;
            } else {
                tx.execute(
                    "UPDATE calls SET name = CASE WHEN ? != '' THEN ? ELSE name END, duration = ?, call_type = ? \
                     WHERE device_id = ? AND date_ms = ? AND number = ?",
                    params![name, name, duration, ctype, device_id, date, number],
                )?;
            }
        }
        tx.commit()?;
        Ok(added)
    }

    pub fn latest(&self, device_id: &str) -> anyhow::Result<i64> {
        let c = open_conn(&self.db_path)?;
        let v: Option<i64> =
            c.query_row("SELECT MAX(date_ms) FROM calls WHERE device_id = ?", params![device_id], |r| r.get(0))?;
        Ok(v.unwrap_or(0))
    }

    pub fn list(&self, device_id: &str, limit: i64, query: &str) -> anyhow::Result<Vec<Value>> {
        let mut sql = String::from("SELECT * FROM calls WHERE 1=1");
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if !device_id.is_empty() {
            sql.push_str(" AND device_id = ?");
            args.push(device_id.to_string().into());
        }
        if !query.is_empty() {
            sql.push_str(" AND (number LIKE ? OR name LIKE ?)");
            let pat = format!("%{query}%");
            args.push(pat.clone().into());
            args.push(pat.into());
        }
        sql.push_str(" ORDER BY date_ms DESC LIMIT ?");
        args.push(limit.clamp(1, 100_000).into());
        let c = open_conn(&self.db_path)?;
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(args), |r| {
            let mut v = row_to_value(r)?;
            let ct: i64 = r.get("call_type")?;
            if let Some(o) = v.as_object_mut() {
                o.insert("kind".into(), json!(call_kind(ct)));
            }
            Ok(v)
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sms_store_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let s = SmsStore::open(dir.path().join("sub/messages.db")).unwrap();
        let msgs = vec![
            json!({"_id": 1, "thread_id": 7, "address": "+1", "body": "hi", "date": 1000, "type": 1, "read": 0}),
            json!({"_id": 2, "thread_id": 7, "addresses": [{"address": "+1"}], "body": "yo", "date": 2000, "type": 2}),
            json!({"_id": "pending:x", "thread_id": 8, "address": "+2", "body": "sent", "date": 50, "type": 2}),
            json!({"_id": 3, "thread_id": 8, "address": "+2", "body": "sent", "date": 60, "type": 2, "contactName": "Bo"}),
        ];
        assert_eq!(s.ingest_messages("d", &msgs).unwrap(), 4);
        let convs = s.list_conversations("d").unwrap();
        assert_eq!(convs.len(), 2);
        assert_eq!(convs[0]["thread_id"], "7");
        assert_eq!(convs[0]["body"], "yo");
        assert_eq!(convs[0]["unread"], 1);
        assert_eq!(convs[0]["last_date_ms"], 2000);
        assert_eq!(convs[1]["contact_name"], "Bo");
        // pending placeholder dropped by the echo
        let t8 = s.get_thread("d", "8", 200).unwrap();
        assert_eq!(t8.len(), 1);
        assert_eq!(t8[0]["msg_id"], "3");
        let t7 = s.get_thread("d", "7", 1).unwrap();
        assert_eq!(t7.len(), 1);
        assert_eq!(t7[0]["body"], "yo");
        assert!(s.list_conversations("other").unwrap().is_empty());
    }

    #[test]
    fn calllog_store_append_only() {
        let dir = tempfile::tempdir().unwrap();
        let s = CallLogStore::open(dir.path().join("calllog.db")).unwrap();
        let calls = vec![
            json!({"date": 1000, "number": "+1", "name": "", "duration": 3, "type": 1}),
            json!({"date": "2000", "number": "+2", "name": "Al", "duration": 0, "type": 3}),
            json!({"number": "+3"}),
            json!({"date": "bad"}),
        ];
        assert_eq!(s.ingest("d", &calls).unwrap(), 2);
        assert_eq!(s.ingest("d", &[json!({"date": 1000, "number": "+1", "name": "Ann", "duration": 9, "type": 2})]).unwrap(), 0);
        assert_eq!(s.latest("d").unwrap(), 2000);
        assert_eq!(s.latest("x").unwrap(), 0);
        let all = s.list("", 500, "").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["kind"], "missed");
        assert_eq!(all[1]["name"], "Ann");
        assert_eq!(all[1]["duration"], 9);
        assert_eq!(all[1]["kind"], "outgoing");
        assert_eq!(s.list("d", 500, "Al").unwrap().len(), 1);
        assert_eq!(s.list("d", 0, "").unwrap().len(), 1);
    }

    #[test]
    fn notification_store() {
        let mut n = NotificationStore::default();
        assert!(n.ingest("d", "Phone", &json!({}), false).is_none());
        let e = n.ingest("d", "Phone", &json!({"id": "a", "title": "T", "time": 5}), false).unwrap();
        assert_eq!(e["app_name"], "Phone");
        assert_eq!(e["ts"], 5);
        assert_eq!(e["dismissable"], true);
        n.ingest("d", "Phone", &json!({"id": 2, "appName": "X"}), false);
        assert_eq!(n.list_for_device("d")[0]["id"], "2");
        let c = n.ingest("d", "Phone", &json!({"id": "a", "isCancel": true}), false).unwrap();
        assert_eq!(c["cancelled"], true);
        n.dismiss("d", "2");
        assert!(n.list_for_device("d").is_empty());
    }

    #[test]
    fn health_normalize() {
        let h = normalize_health_payload("d", "kdeconnect.battery", &json!({"currentCharge": 50, "isCharging": 1}), None);
        assert_eq!(h["battery_level"], 50);
        assert_eq!(h["is_charging"], true);
        let h = normalize_health_payload(
            "d",
            "kdeconnect.connectivity_report",
            &json!({"signalStrengths": {"0": {"networkType": "LTE", "signalStrength": 3}}}),
            Some(&h),
        );
        assert_eq!(h["network_type"], "LTE");
        assert_eq!(h["battery_level"], 50);
        let h = normalize_health_payload("d", "pearconnect.health", &json!({"ramTotalMb": 8000, "cpuTempC": null}), Some(&h));
        assert_eq!(h["ram_total_mb"], 8000);
        let local = collect_local_health();
        assert!(local["ramTotalMb"].as_i64().unwrap_or(0) > 0);
    }
}
