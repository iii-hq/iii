const fs = require('fs')
const { Session } = require('inspector')
const v8 = require('v8')
const { threadId } = require('worker_threads')
const dir = process.env.III_FX_COVERAGE_PIDS
const data = process.env.NODE_V8_COVERAGE
fs.mkdirSync(dir, { recursive: true })
fs.writeFileSync(`${dir}/${process.pid}`, '')
// The text that V8 runs for each script, as `<pid>-<thread>-<script>.text`: a
// report has only offsets in it, and a loader can change the text of a file.
// With no text, the summary takes no line of the script.
function writeText(session, scriptId) {
  session.post('Debugger.getScriptSource', { scriptId }, (error, result) => {
    try {
      fs.writeFileSync(`${data}/${process.pid}-${threadId}-${scriptId}.text`, result.scriptSource)
    } catch {
      // The worker goes on.
    }
  })
}
try {
  fs.mkdirSync(data, { recursive: true })
  // It stays open: V8 drops the counts of the blocks when it closes.
  const session = new Session()
  session.connect()
  session.on('Debugger.scriptParsed', ({ params: { scriptId, url } }) => {
    if (url && !url.startsWith('node:') && !url.includes('/node_modules/')) writeText(session, scriptId)
  })
  session.post('Debugger.enable')
  session.post('Debugger.setSkipAllPauses', { skip: true })
} catch {
  // The worker goes on.
}
process.on('SIGUSR2', () => {
  v8.takeCoverage()
  fs.writeFileSync(`${dir}/${process.pid}.ack`, '')
})
