package iii

import (
	"context"
	"encoding/json"
	"errors"
	"log"
	"os"
	"slices"
	"strings"
	"testing"
	"testing/synctest"
	"time"

	"github.com/coder/websocket"
	"github.com/google/uuid"
)

// Registrations wait for each connection's workerregistered (the hello), as in the
// Node SDK: one registerfunction per function per connection, with a publication_id
// only when the hello lists fx.publication.v1. Calls to the worker's own functions
// reach the engine after that function's registration.

// helloGate is a mock engine that sends no hello until the test does.
type helloGate struct {
	m     *mockEngine
	conns chan *websocket.Conn
}

func newHelloGate(t *testing.T) *helloGate {
	t.Helper()
	g := &helloGate{m: newMockEngine(t), conns: make(chan *websocket.Conn, 8)}
	g.m.mu.Lock()
	g.m.onConnect = func(conn *websocket.Conn) { g.conns <- conn }
	// Answer the worker's awaited calls, so they return.
	g.m.onReceive = func(conn *websocket.Conn, msg map[string]json.RawMessage) {
		id := stringField(msg, "invocation_id")
		if messageType(msg) != string(MsgInvokeFunction) || id == "" {
			return
		}
		_ = g.m.send(context.Background(), conn, &InvocationResultMessage{InvocationID: uuid.MustParse(id), Result: json.RawMessage(`"ok"`)})
	}
	g.m.mu.Unlock()
	return g
}

func (g *helloGate) next(t *testing.T) *websocket.Conn {
	t.Helper()
	select {
	case conn := <-g.conns:
		return conn
	case <-time.After(3 * time.Second):
		t.Fatal("no connection")
		return nil
	}
}

func (g *helloGate) hello(t *testing.T, conn *websocket.Conn, features []string) {
	t.Helper()
	if err := g.m.send(context.Background(), conn, &WorkerRegisteredMessage{WorkerID: "worker-1", ReattachToken: "token-1", Features: features}); err != nil {
		t.Fatal(err)
	}
}

// framesOn is the frames recorded on connection i.
func (m *mockEngine) framesOn(i int) []map[string]json.RawMessage {
	m.mu.Lock()
	defer m.mu.Unlock()
	var out []map[string]json.RawMessage
	for j, msg := range m.received {
		if m.receivedConn[j] == i {
			out = append(out, msg)
		}
	}
	return out
}

// waitOn waits until pred holds on the frames of connection i.
func (g *helloGate) waitOn(t *testing.T, i int, what string, pred func([]map[string]json.RawMessage) bool) {
	t.Helper()
	g.m.waitFor(func([]map[string]json.RawMessage) bool {
		var on []map[string]json.RawMessage
		for j, msg := range g.m.received {
			if g.m.receivedConn[j] == i {
				on = append(on, msg)
			}
		}
		return pred(on)
	}, 3*time.Second)
	if !pred(g.m.framesOn(i)) {
		t.Fatalf("connection %d: timed out waiting for %s", i, what)
	}
}

func callsTo(frames []map[string]json.RawMessage, id string) int {
	n := 0
	for _, f := range frames {
		if messageType(f) == string(MsgInvokeFunction) && stringField(f, "function_id") == id {
			n++
		}
	}
	return n
}

// assertOneRegistration checks each id has exactly one registerfunction on
// connection i, tagged as the hello asked, and that no call of it comes first.
func (g *helloGate) assertOneRegistration(t *testing.T, i int, tagged bool, ids ...string) {
	t.Helper()
	// A duplicate would follow the first frames at once: give it a moment.
	time.Sleep(150 * time.Millisecond)
	frames := g.m.framesOn(i)
	for _, id := range ids {
		if n := countRegister(frames, string(MsgRegisterFunction), id); n != 1 {
			t.Errorf("connection %d: %d registerfunction frames for %s, want 1", i, n, id)
			continue
		}
		for j, f := range frames {
			if messageType(f) == string(MsgInvokeFunction) && stringField(f, "function_id") == id {
				t.Errorf("connection %d: call %d of %s precedes its registration", i, j, id)
			}
			if messageType(f) != string(MsgRegisterFunction) || messageID(f) != id {
				continue
			}
			token := stringField(f, "publication_id")
			_, hasField := f["publication_id"]
			if tagged && uuid.Validate(token) != nil {
				t.Errorf("connection %d: %s registered without a publication_id", i, id)
			}
			if !tagged && hasField {
				t.Errorf("connection %d: %s registered with publication_id %q for a legacy hello", i, id, token)
			}
			break
		}
	}
}

