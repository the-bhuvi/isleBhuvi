#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Downloads only Isle Bhuvi's speech models; it never removes shared or original Isle data.
set -euo pipefail

DATA="${XDG_DATA_HOME:-$HOME/.local/share}/isle-bhuvi"
MODELS="$DATA/isle/models"
UUID="isle-bhuvi@bhuvi.dev"
SCHEMA="dev.bhuvi.isle-bhuvi"
SCHEMAS="${XDG_DATA_HOME:-$HOME/.local/share}/gnome-shell/extensions/$UUID/schemas"
WHISPER_URL="https://huggingface.co/ggerganov/whisper.cpp/resolve/main"
VAD_URL="https://huggingface.co/ggml-org/whisper-vad/resolve/main"

fail() { printf 'isle-bhuvi-setup-voice: %s\n' "$*" >&2; exit 1; }
[ -x "$HOME/.local/bin/isle-bhuvi-whisper" ] ||
    fail "the Isle Bhuvi speech helper is not installed; build the package with CMake and a C++ compiler."
command -v curl >/dev/null || fail "install curl first."
command -v sha256sum >/dev/null || fail "install coreutils first."

MODEL="${1:-}"
case "$MODEL" in
    tiny) FILE=ggml-tiny-q8_0.bin; SHA=c2085835d3f50733e2ff6e4b41ae8a2b8d8110461e18821b09a15c40c42d1cca ;;
    base) FILE=ggml-base-q8_0.bin; SHA=c577b9a86e7e048a0b7eada054f4dd79a56bbfa911fbdacf900ac5b567cbb7d9 ;;
    small|"") MODEL=small; FILE=ggml-small-q8_0.bin; SHA=49c8fb02b65e6049d5fa6c04f81f53b867b5ec9540406812c643f177317f779f ;;
    medium) FILE=ggml-medium-q8_0.bin; SHA=42a1ffcbe4167d224232443396968db4d02d4e8e87e213d3ee2e03095dea6502 ;;
    *) fail "choose tiny, base, small, or medium." ;;
esac
VAD_FILE=ggml-silero-v5.1.2.bin
VAD_SHA=29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf

download() {
    local url="$1" name="$2" sha="$3"
    local part="$MODELS/$name.part"
    [ -f "$MODELS/$name" ] && [ "$(sha256sum "$MODELS/$name" | cut -d' ' -f1)" = "$sha" ] && return
    curl -fL --retry 3 -C - -o "$part" "$url" ||
        curl -fL --retry 3 -o "$part" "$url" || fail "could not download $name."
    [ "$(sha256sum "$part" | cut -d' ' -f1)" = "$sha" ] || {
        rm -f "$part"
        fail "$name failed its SHA-256 check."
    }
    mv -f "$part" "$MODELS/$name"
}

mkdir -p "$MODELS"
download "$WHISPER_URL/$FILE" "$FILE" "$SHA"
download "$VAD_URL/$VAD_FILE" "$VAD_FILE" "$VAD_SHA"
gsettings --schemadir "$SCHEMAS" set "$SCHEMA" voice-speech-model "$MODEL"
echo "Downloaded Isle Bhuvi's '$MODEL' speech model to $MODELS."
