package iii

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"slices"
	"sync/atomic"
	"testing"
	"testing/synctest"

	"github.com/google/uuid"
)

// The mock admits A and holds its delivery while the SDK retires A and
// publishes B. Only the UUIDs are rebound: all wire shapes and expectations
// come from the shared fixture, including the engine's prefixed name.
func TestPublicationSharedFixture(t *testing.T) {
	var fixture struct {
		Feature, Field, Namespace string
		Submitted                 string          `json:"submitted_id"`
		Effective                 string          `json:"effective_id"`
		A                         json.RawMessage `json:"register_a"`
		B                         json.RawMessage `json:"register_b"`
		Accept                    json.RawMessage `json:"accepted_b"`
		Reject                    json.RawMessage `json:"rejected_a"`
		Deliveries                []struct {
			Name, Expected string
			Frame          json.RawMessage
		} `json:"deliveries_after_b"`
		Ordinary json.RawMessage `json:"ordinary_delivery"`
	}
	data, err := os.ReadFile("../../../fixtures/fx/publication-v1.json")
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(data, &fixture); err != nil {
		t.Fatal(err)
	}
	// The registrations of the fixture have a bound; one of this SDK has a marked schema.
	for _, frame := range []*json.RawMessage{&fixture.A, &fixture.B} {
		*frame = bytes.Replace(*frame, []byte(`"bound":"read-only"`), []byte(`"request_format":{"x-iii-function-ref":true}`), 1)
	}
	if fixture.Feature != featureFXPublication || fixture.Field != "publication_id" || len(fixture.Deliveries) != 3 {
		t.Fatal("unexpected publication fixture")
	}
	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, FeatureObserveV2, featureFXContext, featureFXFunctionPolicy, fixture.Feature)
	fe.confirm = false
	c := fe.client()
	var aCalls, bCalls, hooks atomic.Int32
	install := func(raw []byte, n int, calls *atomic.Int32) (*FunctionRef, string, string) {
		t.Helper()
		dec, placeholder, err := decodeWireMessage(raw)
		if err != nil {
			t.Fatal(err)
		}
		ref, err := c.storeFunction("fixture", fixture.Submitted, dec.RegisterFunction, func(context.Context, json.RawMessage) (any, error) { calls.Add(1); return true, nil }, RegisterFunctionOptions{})
		if err != nil {
			t.Fatal(err)
		}
		token := fe.token(fixture.Submitted, n)
		var wire []byte
		for _, m := range fe.m.receivedMessages() {
			if stringField(m, "publication_id") == token {
				wire, _ = json.Marshal(m)
				break
			}
		}
		if !jsonEq(t, wire, bytes.ReplaceAll(raw, []byte(placeholder), []byte(token))) {
			t.Fatal("registration did not match fixture")
		}
		return ref, placeholder, token
	}
	c.OnObservationDeliverFor(fixture.Submitted, func(_ context.Context, call *Call, _ []*Observer) (any, error) { hooks.Add(1); return call.Output, nil })
	a, aid, at := install(fixture.A, 1, &aCalls)
	fe.sendPublication(&FunctionRegisteredMessage{ID: fixture.Effective, Namespace: fixture.Namespace}, at)
	waitUntil(t, "A confirmed", func() bool { return a.observe.syncedOn(c.currentEpoch()) })
	stale := bytes.ReplaceAll(fixture.Deliveries[0].Frame, []byte(aid), []byte(at))
	if err := a.Unregister(); err != nil {
		t.Fatal(err)
	}
	_, bid, bt := install(fixture.B, 2, &bCalls)
	if at == bt {
		t.Fatal("replacement reused its predecessor's attempt")
	}
	payload := json.RawMessage(`"snapshot"`)
	voidPolicyOrderCall(t, c, fixture.Submitted, "", string(payload))
	fe.sendRaw(string(bytes.ReplaceAll(fixture.Accept, []byte(bid), []byte(bt))))
	fe.sendRaw(string(bytes.ReplaceAll(fixture.Reject, []byte(aid), []byte(at))))
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool {
		return d.InvokeFunction.FunctionID == fixture.Effective && bytes.Equal(d.InvokeFunction.Data, payload)
	})
	for _, frame := range fe.m.receivedMessages() {
		if messageType(frame) == string(MsgInvokeFunction) && frame[fixture.Field] != nil {
			t.Fatal("caller supplied delivery identity")
		}
	}
	for i, tc := range fixture.Deliveries {
		wire := bytes.ReplaceAll(tc.Frame, []byte(bid), []byte(bt))
		if i == 0 {
			wire = stale
		}
		dec, _, err := decodeWireMessage(wire)
		if err != nil {
			t.Fatal(err)
		}
		before, h := bCalls.Load(), hooks.Load()
		fe.sendRaw(string(wire))
		res := fe.waitResult(*dec.InvokeFunction.InvocationID)
		switch tc.Expected {
		case "dispatch-b":
			if res.Error != nil || bCalls.Load() != before+1 || hooks.Load() != h+1 {
				t.Fatalf("%s: matching handler/hook not called", tc.Name)
			}
		case "refuse":
			if res.Error == nil || res.Error.Code != "FX_DENIED" || bCalls.Load() != before || hooks.Load() != h {
				t.Fatalf("%s: refusal did not precede execution", tc.Name)
			}
		default:
			t.Fatalf("unrecognized expectation: %s", tc.Expected)
		}
	}
	if aCalls.Load() != 0 {
		t.Fatal("retired handler ran")
	}
	// A late success after the current publication was revoked cannot rearm it.
	fe.sendRaw(string(bytes.ReplaceAll(fixture.Reject, []byte(aid), []byte(bt))))
	fe.sendRaw(string(bytes.ReplaceAll(fixture.Accept, []byte(bid), []byte(bt))))
	id := uuid.New()
	fe.sendPublication(&InvokeFunctionMessage{FunctionID: fixture.Effective, InvocationID: &id, Data: json.RawMessage(`{}`)}, bt)
	if r := fe.waitResult(id); r.Error == nil || r.Error.Code != "FX_DENIED" || bCalls.Load() != 1 || hooks.Load() != 1 {
		t.Fatal("late acceptance rearmed refused handler")
	}
	// Even on an ordinary target a present malformed field or an unstamped
	// FX continuation must not silently turn into unrestricted dispatch.
	plain, err := UnmarshalMessage(fixture.Ordinary)
	if err != nil {
		t.Fatal(err)
	}
	var ordinaryCalls atomic.Int32
	_, err = c.RegisterFunction(plain.InvokeFunction.FunctionID, func(context.Context, json.RawMessage) (any, error) { ordinaryCalls.Add(1); return true, nil })
	if err != nil {
		t.Fatal(err)
	}
	for _, extra := range []string{`,"publication_id":null`, `,"publication_id":123`, `,"publication_id":""`, `,"publication_id":"invalid"`, `,"fx_context":"scoped"`, ""} {
		var m map[string]json.RawMessage
		wire := append(bytes.Clone(fixture.Ordinary[:len(fixture.Ordinary)-1]), extra...)
		wire = append(wire, '}')
		if err := json.Unmarshal(wire, &m); err != nil {
			t.Fatal(err)
		}
		id := uuid.New()
		m["invocation_id"], _ = json.Marshal(id)
		wire, _ = json.Marshal(m)
		fe.sendRaw(string(wire))
		r := fe.waitResult(id)
		if extra != "" && (r.Error == nil || r.Error.Code != "FX_DENIED" || ordinaryCalls.Load() != 0) {
			t.Fatal("missing or malformed evidence reached ordinary handler")
		}
		if extra == "" && (r.Error != nil || ordinaryCalls.Load() != 1) {
			t.Fatal("ordinary delivery incorrectly refused")
		}
	}
}

