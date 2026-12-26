package iii

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/google/uuid"
)

// On each connection the registrations go out first, at the engine's hello
// (workerregistered); the calls and observes made before follow in their order.

// startOrder lists a connection's registrations, observes and calls as they arrived.
func startOrder(frames []map[string]json.RawMessage) []string {
	var out []string
	for _, f := range frames {
		switch kind := messageType(f); kind {
		case string(MsgRegisterFunction), string(MsgObserve), string(MsgUnobserve):
			out = append(out, strings.TrimSuffix(kind, "function")+" "+messageID(f))
		case string(MsgInvokeFunction):
			if stringField(f, "function_id") != FnRegisterWorker {
				out = append(out, "call "+string(f["data"]))
			}
		}
	}
	return out
}

func (g *helloGate) assertOrder(t *testing.T, i int, want ...string) {
	t.Helper()
	g.waitOn(t, i, "the frames", func(f []map[string]json.RawMessage) bool { return len(startOrder(f)) >= len(want) })
	if got := startOrder(g.m.framesOn(i)); !slices.Equal(got, want) {
		t.Fatalf("connection %d: order\n %v\nwant\n %v", i, got, want)
	}
}

// assertQuiet: nothing but the handshake reached the engine on connection i.
func (g *helloGate) assertQuiet(t *testing.T, i int) {
	t.Helper()
	g.waitOn(t, i, "worker metadata", func(f []map[string]json.RawMessage) bool { return indexOfFunctionID(f, FnRegisterWorker) >= 0 })
	time.Sleep(50 * time.Millisecond)
	if got := startOrder(g.m.framesOn(i)); len(got) != 0 {
		t.Fatalf("connection %d: %v before the hello", i, got)
	}
}

func startOrderClient(t *testing.T, g *helloGate, opts ...Option) (*Client, context.Context) {
	t.Helper()
	opts = append([]Option{WithReconnectConfig(ReconnectConfig{InitialDelay: 50 * time.Millisecond, MaxDelay: 50 * time.Millisecond, BackoffMultiplier: 1, MaxRetries: -1})}, opts...)
	c := New(g.m.url, opts...)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	t.Cleanup(func() { _ = c.Close(); cancel() })
	return c, ctx
}

func voidCall(t *testing.T, c *Client, id string, payload int, opts ...func(*CallRequest)) {
	t.Helper()
	req := CallRequest{FunctionID: id, Action: VoidAction(), Payload: json.RawMessage(fmt.Sprint(payload))}
	for _, opt := range opts {
		opt(&req)
	}
	if _, err := c.Call(context.Background(), req); err != nil {
		t.Fatal(err)
	}
}

func observeAs(t *testing.T, c *Client, id string) *ObserverHandle {
	t.Helper()
	h, err := c.Observe(Source{FunctionID: "other::run"}, "me::cb", ObserverOptions{ID: id})
	if err != nil {
		t.Fatal(err)
	}
	return h
}

func TestWhatWasMadeBeforeTheHelloFollowsTheRegistrations(t *testing.T) {
	g := newHelloGate(t)
	c, ctx := startOrderClient(t, g)
	registerPolicyOrderHost(t, c, "me::cb")
	registerPolicyOrderHost(t, c, "me::private", RegisterFunctionOptions{Private: true})
	registerPolicyOrderHost(t, c, "me::marked", RegisterFunctionOptions{RequestFormat: json.RawMessage(`{"type":"string","x-iii-function-ref":true}`)})
	voidCall(t, c, "other::run", 1)
	observeAs(t, c, "o1")
	voidCall(t, c, "me::cb", 2)
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	voidCall(t, c, "other::run", 3)
	voidCall(t, c, "other::run", 4, func(r *CallRequest) { r.Namespace = "elsewhere" })
	observeAs(t, c, "o2")
	awaited := make(chan error, 1)
	go func() {
		_, err := c.Call(ctx, CallRequest{FunctionID: "other::run", Payload: json.RawMessage(`5`)})
		awaited <- err
	}()
	waitUntil(t, "the awaited call", func() bool { c.mu.Lock(); defer c.mu.Unlock(); return len(c.offline) == 5 })
	voidCall(t, c, "me::private", 6)
	registerPolicyOrderHost(t, c, "me::late")
	g.assertQuiet(t, 0)

	g.hello(t, conn, []string{FeatureObserveV1, FeatureObserveV2, featureFXPublication, featureFXFunctionPolicy})
	g.assertOrder(t, 0,
		"register me::cb", "register me::late", "register me::marked", "register me::private",
		"call 1", "observe o1", "call 2", "call 3", "call 4", "observe o2", "call 5", "call 6")
	if err := <-awaited; err != nil {
		t.Fatal(err)
	}
}

