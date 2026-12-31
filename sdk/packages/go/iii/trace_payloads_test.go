package iii

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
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

// TraceErrorDetails false: the span of a failed call says that it failed and the type of
// its error, and nothing of its text; the caller gets the whole error.
func TestTraceErrorDetailsKeepAFunctionsErrorsOffItsSpan(t *testing.T) {
	const secret = "hunter2" // what only the errors of the handlers say
	fe, e, c := tracedEngine(t)
	returns := func(err error) Handler {
		return func(context.Context, json.RawMessage) (any, error) { return nil, err }
	}
	plain := returns(errors.New("bad " + secret))
	off := RegisterFunctionOptions{TraceErrorDetails: new(false)}
	functions := []struct {
		id, wantType, wantCode string
		quoted                 bool
	}{
		{"ted::default", "*errors.errorString", "invocation_failed", true},
		{"ted::on", "*errors.errorString", "invocation_failed", true},
		{"ted::off", "*errors.errorString", "invocation_failed", false},
		{"ted::off-code", "E_BAD", "E_BAD", false},
		{"ted::off-panics", "*errors.errorString", "invocation_failed", false},
		{"ted::off-observed", "*errors.errorString", "invocation_failed", false},
	}
	registerLocal(t, c, "ted::default", plain)
	registerLocal(t, c, "ted::on", plain, RegisterFunctionOptions{TraceErrorDetails: new(true)})
	registerLocal(t, c, "ted::off", plain, off)
	registerLocal(t, c, "ted::off-code", returns(&InvocationError{
		Code: "E_BAD", Message: "bad " + secret, Stacktrace: "at " + secret,
		Details: &map[string]json.RawMessage{"input": json.RawMessage(`"` + secret + `"`)},
	}), off)
	registerLocal(t, c, "ted::off-panics", func(context.Context, json.RawMessage) (any, error) { panic("bad " + secret) }, off)
	registerLocal(t, c, "ted::off-observed", plain, off)
	addObserver(t, fe, "ted::off-observed", observerInfo("o", "t::o", "", "", CaptureError))
	registerLocal(t, c, "ted::off-ok", echoHandler, off)
	// the decoding error quotes the input, which TracePayloads keeps off the span
	if _, err := RegisterFunctionTyped(c, "ted::off-typed", func(context.Context, struct{ N level }) (struct{}, error) { return struct{}{}, nil },
		RegisterFunctionOptions{TraceErrorDetails: new(false), TracePayloads: new(false)}); err != nil {
		t.Fatal(err)
	}

	// the option stays on the worker: the registration carries nothing new
	for _, raw := range fe.m.receivedMessages() {
		if messageType(raw) != string(MsgRegisterFunction) {
			continue
		}
		for key := range raw {
			if strings.Contains(strings.ToLower(key), "trace") {
				t.Errorf("registerfunction %s carries %q", messageID(raw), key)
			}
		}
	}

	// the caller gets the whole error, routed or local
	for _, f := range functions {
		res := routed(t, fe, f.id, `{"db":"a"}`, "")
		if res.Error == nil || res.Error.Code != f.wantCode || !strings.Contains(res.Error.Message, secret) {
			t.Errorf("%s answered %+v", f.id, res.Error)
		}
		_, err := c.Call(context.Background(), CallRequest{FunctionID: f.id, Payload: json.RawMessage(`{"db":"a"}`)})
		var ie *InvocationError
		if !errors.As(err, &ie) || ie.Code != f.wantCode || !strings.Contains(ie.Message, secret) {
			t.Errorf("%s failed with %v", f.id, err)
		}
	}
	if res := routed(t, fe, "ted::off-typed", `{"n":"`+secret+`"}`, ""); res.Error == nil || !strings.Contains(res.Error.Message, secret) {
		t.Errorf("ted::off-typed answered %+v", res.Error)
	}
	if res := routed(t, fe, "ted::off-ok", `{"db":"a"}`, ""); res.Error != nil {
		t.Errorf("ted::off-ok answered %+v", res.Error)
	}

	for _, f := range functions {
		waitPayloads(t, e.oc, f.id, 2)
		for _, span := range spansNamed(e.oc, "execute "+f.id) {
			exc, _ := spanEvent(span, "exception")
			out, hasOutput := spanEvent(span, "iii.invocation.output")
			if span.Status.Code != 2 || attr(exc, "exception.type") != f.wantType {
				t.Errorf("%s: status %+v, exception %v", f.id, span.Status, exc)
			}
			if f.quoted {
				message, _ := attr(exc, "exception.message").(string)
				if !strings.Contains(span.Status.Message, secret) || !strings.Contains(message, secret) ||
					attr(out, "iii.payload.json") != `{"error":"bad `+secret+`"}` {
					t.Errorf("%s: %+v", f.id, span)
				}
				continue
			}
			if span.Status.Message != "" || len(exc) != 1 || strings.Contains(fmt.Sprintf("%+v", span), secret) {
				t.Errorf("%s recorded the error: %+v", f.id, span)
			}
			// the payloads stay TracePayloads' to decide
			if !hasOutput || attr(out, "iii.payload.ok") != false {
				t.Errorf("%s: output event %v", f.id, out)
			}
		}
	}
	waitPayloads(t, e.oc, "ted::off-typed", 1)
	typed := spansNamed(e.oc, "execute ted::off-typed")[0]
	if typed.Status.Code != 2 || strings.Contains(fmt.Sprintf("%+v", typed), secret) {
		t.Errorf("ted::off-typed: %+v", typed)
	}
	// a call that succeeds is recorded as ever
	if got := waitPayloads(t, e.oc, "ted::off-ok", 1); !got[0].hasInput || !got[0].output {
		t.Errorf("ted::off-ok: %+v", got)
	}
	if ok := spansNamed(e.oc, "execute ted::off-ok")[0]; ok.Status.Code != 1 {
		t.Errorf("ted::off-ok status %+v", ok.Status)
	}
}

