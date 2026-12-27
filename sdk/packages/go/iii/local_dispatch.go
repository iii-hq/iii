package iii

import (
	"bytes"
	"context"
	"encoding/json"
	"log"
	"sync"
	"time"

	"github.com/google/uuid"
)

// This file is the local path of Call: a function this worker hosts, confirmed by the
// engine for in-process calls, runs here without touching the wire, and is delivered
// here: this worker evaluates its observers' capture and filters, which the engine never
// sees. Nobody observing it means zero frames; matched observers mean one report item.

// lateResultReason is the reason the streams of a result that came after its caller
// stopped waiting are aborted with.
const lateResultReason = "the caller stopped waiting for the result that held the stream"

// localTarget returns the function Call may run in-process, with the call state it
// starts with: registered here, the engine confirmed it with local_dispatch, the
// local-dispatch option is on, and the resolved namespace is the one the engine
// registered it in (empty: this worker's).
//
// While disconnected the last answer holds, so a worker keeps serving itself. Every
// connection signs in anew, though: this one may have a caller_context, which only the
// engine states, or fewer grants. Until its functionregistered arrived, wait is not nil:
// ask again once it is closed. An engine says nothing when it does not allow a
// registration: a function it has not confirmed in localWait is left to it, unless the
// confirmation still arrives.
func (c *Client) localTarget(functionID, namespace string) (fn registeredFunction, st *callState, wait <-chan struct{}, ok bool) {
	c.mu.Lock()
	fn, ok = c.functions[functionID]
	// taken before the call state is read, so no change after that is missed
	signal, epoch, connected, since := c.localSignal, c.epoch, c.conn != nil, time.Since(c.connectedAt)
	confirms := !c.registeredOnConnection || c.engineFeatures[FeatureObserveV1]
	c.mu.Unlock()
	if !ok || fn.observe == nil {
		return registeredFunction{}, nil, nil, false
	}
	st = fn.observe.state.Load()
	if !st.local || (namespace != "" && namespace != st.namespace) {
		return registeredFunction{}, nil, nil, false
	}
	if connected && st.localEpoch != epoch {
		// an engine without observe.v1 confirms nothing: it takes the call itself
		if !confirms || since >= localWait {
			return registeredFunction{}, nil, nil, false
		}
		return fn, st, signal, false
	}
	return fn, st, nil, true
}

// localWait is how long after it opened a connection has to confirm a function: that
// long its worker's own calls of the function wait (or for half their timeout).
const localWait = 5 * time.Second

// decideLocal is localTarget once it has an answer, or a miss (the engine takes the
// call) after half the time left to deadline or ctx's. It ends with an error when ctx is done, or
// the client was closed or rejected for good: such a call runs nowhere.
func (c *Client) decideLocal(ctx context.Context, functionID, namespace string, deadline time.Time) (registeredFunction, *callState, bool, error) {
	if d, ok := ctx.Deadline(); ok && d.Before(deadline) {
		deadline = d
	}
	until := time.Now().Add(time.Until(deadline) / 2)
	late := false
	for {
		fn, st, wait, ok := c.localTarget(functionID, namespace)
		// asked after it: a client that stops says so before its connection reads as gone
		if err := c.callEnded(ctx); err != nil {
			return registeredFunction{}, nil, false, err
		}
		if wait == nil || late {
			return fn, st, ok, nil
		}
		c.mu.Lock()
		left := min(time.Until(until), time.Until(c.connectedAt.Add(localWait)))
		c.mu.Unlock()
		timer := time.NewTimer(left)
		select {
		case <-wait:
		case <-timer.C:
			late = !time.Now().Before(until)
		case <-ctx.Done():
		case <-c.shutdown:
		}
		timer.Stop()
	}
}

// callEnded is why a call that waited is not made any more, nil when it still is.
func (c *Client) callEnded(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := c.FatalError(); err != nil {
		return err
	}
	select {
	case <-c.shutdown:
		return ErrNotConnected
	default:
		return nil
	}
}

// checkCallJSON is the error the remote path gives for a payload or metadata that is not
// JSON.
func checkCallJSON(req CallRequest) error {
	if data := req.payload(); data != nil && !json.Valid(data) {
		_, err := json.Marshal(data)
		return err
	}
	if len(req.Metadata) > 0 && !json.Valid(req.Metadata) {
		_, err := json.Marshal(req.Metadata)
		return err
	}
	return nil
}

// callOnceDecided makes a void call that waits for decideLocal in the background, with
// the payload, metadata and action as they are now. It snapshots them because the call
// outlives this method and the caller may reuse its buffers; invokeLocal still hands a
// private function the snapshot by reference, so the void caller sees no difference.
func (c *Client) callOnceDecided(ctx context.Context, req CallRequest, namespace string, deadline time.Time) {
	req.Payload, req.Data = bytes.Clone(req.payload()), nil
	req.Metadata = bytes.Clone(req.Metadata)
	if req.Action != nil {
		action := *req.Action
		req.Action = &action
	}
	ctx = context.WithoutCancel(ctx)
	go func() {
		fn, st, ok, err := c.decideLocal(ctx, req.FunctionID, namespace, deadline)
		switch {
		case ok:
			_, err = c.invokeLocal(ctx, fn, st, req, deadline)
		case err == nil:
			_, err = c.callRemote(ctx, req, namespace, nil, deadline)
		}
		if err != nil {
			log.Printf("iii: error invoking function %q: %v", req.FunctionID, err)
		}
	}()
}

// wakeLocalCalls wakes the calls that wait for localTarget to answer.
func (c *Client) wakeLocalCalls() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.wakeLocalCallsLocked()
}

