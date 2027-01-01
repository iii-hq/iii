package iii

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
	"time"
)

func testFxOptions() FxOptions {
	return FxOptions{AllowedEffects: []FxEffectSet{{
		Name:  "option-effect-set",
		Grade: FxGradeSelfDeclared,
		Effects: FxEffects{
			Read:     &FxGrant{Names: []string{"orders", "Mixed Worker:Kind/Value", "orders:�"}},
			Write:    &FxGrant{},
			Delete:   &FxGrant{All: true},
			Connects: &FxGrant{Names: []string{"orders:PRIMARY.DB-1"}},
			IO:       new(true),
		},
		Unknown: &FxGrant{Names: []string{"Legacy::module_1::get-2"}},
	}}}
}

func TestFxRegistrationWire(t *testing.T) {
	const optionEffectSets = `[{"name":"option-effect-set","grade":"self-declared","effects":{"read":["orders","Mixed Worker:Kind/Value","orders:�"],"write":[],"delete":"all","connects":["orders:PRIMARY.DB-1"],"io":true},"unknown":["Legacy::module_1::get-2"]}]`
	const envEffectSets = `[{"name":"env-effect-set","grade":"proven","effects":{"read":"all"},"unknown":"all"}]`
	const warning = `III_FX "allowed_effects" take precedence over WithFx allowed_effects`
	for _, tc := range []struct {
		name, env, want  string
		option, conflict bool
	}{
		{name: "option only", option: true, want: `{"allowed_effects":` + optionEffectSets + `}`},
		{name: "env effect sets only", env: `{"allowed_effects":` + envEffectSets + `}`, want: `{"allowed_effects":` + envEffectSets + `}`},
		{name: "option effect sets retain env ceiling", env: `{"ceiling":"unknown"}`, option: true, want: `{"ceiling":"unknown","allowed_effects":` + optionEffectSets + `}`},
		{name: "env effect sets win and retain env ceiling", env: `{"ceiling":"confirmed","allowed_effects":` + envEffectSets + `}`, option: true, conflict: true, want: `{"ceiling":"confirmed","allowed_effects":` + envEffectSets + `}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("HOME", t.TempDir())
			t.Setenv(fxEnv, tc.env)
			logs := captureLog(t)
			m := newMockEngine(t)
			opts := []Option{WithReconnectConfig(ReconnectConfig{
				InitialDelay:      10 * time.Millisecond,
				MaxDelay:          50 * time.Millisecond,
				BackoffMultiplier: 2,
				MaxRetries:        -1,
			})}
			if tc.option {
				options := testFxOptions()
				opts = append(opts, WithFx(options))
				// Change both nested values and the outer effect set after taking the option.
				effectSet := &options.AllowedEffects[0]
				effectSet.Effects.Read.Names[0] = "invalid worker name"
				*effectSet.Effects.IO = false
				effectSet.Unknown.Names[0] = "invalid"
				effectSet.Name = "changed"
			}

			connectClient(t, m, opts...)
			assertFx := func() {
				t.Helper()
				var data map[string]json.RawMessage
				if err := json.Unmarshal(workerRegisterFrame(t, m)["data"], &data); err != nil {
					t.Fatal(err)
				}
				if got, want := sortedJSON(t, data["fx"]), sortedJSON(t, []byte(tc.want)); got != want {
					t.Fatalf("registration fx = %s, want %s", got, want)
				}
			}
			assertFx()
			wantWarnings := 0
			if tc.conflict {
				wantWarnings = 1
				t.Setenv(fxEnv, `{"ceiling":"unknown"}`)
				m.clear()
				m.closeActiveConnection()
				assertFx()
			}
			if got := strings.Count(logs.String(), warning); got != wantWarnings {
				t.Errorf("precedence warning count = %d, want %d; logs: %s", got, wantWarnings, logs.String())
			}
		})
	}
}

func TestFxInvalidStartup(t *testing.T) {
	const envEffectSet = `{"allowed_effects":[{"name":"env","grade":"declared","effects":{}}]}`
	validOption := WithFx(testFxOptions())
	badGrade := testFxOptions()
	badGrade.AllowedEffects[0].Grade = "unknown"
	falseIO := testFxOptions()
	falseIO.AllowedEffects[0].Effects.IO = new(false)
	badGrant := testFxOptions()
	badGrant.AllowedEffects[0].Effects.Read.All = true
	invalidBytes := testFxOptions()
	invalidBytes.AllowedEffects[0].Effects.Read.Names = []string{"orders:\xff"}
	for _, tc := range []struct {
		name, env, want string
		option          Option
	}{
		{name: "malformed env despite valid option", env: `{"allowed_effects":`, option: validOption, want: "III_FX is not valid JSON"},
		{name: "invalid env effect sets despite valid option", env: `{"allowed_effects":null}`, option: validOption, want: `III_FX "allowed_effects"`},
		{name: "invalid UTF-8 in env selector", env: fxEnvWithReadSelector("\"orders:\xff\""), option: validOption, want: "invalid UTF-8"},
		{name: "lone surrogate in env selector", env: fxEnvWithReadSelector(`"orders:\uD800"`), option: validOption, want: "unpaired UTF-16 surrogate"},
		{name: "invalid UTF-8 option despite valid env effect sets", env: envEffectSet, option: WithFx(invalidBytes), want: `FxGrant name "orders:\xff" is not valid UTF-8`},
		{name: "invalid option despite valid env effect sets", env: envEffectSet, option: WithFx(badGrade), want: `WithFx "allowed_effects"`},
		{name: "empty option", option: WithFx(FxOptions{AllowedEffects: []FxEffectSet{}}), want: "nonempty array"},
		{name: "false option io", option: WithFx(falseIO), want: `"io" must be true or omitted`},
		{name: "ambiguous option grant", option: WithFx(badGrant), want: "FxGrant cannot set both All and Names"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv(fxEnv, tc.env)
			m := newMockEngine(t)
			ctx, cancel := context.WithTimeout(t.Context(), 2*time.Second)
			defer cancel()
			for _, create := range []func(string, ...Option) *Client{New, RegisterWorker} {
				c := create(m.url, tc.option)
				t.Cleanup(func() { _ = c.Close() })
				fatal := c.FatalError()
				if fatal == nil || !strings.Contains(fatal.Error(), tc.want) {
					t.Fatalf("FatalError = %v, want an error containing %q", fatal, tc.want)
				}
				if err := c.Connect(ctx); err != fatal {
					t.Errorf("Connect = %v, want FatalError %v", err, fatal)
				}
				if c.ConnectionState() != StateFailed || c.started.Load() {
					t.Errorf("invalid FX started or did not fail: state=%v started=%t", c.ConnectionState(), c.started.Load())
				}
			}
			if n := m.connectionCount(); n != 0 {
				t.Errorf("mock received %d handshakes, want none", n)
			}
		})
	}
}

func TestFxEnvRejectsMalformedEffectSetFields(t *testing.T) {
	for _, entry := range []string{
		`null`,
		`{"name":"a","grade":null,"effects":{}}`,
		`{"name":"a","grade":[],"effects":{}}`,
		`{"name":"a","grade":"declared","effects":null}`,
		`{"name":"a","grade":"declared","effects":{"Read":"all"}}`,
		`{"name":"a","grade":"declared","effects":{"read":null}}`,
		`{"name":"a","grade":"declared","effects":{"write":[null]}}`,
		`{"name":"a","grade":"declared","effects":{"delete":["a:b:c"]}}`,
		`{"name":"a","grade":"declared","effects":{"io":null}}`,
		`{"name":"a","grade":"declared","effects":{"io":{}}}`,
		`{"name":"a","grade":"declared","effects":{"connects":["Upper:KEY"]}}`,
		`{"name":"a","grade":"declared","effects":{"connects":["orders:no/slash"]}}`,
		`{"name":"a","grade":"declared","effects":{},"unknown":null}`,
		`{"name":"a","grade":"declared","effects":{},"unknown":["a::::b"]}`,
		`{"name":"a","grade":"declared","effects":{},"unknown":["a::b","a::b"]}`,
	} {
		if _, err := parseFxEnv(`{"allowed_effects":[` + entry + `]}`); err == nil || !strings.Contains(err.Error(), `III_FX "allowed_effects"`) {
			t.Errorf("effect set %s: error = %v, want an III_FX effect sets error", entry, err)
		}
	}
}