// level is a string a typed handler refuses with an error that quotes it.
type level string

func (l *level) UnmarshalText(text []byte) error { return fmt.Errorf("unknown level %q", text) }

// A function that Fn defines takes the option, as it was when Fn got it.
// errorVectorsPath is sdk/fixtures/trace/error-details.json, relative to this package:
// the vectors every SDK runs.
var errorVectorsPath = filepath.Join("..", "..", "..", "fixtures", "trace", "error-details.json")

func TestTraceErrorDetailsVectors(t *testing.T) {
	raw, err := os.ReadFile(errorVectorsPath)
	if err != nil {
		t.Fatal(err)
	}
	type coded struct{ Code, Message string }
	var vectors struct {
		Cases []struct {
			Note   string
			Error  coded
			Expect struct {
				Status struct {
					Error       bool
					Description string
				}
				Exception map[string]any
				Output    struct {
					JSON any
					OK   bool
				}
				Caller coded
			}
		}
	}
	if err := json.Unmarshal(raw, &vectors); err != nil {
		t.Fatal(err)
	}
	if len(vectors.Cases) < 3 {
		t.Fatalf("found %d cases in %s, expected the full set", len(vectors.Cases), errorVectorsPath)
	}
	fe, e, c := tracedEngine(t)
	for n, tc := range vectors.Cases {
		t.Run(tc.Note, func(t *testing.T) {
			id, want := fmt.Sprintf("ted::vector-%d", n), tc.Expect
			registerLocal(t, c, id, func(context.Context, json.RawMessage) (any, error) {
				return nil, &InvocationError{Code: tc.Error.Code, Message: tc.Error.Message}
			}, RegisterFunctionOptions{TraceErrorDetails: new(false)})
			res := routed(t, fe, id, `{}`, "")
			if res.Error == nil || (coded{res.Error.Code, res.Error.Message}) != want.Caller {
				t.Errorf("answered %+v, want %+v", res.Error, want.Caller)
			}
			_, err := c.Call(context.Background(), CallRequest{FunctionID: id, Payload: json.RawMessage(`{}`)})
			var ie *InvocationError
			if !errors.As(err, &ie) || (coded{ie.Code, ie.Message}) != want.Caller {
				t.Errorf("failed with %v, want %+v", err, want.Caller)
			}

			waitPayloads(t, e.oc, id, 2)
			for _, span := range spansNamed(e.oc, "execute "+id) {
				if (span.Status.Code == 2) != want.Status.Error || span.Status.Message != want.Status.Description {
					t.Errorf("status %+v, want %+v", span.Status, want.Status)
				}
				var exceptions []map[string]any
				for _, event := range span.Events {
					if event.Name == "exception" {
						attrs := map[string]any{}
						for _, kv := range event.Attributes {
							attrs[kv.Key] = attr(event.Attributes, kv.Key)
						}
						exceptions = append(exceptions, attrs)
					}
				}
				if !reflect.DeepEqual(exceptions, []map[string]any{want.Exception}) {
					t.Errorf("exception events %v, want one of %v", exceptions, want.Exception)
				}
				out, _ := spanEvent(span, "iii.invocation.output")
				text, _ := attr(out, "iii.payload.json").(string)
				var output any
				if err := json.Unmarshal([]byte(text), &output); err != nil || !reflect.DeepEqual(output, want.Output.JSON) {
					t.Errorf("output %q, want %v", text, want.Output.JSON)
				}
				if attr(out, "iii.payload.ok") != want.Output.OK {
					t.Errorf("iii.payload.ok %v, want %v", attr(out, "iii.payload.ok"), want.Output.OK)
				}
			}
		})
	}
}

