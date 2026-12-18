import assert from "node:assert/strict"
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import { runInNewContext } from "node:vm"
import { hero, numbers } from "../components/landing/content"
import { pas } from "../components/landing/pas"
import { writeConsent } from "../lib/analytics"
import { loaders } from "../components/site/analytics"
import { experimentKeys, finalizeExperiments, prepareExperiments, previewExperiments } from "./experiments"
import { diff } from "./routes-kvs"

test("homepage builds separate PAS and control HTML without changing benchmarks", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "iii-home-"))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const variants = join(dir, "variants/home-pas-v1")
  mkdirSync(variants, { recursive: true })
  const head = '<head><script src="/posthog-consent.js"></script></head>'
  writeFileSync(join(dir, "index.html"), head + hero.headline.join(" "))
  writeFileSync(join(variants, "pas.html"), head + pas.hero.headline.join(" "))
  prepareExperiments(dir, previewExperiments)
  assert.equal(readFileSync(join(dir, "index.html"), "utf8"), head + "More application. Less infrastructure.")
  assert.match(readFileSync(join(variants, "control.html"), "utf8"), /home-pas-v1:control.*More application\./)
  assert.match(readFileSync(join(variants, "pas.html"), "utf8"), /home-pas-v1:pas.*More backend\./)
  assert.equal(pas.numbers.metrics, numbers.metrics)
  assert.equal(experimentKeys(dir, previewExperiments)[0].Key, "ready:home-pas-v1")
})

test("only Vercel previews retain the PAS route and data, never production readiness", (t) => {
  for (const env of ["preview", "production", "", "development"]) {
    const dir = mkdtempSync(join(tmpdir(), "iii-export-"))
    t.after(() => rmSync(dir, { recursive: true, force: true }))
    const folder = join(dir, "variants/home-pas-v1")
    mkdirSync(folder, { recursive: true })
    writeFileSync(join(dir, "index.html"), "control")
    for (const ext of ["html", "txt"]) writeFileSync(join(folder, `pas.${ext}`), "treatment")
    finalizeExperiments(dir, env)
    assert.equal(readFileSync(join(dir, "index.html"), "utf8"), "control")
    assert.deepEqual(experimentKeys(dir), [])
    for (const ext of ["html", "txt"]) assert.equal(existsSync(join(folder, `pas.${ext}`)), env === "preview")
  }
})

test("rejection expires assignments only and discards pending events", (t) => {
  const writes: string[] = []
  let cleared = false
  const browser = {
    iiiClearPendingPostHog() {
      cleared = true
    },
  }
  const doc = {
    get cookie() {
      return "other=ok; __Host-iii-home-pas-v1=pas; __Host-iii-test=control"
    },
    set cookie(value: string) {
      writes.push(value)
    },
  }
  for (const [key, value] of Object.entries({ window: browser, document: doc })) {
    const old = Object.getOwnPropertyDescriptor(globalThis, key)
    t.after(() => {
      if (old) Object.defineProperty(globalThis, key, old)
      else Reflect.deleteProperty(globalThis, key)
    })
    Object.defineProperty(globalThis, key, { configurable: true, value })
  }
  writeConsent("rejected")
  assert.equal(cleared, true)
  assert.deepEqual(
    writes,
    ["home-pas-v1", "test"].map((id) => `__Host-iii-${id}=; Path=/; Max-Age=0; Secure; SameSite=Lax`),
  )
})

