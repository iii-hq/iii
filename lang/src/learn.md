# start
iii in two minutes: a worker, its functions, and how to work on one. Read this first.

A program is a worker of the iii mesh. A folder is one worker: `iii.worker.yaml` with its `name:`, and `.iii` files in `src/`, which all see each other. `functions: provider::anthropic` in that file gives its functions another name in front than the worker's. There are no packages: code that others should use is a worker, in any language, and you call it as if it were here.

```iii
import { get, set } from state

type NewOrder = { sku: String, count: Int }
type Order = NewOrder & { id: String }

/// Takes an order and gives it an id.
export fn create(new: NewOrder): Order {
  const order = Order { ..new, id: uuid() }
  set({ scope: "orders", key: order.id, value: order })
  return order
}

fn double(n: Int): Int = n * 2

test "twice" {
  expect double(2) == 4
}
```

- `export fn` is on the mesh as `<worker>::<name>`, and needs a `///` line that says what it does. `fn` stays here.
- A call of another worker looks like a call of a function here. There is no `await` and no client.
- `const` stays, `let` changes. Values are values: a change of a copy never changes the original.
- The last expression is not returned: write `return`, or the short form `fn f(x: Int): Int = x * 2`.
- There is no `null`. What can be missing is `T?`, which is `Some(v)` or `None`.
- One statement on a line, no semicolons. Text is `"in double quotes, with ${values}"`.
- `edition: 1` in `iii.worker.yaml` says for which edition of the language a worker is written. Every later `iiic` builds it and runs it the same.

How to work: `lang::new` makes the folder, `lang::check` gives every problem with its fix and says what each function touches, `lang::test` runs the tests, `lang::format` writes it in the one way. Of each worker that you call, `lang::complete` and `lang::hover` know the functions and their types.

# types
Records, enums, types with a rule, lists, maps, sets, and your own operators and methods.

```iii
type Sku = String
type Quantity = Int where it > 0 && it <= 1000
type Item = { sku: Sku, count: Quantity, note: String? }
type Page<T> = { items: T[], next: String? }

enum Payment { Cash, Card { last4: String }, Invoice(Int) }

fn say(p: Payment): String = p ?> {
  Cash => "cash"
  Card { last4 } => "card ${last4}"
  Invoice(days) if days > 30 => "late"
  Invoice(days) => "in ${days} days"
}
type Money = { cents: Int }
fn +(a: Money, b: Money): Money = { cents: a.cents + b.cents }
fn shown(m: Money): String = "${m.cents} cents"

fn all(): String {
  const item = Item { sku: "tea", count: 2 }
  const more = Item { ..item, count: 3 }
  const names = ["b", "a"].sorted().map(n => n.upper())
  let counts: Map<String, Int> = map()
  counts.set("tea", 1)
  counts.set("tea", counts.get("tea").or(0) + 1)
  for n in names { counts.set(n, 0) }
  return (Money { cents: 1 } + Money { cents: 2 }).shown() + "${more.count} ${counts.len()}"
}
```

- Types: `Int`, `Float`, `Decimal` (exact), `Bool`, `String`, `Bytes`, `Json`, `U8`, `U32`, `U64`, `T[]`, `Map<K, V>`, `Set<T>`, `T?`, `Stream<T>`.
- `type Limits = { most: Int = 3, slow: Bool = false }` says what a field is when nobody says it: a text, a number, `true`, `false`, a list or a map of them, or a variant without fields. Callers may leave it out, and see it in the schema.
- `value ?> { pattern => result }` looks at each case, and the compiler says which one is missing. A pattern can look inside: `Card { owner: Some(name) } => name`, and the same way at the fields of a record: `Ok(Order { paid: true, id }) => id`.
- `x.f(y)` is `f(x, y)`, so each function is a method of its first parameter.
- `enum Target by "kind" { .. }` has the name of its variant in the field `kind`, and `enum Target by fields { Agent { agent: String }, Function { id: String } }` has it nowhere: its fields say which one it is. `enum Skill by fields { Name(String), Full { name: String } }` takes a text or a record: one plain variant for each kind, which are text, number, Bool and list.
- `"yes" | "y" => 1` is one case for both.
- `type Note = { text: String, .. }` takes what has more fields than these, and leaves them out. Without `..` a caller who sends one that nobody knows is told so. A variant and the parameters of an exported function can end like that too.
- A record can have itself in a list or a map, `type Tree = { n: Int, kids: Map<String, Tree> }`, and a variant also in an Option. A field can have any name: `"for": String?` is `r.for`.
- A rule (`where`) is checked where a value comes in, and callers see it in the schema.
- `Quantity.of(n)` gives `Quantity?`; `Quantity(n)` stops the call when it is not one.