func TestPublicationOfflineBacklogAdmission(t *testing.T) {
	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, featureFXFunctionPolicy, featureFXPublication)
	c := fe.newClient()
	var want []string
	for i := range maxOrderedInvokes + 3 {
		data := fmt.Sprintf(`"early-%d"`, i)
		voidPolicyOrderCall(t, c, policyOrderID, "", data)
		want = append(want, data)
		voidPolicyOrderCall(t, c, "common::offline", "", data)
	}
	registerOrderedPolicy(t, c)
	_, err := c.Call(context.Background(), CallRequest{FunctionID: policyOrderID, Action: VoidAction()})
	requirePolicyCallError(t, err, "outbound_queue_full", "queue is full")
	voidPolicyOrderCall(t, c, "common::offline", "", `"after promotion"`)
	fe.connect(c)
	fe.waitFrames(MsgInvokeFunction, len(want)+1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == "common::offline" })
	fe.waitFrames(MsgInvokeFunction, len(want), func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == policyOrderID })
	if got := policyOrderTranscript(t, fe.m.receivedMessages()); !slices.Equal(got, append([]string{"register policy"}, want...)) {
		t.Fatal("promotion lost or reordered accepted calls")
	}
}

// Before WorkerRegistered nothing registers and a call to the function waits.
// The hello sends the registration once, tagged only when it lists
// fx.publication.v1, then the call.
func TestPublicationRegistrationWaitsForHello(t *testing.T) {
	for _, tagged := range []bool{false, true} {
		t.Run(fmt.Sprint(tagged), func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				c := New("ws://127.0.0.1:0")
				t.Cleanup(func() { _ = c.Close() })
				registerPolicyOrderHost(t, c, "plain")
				voidPolicyOrderCall(t, c, "plain", "", `null`)
				c.mu.Lock()
				c.epoch, c.state = 1, StateConnected
				fn := c.functions["plain"]
				raw, _ := prepareJSON(fn.message)
				live, _, _ := c.publishFunctionLocked(fn, raw)
				c.mu.Unlock()
				if live.data != nil {
					t.Fatal("registration before WorkerRegistered")
				}
				voidPolicyOrderCall(t, c, "plain", "", `"open"`)
				if n := len(c.outbound); n != 0 {
					t.Fatalf("%d frames before WorkerRegistered", n)
				}
				var features []string
				if tagged {
					features = []string{featureFXPublication}
				}
				c.onWorkerRegistered(&WorkerRegisteredMessage{Features: features})
				synctest.Wait()
				// The writer takes these before any other frame.
				frames := c.takeHelloFrames(1)
				if len(frames) != 3 {
					t.Fatalf("%d frames at WorkerRegistered, want a registration and two calls", len(frames))
				}
				for i, typ := range []MessageType{MsgRegisterFunction, MsgInvokeFunction, MsgInvokeFunction} {
					d, stamp, err := decodeWireMessage(frames[i].data)
					if err != nil || d.Type != typ || (stamp != "") != (tagged && i == 0) {
						t.Fatalf("frame %d: %s, publication_id %q", i, frames[i].data, stamp)
					}
					c.beginFunctionFrame(frames[i])
					c.finishObserveFrame(frames[i], nil)
				}
				c.onWorkerRegistered(&WorkerRegisteredMessage{Features: features})
				synctest.Wait()
				c.mu.Lock()
				again := len(c.helloFrames) + len(c.offline) + len(c.functionOrder)
				c.mu.Unlock()
				if again != 0 || len(c.observeOut) != 0 || len(c.outbound) != 0 {
					t.Fatal("registration or call sent twice, or an ordered lane left")
				}
			})
		})
	}
}