func TestRegistrationsWaitForHello(t *testing.T) {
	for _, tc := range []struct {
		name     string
		features []string
		tagged   bool
	}{
		{"publication", []string{FeatureObserveV1, featureFXPublication}, true},
		{"legacy", nil, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			g := newHelloGate(t)
			c := New(g.m.url, WithReconnectConfig(ReconnectConfig{InitialDelay: 5 * time.Millisecond, MaxDelay: 20 * time.Millisecond, BackoffMultiplier: 1, MaxRetries: -1}))
			t.Cleanup(func() { _ = c.Close() })
			ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
			defer cancel()
			before, after := "hello::before", "hello::after"
			void := func(id, payload string) {
				t.Helper()
				if _, err := c.Call(ctx, CallRequest{FunctionID: id, Action: VoidAction(), Payload: json.RawMessage(payload)}); err != nil {
					t.Fatal(err)
				}
			}

			// (a) registered and called before connect
			if _, err := c.RegisterFunction(before, echoHandler); err != nil {
				t.Fatal(err)
			}
			void(before, `"offline"`)
			void("remote::offline", `"offline"`)
			if err := c.Connect(ctx); err != nil {
				t.Fatal(err)
			}
			conn := g.next(t)
			g.waitOn(t, 0, "worker metadata", func(f []map[string]json.RawMessage) bool { return indexOfFunctionID(f, FnRegisterWorker) >= 0 })

			// (b) registered and called after connect, before the hello
			if _, err := c.RegisterFunction(after, echoHandler); err != nil {
				t.Fatal(err)
			}
			void(before, `"open"`)
			awaited := make(chan error, 1)
			go func() {
				_, err := c.Call(ctx, CallRequest{FunctionID: before, Payload: json.RawMessage(`"awaited"`)})
				awaited <- err
			}()
			waitUntil(t, "awaited call admitted", func() bool {
				c.mu.Lock()
				held := len(c.offline) == 3
				c.mu.Unlock()
				return held || callsTo(g.m.framesOn(0), before) == 3
			})
			// Calls to other functions do not wait for the hello.
			void("remote::open", `"open"`)
			g.waitOn(t, 0, "independent calls", func(f []map[string]json.RawMessage) bool {
				return callsTo(f, "remote::offline") == 1 && callsTo(f, "remote::open") == 1
			})
			if n := countType(g.m.framesOn(0), string(MsgRegisterFunction)); n != 0 {
				t.Fatalf("%d registerfunction frames before the hello", n)
			}
			if n := callsTo(g.m.framesOn(0), before); n != 0 {
				t.Fatalf("%d calls of an own function before the hello", n)
			}

			g.hello(t, conn, tc.features)
			g.waitOn(t, 0, "registrations and held calls", func(f []map[string]json.RawMessage) bool {
				return countRegister(f, string(MsgRegisterFunction), before) > 0 &&
					countRegister(f, string(MsgRegisterFunction), after) > 0 && callsTo(f, before) == 3
			})
			if err := <-awaited; err != nil {
				t.Fatalf("awaited call: %v", err)
			}
			g.assertOneRegistration(t, 0, tc.tagged, before, after)

			// (c) the replay after a reconnect
			g.m.closeActiveConnection()
			conn = g.next(t)
			g.waitOn(t, 1, "worker metadata", func(f []map[string]json.RawMessage) bool { return indexOfFunctionID(f, FnRegisterWorker) >= 0 })
			void("remote::barrier", `"barrier"`)
			g.waitOn(t, 1, "barrier", func(f []map[string]json.RawMessage) bool { return callsTo(f, "remote::barrier") == 1 })
			if n := countType(g.m.framesOn(1), string(MsgRegisterFunction)); n != 0 {
				t.Fatalf("%d registerfunction frames before the hello on the second connection", n)
			}
			g.hello(t, conn, tc.features)
			g.waitOn(t, 1, "replayed registrations", func(f []map[string]json.RawMessage) bool {
				return countRegister(f, string(MsgRegisterFunction), before) > 0 && countRegister(f, string(MsgRegisterFunction), after) > 0
			})
			g.assertOneRegistration(t, 1, tc.tagged, before, after)
		})
	}
}

// A held call the writer never took, when the connection drops, stays buffered: it
// follows the registration on the next connection. The function needs observe.v2, so
// its registration and the call wait on the function lane, parked here.
func TestHeldCallSurvivesReconnect(t *testing.T) {
	g := newHelloGate(t)
	c := New(g.m.url, WithReconnectConfig(ReconnectConfig{InitialDelay: 5 * time.Millisecond, MaxDelay: 20 * time.Millisecond, BackoffMultiplier: 1, MaxRetries: -1}))
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	const id = "hello::kept"
	features := []string{FeatureObserveV1, FeatureObserveV2}
	if _, err := c.RegisterFunction(id, echoHandler, RegisterFunctionOptions{Private: true}); err != nil {
		t.Fatal(err)
	}
	if _, err := c.Call(ctx, CallRequest{FunctionID: id, Action: VoidAction(), Payload: json.RawMessage(`"void"`)}); err != nil {
		t.Fatal(err)
	}
	awaited := make(chan error, 1)
	go func() {
		_, err := c.Call(ctx, CallRequest{FunctionID: id, Payload: json.RawMessage(`"awaited"`)})
		awaited <- err
	}()
	queued := func(n int) func() bool {
		return func() bool {
			c.observeMu.Lock()
			defer c.observeMu.Unlock()
			c.mu.Lock()
			defer c.mu.Unlock()
			return len(c.offline)+len(c.observeQueue) == n
		}
	}
	waitUntil(t, "awaited call buffered", queued(2))
	resume := parkPolicyOrderPump(t, c)
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	g.hello(t, g.next(t), features)
	waitUntil(t, "registration and calls queued", queued(3))

	g.m.closeActiveConnection()
	conn := g.next(t)
	waitUntil(t, "calls buffered again", queued(2))
	resume()
	g.hello(t, conn, features)
	g.waitOn(t, 1, "registration and calls", func(f []map[string]json.RawMessage) bool { return callsTo(f, id) == 2 })
	if err := <-awaited; err != nil {
		t.Fatalf("awaited call: %v", err)
	}
	if n := countType(g.m.framesOn(0), string(MsgRegisterFunction)) + callsTo(g.m.framesOn(0), id); n != 0 {
		t.Fatalf("%d frames written on the first connection", n)
	}
	g.assertOneRegistration(t, 1, false, id)
}

