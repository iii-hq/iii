/**
 * Notices a connection that is dead although its socket still says it's open.
 *
 * After sleep, a change of network or a phone coming back to the page, a
 * browser may take minutes to close such a socket. Until then calls wait and
 * events don't arrive. So the engine is asked for a sign of life, and only a
 * question that nothing at all answers replaces the socket.
 *
 * It asks
 * - when the page comes back or the network does,
 * - when a call went out and nothing has come in since,
 * - when nothing has come in for a while.
 *
 * An engine or a proxy that doesn't know the question would look dead forever.
 * So it is asked once soon after connecting, and silence only counts once an
 * answer to it has come.
 */

/** A call that nothing followed for this long is worth a question. */
export const UNANSWERED_CALL_MS = 3_000
/** So is a connection on which nothing came in for this long. */
export const QUIET_MS = 30_000
/** How long the engine has to say anything at all. */
export const ANSWER_MS = 5_000
/** The most it gets, once sockets were replaced and stayed silent. */
export const MAX_ANSWER_MS = 60_000
/** How soon after connecting it is asked for the first time. */
export const FIRST_ASK_MS = 1_000
/** A timer this late was asleep with the page: the answer may lie unread. */
const LATE_MS = 1_000

export interface WatchedConnection {
  isOpen(): boolean
  /** Bytes handed to the socket that haven't left yet. */
  pendingBytes(): number
  /** Send the engine a message it always answers. */
  ping(): void
  /** Give this socket up and connect again. */
  replace(): void
  /** Connect now if it only waits for its next try. */
  retryNow(): void
}

export class ConnectionWatch {
  private timer?: ReturnType<typeof setTimeout>
  private firstAsk?: ReturnType<typeof setTimeout>
  /** The engine has answered the question before. */
  private answers = false
  /** Something went out that wants an answer, and nothing has come in since. */
  private asked = false
  /** A question is out. */
  private asking = false
  private heardSinceTimer = false
  /** Sockets given up in a row, none of which brought anything. */
  private replaced = 0
  private stopListening?: () => void

  constructor(private readonly connection: WatchedConnection) {}

  start(): void {
    const { document, window } = globalThis as { document?: Document; window?: Window }
    const onWake = () => this.wake()
    const onVisible = () => {
      if (document?.visibilityState === 'visible') this.wake()
    }
    // Neither exists in Node, and React Native has no `document`.
    document?.addEventListener?.('visibilitychange', onVisible)
    window?.addEventListener?.('online', onWake)
    window?.addEventListener?.('pageshow', onWake)
    this.stopListening = () => {
      document?.removeEventListener?.('visibilitychange', onVisible)
      window?.removeEventListener?.('online', onWake)
      window?.removeEventListener?.('pageshow', onWake)
    }
  }

  stop(): void {
    this.closed()
    this.stopListening?.()
    this.stopListening = undefined
  }

  opened(): void {
    this.settle()
    if (this.answers) return
    this.firstAsk = unref(
      setTimeout(() => {
        if (this.connection.isOpen()) this.connection.ping()
      }, FIRST_ASK_MS),
    )
  }

  closed(): void {
    clearTimeout(this.timer)
    clearTimeout(this.firstAsk)
    this.timer = undefined
    this.asked = false
    this.asking = false
  }

  /** Any message is a sign of life, whatever it says. */
  heard(): void {
    this.replaced = 0
    // Messages can come by the hundred: the running timer is only replaced
    // when it stands for a question, and looks for itself otherwise.
    this.heardSinceTimer = true
    if (this.asked || this.asking) this.settle()
  }

  /** The answer to the question itself. */
  answered(): void {
    this.answers = true
  }

  /** A call that wants a result went out. */
  sentCall(): void {
    if (this.asked || this.asking || !this.connection.isOpen()) return
    this.asked = true
    this.after(UNANSWERED_CALL_MS, () => this.ask())
  }

  private wake(): void {
    if (!this.connection.isOpen()) this.connection.retryNow()
    else if (!this.asking) this.ask()
  }

  private settle(): void {
    this.asked = false
    this.asking = false
    this.waitForQuiet()
  }

  private waitForQuiet(): void {
    this.heardSinceTimer = false
    this.after(QUIET_MS, () => (this.heardSinceTimer ? this.waitForQuiet() : this.ask()))
  }

  private ask(): void {
    if (!this.connection.isOpen()) return
    this.asking = true
    this.connection.ping()
    this.waitForAnswer(this.connection.pendingBytes())
  }

  private waitForAnswer(pending: number): void {
    const answerMs = Math.min(ANSWER_MS * 2 ** this.replaced, MAX_ANSWER_MS)
    this.after(answerMs, (late) => {
      if (!this.connection.isOpen()) return
      if (late) return this.ask()
      if (!this.answers) return this.settle()
      // A large message is still going out ahead of the question.
      const left = this.connection.pendingBytes()
      if (left > 0 && left < pending) return this.waitForAnswer(left)
      this.replaced += 1
      this.closed()
      this.connection.replace()
    })
  }

  private after(ms: number, act: (late: boolean) => void): void {
    clearTimeout(this.timer)
    const due = Date.now() + ms
    this.timer = unref(setTimeout(() => act(Date.now() - due > LATE_MS), ms))
  }
}

/** In Node a timer must not keep the process alive on its own. */
function unref(timer: ReturnType<typeof setTimeout>): ReturnType<typeof setTimeout> {
  ;(timer as { unref?: () => void }).unref?.()
  return timer
}
