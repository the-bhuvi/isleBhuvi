#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

PACKAGE="$(cd -- "$(dirname -- "$0")" && pwd)"
UUID="isle-bhuvi@bhuvi.dev"
BINDIR="$HOME/.local/bin"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG="${XDG_CONFIG_HOME:-$HOME/.config}"

[ "$(id -u)" -ne 0 ] || {
    echo "Run this installer as your user, without sudo." >&2
    exit 1
}
[ -f "$PACKAGE/bin/isled-bhuvi" ] || {
    echo "The package is incomplete: bin/isled-bhuvi is missing." >&2
    exit 1
}

mkdir -p "$DATA/isle-bhuvi"
if command -v flock >/dev/null; then
    exec 9>"$DATA/isle-bhuvi/install.lock"
    flock -n 9 || {
        echo "Another Isle Bhuvi installation is running; retry when it finishes." >&2
        exit 1
    }
fi

install_binary() {
    local name="$1"
    [ -f "$PACKAGE/bin/$name" ] || return 0
    install -Dm755 "$PACKAGE/bin/$name" "$BINDIR/$name.new"
    mv -f "$BINDIR/$name.new" "$BINDIR/$name"
}

install_service() {
    local source="$1" destination="$2" rendered
    rendered="$(mktemp)"
    sed "s|@BINDIR@|$BINDIR|g" "$PACKAGE/data/$source" > "$rendered"
    install -Dm644 "$rendered" "$destination/$source"
    rm -f "$rendered"
}

install_binary isled-bhuvi
install_binary isle-shelf-bhuvi
install_binary isle-bhuvi-whisper
install -Dm755 "$PACKAGE/setup-voice.sh" "$BINDIR/isle-bhuvi-setup-voice"
install -Dm644 "$PACKAGE/README.md" "$DATA/doc/isle-bhuvi/README.md"
install -Dm644 "$PACKAGE/data/InterVariable.ttf" "$DATA/fonts/isle-bhuvi/InterVariable.ttf"
install -Dm644 "$PACKAGE/data/Inter-LICENSE.txt" "$DATA/fonts/isle-bhuvi/Inter-LICENSE.txt"
fc-cache "$DATA/fonts/isle-bhuvi" >/dev/null 2>&1 || true

install_service isled-bhuvi.service "$CONFIG/systemd/user"
install_service dev.bhuvi.IsleBhuvi.Daemon.service "$DATA/dbus-1/services"
if [ -x "$BINDIR/isle-shelf-bhuvi" ]; then
    install_service dev.bhuvi.IsleBhuvi.ShelfWindow.service "$DATA/dbus-1/services"
fi

mapfile -t PACKS < <(find "$PACKAGE" -maxdepth 1 -type f -name '*.zip' -print)
[ "${#PACKS[@]}" -eq 1 ] && [ -f "${PACKS[0]}" ] || {
    echo "The package's GNOME extension ZIP is missing." >&2
    exit 1
}
gnome-extensions install --force "${PACKS[0]}"
EXTENSION_DIR="$DATA/gnome-shell/extensions/$UUID"
glib-compile-schemas "$EXTENSION_DIR/schemas"

busctl --user call org.freedesktop.DBus /org/freedesktop/DBus \
    org.freedesktop.DBus ReloadConfig >/dev/null 2>&1 || true
systemctl --user daemon-reload 2>/dev/null || true
systemctl --user enable --now isled-bhuvi.service ||
    echo "The daemon did not start; inspect 'journalctl --user -u isled-bhuvi.service'."
gnome-extensions enable "$UUID" ||
    echo "Enable Isle Bhuvi later with: gnome-extensions enable $UUID"

if [ ! -x "$BINDIR/isle-bhuvi-whisper" ]; then
    echo "Speech recognition is not included in this package; rebuild with CMake and a C++ compiler."
fi
echo "Isle Bhuvi is installed independently. Original Isle files, settings, and data were not changed."
