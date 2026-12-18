import { ArrowRightIcon } from 'lucide-react'

import { EmailSignup } from '@/components/site/email-signup'
import { PixelHeading } from '@/components/site/pixel-heading'
import { Reveal } from '@/components/site/reveal'
import { tokenize } from '@/lib/highlight'
import { links } from '@/lib/site'

import { hero } from './content'
import { InstallCommand, type InstallTab } from './install-command'

/** The install paths from the content file, each command tokenized once on the server for the card. */
async function installTabs(): Promise<InstallTab[]> {
  return Promise.all(
    hero.install.tabs.map(async (tab) => {
      const commands = tab.steps.flatMap((step) => ('command' in step ? [step.command] : []))
      const lang = 'lang' in tab ? tab.lang : 'bash'
      const tokens = await Promise.all(commands.map((command) => tokenize(command, lang)))
      return {
        id: tab.id,
        label: tab.label,
        prompt: 'prompt' in tab ? tab.prompt : '$',
        commands: commands.map((command, i) => ({ command, tokens: tokens[i].flat() })),
      }
    }),
  )
}

export async function Hero() {
  const tabs = await installTabs()
  return (
    // biome-ignore lint/correctness/useUniqueElementIds: The page has one hero and this is its public anchor.
    <section id="hero" aria-labelledby="hero-title" className="relative overflow-hidden">
      <div className="mx-auto flex w-full max-w-[1240px] flex-col items-center px-5 pt-32 pb-14 sm:px-6 sm:pt-36 sm:pb-16 md:px-5 lg:pt-44 lg:pb-24">
        {/* A 680px column centred on the page (840px on desktop, room for the headline): headline,
            paragraph and install card all share one centre line. The install card and the email row stay 680px
            everywhere (2026-10-09: narrower on desktop); the `ci` command wraps onto a second line there. */}
        <div className="flex w-full max-w-[680px] flex-col items-center text-center lg:max-w-[840px]">
          {/* The app announcement: a quiet pill above the headline, so it never competes with the install block.
              A link, not a <p>: the llms.txt extractor reads the hero's first paragraph as its copy. */}
          <Reveal className="mb-7 sm:mb-8">
            <a
              href={links.download}
              className="group inline-flex h-8 items-center gap-2 rounded-full border bg-faint pr-3 pl-1 text-[13px] text-foreground/80 transition-colors hover:border-line-strong hover:text-foreground focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2"
            >
              <span className="rounded-full bg-foreground px-2 py-0.5 font-medium text-[11px] text-background">
                New
              </span>
              The iii app is here
              <ArrowRightIcon
                aria-hidden
                className="size-3.5 opacity-60 transition-transform duration-150 group-hover:translate-x-0.5 motion-reduce:transition-none"
              />
            </a>
          </Reveal>
          <Reveal className="w-full">
            {/* biome-ignore lint/correctness/useUniqueElementIds: The page has one primary heading. */}
            <PixelHeading
              as="h1"
              id="hero-title"
              delay={0.15}
              className="text-center text-[clamp(1.75rem,9.4vw,2.75rem)] leading-[1.06] tracking-[-0.02em] sm:text-[clamp(2.25rem,5vw,4.25rem)] sm:leading-[1.04]"
            >
              {hero.headline.map((line) => (
                <span key={line} className="block whitespace-nowrap">
                  {line}
                </span>
              ))}
            </PixelHeading>
          </Reveal>
          <Reveal delay={0.1} className="mt-6 w-full sm:mt-7">
            {/* One paragraph, two tones: the description in muted, the doc's subtitle in the foreground so the value
                line still reads as the point. 16px at every size; the description runs on from the subtitle on the same line. */}
            <p className="mx-auto max-w-[560px] text-pretty text-center text-[16px] text-muted-foreground leading-[1.6] tracking-[-0.005em]">
              <span className="text-foreground">{hero.subtitle}</span> {hero.copy}
            </p>
          </Reveal>
          {/* The install block is the hero's only call to action: one command, nothing to click through. */}
          <Reveal delay={0.15} className="mt-8 flex w-full max-w-[680px] sm:mt-9">
            <InstallCommand tabs={tabs} />
          </Reveal>
        </div>
        {/* Anthony: an email capture near the top, kept quiet so it doesn't compete with the install block. */}
        <Reveal
          delay={0.2}
          className="mt-6 flex w-full max-w-[680px] flex-col items-start gap-3 px-1 sm:flex-row sm:items-center sm:justify-between"
        >
          <p className="font-sans text-[13px] text-muted-foreground">{hero.updates}</p>
          <EmailSignup className="sm:max-w-[340px]" />
        </Reveal>
      </div>
    </section>
  )
}
