# subscribe

The iii.dev email signup API, deployed on iii Cloud, with double opt-in. Two functions, each bound
to a `POST` route by observing the http worker's `http::on-request` (iii 0.26), both posted to by
iii.dev pages:

1. `subscribe::create`, `POST /api/subscribe` with `{"email": "...", "source": "website"}`:
   - Already subscribed: nothing changes and nothing is sent.
   - Otherwise: emails a confirmation link (template `RESEND_CONFIRM_TEMPLATE_ID`, which reads it
     from `{{{CONFIRM_URL}}}`): `SITE_URL/subscribe-confirm#token=…`. Nothing is stored yet, so a
     typo or someone else's address never reaches the list.
2. `subscribe::confirm`, `POST /api/subscribe/confirm` with `{"token": "..."}`, from the Confirm
   button of that page:
   - A good token: sends the welcome (`RESEND_TEMPLATE_ID`, once per address via
     `Idempotency-Key`) and creates the contact in its source's segment. The page then goes to
     `/subscribed`.
   - A bad, altered or expired token is a 400 `invalid_link`; the page goes to
     `/subscribe-expired`, which asks for the email again.

A button, not the link, confirms: mail scanners that open every link in an email can't subscribe
anyone. The token rides after `#`, so it never reaches a server or CDN log.

The token is the pending signup (address, source, expiry, and whether it was sent to an
unsubscribed address) encrypted and authenticated with AES-256-GCM, under a key that is HMAC-SHA256
of a fixed label under `RESEND_API_KEY`. It hides the address, can't be forged or altered, and
expires after 3 days, so no database holds pending signups. The key derivation is one-way: a token
reveals nothing about the API key, and a new API key retires every link sent before it. Only a link
sent while an address was unsubscribed can re-subscribe it, so the link of a first signup can't
bring back someone who unsubscribed later.

An `Origin` header that is present must be an iii.dev origin (`ALLOWED_ORIGINS`), on both routes.
`subscribe` also accepts a request with no `Origin` at all: a server-to-server caller sends none,
such as ade's worker (`{"email": "...", "source": "ade"}`). Its confirmation link still opens
iii.dev, and `confirm` requires an allowed `Origin`. `Origin` is easy to forge from a
script, so at most `MAX_EMAILS_PER_MINUTE` (default 20, per replica) confirmation emails go out per
minute. `subscribe` answers `{"ok": true}` whether or not the address was already on the list, a
400 for an invalid email or source, a 403 for another origin, a 429 past the cap, or a 502 when
Resend fails (logged).

## Sources and segments

A body may name its `source` (`{"email": "...", "source": "ade"}`); without one it is `website`.
`RESEND_SEGMENTS` maps each source to the Resend segment its contacts join
(`website=bf68b570-…,ade=<segment id>`). A source it doesn't list gets a 400 `invalid_source`, so a
caller can never pick a segment by ID. A contact joins the segment of the source it first confirmed
from; signing up again from another source changes nothing, since joining another segment would
need its own consent.

## iii Cloud beta waitlist

The same worker runs the waitlist of [iii.dev/cloud-beta](https://iii.dev/cloud-beta)
(`workers/subscribe/cloud-beta.ts`), with the same double opt-in, token scheme and per-minute cap
(its own token label, so a link from one flow never opens the other):

1. `cloud-beta::join`, `POST /api/subscribe/cloud-beta` with
   `{"name": "Ada Lovelace", "email": "..."}`. `name` is the full name and optional: its first word
   becomes Resend's `first_name` and the rest `last_name`; without one, the contact has no name and
   both emails open "Hey there,":
   - Already in the beta segment: nothing is sent.
   - Otherwise: emails a confirmation link (template `CLOUD_BETA_CONFIRM_TEMPLATE_ID`, which reads it from `{{{CONFIRM_URL}}}`):
     `SITE_URL/cloud-beta-confirm#token=…`. The token seals the address and the name; nothing is
     stored. The address isn't proved yet, so `{{{NAME}}}` is the first name only when it is a
     plain one (letters, an apostrophe, at most one hyphen, up to 24 characters), else `there`.
2. `cloud-beta::confirm`, `POST /api/subscribe/cloud-beta/confirm` with `{"token": "..."}`, from the
   Confirm button of that page: sends the thank-you (template `CLOUD_BETA_TEMPLATE_ID`, greeting
   `{{{NAME}}}`, HTML-escaped, once per address via `Idempotency-Key`), then creates the contact in
   the `CLOUD_BETA_SEGMENT_ID` segment. A contact Resend already has (an updates subscriber) is added
   to the segment instead, with a missing first or last name filled in (never overwritten).

Unlike the updates list, an existing contact can still join: only membership of the beta segment
means "already joined". An address that unsubscribed from iii's emails stays unsubscribed: the beta
signup doesn't re-enable the updates it turned off, so broadcasts to the beta segment skip it (send
its invite as a one-off email). Both routes require an allowed `Origin`: the form is the only caller.
A name, when given, is up to 100 characters without `<`, `>`, control characters or `://`.

