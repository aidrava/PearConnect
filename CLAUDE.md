# PearConnect (phone ↔ desktop continuity, KDE Connect compatible)

## Map
- pearconnect/daemon.py — asyncio daemon: packet dispatch (`if ptype == PKT_...`), IPC RPCs (`if method == ...`), devices, hotspot join, media prefs, 3-device limit
- protocol.py — packet constants + capability lists, DeviceRecord/registry (devices.json, mode 600)
- transports.py — LAN TLS/UDP 1716, Bluetooth RFCOMM, USB (adb), relay
- media_continuity.py — virtual camera (v4l2loopback /dev/video9 + placeholder), virtual mic (PipeWire "PearConnect Microphone"), phone audio playback, stream server :1765, recorder
- network_bluetooth.py — nmcli Wi-Fi provisioning, BlueZ; app.py — GTK4 GUI; cli.py; relay_server.py; filesync.py; desktop_notify.py
- android/ — Kotlin companion (xyz.pearos.pearconnect): CompanionEngine (packet handling), PhoneActions, PhoneControls, PearAccessibilityService, AndroidMediaStreamer, PhoneAudio, MainActivity
- Packet contracts must match on both sides: change protocol.py and CompanionEngine.kt together.

## Commands
- Install: `bash install.sh --no-sudo` → ~/.local/share/pearconnect, bins in ~/.local/bin
- Restart: `systemctl --user restart pearconnect.service` (~2 s); GUI: kill the `bin/pearconnect` pid, `setsid ~/.local/bin/pearconnect &`
- Logs: `journalctl --user -u pearconnect.service --since -1min`
- CLI: `pearconnect-cli -l`, `-d <id> --share FILE`
- Check: `python3 -m py_compile pearconnect/*.py`
- Android: `cd android && JAVA_HOME=~/.local/share/android-build/<jdk> ./gradlew :app:assembleDebug` (SDK in ~/.local/share/android-build; local.properties gitignored). Send APK: `bluedevil-sendfile -u <phone MAC> -f <apk>` or CLI `--share`.

## Pitfalls
- Python 3.12+: `server.wait_closed()` waits for clients — always wrap in wait_for(timeout).
- Desktop notifications need plasmashell running.
- Android automation (hotspot/tiles) is device-specific; phone must be unlocked. Not yet verified on a real phone.
- No tests yet.
- Phone sound: a BT-paired phone also uses the laptop as an A2DP speaker (BlueZ audio-gateway profile), independent of PearConnect. Daemon `_bt_audio_guard_loop` drops A2DP (DisconnectProfile 0000110a) every 3 s for paired phones; opt out with setting `allow_bt_media_audio`. MediaTransport1.UUID reports the local role (110b).
- Camera latency: MJPEG frames bypass the shared feed queue (single latest-frame slot + own thread); gst has a leaky 1-buffer queue; phone MediaSocket sets tcpNoDelay. Don't reintroduce buffering.
- Sensor toggles (sensors_off, camera_access, mic_access): camera/mic go over adb `cmd sensor_privacy` when exactly one USB-debugging phone is attached, else the phone flips QS tiles via accessibility. "Sensors Off" is a developer QS tile only (no adb command).