func TestWhatWasMadeWhileDisconnectedFollowsTheReplay(t *testing.T) {
	g := newHelloGate(t)
	c, ctx := startOrderClient(t, g)
	features := []string{FeatureObserveV1, FeatureObserveV2}
	registerPolicyOrderHost(t, c, "me::cb")
	observeAs(t, c, "kept")
	gone := observeAs(t, c, "again")
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	g.hello(t, g.next(t), features)
	g.assertOrder(t, 0, "register me::cb", "observe kept", "observe again")

	g.m.closeActiveConnection()
	waitUntil(t, "the disconnect", func() bool { return c.ConnectionState() != StateConnected })
	voidCall(t, c, "other::run", 1)
	if err := gone.Dispose(ctx); err != nil {
		t.Fatal(err)
	}
	observeAs(t, c, "again")
	conn := g.next(t)
	voidCall(t, c, "other::run", 2)
	g.assertQuiet(t, 1)
	g.hello(t, conn, features)
	g.assertOrder(t, 1, "register me::cb", "unobserve again", "observe kept", "call 1", "observe again", "call 2")
}

// A call that an earlier connection did not write goes out before the calls made
// after it, also when the hello comes before the writer takes it.
func TestUnwrittenCallPrecedesLaterCallsAtTheHello(t *testing.T) {
	for _, taken := range []bool{false, true} {
		t.Run(fmt.Sprintf("taken=%v", taken), func(t *testing.T) {
			m := newMockEngine(t)
			g := &helloGate{m: m}
			c, ctx := startOrderClient(t, g)
			conn, _, err := websocket.Dial(ctx, m.url, nil)
			if err != nil {
				t.Fatal(err)
			}
			defer func() { _ = conn.CloseNow() }()
			registerPolicyOrderHost(t, c, "me::cb")
			c.mu.Lock()
			c.epoch = 1
			c.mu.Unlock()
			unwritten := staleCall(t, c, "other::run", `1`, 0)
			if !taken {
				c.outbound <- unwritten
			}
			voidCall(t, c, "other::run", 2)
			observeAs(t, c, "o1")
			voidCall(t, c, "other::run", 3)
			c.mu.Lock()
			c.epoch, c.state = 2, StateConnected
			c.mu.Unlock()
			c.onWorkerRegistered(&WorkerRegisteredMessage{Features: []string{FeatureObserveV1}})
			if taken && !c.holdForRegistration(2, unwritten) {
				c.outbound <- unwritten
			}
			writeCtx, stop := context.WithCancel(ctx)
			done := make(chan struct{})
			go c.writeLoop(writeCtx, conn, make(chan []byte), nil, 2, done)
			defer func() { stop(); <-done }()
			g.assertOrder(t, 0, "register me::cb", "call 1", "call 2", "observe o1", "call 3")
		})
	}
}

// A call made right after the hello does not pass the registrations and observes.
func TestCallMadeWithTheHelloFollowsTheRegistrations(t *testing.T) {
	g := newHelloGate(t)
	c, ctx := startOrderClient(t, g)
	want := make([]string, 0, 41)
	for i := range 20 {
		id := fmt.Sprintf("me::%02d", i)
		registerPolicyOrderHost(t, c, id, RegisterFunctionOptions{Private: i%2 == 0})
		want = append(want, "register "+id)
	}
	for i := range 20 {
		observeAs(t, c, fmt.Sprint("o", i))
		want = append(want, fmt.Sprint("observe o", i))
	}
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	defer time.AfterFunc(200*time.Millisecond, parkPolicyOrderPump(t, c)).Stop()
	g.hello(t, conn, []string{FeatureObserveV1, FeatureObserveV2})
	waitUntil(t, "WorkerRegistered applied", c.registeredNow)
	voidCall(t, c, "other::run", 1)
	g.assertOrder(t, 0, append(want, "call 1")...)
}

func TestWaitForTheHelloCountsInTheTimeout(t *testing.T) {
	g := newHelloGate(t)
	c, ctx := startOrderClient(t, g)
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	begun := time.Now()
	for _, namespace := range []string{"", "elsewhere"} {
		if _, err := c.Call(ctx, CallRequest{FunctionID: "other::run", Namespace: namespace, Payload: json.RawMessage(`1`), Timeout: 50 * time.Millisecond}); err == nil {
			t.Fatal("the call did not time out")
		}
	}
	if waited := time.Since(begun); waited > 2*time.Second {
		t.Fatalf("the calls waited %v", waited)
	}
	g.assertQuiet(t, 0)
	// The calls whose caller left do not go out late.
	g.hello(t, conn, nil)
	voidCall(t, c, "other::run", 2)
	g.assertOrder(t, 0, "call 2")
}

