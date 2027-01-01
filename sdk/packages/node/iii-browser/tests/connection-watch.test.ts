import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  ANSWER_CUT_OFF_MS,
  ANSWER_MS,
  ANSWER_WITH_CALLS_MS,
  FIRST_ASK_MS,
  OPENING_MS,
  QUIET_MS,
  UNANSWERED_CALL_MS,
} from '../src/connection-watch'
import { registerWorker } from '../src/iii'
import type { ISdk } from '../src/types'
import { MockEngine, type MockWebSocket } from './mock-websocket'

const RETRY_MS = 1_000
/** Its time is up, and the second look a moment later is over. */
const ANSWERED = ANSWER_MS + 1
const ANSWERED_CUT_OFF = ANSWER_CUT_OFF_MS + 1
const ANSWERED_WITH_CALLS = ANSWER_WITH_CALLS_MS + 1
const HOUR = 3_600_000

it('gives a weak signal 10 s, and 5 s where the connection is rarely alive', () => {
  expect([ANSWER_MS, ANSWER_CUT_OFF_MS]).toEqual([10_000, 5_000])
})

describe('a connection that is dead although its socket is open', () => {
  let engine: MockEngine
  let sdk: ISdk
  let visibility: DocumentVisibilityState

  const pings = (socket: MockWebSocket = engine.socket) => socket.findAllSent('ping').length
  const say = (type: string, socket: MockWebSocket = engine.socket) => socket.simulateMessage(JSON.stringify({ type }))
  const show = (state: DocumentVisibilityState = 'visible') => {
    visibility = state
    document.dispatchEvent(new Event('visibilitychange'))
  }
  const online = () => window.dispatchEvent(new Event('online'))
  const call = () => void sdk.call({ function_id: 'garden::water', payload: {} }).catch(() => undefined)
  /** Time passes with nobody running: timers only fire afterwards. */
  const sleep = (ms: number) => vi.setSystemTime(Date.now() + ms)
  const pass = (ms: number) => vi.advanceTimersByTime(ms)
  const connect = () =>
    registerWorker('ws://test:49135', { reconnectionConfig: { initialDelayMs: RETRY_MS, jitterFactor: 0 } })
  /** The newest socket opens, on an engine that answers the question. */
  const open = (workerId = 'me') => {
    engine.socket.simulateOpen()
    engine.sendWorkerRegistered(workerId)
    pass(FIRST_ASK_MS)
    say('pong')
    engine.socket.sentRaw.length = 0
  }

  beforeEach(() => {
    vi.useFakeTimers()
    for (const method of ['warn', 'debug', 'error'] as const) vi.spyOn(console, method).mockReturnValue(undefined)
    visibility = 'visible'
    vi.spyOn(document, 'visibilityState', 'get').mockImplementation(() => visibility)
    engine = new MockEngine({ autoOpen: false })
    engine.install()
    sdk = connect()
    open()
  })

  afterEach(async () => {
    await sdk.shutdown()
    engine.uninstall()
    vi.restoreAllMocks()
    vi.useRealTimers()
  })

  describe('is replaced', () => {
    it.each([
      ['the page comes back', () => show(), ANSWERED],
      ['the network comes back', online, ANSWERED_CUT_OFF],
      ['the page comes out of the back/forward cache', () => window.dispatchEvent(new Event('pageshow')), ANSWERED],
    ])('soon after %s', (_, wake, answered) => {
      const dead = engine.socket
      wake()
      expect(pings()).toBe(1)
      pass(answered - 1)
      expect(engine.sockets).toHaveLength(1)
      pass(1)
      expect(engine.sockets).toHaveLength(2)
      expect(dead.readyState).toBe(3)

      // The engine knows the worker again.
      engine.socket.simulateOpen()
      expect(engine.sentParsed[0]).toMatchObject({ type: 'reattach', previous_worker_id: 'me' })
    })

    it('when nothing follows a call', () => {
      const dead = engine.socket
      call()
      pass(UNANSWERED_CALL_MS - 1)
      expect(pings()).toBe(0)
      pass(1 + ANSWERED_WITH_CALLS)
      expect(pings(dead)).toBe(1)
      expect(engine.sockets).toHaveLength(2)
    })

    it('when it is quiet, counted from the last message', () => {
      pass(QUIET_MS - 1_000)
      say('functionregistered')
      pass(QUIET_MS - 1)
      expect(pings()).toBe(0)
      pass(1)
      expect(pings()).toBe(1)
      pass(ANSWERED)
      expect(engine.sockets).toHaveLength(2)
    })

    it.each([
      [
        'a long sleep',
        () => {
          sleep(HOUR)
          show()
        },
      ],
      ['a change of network', online],
    ])('just as soon with a call waiting, after %s', (_, wake) => {
      call()
      wake()
      pass(ANSWERED_CUT_OFF)
      expect(engine.sockets).toHaveLength(2)
    })

    it('just as soon when the page froze right after a change of network', () => {
      call()
      online()
      sleep(ANSWERED_CUT_OFF + 1_000)
      show()
      pass(ANSWERED_CUT_OFF)
      expect(engine.sockets).toHaveLength(2)
    })

    it('just as soon after a sleep that began right after a call', () => {
      call()
      sleep(HOUR)
      // The timer comes before the page says that it is back.
      pass(UNANSWERED_CALL_MS)
      show()
      pass(ANSWERED_CUT_OFF)
      expect(engine.sockets).toHaveLength(2)
    })

    it('in a page out of sight, whose timers are all late', () => {
      show('hidden')
      pass(QUIET_MS)
      expect(pings()).toBe(1)
      for (let n = 0; n < 3; n += 1) {
        expect(engine.sockets).toHaveLength(n < 2 ? 1 : 2)
        sleep(60_000)
        pass(ANSWERED)
      }
    })

    it('when it never finishes opening, and then waits its turn', () => {
      engine.socket.simulateClose()
      pass(RETRY_MS)
      const stuck = engine.sockets.length
      pass(OPENING_MS)
      expect(engine.sockets).toHaveLength(stuck)
      pass(2 * RETRY_MS)
      expect(engine.sockets).toHaveLength(stuck + 1)
    })

    it('without a word from the old socket reaching the new one', () => {
      const dead = engine.socket
      show()
      pass(ANSWERED)
      open('me-again')
      const { length } = engine.sockets
      dead.simulateMessage(JSON.stringify({ type: 'pong' }))
      dead.simulateError()
      dead.simulateClose()
      pass(RETRY_MS)
      expect(engine.sockets).toHaveLength(length)
    })
  })

  describe('is told apart from one that works', () => {
    it('when the page comes back after a moment, on a weak signal', () => {
      show('hidden')
      pass(QUIET_MS)
      sleep(ANSWERED + 1_000)
      show()
      pass(ANSWER_MS - 1)
      expect(engine.sockets).toHaveLength(1)
      say('pong')
    })

    it('when a weak signal takes its time', () => {
      pass(QUIET_MS)
      pass(ANSWER_MS - 1)
      say('pong')
      pass(QUIET_MS - 1)
      expect(engine.sockets).toHaveLength(1)
    })

    it('by any message', () => {
      for (const answer of ['pong', 'functionregistered']) {
        show()
        say(answer)
        pass(ANSWERED)
      }
      expect(engine.sockets).toHaveLength(1)
    })

    it('while messages arrive, without a question', () => {
      for (let n = 0; n < 6; n += 1) {
        pass(QUIET_MS / 2)
        say('functionregistered')
      }
      expect(pings()).toBe(0)
    })

    it('when a large result takes long to arrive', () => {
      call()
      pass(UNANSWERED_CALL_MS)
      // The reader looks elsewhere and comes back meanwhile.
      show('hidden')
      show()
      pass(ANSWERED_WITH_CALLS - 1)
      expect(engine.sockets).toHaveLength(1)
      say('pong')
      pass(ANSWERED_WITH_CALLS)
      expect(engine.sockets).toHaveLength(1)
    })

    it('when a large message left just before the time was up', () => {
      // `send` puts it there, the network takes it away.
      call()
      engine.socket.bufferedAmount = 1_000_000
      show()
      engine.socket.bufferedAmount = 0
      pass(ANSWERED_WITH_CALLS)
      expect(engine.sockets).toHaveLength(1)
      // Nothing after that: dead all the same.
      pass(ANSWERED_WITH_CALLS)
      expect(engine.sockets).toHaveLength(2)
    })

    it('after sleep: the time asleep is no silence', () => {
      show()
      sleep(HOUR)
      pass(ANSWERED)
      expect(engine.sockets).toHaveLength(1)
      expect(pings()).toBe(2)
      say('pong')
      pass(ANSWERED)
      expect(engine.sockets).toHaveLength(1)
    })

    it('when its engine has never answered the question', async () => {
      await sdk.shutdown()
      sdk = connect()
      engine.socket.simulateOpen()
      engine.sendWorkerRegistered('me')
      const { length } = engine.sockets
      for (let n = 0; n < 20; n += 1) {
        call()
        show()
        pass(QUIET_MS)
      }
      expect(engine.sockets).toHaveLength(length)
    })

    it('but not when nothing ever came, not even on the first socket', async () => {
      await sdk.shutdown()
      sdk = connect()
      engine.socket.simulateOpen()
      const { length } = engine.sockets
      // It has said who it is, which is a call like any other.
      pass(UNANSWERED_CALL_MS + ANSWERED)
      expect(engine.sockets).toHaveLength(length + 1)
    })

    it('when another engine behind the address no longer answers it', () => {
      engine.socket.simulateClose()
      pass(RETRY_MS)
      engine.socket.simulateOpen()
      engine.sendWorkerRegistered('me')
      const { length } = engine.sockets
      for (let n = 0; n < 20; n += 1) {
        show()
        pass(QUIET_MS)
      }
      expect(engine.sockets).toHaveLength(length)

      // One that never said anything is a different matter.
      engine.socket.simulateClose()
      pass(RETRY_MS)
      engine.socket.simulateOpen()
      pass(UNANSWERED_CALL_MS + ANSWERED_WITH_CALLS)
      expect(engine.sockets.length).toBeGreaterThan(length + 1)
    })
  })

  it('asks nothing in a page out of sight, and once for two reasons together', () => {
    show('hidden')
    expect(pings()).toBe(0)
    show()
    window.dispatchEvent(new Event('pageshow'))
    expect(pings()).toBe(1)
  })

  it('gives each next silent socket more time, until one answers', () => {
    show()
    pass(ANSWERED)
    engine.socket.simulateOpen()
    show()
    pass(2 * ANSWER_MS)
    expect(engine.sockets).toHaveLength(2)
    pass(1)
    expect(engine.sockets).toHaveLength(3)

    // The first answer of a new socket proves little, one to a real question does.
    open()
    show()
    pass(ANSWERED)
    expect(engine.sockets).toHaveLength(3)
    say('pong')
    show()
    pass(ANSWERED)
    expect(engine.sockets).toHaveLength(4)
  })

  it('gives a result that was too large for the time more of it on the next socket', () => {
    call()
    pass(UNANSWERED_CALL_MS + ANSWERED_WITH_CALLS)
    expect(engine.sockets).toHaveLength(2)

    open()
    call()
    pass(UNANSWERED_CALL_MS + 2 * ANSWER_WITH_CALLS_MS)
    expect(engine.sockets).toHaveLength(2)
    pass(1)
    expect(engine.sockets).toHaveLength(3)
  })

  it('takes no late answer to an earlier question for one to this', () => {
    call()
    pass(UNANSWERED_CALL_MS + ANSWERED_WITH_CALLS)
    expect(engine.sockets).toHaveLength(2)

    // The new socket's first ping is answered once a call has been asked about.
    engine.socket.simulateOpen()
    engine.sendWorkerRegistered('me-again')
    call()
    pass(UNANSWERED_CALL_MS)
    expect(pings()).toBe(2)
    say('pong')
    call()
    pass(UNANSWERED_CALL_MS + 2 * ANSWER_WITH_CALLS_MS)
    expect(engine.sockets).toHaveLength(2)
    pass(1)
    expect(engine.sockets).toHaveLength(3)
  })

  it('still asks after the clock was set back', () => {
    const { socket } = engine
    sleep(-HOUR)
    say('functionregistered')
    sleep(-HOUR)
    pass(QUIET_MS)
    expect(pings(socket)).toBe(1)
  })

  it('makes a pending try at once when the network comes back, and does not count it', async () => {
    await sdk.shutdown()
    sdk = registerWorker('ws://test:49135', {
      reconnectionConfig: { initialDelayMs: RETRY_MS, jitterFactor: 0, maxRetries: 1 },
    })
    for (let n = 0; n < 5; n += 1) {
      const { length } = engine.sockets
      engine.socket.simulateClose()
      online()
      expect(engine.sockets).toHaveLength(length + 1)
      pass(RETRY_MS)
      expect(engine.sockets).toHaveLength(length + 1)
    }
  })

  describe('when it was given up before the engine said who it is', () => {
    const conflict = (holder = 'me-before') =>
      engine.socket.simulateMessage(
        JSON.stringify({
          type: 'registrationrejected',
          code: 'WORKER_NAMESPACE_CONFLICT',
          worker_name: 'console',
          namespace: 'default',
          owner_worker_id: holder,
        }),
      )
    const states: string[] = []
    beforeEach(() => {
      show()
      pass(ANSWERED)
      engine.socket.simulateOpen()
      show()
      pass(2 * ANSWERED)
      engine.socket.simulateOpen()
      states.length = 0
      sdk.addConnectionStateListener((state) => states.push(state))
    })

    it('goes on trying while the engine still holds the name for it', () => {
      const { length } = engine.sockets
      conflict()
      pass(RETRY_MS)
      expect(engine.sockets).toHaveLength(length + 1)
      expect(states).not.toContain('failed')
    })

    it('gives up at once when the holder turns out to be somebody else', () => {
      conflict()
      pass(RETRY_MS)
      engine.socket.simulateOpen()
      engine.sendWorkerRegistered('me-again')
      const { length } = engine.sockets
      conflict('another-worker')
      expect(states).toContain('failed')
      pass(HOUR)
      expect(engine.sockets).toHaveLength(length)
    })

    it('also when the next one was lost before the engine refused it', () => {
      engine.sendWorkerRegistered('me-again')
      pass(FIRST_ASK_MS)
      // It knows who asks, and has not decided about the name.
      say('pong')
      engine.socket.simulateClose()
      pass(RETRY_MS)
      engine.socket.simulateOpen()
      engine.sendWorkerRegistered('me-once-more')
      conflict()
      expect(states).not.toContain('failed')
    })

    it('and not once a later connection had the name', () => {
      engine.sendWorkerRegistered('me-again')
      say('functionregistered')
      engine.socket.simulateClose()
      pass(RETRY_MS)
      engine.socket.simulateOpen()
      engine.sendWorkerRegistered('me-once-more')
      conflict('another-worker')
      expect(states).toContain('failed')
    })

    it('but not for ever, however often it is refused', () => {
      for (let n = 0; n < 200 && !states.includes('failed'); n += 1) {
        conflict()
        pass(RETRY_MS)
        if (engine.socket.readyState === 0) engine.socket.simulateOpen()
      }
      expect(states).toContain('failed')
    })

    it('takes no for an answer once the engine has had its time', () => {
      sleep(HOUR)
      const forgets = vi.spyOn(window, 'removeEventListener')
      conflict()
      expect(states).toContain('failed')
      expect(forgets).toHaveBeenCalledWith('online', expect.any(Function))
    })
  })

  describe('when its name is refused after the engine said who it is', () => {
    const refusedBy = (holder: string) => {
      engine.socket.simulateClose()
      pass(RETRY_MS)
      engine.socket.simulateOpen()
      engine.sendWorkerRegistered('me-again')
      engine.socket.simulateMessage(
        JSON.stringify({
          type: 'registrationrejected',
          code: 'WORKER_NAMESPACE_CONFLICT',
          worker_name: 'console',
          namespace: 'default',
          owner_worker_id: holder,
        }),
      )
    }

    it('goes on trying while its own earlier connection holds it', () => {
      refusedBy('me')
      pass(RETRY_MS)
      expect(engine.sockets).toHaveLength(3)
      expect(sdk.getFatalError()).toBeUndefined()
    })

    it('fails the calls that wait at once when another worker holds it', async () => {
      const waiting = expect(sdk.call({ function_id: 'garden::water', payload: {} })).rejects.toThrow(
        /WORKER_NAMESPACE_CONFLICT/,
      )
      refusedBy('another-worker')
      await waiting
      pass(HOUR)
      expect(engine.sockets).toHaveLength(2)
    })
  })

  it('leaves nothing behind after shutdown', async () => {
    const { socket } = engine
    await sdk.shutdown()
    expect(vi.getTimerCount()).toBe(0)
    show()
    online()
    pass(QUIET_MS + ANSWERED)
    expect(pings(socket)).toBe(0)
    expect(engine.sockets).toHaveLength(1)
  })
})