// The same for an ordinary function, whose registration and held calls the writer
// takes first: what it did not take returns to the offline buffer at teardown.
func TestHelloFramesReturnOnTeardown(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := New("ws://127.0.0.1:0")
		t.Cleanup(func() { _ = c.Close() })
		registerPolicyOrderHost(t, c, "plain")
		voidPolicyOrderCall(t, c, "plain", "", `"void"`)
		c.mu.Lock()
		c.epoch, c.state = 1, StateConnected
		c.mu.Unlock()
		c.onConnect(nil)
		c.onWorkerRegistered(&WorkerRegisteredMessage{})
		c.observeMu.Lock()
		c.mu.Lock()
		queued, pending := len(c.helloFrames), c.helloPending.Load()
		if queued != 2 || !pending {
			// Close in the cleanup takes mu.
			c.mu.Unlock()
			c.observeMu.Unlock()
			t.Fatalf("%d frames at WorkerRegistered, want a registration and a call", queued)
		}
		c.discardObserveFramesLocked(true)
		kept := len(c.offline) == 1 && c.offline[0].target == "plain" && c.offline[0].candidate != nil
		left := len(c.helloFrames) != 0 || c.helloPending.Load()
		c.mu.Unlock()
		c.observeMu.Unlock()
		if !kept || left {
			t.Fatal("the unsent call did not return to the offline buffer")
		}
	})
}

// A fire-and-forget call held for a registration does not outlive its timeout.
func TestHeldVoidCallExpires(t *testing.T) {
	g := newHelloGate(t)
	c := New(g.m.url)
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	const id = "hello::late"
	if _, err := c.RegisterFunction(id, echoHandler); err != nil {
		t.Fatal(err)
	}
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	g.waitOn(t, 0, "worker metadata", func(f []map[string]json.RawMessage) bool { return indexOfFunctionID(f, FnRegisterWorker) >= 0 })
	if _, err := c.Call(ctx, CallRequest{FunctionID: id, Action: VoidAction(), Timeout: 50 * time.Millisecond, Payload: json.RawMessage(`"late"`)}); err != nil {
		t.Fatal(err)
	}
	waitUntil(t, "expired call dropped", func() bool {
		c.mu.Lock()
		defer c.mu.Unlock()
		return len(c.offline) == 0
	})
	g.hello(t, conn, nil)
	g.waitOn(t, 0, "registration", func(f []map[string]json.RawMessage) bool {
		return countRegister(f, string(MsgRegisterFunction), id) == 1
	})
	if _, err := c.Call(ctx, CallRequest{FunctionID: "remote::barrier", Action: VoidAction()}); err != nil {
		t.Fatal(err)
	}
	g.waitOn(t, 0, "barrier", func(f []map[string]json.RawMessage) bool { return callsTo(f, "remote::barrier") == 1 })
	if n := callsTo(g.m.framesOn(0), id); n != 0 {
		t.Fatalf("%d expired calls sent", n)
	}
}

// After the hello, calls to an ordinary own function take the ordinary lane: no
// ordered admission, no queue limit, and all after the registration. The function
// lane is parked: nothing here may wait for it.
func TestCallsAfterHelloNeedNoOrderedLane(t *testing.T) {
	g := newHelloGate(t)
	c := New(g.m.url)
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	const id = "hello::busy"
	if _, err := c.RegisterFunction(id, echoHandler, RegisterFunctionOptions{LocalDispatch: new(bool)}); err != nil {
		t.Fatal(err)
	}
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	resume := parkPolicyOrderPump(t, c)
	defer time.AfterFunc(time.Second, resume).Stop()
	g.hello(t, g.next(t), nil)
	waitUntil(t, "WorkerRegistered applied", c.registeredNow)
	const n = 2 * maxOrderedInvokes
	errs := make(chan error, n)
	for range n {
		go func() {
			_, err := c.Call(ctx, CallRequest{FunctionID: id, Payload: json.RawMessage(`1`)})
			errs <- err
		}()
	}
	for range n {
		if err := <-errs; err != nil {
			t.Fatal(err)
		}
	}
	c.mu.Lock()
	ordered := c.functionOrder[id] + c.orderedInvokes
	c.mu.Unlock()
	if ordered != 0 {
		t.Fatal("ordinary calls took the ordered lane")
	}
	g.assertOneRegistration(t, 0, false, id)
}

