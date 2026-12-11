package iii

import (
	"bytes"
	"encoding/json"
	"fmt"
	"slices"
	"strings"
)

// iii fx: the ceiling that iii compose gives the worker.
//
// Compose sets III_FX for each worker that it starts: a JSON object such as
// {"ceiling":"self-declared"}. The client reads it once, in New, and sends it as fx in
// engine::workers::register. The engine then counts no grade of the worker's functions
// above the ceiling. Not set or empty: no fx. Any other value stops the worker at the
// start. The cases that every SDK runs: sdk/fixtures/fx/iii-fx-cases.json.

// fxEnv is the variable. Compose sets it for each worker that it starts.
const fxEnv = "III_FX"

// fxGrades are the grades, from the lowest to the highest.
var fxGrades = []string{"unknown", "self-declared", "declared", "confirmed"}

// workerFx is the fx of engine::workers::register.
type workerFx struct {
	Ceiling string `json:"ceiling"`
}

// parseFxEnv is the fx of engine::workers::register from the value of III_FX, or nil
// when it is empty (not set). The error says why any other value is refused.
func parseFxEnv(env string) (*workerFx, error) {
	if env == "" {
		return nil, nil
	}
	var value any
	if err := json.Unmarshal([]byte(env), &value); err != nil {
		return nil, fmt.Errorf("%s is not valid JSON: %w", fxEnv, err)
	}
	object, ok := value.(map[string]any)
	if !ok {
		return nil, fmt.Errorf(`%s must be a JSON object such as {"ceiling":"confirmed"}, not %s`, fxEnv, fxJSON(value))
	}
	var unknown []string
	for key := range object {
		if key != "ceiling" {
			unknown = append(unknown, key)
		}
	}
	if len(unknown) > 0 {
		slices.Sort(unknown)
		return nil, fmt.Errorf(`%s has an unknown key %s: the only key is "ceiling"`, fxEnv, fxJSON(unknown[0]))
	}
	ceiling, ok := object["ceiling"]
	if !ok {
		return nil, fmt.Errorf(`%s has no "ceiling": give one of %s`, fxEnv, strings.Join(fxGrades, ", "))
	}
	if grade, ok := ceiling.(string); ok && slices.Contains(fxGrades, grade) {
		return &workerFx{Ceiling: grade}, nil
	}
	return nil, fmt.Errorf(`%s "ceiling" must be one of %s, not %s`, fxEnv, strings.Join(fxGrades, ", "), fxJSON(ceiling))
}

// fxJSON is value as compact JSON, with <, > and & as they are, as the other SDKs
// write it.
func fxJSON(value any) string {
	var out bytes.Buffer
	encoder := json.NewEncoder(&out)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		return fmt.Sprint(value)
	}
	return strings.TrimSuffix(out.String(), "\n")
}
