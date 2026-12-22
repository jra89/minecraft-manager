//! Updates MC Manager itself from its GitHub releases.
//!
//! [`Updater::check`] looks for a newer release, [`Updater::download`]
//! fetches the package that fits this copy (verified against the SHA-256
//! GitHub reports) and [`apply`] puts it in place:
//!
//! - a Windows copy made by the installer is updated by the new installer,
//!   which waits for the app to close and starts it again;
//! - every other copy (Linux, portable Windows folder) gets its files
//!   replaced from the release archive.
//!
//! The package names are the ones `build.sh` writes to `dist/`.

use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use futures::TryStreamExt;
use serde::Deserialize;
use sha2::Digest;
use thiserror::Error;
use tokio::io::AsyncWriteExt;

use super::disk_space;
use crate::mods::http::get_with_retry;

/// The version of the running app.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const GITHUB_API: &str = "https://api.github.com";
/// The project page; the updater reads the releases of this repository.
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
/// Downloaded packages, inside the data directory.
const DOWNLOAD_DIR: &str = "updates";
/// Written next to the exe by the Windows installer.
const UNINSTALLER: &str = "uninstall.exe";
/// Files next to the executable that are updated along with it.
const COMPANION_FILES: [&str; 2] = ["icon.png", "README.md"];
/// Largest file taken from an archive; the app is far smaller.
const MAX_FILE_SIZE: u64 = 512 << 20;

/// Why checking for or installing an update failed.
#[derive(Debug, Error)]
pub enum AppUpdateError {
    #[error("request to {url} failed: {source}")]
    Http { url: String, source: reqwest::Error },
    #[error("GitHub returned HTTP {status} for {url}")]
    Status { url: String, status: u16 },
    #[error("GitHub's rate limit is reached; check again in an hour")]
    RateLimited,
    #[error("could not read GitHub's answer: {0}")]
    Json(#[from] serde_json::Error),
    #[error("the release has no usable version number: {0:?}")]
    BadVersion(String),
    #[error("version {version} has no verifiable {name} to download")]
    NoPackage { version: Version, name: String },
    #[error("checksum mismatch for {name}: expected {expected}, got {actual}")]
    Checksum {
        name: String,
        expected: String,
        actual: String,
    },
    #[error("{name} is missing from the downloaded package")]
    Incomplete { name: String },
    #[error("could not write {}: {source}", .path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("the update task stopped unexpectedly")]
    Stopped,
}

type Result<T> = std::result::Result<T, AppUpdateError>;

/// Attach the path to an I/O error.
fn at(path: &Path) -> impl Fn(io::Error) -> AppUpdateError + '_ {
    move |source| AppUpdateError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// A `MAJOR.MINOR.PATCH` version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u64, u64, u64);

impl Version {
    /// Parse `1.2.3` or a release tag such as `v1.2.3`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
        let mut number = || parts.next()?.parse().ok();
        let version = Self(number()?, number()?, number()?);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The release files the app can update itself with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Package {
    WindowsSetup,
    WindowsZip,
    LinuxTarGz,
}

impl Package {
    /// The package that updates the copy running as `exe`; `None` on systems
    /// without releases.
    pub fn for_exe(exe: &Path) -> Option<Self> {
        if !cfg!(target_arch = "x86_64") {
            None
        } else if cfg!(windows) {
            let installed = exe.with_file_name(UNINSTALLER).is_file();
            Some(if installed {
                Self::WindowsSetup
            } else {
                Self::WindowsZip
            })
        } else {
            cfg!(target_os = "linux").then_some(Self::LinuxTarGz)
        }
    }

    fn file_name(self, version: Version) -> String {
        match self {
            Self::WindowsSetup => format!("MCManager-Setup-{version}.exe"),
            Self::WindowsZip => format!("MCManager-{version}-windows-x64.zip"),
            Self::LinuxTarGz => format!("MCManager-{version}-linux-x64.tar.gz"),
        }
    }
}

/// A release newer than the running app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// The release notes, as written on GitHub.
    pub notes: String,
    pub assets: Vec<Asset>,
}

/// A file attached to a release.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
    /// `sha256:<hex>`.
    pub digest: Option<String>,
}

#[derive(Deserialize)]
struct ReleaseResponse {
    tag_name: String,
    body: Option<String>,
    assets: Vec<Asset>,
}