// A call to an own function left in the shared outbound channel by an earlier
// connection waits for the next connection's hello.
func TestStaleOutboundCallWaitsForHello(t *testing.T) {
	g := newHelloGate(t)
	c := New(g.m.url)
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	const id = "hello::stale"
	if _, err := c.RegisterFunction(id, echoHandler); err != nil {
		t.Fatal(err)
	}
	frame, err := prepareJSON(&InvokeFunctionMessage{FunctionID: id, Data: json.RawMessage(`"stale"`), Action: VoidAction()})
	if err != nil {
		t.Fatal(err)
	}
	c.outbound <- outboundFrame{data: frame, target: id}
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	if _, err := c.Call(ctx, CallRequest{FunctionID: "remote::barrier", Action: VoidAction()}); err != nil {
		t.Fatal(err)
	}
	g.waitOn(t, 0, "barrier", func(f []map[string]json.RawMessage) bool { return callsTo(f, "remote::barrier") == 1 })
	if n := callsTo(g.m.framesOn(0), id); n != 0 {
		t.Fatalf("%d calls of an own function before the hello", n)
	}
	g.hello(t, conn, nil)
	g.waitOn(t, 0, "call", func(f []map[string]json.RawMessage) bool { return callsTo(f, id) == 1 })
	g.assertOneRegistration(t, 0, false, id)
}

// An unregister, or an unregister and a new registration, of an id before the hello
// sends nothing then: the hello registers the current definition once.
func TestReregisterBeforeHello(t *testing.T) {
	g := newHelloGate(t)
	c := New(g.m.url)
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	again, gone := "hello::again", "hello::gone"
	first, err := c.RegisterFunction(again, echoHandler)
	if err != nil {
		t.Fatal(err)
	}
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	g.waitOn(t, 0, "worker metadata", func(f []map[string]json.RawMessage) bool { return indexOfFunctionID(f, FnRegisterWorker) >= 0 })
	if err := first.Unregister(); err != nil {
		t.Fatal(err)
	}
	second, err := c.RegisterFunction(again, echoHandler, RegisterFunctionOptions{Description: "second"})
	if err != nil {
		t.Fatal(err)
	}
	dropped, err := c.RegisterFunction(gone, echoHandler)
	if err != nil {
		t.Fatal(err)
	}
	if err := dropped.Unregister(); err != nil {
		t.Fatal(err)
	}
	g.hello(t, conn, []string{FeatureObserveV1, featureFXPublication})
	g.waitOn(t, 0, "registration", func(f []map[string]json.RawMessage) bool {
		return countRegister(f, string(MsgRegisterFunction), again) == 1
	})
	g.assertOneRegistration(t, 0, true, again)
	frames := g.m.framesOn(0)
	var last map[string]json.RawMessage
	for _, f := range frames {
		if messageID(f) == again {
			last = f
		}
		if messageID(f) == gone {
			t.Fatalf("%s frame for a function unregistered before the hello", messageType(f))
		}
	}
	if messageType(last) != string(MsgRegisterFunction) || stringField(last, "description") != "second" {
		t.Fatalf("last frame for %s: %v", again, last)
	}
	if c.functionObservers(again) != second.observe {
		t.Fatal("the new registration is not the live one")
	}
}

// staleCall is the frame sendInvoke gives the shared outbound channel for a call
// to id on a registered connection, when a later connection's writer reads it.
func staleCall(t *testing.T, c *Client, id, data string, timeout time.Duration) outboundFrame {
	t.Helper()
	frame, err := prepareJSON(&InvokeFunctionMessage{FunctionID: id, Data: json.RawMessage(data), Action: VoidAction()})
	if err != nil {
		t.Fatal(err)
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	c.callSeq++
	call := &orderedInvoke{frame: frame, wireID: id, functionID: id, seq: c.callSeq}
	if timeout > 0 {
		call.deadline = time.Now().Add(timeout)
	}
	return outboundFrame{data: frame, target: id, invoke: call, origin: c.epoch}
}

// A stale call read after the hello waits for a registration still on the
// function lane.
func TestStaleCallWaitsForLaneRegistration(t *testing.T) {
	g := newHelloGate(t)
	c := New(g.m.url)
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	const id = "hello::lane"
	if _, err := c.RegisterFunction(id, echoHandler, RegisterFunctionOptions{Private: true}); err != nil {
		t.Fatal(err)
	}
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	g.waitOn(t, 0, "worker metadata", func(f []map[string]json.RawMessage) bool { return indexOfFunctionID(f, FnRegisterWorker) >= 0 })
	resume := parkPolicyOrderPump(t, c)
	g.hello(t, conn, []string{FeatureObserveV1, FeatureObserveV2})
	waitUntil(t, "WorkerRegistered applied", c.registeredNow)
	frame, err := prepareJSON(&InvokeFunctionMessage{FunctionID: id, Data: json.RawMessage(`"stale"`), Action: VoidAction()})
	if err != nil {
		t.Fatal(err)
	}
	c.outbound <- outboundFrame{data: frame, target: id}
	if _, err := c.Call(ctx, CallRequest{FunctionID: "remote::barrier", Action: VoidAction()}); err != nil {
		t.Fatal(err)
	}
	g.waitOn(t, 0, "barrier", func(f []map[string]json.RawMessage) bool { return callsTo(f, "remote::barrier") == 1 })
	resume()
	g.waitOn(t, 0, "call", func(f []map[string]json.RawMessage) bool { return callsTo(f, id) == 1 })
	g.assertOneRegistration(t, 0, false, id)
}

// A frame without a target, buffered while connected and before the hello,
// returns to the offline buffer at teardown.
func TestBufferedFrameWithoutTargetSurvivesTeardown(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := New("ws://127.0.0.1:0")
		t.Cleanup(func() { _ = c.Close() })
		c.mu.Lock()
		c.epoch, c.state = 1, StateConnected
		c.mu.Unlock()
		c.onConnect(nil)
		frame, err := prepareJSON(&InvokeFunctionMessage{FunctionID: "other::fn", Namespace: "elsewhere", Data: json.RawMessage(`1`), Action: VoidAction()})
		if err != nil {
			t.Fatal(err)
		}
		// as onConnect puts back what its writer did not take
		c.restoreOfflineFrames([]offlineFrame{{data: frame}})
		c.onWorkerRegistered(&WorkerRegisteredMessage{})
		c.observeMu.Lock()
		c.mu.Lock()
		c.discardObserveFramesLocked(true)
		kept := len(c.offline)
		c.mu.Unlock()
		c.observeMu.Unlock()
		if kept != 1 {
			t.Fatalf("%d frames kept, want 1", kept)
		}
	})
}

