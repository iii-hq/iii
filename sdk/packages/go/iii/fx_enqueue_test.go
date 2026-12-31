package iii

import (
	"context"
	"encoding/json"
	"errors"
	"testing"
	"testing/synctest"
	"time"
)

func fxQueueClient() (*Client, context.Context) {
	c := New("ws://localhost:0")
	c.state = StateConnected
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

func TestFXInvocationBudgetStartsAfterStreamPreparation(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c, parent := fxQueueClient()
		c.invocationTimeout = 2 * time.Minute
		ctx, cancel := context.WithCancel(parent)
		defer cancel()

		req := CallRequest{
			FunctionID: "test",
			Payload:    jsonOf(t, InputStreamFromBytes(nil)),
			Timeout:    time.Minute,
		}
		defer release(req.Payload)
		results := make(chan invocationOutcome, 1)
		go func() {
			result, err := c.Call(ctx, req)
			results <- invocationOutcome{result: result, err: err}
		}()
		next := func(functionID string) InvokeFunctionMessage {
			t.Helper()
			synctest.Wait()
			select {
			case frame := <-c.reply:
				var msg InvokeFunctionMessage
				if err := json.Unmarshal(frame, &msg); err != nil {
					t.Fatal(err)
				}
				if msg.FunctionID != functionID || msg.InvocationID == nil {
					t.Fatalf("expected %s with an invocation ID, got %s", functionID, frame)
				}
				return msg
			case outcome := <-results:
				t.Fatalf("call returned before sending %s: %v", functionID, outcome.err)
			default:
				t.Fatalf("missing %s frame", functionID)
			}
			return InvokeFunctionMessage{}
		}

		pipe := next(FnCreateChannel)
		// Pipe creation takes longer than the outer request's timeout, but less than its own.
		<-time.After(90 * time.Second)
		c.handleInvocationResult(&InvocationResultMessage{
			InvocationID: *pipe.InvocationID,
			// The invalid writer URL prevents the background source pump from dialing.
			Result: json.RawMessage(`{"writer":{"channel_id":"%","direction":"write"},"reader":{"channel_id":"test","access_key":"key","direction":"read"}}`),
		})
		call := next(req.FunctionID)
		<-time.After(45 * time.Second)
		synctest.Wait()
		select {
		case outcome := <-results:
			t.Fatalf("call returned before its reply: %v", outcome.err)
		default:
		}
		c.handleInvocationResult(&InvocationResultMessage{InvocationID: *call.InvocationID, Result: json.RawMessage(`true`)})
		if outcome := <-results; outcome.err != nil || string(outcome.result) != "true" {
			t.Fatalf("call = %s, %v; want true, nil", outcome.result, outcome.err)
		}
	})
}
