package iii

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/google/uuid"
)

// These tests check RegisterFunctionOptions.TracePayloads and TracePayloadsWhen: a
// function keeps its calls' input and output off its own "execute" span, all of them or
// those its predicate turns down, for calls routed by the engine and local calls alike.
// They run a client with telemetry on against the fake engine and read the spans it
// exports to /otel.

// payloadEvents is what an "execute" span recorded of its call's payloads: the input's
// JSON ("" when none was recorded), and whether an input and an output were recorded.
type payloadEvents struct {
	input            string
	hasInput, output bool
}

func payloadsOf(span otlpSpan) payloadEvents {
	var got payloadEvents
	if in, ok := spanEvent(span, "iii.invocation.input"); ok {
		got.hasInput = true
		got.input, _ = attr(in, "iii.payload.json").(string)
	}
	_, got.output = spanEvent(span, "iii.invocation.output")
	return got
}

// waitPayloads waits for n "execute <functionID>" spans, all of them, and returns their
// payload events. Every call the tests make has returned by then, and its span ended.
func waitPayloads(t *testing.T, oc *otelCollector, functionID string, n int) []payloadEvents {
	t.Helper()
	name := "execute " + functionID
	waitUntil(t, "spans of "+functionID, func() bool { return len(spansNamed(oc, name)) >= n })
	spans := spansNamed(oc, name)
	if len(spans) != n {
		t.Fatalf("%d spans of %s, want %d", len(spans), functionID, n)
	}
	out := make([]payloadEvents, len(spans))
	for i, s := range spans {
		out[i] = payloadsOf(s)
	}
	return out
}

// tracedEngine is a fake engine whose client exports its spans, connected and
// registered.
func tracedEngine(t *testing.T) (*fakeEngine, *otelEngine, *Client) {
	t.Helper()
	fe := newFakeEngine(t)
	e := newOtelEngine(t, fe.m.handle)
	c := e.connect(t, WithName("observe-test"), otelOn(OtelConfig{}))
	waitUntil(t, "WorkerRegistered applied", c.registeredNow)
	return fe, e, c
}

func routed(t *testing.T, fe *fakeEngine, functionID, data, traceparent string) *InvocationResultMessage {
	t.Helper()
	msg := InvokeFunctionMessage{FunctionID: functionID, Data: json.RawMessage(data)}
	if traceparent != "" {
		msg.Traceparent = &traceparent
	}
	return fe.waitResult(fe.invoke(msg))
}

// byDB admits the inputs whose "db" is "public".
func byDB(input json.RawMessage) bool {
	var in struct {
		DB string `json:"db"`
	}
	return json.Unmarshal(input, &in) == nil && in.DB == "public"
}

