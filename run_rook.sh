#!/usr/bin/env bash
# Launch Rook on Linux with correct library paths
set -euo pipefail

ROOK_DIR="$(cd "$(dirname "$0")" && pwd)"
LOCAL="$HOME/.local"
# Prefer release build, fall back to debug
if [ -f "$ROOK_DIR/target/x86_64-unknown-linux-gnu/release/rook-ui" ]; then
    BINARY="$ROOK_DIR/target/x86_64-unknown-linux-gnu/release/rook-ui"
else
    BINARY="$ROOK_DIR/target/x86_64-unknown-linux-gnu/debug/rook-ui"
fi

# ── MLT runtime environment ────────────────────────────────────────
export LD_LIBRARY_PATH="$LOCAL/lib:${LD_LIBRARY_PATH:-}"
export MLT_REPOSITORY="$LOCAL/lib/mlt-7"
export MLT_PRESETS_PATH="$LOCAL/share/mlt-7/presets"
export MLT_PROFILES_PATH="$LOCAL/share/mlt-7/profiles"

# ── GStreamer (system-installed, just ensure plugins are found) ────
export GST_PLUGIN_SYSTEM_PATH="${GST_PLUGIN_SYSTEM_PATH:-/usr/lib/gstreamer-1.0}"

# ── Generator paths (Python CLI subprocesses) ──────────────────────
export MOSSLANDING_DIR="${MOSSLANDING_DIR:-$HOME/Projects/Mosslanding}"
export WANVIDEO_DIR="${WANVIDEO_DIR:-$HOME/Projects/WanVideo}"
export MUSICGEN_DIR="${MUSICGEN_DIR:-$HOME/Projects/MusicGen}"

# ── Logging ────────────────────────────────────────────────────────
export RUST_LOG="${RUST_LOG:-info}"

if [ ! -f "$BINARY" ]; then
    echo "Error: Rook binary not found at $BINARY"
    echo "Build it first with: cargo build"
    exit 1
fi

exec "$BINARY" "$@" 2>"$ROOK_DIR/rook_stderr.log"
