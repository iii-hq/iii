const fs = require('fs')
const path = require('path')
const { fileURLToPath } = require('url')
const [covDir, root, stateFile] = process.argv.slice(2)
// The state: `marks` has a 1 for each character that ran since the start (a
// set: a report read twice changes nothing), `texts` the text of each file
// with marks, as it was when it got its first marks (a file that the worker
// removes later still has its lines), and `consumed` the reports in it.
const saved = fs.existsSync(stateFile) ? JSON.parse(fs.readFileSync(stateFile, 'utf8')) : {}
const marks = saved.marks ?? {}
const texts = saved.texts ?? {}
const consumed = new Set(saved.consumed ?? [])

// The text of a file, or undefined when the file is gone and the state has no text.
function source(file) {
  if (texts[file] === undefined) {
    try {
      texts[file] = fs.readFileSync(file, 'utf8')
    } catch {
      return undefined
    }
  }
  return texts[file]
}

function paint(functions, length) {
  const counts = new Array(length).fill(0)
  const ranges = functions.flatMap((f) => f.ranges)
  ranges.sort((a, b) => a.startOffset - b.startOffset || b.endOffset - a.endOffset)
  for (const r of ranges) counts.fill(r.count, r.startOffset, Math.min(r.endOffset, length))
  return counts
}

function lines(file, counts) {
  const out = []
  let start = 0
  const text = source(file) ?? ''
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
    console.error(`iii-fx-coverage: snapshot failed: cannot read the V8 report ${name}: ${error.message}`)
    process.exit(3)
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
    marks[file] ??= new Array(counts.length).fill(0)
    counts.forEach((c, i) => {
      last[file][i] += c
      if (c > 0) marks[file][i] = 1
    })
  }
}
for (const file of gone) {
  console.error(`iii-fx-coverage: note: ${file} is gone, and no earlier snapshot has its text: its coverage is left out`)
}

// Commit the state, then remove its reports. A report still there after a stop
// or a failed removal is in `consumed`: the next summary skips it, and removes
// it. The state has the lines: a failed removal does not stop the summary.
const inState = names.filter((n) => consumed.has(n)).concat(fresh)
fs.writeFileSync(`${stateFile}.tmp`, JSON.stringify({ marks, texts, consumed: inState }))
fs.renameSync(`${stateFile}.tmp`, stateFile)
for (const name of inState) {
  try {
    fs.rmSync(path.join(covDir, name), { force: true })
  } catch {
    // It stays in `consumed`.
  }
}

const result = { last: {}, total: {} }
for (const [file, counts] of Object.entries(last)) {
  result.last[path.relative(root, file)] = lines(file, counts).filter((l) => l.max > 0).map((l) => l.line)
}
for (const [file, counts] of Object.entries(marks)) {
  // Only a state of an older summary has marks with no text.
  if (source(file) === undefined) continue
  const all = lines(file, counts)
  result.total[path.relative(root, file)] = {
    lines: all.length,
    ran: all.filter((l) => l.min > 0).length,
    partly: all.filter((l) => l.min === 0 && l.max > 0).map((l) => [l.line, l.text]),
    not_run: all.filter((l) => l.max === 0).map((l) => [l.line, l.text]),
  }
}
console.log(JSON.stringify(result))
