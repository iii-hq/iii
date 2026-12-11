/**
 * iii fx: the ceiling that iii compose gives the worker.
 *
 * Compose sets `III_FX` for each worker that it starts: a JSON object such as
 * `{"ceiling":"self-declared"}`. The SDK reads it once, when the worker
 * starts, and sends it as `fx` in `engine::workers::register`. The engine then
 * counts no grade of the worker's functions above the ceiling. Not set or
 * empty: no `fx`. Any other value stops the worker at the start.
 *
 * The cases that every SDK runs: `sdk/fixtures/fx/iii-fx-cases.json`.
 */

/** The variable. Compose sets it for each worker that it starts. */
export const FX_ENV = 'III_FX'

/** The grades, from the lowest to the highest. */
const GRADES = ['unknown', 'self-declared', 'declared', 'confirmed'] as const

/** What the SDK sends as `fx` in `engine::workers::register`. */
export type FxRegistration = { ceiling: (typeof GRADES)[number] }

function isGrade(value: unknown): value is FxRegistration['ceiling'] {
  return typeof value === 'string' && (GRADES as readonly string[]).includes(value)
}

/**
 * The `fx` of `engine::workers::register` from the value of `III_FX`
 * (`undefined`: not set, or empty).
 *
 * @throws When the value is not a JSON object with only a `ceiling` that is a grade.
 */
export function parseFxEnv(env: string | undefined): FxRegistration | undefined {
  if (env === undefined || env === '') return undefined
  let value: unknown
  try {
    value = JSON.parse(env)
  } catch (error) {
    throw new Error(`${FX_ENV} is not valid JSON: ${(error as Error).message}`)
  }
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw new Error(`${FX_ENV} must be a JSON object such as {"ceiling":"confirmed"}, not ${JSON.stringify(value)}`)
  }
  const keys = Object.keys(value)
  const unknown = keys.filter((key) => key !== 'ceiling').sort()
  if (unknown.length > 0) {
    throw new Error(`${FX_ENV} has an unknown key ${JSON.stringify(unknown[0])}: the only key is "ceiling"`)
  }
  if (keys.length === 0) {
    throw new Error(`${FX_ENV} has no "ceiling": give one of ${GRADES.join(', ')}`)
  }
  const ceiling = (value as { ceiling: unknown }).ceiling
  if (!isGrade(ceiling)) {
    throw new Error(`${FX_ENV} "ceiling" must be one of ${GRADES.join(', ')}, not ${JSON.stringify(ceiling)}`)
  }
  return { ceiling }
}
