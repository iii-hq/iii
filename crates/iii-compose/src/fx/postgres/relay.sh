#!/bin/sh
# The guest side of the relay (relay.rs): no host can dial in, so this VM dials out.
# The host asks on the control connection for one connection to a server of this
# VM: "<id> <port> <source address>". The new connection starts with the token and the id.
gateway=$1 host_port=$2
case "$3" in
'') exec nc "$gateway" "$host_port" -e sh "$0" "$gateway" "$host_port" control ;;
control)
  echo "$III_FX_TOKEN 0"
  while read -r id port from; do
    nc "$gateway" "$host_port" -e sh "$0" "$gateway" "$host_port" "$id" "$port" "$from" 2>/dev/null &
  done ;;
*)
  echo "$III_FX_TOKEN $3"
  exec nc -s "$5" 127.0.0.1 "$4" 2>/dev/null ;;
esac
