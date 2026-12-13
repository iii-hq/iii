package iii

import (
	"context"
	"encoding/json"
	"fmt"

	"github.com/google/uuid"
)

// Function lifecycle frames and the calls that depend on them share the epoch FIFO
// used for observe replay. Only policy-bearing IDs (and their pending replacements)
// need it. The pump must not backpressure the read loop during WorkerRegistered, so
// cap the number of invokes admitted across the held queue, pump and writer together.
const maxOrderedInvokes = 64

type orderedInvoke struct {
	frame      []byte
	id         uuid.UUID // Nil for void calls: they have no waiter and may outlive Call.
	functionID string
	ctx        context.Context    // Await/Enqueue only.
	definition *functionObservers // Identity of a policy definition held for negotiation.
}

// queueFunctionChangeLocked is called under observeMu and mu, with a checked frame.
func (c *Client) queueFunctionChangeLocked(id string, frame []byte) {
	c.functionChangeSeq++
	seq := c.functionChangeSeq
	c.functionChanges[id] = seq
	c.queueObserveFrameLocked(observeFrame{data: frame, epoch: c.epoch, functionID: id, functionChange: seq})
}

func (c *Client) functionChangeWritten(f observeFrame) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.epoch == f.epoch && c.functionChanges[f.functionID] == f.functionChange {
		delete(c.functionChanges, f.functionID)
	}
}

func defaultNamespace(namespace string) string {
	if namespace == "" {
		return "default"
	}
	return namespace
}

// sendInvoke decides admission and FIFO placement atomically with policy changes and
// WorkerRegistered replay. An observer activation has no target namespace on the wire
// (or in ObserverInfo), so its ID alone is not evidence that we own its target.
func (c *Client) sendInvoke(ctx context.Context, msg *InvokeFunctionMessage, frame []byte, epoch *uint64) error {
	c.observeMu.Lock()
	c.mu.Lock()
	err := remoteContextError(ctx)
	if err == nil {
		err = c.fatalErr
	}
	if err == nil && (c.terminating || (epoch != nil && (c.epoch != *epoch || c.state != StateConnected))) {
		err = ErrNotConnected
	}
	if err == nil && msg.Activation == nil && defaultNamespace(msg.Namespace) == defaultNamespace(c.namespace) {
		fn := c.functions[msg.FunctionID]
		if fn.policy || c.functionChanges[msg.FunctionID] != 0 {
			call := &orderedInvoke{frame: frame, functionID: msg.FunctionID}
			if msg.InvocationID != nil {
				call.id, call.ctx = *msg.InvocationID, ctx
			}
			err = c.admitOrderedInvokeLocked(call, fn, epoch != nil)
			c.mu.Unlock()
			c.observeMu.Unlock()
			return err
		}
	}
	if err == nil && epoch == nil && c.state != StateConnected {
		c.offline = append(c.offline, frame)
		c.mu.Unlock()
		c.observeMu.Unlock()
		return nil
	}
	c.mu.Unlock()
	c.observeMu.Unlock()
	if err != nil {
		return err
	}
	if epoch != nil {
		if c.sendOnEpochContext(ctx, *epoch, frame) {
			return nil
		}
		if err := remoteContextError(ctx); err != nil {
			return err
		}
		return ErrNotConnected
	}
	select {
	case c.outbound <- frame:
		return nil
	case <-ctx.Done():
		return remoteContextError(ctx)
	case <-c.shutdown:
		return ErrNotConnected
	}
}

// admitOrderedInvokeLocked requires observeMu and mu. Socket-scoped calls cannot be
// held for a later acknowledgment or epoch. Only unscoped, owned policy calls wait
// here, bound to the exact definition that requires negotiation.
func (c *Client) admitOrderedInvokeLocked(call *orderedInvoke, fn registeredFunction, scoped bool) error {
	ready := c.registeredLocked(c.epoch)
	if ready && fn.policy {
		if feature := c.missingFunctionFeatureLocked(fn); feature != "" {
			return unsupportedPolicyInvoke(call.functionID, feature)
		}
	}
	if !ready && (scoped || c.state == StateFailed) {
		return ErrNotConnected
	}
	if c.orderedInvokes >= maxOrderedInvokes {
		return &InvocationError{Code: "outbound_queue_full", FunctionID: call.functionID, Message: "the ordered function invocation queue is full"}
	}
	c.orderedInvokes++
	if !ready {
		call.definition = fn.observe
		c.heldPolicyInvokes = append(c.heldPolicyInvokes, call)
	} else {
		c.queueOrderedInvokeLocked(call)
	}
	return nil
}

