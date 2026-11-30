/** Compiles every docs page through the site's MDX pipeline and reports failures. Run: pnpm docs:compile-all */
import { compilePage } from "../lib/docs/mdx"
import { getPages } from "../lib/docs/source"

const pages = getPages()
const started = Date.now()
const failures: { path: string; message: string }[] = []
let done = 0
const queue = [...pages]
await Promise.all(
  Array.from({ length: 8 }, async () => {
    for (let page = queue.shift(); page; page = queue.shift()) {
      try {
        await compilePage(page)
      } catch (err) {
        const e = err as { message?: string; line?: number; column?: number }
        failures.push({ path: page.path, message: `${e.line ?? "?"}:${e.column ?? "?"} ${e.message?.split("\n")[0]}` })
      }
      done++
    }
  }),
)
for (const f of failures) console.log(`✗ ${f.path}.mdx  ${f.message}`)
console.log(`${done - failures.length}/${done} pages compiled in ${((Date.now() - started) / 1000).toFixed(1)}s`)
process.exit(failures.length ? 1 : 0)
