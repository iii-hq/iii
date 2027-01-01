// Package fx has the effect types: what a function does outside its own
// process.
//
// An author puts a type on each operation that touches the outside world, on
// the line of that operation. The laws and the errors of a function go on the
// statement that registers it:
//
//	type Store struct{}
//
//	func (Store) Place() fx.Place {
//		return fx.Folder{Path: fx.Config{Key: "adapter.config.file_path", Default: "data/state"}}
//	}
//
//	n := fx.Do[fx.Write[Store]](file.Write(data))
//
//	fx.Do[fx.Throws[SoldOut]](client.RegisterFunction("stock::reserve", reserve))
//
// fx.Do[E](value) returns the value as it is. The compiler checks E, and
// fx::check reads the line.
package fx

// Address is where the address of a host comes from: [Fixed], [Env] or
// [Config]. The value is always the whole address.
type Address interface{ address() }

// Location is where the path of a folder or a file comes from: [FixedPath],
// [Env] or [Config]. The value is always the whole path.
type Location interface{ location() }

// Fixed is a host and a port that do not change.
type Fixed struct {
	Host string
	Port int
}

// FixedPath is a path that does not change.
type FixedPath struct{ Path string }

// Env is an environment variable of the worker. The type has the key, never
// the value.
type Env struct {
	Key string
	// Default is the value that the worker uses when the variable does not
	// exist. Empty means no default.
	Default string
}

// Config is a key of the configuration of the worker, as
// "adapter.config.redis_url".
type Config struct {
	Key string
	// Default is the value that the worker uses when the key does not exist.
	// Empty means no default.
	Default string
}

func (Fixed) address()  {}
func (Env) address()    {}
func (Config) address() {}

func (FixedPath) location() {}
func (Env) location()       {}
func (Config) location()    {}

// Host is a host that the worker connects to.
type Host interface{ Address() Address }

// Resource is what a function reads, writes or deletes.
type Resource interface{ Place() Place }

// Function is a function of a worker, for a call that the check cannot read.
type Function interface{ ID() string }

// Place is where a resource is: [Table], [Folder], [File] or [Memory].
type Place interface{ place() }

// Table is a table of a store. Store is the host of the database.
type Table struct {
	Store Host
	Name  string
}

// Folder is a folder. The function reads or writes the files in it.
type Folder struct{ Path Location }

// File is one file.
type File struct{ Path Location }

// Memory is data that the worker keeps in its own memory.
type Memory struct{ Name string }

func (Table) place()  {}
func (Folder) place() {}
func (File) place()   {}
func (Memory) place() {}

// Effect is an effect, a law or an error: one of the types of this package, and no
// other.
type Effect interface{ effect() }

// Read reads the resource R.
type Read[R Resource] struct{}

// Write writes the resource R.
type Write[R Resource] struct{}

// Delete deletes the resource R.
type Delete[R Resource] struct{}

// Get is an HTTP GET to the host H.
type Get[H Host] struct{}

// Post is an HTTP POST to the host H.
type Post[H Host] struct{}

// Connect is a connection with no HTTP to the host H: a database driver,
// SMTP, SFTP.
type Connect[H Host] struct{}

// Call is a call to the function F, only when the check cannot read its id.
type Call[F Function] struct{}

func (Read[R]) effect()    {}
func (Write[R]) effect()   {}
func (Delete[R]) effect()  {}
func (Get[H]) effect()     {}
func (Post[H]) effect()    {}
func (Connect[H]) effect() {}
func (Call[F]) effect()    {}

// A law says what a function leaves when it is called again, or in another
// order. fx::check tests it with the cases of the function: it repeats the
// calls and compares.

// Idempotent: two calls with one payload leave what one call leaves.
type Idempotent struct{}

// Commutative: two calls leave the same in any order.
type Commutative struct{}

// Deterministic: one payload gives one result.
type Deterministic struct{}

// ErrorCode is an error of a function, by the code that its callers get.
type ErrorCode interface{ Code() string }

// Throws says that the function ends with the error E. Put one around the other
// for more errors. They are in the interface that the callers read, and a case
// of fx::check that ends with another one is an error.
type Throws[E ErrorCode] struct{}

func (Throws[E]) effect()     {}
func (Idempotent) effect()    {}
func (Commutative) effect()   {}
func (Deterministic) effect() {}

// Do says that the operation that gives value has the effect E, or that the
// registration has the law or the error E. It returns value as it is.
func Do[E Effect, T any](value T) T { return value }

// Do2 is [Do] for an operation that returns two values, as (result, error).
func Do2[E Effect, A, B any](a A, b B) (A, B) { return a, b }
