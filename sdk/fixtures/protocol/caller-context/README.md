# `caller.context` vectors

What every SDK does with the `context` of a caller, which only the engine states. Each SDK runs
`vectors.json` unchanged. A case is a handler of `f`, invoked as `i-1`:

- `caller`: the `caller` of the `invokefunction` frame it received.
- `decoded`: the caller the handler reads. A `context` that is not an object is absent, and a
  `parent` never has one.
- `sent`: the `caller` of a call the handler makes, and of a report item for such a call. It never
  carries a `context`.
