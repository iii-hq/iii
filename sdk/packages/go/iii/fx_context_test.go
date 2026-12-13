package iii

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"testing"
	"time"

	"github.com/google/uuid"
)

func TestFXContextFrames(t *testing.T) {
	b, err := os.ReadFile("../../../fixtures/fx/invocation-context-cases.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Feature    string
		Deliveries []struct {
			Name  string
			Frame json.RawMessage
		}
	}
	if err = json.Unmarshal(b, &fixture); err != nil {
		t.Fatal(err)
	}
	if fixture.Feature != featureFXContext || len(fixture.Deliveries) != 3 {
		t.Fatal("unexpected fixture")
	}
	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, FeatureObserveV2, FeatureLocalDispatchV1, fixture.Feature, featureFXPublication)
	c := fe.client()
	other := newFakeEngine(t).client()
	type arrival struct {
		ctx   context.Context
		label string
	}
	arrivals := make(chan arrival, 3)
	gate := make(chan struct{})
	defer close(gate)
	registerLocal(t, c, "hop::two", func(ctx context.Context, p json.RawMessage) (any, error) {
		select {
		case arrivals <- arrival{ctx, string(p)}:
		case <-ctx.Done():
			return nil, ctx.Err()
		}
		select {
		case <-gate:
		case <-ctx.Done():
			return nil, ctx.Err()
		}
		var action *CallAction
		if string(p) != `"restricted-a"` {
			action = &CallAction{Type: "void"}
		}
		return c.Call(ctx, CallRequest{FunctionID: "remote::child", Payload: p, Action: action, Timeout: 3 * time.Second})
	})
	hop := func(next string) Handler {
		return func(ctx context.Context, p json.RawMessage) (any, error) {
			return c.Call(ctx, CallRequest{FunctionID: next, Payload: p, Timeout: 4 * time.Second})
		}
	}
	registerLocal(t, c, "hop::one", hop("hop::two"))
	registerLocal(t, c, "orders::get", hop("hop::one"))
	// The same-worker hops are local-eligible. The mock routes scoped hops back to
	// this client over the socket so they cannot skip engine policy enforcement.
	fe.setOnFrame(func(raw map[string]json.RawMessage) {
		if kind := messageType(raw); kind != string(MsgInvokeFunction) && kind != string(MsgInvocationResult) {
			return
		}
		frame, _ := json.Marshal(raw)
		dec, err := UnmarshalMessage(frame)
		if err != nil {
			t.Error(err)
			return
		}
		if m := dec.InvokeFunction; m != nil && (m.FunctionID == "hop::one" || m.FunctionID == "hop::two") {
			if raw["publication_id"] != nil {
				t.Error("caller selected a delivery stamp")
			}
			fe.sendPublication(m, fe.token(m.FunctionID, 1))
		}
		if m := dec.InvocationResult; m != nil && (m.FunctionID == "hop::one" || m.FunctionID == "hop::two") {
			fe.send(m)
		}
	})
	want := map[string]*string{}
	var ids []uuid.UUID
	for _, d := range fixture.Deliveries {
		dec, err := UnmarshalMessage(d.Frame)
		if err != nil {
			t.Fatal(err)
		}
		m := dec.InvokeFunction
		out, err := MarshalMessage(m)
		if err != nil || !jsonEq(t, out, d.Frame) {
			t.Fatal("fixture roundtrip failed")
		}
		m.Data, _ = json.Marshal(d.Name)
		want[string(m.Data)] = m.FXContext
		if m.FXContext != nil {
			id := uuid.New()
			m.InvocationID = &id
			fe.sendPublication(m, fe.token(m.FunctionID, 1))
			ids = append(ids, id)
		} else {
			ids = append(ids, fe.invoke(*m))
		}
	}
	var saved context.Context
	for range ids {
		select {
		case a := <-arrivals:
			if want[a.label] != nil {
				saved = a.ctx
			}
		case <-time.After(3 * time.Second):
			t.Fatal("same-worker hops did not overlap")
		}
	}
	req := CallRequest{FunctionID: "remote::independent", Action: &CallAction{Type: "void"}}
	if _, err := other.Call(saved, req); !errors.Is(err, errFXConnection) {
		t.Fatal("foreign connection accepted")
	}
	cancelled, cancel := context.WithCancel(saved)
	cancel()
	if _, err := c.Call(cancelled, req); !errors.Is(err, context.Canceled) {
		t.Fatal("cancelled continuation accepted")
	}
	if _, err := c.Call(context.Background(), req); err != nil {
		t.Fatal(err)
	}
	independent := fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == req.FunctionID })
	if independent[0].InvokeFunction.FXContext != nil {
		t.Fatal("background inherited a reference")
	}
	for _, hopID := range []string{"hop::one", "hop::two"} {
		seen := map[string]bool{}
		for _, d := range fe.frames(MsgInvokeFunction) {
			m := d.InvokeFunction
			if m.FunctionID != hopID {
				continue
			}
			label := string(m.Data)
			ref := want[label]
			if ref == nil || m.FXContext == nil || *ref != *m.FXContext || seen[label] {
				t.Fatalf("%s: unexpected routed hop for %s", hopID, label)
			}
			seen[label] = true
		}
		for label, ref := range want {
			if seen[label] != (ref != nil) {
				t.Errorf("%s: routed hop for %s = %t, scoped = %t", hopID, label, seen[label], ref != nil)
			}
		}
	}
	for range ids {
		gate <- struct{}{}
	}
	frames := fe.waitFrames(MsgInvokeFunction, 3, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == "remote::child" })
	for _, d := range frames {
		m := d.InvokeFunction
		key := string(m.Data)
		ref, ok := want[key]
		if !ok || (ref == nil) != (m.FXContext == nil) || (ref != nil && *ref != *m.FXContext) {
			t.Fatal("wrong child context")
		}
		delete(want, key)
		if m.InvocationID != nil {
			fe.send(&InvocationResultMessage{InvocationID: *m.InvocationID, Result: json.RawMessage(`true`)})
		}
	}
	for _, id := range ids {
		if r := fe.waitResult(id); r.Error != nil {
			t.Fatal(r.Error.Code)
		}
	}
	fe.reconnect(c)
	if _, err := c.Call(saved, req); !errors.Is(err, errFXConnection) {
		t.Fatal("previous connection accepted")
	}
}
