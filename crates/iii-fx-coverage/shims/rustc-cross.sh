#!/bin/sh
# The rustc wrapper of a cross build: rustc-coverage, and the link goes through
# cross-linker, which runs the linker that cargo gave (III_FX_LINKER).
dir=$(dirname "$0")
prev=
for arg do
  shift
  case $arg in
    linker=*) if [ "$prev" = -C ]; then III_FX_LINKER=${arg#linker=}; arg=linker=$dir/cross-linker; fi ;;
    -Clinker=*) III_FX_LINKER=${arg#-Clinker=}; arg=-Clinker=$dir/cross-linker ;;
  esac
  set -- "$@" "$arg"
  prev=$arg
done
export III_FX_LINKER
exec "$dir/rustc-coverage" "$@"
