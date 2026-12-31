package iii

import (
	"encoding/json"
	"errors"
	"fmt"
	"unicode/utf8"
)

// FxOptions configures the worker's dispatch tiers. At least one tier is required.
// The worker's earned-grade ceiling can only be set through III_FX.
type FxOptions struct {
	Tiers []FxTier `json:"tiers"`
}

// FxGrade is the minimum grade a tier requires, not a grade the worker claims.
type FxGrade string

const (
	FxGradeSelfDeclared FxGrade = "self-declared"
	FxGradeDeclared     FxGrade = "declared"
	FxGradeConfirmed    FxGrade = "confirmed"
	// Enforced and proven are policy requirements no SDK call can earn.
	FxGradeEnforced FxGrade = "enforced"
	FxGradeProven   FxGrade = "proven"
)

// FxTier is a named dispatch tier with an effect limit and an optional grant
// for functions whose effects are unknown.
type FxTier struct {
	Name    string    `json:"name"`
	Grade   FxGrade   `json:"grade"`
	Effects FxEffects `json:"effects"`
	Unknown *FxGrant  `json:"unknown,omitempty"`
}

// FxEffects lists the effects a tier grants. Nil fields are omitted. If IO is
// set, it must point to true.
type FxEffects struct {
	Read     *FxGrant `json:"read,omitempty"`
	Write    *FxGrant `json:"write,omitempty"`
	Delete   *FxGrant `json:"delete,omitempty"`
	Connects *FxGrant `json:"connects,omitempty"`
	IO       *bool    `json:"io,omitempty"`
}

// FxGrant grants all entries or a list of names. Set All or Names, not both.
// A zero-valued grant encodes an empty list (no grant); a nil *FxGrant omits it.
type FxGrant struct {
	All   bool
	Names []string
}

// MarshalJSON renders the grant as the string "all" or an array of names.
func (g FxGrant) MarshalJSON() ([]byte, error) {
	if g.All {
		if g.Names != nil {
			return nil, errors.New("FxGrant cannot set both All and Names")
		}
		return []byte(`"all"`), nil
	}
	if g.Names == nil {
		return []byte(`[]`), nil
	}
	// Check the original names before json.Marshal replaces invalid UTF-8.
	for _, name := range g.Names {
		if !utf8.ValidString(name) {
			return nil, fmt.Errorf("FxGrant name %q is not valid UTF-8", name)
		}
	}
	return json.Marshal(g.Names)
}

// WithFx sets the worker's dispatch tiers, taking a snapshot of options. Valid
// III_FX tiers take precedence and log a warning once per client. Invalid tiers
// from either source put the client in a terminal failed state before it dials;
// see [Client.Connect] and [Client.FatalError].
func WithFx(options FxOptions) Option {
	tiers, err := json.Marshal(options.Tiers)
	if err == nil {
		var value any
		if err = json.Unmarshal(tiers, &value); err == nil {
			err = validateFxTiers(value)
		}
	}
	if err != nil {
		return func(c *Client) { c.fxOptionErr = fmt.Errorf(`WithFx "tiers": %w`, err) }
	}
	return func(c *Client) { c.fx = &workerFx{Tiers: tiers} }
}
