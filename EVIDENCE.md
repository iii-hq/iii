# Evidence: `iii cloud rollback` and `--env` for an API key of several environments

The `iii` CLI of branch `feat/cloud-rollback-and-env-keys` (commits `dff05bfe`, `e4fde4a6`, a debug
build, `iii 0.28.0-rc.4`) against a local iii cloud:

- Postgres 16 in a container (`p4cli-pg`, 127.0.0.1:47140, data in a Docker volume).
- The iii cloud control plane of the multi-environment keys branch (HEAD `27cf3120`, debug build),
  127.0.0.1:47141. It applied its migrations at boot.
- The API engine: `iii 0.27.1`, the version production runs, with `stack/engine.yaml` (a trusted
  listener for the control plane on 47142, and the public RBAC listener on 47143 with
  `control-plane::auth` and the middleware `control-plane::call`, exposing `cloud::*`).
- `stack/proxy.py` on 127.0.0.1:47144, one origin as the production ingress routes it:
  `/_iii/ws` to the RBAC listener at its root, everything else to the control plane.
  `III_CLOUD_URL=http://127.0.0.1:47144`.

Data: a team (Acme), a project `web` without a repository and its two environments `production`
and `staging` made with the HTTP API; an API key `pipeline` for both environments, permissions
`deploy` and `read`, made with `keys.create` and `environment_ids`. Deployments #1 to #7 were made by
`iii cloud deploy --env staging|production` with that key from `stack/app`. Every one stopped at
Build (the local stack has no BuildKit runner), so `stack/ready.sql` then marked them as a real
Build and Workers would have left them: Ready with images (#1, #3, #5, #6, #7), Ready without
images (#4), #2 left failed, #6 current in staging and #5, later #7, current in production. The
rollbacks (#8 to #11) were all made by the CLI.

`capture.sh` ran each command (on a pseudo-terminal when it answers the question) and wrote its
transcript to `transcripts/`, the token redacted; `render-all.sh` rendered them with `render.py`
into `html/` and took the screenshots with Playwright. The token is shown only as
`iii_bf672c5b1ccd46e0_<redacted>`.

## Images

| File | Caption |
| --- | --- |
| `01-two-environment-key.png` | With an API key for staging and production, `iii cloud whoami` lists both environments and says deploy and rollback take `--env`; `deploy` without `--env` and with `--env preview` (not one of the key's) are refused with exit 2, and `deploy --env staging` sends the folder and starts deployment #1. |
| `02-rollback-named-confirmed.png` | `iii cloud rollback 1 --env staging` on a terminal: the preview from iii cloud (target commit and subject, what is restored and not, the migrations not reverted, the queue, what the next CI deployment does), the question answered `y`, and rollback deployment #8 started. |
| `03-rollback-default-target-declined.png` | With no deployment named, the newest earlier deployment iii cloud accepts: #4 has no images, so it looks further back to #3 (uploaded code); answered `n`, nothing changes and it exits 1. In production the preview says it is a production environment (yellow on a terminal). |
| `04-rollback-ci-yes-wait.png` | In GitHub Actions (no terminal), `--yes` rolls production back to #5 without asking and `--wait` follows rollback #9 stage by stage, as `deploy --wait` does. The local stack has no BuildKit runner, so it fails at Build: a GitHub `::error::` annotation, the console link, exit 1. |
| `05-rollback-json.png` | `--yes --json`: stdout is the JSON of the rollback deployment (type `rollback`, `rollback_of` the target), the target and the URL; the preview lines go to stderr. |
| `06-rollback-refusals.png` | What the rollback refuses, each with exit 2 and nothing rolled back: no `--env` with a key of several environments, no terminal without `--yes`, `--json` without `--yes`, no earlier deployment, and iii cloud's own words for a target never Ready, the current one, one without images; a number another environment has, and an environment the key lacks. |
| `07-deployments-after.png` | The deployments table after these runs: #1 to #7 made by `iii cloud deploy` (then marked by `stack/ready.sql`), #8 to #11 the rollbacks the CLI started (type `rollback`, `rollback_of` the target), each stopped at Build by the local stack. |

## Notes

- **The engine is iii 0.27.1, not this branch's build.** With this branch's `iii` (0.28.0-rc.4) as
  the API engine, every CLI connection to the RBAC listener is closed at once: the engine answers
  `{"type":"registrationrejected","code":"FORBIDDEN","namespace":"default"}` and logs `auth function
  forbids infrastructure function 'engine::workers::register'`. iii cloud's `control-plane::auth`
  puts `engine::workers::register` in the `forbidden_functions` of every client session
  (`CLIENT_FORBIDDEN` in `crates/control-plane/src/functions.rs`), and the 0.28 engine refuses a
  session that may not call it at admission (`admission_rejection` in `engine/src/engine/mod.rs`).
  The 0.27.1 engine admits it. This branch's CLI against the 0.27.1 engine works, as every image
  shows. The API engine can't move to 0.28 until one of the two changes.
- **No BuildKit, no agent image.** The local control plane has no Build runner, so every deployment
  and rollback stops at Build ("No runner is registered for the Build stage."). `--wait` is shown
  following a rollback to that failure, not to Ready. A rollback to Ready, `needs_action` and the
  timeout (exit 4) are covered by the unit tests, with the fake iii cloud.
- **The environments were set `running` by SQL**, and their `environment.create` jobs marked done:
  without an agent image they stay `creating`, and a deployment's job waits behind theirs.
- **Exit 1 when the person answers no** ("Not rolled back: nothing changed."), as agreed.
- `06-rollback-refusals.png`, "No earlier deployment to roll back to.": production's current
  deployment was #5 then, with nothing Ready before it. #7 was made current after, for `04`.
- A session (`iii cloud login`) was not run here: sign-in needs Supabase. The session path of
  `rollback` is the one of `deploy` and is covered by the unit tests.
