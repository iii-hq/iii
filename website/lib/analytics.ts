// GTM, GA4, PostHog and Common Room load (after cookie consent) in every production
// build, as they did on the previous site. Set NEXT_PUBLIC_ENABLE_ANALYTICS=false
// on a preview or demo project to keep its traffic out of the dashboards; `next dev`
// never loads them unless the variable is set to true.
export const ANALYTICS_ENABLED =
  process.env.NEXT_PUBLIC_ENABLE_ANALYTICS !== undefined
    ? process.env.NEXT_PUBLIC_ENABLE_ANALYTICS === 'true'
    : process.env.NODE_ENV === 'production'

/** localStorage key shared with the Astro site (cross-page consent contract). */
export const CONSENT_KEY = 'iii_cookie_consent'

/** GA4 measurement ID configured on the GTM container (GTM-N8DCTFB8), shared across iii.dev and iii.dev/docs. */
export const GA_MEASUREMENT_ID = 'G-E4G8GW1J2Q'

export type Consent = 'accepted' | 'rejected'

export type AnalyticsParams = Record<string, string | number | boolean | undefined>

declare global {
  interface Window {
    dataLayer?: unknown[]
    gtag?: (...args: unknown[]) => void
    posthog?: {
      capture?: (event: string, properties?: Record<string, unknown>) => void
      setPersonProperties?: (
        userPropertiesToSet?: Record<string, unknown>,
        userPropertiesToSetOnce?: Record<string, unknown>,
      ) => void
    }
    iiiTrack?: (event: string, params?: AnalyticsParams, posthogOnlyParams?: AnalyticsParams) => void
    iiiClearPendingPostHog?: () => void
    iiiLoadGTM?: () => void
    iiiLoadCommonRoomSignals?: () => void
    iiiLoadPostHog?: () => void
    iiiNotifyCommonRoomEmail?: (email: string) => void
  }
}

export function readConsent(): Consent | null {
  try {
    const v = localStorage.getItem(CONSENT_KEY)
    return v === 'accepted' || v === 'rejected' ? v : null
  } catch {
    return null
  }
}

// Page-local only: never persist actions while consent is undecided.
const pending: Array<[string, AnalyticsParams | undefined]> = []

function discardPending() {
  pending.length = 0
  window.iiiClearPendingPostHog?.()
}

export function writeConsent(value: Consent) {
  // A different tab may have declined before its storage event reaches this page.
  if (readConsent() === 'rejected') discardPending()
  try {
    localStorage.setItem(CONSENT_KEY, value)
  } catch {
    discardPending()
    return
  }
  if (value === 'accepted') activateAnalytics()
  else discardPending()
}

export function watchConsent(onChange: (value: Consent | null) => void) {
  function sync(event?: StorageEvent) {
    if (event && event.key !== CONSENT_KEY && event.key !== null) return
    // Honor a decline even if another tab has already changed the preference again.
    if (event && event.newValue !== 'accepted') discardPending()
    const value = readConsent()
    if (value === 'accepted') activateAnalytics()
    else if (value === 'rejected') discardPending()
    onChange(value)
  }
  window.addEventListener('storage', sync)
  sync()
  return () => window.removeEventListener('storage', sync)
}

function activateAnalytics() {
  window.iiiLoadGTM?.()
  window.iiiLoadCommonRoomSignals?.()
  window.iiiLoadPostHog?.()
  for (const args of pending.splice(0)) window.iiiTrack?.(...args)
}

/**
 * Buffer shared action fields only; never retain PostHog-only details like email before consent.
 * Optional `posthogOnlyParams` are attached solely to `posthog.capture` and never sent to `dataLayer` or GA4.
 */
export function track(event: string, params?: AnalyticsParams, posthogOnlyParams?: AnalyticsParams) {
  if (typeof window === 'undefined') return
  const consent = readConsent()
  if (consent === null) {
    if (pending.length >= 100) pending.shift()
    pending.push([event, params ? { ...params } : undefined])
    return
  }
  if (consent === 'rejected') {
    discardPending()
    return
  }
  if (pending.length) activateAnalytics()
  window.iiiTrack?.(event, params, posthogOnlyParams)
}

/**
 * The one event for every download of iii, wherever it happens: an app button (Mac, iPhone, Android), a footer link,
 * or copying the CLI install command. `platform` is `cli`, `mac`, `ios` or `android`; `location` says where.
 */
export const DOWNLOAD_CLICKED = 'download_clicked'

export function trackDownloadClicked(platform: 'cli' | 'mac' | 'ios' | 'android', location: string) {
  track(DOWNLOAD_CLICKED, { platform, location })
}

/** Shorthand for the site-wide `cta_click` event. */
export function trackCta(id: string, location: string, extra?: AnalyticsParams) {
  track('cta_click', { cta_id: id, cta_location: location, ...extra })
}

const INSTALL_URL_RE =
  /https?:\/\/(?:iii\.dev\/registry\/install\/iii|install\.iii\.dev\/iii)\/[^\s'"`|)]+\.(?:sh|ps1)/i
const POWERSHELL_INSTALL_LINE_RE =
  /(?:^|\n)\s*(?:(?:\$env:[A-Za-z0-9_]+\s*=\s*['"]?[^;\n]+['"]?\s*;\s*)?(?:irm|Invoke-RestMethod)\b[^\n]*\.ps1\b[^\n]*\|\s*(?:iex|Invoke-Expression)\b)/i
const CURL_SH_INSTALL_LINE_RE = /(?:^|\n)\s*(?:\$\s*)?curl\b[^\n]*\.sh\b[^\n]*\|\s*(?:[A-Z0-9_]+=\S+\s+)*(?:ba|z)?sh\b/i

export type InstallCommandType = 'curl' | 'curl_ci' | 'powershell' | 'unknown'

/**
 * Classify copied text if it contains an iii installer command (single-line or multi-line recipe such as the
 * without-LLM install flow), or return null for ordinary text and non-install CLI snippets like `iii project init`.
 * Kept pure so explicit copy buttons (`InstallCommand`, docs blocks) and native clipboard selection (`Cmd+C`) share
 * one definition.
 */
export function detectInstallCommandType(text: string): InstallCommandType | null {
  const normalized = text.trim()
  if (!normalized || !INSTALL_URL_RE.test(normalized)) return null
  if (POWERSHELL_INSTALL_LINE_RE.test(normalized)) return 'powershell'
  if (CURL_SH_INSTALL_LINE_RE.test(normalized)) {
    return /--non-interactive\b|\bIII_NON_INTERACTIVE\b/.test(normalized) ? 'curl_ci' : 'curl'
  }
  return 'unknown'
}

/** Track an install command copy from an explicit copy control or a text selection. */
export function trackInstallCommandCopy(options: {
  commandType: InstallCommandType
  location: string
  method: 'button' | 'selection'
}) {
  track('install_command_copied', {
    command_type: options.commandType,
    copy_location: options.location,
    copy_method: options.method,
  })
}

/**
 * Track an email signup submission:
 * - Attaches `email` to the visitor's PostHog person profile using `$set_once` (never overwrites an existing email).
 * - Emits a single `email_submit` event across GTM/GA4 (PII-free) and PostHog (with `email` as an event property so
 *   append-only event history retains every email submitted by a user).
 */
export function trackEmailSignup(location: string, email?: string) {
  const params = { form_location: location, method: 'website_email_signup' }
  if (email && typeof window !== 'undefined' && readConsent() === 'accepted') {
    try {
      window.posthog?.setPersonProperties?.(undefined, { email })
    } catch {
      // best-effort enrichment
    }
  }
  track('email_submit', params, email ? { email } : undefined)
}
