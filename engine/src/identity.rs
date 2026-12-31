// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The engine's own identity: a key pair made on the first start and kept with
//! the engine's data, and an id made from its public key. It stays the same
//! over restarts and updates and at every address the engine is reached at, so
//! a client can tell engines apart and recognise one that moved.
//!
//! - The id is only as unique as the file. A copied data folder, or an image
//!   with one in it, is the same engine twice; without the file the next start
//!   makes a new identity.
//! - A file that is there is never replaced. An engine that can't read or keep
//!   its key starts without an identity: a temporary one would look like
//!   another engine after the next start.
//! - The private key leaves this module in no form, errors included.
//! - It signs one thing only: [`PROOF_PREFIX`] and a client's challenge.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Beside the other data of the engine (`./data/observability/traces`), not in
/// `./config`: that folder is meant to be committed.
pub const IDENTITY_FILE: &str = "./data/engine/identity.pem";

const PEM_BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
const PEM_END: &str = "-----END PRIVATE KEY-----";
/// A key file has about 170 bytes. Whatever is longer isn't one.
const MAX_FILE_BYTES: u64 = 4096;

/// Comes before the challenge in what [`prove`] signs, so that a signature
/// means nothing anywhere else.
pub const PROOF_PREFIX: &[u8] = b"iii-engine-identity-v1\n";
/// Bytes a challenge may have: enough that none comes twice, too few to be a
/// document.
const CHALLENGE_BYTES: RangeInclusive<usize> = 16..=64;
/// What the longest of them takes in base64.
const CHALLENGE_MAX_CHARS: usize = 88;

static CURRENT: OnceLock<(EngineIdentity, Ed25519KeyPair)> = OnceLock::new();

/// Which engine this is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct EngineIdentity {
    /// SHA-256 of the public key, in hex. Stays the same over restarts,
    /// updates and addresses.
    pub id: String,
    /// The engine's Ed25519 public key (32 bytes), in base64.
    pub public_key: String,
}

impl EngineIdentity {
    fn of(key: &Ed25519KeyPair) -> Self {
        let public_key = key.public_key().as_ref();
        Self {
            id: hex::encode(Sha256::digest(public_key)),
            public_key: BASE64.encode(public_key),
        }
    }
}

/// An engine's answer to a challenge.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct IdentityProof {
    #[serde(flatten)]
    pub engine: EngineIdentity,
    /// Ed25519 signature (64 bytes, in base64) of the text
    /// `iii-engine-identity-v1`, a line feed and the bytes of the challenge.
    pub signature: String,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProofError {
    #[error("this engine has no identity; its log says why")]
    NoIdentity,
    #[error("`challenge` must be 16 to 64 random bytes in base64")]
    Challenge,
}

/// Signs a client's challenge with this engine's key.
pub fn prove(challenge: &str) -> Result<IdentityProof, ProofError> {
    let (engine, key) = CURRENT.get().ok_or(ProofError::NoIdentity)?;
    Ok(IdentityProof {
        engine: engine.clone(),
        signature: sign(key, challenge)?,
    })
}

fn sign(key: &Ed25519KeyPair, challenge: &str) -> Result<String, ProofError> {
    let challenge = Some(challenge)
        .filter(|text| text.len() <= CHALLENGE_MAX_CHARS)
        .and_then(|text| BASE64.decode(text).ok())
        .filter(|bytes| CHALLENGE_BYTES.contains(&bytes.len()))
        .ok_or(ProofError::Challenge)?;
    let signature = key.sign(&[PROOF_PREFIX, &challenge].concat());
    Ok(BASE64.encode(signature))
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("{action} '{}': {source}", path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "'{}' is not an Ed25519 private key in PEM (PKCS#8): put the original file back to keep \
         the engine's id, or delete it and the next start makes a new one",
        .0.display()
    )]
    NotAKey(PathBuf),
    #[error("the system's random number generator failed")]
    Random,
}

/// Loads this engine's identity, or makes it on the first start. Called once,
/// before the engine serves. Failing is no reason not to start.
pub fn init(path: &Path) {
    match load_or_create(path) {
        Ok(key) => {
            let identity = EngineIdentity::of(&key);
            tracing::info!(engine_id = %identity.id, "Engine identity loaded");
            let _ = CURRENT.set((identity, key));
        }
        Err(error) => tracing::warn!(
            %error,
            "This engine has no identity: clients can't recognise it at another address"
        ),
    }
}

/// This engine's identity; `None` when it has none.
pub fn current() -> Option<&'static EngineIdentity> {
    CURRENT.get().map(|(identity, _)| identity)
}

