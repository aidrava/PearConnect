# PearConnect (phone ↔ desktop continuity, KDE Connect compatible)

## Map
- pearconnect/daemon.py — asyncio daemon: packet dispatch (`if ptype == PKT_...`), IPC RPCs (`if method == ...`), devices, hotspot join, media prefs, 3-device limit
- protocol.py — packet constants + capability lists, DeviceRecord/registry (devices.json, mode 600)
- transports.py — LAN TLS/UDP 1716, Bluetooth RFCOMM, USB (adb), relay
- media_continuity.py — virtual camera (v4l2loopback /dev/video9 + placeholder), virtual mic (PipeWire "PearConnect Microphone"), phone audio playback, stream server :1765, recorder
- UI layout/categories/icons/status wording: docs/ui-spec.md (desktop + Android share it). app.py: `NAV` list (section → page, title, icon, tile colour) drives the sidebar; pages registered with `_add_page(name, widget)` into a Gtk.Stack; `show_page(name)` (old names files/media/netbt aliased via PAGE_ALIASES); device card + offline banner from `_device_state()`; device actions go through `_do_dev_rpc` (gated by `_phone_ready()`); all RPC/event callbacks run via `_run_cb` (exceptions logged, never raised).
- Daemon auto-USB: polls adb every 5 s, starts the tunnel for authorised phones and relaunches the phone app (monkey, ≤1/60 s); list_devices has status/offline_reason.
- network_bluetooth.py — nmcli Wi-Fi provisioning, BlueZ; app.py — GTK4 GUI; cli.py; relay_server.py; filesync.py; desktop_notify.py
- Call history: phone CallLogBridge.kt pushes `pearconnect.calllog` {calls}; desktop telemetry.CallLogStore (~/.local/share/pearconnect/calllog.db, key device+date+number) is append-only — never delete rows, so it survives clearing the phone log. On connect daemon sends `pearconnect.calllog.request` {since: newest stored − 60 s}; RPCs `call_log`, `sync_calllog` {full}; setting `calllog_sync`; GUI Calls tab; CLI `--calls N`.
- android/ — Kotlin companion (xyz.pearos.pearconnect): CompanionEngine (packet handling), PhoneActions, PhoneControls, PearAccessibilityService, AndroidMediaStreamer, PhoneAudio, MainActivity
- Packet contracts must match on both sides: change protocol.py and CompanionEngine.kt together.

## Commands
- Install: `bash install.sh --no-sudo` → ~/.local/share/pearconnect, bins in ~/.local/bin
- Restart: `systemctl --user restart pearconnect.service` (~2 s); GUI: kill the `bin/pearconnect` pid, `setsid ~/.local/bin/pearconnect &`
- Logs: `journalctl --user -u pearconnect.service --since -1min`
- CLI: `pearconnect-cli -l`, `-d <id> --share FILE`
- Check: `python3 -m py_compile pearconnect/*.py`
- Android: `cd android && JAVA_HOME=~/.local/share/android-build/jdk-dl/jdk-17.0.21.1+2 ./gradlew :app:assembleDebug` (SDK in ~/.local/share/android-build; local.properties gitignored). Send APK: `bluedevil-sendfile -u <phone MAC> -f <apk>` or CLI `--share`.

## Pitfalls
- Python 3.12+: `server.wait_closed()` waits for clients — always wrap in wait_for(timeout).
- Desktop notifications need plasmashell running.
- Android automation (hotspot/tiles) is device-specific; phone must be unlocked. Not yet verified on a real phone.
- No tests yet.
- Android ContentResolver: never put LIMIT in sortOrder for CallLog (provider throws "Invalid token LIMIT" and crashes the app); cap in the cursor loop. Catch Exception, not just SecurityException, in provider queries.
- adb lives in ~/.local/share/android-build/sdk/platform-tools/adb (not on PATH). USB link: `pearconnect-cli --pair-usb <serial>`. Reinstalling the APK kills the app; relaunch it.
- Phone sound: a BT-paired phone also uses the laptop as an A2DP speaker (BlueZ audio-gateway profile), independent of PearConnect. Daemon `_bt_audio_guard_loop` drops A2DP (DisconnectProfile 0000110a) every 3 s for paired phones; opt out with setting `allow_bt_media_audio`. MediaTransport1.UUID reports the local role (110b).
- Camera latency: MJPEG frames bypass the shared feed queue (single latest-frame slot + own thread); gst has a leaky 1-buffer queue; phone MediaSocket sets tcpNoDelay. Don't reintroduce buffering.
- Sensor toggles (sensors_off, camera_access, mic_access): camera/mic go over adb `cmd sensor_privacy` when exactly one USB-debugging phone is attached, else the phone flips QS tiles via accessibility. "Sensors Off" is a developer QS tile only (no adb command).


## Rust port (branch RustiFied, rust/)
- Drop-in replacement for the Python daemon + CLI; contract in rust/PORTING.md, feature-crate API in rust/FEATURES_API.md. Python GTK app talks to either daemon over the same socket.
- Crates: core (protocol, tls [openssl: rustls rejects phones' odd self-signed certs], transports, daemon, ipc, dbus), features (stores, filesync/PearDrop, media, nmcli/BlueZ, notify), pearconnectd (bin pearconnectd-rs), cli (bin pearconnect-cli-rs).
- Build/check: `cd rust && ~/.cargo/bin/cargo build --release && ~/.cargo/bin/cargo clippy --workspace --all-targets -- -D warnings && ~/.cargo/bin/cargo test --workspace`
- Try it live: `systemctl --user stop pearconnect.service; rust/target/release/pearconnectd-rs` … then kill it by PID and `systemctl --user start pearconnect.service`.
- Verified live: USB auto-connect + app relaunch, list_devices, calls, SMS, health, subscribe. Unverified: LAN TLS, relay, pairing, PearDrop/filesync, camera/mic, hotspot, popups.
