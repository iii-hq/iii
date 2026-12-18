import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { join } from "node:path"

export interface Experiment {
  id: string
  path: string
  treatments: string[]
}

// Preview-only treatments are never part of the production readiness registry.
const experiments: Experiment[] = []
export const previewExperiments: Experiment[] = [{ id: "home-pas-v1", path: "/", treatments: ["pas"] }]

export function finalizeExperiments(dist: string, environment = process.env.VERCEL_ENV) {
  if (environment === "preview") {
    // Keep the original Next output for direct, unmarked preview links.
    return
  }
  // The website can ship before the edge function. Never upload preview HTML
  // or RSC payloads, even when the production edge has no /variants/ guard yet.
  rmSync(join(dist, "variants"), { recursive: true, force: true })
  prepareExperiments(dist)
}

const slug = /^[a-z][a-z0-9-]{0,39}$/

function definitions(specs: Experiment[]) {
  const ids = new Set<string>()
  return specs.map(({ id, path, treatments }) => {
    const variants = ["control", ...treatments]
    if (
      !slug.test(id) ||
      ids.has(id) ||
      !/^\/([a-z][a-z0-9-]*)?$/.test(path) ||
      ["/docs", "/blog", "/roadmap", "/tech-specs", "/variants"].includes(path) ||
      variants.length < 2 ||
      variants.length > 10 ||
      new Set(variants).size !== variants.length ||
      !variants.every((v) => slug.test(v))
    )
      throw new Error(`Invalid experiment: ${id}`)
    ids.add(id)
    return { id, path, variants }
  })
}

function marker(id: string, variant: string, path: string) {
  return `<meta name="iii-experiment" content="${id}:${variant}" data-path="${path}">`
}

// Copy the normal page for control so disabled traffic never reports an exposure.
// Treatments are real Next pages, not substitutions that hydration would undo.
export function prepareExperiments(dist: string, specs = experiments) {
  for (const { id, path, variants } of definitions(specs)) {
    const dir = join(dist, "variants", id)
    mkdirSync(dir, { recursive: true })
    for (const variant of variants) {
      const dest = join(dir, `${variant}.html`)
      const src = variant === "control" ? join(dist, `${path.slice(1) || "index"}.html`) : dest
      const html = readFileSync(src, "utf8")
      if (
        !html.includes("<head>") ||
        (process.env.NEXT_PUBLIC_ENABLE_ANALYTICS !== "false" && !html.includes("/posthog-consent.js")) ||
        html.includes('name="iii-experiment"')
      ) {
        throw new Error(`Invalid experiment HTML: ${src}`)
      }
      writeFileSync(dest, html.replace("<head>", `<head>${marker(id, variant, path)}`))
    }
  }
}

export function experimentKeys(dist: string, specs = experiments) {
  return definitions(specs).map(({ id, path, variants }) => {
    for (const variant of variants) {
      const file = join(dist, "variants", id, `${variant}.html`)
      if (!readFileSync(file, "utf8").includes(marker(id, variant, path))) {
        throw new Error(`Unprepared variant: ${file}`)
      }
    }
    return { Key: `ready:${id}`, Value: JSON.stringify({ path, variants }) }
  })
}
