import { defineConfig } from 'vitest/config'

// Only mock peers and an ephemeral loopback WebSocket; no external engine.
// Do not load tests/setup.ts: it imports clients configured for a live engine.
export default defineConfig({
  test: {
    include: [
      'tests/connection-reattach.test.ts',
      'tests/observe-hooks.test.ts',
      'tests/observe-protocol-fixtures.test.ts',
      'tests/function-policy.test.ts',
      'tests/publication-loopback.test.ts',
      'tests/fx-ceiling.test.ts',
      'tests/fx-transport.test.ts',
      'tests/interface-registration.test.ts',
      'tests/observe-local-dispatch.test.ts',
      'tests/registration-json-snapshot.test.ts',
      'tests/start-order.test.ts',
      'tests/void-call-process.test.ts',
    ],
  },
})
