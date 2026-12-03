// iii.dev email signup worker. iii.dev/api/subscribe is proxied here by
// CloudFront (infra/terraform/website/cloudfront.tf). RESEND_API_KEY comes from
// the iii Cloud environment's secrets; the rest is set in worker-compose.yaml.

import { registerWorker } from 'iii-sdk'

import { createCloudBeta } from './cloud-beta'
import type { Request } from './shared'
import { createSubscribe } from './subscribe'

function required(name: string): string {
  const value = process.env[name]
  if (!value) throw new Error(`${name} is not set`)
  return value
}

/**
 * `RESEND_SEGMENTS`: `source=segment-id` pairs, comma separated
 * (`website=bf68…,ade=…`). A source with an empty ID is accepted but joins no
 * segment.
 */
function parseSegments(raw: string): Record<string, string> {
  const segments: Record<string, string> = {}
  for (const pair of raw
    .split(',')
    .map((p) => p.trim())
    .filter(Boolean)) {
    const [source, id = ''] = pair.split('=').map((p) => p.trim())
    if (!source) throw new Error(`RESEND_SEGMENTS: "${pair}" has no source`)
    segments[source] = id
  }
  if (!Object.hasOwn(segments, 'website')) segments.website = ''
  return segments
}

const site = (process.env.SITE_URL ?? 'https://iii.dev').replace(/\/$/, '')
const allowedOrigins = (process.env.ALLOWED_ORIGINS ?? '').split(',').filter(Boolean)
const maxEmailsPerMinute = process.env.MAX_EMAILS_PER_MINUTE ? Number(process.env.MAX_EMAILS_PER_MINUTE) : undefined

const { subscribe, confirm } = createSubscribe({
  apiKey: required('RESEND_API_KEY'),
  from: required('RESEND_FROM'),
  welcome: { templateId: required('RESEND_TEMPLATE_ID'), subject: required('RESEND_SUBJECT') },
  confirmation: {
    templateId: required('RESEND_CONFIRM_TEMPLATE_ID'),
    subject: required('RESEND_CONFIRM_SUBJECT'),
    // The page whose Confirm button posts the token to /api/subscribe/confirm.
    url: `${site}/subscribe-confirm`,
  },
  segments: parseSegments(process.env.RESEND_SEGMENTS ?? ''),
  defaultSource: 'website',
  allowedOrigins,
  maxEmailsPerMinute,
})

const iii = registerWorker(process.env.III_URL ?? 'ws://localhost:49134')

iii.registerFunction('subscribe::create', (req: Request) => subscribe(req), {
  description: 'Email a confirmation link to a new iii.dev subscriber (double opt-in)',
})
iii.registerFunction('subscribe::confirm', (req: Request) => confirm(req), {
  description: 'Confirm a subscription with the token from its emailed link: add the contact and send the welcome',
})

// iii 0.26: an HTTP route is an observer of the http worker's http::on-request
// (registerTrigger is gone, and a 0.26 engine drops it without an error).
// The /api/subscribe prefix keeps every route behind CloudFront's
// /api/subscribe* behavior (infra/terraform/website/cloudfront.tf).
const routes = [
  iii.observe(
    { function_id: 'http::on-request', args: { method: 'POST', path: '/api/subscribe' } },
    'subscribe::create',
  ),
  iii.observe(
    { function_id: 'http::on-request', args: { method: 'POST', path: '/api/subscribe/confirm' } },
    'subscribe::confirm',
  ),
]

// The iii Cloud beta waitlist (iii.dev/cloud-beta). Its routes exist only once
// its segment is configured, so a missing beta setting never stops the updates
// signup above.
const betaSegment = process.env.CLOUD_BETA_SEGMENT_ID
if (betaSegment) {
  const beta = createCloudBeta({
    apiKey: required('RESEND_API_KEY'),
    from: required('RESEND_FROM'),
    segmentId: betaSegment,
    welcome: { templateId: required('CLOUD_BETA_TEMPLATE_ID'), subject: required('CLOUD_BETA_SUBJECT') },
    confirmation: {
      templateId: required('CLOUD_BETA_CONFIRM_TEMPLATE_ID'),
      subject: required('CLOUD_BETA_CONFIRM_SUBJECT'),
      // The page whose Confirm button posts the token to /api/subscribe/cloud-beta/confirm.
      url: `${site}/cloud-beta-confirm`,
    },
    allowedOrigins,
    maxEmailsPerMinute,
  })

  iii.registerFunction('cloud-beta::join', (req: Request) => beta.join(req), {
    description: 'Email a confirmation link to a new iii Cloud beta signup (double opt-in)',
  })
  iii.registerFunction('cloud-beta::confirm', (req: Request) => beta.confirm(req), {
    description:
      'Confirm an iii Cloud beta signup with its emailed token: send the thank-you and add it to the beta segment',
  })
  routes.push(
    iii.observe(
      { function_id: 'http::on-request', args: { method: 'POST', path: '/api/subscribe/cloud-beta' } },
      'cloud-beta::join',
    ),
    iii.observe(
      { function_id: 'http::on-request', args: { method: 'POST', path: '/api/subscribe/cloud-beta/confirm' } },
      'cloud-beta::confirm',
    ),
  )
} else {
  console.warn('CLOUD_BETA_SEGMENT_ID is not set: the iii Cloud beta routes are off')
}

await Promise.all(routes.map((route) => route.ready()))

process.on('SIGTERM', async () => {
  await iii.shutdown()
  process.exit(0)
})
