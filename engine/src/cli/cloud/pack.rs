// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What `iii cloud deploy` sends without `--commit` (the same archive as `iii-cloud deploy`): the folder as a gzip tarball under one top-level folder,
//! `src/`, as `uploads.create` takes it.
//!
//! Left out as git leaves it out: `.git` (anywhere), and what the `.gitignore` files of the folder ignore, each
//! for its own folder and the ones under it (the nearest decides, the last matching line of a file wins, `!`
//! takes a path back). In a git repository the `.gitignore` files of the folders above, up to the repository's
//! root, count too, then `.git/info/exclude` and the global excludes file (`core.excludesFile`); outside one,
//! the folder's own `.gitignore` files still do. `.iiicloudignore` at the root of the folder, in the same syntax,
//! comes before all of them (`!dist/` sends a folder git ignores). An ignored folder is not entered, so nothing
//! under it comes back, as in git. Sockets, FIFOs and devices are left out.
//!
//! The same files make the same bytes: entries sorted as git sorts a tree, time 0, uid and gid 0 and no owner names, mode
//! 0755 for folders and executable files and 0644 for other files, symbolic links kept as links (never followed,
//! mode 0777 as git writes them), a folder only when something under it is sent, and a gzip header without a
//! time or a name. Paths are UTF-8, never absolute nor with `..`, and no entry is a hard link or a special file:
//! the rules the server checks (`crates/build/src/source.rs`), which judges the archive anyway.
//!
//! Two things differ from `iii-cloud deploy`: `.iii/` at the root of the folder (the iii CLI's own
//! files: build bundles, the cloud files) is never sent, and the files `iii build --publish` wrote
//! there are sent in place of the compose file and lock they were built from (`built`). To an
//! environment built by its CI, those two files go alone ([`pack_files`]), in the same archive.

use super::CliError;
use flate2::Compression;
use flate2::write::GzEncoder;
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use tar::EntryType;

/// The most `uploads.create` takes, as sent (the server's `UPLOAD_MAX_BYTES`): 100 MiB.
pub const MAX_ARCHIVE: u64 = 100 << 20;
/// The build's limits on the archive unpacked (`Limits` of crates/build/src/source.rs): the bytes of the tar
/// stream, and its entries, the top-level folder included.
pub(super) const MAX_UNPACKED: u64 = 2 << 30;
pub(super) const MAX_ENTRIES: usize = 200_000;

/// The file of what not to send, at the root of the folder.
pub const IGNORE_FILE: &str = ".iiicloudignore";

/// An entry of the archive.
#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Dir,
    File {
        size: u64,
        executable: bool,
    },
    Link {
        target: String,
    },
    /// Bytes sent in place of the folder's file (what `iii build --publish` wrote).
    Data(Vec<u8>),
}

/// The paths to send, from the folder's root and `/` separated, a folder's ending in `/`: sorted as git sorts a
/// tree, each folder followed by what is in it (`lib.ts` before `lib/`, `lib/` before `lib/a.ts`).
type Entries = BTreeMap<String, Kind>;

/// The archive to send.
#[derive(Debug)]
pub struct Packed {
    pub archive: Vec<u8>,
    /// The regular files in it, as `Upload.files` counts them.
    pub files: usize,
}

/// Packs `dir` (which the caller names as `shown`), with `built` (path from the root, bytes) in
/// place of the folder's files at those paths, refusing an archive over `max` bytes before it is
/// sent.
pub fn pack(
    dir: &Path,
    shown: &str,
    max: u64,
    built: Vec<(String, Vec<u8>)>,
) -> Result<Packed, CliError> {
    let root = match fs::canonicalize(dir) {
        Ok(root) if root.is_dir() => root,
        Ok(_) => return Err(not_a_folder(shown, "it is not a folder")),
        Err(e) => return Err(not_a_folder(shown, &e.to_string())),
    };
    let mut entries = select(&root, ignore::gitignore::gitconfig_excludes_path())?;
    for (path, bytes) in built {
        entries.insert(path, Kind::Data(bytes));
    }
    let files = entries
        .values()
        .filter(|kind| matches!(kind, Kind::File { .. } | Kind::Data(_)))
        .count();
    if entries.is_empty() {
        return Err(refused(
            format!(
                "{shown} has no file to send: .gitignore and {IGNORE_FILE} leave out all of it."
            ),
            "Run it in the project's folder, or name that folder with --dir.",
        ));
    }
    // The build's limits, before anything is compressed.
    if entries.len() + 1 > MAX_ENTRIES {
        return Err(too_large(
            &entries,
            &format!(
                "{} files and folders, over the 200,000 iii cloud takes",
                entries.len() + 1
            ),
            Largest::Count,
        ));
    }
    let unpacked = tar_bytes(&entries);
    if unpacked > MAX_UNPACKED {
        return Err(too_large(
            &entries,
            &format!(
                "{} unpacked, over the {} iii cloud takes",
                size(unpacked),
                size(MAX_UNPACKED)
            ),
            Largest::Size,
        ));
    }
    let archive = archive(&root, &entries, max)?;
    Ok(Packed { archive, files })
}

