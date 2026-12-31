# CI/CD Workflows

## Overview

The workflows are organized into two categories:

- **Top-level workflows** — triggered by events (push, PR, tag, manual dispatch)
- **Reusable workflows** — prefixed with `_`, called by top-level workflows via `workflow_call`

```text
                ┌──────────────┐
                │  create-tag  │  (manual dispatch)
                └──────┬───────┘
                       │ creates git tag
                       ▼
        ┌──────────────────────────────┐
        │      Tag push triggers       │
        ├──────────────────────────────┤
        │  iii/v*                      │
        ▼                              │
   release-iii                         │
        │                              │
        │   ┌──────────────────┐       │
        │   │  _npm.yml        │       │
        │   │  _py.yml         │       │
        │   │  _rust-cargo.yml │       │
        │   │  _rust-binary.yml│       │
        │   │  _homebrew.yml   │       │
        │   └──────────────────┘       │
        │     (reusable workflows)     │
        └──────────────────────────────┘

   ci.yml ◄── push to main / PRs
   docker-engine.yml ◄── called by release-iii / manual
   license-check.yml ◄── push to main / PRs
   supply-chain.yml ◄── push to main / PRs / weekly schedule
   checklist-checker.yml ◄── PR license agreement / comments
   fx-release-proof.yml ◄── manual dispatch / push to fx-release-proof/**

   alpha-release ◄── manual dispatch from a feature branch
        │  bumps + tags iii-alpha/v* (isolated; never touches main)
        ▼
        ├─► sdk-node (pnpm) / _py / _rust-cargo / _go   (SDK packages)
        ├─► _rust-binary.yml                             (iii engine binary → iii-alpha prerelease)
        ├─► _publish-engine-registry                     (iii executable + installer → `alpha` registry tag)
        └─► _publish-engine-workers / -skills            (builtin workers → `alpha` registry tag)
```

---

## Top-Level Workflows

### `ci.yml` — Continuous Integration

**Triggers:** push to `main`, pull requests to `main`, manual dispatch

Runs the full test suite across the monorepo. Cancels in-progress runs for PRs.

| Job | Depends On | What it does |
|-----|-----------|--------------|
| `changes` | — | Detects changed paths (engine/crates/Cargo) for scoping downstream jobs |
| `engine-build` | — | Builds debug `iii` with all features, uploads `iii-binary` artifact (critical path) |
| `engine-coverage` | `changes` | Tests `iii` and `iii-sandbox-contract` with `--all-features` under `cargo llvm-cov`. PRs: only when engine paths change. Push/dispatch: always |
| `engine-benches` | — | `cargo bench --benches --no-run` to verify benches compile |
| `engine-fmt` | — | `cargo fmt --all -- --check` |
| `unused-deps-rust` | — | `cargo shear` over the Rust workspace. Warning only (see below) |
| `unused-deps-node` | — | knip over the pnpm workspace (`knip.jsonc`). Warning only |
| `unused-deps-python` | — | deptry in each uv project's locked environment (the `dev` extra counts as development dependencies). Warning only |
| `unused-deps-go` | — | `go mod tidy -diff` in each Go module except `testdata/`. Warning only |
| `engine-build-matrix` | — | Cross-platform build validation (macOS, Windows, Linux, musl) |
| `fx-generate-e2e-linux` | — | Steps 1 to 4 of `engine/tests/fx_generate_e2e.rs` on the host, with iii-hq/workers `feat/effects` checked out and `III_FX_E2E_REQUIRED=1` (a missing input fails, not skips) |
| `sdk-node-ci` | `engine-build` | Build + test `@iii-dev/helpers`, type check, build, start engines, run `iii-sdk` tests |
| `sdk-node-browser-ci` | `engine-build` | Type check, build, unit tests, start engine, run `iii-browser-sdk` integration tests |
| `sdk-python-ci` | `engine-build` | Lint (ruff), type check (mypy), start engine, run pytest. Matrix: Python 3.10/3.11/3.12 |
| `sdk-rust-ci` | `engine-build` | Fmt, clippy and tests for `iii-sdk`, `iii-helpers`, `iii-observability`, `iii-filter` against a live engine |
| `sdk-go-ci` | `engine-build` | gofmt, vet, race unit tests, start engine, run `-tags integration` tests |
| `sdk-kova-ci` | — | `kova test` on a simulated clock and network |
| `sdk-blood-ci` | — | `blood test` on real sockets |

