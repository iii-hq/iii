import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
import { runInNewContext } from 'node:vm'
import { loaders } from '../components/site/analytics'
import { CONSENT_KEY, track, watchConsent, writeConsent } from '../lib/analytics'

test('cross-tab decline clears both queues; acceptance starts local loaders and late PostHog receives only its copy', () => {
  let choice: string | null = null
  const storage = {
    getItem: () => choice,
    setItem: (_: string, value: string) => { choice = value },
  }
  const events = new EventTarget()
  const page = Object.assign(events, {
    localStorage: storage,
    document: {
      createElement: () => ({}),
      head: { appendChild() {} },
      getElementsByTagName: () => [{ parentNode: { insertBefore() {} } }],
    },
  })
  Object.assign(page, { window: page })
  const original = Object.getOwnPropertyDescriptors(globalThis)
  try {
    Object.defineProperty(globalThis, 'localStorage', { configurable: true, value: storage })
    Object.defineProperty(globalThis, 'window', { configurable: true, value: page })
    runInNewContext(loaders, page)
    const choices: Array<string | null> = []
    const stop = watchConsent(value => choices.push(value))
    function change(value: string | null) {
      choice = value
      events.dispatchEvent(Object.assign(new Event('storage'), { key: CONSENT_KEY, newValue: value }))
    }
    track('discard-before-acceptance')
    change('rejected')
    change('accepted')
    assert.deepEqual(Array.from(window.dataLayer ?? [], item => (item as { event: string }).event), ['gtm.js'])
    track('cta_click', { id: 'discard-before-bootstrap' })
    change('rejected')
    change(null)
    track('cta_click', { id: 'keep' })
    change('accepted')
    track('email_submit', { method: 'form' }, { email: 'private@example.com' })
    stop()
    assert.deepEqual(choices, [null, 'rejected', 'accepted', 'rejected', null, 'accepted'])
    const before = JSON.stringify(window.dataLayer)
    assert.equal(window.dataLayer?.length, 4)
    runInNewContext(readFileSync('public/posthog-consent.js', 'utf8'), page)
    writeConsent('accepted')
    assert.equal(JSON.stringify(window.dataLayer), before)
    assert.deepEqual(JSON.parse(JSON.stringify(window.posthog)), [
      ['capture', 'cta_click', { id: 'keep' }],
      ['capture', 'email_submit', { method: 'form' }],
    ])
  } finally {
    for (const key of ['window', 'localStorage'] as const) {
      if (original[key]) Object.defineProperty(globalThis, key, original[key])
      else Reflect.deleteProperty(globalThis, key)
    }
  }
})
