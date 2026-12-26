# Waits for the server that `start.sh` started, for `sh -c`. The check sets `state` and:
#   port      the port of the fixture
#   tries     how many times to look, with 0.2 s between two
# Exit 0: a socket listens on the port. Exit 4: the server ended. Exit 5: no more tries.
#
# A socket of the loopback does not count, as the port of a container does not: the start of an
# image can have a first server there, which makes the data and goes away. One on another single
# address counts only with one on 127.0.0.1, which is where `relay.sh` connects.
hex=$(printf '%04X' "$port")
while [ "$tries" -gt 0 ]; do
  inner='' outer=''
  for file in /proc/net/tcp /proc/net/tcp6; do
    [ -r "$file" ] || continue
    while read -r _ at _ is _; do
      case "$is $at" in
      "0A 0100007F:$hex") inner=1 ;;
      "0A 00000000000000000000000001000000:$hex") ;;
      "0A 00000000:$hex" | "0A 00000000000000000000000000000000:$hex") exit 0 ;;
      # ::ffff:0.0.0.0 and ::ffff:127.0.0.1
      "0A 0000000000000000FFFF000000000000:$hex") exit 0 ;;
      "0A 0000000000000000FFFF00000100007F:$hex") exit 0 ;;
      "0A "*":$hex") outer=1 ;;
      esac
    done < "$file"
  done
  [ "$inner$outer" = 11 ] && exit 0
  # A command that ends with 0 can leave its server behind.
  if [ -s "$state/service.exit" ]; then
    read -r code < "$state/service.exit"
    [ "$code" = 0 ] || exit 4
  fi
  tries=$((tries - 1))
  sleep 0.2 || sleep 1
done
exit 5
