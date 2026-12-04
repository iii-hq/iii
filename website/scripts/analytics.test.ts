import assert from "node:assert/strict"
import { test } from "node:test"
import { CONSENT_KEY, detectInstallCommandType, trackEmailSignup } from "../lib/analytics"

test("detectInstallCommandType recognizes the standard curl installer", () => {
  assert.equal(detectInstallCommandType("curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh"), "curl")
  assert.equal(detectInstallCommandType("curl -fsSL https://iii.dev/registry/install/iii/0.27.0.sh | sh"), "curl")
  assert.equal(detectInstallCommandType("curl -fsSL https://install.iii.dev/iii/main/install.sh | sh"), "curl")
})

test("detectInstallCommandType recognizes multi-line recipes that include the installer (e.g. without-LLM)", () => {
  assert.equal(
    detectInstallCommandType(
      [
        "curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh",
        "iii project init my-app && cd my-app",
        "iii compose --up",
      ].join("\n"),
    ),
    "curl",
  )
})

test("detectInstallCommandType distinguishes non-interactive CI installs", () => {
  assert.equal(
    detectInstallCommandType("curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh -s -- --non-interactive"),
    "curl_ci",
  )
  assert.equal(
    detectInstallCommandType("curl -fsSL https://iii.dev/registry/install/iii/latest.sh | III_NON_INTERACTIVE=1 sh"),
    "curl_ci",
  )
})

test("detectInstallCommandType recognizes PowerShell installers", () => {
  assert.equal(detectInstallCommandType("irm https://iii.dev/registry/install/iii/latest.ps1 | iex"), "powershell")
  assert.equal(
    detectInstallCommandType(
      "$env:III_NON_INTERACTIVE = '1'; irm https://iii.dev/registry/install/iii/latest.ps1 | iex",
    ),
    "powershell",
  )
})

test("detectInstallCommandType falls through to unknown for installer URLs without a recognized curl/sh or PowerShell invocation", () => {
  assert.equal(detectInstallCommandType("https://iii.dev/registry/install/iii/latest.sh"), "unknown")
  assert.equal(detectInstallCommandType("wget -qO- https://iii.dev/registry/install/iii/latest.sh | sh"), "unknown")
  assert.equal(detectInstallCommandType("curl -fsSL https://iii.dev/registry/install/iii/latest.sh"), "unknown")
  assert.equal(detectInstallCommandType("https://iii.dev/registry/install/iii/latest.ps1"), "unknown")
})

test("detectInstallCommandType ignores standalone non-install commands and unrelated text", () => {
  assert.equal(detectInstallCommandType(""), null)
  assert.equal(detectInstallCommandType("More application. Less infrastructure."), null)
  assert.equal(detectInstallCommandType("iii project init my-app && cd my-app"), null)
  assert.equal(detectInstallCommandType("iii project init quickstart --template quickstart"), null)
  assert.equal(detectInstallCommandType("iii compose --up"), null)
  assert.equal(detectInstallCommandType("iii call math::add a=2 b=3"), null)
  assert.equal(detectInstallCommandType("npm install iii-sdk"), null)
})

test("trackEmailSignup keeps email PostHog-only (event property + $set_once) and out of shared/GA params", () => {
  const tracked: Array<{ event: string; params: unknown; posthogOnly: unknown }> = []
  const setPersonCalls: Array<{ set: unknown; setOnce: unknown }> = []

  const origWindow = globalThis.window
  const origStorage = globalThis.localStorage
  try {
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: { getItem: (key: string) => (key === CONSENT_KEY ? "accepted" : null) },
    })
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: {
        iiiTrack: (event: string, params?: unknown, posthogOnly?: unknown) => {
          tracked.push({ event, params, posthogOnly })
        },
        posthog: {
          setPersonProperties: (set?: unknown, setOnce?: unknown) => {
            setPersonCalls.push({ set, setOnce })
          },
        },
      },
    })

    trackEmailSignup("hero", "dev@acme.io")

    assert.deepEqual(setPersonCalls, [{ set: undefined, setOnce: { email: "dev@acme.io" } }])
    assert.deepEqual(tracked, [
      {
        event: "email_submit",
        params: { form_location: "hero", method: "website_email_signup" },
        posthogOnly: { email: "dev@acme.io" },
      },
    ])
  } finally {
    Object.defineProperty(globalThis, "window", { configurable: true, value: origWindow })
    Object.defineProperty(globalThis, "localStorage", { configurable: true, value: origStorage })
  }
})
