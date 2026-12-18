package iii

import (
	"context"
	"encoding/json"
	"testing"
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
// follows the registration on the next connection.
func TestHeldCallSurvivesReconnect(t *testing.T) {
	g := newHelloGate(t)
	c := New(g.m.url, WithReconnectConfig(ReconnectConfig{InitialDelay: 5 * time.Millisecond, MaxDelay: 20 * time.Millisecond, BackoffMultiplier: 1, MaxRetries: -1}))
	t.Cleanup(func() { _ = c.Close() })
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	const id = "hello::kept"
	if _, err := c.RegisterFunction(id, echoHandler); err != nil {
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
	g.hello(t, g.next(t), nil)
	waitUntil(t, "registration and calls queued", queued(3))

	g.m.closeActiveConnection()
	conn := g.next(t)
	waitUntil(t, "calls buffered again", queued(2))
	resume()
	g.hello(t, conn, nil)
	g.waitOn(t, 1, "registration and calls", func(f []map[string]json.RawMessage) bool { return callsTo(f, id) == 2 })
	if err := <-awaited; err != nil {
		t.Fatalf("awaited call: %v", err)
	}
	if n := countType(g.m.framesOn(0), string(MsgRegisterFunction)) + callsTo(g.m.framesOn(0), id); n != 0 {
		t.Fatalf("%d frames written on the first connection", n)
	}
	g.assertOneRegistration(t, 1, false, id)
}
