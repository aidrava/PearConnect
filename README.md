# PearConnect

Phone ↔ desktop continuity for pearOS (KDE Plasma): pairing over Wi-Fi or Bluetooth, PearDrop file transfer, clipboard, notifications and SMS, Find Phone, remote lock, Instant Hotspot (the phone's Wi-Fi hotspot, switched on through the Android app's accessibility service), and the phone as this computer's camera, microphone and speakers.

Split out of [pear-os-tools](https://github.com/aidrava/pear-os-tools).

## Install (desktop)

```sh
./install.sh            # or ./install.sh --no-sudo
```

The installer stops the current KDE Connect app/daemon and disables its user autostart. The default installer removes the `kdeconnect` package only when apt's simulated plan contains no other package removals, and installs runtime dependencies (GStreamer, v4l2loopback, BlueZ, Avahi). With `--no-sudo` the package stays installed but is hidden.

## Android app

See [android/README.md](android/README.md). Build with `./gradlew :app:assembleDebug` (JDK 17, Android SDK 35).

## Details

The PearConnect desktop app takes over KDE Connect's main launcher ID and starts its per-user background service at login when its discovery ports are free. The installer stops the current KDE Connect app/daemon and disables its user autostart. The default installer removes the `kdeconnect` package only when apt's simulated plan contains no other package removals. The `--no-sudo` option leaves that package installed. If TCP or UDP port 1716 remains occupied, the installer leaves PearConnect's service stopped and disabled to avoid a restart loop. PearConnect provides LAN discovery and pairing, paired-device status, PearDrop file transfers, folder sync, notification and SMS views, and continuity camera/microphone controls where the connected device and desktop have the required support.

Devices can also connect over a Tailscale or WireGuard network. For devices that cannot reach each other directly, PearConnect can use a relay server; the relay must be deployed and configured separately. This repository contains the Linux desktop app and relay server, but not a hosted relay endpoint. The installer does not edit Plasma panel configuration, so a previously added KDE Connect plasmoid may remain on the panel and need to be removed manually.
