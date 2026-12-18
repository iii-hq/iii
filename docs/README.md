---
title: "iii Docs"
description:
  "A high-level overview of iii and how to work with the documentation in this directory."
owner: "devrel"
type: "explanation"
---

# iii Docs

iii is a software system that eliminates integration complexity. It organizes software around one
primitive, the Function, which you call or observe. Workers host functions, so every capability
(queues, databases, streaming, sandboxing, observability, agents, frontend UIs) can be built and composed
from the same piece. The rendered documentation site is the canonical reference; this directory
holds the MDX source, which the Next.js site in `website/` renders at `/docs`.

## Development

From the repository root:

```bash
pnpm dev:docs
```

This starts the website dev server; the docs are at `http://localhost:3100/docs`. The navigation and
redirects are in `docs.json`.

Every pull request that changes `docs/` gets a Vercel preview of the site (the `iii-website` project):
`website` lists `docs` as a workspace dependency, so Vercel counts a docs change as a website change.

## API Reference

To refresh generated SDK API reference files before previewing docs:

```bash
pnpm generate:api-docs
```

## Releasing

The docs are versioned with a Next / Latest / archive scheme. To author upcoming docs in
`docs/next/` and understand how a release promotes them into the published Latest, see
[RELEASING.md](./RELEASING.md).
