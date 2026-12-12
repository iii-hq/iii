package iii

import (
	"context"
	"errors"
	"testing"
	"testing/synctest"
	"time"
)

func fxQueueClient() (*Client, context.Context) {
	c := New("ws://localhost:0")
	c.registeredOnConnection = true
	c.engineFeatures[featureFXContext] = true
	c.epoch, c.replyEpoch = 1, 1
	c.reply, c.replyDone = make(chan []byte, 1), make(chan struct{})
	return c, withInvocation(context.Background(), &invocation{fx: &fxContinuation{owner: c, epoch: 1, ref: "test"}})
}

func TestFXRefusedStream(t *testing.T) {
	for _, reason := range []string{"epoch", "cancel"} {
		t.Run(reason, func(t *testing.T) {
			c, ctx := fxQueueClient()
			want := errFXConnection
			if reason == "cancel" {
				cancelled, cancel := context.WithCancel(ctx)
				cancel()
				ctx = cancelled
				want = context.Canceled
			} else {
				c.epoch++
			}
			stream := InputStreamFromBytes([]byte("owned"))
			raw := jsonOf(t, stream)
			defer release(raw)
			var token string
			v, _ := decodeValue(raw)
			visitPlaceholders(v, func(id string, _ ChannelDirection) { token = id })
			if _, ok := peekPlaceholder(token); !ok {
				t.Fatal("missing initial placeholder")
			}
			if _, err := c.Call(ctx, CallRequest{FunctionID: "test", Data: raw}); !errors.Is(err, want) {
				t.Fatalf("got %v, want %v", err, want)
			}
			if _, ok := peekPlaceholder(token); ok {
				t.Error("placeholder retained")
			}
			if text, err := stream.Text(context.Background()); err != nil || text != "owned" {
				t.Fatalf("caller stream = %q, %v", text, err)
			}
		})
	}
}

func TestFXFullQueue(t *testing.T) {
	for _, mode := range []string{"cancel", "timeout", "epoch", "remaining"} {
		t.Run(mode, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				c, parent := fxQueueClient()
				ctx, cancel := context.WithCancel(parent)
				defer cancel()
				c.reply <- nil
				// Both callers block on the same full epoch queue. Only the awaiting call has a pending ID.
				results := make(chan error, 2)
				count := 0
				for _, action := range []*CallAction{nil, {Type: "void"}} {
					if action != nil && mode == "remaining" {
						continue
					}
					count++
					go func() {
						_, err := c.Call(ctx, CallRequest{FunctionID: "test", Dispatch: DispatchRemote, Action: action, Timeout: time.Minute})
						results <- err
					}()
				}
				synctest.Wait()
				c.mu.Lock()
				pending := len(c.pending)
				c.mu.Unlock()
				if pending != 1 {
					t.Fatal("missing pending call")
				}
				want := ErrTimeout
				switch mode {
				case "cancel":
					cancel()
					want = context.Canceled
				case "epoch":
					close(c.replyDone)
					c.reply = make(chan []byte, 1)
					c.replyEpoch++
					want = ErrNotConnected
				case "remaining":
					<-time.After(45 * time.Second)
					<-c.reply
					synctest.Wait()
				}
				selectBy := time.After(65 * time.Second)
				if mode == "remaining" {
					selectBy = time.After(20 * time.Second)
				}
				for range count {
					select {
					case err := <-results:
						if !errors.Is(err, want) {
							t.Errorf("got %v, want %v", err, want)
						}
					case <-selectBy:
						if mode != "epoch" {
							close(c.replyDone)
						}
						t.Fatal("call exceeded budget")
					}
				}
				if len(c.pending) != 0 || len(c.offline) != 0 || len(c.outbound) != 0 {
					t.Fatal("pending call or retry frame retained")
				}
				if mode == "epoch" && len(c.reply) != 0 {
					t.Fatal("frame crossed epochs")
				}
			})
		})
	}
}
