package iii

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"math"
	"math/rand"
	"net/http"
	"os"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/coder/websocket"
	"github.com/google/uuid"
)

// Client is a connection to the iii engine. A process becomes a worker by creating a
// Client, registering functions, and calling Connect; the engine then invokes those
// functions over the same socket and the Client replies.
//
// Concurrency model (ported from the Rust SDK's single-thread + channel design): all
// data writes are funneled through one writer goroutine fed by the outbound channel. A separate keepalive goroutine sends WebSocket
// control pings, which coder/websocket permits concurrently with writes and its Reader.
// One read-loop goroutine reads frames and dispatches them; user handlers run in their
// own goroutines so a slow or panicking handler never blocks the read loop. A supervisor
// goroutine owns the connect / reconnect-with-backoff lifecycle. Shared maps and the
// pending-invocation table are guarded by mu.
//
// A Client is safe for concurrent use. Register* may be called before or after Connect;
// registrations are kept in memory and (re)sent to the engine on every (re)connection.
type Client struct {
	url       string
	reconnect ReconnectConfig
	// keepalive timings are internal so all clients use protocol-compatible defaults.
	// Tests override them to exercise the lifecycle without waiting for wall-clock seconds.
	keepaliveInterval time.Duration
	keepaliveTimeout  time.Duration
	name              string
	description       string
	// headers are the caller's WithHeaders, sent on the WebSocket handshake of the
	// main connection and of channels. handshakeHeaders adds the III_TOKEN bearer.
	headers http.Header
	// namespace is the routing dimension this worker registers into. Empty means
	// the engine's default namespace. Resolved once at construction: an explicit
	// WithNamespace wins, else the III_NAMESPACE env var, else default.
	namespace string
	// namespaceSet records that WithNamespace was called, which "" alone cannot
	// say. Without it, a namespace named and left blank is indistinguishable
	// from one never given, and they ask for opposite things.
	namespaceSet bool

	// outbound carries connection-AGNOSTIC frames (registrations + offline-buffered
	// invokes) to the single writer goroutine. It is shared across the client's lifetime
	// and its contents are meant to (re)send on whichever connection is live.
	outbound chan outboundFrame

	// reply is the per-connection channel for connection-SCOPED frames (pong,
	// InvocationResult, observer acks, reports, calls through an observer): frames that
	// are only meaningful on the socket that prompted them, written in the order they
	// were sent. A fresh channel is created per connection and discarded on teardown,
	// so a reply can never leak onto the next connection (iii-hq/iii#1749).
	// Guarded by replyMu; nil when there is no live connection.
	replyMu sync.Mutex
	reply   chan []byte
	// replyEpoch is the connection reply belongs to; replyDone is closed when that
	// connection ends, so a send blocked on a full channel gives up.
	replyEpoch uint64
	replyDone  chan struct{}
	// replyQueued counts the bytes of report frames (invocationsobserved) in reply
	// that the writer has not written yet: they count against the reporter's bound.
	replyQueued *atomic.Int64
	// replySenders tracks report sends into reply, so a teardown can count the report
	// frames its writer never wrote.
	replySenders *sync.WaitGroup

	// observeOut carries observe / unobserve frames stamped with the connection they
	// are meant for; the writer drops (or, for an unobserve, re-routes) a frame of
	// another connection.
	observeOut   chan observeFrame
	observeSpace chan struct{} // wakes a pump waiting for room in observeOut

	mu    sync.Mutex
	state ConnectionState
	conn  *websocket.Conn
	// connCancel cancels the live connection's context (its reads, writes and pings);
	// a Shutdown out of time uses it to end the close handshake at once. Set and cleared
	// with conn.
	connCancel context.CancelFunc
	writerDone <-chan struct{}
	replayDone <-chan struct{}

	// workerID/reattachToken are the engine-assigned identity from the last
	// WorkerRegistered frame, presented back via a Reattach frame on reconnect so
	// the engine retires the previous connection before the registration replay.
	// The token authorizes the eviction (ids alone are publicly listable).
	// Guarded by mu.
	workerID      string
	reattachToken string

	// functions is the in-memory registry, replayed on every (re)connect. Keyed by id.
	functions map[string]registeredFunction
	// observeByID maps the id of each function in functions to its observe state:
	// stored and deleted under mu with functions, read without a lock (IsObserved and
	// the other by-id reads of a function's observers).
	observeByID sync.Map // string -> *functionObservers

	// Observer hooks, guarded by mu: the worker's, and each function's by id (they
	// stay across Unregister and a later registration of the id). hookGen counts the
	// settings of added hooks.
	workerHooks   observerHooks
	functionHooks map[string]*observerHooks
	hookGen       uint64
	// hookIDWarned: the hook ids already reported as not registered by this worker.
	hookIDWarned map[string]bool
	// hookQueues are the observer hooks waiting to run, by function id
	// (enqueueHook). Guarded by hookQueueMu.
	hookQueueMu sync.Mutex
	hookQueues  map[string]*hookQueue

	// pending maps an outstanding await-style invocation_id to the channel its result
	// will be delivered on. Guarded by mu.
	pending map[uuid.UUID]chan invocationOutcome

	// offline buffers invoke frames sent while disconnected, and calls to this worker's
	// own functions made before the connection's WorkerRegistered. On connect the
	// others go out; these wait for WorkerRegistered and follow the registrations.
	// Registration frames are NOT buffered here: they are replayed from the
	// registries above. Mirrors the Node SDK's messagesToSend.
	offline []offlineFrame
	// helloFrames are the ordinary registrations of connection helloEpoch's
	// WorkerRegistered and the calls held for them, guarded by mu. The writer
	// writes them before any other frame; helloPending says some are waiting.
	helloFrames  []observeFrame
	helloEpoch   uint64
	helloPending atomic.Bool
	helloReady   chan struct{} // wakes the writer for helloFrames

	// Policy call admission and pending function changes, guarded by mu. Enqueueing
	// frames also holds observeMu, which serializes lifecycle changes and replay.
	heldPolicyInvokes  []*orderedInvoke
	orderedInvokes     int
	callSeq            uint64                          // admission order of calls in the namespace
	functionOrder      map[string]int                  // current epoch; outstanding FIFO frames per ID
	publishedFunctions map[string]*functionPublication // current queued or sent attempt
	publicationByToken map[string]*functionPublication // negotiated attempts on this socket
	publicationByID    map[string]*functionPublication // effective IDs learned from receipts

	// Unpublished sockets stop immediately on shutdown; live sockets may still flush.
	setupCtx  context.Context
	stopSetup context.CancelFunc

	// lifecycle
	shutdown chan struct{}
	shutOnce sync.Once
	shutDone chan struct{} // closed when the first Close or Shutdown has finished
	// shutForce cuts a running Shutdown short (a Close called meanwhile). Guarded by mu.
	shutForce context.CancelFunc
	// removeMarker removes this client's `iii ps` marker, once. terminating is set
	// by the first Close or Shutdown. Both guarded by mu.
	removeMarker  func()
	terminating   bool
	connected     chan struct{} // closed once the first connection is established
	connOnce      sync.Once
	failed        chan struct{} // closed when the supervisor gives up (MaxRetries exceeded)
	failOnce      sync.Once
	superviseOnce sync.Once // ensures only one supervisor goroutine runs

	// fatal is closed when the engine terminally rejects this worker's
	// registration (e.g. a WORKER_NAMESPACE_CONFLICT). The supervisor observes it
	// and stops reconnecting; fatalErr (guarded by mu) holds the typed cause.
	fatal     chan struct{}
	fatalOnce sync.Once
	fatalErr  error

	// lifeCtx lasts until Close: observe hooks and locally dispatched handlers run on
	// it, as remote handlers run on their connection's context.
	lifeCtx    context.Context
	lifeCancel context.CancelFunc

	// observe state, guarded by mu. epoch counts connections: functionregistered
	// confirms a function on one, and acks / reports are only sent on it.
	epoch uint64
	// engineFeatures are the last WorkerRegistered's features, kept across a
	// disconnect until the next WorkerRegistered replaces them.
	engineFeatures map[string]bool
	// legacyOnWarned: the source.on deprecation (engines without observe.v2) was logged.
	legacyOnWarned bool
	// registeredOnConnection: WorkerRegistered arrived on the current connection.
	registeredOnConnection bool
	// observers this worker created, replayed (same id) on every connection: each
	// holds its id until it is disposed (decision 56).
	observers   map[string]*ObserverHandle
	observerSeq uint64
	// observeSent lists, per id, the handles whose observe went out on the current
	// connection, oldest first; a refused one leaves when its refusal arrives. The
	// engine's answers name an observer by id only; their order tells the observers
	// of a reused id apart (observe.go, onObserveResult).
	observeSent map[string][]sentObserve
	// pendingUnobserve holds unobserves of observers disposed while disconnected.
	pendingUnobserve []string
	// unsupportedWarned: the functions already reported as needing observe.v2.
	unsupportedWarned map[string]bool

	// observeMu orders observe and unobserve frames (Observe, Dispose, the replay);
	// observeQueue holds them for the pump goroutine (observePumping), in order.
	observeMu      sync.Mutex
	observeQueue   []observeFrame
	observePumping bool

	reporter *reporter
	// hookTimeout overrides observeHookTimeout (tests).
	hookTimeout time.Duration
	// beforeRegisterReturn runs in storeFunction once the registration is sent, before
	// the registering call returns (tests).
	beforeRegisterReturn func(id string)
	// hookIDDelay overrides hookIDCheckDelay (tests).
	hookIDDelay time.Duration

	// invocationTimeout is how long Call waits when CallRequest.Timeout is zero:
	// WithInvocationTimeout, else DefaultInvocationTimeout.
	invocationTimeout time.Duration
	// telemetry is WithTelemetry; blank fields take their defaults on every
	// engine::workers::register (worker_metadata.go).
	telemetry TelemetryOptions
	// started is set once the supervisor runs (Connect or RegisterWorker).
	started atomic.Bool
	// registeredSignal is closed, and replaced, each time WorkerRegistered arrives, to
	// wake WaitUntilRegistered. Guarded by mu.
	registeredSignal chan struct{}
	// Connection-state listeners and the state changes queued for them, delivered in
	// order by one goroutine at a time (lifecycle.go). Guarded by mu.
	connStateListeners  []*connStateListener
	connStateEvents     []connStateEvent
	connStateDelivering bool
	// otel is the client's OpenTelemetry pipeline (otel_client.go).
	otel otelState

	// iface is the interface.json of the worker (iii fx), read once in New.
	iface *fxInterface
	// fx is the resolved worker registration configuration, immutable after New.
	fx          *workerFx
	fxOptionErr error // invalid input supplied to WithFx
}

// Handler is a registered function's implementation. data is the raw JSON the engine
// sent. The returned value is marshaled into the InvocationResult.result. Returning an
// error produces an InvocationResult.error; if the error is an *InvocationError its code
// and stacktrace are preserved, otherwise it is reported with code "invocation_failed"
// (matching the Rust and Node SDKs).
//
// Per-invocation metadata, when the call carries any, rides on ctx rather than the
// signature (so adding it is non-breaking): read it with [MetadataFromContext].
type Handler func(ctx context.Context, data json.RawMessage) (any, error)

