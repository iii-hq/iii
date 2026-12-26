package iii

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
)

type fnTestRequest struct {
	Item string `json:"item"`
}

type fnTestResponse struct {
	Total int `json:"total"`
}

func fnTestCreate(_ context.Context, req fnTestRequest) (fnTestResponse, error) {
	return fnTestResponse{Total: len(req.Item)}, nil
}

func fnTestOther(context.Context, fnTestRequest) (fnTestResponse, error) {
	return fnTestResponse{}, nil
}

func fnTestCafé(context.Context, fnTestRequest) (fnTestResponse, error) {
	return fnTestResponse{}, nil
}

func fnTestGeneric[T any](_ context.Context, req T) (T, error) { return req, nil }

type fnTestService struct{}

func (*fnTestService) Handle(context.Context, fnTestRequest) (fnTestResponse, error) {
	return fnTestResponse{}, nil
}

func (fnTestService) Get(context.Context, fnTestRequest) (fnTestResponse, error) {
	return fnTestResponse{}, nil
}

var fnTestPackageLiteral = func(context.Context, fnTestRequest) (fnTestResponse, error) {
	return fnTestResponse{}, nil
}

// isolateFns gives the test an empty list of definitions, no clients of the process
// (the clients that other tests did not close stay out), and the manifest of dir (""
// for none), and puts them back after it.
func isolateFns(t *testing.T, dir string) {
	t.Helper()
	fnDefs.mu.Lock()
	saved := fnDefs.list
	fnDefs.list = nil
	fnDefs.mu.Unlock()
	liveClients.mu.Lock()
	savedClients := liveClients.set
	liveClients.set = nil
	liveClients.mu.Unlock()
	savedManifest := fnWorkerManifest
	fnWorkerManifest = func() workerManifest {
		if dir == "" {
			return workerManifest{searched: []string{"/nowhere"}}
		}
		return findWorkerManifest(dir)
	}
	t.Cleanup(func() {
		fnDefs.mu.Lock()
		fnDefs.list = saved
		fnDefs.mu.Unlock()
		liveClients.mu.Lock()
		liveClients.set = savedClients
		liveClients.mu.Unlock()
		fnWorkerManifest = savedManifest
	})
}

// workerDir is a new folder with an iii.worker.yaml of the given text.
func workerDir(t *testing.T, manifest string) string {
	t.Helper()
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, workerFile), []byte(manifest), 0o644); err != nil {
		t.Fatal(err)
	}
	return dir
}

// fnPanic runs define and gives the error it panics with ("" for none).
func fnPanic(define func()) (message string) {
	defer func() {
		if r := recover(); r != nil {
			err, ok := r.(error)
			if !ok {
				message = "not an error"
				return
			}
			message = err.Error()
		}
	}()
	define()
	return ""
}

// registered is the message of id on c, or nil.
func registered(c *Client, id string) *RegisterFunctionMessage {
	c.mu.Lock()
	defer c.mu.Unlock()
	fn, ok := c.functions[id]
	if !ok {
		return nil
	}
	return fn.message
}

func TestFnInfersTheIDFromTheWorkerAndTheHandler(t *testing.T) {
	isolateFns(t, workerDir(t, "name: orders\n"))
	if def := Fn(fnTestCreate); def.ID != "orders::fnTestCreate" {
		t.Fatalf("id %q, want orders::fnTestCreate", def.ID)
	}
	if def := Fn(fnTestOther, RegisterFunctionOptions{Description: "other"}); def.ID != "orders::fnTestOther" {
		t.Fatalf("id %q, want orders::fnTestOther", def.ID)
	}
}

// Fn can still be assigned to a function value with its original signature.
var _ func(TypedHandler[fnTestRequest, fnTestResponse], ...RegisterFunctionOptions) *FnDef = Fn[fnTestRequest, fnTestResponse]

