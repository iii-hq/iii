// notes-redis: one function per answer of fx::check about a service.
import { registerWorker } from 'iii-sdk'
import { expire, get, length, put, readTable, removeLater, removeSilently, removeUnread, removeUntyped, waitExpired } from './notes.ts'

const iii = registerWorker(process.env.III_URL!)

iii.registerFunction('notes-redis::put', put)
iii.registerFunction('notes-redis::get', get)
iii.registerFunction('notes-redis::read-table', readTable)
iii.registerFunction('notes-redis::length', length)
iii.registerFunction('notes-redis::remove-untyped', removeUntyped)
iii.registerFunction('notes-redis::remove-later', removeLater)
iii.registerFunction('notes-redis::remove-silently', removeSilently)
iii.registerFunction('notes-redis::remove-unread', removeUnread)
iii.registerFunction('notes-redis::expire', expire)
iii.registerFunction('notes-redis::wait-expired', waitExpired)
