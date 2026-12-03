// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud login`: iii cloud's device-code flow with platform `cli`. The person approves the code
//! at `<cloud>/device` while signed in to the console (2FA applies there).

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{CliError, session};

/// What one poll of `/auth/device/token` means.
#[derive(Debug, PartialEq)]
enum Poll {
    Approved,
    Pending,
    /// Ask again later: the cloud said slow down, or had a bad moment.
    SlowDown,
    Retry,
    Over(String),
}

fn classify(status: u16, body: &Value) -> Poll {
    let message = || {
        body["message"]
            .as_str()
            .unwrap_or("the sign-in ended")
            .to_string()
    };
    match (status, body["code"].as_str().unwrap_or_default()) {
        (200, _) => Poll::Approved,
        (429, _) => Poll::SlowDown,
        (_, "AUTHORIZATION_PENDING") => Poll::Pending,
        (_, "DEVICE_CODE_EXPIRED") => {
            Poll::Over("the sign-in code expired: run `iii cloud login` again".into())
        }
        (s, _) if s >= 500 => Poll::Retry,
        _ => Poll::Over(message()),
    }
}

/// An app session starts with `iiia_`: anything else on a 200 is not one, and is never saved.
fn session_token(body: &Value) -> Result<String, CliError> {
    body["token"]
        .as_str()
        .filter(|t| t.starts_with("iiia_"))
        .map(String::from)
        .ok_or_else(|| {
            CliError::failed("iii cloud did not send a session: run `iii cloud login` again")
        })
}

/// The session's name in the console's Sessions: the machine's hostname (shells do not export
/// `HOSTNAME`, so it is asked of the system).
fn device_name() -> String {
    #[cfg(unix)]
    let host = nix::unistd::gethostname()
        .ok()
        .and_then(|h| h.into_string().ok());
    #[cfg(not(unix))]
    let host = std::env::var("COMPUTERNAME").ok();
    let host = host
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| "this machine".into());
    format!("iii CLI on {host}")
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

/// A browser can be shown only on a desktop session, not over SSH.
fn has_desktop() -> bool {
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return false;
    }
    cfg!(any(target_os = "macos", target_os = "windows"))
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

pub async fn run(cloud_url: &str) -> Result<i32, CliError> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(CliError::usage(
            "iii cloud login needs a terminal: in CI set III_TOKEN to an API key (iii_…)",
        ));
    }
    super::engine_address(cloud_url)?;
    let path = session::path()?;
    let base = format!("{}/api/v1", cloud_url.trim_end_matches('/'));
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("iii/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("http client builds");
    let post = |route: &str, body: Value| {
        let request = http.post(format!("{base}{route}")).json(&body);
        let base = &base;
        async move {
            let response = request.send().await.map_err(|e| {
                CliError::failed(format!(
                    "cannot reach iii cloud at {base}: {} (check --cloud-url and your network)",
                    e.without_url()
                ))
            })?;
            let status = response.status().as_u16();
            Ok::<_, CliError>((
                status,
                response.json::<Value>().await.unwrap_or(Value::Null),
            ))
        }
    };

    let (status, started) = post(
        "/auth/device",
        json!({ "name": device_name(), "platform": "cli" }),
    )
    .await?;
    if status != 200 {
        return Err(CliError::failed(started["message"].as_str().map_or_else(
            || format!("iii cloud refused the sign-in ({status})"),
            String::from,
        )));
    }
    let text = |k: &str| started[k].as_str().unwrap_or_default().to_string();
    let (device_code, user_code, uri) = (
        text("device_code"),
        text("user_code"),
        text("verification_uri"),
    );
    let expires_in = started["expires_in"].as_u64().unwrap_or(600);
    let mut interval = started["interval"].as_u64().unwrap_or(5);

    println!("Open {uri} and enter the code {user_code}");
    println!(
        "Waiting for you to approve it (the code lasts {} minutes)...",
        expires_in / 60
    );
    if has_desktop() {
        let _ = open::that(&uri);
    }

    let deadline = Instant::now() + Duration::from_secs(expires_in);
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if Instant::now() > deadline {
            return Err(CliError::failed(
                "the sign-in code expired: run `iii cloud login` again",
            ));
        }
        // A network error is a bad moment, not the end: the code is still good.
        let Ok((status, body)) =
            post("/auth/device/token", json!({ "device_code": device_code })).await
        else {
            continue;
        };
        match classify(status, &body) {
            Poll::Approved => {
                let email = body["user"]["email"].as_str().map(String::from);
                session::save(
                    &path,
                    cloud_url,
                    session::Session {
                        token: session_token(&body)?,
                        expires_at: body["expires_at"].as_str().map(String::from),
                        email: email.clone(),
                    },
                )?;
                println!("Signed in as {}.", email.as_deref().unwrap_or("you"));
                return Ok(0);
            }
            Poll::Pending | Poll::Retry => {}
            Poll::SlowDown => interval += 5,
            Poll::Over(message) => return Err(CliError::failed(message)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_session_is_named_after_the_machine_without_hostname_in_the_env() {
        temp_env::with_var_unset("HOSTNAME", || {
            assert_ne!(device_name(), "iii CLI on this machine");
            assert!(device_name().starts_with("iii CLI on "));
        });
    }

    #[test]
    fn only_an_app_session_token_is_saved() {
        assert_eq!(
            session_token(&json!({"token": "iiia_x"})).unwrap(),
            "iiia_x"
        );
        for body in [json!({"token": "iii_key"}), json!({"token": ""}), json!({})] {
            let error = session_token(&body).unwrap_err();
            assert!(error.message.contains("iii cloud login"), "{body}");
        }
    }

    #[test]
    fn the_poll_answers_map_to_what_the_login_does_next() {
        assert_eq!(classify(200, &json!({"token": "iiia_x"})), Poll::Approved);
        assert_eq!(
            classify(400, &json!({"code": "AUTHORIZATION_PENDING"})),
            Poll::Pending
        );
        assert_eq!(classify(429, &Value::Null), Poll::SlowDown);
        assert_eq!(classify(503, &Value::Null), Poll::Retry);
        assert!(
            matches!(classify(400, &json!({"code": "DEVICE_CODE_EXPIRED"})), Poll::Over(m) if m.contains("iii cloud login"))
        );
        assert_eq!(
            classify(
                403,
                &json!({"code": "ACCOUNT_BLOCKED", "message": "Blocked."})
            ),
            Poll::Over("Blocked.".into())
        );
    }
}