func TestPublicationTrueVoidChecksIdentity(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := newPolicyLaneClient(t)
		var called atomic.Int32
		_, err := c.RegisterFunction(policyOrderID, func(context.Context, json.RawMessage) (any, error) { called.Add(1); return nil, nil }, RegisterFunctionOptions{RequestFormat: json.RawMessage(`{"x-iii-function-ref":true}`)})
		if err != nil {
			t.Fatal(err)
		}
		synctest.Wait()
		reg := takePolicyFrame(t, c, MsgRegisterFunction)
		c.beginFunctionFrame(reg)
		c.finishObserveFrame(reg, nil)
		token := reg.publication.token
		c.onFunctionRegistered(c.epoch, token, &FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
		for _, tc := range []struct {
			epoch                uint64
			token, id, namespace string
		}{{c.epoch - 1, token, policyOrderID, ""}, {c.epoch, token, policyOrderID, "other"}, {c.epoch, "", policyOrderID, ""}, {c.epoch, token, "wrong", ""}} {
			c.dispatchInvoke(context.Background(), tc.epoch, tc.token, &InvokeFunctionMessage{FunctionID: tc.id, Namespace: tc.namespace, Data: json.RawMessage(`null`)})
		}
		synctest.Wait()
		if called.Load() != 0 {
			t.Fatal("void with foreign or missing evidence executed")
		}
		c.dispatchInvoke(context.Background(), c.epoch, token, &InvokeFunctionMessage{FunctionID: policyOrderID, Data: json.RawMessage(`null`)})
		synctest.Wait()
		if called.Load() != 1 {
			t.Fatal("confirmed void failed to execute")
		}
	})
}

func TestPublicationDroppedVoidStopsPumps(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := newPolicyLaneClient(t)
		ref := registerOrderedPolicy(t, c)
		synctest.Wait()
		reg := takePolicyFrame(t, c, MsgRegisterFunction)
		c.beginFunctionFrame(reg)
		c.finishObserveFrame(reg, nil)
		ctx, cancel := context.WithCancelCause(context.Background())
		out := OutputStreamToWriter(nil).inner
		p := &pumps{sinks: []*pump{{cancel: cancel, out: out}}}
		req := CallRequest{FunctionID: policyOrderID, Action: VoidAction()}
		if _, err := c.invokeRemote(ctx, req, "", nil, c.ownedPolicy(policyOrderID, "", nil), p); err != nil {
			t.Fatal(err)
		}
		c.onFunctionRegistered(c.epoch, reg.publication.token, &FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
		synctest.Wait()
		queued := takePolicyFrame(t, c, MsgInvokeFunction)
		_ = ref.Unregister()
		if c.beginFunctionFrame(queued) {
			t.Fatal("discarded void reached the writer")
		}
		synctest.Wait()
		if ended, aborted, _ := out.outcome(); ctx.Err() == nil || !ended || !aborted {
			t.Fatal("discarded void left its stream pump running")
		}
	})
}
