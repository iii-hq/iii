// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Which browser pages a worker listener admits.
//!
//! Browsers attach `Origin` to every WebSocket upgrade and let any page open
//! a socket to any address it can reach, loopback included: the same-origin
//! policy does not cover WebSockets. A listener with no `rbac` block trusts
//! whoever connects, so a page the user merely visits could register as a
//! worker and call every function. Native SDKs send no `Origin`, so refusing
//! upgrades that carry one, unless the origin is listed, costs them nothing.
//!
//! A listener with `rbac` is where browser workers are meant to connect
//! (`iii-browser-sdk`), and its auth function decides who gets in, so it
//! admits any origin unless `allowed_origins` narrows it.

use std::fmt;

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use super::{AppState, WorkerManagerConfig};

/// One entry of `allowed_origins`: `*`, `null`, or an `http`/`https` origin
/// such as `https://app.example.com` or `http://localhost:5173`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub enum AllowedOrigin {
    /// Every origin.
    Any,
    /// The opaque origin browsers send from sandboxed frames, `data:`
    /// documents and most `file:` pages.
    Null,
    /// A serialized origin: lowercase scheme and host, default port omitted.
    Exact(String),
}

impl TryFrom<String> for AllowedOrigin {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "*" => return Ok(Self::Any),
            "null" => return Ok(Self::Null),
            _ => {}
        }
        let invalid = |why: &str| {
            format!(
                "allowed_origins entry {value:?} {why}: use \"*\", \"null\" or an origin such as \"https://app.example.com\""
            )
        };
        let url = url::Url::parse(&value).map_err(|_| invalid("is not a URL"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid("is not http or https"));
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid("has more than a scheme, host and port"));
        }
        // `url` keeps a `*` in a host, as in `https://*.example.com`: no
        // browser sends one, so the entry would never match.
        if url.host_str().is_some_and(|host| host.contains('*')) {
            return Err(invalid("has a wildcard, which is not supported"));
        }
        Ok(Self::Exact(url.origin().ascii_serialization()))
    }
}

impl From<AllowedOrigin> for String {
    fn from(origin: AllowedOrigin) -> Self {
        origin.to_string()
    }
}

impl fmt::Display for AllowedOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str("*"),
            Self::Null => f.write_str("null"),
            Self::Exact(origin) => f.write_str(origin),
        }
    }
}

impl WorkerManagerConfig {
    /// Whether an upgrade carrying `origin` (the request's `Origin` header,
    /// if any) may connect to this listener.
    pub fn admits_origin(&self, origin: Option<&HeaderValue>) -> bool {
        let Some(origin) = origin else {
            return true;
        };
        let Some(allowed) = &self.allowed_origins else {
            return self.rbac.is_some();
        };
        // A header that is not visible ASCII matches no serialized origin.
        let Ok(origin) = origin.to_str() else {
            return allowed.contains(&AllowedOrigin::Any);
        };
        allowed.iter().any(|entry| match entry {
            AllowedOrigin::Any => true,
            AllowedOrigin::Null => origin == "null",
            AllowedOrigin::Exact(exact) => origin.eq_ignore_ascii_case(exact),
        })
    }
}

