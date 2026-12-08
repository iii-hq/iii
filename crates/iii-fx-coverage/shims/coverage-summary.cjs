const fs = require('fs')
const path = require('path')
const { fileURLToPath } = require('url')
const [covDir, root, stateFile] = process.argv.slice(2)
// The state: `marks` has a 1 for each character that ran since the start (a
// set: a report read twice changes nothing), and `consumed` the reports in it.
const saved = fs.existsSync(stateFile) ? JSON.parse(fs.readFileSync(stateFile, 'utf8')) : {}
const marks = saved.marks ?? {}
const consumed = new Set(saved.consumed ?? [])
const sources = {}
const source = (file) => (sources[file] ??= fs.readFileSync(file, 'utf8'))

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
  source(file).split('\n').forEach((line, i) => {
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
for (const report of reports) {
  for (const script of report.result) {
    let file
    try {
      file = script.url.startsWith('file:') ? fileURLToPath(script.url) : script.url
    } catch {
      continue
    }
    if (!file.startsWith(root + '/') || file.includes('/node_modules/')) continue
    const counts = paint(script.functions, source(file).length)
    last[file] ??= new Array(counts.length).fill(0)
    marks[file] ??= new Array(counts.length).fill(0)
    counts.forEach((c, i) => {
      last[file][i] += c
      if (c > 0) marks[file][i] = 1
    })
  }
}
// Commit the state, then remove its reports. A report still there after a stop
// or a failed removal is in `consumed`: the next summary skips it, and removes
// it. The state has the lines: a failed removal does not stop the summary.
const inState = names.filter((n) => consumed.has(n)).concat(fresh)
fs.writeFileSync(`${stateFile}.tmp`, JSON.stringify({ marks, consumed: inState }))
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
  const all = lines(file, counts)
  result.total[path.relative(root, file)] = {
    lines: all.length,
    ran: all.filter((l) => l.min > 0).length,
    partly: all.filter((l) => l.min === 0 && l.max > 0).map((l) => [l.line, l.text]),
    not_run: all.filter((l) => l.max === 0).map((l) => [l.line, l.text]),
  }
}
console.log(JSON.stringify(result))