# errors
How a function fails, what a caller does about it, and what `?` means.

```iii
enum StockError {
  Unknown { sku: String }
  TooFew { left: Int }
}
resource Stock = memory<Int>()

/// Takes some from the shelf.
export fn take(sku: String, count: Int): Int throws StockError {
  const left = Stock.get(sku) ?> {
    Some(n) => n
    None => throw Unknown { sku }
  }
  if left < count { throw TooFew { left } }
  Stock.set(sku, left - count)
  return left - count
}
/// Takes what there is.
export fn some(sku: String, count: Int): Int {
  return take(sku, count) ?> {
    Ok(left) => left
    Err(TooFew { left }) => 0
    Err(Unknown { sku }) => 0
  }
}
/// Passes a failure on to its caller.
export fn both(a: String, b: String): Int {
  return take(a, 1)? + take(b, 1)?
}
test "nobody takes more than there is" {
  Stock.set("tea", 1)
  expect take("tea", 2) throws TooFew
}
```

- An error is a variant of an enum. It goes over the mesh with its values, and another worker matches on it in the same way.
- `TooFew "TOO_FEW" { left: Int } says "only ${left} left"` gives it a code and a text for people.
- `"${e}"` is the text of an error, the same as `e.message`.
- On an Option, `x?` is what is in it; without, the function gives `None`, and a test fails. `body.read<Order>()?` is one.
- `f()?` passes the failure on, and so does `f()` alone: no failure gets lost. `f() ?> { Ok(v) => .., Err(e) => .. }` handles it.
- `Err(e) => throw e` passes on, as it is, what the cases before it did not handle. A function that fails in the ways of two enums says `throws StockError | PriceError`.
- An observer that fails did not do its work: a queue gives it the message again. Handle what another try does not change.
- `using file = open(x) then close(file)` runs the second when the function ends, however it ends.

# time
Days, clocks, time zones, and values by chance.

```iii
/// When an order that comes in now goes out: at nine in Chicago, on the next day that is no weekend.
export fn goes_out(): Int? {
  let day = today("America/Chicago")?.plus_days(1)
  while day.weekday() > 5 { day = day.plus_days(1) }
  return day.at("America/Chicago", 9)
}

test "it is a weekday" {
  const m = goes_out()?.at("America/Chicago")?
  expect m.hour == 9
  expect m.date.weekday() <= 5
  expect m.date > now().at("America/Chicago")?.date
}
```

- A time is an `Int`: milliseconds since 1970. `now()` (`uptime()` only goes forward, for how long something took), `t.iso()` for its text in UTC, `"2026-01-31T15:00:00Z".time()` back, `t + 5.minutes()`.
- `t.at("Europe/Berlin")` is what the clocks there show: `.date`, `.hour`, `.minute`, `.weekday()` of the date, `.text()`. None when no zone has this name.
- A `Date` is a day without a zone: `"2026-01-31".date()`, `.plus_days(n)`, `.plus_months(n)`, `.until(other)`, `<`, and `.at(zone, hour)` for the time. An hour that the clocks skip or show twice is taken care of. `t.ahead(zone)` is how many seconds the clocks there are ahead of UTC, and `t.next_clock_change(zone)` when that changes.
- `random()`, `random_int(1, 6)`, `list.pick()`, `list.shuffled()`. In a test the clock and these start the same at each run.

# calls
Calls to other workers: many at once, retries, queues, metadata, namespaces, and who called.

```iii
import { quote } from pricing
import { send } from email

type Price = { sku: String, cents: Int }

/// The prices of many things.
export fn prices(skus: String[]): Price[] {
  return skus.map(s => { sku: s, cents: quote({ sku: s }) })
}
/// Two things side by side.
export fn two(a: String, b: String): Int {
  const x = spawn first(a)
  const y = spawn first(b)
  return x.join() + y.join()
}
fn first(sku: String): Int = retry(3, () => quote({ sku }))

/// Sends it later, through the queue `mail`, and tells for whom.
export fn later(to: String) {
  send({ to }) with { queue: "mail", metadata: { tenant: "acme" } }
}
/// Who asks.
export fn who(): String = caller() ?> {
  Some(c) => c.worker_name.or("?")
  None => "nobody"
}
```

