// tunnel: a service behind another service under fx::check.
import { registerWorker } from 'iii-sdk'
import { length, ping, pingUntold } from './tunnel.ts'

const iii = registerWorker(process.env.III_URL!)

iii.registerFunction('tunnel::ping', ping)
iii.registerFunction('tunnel::ping-untold', pingUntold)
iii.registerFunction('tunnel::length', length)
