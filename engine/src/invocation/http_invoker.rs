// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use reqwest::{Client, Method};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    invocation::{
        method::{HttpAuth, HttpMethod},
        signature::sign_request,
        url_validator::{SecurityError, UrlValidator, UrlValidatorConfig},
    },
    protocol::ErrorBody,
};

/// Treat any HTTP response below 400 as a successful invocation.
///
/// Matches the observability rule: 1xx/2xx/3xx are not errors; only responses
/// with status >= 400 (4xx client errors, 5xx server errors) are failures.
/// `reqwest::StatusCode::is_success` would reject 3xx, so we compare on the
/// numeric code instead.
fn is_non_error_status(status: reqwest::StatusCode) -> bool {
    status.as_u16() < 400
}

/// Format a reqwest error including the full cause chain for actionable messages.
fn format_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error;
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        msg.push_str(": ");
        msg.push_str(&cause.to_string());
        source = cause.source();
    }
    msg
}

pub struct HttpEndpointParams<'a> {
    pub url: &'a str,
    pub method: &'a HttpMethod,
    pub timeout_ms: &'a Option<u64>,
    pub headers: &'a HashMap<String, String>,
    pub auth: &'a Option<HttpAuth>,
}

pub struct HttpInvokerConfig {
    pub url_validator: UrlValidatorConfig,
    pub default_timeout_ms: u64,
    pub pool_max_idle_per_host: usize,
    pub client_timeout_secs: u64,
}

impl Default for HttpInvokerConfig {
    fn default() -> Self {
        Self {
            url_validator: UrlValidatorConfig::default(),
            default_timeout_ms: 30000,
            pool_max_idle_per_host: 50,
            client_timeout_secs: 60,
        }
    }
}

pub struct HttpInvoker {
    client: Client,
    url_validator: UrlValidator,
    default_timeout_ms: u64,
}

