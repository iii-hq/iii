package iii

import (
	"bytes"
	"context"
	"encoding/json"
	"log"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/google/uuid"
)

// fakeEngine scripts the engine side of observe on top of mockEngine: it greets every
// connection with workerregistered (observe.v1 and observe.v2 by default), answers each
// registerfunction with functionregistered (the function's current observer set), and
// lets a test push observeradded / observerremoved / observe results, route calls to
// the worker and reply to the worker's calls.
type fakeEngine struct {
	t testing.TB
	m *mockEngine

	mu            sync.Mutex
	features      []string
	confirm       bool
	localDispatch bool
	sets          map[string][]ObserverInfo
	revisions     map[string]uint64
	connects      int
	onFrame       func(msg map[string]json.RawMessage)
	// gate, when set, holds workerregistered on the next connections until closed.
	gate chan struct{}
}

func newFakeEngine(t testing.TB) *fakeEngine {
	t.Helper()
	fe := &fakeEngine{
		t:             t,
		m:             newMockEngine(t),
		features:      []string{FeatureObserveV1, FeatureObserveV2, "observe.capture", FeatureLocalDispatchV1},
		confirm:       true,
		localDispatch: true,
		sets:          map[string][]ObserverInfo{},
		revisions:     map[string]uint64{},
	}
	fe.m.mu.Lock()
	fe.m.onConnect = fe.greet
	fe.m.onReceive = fe.receive
	fe.m.mu.Unlock()
	return fe
}

// oldEngine makes the engine a pre-0.25 one: no features, no functionregistered.
func (fe *fakeEngine) oldEngine() *fakeEngine {
	fe.mu.Lock()
	fe.features = nil
	fe.confirm = false
	fe.mu.Unlock()
	return fe
}

// v1Engine makes the engine a 0.25 one: observe.v1 without observe.v2.
func (fe *fakeEngine) v1Engine() *fakeEngine {
	fe.setFeatures(FeatureObserveV1, FeatureLocalDispatchV1)
	return fe
}

func (fe *fakeEngine) setFeatures(features ...string) {
	fe.mu.Lock()
	fe.features = features
	fe.mu.Unlock()
}

// invoke routes a call of fn to the worker, with an invocation_id, and returns it.
func (fe *fakeEngine) invoke(msg InvokeFunctionMessage) uuid.UUID {
	fe.t.Helper()
	if msg.InvocationID == nil {
		id := uuid.New()
		msg.InvocationID = &id
	}
	if msg.Data == nil {
		msg.Data = json.RawMessage(`{}`)
	}
	fe.send(&msg)
	return *msg.InvocationID
}

// waitResult waits for the worker's invocationresult of invocation id.
func (fe *fakeEngine) waitResult(id uuid.UUID) *InvocationResultMessage {
	fe.t.Helper()
	got := fe.waitFrames(MsgInvocationResult, 1, func(d *DecodedMessage) bool { return d.InvocationResult.InvocationID == id })
	return got[0].InvocationResult
}

// frameIndex is the position of the first recorded frame that pred accepts, or -1.
func (fe *fakeEngine) frameIndex(pred func(*DecodedMessage) bool) int {
	for i, raw := range fe.m.receivedMessages() {
		data, _ := json.Marshal(raw)
		if d, err := UnmarshalMessage(data); err == nil && pred(d) {
			return i
		}
	}
	return -1
}

func (fe *fakeEngine) setOnFrame(fn func(msg map[string]json.RawMessage)) {
	fe.mu.Lock()
	fe.onFrame = fn
	fe.mu.Unlock()
}

func (fe *fakeEngine) greet(conn *websocket.Conn) {
	fe.mu.Lock()
	fe.connects++
	features, gate := fe.features, fe.gate
	fe.mu.Unlock()
	if gate != nil {
		<-gate
	}
	_ = fe.m.send(context.Background(), conn, &WorkerRegisteredMessage{WorkerID: "worker-1", ReattachToken: "token-1", Features: features})
}

func (fe *fakeEngine) receive(conn *websocket.Conn, msg map[string]json.RawMessage) {
	fe.mu.Lock()
	confirm, localDispatch, hook := fe.confirm, fe.localDispatch, fe.onFrame
	fe.mu.Unlock()
	if confirm && messageType(msg) == string(MsgRegisterFunction) {
		fe.confirmFunction(conn, messageID(msg), localDispatch, stringField(msg, "publication_id"))
	}
	if hook != nil {
		hook(msg)
	}
}

