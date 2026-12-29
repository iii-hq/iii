// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The marker that an engine writes about itself for `iii ps`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// What an engine or SDK worker writes about itself.
#[derive(Debug, Serialize, Deserialize)]
pub struct Marker {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk: Option<String>,
    /// Milliseconds since the unix epoch.
    pub started_at: u64,
}

/// Where engines and SDK workers announce themselves.
pub fn run_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".iii").join("run"))
}

/// Removes this process's marker when dropped.
pub struct MarkerGuard(PathBuf);

impl Drop for MarkerGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Announces one listener of this engine. Best effort: a home directory that
/// cannot be written only makes the engine harder to find. One file per
/// listener, since an engine can serve several `iii-worker-manager`s.
pub fn announce_engine(url: &str) -> Option<MarkerGuard> {
    let dir = run_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let pid = std::process::id();
    let marker = Marker {
        pid,
        url: Some(url.to_string()),
        name: None,
        sdk: None,
        started_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default(),
    };
    let port = url_port(url).unwrap_or_default();
    let path = dir.join(format!("engine-{pid}-{port}.json"));
    std::fs::write(&path, serde_json::to_vec(&marker).ok()?).ok()?;
    Some(MarkerGuard(path))
}

/// The port that `url` names, or the default one of its scheme.
pub fn url_port(url: &str) -> Option<u16> {
    url::Url::parse(url).ok()?.port_or_known_default()
}
