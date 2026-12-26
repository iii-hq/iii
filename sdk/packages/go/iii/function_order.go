package iii

import (
	"cmp"
	"context"
	"encoding/json"
	"fmt"
	"log"
	"slices"
	"time"

	"github.com/google/uuid"
)

// The read loop must not block on its writer during WorkerRegistered. Bound the
// new admissions across the policy queue, pump and writer. Previously accepted
// ordinary offline work is grandfathered when it becomes policy-dependent.
const maxOrderedInvokes = 64

type orderedInvoke struct {
	frame       []byte
	wireID      string // re-encode the immutable frame only when the receipt supplies a prefix
	reserved    bool
	voidPumps   *pumps
	id          uuid.UUID // Nil for void calls: they have no waiter and may outlive Call.
	functionID  string
	ctx         context.Context      // Await/Enqueue only.
	definition  *functionObservers   // exact policy definition selected at admission
	publication *functionPublication // exact attempt that authorized this frame
	epoch       uint64               // zero until associated with a live connection
	deadline    time.Time            // void calls detach from Call's context, not its deadline
	expiry      *time.Timer
	held        bool   // an own-function call held for its registration: deadline bounds it
	seq         uint64 // admission order (callSeq)
}

type offlineFrame struct {
	data      []byte
	candidate *orderedInvoke // Ordinary offline call, not a policy reservation.
	target    string         // the called function, when it can be this worker's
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
		if !f.withdrawal {
			c.beginPublication(f.publication)
		}
		return true
	}
	// Logged after c.mu is released: a log writer may call the client.
	var dropped string
	defer func() {
		if dropped != "" {
			logDroppedVoid(dropped)
		}
	}()
	c.mu.Lock()
	defer c.mu.Unlock()
	call := f.invoke
	if !c.orderedInvokeLiveLocked(call) {
		// A canceled waiter already has its own context error.
		if call.id == uuid.Nil {
			dropped = call.functionID
			c.finishObserveFrameLocked(f, ErrTimeout)
		} else {
			c.finishObserveFrameLocked(f, nil)
		}
		return false
	}
	if p := call.publication; p != nil {
		if p.rejection != nil {
			c.finishObserveFrameLocked(f, p.rejection)
			return false
		}
		if c.publishedFunctions[call.functionID] != p || p.effective == "" || p.epoch != c.epoch {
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
		if err == nil {
			f.invoke.voidPumps = nil // ownership transferred at write
		}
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

type policyTarget struct {
	definition  *functionObservers
	publication *functionPublication
}

func (c *Client) ownedPolicy(id, namespace string, activation *Activation) policyTarget {
	if activation != nil || defaultNamespace(namespace) != defaultNamespace(c.namespace) {
		return policyTarget{}
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	fn := c.wireFunctionLocked(id)
	if !fn.policy {
		return policyTarget{}
	}
	return policyTarget{fn.observe, c.publishedFunctions[fn.message.ID]}
}

func policyDefinition(fn registeredFunction) *functionObservers {
	if fn.policy {
		return fn.observe
	}
	return nil
}

// sendInvoke decides admission and FIFO placement atomically with policy changes and
// WorkerRegistered replay. Observer activations do not carry a target namespace.
func (c *Client) sendInvoke(ctx context.Context, msg *InvokeFunctionMessage, frame []byte, epoch *uint64, policy policyTarget, started *pumps) error {
	c.observeMu.Lock()
	c.mu.Lock()
	err := remoteContextError(ctx)
	if err == nil {
		err = c.fatalErr
	}
	if err == nil && (c.terminating || (epoch != nil && (c.epoch != *epoch || c.state != StateConnected))) {
		err = ErrNotConnected
	}
	var target string
	c.callSeq++
	call := &orderedInvoke{frame: frame, wireID: msg.FunctionID, seq: c.callSeq}
	call.deadline, _ = ctx.Deadline()
	if msg.InvocationID != nil {
		call.id, call.ctx = *msg.InvocationID, ctx
	} else {
		call.voidPumps = started // a written frame is never released
	}
	var origin uint64
	if c.registeredOnConnection {
		origin = c.epoch
	}
	waits := c.waitsForHelloLocked()
	if err == nil && msg.Activation == nil && defaultNamespace(msg.Namespace) == defaultNamespace(c.namespace) {
		fn := c.wireFunctionLocked(msg.FunctionID)
		id := msg.FunctionID
		if fn.message != nil {
			id = fn.message.ID
		}
		if policyDefinition(fn) != policy.definition || (policy.publication != nil && c.publishedFunctions[id] != policy.publication) {
			c.mu.Unlock()
			c.observeMu.Unlock()
			return changedPolicyDefinition(msg.FunctionID)
		}
		ordered := fn.policy || c.functionOrder[id] != 0
		target = id
		call.functionID, call.definition = id, policy.definition
		if ordered {
			err = c.admitOrderedInvokeLocked(call, fn, epoch != nil)
			c.mu.Unlock()
			c.observeMu.Unlock()
			return err
		}
		if waits && c.state == StateFailed {
			err = ErrNotConnected
		}
	}
	if err == nil && waits {
		if epoch != nil {
			call.epoch = *epoch // it does not wait for another connection
		}
		c.boundOwnCallLocked(call, target)
		c.offline = append(c.offline, offlineFrame{data: frame, candidate: call, target: target})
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
	case c.outbound <- outboundFrame{data: frame, target: target, invoke: call, origin: origin}:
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
	call.reserved = true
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
		return c.queueAuthorizedInvokeLocked(call)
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
		if p.effective != "" {
			return p, nil
		}
		return nil, nil
	}
	return nil, unavailablePolicyRegistration(id)
}

// The effective name comes from the receipt; the caller never sends a stamp.
func (c *Client) queueAuthorizedInvokeLocked(call *orderedInvoke) error {
	if p := call.publication; p != nil && p.effective != call.wireID {
		var msg InvokeFunctionMessage
		if err := json.Unmarshal(call.frame, &msg); err != nil {
			c.releaseOrderedInvokeLocked(call, err)
			return err
		}
		msg.FunctionID = p.effective
		var err error
		call.frame, err = prepareJSON(&msg)
		if err != nil {
			c.releaseOrderedInvokeLocked(call, err)
			return err
		}
	}
	c.queueFunctionFrameLocked(call.functionID, observeFrame{data: call.frame, invoke: call})
	return nil
}

// Ownership first becomes known at registration. Keep admission order and all
// already accepted work, even if it exceeds the limit for *new* policy calls.
func (c *Client) promoteOfflineLocked(fn registeredFunction) {
	kept := c.offline[:0]
	for _, f := range c.offline {
		call := f.candidate
		if call == nil || call.functionID != fn.message.ID {
			kept = append(kept, f)
			continue
		}
		c.promoteInvokeLocked(call, fn)
		c.heldPolicyInvokes = append(c.heldPolicyInvokes, call)
	}
	clear(c.offline[len(kept):])
	c.offline = kept
}

func (c *Client) promoteInvokeLocked(call *orderedInvoke, fn registeredFunction) {
	call.definition, call.reserved = fn.observe, true
	c.orderedInvokes++
	c.watchHeldVoidLocked(call)
}

// takeWaitingLocked empties the offline buffer and what an earlier connection left to
// the writer: the frames that waited for this connection's registrations, in the order
// of the caller, for helloFrames. After readyHelloFramesLocked: the writer then waits
// for them when it finds outbound empty. The caller holds observeMu and mu.
func (c *Client) takeWaitingLocked() []observeFrame {
	var waiting []observeFrame
	for more := true; more; {
		select {
		case f := <-c.outbound:
			switch f.epoch {
			case 0:
				c.offline = append(c.offline, offlineFrame{data: f.data, candidate: f.invoke, target: f.target})
			case c.epoch:
				waiting = append(waiting, observeFrame{data: f.data, epoch: c.epoch, publication: f.publication})
			}
		default:
			more = false
		}
	}
	slices.SortStableFunc(c.offline, func(a, b offlineFrame) int { return cmp.Compare(a.seq(), b.seq()) })
	for _, f := range c.offline {
		c.boundOwnCallLocked(f.candidate, f.target)
		// The writer drops an expired void call, and logs it.
		if call := f.candidate; call != nil && call.id != uuid.Nil && !c.orderedInvokeLiveLocked(call) {
			c.releaseOrderedInvokeLocked(call, nil)
			continue
		}
		if family, unobserveID := isObserveFrame(f.data); family {
			if unobserveID != "" {
				c.pendingUnobserve = append(c.pendingUnobserve, unobserveID)
			}
			continue
		}
		waiting = append(waiting, observeFrame{data: f.data, epoch: c.epoch, invoke: f.candidate, target: f.target, buffered: f.candidate == nil || f.candidate.epoch == 0, seq: f.seq()})
	}
	clear(c.offline)
	c.offline = nil
	return waiting
}

// releaseWaitingLocked sends the calls that wait for a WorkerRegistered that does not
// come. The caller holds observeMu and mu.
func (c *Client) releaseWaitingLocked() {
	c.readyHelloFramesLocked(c.epoch)
	c.helloFrames = append(c.helloFrames, c.takeWaitingLocked()...)
}

// readyHelloFramesLocked announces helloFrames to connection epoch's writer, which
// waits for observeMu to take them. The caller holds observeMu and mu.
func (c *Client) readyHelloFramesLocked(epoch uint64) {
	c.helloEpoch = epoch
	c.helloPending.Store(true)
	select {
	case c.helloReady <- struct{}{}:
	default:
	}
}

// takeHelloFrames returns the frames to write now. With none left, all are written.
func (c *Client) takeHelloFrames(epoch uint64) []observeFrame {
	c.observeMu.Lock()
	defer c.observeMu.Unlock()
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.helloEpoch != epoch {
		return nil
	}
	frames := c.helloFrames
	c.helloFrames = nil
	if len(frames) == 0 {
		c.helloPending.Store(false)
	}
	return frames
}

// giveBackHelloFrames: the writer stops with frames it took and did not write.
// Teardown ends them with the rest (discardObserveFramesLocked).
func (c *Client) giveBackHelloFrames(frames ...observeFrame) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.helloFrames = slices.Concat(frames, c.helloFrames)
}

// returnHeldFramesLocked ends frames the writer never wrote. With reconnecting,
// the buffered ones return to the offline buffer in admission order. The caller
// holds mu.
func (c *Client) returnHeldFramesLocked(frames []observeFrame, reconnecting bool) {
	var unsent []offlineFrame
	for _, f := range frames {
		if reconnecting && f.buffered {
			c.boundOwnCallLocked(f.invoke, f.target)
			unsent = append(unsent, offlineFrame{data: f.data, candidate: f.invoke, target: f.target})
			continue
		}
		c.finishObserveFrameLocked(f, ErrNotConnected)
	}
	slices.SortStableFunc(unsent, func(a, b offlineFrame) int { return cmp.Compare(a.seq(), b.seq()) })
	c.restoreOfflineFramesLocked(unsent)
}

func (f offlineFrame) seq() uint64 {
	if f.candidate == nil {
		return 0
	}
	return f.candidate.seq
}

// holdForRegistration keeps a frame of an earlier connection, read from the shared
// outbound channel by connection epoch's writer, behind the registrations and before
// the calls made after it: before WorkerRegistered in the offline buffer, after it on
// the function lane while the registration of the called function is there, else in
// helloFrames while they are not written. It reports whether it took f.
func (c *Client) holdForRegistration(epoch uint64, f outboundFrame) bool {
	c.observeMu.Lock()
	defer c.observeMu.Unlock()
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.terminating || c.state != StateConnected || c.epoch != epoch {
		return false
	}
	call := f.invoke
	c.boundOwnCallLocked(call, f.target)
	if !c.waitsForHelloLocked() {
		held := observeFrame{data: f.data, epoch: epoch, invoke: call, target: f.target, buffered: true, seq: offlineFrame{candidate: call}.seq()}
		if fn := c.wireFunctionLocked(f.target); fn.message != nil && c.functionOrder[fn.message.ID] != 0 {
			c.queueFunctionFrameLocked(fn.message.ID, held)
			return true
		}
		if !c.helloPending.Load() {
			return false
		}
		i := slices.IndexFunc(c.helloFrames, func(h observeFrame) bool { return h.seq > held.seq })
		if i < 0 {
			i = len(c.helloFrames)
		}
		c.helloFrames = slices.Insert(c.helloFrames, i, held)
		return true
	}
	// Before the calls admitted after it.
	i := len(c.offline)
	for call != nil && i > 0 && c.offline[i-1].seq() > call.seq {
		i--
	}
	c.offline = slices.Insert(c.offline, i, offlineFrame{data: f.data, candidate: call, target: f.target})
	return true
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
				c.queueAuthorizedInvokeLocked(call)
			}
		}
	}
	clear(c.heldPolicyInvokes[len(kept):])
	c.heldPolicyInvokes = kept
}

