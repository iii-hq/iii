package iii

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"reflect"
	"testing"
	"time"

	"github.com/google/uuid"
)

// Both public error values were comparable before the details field was added.
var _ map[ErrorBody]struct{}
var _ map[InvocationError]struct{}

func TestRemoteFailureDetailsRoundTrip(t *testing.T) {
	data, err := os.ReadFile("../../../fixtures/fx/error-details-cases.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Cases []struct {
			Name  string
			Error json.RawMessage
		}
	}
	if err := json.Unmarshal(data, &fixture); err != nil || len(fixture.Cases) < 3 {
		t.Fatalf("invalid fixture: %v", err)
	}
	for _, tc := range fixture.Cases {
		t.Run(tc.Name, func(t *testing.T) {
			fe := newFakeEngine(t)
			c := fe.client()
			registerLocal(t, c, "relay::run", func(ctx context.Context, _ json.RawMessage) (any, error) {
				ctx, cancel := context.WithTimeout(ctx, 3*time.Second)
				defer cancel()
				_, err := c.Call(ctx, CallRequest{FunctionID: "remote::fail", Dispatch: DispatchRemote})
				var ie *InvocationError
				if !errors.As(err, &ie) || ie.FunctionID != "remote::fail" {
					return nil, fmt.Errorf("unexpected remote failure: %v", err)
				}
				return nil, err
			})
			parent := uuid.New()
			fe.send(&InvokeFunctionMessage{InvocationID: &parent, FunctionID: "relay::run", Data: json.RawMessage(`{}`)})
			child := fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == "remote::fail" })[0].InvokeFunction
			fe.sendRaw(fmt.Sprintf(`{"type":"invocationresult","invocation_id":%q,"function_id":"remote::fail","error":%s}`, child.InvocationID.String(), tc.Error))
			fe.waitFrames(MsgInvocationResult, 1, func(d *DecodedMessage) bool { return d.InvocationResult.InvocationID == parent })
			for _, frame := range fe.m.receivedMessages() {
				if messageType(frame) != string(MsgInvocationResult) || stringField(frame, "invocation_id") != parent.String() {
					continue
				}
				var got, want map[string]any
				if err := json.Unmarshal(frame["error"], &got); err != nil {
					t.Fatal(err)
				}
				if err := json.Unmarshal(tc.Error, &want); err != nil {
					t.Fatal(err)
				}
				if !reflect.DeepEqual(got, want) {
					t.Fatalf("error = %s, want %s", frame["error"], tc.Error)
				}
				return
			}
			t.Fatal("missing relay response")
		})
	}
}

func TestConcurrentNestedCallerFrames(t *testing.T) {
	fe := newFakeEngine(t)
	c := fe.client()
	a, b := uuid.New(), uuid.New()
	inputs := map[string]*uuid.UUID{"parent::a": &a, "parent::b": &b, "parent::void": nil}
	for fn, id := range inputs {
		payload, err := json.Marshal(fn)
		if err != nil {
			t.Fatal(err)
		}
		registerLocal(t, c, fn, func(ctx context.Context, _ json.RawMessage) (any, error) {
			ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
			defer cancel()
			if _, err := c.Call(ctx, CallRequest{FunctionID: "nested::await", Payload: payload, Dispatch: DispatchRemote}); err != nil {
				return nil, err
			}
			if _, err := c.Call(ctx, CallRequest{FunctionID: "nested::void", Payload: payload, Action: VoidAction(), Dispatch: DispatchRemote}); err != nil {
				return nil, err
			}
			return c.Call(context.Background(), CallRequest{FunctionID: "nested::detached", Payload: payload, Action: VoidAction(), Dispatch: DispatchRemote})
		})
		fe.send(&InvokeFunctionMessage{FunctionID: fn, InvocationID: id, Data: json.RawMessage(`{}`)})
	}
	// Hold all replies until every handler is inside its awaited call.
	frames := func(fn string) []*DecodedMessage {
		return fe.waitFrames(MsgInvokeFunction, len(inputs), func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == fn })
	}
	parents := map[string]string{}
	ids := map[string]bool{a.String(): true, b.String(): true}
	for _, d := range frames("nested::await") {
		f := d.InvokeFunction
		var fn string
		if err := json.Unmarshal(f.Data, &fn); err != nil {
			t.Fatal(err)
		}
		id, ok := inputs[fn]
		if !ok || f.Caller == nil || f.Caller.FunctionID != fn || f.InvocationID == nil {
			t.Fatalf("unexpected frame: %+v", f)
		}
		parent := f.Caller.InvocationID
		if parent == "" || (id != nil && parent != id.String()) || (id == nil && ids[parent]) || parents[fn] != "" {
			t.Fatalf("unexpected parent for %s: %q", fn, parent)
		}
		parents[fn] = parent
		ids[parent] = true
		child := f.InvocationID.String()
		if ids[child] {
			t.Fatalf("reused invocation ID: %s", child)
		}
		ids[child] = true
		fe.send(&InvocationResultMessage{InvocationID: *f.InvocationID, FunctionID: f.FunctionID, Result: json.RawMessage(`null`)})
	}
	for _, d := range frames("nested::void") {
		f := d.InvokeFunction
		var fn string
		if err := json.Unmarshal(f.Data, &fn); err != nil {
			t.Fatal(err)
		}
		if f.InvocationID != nil || f.Caller == nil || f.Caller.FunctionID != fn || f.Caller.InvocationID != parents[fn] {
			t.Fatalf("void frame: %+v", f)
		}
		delete(parents, fn)
	}
	if len(parents) != 0 {
		t.Fatalf("missing void frames: %v", parents)
	}
	for _, d := range frames("nested::detached") {
		if d.InvokeFunction.Caller != nil {
			t.Fatal("fresh background context carried caller")
		}
	}
}
