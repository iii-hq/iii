package iii

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

// TestTraceparentVectors runs the vectors the Node, Python, Rust and Go SDKs
// run: what a worker without telemetry forwards for an incoming traceparent.
func TestTraceparentVectors(t *testing.T) {
	path := filepath.Join("..", "..", "..", "fixtures", "trace-context", "traceparent.json")
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var vectors struct {
		Cases []struct {
			Note        string  `json:"note"`
			Traceparent string  `json:"traceparent"`
			Forward     *string `json:"forward"`
		} `json:"cases"`
	}
	if err := json.Unmarshal(raw, &vectors); err != nil {
		t.Fatal(err)
	}
	if len(vectors.Cases) < 10 {
		t.Fatalf("found %d cases in %s, expected the full set", len(vectors.Cases), path)
	}
	for _, c := range vectors.Cases {
		t.Run(c.Note, func(t *testing.T) {
			ctx := injectTraceContext(context.Background(), traceContext{traceparent: &c.Traceparent})
			got, want := "", ""
			if tc := extractTraceContext(ctx); tc.traceparent != nil {
				got = *tc.traceparent
			}
			if c.Forward != nil {
				want = *c.Forward
			}
			if got != want {
				t.Errorf("forwarded %q, want %q", got, want)
			}
		})
	}
}
