import type { MDXComponents } from 'mdx/types'
import Link from 'next/link'
import type { ComponentProps, ReactNode } from 'react'
import {
  Accordion,
  AccordionGroup,
  Card,
  CardGroup,
  Expandable,
  Frame,
  ParamField,
  ResponseField,
  Step,
  Steps,
  Visibility,
} from './blocks'
import { Callout, Check, Danger, Info, Note, Tip, Warning } from './callout'
import { CodeBlock } from './code-block'
import { Mermaid } from './mermaid'
import { Release } from './release'
import { CodeGroup, Tab, Tabs } from './tabs'

function heading(Tag: 'h2' | 'h3' | 'h4') {
  return function Heading({ id, children, ...props }: ComponentProps<'h2'>) {
    return (
      <Tag id={id} {...props}>
        {id ? (
          <a href={`#${id}`} className="docs-anchor" data-plain>
            <span aria-hidden className="font-mono text-[0.8em]">
              #
            </span>
            <span className="sr-only">Link to this section</span>
          </a>
        ) : null}
        {children}
      </Tag>
    )
  }
}

function Anchor({ href = '', children, ...props }: ComponentProps<'a'>) {
  if (href.startsWith('/') && !/\.(md|txt|png|jpe?g|gif|svg|mp4|webp)(#|$)/.test(href)) {
    return (
      <Link href={href} {...props}>
        {children}
      </Link>
    )
  }
  if (/^https?:\/\//.test(href)) {
    return (
      <a href={href} target="_blank" rel="noopener noreferrer" {...props}>
        {children}
      </a>
    )
  }
  return (
    <a href={href} {...props}>
      {children}
    </a>
  )
}

function Table({ children, ...props }: ComponentProps<'table'>) {
  return (
    <div className="docs-table docs-scroll">
      <table {...props}>{children}</table>
    </div>
  )
}

/** Mintlify components the content uses, by the same names, so no page has to change. */
export const mdxComponents: MDXComponents = {
  h2: heading('h2'),
  h3: heading('h3'),
  h4: heading('h4'),
  a: Anchor,
  table: Table,
  pre: CodeBlock as MDXComponents['pre'],
  Tabs,
  Tab,
  CodeGroup,
  Note,
  Info,
  Tip,
  Warning,
  Warn: Warning,
  Danger,
  Check,
  Callout,
  ParamField,
  ResponseField,
  Expandable,
  Card,
  CardGroup,
  Columns: CardGroup,
  Accordion,
  AccordionGroup,
  Steps,
  Step,
  Frame,
  Update: Release,
  Visibility,
  Mermaid,
}

export type { ReactNode }
