# Trace vectors

Shared vectors for what a function records of a failed call on its own `execute` span when its
errors are kept out of its trace (`traceErrorDetails: false` in Node, `trace_error_details` in
Python and Rust, `TraceErrorDetails` in Go). **Every SDK runs the full set**, unchanged. Changing the
rule means changing this file first.

`error-details.json` holds `{ "note", "error", "expect" }` cases. A runner registers a function with
the option off and a handler that fails with `error`, as the SDK's own error type that carries a code
(`InvocationError`, or `Error::Remote` in Rust). It calls the function twice, routed by the engine and
in-process, and expects of both spans:

- `status`: an error status with this description.
- `exception`: the attributes of the span's one `exception` event, all of them.
- `output`: the JSON of the `iii.invocation.output` event's `iii.payload.json`, compared as a parsed
  value since the serializers differ in whitespace, and its `iii.payload.ok`.
- `caller`: the code and the message of the error the caller gets. Node's `InvocationError` puts
  `<code>: ` before its message, so its runner expects that on the in-process call's error.

The rule for `exception.type`: the error's code when the error is the SDK's own and carries one,
else the language's own name for the error's type: its `name` in Node, its class in Python, its type
(`%T`) in Go, and in Rust, where a handler fails with the SDK's own `Error`, the fixed name
`InvocationError`. An error of the application's own is named by its type even when it has a `code`
field, which can hold any text. The second half has no shared case, since those names differ: each
SDK's own tests hold it.