fn load_or_create(path: &Path) -> Result<Ed25519KeyPair, IdentityError> {
    if let Some(key) = load(path)? {
        ignore_restored(path);
        return Ok(key);
    }
    create(path)?;
    // Read back, not taken from memory: of two first starts at once one file
    // stays, and both engines have to go by that one.
    load(path)?.ok_or_else(|| IdentityError::Io {
        action: "read",
        path: path.to_path_buf(),
        source: ErrorKind::NotFound.into(),
    })
}

/// A key can come without its folder, from a backup or a move. Then nothing
/// keeps it out of git yet. On a read-only disk it stays that way.
fn ignore_restored(path: &Path) {
    let ignore = path.with_file_name(".gitignore");
    if !ignore.exists()
        && let Err(error) = publish(&ignore, "*\n")
    {
        tracing::warn!(%error, "Nothing keeps the engine's private key out of git");
    }
}

/// `None` when there is no file.
fn load(path: &Path) -> Result<Option<Ed25519KeyPair>, IdentityError> {
    let failed = |action| io_error(action, path);
    let not_a_key = || IdentityError::NotAKey(path.to_path_buf());
    let mut options = OpenOptions::new();
    options.read(true);
    // Opening a named pipe would otherwise wait for its other end, and the
    // engine with it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed("open")(error)),
    };
    if !file.metadata().map_err(failed("read"))?.is_file() {
        return Err(not_a_key());
    }
    keep_private(&file, path)?;

    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(failed("read"))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(not_a_key());
    }
    let der = std::str::from_utf8(&bytes)
        .ok()
        .and_then(from_pem)
        .ok_or_else(not_a_key)?;
    // Also takes keys without the public half, as OpenSSL writes them.
    Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
        .map(Some)
        .map_err(|_| not_a_key())
}

/// Makes a key and puts it at `path`, unless there is a file by then.
fn create(path: &Path) -> Result<(), IdentityError> {
    let key =
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| IdentityError::Random)?;
    let pem = to_pem(key.as_ref());

    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let made_from = directory.ancestors().find(|ancestor| ancestor.is_dir());
    create_directory(directory).map_err(io_error("create", directory))?;
    // Before the key is there: a project that doesn't ignore its `data` must
    // not commit it. One that is there already is the user's.
    publish(&directory.join(".gitignore"), "*\n")?;
    publish(path, &pem)?;

    // The names have to survive a power cut as well, or the next start makes
    // another engine: that of the key, and those of the new folders above it.
    for ancestor in directory.ancestors() {
        sync_directory(ancestor).map_err(io_error("sync", ancestor))?;
        if Some(ancestor) == made_from {
            break;
        }
    }
    Ok(())
}

/// Puts a new file at `path`, unless there is one. Written beside it and then
/// linked: whoever finds the file finds all of it, and a link never replaces
/// what is there. Without links (exFAT) this fails, since every other way
/// gives up one of the two.
fn publish(path: &Path, content: &str) -> Result<(), IdentityError> {
    let beside = path.with_file_name(format!(".identity-{}.tmp", uuid::Uuid::new_v4()));
    let placed = write_new(&beside, content)
        .map_err(io_error("write", &beside))
        .and_then(|()| match fs::hard_link(&beside, path) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => {
                Err(io_error("link", path)(error))
            }
            _ => Ok(()),
        });
    let _ = fs::remove_file(&beside);
    placed
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> std::io::Result<()> {
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    match File::open(directory)?.sync_all() {
        // Some network file systems have no such thing.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::InvalidInput | ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        synced => synced,
    }
}

/// Windows has no way to ask for it.
#[cfg(not(unix))]
fn sync_directory(_directory: &Path) -> std::io::Result<()> {
    Ok(())
}

fn io_error<'a>(
    action: &'static str,
    path: &'a Path,
) -> impl Fn(std::io::Error) -> IdentityError + Copy + 'a {
    move |source| IdentityError::Io {
        action,
        path: path.to_path_buf(),
        source,
    }
}

fn create_directory(directory: &Path) -> std::io::Result<()> {
    if directory.is_dir() {
        return Ok(());
    }
    if let Some(parent) = directory.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(directory) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// Fails when `path` exists. Only the engine's user can read the new file.
fn write_new(path: &Path, content: &str) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()
}

