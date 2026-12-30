#!/usr/bin/env sh
set -eu

REPO="${REPO:-iii-hq/iii}"
BIN_NAME="${BIN_NAME:-iii}"

telemetry_emitter=""
install_event_prefix=""
from_version=""
release_version=""

# curl wrapper that retries transient network failures (504/502/503/timeouts).
# Uses only flags available since curl 7.12.3 (2005); avoids --retry-all-errors
# (7.71) so the script stays portable to old curl. HTTP 5xx is treated as a
# transient error by --retry across all curl versions.
curl_retry() {
  curl --retry 5 --retry-delay 2 --retry-max-time 120 --connect-timeout 10 "$@"
}

# ---------------------------------------------------------------------------
# Output helpers
# ---------------------------------------------------------------------------

info() {
  printf '%s\n' "$*"
}

warn() {
  printf 'warning: %s\n' "$*" >&2
}

json_str() {
  printf '%s' "$1" | jq -Rs '.'
}

pkg_manager_hint() {
  _pkg="$1"
  if command -v brew >/dev/null 2>&1; then
    printf 'brew install %s' "$_pkg"
  elif command -v apt-get >/dev/null 2>&1; then
    printf 'apt-get install -y %s' "$_pkg"
  elif command -v dnf >/dev/null 2>&1; then
    printf 'dnf install -y %s' "$_pkg"
  elif command -v yum >/dev/null 2>&1; then
    printf 'yum install -y %s' "$_pkg"
  elif command -v apk >/dev/null 2>&1; then
    printf 'apk add %s' "$_pkg"
  elif command -v pacman >/dev/null 2>&1; then
    printf 'pacman -S --noconfirm %s' "$_pkg"
  else
    printf 'install %s via your package manager' "$_pkg"
  fi
}

err() {
  _stage="$1"; shift
  printf 'error: %s\n' "$*" >&2
  if [ -n "${install_event_prefix:-}" ]; then
    if [ "$install_event_prefix" = "upgrade" ]; then
      payload=$(printf '{"from_version":%s,"to_version":%s,"install_method":"sh","target_binary":%s,"error_stage":%s,"error_message":%s}' \
        "$(json_str "${from_version:-}")" "$(json_str "$release_version")" "$(json_str "$BIN_NAME")" "$(json_str "$_stage")" "$(json_str "$*")")
      iii_emit_event "upgrade_failed" "$payload"
    else
      payload=$(printf '{"install_method":"sh","target_binary":%s,"error_stage":%s,"error_message":%s}' \
        "$(json_str "$BIN_NAME")" "$(json_str "$_stage")" "$(json_str "$*")")
      iii_emit_event "install_failed" "$payload"
    fi
  fi
  exit 1
}

# ---------------------------------------------------------------------------
# Install helpers
# ---------------------------------------------------------------------------

# Install a binary file to a destination with mode 755.
install_bin() {
  _src="$1"; _dst="$2"
  if command -v install >/dev/null 2>&1; then
    install -m 755 "$_src" "$_dst"
  else
    cp "$_src" "$_dst" && chmod 755 "$_dst"
  fi
}

# Detect currently installed version of a binary (empty if not installed).
iii_detect_from_version() {
  _bin="$1"
  if [ -x "$_bin" ]; then
    "$_bin" --version 2>/dev/null | awk '{print $NF}' || echo ""
  elif command -v "$_bin" >/dev/null 2>&1; then
    "$_bin" --version 2>/dev/null | awk '{print $NF}' || echo ""
  else
    echo ""
  fi
}

# Is a working iii already on this machine, in bin_dir ($1) or anywhere on
# PATH? Working means `iii --version` succeeds.
iii_already_installed() {
  "$1/$BIN_NAME" --version >/dev/null 2>&1 || "$BIN_NAME" --version >/dev/null 2>&1 || return 1
}

# ---------------------------------------------------------------------------
# Telemetry
# ---------------------------------------------------------------------------