// A fire-and-forget call returned to its caller already: to a function of another
// worker it waits for the connection as long as it takes. No limit of calls.
func TestVoidCallsBeforeTheConnectionHaveNoLimit(t *testing.T) {
	g := newHelloGate(t)
	c, ctx := startOrderClient(t, g)
	registerPolicyOrderHost(t, c, "me::cb")
	want := []string{"register me::cb"}
	for i := range 2 * maxOrderedInvokes {
		if i%2 == 0 {
			voidCall(t, c, "me::cb", i)
		} else {
			voidCall(t, c, "other::run", i, func(r *CallRequest) { r.Timeout = time.Millisecond })
		}
		want = append(want, fmt.Sprint("call ", i))
	}
	time.Sleep(50 * time.Millisecond)
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	g.assertQuiet(t, 0)
	g.hello(t, conn, nil)
	g.assertOrder(t, 0, want...)
}

// A call through an observer waits too, but it belongs to its connection: when that
// one ends before the hello, the call does not go out on the next.
func TestObserverCallsFollowTheRegistrationsOfTheirConnection(t *testing.T) {
	g := newHelloGate(t)
	c, ctx := startOrderClient(t, g)
	registerPolicyOrderHost(t, c, "me::cb")
	kept := &Observer{id: "kept", target: "other::cb", owner: &functionObservers{}}
	through := func(r *CallRequest) { r.FunctionID, r.Observer = "", kept }
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	g.next(t)
	voidCall(t, c, "other::run", 1)
	voidCall(t, c, "", 2, through)
	awaited := make(chan error, 1)
	go func() {
		_, err := c.Call(ctx, CallRequest{Observer: kept, Payload: json.RawMessage(`3`)})
		awaited <- err
	}()
	waitUntil(t, "the calls to wait", func() bool { c.mu.Lock(); defer c.mu.Unlock(); return len(c.offline) == 3 })
	g.assertQuiet(t, 0)
	g.m.closeActiveConnection()
	select {
	case err := <-awaited:
		if !errors.Is(err, ErrNotConnected) {
			t.Fatalf("the call through the observer ended with %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("the call through the observer outlived its connection")
	}
	conn := g.next(t)
	waitUntil(t, "the second connection", func() bool { return c.ConnectionState() == StateConnected })
	voidCall(t, c, "", 4, through)
	voidCall(t, c, "other::run", 5)
	g.assertQuiet(t, 1)
	g.hello(t, conn, nil)
	g.assertOrder(t, 1, "register me::cb", "call 1", "call 4", "call 5")
}

func TestCallsGoOutWithoutAHelloAfterAWhile(t *testing.T) {
	g := newHelloGate(t)
	c, ctx := startOrderClient(t, g)
	c.helloDelay = 200 * time.Millisecond
	registerPolicyOrderHost(t, c, "me::cb")
	observeAs(t, c, "o1")
	voidCall(t, c, "other::run", 1)
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	voidCall(t, c, "me::cb", 2)
	g.assertQuiet(t, 0)
	if _, err := c.Call(ctx, CallRequest{FunctionID: "other::run", Payload: json.RawMessage(`3`)}); err != nil {
		t.Fatal(err)
	}
	begun := time.Now()
	if _, err := c.Call(ctx, CallRequest{FunctionID: "me::cb", Payload: json.RawMessage(`4`)}); err != nil {
		t.Fatal(err)
	}
	if waited := time.Since(begun); waited > 150*time.Millisecond {
		t.Fatalf("a call waited %v after the others went out", waited)
	}
	g.assertOrder(t, 0, "call 1", "call 2", "call 3", "call 4")
	// The rest follows when the hello comes.
	g.hello(t, conn, []string{FeatureObserveV1})
	g.assertOrder(t, 0, "call 1", "call 2", "call 3", "call 4", "register me::cb", "observe o1")
}

func TestShutdownSendsTheVoidCallsThatWaitForTheHello(t *testing.T) {
	for name, stop := range map[string]func(*Client, context.Context) error{
		"Shutdown": (*Client).Shutdown,
		"Close":    func(c *Client, _ context.Context) error { return c.Close() },
	} {
		t.Run(name, func(t *testing.T) {
			g := newHelloGate(t)
			c, ctx := startOrderClient(t, g)
			if err := c.Connect(ctx); err != nil {
				t.Fatal(err)
			}
			g.next(t)
			for i := range 10 {
				voidCall(t, c, "other::run", i)
			}
			awaited := make(chan error, 1)
			go func() {
				_, err := c.Call(ctx, CallRequest{FunctionID: "other::never", Namespace: "elsewhere", Payload: json.RawMessage(`10`)})
				awaited <- err
			}()
			waitUntil(t, "the awaited call", func() bool { c.mu.Lock(); defer c.mu.Unlock(); return len(c.offline) == 11 })
			g.m.mu.Lock()
			g.m.onReceive = nil // no answer
			g.m.mu.Unlock()
			if err := stop(c, ctx); err != nil {
				t.Fatal(err)
			}
			if err := <-awaited; err == nil {
				t.Fatal("the awaited call returned no error")
			}
			want := make([]string, 11)
			for i := range want {
				want[i] = fmt.Sprint("call ", i)
			}
			g.assertOrder(t, 0, want...)
		})
	}
}

// After the hello a registration goes out before the calls made after it, also
// the registration of a function that needs observe.v2.
func TestRegistrationPrecedesLaterCallsToOthers(t *testing.T) {
	g := newHelloGate(t)
	c, ctx := startOrderClient(t, g)
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	g.hello(t, g.next(t), []string{FeatureObserveV1, FeatureObserveV2})
	waitUntil(t, "WorkerRegistered applied", c.registeredNow)
	resume := parkPolicyOrderPump(t, c)
	registerPolicyOrderHost(t, c, "me::private", RegisterFunctionOptions{Private: true})
	voidCall(t, c, "other::run", 1)
	registerPolicyOrderHost(t, c, "me::args", RegisterFunctionOptions{ArgsFormat: json.RawMessage(`{"type":"object"}`)})
	voidCall(t, c, "other::run", 2)
	g.waitOn(t, 0, "the calls", func(f []map[string]json.RawMessage) bool { return callsTo(f, "other::run") == 2 })
	resume()
	g.assertOrder(t, 0, "register me::private", "call 1", "register me::args", "call 2")
}

// Handlers and state listeners can call while the worker starts.
func TestHandlersAndListenersCallAtTheStart(t *testing.T) {
	g := newHelloGate(t)
	c, ctx := startOrderClient(t, g)
	done := make(chan error, 2)
	call := func(payload string) {
		_, err := c.Call(ctx, CallRequest{FunctionID: "other::run", Payload: json.RawMessage(payload)})
		done <- err
	}
	if _, err := c.RegisterFunction("me::cb", func(context.Context, json.RawMessage) (any, error) {
		call(`"handler"`)
		return nil, nil
	}); err != nil {
		t.Fatal(err)
	}
	h := observeAs(t, c, "o1")
	h.OnStateChange(func(ObserverState, *ObserveReason) { call(`"listener"`) })
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	// Without observe.v1 the hello itself changes the state of the observer.
	g.hello(t, conn, nil)
	id := uuid.New()
	if err := g.m.send(ctx, conn, &InvokeFunctionMessage{InvocationID: &id, FunctionID: "me::cb", Data: json.RawMessage(`null`)}); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		select {
		case err := <-done:
			if err != nil {
				t.Fatal(err)
			}
		case <-ctx.Done():
			t.Fatal("a call made at the start did not return")
		}
	}
}

// A call with a stream made while the worker is not connected waits for the
// connection.
func TestStreamCallWaitsForTheConnection(t *testing.T) {
	g := newHelloGate(t)
	relay := newPipeRelay()
	answer := func(conn *websocket.Conn, msg map[string]json.RawMessage, result any) {
		data, _ := json.Marshal(result)
		_ = g.m.send(context.Background(), conn, &InvocationResultMessage{InvocationID: uuid.MustParse(stringField(msg, "invocation_id")), Result: data})
	}
	run := make(chan map[string]json.RawMessage, 1)
	g.m.mu.Lock()
	g.m.channels = relay
	g.m.onReceive = func(conn *websocket.Conn, msg map[string]json.RawMessage) {
		switch stringField(msg, "function_id") {
		case FnCreateChannel:
			writer, reader := relay.create()
			answer(conn, msg, map[string]StreamChannelRef{"writer": writer, "reader": reader})
		case "other::run":
			run <- msg
		}
	}
	g.m.mu.Unlock()
	c, ctx := startOrderClient(t, g)
	payload, err := json.Marshal(map[string]any{"rows": InputStreamFromBytes([]byte("rows"))})
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() {
		_, err := c.Call(ctx, CallRequest{FunctionID: "other::run", Payload: payload})
		done <- err
	}()
	select {
	case err := <-done:
		t.Fatalf("the call ended before the connection: %v", err)
	case <-time.After(100 * time.Millisecond):
	}
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	g.hello(t, conn, nil)
	var call map[string]json.RawMessage
	select {
	case call = <-run:
	case err := <-done:
		t.Fatalf("the call ended before it reached the engine: %v", err)
	case <-ctx.Done():
		t.Fatal("the call did not reach the engine")
	}
	var data struct{ Rows StreamChannelRef }
	if err := json.Unmarshal(call["data"], &data); err != nil {
		t.Fatal(err)
	}
	in := (&InputStream{inner: newInput(&data.Rows, nil, nil)}).Bind(c)
	if rows, err := in.ReadAll(ctx); err != nil || string(rows) != "rows" {
		t.Fatalf("the stream held %q, %v", rows, err)
	}
	answer(conn, call, "ok")
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}
