//! `protocol.build_packet` and the packet types used by the feature modules.

use serde_json::{json, Map, Value};

pub const PKT_SHARE: &str = "kdeconnect.share.request";
pub const PKT_PEAR_AIRDROP_OFFER: &str = "pearconnect.airdrop.offer";
pub const PKT_PEAR_AIRDROP_RESP: &str = "pearconnect.airdrop.response";
pub const PKT_PEAR_AIRDROP_CHUNK: &str = "pearconnect.airdrop.chunk";
pub const PKT_PEAR_FILESYNC_MANIFEST: &str = "pearconnect.filesync.manifest";
pub const PKT_PEAR_FILESYNC_GET: &str = "pearconnect.filesync.get";
pub const PKT_PEAR_FILESYNC_PUT: &str = "pearconnect.filesync.put";
pub const PKT_PEAR_FILESYNC_DEL: &str = "pearconnect.filesync.delete";

pub const TRANSFER_PORT_RANGE: (u16, u16) = (1739, 1764);
pub const STREAM_PORT: u16 = 1765;

/// Identical to `protocol.build_packet`: `{"id": ms, "type", "body", ["payloadSize"], ["payloadTransferInfo"]}`.
pub fn build_packet(
    pkt_type: &str,
    body: Value,
    payload_size: Option<u64>,
    payload_info: Option<Value>,
) -> Value {
    let body = match body {
        Value::Null => Value::Object(Map::new()),
        b => b,
    };
    let mut pkt = json!({"id": crate::now_ms(), "type": pkt_type, "body": body});
    if let Some(obj) = pkt.as_object_mut() {
        if let Some(sz) = payload_size {
            obj.insert("payloadSize".into(), json!(sz));
        }
        if let Some(info) = payload_info {
            obj.insert("payloadTransferInfo".into(), info);
        }
    }
    pkt
}
