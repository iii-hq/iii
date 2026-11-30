package telemetry

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"os"
	"strconv"
	"strings"
)

// RedactedPlaceholder replaces the value of a sensitive key (Node REDACTED_PLACEHOLDER).
const RedactedPlaceholder = "[REDACTED]"

// truncationMarker ends a truncated payload (Node TRUNCATION_MARKER).
const truncationMarker = `..."[TRUNCATED]"`

// sensitiveFragments is Node SENSITIVE_FRAGMENTS: a key containing any of them (any
// case) is redacted.
var sensitiveFragments = []string{
	"api_key",
	"apikey",
	"api-key",
	"password",
	"secret",
	"credential",
	"authorization",
	"auth_token",
	"access_token",
	"refresh_token",
	"bearer",
	"private_key",
	"client_secret",
}

// IsSensitiveKey is Node isSensitiveKey. "token" alone is too common a substring, so it
// must be the whole key or a _token / -token suffix.
func IsSensitiveKey(key string) bool {
	lower := strings.ToLower(key)
	for _, f := range sensitiveFragments {
		if strings.Contains(lower, f) {
			return true
		}
	}
	return lower == "token" || strings.HasSuffix(lower, "_token") || strings.HasSuffix(lower, "-token")
}

// urlParamFragments is the engine's key rule (engine/src/workers/observability/
// redaction.rs), which every SDK applies to URL parameter names: a name stripped to
// ASCII letters and digits and lowercased is sensitive when it ends in "token" or
// contains one of these. Object keys keep the rule of IsSensitiveKey.
var urlParamFragments = []string{
	"password",
	"passwd",
	"secret",
	"credential",
	"authorization",
	"apikey",
	"privatekey",
	"bearer",
	"cookie",
	"signature",
	"accesstoken",
	"refreshtoken",
	"authtoken",
	"accesskey",
}

// sensitiveURLParams are the URL parameter names that carry a credential, lowercased and
// matched whole: those of signed URLs (S3 and R2 SigV2/SigV4, GCS, Azure SAS, CloudFront,
// the storage worker's local provider) and short password and auth names ("pwd", "pass",
// Firebase's "auth"), which as fragments would also catch "passage" or "author". The
// engine and every SDK carry the same list.
var sensitiveURLParams = map[string]bool{
	"token":                true,
	"sig":                  true,
	"signature":            true,
	"policy":               true,
	"key-pair-id":          true,
	"awsaccesskeyid":       true,
	"x-amz-signature":      true,
	"x-amz-credential":     true,
	"x-amz-security-token": true,
	"x-goog-signature":     true,
	"x-goog-credential":    true,
	"pwd":                  true,
	"pass":                 true,
	"auth":                 true,
}

// isSensitiveURLParam reports whether the value of the URL parameter name is a
// credential: its name, percent-decoded ("to%6Ben" is "token"), is sensitive under the
// engine's key rule or is one of sensitiveURLParams. Case is folded for ASCII letters
// only, so the Kelvin sign (U+212A), which strings.ToLower turns into 'k', never stands
// for one.
func isSensitiveURLParam(name string) bool {
	decoded := []byte(name)
	if strings.IndexByte(name, '%') >= 0 {
		decoded = percentDecoded(name)
	}
	lower := make([]byte, len(decoded))
	normalized := make([]byte, 0, len(decoded))
	for i, c := range decoded {
		if 'A' <= c && c <= 'Z' {
			c += 'a' - 'A'
		}
		lower[i] = c
		if 'a' <= c && c <= 'z' || '0' <= c && c <= '9' {
			normalized = append(normalized, c)
		}
	}
	n := string(normalized)
	if strings.HasSuffix(n, "token") {
		return true
	}
	for _, fragment := range urlParamFragments {
		if strings.Contains(n, fragment) {
			return true
		}
	}
	return sensitiveURLParams[string(lower)]
}

