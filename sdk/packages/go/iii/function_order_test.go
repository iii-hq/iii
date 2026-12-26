package iii

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"testing"
	"testing/synctest"
	"time"
)

const policyOrderID = "policy::ordered"

func registerOrderedPolicy(t *testing.T, c *Client) *FunctionRef {
	t.Helper()
	// No dependence on the global Fn registry or on the engine's implementation.
	return registerPolicyOrderHost(t, c, policyOrderID, RegisterFunctionOptions{
		RequestFormat: json.RawMessage(`{"x-iii-function-ref":true}`),
	})
}

func registerPolicyOrderHost(t *testing.T, c *Client, id string, opts ...RegisterFunctionOptions) *FunctionRef {
	t.Helper()
	ref, err := c.RegisterFunction(id, echoHandler, opts...)
	if err != nil {
		t.Fatal(err)
	}
	return ref
}

func requirePolicyCallError(t *testing.T, err error, code, reason string) {
	t.Helper()
	var ie *InvocationError
	if !errors.As(err, &ie) || ie.FunctionID != policyOrderID || ie.Code != code || !strings.Contains(ie.Message, reason) {
		t.Fatalf("call error = %v, want %s with %q", err, code, reason)
	}
}

func voidPolicyOrderCall(t *testing.T, c *Client, id, namespace, data string) {
	t.Helper()
	if _, err := c.Call(context.Background(), CallRequest{
		FunctionID: id, Namespace: namespace, Dispatch: DispatchRemote,
		Action: &CallAction{Type: "void"}, Payload: json.RawMessage(data),
	}); err != nil {
		t.Fatal(err)
	}
}

// Park the pump, not the socket. The ordinary lane runs all the way to the mock
// before the ordered lane is released, deterministically exposing any overtaker.
func parkPolicyOrderPump(t *testing.T, c *Client) func() {
	t.Helper()
	c.observeMu.Lock()
	defer c.observeMu.Unlock()
	if c.observePumping {
		t.Fatal("pump was already running")
	}
	c.observePumping = true
	return func() { go c.pumpObserveFrames() }
}

func policyOrderTranscript(t *testing.T, frames []map[string]json.RawMessage) (out []string) {
	t.Helper()
	for _, raw := range frames {
		switch messageType(raw) {
		case string(MsgRegisterFunction), string(MsgUnregisterFunction), string(MsgInvokeFunction):
		default:
			continue
		}
		data, _ := json.Marshal(raw)
		dec, err := UnmarshalMessage(data)
		if err != nil {
			t.Fatal(err)
		}
		switch {
		case dec.RegisterFunction != nil && dec.RegisterFunction.ID == policyOrderID:
			if len(dec.RegisterFunction.Bound) != 0 || hasFunctionRefSchema(dec.RegisterFunction.RequestFormat) {
				out = append(out, "register policy")
			} else {
				out = append(out, "register ordinary")
			}
		case dec.UnregisterFunction != nil && dec.UnregisterFunction.ID == policyOrderID:
			out = append(out, "withdraw")
		case dec.InvokeFunction != nil && dec.InvokeFunction.FunctionID == policyOrderID && dec.InvokeFunction.Namespace != "other":
			out = append(out, string(dec.InvokeFunction.Data))
		}
	}
	return out
}

func TestPolicyWireOrder(t *testing.T) {
	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, featureFXFunctionPolicy, featureFXPublication)
	c := fe.client()
	resume := parkPolicyOrderPump(t, c)
	policy := registerOrderedPolicy(t, c)
	voidPolicyOrderCall(t, c, policyOrderID, "", `"first"`)
	voidPolicyOrderCall(t, c, "unrelated::barrier", "", `null`)
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == "unrelated::barrier" })
	if got := policyOrderTranscript(t, fe.m.receivedMessages()); len(got) != 0 {
		t.Fatalf("frames bypassed the parked function lane: %v", got)
	}
	resume()
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return string(d.InvokeFunction.Data) == `"first"` })
	if err := policy.Unregister(); err != nil {
		t.Fatal(err)
	}
	registerPolicyOrderHost(t, c, policyOrderID)
	voidPolicyOrderCall(t, c, policyOrderID, "", `"last"`)
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return string(d.InvokeFunction.Data) == `"last"` })
	want := []string{"register policy", `"first"`, "withdraw", "register ordinary", `"last"`}
	if got := policyOrderTranscript(t, fe.m.receivedMessages()); !slices.Equal(got, want) {
		t.Fatalf("wire order = %v, want %v", got, want)
	}
}

