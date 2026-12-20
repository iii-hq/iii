// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii-cloud unpack`: restore, on this machine, a package that `package --output-file` wrote, into a new folder. No
//! API key, no network, nothing of iii cloud: the package holds source code only, never an environment's data,
//! secrets or settings.
//!
//! Nothing is written before the package's SHA-256 matches `--digest`. The files go into a private temporary folder
//! next to the destination, which takes the destination's name in one move the system refuses when anything is
//! there (even an empty folder made in the meantime), and only once every entry is in and the gzip stream ended
//! with a matching CRC: a failure leaves nothing behind. Nothing is ever replaced or merged.
//!
//! Refused, with nothing published: a path that is not plain and relative under `src/`, an entry that is not a file,
//! a folder or a link, a link that is absolute or leads out of the folder (or through another link of the package),
//! two entries for one path, PAX or sparse headers, data after the end, and a package over the limits `deploy`
//! packs to or with long names and link targets over theirs (refused by their declared size, before they are read).

use super::CliError;
use super::fail::{Exit, Fail};
use super::out::{self, Out, Paint};
use super::{inventory, pack, package};
use clap::Args;
use flate2::bufread::GzDecoder;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use tar::EntryType;

/// The most an unpack takes: the limits `pack` packs to, and a bound on the GNU long names and link targets the tar
/// reader holds in memory.
#[derive(Clone, Copy)]
struct Limits {
    archive: u64,
    entries: usize,
    unpacked: u64,
    /// The most one long name or link target may declare.
    extension: u64,
    /// The most all long names and link targets together may declare.
    metadata: u64,
}

const LIMITS: Limits = Limits {
    archive: pack::MAX_ARCHIVE,
    entries: pack::MAX_ENTRIES,
    unpacked: pack::MAX_UNPACKED,
    extension: 64 << 10,
    metadata: 64 << 20,
};

#[derive(Args, Debug, Clone)]
pub struct UnpackArgs {
    /// The package file, as `iii cloud package --output-file` wrote it.
    #[arg(long, value_name = "FILE")]
    pub file: PathBuf,

    /// The SHA-256 `package` printed for it, sha256:<64 hex> (the hex alone is taken too). Nothing is
    /// written unless the file matches.
    #[arg(long, value_name = "DIGEST", value_parser = digest)]
    pub digest: String,

    /// The new folder to restore into; its parent must exist, and it must not. Nothing is ever
    /// replaced or merged.
    #[arg(long, value_name = "PATH")]
    pub dir: PathBuf,

    /// Print the result as JSON on stdout; the lines go to stderr.
    #[arg(long)]
    pub json: bool,
}

/// A digest as `package` prints it: `sha256:` and 64 hexadecimal characters, lowercased.
fn digest(value: &str) -> Result<String, String> {
    let hex = value.strip_prefix("sha256:").unwrap_or(value);
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(format!("sha256:{}", hex.to_ascii_lowercase()))
    } else {
        Err("expected sha256: and 64 hexadecimal characters, as package prints it".into())
    }
}

pub fn run(out: &Out, args: &UnpackArgs) -> Result<Exit, CliError> {
    let target = destination(&args.dir)?;
    let archive = read(&args.file, LIMITS)?;
    let digest = package::digest(&archive);
    if digest != args.digest {
        return Err(Fail::new(
            Exit::Failed,
            "DIGEST_MISMATCH",
            "The package's SHA-256 is not the --digest given: it changed, or it is another package. Nothing was written.",
            Some("Pass the digest package printed when it wrote this file."),
        )
        .into());
    }
    let restored = restore(&archive, &target, LIMITS)?;
    let sensitive: Vec<String> = restored
        .iter()
        .filter(|p| inventory::sensitive(p))
        .cloned()
        .collect();
    let bytes = archive.len() as u64;
    out.line(&format!(
        "{} {} files into {}, {digest} verified",
        out.paint(Paint::Green, "Restored"),
        restored.len(),
        out::safe(&args.dir.display().to_string())
    ));
    if !sensitive.is_empty() {
        out.line(&out.paint(
            Paint::Red,
            "These paths may hold secrets; they were restored as the package has them:",
        ));
        for path in &sensitive {
            out.line(&format!("  {}", out.paint(Paint::Red, &out::safe(path))));
        }
    }
    out.line(&out.paint(
        Paint::Dim,
        "Source code only: no data, secret or setting of iii cloud is in a package.",
    ));
    out.json(&report(&restored, bytes, &digest, &sensitive));
    Ok(Exit::Done)
}

/// The result for `--json`: these fields and nothing else.
fn report(paths: &[String], bytes: u64, digest: &str, sensitive: &[String]) -> Value {
    json!({
        "files": paths.len(),
        "bytes": bytes,
        "digest": digest,
        "paths": paths,
        "sensitive_paths": sensitive,
    })
}

