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
func (c *Client) localTarget(functionID, namespace string) (registeredFunction, *callState, bool) {
	c.mu.Lock()
	fn := c.wireFunctionLocked(functionID)
	c.mu.Unlock()
	if fn.observe == nil {
		return registeredFunction{}, nil, false
	}
	st := fn.observe.state.Load()
	if !st.local || (namespace != "" && namespace != st.namespace) {
		return registeredFunction{}, nil, false
	}
	return fn, st, true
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
	if !json.Valid(data) {
		_, err := json.Marshal(data) // the error the remote path gives
		return nil, err
	}
	if len(req.Metadata) > 0 && !json.Valid(req.Metadata) {
		_, err := json.Marshal(req.Metadata)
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
	caller := &Caller{WorkerID: workerID, WorkerName: workerName}
	inv := &invocation{functionID: functionID, invocationID: uuid.NewString(), caller: caller, client: c}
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
			switch out := run(); {
			case out.errBody == nil:
			case fn.omitErrorDetails:
				log.Printf("iii: error invoking function %q: %s", functionID, out.errBody.Code)
			default:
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
