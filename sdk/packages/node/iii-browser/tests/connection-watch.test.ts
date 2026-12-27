import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ANSWER_MS, FIRST_ASK_MS, QUIET_MS, UNANSWERED_CALL_MS } from '../src/connection-watch'
import { registerWorker } from '../src/iii'
import type { ISdk } from '../src/types'
import { MockEngine, type MockWebSocket } from './mock-websocket'

const RETRY_MS = 1_000

describe('a connection that is dead although its socket is open', () => {
  let engine: MockEngine
  let sdk: ISdk
  let visibility: DocumentVisibilityState

  const pings = (socket: MockWebSocket = engine.socket) => socket.findAllSent('ping').length
  const say = (type: string, socket: MockWebSocket = engine.socket) => socket.simulateMessage(JSON.stringify({ type }))
  const show = (state: DocumentVisibilityState) => {
    visibility = state
    document.dispatchEvent(new Event('visibilitychange'))
  }
  const call = () => sdk.call({ function_id: 'garden::water', payload: {} }).catch(() => undefined)

  beforeEach(() => {
    vi.useFakeTimers()
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    visibility = 'visible'
    vi.spyOn(document, 'visibilityState', 'get').mockImplementation(() => visibility)
    engine = new MockEngine({ autoOpen: false })
    engine.install()
    sdk = registerWorker('ws://test:49135', { reconnectionConfig: { initialDelayMs: RETRY_MS, jitterFactor: 0 } })
    engine.socket.simulateOpen()
    engine.sendWorkerRegistered('me')
    // An engine that knows the question.
    say('pong')
    vi.advanceTimersByTime(FIRST_ASK_MS)
    engine.socket.sentRaw.length = 0
    say('functionregistered')
  })

  afterEach(async () => {
    await sdk.shutdown()
    engine.uninstall()
    vi.restoreAllMocks()
    vi.useRealTimers()
  })

  it.each([
    ['the page comes back', () => show('visible')],
    ['the network comes back', () => window.dispatchEvent(new Event('online'))],
    ['the page comes out of the back/forward cache', () => window.dispatchEvent(new Event('pageshow'))],
  ])('asks at once when %s, and replaces a socket that stays silent', (_, wake) => {
    const dead = engine.socket
    wake()
    expect(pings()).toBe(1)
    vi.advanceTimersByTime(ANSWER_MS - 1)
    expect(engine.sockets).toHaveLength(1)
    vi.advanceTimersByTime(1)
    expect(engine.sockets).toHaveLength(2)
    expect(dead.readyState).toBe(3)

    // The engine knows the worker again.
    engine.socket.simulateOpen()
    expect(engine.sentParsed[0]).toMatchObject({ type: 'reattach', previous_worker_id: 'me' })
  })

  it('keeps a socket that answers, with anything', () => {
    for (const answer of ['pong', 'functionregistered']) {
      show('visible')
      say(answer)
      vi.advanceTimersByTime(ANSWER_MS)
    }
    expect(engine.sockets).toHaveLength(1)
  })

  it('asks nothing when the page is hidden, and once for two reasons together', () => {
    show('hidden')
    expect(pings()).toBe(0)
    show('visible')
    window.dispatchEvent(new Event('online'))
    expect(pings()).toBe(1)
  })

  it('asks when nothing follows a call', () => {
    const dead = engine.socket
    void call()
    vi.advanceTimersByTime(UNANSWERED_CALL_MS - 1)
    expect(pings()).toBe(0)
    vi.advanceTimersByTime(1 + ANSWER_MS)
    expect(pings(dead)).toBe(1)
    expect(engine.sockets).toHaveLength(2)
  })

  it('leaves a call that takes long alone while the engine answers', () => {
    void call()
    vi.advanceTimersByTime(UNANSWERED_CALL_MS)
    say('pong')
    vi.advanceTimersByTime(QUIET_MS - 1)
    expect(pings()).toBe(1)
    expect(engine.sockets).toHaveLength(1)
  })

  it('asks a quiet connection, and never one on which messages arrive', () => {
    for (let n = 0; n < 6; n += 1) {
      vi.advanceTimersByTime(QUIET_MS / 2)
      say('functionregistered')
    }
    expect(pings()).toBe(0)
    vi.advanceTimersByTime(2 * QUIET_MS)
    expect(pings()).toBe(1)
    vi.advanceTimersByTime(ANSWER_MS)
    expect(engine.sockets).toHaveLength(2)
  })

  it('asks again after sleep instead of taking the time asleep for silence', () => {
    show('visible')
    // Asleep: the clock moves on, the timer only fires afterwards.
    vi.setSystemTime(Date.now() + 3_600_000)
    vi.advanceTimersByTime(ANSWER_MS)
    expect(engine.sockets).toHaveLength(1)
    expect(pings()).toBe(2)
    say('pong')
    vi.advanceTimersByTime(ANSWER_MS)
    expect(engine.sockets).toHaveLength(1)
  })

  it('waits while a large message is still going out', () => {
    engine.socket.bufferedAmount = 3_000_000
    show('visible')
    engine.socket.bufferedAmount = 1_000_000
    vi.advanceTimersByTime(ANSWER_MS)
    expect(engine.sockets).toHaveLength(1)
    // Nothing more leaves: that is dead, too.
    vi.advanceTimersByTime(ANSWER_MS)
    expect(engine.sockets).toHaveLength(2)
  })

  it('gives each next silent socket more time', () => {
    show('visible')
    vi.advanceTimersByTime(ANSWER_MS)
    engine.socket.simulateOpen()
    vi.advanceTimersByTime(UNANSWERED_CALL_MS + 2 * ANSWER_MS - 1)
    expect(engine.sockets).toHaveLength(2)
    vi.advanceTimersByTime(1)
    expect(engine.sockets).toHaveLength(3)
  })

  it('makes a pending try at once when the network comes back', () => {
    engine.socket.simulateClose()
    window.dispatchEvent(new Event('online'))
    expect(engine.sockets).toHaveLength(2)
    vi.advanceTimersByTime(RETRY_MS)
    expect(engine.sockets).toHaveLength(2)
  })

  it('never gives up on an engine that has not answered the question before', async () => {
    await sdk.shutdown()
    sdk = registerWorker('ws://older:49135')
    engine.socket.simulateOpen()
    const { length } = engine.sockets
    for (let n = 0; n < 20; n += 1) {
      void call()
      show('visible')
      vi.advanceTimersByTime(QUIET_MS)
    }
    expect(engine.sockets).toHaveLength(length)

    // Once it has, silence counts.
    say('pong')
    show('visible')
    vi.advanceTimersByTime(ANSWER_MS)
    expect(engine.sockets).toHaveLength(length + 1)
  })

  it('asks for the first time soon after connecting, and once an engine has answered, not again', async () => {
    await sdk.shutdown()
    sdk = registerWorker('ws://other:49135', { reconnectionConfig: { initialDelayMs: RETRY_MS, jitterFactor: 0 } })
    engine.socket.simulateOpen()
    expect(pings()).toBe(0)
    vi.advanceTimersByTime(FIRST_ASK_MS)
    expect(pings()).toBe(1)
    say('pong')
    engine.socket.simulateClose()
    vi.advanceTimersByTime(RETRY_MS)
    engine.socket.simulateOpen()
    say('workerregistered')
    vi.advanceTimersByTime(FIRST_ASK_MS)
    expect(pings()).toBe(0)
  })

  it('asks nothing after shutdown', async () => {
    const { socket } = engine
    await sdk.shutdown()
    show('visible')
    window.dispatchEvent(new Event('online'))
    vi.advanceTimersByTime(QUIET_MS + ANSWER_MS)
    expect(pings(socket)).toBe(0)
    expect(engine.sockets).toHaveLength(1)
  })
})