func TestPolicyBufferedInvokesWaitForNegotiation(t *testing.T) {
	for _, tc := range []struct {
		name    string
		missing string
	}{
		{"supported", ""},
		{"unsupported", featureFXFunctionPolicy},
		{"no publication identity", featureFXPublication},
	} {
		t.Run(tc.name, func(t *testing.T) {
			fe := newFakeEngine(t)
			fe.m.mu.Lock()
			fe.m.onConnect = nil // read the wire before the test explicitly acknowledges
			fe.m.mu.Unlock()
			c := fe.newClient()
			// This invocation starts offline even before the SDK owns this definition.
			voidPolicyOrderCall(t, c, policyOrderID, "", `"early"`)
			registerOrderedPolicy(t, c)
			voidPolicyOrderCall(t, c, policyOrderID, "", `"offline"`)
			voidPolicyOrderCall(t, c, policyOrderID, "other", `"other namespace"`)
			voidPolicyOrderCall(t, c, "unrelated::barrier", "", `null`)
			ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
			defer cancel()
			result := make(chan error, 1)
			go func() {
				_, err := c.Call(ctx, CallRequest{FunctionID: policyOrderID, Payload: json.RawMessage(`"await"`)})
				result <- err
			}()
			waitUntil(t, "await call held offline", func() bool {
				c.mu.Lock()
				defer c.mu.Unlock()
				return len(c.heldPolicyInvokes) == 3
			})
			if err := c.Connect(ctx); err != nil {
				t.Fatal(err)
			}
			fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == FnRegisterWorker })
			time.Sleep(50 * time.Millisecond)
			if got := startOrder(fe.m.receivedMessages()); len(got) != 0 {
				t.Fatalf("traffic before negotiation: %v", got)
			}
			voidPolicyOrderCall(t, c, policyOrderID, "", `"pre-ack"`)
			features := []string{FeatureObserveV1, FeatureObserveV2}
			if tc.missing != featureFXFunctionPolicy {
				features = append(features, featureFXFunctionPolicy)
			}
			if tc.missing != featureFXPublication {
				features = append(features, featureFXPublication)
			}
			fe.send(&WorkerRegisteredMessage{WorkerID: "worker-1", Features: features})
			fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == "unrelated::barrier" })
			fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.Namespace == "other" })
			if tc.missing == "" {
				frame := fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return string(d.InvokeFunction.Data) == `"await"` })[0].InvokeFunction
				fe.send(&InvocationResultMessage{InvocationID: *frame.InvocationID, Result: json.RawMessage(`true`)})
				fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return string(d.InvokeFunction.Data) == `"pre-ack"` })
				want := []string{"register policy", `"early"`, `"offline"`, `"await"`, `"pre-ack"`}
				if got := policyOrderTranscript(t, fe.m.receivedMessages()); !slices.Equal(got, want) {
					t.Fatalf("replay order = %v, want %v", got, want)
				}
				if err := <-result; err != nil {
					t.Fatal(err)
				}
			} else {
				select {
				case err := <-result:
					requirePolicyCallError(t, err, "unsupported", tc.missing)
				case <-ctx.Done():
					t.Fatal("unsupported engine left the buffered call waiting")
				}
				_, err := c.Call(ctx, CallRequest{FunctionID: policyOrderID, Action: &CallAction{Type: "void"}})
				requirePolicyCallError(t, err, "unsupported", tc.missing)
				voidPolicyOrderCall(t, c, "unrelated::after-ack", "", `null`)
				fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == "unrelated::after-ack" })
				if got := policyOrderTranscript(t, fe.m.receivedMessages()); len(got) != 0 {
					t.Fatalf("unsupported engine received policy traffic: %v", got)
				}
			}
		})
	}
}

