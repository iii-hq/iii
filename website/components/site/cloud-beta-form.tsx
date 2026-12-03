'use client'

import { useId, useRef, useState } from 'react'

import { Button } from '@/components/ui/button'
import { type JoinResult, joinCloudBeta } from '@/lib/cloud-beta'
import { cn } from '@/lib/utils'

const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/

type Field = 'name' | 'email'

const messages: Record<Exclude<JoinResult, 'sent'>, string> = {
  invalid_email: 'Enter an email address like name@example.com.',
  invalid_name: 'Enter your name as plain text, up to 100 characters.',
  busy: 'Too many signups right now. Try again in a minute.',
  failed: 'Unable to send the link right now. Check your connection and try again.',
}

/**
 * The iii Cloud beta signup (lib/cloud-beta.ts): an optional full name and an email, posted to /api/subscribe/cloud-beta, which
 * emails a confirmation link (double opt-in). The form and the "check your inbox" note share one grid cell, so the
 * swap never moves the page; the hidden one is `inert`.
 */
export function CloudBetaForm({ className }: { className?: string }) {
  const id = useId()
  const nameRef = useRef<HTMLInputElement>(null)
  const emailRef = useRef<HTMLInputElement>(null)
  const doneRef = useRef<HTMLParagraphElement>(null)
  const [values, setValues] = useState({ name: '', email: '' })
  const [errors, setErrors] = useState<Partial<Record<Field, string>>>({})
  const [state, setState] = useState<'idle' | 'sending' | 'sent'>('idle')
  const [problem, setProblem] = useState('')
  const sent = state === 'sent'

  function update(field: Field, value: string) {
    setValues((v) => ({ ...v, [field]: value }))
    if (errors[field]) setErrors((e) => ({ ...e, [field]: undefined }))
    setProblem('')
  }

  async function submit(e: React.FormEvent<HTMLFormElement>) {
    e.preventDefault()
    const signup = { name: values.name.trim(), email: values.email.trim() }
    const found: Partial<Record<Field, string>> = {}
    if (!EMAIL_RE.test(signup.email)) found.email = messages.invalid_email
    setErrors(found)
    if (found.email) return emailRef.current?.focus()

    setState('sending')
    const result = await joinCloudBeta(signup)
    if (result === 'sent') {
      setState('sent')
      requestAnimationFrame(() => doneRef.current?.focus())
      return
    }
    setState('idle')
    if (result === 'invalid_email' || result === 'invalid_name') {
      const field = result === 'invalid_email' ? 'email' : 'name'
      setErrors({ [field]: messages[result] })
      ;(field === 'email' ? emailRef : nameRef).current?.focus()
    } else {
      setProblem(messages[result])
    }
  }

  function restart() {
    setState('idle')
    requestAnimationFrame(() => emailRef.current?.select())
  }

  const swap =
    'col-start-1 row-start-1 transition-[opacity,translate] duration-200 ease-out motion-reduce:transition-none'

  return (
    <div className={cn('grid', className)}>
      <form
        onSubmit={submit}
        noValidate
        inert={sent}
        className={cn(swap, 'flex flex-col', sent && 'invisible opacity-0')}
      >
        <div className="flex flex-col gap-4">
          <TextField
            id={`${id}-name`}
            inputRef={nameRef}
            label="Full name"
            optional
            name="name"
            autoComplete="name"
            maxLength={100}
            value={values.name}
            error={errors.name}
            onChange={(v) => update('name', v)}
          />
          <TextField
            id={`${id}-email`}
            inputRef={emailRef}
            label="Email"
            name="email"
            type="email"
            inputMode="email"
            autoComplete="email"
            spellCheck={false}
            maxLength={254}
            value={values.email}
            error={errors.email}
            onChange={(v) => update('email', v)}
          />
        </div>
        <Button type="submit" size="lg" className="mt-6 h-11 w-full text-[15px]" disabled={state === 'sending'}>
          {state === 'sending' ? 'Sending link…' : 'Join the waitlist'}
        </Button>
        <output aria-live="polite" className={cn('mt-3 text-[13px] text-fail', problem ? 'block' : 'sr-only')}>
          {problem}
        </output>
        <p className="mt-4 text-[13px] text-muted-foreground leading-relaxed">
          We'll email you a link to confirm your address, and again when you get access.{' '}
          <a
            href="/privacy-policy"
            className="rounded-sm text-foreground/80 underline decoration-foreground/30 underline-offset-4 outline-none transition-colors hover:text-foreground hover:decoration-foreground/60 focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2"
          >
            Privacy policy
          </a>
        </p>
      </form>

      {/* No live region: focus moves to its first line, which reads it out. */}
      <div
        inert={!sent}
        className={cn(swap, 'self-start', sent ? 'translate-y-0 opacity-100' : 'invisible translate-y-1 opacity-0')}
      >
        <p ref={doneRef} tabIndex={-1} className="font-medium text-[15px] text-foreground outline-none">
          Check your inbox
        </p>
        <p className="mt-1.5 text-pretty text-[15px] text-muted-foreground leading-relaxed">
          {sent ? (
            <>
              We sent a confirmation link to <span className="break-all text-foreground">{values.email.trim()}</span>.
              The link expires in 3 days.
            </>
          ) : null}
        </p>
        <button
          type="button"
          onClick={restart}
          className="mt-4 rounded-sm text-[13px] text-muted-foreground underline decoration-foreground/30 underline-offset-4 outline-none transition-colors hover:text-foreground focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2"
        >
          Use a different email
        </button>
      </div>
    </div>
  )
}

function TextField({
  id,
  label,
  optional,
  error,
  inputRef,
  onChange,
  ...input
}: {
  id: string
  label: string
  optional?: boolean
  error?: string
  inputRef?: React.Ref<HTMLInputElement>
  onChange: (value: string) => void
} & Omit<React.InputHTMLAttributes<HTMLInputElement>, 'id' | 'onChange' | 'className'>) {
  return (
    <div className="flex flex-col gap-2">
      <label htmlFor={id} className="flex items-baseline justify-between gap-3 text-[13px] text-foreground/80">
        {label}
        {optional ? <span className="text-muted-foreground">Optional</span> : null}
      </label>
      {/* 16px on phones so iOS doesn't zoom on focus; 14px from sm up. */}
      <input
        id={id}
        ref={inputRef}
        required={!optional}
        aria-invalid={error ? true : undefined}
        aria-describedby={error ? `${id}-error` : undefined}
        onChange={(e) => onChange(e.target.value)}
        className="h-11 w-full min-w-0 rounded-lg border bg-card px-3 font-sans text-base text-foreground outline-none transition-[border-color,box-shadow] duration-150 hover:border-line-strong focus:border-line-strong focus:ring-3 focus:ring-foreground/10 aria-invalid:border-fail/70 aria-invalid:focus:ring-fail/15 sm:text-[14px]"
        {...input}
      />
      {error ? (
        <p id={`${id}-error`} className="text-[13px] text-fail">
          {error}
        </p>
      ) : null}
    </div>
  )
}
