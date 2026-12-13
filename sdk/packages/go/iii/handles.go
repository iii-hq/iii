package iii

import "errors"

// This file holds the handle a function registration returns (FunctionRef) and the
// removal of registrations. Removing one drops it from the in-memory registry, so a
// reconnect does not replay it, and tells the engine when connected. While
// disconnected nothing is sent: the engine forgets a connection's registrations when
// it goes away, and the next connection's replay no longer includes them (the Node
// SDK's skipIfClosed).

// errForeignHandle is returned by Unregister on a handle the SDK did not create.
var errForeignHandle = errors.New("iii: Unregister on a handle not returned by the client")

// FunctionRef is the handle of a registered function, returned by
// [Client.RegisterFunction], [Client.RegisterHTTPFunction] and [RegisterFunctionTyped].
// It mirrors the FunctionRef of the Node SDK: its hook methods set the function's hooks
// by its id, and return the handle for chaining.
type FunctionRef struct {
	// ID is the function id given at registration.
	ID string

	client  *Client
	observe *functionObservers // identifies this registration among later ones of the same id
}

// Unregister removes the function: the engine stops routing invocations to it, and a
// reconnect does not register it again. Its observe state is cleared as well: its
// observers are released (through the removed hooks), calls stop running in-process,
// and reports it still buffered are dropped. The hooks set for its id stay, for a
// later registration of the id.
//
// As the Node SDK's FunctionRef, Unregister is idempotent: once the function is removed,
// the handle no longer controls the id, also after the id is registered again, and
// Unregister does nothing and returns nil. It returns an error only for a FunctionRef
// the client did not return.
func (r *FunctionRef) Unregister() error {
	if r == nil || r.client == nil || r.observe == nil {
		return errForeignHandle
	}
	c := r.client
	c.observeMu.Lock()
	c.mu.Lock()
	fn, ok := c.functions[r.ID]
	current := ok && fn.observe == r.observe
	var ordinary outboundFrame
	if current {
		delete(c.functions, r.ID)
		c.observeByID.Delete(r.ID)
		delete(c.unsupportedWarned, r.ID)
		ordinary = c.withdrawFunctionLocked(fn)
	}
	c.mu.Unlock()
	c.observeMu.Unlock()
	if !current {
		return nil
	}
	r.observe.dispose()
	if ordinary.data != nil {
		c.sendOrdinaryRegistration(ordinary)
	}
	return nil
}

// IsObserved reports whether any observer is active on the function: one atomic load,
// so a source checks it before building an event nobody would receive. False for a
// handle that does not control the function's current registration.
func (r *FunctionRef) IsObserved() bool {
	if r == nil || r.observe == nil {
		return false
	}
	return r.observe.isObserved()
}

// IsObservedFor reports whether call would reach an observer, as
// [Client.IsObservedFor] does: on a function matched by keys ([MatchKeys]), whether an
// observer is filed under one of the call's keys; otherwise [FunctionRef.IsObserved].
// False for a handle that does not control the function's current registration.
func (r *FunctionRef) IsObservedFor(call *Call) bool {
	if r == nil || r.observe == nil {
		return false
	}
	return r.observe.isObservedFor(call)
}

// Observers returns the active observers of the function, as its host sees them.
// Empty for a handle that does not control the function's current registration.
func (r *FunctionRef) Observers() []*Observer {
	if r == nil || r.observe == nil {
		return nil
	}
	return r.observe.observers()
}

// withdrawFunctionLocked only withdraws a definition published (or queued) in
// this epoch. The desired hooks can change before the wire catches up. The caller
// holds observeMu and mu, and sends any returned ordinary frame outside the locks.
func (c *Client) withdrawFunctionLocked(fn registeredFunction) outboundFrame {
	id := fn.message.ID
	if fn.policy {
		c.discardHeldPolicyInvokesLocked(func(call *orderedInvoke) bool { return call.definition == fn.observe }, changedPolicyDefinition(id))
	}
	p := c.publishedFunctions[id]
	if c.terminating || c.state != StateConnected || p == nil || p.definition != fn.observe {
		return outboundFrame{}
	}
	frame, err := prepareJSON(&UnregisterFunctionMessage{ID: id})
	if err != nil {
		return outboundFrame{}
	}
	delete(c.publishedFunctions, id)
	if fn.policy || c.functionOrder[id] != 0 {
		c.queueFunctionFrameLocked(id, observeFrame{data: frame, publication: p, withdrawal: true})
		return outboundFrame{}
	}
	return outboundFrame{data: frame, epoch: c.epoch}
}
