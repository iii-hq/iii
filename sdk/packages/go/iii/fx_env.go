package iii

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

// Compose sets III_FX for each worker that it starts. New reads it once.
const fxEnv = "III_FX"

// fxCeilings are earned grades. Enforced and proven are policy requirements only.
var fxCeilings = []string{"unknown", string(FxGradeSelfDeclared), string(FxGradeDeclared), string(FxGradeConfirmed)}

// workerFx is the fx object of engine::workers::register.
type workerFx struct {
	Ceiling        string          `json:"ceiling,omitempty"`
	AllowedEffects json.RawMessage `json:"allowed_effects,omitempty"` // validated and owned by the SDK
}

// parseFxEnv returns nil when III_FX is unset or exactly empty. Other invalid
// values are refused at startup. See sdk/fixtures/fx/iii-fx-cases.json.
func parseFxEnv(env string) (*workerFx, error) {
	if env == "" {
		return nil, nil
	}
	// Check JSON syntax without decoding strings: encoding/json replaces invalid
	// UTF-8 and unpaired surrogates with U+FFFD when it decodes text.
	decoder := json.NewDecoder(strings.NewReader(env))
	var raw json.RawMessage
	if err := decoder.Decode(&raw); err != nil {
		return nil, fmt.Errorf("%s is not valid JSON: %w", fxEnv, err)
	}
	if err := decoder.Decode(new(json.RawMessage)); err != io.EOF {
		return nil, fmt.Errorf("%s is not valid JSON: extra data after the first value", fxEnv)
	}
	if !utf8.Valid(raw) {
		return nil, fmt.Errorf("%s is not valid JSON: invalid UTF-8", fxEnv)
	}
	if hasLoneFxSurrogate(raw) {
		return nil, fmt.Errorf("%s is not valid JSON: unpaired UTF-16 surrogate", fxEnv)
	}

	decoder = json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	var value any
	if err := decoder.Decode(&value); err != nil {
		return nil, fmt.Errorf("%s is not valid JSON: %w", fxEnv, err)
	}
	object, ok := value.(map[string]any)
	if !ok {
		return nil, fmt.Errorf(`%s must be a JSON object such as {"ceiling":"confirmed"}, not %s`, fxEnv, fxJSON(value))
	}
	if key, ok := fxUnexpectedKey(object, "ceiling", "allowed_effects"); ok {
		return nil, fmt.Errorf(`%s has an unknown key %s: only "ceiling" and "allowed_effects" are allowed`, fxEnv, fxJSON(key))
	}
	ceiling, hasCeiling := object["ceiling"]
	allowedEffects, hasEffectSets := object["allowed_effects"]
	if !hasCeiling && !hasEffectSets {
		return nil, fmt.Errorf(`%s must contain "ceiling" or "allowed_effects"`, fxEnv)
	}
	fx := &workerFx{}
	if hasCeiling {
		grade, ok := ceiling.(string)
		if !ok || !slices.Contains(fxCeilings, grade) {
			return nil, fmt.Errorf(`%s "ceiling" must be one of %s, not %s`, fxEnv, strings.Join(fxCeilings, ", "), fxJSON(ceiling))
		}
		fx.Ceiling = grade
	}
	if hasEffectSets {
		if err := validateFxEffectSets(allowedEffects); err != nil {
			return nil, fmt.Errorf(`%s "allowed_effects": %w`, fxEnv, err)
		}
		var err error
		fx.AllowedEffects, err = json.Marshal(allowedEffects)
		if err != nil {
			return nil, fmt.Errorf(`%s "allowed_effects": %w`, fxEnv, err)
		}
	}
	return fx, nil
}

// hasLoneFxSurrogate scans syntax-checked JSON, so every backslash starts a
// string escape and every Unicode escape has four hex digits.
func hasLoneFxSurrogate(raw []byte) bool {
	for i := 0; i < len(raw); i++ {
		if raw[i] != '\\' {
			continue
		}
		i++ // Consume the escape, including a literal backslash before a u.
		if raw[i] != 'u' {
			continue
		}
		unit, _ := strconv.ParseUint(string(raw[i+1:i+5]), 16, 16)
		i += 4
		if unit < 0xd800 || unit > 0xdfff {
			continue
		}
		if unit >= 0xdc00 || len(raw)-i < 7 || raw[i+1] != '\\' || raw[i+2] != 'u' {
			return true
		}
		low, _ := strconv.ParseUint(string(raw[i+3:i+7]), 16, 16)
		if low < 0xdc00 || low > 0xdfff {
			return true
		}
		i += 6 // Consume the matching low surrogate.
	}
	return false
}