func TestTracePayloadsKeepAFunctionsPayloadsOffItsSpan(t *testing.T) {
	fe, e, c := tracedEngine(t)
	var asked atomic.Int32
	counted := func(json.RawMessage) bool {
		asked.Add(1)
		return true
	}
	registerLocal(t, c, "tp::default", echoHandler)
	registerLocal(t, c, "tp::on", echoHandler, RegisterFunctionOptions{TracePayloads: new(true)})
	registerLocal(t, c, "tp::off", echoHandler, RegisterFunctionOptions{TracePayloads: new(false)})
	registerLocal(t, c, "tp::when", echoHandler, RegisterFunctionOptions{TracePayloadsWhen: byDB})
	registerLocal(t, c, "tp::panics", echoHandler, RegisterFunctionOptions{TracePayloadsWhen: func(json.RawMessage) bool { panic("a predicate that panics") }})
	registerLocal(t, c, "tp::off-fails", func(context.Context, json.RawMessage) (any, error) { return nil, errors.New("boom") },
		RegisterFunctionOptions{TracePayloads: new(false)})
	// answers what the predicate admits, whatever it is asked: the decision is the input's
	registerLocal(t, c, "tp::when-input", func(context.Context, json.RawMessage) (any, error) { return map[string]string{"db": "public"}, nil },
		RegisterFunctionOptions{TracePayloadsWhen: byDB})
	registerLocal(t, c, "tp::counted", echoHandler, RegisterFunctionOptions{TracePayloadsWhen: counted})
	// observed: local calls are delivered by iii
	observer := observerInfo("o", "t::o", "", "", CaptureInput, CaptureOutput)
	for _, f := range []struct {
		id   string
		opts RegisterFunctionOptions
	}{
		{"tp::observed", RegisterFunctionOptions{}},
		{"tp::observed-off", RegisterFunctionOptions{TracePayloads: new(false)}},
		{"tp::observed-when", RegisterFunctionOptions{TracePayloadsWhen: byDB}},
	} {
		registerLocal(t, c, f.id, echoHandler, f.opts)
		addObserver(t, fe, f.id, observer)
	}

	// the option stays on the worker: the registration carries nothing new
	for _, raw := range fe.m.receivedMessages() {
		if messageType(raw) != string(MsgRegisterFunction) {
			continue
		}
		for key := range raw {
			if strings.Contains(key, "trace") {
				t.Errorf("registerfunction %s carries %q", messageID(raw), key)
			}
		}
	}

	// routed by the engine
	for _, tc := range []struct{ fn, data string }{
		{"tp::default", `{"db":"a"}`},
		{"tp::on", `{"db":"a"}`},
		{"tp::off", `{"db":"a"}`},
		{"tp::when", `{"db":"public"}`},
		{"tp::when", `{"db":"private"}`},
		{"tp::panics", `{"db":"a"}`},
		{"tp::off-fails", `{"db":"a"}`},
		{"tp::when-input", `{"db":"private"}`},
	} {
		routed(t, fe, tc.fn, tc.data, "")
	}
	// a caller's trace that is not sampled: the span does not record, so the predicate
	// is not asked; the call itself runs
	res := routed(t, fe, "tp::counted", `{"db":"a"}`, "00-"+testTraceID+"-"+testSpanID+"-00")
	if res.Error != nil || string(res.Result) != `{"db":"a"}` {
		t.Errorf("unsampled call answered %s %+v", res.Result, res.Error)
	}
	if n := asked.Load(); n != 0 {
		t.Errorf("the predicate ran %d times for an unsampled call", n)
	}
	routed(t, fe, "tp::counted", `{"db":"a"}`, "")
	if n := asked.Load(); n != 1 {
		t.Errorf("the predicate ran %d times for one sampled call", n)
	}

	// local calls
	for _, tc := range []struct{ fn, data string }{
		{"tp::default", `{"db":"a"}`},
		{"tp::on", `{"db":"a"}`},
		{"tp::off", `{"db":"b"}`},
		{"tp::when", `{"db":"private"}`},
		{"tp::when", `{"db":"public"}`},
		{"tp::observed", `{"db":"d"}`},
		{"tp::observed-off", `{"db":"d"}`},
		{"tp::observed-when", `{"db":"public"}`},
		{"tp::observed-when", `{"db":"private"}`},
		// the predicate's panic leaves the call alone
		{"tp::panics", `{"db":"c"}`},
	} {
		if out := call(t, c, CallRequest{FunctionID: tc.fn, Payload: json.RawMessage(tc.data)}); string(out) != tc.data {
			t.Errorf("%s answered %s, want %s", tc.fn, out, tc.data)
		}
	}
	if invokeFrames(fe, "tp::default") != 0 {
		t.Fatal("a local call went through the engine")
	}

	// what an observer captures is not the function's to keep: its report carries the
	// input, TracePayloads false or not
	items := fe.waitItems(4)
	reported := false
	for _, it := range items {
		reported = reported || it.FunctionID == "tp::observed-off" && string(it.Input) == `{"db":"d"}`
	}
	if !reported {
		t.Errorf("no report of tp::observed-off with its input: %+v", items)
	}

	// default and true: input and output recorded, routed or local
	for _, fn := range []string{"tp::default", "tp::on"} {
		for _, got := range waitPayloads(t, e.oc, fn, 2) {
			if got.input != `{"db":"a"}` || !got.output {
				t.Errorf("%s: %+v", fn, got)
			}
		}
	}
	// observed: recorded by default, kept out as the function says
	if got := waitPayloads(t, e.oc, "tp::observed", 1); !got[0].hasInput || !got[0].output {
		t.Errorf("tp::observed: %+v", got)
	}
	if got := waitPayloads(t, e.oc, "tp::observed-off", 1); got[0] != (payloadEvents{}) {
		t.Errorf("tp::observed-off: %+v", got)
	}
	// false, and a predicate that panics: neither, routed or local
	for _, fn := range []string{"tp::off", "tp::panics"} {
		for _, got := range waitPayloads(t, e.oc, fn, 2) {
			if got != (payloadEvents{}) {
				t.Errorf("%s: %+v", fn, got)
			}
		}
	}
	// the predicate: only the calls it admits, by their input; the output follows
	for fn, n := range map[string]int{"tp::when": 4, "tp::observed-when": 2} {
		recorded := 0
		for _, got := range waitPayloads(t, e.oc, fn, n) {
			if got.hasInput != got.output {
				t.Errorf("%s: the output does not follow the input's decision: %+v", fn, got)
			}
			if got.hasInput {
				recorded++
				if got.input != `{"db":"public"}` {
					t.Errorf("%s recorded %s", fn, got.input)
				}
			}
		}
		if recorded != n/2 {
			t.Errorf("%s recorded %d of %d calls, want %d", fn, recorded, n, n/2)
		}
	}
	// decided by the input, not by the output
	if got := waitPayloads(t, e.oc, "tp::when-input", 1); got[0] != (payloadEvents{}) {
		t.Errorf("tp::when-input: %+v", got)
	}
	// the sampled call of the counted function only
	if got := waitPayloads(t, e.oc, "tp::counted", 1); !got[0].hasInput || !got[0].output {
		t.Errorf("tp::counted: %+v", got)
	}

	// a failed call without payloads: its status and exception event stay
	waitPayloads(t, e.oc, "tp::off-fails", 1)
	failed := spansNamed(e.oc, "execute tp::off-fails")[0]
	if failed.Status.Code != 2 || failed.Status.Message != "boom" {
		t.Errorf("tp::off-fails status %+v", failed.Status)
	}
	if exc, ok := spanEvent(failed, "exception"); !ok || attr(exc, "exception.message") != "boom" {
		t.Errorf("tp::off-fails exception event %v", exc)
	}
	for _, ev := range failed.Events {
		if strings.HasPrefix(ev.Name, "iii.invocation.") {
			t.Errorf("tp::off-fails recorded %s", ev.Name)
		}
	}
}