// A stale call held for the hello keeps its place before a later call.
func TestStaleCallKeepsAdmissionOrder(t *testing.T) {
	g := newHelloGate(t)
	c := New(g.m.url)
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	const id = "hello::order"
	if _, err := c.RegisterFunction(id, echoHandler); err != nil {
		t.Fatal(err)
	}
	c.outbound <- staleCall(t, c, id, `"first"`, 0)
	if _, err := c.Call(ctx, CallRequest{FunctionID: id, Action: VoidAction(), Payload: json.RawMessage(`"second"`)}); err != nil {
		t.Fatal(err)
	}
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	waitUntil(t, "both held", func() bool { c.mu.Lock(); defer c.mu.Unlock(); return len(c.offline) == 2 })
	g.hello(t, conn, nil)
	g.waitOn(t, 0, "calls", func(f []map[string]json.RawMessage) bool { return callsTo(f, id) == 2 })
	var got []string
	for _, f := range g.m.framesOn(0) {
		if messageType(f) == string(MsgInvokeFunction) && stringField(f, "function_id") == id {
			got = append(got, string(f["data"]))
		}
	}
	if !slices.Equal(got, []string{`"first"`, `"second"`}) {
		t.Fatalf("calls in order %v", got)
	}
}

// A stale call held for the hello keeps its timeout: a void one expires, an
// awaited one leaves with its caller.
func TestStaleHeldCallKeepsItsTimeout(t *testing.T) {
	g := newHelloGate(t)
	c := New(g.m.url)
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	const id = "hello::stale-timeout"
	if _, err := c.RegisterFunction(id, echoHandler); err != nil {
		t.Fatal(err)
	}
	void := staleCall(t, c, id, `"void"`, 50*time.Millisecond)
	awaited := staleCall(t, c, id, `"awaited"`, 0)
	callCtx, stop := context.WithCancel(ctx)
	defer stop()
	invocation := uuid.New()
	awaited.invoke.id, awaited.invoke.ctx = invocation, callCtx
	c.mu.Lock()
	c.pending[invocation] = make(chan invocationOutcome, 1)
	c.mu.Unlock()
	c.outbound <- void
	c.outbound <- awaited
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	conn := g.next(t)
	// the writer took both stale calls before this one
	if _, err := c.Call(ctx, CallRequest{FunctionID: "remote::barrier", Action: VoidAction()}); err != nil {
		t.Fatal(err)
	}
	g.waitOn(t, 0, "barrier", func(f []map[string]json.RawMessage) bool { return callsTo(f, "remote::barrier") == 1 })
	// the caller gives up, as invokeRemote does at its timeout
	stop()
	c.clearPending(invocation)
	waitUntil(t, "both dropped", func() bool { c.mu.Lock(); defer c.mu.Unlock(); return len(c.offline) == 0 })
	g.hello(t, conn, nil)
	g.waitOn(t, 0, "registration", func(f []map[string]json.RawMessage) bool {
		return countRegister(f, string(MsgRegisterFunction), id) == 1
	})
	if _, err := c.Call(ctx, CallRequest{FunctionID: "remote::barrier", Action: VoidAction()}); err != nil {
		t.Fatal(err)
	}
	g.waitOn(t, 0, "barrier", func(f []map[string]json.RawMessage) bool { return callsTo(f, "remote::barrier") == 2 })
	if n := callsTo(g.m.framesOn(0), id); n != 0 {
		t.Fatalf("%d timed out calls sent", n)
	}
}

