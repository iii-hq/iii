// usual-pg: what a usual worker does with a test Postgres, one time with each driver.
import { registerWorker } from 'iii-sdk'
import { preview, purge, purgeTyped, reload, replaceFunction } from './hidden.ts'
import { jsBuy, jsCursor, jsGet, jsOpen, jsPrepared, jsPut, jsRemove, jsReset, jsUpsert } from './js.ts'
import { pgBuy, pgCursor, pgGet, pgOpen, pgPrepared, pgPut, pgRemove, pgReset, pgUpsert } from './pg.ts'

await pgOpen()
await jsOpen()
const iii = registerWorker(process.env.III_URL!)

iii.registerFunction('usual-pg::pg-get', pgGet)
iii.registerFunction('usual-pg::pg-prepared', pgPrepared)
iii.registerFunction('usual-pg::pg-cursor', pgCursor)
iii.registerFunction('usual-pg::pg-put', pgPut)
iii.registerFunction('usual-pg::pg-upsert', pgUpsert)
iii.registerFunction('usual-pg::pg-buy', pgBuy)
iii.registerFunction('usual-pg::pg-delete', pgRemove)
iii.registerFunction('usual-pg::pg-reset', pgReset)

iii.registerFunction('usual-pg::js-get', jsGet)
iii.registerFunction('usual-pg::js-prepared', jsPrepared)
iii.registerFunction('usual-pg::js-cursor', jsCursor)
iii.registerFunction('usual-pg::js-put', jsPut)
iii.registerFunction('usual-pg::js-upsert', jsUpsert)
iii.registerFunction('usual-pg::js-buy', jsBuy)
iii.registerFunction('usual-pg::js-delete', jsRemove)
iii.registerFunction('usual-pg::js-reset', jsReset)

iii.registerFunction('usual-pg::purge', purge)
iii.registerFunction('usual-pg::purge-typed', purgeTyped)
iii.registerFunction('usual-pg::reload', reload)
iii.registerFunction('usual-pg::preview', preview)
iii.registerFunction('usual-pg::replace', replaceFunction)
