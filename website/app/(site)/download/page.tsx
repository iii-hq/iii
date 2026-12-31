import type { Metadata } from 'next'

import { cliTabs } from '@/components/download/cli-tabs'
import { DownloadPage } from '@/components/download/download-page'
import { wideContainer } from '@/components/landing/section'
import { Footer } from '@/components/site/footer'
import { SiteHeader } from '@/components/site/site-header'
import { pageMetadata } from '@/lib/seo'

export const metadata: Metadata = pageMetadata({
  title: 'Download iii: the CLI, and the alpha apps for Mac, iPhone and Android',
  description:
    'Install the iii CLI with one command, or try the apps in alpha: a universal macOS build for Apple silicon and Intel, and iii Mobile on TestFlight and Google Play.',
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
