package iii

import (
	"encoding/json"

	"github.com/google/uuid"
)

const featureFXPublication = "fx.publication.v1"

// One registration attempt. The indexes contain only current entries; pending
// frames retain their exact attempt, never a slot that a replacement can reuse.
// Mutable fields are protected by Client.mu.
type functionPublication struct {
	definition       *functionObservers
	token, effective string
	epoch            uint64
	sent             bool
	rejection        error
}

type outboundFrame struct {
	data        []byte
	epoch       uint64
	publication *functionPublication
	target      string         // a call that may be to this worker's own function
	invoke      *orderedInvoke // that call: its deadline, waiter and admission order
	origin      uint64         // the registered connection it was sent on, or 0
}

// publicationFrame is transport-only: neither CallRequest nor registration
// options can supply this field. Legacy frames are returned byte for byte.
func publicationFrame(frame []byte, token string) ([]byte, error) {
	if token == "" {
		return frame, nil
	}
	field, _ := json.Marshal(token)
	out := make([]byte, 0, len(frame)+len(field)+18)
	out = append(out, frame[:len(frame)-1]...)
	out = append(out, `,"publication_id":`...)
	out = append(out, field...)
	return prepareFrame(append(out, '}'))
}

func (c *Client) recordPublicationLocked(fn registeredFunction, frame []byte) (*functionPublication, []byte) {
	p := &functionPublication{definition: fn.observe, epoch: c.epoch}
	if c.registeredOnConnection && c.engineFeatures[featureFXPublication] {
		p.token = uuid.NewString()
		var err error
		frame, err = publicationFrame(frame, p.token)
		if err != nil {
			return nil, nil
		}
		c.publicationByToken[p.token] = p
	}
	c.publishedFunctions[fn.message.ID] = p
	return p, frame
}

func (c *Client) retirePublicationLocked(p *functionPublication) {
	delete(c.publishedFunctions, p.definition.functionID)
	delete(c.publicationByToken, p.token)
	if c.publicationByID[p.effective] == p {
		delete(c.publicationByID, p.effective)
	}
}

func (c *Client) beginPublication(p *functionPublication) {
	if p != nil {
		c.mu.Lock()
		p.sent = true // the response can arrive before Write returns
		c.mu.Unlock()
	}
}

// A negotiated receipt identifies the submitted definition by token, and
// supplies its effective ID. Never infer a prefix or use owner/revision as proof.
func (c *Client) receiptLocked(epoch uint64, token, id, namespace string) (*functionPublication, registeredFunction) {
	if c.terminating || c.state != StateConnected || c.epoch != epoch || namespace != defaultNamespace(c.namespace) || id == "" {
		return nil, registeredFunction{}
	}
	var p *functionPublication
	if c.registeredOnConnection && c.engineFeatures[featureFXPublication] {
		p = c.publicationByToken[token]
	} else if token == "" {
		p = c.publishedFunctions[id]
	}
	if p == nil || !p.sent || p.epoch != epoch || (p.effective != "" && p.effective != id) {
		return nil, registeredFunction{}
	}
	fn := c.functions[p.definition.functionID]
	if fn.observe != p.definition {
		return nil, registeredFunction{}
	}
	return p, fn
}

func (c *Client) onFunctionRegistered(epoch uint64, token string, msg *FunctionRegisteredMessage) {
	c.observeMu.Lock()
	defer c.observeMu.Unlock()
	c.mu.Lock()
	defer c.mu.Unlock()
	p, fn := c.receiptLocked(epoch, token, msg.ID, msg.Namespace)
	if p == nil || fn.observe.heldOn(epoch) || (p.token != "" && p.rejection != nil) {
		return
	}
	if p.token != "" {
		p.effective = msg.ID
		c.publicationByID[msg.ID] = p
	}
	fn.observe.onFunctionRegistered(msg, epoch)
	if fn.policy {
		c.replayPolicyInvokesLocked()
	}
}

func (c *Client) applyFunctionRejection(epoch uint64, token string, msg *RegistrationRejectedMessage) bool {
	c.observeMu.Lock()
	defer c.observeMu.Unlock()
	c.mu.Lock()
	defer c.mu.Unlock()
	p, fn := c.receiptLocked(epoch, token, msg.FunctionID, msg.Namespace)
	if p == nil {
		return false
	}
	p.rejection = &InvocationError{Code: msg.Code, FunctionID: fn.message.ID, Message: "the engine rejected the owned policy registration"}
	fn.observe.onRegistrationRejected(epoch)
	c.reporter.discardFunction(fn.message.ID)
	if fn.policy {
		c.replayPolicyInvokesLocked()
	}
	return true
}

// Called on the reader with mu held. A stamp is evidence only for the
// effective name, current definition and negotiated socket it belongs to.
func (c *Client) matchesDeliveryLocked(epoch uint64, token string, msg *InvokeFunctionMessage, fn registeredFunction) bool {
	if !c.registeredLocked(epoch) || c.terminating || !c.engineFeatures[featureFXPublication] || (msg.FXContext != nil && !c.engineFeatures[featureFXContext]) {
		return false
	}
	if msg.Namespace != "" && msg.Namespace != defaultNamespace(c.namespace) {
		return false
	}
	p := c.publicationByToken[token]
	return p != nil && p.epoch == epoch && p.rejection == nil && p.definition == fn.observe && p.effective != "" && p.effective == msg.FunctionID
}

// Prefer the authoritative wire name when looking up a routed target.
func (c *Client) wireFunctionLocked(id string) registeredFunction {
	if p := c.publicationByID[id]; p != nil {
		return c.functions[p.definition.functionID]
	}
	return c.functions[id]
}
