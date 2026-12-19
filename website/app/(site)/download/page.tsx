import type { Metadata } from 'next'

import { cliTabs } from '@/components/download/cli-tabs'
import { DownloadPage } from '@/components/download/download-page'
import { wideContainer } from '@/components/landing/section'
import { Footer } from '@/components/site/footer'
import { SiteHeader } from '@/components/site/site-header'
import { pageMetadata } from '@/lib/seo'

export const metadata: Metadata = pageMetadata({
  title: 'Download iii: the CLI, and the app for Mac, iPhone and Android',
  description:
    'Install the iii CLI with one command, or get the app: a universal macOS build for Apple silicon and Intel, the iPhone beta on TestFlight, and iii Mobile on Google Play.',
  path: '/download',
})

export default async function Download() {
  const cli = await cliTabs()
  return (
    <>
      <SiteHeader />
      <main>
        <DownloadPage cli={cli} />
      </main>
      <Footer container={wideContainer} />
    </>
  )
}
