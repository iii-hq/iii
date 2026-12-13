import { defineConfig } from 'vitest/config'

// Only suites that replace the engine socket or do not create a client at all.
// Do not load tests/setup.ts: it imports clients configured for a live engine.
export default defineConfig({
  test: {
    include: [
      'tests/function-policy.test.ts',
      'tests/fx-ceiling.test.ts',
      'tests/fx-transport.test.ts',
      'tests/interface-registration.test.ts',
      'tests/observe-local-dispatch.test.ts',
      'tests/registration-json-snapshot.test.ts',
    ],
  },
})
