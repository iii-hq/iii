#!/usr/bin/env bash
# Build what the proof runs, from two source trees at the commits under test.
#
# usage: build.sh <iii-src> <workers-src> <out-dir>
#   <iii-src>      iii checkout (engine + Compose, Python SDK)
#   <workers-src>  iii-hq/workers checkout (sandbox-libkrun, iii-jail)
#   <out-dir>      gets bin/iii, adapter/sandbox-libkrun, adapter/iii-jail.built,
#                  adapter/iii-door.built, wheels/*.whl, fxproof/fxthread, build.json (with
#                  door_epoch, the EPOCH of iii-door that the proof signs the payloads of the door
#                  with, as the release does)
#
# The adapter is built as the release builds it (.deploy/workers.yaml of workers: features
# embed-init and embed-libkrunfw, scripts/build-init.sh first, the toolchain of
# rust-toolchain.toml, III_RELEASE_BUILD=1 as deployment_train.py sets it: no dev self-sign, so
# the adapter needs its signature files as a release does). FXPROOF_PROFILE: `fast` (default: release without LTO, to fit the job
# time), `release` (the release profile as is) or `debug`. Run on a disposable runner only.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
iii_src=$(cd "$1" && pwd)
workers_src=$(cd "$2" && pwd)
out=$3
profile=${FXPROOF_PROFILE:-fast}

case "$(uname -m)" in
  x86_64 | aarch64) arch=$(uname -m) ;;
  *) echo "build.sh: unsupported arch $(uname -m)" >&2; exit 2 ;;
esac
features=embed-init,embed-libkrunfw
case $profile in
  fast)
    export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
    cargo_profile=(--release) dir=release ;;
  release) cargo_profile=(--release) dir=release ;;
  debug) cargo_profile=() dir=debug ;;
  *) echo "build.sh: FXPROOF_PROFILE=$profile" >&2; exit 2 ;;
esac

mkdir -p "$out"/{bin,adapter,wheels,fxproof}
out=$(cd "$out" && pwd)

echo "::group::toolchains"
rustup toolchain install stable --profile minimal
# The workers pin their toolchain in rust-toolchain.toml; rustup reads it in that tree.
(cd "$workers_src" && rustup toolchain install)
workers_toolchain=$(cd "$workers_src/sandbox-libkrun" && rustc --version)
echo "::endgroup::"

echo "::group::engine (iii)"
# The observability UI assets are committed; SKIP_UI_BUILD uses them without pnpm.
(cd "$iii_src" && SKIP_UI_BUILD=1 cargo +stable build --locked -p iii --bin iii "${cargo_profile[@]}")
install -m 0755 "$iii_src/target/$dir/iii" "$out/bin/iii"
iii_toolchain=$(rustc +stable --version)
echo "::endgroup::"

echo "::group::adapter (sandbox-libkrun, iii-jail, iii-door)"
(
  cd "$workers_src/sandbox-libkrun"
  export III_RELEASE_BUILD=1
  BUILD_TARGET="$arch-unknown-linux-gnu" bash scripts/build-init.sh
  cargo build --locked --features "$features" --bin sandbox-libkrun "${cargo_profile[@]}"
)
target=${CARGO_TARGET_DIR:-$workers_src/sandbox-libkrun/target}
install -m 0755 "$target/$dir/sandbox-libkrun" "$out/adapter/sandbox-libkrun"
# The adapter writes iii-jail beside itself at run time and runs its embedded copy through the
# door: this copy is the payload that the proof signs (role jail), and the build record.
install -m 0644 "$target/$arch-unknown-linux-musl/release/iii-jail" "$out/adapter/iii-jail.built"
# The door that the adapter embeds and writes beside itself (the root step installs it): a record.
door="$target/$arch-unknown-linux-musl/release/iii-door"
[[ ! -f $door ]] || install -m 0644 "$door" "$out/adapter/iii-door.built"
echo "::endgroup::"

echo "::group::fxthread (static musl, one thread)"
# The workers toolchain already has the musl target and links it with rust-lld, as iii-jail.
(cd "$workers_src/sandbox-libkrun" && rustc --edition 2021 -C opt-level=2 -C strip=symbols -C linker=rust-lld \
  --target "$arch-unknown-linux-musl" -o "$out/fxproof/fxthread" "$here/fxthread.rs")
chmod 0755 "$out/fxproof/fxthread"
echo "::endgroup::"

echo "::group::Python SDK wheels"
# iii-sdk pins iii-helpers at its own version: both come from this tree.
python3 -m pip wheel --no-deps --wheel-dir "$out/wheels" \
  "$iii_src/sdk/packages/python/helpers" "$iii_src/sdk/packages/python/iii"
echo "::endgroup::"

python3 -I - "$out" "$iii_src" "$workers_src" "$profile" "$features" "$iii_toolchain" "$workers_toolchain" <<'PY'
import hashlib, json, os, re, subprocess, sys
out, iii_src, workers_src, profile, features, iii_tc, workers_tc = sys.argv[1:]
def door_epoch():
    # The release signs at the EPOCH of the source commit; null when the commit has no door.
    try:
        with open(os.path.join(workers_src, "sandbox-libkrun", "crates", "iii-door", "EPOCH")) as handle:
            text = handle.read().strip()
    except FileNotFoundError:
        return None
    if not re.fullmatch(r"0|[1-9][0-9]{0,9}", text) or int(text) > 0xFFFFFFFF:
        sys.exit(f"build.sh: iii-door EPOCH is not a u32: {text!r}")
    return int(text)
def sha(path):
    with open(path, "rb") as handle:
        return hashlib.sha256(handle.read()).hexdigest()
def head(src):
    return subprocess.run(["git", "-C", src, "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
files = {}
for root, _, names in os.walk(out):
    for name in sorted(names):
        path = os.path.join(root, name)
        if name != "build.json":
            files[os.path.relpath(path, out)] = sha(path)
record = {"iii": head(iii_src), "workers": head(workers_src), "profile": profile, "door_epoch": door_epoch(),
          "toolchains": {"iii": iii_tc, "workers": workers_tc}, "adapter_features": features,
          "arch": os.uname().machine, "sha256": files}
with open(os.path.join(out, "build.json"), "w") as handle:
    json.dump(record, handle, indent=2, sort_keys=True)
print(json.dumps(record, indent=2, sort_keys=True))
PY
