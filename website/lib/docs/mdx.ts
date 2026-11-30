import 'server-only'

import fs from 'node:fs'
import { compile, run } from '@mdx-js/mdx'
import rehypeShiki from '@shikijs/rehype'
import { toString as hastToString } from 'hast-util-to-string'
import type { MDXContent } from 'mdx/types'
import * as runtime from 'react/jsx-runtime'
import rehypeSlug from 'rehype-slug'
import remarkGfm from 'remark-gfm'
import type { BundledLanguage, ShikiTransformer } from 'shiki'
import { visit } from 'unist-util-visit'
import { normalizeSource, remarkCodeMeta, remarkResolveLinks } from './remark'
import { type DocPage, readSource } from './source'

export type TocEntry = {
  id: string
  text: string
  depth: 2 | 3
  /** Changelog entries: the release date (`<Update description>`) */
  note?: string
}

export type CompiledPage = {
  Content: MDXContent
  toc: TocEntry[]
}

// biome-ignore lint/suspicious/noExplicitAny: hast nodes
type Node = any

/** Languages loaded up front; anything else loads lazily, and unknown ones fall back to plain text. */
const LANGS: BundledLanguage[] = ['typescript', 'tsx', 'python', 'rust', 'go', 'bash', 'json', 'yaml', 'toml']

/** Docs code themes: min-light on the light theme (near-monochrome, quiet on white), Vesper on dark like the rest of the site. */
const DOCS_CODE_THEMES = { light: 'min-light', dark: 'vesper' } as const

const SHELLS = new Set(['bash', 'sh', 'shell', 'zsh', 'console'])

/** Reads `title="…"` and `{1,4-6}` from the fence meta that remarkCodeMeta normalised. */
const metaTransformer: ShikiTransformer = {
  name: 'iii-docs-meta',
  pre(node) {
    const raw = String((this.options.meta as { __raw?: string } | undefined)?.__raw ?? '')
    const title = raw.match(/title="([^"]*)"/)?.[1]
    if (title) node.properties['data-title'] = title
    node.properties['data-lang'] = this.options.lang
    // A one-line shell command gets a `$` prompt (drawn in CSS, so it isn't copied). Multi-line shell blocks mix
    // commands, comments and output, so they stay as written.
    const lines = this.source.trim().split('\n')
    if (SHELLS.has(String(this.options.lang)) && lines.length === 1 && !lines[0].startsWith('#')) {
      node.properties['data-prompt'] = ''
    }
  },
  line(node, line) {
    const raw = String((this.options.meta as { __raw?: string } | undefined)?.__raw ?? '')
    const spec = raw.match(/\{([\d,-]+)\}/)?.[1]
    if (!spec) return
    const hit = spec.split(',').some((part) => {
      const [a, b] = part.split('-').map(Number)
      return b ? line >= a && line <= b : line === a
    })
    if (hit) this.addClassToHast(node, 'highlighted')
  },
}

/** Same id the Update component gives its section */
export const updateId = (label: string) =>
  label
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-|-$/g, '')

/**
 * Root-level h2/h3 only: headings inside tabs, accordions and fields are not page sections. Changelog entries
 * (`<Update label="0.27.0">`) are the sections of the changelog, so each one is listed.
 */
function rehypeToc() {
  return (tree: Node, file: Node) => {
    const toc: TocEntry[] = []
    // <Visibility> only chooses an audience, so its children count as top level (the changelog sits inside one).
    // `for="agents"` renders nothing on the page, so its headings have no target and stay out of the TOC.
    const topLevel = (nodes: Node[]): Node[] =>
      nodes.flatMap((n) => {
        if (n.type !== 'mdxJsxFlowElement' || n.name !== 'Visibility') return [n]
        const audience = n.attributes?.find((a: Node) => a.name === 'for')?.value
        return audience === 'agents' ? [] : topLevel(n.children ?? [])
      })
    for (const node of topLevel(tree.children)) {
      if (node.type === 'element' && (node.tagName === 'h2' || node.tagName === 'h3') && node.properties?.id) {
        toc.push({ id: String(node.properties.id), text: hastToString(node), depth: node.tagName === 'h2' ? 2 : 3 })
      } else if (node.type === 'mdxJsxFlowElement' && node.name === 'Update') {
        const attr = (name: string) => node.attributes?.find((a: Node) => a.name === name)?.value
        const label = attr('label')
        if (typeof label !== 'string') continue
        const description = attr('description')
        toc.push({
          id: updateId(label),
          text: label,
          depth: 2,
          note: typeof description === 'string' ? description : undefined,
        })
        // The release's own h2s are its highlights: handed to <Update> so the card can list them up front
        const highlights: { id: string; text: string }[] = []
        visit(node, 'element', (el: Node) => {
          if (el.tagName === 'h2' && el.properties?.id)
            highlights.push({ id: String(el.properties.id), text: hastToString(el) })
        })
        node.attributes.push({ type: 'mdxJsxAttribute', name: 'highlights', value: JSON.stringify(highlights) })
      }
    }
    file.data.toc = toc
  }
}

const compiled = new Map<string, Promise<CompiledPage>>()

/**
 * Compiles one docs page to a React component plus its table of contents. Cached per build process; in dev the
 * cache key includes the file's mtime, so a saved edit shows on the next refresh.
 */
export function compilePage(page: DocPage): Promise<CompiledPage> {
  const key = process.env.NODE_ENV === 'development' ? `${page.path}@${fs.statSync(page.file).mtimeMs}` : page.path
  let pending = compiled.get(key)
  if (!pending) {
    pending = doCompile(page)
    compiled.set(key, pending)
    pending.catch(() => compiled.delete(key))
  }
  return pending
}

async function doCompile(page: DocPage): Promise<CompiledPage> {
  const { content } = readSource(page)
  const file = await compile(
    { value: normalizeSource(content), path: page.file },
    {
      outputFormat: 'function-body',
      development: false,
      remarkPlugins: [remarkGfm, remarkCodeMeta, [remarkResolveLinks, { pagePath: page.path }]],
      rehypePlugins: [
        rehypeSlug,
        rehypeToc,
        [
          rehypeShiki,
          {
            themes: DOCS_CODE_THEMES,
            defaultColor: 'light',
            langs: LANGS,
            lazy: true,
            fallbackLanguage: 'text',
            transformers: [metaTransformer],
          },
        ],
      ],
    },
  )
  const { default: Content } = await run(String(file), { ...runtime, baseUrl: import.meta.url })
  return { Content, toc: (file.data.toc as TocEntry[]) ?? [] }
}