iii_emit_event() {
  _event_type="$1"
  _event_props="$2"
  if [ -z "${telemetry_emitter:-}" ] || [ ! -x "$telemetry_emitter" ]; then
    return 0
  fi
  "$telemetry_emitter" \
    --install-only-generate-ids \
    --install-event-type "$_event_type" \
    --install-event-properties "$_event_props" \
    >/dev/null 2>&1 || true
}

# The success path's events go out while the install carries on: the binary
# sends each on its own and gives up after 3 s, and nothing here waits for the
# network. The telemetry IDs exist before the first one (see below), so these
# sends only read them and race nothing. A non-interactive shell runs them
# with SIGINT ignored, so a Ctrl+C at the next prompt does not cut them short.
iii_emit_event_in_background() {
  iii_emit_event "$1" "$2" &
}

# ---------------------------------------------------------------------------
# GitHub API
# ---------------------------------------------------------------------------

github_api() {
  if [ -n "${GITHUB_TOKEN:-}" ]; then
    curl_retry -fsSL \
      -H "Accept:application/vnd.github+json" \
      -H "X-GitHub-Api-Version:2022-11-28" \
      -H "Authorization:Bearer $GITHUB_TOKEN" \
      "$1"
  else
    curl_retry -fsSL \
      -H "Accept:application/vnd.github+json" \
      -H "X-GitHub-Api-Version:2022-11-28" \
      "$1"
  fi
}

# Return 0 if the given URL responds with a GitHub rate-limit status.
github_rate_limited() {
  if [ -n "${GITHUB_TOKEN:-}" ]; then
    _code=$(curl -s -o /dev/null -w '%{http_code}' \
      -H "Accept:application/vnd.github+json" \
      -H "Authorization:Bearer $GITHUB_TOKEN" \
      "$1" 2>/dev/null || echo "")
  else
    _code=$(curl -s -o /dev/null -w '%{http_code}' \
      -H "Accept:application/vnd.github+json" \
      "$1" 2>/dev/null || echo "")
  fi
  case "$_code" in
    403|429) return 0 ;;
    *) return 1 ;;
  esac
}

# Emit a clear rate-limit error if that's what's happening; otherwise fall through.
check_rate_limit_or_continue() {
  _url="$1"
  if github_rate_limited "$_url"; then
    err "download" "GitHub API rate limit hit (unauthenticated: 60/hr). Retry later, or set \$GITHUB_TOKEN and pipe with: curl -H \"Authorization: Bearer \$GITHUB_TOKEN\" ..."
  fi
}

# Removes the download directory. Defined out here, not beside the `mktemp`
# that fills `tmpdir`, because the harness setup calls it before its `exec`,
# and with --skip-bin-download there is no download directory for it to name:
# an unset `tmpdir` is a run with nothing to clean, not an error.
cleanup() { rm -rf "${tmpdir:-}"; }

# 0.25 and older run VM workers and the sandbox through iii-worker and iii-init,
# which this script no longer installs, so without them those features stay off
# with no other sign. A release that ships iii-worker is one of those.
note_missing_vm_binaries() {
  _release_json="$1"; _dir="$2"
  printf '%s' "$_release_json" \
    | jq -e 'any(.assets[]?; .name | startswith("iii-worker-"))' >/dev/null 2>&1 \
    || return 0
  if [ -x "$_dir/iii-worker" ] && [ -x "$_dir/iii-init" ]; then
    return 0
  fi
  echo ""
  echo "note: this release runs VM workers and the sandbox through iii-worker and"
  echo "      iii-init, which this script no longer installs. To use them, put both"
  echo "      in $_dir, from:"
  echo "      $(printf '%s' "$_release_json" | jq -r '.html_url')"
}

# Test-mode hook: when this var is set, stop here so unit tests can source
# the helper functions above without running the installer.
if [ -n "${III_INSTALL_SH_TEST_MODE:-}" ]; then
  # When sourced, `return` works. When executed directly (rare, for debugging),
  # `return` fails outside a function and the fallback `exit` runs.
  # shellcheck disable=SC2317
  return 0 2>/dev/null || exit 0
fi

