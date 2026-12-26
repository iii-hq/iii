# transport-bench (experiment)

What the transport between the engine and its workers costs: TCP loopback against a Unix domain
socket, with a real engine, a Rust SDK worker and a Rust SDK caller in three processes. Not meant to
merge as is.

Switches, read from the environment by this branch's engine and Rust SDK:

| Variable | Effect |
|---|---|
| `III_BENCH_UDS_PATH` | the engine also listens on this Unix socket; the SDK connects through it |
| `III_BENCH_UDS_BUF` | `SO_SNDBUF` and `SO_RCVBUF` of the Unix socket, in bytes |
| `III_BENCH_SDK_BATCH` | most messages the SDK writes with one flush (default 1, as today) |
| `III_BENCH_SDK_READ_BUF` | the SDK's WebSocket read buffer, in bytes |

```bash
cargo build --profile release-perf -p transport-bench -p transport-bench-wan
target/release-perf/transport-bench raw                      # bare sockets
target/release-perf/transport-bench suite --variants tcp,uds,uds+buf=1048576,tcp+batch
target/release-perf/transport-bench codec                    # JSON cost of one hop
target/release-perf/transport-bench-wan compress
crates/transport-bench/net/net.sh up                         # two containers with tc netem
```

`results/` holds the rows measured on 2026-12-26: Linux 7.0 on a Ryzen 7 9800X3D (other work running)
and macOS 27.2 on an M5 Pro (heavily loaded). Variants are interleaved, so compare within a round.
