const fs = require('fs')
const { SourceMap, stripTypeScriptTypes } = require('module')
const path = require('path')
const { fileURLToPath } = require('url')
const [covDir, root, stateFile, archive] = process.argv.slice(2)
const nextFile = `${stateFile}.next`

function fail(why) {
  console.error(`iii-fx-coverage: snapshot failed: ${why}`)
  process.exit(3)
}

// A summary writes its archive (a temp file, then a rename), then commits its
// state. One that stopped after it wrote `<state>.next`: when its archive is
// out (no temp file), its commit ends here; else both go, and the same reports
// are read again. The temp file says that the archive is not out: it goes
// last, and stays while the `.next` state stays.
// Only "no such file" is a no: any other error stops the summary.
function isThere(file) {
  try {
    fs.statSync(file)
    return true
  } catch (error) {
    if (error.code === 'ENOENT') return false
    throw error
  }
}
try {
  if (isThere(nextFile)) {
    const earlier = JSON.parse(fs.readFileSync(nextFile, 'utf8'))
    if (isThere(`${earlier.archive}.tmp`)) {
      fs.rmSync(nextFile)
      fs.rmSync(`${earlier.archive}.tmp`, { force: true })
    } else {
      fs.renameSync(nextFile, stateFile)
    }
  }
} catch (error) {
  fail(`cannot end the commit of an earlier summary: ${error.message}`)
}

// The state: for each file, `text`, its text; `ran`, the places of the text that
// V8 ran for it (see `placesOf`), or null when no line can be proved; `marks`, a
// 1 for each character of the V8 text that ran since then (a set: a report read
// twice changes nothing), or null; `consumed`, the reports in it.
const saved = fs.existsSync(stateFile) ? JSON.parse(fs.readFileSync(stateFile, 'utf8')) : {}
const files = saved.files ?? {}
const consumed = new Set(saved.consumed ?? [])

// The text of a file in this summary: the one on disk, or the one of the state
// when the file is gone (a file that the worker removed keeps its lines), or
// undefined. A text that is not the one of the state starts new marks: marks
// are never mapped on another text.
const current = new Map()
function source(file) {
  if (current.has(file)) return current.get(file)
  let text
  try {
    // Node removes a byte order mark too.
    text = fs.readFileSync(file, 'utf8').replace(/^\uFEFF/, '')
  } catch {
    text = files[file]?.text
  }
  if (text !== undefined && files[file]?.text !== text) files[file] = { text }
  current.set(file, text)
  return text
}

const lengthsOf = (text) => text.split(/[\n\u2028\u2029]/).map((line) => line.length)

// The text that Node makes of a TypeScript file: spaces for the types, and a
// comment with `url` at the end.
function strip(text, url) {
  try {
    return stripTypeScriptTypes(text, { sourceUrl: url })
  } catch {
    return undefined
  }
}
process.removeAllListeners('warning') // `strip` is an experimental function

const MAP = /^\/\/[#@]\s*sourceMappingURL=data:application\/json[^,]*;base64,([\w+/=]+)\s*$/gm

// Where the text that V8 ran for a script of a file (`ran`) has the lines of
// the file: its `length`, and when a loader changed it, `map`: for each place of
// the source map in it, in the order of the V8 text, `[offset, line, column]`
// (line -1: not a place of the file). Null: no map that fits.
//
//   the V8 text is the file, or the type strip of Node   each offset stays
//   another one, with a map of the text of the file      by the map
//   another one, with no such map                        no line is proof
function placesOf(ran, text) {
  const end = /\n\n\/\/# sourceURL=(.*)$/.exec(ran)
  if (ran === text || (end?.index === text.length && ran === strip(text, end[1]))) return { length: text.length }
  let data
  try {
    data = JSON.parse(Buffer.from([...ran.matchAll(MAP)].at(-1)[1], 'base64').toString())
  } catch {
    return null
  }
  const own = data.sourcesContent?.findIndex((content) => content?.replace(/^\uFEFF/, '') === text) ?? -1
  // A file with only types has a map with no place. In a file with one of these
  // characters, a map has more lines than the check.
  if ((own < 0 && data.mappings !== '') || /[\u2028\u2029]|\r(?!\n)/.test(text)) return null
  const places = new SourceMap(data)
  const map = []
  let start = 0
  lengthsOf(ran).forEach((length, line) => {
    for (let column = 0; column <= length; column++) {
      const at = places.findEntry(line, column)
      if (at.generatedLine !== line || at.generatedColumn !== column) continue
      const here = own >= 0 && at.originalSource === data.sources[own]
      map.push([start + column, here ? at.originalLine : -1, here ? at.originalColumn : 0])
    }
    start += length + 1
  })
  return { length: start - 1, map }
}

function paint(functions, length) {
  const counts = new Array(length).fill(0)
  const ranges = functions.flatMap((f) => f.ranges)
  ranges.sort((a, b) => a.startOffset - b.startOffset || b.endOffset - a.endOffset)
  for (const r of ranges) counts.fill(r.count, r.startOffset, Math.min(r.endOffset, length))
  return counts
}

// What only closes the code before it, as `)` after a call that did not run: it
// does not prove that its line ran.
const CLOSES = /[)\]};,]/

