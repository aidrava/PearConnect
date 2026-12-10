//! Event fan-out to IPC subscribers (`{"event","data"}` lines) and the D-Bus StateChanged signal.

use crate::protocol::{to_compact_json, DBUS_IFACE, DBUS_PATH};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc;

pub struct EventHub {
    subs: Mutex<Vec<mpsc::Sender<Arc<str>>>>,
    pub dbus: OnceLock<zbus::Connection>,
    rt: OnceLock<tokio::runtime::Handle>,
}

impl EventHub {
    pub fn new() -> Arc<Self> {
        Arc::new(EventHub {
            subs: Mutex::new(vec![]),
            dbus: OnceLock::new(),
            rt: OnceLock::new(),
        })
    }

    pub fn subscribe(&self, tx: mpsc::Sender<Arc<str>>) {
        if let Ok(mut g) = self.subs.lock() {
            g.push(tx);
        }
    }

    pub fn close_all(&self) {
        if let Ok(mut g) = self.subs.lock() {
            g.clear();
        }
    }

    pub fn subscriber_count(&self) -> usize {
        self.subs.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Thread-safe, never blocks (Python `_emit_sync` / `_emit_threadsafe`).
    pub fn emit(&self, event: &str, data: Value) {
        let msg = json!({"event": event, "data": data});
        let text = to_compact_json(&msg);
        let line: Arc<str> = Arc::from(format!("{text}\n"));
        if let Ok(mut g) = self.subs.lock() {
            g.retain(|tx| match tx.try_send(line.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => true, // slow client: drop this event
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
        }
        if let Some(conn) = self.dbus.get().cloned() {
            let rt = match tokio::runtime::Handle::try_current() {
                Ok(h) => Some(h),
                Err(_) => self.rt.get().cloned(),
            };
            if let Some(rt) = rt {
                let _ = self.rt.set(rt.clone());
                rt.spawn(async move {
                    let _ = conn.emit_signal(None::<&str>, DBUS_PATH, DBUS_IFACE, "StateChanged", &(text,)).await;
                });
            }
        }
    }

    pub fn set_runtime(&self, h: tokio::runtime::Handle) {
        let _ = self.rt.set(h);
    }
}