func (fe *fakeEngine) confirmFunction(conn *websocket.Conn, id string, localDispatch bool, token string) {
	fe.mu.Lock()
	set := append([]ObserverInfo{}, fe.sets[id]...)
	rev := fe.revisions[id]
	fe.mu.Unlock()
	fe.m.mu.Lock()
	namespace := fe.m.namespaces[conn]
	fe.m.mu.Unlock()
	frame, err := fe.encode(&FunctionRegisteredMessage{
		ID: id, Namespace: namespace, Revision: rev, LocalDispatch: localDispatch, Observers: set,
	})
	if err == nil {
		frame, err = publicationFrame(frame, token)
	}
	if err == nil {
		_ = fe.m.sendRaw(context.Background(), conn, frame)
	}
}

// encode is msg's frame, its observer views announced as an engine with
// observe.capture announces them: with the fires_on their capture implies, unless a
// view carries its own fires_on or a legacy on. Other engines' frames are unchanged.
func (fe *fakeEngine) encode(msg any) ([]byte, error) {
	frame, err := MarshalMessage(msg)
	if err != nil {
		return nil, err
	}
	fe.mu.Lock()
	announces := slices.Contains(fe.features, "observe.capture")
	fe.mu.Unlock()
	var m map[string]json.RawMessage
	if !announces || json.Unmarshal(frame, &m) != nil {
		return frame, nil
	}
	patch := func(raw json.RawMessage) json.RawMessage {
		var view map[string]json.RawMessage
		if json.Unmarshal(raw, &view) != nil {
			return raw
		}
		if _, ok := view["fires_on"]; ok {
			return raw
		}
		if _, ok := view["on"]; ok {
			return raw
		}
		capture := []Capture{CaptureInput, CaptureOutput, CaptureCaller}
		if c, ok := view["capture"]; ok {
			capture = nil
			_ = json.Unmarshal(c, &capture)
		}
		firesOn := []string{}
		if len(capture) == 0 || slices.Contains(capture, CaptureInput) || slices.Contains(capture, CaptureOutput) {
			firesOn = append(firesOn, "success")
		}
		if slices.Contains(capture, CaptureError) {
			firesOn = append(firesOn, "error")
		}
		view["fires_on"], _ = json.Marshal(firesOn)
		out, err := json.Marshal(view)
		if err != nil {
			return raw
		}
		return out
	}
	if view, ok := m["observer"]; ok {
		m["observer"] = patch(view)
	}
	if views, ok := m["observers"]; ok {
		var list []json.RawMessage
		if json.Unmarshal(views, &list) == nil {
			for i := range list {
				list[i] = patch(list[i])
			}
			m["observers"], _ = json.Marshal(list)
		}
	}
	return json.Marshal(m)
}

// send writes a message to the current connection.
func (fe *fakeEngine) send(msg any) {
	fe.t.Helper()
	conn, _ := fe.activeSocket()
	fe.sendOn(conn, msg)
}

func (fe *fakeEngine) activeSocket() (*websocket.Conn, string) {
	fe.m.mu.Lock()
	defer fe.m.mu.Unlock()
	return fe.m.active, fe.m.namespaces[fe.m.active]
}

func (fe *fakeEngine) sendOn(conn *websocket.Conn, msg any) {
	fe.t.Helper()
	if conn == nil {
		fe.t.Fatalf("fake engine: no connection to send %T on", msg)
	}
	frame, err := fe.encode(msg)
	if err == nil {
		err = fe.m.sendRaw(context.Background(), conn, frame)
	}
	if err != nil {
		fe.t.Fatalf("fake engine: send %T: %v", msg, err)
	}
}

func (fe *fakeEngine) sendPublication(msg any, token string) {
	fe.t.Helper()
	frame, err := fe.encode(msg)
	if err != nil {
		fe.t.Fatal(err)
	}
	frame, err = publicationFrame(frame, token)
	if err != nil {
		fe.t.Fatal(err)
	}
	fe.sendRaw(string(frame))
}

// Read the nth negotiated attempt from the wire, not from client bookkeeping.
func (fe *fakeEngine) token(id string, n int) string {
	fe.t.Helper()
	var token string
	fe.m.waitFor(func(frames []map[string]json.RawMessage) bool {
		count := 0
		for _, frame := range frames {
			if messageType(frame) == string(MsgRegisterFunction) && messageID(frame) == id && stringField(frame, "publication_id") != "" {
				count++
				if count == n {
					token = stringField(frame, "publication_id")
					return true
				}
			}
		}
		return false
	}, 3*time.Second)
	if id, err := uuid.Parse(token); err != nil || id.String() != token {
		fe.t.Fatal("missing canonical publication ID on registration")
	}
	return token
}

