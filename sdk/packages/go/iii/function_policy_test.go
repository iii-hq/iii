package iii

import (
	"context"
	"encoding/json"
	"github.com/google/uuid"
	"strings"
	"testing"
	"time"
)

func TestFnWithBoundRejectsInvalidBounds(t *testing.T) {
	isolateFns(t, "")
	for _, tc := range []struct {
		name  string
		bound FnBound
	}{
		{"nil", nil},
		{"typed nil", (*InlineFnBound)(nil)},
		{"blank name", NamedFnBound("")},
		{"malformed name", NamedFnBound("other::tier")},
		{"missing grade", InlineFnBound{}},
		{"bad grade", InlineFnBound{Grade: "unknown"}},
		{"bad grant", InlineFnBound{Grade: FxGradeDeclared, Effects: FxEffects{Read: &FxGrant{All: true, Names: []string{"orders"}}}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got := fnPanic(func() {
				FnWithBound(fnTestCreate, tc.bound, RegisterFunctionOptions{FunctionID: "policy::invalid"})
			})
			if !strings.Contains(got, "invalid bound") {
				t.Fatalf("panic = %q", got)
			}
		})
	}
	if got := fnPanic(func() {
		FnWithBound(fnTestCreate, NamedFnBound("read-only"), RegisterFunctionOptions{}, RegisterFunctionOptions{})
	}); !strings.Contains(got, "at most one RegisterFunctionOptions") {
		t.Fatalf("panic = %q", got)
	}
}

func TestFnPolicyNegotiationAndReplay(t *testing.T) {
	isolateFns(t, "")
	fe := newFakeEngine(t)
	// Read pre-ack frames instead of blocking the socket's read loop in greet.
	fe.m.mu.Lock()
	fe.m.onConnect = nil
	fe.m.mu.Unlock()

	type input struct {
		Done PayloadFunctionRef[int, int] `json:"done"`
	}
	Fn(func(context.Context, input) (int, error) { return 1, nil }, RegisterFunctionOptions{FunctionID: "policy::ref"})
	read := &FxGrant{Names: []string{"orders:Item"}}
	unknown := &FxGrant{Names: []string{"orders::get"}}
	bound := &InlineFnBound{Grade: FxGradeDeclared, Effects: FxEffects{Read: read}, Unknown: unknown}
	FnWithBound(fnTestCreate, bound, RegisterFunctionOptions{FunctionID: "policy::inline"})
	bound.Grade = FxGrade("changed")
	read.Names[0] = "after:Fn"
	unknown.Names[0] = "after::Fn"
	// A positional options value still works, and a data key with the marker's
	// name must not turn a plain function into a policy-bearing one.
	Fn(fnTestCreate, RegisterFunctionOptions{"policy::plain", nil, nil, "", json.RawMessage(`{"type":"object","properties":{"x-iii-function-ref":{"type":"string"}},"examples":[{"x-iii-function-ref":true}]}`), nil, nil, false, nil, nil, nil})
	Fn(fnTestCreate, RegisterFunctionOptions{FunctionID: "zz::ack-barrier", ArgsFormat: json.RawMessage(`{"type":"object"}`)})

	c := fe.newClient()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	if err := c.Connect(ctx); err != nil {
		t.Fatal(err)
	}
	reg := func(id string) *RegisterFunctionMessage {
		t.Helper()
		return fe.waitFrames(MsgRegisterFunction, 1, func(d *DecodedMessage) bool { return d.RegisterFunction.ID == id })[0].RegisterFunction
	}
	assertUnpublished := func(ids ...string) {
		t.Helper()
		for _, r := range fe.frames(MsgRegisterFunction) {
			for _, id := range ids {
				if r.RegisterFunction.ID == id {
					t.Fatalf("unexpected registration of %s", id)
				}
			}
		}
	}
	ack := func(features ...string) {
		t.Helper()
		fe.send(&WorkerRegisteredMessage{WorkerID: "worker-1", Features: append([]string{FeatureObserveV1, FeatureObserveV2, FeatureLocalDispatchV1}, features...)})
		reg("zz::ack-barrier")
	}
	assertPolicy := func() {
		t.Helper()
		want := json.RawMessage(`{"grade":"declared","effects":{"read":["orders:Item"]},"unknown":["orders::get"]}`)
		if r := reg("policy::inline"); !jsonEq(t, r.Bound, want) {
			t.Fatalf("inline bound = %s", r.Bound)
		}
		if r := reg("policy::ref"); len(r.Bound) != 0 || !hasFunctionRefSchema(r.RequestFormat) {
			t.Fatalf("ref registration has bound %s and schema %s", r.Bound, r.RequestFormat)
		}
	}
	assertPlain := func() {
		t.Helper()
		if frame := waitFrame(t, fe.m, MsgRegisterFunction, "policy::plain"); frame["bound"] != nil {
			t.Fatalf("plain registration sent bound = %s", frame["bound"])
		}
	}
	// The socket is open: nothing registers before the engine's WorkerRegistered.
	connected := func() {
		t.Helper()
		fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == FnRegisterWorker })
	}
	connected()
	assertUnpublished("policy::plain", "policy::inline", "policy::ref")
	ack(featureFXFunctionPolicy, featureFXPublication)
	assertPlain()
	assertPolicy()
	FnWithBound(fnTestCreate, NamedFnBound("read-only"), RegisterFunctionOptions{FunctionID: "policy::named"})
	if got := string(reg("policy::named").Bound); got != `"read-only"` {
		t.Fatalf("named bound = %s", got)
	}
	// The mock enables local dispatch in its confirmations. Only the unbounded
	// barrier, which also registered after the ack, may honor that confirmation.
	for _, id := range []string{"zz::ack-barrier", "policy::inline", "policy::ref"} {
		waitUntil(t, "mock confirmed "+id, func() bool {
			f, ok := c.observeByID.Load(id)
			return ok && f.(*functionObservers).syncedOn(c.currentEpoch())
		})
		if _, _, got := c.localTarget(id, "default"); got != (id == "zz::ack-barrier") {
			t.Fatalf("local target for %s = %t", id, got)
		}
	}

	// Downgrade: replay must not use the previous acknowledgment, and a live
	// definition (including one made after the new ack) is also withheld.
	fe.m.closeActiveConnection()
	fe.m.clear()
	connected()
	FnWithBound(fnTestCreate, NamedFnBound("read-only"), RegisterFunctionOptions{FunctionID: "policy::before-ack"})
	assertUnpublished("policy::plain", "policy::inline", "policy::ref", "policy::named", "policy::before-ack")
	ack(featureFXContext) // scoped deliveries alone are not function-policy support
	assertPlain()
	FnWithBound(fnTestCreate, NamedFnBound("read-only"), RegisterFunctionOptions{FunctionID: "policy::after-ack"})
	id := fe.invoke(InvokeFunctionMessage{FunctionID: "policy::after-ack"})
	if got := fe.waitResult(id); got.Error == nil || got.Error.Code != "FX_DENIED" {
		t.Fatalf("unexpected invocation result: %+v", got)
	}
	assertUnpublished("policy::inline", "policy::ref", "policy::named", "policy::before-ack", "policy::after-ack")

	// A later supporting socket publishes the same snapshot and the definitions
	// that could not be published on the previous socket.
	fe.m.closeActiveConnection()
	fe.m.clear()
	connected()
	assertUnpublished("policy::plain", "policy::inline", "policy::ref", "policy::named", "policy::before-ack", "policy::after-ack")
	ack(featureFXFunctionPolicy, featureFXPublication)
	assertPlain()
	assertPolicy()
	for _, id := range []string{"policy::named", "policy::before-ack", "policy::after-ack"} {
		if got := string(reg(id).Bound); got != `"read-only"` {
			t.Fatalf("%s bound = %s", id, got)
		}
	}
}

