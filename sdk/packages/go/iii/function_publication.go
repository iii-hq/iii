package iii

// A publication is one wire attempt, not just one FunctionRef: changing hooks
// can withdraw and republish the same definition on the same connection.
// All state is guarded by Client.mu. Reply slots live only on this connection.
type functionPublication struct {
	definition *functionObservers
	external   bool
	sent       bool
	rejection  error
}

// Keep ordinary function changes on the outbound lane, but never replay a
// queued change on a new socket. The registry is the source of replay.
type outboundFrame struct {
	data        []byte
	epoch       uint64 // nonzero for socket-bound function changes
	publication *functionPublication
}

func (c *Client) recordPublicationLocked(fn registeredFunction) *functionPublication {
	id := fn.message.ID
	p := &functionPublication{definition: fn.observe, external: fn.message.Invocation != nil}
	c.publishedFunctions[id] = p
	if !c.registeredOnConnection || c.engineFeatures[FeatureObserveV1] {
		if _, pending := c.registrationReplies[id]; pending {
			// A regular registration may have been ignored, and external
			// registrations never acknowledge success. Do not count replies or
			// assign one to a later publication after overlapping sends.
			c.registrationReplies[id] = nil
		} else {
			c.registrationReplies[id] = p
		}
	}
	return p
}

func (c *Client) beginPublication(p *functionPublication) {
	if p != nil {
		// Mark before writing: the response may arrive before Write returns.
		c.mu.Lock()
		p.sent = true
		c.mu.Unlock()
	}
}

func (c *Client) onFunctionRegistered(msg *FunctionRegisteredMessage) {
	c.observeMu.Lock()
	defer c.observeMu.Unlock()
	c.mu.Lock()
	defer c.mu.Unlock()
	id := msg.ID
	if c.terminating || c.state != StateConnected {
		return
	}
	pending := c.registrationReplies[id]
	matched := msg.Namespace == defaultNamespace(c.namespace) && pending != nil && pending.sent && !pending.external
	if matched {
		delete(c.registrationReplies, id)
	}
	fn := c.functions[id]
	current := c.publishedFunctions[id]
	if fn.observe != nil && !fn.observe.heldOn(c.epoch) {
		if fn.policy {
			if matched && pending == current && pending.definition == fn.observe && pending.rejection == nil {
				c.confirmedOnWire[id] = pending
				fn.observe.onFunctionRegistered(msg, c.epoch)
			}
		} else if pending == nil || pending == current {
			// Ordinary functions keep their observer behavior without requiring
			// an unambiguous reply slot to register or call them.
			fn.observe.onFunctionRegistered(msg, c.epoch)
		}
	}
	if matched && fn.policy {
		c.reconcilePolicyPublicationLocked(fn)
		c.replayPolicyInvokesLocked()
	}
}

func (c *Client) applyFunctionRejection(msg *RegistrationRejectedMessage) {
	c.observeMu.Lock()
	defer c.observeMu.Unlock()
	c.mu.Lock()
	defer c.mu.Unlock()
	id := msg.FunctionID
	if c.terminating || c.state != StateConnected || msg.Namespace != defaultNamespace(c.namespace) {
		return
	}
	pending, outstanding := c.registrationReplies[id]
	// A takeover without an owner ID can revoke an earlier publication out of
	// band. It cannot be used to make room for another policy registration.
	revocation := msg.Code == "FUNCTION_NAMESPACE_CONFLICT" && msg.OwnerWorkerID == ""
	matched := pending != nil && pending.sent && !revocation
	if matched {
		delete(c.registrationReplies, id)
	} else if revocation && outstanding {
		c.registrationReplies[id] = nil
	}
	fn := c.functions[id]
	current := c.publishedFunctions[id]
	rejection := &InvocationError{Code: msg.Code, FunctionID: id, Message: "the engine rejected the owned policy registration"}
	if active := c.confirmedOnWire[id]; active != nil && (revocation || !matched || pending == active) {
		active.rejection = rejection
		delete(c.confirmedOnWire, id)
	}
	if current != nil && current.definition == fn.observe && (!outstanding || pending == current || revocation || (pending == nil && !fn.policy)) {
		if fn.policy {
			current.rejection = rejection
		}
		fn.observe.onRegistrationRejected(c.epoch)
		c.reporter.discardFunction(id)
	}
	if fn.policy {
		if matched {
			c.reconcilePolicyPublicationLocked(fn)
		}
		c.replayPolicyInvokesLocked()
	}
}

// A retired publication's definitive reply may let the replacement register,
// but can never confirm it. Only its own subsequent reply can do that.
func (c *Client) reconcilePolicyPublicationLocked(fn registeredFunction) {
	if c.publishedFunctions[fn.message.ID] == nil {
		if frame, err := prepareJSON(fn.message); err == nil {
			c.publishFunctionLocked(fn, frame)
		}
	}
}
