import { Faq } from '@/components/sections/faq'
import { Footer } from '@/components/site/footer'
import { SiteHeader } from '@/components/site/site-header'
import { links } from '@/lib/site'
import { Contributors } from './contributors'
import { FinalCta } from './final-cta'
import { Hero } from './hero'
import { LiveDemo } from './live-demo'
import { Numbers } from './numbers'
import { Overview } from './overview'
import { Ownership } from './ownership'
import type { pas } from './pas'
import { Proof } from './proof'
import { wideContainer } from './section'
import { getPageStats } from './stats'
import { Story } from './story'
import { UseCases } from './use-cases'

const faqLink =
  'text-foreground underline decoration-line-strong underline-offset-4 transition-colors hover:decoration-foreground focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2 rounded-sm'

/** The iii.dev landing page: one iii graph that grows as the page scrolls. */
export async function Landing({ copy }: { copy?: typeof pas }) {
  const stats = await getPageStats()
  return (
    <>
      <SiteHeader />
      <main>
        <Hero copy={copy?.hero} />
        {/* Use cases and Numbers lead, right under the hero: what you can build, then how fast it runs (2026-10-08). */}
        <UseCases copy={copy?.useCases} />
        <Numbers copy={copy?.numbers} />
        <Overview copy={copy?.overview} />
        {/* Ownership sits before the Live demo: the 2026-10-05 sync moved it up as a top-level value prop. */}
        <Ownership stats={stats} />
        <LiveDemo copy={copy?.demo} />
        <Story copy={copy?.story} />
        <Proof copy={copy?.proof} />
        <Faq
          container={wideContainer}
          lede={
            <>
              Something else? Ask in{' '}
              <a href={links.discord} className={faqLink}>
                Discord
              </a>{' '}
              or open an issue on{' '}
              <a href={links.github} className={faqLink}>
                GitHub
              </a>
              .
            </>
          }
        />
        {/* Contributors sit between the FAQ and the close: the people already building it, then "get started". */}
        <Contributors stars={stats.stars} />
        <FinalCta copy={copy?.finalCta} />
      </main>
      <Footer container={wideContainer} />
    </>
  )
}
