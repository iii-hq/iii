#!/bin/sh
# RUSTC_WRAPPER of a Rust build with coverage: -C instrument-coverage on a crate
# whose real manifest folder is a line of III_FX_COVERAGE_CRATES (the path
# dependencies of the worker). Each other crate (registry, git) is not changed.
nl='
'
case " $* " in *" --crate-name "*)
  dir=
  if [ -n "${CARGO_MANIFEST_DIR-}" ]; then
    # The `x` keeps a newline at the end of the real path.
    dir=$(cd "$CARGO_MANIFEST_DIR" 2>/dev/null && pwd -P && printf x) || dir=
    dir=${dir%x}
    dir=${dir%"$nl"}
  fi
  case "$dir" in *"$nl"*) dir= ;; esac
  if [ -n "$dir" ] && printf '%s\n' "$III_FX_COVERAGE_CRATES" | grep -qxF -e "$dir"; then
    exec "$@" -C instrument-coverage
  fi ;;
esac
exec "$@"
