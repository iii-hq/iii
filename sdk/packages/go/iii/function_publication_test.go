package iii

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"testing"
	"testing/synctest"
	"time"
)

func manualPolicyEngine(t *testing.T) (*fakeEngine, *Client) {
	t.Helper()
	fe := newFakeEngine(t)
	fe.setFeatures(FeatureObserveV1, featureFXFunctionPolicy)
	fe.confirm = false // never acknowledge an ordinary or an HTTP registration automatically
	return fe, fe.client()
}

func startPublicationCall(t *testing.T, c *Client, action *CallAction, payload string, held int) <-chan error {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	t.Cleanup(cancel)
	result := make(chan error, 1)
	go func() {
		_, err := c.Call(ctx, CallRequest{FunctionID: policyOrderID, Action: action, Payload: json.RawMessage(payload)})
		result <- err
	}()
	waitUntil(t, "dependent invocation held", func() bool {
		c.mu.Lock()
		defer c.mu.Unlock()
		return len(c.heldPolicyInvokes) == held
	})
	return result
}

func publicationBarrier(t *testing.T, fe *fakeEngine, c *Client, name string) {
	t.Helper()
	id := "barrier::" + name
	voidPolicyOrderCall(t, c, id, "", `null`)
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == id })
}

func assertPublicationTranscript(t *testing.T, fe *fakeEngine, want ...string) {
	t.Helper()
	if got := policyOrderTranscript(t, fe.m.receivedMessages()); !slices.Equal(got, want) {
		t.Fatalf("policy wire transcript = %v, want %v", got, want)
	}
}

func TestPolicyPublicationAcceptanceReleasesInOrder(t *testing.T) {
	fe, c := manualPolicyEngine(t)
	registerOrderedPolicy(t, c)
	waitFrame(t, fe.m, MsgRegisterFunction, policyOrderID)
	await := startPublicationCall(t, c, nil, `"await"`, 1)
	voidPolicyOrderCall(t, c, policyOrderID, "", `"void"`)
	enqueue := startPublicationCall(t, c, EnqueueAction("tasks"), `"enqueue"`, 3)
	// Namespace is part of the identity, and unrelated calls do not wait.
	fe.send(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "other"})
	publicationBarrier(t, fe, c, "before_acceptance")
	assertPublicationTranscript(t, fe, "register policy")
	fe.send(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
	calls := fe.waitFrames(MsgInvokeFunction, 3, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == policyOrderID })
	assertPublicationTranscript(t, fe, "register policy", `"await"`, `"void"`, `"enqueue"`)
	for _, i := range []int{0, 2} {
		call := calls[i].InvokeFunction
		if call.InvocationID == nil {
			t.Fatal("missing invocation ID")
		}
		fe.send(&InvocationResultMessage{InvocationID: *call.InvocationID, Result: json.RawMessage(`{"messageReceiptId":"receipt"}`)})
	}
	if err := <-await; err != nil {
		t.Fatal(err)
	}
	if err := <-enqueue; err != nil {
		t.Fatal(err)
	}
}

func TestPolicyPublicationRejectionDoesNotInvoke(t *testing.T) {
	for _, code := range []string{"INVALID_FUNCTION_POLICY", "FUNCTION_NAMESPACE_CONFLICT"} {
		t.Run(code, func(t *testing.T) {
			fe, c := manualPolicyEngine(t)
			registerOrderedPolicy(t, c)
			waitFrame(t, fe.m, MsgRegisterFunction, policyOrderID)
			await := startPublicationCall(t, c, nil, `"await"`, 1)
			voidPolicyOrderCall(t, c, policyOrderID, "", `"void"`)
			enqueue := startPublicationCall(t, c, EnqueueAction("tasks"), `"enqueue"`, 3)
			refusal := &RegistrationRejectedMessage{Code: code, FunctionID: policyOrderID, Namespace: "default"}
			if code == "FUNCTION_NAMESPACE_CONFLICT" {
				refusal.OwnerWorkerID = "other-owner"
			}
			fe.send(refusal)
			requirePolicyCallError(t, <-await, code, "engine rejected")
			requirePolicyCallError(t, <-enqueue, code, "engine rejected")
			// Even a later success frame cannot undo the refusal on this socket.
			fe.send(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
			_, err := c.Call(context.Background(), CallRequest{FunctionID: policyOrderID, Action: VoidAction()})
			requirePolicyCallError(t, err, code, "engine rejected")
			publicationBarrier(t, fe, c, "after_refusal")
			assertPublicationTranscript(t, fe, "register policy")
		})
	}
}

func TestPolicyPublicationLateAckDoesNotConfirmReplacement(t *testing.T) {
	fe, c := manualPolicyEngine(t)
	old := registerOrderedPolicy(t, c)
	waitFrame(t, fe.m, MsgRegisterFunction, policyOrderID)
	await := startPublicationCall(t, c, nil, `"old"`, 1)
	if err := old.Unregister(); err != nil {
		t.Fatal(err)
	}
	requirePolicyCallError(t, <-await, "function_registration_changed", "removed before")
	waitFrame(t, fe.m, MsgUnregisterFunction, policyOrderID)
	registerOrderedPolicy(t, c)
	voidPolicyOrderCall(t, c, policyOrderID, "", `"replacement"`)
	publicationBarrier(t, fe, c, "before_retired_ack")
	assertPublicationTranscript(t, fe, "register policy", "withdraw")

	fe.send(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default", Revision: 40})
	fe.waitFrames(MsgRegisterFunction, 2, func(d *DecodedMessage) bool { return d.RegisterFunction.ID == policyOrderID })
	publicationBarrier(t, fe, c, "after_retired_ack")
	assertPublicationTranscript(t, fe, "register policy", "withdraw", "register policy")
	// The observer revision is not a publication token (it can even repeat).
	fe.send(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default", Revision: 40})
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == policyOrderID })
	assertPublicationTranscript(t, fe, "register policy", "withdraw", "register policy", `"replacement"`)
}

func TestPolicyPublicationReconnectNeedsNewAck(t *testing.T) {
	fe, c := manualPolicyEngine(t)
	policy := registerOrderedPolicy(t, c)
	waitFrame(t, fe.m, MsgRegisterFunction, policyOrderID)
	fe.send(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
	waitUntil(t, "first socket confirmed", func() bool { return policy.observe.syncedOn(c.currentEpoch()) })
	fe.reconnect(c)
	fe.waitFrames(MsgRegisterFunction, 2, func(d *DecodedMessage) bool { return d.RegisterFunction.ID == policyOrderID })
	voidPolicyOrderCall(t, c, policyOrderID, "", `"new socket"`)
	publicationBarrier(t, fe, c, "before_replay_ack")
	assertPublicationTranscript(t, fe, "register policy", "register policy")
	fe.send(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == policyOrderID })
	assertPublicationTranscript(t, fe, "register policy", "register policy", `"new socket"`)
}

func TestPolicyPublicationAmbiguityDoesNotBlockOrdinary(t *testing.T) {
	fe, c := manualPolicyEngine(t)
	httpRef, err := c.RegisterHTTPFunction(policyOrderID, HTTPInvocationRef{URL: "https://example.invalid"})
	if err != nil {
		t.Fatal(err)
	}
	waitFrame(t, fe.m, MsgRegisterFunction, policyOrderID)
	if err := httpRef.Unregister(); err != nil {
		t.Fatal(err)
	}
	plain := registerPolicyOrderHost(t, c, policyOrderID)
	voidPolicyOrderCall(t, c, policyOrderID, "", `"plain"`)
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == policyOrderID })
	if err := plain.Unregister(); err != nil {
		t.Fatal(err)
	}
	registerOrderedPolicy(t, c)
	fe.send(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"}) // only the plain registration can have sent this
	_, err = c.Call(context.Background(), CallRequest{FunctionID: policyOrderID, Action: VoidAction()})
	requirePolicyCallError(t, err, "function_registration_changed", "no unambiguous confirmation")
	publicationBarrier(t, fe, c, "ambiguous_id")
	assertPublicationTranscript(t, fe, "register ordinary", "withdraw", "register ordinary", `"plain"`, "withdraw")
}

