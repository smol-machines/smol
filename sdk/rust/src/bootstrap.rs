//! Getting an engine to drive, without asking the caller to install one.
//!
//! npm and PyPI ship per-platform binaries, which is what makes those SDKs
//! work straight after an install. crates.io has no equivalent — it serves
//! source, and a 37 MiB engine would not fit in a crate anyway — so the SDK
//! fetches the matching engine release itself, once, and caches it.
//!
//! Nothing is downloaded until a *local* machine is actually asked for. Cloud
//! machines never touch any of this.

use std::path::{Path, PathBuf};
#[cfg(any(not(windows), test))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::error::{Error, ErrorKind, Result};

/// Serializes fetches within this process, so threads that ask for a local
/// machine at the same time wait for one download instead of each starting
/// their own.
static FETCH: Mutex<()> = Mutex::new(());

/// Where releases come from.
const RELEASES: &str = "https://github.com/smol-machines/smolvm/releases/download";

/// Pin the engine to this crate's own version.
///
/// A `smol` release bundles the engine of the same version, so the SDK and the
/// engine it drives cannot drift: whatever version this crate was published at
/// is the engine it fetches, and an installed engine is only used when
/// [`is_compatible_engine`] accepts its version.
pub(crate) fn engine_version() -> String {
    std::env::var("SMOLMACHINES_ENGINE_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/// Whether an engine reporting `installed` can serve an SDK that wants
/// `wanted`: the same major and minor release, at the same patch or newer.
/// Minor releases change the engine's behavior and CLI surface, so an older
/// or newer minor is refused rather than half-working.
pub(crate) fn is_compatible_engine(installed: &str, wanted: &str) -> bool {
    fn parse(version: &str) -> Option<(u64, u64, u64)> {
        let core = version.trim().trim_start_matches('v');
        let core = core.split(['-', '+']).next()?;
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        Some((parts.next()??, parts.next()??, parts.next()??))
    }
    match (parse(installed), parse(wanted)) {
        (Some((imaj, imin, ipatch)), Some((wmaj, wmin, wpatch))) => {
            imaj == wmaj && imin == wmin && ipatch >= wpatch
        }
        _ => false,
    }
}

/// The release artifact name for the host, or an error naming the platform.
pub(crate) fn platform_slug() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "windows-x86_64",
        ("macos", "aarch64") => "darwin-arm64",
        ("linux", "aarch64") => "linux-arm64",
        ("linux", "x86_64") => "linux-x86_64",
        (os, arch) => {
            return Err(Error::new(
                ErrorKind::NotSupported,
                format!(
                    "no engine release for {os}/{arch}; set SMOLVM to a `smolvm` binary to run \
                     local machines here (cloud machines work on any platform)"
                ),
            ))
        }
    })
}

/// Where fetched engines live.
pub(crate) fn cache_root() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("SMOLMACHINES_CACHE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| {
                let home = PathBuf::from(home);
                if cfg!(target_os = "macos") {
                    home.join("Library").join("Caches")
                } else {
                    home.join(".cache")
                }
            })
        });
    let base = base.ok_or_else(|| {
        Error::new(
            ErrorKind::Config,
            "no home directory to cache an engine in; set SMOLMACHINES_CACHE_DIR",
        )
    })?;
    Ok(base.join("smolmachines"))
}

/// The engine this SDK would use, fetching it if it is not already cached.
///
/// Set `SMOLMACHINES_NO_DOWNLOAD=1` to refuse the fetch and fail instead —
/// useful where reaching the network at runtime is not allowed.
pub fn ensure_engine() -> Result<PathBuf> {
    let version = engine_version();
    let slug = platform_slug()?;
    let dir_name = format!("smolvm-{version}-{slug}");
    let root = cache_root()?;
    let extracted = root.join(&dir_name);
    let binary = extracted.join(format!("smolvm{}", std::env::consts::EXE_SUFFIX));
    if binary.is_file() {
        return Ok(binary);
    }

    let _fetching = FETCH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Another thread may have fetched it while this one waited.
    if binary.is_file() {
        return Ok(binary);
    }

    if std::env::var("SMOLMACHINES_NO_DOWNLOAD").is_ok_and(|v| v != "0") {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!(
                "no engine at {} and downloads are disabled; install the smol CLI (or smolvm) \
                 of version {version}, or set SMOLVM to a binary",
                extracted.display()
            ),
        ));
    }

    let extension = if cfg!(windows) { "zip" } else { "tar.gz" };
    let archive = format!("{dir_name}.{extension}");
    let bytes = fetch(&format!("{RELEASES}/v{version}/{archive}"))?;
    verify(RELEASES, &version, &archive, &bytes)?;
    #[cfg(windows)]
    extract_zip(&bytes, &root, &dir_name)?;
    #[cfg(not(windows))]
    extract(&bytes, &root)?;

    if !binary.is_file() {
        return Err(Error::new(
            ErrorKind::Storage,
            format!("{archive} did not contain {}", binary.display()),
        ));
    }
    Ok(binary)
}

