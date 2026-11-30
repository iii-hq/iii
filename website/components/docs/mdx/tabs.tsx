'use client'

import { Tabs as BaseTabs } from '@base-ui/react/tabs'
import { Children, cloneElement, isValidElement, type ReactElement, type ReactNode, useState } from 'react'
import { BrandMark } from '../brand-marks'
import { useDocs } from '../docs-provider'
import { langLabel } from './code-block'

type TabProps = { title: string; children?: ReactNode }

/** Rendered by <Tabs>; on its own it just shows its content. */
export function Tab({ children }: TabProps) {
  return <>{children}</>
}

/**
 * One tab group. Each group keeps its own choice and always opens on its first tab, so a reader comparing the Go and
 * Python versions of one snippet changes only that snippet. The choice is also noted as the reader's language, which
 * Ask AI uses for its code examples; no other tab group follows it.
 */
function TabGroup({ titles, panels, variant }: { titles: string[]; panels: ReactNode[]; variant: 'tabs' | 'code' }) {
  const { choose } = useDocs()
  const [index, setIndex] = useState(0)

  const framed = variant === 'code'
  const list = (
    <BaseTabs.List className="docs-scroll relative inline-flex max-w-full items-center gap-0.5 overflow-x-auto rounded-[10px] bg-foreground/[0.05] p-[3px]">
      {titles.map((title, i) => (
        <BaseTabs.Tab
          key={`${title}-${i}`}
          value={i}
          className="group/tab relative z-10 inline-flex h-7 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-[7px] px-2.5 font-medium text-[13px] text-muted-foreground tracking-[-0.006em] outline-none transition-colors duration-150 hover:text-foreground focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-[-2px] data-[active]:text-foreground"
        >
          <BrandMark
            title={title}
            className="opacity-80 transition-opacity duration-150 group-hover/tab:opacity-100 group-data-[active]/tab:opacity-100"
          />
          {title}
        </BaseTabs.Tab>
      ))}
      {/* The pill: slides to the active tab (Base UI measures it into --active-tab-*) */}
      <BaseTabs.Indicator className="absolute top-(--active-tab-top) left-(--active-tab-left) h-(--active-tab-height) w-(--active-tab-width) rounded-[7px] bg-background shadow-[0_1px_2px_0_rgb(0_0_0/0.08)] ring-1 ring-foreground/[0.07] transition-[left,width] duration-200 ease-(--motion-ease-out) dark:bg-foreground/[0.1] dark:shadow-none" />
    </BaseTabs.List>
  )
  return (
    <BaseTabs.Root
      value={index}
      onValueChange={(v) => {
        const i = Number(v)
        setIndex(i)
        choose(titles[i])
      }}
      className={framed ? 'docs-code docs-code-frame' : 'my-6'}
    >
      {framed ? <div className="border-foreground/[0.07] border-b px-2 py-2">{list}</div> : list}
      {panels.map((panel, i) => (
        <BaseTabs.Panel
          // biome-ignore lint/suspicious/noArrayIndexKey: panels are positional
          key={i}
          value={i}
          keepMounted
          className={framed ? 'outline-none' : 'docs-nested pt-4 outline-none'}
        >
          {panel}
        </BaseTabs.Panel>
      ))}
    </BaseTabs.Root>
  )
}

export function Tabs({ children }: { children?: ReactNode }) {
  const tabs = Children.toArray(children).filter(isValidElement) as ReactElement<TabProps>[]
  return (
    <TabGroup
      variant="tabs"
      titles={tabs.map((t, i) => t.props.title ?? `Tab ${i + 1}`)}
      panels={tabs.map((t) => t.props.children)}
    />
  )
}

type PreElement = ReactElement<{ 'data-title'?: string; 'data-lang'?: string; bare?: boolean }>

/** Code blocks side by side: each block's title (or language) is its tab. */
export function CodeGroup({ children }: { children?: ReactNode }) {
  const blocks = Children.toArray(children).filter(isValidElement) as PreElement[]
  return (
    <TabGroup
      variant="code"
      titles={blocks.map((b) => b.props['data-title'] || langLabel(b.props['data-lang']))}
      // Server-rendered children arrive as client references, so match the code block by its props, not its type
      panels={blocks.map((b) => ('data-lang' in (b.props ?? {}) ? cloneElement(b, { bare: true }) : b))}
    />
  )
}
