package iii

import (
	"bytes"
	"log"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

const testInterface = `{
  "worker": "notes",
  "functions": [
    {
      "id": "notes::delete",
      "grade": "confirmed",
      "laws": [],
      "effects": [
        { "kind": "delete", "name": "notes:Notes", "place": { "memory": "notes" }, "grade": "ran" },
        { "kind": "call", "function": "audit::record", "grade": "seen" },
        { "kind": "write", "name": "audit:AuditLog", "by": "audit::record" }
      ]
    },
    { "id": "notes::save", "grade": "confirmed", "laws": ["idempotent"], "effects": [] },
    { "id": "state::get", "grade": "unknown", "laws": null, "effects": null }
  ]
}`

const savedNotes = `{"grade":"confirmed","laws":["idempotent"],"list":[]}`

// withInterface makes the SDK read the file at path at the next registration, and puts
// back the file of the test process at the end. An empty path is no file.
func withInterface(t *testing.T, path string) {
	t.Helper()
	t.Setenv(interfaceEnv, path)
	interfaceFunctions = sync.OnceValue(loadInterface)
	t.Cleanup(func() { interfaceFunctions = sync.OnceValue(loadInterface) })
}

func interfaceFile(t *testing.T, text string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "interface.json")
	if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

func TestInterfaceGivesEachFunctionItsEffectsGradeAndLaws(t *testing.T) {
	functions, err := readInterface([]byte(testInterface))
	if err != nil {
		t.Fatal(err)
	}
	// The copy of what audit::record does stays out.
	const deleted = `{"grade":"confirmed","laws":[],"list":[` +
		`{"grade":"ran","kind":"delete","name":"notes:Notes","place":{"memory":"notes"}},` +
		`{"function":"audit::record","grade":"seen","kind":"call"}]}`
	if got := sortedJSON(t, functions["notes::delete"]); got != deleted {
		t.Errorf("notes::delete\n got %s\nwant %s", got, deleted)
	}
	if got := sortedJSON(t, functions["notes::save"]); got != savedNotes {
		t.Errorf("notes::save\n got %s\nwant %s", got, savedNotes)
	}
	if listed, ok := functions["state::get"]; ok {
		t.Errorf("state::get has no effects in the file, and it got %s", listed)
	}
}

func TestInterfaceGoesWithEachRegistration(t *testing.T) {
	withInterface(t, interfaceFile(t, testInterface))
	m := newMockEngine(t)
	c := connectClient(t, m)
	for _, id := range []string{"notes::save", "notes::other"} {
		if _, err := c.RegisterFunction(id, noopHandler); err != nil {
			t.Fatal(err)
		}
	}
	if got := sortedJSON(t, waitFrame(t, m, MsgRegisterFunction, "notes::save")["effects"]); got != savedNotes {
		t.Errorf("notes::save\n got %s\nwant %s", got, savedNotes)
	}
	const other = `{"id":"notes::other","type":"registerfunction"}`
	if got := frameJSON(t, waitFrame(t, m, MsgRegisterFunction, "notes::other")); got != other {
		t.Errorf("notes::other\n got %s\nwant %s", got, other)
	}
}

func TestInterfaceWithNoFileGivesNoList(t *testing.T) {
	for name, path := range map[string]string{
		"a file that is not there": filepath.Join(t.TempDir(), "missing.json"),
		"an empty variable":        "",
	} {
		withInterface(t, path)
		if functions := interfaceFunctions(); len(functions) != 0 {
			t.Errorf("%s: got %d functions, want none", name, len(functions))
		}
	}
}

func TestInterfaceThatIsNotValidGivesNoListAndAWarning(t *testing.T) {
	for _, text := range []string{"not json", `{"worker": "notes"}`, "[]"} {
		var logged bytes.Buffer
		log.SetOutput(&logged)
		withInterface(t, interfaceFile(t, text))
		functions := interfaceFunctions()
		log.SetOutput(os.Stderr)
		if len(functions) != 0 {
			t.Errorf("%s: got %d functions, want none", text, len(functions))
		}
		if !strings.Contains(logged.String(), "is not a valid interface") {
			t.Errorf("%s: no warning in %q", text, logged.String())
		}
	}
}

func TestInterfaceIsInTheFolderOfTheProgram(t *testing.T) {
	t.Setenv(interfaceEnv, "x") // puts the variable back at the end of the test
	if err := os.Unsetenv(interfaceEnv); err != nil {
		t.Fatal(err)
	}
	program, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	if got, want := interfacePath(), filepath.Join(filepath.Dir(program), "interface.json"); got != want {
		t.Errorf("path = %s, want %s", got, want)
	}
}