// percentDecoded returns text with every %XX escape decoded to its byte. Unlike
// url.QueryUnescape it does not fail on a '%' that starts no escape: that '%' is kept and
// the rest is still decoded. It leaves '+' alone, which is no letter or digit either way.
func percentDecoded(text string) []byte {
	unhex := func(c byte) int {
		switch {
		case '0' <= c && c <= '9':
			return int(c - '0')
		case 'a' <= c && c <= 'f':
			return int(c-'a') + 10
		case 'A' <= c && c <= 'F':
			return int(c-'A') + 10
		}
		return -1
	}
	out := make([]byte, 0, len(text))
	for i := 0; i < len(text); i++ {
		if text[i] == '%' && i+2 < len(text) {
			if high, low := unhex(text[i+1]), unhex(text[i+2]); high >= 0 && low >= 0 {
				out = append(out, byte(high<<4|low))
				i += 2
				continue
			}
		}
		out = append(out, text[i])
	}
	return out
}

// isURLSpace reports whether c is ASCII whitespace that may come before or after a URL
// in a string value.
func isURLSpace(c byte) bool {
	return c == ' ' || c == '\t' || c == '\n' || c == '\f' || c == '\r'
}

// urlBounds returns where the URL in text starts and ends: past leading ASCII
// whitespace and one '<', and before trailing ASCII whitespace or, after a '<', the last
// '>'.
func urlBounds(text string) (int, int) {
	start := 0
	for start < len(text) && isURLSpace(text[start]) {
		start++
	}
	end := len(text)
	for end > start && isURLSpace(text[end-1]) {
		end--
	}
	if start < len(text) && text[start] == '<' {
		start++
		if closing := strings.LastIndexByte(text[start:end], '>'); closing >= 0 {
			end = start + closing
		}
	}
	return start, end
}

// redactURLCredentials replaces the credentials in text with RedactedPlaceholder when it
// is a URL. Past leading ASCII whitespace and one '<' (kept, like trailing whitespace and
// the closing '>'), a URL starts with a chain of schemes and :// or with // (both with an
// authority), or with a single / (a path, without one). The password of its userinfo
// goes, or the whole userinfo when it has no ':' (a token used as the user name); the
// authority runs to the first '/', '?' or '#', the userinfo to the last '@' in it. So
// does the value of every query or fragment parameter whose name is sensitive: the query
// runs from the first '?' before the first '#' to that '#' in '&'-separated pairs, and
// the fragment, after the first '#', is read as name=value pairs separated by '&', '?'
// or '#' (#access_token=..., #/reset?token=..., #/callback#access_token=...). Everything
// else is kept as it is; empty and already redacted values are skipped.
func redactURLCredentials(text string) string {
	urlStart, urlEnd := urlBounds(text)
	u := text[urlStart:urlEnd]
	authorityStart := -1
	if strings.HasPrefix(u, "//") {
		authorityStart = 2
	} else if !strings.HasPrefix(u, "/") {
		authorityStart = schemePrefixLen(u)
		if authorityStart == 0 {
			return text
		}
	}
	var secrets [][2]int
	secret := func(start, end int) {
		if value := u[start:end]; value != "" && value != RedactedPlaceholder {
			secrets = append(secrets, [2]int{urlStart + start, urlStart + end})
		}
	}
	// params reads u[start:end] as name=value pairs split on any of separators.
	params := func(start, end int, separators string) {
		for start <= end {
			paramEnd := end
			if i := strings.IndexAny(u[start:end], separators); i >= 0 {
				paramEnd = start + i
			}
			if name, _, ok := strings.Cut(u[start:paramEnd], "="); ok && isSensitiveURLParam(name) {
				secret(start+len(name)+1, paramEnd)
			}
			start = paramEnd + 1
		}
	}
	if authorityStart > 0 {
		authorityEnd := len(u)
		if i := strings.IndexAny(u[authorityStart:], "/?#"); i >= 0 {
			authorityEnd = authorityStart + i
		}
		if at := strings.LastIndexByte(u[authorityStart:authorityEnd], '@'); at >= 0 {
			if colon := strings.IndexByte(u[authorityStart:authorityStart+at], ':'); colon >= 0 {
				secret(authorityStart+colon+1, authorityStart+at)
			} else {
				secret(authorityStart, authorityStart+at)
			}
		}
	}
	hash := strings.IndexByte(u, '#')
	queryEnd := len(u)
	if hash >= 0 {
		queryEnd = hash
	}
	if question := strings.IndexByte(u[:queryEnd], '?'); question >= 0 {
		params(question+1, queryEnd, "&")
	}
	if hash >= 0 {
		params(hash+1, len(u), "&?#")
	}
	if len(secrets) == 0 {
		return text
	}
	var b strings.Builder
	b.Grow(len(text))
	copied := 0
	for _, s := range secrets {
		b.WriteString(text[copied:s[0]])
		b.WriteString(RedactedPlaceholder)
		copied = s[1]
	}
	b.WriteString(text[copied:])
	return b.String()
}