test("delayed SDK exposes before conversions and drops stale or withdrawn events", () => {
  const source = readFileSync(new URL("../public/posthog-consent.js", import.meta.url), "utf8")
  for (const action of ["stay", "navigate", "reject"]) {
    const events: string[] = []
    let consent = true
    const location = { pathname: "/" }
    let loaded!: (ph: object) => void
    const posthog = {
      __SV: 1,
      capture: (name: string) => events.push(name),
      init(_: string, config: { loaded: typeof loaded }) {
        loaded = config.loaded
      },
    }
    const window = { location, posthog, dataLayer: [], iiiTrack(_name: string) {} }
    const document = {
      querySelector: () => ({ content: "home-pas-v1:pas", getAttribute: () => "/" }),
      addEventListener() {},
    }
    const context = {
      window,
      document,
      posthog,
      location,
      localStorage: { getItem: () => (consent ? "accepted" : "rejected") },
    }
    Object.assign(window, { __iiiGTMLoaded: true, signals: {} })
    Reflect.deleteProperty(window, "posthog")
    runInNewContext(loaders, context)
    window.iiiTrack("cta_click")
    window.posthog = posthog
    runInNewContext(source, context)
    window.iiiTrack("install_command_copied")
    if (action === "navigate") location.pathname = "/docs"
    if (action === "reject") consent = false
    loaded({ capture: (name: string) => events.push(name) })
    assert.deepEqual(events, action === "stay" ? ["experiment_exposed", "cta_click", "install_command_copied"] : [])
  }
})

test("only complete builds publish readiness, never remove operator settings", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "iii-experiment-"))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const specs = [{ id: "hero-v1", path: "/", treatments: ["short"] }]
  const html = '<head><script src="/posthog-consent.js"></script></head>'
  const variants = join(dir, "variants/hero-v1")
  mkdirSync(variants, { recursive: true })
  writeFileSync(join(dir, "index.html"), html)
  assert.throws(() => experimentKeys(dir, specs))
  writeFileSync(join(variants, "short.html"), `${html}short`)
  prepareExperiments(dir, specs)
  assert.equal(readFileSync(join(dir, "index.html"), "utf8"), html)
  for (const v of ["short", "control"]) {
    assert.ok(
      readFileSync(join(variants, `${v}.html`), "utf8").startsWith(
        `<head><meta name="iii-experiment" content="hero-v1:${v}"`,
      ),
    )
  }
  const keys = experimentKeys(dir, specs)
  assert.deepEqual(JSON.parse(keys[0].Value), { path: "/", variants: ["control", "short"] })
  assert.deepEqual(diff([], [...keys, { Key: "experiment:/", Value: "{}" }]).Deletes, [{ Key: "ready:hero-v1" }])
  assert.throws(() => prepareExperiments(dir, [{ ...specs[0], id: "../escape" }]))
})

test("only consented delivered HTML sets a sticky cookie and tags SDK events", () => {
  const source = readFileSync(new URL("../public/posthog-consent.js", import.meta.url), "utf8")
  const events: unknown[] = []
  let accepted = false
  const location = { pathname: "/" }
  const document = {
    cookie: "",
    querySelector: () => ({ content: "hero-v1:short", getAttribute: () => "/" }),
    addEventListener() {},
  }
  const ph = {
    __SV: 1,
    init(_key: string, config: { before_send: (e: object) => object; loaded: (sdk: object) => void }) {
      events.push(config.before_send({ event: "$pageview" }))
      config.loaded({ capture: (name: string, props: object) => events.push([name, props]) })
      events.push(config.before_send({ event: "cta_click" }))
      location.pathname = "/elsewhere"
      events.push(config.before_send({ event: "unrelated" }))
    },
  }
  const window = { posthog: ph, location, iiiLoadPostHog() {} }
  runInNewContext(source, {
    window,
    document,
    posthog: ph,
    localStorage: { getItem: () => (accepted ? "accepted" : "declined") },
  })
  assert.equal(document.cookie, "")
  assert.equal(events.length, 0)
  accepted = true
  window.iiiLoadPostHog()
  window.iiiLoadPostHog()
  assert.match(document.cookie, /^__Host-iii-hero-v1=short; Path=\/; Max-Age=2592000; Secure; SameSite=Lax$/)
  const properties = { "experiment_hero-v1": "short" }
  assert.deepEqual(JSON.parse(JSON.stringify(events)), [
    { event: "$pageview", properties },
    ["experiment_exposed", { experiment: "hero-v1", variant: "short" }],
    { event: "cta_click", properties },
    { event: "unrelated" },
  ])
})
