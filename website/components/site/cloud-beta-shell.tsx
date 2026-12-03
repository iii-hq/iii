import type { ReactNode } from 'react'

import { Footer } from '@/components/site/footer'
import { SiteHeader } from '@/components/site/site-header'

/**
 * The frame of the iii Cloud beta pages (/cloud-beta and /cloud-beta-confirm): one 400px column, hung from a fixed
 * offset on a full screen, its text on a single leading edge. The heading and the paragraph under it come first; what to do comes last.
 */
export function CloudBetaShell({ children }: { children: ReactNode }) {
  return (
    <>
      <SiteHeader />
      {/* At least a full screen, so the footer starts below the fold. The column hangs from a fixed offset (not centred)
          so the heading stays put across pages and states: an error or a longer message grows the column downwards. */}
      <main className="mx-auto flex min-h-svh w-full max-w-[1240px] justify-center px-5 pt-[clamp(8rem,24svh,14rem)] pb-24 sm:px-6 md:px-5">
        <div className="w-full max-w-[400px]">{children}</div>
      </main>
      <Footer />
    </>
  )
}
