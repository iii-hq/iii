package iii

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

// The cases that every SDK runs: sdk/fixtures/fx/iii-fx-cases.json.
var fxEnvCases = filepath.Join("..", "..", "..", "fixtures", "fx", "iii-fx-cases.json")

type fxEnvCase struct {
	Name   string  `json:"name"`
	Env    *string `json:"env"`
	Expect struct {
		FX    json.RawMessage `json:"fx"`
		Error *string         `json:"error"`
	} `json:"expect"`
}

func TestFxEnvSharedCases(t *testing.T) {
	data, err := os.ReadFile(fxEnvCases)
	if err != nil {
		t.Fatal(err)
	}
	var file struct {
		Cases []fxEnvCase `json:"cases"`
	}
	if err := json.Unmarshal(data, &file); err != nil {
		t.Fatal(err)
	}
	if len(file.Cases) < 20 {
		t.Fatalf("%d cases", len(file.Cases))
	}
	for _, tc := range file.Cases {
		t.Run(tc.Name, func(t *testing.T) {
			env := ""
			if tc.Env != nil {
				env = *tc.Env
			}
			fx, err := parseFxEnv(env)
			if tc.Expect.Error != nil {
				if err == nil || !strings.Contains(err.Error(), *tc.Expect.Error) {
					t.Fatalf("error = %v, want one with %q", err, *tc.Expect.Error)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			var want, got any
			if err := json.Unmarshal(tc.Expect.FX, &want); err != nil {
				t.Fatal(err)
			}
			sent, err := json.Marshal(fx)
			if err != nil {
				t.Fatal(err)
			}
			if err := json.Unmarshal(sent, &got); err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(got, want) {
				t.Errorf("fx = %s, want %s", sent, tc.Expect.FX)
			}
		})
	}
}

func fxEnvWithReadSelector(rawJSON string) string {
	return `{"allowed_effects":[{"name":"a","grade":"declared","effects":{"read":[` + rawJSON + `]}}]}`
}

func TestFxEnvUnicodeEscapes(t *testing.T) {
	const literalEscape = `"orders:\\uD800"`
	fx, err := parseFxEnv(fxEnvWithReadSelector(literalEscape))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(fx.AllowedEffects), literalEscape) {
		t.Fatalf("effect sets = %s, want literal selector %s", fx.AllowedEffects, literalEscape)
	}
	for _, selector := range []string{`"orders:\uDC00"`, `"orders:\uD800\uFFFD"`, `"orders:\uD800\\uDC00"`} {
		if _, err := parseFxEnv(fxEnvWithReadSelector(selector)); err == nil || !strings.Contains(err.Error(), "unpaired UTF-16 surrogate") {
			t.Errorf("selector %s: error = %v, want an unpaired surrogate error", selector, err)
		}
	}
	var syntaxErr *json.SyntaxError
	if _, err := parseFxEnv(fxEnvWithReadSelector(`"orders:\uD80x"`)); !errors.As(err, &syntaxErr) {
		t.Errorf("error = %v, want a JSON syntax error", err)
	}
}

// fx goes beside isolation, read once at the start: the reconnect sends the same fx
// after the variable changed.
func TestWorkerMetadataFxFromEnv(t *testing.T) {
	t.Setenv(fxEnv, `{"ceiling":"self-declared"}`)
	m := newMockEngine(t)
	c := New(m.url, WithReconnectConfig(ReconnectConfig{
		InitialDelay:      10 * time.Millisecond,
		MaxDelay:          50 * time.Millisecond,
		BackoffMultiplier: 2,
		MaxRetries:        -1,
	}))
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	if err := c.Connect(ctx); err != nil {
		t.Fatalf("Connect: %v", err)
	}
	t.Cleanup(func() { _ = c.Close() })

	var data map[string]json.RawMessage
	if err := json.Unmarshal(workerRegisterFrame(t, m)["data"], &data); err != nil {
		t.Fatal(err)
	}
	if got := sortedJSON(t, data["fx"]); got != `{"ceiling":"self-declared"}` {
		t.Errorf("fx = %s", got)
	}

	t.Setenv(fxEnv, `{"ceiling":"confirmed"}`)
	m.clear()
	m.closeActiveConnection()
	data = nil // a reconnect frame without fx must not keep the first one
	if err := json.Unmarshal(workerRegisterFrame(t, m)["data"], &data); err != nil {
		t.Fatal(err)
	}
	if got := sortedJSON(t, data["fx"]); got != `{"ceiling":"self-declared"}` {
		t.Errorf("fx after a reconnect = %s", got)
	}
}

// No III_FX, no fx key.
func TestWorkerMetadataNoFxWithoutEnv(t *testing.T) {
	t.Setenv(fxEnv, "")
	m := newMockEngine(t)
	connectClient(t, m)
	var data map[string]json.RawMessage
	if err := json.Unmarshal(workerRegisterFrame(t, m)["data"], &data); err != nil {
		t.Fatal(err)
	}
	if fx, ok := data["fx"]; ok {
		t.Errorf("fx = %s, want no key", fx)
	}
}

// A bad III_FX stops the worker at the start: the client fails at once, Connect reports
// the reason, and RegisterWorker dials nothing.
func TestBadFxEnvStopsTheWorker(t *testing.T) {
	t.Setenv(fxEnv, `{"ceiling":"Confirmed"}`)
	m := newMockEngine(t)

	c := New(m.url)
	t.Cleanup(func() { _ = c.Close() })
	if err := c.FatalError(); err == nil || !strings.Contains(err.Error(), `III_FX "ceiling" must be one of`) {
		t.Fatalf("FatalError = %v", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	if err := c.Connect(ctx); err == nil || !strings.Contains(err.Error(), "III_FX") {
		t.Fatalf("Connect = %v", err)
	}

	r := RegisterWorker(m.url)
	t.Cleanup(func() { _ = r.Close() })
	if r.FatalError() == nil {
		t.Fatal("RegisterWorker: no fatal error")
	}
	time.Sleep(200 * time.Millisecond)
	if n := m.connectionCount(); n != 0 {
		t.Fatalf("%d connections, want none", n)
	}
	if got := r.ConnectionState(); got != StateFailed {
		t.Fatalf("state = %v, want failed", got)
	}
	// Nothing of the lifecycle starts either: no telemetry socket, no reporter.
	if r.started.Load() {
		t.Fatal("RegisterWorker started the lifecycle of a failed client")
	}
}
