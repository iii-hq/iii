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
//! No grant changes here: a journal that the interface does not name is not made. The same is so
//! for a file that is no database, and for one out of the project: the adapter refuses that grant.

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

/// Each database under `project` (the compose folder: the adapter takes no exact file out of it)
/// that exists with its journal that does not, in this order: the start makes these journals, so
/// it does not leave them out. An empty file is a database with no table yet.
pub fn to_make<'a>(
    mounts: &'a [SealMount],
    project: &'a Path,
) -> impl Iterator<Item = (&'a SealMount, &'a SealMount)> {
    written(mounts)
        .filter(move |database| Path::new(&database.host_path).starts_with(project))
        .filter_map(|database| Some((database, journal_of(mounts, database)?)))
        .filter(|(_, journal)| protect::is_absent(journal))
        .filter(|(database, _)| header(database).is_some_and(|it| it.is_empty() || it == HEADER))
}

/// Makes each missing journal, empty and with the mode and the owner of its database, for a start
/// that is about to boot the guest. A file that is there never changes. The other grants of
/// `mounts` must pass their checks first, so a start that they refuse makes nothing.
pub fn make_missing(
    mounts: &[SealMount],
    sources: &PathSources,
    protected: &[PathBuf],
    project: &Path,
) -> Result<(), Refusal> {
    let pairs: Vec<_> = to_make(mounts, project).collect();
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

/// Makes the journal of `database`, in the folder that holds it now: no link is followed. The file
/// gets its name last, when its mode and its owner are set, so no other start and no program of
/// the host sees it before. The error is the system's text alone, because the operator's path is
/// not shown.
#[cfg(unix)]
fn make(database: &Path) -> Result<(), &'static str> {
    use nix::errno::Errno;
    use nix::fcntl::{AtFlags, OFlag, openat};
    use nix::sys::stat::{Mode, SFlag, fstatat};
    use nix::unistd::{UnlinkatFlags, unlinkat};

    let made = || -> Result<(), Errno> {
        let (folder, name) = crate::fx::gate::folder_of(database)?;
        let stat = fstatat(&folder, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Err(Errno::EINVAL);
        }
        let mut journal = name.to_owned();
        journal.push(SUFFIX);
        let new = format!(".iii-journal-{}", uuid::Uuid::new_v4().simple());
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let file = openat(&folder, new.as_str(), flags, Mode::S_IRUSR | Mode::S_IWUSR)?;
        let done = share_as(&file, &stat).and_then(|()| name_new(&folder, new.as_ref(), &journal));
        if done.is_err() {
            let _ = unlinkat(&folder, new.as_str(), UnlinkatFlags::NoRemoveDir);
        }
        // Another process made it: the checks of the grant decide.
        done.or_else(|error| (error == Errno::EEXIST).then_some(()).ok_or(error))
    };
    made().map_err(Errno::desc)
}

/// Gives `file` the owner and the mode of `database`, as SQLite does: the journal has the rows of
/// the database, and the programs of the host open both. Only root can give a file to another
/// user, and a user gives it only to a group of its own. When the group stays another one, it gets
/// nothing. The group of the database is then one of the others, so these get no more than it has.
/// An ACL of the database is not copied.
#[cfg(unix)]
fn share_as(file: &std::os::fd::OwnedFd, database: &nix::libc::stat) -> nix::Result<()> {
    use nix::sys::stat::{Mode, fchmod, fstat};
    use nix::unistd::{Gid, Uid, fchown, geteuid};

    let owner = geteuid().is_root().then(|| Uid::from_raw(database.st_uid));
    let _ = fchown(file, owner, Some(Gid::from_raw(database.st_gid)));
    let mut mode = database.st_mode & 0o777;
    if fstat(file)?.st_gid != database.st_gid {
        mode &= 0o700 | (mode >> 3 & 0o007);
    }
    fchmod(file, Mode::from_bits_truncate(mode))
}

/// Renames `from` to `to` in `folder`, and never over a file that is there (`EEXIST`).
#[cfg(unix)]
fn name_new(
    folder: &std::os::fd::OwnedFd,
    from: &std::ffi::OsStr,
    to: &std::ffi::OsStr,
) -> nix::Result<()> {
    match rename_new(folder, from, to) {
        // NFS, and ZFS before 2.2, have no such rename.
        Err(nix::errno::Errno::EINVAL) => link_new(folder, from, to),
        done => done,
    }
}

/// The same with a second name. Only when there is no such rename: a stop between the two calls
/// leaves both names, and the checks of the grants refuse a file with two.
#[cfg(unix)]
fn link_new(
    folder: &std::os::fd::OwnedFd,
    from: &std::ffi::OsStr,
    to: &std::ffi::OsStr,
) -> nix::Result<()> {
    use nix::unistd::{UnlinkatFlags, linkat, unlinkat};

    linkat(folder, from, folder, to, nix::fcntl::AtFlags::empty())?;
    unlinkat(folder, from, UnlinkatFlags::NoRemoveDir)
}

