//! JSON-RPC over the Unix socket (newline-delimited), daemon side and client side.

use crate::daemon::Daemon;
use crate::protocol::to_compact_json;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub fn default_socket_path() -> PathBuf {
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(rt);
        if p.is_dir() {
            return p.join("pearconnect.sock");
        }
    }
    // SAFETY: getuid has no failure mode.
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/pearconnect-{uid}.sock"))
}

pub async fn start_ipc_server(daemon: Arc<Daemon>) -> anyhow::Result<JoinHandle<()>> {
    use std::os::unix::fs::PermissionsExt;
    let path = daemon.socket_path.clone();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let d = daemon.clone();
                    tokio::spawn(async move { handle_ipc(d, stream).await });
                }
                Err(e) => {
                    tracing::warn!("IPC accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }))
}

async fn handle_ipc(daemon: Arc<Daemon>, stream: tokio::net::UnixStream) {
    let (rd, mut wr) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<Arc<str>>(4096);
    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if wr.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });
    let mut reader = crate::tls::LineReader::new(rd);
    let mut subscribed = false;
    loop {
        let Some(line) = reader.read_line(Duration::from_secs(u32::MAX as u64)).await else { break };
        let Ok(Value::Object(req)) = serde_json::from_slice::<Value>(&line) else { continue };
        let method = req.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        if method == "subscribe" {
            if !subscribed {
                subscribed = true;
                daemon.events.subscribe(tx.clone());
            }
            if tx.send(Arc::from("{\"id\":0,\"result\":{\"subscribed\":true}}\n")).await.is_err() {
                break;
            }
            continue;
        }
        let params = match req.get("params") {
            Some(v) if crate::protocol::truthy(v) => v.clone(),
            _ => json!({}),
        };
        let id = req.get("id").cloned().unwrap_or(json!(0));
        // Run the RPC as its own task so a panic is contained to this request.
        let d = daemon.clone();
        let res = tokio::spawn(async move { d.dispatch_rpc(method, params).await })
            .await
            .unwrap_or_else(|e| json!({"ok": false, "error": format!("internal error: {e}")}));
        let resp = json!({"id": id, "result": res});
        let text = format!("{}\n", to_compact_json(&resp));
        if tx.send(Arc::from(text)).await.is_err() {
            break;
        }
    }
    drop(tx);
    let _ = writer.await;
}

/// Blocking client used by the CLI (pearconnect.cli.rpc_call).
pub fn rpc_call(method: &str, params: Value, timeout: Duration) -> anyhow::Result<Value> {
    let path = default_socket_path();
    let mut s = std::os::unix::net::UnixStream::connect(&path)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    let req = json!({"id": 1, "method": method, "params": params});
    s.write_all(format!("{}\n", serde_json::to_string(&req)?).as_bytes())?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        let n = s.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.contains(&b'\n') {
            break;
        }
    }
    let line = buf.split(|&b| b == b'\n').next().unwrap_or(&[]);
    let resp: Value = serde_json::from_slice(line)?;
    if let Some(err) = resp.get("error") {
        if crate::protocol::truthy(err) {
            anyhow::bail!("{}", crate::protocol::py_str(err));
        }
    }
    Ok(resp.get("result").cloned().unwrap_or(Value::Null))
}
