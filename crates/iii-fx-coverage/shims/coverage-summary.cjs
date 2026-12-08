const fs = require('fs')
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

// The state: for each file, `text`, the text that its marks are of, and
// `marks`, a 1 for each character that ran since that text (a set: a report
// read twice changes nothing); `consumed`, the reports in it.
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
    text = fs.readFileSync(file, 'utf8')
  } catch {
    text = files[file]?.text
  }
  if (text !== undefined && files[file]?.text !== text) {
    files[file] = { text, marks: new Array(text.length).fill(0) }
  }
  current.set(file, text)
  return text
}

function paint(functions, length) {
  const counts = new Array(length).fill(0)
  const ranges = functions.flatMap((f) => f.ranges)
  ranges.sort((a, b) => a.startOffset - b.startOffset || b.endOffset - a.endOffset)
  for (const r of ranges) counts.fill(r.count, r.startOffset, Math.min(r.endOffset, length))
  return counts
}

function lines(text, counts) {
  const out = []
  let start = 0
  text.split('\n').forEach((line, i) => {
    const code = line.trim()
    // A `*` starts a line of a block comment, not a generator method (`*items() {`).
    const skip = !code || /^(\/\/|\/\*|\*+(\s|\/|$))/.test(code) || /^[\])};,]+$/.test(code)
    if (!skip) {
      let min = Infinity
      let max = 0
      for (let j = 0; j < line.length; j++) {
        if (/\s/.test(line[j])) continue
        const c = counts[start + j] || 0
        min = Math.min(min, c)
        max = Math.max(max, c)
      }
      out.push({ line: i + 1, min, max, text: code })
    }
    start += line.length + 1
  })
  return out
}

// Read every new report before a change: one that does not parse stops the
// summary, and each report stays for the next one.
const names = fs.readdirSync(covDir).filter((n) => n.endsWith('.json')).sort()
const fresh = names.filter((n) => !consumed.has(n))
const reports = []
for (const name of fresh) {
  try {
    reports.push(JSON.parse(fs.readFileSync(path.join(covDir, name), 'utf8')))
  } catch (error) {
    fail(`cannot read the V8 report ${name}: ${error.message}`)
  }
}

const last = {}
const gone = new Set()
for (const report of reports) {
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
    const counts = paint(script.functions, text.length)
    last[file] ??= new Array(counts.length).fill(0)
    const marks = files[file].marks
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
  result.last[path.relative(root, file)] = lines(current.get(file), counts)
    .filter((l) => l.max > 0)
    .map((l) => l.line)
}
for (const [file, { text, marks }] of Object.entries(files)) {
  const all = lines(text, marks)
  result.total[path.relative(root, file)] = {
    lines: all.length,
    ran: all.filter((l) => l.min > 0).length,
    partly: all.filter((l) => l.min === 0 && l.max > 0).map((l) => [l.line, l.text]),
    not_run: all.filter((l) => l.max === 0).map((l) => [l.line, l.text]),
  }
}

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
