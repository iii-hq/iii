const fs = require('fs')
const path = require('path')
const { fileURLToPath } = require('url')
const [covDir, root, stateFile] = process.argv.slice(2)
const state = fs.existsSync(stateFile) ? JSON.parse(fs.readFileSync(stateFile, 'utf8')) : {}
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
    const skip = !code || /^(\/\/|\/\*|\*)/.test(code) || /^[\])};,]+$/.test(code)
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

const last = {}
for (const name of fs.readdirSync(covDir).filter((n) => n.endsWith('.json')).sort()) {
  const report = JSON.parse(fs.readFileSync(path.join(covDir, name), 'utf8'))
  for (const script of report.result) {
    let file
    try {
      file = script.url.startsWith('file:') ? fileURLToPath(script.url) : script.url
    } catch {
      continue
    }
    if (!file.startsWith(root + '/') || file.includes('/node_modules/')) continue
    const counts = paint(script.functions, source(file).length)
    for (const into of [state, last]) {
      into[file] ??= new Array(counts.length).fill(0)
      counts.forEach((c, i) => (into[file][i] += c))
    }
  }
  fs.unlinkSync(path.join(covDir, name))
}
fs.writeFileSync(stateFile, JSON.stringify(state))

const result = { last: {}, total: {} }
for (const [file, counts] of Object.entries(last)) {
  result.last[path.relative(root, file)] = lines(file, counts).filter((l) => l.max > 0).map((l) => l.line)
}
for (const [file, counts] of Object.entries(state)) {
  const all = lines(file, counts)
  result.total[path.relative(root, file)] = {
    lines: all.length,
    ran: all.filter((l) => l.min > 0).length,
    partly: all.filter((l) => l.min === 0 && l.max > 0).map((l) => [l.line, l.text]),
    not_run: all.filter((l) => l.max === 0).map((l) => [l.line, l.text]),
  }
}
console.log(JSON.stringify(result))