- `retry(3, () => f())` takes only a call that may run twice: one that only reads, or one that says `execution { idempotent }`.
- Calls that only read and do not need each other start together by themselves. So do your own functions that make such calls, and `map` over them. `execution { in_order }` at a function keeps each call in its turn.
- The same read that is asked for twice at one moment goes out once, so `orders.map(o => users::get(o.user))` asks for each user once. A function that reads the clock or takes something random is always asked.
- `f(x) with { .. }` says how the call goes: `metadata`, `namespace`, `queue`, `timeout` in milliseconds, `trace` for the trace it starts (32 hex digits, or a whole traceparent; the baggage of this call stays out of it), `baggage: { "iii.session_id": id }` for what goes along with it and with every call after it, or `wait: false` for no answer.
- `f(x) with { baggage: { .. } }` works for a function of this worker that is not exported too.
- `export fn f(all input: Json)` takes all that comes in as one value, and its schema is open. With a type, `all r: Order`, the fields are those of the type. A function that is not exported can have others beside it, when `offer` gives them: `fn published(id: String, all input: Json)`.
- `const b: Mailbox<Line> = mailbox("run ${id}")` is a box in this process between two calls: `b.put(x)` leaves something, `b.take(5000)` gives the oldest or waits so many ms for one and is None when none came, and `b.clear()` throws the rest away. `mailbox()` without a name is one of this call's own, for the first of several things that may come: `const b: Mailbox<Price?> = mailbox()`, then `ask(shop, b) with { wait: false }` and `b.take(2000)`. What is left there when the call is over, or after `b.close()`, is dropped, and `b.put` gives -1.
- `sweep(x) with { wait: false }` of a function that is not exported runs on by itself when this call is over. It gets copies, and what goes wrong is in the log.
- `export fn f(..) misread (why) => NotOne { why } { .. }` is what a caller hears whose request can not be read, or has a field that nobody knows. `misread (why) => { ok: false, error: why }` answers instead, with a value of the type that the function gives. `note: Json??` tells null, `Some(None)`, from nothing there, `None`. `j.misread<Order>()` says the same of any `Json`.
- `using t = turn("order ${id}") then t.give()` lets one call at a time go on with that name, in the order in which they came. `free_turn(name)` is None when somebody has it.
- `import { total, Order } from orders` takes a type too: a name with a capital is a type that the functions of `orders` take or give, or that it has as `export type Order = ..` or `export enum`. Write a type once, in the worker that owns it.
- `import { f } from orders in "staging"` takes the worker of another namespace.
- `caller()` and `metadata()` say who called, and what came along. `baggage("iii.session_id")` is what an earlier caller sent along; it goes on by itself with the calls made here. `observer()` is the id of the observer that this call comes from.
- `call("queue::on-message", payload) with { through: id, timeout: 5000 }` runs the function of that one observer and waits for its answer. An error `OBSERVER_NOT_ACTIVE` says that it is gone.
- `call(id, { a: 1 })` calls a function whose id only the running program knows. The answer has the type that its place wants, or is `Json`. An id that is written there, as in `call("shop::order", { a: 1 })`, is for a function that may not be there yet: the effects name it, where an id that the program works out makes them unknown.
- `offer(read, "${team}::read", given: { team })` puts a function of this worker in the mesh under one more id, with `team` already given: nobody who calls it can say another one. `withdraw(id)` takes it back.

# state
What a worker keeps: in memory, on the disk, or in the `state` worker for all.

```iii
resource Seen = memory<Int>()
resource Carts = memory<String[]>(env "CARTS_FILE", "./carts.log")

/// Counts a visit.
export fn visit(page: String): Int {
  const n = Seen.get(page).or(0) + 1
  Seen.set(page, n)
  return n
}
/// Adds to a cart, which is still there after a restart.
export fn add(user: String, sku: String): Int {
  let cart = Carts.get(user).or([])
  cart.push(sku)
  Carts.set(user, cart)
  return cart.len()
}
```

- `memory<T>()` is a map in this process. With a path it is on the disk before a caller has its answer.
- `groups<T>()` is a map of maps: `Carts.set(user, sku, n)`. Keys come in the order in which they were set first.
- Nothing changes what a worker keeps between two places where a call waits: for another worker, the network, `sleep`, or a file that it writes. So reading and then setting a value is safe as long as none of these stands between them.
- A call that computes for long does not hold up the others: they go on beside it, until it looks at what the worker keeps. So compute first, and then read and set. A call that computes for 10 seconds (`III_STEP`) without a wait ends with `too_long`.
- What a worker writes after `fn stop()` has returned is lost, so `stop` also waits for what other calls are still writing.
- State that several copies of a worker share belongs into the `state` or `database` worker.

