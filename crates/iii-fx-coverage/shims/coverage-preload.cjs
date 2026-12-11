const fs = require('fs')
const v8 = require('v8')
const dir = process.env.III_FX_COVERAGE_PIDS
fs.mkdirSync(dir, { recursive: true })
fs.writeFileSync(`${dir}/${process.pid}`, '')
process.on('SIGUSR2', () => {
  v8.takeCoverage()
  fs.writeFileSync(`${dir}/${process.pid}.ack`, '')
})
