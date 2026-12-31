import { PixelHeading } from '@/components/site/pixel-heading'
import { Reveal } from '@/components/site/reveal'
import type { CliTab } from './cli-tabs'
import styles from './download.module.css'
import { DownloadPanel, DownloadRoot } from './download-panel'

/**
 * /download: a short header, then the same switcher as the landing hero, which opens on the CLI on a desktop and on the
 * phone's own app on a phone.
 */
export function DownloadPage({ cli }: { cli: CliTab[] }) {
  return (
    <DownloadRoot>
      <section aria-labelledby="download-title">
        <div className="mx-auto flex w-[90%] max-w-[680px] flex-col items-center pt-[clamp(120px,14vw,168px)] pb-24 text-center">
          <Reveal>
            <p className="font-medium text-muted-foreground text-xs uppercase leading-none tracking-[0.08em]">
              Download
            </p>
          </Reveal>
          {/* biome-ignore lint/correctness/useUniqueElementIds: One page heading; the section is labelled by it. */}
          <PixelHeading
            as="h1"
            id="download-title"
            className="mt-5 text-[clamp(40px,5vw,68px)] leading-[1.04] tracking-[-0.01em]"
          >
            Get iii
          </PixelHeading>
          <Reveal delay={0.1}>
            <p className="mx-auto mt-5 max-w-[46ch] text-balance text-[17px] text-muted-foreground leading-[1.65]">
              <span className={styles.desktopOnly}>
                The CLI for your terminal, the app for your Mac, and iii Mobile for iPhone and Android.
              </span>
              <span className={styles.mobileOnly}>iii Mobile for your iPhone or Android phone.</span>
            </p>
          </Reveal>
          <Reveal delay={0.15} className="mt-10 w-full">
            {/* biome-ignore lint/correctness/useUniqueElementIds: One switcher per page; it prefixes its tab and panel ids. */}
            <DownloadPanel id="download" location="download_page" cli={cli} />
          </Reveal>
        </div>
      </section>
    </DownloadRoot>
  )
}