The Node, browser, Python, Rust and Go SDK tests download the engine binary artifact and start a live engine instance from the committed `sdk/fixtures` configurations before running.

The `unused-deps-*` jobs never fail: `.github/scripts/unused_deps.py` turns every unused (or misplaced) dependency into a warning annotation on its manifest line, and a check that cannot run into one warning. Keep an intentional dependency in the tool's ignore list: `ignored` under `[package.metadata.cargo-shear]` / `[workspace.metadata.cargo-shear]`, `ignoreDependencies` in `knip.jsonc`, or `[tool.deptry]` in the project's `pyproject.toml`.

Every `cargo build|test|clippy|bench|nextest` invocation in CI passes `--locked`, so the committed `Cargo.lock` is what gets tested; the Makefile targets omit it for local use.

---

### `create-tag.yml` — Version Bump & Tag Creation

**Triggers:** manual dispatch only

Entry point for stable and RC releases. Provides a form with:

| Input | Options |
|-------|---------|
| `target` | `iii` |
| `bump` | `patch`, `minor`, `major`, `none` (ignored with a nonempty override) |
| `prerelease` | `none`, `rc` |
| `version_override` | Exact version, e.g. `0.25.0-rc.1`; required outside `main` (`X.Y.N` or `X.Y.N-rc.M` on `release/X.Y.x`); blank on `main` keeps automatic calculation |
| `dry_run` | boolean |

**What it does:**