func TestPolicyPublicationWriterHonorsFIFOAndRevocation(t *testing.T) {
	for _, revoke := range []bool{false, true} {
		name := "withdrawal follows authorized call"
		if revoke {
			name = "conflict drops authorized call"
		}
		t.Run(name, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				c := newPolicyLaneClient(t)
				policy := registerOrderedPolicy(t, c)
				synctest.Wait()
				reg := takePolicyFrame(t, c, MsgRegisterFunction)
				// A reply while the frame is still waiting for the writer cannot
				// authorize this attempt.
				ack := &FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"}
				c.onFunctionRegistered(ack)
				voidPolicyOrderCall(t, c, policyOrderID, "", `"pending"`)
				synctest.Wait()
				if len(c.observeOut) != 0 {
					t.Fatal("unwritten registration confirmed")
				}
				c.beginFunctionFrame(reg)
				c.finishObserveFrame(reg, nil)
				c.onFunctionRegistered(ack)
				if err := policy.Unregister(); err != nil {
					t.Fatal(err)
				}
				if revoke {
					c.handleRegistrationRejected(&RegistrationRejectedMessage{Code: "FUNCTION_NAMESPACE_CONFLICT", FunctionID: policyOrderID, Namespace: "default"})
				}
				synctest.Wait()
				call := takePolicyFrame(t, c, MsgInvokeFunction)
				if send := c.beginFunctionFrame(call); send == revoke {
					t.Fatalf("writer send = %t, revoke = %t", send, revoke)
				} else if send {
					c.finishObserveFrame(call, nil)
				}
				withdraw := takePolicyFrame(t, c, MsgUnregisterFunction)
				c.beginFunctionFrame(withdraw)
				c.finishObserveFrame(withdraw, nil)
				if c.orderedInvokes != 0 || len(c.confirmedOnWire) != 0 {
					t.Fatal("writer retained a reservation or authorization after withdrawal")
				}
			})
		})
	}
}

func TestPolicyPublicationUnansweredCallsReleaseCapacity(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := newPolicyLaneClient(t)
		registerOrderedPolicy(t, c)
		result := make(chan error, 1)
		go func() {
			_, err := c.Call(context.Background(), CallRequest{FunctionID: policyOrderID, Timeout: time.Millisecond})
			result <- err
		}()
		if _, err := c.Call(context.Background(), CallRequest{FunctionID: policyOrderID, Action: VoidAction(), Timeout: time.Millisecond}); err != nil {
			t.Fatal(err)
		}
		if err := <-result; !errors.Is(err, ErrTimeout) {
			t.Fatalf("unanswered call: %v", err)
		}
		time.Sleep(time.Millisecond)
		synctest.Wait()
		if c.orderedInvokes != 0 || len(c.heldPolicyInvokes) != 0 {
			t.Fatal("unanswered registration retained expired calls")
		}
		reg := takePolicyFrame(t, c, MsgRegisterFunction)
		c.beginFunctionFrame(reg)
		c.finishObserveFrame(reg, nil)
		c.onFunctionRegistered(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
		synctest.Wait()
		if len(c.observeOut) != 0 {
			t.Fatal("expired invocation sent after late ack")
		}
	})
}
