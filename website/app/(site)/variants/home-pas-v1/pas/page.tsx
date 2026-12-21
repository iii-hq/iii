import { Landing } from '@/components/landing/landing'
import { pas } from '@/components/landing/pas'
import { faqs } from '@/components/sections/faq'
import { JsonLd } from '@/components/site/json-ld'
import { faqJsonLd, pageMetadata, siteJsonLd } from '@/lib/seo'

export const metadata = pageMetadata({
  title: `iii: ${pas.hero.headline.join(' ')}`,
  description: pas.hero.copy,
  canonical: '/',
})

export default function Page() {
  return (
    <>
      <Landing copy={pas} />
      <JsonLd data={siteJsonLd()} />
      <JsonLd data={faqJsonLd(faqs)} />
    </>
  )
}
