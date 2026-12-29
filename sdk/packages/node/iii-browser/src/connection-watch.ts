/**
 * Notices a connection that is dead although its socket still says it's open.
 *
 * After sleep, a change of network or a phone coming back to the page, a
 * browser may take minutes to close such a socket. Until then calls wait and
 * events don't arrive. So the engine is asked for a sign of life
 * - when the page comes back or the network does,
 * - when a call went out and nothing has come in since,
 * - when nothing has come in for a while,
 * and only a question that nothing at all follows replaces the socket.
 *
 * Silence alone is no proof, so:
 * - While calls are waiting for their result the engine gets longer. A browser
 *   hands over a large result only once all of it is here, and the answer
 *   queues behind it. Not after sleep or on a new network: what was under way
 *   is lost there anyway.
 * - An engine or a proxy that doesn't know the question would look dead
 *   forever. So silence counts on a connection that has answered it before, or
 *   on one from which nothing at all has come since it opened.
 */

/** How soon after connecting the engine is asked for the first time. */
export const FIRST_ASK_MS = 1_000
/** A call that nothing followed for this long is worth a question. */
export const UNANSWERED_CALL_MS = 3_000
/** So is a connection on which nothing came in for this long. */
export const QUIET_MS = 30_000
/**
 * How long the engine has to say anything at all. On a weak mobile signal an
 * answer can take longer than 5 s, and that connection is worth keeping.
 */
export const ANSWER_MS = 10_000
/** After sleep and when the network comes back: the old connection is rarely alive then. */
export const ANSWER_CUT_OFF_MS = 5_000
/** The same while calls wait for their result. */
export const ANSWER_WITH_CALLS_MS = 20_000
/** The most it gets, once sockets were replaced and no answer came. */
export const MAX_ANSWER_MS = 60_000
/** How long a socket may take to open. */
export const OPENING_MS = 20_000
/** A timer this late was held up: the answer may lie unread behind it. */
const LATE_MS = 1_000
/** This late is sleep. A page out of sight has its timers held up by a minute. */
const ASLEEP_MS = 90_000

export interface WatchedConnection {
  isOpen(): boolean
  callsWaiting(): boolean
  /** Bytes handed to the socket that haven't left yet. */
  pendingBytes(): number
  /** Bytes that have left, over all sockets. */
  sentBytes(): number
  /** Send the engine a message it always answers. */
  ping(): void
  /** Give this socket up and connect again. */
  replace(): void
  /** Connect now if it only waits for its next try. */
  retryNow(): void
}

type Timer = ReturnType<typeof setTimeout>
type Question = 'idle' | 'calls'

export class ConnectionWatch {
  private timer?: Timer
  /** When `timer` is due. */
  private due = 0
  private firstAsk?: Timer
  /** A call went out, and nothing has come in since. */
  private callOut = false
  /** A question is out. */
  private asking = false
  /** It was asked after sleep or on a new network. */
  private askedCutOff = false
  private lastHeard = 0
  /** Something came on this socket. */
  private heardHere = false
  /** Pings sent on it and pongs that came: the engine answers in order. */
  private pings = 0
  private pongs = 0
  /** The ping that asked `question`. */
  private questionPing = 0
  /** This engine has answered the question on some connection. */
  private answers = false
  /** The question that is out, or whose answer hasn't come: with calls waiting or not. */
  private question?: Question
  /**
   * Sockets given up in a row after such a question. Only an answer to the same
   * kind starts over: a new socket answers its first question in any case, and
   * a result too large for the time would be cut off again and again.
   */
  private replaced = { idle: 0, calls: 0 }
  private stopListening?: () => void

  constructor(private readonly connection: WatchedConnection) {}

  start(): void {
    const page = (globalThis as { document?: Document }).document
    // A worker has no `document`; Node and React Native have neither of the two.
    const target = globalThis as Partial<Pick<Window, 'addEventListener' | 'removeEventListener'>>
    const onShown = () => {
      if (page?.visibilityState === 'visible') this.wake(false)
    }
    const onRestored = () => this.wake(false)
    const onOnline = () => this.wake(true)
    page?.addEventListener?.('visibilitychange', onShown)
    target.addEventListener?.('pageshow', onRestored)
    target.addEventListener?.('online', onOnline)
    this.stopListening = () => {
      page?.removeEventListener?.('visibilitychange', onShown)
      target.removeEventListener?.('pageshow', onRestored)
      target.removeEventListener?.('online', onOnline)
    }
  }

  stop(): void {
    this.closed()
    this.stopListening?.()
    this.stopListening = undefined
  }

  /** A new socket is on its way. */
  opening(): void {
    this.after(OPENING_MS, () => this.connection.replace())
  }

  opened(): void {
    this.closed()
    this.lastHeard = Date.now()
    this.waitForQuiet()
  }

