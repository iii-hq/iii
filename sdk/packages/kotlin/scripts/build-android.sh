#!/usr/bin/env bash
# Builds the Rust core (sdk/packages/rust/ffi) for Android with cargo-ndk into
# iii/generated/uniffi/jniLibs, builds it for this machine (for the JVM
# tests), and generates the Kotlin bindings into iii/generated/uniffi/kotlin.
# Needs the Android NDK (ANDROID_NDK_HOME, or the newest under the SDK),
# `cargo install cargo-ndk`, and the Rust targets of the ABIs:
#   rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
#
#   scripts/build-android.sh                                  # release, every ABI
#   PROFILE=debug ANDROID_ABIS=arm64-v8a scripts/build-android.sh   # quick local loop
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
repo="$(cd "$here/../../.." && pwd)"
profile="${PROFILE:-release}"
abis="${ANDROID_ABIS:-arm64-v8a armeabi-v7a x86_64}"
target_dir="${CARGO_TARGET_DIR:-$repo/target}"
out="$here/iii/generated/uniffi"
release=()
[[ "$profile" == "release" ]] && release=(--release)

if [[ -z "${ANDROID_NDK_HOME:-}" ]]; then
  sdk="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
  if [[ -z "$sdk" ]]; then
    case "$(uname -s)" in
      Darwin) sdk="$HOME/Library/Android/sdk" ;;
      *) sdk="$HOME/Android/Sdk" ;;
    esac
  fi
  ANDROID_NDK_HOME="$(ls -d "$sdk"/ndk/* 2>/dev/null | sort -V | tail -1 || true)"
  if [[ -z "$ANDROID_NDK_HOME" ]]; then
    echo "no Android NDK: set ANDROID_NDK_HOME, or install one under $sdk/ndk" >&2
    exit 1
  fi
  export ANDROID_NDK_HOME
fi

# cargo-ndk (4.1 and later) links the 64-bit ABIs for 16 KB pages, which Google
# Play requires of apps targeting Android 15.

cd "$repo"
ndk_targets=()
for abi in $abis; do ndk_targets+=(-t "$abi"); done
rm -rf "$out/jniLibs"
cargo ndk "${ndk_targets[@]}" --platform 26 -o "$out/jniLibs" \
  build -p iii-sdk-ffi --lib ${release[@]+"${release[@]}"}

# The host library: the bindings are read from its metadata, and the JVM
# tests load it.
# Its symbol table stays: the bindings are read from it.
CARGO_PROFILE_RELEASE_STRIP=debuginfo cargo build -p iii-sdk-ffi --lib ${release[@]+"${release[@]}"}
case "$(uname -s)" in
  Darwin) host_lib="$target_dir/$profile/libiii_ffi.dylib" ;;
  *) host_lib="$target_dir/$profile/libiii_ffi.so" ;;
esac
rm -rf "$out/kotlin"
cargo run -q -p iii-sdk-ffi --features bindgen --bin uniffi-bindgen -- \
  generate --library "$host_lib" --language kotlin --out-dir "$out/kotlin" --no-format

echo "built $out ($profile: $abis); JVM tests: ./gradlew :iii:testDebugUnitTest -Piii.hostLibDir=\"$(dirname "$host_lib")\""
