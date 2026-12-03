// Sets up the Resend side of the iii Cloud beta waitlist (workers/subscribe/cloud-beta.ts):
//
// - the "iii Cloud beta" segment, which confirmed signups join;
// - the confirmation template (alias confirm-cloud-beta), linking to {{{CONFIRM_URL}}};
// - the thank-you template (alias cloud-beta-welcome), greeting {{{NAME}}}.
//
// Safe to run again: it finds the segment by name and the templates by alias, updates the
// templates from emails/*.html and publishes them. It prints the segment ID for
// CLOUD_BETA_SEGMENT_ID in worker-compose.yaml.
//
//   RESEND_API_KEY=re_... bun scripts/setup-cloud-beta.ts      # from services/subscribe

import { readFileSync } from 'node:fs'
import { join } from 'node:path'

const API = 'https://api.resend.com'
const SEGMENT_NAME = 'iii Cloud beta'
const FROM = 'Hello from iii <hello@email.iii.dev>'

const TEMPLATES = [
  {
    alias: 'confirm-cloud-beta',
    name: 'iii Cloud beta: confirm your email',
    subject: 'Confirm your email for the iii Cloud beta',
    file: 'confirm-cloud-beta.html',
    variables: [{ key: 'CONFIRM_URL', type: 'string' }],
  },
  {
    alias: 'cloud-beta-welcome',
    name: 'iii Cloud beta: thank you',
    subject: "You're on the iii Cloud beta waitlist",
    file: 'cloud-beta-welcome.html',
    variables: [{ key: 'NAME', type: 'string', fallback_value: 'there' }],
  },
]

const key = process.env.RESEND_API_KEY
if (!key) throw new Error('RESEND_API_KEY is not set')

// Resend's JSON replies, read field by field below.
// biome-ignore lint/suspicious/noExplicitAny: an untyped API reply
type Json = any

async function resend(method: string, path: string, body?: unknown): Promise<{ status: number; data: Json }> {
  const res = await fetch(`${API}${path}`, {
    method,
    headers: {
      authorization: `Bearer ${key}`,
      'content-type': 'application/json',
      'user-agent': 'iii-subscribe-setup',
    },
    body: body ? JSON.stringify(body) : undefined,
  })
  const text = await res.text()
  const data = text ? JSON.parse(text) : null
  if (!res.ok && res.status !== 404) throw new Error(`${method} ${path}: ${res.status} ${text}`)
  // Resend allows a few requests per second per team.
  await new Promise((r) => setTimeout(r, 250))
  return { status: res.status, data }
}

async function segment(): Promise<string> {
  const { data } = await resend('GET', '/segments')
  const found = (data.data as { id: string; name: string }[]).find((s) => s.name === SEGMENT_NAME)
  if (found) {
    console.log(`segment "${SEGMENT_NAME}" exists: ${found.id}`)
    return found.id
  }
  const created = await resend('POST', '/segments', { name: SEGMENT_NAME })
  console.log(`segment "${SEGMENT_NAME}" created: ${created.data.id}`)
  return created.data.id
}

async function template(t: (typeof TEMPLATES)[number]): Promise<string> {
  const html = readFileSync(join(import.meta.dir, '..', 'emails', t.file), 'utf8')
  const fields = { name: t.name, subject: t.subject, from: FROM, html, variables: t.variables }
  const existing = await resend('GET', `/templates/${t.alias}`)
  let id: string
  if (existing.status === 404) {
    id = (await resend('POST', '/templates', { ...fields, alias: t.alias })).data.id
    console.log(`template ${t.alias} created: ${id}`)
  } else {
    id = existing.data.id
    await resend('PATCH', `/templates/${id}`, fields)
    console.log(`template ${t.alias} updated: ${id}`)
  }
  await resend('POST', `/templates/${id}/publish`)
  console.log(`template ${t.alias} published`)
  return id
}

const segmentId = await segment()
for (const t of TEMPLATES) await template(t)
console.log(`\nCLOUD_BETA_SEGMENT_ID: ${segmentId}`)