func TestFnAcceptsRegisterFunctionOptionsSlice(t *testing.T) {
	isolateFns(t, "")
	opts := []RegisterFunctionOptions{{FunctionID: "fntest::slice", Description: "expanded options"}}
	def := Fn(fnTestCreate, opts...)
	if def.ID != opts[0].FunctionID || def.cfg.Description != opts[0].Description {
		t.Fatalf("Fn did not apply the expanded options: %+v", def)
	}
}

func TestFnFunctionIDReplacesTheInferredID(t *testing.T) {
	isolateFns(t, workerDir(t, "name: orders\n"))
	if def := Fn(fnTestCreate, RegisterFunctionOptions{FunctionID: "billing::create"}); def.ID != "billing::create" {
		t.Fatalf("id %q, want billing::create", def.ID)
	}
	// A blank id is no id.
	if got := fnPanic(func() { Fn(fnTestOther, RegisterFunctionOptions{FunctionID: " "}) }); !strings.Contains(got, "FunctionID is blank") {
		t.Fatalf("panic %q", got)
	}
}

func TestFnKeepsNoBufferOfTheCaller(t *testing.T) {
	isolateFns(t, workerDir(t, "name: orders\n"))
	request := []byte(`{"type":"object"}`)
	metadata := []byte(`{"team":"a"}`)
	local := false
	observable := false
	def := Fn(fnTestCreate, RegisterFunctionOptions{RequestFormat: request, Metadata: metadata, LocalDispatch: &local, Observable: &observable})
	copy(request, []byte(`{"type":"string"}`))
	copy(metadata, []byte(`{"team":"b"}`))
	local = true
	observable = true
	if got := string(def.cfg.RequestFormat); got != `{"type":"object"}` {
		t.Fatalf("request format %s", got)
	}
	if got := string(def.cfg.Metadata); got != `{"team":"a"}` {
		t.Fatalf("metadata %s", got)
	}
	if *def.cfg.LocalDispatch {
		t.Fatal("local dispatch changed with the caller's variable")
	}
	if *def.cfg.Observable {
		t.Fatal("observable changed with the caller's variable")
	}
}

func TestFnRequiresFunctionID(t *testing.T) {
	literal := func(context.Context, fnTestRequest) (fnTestResponse, error) { return fnTestResponse{}, nil }
	for _, tc := range []struct {
		name     string
		manifest string // "" for no manifest
		define   func(...RegisterFunctionOptions) *FnDef
		want     string
	}{
		{"a function literal", "name: orders\n", func(o ...RegisterFunctionOptions) *FnDef { return Fn(literal, o...) }, "is a function literal"},
		{"a function literal at package level", "name: orders\n", func(o ...RegisterFunctionOptions) *FnDef { return Fn(fnTestPackageLiteral, o...) }, "is a function literal"},
		{"a method value", "name: orders\n", func(o ...RegisterFunctionOptions) *FnDef { return Fn((&fnTestService{}).Handle, o...) }, "is a method value"},
		{"a method value of a value receiver", "name: orders\n", func(o ...RegisterFunctionOptions) *FnDef { return Fn(fnTestService{}.Get, o...) }, "is a method value"},
		{"a generic function", "name: orders\n", func(o ...RegisterFunctionOptions) *FnDef { return Fn(fnTestGeneric[fnTestRequest], o...) }, "is an instance of a generic function"},
		{"a name that is not an id part", "name: orders\n", func(o ...RegisterFunctionOptions) *FnDef { return Fn(fnTestCafé, o...) }, `has the name "fnTestCafé"`},
		{"no manifest", "", func(o ...RegisterFunctionOptions) *FnDef { return Fn(fnTestCreate, o...) }, "no iii.worker.yaml at or above /nowhere"},
		{"a manifest with no name", "scripts:\n  start: ./orders\n", func(o ...RegisterFunctionOptions) *FnDef { return Fn(fnTestCreate, o...) }, "has no top-level name"},
		{"a worker name with a dot", "name: orders.v2\n", func(o ...RegisterFunctionOptions) *FnDef { return Fn(fnTestCreate, o...) }, `the worker name "orders.v2"`},
		{"a worker name with a space", "name: \"my orders\"\n", func(o ...RegisterFunctionOptions) *FnDef { return Fn(fnTestCreate, o...) }, `the worker name "my orders"`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := ""
			if tc.manifest != "" {
				dir = workerDir(t, tc.manifest)
			}
			isolateFns(t, dir)
			got := fnPanic(func() { tc.define() })
			if !strings.Contains(got, tc.want) || !strings.Contains(got, "set RegisterFunctionOptions.FunctionID") {
				t.Fatalf("panic %q, want %q and the advice", got, tc.want)
			}
			// FunctionID defines it.
			if def := tc.define(RegisterFunctionOptions{FunctionID: "fntest::required"}); def.ID != "fntest::required" {
				t.Fatalf("id %q", def.ID)
			}
		})
	}
}

