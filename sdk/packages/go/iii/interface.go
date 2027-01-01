package iii

// iii fx: the interface.json of the worker.
//
// The check writes the file: for each function, its effects, its grade and
// the laws that its author states. The SDK reads it once, when the client is
// made, and sends each function's entry with its registration. The worker
// writes no code for this. The request and response schemas of an entry are
// the schemas of a registration that gives none of its own.
//
// The file is the one that III_INTERFACE names (empty: no file). Without the
// variable, the SDK goes up from the folder of the program and stops at the
// first folder with interface.json or iii.worker.yaml. A program of `go run`
// is in a temporary folder, so it finds no file: compose sets III_INTERFACE.

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"sync"
)

const (
	// interfaceEnv is the path of the file. Compose sets it for each worker
	// that it starts.
	interfaceEnv  = "III_INTERFACE"
	interfaceFile = "interface.json"
	workerFile    = "iii.worker.yaml"
)

// located is where the file of the worker is. An empty path is no file: the
// functions register without effects, with no warning. named says that
// III_INTERFACE names the file, so it must exist.
type located struct {
	path  string
	named bool
}

func isFile(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.Mode().IsRegular()
}

// locate finds the file. env is the value of III_INTERFACE; set says if the
// variable exists.
func locate(env string, set bool, programDir string) located {
	if set {
		return located{path: env, named: env != ""}
	}
	for dir := programDir; dir != ""; {
		if file := filepath.Join(dir, interfaceFile); isFile(file) {
			return located{path: file}
		}
		// The folder of a worker: the file of another project is never taken.
		if isFile(filepath.Join(dir, workerFile)) {
			return located{}
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			break
		}
		dir = parent
	}
	return located{}
}

// programDir is the folder of the running program, with links resolved.
func programDir() string {
	program, err := os.Executable()
	if err != nil {
		return ""
	}
	if resolved, err := filepath.EvalSymlinks(program); err == nil {
		program = resolved
	}
	return filepath.Dir(program)
}

// fxInterface is the entries of the file, by function id, read once.
type fxInterface struct {
	// nil: no file, or an invalid one.
	functions map[string]fxEntry
	mu        sync.Mutex
	// The ids that already warned that they are not in the file.
	warned map[string]bool
}

// interfaceFromEnv reads the file of this process. The text is a warning to log.
func interfaceFromEnv() (*fxInterface, string) {
	env, set := os.LookupEnv(interfaceEnv)
	return loadInterface(locate(env, set, programDir()))
}

// loadInterface reads the file. An invalid file gives a warning, and no entries.
func loadInterface(at located) (*fxInterface, string) {
	iface := &fxInterface{warned: map[string]bool{}}
	if at.path == "" {
		return iface, ""
	}
	text, err := os.ReadFile(at.path)
	if errors.Is(err, fs.ErrNotExist) {
		err = errors.New(interfaceEnv + " names a file that does not exist")
	}
	if err == nil {
		iface.functions, err = parseInterface(text)
	}
	if err != nil {
		return iface, fmt.Sprintf("fx: %s is not a valid interface (%v); the functions register without effects", at.path, err)
	}
	return iface, ""
}

// fxEntry is what a registration takes from the entry of its function.
type fxEntry struct {
	// effects is the entry as the engine reads it: {list, grade, laws, earned_by, throws}.
	effects json.RawMessage
	// request and response are the schemas of the entry; nil when the key is
	// absent or null.
	request, response json.RawMessage
}

// parseInterface gives the entry of each function. The SDK checks only the
// file; the engine checks each entry.
func parseInterface(text []byte) (map[string]fxEntry, error) {
	// The entries go raw. The engine cannot read a number that a float64 does not hold.
	var numbers any
	if err := json.Unmarshal(text, &numbers); err != nil {
		return nil, err
	}
	var file struct {
		Functions *[]json.RawMessage `json:"functions"`
	}
	if err := json.Unmarshal(text, &file); err != nil {
		return nil, err
	}
	if file.Functions == nil {
		return nil, errors.New("the file has no `functions` list")
	}
	functions := make(map[string]fxEntry, len(*file.Functions))
	for index, raw := range *file.Functions {
		var entry struct {
			ID       any             `json:"id"`
			Effects  json.RawMessage `json:"effects"`
			Grade    json.RawMessage `json:"grade"`
			Laws     json.RawMessage `json:"laws"`
			EarnedBy json.RawMessage `json:"earned_by"`
			Throws   json.RawMessage `json:"throws"`
			Request  json.RawMessage `json:"request"`
			Response json.RawMessage `json:"response"`
		}
		// An entry that is not an object has no id.
		_ = json.Unmarshal(raw, &entry)
		id, ok := entry.ID.(string)
		if !ok || id == "" {
			return nil, fmt.Errorf("functions[%d] has no `id`", index)
		}
		// A bad git merge can leave two entries of one function.
		if _, ok := functions[id]; ok {
			return nil, fmt.Errorf("functions[%d] repeats the id `%s`", index, id)
		}
		fields := map[string]json.RawMessage{
			"list":  orNull(entry.Effects),
			"grade": orNull(entry.Grade),
			"laws":  orNull(entry.Laws),
		}
		// What a tool did to know the effects. The engine gives the grade for it.
		if by := notNull(entry.EarnedBy); by != nil {
			fields["earned_by"] = by
		}
		// The codes of the errors that the function ends with.
		if throws := notNull(entry.Throws); throws != nil {
			fields["throws"] = throws
		}
		effects, err := json.Marshal(fields)
		if err != nil {
			return nil, err
		}
		functions[id] = fxEntry{effects: effects, request: notNull(entry.Request), response: notNull(entry.Response)}
	}
	return functions, nil
}

// notNull is value, or nil for an absent or null value.
func notNull(value json.RawMessage) json.RawMessage {
	if len(value) == 0 || string(value) == "null" {
		return nil
	}
	return value
}

func orNull(value json.RawMessage) json.RawMessage {
	if len(value) == 0 {
		return json.RawMessage("null")
	}
	return value
}

// effects gives the effects of a registration of id. The text is a warning to
// log: the function is not in the file. It comes once by id.
func (i *fxInterface) effects(id string) (json.RawMessage, string) {
	if i == nil || i.functions == nil {
		return nil, ""
	}
	if entry, ok := i.functions[id]; ok {
		return bytes.Clone(entry.effects), ""
	}
	i.mu.Lock()
	defer i.mu.Unlock()
	if i.warned[id] {
		return nil, ""
	}
	i.warned[id] = true
	return nil, fmt.Sprintf("fx: %s is not in interface.json; it registers without effects (unknown)", id)
}

// schemas gives the request and response schemas of the entry of id: nil for
// each one that the file does not give.
func (i *fxInterface) schemas(id string) (request, response json.RawMessage) {
	if i == nil {
		return nil, nil
	}
	entry := i.functions[id]
	return bytes.Clone(entry.request), bytes.Clone(entry.response)
}
