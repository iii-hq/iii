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
    iiiLoadGTM?: () => void
    iiiLoadCommonRoomSignals?: () => void
    __iiiPendingPH?: unknown[]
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
  } else {
    window.__iiiPendingPH = []
    try {
      for (const pair of document.cookie.split(';')) {
        const name = pair.trim().split('=')[0]
        if (/^__Host-iii-[a-z][a-z0-9-]{0,39}$/.test(name)) {
          document.cookie = `${name}=; Path=/; Max-Age=0; Secure; SameSite=Lax`
        }
      }
    } catch {
      // Cookie storage may be blocked.
    }
  }
}

/**
 * Push a named event to GTM/GA4 and PostHog. Safe no-op without consent.
 * Optional `posthogOnlyParams` are attached solely to `posthog.capture` and never sent to `dataLayer` or GA4.
 */
export function track(event: string, params?: AnalyticsParams, posthogOnlyParams?: AnalyticsParams) {
  if (typeof window === 'undefined') return
  window.iiiTrack?.(event, params, posthogOnlyParams)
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