func (fe *fakeEngine) sendRaw(frame string) {
	fe.t.Helper()
	fe.m.mu.Lock()
	conn := fe.m.active
	fe.m.mu.Unlock()
	if err := fe.m.sendRaw(context.Background(), conn, []byte(frame)); err != nil {
		fe.t.Fatalf("fake engine: send raw: %v", err)
	}
}

// add attaches an observer to function fn: it joins the set later
// functionregistered frames carry, and observeradded is pushed with the next revision.
func (fe *fakeEngine) add(fn string, info ObserverInfo) uint64 {
	fe.mu.Lock()
	fe.revisions[fn]++
	rev := fe.revisions[fn]
	fe.sets[fn] = append(fe.sets[fn], info)
	fe.mu.Unlock()
	conn, namespace := fe.activeSocket()
	fe.sendOn(conn, &ObserverAddedMessage{FunctionID: fn, Namespace: namespace, Revision: rev, Observer: info})
	return rev
}

// remove detaches an observer and pushes observerremoved.
func (fe *fakeEngine) remove(fn, id string) uint64 {
	fe.mu.Lock()
	fe.revisions[fn]++
	rev := fe.revisions[fn]
	var kept []ObserverInfo
	for _, o := range fe.sets[fn] {
		if o.ID != id {
			kept = append(kept, o)
		}
	}
	fe.sets[fn] = kept
	fe.mu.Unlock()
	conn, namespace := fe.activeSocket()
	fe.sendOn(conn, &ObserverRemovedMessage{FunctionID: fn, Namespace: namespace, Revision: rev, ID: id})
	return rev
}

// setObservers replaces the set the next functionregistered of fn carries.
func (fe *fakeEngine) setObservers(fn string, rev uint64, set ...ObserverInfo) {
	fe.mu.Lock()
	fe.sets[fn] = set
	fe.revisions[fn] = rev
	fe.mu.Unlock()
}

// client connects a client and waits until WorkerRegistered was applied.
func (fe *fakeEngine) client(opts ...Option) *Client {
	fe.t.Helper()
	c := fe.newClient(opts...)
	fe.connect(c)
	return c
}

// newClient is a client of this engine that is not connected yet, so a test can set
// hooks and register functions first.
func (fe *fakeEngine) newClient(opts ...Option) *Client {
	fe.t.Helper()
	opts = append([]Option{
		WithName("observe-test"),
		WithReconnectConfig(ReconnectConfig{InitialDelay: 5 * time.Millisecond, MaxDelay: 20 * time.Millisecond, BackoffMultiplier: 1, MaxRetries: -1}),
	}, opts...)
	c := New(fe.m.url, opts...)
	fe.t.Cleanup(func() { _ = c.Close() })
	return c
}

// connect connects c and waits until WorkerRegistered was applied and the connection's
// engine::workers::register frame, the last one it sends on connect, arrived: a frame
// counted after connect returns is the test's own, never a late one of the connect.
func (fe *fakeEngine) connect(c *Client) {
	fe.t.Helper()
	next := fe.m.connectionCount()
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	if err := c.Connect(ctx); err != nil {
		fe.t.Fatalf("Connect: %v", err)
	}
	waitUntil(fe.t, "WorkerRegistered applied", c.registeredNow)
	got := fe.m.waitForFrom(next, func(msgs []map[string]json.RawMessage) bool {
		return indexOfFunctionID(msgs, FnRegisterWorker) >= 0
	}, 3*time.Second)
	if indexOfFunctionID(got, FnRegisterWorker) < 0 {
		fe.t.Fatal("no engine::workers::register frame sent on connect")
	}
}

func (c *Client) registeredNow() bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.registeredOnConnection
}

// reconnect drops the socket and waits for the client to register again.
func (fe *fakeEngine) reconnect(c *Client) {
	fe.t.Helper()
	fe.mu.Lock()
	before := fe.connects
	fe.mu.Unlock()
	fe.m.closeActiveConnection()
	waitUntil(fe.t, "reconnect", func() bool {
		fe.mu.Lock()
		defer fe.mu.Unlock()
		return fe.connects > before
	})
	waitUntil(fe.t, "WorkerRegistered applied after reconnect", c.registeredNow)
}

// frames returns the recorded frames of one type, decoded.
func (fe *fakeEngine) frames(msgType MessageType) []*DecodedMessage {
	var out []*DecodedMessage
	for _, raw := range fe.m.receivedMessages() {
		if messageType(raw) != string(msgType) {
			continue
		}
		out = append(out, decodeRecorded(fe.t, raw))
	}
	return out
}

