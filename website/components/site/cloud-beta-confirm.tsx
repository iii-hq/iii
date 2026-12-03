'use client'

import { useEffect, useRef, useState } from 'react'

import { CloudBetaIntro } from '@/components/site/cloud-beta-intro'
import { Button, buttonVariants } from '@/components/ui/button'
import { confirmCloudBeta } from '@/lib/cloud-beta'
import { links } from '@/lib/site'
import { cn } from '@/lib/utils'

const link =
  'rounded-sm text-foreground underline decoration-foreground/30 underline-offset-4 outline-none transition-colors hover:decoration-foreground/60 focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2'
const action = 'mt-8 h-11 w-full text-[15px]'

/**
 * /cloud-beta-confirm, where the emailed link lands. The token rides after `#`, so it never reaches a server log; it
 * is read once and dropped from the address bar. Only the click confirms, so a mail scanner that opens the link signs
 * no one up. The outcome replaces the message in place: on the waitlist, or a link that didn't work with the way back
 * to the form.
 */
export function CloudBetaConfirm() {
  const [token, setToken] = useState<string | null>(null)
  const [state, setState] = useState<'loading' | 'idle' | 'sending' | 'failed' | 'confirmed' | 'invalid'>('loading')

  // Read once: the hash is cleared right after, and a second run of this effect (React's StrictMode in dev) must not
  // take the cleared address bar for a missing token.
  const read = useRef<string | null | undefined>(undefined)

  useEffect(() => {
    if (read.current === undefined) read.current = new URLSearchParams(window.location.hash.slice(1)).get('token')
    const found = read.current
    if (!found) {
      setState('invalid')
      return
    }
    setToken(found)
    setState('idle')
    window.history.replaceState(null, '', window.location.pathname)
  }, [])

  async function confirm() {
    if (!token) return
    setState('sending')
    const result = await confirmCloudBeta(token)
    setState(result === 'confirmed' ? 'confirmed' : result === 'invalid' ? 'invalid' : 'failed')
  }

  if (state === 'confirmed') {
    return (
      <CloudBetaIntro key="confirmed" title="You're on the list">
        <p>
          Thanks for confirming. We're letting teams into iii Cloud over the next few weeks, and we'll email you when
          you get access.
        </p>
        <p>
          In the meantime, try out iii locally by{' '}
          <a href={links.install} className={link}>
            installing it
          </a>{' '}
          or tell us what you plan to run on{' '}
          <a href={links.discord} className={link}>
            Discord
          </a>
          .
        </p>
      </CloudBetaIntro>
    )
  }

  if (state === 'invalid') {
    return (
      <>
        <CloudBetaIntro key="invalid" title="This link didn't work">
          <p>This confirmation link has expired or is no longer valid. Sign up again and we'll send you a new one.</p>
        </CloudBetaIntro>
        <a href="/cloud-beta" className={cn(buttonVariants({ size: 'lg' }), action)}>
          Sign up again
        </a>
      </>
    )
  }

  return (
    <>
      <CloudBetaIntro key="confirm" title="Confirm your email">
        <p>One last step: confirm your email address to join the iii Cloud beta waitlist.</p>
      </CloudBetaIntro>
      <Button size="lg" className={action} onClick={confirm} disabled={state === 'loading' || state === 'sending'}>
        {state === 'sending' ? 'Confirming…' : 'Confirm email'}
      </Button>
      <output aria-live="polite" className={cn('mt-3 text-[13px] text-fail', state === 'failed' ? 'block' : 'sr-only')}>
        {state === 'failed' ? 'Unable to confirm right now. Check your connection and try again.' : ''}
      </output>
    </>
  )
}