fn fetch(url: &str) -> Result<Vec<u8>> {
    let response = reqwest::blocking::Client::builder()
        // A cold fetch is ~37 MiB; give it room on a slow link.
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .and_then(|client| client.get(url).send())
        .map_err(|e| Error::new(ErrorKind::Connection, format!("fetch {url}: {e}")))?;
    if !response.status().is_success() {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!("fetch {url}: {}", response.status()),
        ));
    }
    response
        .bytes()
        .map(|bytes| bytes.to_vec())
        .map_err(|e| Error::new(ErrorKind::Connection, format!("read {url}: {e}")))
}

/// Check the archive against the release's published checksums.
///
/// A cached engine is executed, so what was downloaded has to be what was
/// released — an unverified fetch would be a straightforward way to run
/// someone else's binary.
fn verify(releases: &str, version: &str, archive: &str, bytes: &[u8]) -> Result<()> {
    use sha2::{Digest, Sha256};
    let listing = fetch(&format!("{releases}/v{version}/checksums.sha256"))
        .map_err(|e| Error::new(e.kind(), format!("read the release checksums: {e}")))?;
    let listing = String::from_utf8_lossy(&listing);
    let expected = listing
        .lines()
        .filter_map(|line| line.split_once("  "))
        .find(|(_, name)| name.trim() == archive)
        .map(|(digest, _)| digest.trim().to_ascii_lowercase())
        .ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("{archive} is not listed in the release checksums"),
            )
        })?;
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual != expected {
        return Err(Error::new(
            ErrorKind::Storage,
            format!("{archive} failed its checksum: expected {expected}, got {actual}"),
        ));
    }
    Ok(())
}