impl HttpInvoker {
    pub fn new(config: HttpInvokerConfig) -> Result<Self, SecurityError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(config.client_timeout_secs))
            .pool_max_idle_per_host(config.pool_max_idle_per_host)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| SecurityError::InvalidUrl)?;
        let url_validator = UrlValidator::new(config.url_validator)?;
        Ok(Self {
            client,
            url_validator,
            default_timeout_ms: config.default_timeout_ms,
        })
    }

    pub fn url_validator(&self) -> &UrlValidator {
        &self.url_validator
    }

    fn build_base_request(
        &self,
        endpoint: &HttpEndpointParams,
        function_path: &str,
        invocation_id: &str,
        timestamp: u64,
        body: impl Into<reqwest::Body>,
    ) -> reqwest::RequestBuilder {
        let timeout = endpoint.timeout_ms.unwrap_or(self.default_timeout_ms);

        let mut request = self
            .client
            .request(http_method_to_reqwest(endpoint.method), endpoint.url)
            .timeout(Duration::from_millis(timeout))
            .header("Content-Type", "application/json")
            .header("x-iii-Function-Path", function_path)
            .header("x-iii-Invocation-ID", invocation_id)
            .header("x-iii-Timestamp", timestamp.to_string());

        for (key, value) in endpoint.headers {
            request = request.header(key, value);
        }

        request.body(body)
    }

    fn apply_auth(
        &self,
        request: reqwest::RequestBuilder,
        auth: &Option<HttpAuth>,
        body: &[u8],
        timestamp: u64,
    ) -> reqwest::RequestBuilder {
        match auth {
            Some(HttpAuth::Hmac { secret }) => {
                let signature = sign_request(body, secret, timestamp);
                request.header("x-iii-Signature", signature)
            }
            Some(HttpAuth::Bearer { token }) => request.bearer_auth(token),
            Some(HttpAuth::ApiKey { header, value }) => request.header(header, value),
            None => request,
        }
    }

    fn parse_error_response(status: reqwest::StatusCode, bytes: &[u8]) -> ErrorBody {
        let error_json: Option<Value> = serde_json::from_slice(bytes).ok();
        if let Some(mut error_json) = error_json
            && let Some(error_obj) = error_json.get_mut("error")
        {
            let code = error_obj
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("http_error")
                .to_string();
            let message = error_obj
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("HTTP request failed")
                .to_string();
            return ErrorBody {
                code,
                message,
                stacktrace: None,
                details: error_obj.get_mut("details").and_then(|v| match v.take() {
                    Value::Object(map) => Some(Box::new(map)),
                    _ => None,
                }),
            };
        }

        ErrorBody {
            code: "http_error".into(),
            message: format!("HTTP {}", status),
            stacktrace: None,
            details: None,
        }
    }

    /// Computes a timestamp and serializes the payload to bytes.
    fn prepare_request(&self, data: &Value) -> Result<(u64, Vec<u8>), ErrorBody> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| ErrorBody {
                code: "timestamp_error".into(),
                message: err.to_string(),
                stacktrace: None,
                details: None,
            })?
            .as_secs();

        let body = serde_json::to_vec(data).map_err(|err| ErrorBody {
            code: "serialization_error".into(),
            message: err.to_string(),
            stacktrace: None,
            details: None,
        })?;

        Ok((timestamp, body))
    }

    async fn validate_url(&self, url: &str) -> Result<(), ErrorBody> {
        self.url_validator
            .validate(url)
            .await
            .map_err(|e| ErrorBody {
                code: "url_validation_failed".into(),
                message: e.to_string(),
                stacktrace: None,
                details: None,
            })
    }

    pub async fn invoke_http(
        &self,
        function_path: &str,
        endpoint: &HttpEndpointParams<'_>,
        invocation_id: Uuid,
        data: Value,
        caller_function: Option<&str>,
        trace_id: Option<&str>,
    ) -> Result<Option<Value>, ErrorBody> {
        self.validate_url(endpoint.url).await?;
        let (timestamp, body) = self.prepare_request(&data)?;
        // The request needs only its body: the input is let go before the
        // call waits, and the body is held once, at its length, by the
        // request and the signature alike.
        drop(data);
        let body = Bytes::from(body.into_boxed_slice());

        let mut request = self.build_base_request(
            endpoint,
            function_path,
            &invocation_id.to_string(),
            timestamp,
            body.clone(),
        );

        if let Some(caller) = caller_function {
            request = request.header("x-iii-Caller-Function", caller);
        }
        if let Some(trace) = trace_id {
            request = request.header("x-iii-Trace-ID", trace);
        }

        request = self.apply_auth(request, endpoint.auth, &body, timestamp);

        let response = request.send().await.map_err(|err| ErrorBody {
            code: "http_request_failed".into(),
            message: format_reqwest_error(&err),
            stacktrace: None,
            details: None,
        })?;

        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| ErrorBody {
            code: "http_response_failed".into(),
            message: format_reqwest_error(&err),
            stacktrace: None,
            details: None,
        })?;

        if status.is_success() {
            // 2xx: a function result is expected to be JSON (or empty). A
            // malformed body here is a genuine contract violation, so it stays
            // an error.
            if bytes.is_empty() {
                return Ok(None);
            }
            let result: Value = serde_json::from_slice(&bytes).map_err(|err| ErrorBody {
                code: "invalid_response".into(),
                message: err.to_string(),
                stacktrace: None,
                details: None,
            })?;
            return Ok(Some(result));
        }

        if is_non_error_status(status) {
            // 1xx/3xx: not an error and not a function result (e.g. a redirect
            // carrying an HTML body). Treat it as a result-less success rather
            // than failing on a non-JSON body. Surface a JSON body if present.
            return Ok(serde_json::from_slice::<Value>(&bytes).ok());
        }

        Err(Self::parse_error_response(status, &bytes))
    }
}

