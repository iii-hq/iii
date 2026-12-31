// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::path::Path;

use super::error::ExtractError;

/// Installs the binary inside a release archive at `target_path`, replacing it atomically.
pub fn install(
    binary_name: &str,
    archive_bytes: &[u8],
    target_path: &Path,
) -> Result<(), ExtractError> {
    let binary = extract_binary(binary_name, archive_bytes)?;
    atomic_write_binary(&binary, target_path)
}

/// Extract a binary from a tar.gz archive.
pub fn extract_binary(binary_name: &str, archive_bytes: &[u8]) -> Result<Vec<u8>, ExtractError> {
    #[cfg(not(target_os = "windows"))]
    {
        extract_from_targz(binary_name, archive_bytes)
    }
    #[cfg(target_os = "windows")]
    {
        extract_from_zip(binary_name, archive_bytes)
    }
}

/// Extract a binary from a tar.gz archive.
#[cfg(not(target_os = "windows"))]
fn extract_from_targz(binary_name: &str, archive_bytes: &[u8]) -> Result<Vec<u8>, ExtractError> {
    use flate2::read::GzDecoder;
    use std::io::Read;
    use tar::Archive;

    let decoder = GzDecoder::new(archive_bytes);
    let mut archive = Archive::new(decoder);

    let exe_name = binary_name;

    for entry in archive
        .entries()
        .map_err(|e| ExtractError::ExtractionFailed(e.to_string()))?
    {
        let mut entry = entry.map_err(|e| ExtractError::ExtractionFailed(e.to_string()))?;
        let path = entry
            .path()
            .map_err(|e| ExtractError::ExtractionFailed(e.to_string()))?;

        // The binary may be at the root or in a subdirectory
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        if file_name == exe_name {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| ExtractError::ExtractionFailed(e.to_string()))?;
            return Ok(buf);
        }
    }

    Err(ExtractError::ExtractionFailed(format!(
        "Binary '{}' not found in archive",
        binary_name
    )))
}

/// Extract a binary from a zip archive (Windows).
#[cfg(any(target_os = "windows", test))]
fn extract_from_zip(binary_name: &str, archive_bytes: &[u8]) -> Result<Vec<u8>, ExtractError> {
    use std::io::{Cursor, Read};

    let reader = Cursor::new(archive_bytes);
    let mut archive =
        zip::ZipArchive::new(reader).map_err(|e| ExtractError::ExtractionFailed(e.to_string()))?;
    // Validate every entry before returning any installable binary bytes.
    archive
        .validate_header_consistency()
        .map_err(|e| ExtractError::ExtractionFailed(e.to_string()))?;

    let exe_name = format!("{}.exe", binary_name);

    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| ExtractError::ExtractionFailed(e.to_string()))?;

        let name = file
            .name()
            .map_err(|e| ExtractError::ExtractionFailed(e.to_string()))?
            .into_owned();
        let file_name = std::path::Path::new(&name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");

        if file_name == exe_name || file_name == binary_name {
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|e| ExtractError::ExtractionFailed(e.to_string()))?;
            return Ok(buf);
        }
    }

    Err(ExtractError::ExtractionFailed(format!(
        "Binary '{}' not found in archive",
        binary_name
    )))
}

/// Atomically write binary data to the target path.
/// Writes to a temp file in the same directory, then renames.
fn atomic_write_binary(data: &[u8], target_path: &Path) -> Result<(), ExtractError> {
    use std::io::Write;

    // Ensure parent directory exists
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let temp_path = target_path.with_extension("tmp");

    // Write to temp file
    let mut file = std::fs::File::create(&temp_path)?;
    file.write_all(data)?;
    file.flush()?;
    drop(file);

    // Set executable permission on Unix
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o755))?;
    }

    #[cfg(not(target_os = "windows"))]
    let replaced = std::fs::rename(&temp_path, target_path);
    #[cfg(target_os = "windows")]
    let replaced = replace_running(&temp_path, target_path);
    replaced.map_err(|e| {
        let _ = std::fs::remove_file(&temp_path);
        ExtractError::Io(e)
    })
}

/// Puts `staged` at `target`, the program that may be running this. Windows refuses to overwrite
/// a running program but lets it be renamed, so it steps aside first, and back if `staged` cannot
/// take its place. What cannot be deleted while it runs, the next update or the installer
/// (`engine/registry/install.ps1`, which uses the same names) removes.
#[cfg(any(target_os = "windows", test))]
fn replace_running(staged: &Path, target: &Path) -> std::io::Result<()> {
    let dir = target.parent().unwrap_or(Path::new("."));
    let name = target.file_stem().unwrap_or_default().to_string_lossy();
    let prefix = format!(".{name}.");
    for entry in std::fs::read_dir(dir)?.flatten() {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if file.starts_with(&prefix) && file.ends_with(".old.exe") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let old = dir.join(format!("{prefix}{}.old.exe", std::process::id()));
    match std::fs::rename(target, &old) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return std::fs::rename(staged, target);
        }
        Err(error) => return Err(error),
    }
    if let Err(error) = std::fs::rename(staged, target) {
        let _ = std::fs::rename(&old, target);
        return Err(error);
    }
    let _ = std::fs::remove_file(&old);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zip_entries(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, body) in entries {
            archive
                .start_file(
                    *name,
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Stored),
                )
                .unwrap();
            archive.write_all(body).unwrap();
        }
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn zip_windows_reader_accepts_root_nested_and_extensionless_binaries() {
        for name in ["iii.exe", "package/iii.exe", "iii"] {
            assert_eq!(
                extract_from_zip("iii", &zip_entries(&[(name, b"binary")])).unwrap(),
                b"binary"
            );
        }
    }

    #[test]
    fn zip_windows_reader_rejects_later_header_mismatch_before_returning_binary() {
        let mut bytes = zip_entries(&[("iii.exe", b"binary"), ("safe.txt", b"other")]);
        let local = bytes
            .windows(4)
            .enumerate()
            .filter(|(_, b)| *b == b"PK\x03\x04")
            .nth(1)
            .unwrap()
            .0;
        bytes[local + 30..local + 38].copy_from_slice(b"evil.txt");
        let error = extract_from_zip("iii", &bytes).unwrap_err();
        assert!(
            error.to_string().contains("header inconsistency"),
            "{error}"
        );
    }

    #[test]
    fn zip_windows_reader_rejects_corrupted_payload_crc() {
        let mut bytes = zip_entries(&[("iii.exe", b"binary")]);
        let index = bytes.windows(6).position(|b| b == b"binary").unwrap();
        bytes[index] ^= 1;
        assert!(extract_from_zip("iii", &bytes).is_err());
    }
    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_running_program_steps_aside_for_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let (staged, target) = (dir.path().join("iii.tmp"), dir.path().join("iii.exe"));
        // Nothing installed yet.
        std::fs::write(&staged, "one").unwrap();
        replace_running(&staged, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"one");

        // Over an installed one, with what an earlier update could not delete.
        std::fs::write(dir.path().join(".iii.1.old.exe"), "zero").unwrap();
        std::fs::write(dir.path().join(".other.1.old.exe"), "not iii's").unwrap();
        std::fs::write(&staged, "two").unwrap();
        replace_running(&staged, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"two");
        assert_eq!(files(dir.path()), [".other.1.old.exe", "iii.exe"]);
    }

    #[test]
    fn the_installed_program_comes_back_when_the_new_one_cannot_take_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("iii.exe");
        std::fs::write(&target, "one").unwrap();
        assert!(replace_running(&dir.path().join("missing.tmp"), &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"one");
        assert_eq!(files(dir.path()), ["iii.exe"]);
    }
}
