# The guest side of the relay (postgres/relay.rs) for an image of any kind: a file, for
# `<shell> relay.sh <way> <gateway> <port of the host>`. The ways to open a connection:
#   nc     `nc -e` of BusyBox
#   bash   the sockets of bash
# Not as relay.sh of Postgres: when the server closes a connection, the worker sees it.
way=$1 gateway=$2 host_port=$3
script=${III_FX_SCRIPT:=$0}
export III_FX_SCRIPT
again() { # <host> <port> <part...>: this script, with the connection as its stdin and stdout
  host=$1 port=$2
  shift 2
  if [ "$way" = nc ]; then
    exec nc "$host" "$port" -e sh "$script" "$way" "$gateway" "$host_port" "$@"
  fi
  exec 5<> "/dev/tcp/$host/$port" || exit
  exec "$BASH" "$script" "$way" "$gateway" "$host_port" "$@" <&5 >&5 5>&-
}
case "$4" in
'') again "$gateway" "$host_port" control ;;
control)
  echo "$III_FX_TOKEN 0"
  while read -r id port _; do
    (again "$gateway" "$host_port" one "$id" "$port") < /dev/null > /dev/null 2>&1 &
  done ;;
one)
  echo "$III_FX_TOKEN $5"
  exec 7<&0 # nc takes 3 and 4 for itself
  again 127.0.0.1 "$6" both ;;
both) # The host is 7. The server is 8: a shell takes 0 from a command with `&`.
  exec 8<&0
  cat <&8 >&7 &
  answers=$!
  cat <&7 >&8 &
  asks=$!
  # `wait -n` of BusyBox goes on only for a job that ends well: not after a reset by the server. An old
  # bash has none.
  [ "$way" = bash ] && wait -n
  # So with `nc` the worker sees the end of a connection about 0.25 s late.
  while kill -0 "$answers" && kill -0 "$asks"; do sleep 0.25; done
  # The host ended first: no shell closes one direction, so the last answer has 2 s.
  for _ in 1 2 3 4 5 6 7 8; do
    kill -0 "$answers" || break
    sleep 0.25
  done
  kill "$answers" "$asks" ;;
esac
