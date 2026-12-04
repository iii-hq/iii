import GithubSlugger from 'github-slugger'
import { toString as mdastToString } from 'mdast-util-to-string'
import remarkGfm from 'remark-gfm'
import remarkMdx from 'remark-mdx'
import remarkParse from 'remark-parse'
import remarkStringify from 'remark-stringify'
import { unified } from 'unified'
import { visit } from 'unist-util-visit'
import { SITE_ORIGIN } from './constants'
import { normalizeSource, remarkResolveLinks } from './remark'
import { type DocPage, readSource } from './source'

/**
 * Plain Markdown for agents and the AI assistant: the `.md` twin of every page, the search records and the
 * chunks the Ask iii worker retrieves from. Same source as the rendered page, links made absolute.
 */

// biome-ignore lint/suspicious/noExplicitAny: mdast nodes
type Node = any

/** `<Visibility for="humans">` is page chrome for people; `for="agents"` content is for exactly these readers. */
function remarkAgentView() {
  return (tree: Node) => {
    visit(tree, (node: Node, index, parent: Node) => {
      if (!parent || typeof index !== 'number') return
      // `{/* writer notes */}` stay in the source
      if (node.type === 'mdxFlowExpression' && /^\s*\/\*[\s\S]*\*\/\s*$/.test(node.value)) {
        parent.children.splice(index, 1)
        return index
      }
      if (node.type !== 'mdxJsxFlowElement' || node.name !== 'Visibility') return
      const audience = node.attributes?.find((a: Node) => a.name === 'for')?.value
      parent.children.splice(index, 1, ...(audience === 'humans' ? [] : node.children))
      return index
    })
  }
}

/** Every destination remarkResolveLinks resolves (links, images, reference definitions, JSX href/src), made absolute */
function remarkAbsoluteLinks() {
  const absolute = (url: string) => (url.startsWith('/') && !url.startsWith('//') ? `${SITE_ORIGIN}${url}` : url)
  return (tree: Node) => {
    visit(tree, (node: Node) => {
      if (
        (node.type === 'link' || node.type === 'image' || node.type === 'definition') &&
        typeof node.url === 'string'
      ) {
        node.url = absolute(node.url)
      }
      if ((node.type === 'mdxJsxFlowElement' || node.type === 'mdxJsxTextElement') && node.attributes) {
        for (const attr of node.attributes) {
          if ((attr.name === 'href' || attr.name === 'src') && typeof attr.value === 'string') {
            attr.value = absolute(attr.value)
          }
        }
      }
    })
  }
}

const stringifier = unified()
  .use(remarkStringify, { bullet: '-', fences: true, rule: '-' })
  .use(remarkGfm)
  .use(remarkMdx)

/** Words of a section without code blocks; every text leaf (table cells too) separated by a space. */
function plainText(nodes: Node[]) {
  const out: string[] = []
  const walk = (n: Node) => {
    if (n.type === 'code' || n.type === 'mdxFlowExpression') return
    if (typeof n.value === 'string' && (n.type === 'text' || n.type === 'inlineCode')) out.push(n.value)
    for (const c of n.children ?? []) walk(c)
  }
  for (const n of nodes) walk(n)
  return out
    .join(' ')
    .replace(/\s+/g, ' ')
    .replace(/\s([.,;:!?)])/g, '$1')
    .trim()
}

export type Section = {
  /** heading id on the rendered page, `null` for the text before the first heading */
  anchor: string | null
  heading: string | null
  depth: number
  markdown: string
  text: string
}

export type PageMarkdown = { markdown: string; sections: Section[] }

export function pageMarkdown(page: DocPage): PageMarkdown {
  const { content } = readSource(page)
  const processor = unified()
    .use(remarkParse)
    .use(remarkMdx)
    .use(remarkGfm)
    .use(remarkAgentView)
    .use(remarkResolveLinks, { pagePath: page.path })
    .use(remarkAbsoluteLinks)
  const parsed = processor.parse(normalizeSource(content)) as Node
  // Heading ids as rehype-slug gives them on the rendered page: one slugger over every heading in document order
  // (nested in components and blockquotes, and in either audience's <Visibility>), before anything is removed.
  const slugger = new GithubSlugger()
  visit(parsed, 'heading', (node: Node) => {
    node.data = { ...node.data, anchor: slugger.slug(mdastToString(node)) }
  })
  const tree = processor.runSync(parsed) as Node

  const { title, description } = page.frontmatter
  const head = `# ${title}\n\n${description ? `> ${String(description).replace(/\s+/g, ' ').trim()}\n\n` : ''}`
  const markdown = head + stringifier.stringify(tree)

  // Split at root-level h2/h3, keeping the ids given above.
  const sections: Section[] = []
  let current: { anchor: string | null; heading: string | null; depth: number; nodes: Node[] } = {
    anchor: null,
    heading: null,
    depth: 1,
    nodes: [],
  }
  const flush = () => {
    if (!current.nodes.length && current.heading === null) return
    const root = { type: 'root', children: current.nodes }
    sections.push({
      anchor: current.anchor,
      heading: current.heading,
      depth: current.depth,
      markdown: stringifier.stringify(root as Node).trim(),
      text: plainText(current.nodes),
    })
  }
  for (const node of tree.children) {
    if (node.type === 'heading') {
      if (node.depth === 2 || node.depth === 3) {
        flush()
        const text = mdastToString(node)
        current = { anchor: node.data?.anchor ?? null, heading: text, depth: node.depth, nodes: [] }
        continue
      }
    }
    current.nodes.push(node)
  }
  flush()
  return { markdown, sections }
}
