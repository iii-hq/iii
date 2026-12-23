import { appendFileSync } from 'node:fs'

export interface Note {
  id: string
  urgent?: boolean
}

export async function save(note: Note): Promise<string> {
  if (note.urgent) {
    appendFileSync('/var/tmp/urgent.log', note.id)
  }
  return note.id
}

export async function always(input: {
  id: string
  tags?: string[]
}): Promise<{ id: string; tags: string[] }> {
  type Row = {
    id: string
  }
  const row: Row = { id: input.id }
  const tags = (input.tags ?? ['x']).map((tag) => tag.trim())
  return { id: row.id, tags }
}

const quiet = (note: Note): void => { appendFileSync('/var/tmp/quiet.log', note.id) }

export const each = (notes: Note[]) =>
  notes.forEach((note) =>
    quiet(note),
  )

function listed(note: Note): void { quiet(note) }
const named = [
  function one(note: Note) { quiet(note) },
]
export { listed, named }

export function pick(kind: string): number {
  let n = 0
  switch (kind) {
    case 'a':
      n = 1
      break
    case 'b':
      n = 2
      break
    default:
      n = 3
  }
  return n
}
