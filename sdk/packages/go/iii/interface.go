package iii

import (
	"encoding/json"
	"errors"
	"log"
	"os"
	"path/filepath"
	"sync"
)

// The interface.json of the worker (Earned Effects, prototype).
//
// The boundary test writes the file. It has what each function of the worker does, the
// grade of the function, and the laws that its author states. The SDK reads the file one
// time, and sends that list with the registration of each function. The worker writes no
// code for this.

// interfaceEnv is the path of the file. Without this variable, the file is interface.json
// in the folder of the program.
const interfaceEnv = "III_INTERFACE"

// interfaceFunctions gives the list of each function of the file, as the engine reads it:
// {"list", "grade", "laws"} by function id. It reads the file at the first call.
var interfaceFunctions = sync.OnceValue(loadInterface)

func interfacePath() string {
	if path, named := os.LookupEnv(interfaceEnv); named {
		return path
	}
	program, err := os.Executable()
	if err != nil {
		return ""
	}
	return filepath.Join(filepath.Dir(program), "interface.json")
}

// readInterface gives the list of each function in the text of an interface.json.
//
// The list has the effects of the code of the function. The file also has a copy of what
// each called function does (`by`): the engine has that from the called function, so the
// copy stays out. A function with no `effects` is not known, and it gets no list.
func readInterface(data []byte) (map[string]json.RawMessage, error) {
	var file struct {
		Functions []json.RawMessage `json:"functions"`
	}
	if err := json.Unmarshal(data, &file); err != nil {
		return nil, err
	}
	if file.Functions == nil {
		return nil, errors.New("the file has no `functions` list")
	}
	out := make(map[string]json.RawMessage, len(file.Functions))
	for _, raw := range file.Functions {
		var function struct {
			ID      string            `json:"id"`
			Grade   json.RawMessage   `json:"grade"`
			Laws    json.RawMessage   `json:"laws"`
			Effects []json.RawMessage `json:"effects"`
		}
		if json.Unmarshal(raw, &function) != nil || function.ID == "" || function.Effects == nil {
			continue
		}
		list := []json.RawMessage{}
		for _, effect := range function.Effects {
			var copied struct {
				By json.RawMessage `json:"by"`
			}
			if json.Unmarshal(effect, &copied) == nil && copied.By != nil {
				continue
			}
			list = append(list, effect)
		}
		listed, err := json.Marshal(struct {
			List  []json.RawMessage `json:"list"`
			Grade json.RawMessage   `json:"grade"`
			Laws  json.RawMessage   `json:"laws"`
		}{list, function.Grade, function.Laws})
		if err != nil {
			return nil, err
		}
		out[function.ID] = listed
	}
	return out, nil
}

func loadInterface() map[string]json.RawMessage {
	path := interfacePath()
	if path == "" {
		return nil
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return nil // no file: the worker registers its functions with no list, as before
	}
	functions, err := readInterface(data)
	if err != nil {
		log.Printf("iii: effects: %s is not a valid interface; the functions register with no list: %v", path, err)
		return nil
	}
	return functions
}
