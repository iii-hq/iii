// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::path::Path;

use futures_util::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use sha2::{Digest, Sha256};

use super::error::{DownloadError, ExtractError};
use super::github::{self, ReleaseAsset};
use super::registry::BinarySpec;

/// Download an asset with a progress bar, verify checksum if available,
/// and extract the binary to the target path using atomic write.
///
/// It takes no client: the caller's is the API client, which carries the GitHub token, and
/// neither the asset nor its checksum may be requested with it.
pub async fn download_and_install(
    spec: &BinarySpec,
    asset: &ReleaseAsset,
    checksum_url: Option<&str>,
    target_path: &Path,
) -> Result<(), DownloadAndInstallError> {
    let client = github::build_streaming_client().map_err(DownloadError::from)?;

    // Download the asset with progress
    let archive_bytes =
        download_with_progress(&client, &asset.browser_download_url, asset.size).await?;

    // Verify checksum if available
    if let Some(checksum_url) = checksum_url {
        verify_checksum(&client, checksum_url, &archive_bytes, &asset.name).await?;
    } else {
        eprintln!(
            "  {} Checksum not available for {}, skipping verification",
            colored::Colorize::yellow("warning:"),
            spec.name
        );
    }

    // Extract binary from archive
    let binary_bytes = extract_binary(spec.name, &archive_bytes)?;

    // Atomic write: write to temp file, then rename
    atomic_write_binary(&binary_bytes, target_path)?;

    Ok(())
}

/// Download a file with a progress bar showing download progress.
async fn download_with_progress(
    client: &reqwest::Client,
    url: &str,
    total_size: u64,
) -> Result<Vec<u8>, DownloadError> {
    let response = client.get(url).send().await?;

    let total = if total_size > 0 {
        total_size
    } else {
        response.content_length().unwrap_or(0)
    };

    let pb = ProgressBar::new(total);
    pb.set_style(
        ProgressStyle::with_template(
            "  [{elapsed_precise}] [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec})",
        )
        .unwrap()
        .progress_chars("=> "),
    );

    let mut bytes = Vec::with_capacity(total as usize);
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        bytes.extend_from_slice(&chunk);
        pb.set_position(bytes.len() as u64);
    }

    pb.finish_and_clear();
    Ok(bytes)
}

/// Downloads `url` into memory without drawing anything, telling `progress` the bytes received so
/// far and the length the server announced, if any. The engine update of `iii compose` reports
/// them as operation events.
pub async fn download_reporting(
    client: &reqwest::Client,
    url: &str,
    progress: &mut (dyn FnMut(u64, Option<u64>) + Send),
) -> Result<Vec<u8>, DownloadError> {
    download_capped(client, url, MAX_REPORTED_DOWNLOAD, progress).await
}

/// The largest archive [`download_reporting`] keeps in memory. An iii release is a few tens of
/// MiB; a server that sends more is refused rather than allowed to fill the memory.
const MAX_REPORTED_DOWNLOAD: u64 = 512 * 1024 * 1024;

async fn download_capped(
    client: &reqwest::Client,
    url: &str,
    limit: u64,
    progress: &mut (dyn FnMut(u64, Option<u64>) + Send),
) -> Result<Vec<u8>, DownloadError> {
    let too_large = || DownloadError::Failed(format!("the download is larger than {limit} bytes"));
    let response = client.get(url).send().await?.error_for_status()?;
    let total = response.content_length();
    if total.is_some_and(|total| total > limit) {
        return Err(too_large());
    }
    progress(0, total);
    let mut bytes = Vec::with_capacity(total.unwrap_or_default() as usize);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if (bytes.len() + chunk.len()) as u64 > limit {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
        progress(bytes.len() as u64, total);
    }
    Ok(bytes)
}