// RegisterFunctionOptions configures a function registration, and a function defined
// with [Fn]. The zero value preserves the default registration shape. [FunctionOptions]
// is the same type.
//
// ArgsFormat, Private and Observable false need an engine with observe.v2, as a match or
// deliver hook does: against an older one the function stays unregistered, and the SDK
// logs UNSUPPORTED once. What the worker does when the function is observed is set with
// hooks ([FunctionRef.OnObserverAdded] and its siblings).
type RegisterFunctionOptions struct {
	// FunctionID sets the id of a function defined with [Fn], in place of the id that Fn
	// infers. A registration call takes its id as an argument: there FunctionID must be
	// empty or that id.
	FunctionID string
	// Metadata is arbitrary JSON attached to the function registration. It is stored
	// with the function and is distinct from the per-invocation metadata passed to
	// handlers.
	Metadata json.RawMessage
	// LocalDispatch false keeps every Call of this function on the engine path; nil or
	// true lets Call run it in-process once the engine confirms it (see [Client.Call]:
	// observers see snapshots of the payload and metadata taken at call start, and a
	// handler may outlive a caller whose deadline passed). Function policy (a bound or
	// a marked request schema) always requires routing through the engine.
	LocalDispatch *bool
	// Description is a human/LLM-readable summary of the function, sent as
	// "description" and surfaced by engine::functions::list and
	// engine::functions::info. Empty omits it.
	Description string
	// RequestFormat is the JSON Schema of the function's request, sent as
	// "request_format". It must be valid JSON. With [RegisterFunctionTyped] and [Fn] it
	// replaces the schema inferred from Req. nil takes the schema inferred from Req, else
	// the "request" of the function's entry in interface.json, else omits it.
	RequestFormat json.RawMessage
	// ResponseFormat is the JSON Schema of the function's response, sent as
	// "response_format": the handler's return value, which is what observers observe.
	// It must be valid JSON. With [RegisterFunctionTyped] and [Fn] it replaces the
	// schema inferred from Resp. nil takes the schema inferred from Resp, else the
	// "response" of the function's entry in interface.json, else omits it.
	ResponseFormat json.RawMessage
	// ArgsFormat is the JSON Schema of the observers' args, sent as "args_format": the
	// engine validates every observer's args against it (INVALID_ARGS), and refuses a
	// schema that is not valid (INVALID_ARGS_FORMAT). It must be valid JSON; nil means
	// the function takes no args.
	ArgsFormat json.RawMessage
	// Private lets only this worker call the function (the engine answers anyone else
	// with FORBIDDEN); other workers may observe it, and it cannot be an observer's
	// target. A call this worker makes to it passes the input and the result by
	// reference: the handler and the hooks treat both as read-only.
	Private bool
	// Observable false refuses every observer of the function (NOT_OBSERVABLE), for a
	// function whose payloads carry credentials. nil means true.
	Observable *bool
	// TracePayloads false records no call's input or output on the function's own
	// "execute" span (the iii.invocation.input and iii.invocation.output events), for a
	// function whose payloads are a person's own data. nil means true, unless the
	// process sets III_DISABLE_TRACE_PAYLOADS, which turns them off for every function;
	// true does not override it.
	//
	// Only this function's span: an observer that captures the call, and a caller that
	// passes the result on, record what they receive under their own settings. The span
	// itself, its status and a failed call's exception event are still recorded, and an
	// error's message can quote the input ([RegisterFunctionTyped]'s decoding error
	// does). A function registered with [Client.RegisterHTTPFunction] runs no handler
	// here, so it has no effect on one. It stays on the worker: the engine never sees
	// it. Set at most one of TracePayloads and TracePayloadsWhen; registration refuses
	// both.
	TracePayloads *bool
	// TracePayloadsWhen records a call's input and output on the function's own
	// "execute" span only when it returns true for the call's input: a function that
	// serves many callers can keep some calls out of the traces, by what the input
	// names. It gets the raw input the handler gets, which it must not modify, and runs
	// before the handler, only while payloads are recorded at all (a sampled span,
	// without III_DISABLE_TRACE_PAYLOADS); the output follows the same decision. A panic
	// in it records nothing, and the call proceeds. What is still recorded is as for
	// TracePayloads. Admit what is known to be safe rather than exclude what is not, so
	// an input that names nothing records nothing. It runs on the dispatch path of every
	// recorded call, concurrently for concurrent calls: keep it cheap, with no I/O. It
	// gets no context, so it must only look at its input and must not call a function.
	// Set at most one of TracePayloads and TracePayloadsWhen.
	TracePayloadsWhen func(input json.RawMessage) bool
}

// tracePayloadsRule is the rule of cfg's TracePayloads or TracePayloadsWhen: which
// calls' payloads the function records on its span; nil records all of them.
func tracePayloadsRule(name, id string, cfg RegisterFunctionOptions) (func(json.RawMessage) bool, error) {
	switch {
	case cfg.TracePayloads != nil && cfg.TracePayloadsWhen != nil:
		return nil, fmt.Errorf("iii: %s(%q): set at most one of TracePayloads and TracePayloadsWhen", name, id)
	case cfg.TracePayloadsWhen != nil:
		return cfg.TracePayloadsWhen, nil
	case cfg.TracePayloads != nil && !*cfg.TracePayloads:
		return func(json.RawMessage) bool { return false }, nil
	}
	return nil, nil
}

func resolveRegisterFunctionOptions(name, id string, opts []RegisterFunctionOptions) (RegisterFunctionOptions, error) {
	if len(opts) == 0 {
		return RegisterFunctionOptions{}, nil
	}
	if len(opts) > 1 {
		return RegisterFunctionOptions{}, fmt.Errorf("iii: %s(%q): expected at most one RegisterFunctionOptions, got %d", name, id, len(opts))
	}
	if opts[0].FunctionID != "" && opts[0].FunctionID != id {
		return RegisterFunctionOptions{}, fmt.Errorf("iii: %s(%q): FunctionID %q is not the id", name, id, opts[0].FunctionID)
	}
	return opts[0], nil
}

type registeredFunction struct {
	message *RegisterFunctionMessage
	handler Handler
	observe *functionObservers
	policy  bool // bound or marked request schema; requires socket negotiation
	// tracePayloads decides from a call's input whether its payloads are recorded on
	// the call's span (RegisterFunctionOptions.TracePayloads); nil: all of them.
	tracePayloads func(json.RawMessage) bool
}

// invocationOutcome is delivered to a waiting Call when its InvocationResult arrives
// (or the call is cancelled on shutdown).
type invocationOutcome struct {
	result json.RawMessage
	err    error
}

// Option configures a Client. Pass options to New.
type Option func(*Client)

// WithReconnectConfig overrides the default reconnect schedule.
func WithReconnectConfig(c ReconnectConfig) Option {
	return func(cl *Client) { cl.reconnect = c }
}

// WithInvocationTimeout sets how long [Client.Call] waits for a result when
// [CallRequest].Timeout is zero, in place of [DefaultInvocationTimeout]. It is the
// invocationTimeoutMs option of the Node SDK's registerWorker. A d of zero or less
// keeps the default.
func WithInvocationTimeout(d time.Duration) Option {
	return func(c *Client) {
		if d > 0 {
			c.invocationTimeout = d
		}
	}
}

// WithDescription sets a one-line, human/LLM-readable summary of what this
// worker does. Surfaces in engine::workers::list / engine::workers::info.
func WithDescription(description string) Option {
	return func(c *Client) { c.description = description }
}

// WithHeaders sets HTTP headers sent on the WebSocket handshake of the main connection
// and of the stream sockets of this client (see [InputStream] and [OutputStream]). The III_TOKEN environment
// variable, when set and not blank, adds "Authorization: Bearer <token>" unless h
// already carries an Authorization header.
func WithHeaders(h http.Header) Option {
	return func(c *Client) { c.headers = h }
}

// handshakeHeaders returns explicit plus "Authorization: Bearer $III_TOKEN" when the
// variable is set and not blank. An Authorization header already in explicit wins
// (names match case-insensitively). explicit is never modified.
func handshakeHeaders(explicit http.Header) http.Header {
	token := strings.TrimSpace(os.Getenv("III_TOKEN"))
	if token == "" {
		return explicit
	}
	for name := range explicit {
		if strings.EqualFold(name, "Authorization") {
			return explicit
		}
	}
	h := explicit.Clone()
	if h == nil {
		h = http.Header{}
	}
	h.Set("Authorization", "Bearer "+token)
	return h
}

// WithName sets the worker name reported to the engine. A non-empty
// III_WORKER_NAME takes precedence. The default is "hostname:pid".
func WithName(name string) Option {
	return func(cl *Client) { cl.name = name }
}

// WithNamespace sets the namespace this worker registers into. Takes precedence
// over the III_NAMESPACE environment variable.
//
// A namespace named and left blank is refused, not read as "no namespace": the
// client is put in a terminal failed state, so [Client.Connect] returns the
// reason and [Client.FatalError] reports it. Absent and blank ask for opposite
// things: absent asks for the engine's `default`, blank names a namespace and
// gives nothing to name it with. Read as absent, the worker registers in
// `default`, and since a worker's calls and observers follow its namespace, the
// whole project quietly serves from a place its declaration never named.
//
// To register in the engine's default namespace, do not call this.
func WithNamespace(namespace string) Option {
	return func(cl *Client) {
		cl.namespace = namespace
		cl.namespaceSet = true
	}
}

// New creates a [Client] for the engine at url (e.g. [DefaultEngineURL]). An empty url
// means [EngineURLFromEnv]: III_URL when set, else DefaultEngineURL. It does not
// connect; call [Client.Connect] to start the connection lifecycle, or use
// [RegisterWorker] to create and connect in one step.
//
// New reads III_FX once. A nonempty value must be a JSON object with a grade
// "ceiling", dispatch "tiers", or both. [WithFx] can also supply tiers. The
// client fails at once and never dials if either source is invalid:
// [Client.Connect] returns the reason and [Client.FatalError] reports it.
func New(url string, opts ...Option) *Client {
	if url == "" {
		url = EngineURLFromEnv()
	}
	c := &Client{
		url:                url,
		reconnect:          DefaultReconnectConfig(),
		keepaliveInterval:  20 * time.Second,
		keepaliveTimeout:   60 * time.Second,
		name:               defaultWorkerName(),
		outbound:           make(chan outboundFrame, 64),
		observeOut:         make(chan observeFrame, 64),
		observeSpace:       make(chan struct{}, 1),
		helloReady:         make(chan struct{}, 1),
		state:              StateDisconnected,
		functions:          map[string]registeredFunction{},
		functionOrder:      map[string]int{},
		publishedFunctions: map[string]*functionPublication{},
		publicationByToken: map[string]*functionPublication{},
		publicationByID:    map[string]*functionPublication{},
		functionHooks:      map[string]*observerHooks{},
		hookIDWarned:       map[string]bool{},
		hookQueues:         map[string]*hookQueue{},
		pending:            map[uuid.UUID]chan invocationOutcome{},
		shutdown:           make(chan struct{}),
		connected:          make(chan struct{}),
		failed:             make(chan struct{}),
		fatal:              make(chan struct{}),

		engineFeatures:    map[string]bool{},
		observers:         map[string]*ObserverHandle{},
		unsupportedWarned: map[string]bool{},

		invocationTimeout: DefaultInvocationTimeout,
		shutDone:          make(chan struct{}),
		registeredSignal:  make(chan struct{}),
	}
	c.setupCtx, c.stopSetup = context.WithCancel(context.Background())
	c.lifeCtx, c.lifeCancel = context.WithCancel(context.Background())
	c.reporter = newReporter(c, defaultReporterLimits)
	for _, opt := range opts {
		opt(c)
	}
	// The supervisor owns the managed identity. Apply it after options so a
	// name embedded in worker code cannot hide the process from the supervisor.
	if managedName := os.Getenv("III_WORKER_NAME"); managedName != "" {
		c.name = managedName
	}
	// Validate both sources before resolving precedence or starting the lifecycle.
	fx, err := parseFxEnv(os.Getenv(fxEnv))
	if err == nil {
		err = c.fxOptionErr
	}
	if err != nil {
		err = fmt.Errorf("iii: %w", err)
		log.Print(err)
		c.failFatally(err)
	} else if fx != nil {
		if c.fx != nil {
			if len(fx.Tiers) != 0 {
				log.Print(`iii: III_FX "tiers" take precedence over WithFx tiers`)
			} else {
				fx.Tiers = c.fx.Tiers
			}
		}
		c.fx = fx
	}
	iface, warning := interfaceFromEnv()
	c.iface = iface
	if warning != "" {
		log.Print("iii: " + warning)
	}
	if c.namespaceSet {
		// Refused rather than read as absent, and refused here so nothing is
		// dialled: the mistake is in the program text, and every call and
		// observer this worker makes would inherit it.
		if strings.TrimSpace(c.namespace) == "" {
			c.failFatally(fmt.Errorf(
				"iii: namespace is empty: WithNamespace was called with %q. "+
					"Give it a name, or do not call it to register in the engine's default namespace",
				c.namespace,
			))
		}
	} else {
		// III_NAMESPACE is left alone when blank. `FOO=` is how a shell says
		// "not set" (`III_NAMESPACE=${NS}` with NS unset produces exactly
		// that), so reading it as absent is what the caller meant. Only the
		// option is a mistake: nobody writes a namespace parameter and passes
		// nothing on purpose. Mirrors the other SDKs.
		if managed := os.Getenv("III_NAMESPACE"); strings.TrimSpace(managed) != "" {
			c.namespace = managed
		}
	}
	// A stream received outside any call binds to the only client alive (streams.go).
	// The client joins the process and takes the functions defined with Fn in one
	// step, so a definition made meanwhile registers on it once (fn.go).
	joinProcess(c)
	return c
}

