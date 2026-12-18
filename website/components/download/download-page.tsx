import { ArrowRightIcon, ArrowUpRightIcon, DownloadIcon } from 'lucide-react'

import { IconAndroid, IconApple } from '@/components/icons/iconly'
import { PixelHeading } from '@/components/site/pixel-heading'
import { Reveal } from '@/components/site/reveal'
import { TrackedLink } from '@/components/site/tracked-link'
import { detectScript, downloads, type Platform, rootDefaults } from '@/lib/download'
import { links } from '@/lib/site'
import { cn } from '@/lib/utils'
import styles from './download.module.css'
import { PlatformPicker } from './platform-picker'
import { QrCode } from './qr-code'

type Card = {
  platform: Platform
  icon: typeof IconApple
  description: string
  /** The Mac card's facts, in the slot where the phone cards show their QR code. */
  facts?: [string, string][]
  button: string
}

const cards: Card[] = [
  {
    platform: 'mac',
    icon: IconApple,
    description: 'One universal app for Apple silicon and Intel Macs.',
    facts: [
      ['Format', '.dmg'],
      ['Runs on', 'Apple silicon, Intel'],
      ['Version', 'Latest release'],
    ],
    button: 'Download for macOS',
  },
  {
    platform: 'ios',
    icon: IconApple,
    description: 'iii Mobile for iPhone, in beta on Apple’s TestFlight.',
    button: 'Join the TestFlight beta',
  },
  {
    platform: 'android',
    icon: IconAndroid,
    description: 'iii Mobile for Android phones, on Google Play.',
    button: 'Get it on Google Play',
  },
]

/**
 * /download: a short header that says what was detected (and lets the visitor pick), then one plain card per
 * platform. Phones never see the Mac card; desktops always see the phone cards, with a code to scan.
 */
export function DownloadPage() {
  return (
    <div data-dl-root="" {...rootDefaults} className={styles.root} suppressHydrationWarning>
      {/* biome-ignore lint/security/noDangerouslySetInnerHtml: static first-party detection, runs before first paint */}
      <script dangerouslySetInnerHTML={{ __html: detectScript }} />
      <section aria-labelledby="download-title">
        <div className="mx-auto flex w-[90%] max-w-[1120px] flex-col items-center pt-[clamp(120px,14vw,168px)] pb-24 text-center">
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
            Get the iii app
          </PixelHeading>
          <Reveal delay={0.1}>
            <p className="mx-auto mt-5 max-w-[46ch] text-balance text-[17px] text-muted-foreground leading-[1.65]">
              <span className={styles.desktopOnly}>For your Mac, your iPhone and your Android phone.</span>
              <span className={styles.mobileOnly}>For your iPhone and your Android phone.</span>
            </p>
          </Reveal>
          <Reveal delay={0.15} className="mt-8 w-full">
            <PlatformPicker />
          </Reveal>

          <Reveal delay={0.2} className="mt-10 w-full">
            <ul className={cn(styles.cards, 'grid gap-4 text-left')}>
              {cards.map((card) => (
                <PlatformCard key={card.platform} {...card} />
              ))}
            </ul>
          </Reveal>

          <p className="mt-12 text-[15px] text-muted-foreground">
            Looking for the engine and CLI?{' '}
            <a
              href={links.install}
              className="inline-flex items-center gap-1 rounded-sm text-foreground underline decoration-line-strong underline-offset-4 transition-colors hover:decoration-foreground focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2"
            >
              Install iii
              <ArrowRightIcon aria-hidden className="size-3.5" />
            </a>
          </p>
        </div>
      </section>
    </div>
  )
}

function PlatformCard({ platform, icon: Icon, description, facts, button }: Card) {
  const app = downloads[platform]
  const phone = platform !== 'mac'
  return (
    <li
      data-platform={platform}
      className={cn(
        styles.card,
        platform === 'mac' && styles.desktopOnly,
        'flex flex-col rounded-2xl border bg-card p-5 sm:p-6',
      )}
    >
      <div className="flex items-center justify-between gap-3">
        <span className="flex size-10 items-center justify-center rounded-[10px] border bg-faint">
          <Icon className="size-5 text-foreground" />
        </span>
        <span
          className={cn(styles.badge, 'h-6 items-center rounded-full border px-2.5 text-[12px] text-muted-foreground')}
        >
          {/* Which label shows (or none) comes from the root's data-dl-match and data-dl-choice, in CSS. */}
          <span className={styles.badgeDetected}>For this device</span>
          <span className={styles.badgePicked}>Picked</span>
        </span>
      </div>
      <h2 className="mt-5 font-medium text-[20px] text-foreground tracking-[-0.01em]">{app.name}</h2>
      <p className="mt-1.5 text-pretty text-[14px] text-muted-foreground leading-relaxed">{description}</p>

      {/* Takes up the slack, so the middle block and the button line up across cards whatever the description's length. */}
      <span aria-hidden className="min-h-6 flex-1" />

      {/* One middle block of the same height on every desktop card: the code to scan, or the Mac's facts. */}
      <div className={cn(styles.desktopOnly, 'mb-6 h-[132px]')}>
        {phone ? (
          <div className="flex h-full items-center gap-4">
            <QrCode value={app.href} label={`QR code: iii for ${app.name}`} className="size-[132px] p-2" />
            <p className="max-w-[16ch] text-[13px] text-muted-foreground leading-5">
              Scan with your {app.name === 'iPhone' ? 'iPhone camera' : 'phone’s camera'} to install.
            </p>
          </div>
        ) : (
          <dl className="flex h-full flex-col justify-center divide-y rounded-xl border px-4 text-[13px]">
            {facts?.map(([k, v]) => (
              <div key={k} className="flex flex-1 items-center justify-between gap-4">
                <dt className="text-muted-foreground">{k}</dt>
                <dd className="text-foreground">{v}</dd>
              </div>
            ))}
          </dl>
        )}
      </div>

      <TrackedLink
        href={app.href}
        event="download_click"
        params={{ platform, location: 'download_card' }}
        {...(phone ? { target: '_blank', rel: 'noopener noreferrer' } : {})}
        className={cn(
          styles.action,
          'pressable flex h-11 items-center justify-center gap-2 rounded-xl border px-4 font-medium text-[14px] outline-none focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2',
        )}
      >
        {button}
        {phone ? (
          <ArrowUpRightIcon aria-hidden strokeWidth={1.75} className="size-4 opacity-60" />
        ) : (
          <DownloadIcon aria-hidden strokeWidth={1.75} className="size-4 opacity-60" />
        )}
      </TrackedLink>
    </li>
  )
}