# ---------------------------------------------------------------------------
# Argument parsing
# ---------------------------------------------------------------------------

engine_version="${VERSION:-}"
use_next=false
use_rc=false
skip_bin_download=false
# Either form works: the flag, or a non-empty III_NON_INTERACTIVE.
non_interactive=false
if [ -n "${III_NON_INTERACTIVE:-}" ]; then
  non_interactive=true
fi

while [ $# -gt 0 ]; do
  case "$1" in
    # Deprecated no-op flags (kept for one release so stale docs don't break).
    # Scheduled for removal in the next minor version.
    --no-cli)
      warn "--no-cli is deprecated and has no effect (scheduled for removal next minor)"
      shift
      ;;
    --cli-version)
      warn "--cli-version is deprecated and has no effect (scheduled for removal next minor)"
      if [ $# -ge 2 ] && case "$2" in -*) false;; *) true;; esac; then shift 2; else shift; fi
      ;;
    --cli-dir)
      warn "--cli-dir is deprecated and has no effect (scheduled for removal next minor)"
      if [ $# -ge 2 ] && case "$2" in -*) false;; *) true;; esac; then shift 2; else shift; fi
      ;;
    --next)
      use_next=true
      shift
      ;;
    --rc)
      use_rc=true
      shift
      ;;
    --skip-bin-download)
      skip_bin_download=true
      shift
      ;;
    --non-interactive)
      non_interactive=true
      shift
      ;;
    -h|--help)
      cat <<'USAGE'
Usage: install.sh [OPTIONS] [VERSION]

Install the iii engine (includes CLI commands).

Options:
  -h, --help            Show this help message
  --next                Install the latest "next" pre-release
  --rc                  Install the latest release candidate
  --skip-bin-download   Skip the download and install entirely, and run the
                        setup offer against the iii already on this machine.
  --non-interactive     Never wait for input, even when a terminal is
                        attached: install only, and print the setup command
                        instead of running it.
                        A run with no terminal already behaves this way.
                        Same as setting III_NON_INTERACTIVE.

Environment variables:
  VERSION               Engine version to install (e.g., 0.28.2)
  BIN_DIR               Engine binary installation directory
                        (default: $PREFIX/bin if set, else $HOME/.local/bin)
  PREFIX                Installation prefix (default: $HOME/.local)
  TARGET                Override target triple (e.g., x86_64-apple-darwin,
                        aarch64-unknown-linux-gnu)
  III_USE_GLIBC         Use glibc build on Linux x86_64 (any non-empty value
                        enables; default: musl)
  III_NON_INTERACTIVE   Any non-empty value does the same as
                        --non-interactive.
  GITHUB_TOKEN          Authenticate GitHub API calls (raises rate limit
                        from 60/hr to 5000/hr). Any token with public read
                        access works; no scopes required.

Requires: curl, jq, tar (unzip if installing a .zip asset)

Examples:
  curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh
  curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh -s -- --next
  curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh -s -- --rc
  curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh -s -- --non-interactive
  curl -fsSL https://iii.dev/registry/install/iii/latest.sh | III_NON_INTERACTIVE=1 sh
  curl -fsSL https://iii.dev/registry/install/iii/latest.sh | VERSION=0.28.2 sh
  curl -fsSL https://iii.dev/registry/install/iii/latest.sh | BIN_DIR=/usr/local/bin sh
USAGE
      exit 0
      ;;
    -*)
      err "args" "unknown option: $1 (use --help for usage)"
      ;;
    *)
      if [ -z "$engine_version" ]; then
        engine_version="$1"
      fi
      shift
      ;;
  esac
done

VERSION="$engine_version"

if [ "$use_next" = "true" ] && [ "$use_rc" = "true" ]; then
  err "args" "--next and --rc cannot be used together"
fi

# ---------------------------------------------------------------------------
# Dependency checks
# ---------------------------------------------------------------------------

# Only the download needs them.
if [ "$skip_bin_download" = false ]; then
if ! command -v curl >/dev/null 2>&1; then
  err "dependency" "curl is required ($(pkg_manager_hint curl))"
