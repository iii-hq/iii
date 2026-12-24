//! Proofs (iii fx): what a function says of itself, so that anyone can check it.
//!
//! `iii call fx::prove path=<worker>` translates the worker's Rust to Lean, builds its theorems
//! and writes `proofs/proven.gz`. The worker holds that file and names it in its registration:
//!
//! ```rust,ignore
//! static PROOF: iii_sdk::Proof = iii_sdk::Proof::new(include_bytes!("../proofs/proven.gz"));
//!
//! iii.register_function("state::compare-and-set", iii_sdk::RegisterFunction::new_async(handler).proof(&PROOF));
//! ```
//!
//! The function registers at once, as without a proof. The SDK sends the file in the background,
//! once for each engine that does not have it, and the engine has it checked. When that is done,
//! the grade of the function rises to `proven`, if the worker runs the program that the proof is
//! about. A proof that is wrong or old changes nothing but the grade.
//!
//! A proof can be about the store of an entity too. A worker that keeps the entity in that store,
//! and not in another one such as Redis, says so with `.store("state:Entry")`. Then the engine does
//! not list the store among what the proof assumes.

use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{IIIClient, protocol::CallRequest};

const OFFER: &str = "engine::fx::proof::offer";
const TIMEOUT: Duration = Duration::from_secs(60);
/// A proof has a few megabytes. In one message it would hold up every reply of this worker until
/// it is through, so it goes in pieces, and the others pass between them. A multiple of 3: then
/// the base64 of the pieces is the base64 of the file.
const PIECE: usize = 96 * 1024;

/// A proof file: `proofs/proven.gz`.
#[derive(Debug)]
pub struct Proof {
    file: &'static [u8],
    digest: OnceLock<String>,
}

impl Proof {
    pub const fn new(file: &'static [u8]) -> Self {
        Self {
            file,
            digest: OnceLock::new(),
        }
    }

    /// `sha256:` of the file: what a registration names.
    pub fn digest(&self) -> &str {
        self.digest.get_or_init(|| {
            let hash = Sha256::digest(self.file);
            let hex = hash.iter().map(|byte| format!("{byte:02x}"));
            format!("sha256:{}", hex.collect::<String>())
        })
    }
}

/// Offers `proofs` to the engine of this connection, one after the other: by their digest, and
/// with their content only when the engine asks for it. An engine without proofs refuses the
/// call, and that is no error of the worker.
pub(crate) fn offer(client: &IIIClient, proofs: Vec<&'static Proof>) {
    if proofs.is_empty() {
        return;
    }
    let client = client.clone();
    tokio::spawn(async move {
        for proof in proofs {
            let mut said = ask(&client, json!({ "proof": proof.digest() })).await;
            let (mut pieces, mut at) = (proof.file.chunks(PIECE), 0);
            while let Some(piece) = pieces.next() {
                if !said.as_ref().is_some_and(|said| said["state"] == "needed") {
                    break;
                }
                let content = base64::engine::general_purpose::STANDARD.encode(piece);
                let sent = content.len();
                let next = json!({
                    "proof": proof.digest(),
                    "content": content,
                    "at": at,
                    "more": pieces.len() > 0,
                });
                said = ask(&client, next).await;
                at += sent;
            }
            match said.as_ref().and_then(|said| said["reason"].as_str()) {
                Some(reason) => tracing::warn!(
                    proof = proof.digest(),
                    reason,
                    "the engine did not accept a proof of this worker; its functions run without it"
                ),
                None => tracing::debug!(proof = proof.digest(), ?said, "proof offered"),
            }
        }
    });
}

async fn ask(client: &IIIClient, payload: Value) -> Option<Value> {
    let mut request = CallRequest::new(OFFER, payload);
    request.timeout_ms = Some(TIMEOUT.as_millis() as u64);
    match client.call(request).await {
        Ok(said) => Some(said),
        Err(error) => {
            tracing::debug!(%error, "the engine takes no proofs");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_digest_is_the_one_of_the_file() {
        static PROOF: Proof = Proof::new(b"abc");
        assert_eq!(
            PROOF.digest(),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