// RegisterWorker creates a [Client] for the engine at url and starts the connection
// lifecycle in the background, returning immediately. An empty url means
// [EngineURLFromEnv], as with [New]. It is the idiomatic entry point,
// matching registerWorker in the Node SDK and register_worker in the Rust SDK. Register
// functions and observers on the returned client; they are (re)sent on each connection.
// Call [Client.Close] to stop.
//
// To wait for the first connection (or fail fast on a bad URL), call [Client.Connect]
// instead of (or after) RegisterWorker; it blocks until connected, ctx is done, or the
// reconnect budget is exhausted. Use [New] if you want to build a client without starting
// the connection.
func RegisterWorker(url string, opts ...Option) *Client {
	c := New(url, opts...)
	c.startSupervisor()
	return c
}

func defaultWorkerName() string {
	host, err := os.Hostname()
	if err != nil || host == "" {
		host = "unknown"
	}
	return fmt.Sprintf("%s:%d", host, os.Getpid())
}

// Address returns the engine WebSocket base URL this client dials (e.g.
// "ws://127.0.0.1:49134"): the url given to [New] or [RegisterWorker], else
// [EngineURLFromEnv]. Channel readers/writers build their own URLs from it.
func (c *Client) Address() string { return c.url }

// ConnectionState returns the current state of the connection to the engine. It
// mirrors getConnectionState in the Node SDK; [Client.AddConnectionStateListener] reports
// every change.
func (c *Client) ConnectionState() ConnectionState {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.state
}

// State returns the current connection state.
//
// Deprecated: use [Client.ConnectionState].
func (c *Client) State() ConnectionState { return c.ConnectionState() }

// WorkerID returns the worker id the engine assigned with its last WorkerRegistered, or
// "" before the first one. The id is kept across a disconnect (the next connection
// presents it to reattach) until the engine assigns the next one. It mirrors worker_id
// in the Python SDK.
func (c *Client) WorkerID() string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.workerID
}

func (c *Client) setState(s ConnectionState) {
	c.mu.Lock()
	c.setStateLocked(s)
	c.mu.Unlock()
}

// RegisterFunction registers a function this worker can handle and returns its handle;
// [FunctionRef.Unregister] removes it. It may be called before or after Connect; the
// registration is sent on the next (re)connect. As in the Node, Python and Rust SDKs, an
// empty id is refused ("id is required") and so is an id this client already registered
// ("function id already registered"): to replace a function, unregister it first. Pass a
// single [RegisterFunctionOptions] value for a description, request and response
// formats, metadata, args_format, private, observable, the local dispatch setting or
// which calls' payloads the function's span records (TracePayloads).
//
// The handler's return value is what observers observe. Every call of the function,
// local or routed, runs the handler and is then delivered to the observers that want it
// ([Client.OnObservationMatchFor]; by default all of them): by the function's deliver hook
// ([Client.OnObservationDeliverFor]), or by iii, to those whose capture and filters match. Set
// hooks by id before registering: the SDK acks no observer before RegisterFunction
// returns, but a hook set on the returned handle can miss observers already accepted,
// and is caught up for them.
//
// Handlers read the optional per-invocation metadata sidecar from their ctx with
// [MetadataFromContext].
func (c *Client) RegisterFunction(id string, handler Handler, opts ...RegisterFunctionOptions) (*FunctionRef, error) {
	if handler == nil {
		return nil, fmt.Errorf("iii: RegisterFunction(%q): handler is nil", id)
	}
	return c.registerFunction("RegisterFunction", id, handler, opts)
}

func (c *Client) registerFunction(name, id string, handler Handler, opts []RegisterFunctionOptions) (*FunctionRef, error) {
	cfg, err := resolveRegisterFunctionOptions(name, id, opts)
	if err != nil {
		return nil, err
	}
	msg, err := registerFunctionMessage(name, id, cfg)
	if err != nil {
		return nil, err
	}
	return c.storeFunction(name, id, msg, handler, cfg)
}

// registerFunctionMessage builds the registerfunction frame for id from cfg: the
// description, the request, response and args formats (each checked for valid JSON and
// copied), the metadata, and private and observable, as the Node SDK spreads its
// RegisterFunctionOptions into the message. The hooks stay in the SDK.
func registerFunctionMessage(name, id string, cfg RegisterFunctionOptions) (*RegisterFunctionMessage, error) {
	for _, format := range []struct {
		field string
		data  json.RawMessage
	}{
		{"RequestFormat", cfg.RequestFormat},
		{"ResponseFormat", cfg.ResponseFormat},
		{"ArgsFormat", cfg.ArgsFormat},
		{"Metadata", cfg.Metadata},
	} {
		if len(format.data) > 0 && !json.Valid(format.data) {
			return nil, fmt.Errorf("iii: %s(%q): %s must contain valid JSON", name, id, format.field)
		}
	}
	msg := &RegisterFunctionMessage{
		ID:             id,
		RequestFormat:  bytes.Clone(cfg.RequestFormat),
		ResponseFormat: bytes.Clone(cfg.ResponseFormat),
		ArgsFormat:     bytes.Clone(cfg.ArgsFormat),
		Metadata:       bytes.Clone(cfg.Metadata),
		Private:        cfg.Private,
	}
	if cfg.Description != "" {
		description := cfg.Description
		msg.Description = &description
	}
	if cfg.Observable != nil && !*cfg.Observable {
		observable := false
		msg.Observable = &observable
	}
	return msg, nil
}

// storeFunction validates the id, records the function with its observe state and
// sends the registration. name is the public method, for errors. Like the Node, Python
// and Rust SDKs it refuses an empty id and an id already registered on this client (the
// check and the insert happen under one lock).
func (c *Client) storeFunction(name, id string, msg *RegisterFunctionMessage, handler Handler, cfg RegisterFunctionOptions) (*FunctionRef, error) {
	if strings.TrimSpace(id) == "" {
		return nil, fmt.Errorf("iii: %s: id is required", name)
	}
	tracePayloads, err := tracePayloadsRule(name, id, cfg)
	if err != nil {
		return nil, err
	}
	// iii fx: the function's entry of interface.json, the only source of
	// Effects, and the last source of the schemas. A reconnect sends this same
	// message again.
	effects, warning := c.iface.effects(id)
	if warning != "" {
		log.Print("iii: " + warning)
	}
	msg.Effects = effects
	request, response := c.iface.schemas(id)
	if len(msg.RequestFormat) == 0 {
		msg.RequestFormat = request
	}
	if len(msg.ResponseFormat) == 0 {
		msg.ResponseFormat = response
	}
	frame, err := prepareJSON(msg)
	if err != nil {
		return nil, err
	}
	// After the hello of an engine with fx.publication.v1 this frame goes out only
	// with a publication_id: it must fit with one.
	if _, err := publicationFrame(frame, uuid.Nil.String()); err != nil {
		return nil, err
	}
	policy := len(msg.Bound) != 0 || hasFunctionRefSchema(msg.RequestFormat)
	// Policy-bearing functions must reach the engine to check their input contract.
	// A function without a local handler (RegisterHTTPFunction) never runs in-process.
	if policy && msg.Invocation != nil {
		return nil, errors.New("iii: function policy requires a worker handler")
	}
	localDispatch := !policy && handler != nil && (cfg.LocalDispatch == nil || *cfg.LocalDispatch)
	observe := newFunctionObservers(c, id, localDispatch, msg.Private)
	// No observer of the function is acked before this call returns: its hook queue
	// waits for the return from before the function is visible, so also when a
	// reconnect's replay sends the registration first.
	registered := make(chan struct{})
	defer close(registered)
	observe.enqueue(func() { <-registered })
	// Insertion and ordered publication must be atomic with call admission and replay.
	c.observeMu.Lock()
	c.mu.Lock()
	if _, exists := c.functions[id]; exists {
		c.mu.Unlock()
		c.observeMu.Unlock()
		return nil, fmt.Errorf("iii: %s(%q): function id already registered", name, id)
	}
	fn := registeredFunction{message: msg, handler: handler, observe: observe, policy: policy, tracePayloads: tracePayloads}
	c.functions[id] = fn
	if policy {
		c.promoteOfflineLocked(fn)
	}
	c.observeByID.Store(id, observe)
	if h := c.functionHooks[id]; h != nil {
		// before the registration is sent: no call reaches the function without them
		observe.installHooks(h)
	}
	sendOrdinary, feature, warn := c.publishFunctionLocked(fn, frame)
	c.mu.Unlock()
	c.observeMu.Unlock()
	if warn {
		logUnsupported(id, feature)
	}
	if sendOrdinary.data != nil {
		c.sendOrdinaryRegistration(sendOrdinary)
	}
	if hook := c.beforeRegisterReturn; hook != nil {
		hook(id)
	}
	return &FunctionRef{ID: id, client: c, observe: observe}, nil
}

// needsV2Locked: the function declares args_format, private or observable false, or
// has a match or deliver hook (decision 18), so it is registered only with an engine
// that advertised observe.v2. The caller holds mu.
func (c *Client) needsV2Locked(fn registeredFunction) bool {
	msg := fn.message
	if len(msg.ArgsFormat) > 0 || msg.Private || (msg.Observable != nil && !*msg.Observable) {
		return true
	}
	h := c.functionHooks[msg.ID]
	return h != nil && (h.match != nil || h.deliver != nil)
}

// missingFunctionFeatureLocked returns the missing feature that blocks registration.
// The caller holds mu and has observed WorkerRegistered on this connection.
func (c *Client) missingFunctionFeatureLocked(fn registeredFunction) string {
	if fn.policy && !c.engineFeatures[featureFXFunctionPolicy] {
		return featureFXFunctionPolicy
	}
	if fn.policy && !c.engineFeatures[featureFXPublication] {
		return featureFXPublication
	}
	if c.needsV2Locked(fn) && !c.engineFeatures[FeatureObserveV2] {
		return FeatureObserveV2
	}
	return ""
}

// publishFunctionLocked queues an ordered registration or asks the caller to send
// an ordinary registration after releasing observeMu and mu. Before this
// connection's WorkerRegistered nothing goes out: onWorkerRegistered sends it.
func (c *Client) publishFunctionLocked(fn registeredFunction, frame []byte) (ordinary outboundFrame, feature string, warn bool) {
	if c.terminating || c.state != StateConnected || !c.registeredOnConnection {
		return ordinary, "", false
	}
	if feature := c.missingFunctionFeatureLocked(fn); feature != "" {
		return ordinary, feature, c.markUnsupportedLocked(fn)
	}
	id := fn.message.ID
	if c.publishedFunctions[id] != nil {
		return ordinary, "", false
	}
	p, frame := c.recordPublicationLocked(fn, frame)
	if p == nil {
		return ordinary, "", false
	}
	if fn.policy || c.functionOrder[id] != 0 || c.needsV2Locked(fn) {
		c.queueFunctionFrameLocked(id, observeFrame{data: frame, publication: p})
		return ordinary, "", false
	}
	return outboundFrame{data: frame, epoch: c.epoch, publication: p}, "", false
}

// markUnsupportedLocked records that fn stays unregistered on the current connection,
// and reports whether UNSUPPORTED is still to be logged for it. The caller holds mu.
func (c *Client) markUnsupportedLocked(fn registeredFunction) bool {
	fn.observe.mu.Lock()
	fn.observe.unsupportedEpoch = int64(c.epoch)
	fn.observe.mu.Unlock()
	if c.unsupportedWarned[fn.message.ID] {
		return false
	}
	c.unsupportedWarned[fn.message.ID] = true
	return true
}

func logUnsupported(functionID, feature string) {
	if feature == featureFXPublication || feature == featureFXFunctionPolicy {
		log.Printf("iii: UNSUPPORTED: function %q has a bound or a marked request schema; it stays unregistered until the worker connects to an engine with %s", functionID, feature)
		return
	}
	log.Printf("iii: UNSUPPORTED: function %q declares args_format, private or observable: false, or sets OnObservationMatch or OnObservationDeliver, "+
		"which need an engine with observe.v2; it stays unregistered until the worker connects to one", functionID)
}