/// A key that others on the machine can read is taken back from them. Where
/// that can't be done it isn't used, as SSH does with its keys.
#[cfg(unix)]
fn keep_private(file: &File, path: &Path) -> Result<(), IdentityError> {
    use std::os::unix::fs::PermissionsExt;
    let is_private =
        || -> std::io::Result<bool> { Ok(file.metadata()?.permissions().mode() & 0o077 == 0) };
    if is_private().map_err(io_error("read", path))? {
        return Ok(());
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))
        // Some file systems accept this and change nothing.
        .and_then(|()| match is_private()? {
            true => Ok(()),
            false => Err(ErrorKind::Unsupported.into()),
        })
        .map_err(io_error("take other users' access from", path))?;
    tracing::warn!(
        file = %path.display(),
        "Other users could read the engine's private key; only its own user can now"
    );
    Ok(())
}

#[cfg(not(unix))]
fn keep_private(_file: &File, _path: &Path) -> Result<(), IdentityError> {
    Ok(())
}

fn to_pem(der: &[u8]) -> String {
    let body = BASE64.encode(der);
    let mut pem = format!("{PEM_BEGIN}\n");
    for line in body.as_bytes().chunks(64) {
        pem.extend(line.iter().copied().map(char::from));
        pem.push('\n');
    }
    pem.push_str(PEM_END);
    pem.push('\n');
    pem
}