// When a write fails, the held calls the writer took and did not write (from
// helloFrames and from the function lane) return to the offline buffer at
// teardown, in admission order, and their callers still wait.
func TestWriterGivesBackUnwrittenHeldCalls(t *testing.T) {
	m := newMockEngine(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	conn, _, err := websocket.Dial(ctx, m.url, nil)
	if err != nil {
		t.Fatal(err)
	}
	_ = conn.CloseNow() // every write fails
	c := New(m.url)
	t.Cleanup(func() { _ = c.Close() })
	registerPolicyOrderHost(t, c, "plain")
	registerPolicyOrderHost(t, c, "laned")
	held := func(id string) (observeFrame, uuid.UUID) {
		frame, err := prepareJSON(&InvokeFunctionMessage{FunctionID: id, Data: json.RawMessage(`1`)})
		if err != nil {
			t.Fatal(err)
		}
		invocation := uuid.New()
		c.mu.Lock()
		defer c.mu.Unlock()
		c.pending[invocation] = make(chan invocationOutcome, 1)
		c.callSeq++
		call := &orderedInvoke{frame: frame, wireID: id, functionID: id, id: invocation, ctx: ctx, held: true, seq: c.callSeq}
		return observeFrame{data: frame, epoch: 1, invoke: call, target: id, buffered: true}, invocation
	}
	registration, err := prepareJSON(&RegisterFunctionMessage{ID: "plain"})
	if err != nil {
		t.Fatal(err)
	}
	plain, plainID := held("plain")
	laned, lanedID := held("laned")
	laned.functionID = "laned"
	c.mu.Lock()
	c.epoch, c.state, c.registeredOnConnection = 1, StateConnected, true
	c.functionOrder["laned"] = 1
	c.helloFrames = []observeFrame{{data: registration, epoch: 1}, plain}
	c.helloEpoch = 1
	c.helloPending.Store(true)
	c.mu.Unlock()
	// helloReady is not signalled: the writer takes the lane frame first, and the
	// hello frames fail before it.
	c.observeOut <- laned
	done := make(chan struct{})
	go c.writeLoop(ctx, conn, make(chan []byte), nil, 1, done)
	select {
	case <-done:
	case <-ctx.Done():
		t.Fatal("the writer did not stop")
	}
	c.observeMu.Lock()
	c.mu.Lock()
	c.discardObserveFramesLocked(true)
	var got []string
	for _, f := range c.offline {
		got = append(got, f.target)
	}
	waiting := c.pending[plainID] != nil && c.pending[lanedID] != nil
	c.mu.Unlock()
	c.observeMu.Unlock()
	if !slices.Equal(got, []string{"plain", "laned"}) || !waiting {
		t.Fatalf("offline buffer %v, callers waiting %v", got, waiting)
	}
}

// A void call held on the function lane, back in the offline buffer at
// teardown, still expires at its deadline.
func TestLaneHeldVoidCallExpiresAfterTeardown(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := New("ws://127.0.0.1:0")
		t.Cleanup(func() { _ = c.Close() })
		registerPolicyOrderHost(t, c, "laned")
		c.mu.Lock()
		c.epoch, c.state, c.registeredOnConnection = 1, StateConnected, true
		c.functionOrder["laned"] = 1 // its registration is on the lane
		c.mu.Unlock()
		if !c.holdForRegistration(1, staleCall(t, c, "laned", `1`, 30*time.Millisecond)) {
			t.Fatal("not held")
		}
		synctest.Wait()
		// teardown, as runConnection does it
		c.observeMu.Lock()
		c.mu.Lock()
		c.discardObserveFramesLocked(true)
		c.registeredOnConnection, c.state = false, StateDisconnected
		held := len(c.offline)
		c.mu.Unlock()
		c.observeMu.Unlock()
		time.Sleep(50 * time.Millisecond)
		c.mu.Lock()
		left := len(c.offline)
		c.mu.Unlock()
		if held != 1 || left != 0 {
			t.Fatalf("%d calls back in the offline buffer, %d left after the deadline", held, left)
		}
	})
}

// A void call sent straight to the writer keeps its stream pumps: when it is
// held for a registration and expires, they stop.
func TestHeldStaleVoidCallStopsItsPumps(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := New("ws://127.0.0.1:0")
		t.Cleanup(func() { _ = c.Close() })
		registerPolicyOrderHost(t, c, "plain")
		c.mu.Lock()
		c.epoch, c.state, c.registeredOnConnection = 1, StateConnected, true
		c.mu.Unlock()
		pumpCtx, cancel := context.WithCancelCause(context.Background())
		out := OutputStreamToWriter(nil).inner
		p := &pumps{sinks: []*pump{{cancel: cancel, out: out}}}
		callCtx, stop := context.WithTimeout(context.Background(), 30*time.Millisecond)
		defer stop()
		if _, err := c.invokeRemote(callCtx, CallRequest{FunctionID: "plain", Action: VoidAction()}, "", nil, policyTarget{}, p); err != nil {
			t.Fatal(err)
		}
		f := <-c.outbound
		// the writer of the next connection reads it before that connection's hello
		c.mu.Lock()
		c.epoch, c.registeredOnConnection = 2, false
		c.mu.Unlock()
		if !c.holdForRegistration(2, f) {
			t.Fatal("not held")
		}
		time.Sleep(50 * time.Millisecond)
		synctest.Wait()
		if ended, aborted, _ := out.outcome(); pumpCtx.Err() == nil || !ended || !aborted {
			t.Fatal("the expired call left its stream pump running")
		}
	})
}