type codedByItsAuthor struct{ Code string }

func (e *codedByItsAuthor) Error() string { return e.Code }

func TestErrorTypeIsTheCodeOfAnErrorThatCarriesOne(t *testing.T) {
	for want, err := range map[string]error{
		"E_BAD":                     fmt.Errorf("wrapped: %w", &InvocationError{Code: "E_BAD"}),
		CodeStreamAborted:           streamError(CodeStreamAborted, "gone"),
		"ROUTE_CONFLICT":            ObserveRejection("ROUTE_CONFLICT", "taken"),
		"WORKER_NAMESPACE_CONFLICT": &RegistrationRejectedError{Code: "WORKER_NAMESPACE_CONFLICT"},
		"*iii.InvocationError":      &InvocationError{Message: "no code"},
		"*errors.errorString":       errors.New("plain"),
		// the Code of any other error is its author's, and can hold any text
		"*iii.codedByItsAuthor": &codedByItsAuthor{Code: "typed text"},
	} {
		if got := errorType(err); got != want {
			t.Errorf("errorType(%v) = %q, want %q", err, got, want)
		}
	}
}

func TestFnTakesTheTraceErrorDetailsOption(t *testing.T) {
	isolateFns(t, "")
	keep := false
	Fn(func(context.Context, struct{ N int }) (struct{}, error) { return struct{}{}, errors.New("bad hunter2") },
		RegisterFunctionOptions{FunctionID: "ted::fn", TraceErrorDetails: &keep})
	keep = true
	fe, e, c := tracedEngine(t)
	waitUntil(t, "the registration", func() bool {
		_, _, local := c.localTarget("ted::fn", "default")
		return local
	})
	if res := routed(t, fe, "ted::fn", `{}`, ""); res.Error == nil || res.Error.Message != "bad hunter2" {
		t.Errorf("answered %+v", res.Error)
	}
	waitPayloads(t, e.oc, "ted::fn", 1)
	if span := spansNamed(e.oc, "execute ted::fn")[0]; span.Status.Code != 2 || strings.Contains(fmt.Sprintf("%+v", span), "hunter2") {
		t.Errorf("recorded the error: %+v", span)
	}
}

// The failure of a local call nobody waits for is logged with the error, or with its
// code alone when the function omits error details.
func TestTraceErrorDetailsKeepAnErrorOutOfTheLog(t *testing.T) {
	logs := captureLog(t)
	fe := newFakeEngine(t)
	c := fe.client()
	fails := func(context.Context, json.RawMessage) (any, error) { return nil, errors.New("bad hunter2") }
	registerLocal(t, c, "ted::default", fails)
	registerLocal(t, c, "ted::off", fails, RegisterFunctionOptions{TraceErrorDetails: new(false)})
	for id, want := range map[string]string{
		"ted::default": `error invoking function "ted::default": invocation_failed: bad hunter2` + "\n",
		"ted::off":     `error invoking function "ted::off": invocation_failed` + "\n",
	} {
		if _, err := c.Call(context.Background(), CallRequest{FunctionID: id, Payload: json.RawMessage(`{}`), Action: VoidAction()}); err != nil {
			t.Fatal(err)
		}
		waitUntil(t, "the log of "+id, func() bool { return strings.Contains(logs.String(), want) })
	}
	// the text is on the line of the function that records it, and nowhere else
	if n := strings.Count(logs.String(), "hunter2"); n != 1 {
		t.Errorf("the error's text is logged %d times, want once:\n%s", n, logs.String())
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