// reconsiderRegistration follows a match or deliver hook set or removed for functionID
// on a connection to an engine without observe.v2: setting one on a registered function
// unregisters it (UNSUPPORTED), and removing the one that kept a function unregistered
// registers it.
func (c *Client) reconsiderRegistration(functionID string) {
	c.observeMu.Lock()
	c.mu.Lock()
	fn, ok := c.functions[functionID]
	epoch := c.epoch
	if !ok || !c.registeredLocked(epoch) || c.engineFeatures[FeatureObserveV2] || (fn.policy && (!c.engineFeatures[featureFXFunctionPolicy] || !c.engineFeatures[featureFXPublication])) {
		c.mu.Unlock()
		c.observeMu.Unlock()
		return
	}
	needsV2 := c.needsV2Locked(fn)
	unsupportedHere := fn.observe.heldOn(epoch)
	warn := false
	var ordinary outboundFrame
	switch {
	case needsV2 && !unsupportedHere:
		warn = c.markUnsupportedLocked(fn)
		ordinary = c.withdrawFunctionLocked(fn)
	case !needsV2 && unsupportedHere:
		if frame, err := prepareJSON(fn.message); err == nil {
			fn.observe.mu.Lock()
			fn.observe.unsupportedEpoch = -1
			fn.observe.mu.Unlock()
			if send, _, _ := c.publishFunctionLocked(fn, frame); send.data != nil {
				ordinary = send
			}
		}
	}
	c.mu.Unlock()
	c.observeMu.Unlock()
	if needsV2 && !unsupportedHere {
		if warn {
			logUnsupported(functionID, FeatureObserveV2)
		}
		fn.observe.release()
		c.reporter.discardFunction(functionID)
	}
	if ordinary.data != nil {
		c.sendOrdinaryRegistration(ordinary)
	}
}

// refuseBlankCallNamespace refuses a namespace that was named and left blank on
// one call or one observer.
//
// Named and left empty asks for the opposite of what absent asks for, and the
// two are only ever confused by accident: Go dropped the empty string with
// `omitempty` and sent the call to the engine's default, while Node and Rust
// forwarded it verbatim and Python replaced it with the worker's. One mistake,
// four behaviours.
//
// Absent is not blank: it inherits this worker's namespace.
func refuseBlankCallNamespace(namespace, source string) error {
	if namespace != "" && strings.TrimSpace(namespace) == "" {
		return fmt.Errorf(
			"iii: namespace is empty: %s was set to %q. Give it a name, or leave it unset "+
				"to stay in this worker's namespace", source, namespace)
	}
	return nil
}

// invocationNamespace resolves one function invocation. An explicit namespace
// always wins. Otherwise engine-owned builtins (engine::*, and configuration::*
// from the engine-owned configuration worker) stay in the engine's default
// namespace, and every other call inherits the worker's.
func invocationNamespace(functionID, explicit, worker string) string {
	switch {
	case explicit != "":
		return explicit
	case strings.HasPrefix(functionID, "engine::") || strings.HasPrefix(functionID, "configuration::"):
		return "default"
	default:
		return worker
	}
}

// CallRequest is the input to [Client.Call]. The Action field selects the delivery
// semantics: nil/await (default) waits for the result; [VoidAction] is fire-and-forget;
// [EnqueueAction] routes through a named queue and awaits its receipt.
type CallRequest struct {
	// FunctionID is the function to invoke (e.g. an EngineFunctions constant). Empty
	// with Observer.
	FunctionID string
	// Observer calls through an observer of a function this worker hosts: the engine
	// runs the observer's target with Payload as given, after checking that this
	// worker hosts the observer's function (NOT_FUNCTION_OWNER) and that the observer
	// exists and is active (OBSERVER_NOT_FOUND, OBSERVER_NOT_ACTIVE), and applies its
	// policy (max_fires, expiry, max_in_flight: OVERFLOW), metadata sidecar and loop
	// guard. The call goes out on the current connection, after the acks already sent
	// on it; FunctionID, Namespace and an enqueue action do not apply. It takes no
	// Metadata: the target's metadata is the observer's registration metadata, and Call
	// refuses a request with Metadata before anything is sent. A call through
	// an observer belongs in the function's [DeliverHook], which applies the observer's
	// filters with [Observer.Matches]; to send one observer something outside delivery
	// (its initial state), call the function with metadata {"for_observer": <obs.ID>}
	// (see [Observer.Accepted]).
	Observer *Observer
	// Payload is the JSON input of the function (payload in the Node, Python and Rust
	// SDKs). Nil is sent as {}.
	Payload json.RawMessage
	// Data is the JSON input of the function, used only when Payload is nil.
	//
	// Deprecated: use Payload.
	Data json.RawMessage
	// Metadata is optional per-invocation metadata (any JSON value) sent alongside the
	// payload on the wire's metadata channel, not folded into it. nil and JSON null are
	// no metadata: omitted, and the handler's MetadataFromContext reports none.
	Metadata json.RawMessage
	// Action selects void/enqueue semantics; nil means the default await path.
	Action *CallAction
	// Timeout bounds an await/enqueue call. Zero means the client's invocation timeout:
	// [WithInvocationTimeout], else [DefaultInvocationTimeout].
	Timeout time.Duration
	// Namespace routes the invocation to a specific namespace. Empty means this
	// worker's namespace, except engine::* and configuration::* builtins, which
	// resolve in the engine's default namespace.
	Namespace string
	// Dispatch selects the path to a function this worker hosts: the zero value (or
	// [DispatchAuto]) runs it in-process once the engine confirmed it for local
	// dispatch; [DispatchRemote] always goes through the engine.
	Dispatch Dispatch
}

// TriggerRequest is [CallRequest] under its 0.25 name.
//
// Deprecated: use [CallRequest].
type TriggerRequest = CallRequest

// payload is the request's input: Payload, else the deprecated Data.
func (req CallRequest) payload() json.RawMessage {
	if req.Payload != nil {
		return req.Payload
	}
	return req.Data
}

// maxLocalDepth bounds nested local calls: deeper ones go through the engine, so
// recursive self-calls cannot pile up in-process (SDK-PARITY decision 20).
const maxLocalDepth = 64

// Call invokes a function. With the default (nil) or an enqueue action it waits for the
// matching invocation result and returns it, mapping a remote error to
// [InvocationError] and a missed deadline to [ErrTimeout]. With a [VoidAction] it is
// fire-and-forget and returns immediately with a nil result. With
// [CallRequest].Observer it calls through that observer.
//
// ctx bounds the wait independently of [CallRequest.Timeout]: if ctx is cancelled
// first, its error is returned and the pending entry is reclaimed. Inside a handler or
// a deliver hook, pass its ctx: the call then carries that invocation as its caller
// (and the observe depth), which observers' filters and the engine's loop guard read.
//
// A function this worker hosts runs in-process, without touching the wire, once the
// engine confirmed it for local dispatch, unless the action is enqueue or Dispatch is
// [DispatchRemote]. The handler gets its own copy of the payload and the caller its own
// encoding of the result, except for a [RegisterFunctionOptions].Private function,
// whose input and result pass by reference; errors and timeouts look as on the remote
// path. The call is delivered to the function's observers as a routed one is, from
// snapshots of the payload and metadata taken when it started. The handler runs on a
// goroutine of its own, so the caller always returns on its Timeout or ctx deadline,
// even when the handler blocks and ignores its ctx; the handler then runs to completion
// (as a remote one would on its worker), its result is discarded, and the call is
// still counted and delivered. A handler that can block for long should honor its ctx
// (cancelled on Close), or opt out with [RegisterFunctionOptions].LocalDispatch.
func (c *Client) Call(ctx context.Context, req CallRequest) (json.RawMessage, error) {
	deadline := time.Now().Add(c.callTimeout(req.Timeout))
	parent := invocationFrom(ctx)
	hasFX := parent != nil && parent.fx != nil
	if hasFX {
		c.mu.Lock()
		valid := parent.fx.owner == c && c.registeredLocked(parent.fx.epoch) && c.engineFeatures[featureFXContext]
		c.mu.Unlock()
		if !valid {
			release(req.payload())
			return nil, errFXConnection
		}
		if err := ctx.Err(); err != nil {
			release(req.payload())
			return nil, err
		}
	}
	// JSON null metadata is no metadata, local or routed (decision 54).
	req.Metadata = presentMetadata(req.Metadata)
	// Streams: refused in an enqueued call, sent once, never in metadata. Checked the
	// same way on every path, before anything is sent.
	if err := checkCallStreams(req); err != nil {
		return nil, err
	}
	if err := refuseCallRequest(req); err != nil {
		release(req.payload())
		return nil, err
	}
	// Received refs the payload passes on as raw JSON are the callee's now: their guards
	// leave them alone. Only a call that passed every check gets them.
	markTransferred(req.payload())
	if req.Observer != nil {
		return c.callThroughObserver(ctx, req, deadline)
	}
	namespace := invocationNamespace(req.FunctionID, req.Namespace, c.namespace)
	// Only the engine can apply the inherited effect scope to the next function.
	if !hasFX && req.Dispatch != DispatchRemote && (req.Action == nil || req.Action.Type != "enqueue") {
		if parent == nil || parent.localDepth < maxLocalDepth {
			if fn, st, ok := c.localTarget(req.FunctionID, namespace); ok {
				return c.invokeLocal(ctx, fn, st, req, deadline)
			}
		}
	}
	return c.callRemote(ctx, req, namespace, nil, deadline)
}

// callRemote is invokeRemote with the streams of the payload: each gets a pipe, its ref
// takes its place, and the call returns once every sink it passed got its stream, by
// deadline. A void call does not wait: its pumps run on their own. The refs in the
// result are tracked, so a stream unmarshalled from it is bound to c.
func (c *Client) callRemote(ctx context.Context, req CallRequest, namespace string, activation *Activation, settleDeadline time.Time) (json.RawMessage, error) {
	detach := req.Action != nil && req.Action.Type == "void"
	// Stream setup may yield to a replacement of the registration. Keep the
	// policy definition selected before preparing the payload.
	policy := c.ownedPolicy(req.FunctionID, namespace, activation)
	payload, started, err := c.prepareStreams(ctx, req.payload())
	if err != nil {
		return nil, err
	}
	if started != nil {
		req.Payload, req.Data = payload, nil
	}
	// Enqueue and result wait share a budget that starts after stream preparation.
	sendCtx, cancel := context.WithTimeoutCause(ctx, c.callTimeout(req.Timeout), ErrTimeout)
	defer cancel()
	res, err := c.invokeRemote(sendCtx, req, namespace, activation, policy, started)
	if res, err = started.settle(ctx, res, err, detach, settleDeadline); err != nil {
		return nil, err
	}
	c.trackResult(res)
	return res, nil
}

// Trigger is [Client.Call] under its 0.25 name.
//
// Deprecated: use [Client.Call].
func (c *Client) Trigger(ctx context.Context, req TriggerRequest) (json.RawMessage, error) {
	return c.Call(ctx, req)
}

// refuseCallRequest is why req cannot be dispatched, nil when it can: checked before
// anything is sent, so a refused call keeps its streams.
func refuseCallRequest(req CallRequest) error {
	if obs := req.Observer; obs != nil {
		switch {
		case obs.owner == nil:
			return errors.New("iii: CallRequest.Observer is not an observer handed out by the client")
		case req.FunctionID != "" || req.Namespace != "":
			return fmt.Errorf("iii: CallRequest.FunctionID and Namespace must be empty with Observer: the call goes to observer %s's target", obs.id)
		case req.Metadata != nil:
			// Its target's metadata is the observer's: refused before anything is sent, so
			// no metadata is lost on the way (decision 53).
			return errObserverCallMetadata
		case req.Action != nil && req.Action.Type == "enqueue":
			return fmt.Errorf("iii: a call through observer %s cannot be enqueued", obs.id)
		}
		return nil
	}
	if err := refuseBlankCallNamespace(req.Namespace, "CallRequest.Namespace"); err != nil {
		return err
	}
	switch req.Dispatch {
	case "", DispatchAuto, DispatchRemote:
		return nil
	}
	return fmt.Errorf("iii: CallRequest.Dispatch must be %q or %q, got %q", DispatchAuto, DispatchRemote, req.Dispatch)
}

// callThroughObserver sends an invokefunction to the observer's target with
// activation.observer_id and no namespace: the engine routes it to the target it
// stored for the observer and checks the rest.
func (c *Client) callThroughObserver(ctx context.Context, req CallRequest, deadline time.Time) (json.RawMessage, error) {
	req.FunctionID = req.Observer.target
	return c.callRemote(ctx, req, "", &Activation{ObserverID: req.Observer.id}, deadline)
}

