import Link from 'next/link'
import type { ReactNode } from 'react'
import { cn } from '@/lib/utils'
import { Arrow, Chevron } from '../chevron'
import { iconFor } from '../icons'

/* ---------- API fields ---------- */

type FieldProps = {
  name?: string
  body?: string
  query?: string
  path?: string
  header?: string
  type?: string
  default?: string
  required?: boolean
  deprecated?: boolean
  children?: ReactNode
}

/** `<ParamField body="name" type="string">` and `<ResponseField name="…" type="…">`: one row in a field list. */
function Field({
  label,
  type,
  required,
  deprecated,
  defaultValue,
  children,
}: {
  label?: string
  type?: string
  required?: boolean
  deprecated?: boolean
  defaultValue?: string
  children?: ReactNode
}) {
  return (
    <div className="border-b py-4 first:pt-1 last:border-b-0 [.docs-expandable_&]:py-3">
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 font-mono text-[13px]">
        {label ? <span className="font-semibold text-foreground">{label}</span> : null}
        {type ? (
          <span className="rounded-md bg-secondary px-1.5 py-0.5 text-[12px] text-muted-foreground">{type}</span>
        ) : null}
        {required ? (
          <span className="rounded-md bg-[color-mix(in_oklch,var(--fail)_12%,transparent)] px-1.5 py-0.5 text-[11px] text-(--fail)">
            required
          </span>
        ) : null}
        {deprecated ? (
          <span className="rounded-md bg-secondary px-1.5 py-0.5 text-[11px] text-muted-foreground line-through">
            deprecated
          </span>
        ) : null}
        {defaultValue !== undefined ? (
          <span className="text-[12px] text-muted-foreground">
            default: <code className="text-foreground">{String(defaultValue)}</code>
          </span>
        ) : null}
      </div>
      {children ? <div className="docs-nested mt-2 text-[15px] [&_p]:mb-2">{children}</div> : null}
    </div>
  )
}

export function ParamField({
  body,
  query,
  path,
  header,
  name,
  type,
  required,
  deprecated,
  children,
  ...rest
}: FieldProps) {
  return (
    <Field
      label={body ?? query ?? path ?? header ?? name}
      type={type}
      required={required}
      deprecated={deprecated}
      defaultValue={rest.default}
    >
      {children}
    </Field>
  )
}

export function ResponseField({ name, type, required, deprecated, children, ...rest }: FieldProps) {
  return (
    <Field label={name} type={type} required={required} deprecated={deprecated} defaultValue={rest.default}>
      {children}
    </Field>
  )
}

/** Nested properties under a field, closed by default. */
export function Expandable({
  title = 'properties',
  defaultOpen,
  children,
}: {
  title?: string
  defaultOpen?: boolean
  children?: ReactNode
}) {
  return (
    <details className="docs-expandable group/exp mt-3 rounded-lg border" open={defaultOpen}>
      <summary className="flex cursor-pointer list-none items-center gap-1.5 px-3 py-2 text-[13px] text-muted-foreground outline-none hover:text-foreground focus-visible:text-foreground [&::-webkit-details-marker]:hidden">
        <Chevron className="size-3.5 transition-transform group-open/exp:rotate-90" />
        <span>
          <span className="group-open/exp:hidden">Show</span>
          <span className="hidden group-open/exp:inline">Hide</span> {title}
        </span>
      </summary>
      <div className="border-t px-4">{children}</div>
    </details>
  )
}

/* ---------- Cards ---------- */

export function Card({
  title,
  href,
  icon,
  children,
}: {
  title?: string
  href?: string
  icon?: string
  children?: ReactNode
}) {
  const Icon = iconFor(icon)
  const external = href ? /^https?:\/\//.test(href) : false
  const inner = (
    <>
      <span className="mb-3 flex size-8 items-center justify-center rounded-lg border bg-faint text-foreground transition-colors group-hover/card:border-line-strong">
        <Icon className="size-4" />
      </span>
      <span className="flex items-center gap-1 font-semibold text-[15px] text-foreground">
        {title}
        {href ? (
          <Arrow
            direction={external ? 'up-right' : 'right'}
            className={cn(
              'size-3.5 text-muted-foreground opacity-0 transition-[opacity,translate] duration-150 group-hover/card:opacity-100',
              external ? '' : 'group-hover/card:translate-x-0.5',
            )}
          />
        ) : null}
      </span>
      {children ? (
        <span className="docs-nested mt-1 block text-[14px] text-muted-foreground leading-relaxed [&_p]:mb-0">
          {children}
        </span>
      ) : null}
    </>
  )
  const className =
    'group/card flex h-full flex-col rounded-xl border bg-card p-4 no-underline! transition-[border-color,background-color] duration-150 hover:border-line-strong hover:bg-faint'
  if (!href) return <div className={className}>{inner}</div>
  return external ? (
    <a href={href} target="_blank" rel="noopener noreferrer" className={className} data-plain>
      {inner}
    </a>
  ) : (
    <Link href={href} className={className} data-plain>
      {inner}
    </Link>
  )
}

