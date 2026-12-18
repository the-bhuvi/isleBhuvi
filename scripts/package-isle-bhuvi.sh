#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 zickrian
# Builds Isle Bhuvi as a separate GNOME extension ZIP and a user-installable tarball.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "$0")/.." && pwd)"
cd "$ROOT"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
ARCH="$(uname -m)"
UUID="isle-bhuvi@bhuvi.dev"
OUT="$ROOT/dist"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

command -v zip >/dev/null || {
    echo "zip is required to build the extension bundle." >&2
    exit 1
}
command -v glib-compile-schemas >/dev/null || {
    echo "glib-compile-schemas is required to validate the private settings schema." >&2
    exit 1
}

EXT="$WORK/$UUID"
mkdir -p "$OUT" "$EXT"
cp -a gnome-extension/. "$EXT/"

sed -i \
    -e 's|"uuid": "isle@zickrian.github.io"|"uuid": "isle-bhuvi@bhuvi.dev"|' \
    -e 's|"name": "Isle"|"name": "Isle Bhuvi"|' \
    -e 's|"description": ".*"|"description": "The customized Isle GNOME island with independent Google Calendar and Google Tasks integration."|' \
    -e 's|"settings-schema": "org.gnome.shell.extensions.isle"|"settings-schema": "dev.bhuvi.isle-bhuvi"|' \
    -e 's|"version-name": ".*"|"version-name": "'"$VERSION"'-bhuvi.1"|' \
    "$EXT/metadata.json"

mv "$EXT/schemas/org.gnome.shell.extensions.isle.gschema.xml" \
    "$EXT/schemas/dev.bhuvi.isle-bhuvi.gschema.xml"
sed -i \
    -e 's|id="org\.gnome\.shell\.extensions\.isle"|id="dev.bhuvi.isle-bhuvi"|' \
    -e 's|path="/org/gnome/shell/extensions/isle/"|path="/dev/bhuvi/isle-bhuvi/"|' \
    "$EXT/schemas/dev.bhuvi.isle-bhuvi.gschema.xml"

sed -i \
    -e "s|const BUS_NAME = 'io.github.zickrian.isle.Daemon';|const BUS_NAME = 'dev.bhuvi.IsleBhuvi.Daemon';|" \
    -e "s|const OBJECT_PATH = '/io/github/zickrian/isle/Daemon';|const OBJECT_PATH = '/dev/bhuvi/IsleBhuvi/Daemon';|" \
    "$EXT/src/daemon.js"
sed -i \
    -e "s|const DAEMON = 'io.github.zickrian.isle.Daemon';|const DAEMON = 'dev.bhuvi.IsleBhuvi.Daemon';|" \
    -e "s|const DAEMON_PATH = '/io/github/zickrian/isle/Daemon';|const DAEMON_PATH = '/dev/bhuvi/IsleBhuvi/Daemon';|" \
    -e "s|label: 'Isle'|label: 'Isle Bhuvi'|" \
    -e '/for (const row of updateRows(settings, window, this.metadata/,/about.add(row);/d' \
    "$EXT/prefs.js"
sed -i \
    -e "s|...VERTICAL, spacing: 3|...VERTICAL, style: 'spacing: 3px;'|" \
    -e "s|style_class: 'isle-reminders-header', spacing: 4|style_class: 'isle-reminders-header', style: 'spacing: 4px;'|" \
    -e "s|new St.BoxLayout({spacing: 4})|new St.BoxLayout({style: 'spacing: 4px;'})|g" \
    -e "s|...VERTICAL, spacing: 4, visible: false|...VERTICAL, style: 'spacing: 4px;', visible: false|" \
    "$EXT/src/pages/tasks.js"
sed -i \
    -e "s|const BUS_NAME = 'io.github.zickrian.isle.ShelfWindow';|const BUS_NAME = 'dev.bhuvi.IsleBhuvi.ShelfWindow';|" \
    -e "s|const OBJECT_PATH = '/io/github/zickrian/isle/ShelfWindow';|const OBJECT_PATH = '/dev/bhuvi/IsleBhuvi/ShelfWindow';|" \
    "$EXT/src/shelfHelper.js"
sed -i \
    -e 's|io.github.zickrian.isle.ShortcutRecorder|dev.bhuvi.IsleBhuvi.ShortcutRecorder|g' \
    -e 's|/io/github/zickrian/isle/ShortcutRecorder|/dev/bhuvi/IsleBhuvi/ShortcutRecorder|g' \
    "$EXT/src/shortcutRecorder.js"
sed -i \
    -e "s|io.github.zickrian.isle'|dev.bhuvi.IsleBhuvi'|" \
    "$EXT/src/call.js"

# Data and cache directories referenced by the extension itself must match the daemon's private isle-bhuvi root.
for file in "$EXT/src/downloads.js" "$EXT/src/pages/clips.js" "$EXT/src/thumbnails.js"; do
    sed -i "s|'isle', 'shelf'|'isle-bhuvi', 'shelf'|g" "$file"
