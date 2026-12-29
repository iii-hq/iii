#!/usr/bin/env bash
# Sign the payloads of the iii door with a key made for one proof job, with stock openssl only:
# the commands of "Signing with openssl" in sandbox-libkrun/crates/iii-door/DESIGN-NOTES.md of
# iii-hq/workers, which the release sign job runs. test_fxproof.py checks the output against the
# door's test vector.
#
#   message   "iii-door/v1" NUL role NUL arch NUL epoch (u32, big-endian) sha256(payload) (32 bytes)
#   signature Ed25519 over the message (deterministic: the same bytes on a rerun)
#   .iii-sig  "iii-sig v1\nrole <role>\narch <arch>\nepoch <decimal>\nkey <id>\nsig <base64>\n"
#   key id    the first 16 hex digits of sha256(the 32-byte public key)
#
# usage: sign.sh keygen <dir>
#          <dir>/key.pem: the private key (0600); <dir>/key.pub: 64 lowercase hex digits + LF.
#          Prints the key id.
#        sign.sh sign <key.pem> <role> <arch> <epoch> <payload> <out>
#          Writes <out> (0644), checks the signature with the public key, prints the key id.
# The door trusts the key through `iii-door install --trust-key <dir>/key.pub`.
set -euo pipefail

die() { echo "sign.sh: $*" >&2; exit 2; }

# The 32 raw bytes of the public key of a private key file.
raw_pub() { openssl pkey -in "$1" -pubout -outform DER | tail -c 32; }
key_id() { raw_pub "$1" | openssl dgst -sha256 -r | cut -c1-16; }

keygen() {
  local dir=$1
  [[ -d $dir ]] || die "no folder $dir"
  (umask 077 && openssl genpkey -algorithm ed25519 -out "$dir/key.pem" 2>/dev/null)
  raw_pub "$dir/key.pem" | od -An -v -tx1 | tr -d ' \n' >"$dir/key.pub"
  echo >>"$dir/key.pub"
  chmod 0644 "$dir/key.pub"
  [[ $(wc -c <"$dir/key.pub") -eq 65 ]] || die "public key is not 32 bytes"
  key_id "$dir/key.pem"
}

sign() {
  local key=$1 role=$2 arch=$3 epoch=$4 payload=$5 out=$6
  case $role in vmm | jail) ;; *) die "role $role: vmm or jail" ;; esac
  case $arch in x86_64 | aarch64) ;; *) die "arch $arch: x86_64 or aarch64" ;; esac
  [[ $epoch =~ ^(0|[1-9][0-9]{0,9})$ && $epoch -le 4294967295 ]] || die "epoch $epoch: a u32 in decimal"
  [[ -f $payload ]] || die "no payload $payload"
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  {
    printf 'iii-door/v1\000%s\000%s\000' "$role" "$arch"
    # shellcheck disable=SC2059 # the format is the four octal escapes of the epoch
    printf "$(printf '\\%03o' $((epoch >> 24 & 255)) $((epoch >> 16 & 255)) $((epoch >> 8 & 255)) $((epoch & 255)))"
    openssl dgst -sha256 -binary "$payload"
  } >"$work/message"
  openssl pkeyutl -sign -rawin -inkey "$key" -in "$work/message" -out "$work/sig"
  [[ $(wc -c <"$work/sig") -eq 64 ]] || die "signature is not 64 bytes"
  openssl pkey -in "$key" -pubout -out "$work/pub.pem"
  openssl pkeyutl -verify -rawin -pubin -inkey "$work/pub.pem" -in "$work/message" \
    -sigfile "$work/sig" >/dev/null || die "the signature does not verify"
  local id b64
  id=$(key_id "$key")
  b64=$(openssl base64 -A -in "$work/sig")
  [[ $id =~ ^[0-9a-f]{16}$ && $b64 =~ ^[A-Za-z0-9+/]{86}==$ ]] || die "bad key id or signature text"
  printf 'iii-sig v1\nrole %s\narch %s\nepoch %s\nkey %s\nsig %s\n' \
    "$role" "$arch" "$epoch" "$id" "$b64" >"$out"
  chmod 0644 "$out"
  echo "$id"
}

case ${1:-} in
  keygen) [[ $# -eq 2 ]] || die "usage: sign.sh keygen <dir>"; keygen "$2" ;;
  sign) [[ $# -eq 7 ]] || die "usage: sign.sh sign <key.pem> <role> <arch> <epoch> <payload> <out>"; sign "${@:2}" ;;
  *) die "usage: sign.sh keygen <dir> | sign <key.pem> <role> <arch> <epoch> <payload> <out>" ;;
esac
