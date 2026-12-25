// Package workerconnection holds the RBAC hook types of the iii worker-manager, the Go
// counterpart of the Node @iii-dev/helpers/worker-connection-manager module and the Rust
// iii_helpers::worker_connection_manager module.
//
// The worker-manager rbac block names functions the engine calls for untrusted
// connections on the RBAC port:
//
//   - auth_function_id receives an [AuthInput] during the WebSocket upgrade and returns
//     an [AuthResult] (or an error to refuse the connection).
//   - on_function_registration_function_id receives an [OnFunctionRegistrationInput]
//     and returns an [OnFunctionRegistrationResult].
//
// A hook returns the (possibly remapped) fields, or an error to deny the registration;
// fields left empty in a result keep the value of the original registration request.
// The middleware input is in the core package: iii.MiddlewareFunctionInput.
//
// The JSON names of every field are the wire contract and match the Node and Rust types
// exactly. Arbitrary JSON values (context, metadata, schemas) are json.RawMessage, as in
// the core Go SDK.
package workerconnection

import "encoding/json"

// AuthInput is the input passed to the RBAC auth function during the WebSocket upgrade.
// It carries the HTTP headers, query parameters and client IP of the connecting
// worker's upgrade request.
type AuthInput struct {
	// Headers holds the HTTP headers of the WebSocket upgrade request.
	Headers map[string]string `json:"headers"`
	// QueryParams holds the query parameters of the upgrade URL. Each key maps to all of
	// its values, so repeated keys (?a=1&a=2) are preserved.
	QueryParams map[string][]string `json:"query_params"`
	// IPAddress is the IP address of the connecting client.
	IPAddress string `json:"ip_address"`
}

// AuthResult is the value the RBAC auth function returns. It controls which functions
// the authenticated worker can invoke and what context is forwarded to the middleware.
//
// Every field is optional; the zero value of a field means "use the engine default":
// no namespace-scoped grants, no extra allowed or forbidden functions, function
// registration allowed, an empty context, no function ID prefix and any worker
// name that does not start with page:.
type AuthResult struct {
	// Namespaces grants functions scoped to one namespace each, for example
	// {"orders": ["svc::*"]}. A value is an exact function ID or a wildcard, in either
	// the bare (svc::*) or the match("svc::*") spelling.
	//
	// The keys are also the namespaces the session may declare on
	// engine::workers::register. Leave it nil to add no namespace-scoped grants: the
	// session may then declare any namespace, and only AllowedFunctions and the
	// expose_functions config apply.
	Namespaces map[string][]string `json:"namespaces,omitempty"`
	// AllowedFunctions lists additional function IDs to allow beyond the
	// expose_functions config, in the default namespace only. Put per-namespace grants in
	// Namespaces. Empty means none.
	AllowedFunctions []string `json:"allowed_functions,omitempty"`
	// ForbiddenFunctions lists function IDs to deny even if they match
	// expose_functions. It takes precedence over the allowed lists. Empty means none.
	ForbiddenFunctions []string `json:"forbidden_functions,omitempty"`
	// AllowFunctionRegistration reports whether the worker may register new functions.
	// nil means the engine default, true; set it to new(bool) to deny function
	// registration.
	AllowFunctionRegistration *bool `json:"allow_function_registration,omitempty"`
	// Context is arbitrary JSON forwarded to the middleware function on every invocation
	// (iii.MiddlewareFunctionInput.Context). nil means an empty object.
	Context json.RawMessage `json:"context,omitempty"`
	// FunctionRegistrationPrefix is an optional prefix applied to every function ID this
	// worker registers (the engine registers prefix::id). Empty means no prefix.
	FunctionRegistrationPrefix string `json:"function_registration_prefix,omitempty"`
	// WorkerNames lists the worker names the session may register under on
	// engine::workers::register, matched exactly. A nil pointer omits the field and
	// skips this check. Names that start with page: still need a grant here or in
	// WorkerNamePrefixes. A pointer to an empty list, nil or not, sends [] and allows no
	// name, so a lookup that finds nothing refuses every name. The engine rejects every
	// named registration in that case with WORKER_NAME_FORBIDDEN. Engines without this
	// field ignore it and allow any name: every release and prerelease published so
	// far, 0.28.1 included. Enforcement starts with the first release that includes it.
	WorkerNames *WorkerNames `json:"worker_names,omitzero"`
	// WorkerNamePrefixes lists literal, case-sensitive prefixes. The worker name must
	// start with one of them. A nil pointer omits the field and skips this check. A
	// pointer to an empty list, nil or not, sends [] and allows no name. An empty prefix
	// matches nothing. If WorkerNames is also set, the name must match both. A name that
	// starts with page: needs a prefix that also starts with page:. Engines through
	// 0.28.1 ignore this field.
	WorkerNamePrefixes *WorkerNamePrefixes `json:"worker_name_prefixes,omitzero"`
}