/// Packs `files` (path from the root, bytes) alone, with the folders they are in, as [`pack`] packs
/// a folder: what `iii cloud deploy` sends to an environment built by its CI.
pub fn pack_files(files: Vec<(String, Vec<u8>)>, max: u64) -> Result<Packed, CliError> {
    let mut entries = Entries::new();
    for (path, bytes) in files {
        for (at, _) in path.match_indices('/') {
            entries.insert(path[..=at].to_owned(), Kind::Dir);
        }
        entries.insert(path, Kind::Data(bytes));
    }
    let files = entries
        .values()
        .filter(|kind| matches!(kind, Kind::Data(_)))
        .count();
    // Nothing is read from a folder: every file is `Data`.
    let archive = archive(Path::new(""), &entries, max)?;
    Ok(Packed { archive, files })
}

/// What is sent of `root`: every entry but `.git` and what the rules leave out. `global`: the global excludes
/// file (`core.excludesFile`), read inside a git repository only.
fn select(root: &Path, global: Option<PathBuf>) -> Result<Entries, CliError> {
    let rules = Rules::of(root, global);
    let mut entries = Entries::new();
    let mut levels = Vec::new();
    walk(root, "", &rules, &mut levels, &mut entries)?;
    Ok(entries)
}

/// The rules of the folder that are not met on the way down.
struct Rules {
    /// `.iiicloudignore`, before all the others.
    own: Gitignore,
    /// The `.gitignore` files of the folders above the root, up to the repository's root, nearest first.
    above: Vec<Gitignore>,
    /// `.git/info/exclude`, then the global excludes file.
    git: Vec<Gitignore>,
}

impl Rules {
    fn of(root: &Path, global: Option<PathBuf>) -> Self {
        let own = rules_of(root, &root.join(IGNORE_FILE));
        let mut above = Vec::new();
        let mut git = Vec::new();
        if let Some(top) = repository_root(root) {
            above = root
                .ancestors()
                .skip(1)
                .take_while(|dir| dir.starts_with(&top))
                .map(|dir| rules_of(dir, &dir.join(".gitignore")))
                .collect();
            if let Some(exclude) = info_exclude(&top) {
                git.push(rules_of(&top, &exclude));
            }
            if let Some(global) = global {
                git.push(rules_of(&top, &global));
            }
        }
        Self { own, above, git }
    }

    /// Whether `path` is left out: the first rules, nearest first, that say anything about it decide.
    fn ignores(&self, levels: &[Gitignore], path: &Path, is_dir: bool) -> bool {
        let nearest_first = std::iter::once(&self.own)
            .chain(levels.iter().rev())
            .chain(&self.above)
            .chain(&self.git);
        for rules in nearest_first {
            match rules.matched(path, is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => {}
            }
        }
        false
    }
}

/// The patterns of `file` (gitignore syntax), for the paths under `dir`. No file, no pattern; a line that is not
/// a valid pattern is skipped, as git skips it.
fn rules_of(dir: &Path, file: &Path) -> Gitignore {
    let mut builder = GitignoreBuilder::new(dir);
    if file.is_file() {
        let _ = builder.add(file);
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

/// The working tree of the git repository the folder is in: the nearest folder, itself or above, with a `.git`.
fn repository_root(root: &Path) -> Option<PathBuf> {
    root.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_owned)
}

/// `info/exclude` of the repository whose working tree is `top`. A `.git` file (a worktree, a submodule) names
/// the git folder, whose `commondir` names the one it shares.
fn info_exclude(top: &Path) -> Option<PathBuf> {
    let dot_git = top.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = fs::read_to_string(&dot_git).ok()?;
        let named = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?;
        top.join(named.trim())
    };
    let common = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(common) => git_dir.join(common.trim()),
        Err(_) => git_dir,
    };
    Some(common.join("info").join("exclude"))
}