// III_DISABLE_TRACE_PAYLOADS wins over every function: nothing is recorded, even with
// TracePayloads true, and no predicate is asked.
func TestTracePayloadsTheProcessSwitchWins(t *testing.T) {
	t.Setenv("III_DISABLE_TRACE_PAYLOADS", "1")
	fe, e, c := tracedEngine(t)
	var asked atomic.Int32
	registerLocal(t, c, "tp::on", echoHandler, RegisterFunctionOptions{TracePayloads: new(true)})
	registerLocal(t, c, "tp::counted", echoHandler, RegisterFunctionOptions{TracePayloadsWhen: func(json.RawMessage) bool {
		asked.Add(1)
		return true
	}})

	routed(t, fe, "tp::on", `{"db":"a"}`, "")
	routed(t, fe, "tp::counted", `{"db":"a"}`, "")
	if out := call(t, c, CallRequest{FunctionID: "tp::counted", Payload: json.RawMessage(`{"db":"b"}`)}); string(out) != `{"db":"b"}` {
		t.Errorf("local call answered %s", out)
	}

	// the spans are there, without payloads; the predicate was not asked
	for fn, n := range map[string]int{"tp::on": 1, "tp::counted": 2} {
		for _, got := range waitPayloads(t, e.oc, fn, n) {
			if got != (payloadEvents{}) {
				t.Errorf("%s: %+v", fn, got)
			}
		}
	}
	if n := asked.Load(); n != 0 {
		t.Errorf("the predicate ran %d times", n)
	}
}