// WorkerNames is a list of worker names for [AuthResult].WorkerNames.
type WorkerNames []string

// MarshalJSON sends a nil list as [], because the engine reads null as no limit.
func (n WorkerNames) MarshalJSON() ([]byte, error) {
	return marshalList(n)
}

// WorkerNamePrefixes is a list of prefixes for [AuthResult].WorkerNamePrefixes.
type WorkerNamePrefixes []string

// MarshalJSON sends a nil list as [], because the engine reads null as no limit.
func (p WorkerNamePrefixes) MarshalJSON() ([]byte, error) {
	return marshalList(p)
}

func marshalList(list []string) ([]byte, error) {
	if list == nil {
		return []byte("[]"), nil
	}
	return json.Marshal(list)
}

// OnFunctionRegistrationInput is the input passed to the
// on_function_registration_function_id hook when a worker attempts to register a
// function through the RBAC port. Return an [OnFunctionRegistrationResult] with the
// (possibly mapped) fields, or an error to deny the registration.
type OnFunctionRegistrationInput struct {
	// FunctionID is the ID of the function being registered.
	FunctionID string `json:"function_id"`
	// Description is the human-readable description of the function, if any.
	Description string `json:"description,omitempty"`
	// Metadata is the arbitrary metadata attached to the function, if any (the engine
	// sends null when there is none).
	Metadata json.RawMessage `json:"metadata,omitempty"`
	// Namespace is the namespace the function registers in. The same ID can exist in
	// several namespaces, so the hook needs it to authorize per namespace. Empty means
	// "default".
	Namespace string `json:"namespace,omitempty"`
	// Context is the auth context from [AuthResult].Context for this session.
	Context json.RawMessage `json:"context"`
	// Private is the registration's private option: only the registering connection
	// may call the function.
	Private bool `json:"private"`
	// Observable is the registration's observable option: false refuses every
	// observer of the function.
	Observable bool `json:"observable"`
	// ArgsFormat is the JSON Schema of the function's observer args, when the
	// registration sets one.
	ArgsFormat json.RawMessage `json:"args_format,omitempty"`
}

// OnFunctionRegistrationResult is the result returned from the
// on_function_registration_function_id hook. Every field is optional; an omitted field
// keeps the original value from the registration request.
type OnFunctionRegistrationResult struct {
	// FunctionID is the mapped function ID. Empty keeps the original.
	FunctionID string `json:"function_id,omitempty"`
	// Description is the mapped description. nil keeps the original; a pointer to ""
	// clears it.
	Description *string `json:"description,omitempty"`
	// Metadata is the mapped metadata. nil keeps the original; any value that is set,
	// including the JSON literal null, replaces it.
	Metadata json.RawMessage `json:"metadata,omitempty"`
	// Private replaces the registration's private option. nil keeps the original.
	Private *bool `json:"private,omitempty"`
	// Observable replaces the registration's observable option. nil keeps the
	// original.
	Observable *bool `json:"observable,omitempty"`
	// ArgsFormat replaces the registration's args_format. nil keeps the original.
	ArgsFormat json.RawMessage `json:"args_format,omitempty"`
}