/// The destination as it will be written: its folder, which must exist, resolved, and its name, which must be free.
fn destination(dir: &Path) -> Result<PathBuf, Fail> {
    let Some(Component::Normal(name)) = dir.components().next_back() else {
        return Err(Fail::new(
            Exit::Usage,
            "DIR_NOT_A_FOLDER_NAME",
            "--dir must name a new folder.",
            Some("Pass a path such as ../app-restored."),
        ));
    };
    let parent = match dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let folder = match fs::canonicalize(parent) {
        Ok(folder) if folder.is_dir() => folder,
        _ => {
            return Err(Fail::new(
                Exit::Usage,
                "DIR_PARENT_MISSING",
                "The folder that would hold --dir doesn't exist.",
                Some("Create it first, or pass a folder inside one that exists."),
            ));
        }
    };
    let target = folder.join(name);
    if fs::symlink_metadata(&target).is_ok() {
        return Err(exists());
    }
    Ok(target)
}

/// The package's bytes, refused over `limits.archive` before they are read.
fn read(file: &Path, limits: Limits) -> Result<Vec<u8>, Fail> {
    let opened = fs::File::open(file).map_err(|e| io("The package can't be read", &e))?;
    let meta = opened
        .metadata()
        .map_err(|e| io("The package can't be read", &e))?;
    if !meta.is_file() {
        return Err(Fail::new(
            Exit::Usage,
            "PACKAGE_NOT_A_FILE",
            "--file must be a package file.",
            Some("Pass the file package --output-file wrote."),
        ));
    }
    if meta.len() > limits.archive {
        return Err(too_large("the package is larger than deploy sends"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    opened
        .take(limits.archive + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io("The package can't be read", &e))?;
    if bytes.len() as u64 > limits.archive {
        return Err(too_large("the package is larger than deploy sends"));
    }
    Ok(bytes)
}

/// Unpacks `archive` into a temporary folder beside `target`, then moves it to `target` in one step the system
/// refuses when anything is there, an empty folder or a link made in the meantime included.
fn restore(archive: &[u8], target: &Path, limits: Limits) -> Result<Vec<String>, Fail> {
    let folder = target.parent().expect("a destination has a folder");
    let temp = tempfile::Builder::new()
        .prefix(".iii-cloud-unpack-")
        .tempdir_in(folder)
        .map_err(|e| io("The folder can't be written", &e))?;
    let restored = extract(archive, temp.path(), limits)?;
    match publish(temp.path(), target) {
        Ok(()) => {
            let _ = temp.keep();
            Ok(restored)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(exists()),
        Err(_) if fs::symlink_metadata(target).is_ok() => Err(exists()),
        Err(e) => Err(io("The folder can't be published", &e)),
    }
}

/// Moves the folder `from` to `to` only when nothing is at `to`: `renameat2(RENAME_NOREPLACE)` on Linux,
/// `renameatx_np(RENAME_EXCL)` on macOS, both through rustix.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn publish(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

/// Moves the folder `from` to `to` only when nothing is at `to`: `MoveFileExW` without
/// `MOVEFILE_REPLACE_EXISTING` fails when `to` exists.
#[cfg(windows)]
fn publish(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let wide =
        |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain(Some(0)).collect() };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both are NUL-terminated UTF-16 strings that live through the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// No move that refuses to replace is known here: nothing is published.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn publish(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// What [`Guard`] refused, read back once the tar reader fails on it.
#[derive(Clone, Copy, Debug)]
enum Trip {
    /// A GNU long name or link target over `Limits::extension`, or all of them over `Limits::metadata`.
    TooLarge,
    /// A header `pack` never writes and the tar reader would read more into (PAX, GNU sparse), or a size that is not
    /// a number.
    Unexpected,
}

const BLOCK: usize = 512;

/// The tar stream as the tar reader gets it: each header is read whole and checked before the reader has a byte of
/// it. A GNU long name or link target, which the reader holds in memory, is refused by its declared size before any
/// of it is read or allocated; PAX headers, which could change where the next header starts, are refused outright.
struct Guard<'a, R> {
    inner: R,
    limits: Limits,
    /// The data of the current entry still to pass, its padding included.
    data: u64,
    header: [u8; BLOCK],
    /// How much of `header` the reader has had: `BLOCK` when none is pending.
    served: usize,
    /// The declared sizes of every long name and link target so far.
    metadata: u64,
    trip: &'a Cell<Option<Trip>>,
}

impl<'a, R: Read> Guard<'a, R> {
    fn new(inner: R, limits: Limits, trip: &'a Cell<Option<Trip>>) -> Self {
        Self {
            inner,
            limits,
            data: 0,
            header: [0; BLOCK],
            served: BLOCK,
            metadata: 0,
            trip,
        }
    }

    fn refuse(&self, trip: Trip) -> io::Error {
        self.trip.set(Some(trip));
        io::Error::new(io::ErrorKind::InvalidData, "a refused tar header")
    }

    /// Checks the header just read and sets how much data follows it.
    fn check(&mut self) -> io::Result<()> {
        if self.header.iter().all(|b| *b == 0) {
            self.data = 0;
            return Ok(());
        }
        let Some(size) = number(&self.header[124..136]) else {
            return Err(self.refuse(Trip::Unexpected));
        };
        match self.header[156] {
            b'x' | b'g' | b'S' => return Err(self.refuse(Trip::Unexpected)),
            b'L' | b'K' => {
                self.metadata = self.metadata.saturating_add(size);
                if size > self.limits.extension || self.metadata > self.limits.metadata {
                    return Err(self.refuse(Trip::TooLarge));
                }
            }
            _ => {}
        }
        let Some(data) = size.div_ceil(BLOCK as u64).checked_mul(BLOCK as u64) else {
            return Err(self.refuse(Trip::Unexpected));
        };
        self.data = data;
        Ok(())
    }
}

impl<R: Read> Read for Guard<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.served < BLOCK {
            let n = buf.len().min(BLOCK - self.served);
            buf[..n].copy_from_slice(&self.header[self.served..self.served + n]);
            self.served += n;
            return Ok(n);
        }
        if self.data > 0 {
            let most = buf
                .len()
                .min(usize::try_from(self.data).unwrap_or(usize::MAX));
            let n = self.inner.read(&mut buf[..most])?;
            self.data -= n as u64;
            return Ok(n);
        }
        let mut filled = 0;
        while filled < BLOCK {
            match self.inner.read(&mut self.header[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        match filled {
            0 => return Ok(0),
            BLOCK => {}
            _ => return Err(io::ErrorKind::UnexpectedEof.into()),
        }
        self.check()?;
        self.served = 0;
        self.read(buf)
    }
}

/// A tar number field: octal digits (after spaces, up to a NUL or a space), or GNU base-256; `None` otherwise.
fn number(field: &[u8]) -> Option<u64> {
    if field[0] & 0x80 != 0 {
        if field[0] != 0x80 {
            return None;
        }
        return field[1..]
            .iter()
            .try_fold(0u64, |n, b| n.checked_mul(256)?.checked_add(u64::from(*b)));
    }
    let mut digits = field
        .iter()
        .skip_while(|b| **b == b' ')
        .take_while(|b| **b != 0 && **b != b' ')
        .peekable();
    digits.peek()?;
    digits.try_fold(0u64, |n, &b| match b {
        b'0'..=b'7' => n.checked_mul(8)?.checked_add(u64::from(b - b'0')),
        _ => None,
    })
}

/// Writes every entry of `archive` under `root`, links last, once all of them are known to stay inside and the gzip
/// stream has ended as it should (only zeros after the tar archive, a matching CRC and size, nothing after it);
/// returns the paths of the files and links, sorted.
fn extract(archive: &[u8], root: &Path, limits: Limits) -> Result<Vec<String>, Fail> {
    // A bound on what the gzip stream may expand to, headers included: a package can't be a bomb.
    let stream = limits.unpacked + limits.metadata + (limits.entries as u64 + 2) * 2048;
    let trip = Cell::new(None);
    let mut tar = tar::Archive::new(Guard::new(
        GzDecoder::new(archive).take(stream),
        limits,
        &trip,
    ));
    let broken = |e: &io::Error| match trip.get() {
        Some(Trip::TooLarge) => {
            too_large("its long names and link targets take more room than deploy packs")
        }
        Some(Trip::Unexpected) => Fail::new(
            Exit::Failed,
            "INVALID_ARCHIVE",
            "The package holds a tar header package never writes (PAX, sparse, or a size that is not a number). Nothing was written.",
            None,
        ),
        None => invalid(e),
    };
    let mut count = 0usize;
    let mut unpacked = 0u64;
    let mut paths = Vec::new();
    let mut links = Vec::new();
    for entry in tar.entries().map_err(|e| broken(&e))? {
        let mut entry = entry.map_err(|e| broken(&e))?;
        count += 1;
        if count > limits.entries {
            return Err(too_large("the package has more entries than deploy sends"));
        }
        let kind = entry.header().entry_type();
        let name = String::from_utf8(entry.path_bytes().into_owned()).map_err(|_| unsafe_name())?;
        let relative = inventory::relative(&name)
            .ok_or_else(unsafe_name)?
            .to_owned();
        match kind {
            EntryType::Directory => folders(root, &relative, true)?,
            _ if relative.is_empty() => return Err(unsafe_name()),
            EntryType::Regular => {
                let size = entry.header().size().map_err(|e| broken(&e))?;
                unpacked = unpacked.saturating_add(size);
                if unpacked > limits.unpacked {
                    return Err(too_large("the package unpacks to more than deploy sends"));
                }
                folders(root, &relative, false)?;
                let executable = entry.header().mode().map_err(|e| broken(&e))? & 0o100 != 0;
                let mut file = create(&local(root, &relative), executable)?;
                let written = io::copy(&mut entry, &mut file).map_err(|e| broken(&e))?;
                if written != size {
                    return Err(invalid(&io::Error::from(io::ErrorKind::UnexpectedEof)));
                }
                paths.push(relative);
            }
            EntryType::Symlink => {
                let target = entry
                    .link_name_bytes()
                    .and_then(|t| String::from_utf8(t.into_owned()).ok())
                    .ok_or_else(dangerous_link)?;
                links.push((relative, target));
            }
            _ => {
                return Err(Fail::new(
                    Exit::Failed,
                    "INVALID_ARCHIVE",
                    "The package holds an entry that is not a file, a folder or a link. Nothing was written.",
                    None,
                ));
            }
        }
    }
    // The end of the stream: zeros only after the archive, then the gzip trailer (read to its end, which checks its
    // CRC-32 and size), and nothing after that.
    let mut rest = tar.into_inner().inner;
    let mut block = [0u8; 8192];
    loop {
        let n = rest.read(&mut block).map_err(|e| invalid(&e))?;
        if n == 0 {
            break;
        }
        if block[..n].iter().any(|b| *b != 0) {
            return Err(trailing());
        }
    }
    if rest.limit() == 0 {
        return Err(too_large("the package unpacks to more than deploy sends"));
    }
    if !rest.into_inner().get_ref().is_empty() {
        return Err(trailing());
    }
    let names: HashSet<String> = links.iter().map(|(p, _)| p.to_lowercase()).collect();
    if links
        .iter()
        .any(|(path, target)| !inside(path, target, &names))
    {
        return Err(dangerous_link());
    }
    for (path, target) in links {
        folders(root, &path, false)?;
        link(&target, &local(root, &path))?;
        paths.push(path);
    }
    paths.sort();
    Ok(paths)
}

/// `root` with the parts of the `/`-separated `relative` path.
fn local(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    path.extend(relative.split('/'));
    path
}

/// Makes the folders of `relative` under `root` (its last part too when `last`), each a real folder, never a link.
fn folders(root: &Path, relative: &str, last: bool) -> Result<(), Fail> {
    if relative.is_empty() {
        return Ok(());
    }
    let parts: Vec<&str> = relative.split('/').collect();
    let keep = if last { parts.len() } else { parts.len() - 1 };
    let mut path = root.to_path_buf();
    for part in &parts[..keep] {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(twice()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&path).map_err(|e| io("The folder can't be written", &e))?
            }
            Err(e) => return Err(io("The folder can't be written", &e)),
        }
    }
    Ok(())
}

/// A new file, never one already there (nor through a link), asked 0755 when executable, else 0644, as `pack` reads
/// them (the owner's execute bit), less the user's umask, which is never changed.
fn create(path: &Path, executable: bool) -> Result<fs::File, Fail> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if executable { 0o755 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = executable;
    options.open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            twice()
        } else {
            io("The folder can't be written", &e)
        }
    })
}

