# iii SDK for Blood

Write [iii](https://iii.dev) workers in the Blood language: register functions, call others,
observe them, stream data, and send traces, metrics and logs.

Needs Blood 0.0.23, Linux, and an iii engine. It is a 0.x version, over a language that is one too: a new 0.y may
change the API, and a new Blood may ask for a new version of this package.

## Install

Blood gives a package only the capabilities its user grants. Write these in your `package.blood` first:

```
grants: [
    Grant { via: ["iii", "tls"], caps: [.Fs] }
    Grant { via: ["iii", "tls.io"], caps: [.Fs, .Net] }
]
```

Then, in your package:

```sh
blood pkg add github:iii-hq/blood-sdk@v0.1.0 --name iii --caps Fs,Net,Clock,Random,Process,Stdio,Env,Scheduler
```

That writes the version in your `package.blood` and its hash in `package.lock`. The package is called `iii`, and so is
its namespace: there is nothing to import.

## A worker

```
namespace hello

@derive(std.Json)
struct Input { name: str }

layer Greeter: iii.Functions {
    fn call(_worker: iii.Worker, call: iii.Call) -> str fails { iii.ErrorBody } {
        match call.function_id {
            "demo::hello" => {
                let input: Input = call.input<Input>()?
                std.json.encode("Hello, ${input.name}!")
            }
            _ => fail iii.unknown_function(call)
        }
    }
}

pub fn main() -> u8 needs { std.sys.Host } {
    let made: Result<iii.Worker, iii.StartError> = try iii.Worker.new(iii.Options {
        url: "ws://127.0.0.1:49134", name: "hello", version: "1.0.0"
    })
    let worker = match move made {
        .Ok(one) => one
        .Err(why) => {
            std.sys.Stdio.eprintln(why.message)
            return 1
        }
    }
    defer worker.close()
    worker.register(iii.Registration { id: "demo::hello" })
    provide { std.tasks.PoolTasks, iii.NoHooks, Greeter } {
        let ended: Result<(), iii.Rejection> = try worker.run_until_signal()
        if ended is .Ok(_) { 0 } else { 1 }
    }
}
```

`iii.Functions` is the service that says what your functions do; your program has one layer of it. With the worker
running:

```sh
iii call demo::hello name=Ada
```

[`examples/hello`](examples/hello/src/main.blood) is the same program with something its functions share:
`blood run examples/hello` in a checkout of this repository.

### What functions share

Calls run at the same time, in threads. A layer takes what they share as a `std.sync.Shared<Mutex<T>>`; the compiler
refuses anything a thread could spoil for another:

```
layer Counter(count: std.sync.Shared<Mutex<u64>>): iii.Functions { ... }
```

### Calls, observers and streams

```
// From a function: `.Some(call)` says for which call this one is made.
let answer = worker.call(iii.Request { function_id: "state::get", data: "{\"scope\":\"s\",\"key\":\"k\"}" }, .Some(call))

// Have a function called when another ends.
let id = worker.client.observe(iii.Observation { source: "state::set", target: "demo::hello" })

// Bytes beside the calls: the payload carries the end the other side reads.
let pipe = worker.client.pipe(.Some(call))
let out = worker.client.output(pipe.writer)
```

A program whose functions care about their observers has a layer of `iii.Hooks` in the place of `iii.NoHooks`, with only
the operations it needs: `added` can refuse an observer, `matches` or `observer_keys` and `call_keys` say which of them a
call is for, `deliver` brings it to them.

## Namespaces

| Namespace | What it has |
|---|---|
| `iii` | `Worker`, `Client`, `Functions`, `Hooks`, `Request`, `Action`, `Registration`, `Observation`, the engine's listings |
| `iii.streams` | `Reference`, `Input`, `Output`: pipes that go beside the calls, in chunks and messages |
| `iii.filter` | The filters of observers |
| `iii.http` | HTTP functions: where they are, how they are authorized, and what they are sent |
| `iii.queue`, `iii.connections`, `iii.updates` | The types the engine's own functions take and give |
| `iii.otel` | Traces, metrics, logs, snapshots of running spans, spans of HTTP requests |
| `iii.fx` | Effects and laws of functions, the limits of `III_FX`, `interface.json` |
| `iii.ws` | The WebSocket client under it all |
| `iii.fake` | An engine for your tests, in the test's own process |

Most programs need only `Worker`. The comment at the top of [`client.blood`](src/client.blood) says when to take the
`Client` alone.

## Environment

| Variable | What it does |
|---|---|
| `III_WORKER_NAME` | The name of the worker, over the one in `Options` |
| `III_NAMESPACE` | The namespace of the worker, when `Options` gives none |
| `III_TOKEN` | Sent to the engine as a bearer token |
| `III_FX` | The limits of iii fx, over the ones in `Options` |
| `III_INTERFACE` | The file with the effects of the functions, in place of `interface.json` |
| `OTEL_ENABLED` | `false` sends no telemetry |

`iii.otel` reads the other `OTEL_*` variables the other SDKs do.

## What to know

- **TLS is experimental.** `wss://` goes over the `tls` package of Blood, which its authors call early pre-alpha and
  unaudited. Use `ws://` to an engine on the same machine or on a network you trust.
- A trap ends the worker: Blood has no way to catch one. Answer with an `ErrorBody` instead.
- Each call under way takes a thread, about 220 at once on a machine of 16 processors. The others wait their turn.
- On a stop, the calls under way have 10 s to answer. `run_until_signal` stops on SIGINT and SIGTERM; `run` on
  `worker.client.stop()`.
- `with_timeout` can't hold a stream that is read: give `Input` a `timeout` instead.
- `namespace` is a word of Blood: the field is called `space` here.
- Request and response schemas are written by hand, as JSON text in `Registration`.
- The effects of a worker are the word of its author (`self-declared`): `fx::check` doesn't read Blood yet. A tool that
  knows more says what it did in `iii.fx.EarnedBy`, or as `earned_by` in `interface.json`, and the engine gives the
  grade from that.

## Development

```sh
blood check
blood test               # real sockets on 127.0.0.1; needs no engine
blood test --release
```

The filter and effects tests read the cases that all SDKs share, in [`sdk/fixtures`](../../../fixtures).

A release is a commit whose `package.blood` and `VERSION` in [`client.blood`](src/client.blood) have the new version.
Until the first release from this folder, the install command above takes version 0.1.0 from
[iii-hq/blood-sdk](https://github.com/iii-hq/blood-sdk). Later versions install from a tag of this repository, with
`--path sdk/packages/blood/iii`.

## License

[Apache 2.0](LICENSE)
