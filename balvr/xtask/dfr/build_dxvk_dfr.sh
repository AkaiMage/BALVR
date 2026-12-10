#!/usr/bin/env bash
# Builds the BALVR Linux DFR patched DXVK DLLs (d3d11.dll + dxgi.dll) with AMD RADV
# dynamic-rendering VRS pipeline flags, optimal layout transitions, mapped host staging
# buffers, lean 1024x512 VRS tile allocation, and 32px gaze deadband.
#
# Dependencies (Ubuntu/Debian): git mingw-w64 (posix threads) meson ninja-build glslang-tools
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
DXVK_COMMIT="0cfe0898289fb11e3d8d0e1c62cd344b825b7d57"
WORK_DIR="${DXVK_WORK_DIR:-$REPO_ROOT/deps/linux/dfr-dxvk-src}"
BUILD_DIR="$WORK_DIR/build-win64"
OUT_DIR="$REPO_ROOT/deps/linux/dfr-dxvk"
JOBS="${DXVK_BUILD_JOBS:-$(nproc)}"

mkdir -p "$(dirname "$WORK_DIR")" "$OUT_DIR"

if [ ! -d "$WORK_DIR/.git" ]; then
    git clone --filter=blob:none https://github.com/doitsujin/dxvk.git "$WORK_DIR"
fi

git -C "$WORK_DIR" checkout --force "$DXVK_COMMIT"
git -C "$WORK_DIR" clean -fd
git -C "$WORK_DIR" submodule update --init --recursive --depth 1
git -C "$WORK_DIR" apply "$SCRIPT_DIR/dxvk-gaze-vrs-radv.patch"

meson setup \
    --cross-file "$WORK_DIR/build-win64.txt" \
    --buildtype release \
    --strip \
    -Denable_d3d8=false \
    -Denable_d3d9=false \
    -Denable_d3d10=false \
    -Denable_d3d11=true \
    -Denable_dxgi=true \
    "$BUILD_DIR" "$WORK_DIR"

ninja -C "$BUILD_DIR" -j "$JOBS" src/d3d11/d3d11.dll src/dxgi/dxgi.dll

cp "$BUILD_DIR/src/d3d11/d3d11.dll" "$OUT_DIR/d3d11.dll"
cp "$BUILD_DIR/src/dxgi/dxgi.dll" "$OUT_DIR/dxgi.dll"
echo "Built BALVR Linux DFR DXVK DLLs in $OUT_DIR"
