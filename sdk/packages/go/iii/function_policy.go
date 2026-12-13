package iii

import (
	"bytes"
	"encoding/json"
	"errors"
)

const featureFXFunctionPolicy = "fx.function-policy.v1"

// FnBound is either a [NamedFnBound] or an [InlineFnBound].
type FnBound interface{ fnBound() }

// NamedFnBound names a built-in tier (read-only or enforced) or a tier already
// assigned to the worker. The engine resolves the name at registration.
type NamedFnBound string

func (NamedFnBound) fnBound() {}

// InlineFnBound limits a function's routed call tree. Grade is required. An
// empty Effects grants no effects; Unknown is omitted unless explicitly set.
type InlineFnBound struct {
	Grade   FxGrade   `json:"grade"`
	Effects FxEffects `json:"effects"`
	Unknown *FxGrant  `json:"unknown,omitempty"`
}

func (InlineFnBound) fnBound() {}

// snapshotFnBound validates and serializes a bound without retaining caller data.
func snapshotFnBound(bound FnBound) (json.RawMessage, error) {
	switch bound.(type) {
	case NamedFnBound, *NamedFnBound, InlineFnBound, *InlineFnBound:
	default:
		return nil, errors.New("expected a named or inline bound")
	}
	wire, err := json.Marshal(bound)
	if err != nil {
		return nil, err
	}
	var value any
	if err := json.Unmarshal(wire, &value); err != nil {
		return nil, err
	}
	switch v := value.(type) {
	case string:
		if !fxNamePattern.MatchString(v) {
			return nil, errors.New("tier name must match [a-z0-9][a-z0-9_.-]*")
		}
	case map[string]any:
		if err := validateFxLimit(v); err != nil {
			return nil, err
		}
	default:
		return nil, errors.New("expected a named or inline bound")
	}
	return wire, nil
}

const functionRefMarker = "x-iii-function-ref"

func hasFunctionRefSchema(raw json.RawMessage) bool {
	if len(raw) == 0 {
		return false
	}
	var schema any
	// Registration validates JSON separately. The engine checks marked schema
	// shapes; this walk only decides whether the registration needs negotiation.
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	return decoder.Decode(&schema) == nil && schemaHasFunctionRef(schema)
}

func schemaHasFunctionRef(value any) bool {
	switch schema := value.(type) {
	case []any:
		for _, child := range schema {
			if schemaHasFunctionRef(child) {
				return true
			}
		}
	case map[string]any:
		if _, marked := schema[functionRefMarker]; marked {
			return true
		}
		for key, child := range schema {
			switch key {
			case "properties", "patternProperties", "$defs", "definitions", "dependentSchemas", "dependencies":
				if fields, ok := child.(map[string]any); ok {
					for _, field := range fields {
						if schemaHasFunctionRef(field) {
							return true
						}
					}
				}
			case "additionalProperties", "unevaluatedProperties", "propertyNames", "items", "additionalItems", "prefixItems", "contains", "unevaluatedItems", "allOf", "anyOf", "oneOf", "not", "if", "then", "else", "contentSchema":
				if schemaHasFunctionRef(child) {
					return true
				}
			}
		}
	}
	return false
}
