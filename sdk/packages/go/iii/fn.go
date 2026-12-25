package iii

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"runtime"
	"strings"
	"sync"
)

// This file defines functions at package level with Fn: the definitions of the process,
// the id that Fn infers, and the name of the worker that it reads from iii.worker.yaml.

// FnDef is a function defined with [Fn] or [FnWithBound]. Every [Client] of the
// process registers it.
type FnDef struct {
	// ID is the function's id: [RegisterFunctionOptions].FunctionID, else the id that
	// Fn inferred.
	ID string

	// id is ID, kept from a change of the field.
	id string
	// cfg has the inferred schemas; each client builds its message from it.
	cfg     RegisterFunctionOptions
	bound   json.RawMessage
	handler Handler
}

// Fn defines a function of the process with a typed handler, and returns its
// definition. It takes the options of [Client.RegisterFunction], and sends the same
// registration: every [Client] made in the process registers the function when it is
// made, and a definition made while clients exist registers on each of them. So Fn can
// run before main makes the client:
//
//	func create(ctx context.Context, p CreateOrder) (*Order, error) { ... }
//
//	var _ = iii.Fn(create, iii.RegisterFunctionOptions{Description: "Create an order"})
//
// The id is FunctionID of the options, else the name of the worker, "::", and the name
// of the handler: create in the worker orders is orders::create. The name of the worker
// is the top-level name of the nearest iii.worker.yaml at or above the folder of the
// executable, else at or above the working folder, read once per process.
// III_WORKER_NAME does not change it. Each part of the id has only A-Z, a-z, 0-9, _
// and -. Set FunctionID for a function literal, a method value, an instance of a
// generic function, a process with no iii.worker.yaml, and a worker name with another
// character, such as a ".".
//
// The schemas are, in order: RequestFormat and ResponseFormat of the options, the
// schemas that [InferSchema] gives for Req and Resp, and the request and response of the
// function's entry in interface.json.
//
// Fn panics when the handler is nil, when it gets more than one options value, when it
// cannot infer the id and FunctionID is empty, when a format is not valid JSON, when a
// type has no JSON Schema, when the options set both TracePayloads and
// TracePayloadsWhen, and when the id is defined already or a live client registered it
// already.
func Fn[Req any, Resp any](handler TypedHandler[Req, Resp], opts ...RegisterFunctionOptions) *FnDef {
	return defineFn(handler, nil, opts)
}

// FnWithBound defines a function like [Fn] and snapshots a [NamedFnBound] or
// [InlineFnBound] for its routed call tree. It panics if the bound is nil or
// invalid. The function is withheld until the current engine connection
// advertises function policy support, and it never runs through local dispatch.
func FnWithBound[Req any, Resp any](handler TypedHandler[Req, Resp], bound FnBound, opts ...RegisterFunctionOptions) *FnDef {
	wire, err := snapshotFnBound(bound)
	if err != nil {
		panic(fmt.Errorf("iii: FnWithBound: invalid bound: %w", err))
	}
	return defineFn(handler, wire, opts)
}

func defineFn[Req any, Resp any](handler TypedHandler[Req, Resp], bound json.RawMessage, opts []RegisterFunctionOptions) *FnDef {
	def, err := newFnDef(handler, bound, opts)
	if err != nil {
		panic(err)
	}
	if err := def.define(); err != nil {
		panic(err)
	}
	return def
}

// newFnDef checks a definition and makes it, without adding it to the process.
func newFnDef[Req any, Resp any](handler TypedHandler[Req, Resp], bound json.RawMessage, opts []RegisterFunctionOptions) (*FnDef, error) {
	if handler == nil {
		return nil, errors.New("iii: Fn: handler is nil")
	}
	if len(opts) > 1 {
		return nil, fmt.Errorf("iii: Fn: expected at most one RegisterFunctionOptions, got %d", len(opts))
	}
	var cfg RegisterFunctionOptions
	if len(opts) == 1 {
		cfg = opts[0]
	}
	id := cfg.FunctionID
	if id == "" {
		var err error
		if id, err = inferFnID(funcName(handler), fnWorkerManifest); err != nil {
			return nil, err
		}
	} else if strings.TrimSpace(id) == "" {
		return nil, fmt.Errorf("iii: Fn(%q): FunctionID is blank", id)
	}
	cfg.FunctionID = id
	cfg, raw, err := typedFunction("Fn", id, handler, cfg)
	if err != nil {
		return nil, err
	}
	// A client made later builds its message from cfg: keep no buffer of the caller.
	cfg.Metadata = bytes.Clone(cfg.Metadata)
	cfg.RequestFormat = bytes.Clone(cfg.RequestFormat)
	cfg.ResponseFormat = bytes.Clone(cfg.ResponseFormat)
	cfg.ArgsFormat = bytes.Clone(cfg.ArgsFormat)
	if cfg.LocalDispatch != nil {
		local := *cfg.LocalDispatch
		cfg.LocalDispatch = &local
	}
	if cfg.Observable != nil {
		observable := *cfg.Observable
		cfg.Observable = &observable
	}
	if cfg.TracePayloads != nil {
		tracePayloads := *cfg.TracePayloads
		cfg.TracePayloads = &tracePayloads
	}
	// storeFunction refuses both options too, but there Fn can only log it.
	if _, err := tracePayloadsRule("Fn", id, cfg); err != nil {
		return nil, err
	}
	// Each client builds the message again; this one finds a bad format or size now.
	msg, err := registerFunctionMessage("Fn", id, cfg)
	if err != nil {
		return nil, err
	}
	msg.Bound = bound
	if _, err := prepareJSON(msg); err != nil {
		return nil, fmt.Errorf("iii: Fn(%q): %w", id, err)
	}
	return &FnDef{ID: id, id: id, cfg: cfg, bound: bound, handler: raw}, nil
}

