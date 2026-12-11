#!/bin/sh
case " $* " in *" --crate-name "*) exec "$@" -C instrument-coverage ;; esac
exec "$@"