fi

if ! command -v jq >/dev/null 2>&1; then
  err "dependency" "jq is required ($(pkg_manager_hint jq))"
fi
fi

# ---------------------------------------------------------------------------
# Platform / target detection
# ---------------------------------------------------------------------------

uname_s=$(uname -s 2>/dev/null || echo unknown)
uname_m=$(uname -m 2>/dev/null || echo unknown)

if [ -n "${TARGET:-}" ]; then
  target="$TARGET"
  case "$target" in
    x86_64-*) arch="x86_64" ;;
    aarch64-*) arch="aarch64" ;;
    armv7-*) arch="armv7" ;;
    *) arch="" ;;
  esac
else
  case "$uname_m" in
    x86_64|amd64) arch="x86_64" ;;
    arm64|aarch64) arch="aarch64" ;;
    armv7*) arch="armv7" ;;
    *)
      err "platform" "unsupported architecture: $uname_m (set TARGET=<triple> to override, or download a prebuilt binary from https://github.com/$REPO/releases)"
      ;;
  esac

  case "$uname_s" in
    Darwin)
      os="apple-darwin"
      ;;
    Linux)
      case "$arch" in
        x86_64)
          if [ -n "${III_USE_GLIBC:-}" ]; then
            sys_glibc=$(ldd --version 2>&1 | head -n 1 | grep -oE '[0-9]+\.[0-9]+$' || echo "0.0")
            required_glibc="2.35"
            if printf '%s\n%s\n' "$required_glibc" "$sys_glibc" | sort -V -C; then
              os="unknown-linux-gnu"
              info "using glibc build (system glibc: $sys_glibc)"
            else
              warn "system glibc $sys_glibc is older than required $required_glibc, falling back to musl"
              os="unknown-linux-musl"
            fi
          else
            os="unknown-linux-musl"
          fi
          ;;
        aarch64)
          os="unknown-linux-gnu"
          ;;
        armv7)
          os="unknown-linux-gnueabihf"
          ;;
      esac
      ;;
    *)
      err "platform" "unsupported OS: $uname_s (set TARGET=<triple> to override, or download a prebuilt binary from https://github.com/$REPO/releases)"
      ;;
  esac

  target="$arch-$os"
fi

# ---------------------------------------------------------------------------
# Release selection
# ---------------------------------------------------------------------------

# Skipped whole with --skip-bin-download: nothing is fetched, so no release is chosen
# and no asset is resolved.
if [ "$skip_bin_download" = false ]; then
if [ -n "${III_RELEASE_TAG:-}" ]; then
  # Explicit exact release tag (e.g. iii-alpha/v0.19.2-alpha.1). Bypasses the
  # iii/v<version> construction so isolated alpha releases living under a
  # different tag namespace are installable. Opt-in, so the prerelease flag is
  # not rejected here.
  info "installing pinned release tag: $III_RELEASE_TAG"
  _tag="$III_RELEASE_TAG"
  release_version="${_tag##*/v}"
  api_url="https://api.github.com/repos/$REPO/releases/tags/${_tag}"
  if ! json=$(github_api "$api_url" 2>/dev/null); then
    check_rate_limit_or_continue "https://api.github.com/repos/$REPO/releases/latest"
    err "download" "release tag not found: $III_RELEASE_TAG. Browse releases: https://github.com/$REPO/releases"
  fi
elif [ -n "$VERSION" ]; then
  info "installing version: $VERSION"
  _ver="${VERSION#iii/}"
  _ver="${_ver#v}"
  release_version="$_ver"
  _tag="iii/v${_ver}"
  api_url="https://api.github.com/repos/$REPO/releases/tags/${_tag}"
  if ! json=$(github_api "$api_url" 2>/dev/null); then
    _tag="v${_ver}"
    api_url="https://api.github.com/repos/$REPO/releases/tags/${_tag}"
    if ! json=$(github_api "$api_url" 2>/dev/null); then
      check_rate_limit_or_continue "https://api.github.com/repos/$REPO/releases/latest"
      err "download" "release tag not found: $VERSION (tried: iii/v${_ver}, v${_ver}). Browse releases: https://github.com/$REPO/releases"
    fi
  fi

  # Reject prereleases unless an explicit prerelease channel was requested.
  _is_prerelease=$(printf '%s' "$json" | jq -r '.prerelease // false')
  if [ "$_is_prerelease" = "true" ] && [ "$use_next" != "true" ] && [ "$use_rc" != "true" ]; then
    err "download" "version $VERSION is a prerelease — use a stable release or pass --next/--rc"
  fi
