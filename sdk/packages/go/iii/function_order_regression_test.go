package iii

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"testing"
	"testing/synctest"
)

// Exercise the actual pump without a socket. The test acts as its writer.
func newPolicyLaneClient(t *testing.T) *Client {
	t.Helper()
	c := New("ws://localhost:0")
	t.Cleanup(func() { _ = c.Close() })
	c.mu.Lock()
	c.epoch, c.state, c.registeredOnConnection = 1, StateConnected, true
	c.engineFeatures = map[string]bool{FeatureObserveV1: true, featureFXFunctionPolicy: true, featureFXPublication: true}
	c.mu.Unlock()
	return c
}

func takePolicyFrame(t *testing.T, c *Client, typ MessageType) observeFrame {
	t.Helper()
	select {
	case f := <-c.observeOut:
		c.wakeObservePump()
		msg, err := UnmarshalMessage(f.data)
		if err != nil || msg.Type != typ {
			t.Fatalf("got frame %s (%v), want %s", f.data, err, typ)
		}
		return f
	default:
		t.Fatalf("no frame for %s", typ)
		return observeFrame{}
	}
}

func TestPolicyTerminalDrainsFullWriterAndPump(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := newPolicyLaneClient(t)
		registerOrderedPolicy(t, c)
		synctest.Wait()
		reg := takePolicyFrame(t, c, MsgRegisterFunction)
		c.beginFunctionFrame(reg)
		c.finishObserveFrame(reg, nil)
		c.onFunctionRegistered(c.epoch, reg.publication.token, &FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
		voidPolicyOrderCall(t, c, policyOrderID, "", `"in writer channel"`)
		synctest.Wait()
		for len(c.observeOut) < cap(c.observeOut) {
			c.observeOut <- observeFrame{epoch: c.epoch}
		}
		result := make(chan error, 1)
		go func() { _, err := c.Call(context.Background(), CallRequest{FunctionID: policyOrderID}); result <- err }()
		synctest.Wait() // the pump has no room for the awaited invocation
		if !c.observePumping || len(c.observeQueue) != 1 || c.orderedInvokes != 2 {
			t.Fatal("did not saturate both lanes")
		}
		if err := c.Close(); err != nil {
			t.Fatal(err)
		}
		if err := <-result; !errors.Is(err, ErrNotConnected) {
			t.Fatalf("pending invocation: %v", err)
		}
		synctest.Wait()
		if c.observePumping || len(c.observeQueue) != 0 || len(c.observeOut) != 0 || c.orderedInvokes != 0 || len(c.functionOrder) != 0 {
			t.Fatal("close retained frames, reservations, or the pump")
		}
	})
}

func TestPolicyLaneStaysOrderedPastLastChange(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := newPolicyLaneClient(t)
		policy := registerOrderedPolicy(t, c)
		if err := policy.Unregister(); err != nil {
			t.Fatal(err)
		}
		ordinary := registerPolicyOrderHost(t, c, policyOrderID)
		voidPolicyOrderCall(t, c, policyOrderID, "", `"first"`)
		synctest.Wait()
		for _, typ := range []MessageType{MsgRegisterFunction, MsgUnregisterFunction, MsgRegisterFunction} {
			c.finishObserveFrame(takePolicyFrame(t, c, typ), nil)
		}
		first := takePolicyFrame(t, c, MsgInvokeFunction) // writer is still handling it
		voidPolicyOrderCall(t, c, policyOrderID, "", `"second"`)
		if err := ordinary.Unregister(); err != nil {
			t.Fatal(err)
		}
		if len(c.outbound) != 0 {
			t.Fatal("same-ID call or withdrawal bypassed the in-flight call")
		}
		c.finishObserveFrame(first, nil)
		synctest.Wait()
		c.finishObserveFrame(takePolicyFrame(t, c, MsgInvokeFunction), nil)
		c.finishObserveFrame(takePolicyFrame(t, c, MsgUnregisterFunction), nil)
		voidPolicyOrderCall(t, c, policyOrderID, "", `"ordinary lane again"`)
		if len(c.outbound) != 1 || c.orderedInvokes != 0 || len(c.functionOrder) != 0 {
			t.Fatal("ID did not return to the ordinary lane after drain")
		}
	})
}

