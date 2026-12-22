// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The rollback journal of an SQLite database that a seal gives as an exact file.
//!
//! SQLite writes `<database>-journal` beside the database. A sealed guest makes no file there,
//! so a worker that writes declares both files, and both must exist before the guest boots.
//! SQLite on the host deletes the journal at the end of a transaction, so each start needs it
//! again:
//!
//! ```text
//! X and X-journal are exact files that the worker writes?
//!   no, and X is an SQLite database ─► one line at the start ([`databases_without`])
//!   yes, X-journal exists ──────────► nothing: after a crash it has the only copy of old rows
//!   yes, X-journal is missing ──────► the checks of the other grants, then an empty file
//! ```
//!
//! No grant changes here: a journal that the interface does not name is not made.

use std::path::{Path, PathBuf};

use iii_sandbox_contract::{SealMount, SealMountKind};

use super::checks::{MAX_LISTED, PROTECTED, Refusal};
use super::{PathSources, SealNote, protect};

/// What SQLite adds to the path of a database for the path of its rollback journal.
const SUFFIX: &str = "-journal";

/// The exact files of `mounts` that the worker writes.
fn written(mounts: &[SealMount]) -> impl Iterator<Item = &SealMount> {
    mounts
        .iter()
        .filter(|mount| mount.kind == SealMountKind::File && !mount.read_only)
}

/// The journal of `database` in `mounts`, when the worker writes it too.
fn journal_of<'a>(mounts: &'a [SealMount], database: &SealMount) -> Option<&'a SealMount> {
    let of = |journal: &str, database: &str| journal.strip_suffix(SUFFIX) == Some(database);
    written(mounts).find(|mount| {
        of(&mount.host_path, &database.host_path) && of(&mount.guest_path, &database.guest_path)
    })
}

/// Each database that exists with its journal that does not, in this order: the start makes these
/// journals, so it does not leave them out. A missing database is not here.
pub fn to_make(mounts: &[SealMount]) -> impl Iterator<Item = (&SealMount, &SealMount)> {
    written(mounts)
        .filter_map(|database| Some((database, journal_of(mounts, database)?)))
        .filter(|(database, journal)| !protect::is_absent(database) && protect::is_absent(journal))
}

/// Makes each missing journal, empty and with the mode and the owner of its database, for a start
/// that is about to boot the guest. A file that is there never changes. The other grants of
/// `mounts` must pass their checks first, so a start that they refuse makes nothing.
pub fn make_missing(
    mounts: &[SealMount],
    sources: &PathSources,
    protected: &[PathBuf],
) -> Result<(), Refusal> {
    let pairs: Vec<_> = to_make(mounts).collect();
    if pairs.is_empty() {
        return Ok(());
    }
    let is_made = |mount: &SealMount| {
        pairs
            .iter()
            .any(|(_, made)| made.host_path == mount.host_path)
    };
    let others = mounts.iter().filter(|mount| !is_made(mount)).cloned();
    let others: Vec<SealMount> = others.collect();
    protect::check_exist(&others, sources)?;
    protect::check_grants(&others, protected)?;
    for (database, journal) in pairs {
        make(Path::new(&database.host_path)).map_err(|why| {
            let from = sources
                .get(&journal.host_path)
                .and_then(|from| from.first());
            let missing = from.map(|from| protect::missing(journal.kind, from));
            let missing = missing.unwrap_or_else(|| "a journal does not exist".to_owned());
            let reason = format!("{missing}. Compose cannot make it: {why}");
            Refusal::new(PROTECTED, reason)
        })?;
    }
    Ok(())
}

