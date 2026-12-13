package iii

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestWorkerUpgradeOmitsAbsentNamespace(t *testing.T) {
	t.Setenv("III_NAMESPACE", "")
	m := newMockEngine(t)
	h := http.Header{"x-iii-worker-namespace": {"spoofed"}}
	connectClient(t, m, WithHeaders(h))
	if got := m.handshakeAt(0).header.Values("X-Iii-Worker-Namespace"); len(got) != 0 {
		t.Fatalf("unexpected namespace: %v", got)
	}
	if len(h["x-iii-worker-namespace"]) != 1 {
		t.Fatal("caller headers were modified")
	}
}

// TestReconnectSendsReattach is the Go half of iii-hq/iii#1975: on reconnect the
// client must present the previous engine-assigned worker id via a reattach frame
// BEFORE replaying its registrations, and must send no reattach on the first connect.
func TestReconnectSendsReattach(t *testing.T) {
	m := newMockEngine(t)
	c := New(m.url, WithNamespace("工?"), WithHeaders(http.Header{"x-iii-worker-namespace": {"wrong"}, "X-Other": {"kept"}}), WithReconnectConfig(ReconnectConfig{
		InitialDelay:      10 * time.Millisecond,
		MaxDelay:          50 * time.Millisecond,
		BackoffMultiplier: 2,
		JitterFactor:      0,
		MaxRetries:        -1,
	}))
	_, _ = c.RegisterFunction("reattach::fn", func(ctx context.Context, _ json.RawMessage) (any, error) {
		return nil, nil
	})
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	if err := c.Connect(ctx); err != nil {
		t.Fatalf("Connect: %v", err)
	}
	t.Cleanup(func() { _ = c.Close() })

	// First connect: the function registers, and no reattach is sent yet.
	first := m.waitFor(func(msgs []map[string]json.RawMessage) bool {
		return countRegister(msgs, string(MsgRegisterFunction), "reattach::fn") >= 1
	}, 2*time.Second)
	if countType(first, string(MsgReattach)) != 0 {
		t.Fatalf("no reattach must be sent on the first connect, got %d", countType(first, string(MsgReattach)))
	}

	// The engine assigns this connection an identity.
	m.mu.Lock()
	conn := m.active
	m.mu.Unlock()
	if err := m.send(ctx, conn, &WorkerRegisteredMessage{WorkerID: "w-old", ReattachToken: "tok-old"}); err != nil {
		t.Fatalf("send workerregistered: %v", err)
	}
	if err := c.WaitUntilRegistered(ctx); err != nil {
		t.Fatal(err)
	}

	m.clear()
	m.closeActiveConnection()

	// After reconnect, a reattach carrying the old id must precede the replay.
	got := m.waitFor(func(msgs []map[string]json.RawMessage) bool {
		return countRegister(msgs, string(MsgRegisterFunction), "reattach::fn") >= 1
	}, 3*time.Second)

	reattachIdx := indexOfType(got, string(MsgReattach))
	registerIdx := indexOfType(got, string(MsgRegisterFunction))
	if reattachIdx < 0 {
		t.Fatalf("reattach frame must be sent on reconnect; frames: %v", got)
	}
	for i := 0; i < 2; i++ {
		h := m.handshakeAt(i).header
		if values := h.Values("X-Iii-Worker-Namespace"); len(values) != 1 || values[0] != "5belPw" || h.Get("X-Other") != "kept" {
			t.Fatalf("upgrade %d headers: %v", i, h)
		}
	}
	if reattachIdx != 0 || indexOfFunctionID(got, FnRegisterWorker) != 1 || registerIdx != 2 {
		t.Errorf("reattach (idx %d) must precede the registration replay (idx %d)", reattachIdx, registerIdx)
	}
	if pid := stringField(got[reattachIdx], "previous_worker_id"); pid != "w-old" {
		t.Errorf("reattach previous_worker_id = %q, want %q", pid, "w-old")
	}
	if tok := stringField(got[reattachIdx], "reattach_token"); tok != "tok-old" {
		t.Errorf("reattach reattach_token = %q, want %q", tok, "tok-old")
	}
}

// A full outbound channel has no receiver once this socket's writer exits.
func TestReplayReturnsWhenWriterStops(t *testing.T) {
	c := New("ws://unused")
	t.Cleanup(func() { _ = c.Close() })
	for i := 0; i < cap(c.outbound); i++ {
		c.outbound <- outboundFrame{data: []byte(`{"type":"pong"}`)}
	}
	frame := []byte(`{"type":"invokefunction","function_id":"orders::next"}`)
	c.offline = []offlineFrame{{data: frame}}
	writerDone := make(chan struct{})
	replayDone := make(chan struct{})
	go func() { c.onConnect(writerDone); close(replayDone) }()
	close(writerDone)
	select {
	case <-replayDone:
	case <-time.After(3 * time.Second):
		t.Fatal("replay blocked after writer exited")
	}
	if len(c.offline) != 1 || string(c.offline[0].data) != string(frame) {
		t.Fatal("lost unsent offline call")
	}
}

func TestCloseCancelsUnpublishedConnection(t *testing.T) {
	started := make(chan struct{})
	release := make(chan struct{})
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		close(started)
		select {
		case <-r.Context().Done():
		case <-release:
		}
	}))
	defer server.Close()
	defer close(release)
	c := New(strings.Replace(server.URL, "http", "ws", 1))
	done := make(chan error, 1)
	go func() { _, err := c.runConnection(); done <- err }()
	select {
	case <-started:
	case <-time.After(3 * time.Second):
		t.Fatal("upgrade not started")
	}
	_ = c.Close()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("expected clean shutdown, got %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("shutdown did not cancel setup")
	}
}