func TestPolicyPromotesAcceptedOfflineVoidAtCapacity(t *testing.T) {
	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, featureFXFunctionPolicy, featureFXPublication)
	c := fe.newClient()
	voidPolicyOrderCall(t, c, policyOrderID, "", `"before ownership"`)
	registerOrderedPolicy(t, c)
	want := []string{"register policy", `"before ownership"`}
	for i := 1; i < maxOrderedInvokes; i++ {
		data := fmt.Sprintf(`"held-%d"`, i)
		voidPolicyOrderCall(t, c, policyOrderID, "", data)
		want = append(want, data)
	}
	_, err := c.Call(context.Background(), CallRequest{FunctionID: policyOrderID, Action: VoidAction()})
	requirePolicyCallError(t, err, "outbound_queue_full", "queue is full")
	fe.connect(c)
	fe.waitFrames(MsgInvokeFunction, maxOrderedInvokes, func(d *DecodedMessage) bool {
		return d.InvokeFunction.FunctionID == policyOrderID
	})
	if got := policyOrderTranscript(t, fe.m.receivedMessages()); !slices.Equal(got, want) {
		t.Fatalf("wire order = %v, want %v", got, want)
	}
}

func TestPolicyWithdrawalUsesPublishedDefinition(t *testing.T) {
	for _, published := range []bool{true, false} {
		t.Run(fmt.Sprintf("published=%v", published), func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				c := newPolicyLaneClient(t)
				setHook := func(enabled bool) {
					c.mu.Lock()
					defer c.mu.Unlock()
					if enabled {
						c.functionHooks[policyOrderID] = &observerHooks{match: &MatchHook{}}
					} else {
						delete(c.functionHooks, policyOrderID)
					}
				}
				setHook(!published)
				ref := registerOrderedPolicy(t, c)
				// The hook state changes before reconsiderRegistration acquires observeMu.
				setHook(published)
				if err := ref.Unregister(); err != nil {
					t.Fatal(err)
				}
				synctest.Wait()
				if published {
					c.finishObserveFrame(takePolicyFrame(t, c, MsgRegisterFunction), nil)
					c.finishObserveFrame(takePolicyFrame(t, c, MsgUnregisterFunction), nil)
				}
				if len(c.observeOut) != 0 || len(c.outbound) != 0 {
					t.Fatal("unexpected register or withdrawal")
				}
			})
		})
	}
}

func TestPolicyReplayOwnsMetadataAndRequiresQueuedRegistration(t *testing.T) {
	for _, badReplay := range []bool{false, true} {
		t.Run(fmt.Sprintf("failed-replay=%v", badReplay), func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				c := New("ws://localhost:0")
				t.Cleanup(func() { _ = c.Close() })
				metadata := json.RawMessage(`{"original":true}`)
				registerPolicyOrderHost(t, c, policyOrderID, RegisterFunctionOptions{
					RequestFormat: json.RawMessage(`{"x-iii-function-ref":true}`), Metadata: metadata,
				})
				metadata[0] = '!'
				result := make(chan error, 1)
				go func() { _, err := c.Call(context.Background(), CallRequest{FunctionID: policyOrderID}); result <- err }()
				synctest.Wait()
				c.mu.Lock()
				c.epoch, c.state = 1, StateConnected
				if badReplay {
					// Force preparation to fail independently of the caller's buffer.
					c.functions[policyOrderID].message.Metadata = json.RawMessage(`!`)
				}
				c.mu.Unlock()
				c.onWorkerRegistered(&WorkerRegisteredMessage{Features: []string{FeatureObserveV1, featureFXFunctionPolicy, featureFXPublication}})
				synctest.Wait()
				if badReplay {
					requirePolicyCallError(t, <-result, "function_registration_changed", "could not be queued")
					_, err := c.Call(context.Background(), CallRequest{FunctionID: policyOrderID, Action: VoidAction()})
					requirePolicyCallError(t, err, "function_registration_changed", "could not be queued")
					if len(c.observeOut) != 0 || c.orderedInvokes != 0 {
						t.Fatal("failed replay released a dependent call to the writer or kept its reservation")
					}
					return
				}
				reg := takePolicyFrame(t, c, MsgRegisterFunction)
				msg, _ := UnmarshalMessage(reg.data)
				if got := string(msg.RegisterFunction.Metadata); got != `{"original":true}` {
					t.Fatalf("replayed metadata = %s", got)
				}
				c.beginFunctionFrame(reg)
				c.finishObserveFrame(reg, nil)
				c.onFunctionRegistered(c.epoch, reg.publication.token, &FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
				synctest.Wait()
				c.finishObserveFrame(takePolicyFrame(t, c, MsgInvokeFunction), ErrNotConnected)
				if err := <-result; !errors.Is(err, ErrNotConnected) {
					t.Fatalf("pending invocation: %v", err)
				}
			})
		})
	}
}
