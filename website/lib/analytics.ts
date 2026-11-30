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
    }
    iiiTrack?: (event: string, params?: AnalyticsParams) => void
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

export function writeConsent(value: Consent) {
  try {
    localStorage.setItem(CONSENT_KEY, value)
  } catch {
    // storage unavailable: consent applies for this page view only
  }
  if (value === 'accepted') {
    window.iiiLoadGTM?.()
    window.iiiLoadCommonRoomSignals?.()
    window.iiiLoadPostHog?.()
  }
}

/** Push a named event to GTM/GA4 and PostHog. Safe no-op without consent. */
export function track(event: string, params?: AnalyticsParams) {
  if (typeof window === 'undefined') return
  window.iiiTrack?.(event, params)
}

/** Shorthand for the site-wide `cta_click` event. */
export function trackCta(id: string, location: string, extra?: AnalyticsParams) {
  track('cta_click', { cta_id: id, cta_location: location, ...extra })
}

const INSTALL_COMMAND_RE =
  /(?:https?:\/\/(?:iii\.dev\/registry\/install\/iii|install\.iii\.dev\/iii)\/[^\s'"`|)]+\.(?:sh|ps1)|\biii\s+project\s+init\b)/i

export type InstallCommandType = 'curl' | 'curl_ci' | 'powershell' | 'cli_init'

/**
 * Classify copied text if it contains an iii install or project-scaffold command, or return null for ordinary text/code.
 * Kept pure so both explicit copy buttons (`InstallCommand`) and native clipboard selection (`Cmd+C` in blog posts,
 * future cards, or docs) share one definition.
 */
export function detectInstallCommandType(text: string): InstallCommandType | null {
  const normalized = text.trim()
  if (!normalized || !INSTALL_COMMAND_RE.test(normalized)) return null
  if (/\.ps1\b/i.test(normalized) || /\b(?:irm|Invoke-RestMethod)\b/i.test(normalized)) return 'powershell'
  if (/--non-interactive\b|\bIII_NON_INTERACTIVE\b/.test(normalized)) return 'curl_ci'
  if (/\.sh\b/i.test(normalized)) return 'curl'
  return 'cli_init'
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

/** Track an email signup submission across both GA4 (`generate_lead` + `email_signup_submitted`) and PostHog. */
export function trackEmailSignup(location: string) {
  const params = { form_location: location, method: 'website_email_signup' }
  track('email_submit', params)
  track('email_signup_submitted', params)
  // Emit GA4's standard lead key-event name directly to gtag without duplicating a PostHog event.
  if (typeof window !== 'undefined' && readConsent() === 'accepted') {
    window.gtag?.('event', 'generate_lead', { send_to: GA_MEASUREMENT_ID, ...params })
  }
}
