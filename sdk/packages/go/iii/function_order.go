package iii

import (
	"context"
	"fmt"
	"time"

	"github.com/google/uuid"
)

// The read loop must not block on its writer during WorkerRegistered. Bound the
// invocations across the offline candidates, held queue, pump and writer together.
const maxOrderedInvokes = 64

type orderedInvoke struct {
	frame       []byte
	id          uuid.UUID // Nil for void calls: they have no waiter and may outlive Call.
	functionID  string
	ctx         context.Context      // Await/Enqueue only.
	definition  *functionObservers   // exact policy definition selected at admission
	publication *functionPublication // exact attempt that authorized this frame
	epoch       uint64               // zero until associated with a live connection
	deadline    time.Time            // void calls detach from Call's context, not its deadline
	expiry      *time.Timer
}

type offlineFrame struct {
	data        []byte
	candidate   *orderedInvoke       // Reserved at admission, before the function is known.
	publication *functionPublication // only used for registration replay, not buffered offline
}

// queueFunctionFrameLocked keeps an ID on the same lane until all its changes and
// invocations have left the writer. Caller holds observeMu and mu.
func (c *Client) queueFunctionFrameLocked(id string, f observeFrame) {
	c.functionOrder[id]++
	f.epoch, f.functionID = c.epoch, id
	c.queueObserveFrameLocked(f)
}