// A call the writer read from the outbound channel and did not try, because a
// hello frame failed first, returns to the offline buffer at teardown.
func TestWriterGivesBackUntriedOutboundCall(t *testing.T) {
	m := newMockEngine(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	conn, _, err := websocket.Dial(ctx, m.url, nil)
	if err != nil {
		t.Fatal(err)
	}
	_ = conn.CloseNow() // every write fails
	c := New(m.url)
	t.Cleanup(func() { _ = c.Close() })
	registerPolicyOrderHost(t, c, "plain")
	registration, err := prepareJSON(&RegisterFunctionMessage{ID: "plain"})
	if err != nil {
		t.Fatal(err)
	}
	invocation := uuid.New()
	f := staleCall(t, c, "plain", `1`, 0)
	f.invoke.id, f.invoke.ctx, f.origin = invocation, ctx, 1 // sent on this connection
	c.mu.Lock()
	c.epoch, c.state, c.registeredOnConnection = 1, StateConnected, true
	c.pending[invocation] = make(chan invocationOutcome, 1)
	c.helloFrames = []observeFrame{{data: registration, epoch: 1}}
	c.helloEpoch = 1
	c.helloPending.Store(true)
	c.mu.Unlock()
	c.outbound <- f // helloReady is not signalled: the writer reads this first
	done := make(chan struct{})
	go c.writeLoop(ctx, conn, make(chan []byte), nil, 1, done)
	select {
	case <-done:
	case <-ctx.Done():
		t.Fatal("the writer did not stop")
	}
	c.observeMu.Lock()
	c.mu.Lock()
	c.discardObserveFramesLocked(true)
	kept := len(c.offline) == 1 && c.offline[0].candidate == f.invoke
	waiting := c.pending[invocation] != nil
	c.mu.Unlock()
	c.observeMu.Unlock()
	if !kept || !waiting {
		t.Fatalf("call back in the offline buffer %v, caller waiting %v", kept, waiting)
	}
}

// A registration that fits only without a publication_id is refused when it is
// made: an engine with fx.publication.v1 gets no frame of it without the id.
func TestRegistrationLeavesRoomForThePublicationID(t *testing.T) {
	c := New("ws://127.0.0.1:0")
	t.Cleanup(func() { _ = c.Close() })
	const id = "size::tagged"
	described := func(n int) RegisterFunctionOptions {
		return RegisterFunctionOptions{Description: strings.Repeat("x", n)}
	}
	msg, err := registerFunctionMessage("RegisterFunction", id, described(1))
	if err != nil {
		t.Fatal(err)
	}
	frame, err := prepareJSON(msg)
	if err != nil {
		t.Fatal(err)
	}
	// 10 bytes under the limit without the id
	opts := described(maxJSONMessageBytes - 10 - len(frame) + 1)
	_, err = c.RegisterFunction(id, echoHandler, opts)
	var sizeErr *InvocationError
	if !errors.As(err, &sizeErr) || sizeErr.Code != "payload_too_large" {
		t.Fatalf("registration error = %v, want payload_too_large", err)
	}
	if c.functionObservers(id) != nil {
		t.Fatal("the refused registration was kept")
	}
}

// Only a call held for a registration of this worker expires at its timeout. A
// fire-and-forget call to another worker's function waits for the next
// connection, also when the writer gives it back at teardown.
func TestOfflineRemoteVoidCallOutlivesItsTimeout(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := New("ws://127.0.0.1:0")
		t.Cleanup(func() { _ = c.Close() })
		if _, err := c.Call(context.Background(), CallRequest{FunctionID: "remote::fn", Action: VoidAction(), Timeout: 30 * time.Millisecond}); err != nil {
			t.Fatal(err)
		}
		c.mu.Lock()
		c.epoch, c.state = 1, StateConnected
		c.mu.Unlock()
		given := staleCall(t, c, "remote::given", `1`, 30*time.Millisecond)
		c.giveBackHelloFrames(observeFrame{data: given.data, invoke: given.invoke, target: given.target, buffered: true})
		c.observeMu.Lock()
		c.mu.Lock()
		c.discardObserveFramesLocked(true)
		c.state = StateDisconnected
		c.mu.Unlock()
		c.observeMu.Unlock()
		time.Sleep(50 * time.Millisecond)
		synctest.Wait()
		c.mu.Lock()
		var kept []string
		for _, f := range c.offline {
			kept = append(kept, f.target)
		}
		c.mu.Unlock()
		if !slices.Equal(kept, []string{"remote::given", "remote::fn"}) {
			t.Fatalf("offline buffer after the timeout %v, want both calls", kept)
		}
	})
}