// invokeRemote is the routed path: an InvokeFunction through the engine. Inside a
// handler (ctx), and when the engine supports observe, it carries caller and
// observe_depth. Observer activations and inherited FX are scoped to a socket and
// cannot be buffered for reconnect.
func (c *Client) invokeRemote(ctx context.Context, req CallRequest, namespace string, activation *Activation, policy policyTarget, started *pumps) (json.RawMessage, error) {
	// The engine refused this worker for good: nothing reaches it.
	if err := c.FatalError(); err != nil {
		return nil, err
	}
	data := req.payload()
	if data == nil {
		data = json.RawMessage("{}")
	}
	tc := extractTraceContext(ctx)
	var caller *Caller
	var depth uint32
	if inv := invocationFrom(ctx); inv != nil && c.engineSupportsObserve() {
		caller, depth = callerFor(inv), inv.observeDepth
	}
	var epoch *uint64
	if activation != nil {
		current := c.currentEpoch()
		epoch = &current
	}
	var fx *string
	if inv := invocationFrom(ctx); inv != nil && inv.fx != nil {
		if inv.fx.owner != c {
			return nil, errFXConnection
		}
		fx, epoch = &inv.fx.ref, &inv.fx.epoch
	}
	msg := &InvokeFunctionMessage{
		FunctionID:   req.FunctionID,
		Data:         data,
		Metadata:     req.Metadata,
		Action:       req.Action,
		Traceparent:  tc.traceparent,
		Baggage:      tc.baggage,
		Namespace:    namespace,
		Caller:       caller,
		ObserveDepth: depth,
		Activation:   activation,
		FXContext:    fx,
	}
	// Void: fire-and-forget, no invocation_id, no pending entry, return immediately.
	if req.Action != nil && req.Action.Type == "void" {
		frame, err := prepareJSON(msg)
		if err != nil {
			return nil, err
		}
		return nil, c.sendInvoke(ctx, msg, frame, epoch, policy, started)
	}

	// Await / enqueue: generate an id, register a pending channel, send, then wait for
	// the result keyed by that id. Enqueue uses the same path; the engine returns an
	// enqueue receipt as the result rather than the function's eventual output.
	id := uuid.New()
	resultCh := make(chan invocationOutcome, 1)
	c.mu.Lock()
	// A fatal rejection that failed the pending calls before this one went in.
	if err := c.fatalErr; err != nil {
		c.mu.Unlock()
		return nil, err
	}
	c.pending[id] = resultCh
	c.mu.Unlock()

	msg.InvocationID = &id
	frame, err := prepareJSON(msg)
	if err == nil {
		err = c.sendInvoke(ctx, msg, frame, epoch, policy, started)
	}
	if err != nil {
		c.clearPending(id)
		return nil, err
	}

	select {
	case outcome := <-resultCh:
		return outcome.result, outcome.err
	case <-ctx.Done():
		c.clearPending(id)
		return nil, remoteContextError(ctx)
	case <-c.shutdown:
		c.clearPending(id)
		return nil, ErrNotConnected
	}
}

// Preserve the caller's context error, distinguishing the SDK's own timeout.
func remoteContextError(ctx context.Context) error {
	if ctx.Err() == context.DeadlineExceeded && context.Cause(ctx) == ErrTimeout {
		return ErrTimeout
	}
	return ctx.Err()
}

func (c *Client) clearPending(id uuid.UUID) {
	c.mu.Lock()
	delete(c.pending, id)
	c.discardHeldPolicyInvokesLocked(func(call *orderedInvoke) bool { return call.id == id }, nil)
	c.discardOfflineCandidatesLocked(func(call *orderedInvoke) bool { return call.id == id }, nil)
	c.discardOfflineCallLocked(id)
	c.mu.Unlock()
}

// callTimeout is how long a Call waits: its own Timeout when positive, else the
// client's invocation timeout (WithInvocationTimeout or DefaultInvocationTimeout).
func (c *Client) callTimeout(requested time.Duration) time.Duration {
	if requested > 0 {
		return requested
	}
	return c.invocationTimeout
}

func (c *Client) sendOrdinaryRegistration(frame outboundFrame) {
	c.mu.Lock()
	done, current := c.writerDone, c.epoch == frame.epoch
	c.mu.Unlock()
	if !current {
		return
	}
	select {
	case c.outbound <- frame:
	case <-done:
	case <-c.shutdown:
	}
}

// enqueueOutbound hands a frame to the writer goroutine when connected, or buffers it
// for the next connection otherwise. Only invoke/result frames reach here for buffering;
// registrations use the function registry instead.
func (c *Client) enqueueOutbound(frame []byte) {
	var err error
	frame, err = prepareFrame(frame)
	if err != nil {
		c.rejectFrame(frame, err)
		return
	}
	c.mu.Lock()
	if c.state != StateConnected {
		c.offline = append(c.offline, offlineFrame{data: frame})
		c.mu.Unlock()
		return
	}
	c.mu.Unlock()

	select {
	case c.outbound <- outboundFrame{data: frame}:
	case <-c.shutdown:
	}
}

// startSupervisor launches the connect/reconnect loop exactly once, no matter how many
// times Connect (or RegisterWorker) is called, so there is never more than one goroutine
// driving the socket.
func (c *Client) startSupervisor() {
	// A client that failed in New (bad FX configuration or a blank namespace) starts nothing:
	// no socket, no telemetry, no reporter.
	if c.FatalError() != nil {
		return
	}
	c.superviseOnce.Do(func() {
		c.started.Store(true)
		c.startTelemetry() // otel_client.go: OpenTelemetry starts with the lifecycle
		c.reporter.start()
		// Lets `iii ps` find this worker. Close and Shutdown remove it themselves:
		// a program that exits right after them ends before the supervisor does.
		remove := sync.OnceFunc(announceProcess(c.url, c.name, ""))
		c.mu.Lock()
		c.removeMarker = remove
		closed := c.terminating
		c.mu.Unlock()
		if closed {
			remove() // Close or Shutdown came first and could not see this marker
		}
		go func() {
			defer remove()
			c.supervise()
		}()
	})
}

// Connect starts the connection lifecycle (if not already started) and blocks until the
// first connection is established, ctx is cancelled, or the reconnect budget is
// exhausted. The supervisor goroutine then keeps the connection alive (reconnecting with
// backoff) until Close. Connect is safe to call multiple times and from multiple
// goroutines; only one supervisor ever runs.
func (c *Client) Connect(ctx context.Context) error {
	// A client that is already terminally failed (a namespace named and left
	// blank, or a rejection from an earlier attempt) has its reason on hand.
	// Reporting retry exhaustion instead would describe the symptom.
	if err := c.FatalError(); err != nil {
		return err
	}

	c.startSupervisor()

	select {
	case <-c.connected:
		return nil
	case <-c.fatal:
		if err := c.FatalError(); err != nil {
			return err
		}
		return ErrNotConnected
	case <-c.failed:
		// The supervisor gave up (MaxRetries exceeded) before ever connecting.
		return fmt.Errorf("iii: connection failed after exhausting retries: %w", ErrNotConnected)
	case <-ctx.Done():
		return ctx.Err()
	case <-c.shutdown:
		return ErrNotConnected
	}
}

// supervise owns the connect/reconnect loop. Each iteration dials, runs the connection
// until it drops, then backs off before retrying, until Close or MaxRetries.
func (c *Client) supervise() {
	attempt := 0
	for {
		select {
		case <-c.shutdown:
			return
		case <-c.fatal:
			// Failed in New (bad FX configuration or a blank namespace): nothing is dialled.
			return
		default:
		}

		if attempt == 0 {
			c.setState(StateConnecting)
		} else {
			c.setState(StateReconnecting)
		}

		registered, err := c.runConnection()
		if err == nil {
			// Clean shutdown of the connection (Close was called).
			return
		}

		// A terminal registration rejection stops the supervisor: reconnecting
		// would only earn the same rejection. State/failed are already set by the
		// handler.
		select {
		case <-c.fatal:
			return
		default:
		}

		// Once the engine has accepted this worker, the connection was healthy.
		// Back off only across consecutive failures to establish a healthy session.
		if registered {
			attempt = 0
		}
		attempt++
		if c.reconnect.MaxRetries != -1 && attempt > c.reconnect.MaxRetries {
			c.mu.Lock()
			c.setStateLocked(StateFailed)
			c.discardHeldPolicyInvokesLocked(func(*orderedInvoke) bool { return true }, ErrNotConnected)
			c.discardOfflineCandidatesLocked(func(*orderedInvoke) bool { return true }, ErrNotConnected)
			c.mu.Unlock()
			// Unblock any Connect callers waiting on the first connection.
			c.failOnce.Do(func() { close(c.failed) })
			return
		}

		delay := c.backoffDelay(attempt - 1)
		select {
		case <-time.After(delay):
		case <-c.shutdown:
			return
		}
	}
}

// backoffDelay computes the delay before reconnect attempt n (0-based), matching the
// Node SDK's scheduleReconnect (sdk/packages/node/iii/src/iii.ts): an exponential base
// capped at MaxDelay, then symmetric ±JitterFactor jitter.
func (c *Client) backoffDelay(attempt int) time.Duration {
	base := float64(c.reconnect.InitialDelay) * math.Pow(c.reconnect.BackoffMultiplier, float64(attempt))
	capped := math.Min(base, float64(c.reconnect.MaxDelay))
	jitter := capped * c.reconnect.JitterFactor * (2*rand.Float64() - 1)
	d := time.Duration(capped + jitter)
	if d < 0 {
		d = 0
	}
	return d
}

// runConnection dials, runs the read loop and writer until the socket drops or Close is
// called, and returns nil only on a clean Close. The bool reports whether the engine
// registered the worker on this connection; a returned error means "reconnect".
func (c *Client) runConnection() (bool, error) {
	// A connection-scoped context cancelled when this connection ends, so the writer
	// goroutine and any per-connection work stop together.
	connCtx, cancel := context.WithCancel(context.Background())
	defer cancel()

	conn, err := c.openWorkerSocket()
	if err != nil {
		if c.setupCtx.Err() != nil {
			return false, nil
		}
		return false, err
	}
	// A reply channel owned by THIS connection. Connection-scoped replies go here so they
	// can never be drained by a later connection's writer (iii-hq/iii#1749).
	reply := make(chan []byte, 64)
	replyDone := make(chan struct{})
	replyQueued := new(atomic.Int64)
	replySenders := new(sync.WaitGroup)
	writerDone, replayDone := make(chan struct{}), make(chan struct{})
	c.mu.Lock()
	if c.terminating {
		c.mu.Unlock()
		_ = conn.CloseNow()
		return false, nil
	}
	c.epoch++
	epoch := c.epoch
	c.registeredOnConnection = false
	c.observeSent = nil
	c.replyMu.Lock()
	c.reply = reply
	c.replyEpoch = epoch
	c.replyDone = replyDone
	c.replyQueued = replyQueued
	c.replySenders = replySenders
	c.replyMu.Unlock()
	c.conn = conn
	c.connCancel = cancel
	c.writerDone, c.replayDone = writerDone, replayDone
	c.setStateLocked(StateConnected)
	c.mu.Unlock()

	// Start the single writer for this connection. It drains the shared outbound channel
	// and this connection's own reply channel.
	go c.writeLoop(connCtx, conn, reply, replyQueued, epoch, writerDone)
	keepaliveDone := make(chan struct{})
	go c.keepaliveLoop(connCtx, conn, keepaliveDone)
	go c.warnIfNoHello(connCtx, epoch)

	// Signal the first successful connection to Connect's caller.
	c.connOnce.Do(func() { close(c.connected) })

	// Replay registrations and flush the offline buffer.
	c.onConnect(writerDone)
	close(replayDone)

	// Read loop runs until the socket errors or closes.
	readErr := c.readLoop(connCtx, conn, epoch)

	// Tear down this connection: stop the writer, close the socket, clear conn. Detach the
	// reply channel first so any reply enqueued during teardown is dropped (it has no live
	// socket to go to) rather than lingering for the next connection.
	c.detachReply()
	close(replyDone)
	cancel()
	<-writerDone
	<-keepaliveDone
	// Report frames handed to this connection's writer and never written are counted
	// INACTIVE (no new send can start on the detached channel).
	c.discardUnwritten(reply, replySenders)
	_ = conn.CloseNow()
	c.observeMu.Lock()
	c.mu.Lock()
	c.conn = nil
	c.connCancel = nil
	c.writerDone, c.replayDone = nil, nil
	registered := c.registeredOnConnection
	c.discardHeldPolicyInvokesLocked(func(call *orderedInvoke) bool { return call.epoch == epoch }, ErrNotConnected)
	c.discardObserveFramesLocked(!c.terminating && c.fatalErr == nil)
	clear(c.functionOrder)
	clear(c.publishedFunctions)
	clear(c.publicationByToken)
	clear(c.publicationByID)
	// Local dispatch and the compiled observer sets survive; what was sent on this
	// connection is replayed on the next one, except a refused observe.
	c.registeredOnConnection = false
	c.observeSent = nil
	if c.state == StateConnected {
		c.setStateLocked(StateDisconnected)
	}
	c.mu.Unlock()
	c.observeMu.Unlock()

	c.stopMetricsReporting() // otel_client.go: the gauges stop with the connection

	// If Close was called, report a clean stop; otherwise ask for a reconnect.
	select {
	case <-c.shutdown:
		return registered, nil
	default:
		if readErr == nil {
			readErr = fmt.Errorf("iii: connection closed")
		}
		return registered, readErr
	}
}