# observers
Running something after any function of the mesh, and events of your own. HTTP, cron, queues and state changes are this.

```iii
type Request = { method: String, path_params: Map<String, String>, query_params: Map<String, String>, body: Json }
type Order = { id: String, total: Int }

http::on-request { method: "GET", path: "/hello/:name" } ~> (r: Request) => {
  return { status_code: 200, body: { hello: r.path_params.get("name").or("you") } }
}
cron::on-tick { expression: "0 0 * * * *" } ~> () => { log.info("a new hour") }
queue::on-message { topic: "orders" } ~> (o: Order) => { paid(o.id, o.total) }

orders::create ~> (o: Order) if o.total > 500 => { log.info("a large one", { id: o.id }) }
orders::create ~> Err(e) => { log.warn("no order", { code: e.code }) }

/// An order was paid.
export event paid(id: String, total: Int) for (least: Int = 0) if total >= least
```

- `source ~> (answer) => { .. }` runs after each call of `source` that went well; `Err(e) =>` after each that failed. `(answer, call)` also gives the `input`, the `caller` and more.
- `~> deliver` with `fn deliver(all call: Observed)` gets the whole call: `input`, `output`, `error`, `status`, `observer_id`, `caller`.
- `observe(id, "orders::create", to: deliver, args: { least: 5 })` observes a function whose id only the running program knows, until `unobserve(id)`. `to` is a function of this worker, `to: audit::write` that of another one, or a text with its id. It can also say `when`, `capture`, `namespace`, `metadata`, `times`, `expires_in` in ms, and `news: told`, where `fn told(id: String, state: ObserverState)` hears that it is `Pending`, `Observing`, `Failed { code, message }` or `Over { code, message }`. `observer_state(id)` gives the same. It comes back by itself after the connection was lost.
- `import { made } from source in env "NAMESPACE", "default"` takes the namespace from the environment, also for observers.
- The engine checks the condition after `if` where it can, so a call that nobody wants is never sent.
- `export event` makes a source of your own; `paid(..)` tells it. `for (..) if ..` is what an observer can ask for, and `asked.least` is its `least` when the event tells one too. After it, or without it, `joins (id, asked) => { .. }` runs when somebody starts to observe, and an error there refuses them. `paid(..) with { only: id }` tells one observer alone: with it `joins` says how things are now to who comes later, who hears it as soon as it is there. `leaves (id, asked) => { .. }` runs when they stop, or their worker is gone. A third name, `joins (id, asked, to)`, is the function that the observer runs, and a fourth, `joins (id, asked, to, when)`, its condition: the engine looks at that for what you tell with `paid(..)`, and you do for a call `with { through: id }`: `if when.takes({ input }) { .. }`.
- `if observed(paid) { .. }` asks whether anybody observes the event. `reject(id, "TOO_LATE", "the shop is shut")` ends an observer that was let in.

# streams
Values that come one after the other, here and over the mesh.

```iii
/// Counts up.
export fn count(to: Int): Stream<Int> {
  for i in 0..to { yield i }
}
/// Every second one, as they come.
export fn even(xs: Stream<Int>): Stream<Int> {
  for x in xs { if x % 2 == 0 { yield x } }
}
/// All of them together.
export fn sum(xs: Stream<Int>): Int {
  let n = 0
  for x in xs { n += x }
  return n
}
```

- Who reads slowly slows down who writes, also over the mesh. Nothing piles up.
- When the reader leaves, a function that yields ends where it sleeps, waits for a mailbox or for another stream, or at its next `yield`. Its `using` clean-ups run.
- `export fn answer(to: Sink<Word>): Bool { to.send(Word { text: "hi" }); to.close(); return true }` writes into a stream that its caller made, next to what it answers. `send` is false when nobody reads any more.
- `const c: Channel<String> = channel()` makes one here: give `c.writer` to who writes, and read `c.reader.stream()`.
- Sound and pictures go as they are: `to.send_bytes(b)` writes into a sink, and who reads has `Stream<Bytes>`, or bytes between other elements with `enum Piece by fields { Sound(Bytes), Word { text: String } }`.
- `xs.next(within: 500)?` gives the next element of a stream, and None at its end. It throws `NothingYet` when none came in so many ms, and `StreamBroke` when who writes it gave up. In a `for` a stream that breaks ends the call.
- A stream has one reader. A task can be that, `const heard = spawn hear(input)`, and `input.close()` ends it: the loop over the stream is at its end.

