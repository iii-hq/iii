const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')

const source = fs.readFileSync(path.join(__dirname, 'posthog_authorization.js'), 'utf8')
const handler = new Function(source + '\nreturn handler;')()

function run(authorization) {
  const headers = authorization === undefined ? {} : { authorization: { value: authorization } }
  return handler({ request: { headers } })
}

test('keeps PostHog phc_, phs_, and phx_ Bearer tokens', () => {
  for (const token of ['Bearer phc_abc123', 'Bearer phs_secret456', 'Bearer phx_personal789']) {
    const req = run(token)
    assert.deepEqual(req.headers.authorization, { value: token })
  }
})

test('strips non-PostHog Authorization headers', () => {
  for (const value of ['Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig', 'Basic dXNlcjpwYXNz', 'Bearer ph_other']) {
    const req = run(value)
    assert.equal(req.headers.authorization, undefined)
  }
})

test('passes through requests without an Authorization header', () => {
  const req = run(undefined)
  assert.deepEqual(req.headers, {})
})
