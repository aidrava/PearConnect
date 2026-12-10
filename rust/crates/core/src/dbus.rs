//! xyz.pearos.PearConnect.Daemon on the session bus (daemon.py _register_dbus).

use crate::daemon::{open_app, Daemon};
use crate::protocol::{to_compact_json, DBUS_NAME, DBUS_PATH};
use serde_json::{json, Value};
use std::sync::{Arc, Weak};

struct Iface {
    daemon: Weak<Daemon>,
}

impl Iface {
    async fn rpc(&self, method: &str, params: Value) -> Value {
        match self.daemon.upgrade() {
            Some(d) => d.dispatch_rpc(method.into(), params).await,
            None => Value::Null,
        }
    }
}

fn ok(v: &Value) -> bool {
    v.get("ok").map(crate::protocol::truthy).unwrap_or(false)
}

#[zbus::interface(name = "xyz.pearos.PearConnect")]
impl Iface {
    async fn get_state(&self) -> String {
        let st = self.rpc("status", json!({})).await;
        let devs = self.rpc("list_devices", json!({})).await;
        let trs = self.rpc("list_transfers", json!({})).await;
        to_compact_json(&json!({"status": st, "devices": devs, "transfers": trs}))
    }

    async fn refresh(&self) {
        self.rpc("refresh", json!({})).await;
    }

    async fn send_file(&self, device_id: String, path: String) -> bool {
        ok(&self.rpc("send_file", json!({"device_id": device_id, "path": path})).await)
    }

    async fn accept_transfer(&self, transfer_id: String) -> bool {
        ok(&self.rpc("accept_transfer", json!({"transfer_id": transfer_id})).await)
    }

    async fn decline_transfer(&self, transfer_id: String) -> bool {
        ok(&self.rpc("decline_transfer", json!({"transfer_id": transfer_id})).await)
    }

    async fn open_app(&self, tab: String) {
        let tab = if tab.is_empty() { "overview".to_string() } else { tab };
        open_app(&tab);
    }

    #[zbus(signal)]
    async fn state_changed(emitter: &zbus::object_server::SignalEmitter<'_>, event_json: &str) -> zbus::Result<()>;
}

pub async fn register(daemon: Arc<Daemon>) {
    daemon.events.set_runtime(tokio::runtime::Handle::current());
    let iface = || Iface { daemon: Arc::downgrade(&daemon) };
    let build = async {
        zbus::connection::Builder::session()?
            .name(DBUS_NAME)?
            .serve_at(DBUS_PATH, iface())?
            .build()
            .await
    };
    let conn = match build.await {
        Ok(c) => Ok(c),
        Err(e) => {
            tracing::warn!("D-Bus name {DBUS_NAME} unavailable ({e}); serving without it");
            async { zbus::connection::Builder::session()?.serve_at(DBUS_PATH, iface())?.build().await }.await
        }
    };
    match conn {
        Ok(c) => {
            let _ = daemon.events.dbus.set(c);
        }
        Err(e) => tracing::warn!("D-Bus unavailable: {e}"),
    }
}
