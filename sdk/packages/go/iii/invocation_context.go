package iii

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
)

// This file is the current-invocation context: a context.Context value, set around
// every handler and its deliver hook, remote (an inbound InvokeFunction) and local
// (in-process dispatch). Outgoing calls read it to send caller and observe_depth. Go
// handlers already receive a ctx, so propagation is explicit: pass the handler's (or
// the deliver hook's) ctx to Call.

type invocationKey struct{}

// invocation is the context value.
type fxContinuation struct {
	owner *Client
	epoch uint64
	ref   string
}

var errFXConnection = errors.New("iii: restricted invocation context requires its original negotiated connection")

type invocation struct {
	fx           *fxContinuation
	functionID   string
	invocationID string
	caller       *Caller
	activation   *Activation
	observeDepth uint32
	// metadata is the invocation's metadata sidecar, as the call's observers see it.
	metadata json.RawMessage
	// trace is the W3C trace context the invocation arrived with; local report items
	// carry it, so the target's activation joins the observed trace.
	trace traceContext
	// localDepth counts the local calls nested above this one (0 for a remote one).
	localDepth int
	// client runs the handler: CurrentClient gives it.
	client *Client
}

func withInvocation(ctx context.Context, inv *invocation) context.Context {
	return context.WithValue(ctx, invocationKey{}, inv)
}

func invocationFrom(ctx context.Context) *invocation {
	if ctx == nil {
		return nil
	}
	inv, _ := ctx.Value(invocationKey{}).(*invocation)
	return inv
}

// InvocationFromContext returns the invocation a handler's ctx belongs to, remote or
// local. ok is false outside any handler.
//
//	func handler(ctx context.Context, data json.RawMessage) (any, error) {
//	    if inv, ok := iii.InvocationFromContext(ctx); ok {
//	        log.Printf("%s called by %+v", inv.InvocationID, inv.Caller)
//	    }
//	    ...
//	}
func InvocationFromContext(ctx context.Context) (Invocation, bool) {
	inv := invocationFrom(ctx)
	if inv == nil {
		return Invocation{}, false
	}
	out := Invocation{
		FunctionID:   inv.functionID,
		InvocationID: inv.invocationID,
		Caller:       cloneCaller(inv.caller),
		ObserveDepth: inv.observeDepth,
	}
	if inv.activation != nil {
		a := *inv.activation
		out.Activation = &a
	}
	return out, true
}

// CurrentClient returns the client of the place where the caller runs:
//
//  1. With the ctx of a handler (or a ctx made from it): the client that runs the
//     handler.
//  2. Else, when the process has one client: that client.
//  3. Else an error: the process has no client, or more than one and the SDK does not
//     pick one. Pass the client to the call.
//
// A client is of the process from [New] (or [RegisterWorker]) until its [Client.Close]
// or [Client.Shutdown]. The shutdown takes it out of step 2 only: a handler of it that
// still runs keeps it in step 1.
//
//	func handler(ctx context.Context, data json.RawMessage) (any, error) {
//	    client, err := iii.CurrentClient(ctx)
//	    if err != nil {
//	        return nil, err
//	    }
//	    return client.Call(ctx, iii.CallRequest{FunctionID: "state::get", Payload: data})
//	}
func CurrentClient(ctx context.Context) (*Client, error) {
	if inv := invocationFrom(ctx); inv != nil && inv.client != nil {
		return inv.client, nil
	}
	clients := processClients()
	switch len(clients) {
	case 1:
		return clients[0], nil
	case 0:
		return nil, errors.New("iii: this process has no iii client: call iii.RegisterWorker first")
	default:
		return nil, fmt.Errorf("iii: this process has %d iii clients and no handler runs here: pass the client to the call", len(clients))
	}
}

func cloneCaller(c *Caller) *Caller {
	if c == nil {
		return nil
	}
	out := *c
	out.Parent = cloneCaller(c.Parent)
	return &out
}

// stripCaller drops parent (one level only); nil when nothing is left.
func stripCaller(c *Caller) *Caller {
	if c == nil {
		return nil
	}
	out := Caller{WorkerID: c.WorkerID, WorkerName: c.WorkerName, FunctionID: c.FunctionID, InvocationID: c.InvocationID}
	if out == (Caller{}) {
		return nil
	}
	return &out
}

// callerFor is the caller an outbound call asserts from inside a handler: that
// handler, and its own caller one level up.
func callerFor(inv *invocation) *Caller {
	return &Caller{FunctionID: inv.functionID, InvocationID: inv.invocationID, Parent: stripCaller(inv.caller)}
}

// callerDoc is a caller as a filter reads it (filters.md §1): only the fields it has.
func callerDoc(c *Caller) map[string]any {
	m := make(map[string]any, 5)
	if c.WorkerID != "" {
		m["worker_id"] = c.WorkerID
	}
	if c.WorkerName != "" {
		m["worker_name"] = c.WorkerName
	}
	if c.FunctionID != "" {
		m["function_id"] = c.FunctionID
	}
	if c.InvocationID != "" {
		m["invocation_id"] = c.InvocationID
	}
	if c.Parent != nil {
		m["parent"] = callerDoc(c.Parent)
	}
	return m
}