// Invoker trait is no longer needed for the new design
// HTTP functions use handler wrappers instead

fn http_method_to_reqwest(method: &HttpMethod) -> Method {
    match method {
        HttpMethod::Get => Method::GET,
        HttpMethod::Post => Method::POST,
        HttpMethod::Put => Method::PUT,
        HttpMethod::Patch => Method::PATCH,
        HttpMethod::Delete => Method::DELETE,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use axum::{
        Json, Router,
        body::Bytes,
        extract::State,
        http::{HeaderMap, Method as AxumMethod, StatusCode},
        routing::any,
    };
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn is_non_error_status_treats_below_400_as_success() {
        // Anything < 400 (1xx, 2xx, 3xx) is a successful invocation, not an error.
        for code in [100u16, 200, 201, 204, 301, 302, 304, 307, 308, 399] {
            assert!(
                is_non_error_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "status {code} should be treated as success"
            );
        }
        // >= 400 stays an error.
        for code in [400u16, 404, 422, 500, 502, 503] {
            assert!(
                !is_non_error_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "status {code} should be treated as error"
            );
        }
    }

    #[derive(Clone, Default)]
    struct RequestCapture {
        headers: Arc<Mutex<HashMap<String, String>>>,
        body: Arc<Mutex<Option<Value>>>,
        method: Arc<Mutex<Option<String>>>,
    }

    fn permissive_invoker() -> HttpInvoker {
        HttpInvoker::new(HttpInvokerConfig {
            url_validator: UrlValidatorConfig {
                require_https: false,
                block_private_ips: false,
                allowlist: vec!["*".to_string()],
            },
            ..HttpInvokerConfig::default()
        })
        .expect("create permissive invoker")
    }

    fn store_request(
        capture: &RequestCapture,
        method: AxumMethod,
        headers: HeaderMap,
        body: Bytes,
    ) {
        let mut header_map = HashMap::new();
        for (name, value) in &headers {
            header_map.insert(
                name.as_str().to_string(),
                value.to_str().unwrap_or_default().to_string(),
            );
        }

        *capture.method.lock().expect("lock method") = Some(method.to_string());
        *capture.headers.lock().expect("lock headers") = header_map;
        *capture.body.lock().expect("lock body") = Some(if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).expect("request body should be valid json")
        });
    }

    async fn success_handler(
        State(capture): State<RequestCapture>,
        method: AxumMethod,
        headers: HeaderMap,
        body: Bytes,
    ) -> (StatusCode, Json<Value>) {
        store_request(&capture, method, headers, body);
        (StatusCode::OK, Json(json!({ "ok": true })))
    }

    async fn empty_handler() -> StatusCode {
        StatusCode::NO_CONTENT
    }

    async fn invalid_handler() -> &'static str {
        "not-json"
    }

    async fn error_json_handler() -> (StatusCode, Json<Value>) {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "code": "upstream_failure",
                    "message": "gateway failed"
                }
            })),
        )
    }

    async fn error_plain_handler() -> (StatusCode, &'static str) {
        (StatusCode::BAD_REQUEST, "bad request")
    }

    async fn redirect_html_handler() -> (StatusCode, &'static str) {
        // 3xx (< 400) with a non-JSON body — must be treated as a result-less
        // success, not an `invalid_response` error.
        (StatusCode::FOUND, "<html>redirecting</html>")
    }

    async fn webhook_handler(
        State(capture): State<RequestCapture>,
        method: AxumMethod,
        headers: HeaderMap,
        body: Bytes,
    ) -> StatusCode {
        store_request(&capture, method, headers, body);
        StatusCode::ACCEPTED
    }

    async fn spawn_server(capture: RequestCapture) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("resolve local addr");
        let app = Router::new()
            .route("/success", any(success_handler))
            .route("/empty", any(empty_handler))
            .route("/invalid", any(invalid_handler))
            .route("/error-json", any(error_json_handler))
            .route("/error-plain", any(error_plain_handler))
            .route("/redirect-html", any(redirect_html_handler))
            .route("/webhook", any(webhook_handler))
            .with_state(capture);

        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test app");
        });

        format!("http://{addr}")
    }

    #[test]
    fn http_method_to_reqwest_maps_all_variants() {
        assert_eq!(http_method_to_reqwest(&HttpMethod::Get), Method::GET);
        assert_eq!(http_method_to_reqwest(&HttpMethod::Post), Method::POST);
        assert_eq!(http_method_to_reqwest(&HttpMethod::Put), Method::PUT);
        assert_eq!(http_method_to_reqwest(&HttpMethod::Patch), Method::PATCH);
        assert_eq!(http_method_to_reqwest(&HttpMethod::Delete), Method::DELETE);
    }

    #[test]
    fn build_base_request_and_apply_auth_set_expected_headers() {
        let invoker = permissive_invoker();
        let url = "https://example.com/endpoint";
        let method = HttpMethod::Post;
        let timeout_ms = Some(1234);
        let mut headers = HashMap::new();
        headers.insert("x-extra".to_string(), "value".to_string());
        let no_auth = None;
        let endpoint = HttpEndpointParams {
            url,
            method: &method,
            timeout_ms: &timeout_ms,
            headers: &headers,
            auth: &no_auth,
        };
        let payload = br#"{"hello":"world"}"#.to_vec();
        let timestamp = 1_700_000_000;

        let base = invoker
            .build_base_request(&endpoint, "svc.echo", "inv-1", timestamp, payload.clone())
            .build()
            .expect("build base request");
        assert_eq!(base.method(), Method::POST);
        assert_eq!(base.url().as_str(), url);
        assert_eq!(
            base.headers()
                .get("x-iii-Function-Path")
                .expect("function path header"),
            "svc.echo"
        );
        assert_eq!(
            base.headers()
                .get("x-iii-Invocation-ID")
                .expect("invocation header"),
            "inv-1"
        );
        assert_eq!(
            base.headers()
                .get("x-iii-Timestamp")
                .expect("timestamp header"),
            timestamp.to_string().as_str()
        );
        assert_eq!(
            base.headers().get("x-extra").expect("custom header"),
            "value"
        );

        let hmac_request = invoker
            .apply_auth(
                invoker.build_base_request(
                    &endpoint,
                    "svc.echo",
                    "inv-1",
                    timestamp,
                    payload.clone(),
                ),
                &Some(HttpAuth::Hmac {
                    secret: "secret".to_string(),
                }),
                &payload,
                timestamp,
            )
            .build()
            .expect("build hmac request");
        assert_eq!(
            hmac_request
                .headers()
                .get("x-iii-Signature")
                .expect("signature header"),
            sign_request(&payload, "secret", timestamp).as_str()
        );

        let bearer_request = invoker
            .apply_auth(
                invoker.build_base_request(
                    &endpoint,
                    "svc.echo",
                    "inv-1",
                    timestamp,
                    payload.clone(),
                ),
                &Some(HttpAuth::Bearer {
                    token: "token-123".to_string(),
                }),
                &payload,
                timestamp,
            )
            .build()
            .expect("build bearer request");
        assert_eq!(
            bearer_request
                .headers()
                .get("authorization")
                .expect("authorization header"),
            "Bearer token-123"
        );

        let api_key_request = invoker
            .apply_auth(
                invoker.build_base_request(
                    &endpoint,
                    "svc.echo",
                    "inv-1",
                    timestamp,
                    payload.clone(),
                ),
                &Some(HttpAuth::ApiKey {
                    header: "x-api-key".to_string(),
                    value: "key-123".to_string(),
                }),
                &payload,
                timestamp,
            )
            .build()
            .expect("build api key request");
        assert_eq!(
            api_key_request
                .headers()
                .get("x-api-key")
                .expect("api key header"),
            "key-123"
        );
    }

    #[test]
    fn http_error_details_preserve_only_supplied_objects() {
        for details in [
            None,
            Some(json!({})),
            Some(json!({"fields": ["one", "two"]})),
            Some(json!(null)),
            Some(json!([1])),
        ] {
            let mut body = json!({"error": {"code": "LEAF_ERROR", "message": "failed"}});
            if let Some(value) = &details {
                body["error"]["details"] = value.clone();
            }
            let result = HttpInvoker::parse_error_response(
                reqwest::StatusCode::BAD_GATEWAY,
                &serde_json::to_vec(&body).unwrap(),
            );
            assert_eq!(result.code, "LEAF_ERROR");
            assert_eq!(result.message, "failed");
            assert_eq!(
                result.details.as_deref(),
                details.as_ref().and_then(Value::as_object)
            );
        }
    }

    #[test]
    fn parse_error_response_uses_structured_error_and_fallbacks() {
        let structured = HttpInvoker::parse_error_response(
            reqwest::StatusCode::BAD_GATEWAY,
            br#"{"error":{"code":"upstream_failure","message":"gateway failed"}}"#,
        );
        assert_eq!(structured.code, "upstream_failure");
        assert_eq!(structured.message, "gateway failed");

        let missing_fields =
            HttpInvoker::parse_error_response(reqwest::StatusCode::BAD_REQUEST, br#"{"error":{}}"#);
        assert_eq!(missing_fields.code, "http_error");
        assert_eq!(missing_fields.message, "HTTP request failed");

        let fallback =
            HttpInvoker::parse_error_response(reqwest::StatusCode::INTERNAL_SERVER_ERROR, b"oops");
        assert_eq!(fallback.code, "http_error");
        assert_eq!(fallback.message, "HTTP 500 Internal Server Error");
    }

    #[test]
    fn prepare_request_serializes_payload_with_recent_timestamp() {
        let invoker = permissive_invoker();
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("current time should be after epoch")
            .as_secs();
        let (timestamp, body) = invoker
            .prepare_request(&json!({ "hello": "world" }))
            .expect("prepare request");
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("current time should be after epoch")
            .as_secs();

        assert!(timestamp >= before);
        assert!(timestamp <= after);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).expect("deserialize request body"),
            json!({ "hello": "world" })
        );
    }

    #[tokio::test]
    async fn validate_url_and_invoke_http_cover_success_none_invalid_and_error_paths() {
        let capture = RequestCapture::default();
        let base_url = spawn_server(capture.clone()).await;
        let invoker = permissive_invoker();
        let success_url = format!("{base_url}/success");
        let empty_url = format!("{base_url}/empty");
        let invalid_url = format!("{base_url}/invalid");
        let error_url = format!("{base_url}/error-json");

        invoker
            .validate_url(&success_url)
            .await
            .expect("permissive validator should allow local url");

        let strict_invoker =
            HttpInvoker::new(HttpInvokerConfig::default()).expect("strict invoker");
        let validation_error = strict_invoker
            .validate_url(&success_url)
            .await
            .expect_err("strict validator should reject http localhost");
        assert_eq!(validation_error.code, "url_validation_failed");

        let method = HttpMethod::Post;
        let timeout_ms = Some(500);
        let mut headers = HashMap::new();
        headers.insert("x-extra".to_string(), "value".to_string());
        let auth = Some(HttpAuth::Bearer {
            token: "token-123".to_string(),
        });
        let success_endpoint = HttpEndpointParams {
            url: &success_url,
            method: &method,
            timeout_ms: &timeout_ms,
            headers: &headers,
            auth: &auth,
        };

        let success = invoker
            .invoke_http(
                "svc.echo",
                &success_endpoint,
                Uuid::nil(),
                json!({ "hello": "world" }),
                Some("caller.fn"),
                Some("trace-123"),
            )
            .await
            .expect("invoke success");
        assert_eq!(success, Some(json!({ "ok": true })));

        let captured_headers = capture.headers.lock().expect("lock headers").clone();
        assert_eq!(
            captured_headers
                .get("authorization")
                .expect("authorization header"),
            "Bearer token-123"
        );
        assert_eq!(
            captured_headers
                .get("x-iii-caller-function")
                .expect("caller function header"),
            "caller.fn"
        );
        assert_eq!(
            captured_headers
                .get("x-iii-trace-id")
                .expect("trace header"),
            "trace-123"
        );
        assert_eq!(
            capture.body.lock().expect("lock body").clone(),
            Some(json!({ "hello": "world" }))
        );

        let no_auth = None;
        let empty_headers = HashMap::new();
        let empty_timeout = None;
        let empty_endpoint = HttpEndpointParams {
            url: &empty_url,
            method: &HttpMethod::Get,
            timeout_ms: &empty_timeout,
            headers: &empty_headers,
            auth: &no_auth,
        };
        let empty = invoker
            .invoke_http(
                "svc.empty",
                &empty_endpoint,
                Uuid::nil(),
                json!({}),
                None,
                None,
            )
            .await
            .expect("empty body should return none");
        assert_eq!(empty, None);

        let invalid_headers = HashMap::new();
        let invalid_timeout = None;
        let invalid_endpoint = HttpEndpointParams {
            url: &invalid_url,
            method: &HttpMethod::Get,
            timeout_ms: &invalid_timeout,
            headers: &invalid_headers,
            auth: &no_auth,
        };
        let invalid = invoker
            .invoke_http(
                "svc.invalid",
                &invalid_endpoint,
                Uuid::nil(),
                json!({}),
                None,
                None,
            )
            .await
            .expect_err("invalid json should fail");
        assert_eq!(invalid.code, "invalid_response");

        let error_headers = HashMap::new();
        let error_timeout = None;
        let error_endpoint = HttpEndpointParams {
            url: &error_url,
            method: &HttpMethod::Get,
            timeout_ms: &error_timeout,
            headers: &error_headers,
            auth: &no_auth,
        };
        let error = invoker
            .invoke_http(
                "svc.error",
                &error_endpoint,
                Uuid::nil(),
                json!({}),
                None,
                None,
            )
            .await
            .expect_err("error response should fail");
        assert_eq!(error.code, "upstream_failure");
        assert_eq!(error.message, "gateway failed");
    }

    #[tokio::test]
    async fn invoke_http_treats_redirect_with_non_json_body_as_non_error() {
        // Regression: a 3xx (< 400) response carrying a non-JSON body (e.g. an
        // HTML redirect page) must be a result-less success, not an
        // `invalid_response` error that would surface as an error trace.
        let capture = RequestCapture::default();
        let base_url = spawn_server(capture).await;
        let invoker = permissive_invoker();
        let url = format!("{base_url}/redirect-html");
        let timeout: Option<u64> = None;
        let headers = HashMap::new();
        let auth = None;
        let endpoint = HttpEndpointParams {
            url: &url,
            method: &HttpMethod::Get,
            timeout_ms: &timeout,
            headers: &headers,
            auth: &auth,
        };

        let result = invoker
            .invoke_http(
                "svc.redirect",
                &endpoint,
                Uuid::nil(),
                json!({}),
                None,
                None,
            )
            .await
            .expect("3xx with non-JSON body should be a result-less success, not an error");

        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn invoke_http_signs_hmac_requests() {
        let capture = RequestCapture::default();
        let base_url = spawn_server(capture.clone()).await;
        let invoker = permissive_invoker();
        let auth = Some(HttpAuth::Hmac {
            secret: "top-secret".to_string(),
        });
        let timeout_ms = Some(700);
        let headers = HashMap::new();
        let payload = json!({ "event": "created" });
        let expected_body = serde_json::to_vec(&payload).expect("serialize payload");
        let webhook_url = format!("{base_url}/webhook");
        let endpoint = HttpEndpointParams {
            url: &webhook_url,
            method: &HttpMethod::Post,
            timeout_ms: &timeout_ms,
            headers: &headers,
            auth: &auth,
        };

        let result = invoker
            .invoke_http(
                "svc.webhook",
                &endpoint,
                Uuid::nil(),
                payload.clone(),
                None,
                Some("trace-1"),
            )
            .await
            .expect("invoke webhook");
        assert_eq!(result, None);

        let headers = capture.headers.lock().expect("lock headers").clone();
        let timestamp = headers
            .get("x-iii-timestamp")
            .expect("timestamp header")
            .parse::<u64>()
            .expect("timestamp should parse");
        assert_eq!(
            headers.get("x-iii-function-path"),
            Some(&"svc.webhook".to_string())
        );
        assert_eq!(headers.get("x-iii-trace-id"), Some(&"trace-1".to_string()));
        assert_eq!(
            headers.get("x-iii-signature"),
            Some(&sign_request(&expected_body, "top-secret", timestamp))
        );
        assert_eq!(
            capture.body.lock().expect("lock body").clone(),
            Some(payload)
        );
    }

    /// The request carries the input's JSON text byte for byte, at its
    /// length, though the invoker lets the input go before it waits.
    #[tokio::test]
    async fn invoke_http_sends_the_input_text_unchanged() {
        // The `content-length` header and the body of the one request.
        type Received = Option<(Option<String>, Bytes)>;
        let received: Arc<Mutex<Received>> = Arc::default();
        let sink = received.clone();
        let app = Router::new().route(
            "/raw",
            any(move |headers: HeaderMap, body: Bytes| {
                let sink = sink.clone();
                async move {
                    let length = headers
                        .get("content-length")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    *sink.lock().expect("lock body") = Some((length, body));
                    StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/raw", listener.local_addr().expect("addr"));
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        // Large enough that encoding grows its buffer past the text's length.
        let payload = json!({
            "items": (0..500)
                .map(|i| json!({ "id": i, "name": format!("item-{i}") }))
                .collect::<Vec<_>>(),
        });
        let expected = serde_json::to_vec(&payload).expect("serialize payload");
        let timeout_ms = Some(5_000);
        let headers = HashMap::new();
        let auth = None;
        let endpoint = HttpEndpointParams {
            url: &url,
            method: &HttpMethod::Post,
            timeout_ms: &timeout_ms,
            headers: &headers,
            auth: &auth,
        };

        let result = permissive_invoker()
            .invoke_http("svc.raw", &endpoint, Uuid::nil(), payload, None, None)
            .await
            .expect("invoke");
        assert_eq!(result, None);

        let (length, body) = received
            .lock()
            .expect("lock body")
            .take()
            .expect("one request");
        assert_eq!(length, Some(expected.len().to_string()));
        assert_eq!(&body[..], &expected[..]);
    }

    #[tokio::test]
    async fn invoke_http_propagates_plain_http_errors() {
        let capture = RequestCapture::default();
        let base_url = spawn_server(capture).await;
        let invoker = permissive_invoker();
        let no_auth = None;
        let timeout_ms = None;
        let headers = HashMap::new();
        let error_url = format!("{base_url}/error-plain");
        let endpoint = HttpEndpointParams {
            url: &error_url,
            method: &HttpMethod::Post,
            timeout_ms: &timeout_ms,
            headers: &headers,
            auth: &no_auth,
        };

        let error = invoker
            .invoke_http("svc.webhook", &endpoint, Uuid::nil(), json!({}), None, None)
            .await
            .expect_err("plain error response should fail");
        assert_eq!(error.code, "http_error");
        assert_eq!(error.message, "HTTP 400 Bad Request");
    }
}
