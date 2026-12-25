# `worker_names` vectors

How an SDK that encodes an auth function's `AuthResult` (Go, Python, Rust) sends `worker_names`. Each
runs `vectors.json` unchanged:

- `auth_result`: the result to decode, as JSON.
- `sent`: what encoding it again sends for `worker_names`. An empty object means the field is left
  out, which allows any name. An empty list allows none, so it must stay a list.

Node and the browser SDK have no encoder to test: they type `AuthResult` and send the object an auth
function returns as it is.