// openWorkerSocket bounds the upgrade and both identity writes together. Its
// deadline does not apply to the established socket or its graceful shutdown.
func (c *Client) openWorkerSocket() (*websocket.Conn, error) {
	const setupTimeout = 10 * time.Second
	ctx, cancel := context.WithTimeout(c.setupCtx, setupTimeout)
	defer cancel()
	const namespaceHeader = "X-Iii-Worker-Namespace"
	headers := handshakeHeaders(c.headers).Clone()
	for name := range headers {
		if strings.EqualFold(name, namespaceHeader) {
			delete(headers, name)
		}
	}
	if c.namespace != "" {
		if headers == nil {
			headers = make(http.Header)
		}
		headers.Set(namespaceHeader, base64.RawURLEncoding.EncodeToString([]byte(c.namespace)))
	}
	conn, _, err := websocket.Dial(ctx, c.url, &websocket.DialOptions{HTTPHeader: headers})
	if err != nil {
		return nil, err
	}
	// Bound inbound main-protocol messages consistently with the engine message limit.
	conn.SetReadLimit(maxJSONMessageBytes)

	// Reconnect: present the previous engine-assigned identity as the very
	// first frame (written directly here, before the writer goroutine,
	// StateConnected, or onConnect expose this socket to any other traffic),
	// so the engine retires the old connection before anything can hit its
	// stale registrations. The token proves we ARE that worker (ids alone
	// are publicly listable).
	c.mu.Lock()
	prevWorkerID, prevToken := c.workerID, c.reattachToken
	c.mu.Unlock()
	if prevWorkerID != "" {
		frame, merr := prepareJSON(&ReattachMessage{
			PreviousWorkerID: prevWorkerID,
			ReattachToken:    prevToken,
		})
		if merr == nil {
			merr = c.writeJSON(ctx, conn, frame)
		}
		if merr != nil {
			_ = conn.CloseNow()
			return nil, merr
		}
	}

	// Write identity on this socket before publishing it or starting its writer.
	if err := c.writeWorkerMetadata(ctx, conn); err != nil {
		_ = conn.CloseNow()
		return nil, err
	}
	return conn, nil
}

// keepaliveLoop prevents an otherwise idle worker connection from being retired by
// proxies and detects half-open sockets. Ping waits for the read loop to observe the
// matching pong; a timeout closes the socket so the supervisor reconnects.
func (c *Client) keepaliveLoop(ctx context.Context, conn *websocket.Conn, done chan<- struct{}) {
	defer close(done)
	ticker := time.NewTicker(c.keepaliveInterval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			pingCtx, cancel := context.WithTimeout(ctx, c.keepaliveTimeout)
			err := conn.Ping(pingCtx)
			cancel()
			if err != nil {
				if ctx.Err() == nil {
					_ = conn.CloseNow()
				}
				return
			}
		}
	}
}

// helloWarnAfter is the time after the socket opens before a missing engine
// hello is logged. The same in every SDK.
var helloWarnAfter = 10 * time.Second

// warnIfNoHello logs once if this connection's WorkerRegistered does not come:
// until it does, no function registers.
func (c *Client) warnIfNoHello(ctx context.Context, epoch uint64) {
	timer := time.NewTimer(helloWarnAfter)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return
	case <-timer.C:
	}
	c.mu.Lock()
	missing := ctx.Err() == nil && c.epoch == epoch && !c.registeredOnConnection
	c.mu.Unlock()
	if missing {
		log.Printf("iii: the engine sent no WorkerRegistered within %d s of the connection; functions stay unregistered until it does", int(helloWarnAfter/time.Second))
	}
}

// onConnect flushes the offline buffer on a new connection. Registrations wait for
// this connection's WorkerRegistered (onWorkerRegistered), and so does a buffered
// call to a function of this worker: before it only the other calls go out (the
// Node SDK's flushQueuedMessages).
func (c *Client) onConnect(writerDone <-chan struct{}) {
	c.observeMu.Lock()
	c.mu.Lock()
	if c.terminating {
		c.mu.Unlock()
		c.observeMu.Unlock()
		return
	}
	var frames []offlineFrame
	held := c.offline[:0]
	for _, f := range c.offline {
		if call := f.candidate; call != nil {
			if !c.orderedInvokeLiveLocked(call) {
				c.releaseOrderedInvokeLocked(call, nil)
				continue
			}
		}
		if family, unobserveID := isObserveFrame(f.data); family {
			if unobserveID != "" {
				c.pendingUnobserve = append(c.pendingUnobserve, unobserveID)
			}
			continue
		}
		if c.waitsForRegistrationLocked(f) {
			if call := f.candidate; call != nil && !call.held {
				// Its target became this worker's: its deadline bounds the wait.
				call.held = true
				c.watchHeldVoidLocked(call)
			}
			held = append(held, f)
			continue
		}
		frames = append(frames, f)
	}
	clear(c.offline[len(held):])
	c.offline = held
	c.mu.Unlock()
	c.observeMu.Unlock()

	for i, f := range frames {
		checked, err := prepareFrame(f.data)
		if err != nil {
			c.rejectFrame(f.data, err)
			if f.candidate != nil {
				c.mu.Lock()
				c.releaseOrderedInvokeLocked(f.candidate, nil)
				c.mu.Unlock()
			}
		} else {
			select {
			// The call goes with its frame: its expiry stays armed in case the
			// writer holds it for a registration.
			case c.outbound <- outboundFrame{data: checked, target: f.target, invoke: f.candidate}:
			case <-writerDone:
				c.restoreOfflineFrames(frames[i:])
				return
			case <-c.shutdown:
				c.restoreOfflineFrames(frames[i:])
				return
			}
		}
	}
}

func (c *Client) restoreOfflineFrames(frames []offlineFrame) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.restoreOfflineFramesLocked(frames)
}

// restoreOfflineFramesLocked puts unsent frames back at the head of the offline
// buffer. The caller holds mu.
func (c *Client) restoreOfflineFramesLocked(frames []offlineFrame) {
	kept := frames[:0]
	var promoted []*orderedInvoke
	for _, f := range frames {
		if c.terminating || (f.candidate != nil && !c.orderedInvokeLiveLocked(f.candidate)) {
			if f.candidate != nil {
				c.releaseOrderedInvokeLocked(f.candidate, ErrNotConnected)
			}
			continue
		}
		// A registration may have appeared while these frames were detached
		// from the offline buffer. Never replay them past that policy.
		if call := f.candidate; call != nil && c.functions[call.functionID].policy {
			c.promoteInvokeLocked(call, c.functions[call.functionID])
			promoted = append(promoted, call)
			continue
		}
		kept = append(kept, f)
	}
	if len(promoted) > 0 {
		c.heldPolicyInvokes = append(promoted, c.heldPolicyInvokes...)
	}
	if len(kept) > 0 {
		c.offline = append(kept[:len(kept):len(kept)], c.offline...)
	}
}

// writeWorkerMetadata announces this worker directly on the newly upgraded socket.
func (c *Client) writeWorkerMetadata(ctx context.Context, conn *websocket.Conn) error {
	pid := os.Getpid()
	meta := workerMetadata{
		Runtime:     runtimeTag,
		Version:     sdkVersion,
		Name:        c.name,
		Description: c.description,
		Namespace:   c.namespace,
		OS:          fmt.Sprintf("%s %s", runtime.GOOS, runtime.GOARCH),
		PID:         &pid,
		Isolation:   isolationFromEnv(),
		FX:          c.fx,
		Telemetry:   c.resolveTelemetry(),
		// Opts this connection into the observe messages.
		Features: sdkFeatures,
	}
	data, err := json.Marshal(meta)
	if err != nil {
		return err
	}
	frame, err := prepareJSON(&InvokeFunctionMessage{
		FunctionID: FnRegisterWorker,
		Data:       data,
		Action:     VoidAction(),
	})
	if err != nil {
		return err
	}
	return c.writeJSON(ctx, conn, frame)
}

// workerMetadata is the payload sent to engine::workers::register, built like the Node
// SDK's registerWorkerMetadata (sdk/packages/node/iii/src/iii.ts). Optional fields use
// omitempty to match the engine's skip_serializing_if discipline, except isolation,
// which Node always sends (null when III_ISOLATION is unset). fx carries the
// resolved grade ceiling and/or dispatch tiers and is absent when unconfigured.
type workerMetadata struct {
	Runtime     string          `json:"runtime"`
	Version     string          `json:"version"`
	Name        string          `json:"name"`
	Description string          `json:"description,omitempty"`
	Namespace   string          `json:"namespace,omitempty"`
	OS          string          `json:"os"`
	PID         *int            `json:"pid,omitempty"`
	Isolation   *string         `json:"isolation"`
	FX          *workerFx       `json:"fx,omitempty"`
	Telemetry   workerTelemetry `json:"telemetry"`
	Features    []string        `json:"features,omitempty"`
}

// sdkVersion is reported in the worker metadata. Kept as a const for v1; a release
// process can wire this to the module version later.
const sdkVersion = "0.28.1-alpha.3"

// writeLoop is the single writer for one connection. It drains the shared outbound
// channel (connection-agnostic frames) and this connection's own reply channel
// (connection-scoped replies) until the connection context is cancelled. reply is passed
// in (not read from c.reply) so this loop only ever touches its own connection's replies,
// even if a reconnect swaps c.reply. Routing every send through here keeps the socket
// single-writer, as coder/websocket requires.
func (c *Client) writeLoop(ctx context.Context, conn *websocket.Conn, reply <-chan []byte, queued *atomic.Int64, epoch uint64, done chan struct{}) {
	defer close(done)
	// write reports false when the connection is over (an oversized frame is rejected
	// and the loop goes on).
	write := func(frame []byte) bool {
		if err := c.writeJSON(ctx, conn, frame); err != nil {
			var sizeErr *InvocationError
			if errors.As(err, &sizeErr) && sizeErr.Code == "payload_too_large" {
				c.rejectFrame(frame, err)
				return true
			}
			return false // write failure ends the connection; supervisor reconnects
		}
		return true
	}
	// flushHello writes this connection's WorkerRegistered frames (ordinary
	// registrations, then the calls held for them) before any other frame.
	flushHello := func() bool {
		if !c.helloPending.Load() {
			return true
		}
		frames := c.takeHelloFrames(epoch)
		for i, f := range frames {
			if !c.beginFunctionFrame(f) {
				continue
			}
			if !write(f.data) {
				c.finishObserveFrame(f, ErrNotConnected)
				c.giveBackHelloFrames(frames[i+1:]...)
				return false
			}
			c.finishObserveFrame(f, nil)
		}
		return true
	}
	writeOutbound := func(f outboundFrame) bool {
		if f.epoch != 0 && f.epoch != epoch {
			return true
		}
		// A call not sent on this registered connection must not pass the
		// registration of the own function it calls.
		if f.target != "" && f.origin != epoch && c.holdForRegistration(epoch, f) {
			return true
		}
		if !flushHello() {
			if f.invoke != nil || f.target != "" {
				// Not tried: teardown returns the call to the offline buffer.
				c.giveBackHelloFrames(observeFrame{data: f.data, invoke: f.invoke, target: f.target, buffered: true})
			}
			return false
		}
		c.beginPublication(f.publication)
		return write(f.data)
	}
	// unwritten ends a lane frame the writer took and stops before writing.
	unwritten := func(f observeFrame) {
		if f.buffered {
			c.giveBackHelloFrames(f)
		} else {
			c.missedObserveFrame(f)
		}
	}
	for {
		select {
		case <-ctx.Done():
			return
		case <-c.shutdown:
			return
		case <-c.helloReady:
			if !flushHello() {
				return
			}
		case frame := <-c.outbound:
			if !writeOutbound(frame) {
				return
			}
		case frame := <-reply:
			ok := flushHello() && write(frame)
			if queued != nil && bytes.HasPrefix(frame, reportFrameHead) {
				queued.Add(-int64(len(frame)))
				c.reporter.written()
				if !ok {
					c.reporter.countUnsent(frame)
				}
			}
			if !ok {
				return
			}
		case f := <-c.observeOut:
			c.wakeObservePump()
			// What outbound already holds (ordinary registrations) goes first: local
			// targets exist before the observers that name them.
			for n := len(c.outbound); n > 0; n-- {
				var frame outboundFrame
				select {
				case frame = <-c.outbound:
				default:
				}
				if frame.data == nil {
					break
				}
				if !writeOutbound(frame) {
					unwritten(f)
					return
				}
			}
			if f.epoch != epoch {
				c.missedObserveFrame(f) // meant for a connection that is gone
				continue
			}
			if !flushHello() {
				unwritten(f)
				return
			}
			if !c.beginFunctionFrame(f) {
				continue
			}
			if !write(f.data) {
				c.missedObserveFrame(f)
				return
			}
			c.finishObserveFrame(f, nil)
		}
	}
}