// schemePrefixLen returns the length of the chain of schemes and "://" that starts text
// ("https://", "jdbc:postgresql://"; a scheme is a letter, then letters, digits, '+', '-'
// or '.', and schemes are joined by ':'), or 0 when it does not start with one.
func schemePrefixLen(text string) int {
	isLetter := func(c byte) bool { return 'a' <= c && c <= 'z' || 'A' <= c && c <= 'Z' }
	i := 0
	for {
		if i >= len(text) || !isLetter(text[i]) {
			return 0
		}
		i++
		for i < len(text) {
			c := text[i]
			if !isLetter(c) && !('0' <= c && c <= '9') && c != '+' && c != '-' && c != '.' {
				break
			}
			i++
		}
		if strings.HasPrefix(text[i:], "://") {
			return i + 3
		}
		if i >= len(text) || text[i] != ':' {
			return 0
		}
		i++
	}
}

// TracePayloadsEnabled reports whether invocation payloads are recorded as span events:
// false when III_DISABLE_TRACE_PAYLOADS is "1" or "true" (any case), like the Node SDK.
// It is read on every invocation.
func TracePayloadsEnabled() bool {
	v := os.Getenv("III_DISABLE_TRACE_PAYLOADS")
	return !(v == "1" || strings.ToLower(v) == "true")
}

// ResolveMaxBytesFromEnv returns the payload cap from III_TRACE_PAYLOAD_MAX_BYTES, or 0
// (no cap) when it is unset, blank, "unlimited", not all digits or not positive (Node
// resolveMaxBytesFromEnv, whose null is 0 here).
func ResolveMaxBytesFromEnv() int {
	return resolveMaxBytes(os.LookupEnv)
}

func resolveMaxBytes(env LookupEnv) int {
	raw, ok := env("III_TRACE_PAYLOAD_MAX_BYTES")
	if !ok {
		return 0
	}
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" || strings.EqualFold(trimmed, "unlimited") {
		return 0
	}
	for _, r := range trimmed {
		if r < '0' || r > '9' {
			return 0
		}
	}
	n, err := strconv.Atoi(trimmed)
	if err != nil || n <= 0 {
		return 0
	}
	return n
}

// Redact returns v with the values of sensitive keys replaced by RedactedPlaceholder
// (Node redact), and the credentials in string values that are URLs too: the password
// of the userinfo (the whole userinfo when it has no password) and the values of query
// and fragment parameters with a sensitive name, such as the signature of a presigned
// URL. Maps of type map[string]any and slices of type []any are copied recursively and
// nil and other scalars are returned as they are; any other value (a struct, a typed
// map, json.RawMessage) is serialized to JSON and returned redacted as a
// json.RawMessage, keeping its field order.
func Redact(v any) any {
	switch x := v.(type) {
	case string:
		return redactURLCredentials(x)
	case nil, bool, int, int8, int16, int32, int64, uint, uint8, uint16, uint32, uint64, float32, float64, json.Number:
		return x
	case map[string]any:
		out := make(map[string]any, len(x))
		for k, e := range x {
			if IsSensitiveKey(k) {
				out[k] = RedactedPlaceholder
			} else {
				out[k] = Redact(e)
			}
		}
		return out
	case []any:
		out := make([]any, len(x))
		for i, e := range x {
			out[i] = Redact(e)
		}
		return out
	default:
		raw, err := marshalJSON(v)
		if err != nil {
			return nil
		}
		redacted, err := RedactJSON(raw)
		if err != nil {
			return nil
		}
		return json.RawMessage(redacted)
	}
}