// holdsLocked reports whether the call still waits in the offline buffer or the
// held policy calls.
func (c *Client) holdsLocked(call *orderedInvoke) bool {
	for _, f := range c.offline {
		if f.candidate == call {
			return true
		}
	}
	return slices.Contains(c.heldPolicyInvokes, call)
}

// boundOwnCallLocked: a call to a function of this worker waits for a registration,
// which the call's deadline bounds. Other void calls wait for the connection as long
// as it takes. The caller holds mu.
func (c *Client) boundOwnCallLocked(call *orderedInvoke, target string) {
	if call != nil && target != "" && c.wireFunctionLocked(target).message != nil {
		call.held = true
		c.watchHeldVoidLocked(call)
	}
}

// Void calls have no waiter to remove them on timeout. They remain detached,
// but an engine that never acknowledges cannot retain their reservations forever,
// and a void call held for a registration does not outlive its timeout.
func (c *Client) watchHeldVoidLocked(call *orderedInvoke) {
	if call.expiry != nil {
		call.expiry.Stop()
	}
	if call.id == uuid.Nil && !call.deadline.IsZero() {
		call.expiry = time.AfterFunc(time.Until(call.deadline), func() {
			c.mu.Lock()
			match := func(held *orderedInvoke) bool { return held == call }
			held := c.holdsLocked(call)
			c.discardHeldPolicyInvokesLocked(match, nil)
			c.discardOfflineCandidatesLocked(match, nil)
			c.mu.Unlock()
			// Not under c.mu: a log writer may call the client.
			if held {
				logDroppedVoid(call.functionID)
			}
		})
	}
}

func logDroppedVoid(functionID string) {
	log.Printf("iii: dropped a fire-and-forget call to %q: its timeout passed before the function was registered", functionID)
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
	if call.reserved {
		c.orderedInvokes--
	}
	if p := call.voidPumps; p != nil {
		// User-owned stream closers must not run under the client's mutexes.
		go p.stop("the invocation that held the stream was not sent")
	}
	if err != nil {
		if ch := c.pending[call.id]; ch != nil {
			delete(c.pending, call.id)
			ch <- invocationOutcome{err: err}
		}
	}
}

func (c *Client) orderedInvokeLiveLocked(call *orderedInvoke) bool {
	if call.id == uuid.Nil {
		return (call.definition == nil && !call.held) || call.deadline.IsZero() || time.Now().Before(call.deadline)
	}
	return c.pending[call.id] != nil && call.ctx.Err() == nil
}