function lines(text, counts) {
  const out = []
  let start = 0
  text.split('\n').forEach((line, i) => {
    const code = line.trim()
    // A `*` starts a line of a block comment, not a generator method (`*items() {`).
    // Code after a comment on its line is code: `/* c8 ignore next */ save()`.
    const bare = code.replace(/^((\/\*|\*+\s).*?\*\/\s*|\*+\/\s*)+/, '')
    const skip = !bare || /^(\/\/|\/\*|\*+(\s|\/|$))/.test(bare) || /^[\])};,\s]+$/.test(bare)
    if (!skip) {
      let min = Infinity
      let max = 0
      for (let j = 0; j < line.length; j++) {
        if (/\s/.test(line[j])) continue
        const c = counts[start + j] || 0
        min = Math.min(min, c)
        if (!CLOSES.test(line[j])) max = Math.max(max, c)
      }
      out.push({ line: i + 1, min, max, text: code })
    }
    start += line.length + 1
  })
  return out
}

// The lines of a file whose text a loader changed, by its map. A line ran when a
// place of it ran: all the V8 text up to the next place, for each copy of the
// place (esbuild has the name of a function a second time where it sets that
// name, and repeats a place on the white space of a new line). A place where the
// line only closes code, or after its end, proves nothing.
//
// A line with no such place (a type) is never a line that ran. It did not run
// when a character of the V8 text between the places around it did not; else
// there is no code of it to run, and it is left out.
function mappedLines(text, counts, map) {
  const code = text.split('\n')
  const isCode = ([, line, column]) => /\S/.test(code[line]?.[column] ?? '') && !CLOSES.test(code[line][column])
  const order = (a, b) => a[1] - b[1] || a[2] - b[2]
  const least = (from, to) => counts.slice(from, to).reduce((a, b) => Math.min(a, b), Infinity)
  const copies = new Map()
  map.forEach((place, i) => {
    const key = `${place[1]}:${place[2]}`
    copies.set(key, Math.min(copies.get(key) ?? Infinity, least(place[0], map[i + 1]?.[0])))
  })
  const found = new Map()
  for (const place of map) {
    const count = copies.get(`${place[1]}:${place[2]}`)
    const line = found.get(place[1]) ?? { min: Infinity, max: -1 }
    line.min = Math.min(line.min, count)
    if (isCode(place)) line.max = Math.max(line.max, count)
    found.set(place[1], line)
  }
  const places = map.filter((place) => place[1] >= 0).sort((a, b) => order(a, b) || a[0] - b[0])
  return lines(text, []).flatMap((row) => {
    const at = row.line - 1
    const line = found.get(at)
    if (line && line.max >= 0) return [{ ...row, ...line }]
    const last = places.findLast((place) => place[1] < at)
    const next = places.find((place) => place[1] > at)
    const from = last ? places.find((place) => order(place, last) === 0)[0] + (isCode(last) ? 0 : 1) : 0
    const to = next ? places.findLast((place) => order(place, next) === 0)[0] : counts.length
    return from <= to && least(from, to) > 0 ? [] : [{ ...row, min: 0, max: 0 }]
  })
}

const linesOf = (file, counts) =>
  file.ran.map ? mappedLines(file.text, counts, file.ran.map) : lines(file.text, counts)

// Read every new report before a change: one that does not parse stops the
// summary, and each report stays for the next one.
const names = fs.readdirSync(covDir).filter((n) => n.endsWith('.json')).sort()
const fresh = names.filter((n) => !consumed.has(n))
const reports = []
for (const name of fresh) {
  try {
    reports.push([name, JSON.parse(fs.readFileSync(path.join(covDir, name), 'utf8'))])
  } catch (error) {
    fail(`cannot read the V8 report ${name}: ${error.message}`)
  }
}

// The text that V8 ran for a script of a report (`coverage-<pid>-<time>-<thread>.json`),
// or undefined: the process could not write it.
function ranText(report, script) {
  const [, pid, thread] = /^coverage-(\d+)-\d+-(\d+)\.json$/.exec(report) ?? []
  try {
    return fs.readFileSync(path.join(covDir, `${pid}-${thread}-${script.scriptId}.text`), 'utf8')
  } catch {
    return undefined
  }
}