func (c *Client) wakeLocalCallsLocked() {
	close(c.localSignal)
	c.localSignal = make(chan struct{})
}

// invokeLocal runs the handler in-process, inside a new invocation context, then
// delivers the call with st, the call state it started with. The handler gets a copy of
// the payload and the caller its own encoding of the result (value semantics, as over
// the wire), except for a private function, whose payload and result pass by
// reference. Timeouts and errors have the remote path's shape: ErrTimeout, and an
// *InvocationError carrying the error body.
//
// Streams pass with no pipe: the handler reads the rest of the caller's source, which
// counts as sent, or writes into the caller's sink. The call returns once the sinks it
// passed ended, by deadline (R4); a call that fails aborts the sources it passed, as a
// remote one stops their pumps.
func (c *Client) invokeLocal(ctx context.Context, fn registeredFunction, st *callState, req CallRequest, deadline time.Time) (json.RawMessage, error) {
	data := req.payload()
	if data == nil {
		data = json.RawMessage("{}")
	}
	if err := checkCallJSON(req); err != nil {
		return nil, err
	}
	f := fn.observe
	functionID := fn.message.ID
	private := f.private
	copyOf := func(raw json.RawMessage) json.RawMessage {
		if private {
			return raw
		}
		return bytes.Clone(raw)
	}

	parent := invocationFrom(ctx)
	workerID, workerName := c.identity()
	// The engine registered this function, and so this worker, in st.namespace.
	caller := &Caller{WorkerID: workerID, WorkerName: workerName, Namespace: st.namespace}
	inv := &invocation{functionID: functionID, invocationID: uuid.NewString(), caller: caller}
	if parent != nil {
		caller.FunctionID = parent.functionID
		caller.InvocationID = parent.invocationID
		caller.Parent = stripCaller(parent.caller)
		inv.observeDepth = parent.observeDepth
		inv.trace = parent.trace
		inv.localDepth = parent.localDepth + 1
	}
	if len(req.Metadata) > 0 {
		inv.metadata = copyOf(req.Metadata)
	}

	// Delivered to the observers active when the call started, by the hooks set then:
	// an unobserved call without a deliver hook is never reported, and its input is not
	// copied for it.
	delivering := st.delivering()
	input := copyOf(data)
	// what observers see is the payload as the caller passed it
	observedInput := input
	if delivering {
		observedInput = copyOf(data)
	}
	// The handler runs on the client's lifetime context, as a remote one runs on the
	// connection's: the caller's cancellation and values do not reach it.
	// The handler gets its own copy of the metadata: what it does with it cannot
	// change the report (made from inv.metadata, the snapshot taken at call start).
	// The caller's trace context does reach it (otel.go), so its span joins the trace.
	hctx := withInvocation(withMetadata(injectTraceContext(c.lifeCtx, extractTraceContext(ctx)), copyOf(inv.metadata)), inv)

	// The caller's sources are the handler's now.
	sources, err := handOverLocal(data)
	if err != nil {
		return nil, err
	}

	void := req.Action != nil && req.Action.Type == "void"
	run := func() outcome {
		started := time.Now()
		return c.runInvocation(hctx, fn, input, !private, streamCall{answered: !void}, func(ctx context.Context, handler outcome) outcome {
			duration := time.Since(started)
			c.reporter.recordLocal(functionID, handler.errBody == nil, float64(duration)/float64(time.Millisecond))
			if !delivering {
				return handler
			}
			return f.deliverLocal(ctx, &callDelivery{
				state:        st,
				call:         handlerCall(st, functionID, inv.invocationID, observedInput, handler, caller, inv.metadata),
				handler:      handler,
				copyRaw:      !private,
				startedAt:    started,
				duration:     duration,
				observeDepth: inv.observeDepth,
				trace:        inv.trace,
			})
		})
	}

	if void {
		go func() {
			if out := run(); out.errBody != nil {
				log.Printf("iii: error invoking function %q: %s: %s", functionID, out.errBody.Code, out.errBody.Message)
			}
		}()
		return nil, nil
	}

	// The sinks the caller passes: the call returns once they ended.
	sinks := localSinks(data)
	done := make(chan outcome, 1)
	// left: the caller stopped waiting. A result that comes after is dropped, and so are
	// its streams: nobody reads them.
	var handoff sync.Mutex
	left := false
	go func() {
		out := run()
		handoff.Lock()
		defer handoff.Unlock()
		if left {
			out.sent.stop(lateResultReason)
			return
		}
		done <- out
	}()
	timer := time.NewTimer(c.callTimeout(req.Timeout))
	defer timer.Stop()
	var result json.RawMessage
	// sent are the pumps of the result's streams: a call that fails on its sinks drops
	// the result, and stops them.
	var sent *pumps
	answered := false
	select {
	case out := <-done:
		answered = true
		if out.errBody != nil {
			err = newInvocationError(out.errBody, functionID)
		} else {
			result, sent = out.result, out.sent
		}
	case <-timer.C:
		err = ErrTimeout
	case <-ctx.Done():
		err = ctx.Err()
	case <-c.shutdown:
		err = ErrNotConnected
	}
	if !answered {
		handoff.Lock()
		left = true
		handoff.Unlock()
		select {
		case out := <-done: // it came as the wait ended
			out.sent.stop(lateResultReason)
		default:
		}
	}
	if err != nil {
		abortLocalSources(sources, err)
	}
	if result, err = settleLocalSinks(ctx, sinks, result, err, deadline); err != nil {
		// Failed on its sinks (the handler succeeded): its sources are aborted too, and
		// the streams of the result nobody gets stop.
		abortLocalSources(sources, err)
		sent.stop(abortReason(err))
		return nil, err
	}
	c.trackResult(result)
	return result, nil
}