#[cfg(unix)]
fn link(target: &str, path: &Path) -> Result<(), Fail> {
    std::os::unix::fs::symlink(target, path).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            twice()
        } else {
            io("The folder can't be written", &e)
        }
    })
}

#[cfg(not(unix))]
fn link(_: &str, _: &Path) -> Result<(), Fail> {
    Err(Fail::new(
        Exit::Failed,
        "LINKS_UNSUPPORTED",
        "The package holds links, which unpack restores on macOS and Linux only. Nothing was written.",
        None,
    ))
}

/// Whether the link at `path` pointing to `target` stays inside the folder: relative, never above the folder's root,
/// and through no other link of the package (`links`, lowercased) on the way, so that what it resolves to can be
/// read from the names alone. It may point to a link (as its last part).
fn inside(path: &str, target: &str, links: &HashSet<String>) -> bool {
    if target.is_empty() || target.starts_with('/') || target.contains(['\\', '\0', ':']) {
        return false;
    }
    let mut at: Vec<&str> = path.split('/').collect();
    at.pop();
    let parts: Vec<&str> = target.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        match *part {
            "" | "." => {}
            ".." => {
                if at.pop().is_none() {
                    return false;
                }
            }
            name => {
                at.push(name);
                let last = parts[i + 1..].iter().all(|p| p.is_empty() || *p == ".");
                if !last && links.contains(&at.join("/").to_lowercase()) {
                    return false;
                }
            }
        }
    }
    true
}

