import assert from "node:assert/strict"
import { test } from "node:test"
import vm from "node:vm"
import { detectScript, PICK_KEY, rootDefaults } from "../lib/download"

const UA = {
  mac: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36",
  windows:
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36",
  linux: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36",
  chromeos:
    "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36",
  iphone:
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_6 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Mobile/15E148 Safari/604.1",
  android:
    "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Mobile Safari/537.36",
}

/** Runs the inline script the page ships, over the attributes the server renders. */
function open(userAgent: string, { touch = 0, stored = null as string | null } = {}) {
  const attributes: Record<string, string> = { ...rootDefaults }
  vm.runInNewContext(detectScript, {
    document: {
      currentScript: { parentElement: { setAttribute: (name: string, value: string) => (attributes[name] = value) } },
    },
    navigator: { userAgent, maxTouchPoints: touch },
    localStorage: { getItem: (key: string) => (key === PICK_KEY ? stored : null) },
  })
  return { device: attributes["data-dl-device"], pick: attributes["data-dl-pick"], cli: attributes["data-dl-cli"] }
}

test("every desktop opens on the CLI with the curl command, whatever its system", () => {
  for (const os of ["mac", "windows", "linux", "chromeos"] as const) {
    assert.deepEqual(open(UA[os]), { device: "desktop", pick: "cli", cli: "curl" }, os)
  }
})

test("phones and tablets open on their own app", () => {
  assert.equal(open(UA.iphone, { touch: 5 }).pick, "ios")
  assert.equal(open(UA.android, { touch: 5 }).pick, "android")
  // iPadOS reports a Mac user agent; the touch screen tells it apart.
  assert.deepEqual(open(UA.mac, { touch: 5 }), { device: "mobile", pick: "ios", cli: "curl" })
})

test("a visitor's own pick wins, except a desktop option on a phone", () => {
  assert.equal(open(UA.mac, { stored: "mac" }).pick, "mac")
  assert.equal(open(UA.iphone, { touch: 5, stored: "android" }).pick, "android")
  assert.equal(open(UA.iphone, { touch: 5, stored: "mac" }).pick, "ios")
})
