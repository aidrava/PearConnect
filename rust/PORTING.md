# PearConnect → Rust port (branch RustiFied)

Goal: a drop-in Rust replacement for the Python daemon (`pearconnect/daemon.py` and friends) and CLI (`pearconnect/cli.py`).
The Python GTK app (`pearconnect/app.py`) and the Android app must work against it unchanged.

## Must stay byte-compatible
- IPC: Unix socket `$XDG_RUNTIME_DIR/pearconnect.sock` (fallback `/tmp/pearconnect-<uid>.sock`), mode 600.
  Newline-delimited JSON. Request `{"id", "method", "params"}`; response `{"id", "result"}`.
  `{"method":"subscribe"}` → reply `{"id":0,"result":{"subscribed":true}}`, then events `{"event", "data"}` pushed on that connection.
  Every RPC method, its params and result shape must match `dispatch_rpc` in daemon.py (including `call_log`, `sync_calllog`, `list_devices` with `status`/`offline_reason`). Errors are `{"ok": false, "error": "<human reason>"}`; offline device → "Phone is offline".
- Events: same names and data as `_broadcast_event` calls in daemon.py (presence, device_updated, sms_updated, calllog_updated, telephony, notification, transfer_updated, …).
- Phone protocol: KDE Connect–style packets `{"id", "type", "body", ["payloadSize", "payloadTransferInfo"]}` + "\n", UDP 1716 discovery, TCP 1716 + TLS (same TLS role rules as transports.py `start_tls_keeping_buffer` / `_run_session`), Bluetooth RFCOMM, USB via `adb forward`, relay websocket client. Packet type constants and capability lists from protocol.py.
- Files (reuse existing pairings, do not migrate): `~/.config/pearconnect/{device_id, devices.json, settings.json, certs/}`, `~/.local/share/pearconnect/{messages.db, calllog.db, …}`. Same JSON keys, same SQLite schemas.

## Layout
```
rust/
  Cargo.toml                 workspace
  crates/core/               pearconnect-core: protocol, registry, settings, certs, transports, daemon dispatch, ipc
  crates/features/           pearconnect-features: telemetry/health, SmsStore, CallLogStore, notifications store,
                             filesync, media_continuity, network_bluetooth (nmcli/BlueZ), desktop_notify
  crates/pearconnectd/       bin `pearconnectd-rs`
  crates/cli/                bin `pearconnect-cli-rs` (same flags as cli.py)
```
`crates/features` exposes its public API in `rust/FEATURES_API.md` (written first, kept current). `core` depends on `features`, never the reverse.

## Stack
tokio; serde/serde_json; rustls + rcgen (or openssl if the TLS role/cipher rules need it — document why); rusqlite (bundled); bluer for BlueZ/RFCOMM; zbus for D-Bus/notifications; tokio-tungstenite for relay; anyhow/thiserror; tracing to stderr. External tools (adb, nmcli, gst-launch, pactl/pw-*) via tokio::process like the Python does.

## Rules
- No `unwrap()`/`expect()` on runtime data; a bad packet or RPC never kills a link or the daemon.
- Blocking work (SQLite, subprocesses) off the async workers (`spawn_blocking` or tokio::process).
- `cargo build --release` and `cargo clippy -- -D warnings` clean; unit tests for packet codec, registry/settings round-trip, stores.
- Rust toolchain: `~/.cargo/bin/cargo`.

## Testing against the real phone (core agent only)
Stop the Python service (`systemctl --user stop pearconnect.service`), run `target/release/pearconnectd-rs`, drive it with `pearconnect-cli` (Python) and `pearconnect-cli-rs`, then **always** restore: kill the Rust daemon and `systemctl --user start pearconnect.service`.
