package iii

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"
	"weak"
)

// The cases that every SDK runs: sdk/fixtures/fx/current-client-cases.json.
var currentClientCases = filepath.Join("..", "..", "..", "fixtures", "fx", "current-client-cases.json")

type currentClientCase struct {
	Name  string `json:"name"`
	Steps []struct {
		Step        string  `json:"step"`
		Client      string  `json:"client"`
		InHandlerOf *string `json:"in_handler_of"`
		Expect      struct {
			Client string `json:"client"`
			Error  string `json:"error"`
		} `json:"expect"`
	} `json:"steps"`
}

// answer is what CurrentClient gives: a client or the message of its error.
type answer struct {
	client *Client
	err    string
}

func ask(ctx context.Context) answer {
	c, err := CurrentClient(ctx)
	if err != nil {
		return answer{err: err.Error()}
	}
	return answer{client: c}
}

// noClients gives the test a process with no client: the rule counts every client, and
// other tests of the package leave theirs. The set comes back after the test.
func noClients(t *testing.T) {
	t.Helper()
	liveClients.mu.Lock()
	saved := liveClients.set
	liveClients.set = map[weak.Pointer[Client]]struct{}{}
	liveClients.mu.Unlock()
	t.Cleanup(func() {
		liveClients.mu.Lock()
		liveClients.set = saved
		liveClients.mu.Unlock()
	})
}

var askID atomic.Int64

// inHandler runs a handler of c for an invocation from fe; the handler gets its ctx.
func inHandler(t *testing.T, fe *fakeEngine, c *Client, handler func(ctx context.Context) answer) answer {
	t.Helper()
	id := fmt.Sprintf("ask::%d", askID.Add(1))
	var got answer
	ref, err := c.RegisterFunction(id, func(ctx context.Context, _ json.RawMessage) (any, error) {
		got = handler(ctx)
		return nil, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	fe.waitResult(fe.invoke(InvokeFunctionMessage{FunctionID: id}))
	_ = ref.Unregister()
	return got
}

func TestCurrentClientSharedCases(t *testing.T) {
	raw, err := os.ReadFile(currentClientCases)
	if err != nil {
		t.Fatal(err)
	}
	var file struct {
		Cases []currentClientCase `json:"cases"`
	}
	if err := json.Unmarshal(raw, &file); err != nil {
		t.Fatal(err)
	}
	if len(file.Cases) < 9 {
		t.Fatalf("%d cases", len(file.Cases))
	}
	for _, tc := range file.Cases {
		t.Run(tc.Name, func(t *testing.T) {
			noClients(t)
			type made struct {
				fe *fakeEngine
				c  *Client
			}
			clients := map[string]made{}
			for _, step := range tc.Steps {
				switch step.Step {
				case "make":
					fe := newFakeEngine(t)
					clients[step.Client] = made{fe, fe.client()}
				case "shutdown":
					_ = clients[step.Client].c.Close()
				case "ask":
					var got answer
					if step.InHandlerOf == nil {
						got = ask(context.Background())
					} else {
						m := clients[*step.InHandlerOf]
						got = inHandler(t, m.fe, m.c, ask)
					}
					if step.Expect.Client != "" {
						if want := clients[step.Expect.Client].c; got.client != want {
							t.Fatalf("expected client %s, got %+v", step.Expect.Client, got)
						}
					} else if got.client != nil || !strings.Contains(got.err, step.Expect.Error) {
						t.Fatalf("expected an error with %q, got %+v", step.Expect.Error, got)
					}
				default:
					t.Fatalf("unknown step %q", step.Step)
				}
			}
			// The clients left are closed by the cleanup of newClient.
		})
	}
}

func TestCurrentClientFollowsTheCtxOfTheHandler(t *testing.T) {
	noClients(t)
	fa, fb := newFakeEngine(t), newFakeEngine(t)
	fa.client()
	b := fb.client()
	got := inHandler(t, fb, b, func(ctx context.Context) answer {
		// A ctx made from the handler's, used on another goroutine, keeps the client.
		derived, cancel := context.WithTimeout(ctx, time.Second)
		defer cancel()
		kept := make(chan answer)
		go func() { kept <- ask(derived) }()
		if k := <-kept; k.client != b {
			return answer{err: fmt.Sprintf("derived ctx: %+v", k)}
		}
		// A ctx that is not the handler's is out of the handler.
		if lost := ask(context.Background()); !strings.Contains(lost.err, "this process has 2 iii clients") {
			return answer{err: fmt.Sprintf("background ctx: %+v", lost)}
		}
		return ask(ctx)
	})
	if got.client != b {
		t.Fatalf("got %+v", got)
	}
}

func TestCurrentClientOfALocalCallIsTheClientThatHostsIt(t *testing.T) {
	noClients(t)
	fa, fb := newFakeEngine(t), newFakeEngine(t)
	fa.client()
	b := fb.client()
	var got answer
	registerLocal(t, b, "b::where", func(ctx context.Context, _ json.RawMessage) (any, error) {
		got = ask(ctx)
		return nil, nil
	})
	mark := fb.mark()
	call(t, b, CallRequest{FunctionID: "b::where", Payload: json.RawMessage(`{}`)})
	if got.client != b {
		t.Fatalf("got %+v", got)
	}
	if n := fb.countFrames(mark); n != 0 {
		t.Fatalf("the local call sent %d frames", n)
	}
}

func TestCurrentClientCountsAClientNotConnected(t *testing.T) {
	noClients(t)
	c := New("ws://127.0.0.1:1")
	if got := ask(context.Background()); got.client != c {
		t.Fatalf("got %+v", got)
	}
	_ = c.Close()
	if got := ask(context.Background()); !strings.Contains(got.err, "this process has no iii client") {
		t.Fatalf("got %+v", got)
	}
}
