#!/usr/bin/env bash
# Installs PearConnect (app, daemon, CLI, relay, systemd user service) for the current user and
# replaces KDE Connect. With sudo it also removes the kdeconnect package and installs runtime
# dependencies; --no-sudo skips system-wide changes.
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEST="$HOME/.local/share/pearconnect"
APPS="$HOME/.local/share/applications"
BIN="$HOME/.local/bin"
SYSTEMD_USER="$HOME/.config/systemd/user"

echo "==> Installing PearConnect"
command -v systemctl >/dev/null && systemctl --user stop pearconnect.service 2>/dev/null || true
rm -rf "$HOME/.local/share/peartools/pearconnect"   # old location (bundled in PearTools)
mkdir -p "$DEST/pearconnect" "$BIN" "$APPS"
install -m644 "$DIR"/pearconnect/*.py "$DEST/pearconnect/"
install -m755 "$DIR/pearconnect-gui" "$BIN/pearconnect"
install -m755 "$DIR/pearconnectd" "$BIN/pearconnectd"
install -m755 "$DIR/pearconnect-cli" "$BIN/pearconnect-cli"
install -m755 "$DIR/pearconnect-relay" "$BIN/pearconnect-relay"
install -Dm644 "$DIR/pearconnect.service" "$SYSTEMD_USER/pearconnect.service"
install -Dm644 "$DIR/xyz.pearos.PearConnect.svg" \
  "$HOME/.local/share/icons/hicolor/scalable/apps/xyz.pearos.PearConnect.svg"
# Reuse KDE Connect's main desktop ID so existing pinned launchers resolve to
# PearConnect and the app menu does not show two device-sync apps.
sed "s#Exec=pearconnect#Exec=$BIN/pearconnect#g" \
  "$DIR/xyz.pearos.PearConnect.desktop" > "$APPS/org.kde.kdeconnect.app.desktop"
rm -f "$APPS/xyz.pearos.PearConnect.desktop"

# Stop KDE Connect before package removal; also do this in --no-sudo mode.
if command -v systemctl >/dev/null; then
  systemctl --user stop 'app-org.kde.kdeconnect.app@*.service' 2>/dev/null || true
  systemctl --user disable --now app-org.kde.kdeconnect.daemon@autostart.service 2>/dev/null || true
fi
command -v pkill >/dev/null && {
  pkill -x kdeconnect-app 2>/dev/null || true
  pkill -x kdeconnectd 2>/dev/null || true
}

if [ "${1:-}" != "--no-sudo" ]; then
  echo "==> Replacing KDE Connect with PearConnect"
  if KDECONNECT_PLAN="$(apt-get -s remove kdeconnect 2>&1)"; then
    mapfile -t KDECONNECT_REMOVALS < <(printf '%s\n' "$KDECONNECT_PLAN" | awk '$1 == "Remv" { print $2 }')
  else
    KDECONNECT_REMOVALS=(plan-failed)
  fi
  if [ "${#KDECONNECT_REMOVALS[@]}" -eq 0 ]; then
    echo "   KDE Connect package is not installed; no package removal needed."
  elif [ "${#KDECONNECT_REMOVALS[@]}" -eq 1 ] && [ "${KDECONNECT_REMOVALS[0]}" = "kdeconnect" ]; then
    sudo apt-get remove -y kdeconnect || echo "   KDE Connect removal failed; PearConnect remains installed alongside it."
  else
    echo "   Skipping KDE Connect removal: apt would remove packages beyond kdeconnect."
    if [ "${KDECONNECT_REMOVALS[0]}" = "plan-failed" ]; then
      echo "   Could not simulate the apt removal plan."
    else
      printf '   Planned removals: %s\n' "${KDECONNECT_REMOVALS[*]}"
    fi
  fi
  echo "==> Installing runtime dependencies (needs sudo)"
  sudo apt-get install -y python3-gi gir1.2-gtk-4.0 gir1.2-adw-1 avahi-daemon bluez \
    pulseaudio-utils gstreamer1.0-tools gstreamer1.0-plugins-good v4l2loopback-dkms || \
    echo "   Couldn't install all dependencies now."
fi

# Hide remaining KDE Connect launchers; the autostart override keeps its daemon off.
hide_desktop_entry() {
  printf '[Desktop Entry]\nType=Application\nHidden=true\n' > "$1"
}
for id in daemon handler sms nonplasma; do hide_desktop_entry "$APPS/org.kde.kdeconnect.$id.desktop"; done
mkdir -p "$HOME/.config/autostart"
hide_desktop_entry "$HOME/.config/autostart/org.kde.kdeconnect.daemon.desktop"

command -v gtk-update-icon-cache >/dev/null && \
  gtk-update-icon-cache -qtf "$HOME/.local/share/icons/hicolor" 2>/dev/null || true
command -v kbuildsycoca6 >/dev/null && kbuildsycoca6 >/dev/null 2>&1 || true
command -v update-desktop-database >/dev/null && update-desktop-database "$APPS" 2>/dev/null || true
if command -v systemctl >/dev/null; then
  systemctl --user daemon-reload || true
  if python3 -c 'import socket; a=socket.socket(); a.bind(("0.0.0.0",1716)); a.close(); b=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); b.bind(("0.0.0.0",1716)); b.close()' 2>/dev/null; then
    systemctl --user enable --now pearconnect.service || \
      echo "   PearConnect could not start; use 'systemctl --user status pearconnect.service' for details."
  else
    echo "   PearConnect service not started: TCP or UDP port 1716 is still in use."
  fi
fi
echo "Done. Open 'PearConnect' from the app menu. Android app: see android/README.md."