# tests
Tests of a function, of a promise, and of a whole mesh of workers.

```iii
fn backwards(t: String): String = t.reverse()

test "twice backwards is the same" (t: String) {
  expect backwards(backwards(t)) == t
}
test "one value" {
  expect backwards("ab") == "ba"
}
```

- A test with parameters runs with many values, and shows the smallest one that fails.
- A test that calls other workers runs them too, from the folders beside this one, in many orders of their messages. A failure says how to run that order again.
- `with stock::get = (sku) => None` answers for a function of another worker until the test ends. A worker that is not here works too: the names of `(sku: String)` are then those of its arguments, and one without a type is `Json`. `with engine::workers::list = () => { workers: [] }` plays the engine.
- While a file is written, other calls go on, in a test as in production, so the orders that are tried include it.
- `settle()` waits until no message is on its way. `sleep` and `now` have a time of their own, so a test never waits.
- `expect f(x) throws TooFew` is for a failure.

# settings
Configuration that changes while the worker runs, logs, and what runs at the start and at the end.

```iii
/// How this worker works.
config {
  /// Orders larger than this are refused.
  most: Int = 100,
  greeting: String = "hello",
  note: String?
}
fn start() { log.info("ready", { most: config.most }) }
fn stop() { log.info("bye") }

/// Refuses what is too much.
export fn allowed(count: Int): Bool = count <= config.most
```

- The configuration worker keeps the settings, with their types. A change is there with the next call, without a restart. `--config <file>` gives a YAML file with what they start with while nobody stored any.
- `most: Int also "max" = 100` takes over what the setting `max` of an older version holds. In a parameter, `value: Json also "data"` accepts both names.
- `log.debug`, `log.info`, `log.warn` and `log.error` take a text and values, and land in the trace of the call. `trace_note({ "order.id": id })` shows a value beside the call there, and `trace_failed(why)` shows the call as failed though it gives an answer.
- `start` runs before others can call this worker. When it fails, the worker ends. `stop` runs after the last call.
- What `start` starts with `spawn` begins when others can call the worker, and runs as long as it does: `spawn save_every_second()`.
- `export fn f(): Int metadata { title: "Read one" }` is what the console shows. `config "Name" metadata { .. } { .. }` does it for the settings.
- `config strict { .. }` ends the worker at its start when the stored settings do not fit or have a name that nobody knows, and keeps the last ones when that comes later. Without `strict`, the defaults stand in.
- `changed (was) => { .. }` right after the settings runs when others came, with `was` for the ones before.
- In a test, `with config = { ..config, most: 1 }` sets them.

# promises
What a function may touch, and what it promises about being called twice.

```iii
resource Stock = memory<Int>()

/// Sets what is there.
export fn put(sku: String, count: Int)
  effects { write Stock }
  execution { idempotent }
{
  Stock.set(sku, count)
}
```

- The compiler finds out what each function touches, and the engine holds it to that. `effects { .. }` is for a promise that should stay: the compiler refuses a body that does more.
- `idempotent` says that a second call changes nothing more, so `retry` and the queue may repeat it. `iiic test` tries to show that it is not true.
- `resource Saved = memory<Bool>() aside` is for what no caller sees, such as what is still to be saved. No promise speaks of it.
- `unobservable` is for a function that carries secrets: nobody can observe its calls, and its trace does not show what it took and answered. Every other trace does, up to 64 KB of each (`III_TRACE_PAYLOAD_MAX_BYTES`), with what looks like a secret taken out by the engine; `III_DISABLE_TRACE_PAYLOADS=1` turns it off.
- `in_order` keeps the calls of a function one after the other.

# files
Files, folders, environment variables and network connections. A worker reaches only the places that its resources name, and whoever allows it to run sees them.

```iii
resource Notes = folder("notes")
resource Certs = folder(env "CERTS", "/etc/ssl/certs") read
resource Clocks = tcp("*.nist.gov:13")
resource Door = port("8080")
/// Adds a line to the notes of a day, and gives how many there are.
export fn note(day: String, line: String): Int {
  const f = Notes.at("${day}.txt")
  f.append("${line}\n".bytes())
  return f.read_text().lines().len()
}
/// What the daytime service of a machine says.
export fn clock(host: String): String {
  using c = Clocks.connect("${host}:13", within: 2000) then c.close()
  return c.read_until("\n".bytes(), within: 2000).text().or("").trim()
}
```

