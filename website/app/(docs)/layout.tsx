import { GeistPixelCircle } from 'geist/font/pixel'
import type { Metadata, Viewport } from 'next'
import { Geist_Mono, Inter } from 'next/font/google'
import { ThemeProvider as NextThemesProvider } from 'next-themes'

import '../(site)/globals.css'
import './docs.css'
import { AskPanel } from '@/components/docs/ask-panel'
import { DocsProvider } from '@/components/docs/docs-provider'
import { InstallRecipeEnhancer } from '@/components/docs/install-recipe'
import { SearchDialog } from '@/components/docs/search-dialog'
import { AnalyticsHead, AnalyticsNoScript } from '@/components/site/analytics'
import { CookieBanner } from '@/components/site/cookie-banner'
import { InstallCopyListener } from '@/components/site/install-copy-listener'
import { icons, site } from '@/lib/seo'
import { cn } from '@/lib/utils'

const fontSans = Inter({ subsets: ['latin'], variable: '--font-sans' })
const fontMono = Geist_Mono({ subsets: ['latin'], variable: '--font-mono' })

export const metadata: Metadata = {
  metadataBase: new URL(site.url),
  title: { default: 'iii docs', template: '%s | iii docs' },
  description: 'Documentation for iii: one primitive, the Function, and two operators, call and observe.',
  applicationName: site.name,
  icons,
  openGraph: { type: 'website', siteName: 'iii docs', locale: site.locale },
  twitter: { card: 'summary_large_image', site: site.twitter },
}

export const viewport: Viewport = {
  themeColor: [
    { media: '(prefers-color-scheme: light)', color: '#fcfcfc' },
    { media: '(prefers-color-scheme: dark)', color: '#0b0b0b' },
  ],
}

/**
 * Root layout for /docs. Unlike the marketing site (dark only), docs follow the reader's system theme and offer a
 * toggle: people read docs for hours, in every kind of light. Search and Ask iii live here so they keep their state
 * across page navigations.
 */
export default function DocsRootLayout({ children }: { children: React.ReactNode }) {
  return (
    <html
      lang="en"
      suppressHydrationWarning
      className={cn('antialiased', fontSans.variable, fontMono.variable, GeistPixelCircle.variable)}
    >
      <head>
        <AnalyticsHead />
      </head>
      <body>
        <AnalyticsNoScript />
        <InstallCopyListener />
        <NextThemesProvider attribute="class" defaultTheme="system" enableSystem disableTransitionOnChange>
          <DocsProvider>
            {children}
            <SearchDialog />
            <InstallRecipeEnhancer />
            <AskPanel />
            <CookieBanner />
          </DocsProvider>
        </NextThemesProvider>
      </body>
    </html>
  )
}