/// Adds what is sent of `dir`, whose path from the root is `prefix` (empty, or ending in `/`), with `levels` the
/// `.gitignore` files of the folders it is in. True when something is.
fn walk(
    dir: &Path,
    prefix: &str,
    rules: &Rules,
    levels: &mut Vec<Gitignore>,
    entries: &mut Entries,
) -> Result<bool, CliError> {
    let shown = if prefix.is_empty() {
        "the folder".to_owned()
    } else {
        prefix.to_owned()
    };
    let listing = fs::read_dir(dir).map_err(|e| unreadable(&shown, &e))?;
    levels.push(rules_of(dir, &dir.join(".gitignore")));
    let mut sent = false;
    for item in listing {
        let item = item.map_err(|e| unreadable(&shown, &e))?;
        let name = item.file_name();
        // `.iii/` at the root holds the iii CLI's own files, not the project's.
        if name == ".git" || (prefix.is_empty() && name == ".iii") {
            continue;
        }
        let path = item.path();
        // Not followed: a symbolic link is one, whatever it points to.
        let kind = item
            .file_type()
            .map_err(|e| unreadable(&format!("{prefix}{}", name.to_string_lossy()), &e))?;
        // git matches a symbolic link as a file, `dir/` never matching it.
        if rules.ignores(levels, &path, kind.is_dir()) {
            continue;
        }
        if !(kind.is_dir() || kind.is_file() || kind.is_symlink()) {
            continue; // a socket, a FIFO, a device
        }
        let Some(name) = name.to_str() else {
            return Err(not_utf8(&format!("{prefix}{}", name.to_string_lossy())));
        };
        let relative = format!("{prefix}{name}");
        if kind.is_dir() {
            let relative = format!("{relative}/");
            if walk(&path, &relative, rules, levels, entries)? {
                entries.insert(relative, Kind::Dir);
                sent = true;
            }
        } else if kind.is_symlink() {
            let target = fs::read_link(&path).map_err(|e| unreadable(&relative, &e))?;
            let Some(target) = target.to_str() else {
                return Err(not_utf8(&format!("the target of {relative}")));
            };
            let target = if cfg!(windows) {
                target.replace('\\', "/")
            } else {
                target.to_owned()
            };
            entries.insert(relative, Kind::Link { target });
            sent = true;
        } else {
            let meta = item.metadata().map_err(|e| unreadable(&relative, &e))?;
            entries.insert(
                relative,
                Kind::File {
                    size: meta.len(),
                    executable: executable(&meta),
                },
            );
            sent = true;
        }
    }
    levels.pop();
    Ok(sent)
}

#[cfg(unix)]
fn executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    // The owner's bit, as git reads it.
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn executable(_: &fs::Metadata) -> bool {
    false
}

/// The bytes of the tar stream of `entries` under `src/`: a header each (long paths add one), contents padded
/// to 512 bytes, and the two blocks that end it.
fn tar_bytes(entries: &Entries) -> u64 {
    let entry = |path: &str, size: u64| {
        let long = if path.len() + 4 >= 100 {
            512 + (path.len() as u64 + 5).div_ceil(512) * 512
        } else {
            0
        };
        512 + long + size.div_ceil(512) * 512
    };
    entries
        .iter()
        .map(|(path, kind)| match kind {
            Kind::File { size, .. } => entry(path, *size),
            Kind::Data(bytes) => entry(path, bytes.len() as u64),
            _ => entry(path, 0),
        })
        .sum::<u64>()
        + 512
        + 1024
}

