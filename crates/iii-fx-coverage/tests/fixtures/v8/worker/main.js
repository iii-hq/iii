// Two calls: `a` runs a(), any other line runs b().
const readline = require('readline')
const fx = require('./fx')

function a(n) {
  let total = 0
  for (let i = 0; i < n; i++) total += i
  fx.record('a', total)
  return total
}

function b(text) {
  const kind = text.length > 3 ? 'long' : 'short'
  if (kind === 'long') { console.error('long') } else { console.error('short') }
  return kind
}

function never() {
  return 'not run'
}

const lines = readline.createInterface({ input: process.stdin })
lines.on('line', (line) => {
  const result = line === 'a' ? a(4) : b(line)
  console.log(`done ${line} ${result}`)
})
lines.on('close', () => {
  if (process.argv.length > 99) never()
})
console.log('ready')