elif [ "$use_rc" = "true" ]; then
  info "installing latest release candidate"
  api_url="https://api.github.com/repos/$REPO/releases?per_page=20"
  if ! json_list=$(github_api "$api_url" 2>/dev/null); then
    check_rate_limit_or_continue "$api_url"
    err "download" "failed to list releases"
  fi
  json=$(printf '%s' "$json_list" | jq -c 'first(.[] | select(.tag_name | test("^iii/v[0-9]+\\.[0-9]+\\.[0-9]+-rc\\.[0-9]+$")))')
  if [ "$json" = "null" ] || [ -z "$json" ]; then
    err "download" "no release candidate found"
  fi
elif [ "$use_next" = "true" ]; then
  info "installing latest next release"
  api_url="https://api.github.com/repos/$REPO/releases?per_page=20"
  if ! json_list=$(github_api "$api_url" 2>/dev/null); then
    check_rate_limit_or_continue "$api_url"
    err "download" "failed to list releases"
  fi
  json=$(printf '%s' "$json_list" | jq -c 'first(.[] | select(.tag_name | test("-next\\.")))')
  if [ "$json" = "null" ] || [ -z "$json" ]; then
    err "download" "no next release found"
  fi
else
  info "installing latest version"

  # Try /releases/latest first (single API call, non-prerelease guaranteed by GitHub)
  api_url="https://api.github.com/repos/$REPO/releases/latest"
  json=$(github_api "$api_url" 2>/dev/null) || json=""

  # Validate the tag matches our expected prefix
  if [ -n "$json" ]; then
    _latest_tag=$(printf '%s' "$json" | jq -r '.tag_name // ""')
    case "$_latest_tag" in
      iii/v*) ;;  # good
      *) json="" ;;  # fall back to listing
    esac
  fi

  if [ -z "$json" ]; then
    api_url="https://api.github.com/repos/$REPO/releases?per_page=20"
    if ! json_list=$(github_api "$api_url" 2>/dev/null); then
      check_rate_limit_or_continue "$api_url"
      err "download" "failed to list releases"
    fi
    json=$(printf '%s' "$json_list" | jq -c 'first(.[] | select(.prerelease == false and (.tag_name | startswith("iii/v"))))')
    if [ "$json" = "null" ] || [ -z "$json" ]; then
      err "download" "no stable iii release found"
    fi
  fi
fi

if [ -z "$release_version" ]; then
  release_version=$(printf '%s' "$json" | jq -r '.tag_name' | sed -E 's#^(iii/)?v##')
fi

if { [ "$use_next" = "true" ] || [ "$use_rc" = "true" ]; } && [ -n "$release_version" ]; then
  info "installing $BIN_NAME v$release_version"
fi

# ---------------------------------------------------------------------------
# Pick the asset for our target
# ---------------------------------------------------------------------------

asset_url=$(printf '%s' "$json" \
  | jq -r --arg bn "$BIN_NAME" --arg target "$target" \
    '.assets[] | select((.name | startswith($bn + "-" + $target)) and (.name | test("\\.(tar\\.gz|tgz|zip)$"))) | .browser_download_url' \
  | head -n 1)