// fnDefs are the definitions of the process, in order. mu also orders a client that
// joins the process against a definition that is added, so each pair registers once.
var fnDefs struct {
	mu   sync.Mutex
	list []*FnDef
}

// define adds the definition to the process and registers it on the live clients.
func (d *FnDef) define() error {
	fnDefs.mu.Lock()
	defer fnDefs.mu.Unlock()
	for _, other := range fnDefs.list {
		if other.id == d.id {
			return fmt.Errorf("iii: Fn(%q): function id already registered", d.id)
		}
	}
	clients := processClients()
	for _, c := range clients {
		c.mu.Lock()
		_, exists := c.functions[d.id]
		c.mu.Unlock()
		if exists {
			return fmt.Errorf("iii: Fn(%q): function id already registered", d.id)
		}
	}
	fnDefs.list = append(fnDefs.list, d)
	for _, c := range clients {
		d.registerOn(c)
	}
	return nil
}

// registerOn registers the definition on c. It fails only in a race with a registration
// call of the same id, which is logged.
func (d *FnDef) registerOn(c *Client) {
	msg, err := registerFunctionMessage("Fn", d.id, d.cfg)
	if err == nil {
		msg.Bound = d.bound
		_, err = c.storeFunction("Fn", d.id, msg, d.handler, d.cfg)
	}
	if err != nil {
		log.Print(err)
	}
}

// joinProcess makes c a client of the process and registers on it each definition.
func joinProcess(c *Client) {
	fnDefs.mu.Lock()
	defer fnDefs.mu.Unlock()
	addLiveClient(c)
	for _, d := range fnDefs.list {
		d.registerOn(c)
	}
}

// idPart is one part of a function id, between the "::".
var idPart = regexp.MustCompile(`^[A-Za-z0-9_-]+$`)

const setFunctionID = "set RegisterFunctionOptions.FunctionID"

// funcName is the name that the runtime gives the function of handler, as
// "example.com/orders.create"; "" when it has none.
func funcName(handler any) string {
	f := runtime.FuncForPC(reflect.ValueOf(handler).Pointer())
	if f == nil {
		return ""
	}
	return f.Name()
}

// handlerName is the name of the function as written: full without its package path.
// The text is why the name is not an id part.
func handlerName(full string) (string, string) {
	name := full[strings.LastIndex(full, "/")+1:]
	if i := strings.IndexByte(name, '.'); i >= 0 {
		name = name[i+1:]
	}
	switch {
	case full == "":
		return "", "has no name"
	case strings.HasSuffix(name, "-fm"):
		return "", fmt.Sprintf("is a method value (%s)", full)
	case strings.Contains(name, "["):
		return "", fmt.Sprintf("is an instance of a generic function (%s)", full)
	case strings.Contains(name, "."):
		return "", fmt.Sprintf("is a function literal (%s)", full)
	case !idPart.MatchString(name):
		return "", fmt.Sprintf("has the name %q, which is not a part of a function id ([A-Za-z0-9_-]+)", name)
	}
	return name, ""
}

