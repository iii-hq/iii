package iii

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"sync"
	"time"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"

	"github.com/iii-hq/iii/sdk/packages/go/iii/internal/telemetry"
)

// otelShutdownTimeout bounds the final telemetry flush in Close (the Rust SDK's default
// shutdown_timeout_ms); Shutdown uses its ctx instead.
const otelShutdownTimeout = 10 * time.Second

// otelState is a client's telemetry: the configuration its options set and the running
// pipeline. Guarded by mu.
type otelState struct {
	mu                       sync.Mutex
	config                   OtelConfig
	metricsReportingDisabled bool
	// started is set by the first startTelemetry, and by stopTelemetry: once Close has
	// stopped telemetry, a startTelemetry racing it (a first Connect in the window
	// before Close closes shutdown) must not start a pipeline that nothing would stop.
	started      bool
	system       *telemetry.System
	gaugesWarned bool
}

// telemetryOptions maps the public OtelConfig onto the internal options, adding the
// engine address and handshake headers the client owns.
func (c *Client) telemetryOptions(cfg OtelConfig) telemetry.Options {
	opts := telemetry.Options{
		Enabled:                     cfg.Enabled,
		ServiceName:                 cfg.ServiceName,
		ServiceVersion:              cfg.ServiceVersion,
		ServiceNamespace:            cfg.ServiceNamespace,
		ServiceInstanceID:           cfg.ServiceInstanceID,
		EngineWSURL:                 c.url,
		EngineWSHeaders:             handshakeHeaders(c.headers),
		MetricsEnabled:              cfg.MetricsEnabled,
		MetricsExportInterval:       cfg.MetricsExportInterval,
		SpansFlushInterval:          cfg.SpansFlushInterval,
		LogsFlushInterval:           cfg.LogsFlushInterval,
		LogsBatchSize:               cfg.LogsBatchSize,
		FetchInstrumentationEnabled: cfg.FetchInstrumentationEnabled,
	}
	if r := cfg.ReconnectionConfig; r != nil {
		opts.Reconnection = &telemetry.Reconnect{
			InitialDelay:      r.InitialDelay,
			MaxDelay:          r.MaxDelay,
			BackoffMultiplier: r.BackoffMultiplier,
			JitterFactor:      r.JitterFactor,
			MaxRetries:        r.MaxRetries,
		}
	}
	return opts
}

// startTelemetry starts the client's pipeline once, when the connection lifecycle
// starts (Node initializes OTel in the iii constructor). Disabled or misconfigured
// telemetry leaves the client without one; nothing is dialled then.
func (c *Client) startTelemetry() {
	select {
	case <-c.shutdown:
		return
	default:
	}
	s := &c.otel
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.started {
		return
	}
	s.started = true
	cfg, err := telemetry.Resolve(c.telemetryOptions(s.config), nil)
	if err != nil {
		log.Printf("iii: OpenTelemetry not started: %v", err)
		return
	}
	if !cfg.Enabled {
		return
	}
	sys, err := telemetry.Start(cfg)
	if err != nil {
		log.Printf("iii: OpenTelemetry not started: %v", err)
		return
	}
	s.system = sys
}

// stopTelemetry stops the worker gauges, then flushes and shuts the pipeline down
// (Node shutdown: stopMetricsReporting, then shutdownOtel), bounded by ctx.
func (c *Client) stopTelemetry(ctx context.Context) {
	s := &c.otel
	s.mu.Lock()
	s.started = true
	sys := s.system
	s.system = nil
	s.mu.Unlock()
	if sys == nil {
		return
	}
	sys.StopWorkerGauges()
	_ = sys.Shutdown(ctx)
}

// telemetrySystem returns the running pipeline, nil when telemetry is off.
func (c *Client) telemetrySystem() *telemetry.System {
	c.otel.mu.Lock()
	defer c.otel.mu.Unlock()
	return c.otel.system
}

// startMetricsReporting registers the worker gauges once the engine assigned this
// worker its id (Node startMetricsReporting on WorkerRegistered).
func (c *Client) startMetricsReporting() {
	s := &c.otel
	s.mu.Lock()
	sys, disabled := s.system, s.metricsReportingDisabled
	s.mu.Unlock()
	if disabled || sys == nil {
		return
	}
	c.mu.Lock()
	workerID, name := c.workerID, c.name
	c.mu.Unlock()
	if workerID == "" {
		return
	}
	if err := sys.StartWorkerGauges(telemetry.WorkerGaugesOptions{WorkerID: workerID, WorkerName: name}); err != nil {
		s.mu.Lock()
		warn := !s.gaugesWarned
		s.gaugesWarned = true
		s.mu.Unlock()
		if warn {
			log.Printf("iii: worker metrics disabled: %v", err)
		}
	}
}

// stopMetricsReporting unregisters the worker gauges (Node stopMetricsReporting).
func (c *Client) stopMetricsReporting() {
	if sys := c.telemetrySystem(); sys != nil {
		sys.StopWorkerGauges()
	}
}