1. Validates the selected source is a branch and all required manifests exist. Stable releases require `main` or a `release/MAJOR.MINOR.x` maintenance branch (see [Patch release from a maintenance branch](#patch-release-from-a-maintenance-branch)); other branches require `prerelease=rc` and an explicit `version_override`
2. Reads the current version from the canonical manifest
3. Calculates the next version, or validates and uses `version_override` when supplied; dry-run suffixes are applied afterward
4. **Stable releases from `main` only** — validates docs are ready (`pin_docs.py validate`): `docs/docs.json` must have a `Next` block and the `docs/next/` folder must be non-empty (stable releases pull their docs from `docs/next/`). If not, the workflow posts a Slack alert and aborts **before** bumping or tagging. Runs even on dry runs.
5. Converts to PEP 440 format for Python packages (e.g., `1.0.0-alpha.1` becomes `1.0.0a1`)
6. Updates all manifest files in lockstep (Cargo.toml, package.json, pyproject.toml)
7. Updates docs from `docs/next/` on stable releases from `main` (`pin_docs.py rotate`, which dispatches on the version):
   - **minor/major** — rotates: archives the old Latest into `docs/OLD-MINOR-0/` (its `Latest` block becomes archived), promotes `docs/next/` into the root as a new `Latest` block labeled with the **tag version** (the official version comes from the tag and can be anything), relabels the `Next` block to `MINOR + 1` (reusing the `docs/next/` folder), and reorders the dropdown (Next, Latest, archived newest-first — Mintlify's own ordering does not work).
   - **patch** — syncs in place: replaces the root content with `docs/next/`. No archive, no `Next` bump, no version-block changes — it just refreshes the current Latest's docs.
   - **release candidates** (`rc`) leave docs untouched.
   - In-content links are version-relative, so files move verbatim; only `docs.json` nav paths carry the version prefix.
8. Commits the version bump (including any docs changes) and creates an annotated tag with the source branch and SHA. On `main`, pushes the branch and tag; on any other branch, pushes **only the tag**, leaving both the source branch and `main` unchanged
9. Dispatches an `iii-release` event with the version to `iii-hq/workers`, whose `loadtest.yml` benchmarks the new tag (prereleases included), and on stable releases to `iii-hq/templates` to bump its pins. Both need the `III_CI_APP` GitHub App installed with `contents: write`; a failed workers dispatch only skips the benchmark run
10. Posts a Slack notification

> **Docs layout:** `Latest` lives at the docs root (unprefixed paths); `Next` lives in the fixed `docs/next/` folder; archived versions live in `docs/MAJOR-MINOR-0/` folders. `docs/changelog/` is shared by all versions — it stays at the root, is never copied into a version folder, and every version's Changelog tab points at it. Rotation assumes this shape already exists (a `Latest` root block + a `Next` block pointing at `docs/next/`).

The tag push then triggers the corresponding release workflow.

**Tag format:** `{target}/v{version}` (e.g., `iii/v1.2.3`)

**Explicit version recovery:** if the manifest is `0.25.0-rc.1` but the last
stable tag is `iii/v0.24.0`, choose branch `main`, target `iii`,
`version_override=0.24.1`, and `prerelease=none`. Leave `bump=patch` (it is ignored
when the override is nonempty). With `dry_run=false`, the selected tag is
`iii/v0.24.1`; without an override the existing promotion rule still selects
`iii/v0.25.0`.

An override must be a canonical version without a `v` prefix, whitespace,
leading zeroes, or build metadata. Its suffix must match `prerelease`, its
major/minor/patch base must be newer than the latest stable tag for the target,
and its exact tag must not already exist. Existing published prereleases do not
prevent selecting a lower base that is still above the latest stable. Keep an
unused version: deleted Git tags do not reveal packages already published to
npm, PyPI, crates.io, or Go, so operators must check those registries separately.

The override changes version selection only, not the source branch chosen in
the Actions form. On `main`, it publishes the checked-out `main` code, updates
the release manifests and lockfile, and uses the normal documentation flow. It does **not** select an older source revision, backport
changes, delete earlier packages, or preserve the previous manifest version on
`main` after the release bump commits. Review the current code and `docs/next/`
before using a maintenance-looking version number. To publish only selected
fixes, use a `release/MAJOR.MINOR.x` maintenance branch (below); any other
branch can publish RCs only.

A dry run retains the existing behavior: an override of `0.24.1` produces
`iii/v0.24.1-dry-run.N`, builds without publishing packages, but still creates
and pushes that dry-run tag. It is not a side-effect-free version preview.
The calculation step validates the override before updating any manifests or
creating a tag; the workflow summary records the source branch and SHA, selected
version, tag, and whether a branch will be updated.

**RC from an unmerged branch:** run `Create Tag` with:

```text
Use workflow from: 0.25.0
 target: iii
 prerelease: rc
 version_override: 0.25.0-rc.1
 dry_run: false
```

`bump` is ignored when the override is supplied. The updated workflow must
already exist on the selected branch: merge or cherry-pick the CI changes there
without merging the product branch into `main` first.

The workflow uses the source commit selected at dispatch, bumps manifests and
`Cargo.lock` in a preparation commit, and pushes **only** `iii/v0.25.0-rc.1`.
The preparation commit is reachable through that tag; neither `0.25.0` nor
`main` is advanced. Subsequent candidates use explicit unused versions such as
`0.25.0-rc.2`. Use the existing canonical `-rc.N` spelling (not `-rcN`); Python
packages use the corresponding PEP 440 spelling, e.g. `0.25.0rc1`.

The GitHub App token makes the tag push trigger `release-iii.yml`, reusing the
normal RC pipeline: GitHub prerelease, SDK packages, binaries, builtin workers
and skills. **This updates the shared `rc` channel** (including npm `@rc` and
installer `--rc`), not a private channel for this branch. It does not update
`latest`, rotate stable docs, bump templates, or publish Docker/Homebrew.
For isolated experimentation without moving `rc`, keep using Alpha Release.

Automatic train discovery in `Create Tag` considers only tags whose commits
are reachable from the source checkout. An ephemeral branch RC therefore cannot
redirect `main`'s `bump=none` selection. Stable-version discovery, counters and
collision checks still use **all** tags; a version cannot be reused just because
its tag is on another branch. Alpha retains its existing cross-branch behavior.
Release preparation is serialized across branches to reduce tag-allocation races.

After the product branch is approved and merged, publish stable from `main`
with `prerelease=none` and `version_override=0.25.0`. Branch RC preparation does
not change `main`'s manifest, so do not rely on implicit prerelease promotion.

#### Patch release from a maintenance branch

To ship a fix without the rest of `main` (e.g. `0.25.1` while `main` already
carries unreleased work), cut `release/MAJOR.MINOR.x` from the last stable tag
and cherry-pick only the fix:

```bash
git switch -c release/0.25.x iii/v0.25.0
git cherry-pick -x <fix-sha>
git push origin release/0.25.x
```

Then run `Create Tag` with:

```text
Use workflow from: release/0.25.x
 target: iii
 prerelease: none
 version_override: 0.25.1
 dry_run: false
```

The workflow runs from the selected branch, so the branch must carry a
`create-tag.yml` that allows maintenance releases; cherry-pick it when the
branch starts from an older tag. A `release/X.Y.x` branch accepts only `X.Y.N`
or `X.Y.N-rc.M` overrides, and the usual selection rules still apply: the base
must be newer than the latest stable tag, so a maintenance line can ship only
while it is the newest stable line.

As with a branch RC, only the tag is pushed; `main` and the maintenance branch
are not updated. Unlike an RC, the tag runs the full **stable** pipeline:
`latest` on npm, PyPI, crates.io and Go, Docker, Homebrew, the builtin-worker
registry and the templates version bump. Docs validation and rotation are
skipped because docs are published from `main`: add the changelog entry on
`main` separately, and make sure the fix also reaches `main` and any in-flight
product branch.

The maintenance release does not change `main`'s manifest. Automatic selection
on `main` therefore anchors on the newer of the manifest and the latest stable
tag: after `0.25.1` ships from `release/0.25.x`, `bump=patch` on `main` selects
`0.25.2` (or `0.25.2-rc.1`), never the released `0.25.1`. Promoting a
prerelease whose base is already released fails; use `version_override`.

---

### `alpha-release.yml` — Isolated Per-Branch Alpha

**Triggers:** manual dispatch only — run from a feature branch via "Use workflow from: `<branch>`"

Publishes an alpha prerelease of every SDK (npm, pypi, crates, go), the engine binaries, and the builtin workers **from any feature branch, without touching `main`**. Built for testing a branch end-to-end before merging.

| Input | Options |
|-------|---------|
| `dry_run` | boolean (build + validate, no upload; still pushes the alpha tag) |

**What it does:**

1. Refuses to run on `main` (use `create-tag.yml` for official releases)
2. Calculates the version with `calculate_release_version.py --bump none --counter-tag-prefix iii-alpha`: anchors on the latest stable `iii/v*` tag and appends an accumulating `-alpha.N` suffix (`0.19.2-alpha.1`, `.2`, `.3` …). The official version is never advanced.
3. Bumps all manifests in lockstep (Cargo.toml, package.json, pyproject.toml, **Go `sdkVersion` const**) into an **ephemeral commit**
4. Pushes **only** the `iii-alpha/v{version}` tag — never a branch, never `main`
5. Publishes, all checking out that tag:
   - **SDK packages** — an inline `sdk-node` job (single `pnpm -r publish` over the three node packages) plus `_py.yml`, `_rust-cargo.yml`, `_go.yml`
   - **Engine binary** — `iii` via `_rust-binary.yml`, attached to a GitHub **prerelease** on the `iii-alpha/v*` tag
   - **Engine on the registry** — `_publish-engine-registry.yml` publishes those binaries and `engine/registry/install.sh` as the executable `iii` under the **`alpha`** registry tag
   - **Builtin workers + skills** — `_publish-engine-workers.yml` / `_publish-worker-skills.yml` published to the workers registry under a dedicated **`alpha`** tag (never `next`/`latest`)

**Isolation:** the `iii-alpha/v*` namespace does not match `release-iii.yml`'s `iii/v*` trigger, so the official pipeline never fires. Engine binaries land on a separate prerelease (own tag namespace); workers use the dedicated `alpha` registry tag — neither collides with the official `iii/v*` releases or the `next`/`latest` channels. **Docker and Homebrew are intentionally excluded.**

**Engine install:** from the registry, `curl -fsSL https://iii.dev/registry/install/iii/alpha.sh | sh` installs the newest alpha and `…/install/iii/0.19.2-alpha.1.sh` an exact one. The GitHub installer still takes the `III_RELEASE_TAG` override, e.g. `curl -fsSL https://iii.dev/install.sh | III_RELEASE_TAG=iii-alpha/v0.19.2-alpha.1 sh`; the worker-publish job uses it to pin the engine CLI.

**Tag format:** `iii-alpha/v{version}` (e.g., `iii-alpha/v0.19.2-alpha.1`)

---

### `release-iii.yml` — iii Release Pipeline

**Triggers:** tag push matching `iii/v*`

Orchestrates the full iii release across all package registries and distribution channels.

```text
setup (parse tag metadata, Slack notification)
  │
  ├─► create-iii-release (GitHub Release with auto-generated notes)
  │     │
  │     ├─► engine-release ──────► _rust-binary.yml (9 platform targets)
  │     │     │
  │     │     ├─► docker ────────► docker-engine.yml (pre-built binaries, no compilation)
  │     │     │
  │     │     └─► homebrew-engine ► _homebrew.yml (stable only)
  │     │
  │     ├─► sdk-npm ─────────────► _npm.yml
  │     ├─► sdk-py ──────────────► _py.yml
  │     ├─► helpers-rust ────────► _rust-cargo.yml
  │     │     └─► observability-rust ► _rust-cargo.yml
  │     ├─► filter-rust ─────────► _rust-cargo.yml (crates/iii-filter)
  │     ├─► sdk-rust ────────────► _rust-cargo.yml (after helpers-rust, observability-rust, filter-rust)
  │     └─► sdk-go ──────────────► _go.yml (pushes subdir-scoped module tag)
  │
  ├─► publish-engine-registry ► _publish-engine-registry.yml (after engine-release)
  ├─► publish-builtin-workers ► _publish-engine-workers.yml
  └─► publish-worker-skills ► _publish-worker-skills.yml (after both)
  │
  ├─► trigger-validations (dispatch downstream smoke/quickstart on success)
  │
  └─► notify-complete (aggregated Slack status)
```

**Downstream validations:** once every publish job succeeds (non-dry-run), `trigger-validations` dispatches `init-smoke.yml` in `iii-hq/templates` and `quickstart-validate.yml` in `iii-hq/quickstart-validator`, passing `channel=rc` for a release candidate or `channel=main` for a stable release. Both repos report results to their own Slack threads. Requires the `III_CI_APP` GitHub App installed on both repos with `actions: write`.

**Setup job** parses the tag to determine:
- `version` — stripped prefix (e.g., `iii/v1.2.3` becomes `1.2.3`)
- `is_prerelease` — true if version contains a prerelease label
- `npm_tag` — dist-tag for npm (`latest`, `alpha`, `beta`, `rc`, `dry-run`)
- `dry_run` — true if version ends with `-dry-run.N`

**Concurrency:** only one iii release runs at a time per repository.

**Skipped on dry run:** GitHub Release creation, Homebrew publish, downstream validations.

---

### `bench-release.yml` — Release Benchmarks

**Triggers:** `iii/v*` tags, through `bench-release-tag.yml`, or manual dispatch

Runs the engine's benches for the release and for the stable release before it, on the same machine and one bench binary at a time (`.github/scripts/bench_release.py`). A benchmark more than 20% slower runs twice more with the order of the versions swapped, and only one that is slower every time is a regression: it is commented on the release commit and counted in the Slack message. When a bench fails or the baseline does not build, what was measured is published and the job fails as incomplete.

The timings, CPU and memory of the release go to the history in gh-pages (`dev/bench`), which never alerts: its runs come from different machines, and the machine alone moves the timings by up to 60%.

The page at [`dev/bench`](https://iii-hq.github.io/iii/dev/bench/) is `.github/bench-page/index.html`, published with each run next to `comparisons.json`, the result of the last 60 comparisons. Benchmarks missing from the latest run are listed as archived. To see a change to the page, serve a gh-pages checkout with the new file in `dev/bench`.

`BENCH_RUNNER` (repository variable) names the runner, `ubuntu-latest` when unset. The job has a write token, so name a pool that gives each job a machine of its own. The runner group must allow `iii-hq/iii/.github/workflows/bench-release.yml@refs/heads/main`: `bench-release-tag.yml` calls that ref, because a runner group cannot allow a workflow that a tag starts. To measure a release again, or one whose tag was cut before these workflows, run `bench-release.yml` on `main` with its `tag`. It becomes the latest run of the page.

Only the engine comes from the tag. The scripts and the page come from `main`, like the workflow.

---

### `docker-engine.yml` — Docker Image Build & Publish

**Triggers:** called by `release-iii.yml` after engine binaries are built, or manual dispatch with a release tag

Downloads pre-built binaries from the GitHub Release (no Rust compilation) and packages them into a minimal distroless Docker image.

| Job | Runner | What it does |
|-----|--------|--------------|
| `setup` | `ubuntu-latest` | Parse version from release tag |
| `build` (amd64) | `ubuntu-latest` | Download pre-built binary, build + push image |
| `build` (arm64) | `ubuntu-24.04-arm` | Download pre-built binary, build + push image (native ARM runner) |
| `publish` | `ubuntu-latest` | Create multi-platform manifest, Trivy security scan, push to GHCR + DockerHub |

**Registries:** GHCR (`ghcr.io`) and DockerHub (`iiidev/iii`)

**Security:** Trivy vulnerability scanning (CRITICAL + HIGH), distroless nonroot runtime.

---

### `license-check.yml` — License Header Check

**Triggers:** push to `main`, pull requests to `main`

Uses [hawkeye](https://github.com/korandoru/hawkeye) to verify license headers across source files, configured via `engine/licenserc.toml`.

### `supply-chain.yml` — Dependency Advisories

**Triggers:** push to `main`, pull requests to `main`, weekly schedule (Monday 06:00 UTC), manual dispatch

| Job | What it does |
|-----|--------------|
| `rust-advisories` | `cargo deny check advisories bans` over the workspace `Cargo.lock`, configured in `deny.toml` (vulnerabilities fail; unmaintained notices fail only for direct dependencies; duplicate versions warn) |
| `node-advisories` | `scripts/audit-sdk.mjs` runs `pnpm audit --json` and fails on any advisory reachable from `sdk/packages/node/*`; advisories reachable only from `website` or `docs` are reported without failing |

Dependabot (`.github/dependabot.yml`) opens weekly grouped update PRs for Cargo, npm, GitHub Actions, the Go modules (`sdk/packages/go/*`, `docs/scripts/godoc-json`, `docs/next/scripts/godoc-json`), the uv-locked Python SDK packages (`sdk/packages/python/*`), the engine Dockerfiles (`engine/`) and the bun-locked subscribe worker (`services/subscribe/workers/subscribe`).

### `checklist-checker.yml` — License Agreement Check

**Triggers:** `pull_request_target` for pull request changes, `issue_comment` for PR comments

Requires external contributors to acknowledge the Apache 2.0 contributor license agreement before merge. Contributors can satisfy the gate by checking the license box in the PR description or by replying with the exact acknowledgement phrase posted by the bot. iii organization members are skipped regardless of repository permission, but must leave the license box unchecked: an org member who checks it fails the `license-agreement` status until it is unchecked.

The workflow posts a sticky PR comment and publishes the `license-agreement` commit status on the PR head SHA. Branch protection should require the `license-agreement` status context.

### `fx-release-proof.yml` — Sealed Worker Release Proof

**Triggers:** manual dispatch (`iii_ref`, `workers_ref`, `state_version`), push to a branch named `fx-release-proof/**`

Builds iii and iii-hq/workers at the two refs and runs the release proof of sealed workers (iii fx) on GitHub-hosted runners. A push run has no inputs: it takes `PUSH_III_REF`, `PUSH_WORKERS_REF` and `PUSH_STATE_VERSION` from the workflow `env` of the pushed branch. Without a `state` version, C15 is gated and the comparison fails: a release proof needs it. `workflow_dispatch` is offered only once the file is on the default branch.

| Job | What it does |
|-----|--------------|
| `selftest` | Offline checks of the driver: shell syntax, unit tests, a dry run of each lane |
| `refs` | Resolves each ref to a commit with `git ls-remote` |
| `build` | One job per arch (`ubuntu-24.04`, `ubuntu-24.04-arm`): `driver/build.sh` builds the engine, the sandbox adapter as a release build (`embed-init,embed-libkrunfw`, `III_RELEASE_BUILD=1`, with `iii-jail` and `iii-door`) and the Python SDK wheels |
| `proof` | One job per lane: `x86_64-vm` and `x86_64-jail` are the claimed platforms; `aarch64-jail` is extra evidence and does not fail the run. `driver/fxproof.py run` uploads one JSON report and the logs |
| `compare` | `driver/compare.py`: the claimed lanes must pass, see their own boundary, and agree on the sealed request and the decisions |

The driver changes the runner (sudo, `/srv/fxproof`, the mode of `/dev/kvm`, the root step) and refuses to run outside a GitHub-hosted runner. The root step is the one a release user runs, `sudo <adapter folder>/iii-door install`, plus `--trust-key` for a signing key that the proof job makes: `driver/sign.sh` signs the adapter and `iii-jail` with stock `openssl` in the release format (`.iii-sig` files beside the adapter), and the private key is deleted before any worker runs. No secret is involved. Before the step, the driver plants the files and loaded AppArmor profiles of the v1 root step (`iii-jail install`), and C2 checks that the step unloads and removes them and that the running adapter takes the step with no restart. The driver and the test project live in `.github/fx-release-proof/`.

---

## Reusable Workflows

All reusable workflows support `dry_run` mode and Slack thread notifications.

### `_npm.yml` — NPM Publish

Publishes a Node.js package to the npm registry.

| Input | Purpose |
|-------|---------|
| `package_path` | Directory containing the package to publish |
| `npm_tag` | dist-tag (`latest`, `alpha`, `beta`, `rc`) |
| `build_filter` | pnpm filter for building the package |
| `pre_build_filter` | pnpm filter for building dependencies first (optional) |

Uses `pnpm publish` with npm Trusted Publishing (OIDC) and `--access public`.
Register `release-iii.yml` and `alpha-release.yml` as GitHub Actions trusted publishers
for each of `iii-sdk`, `iii-browser-sdk`, `@iii-dev/observability`, and
`@iii-dev/helpers` under `iii-hq/iii`. Enable direct publishing for each
connection and complete its first publish within two days of registering it.

### `_py.yml` — PyPI Publish

Publishes a Python package to PyPI.

Builds with `python -m build`, validates with `twine check` on dry run, publishes via `pypa/gh-action-pypi-publish`.

### `_rust-cargo.yml` — Cargo Publish

Publishes a Rust crate to crates.io via `cargo publish`.

### `_go.yml` — Go Module Publish

"Publishes" a Go module by pushing a subdirectory-scoped git tag (`sdk/packages/go/iii/vX.Y.Z`) — Go has no registry, so `go get` resolves the module from the repo via the Go proxy. No token required. Dry run runs `go build/vet/test` and `go mod verify` without tagging.

### `_rust-binary.yml` — Rust Binary Release

Cross-compiles a Rust binary for 9 platform targets and uploads them to a GitHub Release.

**Targets:**

| Platform | Runner |
|----------|--------|
| `x86_64-apple-darwin` | `macos-latest` |
| `aarch64-apple-darwin` | `macos-latest` |
| `x86_64-pc-windows-msvc` | `windows-latest` |
| `i686-pc-windows-msvc` | `windows-latest` |
| `aarch64-pc-windows-msvc` | `windows-latest` |
| `x86_64-unknown-linux-gnu` | `ubuntu-22.04` |
| `x86_64-unknown-linux-musl` | `ubuntu-latest` |
| `aarch64-unknown-linux-gnu` | `ubuntu-22.04` |
| `armv7-unknown-linux-gnueabihf` | `ubuntu-22.04` |

Supports downloading a pre-built artifact into the build tree before compiling (optional `artifact_name` / `artifact_dest` inputs).

Uses `taiki-e/upload-rust-binary-action` for building and uploading.

### `_homebrew.yml` — Homebrew Formula Publish

Generates and publishes a Homebrew formula to the `iii-hq/homebrew-tap` repository.

1. Downloads release tarballs from GitHub Releases
2. Calculates SHA256 checksums
3. Generates a Ruby formula file with platform-specific URLs
4. Tests the formula locally (`brew audit`, `brew install`, version check)
5. Commits and pushes to the tap repository

Only runs for stable (non-prerelease) versions.

### `_publish-engine-registry.yml` — Publish iii to the Registry

Publishes one iii version on the iii registry as the executable `iii`, so that

```sh
curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh   # or rc.sh, next.sh, alpha.sh, 0.27.0.sh
```

installs it. Called by `release-iii.yml` (registry tag = the release's `npm_tag`: `latest` for a stable release, else `rc`, `next`…) and `alpha-release.yml` (`alpha`), after `engine-release`; runs by hand (`workflow_dispatch`) for a release whose publish failed.

1. Reads the version from the release tag (`iii/v0.27.0-rc.1` → `0.27.0-rc.1`); refuses a dry run, and a prerelease under `latest`
2. Downloads the release's `iii-<target>.tar.gz` / `.zip` archives and checks each against its `.sha256`
3. Installs `registry-cli` and runs `registry publish --install-script install.sh` in `engine/registry` (`iii.worker.yaml`: `deploy: executable`, `bin: iii`)
4. Installs that version back from the registry API, and checks that it was served with `engine/registry/install.sh` (`X-Executable-Installer: custom`) and that `iii --version` matches

The registry serves the published installer (`engine/registry/install.sh`) after a preamble that pins the version's archive URLs and SHA-256 digests (see the registry's `docs/EXECUTABLES.md`, "Custom installers"). It keeps what `engine/install.sh` does (telemetry, upgrade detection, `BIN_DIR`/`PREFIX`, `TARGET`, `III_USE_GLIBC`, PATH advice, the first-project prompt, `--skip-bin-download`, `--non-interactive`) without GitHub's API or `jq`, checks the digest, and runs the new binary before it replaces anything (a build that does not run here is refused, unless `TARGET` asked for it). `VERSION`, a positional version, `III_RELEASE_TAG`, `--rc` and `--next` still pick a version: the script runs the registry's script for it. Tests: `engine/tests/registry_install_sh.bats` (in `install-sh.yml`), against `engine/tests/fixtures/registry-preamble.sh`.

A version is published once with its installer: a re-run finds it published and passes. The registry serves an installer only for a verified organization, so `WORKERS_REGISTRY_API_KEY` must belong to the verified organization that owns `iii`.

The registry row `iii` is that executable. `engine/src/workers/engine_fn` (`iii-engine-functions`, registry name `iii`) is therefore left out of the `publish-builtin-workers` matrices (`validate_release_worker_matrix.py` checks it); its skills still go to `iii` through `_publish-worker-skills.yml`, after this workflow.

| Input | Purpose |
|-------|---------|
| `release_tag` | GitHub release holding the binaries (`iii/v0.27.0`, `iii-alpha/v0.27.0-alpha.1`) |
| `registry_tag` | Registry tag for the version (`latest`, `rc`, `next`, `alpha`) |
| `ref` | Git ref whose `engine/registry` is published (default: the triggering ref; by hand, the release tag) |
| `api_url` | Registry API base URL |
| `registry_cli_version` | `registry-cli` to publish with (default `latest`; needs `--install-script`) |

### `_publish-engine-workers.yml` — Publish Builtin Engine Worker

Collects a worker's live interface from a running III engine and POSTs to `POST /publish`. Called by `release-iii.yml` for each builtin engine worker. The interface is the worker's function rows (`engine::workers::info`, then `engine::functions::info`), read with `iii call`; each Registry row states `args_format`, `private` (an event source) and `observable`.

### `_publish-worker-skills.yml` — Publish Worker Skills

Discovers worker directories with an `iii.worker.yaml` manifest and a non-empty `skills/` tree (repo-wide), builds payloads via `build_skills_payload.py`, and POSTs to `POST /w/{slug}/skills`. Called by `release-iii.yml` (after builtin worker publish) and by the manual `publish-worker-skills.yml` workflow.

| Input | Purpose |
|-------|---------|
| `registry_tag` | Version tag on the registry (`latest`, `next`) |
| `api_url` | Workers registry base URL |

---

### `publish-worker-skills.yml` — Manual Skills Publish

**Triggers:** `workflow_dispatch` only

Publishes skill markdown for all workers with an `iii.worker.yaml` manifest and a non-empty `skills/` tree. Choose `registry_tag` (`latest` or `next`) at dispatch time.

---

## Secrets

| Secret | Used by |
|--------|---------|
| `III_CI_APP_ID` / `III_CI_APP_PRIVATE_KEY` | GitHub App token for pushing tags, creating releases, updating homebrew-tap |
| `PYPI_API_TOKEN` | PyPI publishing |
| `CARGO_REGISTRY_TOKEN` | crates.io publishing |
| `DOCKERHUB_USERNAME` / `DOCKERHUB_PASSWORD` | DockerHub publishing |
| `SLACK_BOT_TOKEN` / `SLACK_CHANNEL_ID` | Slack release notifications |
| `SLACK_WEBHOOK_URL` | Slack Docker notifications |
| `WORKERS_REGISTRY_API_KEY` | Workers registry publish (`_publish-engine-registry`, `_publish-engine-workers`, `_publish-worker-skills`); a key of the verified organization that owns `iii` |

---

## Release Flow (End to End)

1. Developer triggers `create-tag` workflow manually, selecting target/bump/prerelease
2. Workflow bumps versions across all manifests, commits, and pushes a tag
3. Tag push triggers the `release-iii` workflow
4. Release workflow fans out to reusable workflows in parallel
5. Each reusable workflow posts progress to a Slack thread
6. Final job aggregates results and updates the parent Slack message with overall status