func TestFnPanicsOnABadDefinition(t *testing.T) {
	isolateFns(t, workerDir(t, "name: orders\n"))
	for _, tc := range []struct {
		name   string
		define func()
		want   string
	}{
		{"a nil handler", func() { Fn[fnTestRequest, fnTestResponse](nil) }, "handler is nil"},
		{"two options", func() { Fn(fnTestCreate, RegisterFunctionOptions{}, RegisterFunctionOptions{}) }, "at most one RegisterFunctionOptions, got 2"},
		{"a format that is not JSON", func() {
			Fn(fnTestCreate, RegisterFunctionOptions{RequestFormat: json.RawMessage(`{`)})
		}, "RequestFormat must contain valid JSON"},
		{"a type with no schema", func() {
			Fn(func(context.Context, chan int) (fnTestResponse, error) { return fnTestResponse{}, nil },
				RegisterFunctionOptions{FunctionID: "fntest::chan"})
		}, `Fn("fntest::chan"): request schema`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := fnPanic(tc.define); !strings.Contains(got, tc.want) {
				t.Fatalf("panic %q, want %q", got, tc.want)
			}
		})
	}
	fnDefs.mu.Lock()
	defer fnDefs.mu.Unlock()
	if len(fnDefs.list) != 0 {
		t.Fatalf("a bad definition stays in the process: %d", len(fnDefs.list))
	}
}

func TestFnHandlerName(t *testing.T) {
	for full, want := range map[string]string{
		"main.create":                           "create",
		"example.com/orders.create":             "create",
		"example.com/my%2eorders.create":        "create",
		"main.main.func1":                       "",
		"main.glob..func1":                      "",
		"main.(*Service).Create-fm":             "",
		"main.handle[...]":                      "",
		"":                                      "",
		"example.com/v2/orders.CreateOrder2024": "CreateOrder2024",
	} {
		got, why := handlerName(full)
		if got != want || (want == "") == (why == "") {
			t.Errorf("handlerName(%q) = %q, %q; want %q", full, got, why, want)
		}
	}
}

func TestManifestName(t *testing.T) {
	for _, tc := range []struct {
		name, text, want string
	}{
		{"plain", "name: orders\nscripts:\n  start: ./orders\n", "orders"},
		{"double quotes", "name: \"orders\"\n", "orders"},
		{"single quotes", "name: 'orders'\n", "orders"},
		{"a quote in single quotes", "name: 'it''s'\n", "it's"},
		{"a comment after a plain name", "name: orders # the worker\n", "orders"},
		{"a comment after a quoted name", "name: \"orders\"  # the worker\n", "orders"},
		{"a # in a plain name", "name: orders#1\n", "orders#1"},
		{"spaces around", "name  :   orders   \n", "orders"},
		{"CRLF", "name: orders\r\nversion: 1\r\n", "orders"},
		{"a byte order mark", "\xef\xbb\xbfname: orders\n", "orders"},
		{"after other keys", "# the worker\nversion: 1.2.0\nname: orders\n", "orders"},
		{"a nested name is not taken", "dependencies:\n  name: pricing\nname: orders\n", "orders"},
		{"only a nested name", "dependencies:\n  name: pricing\n", ""},
		{"a name in a block scalar", "description: |\n  name: pricing\n", ""},
		{"another key", "names: orders\nnamespace: shop\n", ""},
		{"no space after the colon", "name:orders\n", ""},
		{"a block scalar", "name: |\n  orders\n", ""},
		{"a mapping", "name:\n  first: orders\n", ""},
		{"a flow sequence", "name: [orders]\n", ""},
		{"null", "name: ~\n", ""},
		{"an unclosed quote", "name: \"orders\n", ""},
		{"text after the quote", "name: \"orders\" shop\n", ""},
		{"an escape", "name: \"or\\x64ers\"\n", ""},
		{"the first name wins", "name: orders\nname: other\n", "orders"},
		{"a name with a dot", "name: orders.v2\n", "orders.v2"},
		{"empty", "", ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := manifestName([]byte(tc.text)); got != tc.want {
				t.Fatalf("manifestName(%q) = %q, want %q", tc.text, got, tc.want)
			}
		})
	}
}