fn from_pem(text: &str) -> Option<Vec<u8>> {
    let body = text
        .trim()
        .strip_prefix(PEM_BEGIN)?
        .strip_suffix(PEM_END)?
        .split_whitespace()
        .collect::<String>();
    BASE64.decode(body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_at(path: &Path) -> Result<EngineIdentity, IdentityError> {
        load_or_create(path).map(|key| EngineIdentity::of(&key))
    }

    /// The key of RFC 8410, section 10.3, without its public half.
    const RFC_8410: &str = "-----BEGIN PRIVATE KEY-----\n\
        MC4CAQAwBQYDK2VwBCIEINTuctv5E1hK1bbY8fdp+K06/nwoy/HU++CXqI9EdVhC\n\
        -----END PRIVATE KEY-----\n";

    fn file_in(directory: &tempfile::TempDir) -> PathBuf {
        directory.path().join("data/engine/identity.pem")
    }

    #[test]
    fn is_made_once_and_stays() {
        let directory = tempfile::tempdir().unwrap();
        let path = file_in(&directory);
        let first = identity_at(&path).unwrap();
        let content = fs::read(&path).unwrap();
        assert_eq!(identity_at(&path).unwrap(), first);
        assert_eq!(fs::read(&path).unwrap(), content);
        // Nothing is left beside it but what keeps it out of git.
        let folder = path.parent().unwrap();
        assert_eq!(fs::read_dir(folder).unwrap().count(), 2);
        assert_eq!(
            fs::read_to_string(folder.join(".gitignore")).unwrap(),
            "*\n"
        );
    }

    #[test]
    fn a_gitignore_that_is_there_stays() {
        let directory = tempfile::tempdir().unwrap();
        let path = file_in(&directory);
        let ignore = path.with_file_name(".gitignore");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&ignore, "identity.pem\n").unwrap();
        load_or_create(&path).unwrap();
        load_or_create(&path).unwrap();
        assert_eq!(fs::read_to_string(&ignore).unwrap(), "identity.pem\n");

        // A key that came without the folder's other file gets one.
        fs::remove_file(&ignore).unwrap();
        load_or_create(&path).unwrap();
        assert_eq!(fs::read_to_string(&ignore).unwrap(), "*\n");
    }

    #[cfg(unix)]
    #[test]
    fn what_is_no_regular_file_is_no_key_and_nothing_to_wait_for() {
        use std::os::unix::ffi::OsStrExt;
        let directory = tempfile::tempdir().unwrap();
        let pipe = directory.path().join("identity.pem");
        let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a C string that lives through the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        for path in [pipe.as_path(), directory.path()] {
            let error = identity_at(path).unwrap_err();
            assert!(matches!(error, IdentityError::NotAKey(_)), "{error}");
        }
    }

    #[test]
    fn the_id_is_the_hash_of_the_public_key() {
        let directory = tempfile::tempdir().unwrap();
        let identity = identity_at(&file_in(&directory)).unwrap();
        let public_key = BASE64.decode(&identity.public_key).unwrap();
        assert_eq!(public_key.len(), 32);
        assert_eq!(identity.id, hex::encode(Sha256::digest(&public_key)));
    }

    #[test]
    fn a_key_made_elsewhere_works() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("identity.pem");
        fs::write(&path, RFC_8410).unwrap();
        let identity = identity_at(&path).unwrap();
        // The public key the RFC gives for it.
        assert_eq!(
            identity.public_key,
            "Gb9ECWmEzf6FQbrBZ9w7lshQhqowtrbLDFw4rXAxZuE="
        );
    }

    #[test]
    fn a_proof_is_for_one_challenge_and_for_nothing_else() {
        use ring::signature::{ED25519, UnparsedPublicKey};
        let directory = tempfile::tempdir().unwrap();
        let key = load_or_create(&file_in(&directory)).unwrap();
        let challenge = [7; 32];
        let signature = BASE64
            .decode(sign(&key, &BASE64.encode(challenge)).unwrap())
            .unwrap();

        let public_key = UnparsedPublicKey::new(&ED25519, key.public_key().as_ref());
        let verify = |message: &[u8]| public_key.verify(message, &signature).is_ok();
        // Spelled out: clients have to build the same bytes.
        assert!(verify(
            &[b"iii-engine-identity-v1\n", &challenge[..]].concat()
        ));
        assert!(!verify(
            &[b"iii-engine-identity-v1\n", &[8; 32][..]].concat()
        ));
        assert!(!verify(&challenge));
    }

    /// The values any client can check itself against.
    #[test]
    fn the_shared_example_is_what_an_engine_answers() {
        let example: serde_json::Value = serde_json::from_str(include_str!(
            "../../sdk/fixtures/engine-identity/proof.json"
        ))
        .unwrap();
        assert_eq!(example["prefix"].as_str().unwrap().as_bytes(), PROOF_PREFIX);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("identity.pem");
        fs::write(&path, RFC_8410).unwrap();
        let key = load_or_create(&path).unwrap();
        let engine = EngineIdentity::of(&key);
        assert_eq!(example["id"], engine.id);
        assert_eq!(example["public_key"], engine.public_key);
        let challenge = example["challenge"].as_str().unwrap();
        assert_eq!(example["signature"], sign(&key, challenge).unwrap());

        for (list, good) in [
            ("accepted_challenge_bytes", true),
            ("refused_challenge_bytes", false),
        ] {
            for bytes in example[list].as_array().unwrap() {
                let challenge = vec![1; bytes.as_u64().unwrap() as usize];
                let answer = sign(&key, &BASE64.encode(challenge));
                assert_eq!(answer.is_ok(), good, "{bytes} bytes");
            }
        }
        assert_eq!(sign(&key, "not base64!"), Err(ProofError::Challenge));
        assert_eq!(sign(&key, &"A".repeat(1 << 20)), Err(ProofError::Challenge));
    }

    #[test]
    fn without_the_file_the_next_start_is_another_engine() {
        let directory = tempfile::tempdir().unwrap();
        let path = file_in(&directory);
        let first = identity_at(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_ne!(identity_at(&path).unwrap().id, first.id);
    }

    #[test]
    fn a_file_that_is_no_key_is_left_alone_and_not_quoted() {
        let secret = "MC4CAQAwBQYDK2VwBCIEINTuctv5";
        for content in [
            String::new(),
            secret.to_string(),
            format!("{PEM_BEGIN}\n{secret}\n{PEM_END}\n"),
            format!("{PEM_BEGIN}\n{}\n{PEM_END}\n", "A".repeat(5000)),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("identity.pem");
            fs::write(&path, &content).unwrap();
            let error = identity_at(&path).unwrap_err();
            assert!(matches!(error, IdentityError::NotAKey(_)), "{error}");
            assert!(!format!("{error} {error:?}").contains(secret));
            // It says how to get out of this.
            assert!(error.to_string().contains("delete it"), "{error}");
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    /// As on a file system without hard links: here the name is too long.
    #[test]
    fn a_file_that_cant_be_linked_leaves_nothing_behind() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("x".repeat(300));
        let error = publish(&path, "a key").unwrap_err();
        assert!(
            matches!(&error, IdentityError::Io { action: "link", .. }),
            "{error}"
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn first_starts_at_the_same_time_agree() {
        let directory = tempfile::tempdir().unwrap();
        let path = file_in(&directory);
        let start = std::sync::Barrier::new(8);
        let ids = std::thread::scope(|scope| {
            let starts: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        identity_at(&path).unwrap().id
                    })
                })
                .collect();
            starts
                .into_iter()
                .map(|start| start.join().unwrap())
                .collect::<std::collections::HashSet<_>>()
        });
        assert_eq!(ids.len(), 1);
    }

    #[test]
    fn a_folder_that_cant_be_made_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let blocked = directory.path().join("data");
        fs::write(&blocked, "a file where the folder should be").unwrap();
        let error = identity_at(&blocked.join("engine/identity.pem")).unwrap_err();
        assert!(matches!(error, IdentityError::Io { .. }), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_engines_user_can_read_the_key() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let directory = tempfile::tempdir().unwrap();
        let path = file_in(&directory);
        let identity = identity_at(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(identity_at(&path).unwrap(), identity);
        assert_eq!(mode(&path), 0o600);
    }
}
