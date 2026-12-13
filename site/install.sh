#!/bin/sh
# PVNC installer for macOS (Apple Silicon) and Linux (x86-64).
#
#   curl -fsSL https://seppel4201.github.io/pvnc/install.sh | sh
#   curl -fsSL https://seppel4201.github.io/pvnc/install.sh | sh -s -- --share
#
# --share also shares this computer automatically after every login, so it can be
# controlled from your other devices. Run it again at any time to update.
set -eu

SHARE=0
for arg in "$@"; do
  case "$arg" in
    --share) SHARE=1 ;;
    *) echo "Unknown option: $arg" >&2; exit 2 ;;
  esac
done
[ "${PVNC_SHARE:-0}" = "1" ] && SHARE=1

case "$(uname -s)/$(uname -m)" in
  Darwin/arm64) ASSET=pvnc-macos-arm64 ;;
  Linux/x86_64) ASSET=pvnc-linux-x64 ;;
  *) echo "Sorry, there is no PVNC for $(uname -s) $(uname -m) yet." >&2; exit 1 ;;
esac
URL="https://github.com/Seppel4201/pvnc/releases/latest/download/$ASSET"

say() { printf '\033[1;36m==>\033[0m %s\n' "$1"; }

download() {
  tmp="$1.download"
  if command -v curl >/dev/null 2>&1; then
    curl -fL --progress-bar -o "$tmp" "$URL"
  else
    wget -q --show-progress -O "$tmp" "$URL"
  fi
  chmod 755 "$tmp"
  mv -f "$tmp" "$1"
}

if [ "$(uname -s)" = "Darwin" ]; then
  APP="$HOME/Applications/PVNC.app"
  BIN="$APP/Contents/MacOS/pvnc"
  say "Installing PVNC to $APP"
  mkdir -p "$APP/Contents/MacOS"
  download "$BIN"
  cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>PVNC</string>
  <key>CFBundleDisplayName</key><string>PVNC</string>
  <key>CFBundleIdentifier</key><string>de.pvnc.pvnc</string>
  <key>CFBundleExecutable</key><string>pvnc</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
  xattr -dr com.apple.quarantine "$APP" 2>/dev/null || true
  codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || true

  AGENT="$HOME/Library/LaunchAgents/de.pvnc.share.plist"
  if [ "$SHARE" = "1" ]; then
    say "Sharing this Mac automatically after login"
    mkdir -p "$HOME/Library/LaunchAgents"
    cat > "$AGENT" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>de.pvnc.share</string>
  <key>ProgramArguments</key><array><string>$BIN</string><string>host</string></array>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>/tmp/pvnc-share.log</string>
  <key>StandardErrorPath</key><string>/tmp/pvnc-share.log</string>
</dict></plist>
PLIST
    launchctl bootout "gui/$(id -u)" "$AGENT" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$AGENT"
    say "Done. Allow PVNC under System Settings > Privacy & Security > Screen Recording and Accessibility."
  else
    say "Done. Starting PVNC …"
    open "$APP"
  fi
  exit 0
fi

# Linux
BIN="$HOME/.local/bin/pvnc"
say "Installing PVNC to $BIN"
mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications"
download "$BIN"
cat > "$HOME/.local/share/applications/pvnc.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=PVNC
Comment=Fast remote desktop with built-in WireGuard
Exec="$BIN"
Icon=preferences-desktop-remote-desktop
Terminal=false
Categories=Network;RemoteAccess;
DESKTOP
if [ "$SHARE" = "1" ]; then
  say "Sharing this computer automatically after login"
  mkdir -p "$HOME/.config/autostart"
  cat > "$HOME/.config/autostart/pvnc-share.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=PVNC sharing
Exec="$BIN" host
Terminal=false
X-GNOME-Autostart-enabled=true
DESKTOP
fi
if ! ldconfig -p 2>/dev/null | grep -q libpipewire-0.3; then
  echo "Note: PVNC needs PipeWire (package libpipewire-0.3-0 or pipewire-libs)." >&2
fi
case ":$PATH:" in
  *":$HOME/.local/bin:"*) ;;
  *) echo "Note: add ~/.local/bin to your PATH to run 'pvnc' from a terminal." ;;
esac
if [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then
  say "Done. Starting PVNC …"
  if [ "$SHARE" = "1" ]; then
    nohup "$BIN" host >/dev/null 2>&1 &
  else
    nohup "$BIN" >/dev/null 2>&1 &
  fi
else
  say "Done. Start PVNC from your applications menu."
fi