// waitFrames waits until n frames of msgType match pred and returns them.
func (fe *fakeEngine) waitFrames(msgType MessageType, n int, pred func(*DecodedMessage) bool) []*DecodedMessage {
	fe.t.Helper()
	var got []*DecodedMessage
	deadline := time.Now().Add(3 * time.Second)
	for {
		got = got[:0]
		for _, d := range fe.frames(msgType) {
			if pred == nil || pred(d) {
				got = append(got, d)
			}
		}
		if len(got) >= n || time.Now().After(deadline) {
			break
		}
		time.Sleep(2 * time.Millisecond)
	}
	if len(got) < n {
		fe.t.Fatalf("waited for %d %s frames, got %d", n, msgType, len(got))
	}
	return got
}

func (fe *fakeEngine) acks(fn string) []*ObserverAckMessage {
	var out []*ObserverAckMessage
	for _, d := range fe.frames(MsgObserverAck) {
		if d.ObserverAck.FunctionID == fn {
			out = append(out, d.ObserverAck)
		}
	}
	return out
}

// waitAck waits for the ack of observer id with revision rev.
func (fe *fakeEngine) waitAck(fn, id string, rev uint64) *ObserverAckMessage {
	fe.t.Helper()
	got := fe.waitFrames(MsgObserverAck, 1, func(d *DecodedMessage) bool {
		a := d.ObserverAck
		return a.FunctionID == fn && a.ID == id && a.Revision == rev
	})
	return got[0].ObserverAck
}

func (fe *fakeEngine) reportItems() []ObservedItem {
	var out []ObservedItem
	for _, d := range fe.frames(MsgInvocationsObserved) {
		out = append(out, d.InvocationsObserved.Items...)
	}
	return out
}

func (fe *fakeEngine) waitItems(n int) []ObservedItem {
	fe.t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for {
		items := fe.reportItems()
		if len(items) >= n {
			return items
		}
		if time.Now().After(deadline) {
			fe.t.Fatalf("waited for %d report items, got %d", n, len(items))
		}
		time.Sleep(2 * time.Millisecond)
	}
}

// countFrames counts frames sent after mark (an index into the recorded frames),
// except the types listed.
func (fe *fakeEngine) countFrames(mark int, except ...MessageType) int {
	n := 0
	for _, raw := range fe.m.receivedMessages()[mark:] {
		skip := false
		for _, t := range except {
			if messageType(raw) == string(t) {
				skip = true
			}
		}
		if !skip {
			n++
		}
	}
	return n
}

func (fe *fakeEngine) mark() int { return len(fe.m.receivedMessages()) }

func decodeRecorded(t testing.TB, raw map[string]json.RawMessage) *DecodedMessage {
	t.Helper()
	data, err := json.Marshal(raw)
	if err != nil {
		t.Fatalf("re-encode frame: %v", err)
	}
	d, err := UnmarshalMessage(data)
	if err != nil {
		t.Fatalf("decode frame %s: %v", data, err)
	}
	return d
}

func waitUntil(t testing.TB, what string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(time.Millisecond)
	}
}

// observerInfo is an observer as the engine pushes it to the host.
func observerInfo(id, target string, args, filters string, capture ...Capture) ObserverInfo {
	info := ObserverInfo{ID: id, Target: target, Capture: capture}
	if capture == nil {
		info.Capture = []Capture{CaptureInput, CaptureOutput, CaptureCaller}
	}
	if args != "" {
		info.Args = json.RawMessage(args)
	} else {
		info.Args = json.RawMessage(`{}`)
	}
	if filters != "" {
		info.Filters = json.RawMessage(filters)
	} else {
		info.Filters = json.RawMessage(`{}`)
	}
	return info
}

// captureLog redirects the standard logger for the test and returns its buffer.
func captureLog(t *testing.T) *syncBuffer {
	t.Helper()
	buf := &syncBuffer{}
	prev, flags := log.Writer(), log.Flags()
	log.SetOutput(buf)
	t.Cleanup(func() { log.SetOutput(prev); log.SetFlags(flags) })
	return buf
}

type syncBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *syncBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(p)
}

func (b *syncBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

func (b *syncBuffer) count(substr string) int { return strings.Count(b.String(), substr) }

func echoHandler(_ context.Context, data json.RawMessage) (any, error) { return data, nil }

func jsonEq(t testing.TB, got, want []byte) bool {
	t.Helper()
	var a, b any
	if err := json.Unmarshal(got, &a); err != nil {
		t.Fatalf("decode %s: %v", got, err)
	}
	if err := json.Unmarshal(want, &b); err != nil {
		t.Fatalf("decode %s: %v", want, err)
	}
	return deepEqualJSON(a, b)
}

func deepEqualJSON(a, b any) bool {
	ja, _ := json.Marshal(a)
	jb, _ := json.Marshal(b)
	return bytes.Equal(ja, jb)
}