/// Makes the journal of `database`, in the folder that holds it now: no link is followed. The
/// error is the system's text alone, because the operator's path is not shown.
#[cfg(unix)]
fn make(database: &Path) -> Result<(), &'static str> {
    use nix::errno::Errno;
    use nix::fcntl::{AtFlags, OFlag, openat};
    use nix::sys::stat::{Mode, SFlag, fchmod, fstatat};
    use nix::unistd::{Gid, Uid, fchown, geteuid};

    let made = || -> Result<(), Errno> {
        let (folder, name) = crate::fx::gate::folder_of(database)?;
        let stat = fstatat(&folder, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Err(Errno::EINVAL);
        }
        let mut journal = name.to_owned();
        journal.push(SUFFIX);
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let private = Mode::S_IRUSR | Mode::S_IWUSR;
        match openat(&folder, journal.as_os_str(), flags, private) {
            // The mode and the owner are as SQLite sets them, because the journal has the rows of
            // the database, and the programs of the host open both. Only root can give a file to
            // another user, and a group that Compose is not in stays as it is.
            Ok(file) => {
                let owner = geteuid().is_root().then(|| Uid::from_raw(stat.st_uid));
                let _ = fchown(&file, owner, Some(Gid::from_raw(stat.st_gid)));
                fchmod(&file, Mode::from_bits_truncate(stat.st_mode & 0o777))
            }
            // Another process made it: the checks of the grant decide.
            Err(Errno::EEXIST) => Ok(()),
            Err(error) => Err(error),
        }
    };
    made().map_err(Errno::desc)
}

/// No sealed boundary runs here.
#[cfg(not(unix))]
fn make(_: &Path) -> Result<(), &'static str> {
    Err("it is not possible on this platform")
}

/// The SQLite databases of `mounts` that the worker writes with no journal, for a line at the
/// start. A file is a database when it starts with the header of one: an empty file is not.
pub fn databases_without(mounts: &[SealMount], sources: &PathSources) -> Option<SealNote> {
    let mut places: Vec<String> = written(mounts)
        .filter(|mount| journal_of(mounts, mount).is_none() && is_database(mount))
        .filter_map(|mount| Some(sources.get(&mount.host_path)?.first()?.to_string()))
        .collect();
    let more = places.len().saturating_sub(MAX_LISTED);
    places.truncate(MAX_LISTED);
    (!places.is_empty()).then_some(SealNote::NoJournal { places, more })
}