// readLoop reads and dispatches frames until the socket errors or closes.
func (c *Client) readLoop(ctx context.Context, conn *websocket.Conn, epoch uint64) error {
	for {
		typ, data, err := conn.Read(ctx)
		if err != nil {
			return err
		}
		if typ != websocket.MessageText {
			continue
		}
		dec, token, err := decodeWireMessage(data)
		if err != nil {
			continue // ignore undecodable frames rather than tearing down the socket
		}
		c.dispatch(ctx, epoch, token, dec)
	}
}

// dispatch routes one decoded inbound frame. Handler execution is offloaded to its own
// goroutine so the read loop is never blocked by user code.
func (c *Client) dispatch(ctx context.Context, epoch uint64, token string, dec *DecodedMessage) {
	switch dec.Type {
	case MsgInvokeFunction:
		c.dispatchInvoke(ctx, epoch, token, dec.InvokeFunction)
	case MsgInvocationResult:
		c.handleInvocationResult(dec.InvocationResult)
	case MsgPing:
		if frame, err := prepareJSON(&PongMessage{}); err == nil {
			c.enqueueOutboundDirect(frame)
		}
	case MsgWorkerRegistered:
		// Remember the engine-assigned identity so the next reconnect can present
		// it via Reattach, and the engine's features (observe.v1, observe.v2).
		if dec.WorkerRegistered != nil {
			c.onWorkerRegistered(dec.WorkerRegistered)
			c.signalRegistered()
			c.startMetricsReporting() // otel_client.go: worker gauges once the worker id is known
		}
	case MsgFunctionRegistered:
		c.warnLegacyViews(dec.FunctionRegistered.Observers...)
		c.onFunctionRegistered(epoch, token, dec.FunctionRegistered)
	case MsgObserverAdded, MsgObserverRemoved, MsgObserveResult, MsgObserverStateChanged:
		// Applied in order on the read loop; observe hooks run on per-function queues.
		c.dispatchObserve(dec)
	case MsgRegistrationRejected:
		c.handleRegistrationRejected(epoch, token, dec.RegistrationRejected)
	default:
		// Unknown/unhandled inbound type; ignore.
	}
}

// handleRegistrationRejected processes an engine registration rejection. A rejection
// of one function (FUNCTION_NAMESPACE_CONFLICT, INVALID_ARGS_FORMAT, UNSUPPORTED)
// costs that function and leaves the connection open, so it is logged and the worker
// keeps serving. Any other code (notably
// WORKER_NAMESPACE_CONFLICT) is terminal: record the typed error, fail pending
// invocations, and stop the supervisor so it does not reconnect into the same
// rejection forever (the default MaxRetries of -1 would otherwise loop).
func (c *Client) handleRegistrationRejected(epoch uint64, token string, msg *RegistrationRejectedMessage) {
	if msg == nil {
		return
	}
	if msg.FunctionID != "" {
		if c.applyFunctionRejection(epoch, token, msg) {
			log.Printf("iii: function registration rejected (%s): %q in namespace %q; staying connected and serving the rest", msg.Code, msg.FunctionID, msg.Namespace)
		}
		return
	}

	err := &RegistrationRejectedError{
		Code:          msg.Code,
		Namespace:     msg.Namespace,
		WorkerName:    msg.WorkerName,
		FunctionID:    msg.FunctionID,
		OwnerWorkerID: msg.OwnerWorkerID,
	}
	log.Printf("iii: registration rejected (%s): worker %q in namespace %q already owned by %s; fatal, not reconnecting",
		msg.Code, msg.WorkerName, msg.Namespace, msg.OwnerWorkerID)

	c.mu.Lock()
	c.fatalErr = err
	c.setStateLocked(StateFailed)
	conn := c.conn
	c.discardHeldPolicyInvokesLocked(func(*orderedInvoke) bool { return true }, nil)
	c.discardOfflineCandidatesLocked(func(*orderedInvoke) bool { return true }, nil)
	for id, ch := range c.pending {
		ch <- invocationOutcome{err: err}
		delete(c.pending, id)
	}
	c.mu.Unlock()

	// Signal the supervisor to give up, and unblock any Connect caller.
	c.fatalOnce.Do(func() { close(c.fatal) })
	c.failOnce.Do(func() { close(c.failed) })

	// Drop the socket; runConnection returns and the supervisor sees `fatal`.
	if conn != nil {
		_ = conn.CloseNow()
	}
}

// failFatally puts the client in the terminal failed state without a
// connection ever being involved: the cause is in the program text, so dialling
// would only produce a second, less honest error.
func (c *Client) failFatally(err error) {
	c.mu.Lock()
	c.fatalErr = err
	c.setStateLocked(StateFailed)
	c.mu.Unlock()
	c.fatalOnce.Do(func() { close(c.fatal) })
	c.failOnce.Do(func() { close(c.failed) })
}

// FatalError returns the terminal registration rejection that stopped this
// worker, or nil while healthy. Mirrors the Node/Python/Rust SDKs' fatal-error
// accessors.
func (c *Client) FatalError() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.fatalErr
}

// enqueueOutboundDirect sends a connection-scoped reply (a pong) on the current
// connection's reply channel. If there is no
// live connection, the reply is dropped: it answers a request that arrived on a socket
// that is now gone, so there is nowhere valid to send it (the engine re-drives on
// reconnect if it still wants the work). This is what keeps a stale reply from leaking
// onto the next connection (iii-hq/iii#1749).
func (c *Client) enqueueOutboundDirect(frame []byte) {
	var err error
	frame, err = prepareFrame(frame)
	if err != nil {
		c.rejectFrame(frame, err)
		return
	}
	c.replyMu.Lock()
	reply, done := c.reply, c.replyDone
	c.replyMu.Unlock()
	if reply == nil {
		return
	}
	select {
	case reply <- frame:
	case <-done:
	case <-c.shutdown:
	}
}

// handleInvoke runs a registered function for an inbound InvokeFunction that arrived on
// connection epoch and, unless the call is fire-and-forget (no invocation_id), replies
// with an InvocationResult. The engine evaluates the observers' capture and filters for the
// call: it holds the input, the caller, the metadata and the answer (decision 55). With
// an engine that advertised observe.v2 (which sends every call with an invocation_id,
// a void one included) this worker runs the function's hooks: a function with a deliver
// hook answers with what the hook returns and delivered, one with a match hook lists in
// matched the observers the hook matched, and any other answers with the handler's
// result alone.
func (c *Client) dispatchInvoke(ctx context.Context, epoch uint64, token string, msg *InvokeFunctionMessage) {
	c.mu.Lock()
	fn := c.wireFunctionLocked(msg.FunctionID)
	negotiated := c.registeredLocked(epoch)
	runsHooks := negotiated && c.engineFeatures[FeatureObserveV2] && msg.InvocationID != nil
	var refusal *ErrorBody
	if token != "" || msg.FXContext != nil || fn.policy {
		if !c.matchesDeliveryLocked(epoch, token, msg, fn) {
			refusal = &ErrorBody{Code: "FX_DENIED", Message: "delivery does not match the current function publication"}
		}
	}
	c.mu.Unlock()
	// Capture the target on the reader, before asynchronous work. No later
	// lookup by name can move this invocation onto a replacement handler.
	go c.handleInvoke(ctx, epoch, msg, fn, runsHooks, refusal)
}

func (c *Client) handleInvoke(ctx context.Context, epoch uint64, msg *InvokeFunctionMessage, fn registeredFunction, runsHooks bool, refusal *ErrorBody) {
	tc := traceContext{traceparent: msg.Traceparent, baggage: msg.Baggage}
	if refusal != nil {
		if msg.InvocationID == nil {
			log.Print("iii: FX_DENIED: discarded unconfirmed void delivery")
		}
		c.replyInvocation(epoch, msg, nil, refusal, tc, routedAnswer{})
		return
	}
	if fn.observe == nil {
		c.replyInvocation(epoch, msg, nil, &ErrorBody{
			Code:    "function_not_found",
			Message: fmt.Sprintf("no handler registered for %q", msg.FunctionID),
		}, tc, routedAnswer{})
		return
	}
	// An HTTP-invoked function (RegisterHTTPFunction) has no handler here: the engine
	// calls its URL. Same code and message as the Node, Python and Rust SDKs.
	if fn.handler == nil {
		c.replyInvocation(epoch, msg, nil, &ErrorBody{
			Code:    "function_not_invokable",
			Message: "Function is HTTP-invoked and cannot be invoked locally",
		}, tc, routedAnswer{})
		return
	}

	// Attach trace context, per-invocation metadata and the invocation itself to ctx
	// before invoking the handler; they are delivered out-of-band on ctx (see
	// MetadataFromContext, InvocationFromContext) so the Handler signature stays stable.
	// JSON null metadata is none, as on the local path (decision 54).
	metadata := presentMetadata(msg.Metadata)
	inv := &invocation{
		functionID:   msg.FunctionID,
		caller:       msg.Caller,
		activation:   msg.Activation,
		observeDepth: msg.ObserveDepth,
		metadata:     metadata,
		trace:        tc,
		client:       c,
	}
	if msg.FXContext != nil {
		inv.fx = &fxContinuation{owner: c, epoch: epoch, ref: *msg.FXContext}
	}
	if msg.InvocationID != nil {
		inv.invocationID = msg.InvocationID.String()
	} else {
		inv.invocationID = uuid.NewString()
	}
	hctx := withInvocation(withMetadata(injectTraceContext(ctx, tc), metadata), inv)
	f := fn.observe
	// the observers active when the call started, and the hooks set then
	st := f.state.Load()
	// An observer activation of an engine-built Observed: its captured streams reach the
	// handler as StreamInfo.
	data, observed := rewriteObserved(msg.Data, msg.Activation)
	sc := streamCall{answered: msg.InvocationID != nil, activation: msg.Activation != nil, observed: observed}
	var routed routedAnswer
	out := c.runInvocation(hctx, fn, data, false, sc, func(ctx context.Context, handler outcome) outcome {
		if !runsHooks || !st.hooked() {
			return handler
		}
		answer, how := f.deliverRouted(ctx, &callDelivery{
			state:   st,
			call:    handlerCall(st, msg.FunctionID, inv.invocationID, data, handler, msg.Caller, metadata),
			handler: handler,
		})
		routed = how
		return answer
	})
	c.replyInvocation(epoch, msg, out.result, out.errBody, tc, routed)
}

// outcome is a call's outcome as the wire carries it, its encoded result or its error
// body, and the error it came from.
type outcome struct {
	result  json.RawMessage
	errBody *ErrorBody
	err     error
	// sent are the pumps of the streams result carries (sendOutcome): whoever drops the
	// result stops them.
	sent *pumps
}