func TestFunctionPolicySchemaDetection(t *testing.T) {
	for _, tc := range []struct {
		schema string
		marked bool
	}{
		{`{"type":"string"}`, false},
		{`{"const":{"x-iii-function-ref":true}}`, false},
		{`{"properties":{"x-iii-function-ref":{"type":"string"}}}`, false},
		{`{"$ref":"#/$defs/Cb","$defs":{"Cb":{"type":"string","x-iii-function-ref":true}}}`, true},
		{`{"oneOf":[{"type":"null"},{"type":"string","x-iii-function-ref":true}]}`, true},
		{`{"x-iii-function-ref":null}`, true},
		{`{"properties":{"ref":{"type":"string","x-iii-function-ref":true}},"examples":[1e1000]}`, true},
	} {
		if got := hasFunctionRefSchema(json.RawMessage(tc.schema)); got != tc.marked {
			t.Errorf("policy-bearing = %t for %s, want %t", got, tc.schema, tc.marked)
		}
	}
}

func TestPayloadFunctionRefJSONAndSchema(t *testing.T) {
	type Ref = PayloadFunctionRef[int, string]
	ref := Ref("orders::get")
	if raw, err := json.Marshal(ref); err != nil || string(raw) != `"orders::get"` {
		t.Fatalf("marshal = %s, %v", raw, err)
	}
	for _, raw := range []string{`null`, `123`, `{ "id": "secret::value" }`, `" "`, `"\ud800"`, `""`} {
		if err := json.Unmarshal([]byte(raw), &ref); err != errPayloadFunctionID || ref.ID() != "orders::get" {
			t.Fatalf("invalid reference changed destination or emitted a different error: %v", err)
		}
	}
	if err := json.Unmarshal([]byte(`"orders::list"`), &ref); err != nil || ref.ID() != "orders::list" {
		t.Fatalf("unmarshal = %s, %v", ref.ID(), err)
	}
	want := json.RawMessage(`{"type":"string","x-iii-function-ref":true}`)
	if s, err := InferSchema[*Ref](); err != nil || !jsonEq(t, s, want) {
		t.Fatalf("reference schema = %s, %v", s, err)
	}
	type input struct {
		Done Ref    `json:"done"`
		Next *Ref   `json:"next,omitempty"`
		ID   string `json:"id"`
	}
	schema, err := InferSchema[input]()
	if err != nil {
		t.Fatal(err)
	}
	var obj struct {
		Properties map[string]json.RawMessage `json:"properties"`
		Required   []string                   `json:"required"`
	}
	if err := json.Unmarshal(schema, &obj); err != nil || !jsonEq(t, obj.Properties["done"], want) || !jsonEq(t, obj.Properties["next"], want) || hasFunctionRefSchema(obj.Properties["id"]) {
		t.Fatalf("incorrect inferred properties: %s (%v)", schema, err)
	}
	if strings.Join(obj.Required, ",") != "done,id" {
		t.Fatalf("required fields = %v", obj.Required)
	}
	if raw, err := json.Marshal(input{Done: ref}); err != nil || string(raw) != `{"done":"orders::list","id":""}` {
		t.Fatalf("optional field was not omitted: %s (%v)", raw, err)
	}
}

