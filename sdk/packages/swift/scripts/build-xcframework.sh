#!/usr/bin/env bash
# Builds the Rust core (sdk/packages/rust/ffi) for macOS and iOS, packs it as
# IIIFFI.xcframework next to Package.swift, and generates the Swift bindings
# into Sources/III/Generated. Run it before `swift build` or `swift test`.
#
#   scripts/build-xcframework.sh            # release, every platform
#   PROFILE=debug PLATFORMS=macos MACOS_ARCHS=aarch64 scripts/build-xcframework.sh   # quick local loop
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
repo="$(cd "$here/../../.." && pwd)"
profile="${PROFILE:-release}"
platforms="${PLATFORMS:-macos ios}"
macos_archs="${MACOS_ARCHS:-aarch64 x86_64}"
target_dir="${CARGO_TARGET_DIR:-$repo/target}"
cargo_profile_flag=()
[[ "$profile" == "release" ]] && cargo_profile_flag=(--release)

build() {
  cargo build -p iii-sdk-ffi --lib ${cargo_profile_flag[@]+"${cargo_profile_flag[@]}"} --target "$1"
}

lib_for() { echo "$target_dir/$1/$profile/libiii_ffi.a"; }

cd "$repo"
# The C code in the core (ring) targets the same OS versions as Package.swift.
export MACOSX_DEPLOYMENT_TARGET=14.0 IPHONEOS_DEPLOYMENT_TARGET=17.0
# Keep the symbol table in release builds: the bindings are read from it.
export CARGO_PROFILE_RELEASE_STRIP=debuginfo
args=()
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

for platform in $platforms; do
  case "$platform" in
    macos)
      slices=()
      for arch in $macos_archs; do
        build "$arch-apple-darwin"
        slices+=("$(lib_for "$arch-apple-darwin")")
      done
      mkdir -p "$work/macos"
      lipo -create "${slices[@]}" -output "$work/macos/libiii_ffi.a"
      args+=(-library "$work/macos/libiii_ffi.a" -headers "$work/headers")
      ;;
    ios)
      build aarch64-apple-ios
      build aarch64-apple-ios-sim
      build x86_64-apple-ios
      mkdir -p "$work/ios-simulator"
      lipo -create "$(lib_for aarch64-apple-ios-sim)" "$(lib_for x86_64-apple-ios)" \
        -output "$work/ios-simulator/libiii_ffi.a"
      args+=(-library "$(lib_for aarch64-apple-ios)" -headers "$work/headers")
      args+=(-library "$work/ios-simulator/libiii_ffi.a" -headers "$work/headers")
      ;;
    *) echo "unknown platform: $platform (macos, ios)" >&2; exit 2 ;;
  esac
done

# The bindings come from the library's own metadata, so they always match it.
# Built every time (a no-op when it is up to date), so a run for one platform
# never generates them from an older library.
host="$(rustc -vV | sed -n 's/^host: //p')"
build "$host"
host_lib="$target_dir/$host/$profile/libiii_ffi.a"
generated="$work/generated"
cargo run -q -p iii-sdk-ffi --features bindgen --bin uniffi-bindgen -- \
  generate --library "$host_lib" --language swift --out-dir "$generated"

# In a folder of its own, so an app with another xcframework built this way
# does not get two include/module.modulemap files. A static library's module
# map has to be named module.modulemap.
mkdir -p "$work/headers/iii_ffiFFI"
cp "$generated/iii_ffiFFI.h" "$work/headers/iii_ffiFFI/"
cp "$generated/iii_ffiFFI.modulemap" "$work/headers/iii_ffiFFI/module.modulemap"

rm -rf "$here/IIIFFI.xcframework"
xcodebuild -create-xcframework "${args[@]}" -output "$here/IIIFFI.xcframework" >/dev/null

mkdir -p "$here/Sources/III/Generated"
cp "$generated/III.swift" "$here/Sources/III/Generated/III.swift"
echo "built $here/IIIFFI.xcframework ($profile: $platforms)"