  /**
   * The worker has said who it is on the new socket. The first question comes
   * after that, so its answer also says that the engine has read it.
   */
  announced(): void {
    this.sentCall()
    if (this.answers) return this.ping()
    this.firstAsk = unref(
      setTimeout(() => {
        if (this.connection.isOpen()) this.ping()
      }, FIRST_ASK_MS),
    )
  }

  /** Whether this socket has answered: the engine knows who is on it. */
  isProven(): boolean {
    return this.pongs > 0
  }

  closed(): void {
    clearTimeout(this.timer)
    clearTimeout(this.firstAsk)
    this.timer = undefined
    this.callOut = false
    this.asking = false
    this.question = undefined
    this.heardHere = false
    this.pings = 0
    this.pongs = 0
  }

  /** Any message is a sign of life, whatever it says. */
  heard(): void {
    this.heardHere = true
    this.lastHeard = Date.now()
    // Messages can come by the hundred: the quiet timer is left running and
    // looks at `lastHeard` when it is due.
    if (this.callOut || this.asking) this.waitForQuiet()
  }

  /** A pong. One to an earlier ping says nothing about the question. */
  answered(): void {
    this.answers = true
    this.pongs += 1
    if (!this.question || this.pongs < this.questionPing) return
    this.replaced[this.question] = 0
    this.question = undefined
  }

  private ping(): void {
    this.pings += 1
    this.connection.ping()
  }

  /** A call that wants a result went out. */
  sentCall(): void {
    if (this.callOut || this.asking || !this.connection.isOpen()) return
    this.callOut = true
    this.after(UNANSWERED_CALL_MS, (lateBy) => this.ask(lateBy > ASLEEP_MS))
  }

  private wake(newNetwork: boolean): void {
    const overdue = this.timer ? Date.now() - this.due : 0
    if (!this.connection.isOpen()) return this.connection.retryNow()
    // A question is out already, unless its time ran out while nobody ran.
    if (this.asking && overdue <= 0 && !newNetwork) return
    this.ask(newNetwork || overdue > ASLEEP_MS || (this.asking && this.askedCutOff))
  }

  private waitForQuiet(): void {
    this.callOut = false
    this.asking = false
    // At most that long, also when the clock was set back meanwhile.
    this.after(Math.min(QUIET_MS, this.lastHeard + QUIET_MS - Date.now()), (lateBy) => {
      const quiet = Date.now() - this.lastHeard
      if (quiet >= 0 && quiet < QUIET_MS) this.waitForQuiet()
      else this.ask(lateBy > ASLEEP_MS)
    })
  }

  /** `cutOff`: what was under way before is lost, so nothing speaks for waiting. */
  private ask(cutOff: boolean, lateBefore = false): void {
    if (!this.connection.isOpen()) return
    this.asking = true
    this.askedCutOff = cutOff
    // Before the question, which leaves any socket, a dead one too.
    const pending = this.connection.pendingBytes()
    this.ping()
    this.questionPing = this.pings
    this.waitForAnswer(cutOff, pending, lateBefore)
  }

  private waitForAnswer(cutOff: boolean, pending: number, lateBefore: boolean): void {
    const question: Question = this.connection.callsWaiting() && !cutOff ? 'calls' : 'idle'
    this.question = question
    const quiet = cutOff ? ANSWER_CUT_OFF_MS : ANSWER_MS
    const patience = question === 'calls' ? ANSWER_WITH_CALLS_MS : quiet
    const sent = this.connection.sentBytes()
    this.after(Math.min(patience * 2 ** this.replaced[question], MAX_ANSWER_MS), (lateBy) => {
      // The page was busy or asleep: what came meanwhile is read first.
      this.timer = unref(
        setTimeout(() => {
          if (!this.connection.isOpen()) return
          // Held up once, it asks again. Twice in a row with nothing in between
          // is a page out of sight on a dead connection.
          if (lateBy > LATE_MS && !lateBefore) return this.ask(cutOff || lateBy > ASLEEP_MS, true)
          // The question still waited behind a large message that is leaving.
          if (pending > 0 && this.connection.sentBytes() > sent) {
            return this.waitForAnswer(cutOff, this.connection.pendingBytes(), lateBefore)
          }
          if (!this.isProven() && (this.heardHere || !this.answers)) {
            // It never said that it knows the question.
            this.lastHeard = Date.now()
            return this.waitForQuiet()
          }
          this.replaced[question] += 1
          this.connection.replace()
        }, 0),
      )
    })
  }

  private after(ms: number, act: (lateBy: number) => void): void {
    clearTimeout(this.timer)
    const due = Date.now() + ms
    this.due = due
    this.timer = unref(setTimeout(() => act(Date.now() - due), ms))
  }
}

/** In Node a timer must not keep the process alive on its own. */
function unref(timer: Timer): Timer {
  ;(timer as { unref?: () => void }).unref?.()
  return timer
}
