/** Shared by server and client docs code (no Node imports here). */

export const SITE_ORIGIN = 'https://iii.dev'

/** The Markdown twin of a docs page: `/docs/next/install` → `/docs/next/install.md`, `/docs` → `/docs/index.md` */
export const mdPath = (url: string) => `${url === '/docs' ? '/docs/index' : url}.md`

/** Where the Ask iii worker listens (website/docs-ai). Unset: the panel falls back to Claude and ChatGPT links. */
export const DOCS_AI_URL = process.env.NEXT_PUBLIC_DOCS_AI_URL ?? ''

/**
 * MDX components a docs page may use. `components/docs/mdx/index.tsx` implements each of them (a test keeps the two
 * in step), and `pnpm docs:check` rejects any other capitalised tag before it can break a page.
 */
export const DOCS_COMPONENTS = [
  'Tabs',
  'Tab',
  'CodeGroup',
  'Note',
  'Info',
  'Tip',
  'Warning',
  'Warn',
  'Danger',
  'Check',
  'Callout',
  'ParamField',
  'ResponseField',
  'Expandable',
  'Card',
  'CardGroup',
  'Columns',
  'Accordion',
  'AccordionGroup',
  'Steps',
  'Step',
  'Frame',
  'Update',
  'Visibility',
  'Mermaid',
] as const

export const PAGE_TYPES = ['tutorial', 'how-to', 'reference', 'explanation'] as const
