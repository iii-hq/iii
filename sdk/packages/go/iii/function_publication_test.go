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
	fe.setFeatures(FeatureObserveV1, featureFXFunctionPolicy, featureFXPublication)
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

// A ping follows the test receipt on the same read loop. Once its pong has
// arrived, inspect the held queue itself, not the independent outbound lane.
func assertHeldAfterRead(t *testing.T, fe *fakeEngine, c *Client, n int) {
	t.Helper()
	want := len(fe.frames(MsgPong)) + 1
	fe.send(&PingMessage{})
	fe.waitFrames(MsgPong, want, nil)
	c.mu.Lock()
	defer c.mu.Unlock()
	if len(c.heldPolicyInvokes) != n {
		t.Fatalf("held calls = %d, want %d", len(c.heldPolicyInvokes), n)
	}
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
	fe.sendPublication(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "other"}, fe.token(policyOrderID, 1))
	assertHeldAfterRead(t, fe, c, 3)
	publicationBarrier(t, fe, c, "before_acceptance")
	assertPublicationTranscript(t, fe, "register policy")
	fe.sendPublication(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"}, fe.token(policyOrderID, 1))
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
			fe.sendPublication(refusal, fe.token(policyOrderID, 1))
			requirePolicyCallError(t, <-await, code, "engine rejected")
			requirePolicyCallError(t, <-enqueue, code, "engine rejected")
			// Even a later success frame cannot undo the refusal on this socket.
			fe.sendPublication(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"}, fe.token(policyOrderID, 1))
			assertHeldAfterRead(t, fe, c, 0)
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
	a, b := fe.token(policyOrderID, 1), fe.token(policyOrderID, 2)
	if a == b {
		t.Fatal("replacement reused publication")
	}

	fe.sendPublication(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default", Revision: 40}, a)
	assertHeldAfterRead(t, fe, c, 1)
	publicationBarrier(t, fe, c, "after_retired_ack")
	assertPublicationTranscript(t, fe, "register policy", "withdraw", "register policy")
	// The observer revision is not a publication token (it can even repeat).
	fe.sendPublication(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default", Revision: 40}, b)
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == policyOrderID })
	assertPublicationTranscript(t, fe, "register policy", "withdraw", "register policy", `"replacement"`)
}

func TestPolicyPublicationReconnectNeedsNewAck(t *testing.T) {
	fe, c := manualPolicyEngine(t)
	policy := registerOrderedPolicy(t, c)
	waitFrame(t, fe.m, MsgRegisterFunction, policyOrderID)
	fe.sendPublication(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"}, fe.token(policyOrderID, 1))
	waitUntil(t, "first socket confirmed", func() bool { return policy.observe.syncedOn(c.currentEpoch()) })
	fe.reconnect(c)
	fe.waitFrames(MsgRegisterFunction, 2, func(d *DecodedMessage) bool { return d.RegisterFunction.ID == policyOrderID })
	voidPolicyOrderCall(t, c, policyOrderID, "", `"new socket"`)
	publicationBarrier(t, fe, c, "before_replay_ack")
	assertPublicationTranscript(t, fe, "register policy", "register policy")
	a, b := fe.token(policyOrderID, 1), fe.token(policyOrderID, 2)
	if a == b {
		t.Fatal("replay reused publication")
	}
	c.onFunctionRegistered(c.currentEpoch()-1, b, &FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
	fe.sendPublication(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"}, a)
	assertHeldAfterRead(t, fe, c, 1)
	fe.sendPublication(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"}, b)
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == policyOrderID })
	assertPublicationTranscript(t, fe, "register policy", "register policy", `"new socket"`)
}

func TestPolicyPublicationHTTPToBoundWithoutReconnect(t *testing.T) {
	fe, c := manualPolicyEngine(t)
	epoch := c.currentEpoch()
	h, err := c.RegisterHTTPFunction(policyOrderID, HTTPInvocationRef{URL: "http://127.0.0.1:0"})
	if err != nil {
		t.Fatal(err)
	}
	a := fe.token(policyOrderID, 1)
	if err := h.Unregister(); err != nil {
		t.Fatal(err)
	}
	_, err = c.storeFunction("bound", policyOrderID, &RegisterFunctionMessage{ID: policyOrderID, Bound: json.RawMessage(`"read-only"`)}, echoHandler, RegisterFunctionOptions{})
	if err != nil {
		t.Fatal(err)
	}
	b := fe.token(policyOrderID, 2)
	voidPolicyOrderCall(t, c, policyOrderID, "", `"replacement"`)
	fe.sendPublication(&RegistrationRejectedMessage{Code: "FUNCTION_NAMESPACE_CONFLICT", Namespace: "default", FunctionID: policyOrderID}, a)
	assertHeldAfterRead(t, fe, c, 1)
	fe.sendPublication(&FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"}, b)
	fe.waitFrames(MsgInvokeFunction, 1, func(d *DecodedMessage) bool { return d.InvokeFunction.FunctionID == policyOrderID })
	assertPublicationTranscript(t, fe, "register ordinary", "withdraw", "register policy", `"replacement"`)
	if c.currentEpoch() != epoch {
		t.Fatal("replacement required a reconnect")
	}
}

func TestPolicyPublicationWriterChecksCurrentRegistration(t *testing.T) {
	for _, revoke := range []bool{false, true} {
		name := "withdrawal drops queued call"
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
				c.onFunctionRegistered(c.epoch, reg.publication.token, ack)
				voidPolicyOrderCall(t, c, policyOrderID, "", `"pending"`)
				synctest.Wait()
				if len(c.observeOut) != 0 {
					t.Fatal("unwritten registration confirmed")
				}
				c.beginFunctionFrame(reg)
				c.finishObserveFrame(reg, nil)
				c.onFunctionRegistered(c.epoch, reg.publication.token, ack)
				if revoke {
					c.applyFunctionRejection(c.epoch, reg.publication.token, &RegistrationRejectedMessage{Code: "FUNCTION_NAMESPACE_CONFLICT", FunctionID: policyOrderID, Namespace: "default"})
				} else if err := policy.Unregister(); err != nil {
					t.Fatal(err)
				}
				synctest.Wait()
				call := takePolicyFrame(t, c, MsgInvokeFunction)
				if c.beginFunctionFrame(call) {
					t.Fatal("writer accepted a retired publication")
				}
				if revoke {
					_ = policy.Unregister()
					synctest.Wait()
				}
				withdraw := takePolicyFrame(t, c, MsgUnregisterFunction)
				c.beginFunctionFrame(withdraw)
				c.finishObserveFrame(withdraw, nil)
				if c.orderedInvokes != 0 || len(c.publicationByToken) != 0 {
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
		c.onFunctionRegistered(c.epoch, reg.publication.token, &FunctionRegisteredMessage{ID: policyOrderID, Namespace: "default"})
		synctest.Wait()
		if len(c.observeOut) != 0 {
			t.Fatal("expired invocation sent after late ack")
		}
	})
}