#[cfg(unix)]
fn rename_new(
    folder: &std::os::fd::OwnedFd,
    from: &std::ffi::OsStr,
    to: &std::ffi::OsStr,
) -> nix::Result<()> {
    use nix::{NixPath, libc};
    use std::os::fd::AsRawFd;

    let folder = folder.as_raw_fd();
    let done = from.with_nix_path(|from| {
        to.with_nix_path(|to| {
            let (from, to) = (from.as_ptr(), to.as_ptr());
            // SAFETY: both names are C strings that live for the call, and `folder` is open.
            #[cfg(target_os = "macos")]
            let done = unsafe { libc::renameatx_np(folder, from, folder, to, libc::RENAME_EXCL) };
            // SAFETY: the same. By its number, because `libc` has no such function for musl.
            #[cfg(not(target_os = "macos"))]
            let done = unsafe {
                let flags = libc::RENAME_NOREPLACE;
                libc::syscall(libc::SYS_renameat2, folder, from, folder, to, flags)
            };
            done
        })
    })??;
    nix::errno::Errno::result(done).map(drop)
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

/// The first bytes of an SQLite database.
const HEADER: &[u8] = b"SQLite format 3\0";

fn is_database(mount: &SealMount) -> bool {
    header(mount).is_some_and(|header| header == HEADER)
}

/// The first bytes of the regular file `mount`, as many as [`HEADER`] has. `None`: it is no such
/// file, or Compose cannot read it.
fn header(mount: &SealMount) -> Option<Vec<u8>> {
    use std::io::Read;

    let mut bytes = Vec::new();
    crate::fx::gate::open_real(Path::new(&mount.host_path))
        .and_then(|file| file.take(HEADER.len() as u64).read_to_end(&mut bytes))
        .ok()?;
    Some(bytes)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use super::super::{KeyRef, PathFrom};
    use super::*;

    const DATABASE: &[u8] = b"SQLite format 3\0 and more";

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

    /// A start of a project that holds every file of `mounts`.
    fn made(mounts: &[SealMount], protected: &[PathBuf]) -> Result<(), Refusal> {
        make_missing(mounts, &sources(mounts), protected, Path::new("/"))
    }

    fn names(folder: &Path) -> Vec<String> {
        let name = |entry: std::io::Result<fs::DirEntry>| entry.unwrap().file_name();
        let names = fs::read_dir(folder).unwrap().map(name);
        let mut names: Vec<_> = names.map(|name| name.into_string().unwrap()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_missing_journal_is_made_empty_with_the_mode_of_its_database() {
        let (_root, root) = root();
        for mode in [0o600, 0o640, 0o666] {
            let database = root.join(format!("{mode:o}.db"));
            fs::write(&database, DATABASE).unwrap();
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
            assert_eq!(fs::read(&database).unwrap(), DATABASE);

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
        fs::write(&database, DATABASE).unwrap();
        fs::write(journal(&database), "rows").unwrap();
        make(&database).unwrap();
        assert_eq!(fs::read(journal(&database)).unwrap(), b"rows");
        // Also a link: nothing is made at its end.
        fs::remove_file(journal(&database)).unwrap();
        symlink(root.join("elsewhere"), journal(&database)).unwrap();
        make(&database).unwrap();
        assert!(!root.join("elsewhere").exists());
        // The file that `make` wrote has gone.
        assert_eq!(names(&root), ["a.db", "a.db-journal"]);
    }

    /// The way of a file system with no rename that keeps a file.
    #[test]
    fn a_second_name_gives_the_journal_its_name_too() {
        let (_root, root) = root();
        let folder: std::os::fd::OwnedFd = fs::File::open(&root).unwrap().into();
        let link = || link_new(&folder, "new".as_ref(), "a.db-journal".as_ref());
        fs::write(root.join("new"), "").unwrap();
        link().unwrap();
        assert_eq!(names(&root), ["a.db-journal"]);

        fs::write(root.join("a.db-journal"), "rows").unwrap();
        fs::write(root.join("new"), "").unwrap();
        assert_eq!(link(), Err(nix::errno::Errno::EEXIST));
        assert_eq!(fs::read(root.join("a.db-journal")).unwrap(), b"rows");
    }

    /// The journal has its mode when its name appears: another start, or a program of the host,
    /// never sees it before.
    #[test]
    fn a_journal_is_ready_when_it_has_its_name() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_root, root) = root();
        let database = root.join("a.db");
        fs::write(&database, DATABASE).unwrap();
        fs::set_permissions(&database, fs::Permissions::from_mode(0o666)).unwrap();
        let journal = journal(&database);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let look = scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    if let Ok(meta) = fs::symlink_metadata(&journal) {
                        assert_eq!(meta.permissions().mode() & 0o777, 0o666);
                    }
                }
            });
            for _ in 0..500 {
                if look.is_finished() {
                    break;
                }
                make(&database).unwrap();
                fs::remove_file(&journal).unwrap();
            }
            stop.store(true, Ordering::Relaxed);
            look.join().unwrap();
        });
        assert_eq!(names(&root), ["a.db"]);
    }

    /// With a group that Compose cannot set, no one gets more than the database gives.
    #[test]
    fn a_group_that_is_not_the_one_of_the_database_gets_nothing() {
        use nix::sys::stat::{fstat, stat};

        let (_root, root) = root();
        let mut of = stat("/").unwrap();
        for (mode, expected) in [
            (0o640, 0o600),
            (0o660, 0o600),
            (0o604, 0o600),
            (0o644, 0o604),
            (0o646, 0o604),
            (0o664, 0o604),
        ] {
            let file: std::os::fd::OwnedFd = fs::File::create(root.join("new")).unwrap().into();
            of.st_mode = mode;
            share_as(&file, &of).unwrap();
            let meta = fstat(&file).unwrap();
            if meta.st_gid == of.st_gid {
                return; // Root, or a member of its group.
            }
            assert_eq!(meta.st_mode & 0o7777, expected, "{mode:o}");
        }
    }

    /// The adapter refuses a file out of the project, so nothing is made for it.
    #[test]
    fn no_journal_is_made_out_of_the_project() {
        let (_root, root) = root();
        let project = root.join("project");
        for folder in ["project", "project-2", "other"] {
            fs::create_dir(root.join(folder)).unwrap();
            fs::write(root.join(folder).join("a.db"), DATABASE).unwrap();
        }
        let of = |folder: &str| pair(&root.join(folder).join("a.db"));
        let start = |mounts: &[SealMount]| make_missing(mounts, &sources(mounts), &[], &project);
        for folder in ["project-2", "other"] {
            let mounts = of(folder);
            assert_eq!(to_make(&mounts, &project).count(), 0);
            start(&mounts).unwrap();
            assert_eq!(names(&root.join(folder)), ["a.db"], "{folder}");
        }
        start(&of("project")).unwrap();
        assert_eq!(names(&project), ["a.db", "a.db-journal"]);
    }

    #[test]
    fn only_the_journal_of_a_pair_of_written_files_is_made() {
        let (_root, root) = root();
        let database = root.join("a.db");
        fs::write(&database, DATABASE).unwrap();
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
        // The files are no database: a pair of names is not enough.
        for content in [
            &b"text"[..],
            b"SQLite format 3",
            b"SQLite format 4\0 and more",
        ] {
            let other = root.join("other");
            fs::write(&other, content).unwrap();
            made(&pair(&other), &[]).unwrap();
            assert!(!journal(&other).exists(), "{content:?}");
        }
        // A new database is an empty file.
        fs::write(root.join("empty.db"), "").unwrap();
        made(&pair(&root.join("empty.db")), &[]).unwrap();
        assert!(root.join("empty.db-journal").exists());
        // The database is missing: the refusal of a missing file names it.
        made(&pair(&root.join("new.db")), &[]).unwrap();
        assert!(!root.join("new.db-journal").exists());
    }

    #[test]
    fn a_database_that_no_seal_may_grant_gets_no_journal() {
        let (_root, root) = root();
        let target = root.join("target.db");
        fs::write(&target, DATABASE).unwrap();
        let folder = root.join("folder");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a.db"), DATABASE).unwrap();
        symlink(&target, root.join("link.db")).unwrap();
        symlink(&folder, root.join("other")).unwrap();
        fs::write(root.join("one.db"), DATABASE).unwrap();
        fs::hard_link(root.join("one.db"), root.join("two.db")).unwrap();
        fs::create_dir(root.join("no-file.db")).unwrap();
        // Compose does not read these as a database: the checks of the start refuse them.
        for database in ["link.db", "other/a.db", "no-file.db"] {
            let database = root.join(database);
            made(&pair(&database), &[]).unwrap();
            assert!(!journal(&database).exists(), "{}", database.display());
        }
        for (database, protected) in [
            ("one.db", vec![]),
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
        fs::write(&database, DATABASE).unwrap();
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
        fs::write(&database, DATABASE).unwrap();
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
        let database = file("a.db", DATABASE);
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
            .map(|index| write_to(&file(&format!("{index}.db"), DATABASE)))
            .collect();
        let line = note(&many).unwrap().notice().unwrap();
        assert!(line.contains("`files.7`), and 2 more. SQLite"), "{line}");
    }
}
