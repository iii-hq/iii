// Package fx has the effect types. In this demo each worker has a copy; the
// iii SDK would export them.
//
// fx.Do[E](value) returns the value as it is. The type E says what the
// operation does. The compiler checks E.
package fx

// Address is where the address of a host comes from: Fixed, Env or Config.
type Address interface{ address() }

// Fixed is a host and a port that do not change.
type Fixed struct {
	Host string
	Port int
}

// Env is the env of the worker that has the address. The type has the key, not the value.
type Env struct{ Key string }

// Config is the key of the configuration of the worker that has the address, as "supplier.url".
type Config struct{ Key string }

func (Fixed) address()  {}
func (Env) address()    {}
func (Config) address() {}

// Host is a host that the worker connects to.
type Host interface{ Address() Address }

// Resource is what a function reads, writes or deletes.
type Resource interface{ Place() Place }

// Function is a function of a worker. Codegen can make these from the catalog.
type Function interface{ ID() string }

// Place is where a resource is.
type Place interface{ place() }

// Table is a table of a store. Store is the host of the database.
type Table struct {
	Store Host
	Name  string
}

type Folder struct{ Path string }

type File struct{ Path string }

// Memory is data that the worker keeps in its own memory.
type Memory struct{ Name string }

func (Table) place()  {}
func (Folder) place() {}
func (File) place()   {}
func (Memory) place() {}

// Effect is one of the types below.
type Effect interface{ effect() }

type Read[R Resource] struct{}
type Write[R Resource] struct{}
type Delete[R Resource] struct{}
type Get[H Host] struct{}
type Post[H Host] struct{}

// Connect is a connection with no HTTP: a database driver, SMTP, SFTP.
type Connect[H Host] struct{}
type Call[F Function] struct{}

func (Read[R]) effect()    {}
func (Write[R]) effect()   {}
func (Delete[R]) effect()  {}
func (Get[H]) effect()     {}
func (Post[H]) effect()    {}
func (Connect[H]) effect() {}
func (Call[F]) effect()    {}

// A law says what a function leaves when it is called again, or in another
// order. No test proves a law: it is the word of the author. It goes on the
// statement that registers the function.

// Idempotent: two calls with one payload leave what one call leaves.
type Idempotent struct{}

// Commutative: two calls leave the same in any order.
type Commutative struct{}

// Deterministic: one payload gives one result.
type Deterministic struct{}

func (Idempotent) effect()    {}
func (Commutative) effect()   {}
func (Deterministic) effect() {}

// Do returns the value as it is. The type E says what the operation does.
func Do[E Effect, T any](value T) T { return value }

// Do2 is Do for an operation that returns two values, as (result, error).
func Do2[E Effect, A, B any](a A, b B) (A, B) { return a, b }