impl Release {
    /// Download size of `package`, when the release has it.
    pub fn size(&self, package: Package) -> Option<u64> {
        let (asset, _) = self.asset(package).ok()?;
        Some(asset.size)
    }

    /// The asset for `package` and its SHA-256.
    fn asset(&self, package: Package) -> Result<(&Asset, String)> {
        let name = package.file_name(self.version);
        let find = || {
            let asset = self.assets.iter().find(|asset| asset.name == name)?;
            let sha256 = asset.digest.as_deref()?.strip_prefix("sha256:")?;
            Some((asset, sha256.to_ascii_lowercase()))
        };
        find().ok_or(AppUpdateError::NoPackage {
            version: self.version,
            name: name.clone(),
        })
    }
}

/// Reads the releases on GitHub.
pub struct Updater {
    http: reqwest::Client,
    api_base: String,
    current: Version,
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

impl Updater {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::builder()
                .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(30))
                .build()
                .expect("reqwest client builder should succeed with default configuration"),
            api_base: GITHUB_API.to_string(),
            current: Version::parse(CURRENT_VERSION)
                .expect("Cargo.toml has a MAJOR.MINOR.PATCH version"),
        }
    }

    /// The latest release when it is newer than the running app.
    pub async fn check(&self) -> Result<Option<Release>> {
        let repository = REPOSITORY.trim_start_matches("https://github.com/");
        let url = format!("{}/repos/{repository}/releases/latest", self.api_base);
        let headers = [("Accept", "application/vnd.github+json")];
        let response = get_with_retry(&self.http, &url, &headers)
            .await
            .map_err(|source| AppUpdateError::Http {
                url: url.clone(),
                source,
            })?;
        match response.status.as_u16() {
            200 => {}
            // Nothing has been released yet.
            404 => return Ok(None),
            403 | 429 => return Err(AppUpdateError::RateLimited),
            status => return Err(AppUpdateError::Status { url, status }),
        }
        let latest: ReleaseResponse = serde_json::from_str(&response.body)?;
        let version = Version::parse(&latest.tag_name)
            .ok_or_else(|| AppUpdateError::BadVersion(latest.tag_name.clone()))?;
        Ok((version > self.current).then(|| Release {
            version,
            notes: latest.body.unwrap_or_default(),
            assets: latest.assets,
        }))
    }

    /// Download `package` of `release` below `data_dir` and verify it.
    /// `progress` gets the number of bytes downloaded so far.
    pub async fn download(
        &self,
        release: &Release,
        package: Package,
        data_dir: &Path,
        progress: impl Fn(u64),
    ) -> Result<PathBuf> {
        let (asset, expected) = release.asset(package)?;
        let dir = data_dir.join(DOWNLOAD_DIR);
        tokio::fs::create_dir_all(&dir).await.map_err(at(&dir))?;
        let dest = dir.join(&asset.name);
        let part = dir.join(format!("{}.part", asset.name));

        let url = &asset.browser_download_url;
        let http_error = |source| AppUpdateError::Http {
            url: url.clone(),
            source,
        };
        let response = self.http.get(url).send().await.map_err(http_error)?;
        if !response.status().is_success() {
            return Err(AppUpdateError::Status {
                url: url.clone(),
                status: response.status().as_u16(),
            });
        }
        disk_space::ensure_file(&dest, Some(asset.size)).map_err(at(&dest))?;

        let mut file = tokio::fs::File::create(&part).await.map_err(at(&part))?;
        let mut hasher = sha2::Sha256::new();
        let mut stream = response.bytes_stream();
        let mut downloaded = 0;
        while let Some(chunk) = stream.try_next().await.map_err(http_error)? {
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(at(&part))?;
            downloaded += chunk.len() as u64;
            progress(downloaded);
        }
        file.sync_all().await.map_err(at(&part))?;
        // Windows cannot rename or start a file that is still open.
        drop(file.into_std().await);

        let actual = format!("{:x}", hasher.finalize());
        if actual != expected {
            tokio::fs::remove_file(&part).await.map_err(at(&part))?;
            return Err(AppUpdateError::Checksum {
                name: asset.name.clone(),
                expected,
                actual,
            });
        }
        tokio::fs::rename(&part, &dest).await.map_err(at(&dest))?;
        Ok(dest)
    }
}