func fxUnexpectedKey(object map[string]any, allowed ...string) (key string, found bool) {
	for candidate := range object {
		if !slices.Contains(allowed, candidate) && (!found || candidate < key) {
			key, found = candidate, true
		}
	}
	return key, found
}

// Match the policy input rules in crates/iii-fx-policy/src/{names,grade,limit}.rs.
var (
	fxNamePattern       = regexp.MustCompile(`^[a-z0-9][a-z0-9_.-]*$`)
	fxConnectKeyPattern = regexp.MustCompile(`^[A-Za-z0-9_.-]+$`)
	fxFunctionIDPattern = regexp.MustCompile(`^[A-Za-z0-9_-]+(::[A-Za-z0-9_-]+)+$`)
)

func validFxSelector(value string) bool {
	if left, right, ok := strings.Cut(value, ":"); ok {
		return left != "" && right != "" && !strings.Contains(right, ":")
	}
	return fxNamePattern.MatchString(value)
}

func validFxConnection(value string) bool {
	worker, key, ok := strings.Cut(value, ":")
	return ok && fxNamePattern.MatchString(worker) && fxConnectKeyPattern.MatchString(key)
}

func validateFxEffectSets(value any) error {
	allowedEffects, ok := value.([]any)
	if !ok || len(allowedEffects) == 0 {
		return fmt.Errorf("must be a nonempty array")
	}
	seen := make(map[string]bool, len(allowedEffects))
	for i, value := range allowedEffects {
		name, err := validateFxEffectSet(value)
		if err != nil {
			return fmt.Errorf("effect set %d: %w", i, err)
		}
		if seen[name] {
			return fmt.Errorf("duplicate effect set name %q", name)
		}
		seen[name] = true
	}
	return nil
}

func validateFxEffectSet(value any) (string, error) {
	effectSet, ok := value.(map[string]any)
	if !ok {
		return "", fmt.Errorf("must be an object")
	}
	if key, ok := fxUnexpectedKey(effectSet, "name", "grade", "effects", "unknown"); ok {
		return "", fmt.Errorf("unknown key %q", key)
	}
	name, ok := effectSet["name"].(string)
	if !ok || !fxNamePattern.MatchString(name) {
		return "", fmt.Errorf(`"name" must match [a-z0-9][a-z0-9_.-]*`)
	}
	switch effectSet["grade"] {
	case string(FxGradeSelfDeclared), string(FxGradeDeclared), string(FxGradeConfirmed), string(FxGradeEnforced), string(FxGradeProven):
	default:
		return "", fmt.Errorf(`"grade" must be self-declared, declared, confirmed, enforced, or proven`)
	}
	if err := validateFxEffects(effectSet["effects"]); err != nil {
		return "", fmt.Errorf(`"effects": %w`, err)
	}
	if unknown, ok := effectSet["unknown"]; ok {
		if err := validateFxGrant(unknown, fxFunctionIDPattern.MatchString); err != nil {
			return "", fmt.Errorf(`"unknown": %w`, err)
		}
	}
	return name, nil
}

func validateFxEffects(value any) error {
	effects, ok := value.(map[string]any)
	if !ok {
		return fmt.Errorf("must be an object")
	}
	if key, ok := fxUnexpectedKey(effects, "read", "write", "delete", "connects", "io"); ok {
		return fmt.Errorf("unknown key %q", key)
	}
	if io, ok := effects["io"]; ok && io != true {
		return fmt.Errorf(`"io" must be true or omitted`)
	}
	for _, key := range []string{"read", "write", "delete", "connects"} {
		if grant, ok := effects[key]; ok {
			valid := validFxSelector
			if key == "connects" {
				valid = validFxConnection
			}
			if err := validateFxGrant(grant, valid); err != nil {
				return fmt.Errorf("%q: %w", key, err)
			}
		}
	}
	return nil
}

func validateFxGrant(value any, valid func(string) bool) error {
	if value == "all" {
		return nil
	}
	names, ok := value.([]any)
	if !ok {
		return fmt.Errorf(`must be "all" or an array of strings`)
	}
	seen := make(map[string]bool, len(names))
	for _, value := range names {
		name, ok := value.(string)
		if !ok || !valid(name) {
			return fmt.Errorf("invalid entry %s", fxJSON(value))
		}
		if seen[name] {
			return fmt.Errorf("duplicate entry %q", name)
		}
		seen[name] = true
	}
	return nil
}

// fxJSON is compact JSON, without HTML escaping, for diagnostic messages.
func fxJSON(value any) string {
	var out bytes.Buffer
	encoder := json.NewEncoder(&out)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		return fmt.Sprint(value)
	}
	return strings.TrimSuffix(out.String(), "\n")
}
