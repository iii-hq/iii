# Writing iii docs

The docs site is part of the iii.dev Next.js app (`website/`), and it reads this folder directly. You write the same
MDX files in the same places, and the release flow in [RELEASING.md](./RELEASING.md) is unchanged.

## The loop

```bash
pnpm dev:website                                         # http://localhost:3100/docs/next
pnpm --filter iii-website docs:new how-to/rotate-secrets --title "Rotate secrets" --type how-to
pnpm --filter iii-website docs:check                     # before you open a PR
```

- **Edit** `docs/next/**/*.mdx`, save, and refresh the browser. If the MDX doesn't parse, the page shows the
  file and line instead of a stack trace.
- **Add a page** with `docs:new`. It writes the file from a template for its type and adds it to the Next
  navigation in `docs.json`, next to the pages in the same folder (`--after <path>` puts it somewhere else).
- **Check** with `docs:check`. It fails on MDX that doesn't parse, components the site doesn't have, internal links
  to missing pages, `docs.json` entries with no file, and missing `title`/`description`. It warns about pages no
  navigation reaches. Errors print as `docs/next/page.mdx:42`. `--only=next/how-to` narrows the check, and `--all`
  adds the archived versions (as warnings).

## Frontmatter

```yaml
---
title: "Observers"                      # page title and search result
description: "When one function runs, run another."   # the lead under the title, search snippet, meta description
type: "how-to"                          # tutorial | how-to | reference | explanation (shown as a badge)
owner: "devrel"
sidebarTitle: "Observers"               # optional, a shorter sidebar label
---
```

## Components

The same names Mintlify used, so existing pages need no changes.

| Component | Use it for |
| --- | --- |
| `<Tabs>` / `<Tab title="Python">` | Alternatives. Each tab group switches on its own and opens on its first tab, so put `Node / TypeScript` first and use the titles `Node / TypeScript`, `Python`, `Rust`, `Go` for SDK code (they get the language logos). |
| `<CodeGroup>` | Code blocks side by side; each block's title is its tab. |
| `<Note>` `<Info>` `<Tip>` `<Warning>` `<Danger>` `<Check>` `<Callout type="…">` | Callouts, with an optional `title`. |
| `<ParamField body="name" type="string" required>` / `<ResponseField name="…" type="…" default="…">` | API fields. |
| `<Expandable title="properties">` | Nested fields, closed by default. |
| `<Card title href icon>` / `<CardGroup cols={2}>` | Links to other pages. `icon` takes Font Awesome names such as `terminal`, `bolt` or `server`. |
| `<Accordion title>` / `<AccordionGroup>` | Collapsible details. |
| `<Steps>` / `<Step title>` | Numbered procedures. |
| `<Frame caption>` | An image or video with a border and caption. |
| `<Update label="0.28.0" description="December 2026">` | Changelog entries. Each label is listed in "On this page". |
| `<Visibility for="agents">` | Text only for the Markdown twin that agents read (`for="humans"` is the reverse). |

### Code blocks

````md
```typescript src/index.ts {4-6}
```
````

The language comes first, then an optional filename (or `title="…"`), then the lines to highlight. A
` ```mermaid ` block renders as a diagram that follows the light and dark theme.

### Links

Write links relative to the file (`./install`, `../using-iii/observers#filters`), as before. The build turns them
into absolute URLs, and `docs:check` reports any that don't resolve.

## What readers and agents get from each page

- Rendered page at `/docs/next/<path>`, with breadcrumb, table of contents, previous/next and an edit link.
- Markdown twin at `/docs/next/<path>.md` (Copy page, View as Markdown, Open in Claude or ChatGPT).
- Search records for each section (⌘K), and AI chunks the Ask iii assistant answers from (⌘I).
- `/docs/llms.txt` and `/docs/llms-full.txt` cover the Latest version.