func TestFindWorkerManifest(t *testing.T) {
	root := t.TempDir()
	worker := filepath.Join(root, "workers", "orders")
	deep := filepath.Join(worker, "cmd", "orders")
	other := filepath.Join(root, "other")
	for _, dir := range []string{deep, other} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(worker, workerFile), []byte("name: orders\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// At or above the first folder.
	if m := findWorkerManifest(deep, other); m.name != "orders" || m.path != filepath.Join(worker, workerFile) {
		t.Fatalf("from deep: %+v", m)
	}
	// The second folder when the first has none.
	if m := findWorkerManifest(other, deep); m.name != "orders" {
		t.Fatalf("from other, then deep: %+v", m)
	}
	// None.
	if m := findWorkerManifest(other); m.path != "" || m.err != nil {
		t.Fatalf("from other: %+v", m)
	}
	// The nearest one: a manifest below the other.
	inner := filepath.Join(worker, "cmd")
	if err := os.WriteFile(filepath.Join(inner, workerFile), []byte("name: 'inner'\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if m := findWorkerManifest(deep); m.name != "inner" {
		t.Fatalf("nearest: %+v", m)
	}
}

// The definitions made before a client are registered by it when it is made, with
// the schemas of the types; a client made later registers them too.
func TestFnRegistersOnEachClientMadeLater(t *testing.T) {
	isolateFns(t, workerDir(t, "name: fntest\n"))
	def := Fn(fnTestCreate, RegisterFunctionOptions{Description: "Create an order"})

	m := newMockEngine(t)
	first := connectClient(t, m)
	frame := waitFrame(t, m, MsgRegisterFunction, def.ID)
	var got struct {
		Description    string          `json:"description"`
		RequestFormat  json.RawMessage `json:"request_format"`
		ResponseFormat json.RawMessage `json:"response_format"`
	}
	raw, _ := json.Marshal(frame)
	if err := json.Unmarshal(raw, &got); err != nil {
		t.Fatal(err)
	}
	request, _ := InferSchema[fnTestRequest]()
	response, _ := InferSchema[fnTestResponse]()
	if got.Description != "Create an order" || !sameJSON(t, got.RequestFormat, request) || !sameJSON(t, got.ResponseFormat, response) {
		t.Fatalf("frame %s", raw)
	}

	second := New("ws://127.0.0.1:0")
	defer second.Close()
	if registered(second, def.ID) == nil {
		t.Fatal("a client made later does not register the definition")
	}
	if registered(first, def.ID) == registered(second, def.ID) {
		t.Fatal("two clients share one message")
	}
}

// A definition made while clients exist registers on each of them, at once on a
// connected one; a closed client does not get it.
func TestFnRegistersOnTheLiveClients(t *testing.T) {
	isolateFns(t, "")
	m := newMockEngine(t)
	connected := connectClient(t, m)
	idle := New("ws://127.0.0.1:0")
	defer idle.Close()
	closed := New("ws://127.0.0.1:0")
	_ = closed.Close()

	def := Fn(fnTestCreate, RegisterFunctionOptions{FunctionID: "fntest::live"})
	waitFrame(t, m, MsgRegisterFunction, def.ID)
	if registered(idle, def.ID) == nil {
		t.Fatal("a client that is not connected does not register the definition")
	}
	if registered(closed, def.ID) != nil {
		t.Fatal("a closed client registers the definition")
	}
	if registered(connected, def.ID) == nil {
		t.Fatal("the connected client does not keep the definition")
	}
}

// The handler of a definition runs with the typed request.
func TestFnHandlerRuns(t *testing.T) {
	isolateFns(t, "")
	m := newMockEngine(t)
	m.onReceive = func(conn *websocket.Conn, msg map[string]json.RawMessage) {
		if messageType(msg) == string(MsgRegisterFunction) && messageID(msg) == "fntest::run" {
			id := mustUUID(t, "33333333-3333-3333-3333-333333333333")
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
			defer cancel()
			_ = m.send(ctx, conn, &InvokeFunctionMessage{InvocationID: &id, FunctionID: "fntest::run", Data: json.RawMessage(`{"item":"abc"}`)})
		}
	}
	Fn(fnTestCreate, RegisterFunctionOptions{FunctionID: "fntest::run"})
	connectClient(t, m)
	got := m.waitFor(func(msgs []map[string]json.RawMessage) bool {
		return firstOfType(msgs, string(MsgInvocationResult)) != nil
	}, 3*time.Second)
	res := firstOfType(got, string(MsgInvocationResult))
	if res == nil || string(res["result"]) != `{"total":3}` {
		t.Fatalf("result %v", res)
	}
}

func TestFnDuplicateID(t *testing.T) {
	isolateFns(t, workerDir(t, "name: fntest\n"))
	Fn(fnTestCreate)

	// Two definitions.
	if got := fnPanic(func() { Fn(fnTestOther, RegisterFunctionOptions{FunctionID: "fntest::fnTestCreate"}) }); got != `iii: Fn("fntest::fnTestCreate"): function id already registered` {
		t.Fatalf("panic %q", got)
	}

	// A definition, then a registration call.
	c := New("ws://127.0.0.1:0")
	defer c.Close()
	if _, err := c.RegisterFunction("fntest::fnTestCreate", noopHandler); err == nil || !strings.Contains(err.Error(), "function id already registered") {
		t.Fatalf("RegisterFunction: %v", err)
	}

	// A registration call, then a definition.
	if _, err := c.RegisterFunction("fntest::called", noopHandler); err != nil {
		t.Fatal(err)
	}
	if got := fnPanic(func() { Fn(fnTestOther, RegisterFunctionOptions{FunctionID: "fntest::called"}) }); got != `iii: Fn("fntest::called"): function id already registered` {
		t.Fatalf("panic %q", got)
	}
	fnDefs.mu.Lock()
	n := len(fnDefs.list)
	fnDefs.mu.Unlock()
	if n != 1 {
		t.Fatalf("%d definitions, want 1", n)
	}
}

// RegisterFunction takes FunctionID only when it is its id.
func TestRegisterFunctionFunctionID(t *testing.T) {
	c := New("ws://127.0.0.1:0")
	defer c.Close()
	if _, err := c.RegisterFunction("fntest::same", noopHandler, RegisterFunctionOptions{FunctionID: "fntest::same"}); err != nil {
		t.Fatal(err)
	}
	_, err := c.RegisterFunction("fntest::one", noopHandler, RegisterFunctionOptions{FunctionID: "fntest::two"})
	if err == nil || err.Error() != `iii: RegisterFunction("fntest::one"): FunctionID "fntest::two" is not the id` {
		t.Fatalf("RegisterFunction: %v", err)
	}
	_, err = RegisterFunctionTyped(c, "fntest::typed", fnTestCreate, RegisterFunctionOptions{FunctionID: "fntest::other"})
	if err == nil || !strings.Contains(err.Error(), "is not the id") {
		t.Fatalf("RegisterFunctionTyped: %v", err)
	}
}

// The schemas of a registration: the options, then the types, then interface.json.
func TestRegistrationSchemaOrder(t *testing.T) {
	isolateFns(t, "")
	file := filepath.Join(t.TempDir(), "interface.json")
	text := `{"functions": [
		{"id": "fntest::fn", "request": {"title": "file request"}, "response": {"title": "file response"}},
		{"id": "fntest::fn-option", "request": {"title": "file request"}, "response": {"title": "file response"}},
		{"id": "fntest::plain", "request": {"title": "file request"}, "response": {"title": "file response"}},
		{"id": "fntest::plain-option", "request": {"title": "file request"}, "response": {"title": "file response"}},
		{"id": "fntest::typed", "request": {"title": "file request"}, "response": {"title": "file response"}},
		{"id": "fntest::null", "request": null}
	]}`
	if err := os.WriteFile(file, []byte(text), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv(interfaceEnv, file)
	option := json.RawMessage(`{"title":"option"}`)
	request, _ := InferSchema[fnTestRequest]()
	response, _ := InferSchema[fnTestResponse]()
	fileRequest := json.RawMessage(`{"title":"file request"}`)
	fileResponse := json.RawMessage(`{"title":"file response"}`)

	Fn(fnTestCreate, RegisterFunctionOptions{FunctionID: "fntest::fn"})
	Fn(fnTestCreate, RegisterFunctionOptions{FunctionID: "fntest::fn-option", RequestFormat: option})
	c := New("ws://127.0.0.1:0")
	defer c.Close()
	if _, err := c.RegisterFunction("fntest::plain", noopHandler); err != nil {
		t.Fatal(err)
	}
	if _, err := c.RegisterFunction("fntest::plain-option", noopHandler, RegisterFunctionOptions{ResponseFormat: option}); err != nil {
		t.Fatal(err)
	}
	if _, err := RegisterFunctionTyped(c, "fntest::typed", fnTestCreate); err != nil {
		t.Fatal(err)
	}
	if _, err := c.RegisterFunction("fntest::null", noopHandler); err != nil {
		t.Fatal(err)
	}

	for _, tc := range []struct {
		id                string
		request, response json.RawMessage
	}{
		{"fntest::fn", request, response},
		{"fntest::fn-option", option, response},
		{"fntest::plain", fileRequest, fileResponse},
		{"fntest::plain-option", fileRequest, option},
		{"fntest::typed", request, response},
		{"fntest::null", nil, nil},
	} {
		msg := registered(c, tc.id)
		if msg == nil {
			t.Fatalf("%s is not registered", tc.id)
		}
		for _, f := range []struct {
			name      string
			got, want json.RawMessage
		}{{"request", msg.RequestFormat, tc.request}, {"response", msg.ResponseFormat, tc.response}} {
			if f.want == nil {
				if f.got != nil {
					t.Errorf("%s: %s %s, want none", tc.id, f.name, f.got)
				}
			} else if f.got == nil || !sameJSON(t, f.got, f.want) {
				t.Errorf("%s: %s %s, want %s", tc.id, f.name, f.got, f.want)
			}
		}
	}
}

// A definition at package level runs in init, before any client: see fnInitList.
func TestFnAtPackageLevel(t *testing.T) {
	if len(fnInitList) != 1 || fnInitList[0] != fnInitDef || fnInitDef.ID != "fntest::init" {
		t.Fatalf("package init defined %v", fnInitList)
	}
	isolateFns(t, "")
	fnDefs.mu.Lock()
	fnDefs.list = append(fnDefs.list, fnInitList...)
	fnDefs.mu.Unlock()
	c := New("ws://127.0.0.1:0")
	defer c.Close()
	if registered(c, "fntest::init") == nil {
		t.Fatal("the client does not register the definition of package init")
	}
}

var fnInitDef = Fn(fnTestCreate, RegisterFunctionOptions{FunctionID: "fntest::init"})

// fnInitList is the list of definitions as package init left it. init empties the
// list, so the clients of the other tests do not register fnInitDef.
var fnInitList []*FnDef

func init() {
	fnDefs.mu.Lock()
	fnInitList, fnDefs.list = fnDefs.list, nil
	fnDefs.mu.Unlock()
}
