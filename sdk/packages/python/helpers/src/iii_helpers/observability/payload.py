"""Payload redaction + truncation for invocation event capture."""

from __future__ import annotations

import json
import os
import re
from typing import Any, Optional

REDACTED_PLACEHOLDER = "[REDACTED]"
_TRUNCATION_MARKER = '..."[TRUNCATED]"'


def resolve_max_bytes_from_env() -> Optional[int]:
    raw = os.environ.get("III_TRACE_PAYLOAD_MAX_BYTES")
    if raw is None:
        return None
    trimmed = raw.strip()
    if not trimmed or trimmed.lower() == "unlimited":
        return None
    try:
        parsed = int(trimmed)
    except ValueError:
        return None
    if parsed <= 0:
        return None
    return parsed

_SENSITIVE_FRAGMENTS = (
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
)


def _is_sensitive_key(key: str) -> bool:
    lower = key.lower()
    if any(fragment in lower for fragment in _SENSITIVE_FRAGMENTS):
        return True
    # ``token`` alone is too common a substring; require whole-key or suffix match.
    return lower == "token" or lower.endswith("_token") or lower.endswith("-token")


# The engine's key rule (engine/src/workers/observability/redaction.rs), which every SDK
# applies to URL parameter names: a name stripped to ASCII letters and digits and
# lowercased is sensitive when it ends in ``token`` or contains one of these. Object keys
# keep the rule of ``_is_sensitive_key``.
_URL_PARAM_FRAGMENTS = (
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
)

# URL parameter names that carry a credential, lowercased and matched whole: those of
# signed URLs (S3 and R2 SigV2/SigV4, GCS, Azure SAS, CloudFront, the storage worker's
# local provider) and short password and auth names (``pwd``, ``pass``, Firebase's
# ``auth``), which as fragments would also catch ``passage`` or ``author``. The engine and
# every SDK carry the same list.
_SENSITIVE_URL_PARAMS = frozenset(
    (
        "token",
        "sig",
        "signature",
        "policy",
        "key-pair-id",
        "awsaccesskeyid",
        "x-amz-signature",
        "x-amz-credential",
        "x-amz-security-token",
        "x-goog-signature",
        "x-goog-credential",
        "pwd",
        "pass",
        "auth",
    )
)

# A chain of schemes (``https``, ``jdbc:postgresql``) and ``://``; ASCII letters only.
_URL_SCHEME = re.compile(r"[A-Za-z][A-Za-z0-9+.-]*(?::[A-Za-z][A-Za-z0-9+.-]*)*://")

_PERCENT_ESCAPE = re.compile(r"%([0-9A-Fa-f]{2})")

# What separates the pairs of a query, and of a fragment.
_QUERY_SEPARATOR = re.compile("&")
_FRAGMENT_SEPARATORS = re.compile("[&?#]")

# ASCII whitespace that may come before or after a URL in a string value.
_URL_SPACE = " \t\n\f\r"


def _is_sensitive_url_param(name: str) -> bool:
    """Whether the value of the URL parameter ``name`` is a credential.

    The name, percent-decoded (``to%6Ben`` is ``token``; one char per byte, and a ``%``
    that starts no escape is kept), is sensitive under the engine's key rule or is one of
    ``_SENSITIVE_URL_PARAMS``. Case is folded for ASCII letters only, so the Kelvin sign
    (U+212A), which ``str.lower`` turns into ``k``, never stands for one.
    """
    if "%" in name:
        name = _PERCENT_ESCAPE.sub(lambda match: chr(int(match.group(1), 16)), name)
    normalized = "".join(char for char in name if char.isascii() and char.isalnum()).lower()
    return (
        normalized.endswith("token")
        or any(fragment in normalized for fragment in _URL_PARAM_FRAGMENTS)
        or (name.isascii() and name.lower() in _SENSITIVE_URL_PARAMS)
    )


def _url_bounds(text: str) -> tuple[int, int]:
    """Where the URL in ``text`` starts and ends.

    Past leading ASCII whitespace and one ``<``, and before trailing ASCII whitespace or,
    after a ``<``, the last ``>``.
    """
    start = len(text) - len(text.lstrip(_URL_SPACE))
    end = len(text.rstrip(_URL_SPACE))
    if end < start:
        end = start
    if text.startswith("<", start):
        start += 1
        close = text.rfind(">", start, end)
        if close != -1:
            end = close
    return start, end