// Validate again at the writer. An ack or a definition change can race the
// pump, and a pending or refused registration must never reach the wire as a call.
func (c *Client) beginFunctionFrame(f observeFrame) bool {
	if f.invoke == nil {
		if f.withdrawal {
			c.mu.Lock()
			if c.confirmedOnWire[f.functionID] == f.publication {
				delete(c.confirmedOnWire, f.functionID)
			}
			c.mu.Unlock()
		} else {
			c.beginPublication(f.publication)
		}
		return true
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	call := f.invoke
	if !c.orderedInvokeLiveLocked(call) {
		c.finishObserveFrameLocked(f, nil)
		return false
	}
	if p := call.publication; p != nil {
		if p.rejection != nil {
			c.finishObserveFrameLocked(f, p.rejection)
			return false
		}
		// A local Unregister queues its frame behind these authorized calls.
		// Keep FIFO unless the engine has already revoked the publication.
		if c.confirmedOnWire[call.functionID] != p {
			c.finishObserveFrameLocked(f, changedPolicyDefinition(call.functionID))
			return false
		}
	}
	return true
}

func (c *Client) finishObserveFrameLocked(f observeFrame, err error) {
	if f.functionID != "" && c.epoch == f.epoch {
		if n := c.functionOrder[f.functionID]; n > 1 {
			c.functionOrder[f.functionID] = n - 1
		} else {
			delete(c.functionOrder, f.functionID)
		}
	}
	if f.invoke != nil {
		c.releaseOrderedInvokeLocked(f.invoke, err)
	}
}

func (c *Client) finishObserveFrame(f observeFrame, err error) {
	c.mu.Lock()
	c.finishObserveFrameLocked(f, err)
	c.mu.Unlock()
}

func defaultNamespace(namespace string) string {
	if namespace == "" {
		return "default"
	}
	return namespace
}

func (c *Client) ownedPolicy(id, namespace string, activation *Activation) *functionObservers {
	if activation != nil || defaultNamespace(namespace) != defaultNamespace(c.namespace) {
		return nil
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return policyDefinition(c.functions[id])
}

func policyDefinition(fn registeredFunction) *functionObservers {
	if fn.policy {
		return fn.observe
	}
	return nil
}

// sendInvoke decides admission and FIFO placement atomically with policy changes and
// WorkerRegistered replay. Observer activations do not carry a target namespace.
func (c *Client) sendInvoke(ctx context.Context, msg *InvokeFunctionMessage, frame []byte, epoch *uint64, policy *functionObservers) error {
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
		if policyDefinition(fn) != policy {
			c.mu.Unlock()
			c.observeMu.Unlock()
			return changedPolicyDefinition(msg.FunctionID)
		}
		ordered := fn.policy || c.functionOrder[msg.FunctionID] != 0
		offline := epoch == nil && c.state != StateConnected
		if ordered || offline {
			call := &orderedInvoke{frame: frame, functionID: msg.FunctionID, definition: policy}
			call.deadline, _ = ctx.Deadline()
			if msg.InvocationID != nil {
				call.id, call.ctx = *msg.InvocationID, ctx
			}
			if ordered {
				err = c.admitOrderedInvokeLocked(call, fn, epoch != nil)
			} else if c.state == StateFailed {
				err = ErrNotConnected
			} else if err = c.reserveOrderedInvokeLocked(call); err == nil {
				c.offline = append(c.offline, offlineFrame{data: frame, candidate: call})
			}
			c.mu.Unlock()
			c.observeMu.Unlock()
			return err
		}
	}
	if err == nil && epoch == nil && c.state != StateConnected {
		c.offline = append(c.offline, offlineFrame{data: frame})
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
	case c.outbound <- outboundFrame{data: frame}:
		return nil
	case <-ctx.Done():
		return remoteContextError(ctx)
	case <-c.shutdown:
		return ErrNotConnected
	}
}

func (c *Client) reserveOrderedInvokeLocked(call *orderedInvoke) error {
	if c.orderedInvokes >= maxOrderedInvokes {
		return &InvocationError{Code: "outbound_queue_full", FunctionID: call.functionID, Message: "the ordered function invocation queue is full"}
	}
	c.orderedInvokes++
	return nil
}

// admitOrderedInvokeLocked requires observeMu and mu. Socket-scoped calls may
// wait for this socket's function ack, but never for another connection.
func (c *Client) admitOrderedInvokeLocked(call *orderedInvoke, fn registeredFunction, scoped bool) error {
	ready := c.registeredLocked(c.epoch)
	if !ready && (scoped || c.state == StateFailed) {
		return ErrNotConnected
	}
	if c.state == StateConnected {
		call.epoch = c.epoch
	}
	if ready && fn.policy {
		p, err := c.policyConfirmationLocked(call.functionID, fn)
		if err != nil {
			return err
		}
		call.publication = p
	}
	if err := c.reserveOrderedInvokeLocked(call); err != nil {
		return err
	}
	if !ready || (fn.policy && call.publication == nil) {
		c.heldPolicyInvokes = append(c.heldPolicyInvokes, call)
		c.watchHeldVoidLocked(call)
	} else {
		c.queueFunctionFrameLocked(call.functionID, observeFrame{data: call.frame, invoke: call})
	}
	return nil
}

// A nil publication and nil error means an exact confirmation may still arrive.
func (c *Client) policyConfirmationLocked(id string, fn registeredFunction) (*functionPublication, error) {
	if feature := c.missingFunctionFeatureLocked(fn); feature != "" {
		return nil, unsupportedPolicyInvoke(id, feature)
	}
	if p := c.publishedFunctions[id]; p != nil && p.definition == fn.observe {
		if p.rejection != nil {
			return nil, p.rejection
		}
		if c.confirmedOnWire[id] == p {
			return p, nil
		}
		return nil, nil
	}
	if pending, ok := c.registrationReplies[id]; ok {
		if pending != nil && !pending.external {
			return nil, nil
		}
		return nil, &InvocationError{Code: "function_registration_changed", FunctionID: id, Message: "no unambiguous confirmation is available for the owned policy registration on this connection"}
	}
	return nil, unavailablePolicyRegistration(id)
}

func unsupportedPolicyInvoke(id, feature string) error {
	return &InvocationError{Code: "unsupported", FunctionID: id, Message: fmt.Sprintf("the connected engine does not advertise %s, required by the owned function", feature)}
}

func unavailablePolicyRegistration(id string) error {
	return &InvocationError{Code: "function_registration_changed", FunctionID: id, Message: "the owned policy registration could not be queued"}
}

// Drain in admission order after negotiation or a registration reply. Calls
// still waiting for confirmation do not occupy the writer or block other IDs.
func (c *Client) replayPolicyInvokesLocked() {
	kept := c.heldPolicyInvokes[:0]
	for _, call := range c.heldPolicyInvokes {
		fn := c.functions[call.functionID]
		switch {
		case !c.orderedInvokeLiveLocked(call):
			c.releaseOrderedInvokeLocked(call, nil)
		case call.epoch != 0 && call.epoch != c.epoch:
			c.releaseOrderedInvokeLocked(call, ErrNotConnected)
		case fn.observe != call.definition:
			c.releaseOrderedInvokeLocked(call, changedPolicyDefinition(call.functionID))
		default:
			call.epoch = c.epoch
			p, err := c.policyConfirmationLocked(call.functionID, fn)
			switch {
			case err != nil:
				c.releaseOrderedInvokeLocked(call, err)
			case p == nil:
				kept = append(kept, call)
			default:
				call.publication = p
				c.queueFunctionFrameLocked(call.functionID, observeFrame{data: call.frame, invoke: call})
			}
		}
	}
	clear(c.heldPolicyInvokes[len(kept):])
	c.heldPolicyInvokes = kept
}

// Void calls have no waiter to remove them on timeout. They remain detached,
// but an engine that never acknowledges cannot retain their reservations forever.
func (c *Client) watchHeldVoidLocked(call *orderedInvoke) {
	if call.id == uuid.Nil && !call.deadline.IsZero() {
		call.expiry = time.AfterFunc(time.Until(call.deadline), func() {
			c.mu.Lock()
			c.discardHeldPolicyInvokesLocked(func(held *orderedInvoke) bool { return held == call }, nil)
			c.mu.Unlock()
		})
	}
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
			c.releaseOrderedInvokeLocked(call, err)
		} else {
			kept = append(kept, call)
		}
	}
	clear(c.heldPolicyInvokes[len(kept):])
	c.heldPolicyInvokes = kept
}

func (c *Client) discardOfflineCandidatesLocked(match func(*orderedInvoke) bool, err error) {
	kept := c.offline[:0]
	for _, f := range c.offline {
		if f.candidate != nil && match(f.candidate) {
			c.releaseOrderedInvokeLocked(f.candidate, err)
		} else {
			kept = append(kept, f)
		}
	}
	clear(c.offline[len(kept):])
	c.offline = kept
}

func (c *Client) releaseOrderedInvokeLocked(call *orderedInvoke, err error) {
	if call.expiry != nil {
		call.expiry.Stop()
	}
	c.orderedInvokes--
	if err != nil {
		if ch := c.pending[call.id]; ch != nil {
			delete(c.pending, call.id)
			ch <- invocationOutcome{err: err}
		}
	}
}

func (c *Client) orderedInvokeLiveLocked(call *orderedInvoke) bool {
	if call.id == uuid.Nil {
		return call.definition == nil || call.deadline.IsZero() || time.Now().Before(call.deadline)
	}
	return c.pending[call.id] != nil && call.ctx.Err() == nil
}
