'use client'

import { AnimatePresence, motion } from 'motion/react'
import { useEffect, useState } from 'react'

import { Button } from '@/components/ui/button'
import { type Consent, readConsent, writeConsent } from '@/lib/analytics'
import { duration, easeOut } from '@/lib/motion'
import { links } from '@/lib/site'

/**
 * Cookie consent: a privacy link and two buttons, bottom centre. Same consent contract as the previous
 * site (`iii_cookie_consent` in localStorage), so a visitor who already chose is not asked again.
 */
export function CookieBanner() {
  const [open, setOpen] = useState(false)

  // Consent lives in localStorage, so the banner can only decide after mount.
  useEffect(() => {
    if (readConsent() === null) setOpen(true)
  }, [])

  function choose(value: Consent) {
    writeConsent(value)
    setOpen(false)
  }

  return (
    <AnimatePresence>
      {open ? (
        <motion.div
          role="region"
          aria-label="Cookie consent"
          className="fixed inset-x-0 bottom-0 z-[100] flex justify-center p-4 sm:p-6"
          initial={{ opacity: 0, transform: 'translateY(16px)' }}
          animate={{ opacity: 1, transform: 'translateY(0px)' }}
          exit={{ opacity: 0, transform: 'translateY(16px)', transition: { duration: duration.base } }}
          transition={{ duration: duration.slow, ease: easeOut }}
        >
          <div className="flex w-full max-w-3xl items-center gap-5 rounded-2xl border border-line-strong bg-popover p-5 text-base text-muted-foreground leading-normal sm:p-6 shadow-[0_12px_32px_-12px_oklch(0_0_0/0.6)] max-md:flex-col max-md:items-stretch">
            <p className="m-0 flex-1 text-pretty">
              <strong className="mb-1 block text-lg text-foreground">Cookie preferences</strong>
              We use cookies to understand how visitors find and use this site.{' '}
              <span className="text-foreground">You can accept or decline non-essential cookies.</span>{' '}
              <a
                href={links.privacy}
                className="rounded-sm text-foreground underline decoration-line-strong underline-offset-[3px] transition-colors hover:decoration-foreground focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2"
              >
                Privacy policy
              </a>
            </p>
            <div className="flex shrink-0 gap-2 max-md:justify-end">
              <Button variant="outline" size="lg" className="h-11 px-5 max-md:flex-1" onClick={() => choose('rejected')}>
                Decline
              </Button>
              <Button size="lg" className="h-11 px-5 max-md:flex-1" onClick={() => choose('accepted')}>
                Accept
              </Button>
            </div>
          </div>
        </motion.div>
      ) : null}
    </AnimatePresence>
  )
}