/// Refuses an upgrade whose `Origin` the listener does not admit, before any
/// route runs: the worker socket, `/otel` and channel sockets alike.
pub(super) async fn refuse_unlisted_origin(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let origin = request.headers().get(header::ORIGIN);
    if state.config.admits_origin(origin) {
        return next.run(request).await;
    }
    let peer = request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.to_string());
    tracing::warn!(
        origin = ?origin,
        peer = ?peer,
        path = %request.uri().path(),
        port = state.config.port,
        "refused a browser WebSocket upgrade: its Origin is not in this listener's allowed_origins"
    );
    (
        StatusCode::FORBIDDEN,
        "origin not allowed on this listener; list it in allowed_origins",
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(value: serde_json::Value) -> WorkerManagerConfig {
        serde_json::from_value(value).unwrap()
    }

    fn header(value: &str) -> HeaderValue {
        HeaderValue::from_str(value).unwrap()
    }

    #[test]
    fn a_listener_without_rbac_refuses_any_origin_by_default() {
        let config = config(json!({}));
        assert!(config.admits_origin(None));
        for origin in [
            "http://127.0.0.1:8000",
            "http://localhost:3000",
            "https://example.com",
            "null",
        ] {
            assert!(!config.admits_origin(Some(&header(origin))), "{origin}");
        }
    }

    #[test]
    fn a_listener_with_rbac_admits_any_origin_by_default() {
        let config = config(json!({ "rbac": {} }));
        assert!(config.admits_origin(None));
        assert!(config.admits_origin(Some(&header("https://example.com"))));
        assert!(config.admits_origin(Some(&header("null"))));
    }

    #[test]
    fn allowed_origins_admits_only_the_listed_origins() {
        for base in [json!({}), json!({ "rbac": {} })] {
            let mut value = base;
            value["allowed_origins"] = json!(["https://App.Example.com/", "http://localhost:5173"]);
            let config = config(value);
            assert!(config.admits_origin(None));
            assert!(config.admits_origin(Some(&header("https://app.example.com"))));
            assert!(config.admits_origin(Some(&header("http://localhost:5173"))));
            for origin in [
                "http://app.example.com",
                "https://app.example.com:8443",
                "https://evil.example.com",
                "http://localhost:5174",
                "null",
            ] {
                assert!(!config.admits_origin(Some(&header(origin))), "{origin}");
            }
        }
    }

    #[test]
    fn hosts_with_underscores_are_accepted() {
        let config = config(json!({ "allowed_origins": ["http://my_app:3000"] }));
        assert!(config.admits_origin(Some(&header("http://my_app:3000"))));
    }

    #[test]
    fn origins_match_without_regard_to_case() {
        let config = config(json!({ "allowed_origins": ["https://app.example.com"] }));
        assert!(config.admits_origin(Some(&header("HTTPS://APP.EXAMPLE.COM"))));
    }

    #[test]
    fn a_header_that_is_not_visible_ascii_matches_only_star() {
        let opaque = HeaderValue::from_bytes(b"https://caf\xc3\xa9.example").unwrap();
        let listed = config(json!({ "allowed_origins": ["https://xn--caf-dma.example"] }));
        assert!(!listed.admits_origin(Some(&opaque)));
        let any = config(json!({ "allowed_origins": ["*"] }));
        assert!(any.admits_origin(Some(&opaque)));
        let unset = config(json!({}));
        assert!(!unset.admits_origin(Some(&opaque)));
    }

    #[test]
    fn an_empty_list_refuses_every_origin_even_with_rbac() {
        let config = config(json!({ "rbac": {}, "allowed_origins": [] }));
        assert!(config.admits_origin(None));
        assert!(!config.admits_origin(Some(&header("https://example.com"))));
    }

    #[test]
    fn star_and_null_entries() {
        let any = config(json!({ "allowed_origins": ["*"] }));
        assert!(any.admits_origin(Some(&header("https://example.com"))));
        assert!(any.admits_origin(Some(&header("null"))));
        let null = config(json!({ "allowed_origins": ["null"] }));
        assert!(null.admits_origin(Some(&header("null"))));
        assert!(!null.admits_origin(Some(&header("https://example.com"))));
    }

    #[test]
    fn default_ports_are_normalized() {
        let config = config(json!({ "allowed_origins": ["https://example.com:443"] }));
        assert_eq!(
            config.allowed_origins.as_deref(),
            Some(&[AllowedOrigin::Exact("https://example.com".into())][..])
        );
        assert!(config.admits_origin(Some(&header("https://example.com"))));
    }

    #[test]
    fn invalid_entries_fail_to_load() {
        for entry in [
            "example.com",
            "ws://localhost:49134",
            "file:///tmp/page.html",
            "https://example.com/app",
            "https://example.com/?a=1",
            "https://user@example.com",
            "https://*.example.com",
            "",
        ] {
            let result = serde_json::from_value::<WorkerManagerConfig>(
                json!({ "allowed_origins": [entry] }),
            );
            assert!(result.is_err(), "{entry:?} must be refused");
        }
    }

    #[test]
    fn entries_serialize_as_written_origins() {
        let config = config(json!({ "allowed_origins": ["*", "null", "HTTP://LOCALHOST:80"] }));
        assert_eq!(
            serde_json::to_value(&config.allowed_origins).unwrap(),
            json!(["*", "null", "http://localhost"])
        );
    }
}
