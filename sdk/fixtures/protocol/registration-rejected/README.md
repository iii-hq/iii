# `registrationrejected` vectors

What every SDK does with a refused registration, for each code the engine sends. Each SDK runs
`vectors.json` unchanged. A case is one frame, received by a connected worker:

- `frame`: the `registrationrejected` frame.
- `fatal`: whether the SDK stops the worker and keeps the error as its fatal error. Otherwise only
  the named function is refused and there is no fatal error.
- `refusal`: for a refusal by the session's permissions, what the fatal error says after "this
  session may not". `null` when it says no such thing.

The fatal error names the owner exactly when `owner_worker_id` is not empty. The rest of its wording
is each SDK's own.
