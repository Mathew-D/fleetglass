#!/usr/bin/env bash
# Install Fleetglass for the current user: binaries, icon theme entries,
# and a .desktop launcher (with a Settings action).
#
# Usage:
#   ./install.sh              # build (if needed) + install
#   ./install.sh --no-build   # install existing target/release binaries
#   ./install.sh --autostart  # also start Fleetglass at login
#   ./install.sh --uninstall  # remove everything this script installs
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")" && pwd)"
RUST_DIR="$REPO_ROOT"
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
APP_DIR="$PREFIX/share/applications"
ICON_THEME="$PREFIX/share/icons/hicolor"
AUTOSTART_DIR="$HOME/.config/autostart"

DO_BUILD=1
DO_AUTOSTART=0
DO_UNINSTALL=0
for arg in "$@"; do
    case "$arg" in
        --no-build) DO_BUILD=0 ;;
        --autostart) DO_AUTOSTART=1 ;;
        --uninstall) DO_UNINSTALL=1 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

if [[ $DO_UNINSTALL -eq 1 ]]; then
    rm -f "$BIN_DIR/fleetglass" "$BIN_DIR/fleetglass-settings" \
          "$APP_DIR/fleetglass.desktop" \
          "$ICON_THEME/scalable/apps/fleetglass.svg" \
          "$ICON_THEME/64x64/apps/fleetglass.png" \
          "$AUTOSTART_DIR/fleetglass.desktop"
    command -v update-desktop-database >/dev/null && update-desktop-database "$APP_DIR" || true
    echo "Fleetglass uninstalled."
    exit 0
fi

if [[ $DO_BUILD -eq 1 ]]; then
    (cd "$RUST_DIR" && cargo build --release)
fi

install -Dm755 "$RUST_DIR/target/release/fleetglass" "$BIN_DIR/fleetglass"
install -Dm755 "$RUST_DIR/target/release/fleetglass-settings" "$BIN_DIR/fleetglass-settings"

install -Dm644 "$RUST_DIR/assets/fleetglass.svg" "$ICON_THEME/scalable/apps/fleetglass.svg"
install -Dm644 "$RUST_DIR/assets/fleetglass.png" "$ICON_THEME/64x64/apps/fleetglass.png"

cat > "$APP_DIR/fleetglass.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Fleetglass
GenericName=EVE Client Previewer
Comment=Live thumbnail previews for multiboxing EVE Online
Exec=$BIN_DIR/fleetglass
Icon=fleetglass
Terminal=false
Categories=Game;Utility;
Keywords=EVE;multibox;preview;thumbnail;
StartupNotify=false
StartupWMClass=fleetglass
Actions=Settings;

[Desktop Action Settings]
Name=Settings
Exec=$BIN_DIR/fleetglass --settings
EOF

if [[ $DO_AUTOSTART -eq 1 ]]; then
    mkdir -p "$AUTOSTART_DIR"
    cat > "$AUTOSTART_DIR/fleetglass.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Fleetglass
Exec=$BIN_DIR/fleetglass
Icon=fleetglass
X-GNOME-Autostart-enabled=true
EOF
fi

command -v update-desktop-database >/dev/null && update-desktop-database "$APP_DIR" || true
command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -f -t "$ICON_THEME" 2>/dev/null || true

echo "Installed Fleetglass to $BIN_DIR"
echo "  launcher:  $APP_DIR/fleetglass.desktop"
echo "  autostart: $([ $DO_AUTOSTART -eq 1 ] && echo yes || echo 'no (--autostart to enable)')"
