#!/usr/bin/env bash
# Copy the logs of one proof lane into <dir> for the artifact. Best effort: never fails the job.
set -uo pipefail
dest=${1:?usage: collect-logs.sh <dir>}
work=/srv/fxproof
mkdir -p "$dest"/{driver,compose,fx-check,host}
cp -R "$work/logs/." "$dest/driver/" 2>/dev/null
# Compose: the daemon, the managed engine and each worker (.iii/compose/<namespace>/).
find "$work/project/.iii/compose" -name '*.log*' -type f -exec cp --parents -t "$dest/compose" {} + 2>/dev/null
# fx::check keeps the logs of a failed check under $TMPDIR/iii-fx-check-<uuid>/logs/.
for d in /tmp/iii-fx-check-*/logs "${TMPDIR:-/tmp}"/iii-fx-check-*/logs; do
  [[ -d $d ]] && cp -R --parents "$d" "$dest/fx-check/" 2>/dev/null
done
# Host view: AppArmor and seccomp denials, the units the driver started, the adapter state tree.
sudo -n dmesg 2>/dev/null | grep -iE 'apparmor|audit|seccomp|kvm' | tail -n 400 > "$dest/host/dmesg.txt"
sudo -n journalctl --no-pager -o short-precise -u 'fxproof-*' 2>/dev/null | tail -n 2000 > "$dest/host/units.txt"
find "$work/home/.iii" -maxdepth 4 -printf '%M %u %s %p\n' 2>/dev/null > "$dest/host/iii-home-tree.txt"
find "$work/project/.iii" -maxdepth 5 -printf '%M %u %s %p\n' 2>/dev/null > "$dest/host/project-iii-tree.txt"
exit 0
