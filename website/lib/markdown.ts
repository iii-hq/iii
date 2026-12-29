import 'server-only'

import rehypeShiki from '@shikijs/rehype'
import { toJsxRuntime } from 'hast-util-to-jsx-runtime'
import type { ReactNode } from 'react'
import { Fragment, jsx, jsxs } from 'react/jsx-runtime'
import rehypeRaw from 'rehype-raw'
import rehypeSlug from 'rehype-slug'
import remarkGfm from 'remark-gfm'
import remarkParse from 'remark-parse'
import remarkRehype from 'remark-rehype'
import type { BundledLanguage } from 'shiki'
import { unified } from 'unified'
import { localDocsUrl } from './docs/constants'
import { codeThemes } from './highlight'

// The hast node types, taken from `toJsxRuntime`'s signature: `@types/hast` is
// only a transitive dependency here, so it is not importable by name.
type Nodes = Parameters<typeof toJsxRuntime>[0]
type Root = Extract<Nodes, { type: 'root' }>
type Element = Extract<Nodes, { type: 'element' }>
type Parent = Root | Element

export type Heading = { id: string; text: string; depth: 2 | 3 }

export type Rendered = {
  /** the article body as React nodes, for the children of `<Prose>` */
  content: ReactNode
  /** h2/h3 headings in document order, for a table of contents */
  headings: Heading[]
}

type Options = {
  /** rewrite an image src (e.g. a path relative to the source file) to a public URL */
  image?: (src: string) => string
  /**
   * Prefix for every `id` and same-page `#` link. Several documents rendered on
   * one page can each hand rehype-slug the same heading ("architecture"); the
   * prefix keeps their anchors distinct.
   */
  idPrefix?: string
}

/** Languages Shiki loads up front. Anything else falls back to plain text, never to an error. */
const LANGS: BundledLanguage[] = [
  'typescript',
  'tsx',
  'javascript',
  'json',
  'jsonc',
  'yaml',
  'toml',
  'bash',
  'shell',
  'rust',
  'python',
  'html',
  'css',
  'sql',
  'dockerfile',
  'mermaid',
]

const processor = unified()
  .use(remarkParse)
  .use(remarkGfm)
  .use(remarkRehype, { allowDangerousHtml: true })
  .use(rehypeRaw)
  .use(rehypeSlug)
  .use(rehypeShiki, {
    // Both themes in one pass, the same pair as every other code sample (lib/highlight.ts). Light colours are
    // inline; `.dark .shiki span` in globals.css switches to the dark variable.
    themes: codeThemes,
    defaultColor: 'light',
    langs: LANGS,
    fallbackLanguage: 'text' as BundledLanguage,
  })

/**
 * Markdown → React for the long-form pages (blog posts, tech specs). GitHub
 * flavoured, inline HTML allowed, heading ids for deep links, code through
 * Shiki with the same theme pair the landing page uses. The hast
 * tree is turned into elements directly, so no HTML string is ever injected.
 */
export async function renderMarkdown(markdown: string, options: Options = {}): Promise<Rendered> {
  const tree = (await processor.run(processor.parse(markdown))) as Root
  wrapTables(tree)
  breakInlineCode(tree)
  lazyImages(tree, options.image)
  localDocsLinks(tree)
  if (options.idPrefix) prefixIds(tree, options.idPrefix)
  const content = toJsxRuntime(tree, { Fragment, jsx, jsxs, development: false })
  return { content, headings: extractHeadings(tree) }
}

/** Depth-first walk over every element in the tree, parents before children. */
function visit(parent: Parent, fn: (node: Element, index: number, parent: Parent) => void) {
  for (let i = 0; i < parent.children.length; i++) {
    const child = parent.children[i]
    if (child.type !== 'element') continue
    fn(child, i, parent)
    visit(child, fn)
  }
}

/** Tables get a scroll box: a wide table must never widen the page on a phone. */
function wrapTables(tree: Root) {
  visit(tree, (node, index, parent) => {
    if (node.tagName !== 'table') return
    parent.children[index] = {
      type: 'element',
      tagName: 'div',
      properties: { className: ['table-scroll'] },
      children: [node],
    }
  })
}

/**
 * Inline code may wrap only at its seams: before a `.`, after a `/`, after a `::`. A `<wbr>` at each one lets a
 * narrow table column fold `options.functions.allow` into `options.functions` / `.allow` instead of splitting a word,
 * and adds nothing to copied text.
 */
const CODE_SEAM = /(?<=.)(?=\.)|(?<=\/)(?=.)|(?<=::)(?=.)/

function breakInlineCode(tree: Root) {
  visit(tree, (node, _index, parent) => {
    if (node.tagName !== 'code' || (parent.type === 'element' && parent.tagName === 'pre')) return
    node.children = node.children.flatMap((child) => {
      if (child.type !== 'text') return [child]
      return child.value.split(CODE_SEAM).flatMap((value, i): Element['children'] => {
        const text = { type: 'text' as const, value }
        return i === 0 ? [text] : [{ type: 'element', tagName: 'wbr', properties: {}, children: [] }, text]
      })
    })
  })
}

/**
 * Article images get their public URL and load lazily. They sit below the fold
 * in long posts, and React only emits preload hints for eager images, so this
 * also keeps a post's RSC payload from preloading every picture when the index
 * prefetches it.
 */
function lazyImages(tree: Root, image?: (src: string) => string) {
  visit(tree, (node) => {
    if (node.tagName !== 'img') return
    // Markdown images and raw <img> (inside a <figure>) both get the public URL.
    if (image && typeof node.properties.src === 'string') node.properties.src = image(node.properties.src)
    node.properties.loading ??= 'lazy'
    node.properties.decoding ??= 'async'
  })
}

/** Posts write docs links as `https://iii.dev/docs/…`; the page links to the docs it was built with. */
function localDocsLinks(tree: Root) {
  visit(tree, (node) => {
    if (typeof node.properties.href === 'string') node.properties.href = localDocsUrl(node.properties.href)
  })
}

/** `id="x"` → `id="<prefix>-x"`, and `href="#x"` → `href="#<prefix>-x"` to match. */
function prefixIds(tree: Root, prefix: string) {
  visit(tree, (node) => {
    const { id, href } = node.properties
    if (typeof id === 'string' && id) node.properties.id = `${prefix}-${id}`
    if (typeof href === 'string' && href.startsWith('#') && href.length > 1) {
      node.properties.href = `#${prefix}-${href.slice(1)}`
    }
  })
}

/** h2/h3 with ids, in document order; tags inside the heading are dropped for the label. */
function extractHeadings(tree: Root): Heading[] {
  const out: Heading[] = []
  visit(tree, (node) => {
    if (node.tagName !== 'h2' && node.tagName !== 'h3') return
    const id = node.properties.id
    if (typeof id !== 'string' || !id) return
    const text = toText(node).trim()
    if (text) out.push({ depth: node.tagName === 'h2' ? 2 : 3, id, text })
  })
  return out
}

/** The text content of a node, like `textContent`. */
function toText(node: Nodes): string {
  if (node.type === 'text') return node.value
  if (node.type === 'root' || node.type === 'element') return node.children.map(toText).join('')
  return ''
}

/** Words in the raw markdown, code blocks excluded. */
export function wordCount(markdown: string) {
  return markdown
    .replace(/```[\s\S]*?```/g, '')
    .split(/\s+/)
    .filter(Boolean).length
}

/** Reading time from the raw markdown, rounded up, at 220 words a minute. */
export function readingTime(markdown: string) {
  return Math.max(1, Math.ceil(wordCount(markdown) / 220))
}
