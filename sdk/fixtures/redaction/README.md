# Payload redaction vectors

Shared vectors for the credentials that payload redaction finds inside URL string values of a
recorded invocation payload (`iii.payload.json`). **Every implementation runs the full set**: the
engine (`engine/src/workers/observability/redaction.rs`, on the payload's JSON text) and the Node,
Python, Rust and Go SDKs (`redact`, on the value before it is serialized). Changing the rule means
changing this file first.

`url-credentials.json` holds `{ "note", "value", "expect" }` cases. A runner redacts
`{"headers":{"location":value},"links":[value]}` and expects the same shape with `expect` in both
places, then redacts that result and expects it unchanged.

The rule: a string value is read as a URL when, past any leading ASCII whitespace (space, tab, LF,
FF, CR) and one `<`, it starts with a chain of schemes and `://` (`https://`,
`jdbc:postgresql://`; a scheme is a letter followed by letters, digits, `+`, `-` or `.`, and
schemes are joined by `:`), with `//`, or with `/`. The first two have an authority; a single
leading `/` starts a path, which has none. The URL ends before trailing ASCII whitespace or, after
a `<`, at the last `>`. What lies outside it (the whitespace, the `<` and `>`) is kept, and so is a
string with anything else before the URL: text such as `see https://…` or an HTML attribute is not
read. `mailto:` and `urn:` values have no `://` and are not URLs here.

- In `scheme://user:password@host` (or `//user:password@host`), the password becomes `[REDACTED]`
  and the user is kept. A userinfo without a `:` (`scheme://user@host`) becomes `[REDACTED]` as a
  whole, since a token is often sent as the user name (GitHub PATs, CI clone URLs). The authority
  ends at the first `/`, `?` or `#`, and the userinfo at its last `@`.
- The query runs from the first `?` that comes before the first `#` to that `#`, in `&`-separated
  `name=value` pairs.
- The fragment, after the first `#`, is read as `name=value` pairs separated by `&`, `?` or `#`.
  That covers OAuth implicit-flow redirects (`#access_token=…&token_type=bearer`), hash routes
  with a query (`#/reset-password?token=…`, whose `/reset-password` part is no pair) and an OAuth
  redirect to a hash route (`#/callback#access_token=…`). An anchor (`#section-2`) or a route
  (`#/settings`) has no `=` and is kept as it is. A raw `?` or `#` therefore ends a fragment value
  (`#next=/home?tab=1` reads `tab=1` as a pair of its own); the tokens that end up in a URL hold
  neither unencoded.
- Each query or fragment pair whose name is sensitive has its value replaced by `[REDACTED]`; the
  name is kept as written. To be classified, a name is percent-decoded (`to%6Ben` is `token`; a `%`
  that does not start a `%XX` escape stays as it is, and `+` is left alone). The decoded name is
  sensitive under the engine's key rule, which every implementation applies to parameter names:
  stripped to ASCII letters and digits and lowercased, it ends in `token` or contains `password`,
  `passwd`, `secret`, `credential`, `authorization`, `apikey`, `privatekey`, `bearer`, `cookie`,
  `signature`, `accesstoken`, `refreshtoken`, `authtoken` or `accesskey` (so `idToken` and
  `secret_access_key` are sensitive and `max_tokens` is not). It is also sensitive when it is one of
  `token`, `sig`, `signature`, `policy`, `key-pair-id`, `awsaccesskeyid`, `x-amz-signature`,
  `x-amz-credential`, `x-amz-security-token`, `x-goog-signature`, `x-goog-credential`, `pwd`,
  `pass` or `auth`, in any ASCII case. These last three match whole names only, so `passage`,
  `pass_count`, `author` and `authority` are kept. Generic names such as `key`, `code` and `jwt`
  are left out on purpose: they name too many things that are not credentials.
- Case is folded for ASCII letters only, in every implementation: `Key-Pair-Id` spelled with the
  Kelvin sign (U+212A) in place of the `K` is not `key-pair-id`, though Unicode lowercases that
  sign to `k`.
- Empty values and values that are already `[REDACTED]` are kept, so the rule is idempotent.
  Everything else (scheme, host, path, other parameters, their order, anchors) is kept byte for
  byte.

The placeholder is not percent-encoded: it is the same `[REDACTED]` as everywhere else in a
recorded payload. The SDKs keep their older key rule for object keys; for URL parameter names they
all use the engine's.

What only the engine sees, the JSON text of a payload, is tested in the engine: strings with
escapes (`\u003f` for `?`, `\u0023` for `#`, `\u003c` for `<`, `\n` before the URL, `\/` for `/`),
and payloads truncated inside a URL. A string cut inside the authority of a URL is replaced whole,
since the `@` of a userinfo may be what was cut off.