/// Put the downloaded `package` in place of the app at `exe`. Returns the
/// command that finishes the update and starts the new version; the app must
/// close right after running it.
pub fn apply(package: Package, file: &Path, exe: &Path) -> Result<Command> {
    if package == Package::WindowsSetup {
        let mut setup = Command::new(file);
        setup.arg("/UPDATE");
        return Ok(setup);
    }
    replace_app(package, file, exe)?;
    Ok(Command::new(exe))
}

/// Replace `exe` and its companion files with the ones in the archive.
fn replace_app(package: Package, archive: &Path, exe: &Path) -> Result<()> {
    let binary = match package {
        Package::LinuxTarGz => "mc-manager",
        _ => "mc-manager.exe",
    };
    let mut targets = vec![(binary, exe.to_path_buf())];
    for name in COMPANION_FILES {
        let path = exe.with_file_name(name);
        // Only what this copy was shipped with, so a lone executable does
        // not litter the folder it is in.
        if path.is_file() {
            targets.push((name, path));
        }
    }
    let staged: Vec<PathBuf> = targets
        .iter()
        .map(|(_, path)| with_suffix(path, ".new"))
        .collect();

    let result = extract_all(package, archive, &targets, &staged).and_then(|()| {
        // The executable goes last: until then the old version still works.
        for ((_, path), staged) in targets.iter().zip(&staged).rev() {
            swap_in(staged, path).map_err(at(path))?;
        }
        Ok(())
    });
    if result.is_err() {
        for path in &staged {
            remove_leftover(path);
        }
    }
    result
}

/// Extract every target from the archive to its staged path.
fn extract_all(
    package: Package,
    archive: &Path,
    targets: &[(&str, PathBuf)],
    staged: &[PathBuf],
) -> Result<()> {
    let mut found = vec![false; targets.len()];
    let mut visit = |entry: &Path, content: &mut dyn Read| -> Result<()> {
        // Entries are `<app folder>/<file>`. Only known names are written,
        // and never to a path taken from the archive.
        let mut parts = entry.components().skip(1);
        let (Some(name), None) = (parts.next(), parts.next()) else {
            return Ok(());
        };
        let wanted = |(target, _): &(&str, PathBuf)| name.as_os_str() == *target;
        let Some(index) = targets.iter().position(wanted) else {
            return Ok(());
        };
        write_program(&mut content.take(MAX_FILE_SIZE), &staged[index])
            .map_err(at(&staged[index]))?;
        found[index] = true;
        Ok(())
    };

    let read_error = at(archive);
    let file = fs::File::open(archive).map_err(&read_error)?;
    if package == Package::LinuxTarGz {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
        for entry in tar.entries().map_err(&read_error)? {
            let mut entry = entry.map_err(&read_error)?;
            if entry.header().entry_type().is_file() {
                let path = entry.path().map_err(&read_error)?.into_owned();
                visit(&path, &mut entry)?;
            }
        }
    } else {
        let zip_error = |err: zip::result::ZipError| read_error(err.into());
        let mut zip = zip::ZipArchive::new(file).map_err(zip_error)?;
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index).map_err(zip_error)?;
            if entry.is_file() {
                let path = PathBuf::from(entry.name());
                visit(&path, &mut entry)?;
            }
        }
    }
    match found.iter().position(|found| !found) {
        Some(missing) => Err(AppUpdateError::Incomplete {
            name: targets[missing].0.to_string(),
        }),
        None => Ok(()),
    }
}