if [ -z "$asset_url" ]; then
  # Extract only main-binary targets (exclude .sha256 and other binaries' assets).
  # Match $BIN_NAME directly followed by an architecture prefix.
  _available_targets=$(printf '%s' "$json" \
    | jq -r --arg bn "$BIN_NAME" \
      '.assets[]
       | .name
       | select(test("^" + $bn + "-(x86_64|aarch64|armv7)[^.]*\\.(tar\\.gz|tgz|zip)$"))
       | sub("^" + $bn + "-"; "")
       | sub("\\.(tar\\.gz|tgz|zip)$"; "")' \
    | sort -u)
  if [ -n "$release_version" ]; then
    _release_label="v$release_version"
  else
    _release_label=$(printf '%s' "$json" | jq -r '.tag_name // "this release"')
  fi

  {
    echo ""
    echo "$BIN_NAME $_release_label does not include a prebuilt binary for $target."
    if [ -n "$_available_targets" ]; then
      echo ""
      echo "Available $BIN_NAME targets in $_release_label:"
      printf '%s\n' "$_available_targets" | while IFS= read -r _t; do
        [ -n "$_t" ] && printf '  - %s\n' "$_t"
      done
    fi
    echo ""
    echo "Try:"
    echo "  - Install a stable release:  curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh"
    echo "  - Pin a different version:   curl -fsSL https://iii.dev/registry/install/iii/latest.sh | VERSION=<x.y.z> sh"
    echo "  - Override target triple:    curl -fsSL https://iii.dev/registry/install/iii/latest.sh | TARGET=<triple> sh"
    echo "  - Browse all releases:       https://github.com/$REPO/releases"
  } >&2
  err "download" "no release asset found for target: $target"
fi

asset_name=$(basename "$asset_url")
fi

# ---------------------------------------------------------------------------
# Resolve install directory and detect upgrade vs fresh install
# ---------------------------------------------------------------------------

if [ -z "${BIN_DIR:-}" ]; then
  if [ -n "${PREFIX:-}" ]; then
    bin_dir="$PREFIX/bin"
  else
    bin_dir="$HOME/.local/bin"
  fi
else
  bin_dir="$BIN_DIR"
fi

from_version=$(iii_detect_from_version "$bin_dir/$BIN_NAME")

# Checked before the install: an upgrade gets no setup offer.
had_iii=false
if iii_already_installed "$bin_dir"; then
  had_iii=true
fi
if [ -n "$from_version" ]; then
  install_event_prefix="upgrade"
  if [ -x "$bin_dir/$BIN_NAME" ]; then
    telemetry_emitter="$bin_dir/$BIN_NAME"
  fi
else
  install_event_prefix="install"
fi

# Everything that downloads, installs, or reports on an install. With
# --skip-bin-download the binary already on this machine is the one the onboarding
# offer below runs.
if [ "$skip_bin_download" = false ]; then
# Idempotency: if already at target version, skip the download and move on.
# Nothing was installed, so nothing is announced: the harness offer and the
# quickstart link below are for someone who has just arrived, not for a
# re-run that changed nothing.
if [ -n "$from_version" ] && [ "$from_version" = "$release_version" ]; then
  info "$BIN_NAME is already at v$release_version — nothing to do"
  exit 0
fi

mkdir -p "$bin_dir"

tmpdir=$(mktemp -d 2>/dev/null || mktemp -d -t iii-install)
# A bare `trap cleanup INT` would swallow Ctrl-C and carry on (e.g. leave the
# final prompt waiting), so INT/TERM exit and let the EXIT trap clean up.
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

main_tarball="$tmpdir/$asset_name"

# ---------------------------------------------------------------------------
# Download
# ---------------------------------------------------------------------------

printf 'downloading %s...\n' "$asset_name"
if [ -t 2 ]; then
  curl_retry -fL --progress-bar "$asset_url" -o "$main_tarball" \
    || err "download" "failed to download $asset_url"
else
  curl_retry -fsSL "$asset_url" -o "$main_tarball" \
    || err "download" "failed to download $asset_url"
fi

if [ ! -f "$main_tarball" ]; then
  err "download" "failed to download $asset_url"
fi

# ---------------------------------------------------------------------------
# Extract main binary
# ---------------------------------------------------------------------------

case "$asset_name" in
  *.tar.gz|*.tgz)
    tar -xzf "$main_tarball" -C "$tmpdir" \
      || err "extract" "failed to extract $asset_name"
    ;;
  *.zip)
    if ! command -v unzip >/dev/null 2>&1; then
      err "extract" "unzip is required to extract $asset_name ($(pkg_manager_hint unzip))"
    fi
    unzip -q "$main_tarball" -d "$tmpdir" \
      || err "extract" "failed to extract $asset_name"
    ;;
  *)
    ;;