// admits: without a rule every call records; with one, the inputs it admits; a rule that
// panics records nothing. That it runs only for a recorded call is checked above, with an
// unsampled call and III_DISABLE_TRACE_PAYLOADS.
func TestAdmits(t *testing.T) {
	public, private := json.RawMessage(`{"db":"public"}`), json.RawMessage(`{"db":"private"}`)
	if !admits(nil, private) {
		t.Error("no rule: not admitted")
	}
	if admits(byDB, private) || !admits(byDB, public) {
		t.Error("the rule is not followed")
	}
	if admits(func(json.RawMessage) bool { panic("no") }, public) {
		t.Error("a panicking rule admits")
	}
}

// TracePayloads and TracePayloadsWhen resolve to the function's rule; setting both is
// refused, since a struct has no order to say which was set last.
func TestTracePayloadsRule(t *testing.T) {
	input := json.RawMessage(`{}`)
	for _, tc := range []struct {
		name string
		opts RegisterFunctionOptions
		// rule: a rule is set; admits: what it says
		rule, admits bool
	}{
		{"default", RegisterFunctionOptions{}, false, false},
		{"true", RegisterFunctionOptions{TracePayloads: new(true)}, false, false},
		{"false", RegisterFunctionOptions{TracePayloads: new(false)}, true, false},
		{"when", RegisterFunctionOptions{TracePayloadsWhen: func(json.RawMessage) bool { return true }}, true, true},
	} {
		rule, err := tracePayloadsRule("RegisterFunction", "f", tc.opts)
		if err != nil {
			t.Fatalf("%s: %v", tc.name, err)
		}
		if (rule != nil) != tc.rule || (rule != nil && rule(input) != tc.admits) {
			t.Errorf("%s: rule set %v", tc.name, rule != nil)
		}
	}

	fe := newFakeEngine(t)
	c := fe.client()
	for _, flag := range []*bool{new(true), new(false)} {
		_, err := c.RegisterFunction("tp::both", echoHandler, RegisterFunctionOptions{TracePayloads: flag, TracePayloadsWhen: byDB})
		if err == nil || !strings.Contains(err.Error(), "at most one of TracePayloads and TracePayloadsWhen") {
			t.Errorf("both set: %v", err)
		}
	}
	if _, err := RegisterFunctionTyped(c, "tp::typed-both", func(context.Context, struct{}) (struct{}, error) { return struct{}{}, nil },
		RegisterFunctionOptions{TracePayloads: new(false), TracePayloadsWhen: byDB}); err == nil {
		t.Error("RegisterFunctionTyped accepted both")
	}
}

