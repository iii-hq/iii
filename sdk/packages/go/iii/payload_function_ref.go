package iii

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"unicode/utf8"

	"github.com/invopop/jsonschema"
)

// PayloadFunctionRef is a function ID passed in a typed payload, not a
// registration handle or a grant. Its JSON representation is just the ID
// string. Use a pointer tagged omitempty for an optional request field.
type PayloadFunctionRef[I, O any] string

// ID returns the referenced function's ID.
func (r PayloadFunctionRef[I, O]) ID() string { return string(r) }

var errPayloadFunctionID = errors.New("iii: payload function reference must be a nonblank function ID string")

func (r PayloadFunctionRef[I, O]) valid() bool {
	return utf8.ValidString(string(r)) && strings.TrimSpace(string(r)) != ""
}

// MarshalJSON encodes the ID without any routing options or metadata.
func (r PayloadFunctionRef[I, O]) MarshalJSON() ([]byte, error) {
	if !r.valid() {
		return nil, errPayloadFunctionID
	}
	return json.Marshal(string(r))
}

// UnmarshalJSON accepts only a nonblank ID string.
func (r *PayloadFunctionRef[I, O]) UnmarshalJSON(data []byte) error {
	var id string
	if !utf8.Valid(data) || !json.Valid(data) || hasLoneFxSurrogate(data) || json.Unmarshal(data, &id) != nil {
		return errPayloadFunctionID
	}
	ref := PayloadFunctionRef[I, O](id)
	if !ref.valid() {
		return errPayloadFunctionID
	}
	*r = ref
	return nil
}

// JSONSchema describes the scalar reference for Go's JSON Schema reflector.
func (PayloadFunctionRef[I, O]) JSONSchema() *jsonschema.Schema {
	return &jsonschema.Schema{Type: "string", Extras: map[string]any{functionRefMarker: true}}
}

func (PayloadFunctionRef[I, O]) payloadFunctionReference() {}

type payloadFunctionSchema interface {
	schemaProvider
	payloadFunctionReference()
}

// Call marshals input, routes the reference through [CurrentClient] with ctx,
// and decodes the result. It always uses [DispatchRemote]. An optional
// [CallRequest] supplies Metadata, Action, Timeout and Namespace; the ID,
// payload and dispatch come from the reference and input. Observer must be nil.
// A void call returns the zero O; an enqueue call decodes the receipt as O.
func (r PayloadFunctionRef[I, O]) Call(ctx context.Context, input I, opts ...CallRequest) (O, error) {
	var out O
	if !r.valid() {
		return out, errPayloadFunctionID
	}
	if len(opts) > 1 {
		return out, errors.New("iii: payload function reference accepts at most one CallRequest")
	}
	var req CallRequest
	if len(opts) == 1 {
		req = opts[0]
	}
	if req.Observer != nil {
		return out, errors.New("iii: payload function reference cannot call through an observer")
	}
	client, err := CurrentClient(ctx)
	if err != nil {
		return out, err
	}
	payload, err := json.Marshal(input)
	if err != nil {
		return out, err
	}
	req.FunctionID, req.Payload, req.Data, req.Dispatch = r.ID(), payload, nil, DispatchRemote
	// Resolve in this worker's namespace, even for an id (engine::, configuration::)
	// that ordinary implicit calls route to the default one.
	if req.Namespace == "" {
		req.Namespace = defaultNamespace(client.namespace)
	}
	res, err := client.Call(ctx, req)
	if err != nil || (req.Action != nil && req.Action.Type == "void") {
		return out, err
	}
	if err := json.Unmarshal(res, &out); err != nil {
		return out, err
	}
	return out, nil
}
