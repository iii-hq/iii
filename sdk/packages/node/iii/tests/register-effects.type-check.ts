/**
 * Type-level test of the `effects` of a registration (iii fx). Not executed at
 * runtime, but `tsc --noEmit` (run in CI) compiles it: the SDK fills
 * `effects` from `interface.json`, so it is a field of the message and not an
 * option of `registerFunction`.
 */
import type { RegisterFunctionEffects, RegisterFunctionMessage } from '../src/protocol'
import type { RegisterFunctionInput, RegisterFunctionOptions } from '../src/types'

const effects: RegisterFunctionEffects = {
  list: [{ kind: 'write', name: 'notes:Notes' }],
  grade: 'confirmed',
  laws: ['idempotent'],
}

export const message: Pick<RegisterFunctionMessage, 'id' | 'effects'> = { id: 'notes::save', effects }

// The grade that the pipeline writes for a worker that it did not check (R5),
// and the grade below a ceiling of `self-declared` (iii compose).
export const selfDeclared: RegisterFunctionEffects = { list: [], grade: 'self-declared' }

// @ts-expect-error a grade the check does not write
export const badGrade: RegisterFunctionEffects = { list: [], grade: 'enforced' }

// @ts-expect-error not an option of registerFunction
export const option: RegisterFunctionOptions = { effects }

// @ts-expect-error not an input of registerFunction
export const input: RegisterFunctionInput = { id: 'notes::save', effects }
