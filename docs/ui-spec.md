# PearConnect UI spec (desktop + Android share this)

## Information architecture
Every surface groups features into the same categories, in this order:

| Category | Pages / items | Tile colour |
|---|---|---|
| (header) | Device card: name, battery %, connection pill (USB / Wi-Fi / Bluetooth / Relay / Offline) | — |
| Home | Overview: status + quick actions (Ring, Send file, Clipboard, Camera, Hotspot) | #8E8E93 grey |
| Communicate | Messages (SMS) | #30D158 green |
| | Calls (saved call history) | #30D158 green |
| | Notifications | #FF453A red |
| Share | PearDrop (send/receive files, transfers) | #0A84FF blue |
| | PearSync (folder sync) | #5E5CE6 indigo |
| | Clipboard | #64D2FF teal |
| Continuity | Camera & Microphone | #FF9F0A orange |
| | Phone Sound / Media | #FF375F pink |
| | Phone Controls (toggles) | #8E8E93 grey |
| | Network & Bluetooth (hotspot, Wi-Fi sync, BT) | #0A84FF blue |
| (footer) | Settings | #8E8E93 grey |

## Icons
Symbolic icons only (Adwaita/Breeze names on desktop; Material symbols on Android). In navigation, each icon sits on a 28 px (desktop) / 36 dp (Android) rounded-square tile (radius 7 / 9) in the category colour, with a white glyph, like macOS System Settings.

Desktop icon names: overview `go-home-symbolic`, messages `mail-message-new-symbolic` (fallback `chat-symbolic`), calls `call-start-symbolic`, notifications `preferences-system-notifications-symbolic`, peardrop `document-send-symbolic`, pearsync `emblem-synchronizing-symbolic`, clipboard `edit-paste-symbolic`, camera `camera-web-symbolic`, sound `audio-speakers-symbolic`, controls `preferences-other-symbolic`, network `network-wireless-symbolic`, settings `preferences-system-symbolic`.

## Connection status words (same everywhere)
- `Connected · USB` / `Connected · Wi-Fi` / `Connected · Bluetooth` / `Connected · Relay` (green pill)
- `Connecting…` (orange pill)
- `Offline: <reason>` (grey pill). Reasons: "phone not reachable", "PearConnect not open on phone", "not paired".

## UX rules
- Every action gives feedback: a toast on success, and on failure a clear reason (e.g. "Phone is offline — plug in USB or join the same Wi-Fi"), never just "X failed".
- Actions that need the phone are disabled (with a tooltip saying why) while it is offline.
- Empty states use an Adw.StatusPage (desktop) / centred icon + one line (Android), never a blank list.
- No blocking work on the UI thread; every handler catches exceptions.
- Plain short labels: "Send file", not "Instant AirDrop-style transfers over LAN, Mesh, or Relay".

## Daemon contract additions (for the UI)
- `list_devices` entries gain `status`: "online" | "connecting" | "offline", and `offline_reason` (string, may be empty).
- RPC failures return `{"ok": false, "error": "<human reason>"}`; when the device is offline the error is "Phone is offline".
- Event `presence` is already broadcast on connect/disconnect; the UI refreshes the device card from it.