// inferFnID is the id of a handler whose function is named full:
// "<worker name>::<handler name>".
func inferFnID(full string, manifest func() workerManifest) (string, error) {
	handler, why := handlerName(full)
	if why != "" {
		return "", fmt.Errorf("iii: Fn: the handler %s, so Fn cannot infer its id: %s", why, setFunctionID)
	}
	m := manifest()
	switch {
	case m.err != nil:
		return "", fmt.Errorf("iii: Fn(%s): %v, so Fn cannot infer the worker name: %s", handler, m.err, setFunctionID)
	case m.path == "":
		return "", fmt.Errorf("iii: Fn(%s): no %s at or above %s, so Fn cannot infer the worker name: %s",
			handler, workerFile, strings.Join(m.searched, " or "), setFunctionID)
	case m.name == "":
		return "", fmt.Errorf("iii: Fn(%s): %s has no top-level name, so Fn cannot infer the worker name: %s", handler, m.path, setFunctionID)
	case !idPart.MatchString(m.name):
		return "", fmt.Errorf("iii: Fn(%s): the worker name %q of %s is not a part of a function id ([A-Za-z0-9_-]+): %s",
			handler, m.name, m.path, setFunctionID)
	}
	return m.name + "::" + handler, nil
}

// workerManifest is the iii.worker.yaml that names the worker.
type workerManifest struct {
	// path is the file; "" when there is none.
	path string
	// name is its top-level name; "" when it has none.
	name string
	// searched are the folders where the search started.
	searched []string
	// err is a file that cannot be read.
	err error
}

// fnWorkerManifest gives the manifest of the process, found once: at or above the
// folder of the executable, else at or above the working folder. Tests replace it.
var fnWorkerManifest = sync.OnceValue(func() workerManifest {
	var starts []string
	if dir := programDir(); dir != "" {
		starts = append(starts, dir)
	}
	if dir, err := os.Getwd(); err == nil {
		starts = append(starts, dir)
	}
	return findWorkerManifest(starts...)
})

// findWorkerManifest reads the nearest iii.worker.yaml at or above each folder of
// starts, in order, and stops at the first one.
func findWorkerManifest(starts ...string) workerManifest {
	m := workerManifest{searched: starts}
	for _, start := range starts {
		for dir := start; ; {
			file := filepath.Join(dir, workerFile)
			if isFile(file) {
				m.path = file
				text, err := os.ReadFile(file)
				if err != nil {
					m.err = err
				} else {
					m.name = manifestName(text)
				}
				return m
			}
			parent := filepath.Dir(dir)
			if parent == dir {
				break
			}
			dir = parent
		}
	}
	return m
}

// manifestName is the value of the first top-level "name" key of a YAML manifest,
// when it is a plain or quoted scalar on the line of the key; "" else. It reads no
// other YAML: a nested name, a block scalar or a null value gives "".
func manifestName(text []byte) string {
	text = bytes.TrimPrefix(text, []byte("\xef\xbb\xbf"))
	for line := range strings.SplitSeq(string(text), "\n") {
		line = strings.TrimSuffix(line, "\r")
		rest, ok := strings.CutPrefix(line, "name")
		if !ok {
			continue
		}
		rest = strings.TrimLeft(rest, " \t")
		value, ok := strings.CutPrefix(rest, ":")
		if !ok || (value != "" && value[0] != ' ' && value[0] != '\t') {
			continue // another key, as "names:"
		}
		return yamlScalar(strings.Trim(value, " \t"))
	}
	return ""
}

// yamlScalar is the text of a plain or quoted scalar that may have a comment after it.
func yamlScalar(value string) string {
	if value == "" {
		return ""
	}
	var text, rest string
	switch value[0] {
	case '"':
		end := strings.IndexByte(value[1:], '"')
		if end < 0 || strings.Contains(value[1:end+1], `\`) {
			return "" // no end, or an escape: never an id part
		}
		text, rest = value[1:end+1], value[end+2:]
	case '\'':
		var b strings.Builder
		i := 1
		for ; i < len(value); i++ {
			if value[i] != '\'' {
				b.WriteByte(value[i])
				continue
			}
			if i+1 < len(value) && value[i+1] == '\'' {
				b.WriteByte('\'')
				i++
				continue
			}
			break
		}
		if i >= len(value) {
			return ""
		}
		text, rest = b.String(), value[i+1:]
	case '|', '>', '[', '{', '&', '*', '!', '%', '@', '`', '#':
		return "" // a block, a flow collection, an anchor, an alias, a tag, a comment
	default:
		text = value
		for i := 1; i < len(value); i++ {
			if value[i] == '#' && (value[i-1] == ' ' || value[i-1] == '\t') {
				text = value[:i]
				break
			}
		}
		text = strings.TrimRight(text, " \t")
		switch text {
		case "~", "null", "Null", "NULL":
			return ""
		}
		return text
	}
	rest = strings.TrimLeft(rest, " \t")
	if rest != "" && rest[0] != '#' {
		return "" // text after the closing quote
	}
	return text
}
