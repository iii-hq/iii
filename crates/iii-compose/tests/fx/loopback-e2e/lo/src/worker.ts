// lo: connections on the loopback interface under fx::check.
import { registerWorker } from 'iii-sdk'
import { late, measure, moment, namespace, namespaceBefore, nobody, own, ownDatagram, quick, sendTo, socketOfTheCheck, typed } from './lo.ts'

const iii = registerWorker(process.env.III_URL!)

iii.registerFunction('lo::own', own)
iii.registerFunction('lo::own-datagram', ownDatagram)
iii.registerFunction('lo::socket-of-the-check', socketOfTheCheck)
iii.registerFunction('lo::typed', typed)
iii.registerFunction('lo::moment', moment)
iii.registerFunction('lo::nobody', nobody)
iii.registerFunction('lo::namespace', namespace)
iii.registerFunction('lo::namespace-before', namespaceBefore)
iii.registerFunction('lo::quick', quick)
iii.registerFunction('lo::send-to', sendTo)
iii.registerFunction('lo::late', late)
iii.registerFunction('lo::measure', measure)