/// The archive, as it is written; past `max` bytes it is refused.
struct Capped {
    bytes: Vec<u8>,
    max: u64,
    over: bool,
}

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if (self.bytes.len() + buf.len()) as u64 > self.max {
            self.over = true;
            return Err(io::Error::other(
                "the archive is over the most iii cloud takes",
            ));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A file as it is read, to tell one that changed while it was packed.
struct Counted<R> {
    inner: R,
    read: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}

fn header(kind: EntryType, mode: u32, size: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(size);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header
}

type Builder = tar::Builder<GzEncoder<Capped>>;

/// The gzip tarball of `entries` of `root` under `src/`.
fn archive(root: &Path, entries: &Entries, max: u64) -> Result<Vec<u8>, CliError> {
    let capped = Capped {
        bytes: Vec::new(),
        max,
        over: false,
    };
    let mut tar = tar::Builder::new(GzEncoder::new(capped, Compression::default()));
    let over = |tar: &Builder| tar.get_ref().get_ref().over;
    let refused = || {
        too_large(
            entries,
            &format!("over {} packed, the most iii cloud takes", size(max)),
            Largest::Size,
        )
    };
    let failed = |tar: &Builder, path: &str, e: io::Error| {
        if over(tar) {
            refused()
        } else {
            unreadable(path, &e)
        }
    };
    tar.append_data(
        &mut header(EntryType::Directory, 0o755, 0),
        "src/",
        io::empty(),
    )
    .map_err(|e| failed(&tar, "the folder", e))?;
    for (path, kind) in entries {
        let name = format!("src/{path}");
        match kind {
            Kind::Dir => tar
                .append_data(
                    &mut header(EntryType::Directory, 0o755, 0),
                    &name,
                    io::empty(),
                )
                .map_err(|e| failed(&tar, path, e))?,
            Kind::Link { target } => tar
                .append_link(&mut header(EntryType::Symlink, 0o777, 0), &name, target)
                .map_err(|e| failed(&tar, path, e))?,
            Kind::File { size, executable } => {
                let file = fs::File::open(root.join(path)).map_err(|e| unreadable(path, &e))?;
                let mut data = Counted {
                    inner: file.take(*size),
                    read: 0,
                };
                let mode = if *executable { 0o755 } else { 0o644 };
                tar.append_data(
                    &mut header(EntryType::Regular, mode, *size),
                    &name,
                    &mut data,
                )
                .map_err(|e| failed(&tar, path, e))?;
                if data.read != *size {
                    return Err(CliError::failed(format!(
                        "{path} changed while it was packed. Run it again once nothing writes in the folder."
                    )));
                }
            }
            Kind::Data(bytes) => tar
                .append_data(
                    &mut header(EntryType::Regular, 0o644, bytes.len() as u64),
                    &name,
                    bytes.as_slice(),
                )
                .map_err(|e| failed(&tar, path, e))?,
        }
    }
    // The two blocks that end the tar stream, then the end of the gzip stream, each checked against `max`.
    tar.finish().map_err(|e| failed(&tar, "the archive", e))?;
    let mut gzip = tar
        .into_inner()
        .map_err(|e| unreadable("the archive", &e))?;
    gzip.try_finish().map_err(|e| {
        if gzip.get_ref().over {
            refused()
        } else {
            unreadable("the archive", &e)
        }
    })?;
    let capped = gzip.finish().map_err(|e| unreadable("the archive", &e))?;
    Ok(capped.bytes)
}

/// What a refusal names as the largest parts of the folder.
#[derive(Clone, Copy)]
enum Largest {
    Size,
    Count,
}

/// The code is over a limit: exit 2, with what to leave out and where.
fn too_large(entries: &Entries, what: &str, by: Largest) -> CliError {
    // Each top-level file or folder, its files' bytes and its entries.
    let mut parts: HashMap<String, (u64, u64)> = HashMap::new();
    for (path, kind) in entries {
        let part = match path.split_once('/') {
            Some((top, _)) => format!("{top}/"),
            None => path.clone(),
        };
        let bytes = match kind {
            Kind::File { size, .. } => *size,
            Kind::Data(data) => data.len() as u64,
            _ => 0,
        };
        let total = parts.entry(part).or_default();
        total.0 += bytes;
        total.1 += 1;
    }
    let mut parts: Vec<_> = parts.into_iter().collect();
    let weight = |(bytes, count): &(u64, u64)| match by {
        Largest::Size => *bytes,
        Largest::Count => *count,
    };
    parts.sort_by(|a, b| weight(&b.1).cmp(&weight(&a.1)).then_with(|| a.0.cmp(&b.0)));
    let largest = parts
        .iter()
        .take(3)
        .map(|(part, total)| match by {
            Largest::Size => format!("{part} ({})", size(total.0)),
            Largest::Count => format!("{part} ({} entries)", total.1),
        })
        .collect::<Vec<_>>()
        .join(", ");
    refused(
        format!("The code to send is {what}."),
        &format!(
            "Leave out what the build does not need, such as dependencies and build outputs, in a {IGNORE_FILE} \
             file at the root of the folder (gitignore syntax). The largest here: {largest}."
        ),
    )
}

/// Exit 2: what is wrong, then what to do.
fn refused(message: String, fix: &str) -> CliError {
    CliError::usage(format!("{message} {fix}"))
}

fn not_a_folder(shown: &str, why: &str) -> CliError {
    refused(
        format!("Can't send {shown}: {why}."),
        "Name the project's folder with --dir, or run it there.",
    )
}

fn unreadable(path: &str, e: &io::Error) -> CliError {
    refused(
        format!("Can't read {path} to send it: {e}."),
        &format!(
            "Leave it out in {IGNORE_FILE} at the root of the folder (gitignore syntax), or let the CI's user read it."
        ),
    )
}

fn not_utf8(path: &str) -> CliError {
    refused(
        format!("Can't send {path}: its name is not UTF-8, which iii cloud requires."),
        &format!(
            "Rename it, or leave it out in {IGNORE_FILE} at the root of the folder (gitignore syntax)."
        ),
    )
}

/// Bytes for a person: `312 bytes`, `4.2 KB`, `3.2 MB` (in powers of 1024, as the limits are).
pub fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} byte{}", if bytes == 1 { "" } else { "s" });
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < 3 {
        value /= 1024.0;
        unit += 1;
    }
    let unit = ["KB", "MB", "GB", "TB"][unit];
    if (value * 10.0).round() % 10.0 == 0.0 {
        format!("{value:.0} {unit}")
    } else {
        format!("{value:.1} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;

    /// Writes `files` (path, contents) under `root`, making their folders.
    fn write(root: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    /// The paths `select` sends of `root`, without the global excludes file.
    fn sent(root: &Path) -> Vec<String> {
        let root = fs::canonicalize(root).unwrap();
        select(&root, None).unwrap().into_keys().collect()
    }

    /// An entry of an archive as read back: path, type, mode, mtime, uid and gid, link target, contents.
    #[derive(Debug, PartialEq)]
    struct Seen {
        path: String,
        kind: EntryType,
        mode: u32,
        mtime: u64,
        owner: (u64, u64),
        link: Option<String>,
        text: String,
    }

    fn read(archive: &[u8]) -> Vec<Seen> {
        let mut tar = tar::Archive::new(GzDecoder::new(archive));
        tar.entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let header = entry.header().clone();
                let mut text = String::new();
                entry.read_to_string(&mut text).unwrap();
                Seen {
                    path: entry.path().unwrap().to_str().unwrap().to_owned(),
                    kind: header.entry_type(),
                    mode: header.mode().unwrap(),
                    mtime: header.mtime().unwrap(),
                    owner: (header.uid().unwrap(), header.gid().unwrap()),
                    link: entry
                        .link_name()
                        .unwrap()
                        .map(|l| l.to_str().unwrap().to_owned()),
                    text,
                }
            })
            .collect()
    }

    #[test]
    fn nested_gitignore_files_count_for_their_own_folder_as_in_git() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                (".gitignore", "*.log\nbuild/\n!keep.log\n/root-only.txt\n"),
                ("a.log", ""),
                ("keep.log", ""),
                ("root-only.txt", ""),
                ("build/out.js", ""),
                ("app/main.ts", ""),
                ("app/root-only.txt", ""),
                ("app/build/out.js", ""),
                // A nearer file decides: it takes the logs back and leaves its secret out.
                ("app/.gitignore", "secret.txt\n!*.log\n/here-only.txt\n"),
                ("app/x.log", ""),
                ("app/secret.txt", ""),
                ("app/here-only.txt", ""),
                ("app/deeper/here-only.txt", ""),
                ("app/deeper/secret.txt", ""),
                // A folder left out is not entered: `!` under it takes nothing back.
                ("build/.gitignore", "!*\n"),
                // Everything ignored: the folder is not sent either.
                ("logs/today.log", ""),
            ],
        );
        assert_eq!(
            sent(dir.path()),
            [
                ".gitignore",
                "app/",
                "app/.gitignore",
                "app/deeper/",
                "app/deeper/here-only.txt",
                "app/main.ts",
                "app/root-only.txt",
                "app/x.log",
                "keep.log",
            ]
        );
    }

    #[test]
    fn iiicloudignore_at_the_root_comes_before_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                (".gitignore", "dist/\n.env\n"),
                (
                    ".iiicloudignore",
                    "# not for the build\ndocs/\n*.mp4\n!dist/\n",
                ),
                ("dist/app.js", ""),
                ("docs/guide.md", ""),
                ("media/intro.mp4", ""),
                (".env", "SECRET=1"),
                ("main.ts", ""),
                // Only the root's counts.
                ("media/.iiicloudignore", "*\n"),
                ("media/logo.svg", ""),
            ],
        );
        assert_eq!(
            sent(dir.path()),
            [
                ".gitignore",
                ".iiicloudignore",
                "dist/",
                "dist/app.js",
                "main.ts",
                "media/",
                "media/.iiicloudignore",
                "media/logo.svg",
            ]
        );
    }

    #[test]
    fn git_folders_are_never_sent() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                (".git/config", ""),
                (".git/HEAD", ""),
                ("main.ts", ""),
                // A submodule's `.git` is a file; a nested repository's a folder.
                ("vendor/lib/.git", "gitdir: ../../.git/modules/lib\n"),
                ("vendor/lib/lib.ts", ""),
                ("nested/.git/HEAD", ""),
                ("nested/a.ts", ""),
            ],
        );
        assert_eq!(
            sent(dir.path()),
            [
                "main.ts",
                "nested/",
                "nested/a.ts",
                "vendor/",
                "vendor/lib/",
                "vendor/lib/lib.ts"
            ]
        );
    }

    #[test]
    fn in_a_repository_the_rules_above_the_folder_and_git_s_own_count_too() {
        let repo = tempfile::tempdir().unwrap();
        write(
            repo.path(),
            &[
                (".git/HEAD", ""),
                (".git/info/exclude", "*.secret\n"),
                (".gitignore", "node_modules/\n/services/orders/tmp/\n"),
                ("services/.gitignore", "*.bak\n"),
                ("services/orders/main.ts", ""),
                ("services/orders/node_modules/x/index.js", ""),
                ("services/orders/tmp/a", ""),
                ("services/orders/old.bak", ""),
                ("services/orders/key.secret", ""),
                ("services/orders/notes.private", ""),
            ],
        );
        let global = repo.path().join("global-ignore");
        fs::write(&global, "*.private\n").unwrap();
        let root = fs::canonicalize(repo.path().join("services/orders")).unwrap();
        let kept: Vec<_> = select(&root, Some(global)).unwrap().into_keys().collect();
        assert_eq!(kept, ["main.ts"]);

        // A worktree's `.git` is a file naming its git folder, whose `commondir` names the shared one.
        let work = tempfile::tempdir().unwrap();
        write(
            work.path(),
            &[
                ("tree/.git", "gitdir: ../git/worktrees/tree\n"),
                ("git/worktrees/tree/commondir", "../..\n"),
                ("git/info/exclude", "*.secret\n"),
                ("tree/key.secret", ""),
                ("tree/main.ts", ""),
            ],
        );
        assert_eq!(sent(&work.path().join("tree")), ["main.ts"]);
    }

    #[test]
    fn outside_a_repository_the_folder_s_own_gitignore_files_still_count() {
        let parent = tempfile::tempdir().unwrap();
        write(
            parent.path(),
            &[
                // No `.git` anywhere: the folder above is not the project's.
                (".gitignore", "*.ts\n"),
                ("project/.gitignore", "node_modules/\n"),
                ("project/main.ts", ""),
                ("project/node_modules/x/index.js", ""),
            ],
        );
        assert_eq!(
            sent(&parent.path().join("project")),
            [".gitignore", "main.ts"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn links_stay_links_and_special_files_and_odd_names_are_handled() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("lib/real.ts", "export {}"), ("main.ts", "")]);
        std::os::unix::fs::symlink("lib", dir.path().join("linked")).unwrap();
        std::os::unix::fs::symlink("../outside", dir.path().join("lib/out")).unwrap();
        // A socket is left out.
        let _socket = std::os::unix::net::UnixListener::bind(dir.path().join("dev.sock")).unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let entries = select(&root, None).unwrap();
        assert_eq!(
            entries.get("linked"),
            Some(&Kind::Link {
                target: "lib".to_owned()
            }),
            "never followed"
        );
        assert!(!entries.contains_key("linked/real.ts"));
        assert!(!entries.contains_key("dev.sock"));
        assert_eq!(
            entries.get("lib/out"),
            Some(&Kind::Link {
                target: "../outside".to_owned()
            })
        );

        // A name that is not UTF-8: exit 2, unless it is left out.
        let odd = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
        fs::write(dir.path().join(odd), "").unwrap();
        let fail = select(&root, None).unwrap_err();
        assert_eq!(fail.code, 2);
        assert!(fail.message.contains("not UTF-8"), "{}", fail.message);
        assert!(fail.message.contains(IGNORE_FILE), "{}", fail.message);
        fs::write(dir.path().join(IGNORE_FILE), "caf*.txt\n").unwrap();
        assert!(select(&root, None).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn the_archive_is_the_same_bytes_for_the_same_files_under_src() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                ("worker-compose.yaml", "workers: {}\n"),
                ("bin/run.sh", "#!/bin/sh\n"),
                ("lib/a.ts", "a"),
                ("lib.ts", "b"),
                ("empty/.gitignore", "*\n!.gitignore\n"),
            ],
        );
        let script = dir.path().join("bin/run.sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(dir.path().join("lib.ts"), fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink("lib/a.ts", dir.path().join("alias.ts")).unwrap();
        let long = format!("{}/deep.ts", "nested-folder-name".repeat(8));
        write(dir.path(), &[(&long, "deep")]);

        let first = pack(dir.path(), "the folder", MAX_ARCHIVE, vec![]).unwrap();
        assert_eq!(
            first.files, 6,
            "regular files: links and folders are not counted"
        );
        // Another time stamp, the same bytes.
        fs::write(dir.path().join("lib/a.ts"), "a").unwrap();
        let second = pack(dir.path(), "the folder", MAX_ARCHIVE, vec![]).unwrap();
        assert_eq!(first.archive, second.archive);
        // A gzip header without a time or a name.
        assert_eq!(
            &first.archive[..10],
            &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255]
        );

        let entries = read(&first.archive);
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        let long = format!("src/{long}");
        assert_eq!(
            paths,
            [
                "src/",
                "src/alias.ts",
                "src/bin/",
                "src/bin/run.sh",
                "src/empty/",
                "src/empty/.gitignore",
                "src/lib.ts",
                "src/lib/",
                "src/lib/a.ts",
                &format!("src/{}/", "nested-folder-name".repeat(8)),
                &long,
                "src/worker-compose.yaml",
            ]
        );
        for entry in &entries {
            assert_eq!((entry.mtime, entry.owner), (0, (0, 0)), "{entry:?}");
            let mode = match entry.kind {
                EntryType::Directory => 0o755,
                EntryType::Symlink => 0o777,
                EntryType::Regular if entry.path == "src/bin/run.sh" => 0o755,
                EntryType::Regular => 0o644,
                other => panic!("{other:?} in the archive"),
            };
            assert_eq!(entry.mode, mode, "{}", entry.path);
        }
        let alias = entries.iter().find(|e| e.path == "src/alias.ts").unwrap();
        assert_eq!(
            (alias.kind, alias.link.as_deref()),
            (EntryType::Symlink, Some("lib/a.ts"))
        );
        let yaml = entries
            .iter()
            .find(|e| e.path == "src/worker-compose.yaml")
            .unwrap();
        assert_eq!(yaml.text, "workers: {}\n");
    }

    #[test]
    fn an_archive_over_the_limit_is_refused_before_it_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        // Bytes that don't compress (xorshift), 64 KiB of them.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let noise: Vec<u8> = (0..65536)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        fs::create_dir_all(dir.path().join("data")).unwrap();
        fs::write(dir.path().join("data/noise.bin"), &noise).unwrap();
        write(dir.path(), &[("main.ts", "export {}")]);
        let fail = pack(dir.path(), "the folder", 32 * 1024, vec![]).unwrap_err();
        assert_eq!(fail.code, 2);
        assert_eq!(
            fail.message,
            "The code to send is over 32 KB packed, the most iii cloud takes. Leave out what the build does \
             not need, such as dependencies and build outputs, in a .iiicloudignore file at the root of the folder \
             (gitignore syntax). The largest here: data/ (64 KB), main.ts (9 bytes)."
        );
        // Under the limit it packs.
        assert!(pack(dir.path(), "the folder", MAX_ARCHIVE, vec![]).is_ok());
    }

    #[test]
    fn a_folder_that_is_not_one_or_has_nothing_to_send_exits_2() {
        let dir = tempfile::tempdir().unwrap();
        let fail = pack(&dir.path().join("missing"), "missing", MAX_ARCHIVE, vec![]).unwrap_err();
        assert_eq!(fail.code, 2);
        assert!(
            fail.message.starts_with("Can't send missing: "),
            "{}",
            fail.message
        );

        write(dir.path(), &[(".gitignore", "*\n"), ("a.ts", "")]);
        let fail = pack(dir.path(), "the current folder", MAX_ARCHIVE, vec![]).unwrap_err();
        assert_eq!(fail.code, 2);
        assert!(
            fail.message.contains("has no file to send"),
            "{}",
            fail.message
        );
    }

    #[test]
    fn the_iii_folder_at_the_root_stays_and_built_files_take_the_place_of_the_source() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                ("worker-compose.yaml", "path"),
                ("worker-compose.lock", "old"),
                (".iii/build/api.tar.gz", "bundle"),
                (".iii/cloud/worker-compose.yaml", "published"),
                ("api/.iii/keep.txt", "deeper is the project's"),
            ],
        );
        let built = vec![
            ("worker-compose.yaml".to_owned(), b"published".to_vec()),
            ("worker-compose.lock".to_owned(), b"pinned".to_vec()),
        ];
        let packed = pack(dir.path(), "the folder", MAX_ARCHIVE, built).unwrap();
        let entries = read(&packed.archive);
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "src/",
                "src/api/",
                "src/api/.iii/",
                "src/api/.iii/keep.txt",
                "src/worker-compose.lock",
                "src/worker-compose.yaml",
            ]
        );
        let text = |path: &str| &entries.iter().find(|e| e.path == path).unwrap().text;
        assert_eq!(text("src/worker-compose.yaml"), "published");
        assert_eq!(text("src/worker-compose.lock"), "pinned");
        assert_eq!(packed.files, 3);
    }

    #[test]
    fn files_alone_go_under_src_with_their_folders_and_make_the_same_bytes() {
        let files = || {
            vec![
                (
                    "apps/api/worker-compose.yaml".to_owned(),
                    b"published".to_vec(),
                ),
                (
                    "apps/api/worker-compose.lock".to_owned(),
                    b"pinned".to_vec(),
                ),
            ]
        };
        let packed = pack_files(files(), MAX_ARCHIVE).unwrap();
        assert_eq!(packed.files, 2);
        let entries = read(&packed.archive);
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.path.as_str(), e.kind, e.mode, e.text.as_str()))
                .collect::<Vec<_>>(),
            [
                ("src/", EntryType::Directory, 0o755, ""),
                ("src/apps/", EntryType::Directory, 0o755, ""),
                ("src/apps/api/", EntryType::Directory, 0o755, ""),
                (
                    "src/apps/api/worker-compose.lock",
                    EntryType::Regular,
                    0o644,
                    "pinned"
                ),
                (
                    "src/apps/api/worker-compose.yaml",
                    EntryType::Regular,
                    0o644,
                    "published"
                ),
            ]
        );
        assert!(entries.iter().all(|e| e.mtime == 0 && e.owner == (0, 0)));
        assert_eq!(
            pack_files(files(), MAX_ARCHIVE).unwrap().archive,
            packed.archive
        );
    }

    #[test]
    fn sizes_read_as_a_person_reads_them() {
        for (bytes, shown) in [
            (0, "0 bytes"),
            (1, "1 byte"),
            (1023, "1023 bytes"),
            (4300, "4.2 KB"),
            (3_355_443, "3.2 MB"),
            (65536, "64 KB"),
            (MAX_ARCHIVE, "100 MB"),
            (MAX_UNPACKED, "2 GB"),
        ] {
            assert_eq!(size(bytes), shown, "{bytes}");
        }
    }
}
