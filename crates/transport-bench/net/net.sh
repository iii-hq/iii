#!/bin/bash
# net.sh up | link <one-way delay ms> <rate> <loss %> | down
set -e
T=$(cd "$(dirname "$0")/../../../target/release-perf" && pwd)
case $1 in
up)
  docker network create tbnet >/dev/null
  for n in tb-a tb-b; do
    docker run -d --rm --name $n --network tbnet --cap-add NET_ADMIN $DOCKER_EXTRA -v /usr:/usr:ro -v $T:/b:ro ${IMAGE:-debian:trixie} sleep 3600 >/dev/null
    docker exec $n ip link set dev eth0 gso_max_segs 1 gso_max_size 1600 gro_max_size 1600 2>/dev/null || docker exec $n ip link set dev eth0 gso_max_segs 1
  done ;;
link)
  loss=""; [ "$4" != 0 ] && loss="loss $4%"
  for n in tb-a tb-b; do docker exec $n tc qdisc replace dev eth0 root netem delay $2ms rate $3 $loss limit 20000; done
  docker exec tb-b sh -c 'ping -c 5 -i 0.2 tb-a | tail -1' 2>/dev/null || true ;;
down) docker rm -f tb-a tb-b >/dev/null 2>&1; docker network rm tbnet >/dev/null 2>&1 ;;
esac