/// Verify SHA256 checksum against a sidecar file.
pub async fn verify_checksum(
    client: &reqwest::Client,
    checksum_url: &str,
    data: &[u8],
    asset_name: &str,
) -> Result<(), DownloadError> {
    // An error page is no checksum: a 404 or a 500 fails here rather than as a mismatch.
    let checksum_response = client.get(checksum_url).send().await?.error_for_status()?;
    let checksum_text = checksum_response
        .text()
        .await
        .map_err(|e| DownloadError::Failed(format!("Failed to read checksum: {}", e)))?;

    // Checksum file format: "hash  filename" or just "hash"
    let expected = checksum_text
        .split_whitespace()
        .next()
        .ok_or_else(|| DownloadError::Failed("Empty checksum file".to_string()))?
        .to_lowercase();

    let mut hasher = Sha256::new();
    hasher.update(data);
    let actual = format!("{:x}", hasher.finalize());

    if actual != expected {
        return Err(DownloadError::ChecksumMismatch {
            asset: asset_name.to_string(),
            expected,
            actual,
        });
    }

    Ok(())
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

    // Atomic rename
    std::fs::rename(&temp_path, target_path).map_err(|e| {
        let _ = std::fs::remove_file(&temp_path);
        ExtractError::Io(e)
    })?;

    Ok(())
}

/// Error type combining download and extraction errors.
#[derive(Debug, thiserror::Error)]
pub enum DownloadAndInstallError {
    #[error(transparent)]
    Download(#[from] DownloadError),

    #[error(transparent)]
    Extract(#[from] ExtractError),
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

    #[tokio::test]
    async fn a_checksum_that_is_an_error_page_fails_as_an_error_not_a_mismatch() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        Mock::given(matchers::path("/iii.sha256"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let error = verify_checksum(
            &reqwest::Client::new(),
            &format!("{}/iii.sha256", server.uri()),
            b"archive",
            "iii.tar.gz",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, DownloadError::Http(_)), "{error}");
    }

    #[cfg(not(target_os = "windows"))]
    fn targz(name: &str, body: &[u8]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut archive = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        archive.append_data(&mut header, name, body).unwrap();
        archive.into_inner().unwrap().finish().unwrap()
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn an_install_requests_the_archive_and_its_checksum_without_the_token() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let install = async {
            let server = MockServer::start().await;
            let archive = targz("iii", b"binary");
            let checksum = format!("{:x}  iii.tar.gz", Sha256::digest(&archive));
            let asset = ReleaseAsset {
                name: "iii.tar.gz".to_string(),
                browser_download_url: format!("{}/iii.tar.gz", server.uri()),
                size: archive.len() as u64,
            };
            Mock::given(matchers::path("/iii.tar.gz"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
                .mount(&server)
                .await;
            Mock::given(matchers::path("/iii.sha256"))
                .respond_with(ResponseTemplate::new(200).set_body_string(checksum))
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("iii");
            download_and_install(
                &crate::cli::registry::SELF_SPEC,
                &asset,
                Some(&format!("{}/iii.sha256", server.uri())),
                &target,
            )
            .await
            .unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"binary");
            server.received_requests().await.unwrap()
        };
        // A client reads the token when it is built, which is during the install.
        let requests = temp_env::with_vars(
            [
                ("III_GITHUB_TOKEN", Some("secret")),
                ("GITHUB_TOKEN", Some("secret")),
            ],
            || tokio::runtime::Runtime::new().unwrap().block_on(install),
        );
        let paths: Vec<_> = requests.iter().map(|request| request.url.path()).collect();
        assert_eq!(paths, ["/iii.tar.gz", "/iii.sha256"]);
        for request in &requests {
            assert!(
                !request.headers.contains_key("authorization"),
                "{} was requested with the token",
                request.url.path()
            );
        }
    }

    #[tokio::test]
    async fn a_download_larger_than_the_cap_is_refused() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        Mock::given(matchers::path("/big"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 4096]))
            .mount(&server)
            .await;
        let url = format!("{}/big", server.uri());
        let client = reqwest::Client::new();
        let error = download_capped(&client, &url, 1024, &mut |_, _| {})
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("larger than 1024 bytes"),
            "{error}"
        );
        let fits = download_capped(&client, &url, 4096, &mut |_, _| {})
            .await
            .unwrap();
        assert_eq!(fits.len(), 4096);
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

    #[test]
    fn test_checksum_computation() {
        let data = b"hello world";
        let mut hasher = Sha256::new();
        hasher.update(data);
        let hash = format!("{:x}", hasher.finalize());
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }
}
