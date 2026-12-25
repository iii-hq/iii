# `worker_names` and `worker_name_prefixes` vectors

How an SDK that encodes an auth function's `AuthResult` (Go, Python, Rust) sends `worker_names` and
`worker_name_prefixes`. Each runs `vectors.json` unchanged:

- `auth_result`: the result to decode, as JSON.
- `sent`: what encoding it again sends for the two fields. A field that is missing here is left out,
  which skips its check. An empty list allows no name, so it must stay a list.

Node and the browser SDK have no encoder to test: they type `AuthResult` and send the object an auth
function returns as it is.