func TestPolicyOrderedInvokesStayOnTheirSocket(t *testing.T) {
	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, FeatureObserveV2, featureFXFunctionPolicy, featureFXPublication)
	c := fe.newClient()
	registerPolicyOrderHost(t, c, "replay::barrier", RegisterFunctionOptions{ArgsFormat: json.RawMessage(`{"type":"object"}`)})
	fe.connect(c)
	waitFrame(t, fe.m, MsgRegisterFunction, "replay::barrier")
	waitUntil(t, "initial pump drained", func() bool {
		c.observeMu.Lock()
		defer c.observeMu.Unlock()
		return !c.observePumping
	})
	resume := parkPolicyOrderPump(t, c)
	registerOrderedPolicy(t, c)
	voidPolicyOrderCall(t, c, policyOrderID, "", `"old void"`)
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	result := make(chan error, 1)
	go func() {
		_, err := c.Call(ctx, CallRequest{FunctionID: policyOrderID})
		result <- err
	}()
	waitUntil(t, "await call admitted on old socket", func() bool {
		c.mu.Lock()
		defer c.mu.Unlock()
		return c.orderedInvokes == 2
	})
	fe.setFeatures(FeatureObserveV2)
	fe.reconnect(c)
	resume()
	frames := fe.m.waitForFrom(1, func(frames []map[string]json.RawMessage) bool {
		return slices.ContainsFunc(frames, func(raw map[string]json.RawMessage) bool {
			return messageType(raw) == string(MsgRegisterFunction) && messageID(raw) == "replay::barrier"
		})
	}, 3*time.Second)
	if len(frames) == 0 {
		t.Fatal("no replay on new socket")
	}
	if got := policyOrderTranscript(t, frames); len(got) != 0 {
		t.Fatalf("stale traffic crossed sockets: %v", got)
	}
	if err := <-result; !errors.Is(err, ErrNotConnected) {
		t.Fatalf("old call error = %v", err)
	}
}

func TestPolicyHeldInvokesBoundedAndCancelable(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := New("ws://localhost:0") // no connection attempted
		t.Cleanup(func() { _ = c.Close() })
		policy := registerOrderedPolicy(t, c)
		call := func(ctx context.Context) <-chan error {
			result := make(chan error, 1)
			go func() { _, err := c.Call(ctx, CallRequest{FunctionID: policyOrderID}); result <- err }()
			synctest.Wait()
			return result
		}
		ctx, cancel := context.WithCancel(context.Background())
		canceled := call(ctx)
		for range maxOrderedInvokes - 1 {
			voidPolicyOrderCall(t, c, policyOrderID, "", `null`)
		}
		_, err := c.Call(context.Background(), CallRequest{FunctionID: policyOrderID, Action: &CallAction{Type: "void"}})
		requirePolicyCallError(t, err, "outbound_queue_full", "queue is full")
		cancel()
		if err := <-canceled; !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled call = %v", err)
		}
		removed := call(context.Background()) // the canceled waiter freed one slot
		if err := policy.Unregister(); err != nil {
			t.Fatal(err)
		}
		requirePolicyCallError(t, <-removed, "function_registration_changed", "removed before")
		registerOrderedPolicy(t, c)
		pending := call(context.Background())
		if err := c.Close(); err != nil {
			t.Fatal(err)
		}
		if err := <-pending; !errors.Is(err, ErrNotConnected) {
			t.Fatalf("shutdown call error = %v", err)
		}
		c.mu.Lock()
		defer c.mu.Unlock()
		if len(c.pending) != 0 || len(c.heldPolicyInvokes) != 0 || c.orderedInvokes != 0 {
			t.Fatal("shutdown retained ordered invocations")
		}
	})
}