fn exists() -> Fail {
    Fail::new(
        Exit::Usage,
        "DIR_EXISTS",
        "--dir already exists.",
        Some("Pass a new folder; unpack never writes into or over one."),
    )
}

fn too_large(why: &str) -> Fail {
    Fail::new(
        Exit::Failed,
        "ARCHIVE_TOO_LARGE",
        format!(
            "The package is refused: {why} (at most {} packed, {} unpacked, 200,000 entries). Nothing was written.",
            pack::size(pack::MAX_ARCHIVE),
            pack::size(pack::MAX_UNPACKED)
        ),
        None,
    )
}

fn twice() -> Fail {
    Fail::new(
        Exit::Failed,
        "INVALID_ARCHIVE",
        "The package holds a path twice, or a file where it holds a folder. Nothing was written.",
        None,
    )
}

/// Bytes after the end: not zeros after the tar archive, or anything after the gzip stream.
fn trailing() -> Fail {
    Fail::new(
        Exit::Failed,
        "INVALID_ARCHIVE",
        "The package has data after its end. Nothing was written.",
        None,
    )
}

fn dangerous_link() -> Fail {
    Fail::new(
        Exit::Failed,
        "DANGEROUS_LINK",
        "The package holds a link that is absolute or leads out of its folder. Nothing was written.",
        None,
    )
}

