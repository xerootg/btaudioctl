#!/usr/bin/env bash
# Build libaudiodev_uniffi.so for host (JVM tests) and Android ABIs, and
# generate UniFFI Kotlin bindings directly from the compiled library.
#
# Usage:
#   scripts/build-android-uniffi.sh <out_kotlin_dir> <out_jnilibs_dir> [out_host_lib_dir]
#
# Environment:
#   ANDROID_NDK_HOME / ANDROID_HOME  Android NDK location (auto-detected if unset)
#   ANDROID_ABIS                     Space-separated ABIs (default: "arm64-v8a armeabi-v7a x86_64")
#   ANDROID_API                      Min Android API level (default: 28)
#   SKIP_ANDROID                     Set to 1 to build host library + Kotlin bindings only
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_KT="${1:?usage: build-android-uniffi.sh <out_kotlin_dir> <out_jnilibs_dir> [out_host_lib_dir]}"
OUT_JNI="${2:?usage: build-android-uniffi.sh <out_kotlin_dir> <out_jnilibs_dir> [out_host_lib_dir]}"
OUT_HOST="${3:-}"
ANDROID_API="${ANDROID_API:-28}"
ANDROID_ABIS="${ANDROID_ABIS:-arm64-v8a armeabi-v7a x86_64}"

cd "$ROOT_DIR"

echo "==> Building host libaudiodev_uniffi.so (debug for UniFFI metadata + release for tests)"
cargo build -p audiodev-uniffi
cargo build --release -p audiodev-uniffi

DEBUG_HOST_LIB="$ROOT_DIR/target/debug/libaudiodev_uniffi.so"
HOST_LIB="$ROOT_DIR/target/release/libaudiodev_uniffi.so"
if [[ ! -f "$HOST_LIB" || ! -f "$DEBUG_HOST_LIB" ]]; then
  echo "error: expected host libraries at $DEBUG_HOST_LIB and $HOST_LIB" >&2
  exit 1
fi

if [[ -n "$OUT_HOST" ]]; then
  mkdir -p "$OUT_HOST"
  cp "$HOST_LIB" "$OUT_HOST/libaudiodev_uniffi.so"
fi

echo "==> Generating UniFFI Kotlin bindings -> $OUT_KT"
mkdir -p "$OUT_KT"
cargo run -p audiodev-uniffi --features bindgen-cli --bin uniffi-bindgen -- \
  generate --library "$DEBUG_HOST_LIB" --language kotlin \
  --config "$ROOT_DIR/crates/audiodev-uniffi/uniffi.toml" \
  --out-dir "$OUT_KT"

if [[ "${SKIP_ANDROID:-0}" == "1" ]]; then
  echo "==> SKIP_ANDROID=1: skipping Android NDK cross-compilation"
  exit 0
fi

find_ndk() {
  if [[ -n "${ANDROID_NDK_HOME:-}" && -d "$ANDROID_NDK_HOME" ]]; then
    echo "$ANDROID_NDK_HOME"
    return
  fi
  local sdk="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-/opt/android-sdk}}"
  if [[ -d "$sdk/ndk" ]]; then
    find "$sdk/ndk" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1
    return
  fi
}

NDK_DIR="$(find_ndk)"
if [[ -z "$NDK_DIR" || ! -d "$NDK_DIR" ]]; then
  echo "error: Android NDK not found (set ANDROID_NDK_HOME or ANDROID_HOME)" >&2
  exit 1
fi

TOOLCHAIN="$NDK_DIR/toolchains/llvm/prebuilt/linux-x86_64/bin"
if [[ ! -d "$TOOLCHAIN" ]]; then
  echo "error: NDK LLVM toolchain not found at $TOOLCHAIN" >&2
  exit 1
fi

build_abi() {
  local abi="$1" target="$2" cc_prefix="$3" target_env="$4"
  local linker="$TOOLCHAIN/${cc_prefix}${ANDROID_API}-clang"
  if [[ ! -x "$linker" ]]; then
    echo "error: NDK linker not found at $linker" >&2
    exit 1
  fi
  echo "==> Building $abi ($target)"
  env \
    "CARGO_TARGET_${target_env}_LINKER=$linker" \
    "CC_${target//-/_}=$linker" \
    "AR_${target//-/_}=$TOOLCHAIN/llvm-ar" \
    cargo build --release -p audiodev-uniffi --target "$target"
  mkdir -p "$OUT_JNI/$abi"
  cp "$ROOT_DIR/target/$target/release/libaudiodev_uniffi.so" "$OUT_JNI/$abi/libaudiodev_uniffi.so"
}

read -ra ABI_LIST <<< "$ANDROID_ABIS"
for abi in "${ABI_LIST[@]}"; do
  case "$abi" in
    arm64-v8a)   build_abi "$abi" aarch64-linux-android     aarch64-linux-android     AARCH64_LINUX_ANDROID ;;
    armeabi-v7a) build_abi "$abi" armv7-linux-androideabi   armv7a-linux-androideabi  ARMV7_LINUX_ANDROIDEABI ;;
    x86_64)      build_abi "$abi" x86_64-linux-android      x86_64-linux-android      X86_64_LINUX_ANDROID ;;
    *) echo "error: unsupported ABI '$abi'" >&2; exit 1 ;;
  esac
done

echo "==> Done."