func TestPayloadFunctionRefCallRoutesWithContext(t *testing.T) {
	isolateFns(t, "")
	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, FeatureObserveV2, FeatureLocalDispatchV1, featureFXContext, featureFXFunctionPolicy, featureFXPublication)
	type input struct {
		Done PayloadFunctionRef[int, string] `json:"done"`
	}
	Fn(func(ctx context.Context, p input) (string, error) {
		return p.Done.Call(ctx, 5, CallRequest{Metadata: json.RawMessage(`{"from":"callback"}`), Timeout: 2 * time.Second})
	}, RegisterFunctionOptions{FunctionID: "policy::call"})
	c := fe.client()
	registerLocal(t, c, "policy::target", func(context.Context, json.RawMessage) (any, error) { return "local", nil })
	fe.waitFrames(MsgRegisterFunction, 1, func(d *DecodedMessage) bool { return d.RegisterFunction.ID == "policy::call" })

	token := "mock-scoped-invocation"
	parent := uuid.New()
	fe.sendPublication(&InvokeFunctionMessage{InvocationID: &parent, FunctionID: "policy::call", Data: json.RawMessage(`{"done":"policy::target"}`), FXContext: &token}, fe.token("policy::call", 1))
	child := fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == "policy::target" })[0].InvokeFunction
	if child.FXContext == nil || *child.FXContext != token || child.InvocationID == nil || string(child.Data) != `5` || string(child.Metadata) != `{"from":"callback"}` {
		t.Fatalf("incorrect routed child: %+v", child)
	}
	fe.send(&InvocationResultMessage{InvocationID: *child.InvocationID, Result: json.RawMessage(`"routed"`)})
	if got := fe.waitResult(parent); got.Error != nil || string(got.Result) != `"routed"` {
		t.Fatalf("incorrect parent result: %+v", got)
	}
}

func TestPayloadFunctionRefCallResolvesBuiltinsInWorkerNamespace(t *testing.T) {
	isolateFns(t, "")
	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, FeatureObserveV2, FeatureLocalDispatchV1, featureFXContext, featureFXFunctionPolicy, featureFXPublication)
	type input struct {
		Engine PayloadFunctionRef[int, string] `json:"engine"`
		Config PayloadFunctionRef[int, string] `json:"config"`
	}
	Fn(func(ctx context.Context, p input) (string, error) {
		go func() { _, _ = p.Engine.Call(ctx, 1, CallRequest{Timeout: time.Second}) }()
		go func() { _, _ = p.Config.Call(ctx, 1, CallRequest{Timeout: time.Second}) }()
		return "ok", nil
	}, RegisterFunctionOptions{FunctionID: "policy::builtins"})
	c := fe.client(WithNamespace("scoped"))
	registerLocal(t, c, "policy::target", func(context.Context, json.RawMessage) (any, error) { return "local", nil })
	fe.waitFrames(MsgRegisterFunction, 1, func(d *DecodedMessage) bool { return d.RegisterFunction.ID == "policy::builtins" })

	token := "mock-scoped-invocation"
	parent := uuid.New()
	fe.sendPublication(&InvokeFunctionMessage{InvocationID: &parent, FunctionID: "policy::builtins", Data: json.RawMessage(`{"engine":"engine::queue::list_topics","config":"configuration::custom"}`), FXContext: &token}, fe.token("policy::builtins", 1))
	for _, id := range []string{"engine::queue::list_topics", "configuration::custom"} {
		child := fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == id })[0].InvokeFunction
		if child.Namespace != "scoped" {
			t.Fatalf("%s sent to namespace %q, want scoped", id, child.Namespace)
		}
	}
}
