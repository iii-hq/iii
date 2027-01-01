#!/bin/bash
# What `iiic` needs to make programs on a machine that has no C compiler, in one folder:
#   toolchain.sh <zig folder> <tcc source folder> <out>
# zig gives clang, lld and the headers; the C libraries here are only the names in them, as of glibc 2.28, so a
# worker runs on every Linux since 2018. tcc makes the development builds.
set -euo pipefail
zig=$(realpath "$1") tcc=$(realpath "$2") out=$(realpath -m "$3")
host=$(uname -s)-$(uname -m)
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
export ZIG_GLOBAL_CACHE_DIR=$work/cache ZIG_LOCAL_CACHE_DIR=$work/local
mkdir -p "$out/zig/lib/libc/include"
cp "$zig/zig" "$out/zig/"; chmod +x "$out/zig/zig"
cp "$zig"/LICENSE* "$out/zig/"
cp -r "$zig/lib/include" "$out/zig/lib/"
for d in any-linux-any generic-glibc x86-linux-any x86-linux-gnu aarch64-linux-any aarch64-linux-gnu any-darwin-any; do
  cp -r "$zig/lib/libc/include/$d" "$out/zig/lib/libc/include/"
done
cp -r "$zig/lib/libc/darwin" "$out/zig/lib/libc/"
mkdir -p "$out/zig/lib/std"; touch "$out/zig/lib/std/std.zig" # it looks for its folder by this file, and links without it
echo 'int main(void){return 0;}' > "$work/a.c"
for t in x64:x86_64 arm64:aarch64; do
  to=$out/linux-${t%%:*}; mkdir -p "$to"
  ZIG_VERBOSE_LINK=1 "$zig/zig" cc -target "${t##*:}-linux-gnu.2.28" -fPIE -pie "$work/a.c" -o "$work/a" 2> "$work/said"
  line=$(grep -- '--entry _start' "$work/said")
  for f in $(tr ' ' '\n' <<< "$line" | grep -E '(crt1\.o|lib(m|c|ld|dl|pthread)\.so\.[0-9]|libc_nonshared\.a|libcompiler_rt\.a)$'); do cp "$f" "$to/"; done
  "$zig/zig" objcopy --strip-debug "$to/libcompiler_rt.a" "$to/rt.a" 2>/dev/null && mv "$to/rt.a" "$to/libcompiler_rt.a" || rm -f "$to/rt.a"
done
if [ "$(uname -s)" = Linux ]; then
  cp -r "$tcc" "$work/tcc"; python3 "$(dirname "$(realpath "$0")")/tcc-arm64.py" "$work/tcc"; cd "$work/tcc"
  ./configure --cc="$zig/zig cc -target $(uname -m)-linux-musl -O2" --extra-cflags=-w --config-musl=no > /dev/null 2>&1 || ./configure --extra-cflags="-O2 -w" > /dev/null
  make -s tcc libtcc1.a > "$work/made" 2>&1 || { tail -20 "$work/made"; exit 1; }
  mkdir -p "$out/tcc"; cp tcc libtcc1.a COPYING "$out/tcc/"; cp -r include "$out/tcc/"
fi
echo "$host: $(du -sh "$out" | cut -f1)"
