package iii

import (
	"bytes"
	"encoding/json"
)

const featureFXFunctionPolicy = "fx.function-policy.v1"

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
