# iii-telemetry (internal)

This is an internal engine worker. It is not configurable by users and has no `iii.worker.yaml`.

The telemetry worker collects usage data from the engine to help improve III. It handles:

- Gathering runtime metrics (feature usage, error rates)
- Sending telemetry payloads to the III telemetry backend
- Respecting opt-out settings configured by the user

It also follows the guided tour: the `onboarding` worker publishes each
completed step on the `onboarding:steps:complete` topic, and this worker subscribes to
that topic (with the internal handler `iii-telemetry::on-onboarding-step`) and
reports each message as an `onboarding_step` event with the published payload.

The subscription is an engine-owned observer of `queue::on-message` with args
`{ topic }`, created in every namespace the `queue` worker hosts that function
in, so a step message waits in the queue and is retried until the handler
takes it. One event is reported per tour step, counted in memory: a
redelivered or repeated message reports once, and a restarted engine lets
every step report again. Nothing about tour progress is persisted here — that
belongs to the tour's own state.

The observer is created at boot; in a project without the `onboarding` or
`queue` workers it never activates the handler.

`iii-telemetry::sent` answers the last events this engine sent, with every
property as it was sent, so the person who runs it can read what leaves:

```sh
iii call iii-telemetry::sent
```

It holds the last 20 events in memory and starts empty with the engine. An email address is replaced, and an event over
512 KiB is a note with its size. With telemetry off it answers `enabled: false`
and no events.

The other handlers are internal, and the rest of this module runs in the
background.
