"""PearConnect: Apple Continuity-inspired device ecosystem for pearOS.

Replaces KDE Connect on desktop with a hybrid protocol supporting both standard
KDE Connect packets and PearConnect Continuity extensions:
  * Cross-network persistent pairing (LAN + Tailscale/WireGuard + Relay + Bluetooth)
  * Continuity Camera & Continuity Microphone
  * Phone Health Metrics (battery health, temperature, RAM, storage, signal)
  * Auto Wi-Fi Network Sync & Apple-style Bluetooth proximity pairing
  * PearDrop (AirDrop-style file transfer) & Bidirectional FileSync
  * Live Notification mirroring (with inline reply) & SMS Sync
"""

APP_NAME = "PearConnect"
APP_ID = "xyz.pearos.PearConnect"
# Keep the daemon's well-known name separate from the Gtk.Application ID; using
# the same name prevents the desktop app from owning its application bus name.
DBUS_NAME = "xyz.pearos.PearConnect.Daemon"
DBUS_PATH = "/xyz/pearos/PearConnect"
DBUS_IFACE = "xyz.pearos.PearConnect"

PROTOCOL_VERSION = 8
DEFAULT_PORT = 1716
STREAM_PORT = 1765
TRANSFER_PORT_RANGE = (1739, 1764)
MDNS_PEAR_TYPE = "_pearconnect._tcp"
MDNS_KDE_TYPE = "_kdeconnect._tcp"
BLE_SERVICE_UUID = "0000fe3c-0000-1000-8000-00805f9b34fb"
