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