export function CardGroup({ cols = 2, children }: { cols?: number; children?: ReactNode }) {
  return (
    <div
      className={cn(
        'my-6 grid gap-3 sm:grid-cols-2',
        Number(cols) >= 3 && 'lg:grid-cols-3',
        Number(cols) >= 4 && 'xl:grid-cols-4',
        Number(cols) === 1 && 'sm:grid-cols-1',
      )}
    >
      {children}
    </div>
  )
}

/* ---------- Accordions ---------- */

export function Accordion({
  title,
  icon,
  iconName,
  defaultOpen,
  children,
}: {
  title?: string
  icon?: string
  iconName?: string
  defaultOpen?: boolean
  children?: ReactNode
}) {
  const name = icon ?? iconName
  const Icon = name ? iconFor(name) : null
  return (
    <details className="group/acc border-b first:border-t [.docs-accordions_&]:first:border-t-0" open={defaultOpen}>
      <summary className="flex cursor-pointer list-none items-center gap-2.5 py-3.5 font-medium text-[15px] text-foreground outline-none hover:text-foreground/80 focus-visible:underline [&::-webkit-details-marker]:hidden">
        <Chevron className="size-4 shrink-0 text-muted-foreground transition-transform duration-200 group-open/acc:rotate-90" />
        {Icon ? <Icon className="size-4 shrink-0 text-muted-foreground" /> : null}
        <span>{title}</span>
      </summary>
      <div className="docs-nested pb-4 pl-6.5">{children}</div>
    </details>
  )
}

export function AccordionGroup({ children }: { children?: ReactNode }) {
  return <div className="docs-accordions my-6 rounded-xl border px-4">{children}</div>
}

/* ---------- Steps ---------- */

/**
 * A procedure as a stepper (shadcn's installation pages use the shape): a numbered disc per step on a rule that
 * runs to the next one, the step's title as its heading, then its description and any command card.
 */
export function Steps({ children }: { children?: ReactNode }) {
  return <ol className="docs-steps relative my-8 list-none! pl-0! [counter-reset:step]">{children}</ol>
}

export function Step({ title, children }: { title?: string; children?: ReactNode }) {
  return (
    <li className="docs-step group/step relative m-0! pb-10 pl-12! [counter-increment:step] last:pb-1">
      {/* The number, drawn from the list counter so the source needs none */}
      <span
        aria-hidden
        className="absolute top-0 left-0 flex size-8 items-center justify-center rounded-full border border-foreground/[0.1] bg-background font-medium font-mono text-[13px] text-foreground shadow-[0_1px_2px_0_rgb(0_0_0/0.06)] before:content-[counter(step)] dark:bg-foreground/[0.06]"
      />
      {/* The rule to the next step */}
      <span
        aria-hidden
        className="absolute top-10 bottom-1.5 left-[15.5px] w-px bg-foreground/[0.1] group-last/step:hidden"
      />
      {title ? (
        <p className="mb-1.5! pt-[3px] font-semibold text-[17px] text-foreground leading-[1.45] tracking-[-0.015em]">
          {title}
        </p>
      ) : null}
      <div className="docs-nested [&>p]:mb-3 [&_.docs-code-frame]:my-4">{children}</div>
    </li>
  )
}

/* ---------- Media, changelog, audience ---------- */

export function Frame({ caption, children }: { caption?: string; children?: ReactNode }) {
  return (
    <figure className="my-6 overflow-hidden rounded-xl border bg-faint p-2 [&_img]:my-0! [&_img]:outline-0! [&_video]:my-0!">
      {children}
      {caption ? (
        <figcaption className="px-2 pt-2 pb-1 text-center text-[13px] text-muted-foreground">{caption}</figcaption>
      ) : null}
    </figure>
  )
}

/** Human readers see `for="humans"`; `for="agents"` content only goes into the Markdown twins. */
export function Visibility({ for: audience, children }: { for?: string; children?: ReactNode }) {
  return audience === 'agents' ? null : <>{children}</>
}
