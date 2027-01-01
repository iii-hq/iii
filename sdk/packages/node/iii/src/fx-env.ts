/** The variable Compose sets for each worker that it starts. */
export const FX_ENV = 'III_FX'

const CEILINGS = ['unknown', 'self-declared', 'declared', 'confirmed'] as const
const EFFECT_SET_GRADES = ['self-declared', 'declared', 'confirmed', 'enforced', 'proven'] as const

/** Minimum grade a chain must meet to pass an effect set. */
export type FxGrade = (typeof EFFECT_SET_GRADES)[number]

/** All entries, or a list of distinct entries. An empty list grants nothing. */
export type FxGrant = 'all' | readonly string[]

/** Effects an effect set allows. An omitted key grants nothing for that key. */
export type FxAllowedEffects = {
  /** Worker names or exact `worker:Type` selectors. */
  read?: FxGrant
  /** Worker names or exact `worker:Type` selectors. */
  write?: FxGrant
  /** Worker names or exact `worker:Type` selectors. */
  delete?: FxGrant
  /** Connections identified by `worker:VARIABLE`. */
  connects?: FxGrant
  io?: true
}

/** A named effect set with its required grade and allowed effects. */
export type FxEffectSet = {
  name: string
  grade: FxGrade
  effects: FxAllowedEffects
  /** Unknown functions admitted by this effect set, as IDs such as `worker::get`. */
  unknown?: FxGrant
}

/** Programmatic FX registration. Only `III_FX` can supply a ceiling. */
export type FxOptions = {
  /** A nonempty list of effect sets with distinct names. */
  allowed_effects: readonly FxEffectSet[]
}

/** What the SDK sends as `fx` in `engine::workers::register`. */
export type FxRegistration = Partial<FxOptions> & { ceiling?: (typeof CEILINGS)[number] }

const NAME = /^[a-z0-9][a-z0-9_.-]*$/
const CONNECTION_KEY = /^[A-Za-z0-9_.-]+$/
const FUNCTION_SEGMENT = /^[A-Za-z0-9_-]+$/

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function hasOwn(value: object, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(value, key)
}

function isOneOf<T extends string>(choices: readonly T[], value: unknown): value is T {
  return typeof value === 'string' && (choices as readonly string[]).includes(value)
}

// Keep the checks in sync with crates/iii-fx-policy/src/{names,limit}.rs.
function isSelector(value: string): boolean {
  const parts = value.split(':')
  if (parts.length === 1) return NAME.test(value)
  // JSON.parse accepts lone surrogates; the Unicode flag leaves valid pairs intact.
  return parts.length === 2 && parts.every((part) => part.length > 0) && !/[\uD800-\uDFFF]/u.test(value)
}

function isConnection(value: string): boolean {
  const parts = value.split(':')
  return parts.length === 2 && NAME.test(parts[0]) && CONNECTION_KEY.test(parts[1])
}

function isFunctionId(value: string): boolean {
  const parts = value.split('::')
  return parts.length >= 2 && parts.every((part) => FUNCTION_SEGMENT.test(part))
}

function parseGrant(value: unknown, valid: (entry: string) => boolean, path: string): FxGrant {
  if (value === 'all') return value
  if (!Array.isArray(value)) throw new Error(`${path} must be "all" or an array`)
  const entries = new Set<string>()
  for (let i = 0; i < value.length; i++) {
    const entry: unknown = value[i]
    if (typeof entry !== 'string' || !valid(entry)) throw new Error(`${path}[${i}] is invalid`)
    if (entries.has(entry)) throw new Error(`${path}[${i}] is a duplicate entry`)
    entries.add(entry)
  }
  return [...entries]
}

function parseEffects(value: unknown, path: string): FxAllowedEffects {
  if (!isObject(value)) throw new Error(`${path} must be an object`)
  const effects: FxAllowedEffects = {}
  for (const key of Reflect.ownKeys(value)) {
    switch (key) {
      case 'read':
      case 'write':
      case 'delete':
        effects[key] = parseGrant(value[key], isSelector, `${path}.${key}`)
        break
      case 'connects':
        effects.connects = parseGrant(value.connects, isConnection, `${path}.connects`)
        break
      case 'io':
        if (value.io !== true) throw new Error(`${path}.io must be true when present`)
        effects.io = true
        break
      default:
        throw new Error(`${path} has an unknown key ${String(key)}`)
    }
  }
  return effects
}

