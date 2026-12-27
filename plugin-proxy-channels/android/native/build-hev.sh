#!/usr/bin/env bash
# Reproducible build of libhev-socks5-tunnel.so with the per-flow UID-DROP patch.
#
# Upstream : https://github.com/heiher/hev-socks5-tunnel
# Commit   : c6e985795197a32c0371b266963b94b278811fd5
# Patch    : plugin-proxy-channels/android/native/hev-uid-drop.patch
#
# Usage:
#   bash plugin-proxy-channels/android/native/build-hev.sh [HEV_SRC_DIR]
#
# HEV_SRC_DIR defaults to <repo>/temp/native-build/hev-socks5-tunnel (temp/ is
# git-ignored). If the directory is missing the script clones upstream and
# checks out the pinned commit.
#
# Env:
#   ANDROID_NDK_HOME  NDK root (default: D:/Programs/android/ndk/28.2.13676358)
#   ABI               target ABI (default: arm64-v8a)
set -euo pipefail

HEV_URL="https://github.com/heiher/hev-socks5-tunnel.git"
HEV_COMMIT="c6e985795197a32c0371b266963b94b278811fd5"
ABI="${ABI:-arm64-v8a}"
NDK="${ANDROID_NDK_HOME:-D:/Programs/android/ndk/28.2.13676358}"

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HERE/../../.." && pwd)"
PATCH="$HERE/hev-uid-drop.patch"
SRC="${1:-$REPO_ROOT/temp/native-build/hev-socks5-tunnel}"
OUT_DIR="$REPO_ROOT/plugin-proxy-channels/android/src/main/jniLibs/$ABI"

if [ ! -d "$SRC/.git" ]; then
  echo "[hev] cloning $HEV_URL -> $SRC"
  mkdir -p "$(dirname "$SRC")"
  git clone "$HEV_URL" "$SRC"
  git -C "$SRC" checkout "$HEV_COMMIT"
fi

HEAD="$(git -C "$SRC" rev-parse HEAD)"
if [ "$HEAD" != "$HEV_COMMIT" ]; then
  echo "[hev] ERROR: $SRC is at $HEAD, expected $HEV_COMMIT" >&2
  exit 1
fi

if git -C "$SRC" apply --reverse --check "$PATCH" 2>/dev/null; then
  echo "[hev] patch already applied"
else
  echo "[hev] applying $(basename "$PATCH")"
  git -C "$SRC" apply "$PATCH"
fi

JOBS="$(nproc 2>/dev/null || echo 4)"
MAKE="$NDK/prebuilt/windows-x86_64/bin/make.exe"
if [ -x "$MAKE" ]; then
  # ndk-build.cmd is a cmd wrapper; call the NDK make directly so the script
  # works from bash on Windows without WSL.
  NDK_ROOT="$NDK" NDK_PROJECT_PATH="$SRC" \
    "$MAKE" -O -C "$SRC" \
    -f "$NDK/build/core/build-local.mk" \
    SHELL=cmd APP_ABI="$ABI" APP_BUILD_SCRIPT=Android.mk \
    NDK_APPLICATION_MK=Application.mk -j"$JOBS"
else
  NDK_ROOT="$NDK" NDK_PROJECT_PATH="$SRC" \
    "$NDK/ndk-build" APP_ABI="$ABI" APP_BUILD_SCRIPT=Android.mk \
    NDK_APPLICATION_MK=Application.mk -j"$JOBS"
fi

SO="$SRC/libs/$ABI/libhev-socks5-tunnel.so"
mkdir -p "$OUT_DIR"
cp -f "$SO" "$OUT_DIR/libhev-socks5-tunnel.so"
echo "[hev] installed $OUT_DIR/libhev-socks5-tunnel.so"
ls -l "$OUT_DIR/libhev-socks5-tunnel.so"
sha256sum "$OUT_DIR/libhev-socks5-tunnel.so"