def _redact_url(text: str) -> str:
    """Replace the credentials in ``text`` with the placeholder when it is a URL.

    Past leading ASCII whitespace and one ``<`` (kept, like trailing whitespace and the
    closing ``>``), a URL starts with a chain of schemes and ``://`` or with ``//`` (both
    with an authority), or with a single ``/`` (a path, without one). The password of its
    userinfo goes, or the whole userinfo when it has no ``:`` (a token used as the user
    name); the authority runs to the first ``/``, ``?`` or ``#``, the userinfo to the last
    ``@`` in it. So does the value of every query or fragment parameter whose name is
    sensitive: the query runs from the first ``?`` before the first ``#`` to that ``#`` in
    ``&``-separated pairs, and the fragment, after the first ``#``, is read as
    ``name=value`` pairs separated by ``&``, ``?`` or ``#`` (``#access_token=…``,
    ``#/reset?token=…``, ``#/callback#access_token=…``). Everything else is kept as it is;
    empty and already redacted values are skipped.
    """
    url_start, url_end = _url_bounds(text)
    url = text[url_start:url_end]
    if url.startswith("//"):
        authority_start = 2
    elif url.startswith("/"):
        authority_start = -1
    else:
        scheme = _URL_SCHEME.match(url)
        if scheme is None:
            return text
        authority_start = scheme.end()
    secrets: list[tuple[int, int]] = []

    def secret(start: int, end: int) -> None:
        value = url[start:end]
        if value and value != REDACTED_PLACEHOLDER:
            secrets.append((url_start + start, url_start + end))

    def params(start: int, end: int, separators: re.Pattern[str]) -> None:
        param_start = start
        for param in separators.split(url[start:end]):
            name, equals, _ = param.partition("=")
            if equals and _is_sensitive_url_param(name):
                secret(param_start + len(name) + 1, param_start + len(param))
            param_start += len(param) + 1

    if authority_start != -1:
        authority_end = len(url)
        for i in range(authority_start, len(url)):
            if url[i] in "/?#":
                authority_end = i
                break
        at = url.rfind("@", authority_start, authority_end)
        if at != -1:
            colon = url.find(":", authority_start, at)
            secret(colon + 1 if colon != -1 else authority_start, at)
    hash_ = url.find("#")
    query_end = len(url) if hash_ == -1 else hash_
    question = url.find("?", 0, query_end)
    if question != -1:
        params(question + 1, query_end, _QUERY_SEPARATOR)
    if hash_ != -1:
        params(hash_ + 1, len(url), _FRAGMENT_SEPARATORS)
    if not secrets:
        return text
    out: list[str] = []
    copied = 0
    for start, end in secrets:
        out.append(text[copied:start])
        out.append(REDACTED_PLACEHOLDER)
        copied = end
    out.append(text[copied:])
    return "".join(out)


def redact(value: Any) -> Any:
    """Recursively redact values of sensitive keys. Returns a new value.

    String values that are URLs lose their credentials too: the password of the
    userinfo (the whole userinfo when it has no password) and the values of query and
    fragment parameters with a sensitive name, such as the signature of a presigned URL.

    Args:
        value: Value to redact; dicts, lists, and tuples are traversed recursively.
    """
    if isinstance(value, str):
        return _redact_url(value)
    if isinstance(value, dict):
        return {
            k: REDACTED_PLACEHOLDER if _is_sensitive_key(k) else redact(v)
            for k, v in value.items()
        }
    if isinstance(value, list):
        return [redact(item) for item in value]
    if isinstance(value, tuple):
        return tuple(redact(item) for item in value)
    return value


def _serialized_fallback(value: Any) -> str:
    """What ``json.dumps`` writes for a value it cannot serialize: its ``str()``.

    That string is made after ``redact`` ran, so it goes through the URL rule here; any
    other string comes back unchanged.
    """
    return _redact_url(str(value))


def redact_and_truncate(
    value: Any, max_bytes: Optional[int] = None
) -> tuple[str, bool]:
    """Redact then serialize to JSON, optionally capped at ``max_bytes``.

    A value JSON cannot represent is written as its ``str()``, which is redacted too, so
    an object whose string form is a URL loses its credentials like the string would.

    Args:
        value: Value to redact and serialize.
        max_bytes: Optional cap on the serialized byte length; unset, zero, or negative means no cap.
    """
    redacted = redact(value)
    try:
        serialized = json.dumps(redacted, default=_serialized_fallback, ensure_ascii=False)
    except (TypeError, ValueError):
        serialized = "null"

    if max_bytes is None or max_bytes <= 0:
        return serialized, False

    encoded = serialized.encode("utf-8")
    if len(encoded) <= max_bytes:
        return serialized, False

    marker_len = len(_TRUNCATION_MARKER.encode("utf-8"))
    if max_bytes <= marker_len:
        return _TRUNCATION_MARKER[:max_bytes], True

    cap = max_bytes - marker_len
    # Walk back to a UTF-8 boundary so we don't emit half-codepoints.
    cut = cap
    while cut > 0 and (encoded[cut] & 0xC0) == 0x80:
        cut -= 1
    truncated = encoded[:cut].decode("utf-8", errors="ignore") + _TRUNCATION_MARKER
    return truncated, True
