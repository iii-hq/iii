// shop: a real MySQL and a real RabbitMQ under fx::check.
import { registerWorker } from 'iii-sdk'
import { add, find, price, send, take } from './shop.ts'

const iii = registerWorker(process.env.III_URL!)

iii.registerFunction('shop::add', add)
iii.registerFunction('shop::find', find)
iii.registerFunction('shop::send', send)
iii.registerFunction('shop::take', take)
iii.registerFunction('shop::price', price)
