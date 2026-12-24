#!/bin/sh
# RUSTC_WRAPPER of a Rust build with coverage: -C instrument-coverage on a crate
# whose real manifest folder is a line of III_FX_COVERAGE_CRATES (the path
# dependencies of the worker). Each other crate (registry, git) is not changed,
# but for the one below.
nl='
'
# async-trait from 0.1.89 on puts the body of a method in an `async move` block, and
# gives the block the place of the word `async`: rustc counts no line of the body. The
# build takes a copy of the crate that gives the block the place of the body. The source
# must be a published one, file by file; else the build does not change it, and says so.
case " $* " in *" --crate-name async_trait "*)
  src=${CARGO_MANIFEST_DIR-}/src
  span='quote_spanned!(sig\.asyncness\.unwrap()\.span=>$'
  if grep -q "$span" "$src/expand.rs" 2>/dev/null; then
    said="async-trait ${CARGO_PKG_VERSION-}"
    sum=$(cd "$src" && LC_ALL=C sha256sum -- * 2>/dev/null | sha256sum)
    case ${sum%% *} in
    a30e317bfd731622980eefb811388d92cd6a8d132cec85c3bea78697aacae058 | \
      f4c998686eda5f990e8d364abe951cfec5ae172b999789988e8df0b62de57dc1 | \
      8cad10f357cc93fc285e790856ce787a1893b860905693f28a54dd3d816b6027 | \
      5569cfd785ed812940fb1506940a5c480ce1c9e2de012f375310571b2cf6bfc4) # 0.1.89 to 0.1.92
      if copy=$(mktemp -d "$0.XXXXXX") && cp "$src"/* "$copy" &&
        sed "s/$span/quote_spanned!(block.brace_token.span=>/" "$src/expand.rs" >"$copy/expand.rs"; then
        for arg; do
          shift
          # Cargo can give the path from the root of the workspace.
          if [ "$arg" -ef "$src/lib.rs" ]; then
            arg=$copy/lib.rs said=
          fi
          set -- "$@" "$arg"
        done
      fi ;;
    esac
    [ -z "$said" ] || echo "rustc-coverage-paths: no counts from $said" >&2
  fi ;;
esac
case " $* " in *" --crate-name "*)
  dir=
  if [ -n "${CARGO_MANIFEST_DIR-}" ]; then
    # The `x` keeps a newline at the end of the real path.
    dir=$(cd "$CARGO_MANIFEST_DIR" 2>/dev/null && pwd -P && printf x) || dir=
    dir=${dir%x}
    dir=${dir%"$nl"}
  fi
  case "$dir" in *"$nl"*) dir= ;; esac
  if [ -n "$dir" ] && printf '%s\n' "${III_FX_COVERAGE_CRATES-}" | grep -qxF -e "$dir"; then
    exec "$@" -C instrument-coverage
  fi ;;
esac
exec "$@"
