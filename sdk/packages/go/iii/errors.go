package iii

import (
	"errors"
	"fmt"
)

// This file is the ergonomic error surface over the wire ErrorBody (protocol.go).
// It mirrors the two reference SDKs' error models, mapped to Go idiom:
//
//   - Node's IIIInvocationError (errors.ts), a single typed error carrying the
//     engine's {code, message, stacktrace} plus the targeted function_id, becomes
//     InvocationError below.
//   - Rust's IIIError enum (error.rs: NotConnected, Timeout, Remote{...}) becomes
//     the ErrNotConnected / ErrTimeout sentinels plus InvocationError for the Remote
//     case, so callers use errors.Is for the flag-like failures and errors.As to read
//     a remote error's code/stacktrace.

// Sentinel errors for the two failure modes that carry no payload. Compare with
// errors.Is. These line up with the Rust IIIError::NotConnected / ::Timeout variants.
var (
	// ErrNotConnected is returned by Call when the client has no live connection and
	// the call cannot be buffered (a call through an observer, or one cancelled by
	// shutdown).
	ErrNotConnected = errors.New("iii: not connected")
	// ErrTimeout is returned when no InvocationResult arrives within the call's timeout
	// (DefaultInvocationTimeout unless overridden).
	ErrTimeout = errors.New("iii: invocation timed out")
)

// InvocationError wraps a remote ErrorBody returned by the engine in
// InvocationResult.error, annotated with the function that was invoked. It is the Go
// counterpart of Node's IIIInvocationError: one error type across all remote failure
// modes (RBAC FORBIDDEN, handler error, …), disambiguated by Code.
//
// Recover the details with errors.As:
//
//	var ie *iii.InvocationError
//	if errors.As(err, &ie) && ie.Code == "FORBIDDEN" { ... }
type InvocationError struct {
	// Code is the engine's machine-readable error code (e.g. "FORBIDDEN").
	Code string
	// Message is the human-readable description.
	Message string
	// FunctionID is the function whose invocation failed; empty if not known.
	FunctionID string
	// Stacktrace is the remote stack trace, when the engine provides one.
	Stacktrace string
	// cause is the local error behind it (a sink's own error), for Unwrap.
	cause error
}

func (e *InvocationError) Error() string {
	if e.FunctionID != "" {
		return fmt.Sprintf("iii: invocation of %q failed: %s: %s", e.FunctionID, e.Code, e.Message)
	}
	return fmt.Sprintf("iii: invocation failed: %s: %s", e.Code, e.Message)
}

// Unwrap is the local error behind e, nil for an error from the engine: for a call
// whose sink failed (STREAM_ABORTED, "the sink failed: ..."), the sink's own error, so
// errors.Is and errors.As reach it.
func (e *InvocationError) Unwrap() error { return e.cause }

// RegistrationRejectedError is the terminal error the engine returns when a
// worker's registration is refused for good: a WORKER_NAMESPACE_CONFLICT, where
// another live worker already owns this name in the namespace, or a name or
// namespace the session may not use (WORKER_NAME_FORBIDDEN, NAMESPACE_FORBIDDEN).
// It is delivered to every pending invocation and reported by [Client.FatalError];
// the worker stops and does not reconnect. Mirrors the Node/Python/Rust SDKs.
//
// Recover the details with errors.As:
//
//	var re *iii.RegistrationRejectedError
//	if errors.As(err, &re) { ... re.Code, re.Namespace ... }
type RegistrationRejectedError struct {
	// Code is the rejection code, e.g. "WORKER_NAMESPACE_CONFLICT".
	Code string
	// Namespace is the namespace of the refused registration.
	Namespace string
	// WorkerName is the refused worker name, when the engine sends it.
	WorkerName string
	// FunctionID is the rejected function id for a function conflict.
	FunctionID string
	// OwnerWorkerID is the id of the worker that already owns the name, empty when
	// the refusal is not a conflict.
	OwnerWorkerID string
}

// sessionRefusals says what the session may not do, for the codes that refuse its
// permissions. No other worker is involved, so the engine names no owner.
var sessionRefusals = map[string]string{
	"WORKER_NAME_FORBIDDEN": "use this worker name",
	"NAMESPACE_FORBIDDEN":   "use this namespace",
	"FORBIDDEN":             "register a worker",
}

func (e *RegistrationRejectedError) Error() string {
	kind, name := "worker", e.WorkerName
	if e.FunctionID != "" {
		kind, name = "function", e.FunctionID
	}
	reason := ""
	if e.OwnerWorkerID != "" {
		reason = " already owned by worker " + e.OwnerWorkerID
	} else if refusal, ok := sessionRefusals[e.Code]; ok {
		reason = ": this session may not " + refusal
	}
	return fmt.Sprintf("iii: registration rejected (%s): %s %q in namespace %q%s",
		e.Code, kind, name, e.Namespace, reason)
}

// The codes of the stream errors: an [*InvocationError] with one of these Code values,
// returned by stream operations and by a call whose streams failed. Recover the code
// with errors.As:
//
//	var ie *iii.InvocationError
//	if errors.As(err, &ie) && ie.Code == iii.CodeStreamAborted {
//	    // the writer aborted: the data read so far is incomplete
//	}
const (
	// CodeStreamAborted: the stream ended with an abort (its writer called
	// [OutputStream.Abort], failed, or went away before it closed), or could not be
	// opened. The data read before it is not the whole stream. A call whose sink
	// received an aborted stream fails with it too, even when the function succeeded.
	// Through an engine pipe the Message is the engine's reason (channel writer aborted:
	// closed with code 1011); in-process it is the writer's own. A call whose own sink
	// failed (its Write, Flush or Close returned an error) fails with Message "the sink
	// failed: <its error>", wrapping it (errors.Is and errors.As reach it), whatever the
	// function returned.
	CodeStreamAborted = "STREAM_ABORTED"
	// CodeStreamNotAllowed: a payload holding a stream sent with [EnqueueAction]. A
	// queued job can run after the pipe expired, and a retry cannot read the stream
	// again. Nothing was sent.
	CodeStreamNotAllowed = "STREAM_NOT_ALLOWED"
	// CodeStreamClosed: a write or a send on a stream already closed or aborted, or
	// after its reader left.
	CodeStreamClosed = "STREAM_CLOSED"
	// CodeStreamInUse: a stream already in use: a second read of an [InputStream], the
	// same stream twice in one payload, or a stream sent on after it was read to the end
	// or already sent.
	CodeStreamInUse = "STREAM_IN_USE"
)

func streamError(code, message string) *InvocationError {
	return &InvocationError{Code: code, Message: message}
}

func streamAbortedError(reason string) *InvocationError {
	return streamError(CodeStreamAborted, reason)
}

func streamClosedError(message string) *InvocationError {
	return streamError(CodeStreamClosed, message)
}

func streamInUseError(message string) *InvocationError {
	return streamError(CodeStreamInUse, message)
}

// newInvocationError builds an InvocationError from a wire ErrorBody and the function
// it targeted. body must be non-nil.
func newInvocationError(body *ErrorBody, functionID string) *InvocationError {
	e := &InvocationError{
		Code:       body.Code,
		Message:    body.Message,
		FunctionID: functionID,
	}
	if body.Stacktrace != nil {
		e.Stacktrace = *body.Stacktrace
	}
	return e
}