function parseScope(value: Record<string, unknown>, path: string): Omit<FxEffectSet, 'name'> {
  const { grade, effects } = value
  if (!hasOwn(value, 'grade') || !isOneOf(EFFECT_SET_GRADES, grade)) {
    throw new Error(`${path}.grade must be one of ${EFFECT_SET_GRADES.join(', ')}`)
  }
  if (!hasOwn(value, 'effects')) throw new Error(`${path}.effects must be an object`)
  const scope: Omit<FxEffectSet, 'name'> = { grade, effects: parseEffects(effects, `${path}.effects`) }
  if (hasOwn(value, 'unknown')) scope.unknown = parseGrant(value.unknown, isFunctionId, `${path}.unknown`)
  return scope
}

// Build fresh effect sets and grants as we validate; no caller-owned values are retained.
function parseEffectSets(value: unknown, path: string): readonly FxEffectSet[] {
  if (!Array.isArray(value) || value.length === 0) throw new Error(`${path} must be a nonempty array`)
  const names = new Set<string>()
  const allowed_effects: FxEffectSet[] = []
  for (let i = 0; i < value.length; i++) {
    const effect_set: unknown = value[i]
    const at = `${path}[${i}]`
    if (!isObject(effect_set)) throw new Error(`${at} must be an object`)
    for (const key of Reflect.ownKeys(effect_set)) {
      if (key !== 'name' && key !== 'grade' && key !== 'effects' && key !== 'unknown') {
        throw new Error(`${at} has an unknown key ${String(key)}`)
      }
    }
    const { name } = effect_set
    if (!hasOwn(effect_set, 'name') || typeof name !== 'string' || !NAME.test(name)) {
      throw new Error(`${at}.name must be a valid effect set name`)
    }
    if (names.has(name)) throw new Error(`${at}.name is a duplicate effect set name`)
    const parsed: FxEffectSet = { name, ...parseScope(effect_set, at) }
    names.add(name)
    allowed_effects.push(parsed)
  }
  return allowed_effects
}

/** Parse `III_FX` once at startup. Only an unset or exactly empty value is absent. */
export function parseFxEnv(env: string | undefined): FxRegistration | undefined {
  if (env === undefined || env === '') return undefined
  let value: unknown
  try {
    value = JSON.parse(env)
  } catch (error) {
    throw new Error(`${FX_ENV} is not valid JSON: ${(error as Error).message}`)
  }
  if (!isObject(value)) {
    throw new Error(`${FX_ENV} must be a JSON object such as {"ceiling":"confirmed"}, not ${JSON.stringify(value)}`)
  }
  const keys = Object.keys(value)
  const unknown = keys.filter((key) => key !== 'ceiling' && key !== 'allowed_effects').sort()
  if (unknown.length > 0) {
    throw new Error(
      `${FX_ENV} has an unknown key ${JSON.stringify(unknown[0])}: only "ceiling" and "allowed_effects" are allowed`,
    )
  }
  if (keys.length === 0) throw new Error(`${FX_ENV} must contain "ceiling" or "allowed_effects"`)

  const fx: FxRegistration = {}
  if (hasOwn(value, 'ceiling')) {
    const { ceiling } = value
    if (!isOneOf(CEILINGS, ceiling)) {
      throw new Error(`${FX_ENV} "ceiling" must be one of ${CEILINGS.join(', ')}, not ${JSON.stringify(ceiling)}`)
    }
    fx.ceiling = ceiling
  }
  if (hasOwn(value, 'allowed_effects'))
    fx.allowed_effects = parseEffectSets(value.allowed_effects, `${FX_ENV} "allowed_effects"`)
  return fx
}

/** Validate and copy the effect sets-only option, even if the environment will override it. */
export function parseFxOptions(value: unknown): FxOptions | undefined {
  if (value === undefined) return undefined
  if (!isObject(value)) throw new Error('options.fx must be an object with only "allowed_effects"')
  for (const key of Reflect.ownKeys(value)) {
    if (key !== 'allowed_effects')
      throw new Error(`options.fx has an unknown key ${String(key)}: only "allowed_effects" is allowed`)
  }
  if (!hasOwn(value, 'allowed_effects')) throw new Error('options.fx must contain "allowed_effects"')
  return { allowed_effects: parseEffectSets(value.allowed_effects, 'options.fx "allowed_effects"') }
}
