# iii SDK for Kova

Write [iii](https://iii.dev) workers in the Kova language: register functions, call others,
observe them, stream data, and send traces, metrics and logs.

Needs Kova 0.2.0 or later and an iii engine. It is a 0.x version: a new 0.y may change the API.

## Install

From anywhere in your package:

```sh
kova add https://github.com/iii-hq/kova-sdk
```

That writes the version and its hash in your `kova.toml`. The package is called `iii_sdk`, and so is its import:

```kova
import iii_sdk
```

Later, `kova add iii_sdk` moves to the newest release.

## A worker

```kova
import iii_sdk
import std
import std::serde

struct App {}

struct Input implements serde::Deserialize {
    name: String #key("name"),
}

fn hello(_: iii_sdk::Worker<App>, call: iii_sdk::Call, _: std::Io) String!iii_sdk::ErrorBody {
    let input: Input = try call.input<Input>()
    return iii_sdk::to_json("Hello, ${input.name}!")
}

fn main(io: std::Io) !iii_sdk::StartError {
    let worker = try iii_sdk::Worker<App>.new(
        iii_sdk::Options{ url: "ws://127.0.0.1:49134", name: "hello", version: "1.0.0", .. },
        App{},
        iii_sdk::WorkerHooks<App>{ .. },
        io,
    )
    let cpu: std::Cpu = io.cpu()
    worker.register(iii_sdk::Registration{ id: "demo::hello", .. }, hello, cpu)
    let stop = std::Stop.on([std::Signal.Interrupt, std::Signal.Terminate], io)
    if worker.run(stop, io).error != null {
        panic("the engine refused the worker")
    }
}
```

`App` is your program's own value, given to every function through its worker. With the worker running:

```sh
iii call demo::hello name=Ada
```

The same program is in [`cmd/hello`](cmd/hello/main.kova): `kova run cmd/hello` in a checkout of this repository.

## Modules

| Import | What it has |
|---|---|
| `iii_sdk` | `Worker`, `Client`, `Session`, `Request`, `Action`, `Registration`, `Observation`, the hooks of observers, the engine's listings |
| `iii_sdk::streams` | `Reference`, `Input`, `Output`: pipes that go beside the calls, in chunks and messages |
| `iii_sdk::filter` | The filters of observers |
| `iii_sdk::http` | HTTP functions: where they are, how they are authorized, and what they are sent |
| `iii_sdk::queue`, `iii_sdk::connections`, `iii_sdk::updates` | The types the engine's own functions take and give |
| `iii_sdk::otel` | Traces, metrics, logs, snapshots of running spans |
| `iii_sdk::fx` | Effects and laws of functions, the limits of `III_FX`, `interface.json` |
| `iii_sdk::ws` | The WebSocket client under it all |
| `iii_sdk::fake` | An engine for your tests, in the test's own process |

Most programs need only `Worker`. The comment at the top of [`iii_sdk.kova`](src/iii_sdk.kova) shows how to take the
`Client` and the `Session` alone.

## Environment

| Variable | What it does |
|---|---|
| `III_WORKER_NAME` | The name of the worker, over the one in `Options` |
| `III_NAMESPACE` | The namespace of the worker, when `Options` gives none |
| `III_TOKEN` | Sent to the engine as a bearer token |
| `III_FX` | The limits of iii fx, over the ones in `Options` |
| `III_INTERFACE` | The file with the effects of the functions, in place of `interface.json` |

## What to know

- A function that opens a stream for writing has to end it with `close` or `abort`. Left open, its reader hears that the
  writer was lost.
- A function that panics ends the worker: Kova has no way to catch a panic. Answer with an `ErrorBody` instead.
- On a stop, the calls under way have 10 s to answer.
- Request and response schemas are written by hand, as JSON text in `Registration`.
- The effects of a worker are the word of its author (`self-declared`): `fx::check` doesn't read Kova yet. A tool that
  knows more says what it did in `fx::EarnedBy`, or as `earned_by` in `interface.json`, and the engine gives the grade
  from that.
- A function that only computes goes in with `register_pure`. It gets the call and nothing else, no `std::Io` and no
  worker, so the compiler of Kova has shown that it has no effects, and the engine gives it `confirmed`.
- JSON nests 64 levels deep at most.

## Development

```sh
kova check
kova test               # on a simulated clock and network; `--seed=N` gives another order of events
```

To try a change in another package before releasing it, run `kova add <path to sdk/packages/kova/iii>` there.

The filter and effects tests read the cases that all SDKs share, in [`sdk/fixtures`](../../../fixtures).

Kova installs a package only from the root of a repository, at the tag `v<version>`. So
[iii-hq/kova-sdk](https://github.com/iii-hq/kova-sdk) holds a copy of this folder. A release copies the folder there, with
the new `version` in `kova.toml`, and tags it `v<version>`. Changes are made here.

## License

[Apache 2.0](LICENSE)
