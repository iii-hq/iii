# The server of a `service` fixture in its VM, for `sh -c`. The image can be of any kind: these
# scripts use the words of `sh`, and `cat`, `env`, `mkdir` and `sleep`. The check sets:
#   state     the folder of the check in the VM
#   host      the host of the fixture
#   dir       the folder of the image where the server starts
#   "$@"      the command of the server, with its env
# Exit 3: not started. The server goes on after this script: see `ready.sh`.
trap '' HUP
# The loopback of the VM is down at its boot, and an image can have no `ip`.
echo 0x9 > /sys/class/net/lo/flags || exit 3
echo "$host" > /proc/sys/kernel/hostname
# Its own name is not the way out of the VM.
echo "127.0.0.1 $host" >> /etc/hosts
mkdir -p "$state" "$dir" && cd "$dir" || exit 3
# As in a container, the command is the process 1: the init of some images ends if it is not.
run=
if unshare -p -f --mount-proc true 2> /dev/null; then run='unshare -p -f --mount-proc'; fi
(
  $run "$@" > "$state/service.log" 2>&1
  echo "$?" > "$state/service.exit"
) > /dev/null 2>&1 < /dev/null &
