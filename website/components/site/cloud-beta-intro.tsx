import type { ReactNode } from 'react'

import { PixelHeading } from '@/components/site/pixel-heading'

/**
 * The pixel heading and its paragraph, shared by every state of both iii Cloud beta pages. Its own module, apart from
 * the shell, so the client confirm view can render it without pulling in the server-only header and footer.
 */
export function CloudBetaIntro({ title, children }: { title: string; children: ReactNode }) {
  return (
    <>
      <PixelHeading as="h1" className="text-[40px] leading-[1.05] tracking-[-0.01em]">
        {title}
      </PixelHeading>
      <div className="mt-4 space-y-3 text-pretty text-[15px] text-muted-foreground leading-relaxed">{children}</div>
    </>
  )
}
