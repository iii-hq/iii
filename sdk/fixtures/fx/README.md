# FX invocation transport

`fx.context.v1` is a connection capability, not a permission. A worker declares it in `engine::workers::register`; the engine advertises it in `workerregistered.features`. A worker's optional `fx.allowed_effects` registration determines its own limit; the engine intersects it with any inherited path.

| Delivery | Wire behavior |
| --- | --- |
| Unrestricted, including an old SDK | No `fx_context` field. There is no new restriction on this basis. |
| Restricted, SDK supports the capability | The engine adds an opaque `fx_context` to `invokefunction`. A nested routed call returns this field on the same connection. Each new executor receives its own reference. |
| Restricted, SDK lacks the capability | The engine returns `FX_DENIED` before sending the invocation; the error identifies the required feature. |

The worker does not select its limits. The engine binds a reference to the delivery, its actual executor connection and its resolved namespace. The child may target a different namespace. A request ID correlates a caller's response; neither it, `caller.parent`, metadata nor `traceparent` proves that a restriction applies. A `void` sender does not wait for a response, but the engine still tracks its executor until completion. A stale or foreign reference does not become an unrestricted continuation. An omitted reference on a connection with live restricted deliveries is ambiguous; it does not select one of them. Never put a reference in logs, handler arguments, tracing headers or results.

Local calls do not need a new wire message. Supported SDKs keep the private context across local handler calls for the next routed hop. In Go, pass the handler's `context.Context`. Detached work must not assume the handler's delivery is still live. Local execution is not routed and is not an enforcement boundary. The engine checks restricted direct and `void` calls, and checks a queued call before admission. Dequeue starts a new tree. Observer creation checks every available endpoint and can stay pending for missing functions. An event fires under the creator's current limit, checked against the actual producer and the target before queueing and again before delivery, rather than inheriting the source's call context. An explicit call through an observer also preserves any restriction on the caller. An `observe` frame carries no delivery reference, so a connection handling a live restricted delivery cannot use it to install work outside that delivery. The engine refuses restricted routes through worker middleware or transports that cannot preserve the context instead of silently clearing it.

When an engine function forwards a restricted call to a worker, it creates a new delivery for the resolved destination. The child keeps the path, not the parent's reference. Preparing a stream in a handler's result may also require a child call to allocate a pipe. The reference belongs on that call, never in the result. A cancelled caller's FX binding is revoked independently of the executor's observation depth: an executing handler keeps its depth until its own completion or disconnection.

## Which publication can execute a delivery

On a socket negotiating `fx.publication.v1`, each registration attempt has a fresh `publication_id`. The engine echoes it with the effective function ID and namespace. A delivery with an FX path or a selected function policy carries the ID of the registration the engine actually evaluated. If the SDK has replaced it, the old delivery fails with `FX_DENIED` before a hook or handler starts; a new call is evaluated against the replacement. A publication ID is not an invocation ID, an inherited FX context, or permission to call the function. Ordinary legacy deliveries remain untagged. [`publication-v1.json`](publication-v1.json) distinguishes stale A, current B, a missing ID on a policy handler, and an ordinary delivery.

## Who can complete a routed call

Only the connection that received a worker delivery may complete it. This applies to both restricted and unrestricted calls, including legacy SDKs. A caller's own reply no longer ends its wait for another worker; a refused `observe.v2` reply from the caller is counted against the pending call's observers as `REPORTER_NOT_OWNER` without evaluating it. The real executor can still complete the call. This changes the handling of unexpected replies, not the format of existing invocation or error frames.

## Remote errors

An `invocationresult.error` can carry a `details` JSON **object**, in addition to `code`, `message` and optional `stacktrace`. Omit `details` for a legacy error. An explicitly empty `{}` is distinct from omission. Keys and nested values are diagnostic data, not policy or caller credentials. Rust code that constructs the public `ErrorBody` or `Error::Remote` with a literal must now specify `details: None` for a legacy error; exhaustive matches may use `..` when the additional field is not needed. Unrestricted JSON frames stay compatible. In Rust, a delivery hook that forwards the handler's error can return `Err(body.into())` for the `ErrorBody` supplied in `Call.handler_error`. A distinct error from the hook takes precedence even if its code and message match the handler's. External `Call` struct literals listing every field must supply `handler_error` (or use `..Call::default()`).

[`invocation-context-cases.json`](invocation-context-cases.json) provides distinct example references for two deliveries and a legacy frame with no reference. [`error-details-cases.json`](error-details-cases.json) covers omitted, empty and nested error details. Example references are test data, not active credentials.
