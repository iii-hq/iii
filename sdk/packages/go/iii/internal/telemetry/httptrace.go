package telemetry

import (
	"fmt"
	"net/http"
	"net/url"
	"os"
	"strconv"
	"strings"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"
)

// Headers recorded as span attributes (Node SAFE_REQUEST_HEADERS / SAFE_RESPONSE_HEADERS).
var (
	safeRequestHeaders  = []string{"content-type", "accept"}
	safeResponseHeaders = []string{"content-type"}
)

// redacted replaces credentials and sensitive query values in url.full and url.query.
const redacted = "REDACTED"

// sensitiveQueryKeys are the query parameters whose values the OpenTelemetry HTTP semantic
// conventions say to redact by default (url.query): signed-URL credentials.
var sensitiveQueryKeys = map[string]bool{
	"AWSAccessKeyId":   true,
	"Signature":        true,
	"sig":              true,
	"X-Goog-Signature": true,
}

// redactQuery replaces the value of every sensitiveQueryKeys parameter in a raw query with
// REDACTED, keeping the rest of the query byte for byte.
func redactQuery(raw string) string {
	if raw == "" {
		return raw
	}
	parts := strings.Split(raw, "&")
	for i, part := range parts {
		key, _, hasValue := strings.Cut(part, "=")
		if !hasValue {
			continue
		}
		if k, err := url.QueryUnescape(key); err == nil && sensitiveQueryKeys[k] {
			parts[i] = key + "=" + redacted
		}
	}
	return strings.Join(parts, "&")
}

// redactURL returns url.full and url.query for u as the OpenTelemetry HTTP semantic
// conventions require: userinfo replaced by REDACTED:REDACTED and the sensitive query
// values by REDACTED. u is not modified; the request still carries its credentials.
func redactURL(u *url.URL) (full, query string) {
	c := *u
	if c.User != nil {
		c.User = url.UserPassword(redacted, redacted)
	}
	c.RawQuery = redactQuery(u.RawQuery)
	return c.String(), c.RawQuery
}

// Transport is an http.RoundTripper that runs each request inside an OpenTelemetry
// CLIENT span, the Go counterpart of the Node SDK's patchGlobalFetch and
// executeTracedRequest: span name "METHOD /path", HTTP semantic-convention attributes,
// W3C traceparent/baggage injected into the request, ERROR status for network errors
// and responses with status >= 400.
type Transport struct {
	Base http.RoundTripper
}

// fetchIgnored reports whether url matches one of the comma-separated substrings in
// OTEL_FETCH_IGNORE_URLS: such requests run without a span or injected headers.
func fetchIgnored(url string) bool {
	for _, p := range strings.Split(os.Getenv("OTEL_FETCH_IGNORE_URLS"), ",") {
		if p = strings.TrimSpace(p); p != "" && strings.Contains(url, p) {
			return true
		}
	}
	return false
}

// fetchInstrumentationEnabled is false when the running client disabled it.
func fetchInstrumentationEnabled() bool {
	if s := Active(); s != nil {
		return s.cfg.FetchInstrumentationEnabled
	}
	return true
}

// RoundTrip implements http.RoundTripper.
func (t *Transport) RoundTrip(req *http.Request) (*http.Response, error) {
	base := t.Base
	if base == nil {
		base = http.DefaultTransport
	}
	if !fetchInstrumentationEnabled() || fetchIgnored(req.URL.String()) {
		return base.RoundTrip(req)
	}

	fullURL, query := redactURL(req.URL)
	method := strings.ToUpper(req.Method)
	if method == "" {
		method = http.MethodGet
	}
	attrs := []attribute.KeyValue{
		attribute.String("http.request.method", method),
		attribute.String("url.full", fullURL),
	}
	if host := req.URL.Hostname(); host != "" {
		attrs = append(attrs, attribute.String("server.address", host))
	}
	if req.URL.Scheme != "" {
		attrs = append(attrs, attribute.String("url.scheme", req.URL.Scheme), attribute.String("network.protocol.name", "http"))
	}
	path := req.URL.EscapedPath()
	if path != "" {
		attrs = append(attrs, attribute.String("url.path", path))
	}
	if port, err := strconv.Atoi(req.URL.Port()); err == nil && port > 0 {
		attrs = append(attrs, attribute.Int("server.port", port))
	}
	if query != "" {
		attrs = append(attrs, attribute.String("url.query", query))
	}
	name := method
	if path != "" {
		name = method + " " + path
	}

	ctx, span := Tracer().Start(req.Context(), name, trace.WithSpanKind(trace.SpanKindClient), trace.WithAttributes(attrs...))
	defer span.End()

	// A RoundTripper must not modify the caller's request.
	req = req.Clone(ctx)
	if req.Header == nil {
		req.Header = http.Header{}
	}
	// The trace context only, not Propagator's baggage: iii puts its own labels
	// there (message previews, session titles), and they stay inside iii. A
	// baggage header the caller set on the request is kept.
	propagation.TraceContext{}.Inject(ctx, propagation.HeaderCarrier(req.Header))
	for _, h := range safeRequestHeaders {
		if v := req.Header.Get(h); v != "" {
			span.SetAttributes(attribute.String("http.request.header."+h, v))
		}
	}
	if req.ContentLength > 0 {
		span.SetAttributes(attribute.Int64("http.request.body.size", req.ContentLength))
	}

	resp, err := base.RoundTrip(req)
	if err != nil {
		span.SetAttributes(attribute.String("error.type", fmt.Sprintf("%T", err)))
		span.SetStatus(codes.Error, err.Error())
		span.RecordError(err)
		return nil, err
	}
	span.SetAttributes(attribute.Int("http.response.status_code", resp.StatusCode))
	if cl, perr := strconv.ParseInt(resp.Header.Get("Content-Length"), 10, 64); perr == nil {
		span.SetAttributes(attribute.Int64("http.response.body.size", cl))
	} else if resp.ContentLength >= 0 {
		span.SetAttributes(attribute.Int64("http.response.body.size", resp.ContentLength))
	}
	for _, h := range safeResponseHeaders {
		if v := resp.Header.Get(h); v != "" {
			span.SetAttributes(attribute.String("http.response.header."+h, v))
		}
	}
	if resp.StatusCode >= 400 {
		span.SetAttributes(attribute.String("error.type", strconv.Itoa(resp.StatusCode)))
		span.SetStatus(codes.Error, strconv.Itoa(resp.StatusCode))
	} else {
		span.SetStatus(codes.Ok, "")
	}
	return resp, nil
}
