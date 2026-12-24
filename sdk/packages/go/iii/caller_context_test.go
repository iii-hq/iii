package iii

import (
	"encoding/json"
	"testing"
)

// The engine's statement about the calling connection is an object on the caller
// alone: readable in the handler and by filters, never sent on by this SDK.
func TestCallerContext(t *testing.T) {
	c := decodeCaller(json.RawMessage(`{"worker_id":"w","context":{"session_id":"s-1"},`+
		`"parent":{"worker_id":"p","context":{"session_id":"forged"}}}`), 0)
	if c == nil || compactJSON(c.Context) != `{"session_id":"s-1"}` {
		t.Fatalf("context: %+v", c)
	}
	if c.Parent == nil || c.Parent.WorkerID != "p" || c.Parent.Context != nil {
		t.Errorf("a parent has no context: %+v", c.Parent)
	}
	doc := callerDoc(c)
	if context, _ := doc["context"].(map[string]any); context["session_id"] != "s-1" {
		t.Errorf("filters read %v", doc)
	}
	if _, ok := doc["parent"].(map[string]any)["context"]; ok {
		t.Errorf("filters read a parent's context: %v", doc)
	}

	clone := cloneCaller(c)
	clone.Context[2] = 'X'
	if compactJSON(c.Context) != `{"session_id":"s-1"}` {
		t.Error("a clone shares the context's bytes")
	}
	for name, sent := range map[string]*Caller{
		"outbound": callerFor(&invocation{functionID: "f", invocationID: "i", caller: c}),
		"reported": reportCaller(c),
		"stripped": stripCaller(c),
	} {
		raw, err := json.Marshal(sent)
		if err != nil {
			t.Fatal(err)
		}
		var fields struct {
			Context json.RawMessage `json:"context"`
			Parent  struct {
				Context json.RawMessage `json:"context"`
			} `json:"parent"`
		}
		if err := json.Unmarshal(raw, &fields); err != nil || fields.Context != nil || fields.Parent.Context != nil {
			t.Errorf("%s caller carries a context: %s %v", name, raw, err)
		}
	}
	if got := stripCaller(&Caller{Context: json.RawMessage(`{}`)}); got != nil {
		t.Errorf("nothing is left of a context alone: %+v", got)
	}

	for _, malformed := range []string{`"s-1"`, `["s-1"]`, `1`, `null`} {
		c := decodeCaller(json.RawMessage(`{"worker_id":"w","context":`+malformed+`}`), 0)
		if c == nil || c.WorkerID != "w" || c.Context != nil {
			t.Errorf("context %s: %+v", malformed, c)
		}
	}
}
