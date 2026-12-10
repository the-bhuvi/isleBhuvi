#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

UUID="isle-bhuvi@bhuvi.dev"
BINDIR="$HOME/.local/bin"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG="${XDG_CONFIG_HOME:-$HOME/.config}"

gnome-extensions disable "$UUID" 2>/dev/null || true
systemctl --user disable --now isled-bhuvi.service 2>/dev/null || true

# D-Bus may have activated a helper without a user systemd manager; stop only these installed Bhuvi executables.
for process in /proc/[0-9]*; do
    pid="${process##*/}"
    executable="$(readlink "$process/exe" 2>/dev/null || true)"
    case "$executable" in
        "$BINDIR/isled-bhuvi" | "$BINDIR/isle-shelf-bhuvi")
            kill "$pid" 2>/dev/null || true
            ;;
    esac
done

rm -rf "$DATA/gnome-shell/extensions/$UUID" "$DATA/doc/isle-bhuvi" "$DATA/fonts/isle-bhuvi"
rm -f "$BINDIR/isled-bhuvi" "$BINDIR/isle-shelf-bhuvi" \
    "$BINDIR/isle-bhuvi-whisper" "$BINDIR/isle-bhuvi-setup-voice" \
    "$DATA/dbus-1/services/dev.bhuvi.IsleBhuvi.Daemon.service" \
    "$DATA/dbus-1/services/dev.bhuvi.IsleBhuvi.ShelfWindow.service" \
    "$CONFIG/systemd/user/isled-bhuvi.service"
fc-cache "$DATA/fonts" >/dev/null 2>&1 || true
systemctl --user daemon-reload 2>/dev/null || true
busctl --user call org.freedesktop.DBus /org/freedesktop/DBus \
    org.freedesktop.DBus ReloadConfig >/dev/null 2>&1 || true

echo "Isle Bhuvi is uninstalled. Its data and keyring credentials were retained."
