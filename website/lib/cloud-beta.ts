import { track } from '@/lib/analytics'
import { SUBSCRIBE_URL } from '@/lib/subscribe'

// The iii Cloud beta waitlist (/cloud-beta). Same API and double opt-in as the
// updates signup (services/subscribe, workers/subscribe/cloud-beta.ts): the
// form posts to /api/subscribe/cloud-beta, which emails a confirmation link to
// /cloud-beta-confirm; its button posts to /api/subscribe/cloud-beta/confirm,
// and only then does the address join Resend's "iii Cloud beta" segment.
// Follows NEXT_PUBLIC_SUBSCRIBE_URL like the updates signup: nothing is sent in
// `next dev` or where it is set to an empty string.
const BETA_URL = SUBSCRIBE_URL ? `${SUBSCRIBE_URL}/cloud-beta` : ''

export type JoinResult = 'sent' | 'invalid_email' | 'invalid_name' | 'busy' | 'failed'

/**
 * Ask for a spot in the beta: emails a confirmation link. `sent` also covers an
 * address already on the waitlist (it gets no second email).
 */
export async function joinCloudBeta(signup: { name: string; email: string }): Promise<JoinResult> {
  track('cloud_beta_submit', { form_location: 'cloud-beta' })
  if (!BETA_URL) return 'sent'
  try {
    const res = await fetch(BETA_URL, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: signup.name, email: signup.email }),
    })
    if (res.ok) {
      window.iiiNotifyCommonRoomEmail?.(signup.email)
      return 'sent'
    }
    if (res.status === 429) return 'busy'
    if (res.status === 400) {
      const { error } = (await res.json().catch(() => ({}))) as { error?: string }
      if (error === 'invalid_email' || error === 'invalid_name') return error
    }
    return 'failed'
  } catch {
    return 'failed'
  }
}

export type ConfirmResult = 'confirmed' | 'invalid' | 'failed'

/**
 * Confirm a beta signup with the token from the emailed link. `invalid` is a bad
 * or expired link (a new one is needed); `failed` is anything else, worth
 * trying again.
 */
export async function confirmCloudBeta(token: string): Promise<ConfirmResult> {
  if (!BETA_URL) return 'failed'
  try {
    const res = await fetch(`${BETA_URL}/confirm`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ token }),
    })
    if (res.ok) {
      track('cloud_beta_confirmed', { method: 'cloud_beta_signup' })
      return 'confirmed'
    }
    return res.status === 400 ? 'invalid' : 'failed'
  } catch {
    return 'failed'
  }
}
