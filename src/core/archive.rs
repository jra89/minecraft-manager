//! Unpacking downloaded zip and tar.gz archives.
//!
//! Downloads are untrusted: an entry whose path would land outside the
//! target folder (zip slip) stops the extraction with
//! [`ArchiveError::Escape`].

use std::fs;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

/// The format of a downloaded archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    TarGz,
}

impl ArchiveKind {
    /// The file extension, without the leading dot.
    pub fn extension(self) -> &'static str {
        match self {
            ArchiveKind::Zip => "zip",
            ArchiveKind::TarGz => "tar.gz",
        }
    }

    /// The kind a file name ends with, if any.
    pub fn from_name(name: &str) -> Option<Self> {
        if name.ends_with(".zip") {
            Some(ArchiveKind::Zip)
        } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            Some(ArchiveKind::TarGz)
        } else {
            None
        }
    }
}

/// Why an archive could not be unpacked.
#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read zip archive {path}: {source}")]
    Zip {
        path: PathBuf,
        #[source]
        source: zip::result::ZipError,
    },
    #[error("archive entry '{entry}' escapes the extraction target")]
    Escape { entry: String },
}

fn io_at(path: &Path) -> impl Fn(std::io::Error) -> ArchiveError + '_ {
    move |source| ArchiveError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Extract an archive of the given kind into `target`.
pub fn extract(archive_path: &Path, target: &Path, kind: ArchiveKind) -> Result<(), ArchiveError> {
    match kind {
        ArchiveKind::Zip => extract_zip(archive_path, target),
        ArchiveKind::TarGz => extract_tar_gz(archive_path, target),
    }
}

fn extract_zip(zip_path: &Path, target: &Path) -> Result<(), ArchiveError> {
    let file = fs::File::open(zip_path).map_err(io_at(zip_path))?;
    let zip_error = |source| ArchiveError::Zip {
        path: zip_path.to_path_buf(),
        source,
    };
    let mut archive = zip::ZipArchive::new(file).map_err(zip_error)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(zip_error)?;
        let Some(name) = entry.enclosed_name() else {
            return Err(ArchiveError::Escape {
                entry: entry.name().to_string(),
            });
        };
        let out_path = target.join(name);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(io_at(&out_path))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(io_at(parent))?;
        }
        let mut out_file = fs::File::create(&out_path).map_err(io_at(&out_path))?;
        std::io::copy(&mut entry, &mut out_file).map_err(io_at(&out_path))?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode & 0o7777));
        }
    }
    Ok(())
}

/// tar 0.4 reports every failure as `std::io::Error`.
fn extract_tar_gz(archive_path: &Path, target: &Path) -> Result<(), ArchiveError> {
    let read_error = io_at(archive_path);
    let file = fs::File::open(archive_path).map_err(&read_error)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    for entry in archive.entries().map_err(&read_error)? {
        let mut entry = entry.map_err(&read_error)?;
        let name = entry.path().map_err(&read_error)?.into_owned();
        if name.is_absolute() || name.components().any(|c| c == Component::ParentDir) {
            return Err(ArchiveError::Escape {
                entry: name.display().to_string(),
            });
        }
        let out_path = target.join(&name);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(io_at(parent))?;
        }
        // `unpack` handles files, directories, symlinks and permissions.
        entry.unpack(&out_path).map_err(&read_error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-archive-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_zip(path: &Path, entries: &[(&str, &str)]) {
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        for (name, content) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn write_tar_gz(path: &Path, entries: &[(&str, &str)]) {
        let gz = flate2::write::GzEncoder::new(
            fs::File::create(path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut tar = tar::Builder::new(gz);
        for (name, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            // `append_data` would refuse the `..` names the tests need.
            header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            tar.append(&header, content.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn kinds_come_from_file_names() {
        assert_eq!(ArchiveKind::from_name("a.zip"), Some(ArchiveKind::Zip));
        assert_eq!(ArchiveKind::from_name("a.tar.gz"), Some(ArchiveKind::TarGz));
        assert_eq!(ArchiveKind::from_name("a.tgz"), Some(ArchiveKind::TarGz));
        assert_eq!(ArchiveKind::from_name("a.exe"), None);
        assert_eq!(ArchiveKind::TarGz.extension(), "tar.gz");
    }

    #[test]
    fn zip_and_tar_gz_unpack_nested_files() {
        let dir = temp_dir("unpack");
        write_zip(&dir.join("a.zip"), &[("bin/tool", "zip")]);
        write_tar_gz(&dir.join("a.tar.gz"), &[("pkg/bin/tool", "tar")]);
        extract(&dir.join("a.zip"), &dir.join("z"), ArchiveKind::Zip).unwrap();
        extract(&dir.join("a.tar.gz"), &dir.join("t"), ArchiveKind::TarGz).unwrap();
        assert_eq!(fs::read_to_string(dir.join("z/bin/tool")).unwrap(), "zip");
        assert_eq!(
            fs::read_to_string(dir.join("t/pkg/bin/tool")).unwrap(),
            "tar"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_escaping_the_target_are_refused() {
        let dir = temp_dir("escape");
        write_zip(&dir.join("evil.zip"), &[("../evil", "x")]);
        write_tar_gz(&dir.join("evil.tar.gz"), &[("../evil", "x")]);
        let target = dir.join("out");
        for (file, kind) in [
            ("evil.zip", ArchiveKind::Zip),
            ("evil.tar.gz", ArchiveKind::TarGz),
        ] {
            let err = extract(&dir.join(file), &target, kind).unwrap_err();
            assert!(matches!(err, ArchiveError::Escape { .. }), "{file}: {err}");
        }
        assert!(!dir.join("evil").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_archive_is_an_error() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join("bad.zip"), b"not a zip").unwrap();
        fs::write(dir.join("bad.tar.gz"), b"not gzip").unwrap();
        assert!(extract(&dir.join("bad.zip"), &dir.join("o"), ArchiveKind::Zip).is_err());
        assert!(extract(&dir.join("bad.tar.gz"), &dir.join("o"), ArchiveKind::TarGz).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
