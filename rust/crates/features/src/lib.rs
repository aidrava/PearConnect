//! PearConnect feature modules, ported from the Python package (see rust/FEATURES_API.md).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;

pub mod desktop_notify;
pub mod filesync;
pub mod media_continuity;
pub mod network_bluetooth;
pub mod packet;
pub mod paths;
pub mod proc;
pub mod pyval;
pub mod telemetry;

/// Boxed `Send` future (used for host callbacks).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The daemon's packet sender (`transports.send_packet`).
pub trait PacketSink: Send + Sync {
    fn send_packet(&self, device_id: &str, pkt: Value) -> BoxFuture<'static, bool>;
}

/// Snapshot of the daemon settings dict (`lambda: self.settings`).
pub type SettingsFn = Arc<dyn Fn() -> Value + Send + Sync>;

/// Seconds since the epoch as float (`time.time()`).
pub fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Milliseconds since the epoch (`int(time.time() * 1000)`).
pub fn now_ms() -> i64 {
    (now_secs() * 1000.0) as i64
}
