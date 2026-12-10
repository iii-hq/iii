#!/bin/sh
# The linker of a cross build. rustc gives the C compiler `-u <symbol>` as two
# args (`-u __llvm_profile_runtime` with coverage), and zig cc reads the symbol
# as an input file. This runs III_FX_LINKER with `-Wl,-u,<symbol>` in their place.
# Known limit: an @file of args is passed as it is.
undefined=
for arg do
  shift
  if [ -n "$undefined" ]; then
    arg=-Wl,-u,$arg
    undefined=
  elif [ "$arg" = -u ]; then
    undefined=1
    continue
  fi
  set -- "$@" "$arg"
done
if [ -n "$undefined" ]; then set -- "$@" -u; fi
exec "${III_FX_LINKER:?is set by rustc-cross}" "$@"
