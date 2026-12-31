// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Signing in with GitHub Actions' OIDC token: in a job with `permissions: id-token: write` and
//! no `III_TOKEN`, the CLI asks GitHub for a token whose audience is the cloud's URL, and
//! exchanges it (`keys.github_oidc`, `POST /api/v1/api-key/github-oidc`) for a short-lived token
//! of the environment's GitHub Actions key, which a person created once in the console. The
//! repository holds no secret. Neither token is ever printed.

use std::time::Duration;

use serde_json::{Value, json};

use super::CliError;

/// What GitHub sets in a job that may ask for an OIDC token.
const REQUEST_URL: &str = "ACTIONS_ID_TOKEN_REQUEST_URL";
const REQUEST_TOKEN: &str = "ACTIONS_ID_TOKEN_REQUEST_TOKEN";

/// The token of the environment's GitHub Actions key, or `None` outside a job that may ask GitHub
/// for one. `environment` (`--env`) picks one when several environments trust the same branch.
pub async fn exchange(
    cloud_url: &str,
    environment: Option<&str>,
    var: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, CliError> {
    let (Some(request_url), Some(request_token)) = (var(REQUEST_URL), var(REQUEST_TOKEN)) else {
        return Ok(None);
    };
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .user_agent(concat!("iii/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| CliError::failed(format!("cannot ask GitHub for its OIDC token: {e}")))?;

    // GitHub's token for this cloud: its audience is the cloud's URL, which iii cloud checks.
    let mut url = url::Url::parse(&request_url).map_err(|_| {
        CliError::failed(format!(
            "{REQUEST_URL} is not a URL: GitHub sets it in a job"
        ))
    })?;
    url.query_pairs_mut().append_pair("audience", cloud_url);
    let answer = http
        .get(url)
        .bearer_auth(request_token)
        .send()
        .await
        .map_err(|e| CliError::failed(format!("cannot ask GitHub for its OIDC token: {e}")))?;
    if !answer.status().is_success() {
        return Err(CliError::failed(format!(
            "GitHub did not give an OIDC token (HTTP {}): check that the job has `permissions: id-token: write`",
            answer.status().as_u16()
        )));
    }
    let github: Value = answer.json().await.unwrap_or(Value::Null);
    let Some(github_token) = github["value"].as_str() else {
        return Err(CliError::failed(
            "GitHub's answer has no OIDC token: run the job again",
        ));
    };

    let mut body = json!({ "token": github_token });
    if let Some(environment) = environment {
        body["environment"] = json!(environment);
    }
    let answer = http
        .post(format!("{cloud_url}/api/v1/api-key/github-oidc"))
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            CliError::failed(format!(
                "cannot reach iii cloud at {cloud_url} to sign in with GitHub's OIDC token: {e}"
            ))
        })?;
    let status = answer.status().as_u16();
    let answer: Value = answer.json().await.unwrap_or(Value::Null);
    if (200..300).contains(&status) {
        return answer["token"]
            .as_str()
            .filter(|t| t.starts_with("iii_"))
            .map(|t| Some(t.to_owned()))
            .ok_or_else(|| {
                CliError::failed(
                    "iii cloud took GitHub's OIDC token but sent no key token: check --cloud-url",
                )
            });
    }
    Err(refusal(status, &answer))
}

/// iii cloud's refusal: exit 2 for a token it did not accept (401), no environment that trusts
/// it (403), or several (409, `--env` picks one); 1 for the rest.
fn refusal(status: u16, body: &Value) -> CliError {
    let text = |key: &str| body[key].as_str().filter(|s| !s.is_empty());
    let message = match (text("message"), text("fix")) {
        (Some(message), Some(fix)) => format!("{message} {fix}"),
        (Some(message), None) => message.to_owned(),
        _ => format!(
            "iii cloud did not take GitHub's OIDC token (HTTP {status}): check --cloud-url, it is the address of iii cloud"
        ),
    };
    match status {
        401 | 403 | 409 => CliError::usage(message),
        _ => CliError::failed(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Query, State};
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// GitHub's token endpoint and iii cloud's exchange, on one local server: what each was sent.
    async fn serve(cloud: (u16, Value)) -> (String, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                "/token",
                get(
                    |State(seen): State<Arc<Mutex<Vec<Value>>>>,
                     Query(query): Query<HashMap<String, String>>,
                     headers: HeaderMap| async move {
                        seen.lock().unwrap().push(json!({
                            "audience": query.get("audience"),
                            "api-version": query.get("api-version"),
                            "authorization": headers["authorization"].to_str().unwrap(),
                        }));
                        Json(json!({ "value": "github.jwt.value" }))
                    },
                ),
            )
            .route(
                "/api/v1/api-key/github-oidc",
                post(
                    move |State(seen): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| {
                        let cloud = cloud.clone();
                        async move {
                            seen.lock().unwrap().push(body);
                            (
                                axum::http::StatusCode::from_u16(cloud.0).unwrap(),
                                Json(cloud.1),
                            )
                        }
                    },
                ),
            )
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, seen)
    }

    fn github(base: &str) -> impl Fn(&str) -> Option<String> {
        let url = format!("{base}/token?api-version=2.0");
        move |name| match name {
            REQUEST_URL => Some(url.clone()),
            REQUEST_TOKEN => Some("request-token".to_owned()),
            _ => None,
        }
    }

    #[tokio::test]
    async fn outside_a_job_that_may_ask_github_there_is_no_token() {
        assert_eq!(
            exchange("https://cloud.iii.dev", None, &|_| None).await,
            Ok(None)
        );
        // Without the id-token permission GitHub sets neither variable; one alone is not enough.
        let only_url = |name: &str| (name == REQUEST_URL).then(|| "https://x".to_owned());
        assert_eq!(
            exchange("https://cloud.iii.dev", None, &only_url).await,
            Ok(None)
        );
    }

    #[tokio::test]
    async fn githubs_token_for_this_cloud_becomes_a_key_token() {
        let (base, seen) = serve((
            201,
            json!({"token": "iii_0123456789abcdef_minted", "expires_at": "2026-12-04T18:00:00Z"}),
        ))
        .await;
        let token = exchange(&base, Some("production"), &github(&base))
            .await
            .unwrap();
        assert_eq!(token.as_deref(), Some("iii_0123456789abcdef_minted"));
        let seen = seen.lock().unwrap();
        // GitHub was asked for a token whose audience is this cloud, with the job's request token.
        assert_eq!(seen[0]["audience"], json!(base));
        assert_eq!(seen[0]["api-version"], "2.0");
        assert_eq!(seen[0]["authorization"], "Bearer request-token");
        // iii cloud got GitHub's token and the environment asked for.
        assert_eq!(
            seen[1],
            json!({"token": "github.jwt.value", "environment": "production"})
        );
    }

    #[tokio::test]
    async fn no_trusting_environment_or_several_are_usage_errors_with_iii_clouds_words() {
        for (status, code) in [(401, 2), (403, 2), (409, 2), (503, 1)] {
            let (base, _) = serve((
                status,
                json!({"code": "X", "message": "No environment trusts it.", "fix": "Create the key."}),
            ))
            .await;
            let error = exchange(&base, None, &github(&base)).await.unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (code, "No environment trusts it. Create the key."),
                "{status}"
            );
            // Neither token is in the message.
            assert!(!error.message.contains("jwt") && !error.message.contains("request-token"));
        }
    }
}