// A call buffered for a function that becomes this worker's before the connection
// waits for its registration at connect, bounded by its deadline.
func TestBufferedCallToANewOwnFunctionExpires(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := New("ws://127.0.0.1:0")
		t.Cleanup(func() { _ = c.Close() })
		const id = "late::own"
		if _, err := c.Call(context.Background(), CallRequest{FunctionID: id, Action: VoidAction(), Timeout: 30 * time.Millisecond}); err != nil {
			t.Fatal(err)
		}
		registerPolicyOrderHost(t, c, id)
		c.mu.Lock()
		c.epoch, c.state = 1, StateConnected
		c.mu.Unlock()
		c.onConnect(nil) // no hello follows
		c.mu.Lock()
		held := len(c.offline)
		c.mu.Unlock()
		time.Sleep(50 * time.Millisecond)
		synctest.Wait()
		c.mu.Lock()
		left := len(c.offline)
		c.mu.Unlock()
		if held != 1 || left != 0 {
			t.Fatalf("%d calls held at connect, %d left after the deadline", held, left)
		}
	})
}

// A cross-namespace call buffered offline leaves the buffer when its caller
// times out: it is not sent at the next connection.
func TestOfflineCrossNamespaceCallIsClearedOnCallerTimeout(t *testing.T) {
	c := New("ws://127.0.0.1:0")
	t.Cleanup(func() { _ = c.Close() })
	_, err := c.Call(context.Background(), CallRequest{FunctionID: "remote::fn", Namespace: "other", Timeout: 30 * time.Millisecond})
	if err == nil {
		t.Fatal("the call returned no error with no engine")
	}
	c.mu.Lock()
	left := len(c.offline)
	c.mu.Unlock()
	if left != 0 {
		t.Fatalf("%d frames left in the offline buffer after the caller timed out", left)
	}
}

// A fire-and-forget call to a function that became this worker's, whose timeout
// passed before the connection, is dropped with a log line.
func TestExpiredHeldVoidCallIsLogged(t *testing.T) {
	var out syncBuffer
	log.SetOutput(&out)
	t.Cleanup(func() { log.SetOutput(os.Stderr) })
	synctest.Test(t, func(t *testing.T) {
		c := New("ws://127.0.0.1:0")
		t.Cleanup(func() { _ = c.Close() })
		const id = "late::own"
		if _, err := c.Call(context.Background(), CallRequest{FunctionID: id, Action: VoidAction(), Timeout: 30 * time.Millisecond}); err != nil {
			t.Fatal(err)
		}
		registerPolicyOrderHost(t, c, id)
		time.Sleep(50 * time.Millisecond)
		c.mu.Lock()
		c.epoch, c.state = 1, StateConnected
		c.mu.Unlock()
		c.onConnect(nil)
		synctest.Wait()
		if !strings.Contains(out.String(), `dropped a fire-and-forget call to "late::own"`) {
			t.Fatalf("the dropped call was not logged: %q", out.String())
		}
	})
}

// A connection whose engine hello does not come is logged after helloWarnAfter.
func TestMissingEngineHelloIsLogged(t *testing.T) {
	var out syncBuffer
	log.SetOutput(&out)
	t.Cleanup(func() { log.SetOutput(os.Stderr) })
	old := helloWarnAfter
	helloWarnAfter = 100 * time.Millisecond
	t.Cleanup(func() { helloWarnAfter = old })
	g := newHelloGate(t)
	c := New(g.m.url)
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	g.next(t)
	waitUntil(t, "the missing hello logged", func() bool { return out.count("sent no WorkerRegistered") == 1 })
}

func TestArrivedEngineHelloIsNotLogged(t *testing.T) {
	var out syncBuffer
	log.SetOutput(&out)
	t.Cleanup(func() { log.SetOutput(os.Stderr) })
	old := helloWarnAfter
	helloWarnAfter = 100 * time.Millisecond
	t.Cleanup(func() { helloWarnAfter = old })
	g := newHelloGate(t)
	c := New(g.m.url)
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	g.hello(t, g.next(t), nil)
	time.Sleep(400 * time.Millisecond)
	if n := out.count("sent no WorkerRegistered"); n != 0 {
		t.Fatalf("the hello arrived, yet %d warnings were logged", n)
	}
}

// The drop log is written after c.mu is released: a log writer may call the client.
type stateReader struct {
	c  *Client
	ok chan struct{}
}

func (w *stateReader) Write(p []byte) (int, error) {
	if strings.Contains(string(p), "dropped a fire-and-forget call") {
		w.c.ConnectionState()
		select {
		case w.ok <- struct{}{}:
		default:
		}
	}
	return len(p), nil
}

func TestHeldVoidDropLogDoesNotHoldTheClientLock(t *testing.T) {
	c := New("ws://127.0.0.1:0")
	t.Cleanup(func() { _ = c.Close() })
	w := &stateReader{c: c, ok: make(chan struct{}, 1)}
	log.SetOutput(w)
	t.Cleanup(func() { log.SetOutput(os.Stderr) })
	const id = "late::own"
	if _, err := c.Call(context.Background(), CallRequest{FunctionID: id, Action: VoidAction(), Timeout: 30 * time.Millisecond}); err != nil {
		t.Fatal(err)
	}
	registerPolicyOrderHost(t, c, id)
	c.mu.Lock()
	c.epoch, c.state = 1, StateConnected
	c.mu.Unlock()
	c.onConnect(nil)
	select {
	case <-w.ok:
	case <-time.After(5 * time.Second):
		t.Fatal("the drop log was not written, or it blocked on the client lock")
	}
}
