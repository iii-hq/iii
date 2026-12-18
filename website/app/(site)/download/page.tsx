import type { Metadata } from 'next'

import { DownloadPage } from '@/components/download/download-page'
import { wideContainer } from '@/components/landing/section'
import { Footer } from '@/components/site/footer'
import { SiteHeader } from '@/components/site/site-header'
import { pageMetadata } from '@/lib/seo'

export const metadata: Metadata = pageMetadata({
  title: 'Download the iii app for Mac, iPhone and Android',
  description:
    'Get the iii app: a universal macOS build for Apple silicon and Intel, the iPhone beta on TestFlight, and iii Mobile on Google Play.',
  path: '/download',
})

export default function Download() {
  return (
    <>
      <SiteHeader />
      <main>
        <DownloadPage />
      </main>
      <Footer container={wideContainer} />
    </>
  )
}