The routes exist only when `CLOUD_BETA_SEGMENT_ID` is set, so a missing beta setting never stops the
updates signup. They sit under `/api/subscribe`, so CloudFront's existing `/api/subscribe*` behavior
already proxies them; no infrastructure change.

### Resend setup

The "iii Cloud beta" segment and both templates live in Resend, not in this repository; edit and
publish the templates there. Their IDs are in `worker-compose.yaml`. A template must keep the
variable the worker sends it:

| Template | Variable |
| --- | --- |
| Confirmation (`CLOUD_BETA_CONFIRM_TEMPLATE_ID`) | `CONFIRM_URL`, the link to confirm; `NAME`, the first name or `there` |
| Thank-you (`CLOUD_BETA_TEMPLATE_ID`) | `NAME`, the first name or `there` |

## Configuration

Set in `worker-compose.yaml`, except the key:

| Variable             | Where                                  |
| -------------------- | -------------------------------------- |
| `RESEND_API_KEY`     | iii Cloud secret (full-access key)     |
| `RESEND_SEGMENTS`    | `worker-compose.yaml`                  |
| `RESEND_TEMPLATE_ID` | `worker-compose.yaml`                  |
| `RESEND_FROM`        | `worker-compose.yaml`                  |
| `RESEND_SUBJECT`     | `worker-compose.yaml`                  |
| `RESEND_CONFIRM_TEMPLATE_ID` | `worker-compose.yaml` (template ID or alias) |
| `RESEND_CONFIRM_SUBJECT` | `worker-compose.yaml`              |
| `SITE_URL`           | `worker-compose.yaml` (default `https://iii.dev`) |
| `ALLOWED_ORIGINS`    | `worker-compose.yaml`                  |
| `MAX_EMAILS_PER_MINUTE` | Optional, default 20                |
| `CLOUD_BETA_SEGMENT_ID` | `worker-compose.yaml` (beta routes are off without it) |
| `CLOUD_BETA_CONFIRM_TEMPLATE_ID` | `worker-compose.yaml` (Resend template ID) |
| `CLOUD_BETA_CONFIRM_SUBJECT` | `worker-compose.yaml`              |
| `CLOUD_BETA_TEMPLATE_ID` | `worker-compose.yaml` (Resend template ID) |
| `CLOUD_BETA_SUBJECT` | `worker-compose.yaml`                  |

## Develop

Bun, not pnpm: the worker is deployed on its own, so it keeps its own `package.json` and
`bun.lock` in `workers/subscribe/`, outside the pnpm workspace. Its start command installs from
that lockfile before running, both on iii Cloud and in a local compose VM (which sees only the
worker's directory).

```bash
cd workers/subscribe && bun install && bun test
RESEND_API_KEY=re_... iii compose --up   # from services/subscribe: engine + http worker + this worker
```

## Deploy

iii Cloud project on `iii-hq/iii`, environment `production`: branch `main`, root directory
`services/subscribe`, secret `RESEND_API_KEY`. A push that changes this directory deploys it.
iii.dev reaches it through CloudFront, which proxies `iii.dev/api/subscribe*` (all four routes) to the
environment's address.