/// Unpack into the cache through a temporary directory, so a failed or
/// concurrent fetch never leaves a half-written engine behind.
#[cfg(any(not(windows), test))]
fn extract(bytes: &[u8], root: &Path) -> Result<()> {
    std::fs::create_dir_all(root).map_err(|e| {
        Error::new(
            ErrorKind::Storage,
            format!("create {}: {e}", root.display()),
        )
    })?;
    // Unique per call, not just per process: two threads sharing one staging
    // directory would delete each other's half-unpacked tree.
    static NEXT_STAGING: AtomicU64 = AtomicU64::new(0);
    let staging = root.join(format!(
        ".unpack-{}-{}",
        std::process::id(),
        NEXT_STAGING.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)
        .map_err(|e| Error::new(ErrorKind::Storage, format!("stage the engine: {e}")))?;

    let decoder = flate2::read::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(decoder);
    // This verified runtime contains a Linux filesystem; dropping sticky or
    // setuid bits changes its behavior when it is mounted inside the guest.
    archive.set_preserve_permissions(true);
    archive
        .unpack(&staging)
        .map_err(|e| Error::new(ErrorKind::Storage, format!("unpack the engine: {e}")))?;

    // Move each unpacked top-level directory into place. A rename that loses
    // the race with another process is fine: the winner's copy is identical.
    let entries = std::fs::read_dir(&staging)
        .map_err(|e| Error::new(ErrorKind::Storage, format!("read the staged engine: {e}")))?;
    for entry in entries.flatten() {
        let target = root.join(entry.file_name());
        if !target.exists() {
            let _ = std::fs::rename(entry.path(), &target);
        }
    }
    let _ = std::fs::remove_dir_all(&staging);
    Ok(())
}

#[cfg(windows)]
fn extract_zip(bytes: &[u8], root: &Path, directory: &str) -> Result<()> {
    let storage =
        |e: std::io::Error| Error::new(ErrorKind::Storage, format!("unpack Windows engine: {e}"));
    std::fs::create_dir_all(root).map_err(storage)?;
    let staging = tempfile::tempdir_in(root).map_err(storage)?;
    let mut archive =
        zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| storage(e.into()))?;
    let bundle = staging.path().join(directory);
    std::fs::create_dir(&bundle).map_err(storage)?;
    // The Windows release is flat. Extract only the files the engine consumes.
    for name in [
        "smolvm.exe",
        "krun.dll",
        "libkrunfw.dll",
        "agent-rootfs.tar.gz",
        "storage-template.ext4",
        "overlay-template.ext4",
    ] {
        let mut entry = archive
            .by_name(&format!("{directory}/{name}"))
            .map_err(|e| storage(e.into()))?;
        let mut dest = std::fs::File::create(bundle.join(name)).map_err(storage)?;
        std::io::copy(&mut entry, &mut dest).map_err(storage)?;
    }
    let target = root.join(directory);
    match std::fs::rename(bundle, &target) {
        Ok(()) => Ok(()),
        Err(_) if target.join("smolvm.exe").is_file() => Ok(()),
        Err(e) => Err(storage(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installed_engine_must_match_the_minor_release() {
        assert!(is_compatible_engine("1.18.0", "1.18.0"));
        assert!(is_compatible_engine("1.18.2", "1.18.0"));
        assert!(is_compatible_engine("v1.18.1", "1.18.0"));
        assert!(!is_compatible_engine("1.16.1", "1.18.0"));
        assert!(!is_compatible_engine("1.19.0", "1.18.0"));
        assert!(!is_compatible_engine("1.18.0", "1.18.1"));
        assert!(!is_compatible_engine("2.18.0", "1.18.0"));
        assert!(!is_compatible_engine("garbage", "1.18.0"));
    }

    #[test]
    fn the_engine_version_follows_this_crate_unless_overridden() {
        std::env::remove_var("SMOLMACHINES_ENGINE_VERSION");
        assert_eq!(engine_version(), env!("CARGO_PKG_VERSION"));
        std::env::set_var("SMOLMACHINES_ENGINE_VERSION", "1.2.3");
        assert_eq!(engine_version(), "1.2.3");
        std::env::remove_var("SMOLMACHINES_ENGINE_VERSION");
    }

    #[test]
    fn an_unsupported_platform_says_so_instead_of_guessing_an_artifact() {
        let platform = (std::env::consts::OS, std::env::consts::ARCH);
        if matches!(
            platform,
            ("windows", "x86_64") | ("macos", "aarch64") | ("linux", "aarch64" | "x86_64")
        ) {
            let slug = platform_slug().expect("this platform has a release");
            assert!([
                "windows-x86_64",
                "darwin-arm64",
                "linux-arm64",
                "linux-x86_64"
            ]
            .contains(&slug));
        } else {
            let error = platform_slug().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::NotSupported);
            assert!(error
                .message()
                .contains(&format!("{}/{}", platform.0, platform.1)));
            assert!(error.message().contains("set SMOLVM"));
        }
    }

    /// Serves `listing` as one release's checksums and returns the releases URL.
    fn serve_checksums(listing: String) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let releases = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 2048];
            let read = stream.read(&mut request).unwrap();
            let found = request[..read].starts_with(b"GET /v1.2.3/checksums.sha256 ");
            let status = if found { "200 OK" } else { "404 Not Found" };
            let length = listing.len();
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{listing}"
            )
            .unwrap();
        });
        releases
    }

    #[test]
    fn a_checksum_mismatch_is_refused() {
        // The SHA-256 of `engine`.
        let digest = "ed9f6f25068608efd412958da4dfc19328ca3511251fa6d5f9c42baf230e32f8";
        let listing = format!("{digest}  x.tar.gz\n");
        let check = |bytes: &[u8], listing: &str| {
            verify(
                &serve_checksums(listing.to_string()),
                "1.2.3",
                "x.tar.gz",
                bytes,
            )
        };
        check(b"engine", &listing).expect("the published engine is accepted");
        let damaged = check(b"engin3", &listing).unwrap_err();
        assert!(damaged.message().contains(digest), "{damaged:?}");
        let unlisted = check(b"engine", &format!("{digest}  y.tar.gz\n")).unwrap_err();
        assert!(unlisted.message().contains("not listed"), "{unlisted:?}");
    }

    #[test]
    #[cfg(unix)]
    fn extracted_guest_keeps_temporary_and_private_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let modes = [
            ("tmp", 0o1777, true),
            ("var/tmp", 0o1777, true),
            ("private", 0o700, true),
            ("private/config", 0o600, false),
            ("read-only", 0o444, false),
            ("setuid-tool", 0o4755, false),
        ];
        for (name, mode, directory) in modes {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(if directory {
                tar::EntryType::Directory
            } else {
                tar::EntryType::Regular
            });
            header.set_mode(mode);
            header.set_size(if directory { 0 } else { 7 });
            header.set_cksum();
            archive
                .append_data(
                    &mut header,
                    format!("smolvm-test/agent-rootfs/{name}"),
                    if directory { &b""[..] } else { &b"fixture"[..] },
                )
                .unwrap();
        }
        let bytes = archive.into_inner().unwrap().finish().unwrap();
        let root = tempfile::tempdir().unwrap();
        extract(&bytes, root.path()).unwrap();
        for (name, expected, _) in modes {
            let path = root.path().join("smolvm-test/agent-rootfs").join(name);
            assert_eq!(
                path.metadata().unwrap().permissions().mode() & 0o7777,
                expected,
                "guest permissions changed for {name}"
            );
        }
    }

    #[test]
    fn concurrent_extracts_into_one_cache_all_succeed() {
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for i in 0..200 {
            let body = format!("file {i}");
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive
                .append_data(
                    &mut header,
                    format!("smolvm-0.0.0-test/agent-rootfs/etc/f{i}"),
                    body.as_bytes(),
                )
                .unwrap();
        }
        let bytes = archive.into_inner().unwrap().finish().unwrap();

        let root = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| extract(&bytes, root.path())))
                .collect();
            for handle in handles {
                handle.join().unwrap().unwrap();
            }
        });

        let unpacked = root.path().join("smolvm-0.0.0-test/agent-rootfs/etc");
        assert_eq!(std::fs::read_dir(&unpacked).unwrap().count(), 200);
        let leftovers: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".unpack-"))
            .collect();
        assert!(leftovers.is_empty(), "staging directories left behind");
    }
}
