import path from 'node:path'
import { visit } from 'unist-util-visit'
import { localDocsUrl } from './constants'
import { DOCS_BASE, getPageByPath } from './source'

/**
 * remark plugins that make Mintlify-flavoured MDX render the same way in our pipeline.
 * Types are kept loose on purpose: the mdast + MDX node unions are wide and these plugins touch three node kinds.
 */

// biome-ignore lint/suspicious/noExplicitAny: mdast/mdx nodes
type Node = any

/**
 * Mintlify code fence meta: ```` ```typescript src/index.ts {4-11} ````, ```` ```yaml title="config.yaml" ````,
 * ```` ```rust,no_run ````. Splits it into a language Shiki knows, a title (filename or tab label) and the lines to
 * highlight, and stores them where the `pre` component can read them. Mermaid fences become `<Mermaid>`.
 */
export function remarkCodeMeta() {
  return (tree: Node) => {
    visit(tree, 'code', (node: Node, index, parent: Node) => {
      const lang = String(node.lang ?? 'text')
        .split(',')[0]
        .toLowerCase()
      let meta = String(node.meta ?? '')
      let highlight = ''
      meta = meta.replace(/\{([\d,\s-]+)\}/g, (_, lines) => {
        highlight = lines.replace(/\s/g, '')
        return ''
      })
      let title = ''
      meta = meta.replace(/title=(?:"([^"]*)"|'([^']*)')/, (_, a, b) => {
        title = a ?? b
        return ''
      })
      if (!title) title = meta.replace(/\s+/g, ' ').trim()

      if (lang === 'mermaid' && parent && typeof index === 'number') {
        parent.children[index] = {
          type: 'mdxJsxFlowElement',
          name: 'Mermaid',
          attributes: [{ type: 'mdxJsxAttribute', name: 'chart', value: node.value }],
          children: [],
        }
        return
      }

      node.lang = lang
      // @shikijs/rehype reads `meta` (for its transformers); the props land on <pre> via the transformer in mdx.ts
      node.meta = [title && `title="${title.replace(/"/g, '')}"`, highlight && `{${highlight}}`]
        .filter(Boolean)
        .join(' ')
    })
  }
}

const EXTERNAL = /^(?:[a-z][a-z0-9+.-]*:|\/\/|#)/i
const MEDIA = /\.(png|jpe?g|gif|svg|webp|avif|mp4|webm|mov)$/i

/**
 * Mintlify links are version-relative (`./install`, `../using-iii/observers`) or root-relative to the docs folder
 * (`/next/reference/filters`). Resolve both against the source file at build time so the rendered href is absolute
 * and correct whether or not the URL has a trailing slash. Media resolves to the copy under /docs (see
 * scripts/sync-docs-assets.ts).
 */
export function remarkResolveLinks(options: { pagePath: string }) {
  // Relative to the source file, as writers see it in their editor (`next/foo/index.mdx` → `next/foo`)
  const dir = path.posix.dirname(options.pagePath)

  const resolve = (href: string) => {
    if (!href || EXTERNAL.test(href)) return localDocsUrl(href)
    const [rawPath, hash = ''] = href.split('#')
    const [pathname, query = ''] = rawPath.split('?')
    if (!pathname) return href
    let target = pathname.startsWith('/')
      ? pathname.slice(1)
      : path.posix.normalize(path.posix.join(dir === '.' ? '' : dir, pathname))
    if (target.startsWith('docs/')) target = target.slice(5)
    target = target.replace(/\/$/, '').replace(/\.mdx?$/, '')
    const suffix = `${query ? `?${query}` : ''}${hash ? `#${hash}` : ''}`
    if (MEDIA.test(target)) return `${DOCS_BASE}/${target}${suffix}`
    const page = getPageByPath(target || 'index')
    return `${page ? page.url : `${DOCS_BASE}/${target}`}${suffix}`
  }

  return (tree: Node) => {
    visit(tree, (node: Node) => {
      if ((node.type === 'link' || node.type === 'image' || node.type === 'definition') && node.url) {
        node.url = resolve(node.url)
      }
      if ((node.type === 'mdxJsxFlowElement' || node.type === 'mdxJsxTextElement') && node.attributes) {
        for (const attr of node.attributes) {
          if ((attr.name === 'href' || attr.name === 'src') && typeof attr.value === 'string') {
            attr.value = resolve(attr.value)
          }
        }
      }
    })
  }
}

/**
 * Markdown that Mintlify tolerated but MDX 3 rejects, fixed before parsing. Only outside fenced code:
 * `<https://…>` autolinks become `[https://…](https://…)`.
 */
export function normalizeSource(content: string) {
  // CommonMark fences: an opening run of 3+ backticks or tildes; the block closes only at a run of the same
  // character, at least as long, with nothing but whitespace after it (or at the end of the document).
  let fence: { char: string; length: number } | null = null
  return content
    .split('\n')
    .map((line) => {
      const run = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line)
      if (fence) {
        if (run && run[1][0] === fence.char && run[1].length >= fence.length && !run[2].trim()) fence = null
        return line
      }
      // A backtick fence's info string may not contain backticks
      if (run && !(run[1][0] === '`' && run[2].includes('`'))) {
        fence = { char: run[1][0], length: run[1].length }
        return line
      }
      return line.replace(/<(https?:\/\/[^>\s]+)>/g, '[$1]($1)')
    })
    .join('\n')
}
