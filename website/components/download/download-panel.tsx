import { ArrowUpRightIcon, DownloadIcon } from 'lucide-react'
import type { ReactNode } from 'react'

import { IconAndroid, IconApple } from '@/components/icons/iconly'
import { AlphaTag } from '@/components/site/alpha-tag'
import { TrackedLink } from '@/components/site/tracked-link'
import { buttonVariants } from '@/components/ui/button'
import { DOWNLOAD_CLICKED } from '@/lib/analytics'
import { type App, detectScript, downloads, type Platform, rootDefaults } from '@/lib/download'
import { cn } from '@/lib/utils'
import { CliPanel } from './cli-panel'
import type { CliTab } from './cli-tabs'
import styles from './download.module.css'
import { DownloadSwitcher } from './download-switcher'
import { QrCode } from './qr-code'

/**
 * The element whose data attributes decide what shows: an inline script, its first child, detects the device before
 * anything inside paints. Wrap the whole area that varies by device (the switcher, or a page header too).
 */
export function DownloadRoot({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <div data-dl-root="" {...rootDefaults} className={cn(styles.root, className)} suppressHydrationWarning>
      {/* biome-ignore lint/security/noDangerouslySetInnerHtml: static first-party detection, runs before first paint */}
      <script dangerouslySetInnerHTML={{ __html: detectScript }} />
      {children}
    </div>
  )
}

/**
 * The CLI / Mac / iPhone / Android switcher with the picked option's panel. Goes inside a `DownloadRoot`. `id`
 * prefixes the tab and panel ids; `location` is reported on copy and download clicks.
 */
export function DownloadPanel({ id, location, cli }: { id: string; location: string; cli: CliTab[] }) {
  return (
    <DownloadSwitcher id={id}>
      <div className={styles.panels}>
        <Panel id={id} platform="cli">
          <CliPanel tabs={cli} location={location} />
        </Panel>
        {(['mac', 'ios', 'android'] as const).map((app) => (
          <Panel key={app} id={id} platform={app}>
            <AppPanel app={app} location={location} />
          </Panel>
        ))}
      </div>
    </DownloadSwitcher>
  )
}

function Panel({ id, platform, children }: { id: string; platform: Platform; children: ReactNode }) {
  return (
    <div
      role="tabpanel"
      id={`${id}-panel-${platform}`}
      aria-labelledby={`${id}-tab-${platform}`}
      data-panel={platform}
      className={cn(styles.panel, (platform === 'cli' || platform === 'mac') && styles.desktopOnly)}
    >
      {children}
    </div>
  )
}

const meta: Record<App, { line: string; scan?: string }> = {
  mac: { line: 'Universal build for Apple silicon and Intel' },
  ios: { line: 'On TestFlight', scan: 'Scan the code with your iPhone camera to join on TestFlight.' },
  android: { line: 'On Google Play', scan: 'Scan the code with your phone’s camera to open Google Play.' },
}

/**
 * One app in one box: the platform mark (a QR code for the phone apps on a desktop), its name with an
 * Alpha tag, one line about it and one button. On a desktop the phone apps get a caption under the box that says what
 * the code is for.
 */
function AppPanel({ app, location }: { app: App; location: string }) {
  const { title, href, action } = downloads[app]
  const { line, scan } = meta[app]
  const phone = app !== 'mac'
  const Icon = app === 'android' ? IconAndroid : IconApple
  const mark = (
    <span className="flex size-11 shrink-0 items-center justify-center rounded-xl border bg-faint">
      <Icon className="size-5 text-foreground" />
    </span>
  )
  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-col gap-4 rounded-2xl border bg-card p-4 shadow-[0_1px_0_0_oklch(1_0_0/6%)_inset,0_24px_60px_-28px_oklch(0_0_0/70%)] sm:flex-row sm:items-center sm:gap-5 sm:p-5">
        <div className="flex min-w-0 flex-1 items-center gap-4">
          {phone ? (
            <>
              <QrCode
                value={href}
                label={`QR code for ${title}`}
                className={cn(styles.desktopOnly, 'size-[72px] p-1')}
              />
              <span className={styles.mobileOnly}>{mark}</span>
            </>
          ) : (
            mark
          )}
          <div className="min-w-0">
            <p className="flex flex-wrap items-center gap-x-2 gap-y-1 font-medium text-[15px] text-foreground">
              {title}
              <AlphaTag />
            </p>
            <p className="mt-0.5 text-[13.5px] text-muted-foreground">{line}</p>
          </div>
        </div>
        <TrackedLink
          href={href}
          event={DOWNLOAD_CLICKED}
          params={{ platform: app, location }}
          {...(phone ? { target: '_blank', rel: 'noopener noreferrer' } : {})}
          className={cn(buttonVariants(), 'pressable h-10 shrink-0 gap-2 rounded-xl px-4 text-[14px]')}
        >
          {action}
          {phone ? (
            <ArrowUpRightIcon aria-hidden className="size-4 opacity-70" />
          ) : (
            <DownloadIcon aria-hidden className="size-4 opacity-70" />
          )}
        </TrackedLink>
      </div>
      {scan ? (
        <p className={cn(styles.desktopOnly, 'px-1 text-[13px] text-muted-foreground leading-5')}>{scan}</p>
      ) : null}
    </div>
  )
}