fn unsafe_name() -> Fail {
    Fail::new(
        Exit::Failed,
        "INVALID_ARCHIVE",
        "The package holds a path outside its folder or one that is not plain. Nothing was written.",
        None,
    )
}

fn invalid(e: &io::Error) -> Fail {
    Fail::new(
        Exit::Failed,
        "INVALID_ARCHIVE",
        format!(
            "The package could not be read: {}. Nothing was written.",
            e.kind()
        ),
        None,
    )
}

fn io(what: &str, error: &io::Error) -> Fail {
    Fail::new(
        Exit::Failed,
        "IO",
        format!("{what}: {}.", error.kind()),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    /// A gzip tarball of `entries` (name, kind, link target, contents) with raw headers, so unsafe ones pass through.
    fn raw(entries: &[(&str, EntryType, &str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (name, kind, target, data) in entries {
            let mut header = tar::Header::new_old();
            let old = header.as_old_mut();
            old.name.fill(0);
            old.name[..name.len()].copy_from_slice(name.as_bytes());
            old.linkname.fill(0);
            old.linkname[..target.len()].copy_from_slice(target.as_bytes());
            header.set_entry_type(*kind);
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append(&header, *data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn file(name: &str) -> (&str, EntryType, &'static str, &'static [u8]) {
        (name, EntryType::Regular, "", b"x")
    }

    fn symlink<'a>(name: &'a str, target: &'a str) -> (&'a str, EntryType, &'a str, &'static [u8]) {
        (name, EntryType::Symlink, target, b"")
    }

    /// Restores `archive` to `<tmp>/out` and returns the failure's code, checking nothing was left anywhere.
    fn refused(archive: &[u8], limits: Limits) -> String {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out");
        let fail = restore(archive, &target, limits).expect_err("refused");
        let left: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "left behind: {left:?}");
        fail.code
    }

    #[test]
    fn restores_files_folders_modes_and_inside_links_from_a_pack() {
        let src = tempfile::tempdir().unwrap();
        fs::create_dir_all(src.path().join("lib/deep")).unwrap();
        fs::write(src.path().join("lib/deep/a.ts"), "export {}\n").unwrap();
        fs::write(src.path().join("run.sh"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(src.path().join("run.sh"), fs::Permissions::from_mode(0o755))
                .unwrap();
            std::os::unix::fs::symlink("lib/deep/a.ts", src.path().join("alias.ts")).unwrap();
            std::os::unix::fs::symlink("../..", src.path().join("lib/deep/root")).unwrap();
        }
        let packed = pack::pack(src.path(), "the folder", pack::MAX_ARCHIVE, vec![]).unwrap();
        let out = tempfile::tempdir().unwrap();
        let target = out.path().join("app");
        let restored = restore(&packed.archive, &target, LIMITS).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("lib/deep/a.ts")).unwrap(),
            "export {}\n"
        );
        let expected: &[&str] = if cfg!(unix) {
            &["alias.ts", "lib/deep/a.ts", "lib/deep/root", "run.sh"]
        } else {
            &["lib/deep/a.ts", "run.sh"]
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::read(target.join("run.sh")).unwrap(), b"#!/bin/sh\n");
            assert_eq!(
                fs::read_link(target.join("alias.ts")).unwrap(),
                PathBuf::from("lib/deep/a.ts")
            );
            // The same bytes when packed again: the round trip loses nothing pack keeps.
            let again = pack::pack(&target, "the folder", pack::MAX_ARCHIVE, vec![]).unwrap();
            assert_eq!(again.archive, packed.archive);
            // Modes as the user's umask allows them: the same as a file asked 0755 (or 0644) in the same folder,
            // the owner's execute bit on the executable only, nothing beyond.
            let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
            let asked = |dir: &Path, mode: u32| {
                use std::os::unix::fs::OpenOptionsExt;
                let path = dir.join(format!(".reference-{mode:o}"));
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .open(&path)
                    .unwrap();
                path
            };
            let run = mode(&target.join("run.sh"));
            assert_eq!(run, mode(&asked(&target, 0o755)), "{run:o}");
            assert_eq!(run & 0o100, 0o100, "{run:o}");
            let deep = target.join("lib/deep");
            let plain = mode(&deep.join("a.ts"));
            assert_eq!(plain, mode(&asked(&deep, 0o644)), "{plain:o}");
            assert_eq!(plain & 0o7111, 0, "{plain:o}");
        }
        assert_eq!(restored, expected);
        let left: Vec<_> = fs::read_dir(out.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "temporary folder left behind");
    }

    #[test]
    fn refuses_paths_that_are_not_plain_under_src() {
        for name in [
            "src/../etc/passwd",
            "/etc/passwd",
            "other/a",
            "src//a",
            "src/./a",
            "src/a\\..\\b",
            "src/C:/a",
            "src/",
        ] {
            assert_eq!(
                refused(&raw(&[file(name)]), LIMITS),
                "INVALID_ARCHIVE",
                "{name}"
            );
        }
    }

    #[test]
    fn refuses_hard_links_devices_and_fifos() {
        for kind in [
            EntryType::Link,
            EntryType::Fifo,
            EntryType::Char,
            EntryType::Block,
        ] {
            let archive = raw(&[("src/a", kind, "src/b", b"")]);
            assert_eq!(refused(&archive, LIMITS), "INVALID_ARCHIVE", "{kind:?}");
        }
    }

    #[test]
    fn refuses_links_that_leave_the_folder_or_go_through_a_link() {
        for (name, target) in [
            ("src/a", "/etc/passwd"),
            ("src/a", "../outside"),
            ("src/lib/a", "../../outside"),
            ("src/a", "lib/../../x"),
            ("src/a", "C:/x"),
            ("src/a", "..\\x"),
            ("src/a", ""),
        ] {
            let archive = raw(&[symlink(name, target)]);
            assert_eq!(
                refused(&archive, LIMITS),
                "DANGEROUS_LINK",
                "{name} -> {target}"
            );
        }
        // `up` stays inside, but `escape` goes through it to the folder's parent.
        let archive = raw(&[
            symlink("src/sub/up", ".."),
            symlink("src/escape", "sub/up/../x"),
        ]);
        assert_eq!(refused(&archive, LIMITS), "DANGEROUS_LINK");
        let archive = raw(&[
            symlink("src/escape", "SUB/UP/x"),
            symlink("src/sub/up", ".."),
        ]);
        assert_eq!(refused(&archive, LIMITS), "DANGEROUS_LINK");
    }

    #[test]
    fn never_writes_through_a_link_or_twice_to_a_path() {
        let archive = raw(&[file("src/lib/a"), symlink("src/lib", "other")]);
        assert_eq!(refused(&archive, LIMITS), "INVALID_ARCHIVE");
        let archive = raw(&[file("src/a"), file("src/a")]);
        assert_eq!(refused(&archive, LIMITS), "INVALID_ARCHIVE");
        let archive = raw(&[file("src/a"), file("src/a/b")]);
        assert_eq!(refused(&archive, LIMITS), "INVALID_ARCHIVE");
    }

    /// Limits a few bytes reach.
    const SMALL: Limits = Limits {
        archive: 1 << 20,
        entries: 2,
        unpacked: 4,
        extension: 1100,
        metadata: 2500,
    };

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        std::io::Write::write_all(&mut gz, bytes).unwrap();
        gz.finish().unwrap()
    }

    /// A GNU header of `kind` that declares `size` bytes, alone.
    fn gnu(kind: EntryType, size: u64) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        header.as_gnu_mut().unwrap().name[..13].copy_from_slice(b"././@LongLink");
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(0o644);
        header.set_cksum();
        header.as_bytes().to_vec()
    }

    /// A small project packed as `package` packs it.
    fn packed() -> Vec<u8> {
        let src = tempfile::tempdir().unwrap();
        fs::create_dir(src.path().join("lib")).unwrap();
        fs::write(src.path().join("lib/a.ts"), "export {}\n").unwrap();
        fs::write(src.path().join("index.ts"), "import './lib/a'\n").unwrap();
        pack::pack(src.path(), "the folder", pack::MAX_ARCHIVE, vec![])
            .unwrap()
            .archive
    }

    #[test]
    fn refuses_a_package_over_the_limits_before_it_is_all_written() {
        let three = raw(&[file("src/a"), file("src/b"), file("src/c")]);
        assert_eq!(refused(&three, SMALL), "ARCHIVE_TOO_LARGE");
        let big = raw(&[("src/a", EntryType::Regular, "", b"12345")]);
        assert_eq!(refused(&big, SMALL), "ARCHIVE_TOO_LARGE");
    }

    #[test]
    fn refuses_a_long_name_or_link_by_its_declared_size_before_reading_it() {
        // A terabyte declared and never sent: refused on the header, so nothing of it is read or allocated.
        for kind in [EntryType::GNULongName, EntryType::GNULongLink] {
            assert_eq!(
                refused(&gzip(&gnu(kind, 1 << 40)), LIMITS),
                "ARCHIVE_TOO_LARGE",
                "{kind:?}"
            );
        }
        // One byte over, every byte present.
        let size = LIMITS.extension + 1;
        let mut over = gnu(EntryType::GNULongName, size);
        over.resize(over.len() + (size as usize).next_multiple_of(BLOCK), b'a');
        assert_eq!(refused(&gzip(&over), LIMITS), "ARCHIVE_TOO_LARGE");
    }

    #[test]
    fn refuses_long_link_targets_over_their_total() {
        // 901 bytes each with its NUL: under SMALL.extension one by one, over SMALL.metadata three together.
        let target = "t/".repeat(450);
        let links = |n: usize| {
            let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
            for i in 0..n {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(EntryType::Symlink);
                header.set_size(0);
                header.set_mode(0o777);
                tar.append_link(&mut header, format!("src/l{i}"), &target)
                    .unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap()
        };
        let roomy = Limits {
            entries: 10,
            ..SMALL
        };
        assert_eq!(refused(&links(3), roomy), "ARCHIVE_TOO_LARGE");
        // Two fit the total, and they point inside the folder: restored.
        #[cfg(unix)]
        {
            let out = tempfile::tempdir().unwrap();
            let restored = restore(&links(2), &out.path().join("app"), roomy).unwrap();
            assert_eq!(restored, ["l0", "l1"]);
        }
    }

    #[test]
    fn refuses_pax_sparse_and_sizes_that_are_not_numbers() {
        let record: &[u8] = b"14 path=src/a\n";
        let pax = raw(&[
            ("src/PaxHeader", EntryType::XHeader, "", record),
            file("src/b"),
        ]);
        assert_eq!(refused(&pax, LIMITS), "INVALID_ARCHIVE");
        let global = raw(&[("src/g", EntryType::XGlobalHeader, "", record)]);
        assert_eq!(refused(&global, LIMITS), "INVALID_ARCHIVE");
        let mut sparse = gnu(EntryType::GNUSparse, 0);
        sparse.resize(sparse.len() + 2 * BLOCK, 0);
        assert_eq!(refused(&gzip(&sparse), LIMITS), "INVALID_ARCHIVE");
        let mut words = gnu(EntryType::Regular, 0);
        words[124..136].copy_from_slice(b"not a size!\0");
        words.resize(words.len() + 2 * BLOCK, 0);
        assert_eq!(refused(&gzip(&words), LIMITS), "INVALID_ARCHIVE");
    }

    #[test]
    fn reads_tar_numbers_in_octal_and_base_256() {
        assert_eq!(number(b"00000001750\0"), Some(1000));
        assert_eq!(number(b"   1750 \0\0\0\0"), Some(1000));
        let mut base256 = [0u8; 12];
        base256[0] = 0x80;
        base256[10..].copy_from_slice(&[0x03, 0xe8]);
        assert_eq!(number(&base256), Some(1000));
        base256[0] = 0xff;
        assert_eq!(number(&base256), None);
        assert_eq!(number(&[0u8; 12]), None);
        assert_eq!(number(b"0000000008\0\0"), None);
    }

    #[test]
    fn refuses_a_gzip_stream_that_does_not_end_as_it_should() {
        let good = packed();
        let mut crc = good.clone();
        crc[good.len() - 8] ^= 1;
        let mut size = good.clone();
        size[good.len() - 1] ^= 1;
        let truncated = good[..good.len() - 4].to_vec();
        let mut trailing = good.clone();
        trailing.extend_from_slice(b"more");
        let mut member = good.clone();
        member.extend_from_slice(&gzip(b"x"));
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(&good[..])
            .read_to_end(&mut plain)
            .unwrap();
        plain.extend_from_slice(b"after the end");
        let after = gzip(&plain);
        for (what, archive) in [
            ("crc", crc),
            ("size", size),
            ("truncated", truncated),
            ("bytes after the gzip stream", trailing),
            ("a second gzip member", member),
            ("data after the tar archive", after),
        ] {
            assert_eq!(refused(&archive, LIMITS), "INVALID_ARCHIVE", "{what}");
        }
        let out = tempfile::tempdir().unwrap();
        assert!(restore(&good, &out.path().join("app"), LIMITS).is_ok());
    }

    #[test]
    fn publishing_never_replaces_what_appeared_in_the_meantime() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("a.ts"), "a").unwrap();
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "keep").unwrap();
        for taken in [&empty, &file] {
            let e = publish(&from, taken).unwrap_err();
            assert_eq!(
                e.kind(),
                io::ErrorKind::AlreadyExists,
                "{}",
                taken.display()
            );
        }
        assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        #[cfg(unix)]
        {
            let dangling = dir.path().join("dangling");
            std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
            let e = publish(&from, &dangling).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
            assert!(
                fs::symlink_metadata(&dangling)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(!dir.path().join("nowhere").exists());
        }
        publish(&from, &dir.path().join("new")).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("new/a.ts")).unwrap(),
            "a"
        );
        assert!(!from.exists());

        // An empty folder made after the destination was checked: restore leaves it as it was, and nothing beside it.
        let out = tempfile::tempdir().unwrap();
        let target = out.path().join("app");
        fs::create_dir(&target).unwrap();
        let fail = restore(&packed(), &target, LIMITS).unwrap_err();
        assert_eq!(fail.code, "DIR_EXISTS");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
    }

    #[test]
    fn concurrent_unpacks_into_one_folder_publish_exactly_one() {
        let archive = packed();
        let out = tempfile::tempdir().unwrap();
        let target = out.path().join("app");
        let results: Vec<Result<Vec<String>, Fail>> = std::thread::scope(|s| {
            let runs: Vec<_> = (0..8)
                .map(|_| s.spawn(|| restore(&archive, &target, LIMITS)))
                .collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        for fail in results.iter().filter_map(|r| r.as_ref().err()) {
            assert_eq!(fail.code, "DIR_EXISTS");
        }
        let names: Vec<_> = fs::read_dir(out.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["app"], "temporary folders left behind");
        assert_eq!(
            fs::read_to_string(target.join("lib/a.ts")).unwrap(),
            "export {}\n"
        );
    }

    #[test]
    fn reads_no_package_over_the_limit_or_that_is_not_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("p.tar.gz");
        fs::write(&file, [0u8; 10]).unwrap();
        let tiny = Limits {
            archive: 9,
            ..SMALL
        };
        assert_eq!(read(&file, tiny).unwrap_err().code, "ARCHIVE_TOO_LARGE");
        assert_eq!(read(&file, LIMITS).unwrap().len(), 10);
        assert_eq!(
            read(dir.path(), LIMITS).unwrap_err().code,
            "PACKAGE_NOT_A_FILE"
        );
    }

    #[test]
    fn the_destination_must_be_new_and_its_folder_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("taken")).unwrap();
        assert_eq!(
            destination(&dir.path().join("taken")).unwrap_err().code,
            "DIR_EXISTS"
        );
        assert_eq!(
            destination(&dir.path().join("missing/app"))
                .unwrap_err()
                .code,
            "DIR_PARENT_MISSING"
        );
        assert_eq!(
            destination(&dir.path().join("..")).unwrap_err().code,
            "DIR_NOT_A_FOLDER_NAME"
        );
        #[cfg(unix)]
        {
            let dangling = dir.path().join("dangling");
            std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
            assert_eq!(destination(&dangling).unwrap_err().code, "DIR_EXISTS");
            assert!(!dir.path().join("nowhere").exists());
        }
        assert!(destination(&dir.path().join("app")).is_ok());
    }

    #[test]
    fn the_json_result_has_these_fields_only() {
        let paths = vec![".env".to_owned(), "a.ts".to_owned()];
        assert_eq!(
            report(&paths, 120, "sha256:00", &paths[..1]),
            json!({
                "files": 2,
                "bytes": 120,
                "digest": "sha256:00",
                "paths": [".env", "a.ts"],
                "sensitive_paths": [".env"],
            })
        );
    }
}
