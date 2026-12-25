/**
 * `registrationrejected` codes for a refusal by the session's permissions, with
 * what the session may not do. No other worker is involved, so the engine names
 * no owner.
 */
const SESSION_REFUSALS: ReadonlyMap<string, string> = new Map([
  ['WORKER_NAME_FORBIDDEN', 'use this worker name'],
  ['NAMESPACE_FORBIDDEN', 'use this namespace'],
  ['FORBIDDEN', 'register a worker'],
])

/** What the session may not do, when `code` refuses its permissions. */
export const sessionRefusal = (code: string): string | undefined => SESSION_REFUSALS.get(code)

/** Ends the message of a refused registration: its owner on a conflict, or what the session may not do. */
export const rejectionReason = (code: string, owner_worker_id: string): string => {
  if (owner_worker_id) return ` (already owned by worker ${owner_worker_id})`
  const refusal = sessionRefusal(code)
  return refusal ? `: this session may not ${refusal}` : ''
}