const last = {}
const gone = new Set()
const unproved = new Map()
const OTHER_TEXT = `the start command gives Node another text than the one of this file, with no source map that fits, so the check does not know which of its lines ran; start the worker with \`node\`, which removes the types itself`
const NO_BLOCKS = 'Node counts only the functions of this file, not their lines (the worker has a V8 coverage of its own, or a compile cache), so the check does not know which of its lines ran'
for (const [name, report] of reports) {
  for (const script of report.result) {
    let file
    try {
      file = script.url.startsWith('file:') ? fileURLToPath(script.url) : script.url
    } catch {
      continue
    }
    if (!file.startsWith(root + '/') || file.includes('/node_modules/')) continue
    const text = source(file)
    if (text === undefined) {
      gone.add(file)
      continue
    }
    const entry = files[file]
    const ran = ranText(name, script)
    if (ran === undefined) {
      if (entry.marks === undefined) {
        unproved.set(file, OTHER_TEXT)
        entry.marks = null
      }
      continue
    }
    // Node removes the byte order mark of some files only.
    const bom = ran.startsWith('\uFEFF') ? 1 : 0
    // With a V8 coverage of the worker itself, or a function from a compile cache,
    // V8 has a count for the function and none for its blocks.
    const blocks = !script.functions.some((f) => f.isBlockCoverage === false && f.ranges[0].count > 0)
    const places = blocks ? placesOf(ran.slice(bom), text) : null
    // A file with two texts has no line that is proof (tsx has one for `import`
    // and one for `require`).
    if (entry.ran === undefined) entry.ran = places
    else if (JSON.stringify(places) !== JSON.stringify(entry.ran)) entry.ran = null
    if (!entry.ran) {
      if (entry.marks !== null) unproved.set(file, blocks ? OTHER_TEXT : NO_BLOCKS)
      entry.marks = null
      delete last[file]
      continue
    }
    const counts = paint(script.functions, bom + entry.ran.length).slice(bom)
    entry.marks ??= new Array(counts.length).fill(0)
    last[file] ??= new Array(counts.length).fill(0)
    const marks = entry.marks
    counts.forEach((c, i) => {
      last[file][i] += c
      if (c > 0) marks[i] = 1
    })
  }
}
for (const file of gone) {
  console.error(`iii-fx-coverage: note: ${file} is gone, and no earlier snapshot has its text: its coverage is left out`)
}

const result = { last: {}, total: {} }
for (const [file, counts] of Object.entries(last)) {
  result.last[path.relative(root, file)] = linesOf(files[file], counts)
    .filter((l) => l.max > 0)
    .map((l) => l.line)
}
for (const [file, entry] of Object.entries(files)) {
  // With no line that is proof, it has only the number of its lines.
  const all = entry.marks ? linesOf(entry, entry.marks) : []
  result.total[path.relative(root, file)] = {
    lines: entry.marks ? all.length : lines(entry.text, []).length,
    ran: all.filter((l) => l.min > 0).length,
    partly: all.filter((l) => l.min === 0 && l.max > 0).map((l) => [l.line, l.text]),
    not_run: all.filter((l) => l.max === 0).map((l) => [l.line, l.text]),
  }
}
// Once for each file: the host makes a warning of it.
if (unproved.size > 0) result.notes = [...unproved].map(([file, why]) => `${path.relative(root, file)}: ${why}`)

// Write the archive and the next state, put the archive out, then commit.
const inState = names.filter((n) => consumed.has(n)).concat(fresh)
try {
  fs.writeFileSync(`${archive}.tmp`, `${JSON.stringify(result)}\n`)
  fs.writeFileSync(`${nextFile}.tmp`, JSON.stringify({ archive, files, consumed: inState }))
  fs.renameSync(`${nextFile}.tmp`, nextFile)
  fs.renameSync(`${archive}.tmp`, archive)
} catch (error) {
  // Not out: the next summary reads the same reports again. The temp archive
  // goes only after the `.next` state; else the next summary does it.
  try {
    fs.rmSync(`${nextFile}.tmp`, { force: true })
  } catch {
    // Not read by any summary.
  }
  try {
    fs.rmSync(nextFile, { force: true })
    fs.rmSync(`${archive}.tmp`, { force: true })
  } catch {
    // The next summary ends the rollback.
  }
  fail(`cannot write the archive ${archive}: ${error.message}`)
}
try {
  fs.renameSync(nextFile, stateFile)
} catch (error) {
  // The archive is out: the next summary ends the commit.
  console.error(`iii-fx-coverage: note: the state is not committed yet: ${error.message}`)
}
// A report still there after a stop or a failed removal is in `consumed`: the
// next summary skips it, and removes it.
for (const name of inState) {
  try {
    fs.rmSync(path.join(covDir, name), { force: true })
  } catch {
    // It stays in `consumed`.
  }
}