// RedactJSON rewrites a JSON document with the values of sensitive keys replaced by
// RedactedPlaceholder, at any depth, and the credentials in string values that are URLs
// too (Redact), keeping key order and number literals.
func RedactJSON(raw []byte) ([]byte, error) {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var buf bytes.Buffer
	if err := writeRedacted(dec, &buf); err != nil {
		return nil, err
	}
	if _, err := dec.Token(); err != io.EOF {
		return nil, errors.New("telemetry: trailing data after JSON value")
	}
	return buf.Bytes(), nil
}

func writeRedacted(dec *json.Decoder, buf *bytes.Buffer) error {
	tok, err := dec.Token()
	if err != nil {
		return err
	}
	switch t := tok.(type) {
	case json.Delim:
		switch t {
		case '{':
			buf.WriteByte('{')
			for first := true; dec.More(); first = false {
				keyTok, err := dec.Token()
				if err != nil {
					return err
				}
				key, _ := keyTok.(string)
				if !first {
					buf.WriteByte(',')
				}
				writeJSONString(buf, key)
				buf.WriteByte(':')
				if IsSensitiveKey(key) {
					var skip json.RawMessage
					if err := dec.Decode(&skip); err != nil {
						return err
					}
					writeJSONString(buf, RedactedPlaceholder)
					continue
				}
				if err := writeRedacted(dec, buf); err != nil {
					return err
				}
			}
			if _, err := dec.Token(); err != nil {
				return err
			}
			buf.WriteByte('}')
		case '[':
			buf.WriteByte('[')
			for first := true; dec.More(); first = false {
				if !first {
					buf.WriteByte(',')
				}
				if err := writeRedacted(dec, buf); err != nil {
					return err
				}
			}
			if _, err := dec.Token(); err != nil {
				return err
			}
			buf.WriteByte(']')
		default:
			return errors.New("telemetry: unexpected JSON delimiter")
		}
	case string:
		writeJSONString(buf, redactURLCredentials(t))
	case json.Number:
		buf.WriteString(t.String())
	case bool:
		if t {
			buf.WriteString("true")
		} else {
			buf.WriteString("false")
		}
	case nil:
		buf.WriteString("null")
	}
	return nil
}

func writeJSONString(buf *bytes.Buffer, s string) {
	encoded, _ := marshalJSON(s)
	buf.Write(encoded)
}

// RedactAndTruncate redacts v, serializes it to JSON and caps the result at maxBytes
// (Node redactAndTruncate; maxBytes <= 0 means no cap). A value that cannot be
// serialized becomes "null".
func RedactAndTruncate(v any, maxBytes int) (string, bool) {
	var serialized []byte
	raw, err := marshalJSON(v)
	if err == nil {
		serialized, err = RedactJSON(raw)
	}
	if err != nil {
		serialized = []byte("null")
	}
	return Truncate(string(serialized), maxBytes)
}

// Truncate caps serialized at maxBytes bytes, ending it with the truncation marker and
// never splitting a UTF-8 sequence; when maxBytes is smaller than the marker only a
// prefix of the marker is returned (Node redactAndTruncate's truncation step).
func Truncate(serialized string, maxBytes int) (string, bool) {
	if maxBytes <= 0 || len(serialized) <= maxBytes {
		return serialized, false
	}
	if maxBytes <= len(truncationMarker) {
		return truncationMarker[:maxBytes], true
	}
	cut := maxBytes - len(truncationMarker)
	if cut > len(serialized) {
		cut = len(serialized)
	}
	for cut > 0 && cut < len(serialized) && serialized[cut]&0xc0 == 0x80 {
		cut--
	}
	return serialized[:cut] + truncationMarker, true
}

// SafeStringify serializes v to JSON, or returns "[unserializable]" when it cannot be
// (Node safeStringify; a cyclic value is reported as unserializable).
func SafeStringify(v any) string {
	b, err := marshalJSON(v)
	if err != nil {
		return "[unserializable]"
	}
	return string(b)
}