fn is_database(mount: &SealMount) -> bool {
    use std::io::Read;

    let mut header = [0; 16];
    crate::fx::gate::open_real(Path::new(&mount.host_path))
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok()
        && &header == b"SQLite format 3\0"
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use super::super::{KeyRef, PathFrom};
    use super::*;

    const HEADER: &[u8] = b"SQLite format 3\0 and more";

    fn root() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(root.path()).unwrap();
        (root, path)
    }

    fn write_to(path: &Path) -> SealMount {
        SealMount {
            host_path: path.to_string_lossy().into_owned(),
            guest_path: path.to_string_lossy().into_owned(),
            kind: SealMountKind::File,
            read_only: false,
        }
    }

    fn journal(database: &Path) -> PathBuf {
        PathBuf::from(format!("{}-journal", database.display()))
    }

    /// A write of the database and of its journal.
    fn pair(database: &Path) -> Vec<SealMount> {
        vec![write_to(database), write_to(&journal(database))]
    }

    fn sources(mounts: &[SealMount]) -> PathSources {
        let from = |(index, mount): (usize, &SealMount)| {
            let from = PathFrom {
                effect: "w:File".into(),
                key: Some(KeyRef::Config(format!("files.{index}"))),
                written: None,
            };
            (mount.host_path.clone(), [from].into())
        };
        mounts.iter().enumerate().map(from).collect()
    }

    fn made(mounts: &[SealMount], protected: &[PathBuf]) -> Result<(), Refusal> {
        make_missing(mounts, &sources(mounts), protected)
    }

    #[test]
    fn a_missing_journal_is_made_empty_with_the_mode_of_its_database() {
        let (_root, root) = root();
        for mode in [0o600, 0o640, 0o666] {
            let database = root.join(format!("{mode:o}.db"));
            fs::write(&database, HEADER).unwrap();
            // Another group of this user, if it has one: the host shares a database with a group.
            #[cfg(target_os = "linux")]
            {
                let own = nix::unistd::getegid();
                let mut groups = nix::unistd::getgroups().unwrap_or_default().into_iter();
                let other = groups.find(|group| *group != own);
                let _ = nix::unistd::chown(&database, None, other);
            }
            fs::set_permissions(&database, fs::Permissions::from_mode(mode)).unwrap();
            made(&pair(&database), &[]).unwrap();
            let journal = journal(&database);
            let meta = fs::symlink_metadata(&journal).unwrap();
            assert!(meta.is_file());
            assert_eq!(meta.len(), 0);
            assert_eq!(meta.permissions().mode() & 0o7777, mode);
            let of = fs::metadata(&database).unwrap();
            assert_eq!((meta.uid(), meta.gid()), (of.uid(), of.gid()));
            assert_eq!(fs::read(&database).unwrap(), HEADER);

            // After a crash the journal has the only copy of the old rows.
            fs::write(&journal, "old rows").unwrap();
            fs::set_permissions(&journal, fs::Permissions::from_mode(0o600)).unwrap();
            made(&pair(&database), &[]).unwrap();
            assert_eq!(fs::read(&journal).unwrap(), b"old rows");
            let mode = fs::metadata(&journal).unwrap().permissions().mode();
            assert_eq!(mode & 0o7777, 0o600);
        }
    }

    /// Another process can make the journal between the look and the open.
    #[test]
    fn a_journal_that_is_there_at_the_open_stays() {
        let (_root, root) = root();
        let database = root.join("a.db");
        fs::write(&database, HEADER).unwrap();
        fs::write(journal(&database), "rows").unwrap();
        make(&database).unwrap();
        assert_eq!(fs::read(journal(&database)).unwrap(), b"rows");
        // Also a link: nothing is made at its end.
        fs::remove_file(journal(&database)).unwrap();
        symlink(root.join("elsewhere"), journal(&database)).unwrap();
        make(&database).unwrap();
        assert!(!root.join("elsewhere").exists());
    }

    #[test]
    fn only_the_journal_of_a_pair_of_written_files_is_made() {
        let (_root, root) = root();
        let database = root.join("a.db");
        fs::write(&database, HEADER).unwrap();
        let change = |index: usize, change: fn(&mut SealMount)| {
            let mut mounts = pair(&database);
            change(&mut mounts[index]);
            mounts
        };
        for (why, mounts) in [
            ("no grant of the journal", vec![write_to(&database)]),
            (
                "no grant of the database",
                vec![write_to(&journal(&database))],
            ),
            (
                "the worker reads the database",
                change(0, |m| m.read_only = true),
            ),
            (
                "the worker reads the journal",
                change(1, |m| m.read_only = true),
            ),
            ("a folder", change(1, |m| m.kind = SealMountKind::Directory)),
            (
                "the guest has no such pair",
                change(1, |m| m.guest_path = "/data/x-journal".into()),
            ),
            (
                "another journal",
                vec![write_to(&database), write_to(&journal(&root.join("b.db")))],
            ),
        ] {
            made(&mounts, &[]).unwrap();
            let names: Vec<_> = fs::read_dir(&root).unwrap().collect();
            assert_eq!(names.len(), 1, "{why}: {names:?}");
        }
        // The database is missing: the refusal of a missing file names it.
        made(&pair(&root.join("new.db")), &[]).unwrap();
        assert!(!root.join("new.db-journal").exists());
    }

    #[test]
    fn a_database_that_no_seal_may_grant_gets_no_journal() {
        let (_root, root) = root();
        let target = root.join("target.db");
        fs::write(&target, HEADER).unwrap();
        let folder = root.join("folder");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a.db"), HEADER).unwrap();
        symlink(&target, root.join("link.db")).unwrap();
        symlink(&folder, root.join("other")).unwrap();
        fs::write(root.join("one.db"), HEADER).unwrap();
        fs::hard_link(root.join("one.db"), root.join("two.db")).unwrap();
        fs::create_dir(root.join("no-file.db")).unwrap();
        for (database, protected) in [
            ("link.db", vec![]),
            ("other/a.db", vec![]),
            ("one.db", vec![]),
            ("no-file.db", vec![]),
            ("target.db", vec![target.clone()]),
            ("folder/a.db", vec![folder.clone()]),
        ] {
            let database = root.join(database);
            let refused = made(&pair(&database), &protected).unwrap_err();
            assert_eq!(refused.code, PROTECTED);
            assert!(!refused.reason.contains(root.to_str().unwrap()));
            assert!(!journal(&database).exists(), "{}", database.display());
        }
        // The path has a link after the checks.
        assert!(make(&root.join("other/a.db")).is_err());
        assert!(!folder.join("a.db-journal").exists());
    }

    /// A start that another grant refuses makes no journal, and a journal gets none of its own.
    #[test]
    fn a_refusal_of_another_grant_comes_before_the_journal() {
        let (_root, root) = root();
        let database = root.join("a.db");
        fs::write(&database, HEADER).unwrap();
        fs::write(root.join("one"), "x").unwrap();
        fs::hard_link(root.join("one"), root.join("two")).unwrap();
        let of_journal = journal(&journal(&database));
        for (other, missing) in [
            (root.join("none"), true),
            (root.join("one"), false),
            (of_journal, true),
        ] {
            let mut mounts = pair(&database);
            mounts.push(write_to(&other));
            let refused = made(&mounts, &[]).unwrap_err();
            assert_eq!(refused.code, PROTECTED);
            let says = refused.reason.contains("does not exist: create it");
            assert_eq!(says, missing, "{refused:?}");
            assert!(!journal(&database).exists(), "{refused:?}");
        }
    }

    #[test]
    fn a_journal_that_compose_cannot_make_is_named_with_the_reason() {
        let (_root, root) = root();
        let folder = root.join("closed");
        fs::create_dir(&folder).unwrap();
        let database = folder.join("a.db");
        fs::write(&database, HEADER).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
        let refused = made(&pair(&database), &[]);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, PROTECTED);
        assert_eq!(
            refused.reason,
            "w:File: the file that configuration key `files.1` names does not exist: create it, \
             or set the key in config_override to a file that exists. Compose cannot make it: \
             Permission denied"
        );
    }

    #[test]
    fn a_line_names_each_database_that_the_worker_writes_with_no_journal() {
        let (_root, root) = root();
        let file = |name: &str, content: &[u8]| {
            fs::write(root.join(name), content).unwrap();
            root.join(name)
        };
        let database = file("a.db", HEADER);
        let note = |mounts: &[SealMount]| databases_without(mounts, &sources(mounts));
        let found = note(&[write_to(&database)]).unwrap();
        assert_eq!(
            found.notice().unwrap(),
            "the seal lets the worker write an SQLite database, and not its \"-journal\" file: \
             w:File (configuration key `files.0`). SQLite makes a file beside the database, so a \
             write fails in the sealed run (\"unable to open database file\")"
        );
        assert_eq!(note(&pair(&database)), None);

        let mut read = write_to(&database);
        read.read_only = true;
        let fifo = root.join("fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        for mount in [
            read,
            write_to(&file("empty", b"")),
            write_to(&file("text", b"SQLite format 4\0")),
            write_to(&fifo),
            write_to(&root.join("missing")),
        ] {
            assert_eq!(
                note(std::slice::from_ref(&mount)),
                None,
                "{}",
                mount.host_path
            );
        }

        let many: Vec<_> = (0..MAX_LISTED + 2)
            .map(|index| write_to(&file(&format!("{index}.db"), HEADER)))
            .collect();
        let line = note(&many).unwrap().notice().unwrap();
        assert!(line.contains("`files.7`), and 2 more. SQLite"), "{line}");
    }
}
