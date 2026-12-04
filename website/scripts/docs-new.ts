/**
 * pnpm docs:new <path> [--title "…"] [--type how-to|tutorial|reference|explanation] [--description "…"] [--after <path>]
 *
 * Scaffolds docs/next/<path>.mdx from the template for its Diátaxis type and adds it to the Next navigation in
 * docs/docs.json, next to its siblings (or after --after). Then run `pnpm dev:website` and open the printed URL.
 *
 *   pnpm docs:new how-to/rotate-secrets --type how-to --title "Rotate secrets"
 */
import fs from "node:fs"
import path from "node:path"
import { PAGE_TYPES } from "../lib/docs/constants"
import { DOCS_DIR, pathToUrl } from "../lib/docs/source"

const args = process.argv.slice(2)
const flag = (name: string) => {
  const i = args.indexOf(`--${name}`)
  return i >= 0 ? args[i + 1] : undefined
}
const rel = args
  .find((a, i) => !a.startsWith("--") && !args[i - 1]?.startsWith("--"))
  ?.replace(/^\/?(docs\/)?(next\/)?/, "")
  .replace(/\.mdx$/, "")

if (!rel) {
  console.error(
    'usage: pnpm docs:new <path under docs/next> [--title "…"] [--type how-to] [--description "…"] [--after <path>]',
  )
  process.exit(1)
}

const type = (flag("type") ??
  (rel.startsWith("reference/")
    ? "reference"
    : rel.startsWith("tutorials/")
      ? "tutorial"
      : "how-to")) as (typeof PAGE_TYPES)[number]
if (!PAGE_TYPES.includes(type)) {
  console.error(`--type must be one of ${PAGE_TYPES.join(", ")}`)
  process.exit(1)
}
const title =
  flag("title") ??
  rel
    .split("/")
    .pop()!
    .replace(/-/g, " ")
    .replace(/^\w/, (c) => c.toUpperCase())
const description = flag("description") ?? "TODO: one sentence on what the reader gets from this page."

// The page must stay inside docs/next: no `..`, `.` or empty segments, and the resolved file under that folder
const nextDir = path.resolve(DOCS_DIR, "next")
const file = path.resolve(nextDir, `${rel}.mdx`)
if (rel.split("/").some((s) => s === "" || s === "." || s === "..") || !file.startsWith(nextDir + path.sep)) {
  console.error(`"${rel}" is not a path inside docs/next`)
  process.exit(1)
}

if (fs.existsSync(file)) {
  console.error(`docs/next/${rel}.mdx already exists`)
  process.exit(1)
}

/** Diátaxis templates: the sections each kind of page needs, as prompts the writer replaces. */
const BODY: Record<(typeof PAGE_TYPES)[number], string> = {
  "how-to": `{/* How-to: one task, for a reader who already knows iii. Steps, not explanations. */}

## Before you start

- A running iii project ([Quickstart](/next/quickstart))

## Steps

<Steps>
  <Step title="First step">
    What to do, and the command or code for it.
  </Step>
  <Step title="Second step">
    …
  </Step>
</Steps>

## Check that it works

How the reader confirms the result.

## Next

- [Related page](/next/using-iii/functions)
`,
  tutorial: `{/* Tutorial: a guided lesson that ends with something working. Every step runs. */}

In this tutorial you will …

## 1. Set up

\`\`\`bash
iii project init my-project
\`\`\`

## 2. …

<Tabs>
  <Tab title="Node / TypeScript">
    \`\`\`typescript src/index.ts
    // …
    \`\`\`
  </Tab>
  <Tab title="Python">
    \`\`\`python
    # …
    \`\`\`
  </Tab>
  <Tab title="Rust">
    \`\`\`rust
    // …
    \`\`\`
  </Tab>
  <Tab title="Go">
    \`\`\`go
    // …
    \`\`\`
  </Tab>
</Tabs>

## What you built
`,
  reference: `{/* Reference: complete and exact. Describe, don't teach. */}

## Fields

<ParamField body="name" type="string" required>
  What it is.
</ParamField>
`,
  explanation: `{/* Explanation: the why. Background, design, trade-offs. No steps. */}

## The idea

## How it works

\`\`\`mermaid
flowchart LR
  A[Worker] --> E[Engine] --> B[Worker]
\`\`\`

## Trade-offs
`,
}

// Add to the Next navigation: after --after, else after the last sibling in the same folder, else the first group
const configPath = path.join(DOCS_DIR, "docs.json")
const config = JSON.parse(fs.readFileSync(configPath, "utf8"))
const nextVersion = config.navigation.versions.find((v: { tag?: string }) => v.tag === "Next")
const entry = `next/${rel}`
const after = flag("after") ? `next/${flag("after")!.replace(/^\/?(docs\/)?(next\/)?/, "")}` : undefined
const folder = `next/${path.posix.dirname(rel)}/`

type Group = { group: string; pages: (string | Group)[] }
let placed: string | undefined
const place = (pages: (string | Group)[], groupName: string): boolean => {
  const anchor = after
    ? pages.indexOf(after)
    : pages.reduce((last, p, i) => (typeof p === "string" && p.startsWith(folder) ? i : last), -1)
  if (anchor >= 0) {
    pages.splice(anchor + 1, 0, entry)
    placed = groupName
    return true
  }
  return pages.some((p) => typeof p !== "string" && place(p.pages, `${groupName} › ${p.group}`))
}
for (const tab of nextVersion.tabs) {
  const groups: Group[] = tab.groups ?? [{ group: tab.tab, pages: tab.pages ?? [] }]
  if (groups.some((g) => place(g.pages, `${tab.tab} › ${g.group}`))) break
}
if (!placed) {
  // The first Next tab, whether it has groups or only pages
  const tab = nextVersion?.tabs?.[0]
  const first: Group | undefined = tab?.groups?.[0]
  if (first && Array.isArray(first.pages)) {
    first.pages.push(entry)
    placed = `${tab.tab} › ${first.group}`
  } else if (tab && Array.isArray(tab.pages)) {
    tab.pages.push(entry)
    placed = tab.tab
  } else {
    console.error("docs.json: the first Next tab has neither groups nor pages, so the page has nowhere to go")
    process.exit(1)
  }
}

// Written only once it has a place in the navigation. JSON strings are valid YAML double-quoted scalars, so
// quotes, backslashes and newlines in the title or description stay as typed.
fs.mkdirSync(path.dirname(file), { recursive: true })
fs.writeFileSync(
  file,
  `---
title: ${JSON.stringify(title)}
description: ${JSON.stringify(description)}
owner: "devrel"
type: "${type}"
---

${BODY[type]}`,
)
// Same formatting pin_docs.py writes, so the diff is one line
fs.writeFileSync(configPath, `${JSON.stringify(config, null, 2)}\n`)

console.log(`created  docs/next/${rel}.mdx  (${type})`)
console.log(`added    "${entry}" to docs.json → ${placed}`)
console.log(`preview  http://localhost:3100${pathToUrl(entry)}  (pnpm dev:website)`)
console.log(`then     pnpm docs:check --only=next/${rel}`)