// Fn takes the same two options: they reach each client of the process, and Fn refuses
// a definition that sets both. The calls of a function with a marked request schema all
// go through the engine.
func TestFnTakesTheTracePayloadsOptions(t *testing.T) {
	isolateFns(t, "")
	echo := func(_ context.Context, req json.RawMessage) (json.RawMessage, error) { return req, nil }
	schema := json.RawMessage(`{"type":"object"}`)
	opts := func(id string) RegisterFunctionOptions {
		return RegisterFunctionOptions{FunctionID: id, RequestFormat: schema, ResponseFormat: schema}
	}
	off, when := opts("tp::fn-off"), opts("tp::fn-when")
	keep := false
	off.TracePayloads = &keep
	when.TracePayloadsWhen = byDB
	Fn(echo, off)
	keep = true // the definition keeps the value that it was given
	Fn(echo, when)
	marked := opts("tp::marked")
	marked.TracePayloadsWhen = byDB
	marked.RequestFormat = json.RawMessage(`{"type":"object","properties":{"done":{"type":"string","x-iii-function-ref":true}}}`)
	Fn(echo, marked)
	both := opts("tp::fn-both")
	both.TracePayloads, both.TracePayloadsWhen = &keep, byDB
	if got := fnPanic(func() { Fn(echo, both) }); !strings.Contains(got, "at most one of TracePayloads and TracePayloadsWhen") {
		t.Fatalf("both set: panic = %q", got)
	}

	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, FeatureObserveV2, FeatureLocalDispatchV1, featureFXContext, featureFXFunctionPolicy, featureFXPublication)
	e := newOtelEngine(t, fe.m.handle)
	c := e.connect(t, WithName("observe-test"), otelOn(OtelConfig{}))
	for _, id := range []string{"tp::fn-off", "tp::fn-when", "tp::marked"} {
		waitUntil(t, "mock confirmed "+id, func() bool {
			f, ok := c.observeByID.Load(id)
			return ok && f.(*functionObservers).syncedOn(c.currentEpoch())
		})
		if _, _, local := c.localTarget(id, "default"); local != (id != "tp::marked") {
			t.Fatalf("local target for %s = %t", id, local)
		}
		for _, data := range []string{`{"db":"public"}`, `{"db":"private"}`} {
			invocation, reference := uuid.New(), "scoped"
			fe.sendPublication(&InvokeFunctionMessage{InvocationID: &invocation, FunctionID: id, Data: json.RawMessage(data), FXContext: &reference}, fe.token(id, 1))
			if res := fe.waitResult(invocation); res.Error != nil || string(res.Result) != data {
				t.Fatalf("%s answered %s %+v", id, res.Result, res.Error)
			}
			if id == "tp::marked" {
				continue
			}
			if out := call(t, c, CallRequest{FunctionID: id, Payload: json.RawMessage(data)}); string(out) != data {
				t.Fatalf("%s answered %s, want %s", id, out, data)
			}
		}
	}
	for id, want := range map[string]struct{ calls, recorded int }{"tp::fn-off": {4, 0}, "tp::fn-when": {4, 2}, "tp::marked": {2, 1}} {
		recorded := 0
		for _, got := range waitPayloads(t, e.oc, id, want.calls) {
			if got != (payloadEvents{}) {
				recorded++
				if got.input != `{"db":"public"}` || !got.output {
					t.Errorf("%s: %+v", id, got)
				}
			}
		}
		if recorded != want.recorded {
			t.Errorf("%s recorded %d of %d calls, want %d", id, recorded, want.calls, want.recorded)
		}
	}
}

// A function of RegisterHTTPFunction runs no handler here: the options have no effect on
// it and the engine gets nothing of them. Setting both is refused, as for any function.
func TestTracePayloadsOnAnHTTPFunction(t *testing.T) {
	m := newMockEngine(t)
	c := connectClient(t, m)
	off := false
	predicate := func(json.RawMessage) bool {
		t.Error("the predicate was asked")
		return true
	}
	for id, opts := range map[string]RegisterFunctionOptions{
		"tp::http":      {},
		"tp::http-off":  {TracePayloads: &off},
		"tp::http-when": {TracePayloadsWhen: predicate},
	} {
		if _, err := c.RegisterHTTPFunction(id, HTTPInvocationRef{URL: "https://example.com"}, opts); err != nil {
			t.Fatal(err)
		}
		frame := waitFrame(t, m, MsgRegisterFunction, id)
		for key := range frame {
			if strings.Contains(strings.ToLower(key), "trace") {
				t.Errorf("%s: the engine got %q", id, key)
			}
		}
	}
	both := RegisterFunctionOptions{TracePayloads: &off, TracePayloadsWhen: predicate}
	if _, err := c.RegisterHTTPFunction("tp::http-both", HTTPInvocationRef{URL: "https://example.com"}, both); err == nil || !strings.Contains(err.Error(), "at most one of TracePayloads and TracePayloadsWhen") {
		t.Fatalf("both set: error = %v", err)
	}
}
