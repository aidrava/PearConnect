# PearConnect Android companion (MVP)

This native Android app is the initial companion for the PearConnect Linux daemon in `../PearTools/pearconnect`. While open, it advertises a KDE Connect compatible phone identity over UDP 1716, listens for the Linux TCP/TLS identity handshake on 1716, and registers a dedicated PearConnect Bluetooth RFCOMM service (UUID `a6f1c0de-5e4a-4c4b-9d2a-70ea2c0ec7a1`). Once the phone and computer are paired in Bluetooth settings, the desktop daemon finds that service over SDP and connects over Bluetooth + TLS — no shared Wi-Fi needed. It asks before trusting a new desktop and pins its certificate, replies to pings, reports basic battery/device health, accepts Android share-sheet files for PearDrop over a temporary direct TCP port, and receives PearDrop offers into Downloads/PearConnect with size and SHA-256 verification. File payload connections are limited to the desktop's observed LAN address.

The fingerprint is pinned after the first TLS connection. That first connection still uses trust-on-first-use; compare the shown desktop identity/fingerprint with a trusted source before accepting sensitive features. Keep the app open during the current MVP pairing session.

## Build

Open this directory in Android Studio with JDK 17 and Android SDK Platform 35 installed, or from this directory run:

```sh
./gradlew :app:assembleDebug
```

The APK is written to `app/build/outputs/apk/debug/app-debug.apk`. Install it from Android Studio or with `adb install -r app/build/outputs/apk/debug/app-debug.apk`. On first use, connect the phone and desktop to the same Wi-Fi and tap **Start LAN pairing**.

Everything the app supports works over both Wi-Fi and Bluetooth: pairing, ping, phone health, PearDrop (both directions; over Bluetooth files travel as verified base64 chunks on the TLS control link), clipboard (both directions), Find Phone, remote Lock (after you allow PearConnect as a device admin), Instant Hotspot, phone controls, and Continuity Camera / Microphone / phone sound. Over Bluetooth, the desktop asks for 640×480 video and 16 kHz audio, sent as packets on the control link instead of a separate TCP stream. Expect roughly 5 fps video and 40–200 KB/s file transfers.

Continuity (turn each on in the app's **Continuity** section):

- **Notifications** — phone notifications appear as desktop popups with the app icon, the app's own action buttons, and (on KDE Plasma) an inline Reply field. Clearing one in PearConnect clears it on the phone.
- **Messages** — the 60 most recent SMS threads sync with contact names; opening a thread pulls its full history; new texts (incoming or sent from any app) stream over live; texts typed on the desktop are sent by the phone.
- **Calls** — an incoming call pops up on the desktop with Decline and Silence; missed calls are reported. (Audio stays on the phone.)
- **Accessibility** — optional. Lets the desktop flip switches Android keeps from apps: it opens the Settings screen or Quick Settings tile, taps the switch and goes back. Powers automatic Hotspot, Wi-Fi, Bluetooth, mobile data and airplane mode toggles, plus lock, screenshot, Home/Back/Recents, notification shade and power menu. Flashlight and (with Do Not Disturb access) DND work without it. The service only acts when the desktop asks.
- **Hotspot** — save the phone's *Hotspot name* and *Hotspot password* in the app's **Hotspot** section. The desktop's Hotspot button then switches the phone's Wi-Fi hotspot on (automatically with Accessibility on, otherwise via a "Tap to turn on Hotspot" notification) and joins it as soon as it's up. Bluetooth tethering still works as a fallback.
- **Media** — switches for Camera, Microphone and *Phone sound → computer*. Phone sound (Android 10+) asks once per session for Android's screen-recording consent, then streams what the phone plays (apps that block capture stay silent) to the desktop speakers.

On Android 13+, sideloaded apps may need *App info → ⋮ → Allow restricted settings* before Android lets you grant notification access or SMS permissions. RCS/chat messages and MMS pictures aren't readable by third-party apps, so only SMS text syncs; RCS conversations still appear (and can be replied to) through the Messages app's mirrored notifications.

Not implemented yet: FileSync folders.