func unsupportedPolicyInvoke(id, feature string) error {
	return &InvocationError{Code: "unsupported", FunctionID: id, Message: fmt.Sprintf("the connected engine does not advertise %s, required by the owned function", feature)}
}

func (c *Client) queueOrderedInvokeLocked(call *orderedInvoke) {
	c.queueObserveFrameLocked(observeFrame{data: call.frame, epoch: c.epoch, invoke: call})
}

// holdOfflinePolicyInvokeLocked also covers a call buffered before the worker acquired
// its policy-bearing definition. A non-owned ID (including another namespace) stays on
// the original offline path. Caller holds observeMu and mu, before WorkerRegistered.
func (c *Client) holdOfflinePolicyInvokeLocked(frame []byte) bool {
	var header struct {
		Type         string    `json:"type"`
		FunctionID   string    `json:"function_id"`
		Namespace    string    `json:"namespace"`
		InvocationID uuid.UUID `json:"invocation_id"`
	}
	if json.Unmarshal(frame, &header) != nil || header.Type != "invokefunction" || defaultNamespace(header.Namespace) != defaultNamespace(c.namespace) {
		return false
	}
	fn := c.functions[header.FunctionID]
	if !fn.policy {
		return false
	}
	if header.InvocationID == uuid.Nil || c.pending[header.InvocationID] != nil {
		call := &orderedInvoke{frame: frame, id: header.InvocationID, functionID: header.FunctionID}
		if err := c.admitOrderedInvokeLocked(call, fn, false); err != nil {
			c.failOrderedInvokeLocked(call, err)
		}
	}
	return true
}

// Flush only after replay has enqueued all negotiated registrations, under observeMu
// and mu. A previously queued call may never fall through to an ordinary replacement.
func (c *Client) replayPolicyInvokesLocked() {
	for _, call := range c.heldPolicyInvokes {
		fn := c.functions[call.functionID]
		var err error
		switch {
		case fn.observe != call.definition:
			err = changedPolicyDefinition(call.functionID)
		default:
			if feature := c.missingFunctionFeatureLocked(fn); feature != "" {
				err = unsupportedPolicyInvoke(call.functionID, feature)
			}
		}
		if err != nil {
			c.orderedInvokes--
			c.failOrderedInvokeLocked(call, err)
		} else {
			c.queueOrderedInvokeLocked(call)
		}
	}
	c.heldPolicyInvokes = nil
}

func changedPolicyDefinition(id string) error {
	return &InvocationError{Code: "function_registration_changed", FunctionID: id, Message: "the owned policy registration was removed before the call could be sent"}
}

// discardHeldPolicyInvokesLocked removes held calls when their waiter is done or the
// definition is withdrawn. The latter fails waiters immediately, even while offline.
func (c *Client) discardHeldPolicyInvokesLocked(match func(*orderedInvoke) bool, err error) {
	kept := c.heldPolicyInvokes[:0]
	for _, call := range c.heldPolicyInvokes {
		if match(call) {
			c.orderedInvokes--
			if err != nil {
				c.failOrderedInvokeLocked(call, err)
			}
		} else {
			kept = append(kept, call)
		}
	}
	clear(c.heldPolicyInvokes[len(kept):])
	c.heldPolicyInvokes = kept
}

func (c *Client) failOrderedInvokeLocked(call *orderedInvoke, err error) {
	if ch := c.pending[call.id]; ch != nil {
		delete(c.pending, call.id)
		ch <- invocationOutcome{err: err}
	}
}

// finishOrderedInvoke releases an admitted slot. If the lane lost its epoch, resolve
// the waiter rather than silently retrying a socket-scoped frame on another engine.
func (c *Client) finishOrderedInvoke(call *orderedInvoke, err error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.orderedInvokes--
	if err != nil {
		c.failOrderedInvokeLocked(call, err)
	}
}

func (c *Client) orderedInvokeLive(call *orderedInvoke) bool {
	if call.id == uuid.Nil {
		return true
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.pending[call.id] != nil && (call.ctx == nil || call.ctx.Err() == nil)
}