// outcomeOf encodes what a handler or a deliver hook returned: a json.RawMessage is
// used as given once it is checked (copied when copyRaw is set), any other value is
// marshaled.
func outcomeOf(value any, err error, copyRaw bool) outcome {
	if err != nil {
		return outcome{errBody: errorBodyFromHandlerError(err), err: err}
	}
	encoded, err := encodeResult(value, copyRaw)
	if err != nil {
		return outcome{errBody: &ErrorBody{Code: "invocation_failed", Message: err.Error()}, err: err}
	}
	return outcome{result: encoded}
}

// runInvocation runs fn's handler and then deliver, with the handler's outcome, inside the
// invocation's span; deliver's outcome is the call's. A handler panic is recovered into
// an error, which the caller gets as the InvocationResult's error. copyRaw copies a
// json.RawMessage the handler returns (any other value is marshaled into a buffer of its
// own).
//
// sc says how the streams of the call are handled: the guard tracks the streams of the
// input (unless it is an Observed envelope) and settles them once the handler returned
// (R2, R3), and the streams of the result get their pipes before the answer goes, or
// are released when nobody reads it.
func (c *Client) runInvocation(ctx context.Context, fn registeredFunction, data json.RawMessage, copyRaw bool, sc streamCall, deliver func(ctx context.Context, handler outcome) outcome) outcome {
	ctx, endSpan := c.startInvocationSpan(ctx, fn.tracePayloads, data) // otel_client.go: "execute <fn>" span
	// Every stream the handler receives is its own, unmarshalled or not: the guard
	// applies to it. An Observed envelope copies another call's.
	guard := newStreamGuard(sc.activation)
	if !sc.observed {
		guard.trackInput(c, data)
	}
	value, err := callHandler(ctx, fn.handler, data)
	// The streams in the result are sent: they get their pipes (and pumps) first, so the
	// guard leaves them alone. Nobody reads a void call's.
	handler := c.sendOutcome(outcomeOf(value, err, copyRaw), sc.answered)
	// R2, R3: the streams the handler received are closed, aborted or cancelled now,
	// without delaying the answer.
	guard.settle(handler)
	out := deliver(ctx, handler)
	if out.sent != handler.sent {
		// A deliver hook's own answer: the streams of the handler's result it does not
		// carry are not sent, so their pumps stop.
		out.sent = handler.sent.keep(out)
	}
	// A deliver hook's own answer: its streams are sent too.
	out = c.sendOutcome(out, sc.answered)
	if out.err != nil {
		endSpan(nil, out.err)
	} else if out.errBody != nil {
		endSpan(nil, newInvocationError(out.errBody, ""))
	} else {
		endSpan(out.result, nil)
	}
	return out
}

// callHandler invokes h, recovering a panic into an error.
func callHandler(ctx context.Context, h Handler, data json.RawMessage) (result any, err error) {
	defer func() {
		if r := recover(); r != nil {
			err = fmt.Errorf("iii: handler panic: %v", r)
		}
	}()
	return h(ctx, data)
}

// errorBodyFromHandlerError maps a handler error to a wire ErrorBody. A typed
// *InvocationError carries its code and stacktrace through; any other error is reported
// with code "invocation_failed", matching the Rust and Node SDKs.
func errorBodyFromHandlerError(err error) *ErrorBody {
	var ie *InvocationError
	if errors.As(err, &ie) {
		body := &ErrorBody{Code: ie.Code, Message: ie.Message, Details: ie.Details}
		if ie.Stacktrace != "" {
			s := ie.Stacktrace
			body.Stacktrace = &s
		}
		return body
	}
	return &ErrorBody{Code: "invocation_failed", Message: err.Error()}
}

// replyInvocation sends the InvocationResult for an invocation on the connection it
// arrived on, unless it was fire-and-forget (no invocation_id), in which case there is
// nowhere to reply. Echoes the incoming trace context back on the result, as the engine
// expects, and says how the call is delivered (routedAnswer).
func (c *Client) replyInvocation(epoch uint64, msg *InvokeFunctionMessage, result json.RawMessage, errBody *ErrorBody, tc traceContext, routed routedAnswer) {
	if msg.InvocationID == nil {
		return // fire-and-forget: no reply expected
	}
	answer := &InvocationResultMessage{
		InvocationID: *msg.InvocationID,
		FunctionID:   msg.FunctionID,
		Result:       result,
		Error:        errBody,
		Traceparent:  tc.traceparent,
		Baggage:      tc.baggage,
		Matched:      routed.matched,
		Delivered:    routed.delivered,
	}
	frame, err := MarshalMessage(answer)
	if err != nil {
		return
	}
	if len(frame) > maxJSONMessageBytes {
		if frame, err = c.tooLargeAnswer(epoch, answer, len(frame)); err != nil {
			return
		}
	}
	c.sendOnEpoch(epoch, frame)
}

// tooLargeAnswer is the answer to a call whose answer, size bytes, is too large to
// send: payload_too_large. That error is not the handler's outcome, so it activates no
// observer: to an engine with observe.v2 the answer carries delivered when the deliver
// hook delivered the call and matched [] otherwise, whatever the function's hooks
// (decision 55); an engine without observe.v2 gets the bare error.
func (c *Client) tooLargeAnswer(epoch uint64, answer *InvocationResultMessage, size int) ([]byte, error) {
	c.mu.Lock()
	v2 := c.epoch == epoch && c.registeredOnConnection && c.engineFeatures[FeatureObserveV2]
	c.mu.Unlock()
	fallback := &InvocationResultMessage{
		InvocationID: answer.InvocationID,
		FunctionID:   answer.FunctionID,
		Error:        &ErrorBody{Code: "payload_too_large", Message: payloadTooLargeMessage(size)},
	}
	switch {
	case !v2:
	case answer.Delivered:
		fallback.Delivered = true
	default:
		fallback.Matched = []string{}
	}
	return MarshalMessage(fallback)
}

// handleInvocationResult resolves the pending Call keyed by the result's
// invocation_id. A result with no matching pending entry (e.g. one that already timed
// out) is dropped.
func (c *Client) handleInvocationResult(msg *InvocationResultMessage) {
	c.mu.Lock()
	ch, ok := c.pending[msg.InvocationID]
	if ok {
		delete(c.pending, msg.InvocationID)
	}
	c.mu.Unlock()
	if !ok {
		return
	}

	if msg.Error != nil {
		ch <- invocationOutcome{err: newInvocationError(msg.Error, msg.FunctionID)}
		return
	}
	ch <- invocationOutcome{result: msg.Result}
}

// Close shuts the client down at once: it stops the reconnect loop, gives buffered
// observe reports and telemetry a short, fixed time to go out (250ms for the reports, at
// most 10s for the telemetry flush), cancels all pending calls with
// ErrNotConnected, and drops the socket without a closing handshake. It does not send
// unregister frames (matching the reference SDKs). Use [Client.Shutdown] to wait for the
// flushes under a deadline of your own and close the socket gracefully.
//
// Close is idempotent and implements io.Closer; it always returns nil. Called while a
// Shutdown runs, it cuts that Shutdown short (as http.Server.Close does) and returns
// once it has finished. The client leaves the clients of the process: out of a handler,
// [CurrentClient] no longer gives it. A handler of it that still runs (or work given the
// handler's ctx) keeps it.
func (c *Client) Close() error {
	ctx, cancel := context.WithTimeout(context.Background(), otelShutdownTimeout)
	defer cancel()
	_ = c.terminate(ctx, false)
	return nil
}

// Shutdown shuts the client down gracefully, as the Node SDK's shutdown does, bounded
// by ctx like http.Server.Shutdown: it stops the reconnect loop, waits until the
// buffered observe reports and counters are written, stops the worker gauges, flushes
// and stops the telemetry exporters, cancels all pending calls with
// ErrNotConnected, and closes the socket with a normal-closure handshake.
//
// When ctx is done before those steps finish, the remaining work is cut short (the
// socket is closed at once, also when the engine never answers the close handshake)
// and ctx.Err() is returned; the client is shut down either way and nil means
// everything was delivered. A [Client.Close] called meanwhile cuts it short the same
// way, and Shutdown then returns context.Canceled. Like Close it does not send
// unregister frames. Shutdown is idempotent: a later Shutdown returns once the first
// shutdown has finished, or ctx.Err() if its own ctx ends first. The client leaves the
// clients of the process, as with Close.
func (c *Client) Shutdown(ctx context.Context) error {
	return c.terminate(ctx, true)
}

// terminate is Close (graceful false) and Shutdown (graceful true). Close bounds the
// observe flush to closeFlushTimeout and the telemetry flush to ctx; Shutdown bounds
// everything by ctx and closes the socket with a handshake.
func (c *Client) terminate(ctx context.Context, graceful bool) error {
	first := false
	var stop context.CancelFunc
	c.shutOnce.Do(func() {
		first = true
		if graceful {
			// A Close called while this Shutdown runs cancels ctx, which cuts every
			// remaining step short. Set inside Do, so a Close that loses the race sees it.
			ctx, stop = context.WithCancel(ctx)
			c.mu.Lock()
			c.shutForce = stop
			c.mu.Unlock()
		}
	})
	if !first {
		if !graceful {
			// Close keeps its "at once" contract: it cuts a running Shutdown short, then
			// waits for it to finish (http.Server.Close next to Shutdown).
			c.mu.Lock()
			force := c.shutForce
			c.mu.Unlock()
			if force != nil {
				force()
			}
			<-c.shutDone
			return nil
		}
		select {
		case <-c.shutDone:
			return nil
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	if stop != nil {
		defer stop()
	}
	defer close(c.shutDone)
	// CurrentClient and stream binding no longer give this client.
	removeLiveClient(c)
	c.mu.Lock()
	c.terminating = true
	c.stopSetup()
	removeMarker := c.removeMarker
	c.mu.Unlock()
	if removeMarker != nil {
		removeMarker()
	}

	// Last chance for buffered reports and counters to reach the engine. A writer
	// that does not drain (a peer that stopped reading) cannot hold the shutdown up:
	// closing shutdown unblocks the flush.
	flushCtx := ctx
	if !graceful {
		var cancel context.CancelFunc
		flushCtx, cancel = context.WithTimeout(ctx, closeFlushTimeout)
		defer cancel()
	}
	flushed := make(chan struct{})
	go func() {
		defer close(flushed)
		c.flushObserve(flushCtx)
	}()
	select {
	case <-flushed:
	case <-flushCtx.Done():
	}
	c.reporter.shutdown()
	c.stopTelemetry(ctx) // otel_client.go: stop the worker gauges, flush and stop exporters
	close(c.shutdown)
	c.lifeCancel()

	// Cancel all pending invocations.
	c.mu.Lock()
	c.discardHeldPolicyInvokesLocked(func(*orderedInvoke) bool { return true }, nil)
	c.discardOfflineCandidatesLocked(func(*orderedInvoke) bool { return true }, nil)
	c.offline = nil
	for id, ch := range c.pending {
		ch <- invocationOutcome{err: ErrNotConnected}
		delete(c.pending, id)
	}
	conn, connCancel := c.conn, c.connCancel
	writerDone, replayDone := c.writerDone, c.replayDone
	c.setStateLocked(StateDisconnected)
	c.mu.Unlock()

	if conn != nil {
		if graceful && ctx.Err() == nil {
			closed := make(chan struct{})
			go func() {
				defer close(closed)
				_ = conn.Close(websocket.StatusNormalClosure, "shutdown")
			}()
			select {
			case <-closed:
			case <-ctx.Done():
				// Out of time, or a Close cut the shutdown short. A peer that never
				// answers the close handshake keeps coder/websocket waiting up to its own
				// 5s, and CloseNow would only wait for that same handshake. Cancelling the
				// connection's context closes the connection under the pending read,
				// which ends the handshake at once.
				if connCancel != nil {
					connCancel()
				}
			}
		} else {
			_ = conn.CloseNow()
		}
	}
	if connCancel != nil {
		connCancel()
	}
	if writerDone != nil {
		<-writerDone
		<-replayDone
	}
	c.observeMu.Lock()
	c.mu.Lock()
	c.discardObserveFramesLocked(false)
	c.pendingUnobserve = nil
	clear(c.functionOrder)
	clear(c.publishedFunctions)
	clear(c.publicationByToken)
	clear(c.publicationByID)
	c.mu.Unlock()
	c.observeMu.Unlock()
	if graceful {
		return ctx.Err()
	}
	return nil
}