fn write_program(content: &mut dyn Read, path: &Path) -> io::Result<()> {
    let mut file = fs::File::create(path)?;
    io::copy(content, &mut file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    file.sync_all()
}

/// Move `new` over `path`. Windows cannot overwrite a running program but can
/// rename it, so there the old file steps aside until [`clean_up`].
fn swap_in(new: &Path, path: &Path) -> io::Result<()> {
    if !cfg!(windows) {
        return fs::rename(new, path);
    }
    let old = with_suffix(path, ".old");
    remove_leftover(&old);
    fs::rename(path, &old)?;
    fs::rename(new, path).inspect_err(|_| {
        if let Err(err) = fs::rename(&old, path) {
            tracing::error!(path = %path.display(), error = %err, "could not restore the old version");
        }
    })
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Remove what an earlier update left behind: its download and, on Windows,
/// the replaced files. What is still in use goes at the next start.
pub fn clean_up(data_dir: &Path, exe: &Path) {
    let downloads = data_dir.join(DOWNLOAD_DIR);
    if downloads.exists() {
        if let Err(err) = fs::remove_dir_all(&downloads) {
            tracing::info!(error = %err, "update download not removed yet");
        }
    }
    remove_leftover(&with_suffix(exe, ".old"));
    for name in COMPANION_FILES {
        remove_leftover(&with_suffix(&exe.with_file_name(name), ".old"));
    }
}

fn remove_leftover(path: &Path) {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            tracing::info!(path = %path.display(), error = %err, "old file not removed yet");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mods::http::test_server::{serve, serve_paths, Reply};
    use std::collections::HashMap;
    use std::io::Write;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-update-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn updater(api_base: String, current: Version) -> Updater {
        Updater {
            api_base,
            current,
            ..Updater::new()
        }
    }

    fn release_json(tag: &str) -> String {
        serde_json::json!({ "tag_name": tag, "body": "- Faster", "assets": [] }).to_string()
    }

    fn release_with(name: &str, url: String, digest: Option<String>) -> Release {
        Release {
            version: Version(1, 2, 0),
            notes: String::new(),
            assets: vec![Asset {
                name: name.into(),
                browser_download_url: url,
                size: 7,
                digest,
            }],
        }
    }

    fn tar_gz(path: &Path, files: &[(&str, &str)]) {
        let gz = flate2::write::GzEncoder::new(fs::File::create(path).unwrap(), Default::default());
        let mut tar = tar::Builder::new(gz);
        for (name, content) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, name, content.as_bytes())
                .unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn versions_parse_and_compare_by_number() {
        let version = |text| Version::parse(text).unwrap();
        assert_eq!(version("v1.2.3"), version(" 1.2.3 "));
        assert!(version("0.10.0") > version("0.9.9"));
        assert!(version("1.0.0") > version("0.99.99"));
        assert_eq!(version("v0.2.0").to_string(), "0.2.0");
        for bad in ["", "1.2", "1.2.3.4", "1.2.x", "1.2.3-beta", "nightly"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert!(Version::parse(CURRENT_VERSION).is_some());
    }

    #[tokio::test]
    async fn only_a_newer_release_is_offered() {
        let (base, log) = serve(vec![Reply::new(200, release_json("v1.2.0"))]);
        let check = |current| {
            let updater = updater(base.clone(), current);
            async move { updater.check().await.unwrap() }
        };
        let release = check(Version(1, 1, 9)).await.unwrap();
        assert_eq!(release.version, Version(1, 2, 0));
        assert_eq!(release.notes, "- Faster");
        assert_eq!(check(Version(1, 2, 0)).await, None);
        assert_eq!(check(Version(2, 0, 0)).await, None);
        let request = log.lock().unwrap()[0].clone();
        assert!(
            request.starts_with("GET /repos/jra89/minecraft-manager/releases/latest "),
            "{request}"
        );
    }

    #[tokio::test]
    async fn check_failures_are_told_apart() {
        let check = |status, body: &str| {
            let (base, _) = serve(vec![Reply::new(status, body)]);
            async move { updater(base, Version(0, 1, 0)).check().await }
        };
        assert_eq!(check(404, "{}").await.unwrap(), None, "no release yet");
        let limited = check(403, "{}").await.unwrap_err();
        assert!(matches!(limited, AppUpdateError::RateLimited));
        let friendly = crate::errors::friendly_error(&limited.to_string());
        assert_eq!(friendly.message, "Too many requests — try again later");
        let status = check(500, "").await.unwrap_err();
        assert!(matches!(status, AppUpdateError::Status { status: 500, .. }));
        let json = check(200, "<html>").await.unwrap_err();
        assert!(matches!(json, AppUpdateError::Json(_)));
        let tag = check(200, &release_json("nightly")).await.unwrap_err();
        assert!(matches!(tag, AppUpdateError::BadVersion(_)));
    }

    #[tokio::test]
    async fn downloads_are_verified() {
        let dir = temp_dir("download");
        let name = "MCManager-1.2.0-linux-x64.tar.gz";
        let docs = HashMap::from([("/ok".to_string(), b"package".to_vec())]);
        let (base, _) = serve_paths(docs);
        let updater = updater(base.clone(), Version(1, 0, 0));
        let sha256 = format!("sha256:{:x}", sha2::Sha256::digest(b"package"));
        let download = |path: &str, digest: Option<String>| {
            let release = release_with(name, format!("{base}{path}"), digest);
            let (updater, dir) = (&updater, &dir);
            async move {
                let seen = std::sync::atomic::AtomicU64::new(0);
                let progress = |bytes| seen.store(bytes, std::sync::atomic::Ordering::Relaxed);
                let file = updater
                    .download(&release, Package::LinuxTarGz, dir, progress)
                    .await?;
                Ok::<_, AppUpdateError>((file, seen.into_inner()))
            }
        };

        let (file, seen) = download("/ok", Some(sha256.clone())).await.unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"package");
        assert_eq!(seen, 7);
        fs::remove_file(&file).unwrap();

        let wrong = Some(format!("sha256:{}", "0".repeat(64)));
        let err = download("/ok", wrong).await.unwrap_err();
        assert!(matches!(err, AppUpdateError::Checksum { .. }));
        let err = download("/ok", None).await.unwrap_err();
        assert!(matches!(err, AppUpdateError::NoPackage { .. }));
        let err = download("/gone", Some(sha256)).await.unwrap_err();
        assert!(matches!(err, AppUpdateError::Status { status: 404, .. }));
        let left = fs::read_dir(dir.join(DOWNLOAD_DIR)).unwrap().count();
        assert_eq!(left, 0, "nothing unverified is kept");

        clean_up(&dir, &dir.join("mc-manager"));
        assert!(!dir.join(DOWNLOAD_DIR).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_archive_replaces_the_app_and_only_the_files_it_came_with() {
        let dir = temp_dir("replace");
        let exe = dir.join("renamed-by-user");
        fs::write(&exe, "old").unwrap();
        fs::write(dir.join("icon.png"), "old icon").unwrap();
        let archive = dir.join("package.tar.gz");
        tar_gz(
            &archive,
            &[
                ("mc-manager/mc-manager", "new"),
                ("mc-manager/icon.png", "new icon"),
                ("mc-manager/README.md", "readme"),
                ("mc-manager/deep/mc-manager", "decoy"),
            ],
        );
        let restart = apply(Package::LinuxTarGz, &archive, &exe).unwrap();
        assert_eq!(restart.get_program(), exe.as_os_str());
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read(dir.join("icon.png")).unwrap(), b"new icon");
        assert!(!dir.join("README.md").exists(), "this copy had none");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&exe).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        clean_up(&dir, &exe);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3, "no leftovers");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_archive_leaves_the_app_alone() {
        let dir = temp_dir("broken");
        let exe = dir.join("mc-manager");
        fs::write(&exe, "old").unwrap();
        fs::write(dir.join("icon.png"), "old icon").unwrap();
        let archive = dir.join("package.tar.gz");
        tar_gz(&archive, &[("mc-manager/mc-manager", "new")]);
        let err = apply(Package::LinuxTarGz, &archive, &exe).unwrap_err();
        assert!(matches!(err, AppUpdateError::Incomplete { name } if name == "icon.png"));
        fs::write(&archive, "not an archive").unwrap();
        let err = apply(Package::LinuxTarGz, &archive, &exe).unwrap_err();
        assert!(matches!(err, AppUpdateError::Io { .. }));
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3, "no leftovers");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_portable_windows_zip_replaces_the_exe() {
        let dir = temp_dir("zip");
        let exe = dir.join("mc-manager.exe");
        fs::write(&exe, "old").unwrap();
        let archive = dir.join("package.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("MC Manager/mc-manager.exe", options)
            .unwrap();
        zip.write_all(b"new").unwrap();
        zip.finish().unwrap();
        apply(Package::WindowsZip, &archive, &exe).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_installed_windows_copy_is_updated_by_the_installer() {
        let setup = Path::new("updates/MCManager-Setup-1.2.0.exe");
        let command = apply(Package::WindowsSetup, setup, Path::new("mc-manager.exe")).unwrap();
        assert_eq!(command.get_program(), setup.as_os_str());
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["/UPDATE"]);
    }
}
