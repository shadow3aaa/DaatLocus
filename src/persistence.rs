use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use miette::{IntoDiagnostic, Result};
use serde::Serialize;
use uuid::Uuid;

use crate::daat_locus_paths::{DaatLocusPaths, daat_locus_paths, daat_locus_paths_sync};

#[derive(Clone, Debug)]
pub struct PersistenceStore {
    paths: DaatLocusPaths,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistenceFileMode {
    Default,
    Private,
}

impl PersistenceStore {
    pub const fn from_paths(paths: DaatLocusPaths) -> Self {
        Self { paths }
    }

    pub async fn runtime() -> Self {
        Self {
            paths: daat_locus_paths().await,
        }
    }

    pub fn runtime_sync() -> Self {
        Self {
            paths: daat_locus_paths_sync(),
        }
    }

    pub fn config_file(&self, file_name: &str) -> PathBuf {
        self.paths.config_file(file_name)
    }

    pub fn state_file(&self, file_name: &str) -> PathBuf {
        self.paths.state_file(file_name)
    }
}

pub fn write_json_pretty_atomic_sync<T>(
    path: &Path,
    value: &T,
    mode: PersistenceFileMode,
) -> Result<()>
where
    T: Serialize + ?Sized,
{
    let bytes = serde_json::to_vec_pretty(value).into_diagnostic()?;
    write_bytes_atomic_sync(path, &bytes, mode).into_diagnostic()
}

pub async fn write_bytes_atomic(
    path: PathBuf,
    bytes: Vec<u8>,
    mode: PersistenceFileMode,
) -> io::Result<()> {
    tokio::task::spawn_blocking(move || write_bytes_atomic_sync(&path, &bytes, mode))
        .await
        .map_err(|err| io::Error::other(format!("atomic write task failed: {err}")))?
}

pub fn write_bytes_atomic_sync(
    path: &Path,
    bytes: &[u8],
    mode: PersistenceFileMode,
) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no parent: {}", path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;

    let temp_path = create_unique_temp_path(path);
    let write_result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        if mode == PersistenceFileMode::Private {
            set_private_file_permissions(&temp_path)?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        if mode == PersistenceFileMode::Private {
            set_private_file_permissions(path)?;
        }
        sync_parent_dir(parent);
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

pub fn set_private_file_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
    #[cfg(windows)]
    {
        crate::actors::permissions::protect_private_path(path).map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Cannot establish private storage permissions",
            )
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Private storage permissions are unavailable",
        ))
    }
}

fn create_unique_temp_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map_or_else(|| "state".into(), |name| name.to_string_lossy());
    parent.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ))
}

fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        fs::File::open(path)
            .and_then(|directory| directory.sync_all())
            .expect("parent directory should sync after durable write");
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_complete_file() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let path = tempdir.path().join("state.bin");

        write_bytes_atomic_sync(&path, b"old", PersistenceFileMode::Default).expect("write old");
        write_bytes_atomic_sync(&path, b"new", PersistenceFileMode::Default).expect("write new");

        assert_eq!(fs::read(&path).expect("read state"), b"new");
        assert!(
            fs::read_dir(tempdir.path())
                .expect("read dir")
                .all(|entry| !entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_atomic_write_sets_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tempdir = tempfile::tempdir().expect("tempdir");
        let path = tempdir.path().join("config.toml");

        write_bytes_atomic_sync(&path, b"secret", PersistenceFileMode::Private)
            .expect("write private");

        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