// startInvocationSpan starts the span around a handler and its delivery, as the Node
// SDK's handler wrapper does: named "execute <function id>" (the engine already emits
// the spans of the call's routing), kind INTERNAL, a child of the trace context in ctx, with the
// redacted input and output recorded as iii.invocation.input / iii.invocation.output
// events unless III_DISABLE_TRACE_PAYLOADS is set or fn's rule (its
// RegisterFunctionOptions.TracePayloads, nil for none) turns the input down (capped by
// III_TRACE_PAYLOAD_MAX_BYTES). The returned function ends the span with the call's
// outcome: OK, or ERROR with an exception event, which carry the error's text unless
// fn omits it (RegisterFunctionOptions.TraceErrorDetails). Without running telemetry
// both are no-ops and ctx is returned unchanged.
func (c *Client) startInvocationSpan(ctx context.Context, fn registeredFunction, input json.RawMessage) (context.Context, func(result any, err error)) {
	sys := c.telemetrySystem()
	if sys == nil {
		return ctx, func(any, error) {}
	}
	functionID := ""
	if inv := invocationFrom(ctx); inv != nil {
		functionID = inv.functionID
	}
	ctx, span := sys.Tracer().Start(ctx, "execute "+functionID, trace.WithSpanKind(trace.SpanKindInternal))

	// The rule runs only for a call whose payloads would otherwise be recorded.
	tracePayloads := span.IsRecording() && telemetry.TracePayloadsEnabled() && admits(fn.tracePayloads, input)
	maxBytes := 0
	if tracePayloads {
		maxBytes = telemetry.ResolveMaxBytesFromEnv()
		payload, truncated := telemetry.RedactAndTruncate(input, maxBytes)
		span.AddEvent("iii.invocation.input", trace.WithAttributes(
			attribute.String("iii.payload.json", payload),
			attribute.Bool("iii.payload.truncated", truncated),
		))
	}

	return ctx, func(result any, err error) {
		var message string
		if err != nil && !fn.omitErrorDetails {
			message = invocationErrorMessage(err)
		}
		if tracePayloads {
			value := result
			if err != nil {
				value = map[string]string{"error": message}
			}
			payload, truncated := telemetry.RedactAndTruncate(value, maxBytes)
			span.AddEvent("iii.invocation.output", trace.WithAttributes(
				attribute.String("iii.payload.json", payload),
				attribute.Bool("iii.payload.truncated", truncated),
				attribute.Bool("iii.payload.ok", err == nil),
			))
		}
		if err != nil {
			attrs := exceptionAttributes(err)
			if fn.omitErrorDetails {
				attrs = []attribute.KeyValue{attribute.String("exception.type", errorType(err))}
			}
			span.SetStatus(codes.Error, message)
			span.AddEvent("exception", trace.WithAttributes(attrs...))
		} else {
			span.SetStatus(codes.Ok, "")
		}
		span.End()
	}
}

// admits reports whether a function's rule admits a call's input to its span: true
// without a rule; a rule that panics counts as false.
func admits(rule func(json.RawMessage) bool, input json.RawMessage) (ok bool) {
	if rule == nil {
		return true
	}
	defer func() {
		if recover() != nil {
			ok = false
		}
	}()
	return rule(input)
}

// invocationErrorMessage is the message of a handler error (Node error.message): an
// *InvocationError's own message, else err.Error().
func invocationErrorMessage(err error) string {
	var ie *InvocationError
	if errors.As(err, &ie) {
		return ie.Message
	}
	return err.Error()
}

// errorType is the exception.type recorded for err by a function that omits error
// details: the code of an SDK error that carries one, else the error's Go type.
func errorType(err error) string {
	var code string
	var invocation *InvocationError
	var observe *ObserveRejectionError
	var registration *RegistrationRejectedError
	switch {
	case errors.As(err, &invocation):
		code = invocation.Code
	case errors.As(err, &observe):
		code = observe.Code
	case errors.As(err, &registration):
		code = registration.Code
	}
	if code == "" {
		return fmt.Sprintf("%T", err)
	}
	return code
}

// exceptionAttributes are the OpenTelemetry exception event attributes for err (Node
// span.recordException; like the Rust SDK an *InvocationError reports its code as the
// type and carries its stacktrace).
func exceptionAttributes(err error) []attribute.KeyValue {
	var ie *InvocationError
	if errors.As(err, &ie) {
		attrs := []attribute.KeyValue{
			attribute.String("exception.type", ie.Code),
			attribute.String("exception.message", ie.Message),
		}
		if ie.Stacktrace != "" {
			attrs = append(attrs, attribute.String("exception.stacktrace", ie.Stacktrace))
		}
		return attrs
	}
	return []attribute.KeyValue{
		attribute.String("exception.type", fmt.Sprintf("%T", err)),
		attribute.String("exception.message", err.Error()),
	}
}
