package iii

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

// The cases that every SDK runs: sdk/fixtures/fx/interface-cases.json.
var interfaceCases = filepath.Join("..", "..", "..", "fixtures", "fx", "interface-cases.json")

type interfaceCase struct {
	Name       string                     `json:"name"`
	Files      map[string]json.RawMessage `json:"files"`
	Program    string                     `json:"program"`
	Env        *string                    `json:"env"`
	AfterStart map[string]json.RawMessage `json:"after_start"`
	Register   []string                   `json:"register"`
	Expect     struct {
		StartWarning bool                       `json:"start_warning"`
		Reason       string                     `json:"reason"`
		Effects      map[string]json.RawMessage `json:"effects"`
		Warned       []string                   `json:"warned"`
	} `json:"expect"`
}

func writeCaseFiles(t *testing.T, root string, files map[string]json.RawMessage) {
	t.Helper()
	for path, content := range files {
		file := filepath.Join(root, path)
		if string(content) == "null" {
			if err := os.Remove(file); err != nil {
				t.Fatal(err)
			}
			continue
		}
		data := []byte(content)
		var text string
		if json.Unmarshal(content, &text) == nil {
			data = []byte(text)
		}
		if err := os.MkdirAll(filepath.Dir(file), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(file, data, 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

// sameJSON says if a and b are one JSON value.
func sameJSON(t *testing.T, a, b []byte) bool {
	t.Helper()
	var x, y any
	if err := json.Unmarshal(a, &x); err != nil {
		t.Fatalf("%s: %v", a, err)
	}
	if err := json.Unmarshal(b, &y); err != nil {
		t.Fatalf("%s: %v", b, err)
	}
	return reflect.DeepEqual(x, y)
}

func TestInterfaceSharedCases(t *testing.T) {
	text, err := os.ReadFile(interfaceCases)
	if err != nil {
		t.Fatal(err)
	}
	var doc struct {
		Cases []interfaceCase `json:"cases"`
	}
	if err := json.Unmarshal(text, &doc); err != nil {
		t.Fatal(err)
	}
	if len(doc.Cases) < 8 {
		t.Fatalf("found %d cases", len(doc.Cases))
	}
	for _, c := range doc.Cases {
		t.Run(c.Name, func(t *testing.T) {
			root, err := filepath.EvalSymlinks(t.TempDir())
			if err != nil {
				t.Fatal(err)
			}
			writeCaseFiles(t, root, c.Files)
			program := filepath.Join(root, c.Program)
			if err := os.MkdirAll(program, 0o755); err != nil {
				t.Fatal(err)
			}
			env, set := "", c.Env != nil
			if set && *c.Env != "" {
				env = filepath.Join(root, *c.Env)
			}

			iface, warning := loadInterface(locate(env, set, program))
			if (warning != "") != c.Expect.StartWarning {
				t.Fatalf("start warning %q, want %v", warning, c.Expect.StartWarning)
			}
			if !strings.Contains(warning, c.Expect.Reason) {
				t.Fatalf("start warning %q, want the reason %q", warning, c.Expect.Reason)
			}
			writeCaseFiles(t, root, c.AfterStart)
			started := warning

			warned := []string{}
			last := map[string]json.RawMessage{}
			for _, id := range c.Register {
				effects, warning := iface.effects(id)
				if request, response := iface.schemas(id); started != "" && (request != nil || response != nil) {
					t.Errorf("%s: schemas of an invalid file: %s %s", id, request, response)
				}
				if effects == nil {
					effects = json.RawMessage("null")
				}
				last[id] = effects
				if warning != "" {
					warned = append(warned, id)
				}
			}
			if len(last) != len(c.Expect.Effects) {
				t.Fatalf("effects for %d ids, want %d", len(last), len(c.Expect.Effects))
			}
			for id, want := range c.Expect.Effects {
				if !sameJSON(t, last[id], want) {
					t.Errorf("%s: effects %s, want %s", id, last[id], want)
				}
			}
			if !reflect.DeepEqual(warned, append([]string{}, c.Expect.Warned...)) {
				t.Errorf("warned %v, want %v", warned, c.Expect.Warned)
			}
		})
	}
}

// Each registration takes its function's entry of interface.json, and keeps it
// in the message that a reconnect sends.
func TestRegistrationTakesItsEntryOfInterfaceJSON(t *testing.T) {
	file := filepath.Join(t.TempDir(), "interface.json")
	entry := `{"functions": [{"id": "notes::save", "grade": "confirmed", "laws": ["idempotent"],
		"effects": [{"kind": "write", "name": "notes:Notes"}]}]}`
	if err := os.WriteFile(file, []byte(entry), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv(interfaceEnv, file)
	c := New("ws://127.0.0.1:0")
	defer c.Close()
	handler := func(_ context.Context, data json.RawMessage) (any, error) { return data, nil }
	if _, err := c.RegisterFunction("notes::save", handler); err != nil {
		t.Fatal(err)
	}
	if _, err := c.RegisterFunction("notes::other", handler); err != nil {
		t.Fatal(err)
	}

	c.mu.Lock()
	saved, err := MarshalMessage(c.functions["notes::save"].message)
	other, err2 := MarshalMessage(c.functions["notes::other"].message)
	c.mu.Unlock()
	if err != nil || err2 != nil {
		t.Fatal(err, err2)
	}
	var frame struct {
		Effects json.RawMessage `json:"effects"`
	}
	if err := json.Unmarshal(saved, &frame); err != nil {
		t.Fatal(err)
	}
	want := `{"list": [{"kind": "write", "name": "notes:Notes"}], "grade": "confirmed", "laws": ["idempotent"]}`
	if !sameJSON(t, frame.Effects, []byte(want)) {
		t.Errorf("effects %s, want %s", frame.Effects, want)
	}
	frame.Effects = nil
	if err := json.Unmarshal(other, &frame); err != nil {
		t.Fatal(err)
	}
	if frame.Effects != nil {
		t.Errorf("a function that is not in the file sends effects %s", frame.Effects)
	}
}