- A place is written in the program, comes from the environment, `folder(env "NAME", "default")`, or from the settings, `tcp(setting "redis.url", "localhost:6379")`. The interface says which, and the value is decided when the worker is added.
- `folder(..)` is a `File`, and `at` is a file in it. A path that leads out of the folder, also through a link, is `Denied`. `folder(..) read` changes nothing there. `worker_folder()` is where relative paths start. `folder("/")` is every file, and then the effects count as `declared` and not as `confirmed`.
- A connection says how it speaks: `tls("a.com:443, *.b.com:443")` names one or more machines, `tcp(..)` is the same with nothing that hides it from who is in between, and `unix("/run/x.sock")` is a program on this machine. `connect()` takes the first, `connect("m.b.com:443")` another one that fits. `tls("*")` is every machine. Who limits this worker allows it by its name, `connects: ["notes:Clocks"]`.
- `unix("/dev/stdio")` is the input and output of this program itself, for protocols such as MCP and ACP: `connect()` gives a connection, and what `log` and `print` say goes to the error output meanwhile. `end_worker()` ends the program in good order.
- `port("8080")` is for this machine only, and `port("0.0.0.0:8080")` for others too. `Door.listen()` and `accept()` let others connect. While one call waits for a connection, the others go on.
- A test gets an empty folder in place of each one, an empty environment, and connects only to what it opened itself. So it harms nothing, whoever wrote it.
- On Linux the system itself holds the process to this list, from the moment the worker is added and before its own code runs: no other file, no other port, no other program, and nothing takes it back. A later change of a setting does not move a place, so restart the worker for that. `III_HOLD=required` ends a worker that the system can not hold (it takes Linux 6.7), and `III_HOLD=off` is for a debugger.
- `write` puts the whole file in place at once and on the disk: nobody reads half of it, and other calls go on meanwhile. `create` fails when there is one.
- `f.sync()` waits for the disk. `using l = f.lock() then l.release()` keeps other programs out, and is None when they do not let go. `f.names()` is how many paths lead to the same file.
- `b.gzip()`, `b.gunzip(most)`, `b.deflate()` and `b.inflate(most)` pack and unpack. `b.seal(key, nonce, with)` and `unseal` are ChaCha20-Poly1305 and, with a nonce of 24 bytes, XChaCha20-Poly1305. `seal_gcm` and `unseal_gcm` are AES-GCM with a key of 16, 24 or 32 bytes, and `b.decrypt_rsa(pem)` opens RSA-OAEP with SHA-256. `sha256_steps()` takes what comes in pieces, and `b.sign_rsa(pem)` signs as RS256.
- What goes wrong is a `FileError` (`NoFile`, `Denied`, `InTheWay`, `FileFailed`) or a `NetError` (`Unreachable`, `Disconnected`, `NoAnswer`), to `catch` or to pass on with `throws`.
- `j.pretty()` is a `Json` on several lines, for a person.
- `j.text_at("a.b")`, `.int_at`, `.bool_at` and `.items_at` look for a value at a place in any `Json`. `j.and("a", 1)` is `j` with that field, `j.also("a", x)` only when the Option `x` has a value, and `j.without("a")` without it. `b.lossy()` is the text of bytes, with a mark for what is none.
- `j.canonical()` is its text with the names in order at every depth, for a digest of it: `j.canonical().sha256().hex()`.
- `text.yaml()` is a `Json?`, `text.yamls()` has each document, `text.yaml_fault()` is the line where it stops being YAML, and `j.yaml_text()` writes it.
- `text.xml()` is an `Xml?`: `x.name`, `x.attr("id")`, `x.element("title")`, `x.elements("item")`, `x.text()`, and `x.children` with `Element(..)` and `Words(..)`. A DTD is refused.
- `text.pattern()?.places(line)` is where a pattern is that only the running program knows, each with `start`, `end`, `text`, `groups` and `names`. `p.replace(line, m => "..")` puts something else there.
- `env("NAME")` is a variable of the environment, or None. The name is written there, so that the interface can list it.
- `args()` is what came after the name of the program. `--url` is for iii itself, and says where the engine is.
- `embed("page.html")` is the text of a file of the worker's folder, which goes into the program when it is built.
- A file another worker should have is an argument or a stream, not a path: that worker can be on another machine.