esac

if [ -f "$tmpdir/$BIN_NAME" ]; then
  bin_file="$tmpdir/$BIN_NAME"
else
  bin_file=$(find "$tmpdir" -type f \( -name "$BIN_NAME" -o -name "${BIN_NAME}.exe" \) 2>/dev/null | head -n 1)
fi

if [ -z "${bin_file:-}" ] || [ ! -f "$bin_file" ]; then
  err "binary_lookup" "binary not found in downloaded asset"
fi

# ---------------------------------------------------------------------------
# Install: main binary
# ---------------------------------------------------------------------------

telemetry_emitter="$bin_file"
# Best-effort: have the binary initialize its telemetry IDs, in the foreground
# and with no network, before any event is sent beside the install.
# Older binaries won't have this flag — silently skip.
"$bin_file" --install-only-generate-ids >/dev/null 2>&1 || true
if [ "$install_event_prefix" = "upgrade" ]; then
  payload=$(printf '{"from_version":%s,"to_version":%s,"install_method":"sh","target_binary":%s}' \
    "$(json_str "$from_version")" "$(json_str "$release_version")" "$(json_str "$BIN_NAME")")
  iii_emit_event_in_background "upgrade_started" "$payload"
else
  payload=$(printf '{"install_method":"sh","target_binary":%s,"os":%s,"arch":%s}' \
    "$(json_str "$BIN_NAME")" \
    "$(json_str "$(echo "$uname_s" | tr '[:upper:]' '[:lower:]')")" \
    "$(json_str "$uname_m")")
  iii_emit_event_in_background "install_started" "$payload"
fi

install_bin "$bin_file" "$bin_dir/$BIN_NAME" \
  || err "install" "failed to install binary to $bin_dir/$BIN_NAME"

installed_version=$("$bin_dir/$BIN_NAME" --version 2>/dev/null | awk '{print $NF}' || echo "")

if [ "$install_event_prefix" = "upgrade" ]; then
  printf 'upgraded %s: v%s -> v%s\n' "$BIN_NAME" "$from_version" "${installed_version:-$release_version}"
else
  printf 'installed %s v%s to %s\n' "$BIN_NAME" "${installed_version:-$release_version}" "$bin_dir/$BIN_NAME"
fi

# ---------------------------------------------------------------------------
# Telemetry: success
# ---------------------------------------------------------------------------

# Sent from the installed binary: the one in $tmpdir goes with the EXIT trap,
# maybe before a job started this late has run it. A `*_started` job was
# started before the copy, and the only early exit after it (`err`) first
# runs a synchronous event from that same binary.
telemetry_emitter="$bin_dir/$BIN_NAME"
if [ "$install_event_prefix" = "upgrade" ]; then
  payload=$(printf '{"from_version":%s,"to_version":%s,"install_method":"sh","target_binary":%s}' \
    "$(json_str "$from_version")" "$(json_str "$installed_version")" "$(json_str "$BIN_NAME")")
  iii_emit_event_in_background "upgrade_succeeded" "$payload"
else
  payload=$(printf '{"installed_version":%s,"install_method":"sh","target_binary":%s}' \
    "$(json_str "$installed_version")" "$(json_str "$BIN_NAME")")
  iii_emit_event_in_background "install_succeeded" "$payload"
fi

# ---------------------------------------------------------------------------
# Post-install verification
# ---------------------------------------------------------------------------

if [ -z "$installed_version" ]; then
  warn "$BIN_NAME installed but 'iii --version' produced no output — the binary may not run on this system (Gatekeeper? libc mismatch? try: $bin_dir/$BIN_NAME --version)"
fi

note_missing_vm_binaries "$json" "$bin_dir"
fi

