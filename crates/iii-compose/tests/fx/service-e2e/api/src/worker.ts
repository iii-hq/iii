// api: the method of a request to a service, under fx::check.
import { registerWorker } from 'iii-sdk'
import { get, getThatPosts, length } from './api.ts'

const iii = registerWorker(process.env.III_URL!)

iii.registerFunction('api::get', get)
iii.registerFunction('api::get-that-posts', getThatPosts)
iii.registerFunction('api::length', length)
