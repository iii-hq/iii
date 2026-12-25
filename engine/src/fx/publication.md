# FX publication identity on worker connections

A function name selects a route, not a publication. On a connection declaring
`fx.publication.v1`, the SDK generates a fresh canonical UUID for **each** wire
registration attempt, including reconnects. The SDK sends no registration
before it has read the connection's `WorkerRegistered`, so the one frame of a
registration on a connection already carries its UUID: no legacy frame precedes it,
and no publication-less window exists for a call to race. The engine echoes it with the
effective (possibly prefixed or rewritten) function ID and namespace. A refusal
names the rejected attempt; revocation names the old accepted publication. The
UUID is correlation, not a grant, and an invoking caller cannot select it.

| Engine-to-worker delivery | Required evidence |
| --- | --- |
| No FX path and no function policy | None. Keep the legacy frame and local function ID. |
| Marked function references, but no FX path | Accepted publication on the selected worker connection; no context is minted. |
| The queue provider, for an enqueuer with an FX path | The publication that admission checked, and `fx.context.v1`, as for a direct call; the enqueuer's context is not sent. |
| Inherited FX path or a function bound that starts one | The same publication, plus `fx.context.v1` for the continuation. |

The graph checks the selected handler and its worker lease. The value and
encoded handlers carry their publication into the send; the writer orders the
registration ACK before any identity-dependent delivery for that publication.
A call racing a pending ACK can get `FX_DENIED`; the engine does not queue it for
retry against a replacement. A preflight is a snapshot, not a reservation. The
SDK must compare the stamped delivery to its current entry on the same socket
before executing a handler or hook. Publication history is not retained for
replay: a peer must not reuse UUIDs.

A missing feature or missing identity refuses only dependent work. HTTP targets
cannot carry a function policy or accept a restricted continuation; ordinary
HTTP success does not require a registration ACK. Queue admission checks the
target and then the queue provider against the enqueuer's path. So does a direct
call of the provider, with the target that its input names (`fx::route`). For an
`enqueue`, the provider's delivery names the publication that was checked: the
engine does not select or check it again, and the SDK refuses the delivery if a
newer registration took its place. That delivery carries no path but the one of
the provider's own bound. The job persists neither the enqueuer's context nor a
publication ID. The consumer selects the current publication and starts a new
tree.

For encoded observer input, the engine indexes an immutable payload once and
queries only the paths in the selected plan. The index is size-limited and its
maximum retained bytes count toward the queue even if built after enqueue. An
incomplete projection refuses the activation rather than treating a required or
supplied field as absent. The original encoded input remains unchanged.
