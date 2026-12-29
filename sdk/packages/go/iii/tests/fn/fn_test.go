//go:build integration

// Package fn_test checks iii.Fn against a live engine (III_URL, else the SDK test
// engine on :49199). It is a test binary of its own: its definition at package level
// registers on every client of the process, so it stays out of the other suites.
package fn_test

import (
	"context"
	"encoding/json"
	"os"
	"testing"
	"time"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

type quoteRequest struct {
	SKU string `json:"sku" jsonschema:"required"`
}

type quoteResult struct {
	Unit int `json:"unit"`
}

func quote(_ context.Context, req quoteRequest) (quoteResult, error) {
	return quoteResult{Unit: len(req.SKU)}, nil
}

// Defined in package init, before the test makes its client.
var quoteFn = iii.Fn(quote, iii.RegisterFunctionOptions{
	FunctionID:  "test::fn::go::quote",
	Description: "Quote a unit price",
})

func engineURL() string {
	if v := os.Getenv("III_URL"); v != "" {
		return v
	}
	return "ws://localhost:49199"
}

func TestFnAtPackageLevelRegistersWithTheEngine(t *testing.T) {
	c := iii.New(engineURL())
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	if err := c.Connect(ctx); err != nil {
		t.Fatalf("Connect: %v", err)
	}
	t.Cleanup(func() { _ = c.Close() })
	if err := c.WaitUntilRegistered(ctx); err != nil {
		t.Fatalf("WaitUntilRegistered: %v", err)
	}

	// The engine has the function, with the schemas of the types.
	var info struct {
		Description    string          `json:"description"`
		RequestSchema  json.RawMessage `json:"request_schema"`
		ResponseSchema json.RawMessage `json:"response_schema"`
	}
	for {
		res, err := c.Call(ctx, iii.CallRequest{
			FunctionID: iii.FnInfoFunctions,
			Payload:    json.RawMessage(`{"function_id":"` + quoteFn.ID + `"}`),
		})
		if err == nil {
			if err := json.Unmarshal(res, &info); err != nil {
				t.Fatalf("decode %s: %v", res, err)
			}
			break
		}
		if ctx.Err() != nil {
			t.Fatalf("engine::functions::info: %v", err)
		}
		time.Sleep(100 * time.Millisecond)
	}
	request, err := iii.InferSchema[quoteRequest]()
	if err != nil {
		t.Fatal(err)
	}
	if info.Description != "Quote a unit price" || !sameJSON(t, info.RequestSchema, request) || len(info.ResponseSchema) == 0 {
		t.Fatalf("info: description %q, request %s, response %s", info.Description, info.RequestSchema, info.ResponseSchema)
	}

	// A call reaches the typed handler.
	res, err := c.Call(ctx, iii.CallRequest{FunctionID: quoteFn.ID, Payload: json.RawMessage(`{"sku":"ABCD"}`)})
	if err != nil {
		t.Fatalf("call: %v", err)
	}
	if !sameJSON(t, res, []byte(`{"unit":4}`)) {
		t.Fatalf("result %s", res)
	}
}

func sameJSON(t *testing.T, a, b []byte) bool {
	t.Helper()
	var x, y any
	if json.Unmarshal(a, &x) != nil || json.Unmarshal(b, &y) != nil {
		return false
	}
	ja, _ := json.Marshal(x)
	jb, _ := json.Marshal(y)
	return string(ja) == string(jb)
}