done
sed -i "s|GLib.get_user_cache_dir(), 'isle'|GLib.get_user_cache_dir(), 'isle-bhuvi'|g" "$EXT/src/textSize.js"
sed -i "s|GLib.get_user_runtime_dir(), 'isle'|GLib.get_user_runtime_dir(), 'isle-bhuvi'|g" "$EXT/src/cava.js"
sed -i \
    -e "s|GLib.get_user_data_dir(), 'isle', 'codex'|GLib.get_user_data_dir(), 'isle-bhuvi', 'codex'|g" \
    -e "s|GLib.get_user_cache_dir(), 'isle', 'update.log'|GLib.get_user_cache_dir(), 'isle-bhuvi', 'update.log'|g" \
    -e "s|GLib.get_user_data_dir(), 'isle', 'updates.json'|GLib.get_user_data_dir(), 'isle-bhuvi', 'updates.json'|g" \
    "$EXT/prefs.js"
sed -i "s|'isle-setup-voice'|'isle-bhuvi-setup-voice'|g; s|isle-setup-voice|isle-bhuvi-setup-voice|g" \
    "$EXT/src/voice.js"
install -m644 "$ROOT/packaging/isle-bhuvi/gtype.js" "$EXT/src/gtype.js"

python3 "$ROOT/scripts/namespace-isle-bhuvi-gtypes.py" "$EXT"

glib-compile-schemas "$EXT/schemas"
ZIP="$OUT/$UUID.shell-extension.zip"
rm -f "$ZIP"
(cd "$EXT" && zip -qrX "$ZIP" .)
unzip -t "$ZIP" >/dev/null

cargo build --release --locked -p isle-daemon --features bhuvi --bin isled-bhuvi
cargo build --release --locked -p isle-shelf --features bhuvi --bin isle-shelf-bhuvi

PACKAGE="$WORK/isle-bhuvi-$VERSION-$ARCH-linux"
mkdir -p "$PACKAGE/bin" "$PACKAGE/data" "$PACKAGE/scripts"
install -m755 target/release/isled-bhuvi "$PACKAGE/bin/isled-bhuvi"
install -m755 target/release/isle-shelf-bhuvi "$PACKAGE/bin/isle-shelf-bhuvi"
install -m644 data/isled-bhuvi.service \
    data/dev.bhuvi.IsleBhuvi.Daemon.service \
    data/dev.bhuvi.IsleBhuvi.ShelfWindow.service "$PACKAGE/data/"
install -m644 data/fonts/InterVariable.ttf data/fonts/Inter-LICENSE.txt "$PACKAGE/data/"
install -m755 packaging/isle-bhuvi/install.sh packaging/isle-bhuvi/uninstall.sh \
    packaging/isle-bhuvi/setup-voice.sh "$PACKAGE/"
install -m644 packaging/isle-bhuvi/README.md "$PACKAGE/README.md"
install -m644 "$ZIP" "$PACKAGE/$(basename "$ZIP")"

VOICE=0
if command -v cmake >/dev/null && command -v c++ >/dev/null; then
    vulkan_ready=0
    if command -v glslc >/dev/null && pkg-config --exists vulkan; then
        vulkan_flags="$(pkg-config --cflags vulkan)"
        if [ -n "${VULKAN_SDK:-}" ] && [ -f "$VULKAN_SDK/include/vulkan/vulkan.h" ]; then
            vulkan_flags="-I$VULKAN_SDK/include $vulkan_flags"
        fi
        if printf '#include <vulkan/vulkan.h>\n' |
            c++ $vulkan_flags -x c++ -fsyntax-only - >/dev/null 2>&1; then
            vulkan_ready=1
        fi
    fi
    if [ "$vulkan_ready" = 1 ]; then
        cargo build --release --locked -p isle-whisper
    else
        echo "Vulkan development headers unavailable; building the Isle Bhuvi speech helper for CPU only."
        cargo build --release --locked -p isle-whisper --no-default-features
    fi
    install -m755 target/release/isle-whisper "$PACKAGE/bin/isle-bhuvi-whisper"
    VOICE=1
else
    if ! command -v cmake >/dev/null; then
        echo "cmake is missing; the package will not include speech recognition." >&2
    else
        echo "a C++ compiler is missing; the package will not include speech recognition." >&2
    fi
fi
if [ "$VOICE" = 1 ]; then
    touch "$PACKAGE/VOICE_HELPER_INCLUDED"
fi

ARCHIVE="$OUT/isle-bhuvi-$VERSION-$ARCH-linux.tar.gz"
tar -C "$WORK" -czf "$ARCHIVE" "$(basename "$PACKAGE")"
(cd "$OUT" && sha256sum "$(basename "$ARCHIVE")" > "$(basename "$ARCHIVE").sha256")

printf 'Extension ZIP: %s\nPackage archive: %s\n' "$ZIP" "$ARCHIVE"