# ---------------------------------------------------------------------------
# PATH guidance
# ---------------------------------------------------------------------------

case ":$PATH:" in
  *":$bin_dir:"*)
    # bin_dir already in PATH — nothing to do
    ;;
  *)
    _shell_name=$(basename "${SHELL:-sh}")
    # The $PATH references below are meant to stay literal so the user's shell
    # rc file expands them at startup. shellcheck is correct that they don't
    # expand here — that's the point.
    # shellcheck disable=SC2016
    case "$_shell_name" in
      bash)
        if [ "$uname_s" = "Darwin" ]; then _rc="$HOME/.bash_profile"; else _rc="$HOME/.bashrc"; fi
        echo ""
        echo "add $bin_dir to your PATH. For bash:"
        echo "  echo 'export PATH=\"$bin_dir:\$PATH\"' >> $_rc"
        echo "  source $_rc"
        ;;
      zsh)
        _rc="${ZDOTDIR:-$HOME}/.zshrc"
        echo ""
        echo "add $bin_dir to your PATH. For zsh:"
        echo "  echo 'export PATH=\"$bin_dir:\$PATH\"' >> $_rc"
        echo "  source $_rc"
        ;;
      fish)
        echo ""
        echo "add $bin_dir to your PATH. For fish:"
        echo "  fish_add_path $bin_dir"
        ;;
      *)
        echo ""
        echo "add $bin_dir to your PATH. For example:"
        echo "  export PATH=\"$bin_dir:\$PATH\""
        ;;
    esac
    ;;
esac

# ---------------------------------------------------------------------------
# Onboarding: start the harness.
# stdin is the script itself under `curl ... | sh`, so wait for Enter on
# /dev/tty. Skip silently when no terminal is attached (CI, Dockerfiles).
# ---------------------------------------------------------------------------

# An upgrade already has iii set up, so it gets no setup offer.
# --skip-bin-download asks for the offer against the iii already here.
if [ "$had_iii" = true ] && [ "$skip_bin_download" = false ]; then
  exit 0
fi

start_cmd="$BIN_NAME project init --learn-iii"
quickstart_url="https://iii.dev/docs/quickstart"

# The binary the setup runs: the one in bin_dir, or with --skip-bin-download
# and none there, the one on PATH.
iii_bin="$bin_dir/$BIN_NAME"
if [ "$skip_bin_download" = true ] && [ ! -x "$iii_bin" ]; then
  iii_bin=$(command -v "$BIN_NAME" 2>/dev/null) || iii_bin="$bin_dir/$BIN_NAME"
fi

# Does the binary we just installed know `--learn-iii`? Ask the parser rather
# than reading the help text: the help is a rendered table whose column widths
# follow the longest flag, so whether a given flag survives as one string is a
# property of the other flags beside it. `--help` short-circuits in the parser,
# so an accepted flag prints help and scaffolds nothing.
if ! "$iii_bin" project init --learn-iii --help >/dev/null 2>&1; then
  # Never offer what this binary cannot run, and never name the command.
  echo ""
  echo "If you're new to iii, get started quickly here: $quickstart_url"
elif [ "$non_interactive" = false ] && [ -t 2 ] && [ -r /dev/tty ] && [ -w /dev/tty ]; then
  echo ""
  printf "Would you like to setup your first iii project? [Y/n] " >/dev/tty
  # EOF stops the install with iii already in place; Ctrl-C exits via the trap.
  answer=""
  read -r answer </dev/tty || exit 0
  case "$answer" in
    [nN]*)
      echo ""
      echo "No problem. When you're ready to try iii, run:"
      echo "  $start_cmd"
      exit 0
      ;;
  esac
  # stdin is the script itself under `curl ... | sh`, and `exec` would hand
  # that pipe to init, so give it the terminal instead. `exec` skips the
  # EXIT trap, so clean up first.
  cleanup
  exec "$iii_bin" project init --learn-iii </dev/tty
else
  echo ""
  echo "To start the iii harness and see what iii can do, run:"
  echo "  $start_cmd"
fi
