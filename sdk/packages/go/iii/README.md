# iii Go SDK

Go SDK for the [iii engine](https://iii.dev).

[![Go Reference](https://pkg.go.dev/badge/github.com/iii-hq/iii/sdk/packages/go/iii.svg)](https://pkg.go.dev/github.com/iii-hq/iii/sdk/packages/go/iii)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)

## Install

```bash
go get github.com/iii-hq/iii/sdk/packages/go/iii
```

Requires Go 1.26 or later.

## Hello World

```go
package main

import (
	"context"
	"encoding/json"
	"log"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

func main() {
	client := iii.RegisterWorker("ws://localhost:49134")

	client.RegisterFunction("hello::greet", func(ctx context.Context, data json.RawMessage) (any, error) {
		var in struct {
			Name string `json:"name"`
		}
		if err := json.Unmarshal(data, &in); err != nil {
			return nil, err
		}
		return map[string]string{"message": "Hello, " + in.Name + "!"}, nil
	})

	if err := client.Connect(context.Background()); err != nil {
		log.Fatal(err)
	}

	result, err := client.Call(context.Background(), iii.CallRequest{
		FunctionID: "hello::greet",
		Payload:    json.RawMessage(`{"name":"world"}`),
	})
	if err != nil {
		log.Fatal(err)
	}
	log.Printf("%s", result)
}
```

A complete, runnable version is in the [`iii-example`](../iii-example) module.

## API

| Operation | Signature | Description |
| --- | --- | --- |
| Initialize | `iii.RegisterWorker(url, opts...)` | Create a client and connect to the engine. Returns a `*Client` |
| Register function | `client.RegisterFunction(id, handler, opts...)` | Register a function that can be called by id and observed |
| Register function (typed) | `iii.RegisterFunctionTyped[Req, Resp](client, id, handler, opts...)` | Register a function with request and response schemas inferred from the types |
| Define function | `iii.Fn(handler, opts...)` | Define a typed function at package level; its id is `<worker name>::<handler name>`, or `FunctionID`. Every client of the process registers it |
| Call (await) | `client.Call(ctx, iii.CallRequest{FunctionID, Payload})` | Call a function and wait for the result |
| Call (fire-and-forget) | `client.Call(ctx, iii.CallRequest{..., Action: iii.VoidAction()})` | Call without waiting |
| Call (enqueue) | `client.Call(ctx, iii.CallRequest{..., Action: iii.EnqueueAction("queue")})` | Route the call through a named queue |
| Observe | `client.Observe(iii.Source{FunctionID, Args, Filters}, target, opts...)` | Call `target` on every matching call of a function |
| Observer hooks | `OnObserverAddedFor`, `OnObserverRemovedFor`, `OnObservationMatchFor`, `OnObservationDeliverFor` | Change what observing a function this worker hosts means |
| Call through an observer | `client.Call(ctx, iii.CallRequest{Observer: obs, Payload: payload})` | Run an observer's target from a deliver hook |
| Current invocation | `iii.InvocationFromContext(ctx)` | The invocation the running handler serves (caller, activation) |
| Current client | `iii.CurrentClient(ctx)` | The client of the handler of ctx, else the only client of the process |
| Stream bytes to a function | `iii.InputStreamFromReader(r)`, `iii.InputStreamFromBytes(b)` in a payload or result | The other side reads them as an `*iii.InputStream` |
| Take a function's bytes | `iii.OutputStreamToWriter(w)` in a payload | The function writes an `*iii.OutputStream`; the call returns once `w` got the whole stream |
| Pipe | `client.Pipe(ctx)` | Both ends of an engine pipe, for the cases a stream value does not cover |
| Shut down | `client.Shutdown(ctx)` | Stop gracefully: flush reports and telemetry, cancel pending calls, close the socket |

### Registering Functions

```go
client.RegisterFunction("orders::create", func(ctx context.Context, data json.RawMessage) (any, error) {
	var in struct {
		Body struct {
			Item string `json:"item"`
		} `json:"body"`
	}
	if err := json.Unmarshal(data, &in); err != nil {
		return nil, err
	}
	return map[string]any{"status_code": 201, "body": map[string]string{"id": "123", "item": in.Body.Item}}, nil
})
```

The handler's return value is what the function's observers observe.

`iii.Fn` defines a function at package level, before the client exists. Its id is
the `name` of the worker's `iii.worker.yaml`, `::`, and the handler's name, here
`orders::create`; set `FunctionID` in the options to choose it. The schemas come from
the types:

```go
func create(ctx context.Context, req CreateOrder) (Order, error) { ... }

var _ = iii.Fn(create, iii.RegisterFunctionOptions{Description: "Create an order"})
```

A function whose input or output is a person's own data can keep it off its
own `execute` span. By default the SDK records every call's input and output as
events on the call's `execute` span (`III_DISABLE_TRACE_PAYLOADS=1` turns that
off for the whole process). `TracePayloads: &off` turns it off for one
function, and `TracePayloadsWhen` decides per call from its input, before the
handler runs:

```go
off := false
client.RegisterFunction("notes::read", readNote, iii.RegisterFunctionOptions{TracePayloads: &off})
client.RegisterFunction("store::query", query, iii.RegisterFunctionOptions{
	TracePayloadsWhen: func(input json.RawMessage) bool {
		var in struct {
			DB string `json:"db"`
		}
		return json.Unmarshal(input, &in) == nil && in.DB == "public"
	},
})
```

This covers the function's own span. Observers that capture its calls and
callers that pass its result on record what they receive under their own
settings (`Observable: &off` refuses observers), and a failed call's error
message, which can quote the input, is still recorded. Set one of the two
options, not both.

`TraceErrorDetails: &off` keeps that error text out too. The span of a failed
call still ends with an error status and an `exception` event with the
`exception.type` (the error's code when it carries one, as an `*InvocationError`
does, else its Go type), but without the message and the stacktrace, and what
the SDK logs of the failure names only the code the caller gets. The caller gets
the whole error, and records it under its own settings, as does an observer that
captures it:

```go
client.RegisterFunction("login::verify-code", verifyCode, iii.RegisterFunctionOptions{
	TracePayloads:     &off,
	TraceErrorDetails: &off,
})
```

### Calling Functions

```go
result, err := client.Call(ctx, iii.CallRequest{
	FunctionID: "orders::create",
	Payload:    json.RawMessage(`{"body":{"item":"widget"}}`),
})

client.Call(ctx, iii.CallRequest{
	FunctionID: "analytics::track",
	Payload:    json.RawMessage(`{"event":"page_view"}`),
	Action:     iii.VoidAction(),
})
```

A call to a function this worker registered itself runs in-process once the
engine confirmed it (no frames on the wire unless someone observes it). Pass
`Dispatch: iii.DispatchRemote` to go through the engine anyway, or register the
function with `LocalDispatch: &off` (`off := false`).

### Observing Functions

The target is a registered function; it receives the `iii.Observed` envelope
(`input`, `output` or `error`, `caller`, ...).

```go
client.RegisterFunction("alerts::big-order", func(ctx context.Context, data json.RawMessage) (any, error) {
	var ev iii.Observed
	_ = json.Unmarshal(data, &ev)
	return nil, notify(ev.Input, ev.Output)
})

// every successful call
client.ObserveFunction("orders::create", "search::reindex-order")

// only large orders
observer, err := client.Observe(iii.Source{
	FunctionID: "orders::create",
	Filters:    iii.Filters{"input.body.total": iii.Op{"$gte": 500}},
}, "alerts::big-order")
if err == nil {
	err = observer.Ready(ctx)
}
// later
_ = observer.Dispose(ctx)
```

Filters are evaluated where the call is. The engine evaluates them for every
call it routes, holding the call's input, caller and metadata and the
answer's output or error. The SDK evaluates them for the calls a worker makes
to its own functions in-process, which the engine never sees, and matches
each call through an index of the filters' `$eq` and `$in` conditions: with
1,000 observers that each filter on their own `input.tenant`, a call
evaluates one filter.

### Hosting Observable Functions

The worker that hosts a function decides what observing it means with four
hooks, each overriding a default:

| Hook | Default |
| --- | --- |
| `OnObserverAddedFor(id, hook)` | accept the observer |
| `OnObserverRemovedFor(id, hook)` | stop delivering to it and forget it |
| `OnObservationMatchFor(id, match)` | every observer wants every call |
| `OnObservationDeliverFor(id, hook)` | run every matching observer whose filters match the call; return the handler's value |

`OnObserverAdded` and `OnObserverRemoved` can be set for every function the
worker hosts, or for one function by id or on its `FunctionRef`.
`OnObservationMatch` and `OnObservationDeliver` are set per function. Each method
returns its receiver, and `nil` removes a hook.

An event source returns the event it is called with. `ArgsFormat` describes
the `args` its observers pass, and `Private: true` lets only this worker call
it:

```go
client.OnObserverAddedFor("inventory::on-row-changed", func(ctx context.Context, obs *iii.Observer) error {
	table, _ := obs.Args["table"].(string)
	if !db.HasTable(table) {
		return iii.ObserveRejection("UNKNOWN_TABLE", "no such table")
	}
	return changeFeed.Retain(table)
})
client.OnObserverRemovedFor("inventory::on-row-changed", func(ctx context.Context, obs *iii.Observer) {
	table, _ := obs.Args["table"].(string)
	changeFeed.Release(table)
})
// each change reaches the observers of its table
client.OnObservationMatchFor("inventory::on-row-changed", iii.MatchFunc(func(obs *iii.Observer, call *iii.Call) bool {
	var change struct{ Table string `json:"table"` }
	_ = json.Unmarshal(call.Input, &change)
	return obs.Args["table"] == change.Table
}))

client.RegisterFunction("inventory::on-row-changed", iii.Identity, iii.FunctionOptions{
	ArgsFormat: json.RawMessage(`{"type":"object","required":["table"],"properties":{"table":{"type":"string"}}}`),
	Private:    true,
})

// a consumer
client.Observe(iii.Source{FunctionID: "inventory::on-row-changed", Args: iii.Args{"table": "orders"}}, "orders::project")
```

With many observers, match by keys instead: the SDK keeps an index, one
lookup per key whatever the number of observers.

```go
client.OnObservationMatchFor("database::on-row-changed", iii.MatchKeys(
	func(obs *iii.Observer) []string { // what this observer listens for
		return []string{fmt.Sprint(obs.Args["table"], "|", obs.Args["op"])}
	},
	func(call *iii.Call) []string { // what this call is
		var change struct{ Table, Op string }
		_ = json.Unmarshal(call.Input, &change)
		return []string{change.Table + "|" + change.Op}
	},
))
```

A deliver hook delivers each call itself: it receives the call and the
observers that matched it, and what it returns is what the function's caller
gets back:

```go
client.OnObservationDeliverFor("http::on-request", func(ctx context.Context, call *iii.Call, observers []*iii.Observer) (any, error) {
	route := routes.Match(call.Input)
	if route == nil {
		return map[string]int{"status_code": 404}, nil
	}
	if !route.Obs.Matches(call) {
		return map[string]int{"status_code": 422}, nil
	}
	return client.Call(ctx, iii.CallRequest{Observer: route.Obs, Payload: call.Input})
})
```

To send one observer something of its own, such as its initial state, call
through that observer once `obs.Accepted` returns nil. The call runs that
observer's target alone, with the payload as given:

```go
client.OnObserverAddedFor("tmux::on-changed", func(_ context.Context, obs *iii.Observer) error {
	go func() {
		if obs.Accepted(context.Background()) != nil {
			return // a rejected observer gets nothing
		}
		_, _ = client.Call(context.Background(), iii.CallRequest{
			Observer: obs, Payload: stateFor(obs.Args), Action: iii.VoidAction(),
		})
	}()
	return nil
})
```

A worker's own call to its private function passes the input and the result
by reference: the handler and the hooks treat both as read-only.

A function that sets `ArgsFormat`, `Private: true`, `Observable: &off`, an
`OnObservationMatch` hook or an `OnObservationDeliver` hook needs an engine that
advertises `observe.v2`; against an older engine it stays unregistered, and the
SDK logs `UNSUPPORTED` once for it.

### Streaming Data

For bulk or streaming data, put a stream in the payload instead of passing everything
through a single invocation result. An `*iii.InputStream` is bytes the other side reads; an
`*iii.OutputStream` is where it writes. The SDK makes the engine pipes and moves the bytes.

```go
// Caller: send a file, and take the converted one.
src, _ := os.Open("report.csv")
dst, _ := os.Create("report.pdf")
payload, _ := json.Marshal(map[string]any{
	"body": iii.InputStreamFromReader(src), // read when the function reads it
	"out":  iii.OutputStreamToWriter(dst),  // the call returns once dst got the whole stream
})
_, err := client.Call(ctx, iii.CallRequest{FunctionID: "files::convert", Payload: payload})

// Function: the fields unmarshal to streams.
type convertArgs struct {
	Body *iii.InputStream  `json:"body"`
	Out  *iii.OutputStream `json:"out"`
}
client.RegisterFunction("files::convert", func(ctx context.Context, data json.RawMessage) (any, error) {
	var args convertArgs
	if err := json.Unmarshal(data, &args); err != nil {
		return nil, err
	}
	csv, err := args.Body.ReadAll(ctx) // or io.Copy, Lines, Messages, Frames
	if err != nil {
		return nil, err
	}
	return nil, args.Out.Write(ctx, toPDF(csv)) // closed when the handler returns
})
```

Bytes travel as binary frames (`Write`, `Read`) and messages as JSON text frames (`Send`,
`Messages`). When a handler returns, the SDK ends the streams it received: an
`OutputStream` it used is closed on success and aborted on failure (`KeepOpen` keeps it
open), and an `InputStream` it started reading is cancelled. A reader of an aborted stream
gets an `*iii.InvocationError` with code `iii.CodeStreamAborted`, never a short stream that
looks whole. A stream has one reader and is sent once (`iii.CodeStreamInUse`), a write after
the end fails with `iii.CodeStreamClosed`, and an enqueued call refuses streams
(`iii.CodeStreamNotAllowed`). See https://iii.dev/docs/creating-workers/streaming.

## Resources

- [Documentation](https://iii.dev/docs)
- [iii Engine](https://github.com/iii-hq/iii)
- [Examples](https://github.com/iii-hq/iii-examples)
