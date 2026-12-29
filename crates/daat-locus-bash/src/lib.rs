//! Portable command bundle. The caller controls launches and isolation.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "android",
    windows
))]
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "android",
    windows
))]
use std::{fs, sync::Arc};

pub mod tool_port;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod host;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use host::dispatch_process;

/// Portable applet names bundled into `dl-bash`.
pub const CATALOG: &[&str] = &[
    "dl-bash",
    "bash",
    "sh",
    "rg",
    "grep",
    "find",
    "xargs",
    "arch",
    "b2sum",
    "base32",
    "base64",
    "basename",
    "basenc",
    "cat",
    "cksum",
    "comm",
    "cp",
    "csplit",
    "cut",
    "date",
    "dd",
    "df",
    "dir",
    "dircolors",
    "dirname",
    "du",
    "echo",
    "env",
    "expand",
    "expr",
    "factor",
    "false",
    "fmt",
    "fold",
    "head",
    "hostid",
    "hostname",
    "join",
    "kill",
    "link",
    "ln",
    "ls",
    "md5sum",
    "mkdir",
    "mktemp",
    "more",
    "mv",
    "nice",
    "nl",
    "nohup",
    "nproc",
    "numfmt",
    "od",
    "paste",
    "pathchk",
    "pr",
    "printenv",
    "printf",
    "ptx",
    "pwd",
    "readlink",
    "realpath",
    "rm",
    "rmdir",
    "seq",
    "sha1sum",
    "sha224sum",
    "sha256sum",
    "sha384sum",
    "sha512sum",
    "shred",
    "shuf",
    "sleep",
    "sort",
    "split",
    "sum",
    "sync",
    "tac",
    "tail",
    "tee",
    "test",
    "timeout",
    "touch",
    "tr",
    "true",
    "truncate",
    "tsort",
    "tty",
    "uname",
    "unexpand",
    "uniq",
    "unlink",
    "uptime",
    "vdir",
    "wc",
    "whoami",
    "yes",
    "[",
];

fn filename(name: &str) -> String {
    format!("{name}{}", env::consts::EXE_SUFFIX)
}

const HOST_PATH_ARG: &str = "--dl-host-path";

enum Backing {
    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    ))]
    Installed {
        root: PathBuf,
        bundle: PathBuf,
        image: Arc<[u8]>,
        #[cfg(any(unix, windows))]
        _pin: Option<fs::File>,
    },
    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    ))]
    Scoped {
        // Drop `_pin` before removing `dir` so Windows can delete the directory.
        #[cfg(any(unix, windows))]
        _pin: Option<fs::File>,
        dir: tempfile::TempDir,
    },
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    )))]
    #[allow(dead_code)]
    Unsupported(PathBuf),
}

/// Owns either a persistent content-addressed command bundle or a launch-scoped
/// directory under the same application-owned command root. Keep it alive for
/// the lifetime of processes using this PATH.
pub struct CommandPath(Backing);

#[cfg(windows)]
fn pin_binary(path: &Path) -> Option<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_SHARE_READ | FILE_SHARE_WRITE without FILE_SHARE_DELETE prevents
    // external cleaners from unlinking the binary while allowing hard links.
    fs::OpenOptions::new()
        .read(true)
        .share_mode(0x0000_0001 | 0x0000_0002)
        .open(path)
        .ok()
}

#[cfg(unix)]
fn pin_unix_active(dir: &Path) -> Option<fs::File> {
    use std::os::unix::io::AsRawFd;
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(dir.join(".active"))
        .ok()?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        Some(file)
    } else {
        None
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "android",
    windows
))]
fn image_digest(image: &[u8]) -> String {
    let hash = Sha256::digest(image);
    hash[..16].iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(target_os = "android")]
fn guest_link(primary: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(primary.file_name().unwrap(), link)
}

#[cfg(target_os = "android")]
const GUEST_APPLETS: &[&str] = &["bash", "sh", "grep", "rg", "head", "cat", "wc"];

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn bundle_intact(bundle: &Path, expected_len: usize) -> bool {
    let primary = bundle.join(filename("dl-bash"));
    let Ok(meta) = fs::metadata(&primary) else {
        return false;
    };
    if !meta.is_file() || meta.len() != expected_len as u64 {
        return false;
    }
    host::names().all(|name| bundle.join(filename(name)).is_file())
}

#[cfg(target_os = "android")]
fn bundle_intact(bundle: &Path, expected_len: usize) -> bool {
    let primary = bundle.join("dl-bash");
    let Ok(meta) = fs::metadata(&primary) else {
        return false;
    };
    if !meta.is_file() || meta.len() != expected_len as u64 {
        return false;
    }
    GUEST_APPLETS
        .iter()
        .all(|name| fs::symlink_metadata(bundle.join(name)).is_ok())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn write_primary(dir: &Path, image: &[u8]) -> io::Result<PathBuf> {
    let primary = dir.join(filename("dl-bash"));
    fs::write(&primary, image)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&primary, fs::Permissions::from_mode(0o555))?;
    }
    Ok(primary)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn populate_bundle(dir: &Path, image: &[u8]) -> io::Result<()> {
    let primary = write_primary(dir, image)?;
    for name in host::names().filter(|name| *name != "dl-bash") {
        fs::hard_link(&primary, dir.join(filename(name)))?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn repair_bundle(bundle: &Path, image: &[u8]) -> io::Result<()> {
    let primary = bundle.join(filename("dl-bash"));
    let primary_ok =
        fs::metadata(&primary).is_ok_and(|meta| meta.is_file() && meta.len() == image.len() as u64);
    if !primary_ok {
        let mut temp = tempfile::Builder::new()
            .prefix(".dl-bash-")
            .tempfile_in(bundle)?;
        io::Write::write_all(&mut temp, image)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o555))?;
        }
        temp.persist(&primary).map_err(|e| e.error)?;
    }
    for name in host::names().filter(|name| *name != "dl-bash") {
        let entry = bundle.join(filename(name));
        if !entry.is_file() {
            match fs::hard_link(&primary, &entry) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "android")]
fn populate_guest_aliases(dir: &Path, commands: &[String]) -> io::Result<()> {
    let primary = dir.join("dl-bash");
    // The bundled shell also aliases these pipeline stages to record tool receipts.
    for name in GUEST_APPLETS
        .iter()
        .copied()
        .chain(commands.iter().map(String::as_str))
    {
        if !tool_port::command_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid command name",
            ));
        }
        guest_link(&primary, &dir.join(name))?;
    }
    Ok(())
}

#[cfg(target_os = "android")]
fn populate_bundle(dir: &Path, image: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let primary = dir.join("dl-bash");
    fs::write(&primary, image)?;
    fs::set_permissions(&primary, fs::Permissions::from_mode(0o555))?;
    populate_guest_aliases(dir, &[])
}

#[cfg(target_os = "android")]
fn repair_bundle(bundle: &Path, image: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let primary = bundle.join("dl-bash");
    let primary_ok =
        fs::metadata(&primary).is_ok_and(|meta| meta.is_file() && meta.len() == image.len() as u64);
    if !primary_ok {
        let mut temp = tempfile::Builder::new()
            .prefix(".dl-bash-")
            .tempfile_in(bundle)?;
        io::Write::write_all(&mut temp, image)?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o555))?;
        temp.persist(&primary).map_err(|e| e.error)?;
    }
    for name in GUEST_APPLETS {
        let entry = bundle.join(name);
        if fs::symlink_metadata(&entry).is_err() {
            match guest_link(&primary, &entry) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "android",
    windows
))]
fn ensure_bundle(bundles_dir: &Path, bundle: &Path, image: &[u8]) -> io::Result<()> {
    fs::create_dir_all(bundles_dir)?;
    let staging = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(bundles_dir)?;
    populate_bundle(staging.path(), image)?;
    if bundle.exists() {
        let retired = bundles_dir.join(format!(
            ".retired-{}",
            staging
                .path()
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("old")
        ));
        if fs::rename(bundle, &retired).is_ok() {
            let staged = staging.keep();
            let rename_result = fs::rename(&staged, bundle);
            let _ = fs::remove_dir_all(&retired);
            if let Err(err) = rename_result {
                let _ = fs::remove_dir_all(&staged);
                if bundle_intact(bundle, image.len()) {
                    return Ok(());
                }
                return Err(err);
            }
            return Ok(());
        }
        drop(staging);
        repair_bundle(bundle, image)?;
        if !bundle_intact(bundle, image.len()) {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "Command bundle remains incomplete after repair",
            ));
        }
        return Ok(());
    }
    let staged = staging.keep();
    if let Err(err) = fs::rename(&staged, bundle) {
        let _ = fs::remove_dir_all(&staged);
        if bundle_intact(bundle, image.len()) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "android",
    windows
))]
fn reclaim_stale(bundles_dir: &Path, active_name: &str, launches_dir: &Path) {
    if let Ok(entries) = fs::read_dir(bundles_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let is_old_bundle = name.starts_with("bundle-") && name != active_name;
            let is_staging = name.starts_with(".staging-") || name.starts_with(".retired-");
            if is_old_bundle || is_staging {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    if let Ok(entries) = fs::read_dir(launches_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("launch-"))
            {
                continue;
            }
            #[cfg(windows)]
            match fs::remove_file(path.join(filename("bash"))) {
                Ok(()) => {
                    let _ = fs::remove_dir_all(&path);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    let _ = fs::remove_dir_all(&path);
                }
                Err(_) => {}
            }
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let active = path.join(".active");
                let can_remove = match fs::OpenOptions::new().read(true).write(true).open(&active) {
                    Ok(file) => unsafe {
                        libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0
                    },
                    Err(err) if err.kind() == io::ErrorKind::NotFound => true,
                    Err(_) => false,
                };
                if can_remove {
                    let _ = fs::remove_dir_all(&path);
                }
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn populate_scoped(primary: &Path, dir: &Path, commands: &[String]) -> io::Result<()> {
    for name in host::names() {
        fs::hard_link(primary, dir.join(filename(name)))?;
    }
    for name in commands {
        fs::hard_link(primary, dir.join(filename(name)))?;
    }
    Ok(())
}

impl CommandPath {
    /// Install (or reuse) the persistent digest-keyed `dl-bash` bundle under
    /// `root/bundles/bundle-<digest>` and prepare `root/launches` for
    /// launch-scoped tool command directories.
    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    ))]
    pub fn install(root: &Path, image: &[u8]) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let root = strip_verbatim(root.canonicalize()?);
        let bundles_dir = root.join("bundles");
        let launches_dir = root.join("launches");
        fs::create_dir_all(&bundles_dir)?;
        fs::create_dir_all(&launches_dir)?;
        let bundle_name = format!("bundle-{}", image_digest(image));
        let bundle = bundles_dir.join(&bundle_name);
        // DL.CommandRuntime.selectBundleAction
        if !bundle_intact(&bundle, image.len()) {
            ensure_bundle(&bundles_dir, &bundle, image)?;
        }
        reclaim_stale(&bundles_dir, &bundle_name, &launches_dir);
        #[cfg(windows)]
        let _pin = pin_binary(&bundle.join(filename("dl-bash")));
        #[cfg(unix)]
        let _pin = None;
        Ok(Self(Backing::Installed {
            root,
            bundle,
            image: Arc::from(image),
            #[cfg(any(unix, windows))]
            _pin,
        }))
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn scoped(&self, commands: &[String]) -> io::Result<Self> {
        for name in commands {
            if name != "[" && !tool_port::command_name(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid command name",
                ));
            }
        }
        let (launches_dir, source_bundle, heal) = match &self.0 {
            Backing::Installed {
                root,
                bundle,
                image,
                ..
            } => (
                root.join("launches"),
                bundle.as_path(),
                Some((root.join("bundles"), Arc::clone(image))),
            ),
            Backing::Scoped { dir, .. } => {
                let launches = dir
                    .path()
                    .parent()
                    .ok_or_else(|| io::Error::other("Missing launches parent directory"))?
                    .to_owned();
                (launches, dir.path(), None)
            }
        };
        if let Some((bundles_dir, image)) = &heal
            && !bundle_intact(source_bundle, image.len())
        {
            ensure_bundle(bundles_dir, source_bundle, image)?;
        }
        fs::create_dir_all(&launches_dir)?;
        let primary = source_bundle.join(filename("dl-bash"));
        let mut directory = tempfile::Builder::new()
            .prefix("launch-")
            .tempdir_in(&launches_dir)?;
        match populate_scoped(&primary, directory.path(), commands) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound && heal.is_some() => {
                let (bundles_dir, image) = heal.as_ref().unwrap();
                ensure_bundle(bundles_dir, source_bundle, image)?;
                directory = tempfile::Builder::new()
                    .prefix("launch-")
                    .tempdir_in(&launches_dir)?;
                populate_scoped(&primary, directory.path(), commands)?;
            }
            Err(err) => return Err(err),
        }
        #[cfg(windows)]
        let _pin = pin_binary(&directory.path().join(filename("bash")));
        #[cfg(unix)]
        let _pin = pin_unix_active(directory.path());
        Ok(Self(Backing::Scoped {
            #[cfg(any(unix, windows))]
            _pin,
            dir: directory,
        }))
    }

    #[cfg(target_os = "android")]
    pub fn scoped(&self, commands: &[String]) -> io::Result<Self> {
        for name in commands {
            if !tool_port::command_name(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid command name",
                ));
            }
        }
        let (launches_dir, source_bundle, heal) = match &self.0 {
            Backing::Installed {
                root,
                bundle,
                image,
                ..
            } => (
                root.join("launches"),
                bundle.as_path(),
                Some((root.join("bundles"), Arc::clone(image))),
            ),
            Backing::Scoped { dir, .. } => {
                let launches = dir
                    .path()
                    .parent()
                    .ok_or_else(|| io::Error::other("Missing launches parent directory"))?
                    .to_owned();
                (launches, dir.path(), None)
            }
        };
        if let Some((bundles_dir, image)) = &heal
            && !bundle_intact(source_bundle, image.len())
        {
            ensure_bundle(bundles_dir, source_bundle, image)?;
        }
        fs::create_dir_all(&launches_dir)?;
        let stage = tempfile::Builder::new()
            .prefix("launch-")
            .tempdir_in(&launches_dir)?;
        let src = source_bundle.join("dl-bash");
        let dst = stage.path().join("dl-bash");
        match fs::copy(&src, &dst) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound && heal.is_some() => {
                let (bundles_dir, image) = heal.as_ref().unwrap();
                ensure_bundle(bundles_dir, source_bundle, image)?;
                fs::copy(&src, &dst)?;
            }
            Err(err) => return Err(err),
        }
        populate_guest_aliases(stage.path(), commands)?;
        let _pin = pin_unix_active(stage.path());
        Ok(Self(Backing::Scoped { _pin, dir: stage }))
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    )))]
    pub fn install(_: &Path, _: &[u8]) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Portable shell is not supported on this target",
        ))
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    )))]
    pub fn scoped(&self, _: &[String]) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Portable shell is not supported on this target",
        ))
    }

    pub fn directory(&self) -> &Path {
        match &self.0 {
            #[cfg(any(
                target_os = "linux",
                target_os = "macos",
                target_os = "android",
                windows
            ))]
            Backing::Installed { bundle, .. } => bundle,
            #[cfg(any(
                target_os = "linux",
                target_os = "macos",
                target_os = "android",
                windows
            ))]
            Backing::Scoped { dir, .. } => dir.path(),
            #[cfg(not(any(
                target_os = "linux",
                target_os = "macos",
                target_os = "android",
                windows
            )))]
            Backing::Unsupported(path) => path,
        }
    }

    pub fn shell(&self) -> PathBuf {
        self.directory().join(filename("bash"))
    }

    /// Pass source as one operand; never let it be parsed as a shell option.
    /// Host-read launches prepend the bundle to the forwarded PATH.
    pub fn command_args(source: String, host_path: bool) -> Vec<String> {
        Self::launch_args("--dl-command-bundle", source, host_path)
    }

    pub fn pty_args(source: String, host_path: bool) -> Vec<String> {
        Self::launch_args("--dl-command-pty", source, host_path)
    }

    fn launch_args(mode: &str, source: String, host_path: bool) -> Vec<String> {
        let mut args = vec![mode.into(), source];
        if host_path {
            args.push(HOST_PATH_ARG.into());
        }
        args
    }

    pub const PTY_STARTED: &'static str = "DL_CONPTY_STARTED";
    pub const PTY_EXIT: &'static str = "DL_CONPTY_EXIT ";
    pub const PTY_DRAINED: &'static str = "DL_CONPTY_DRAINED";

    pub fn prepend(&self, inherited: Option<&OsStr>) -> io::Result<OsString> {
        prepend_directory(self.directory(), inherited)
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "android",
    windows
))]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

fn prepend_directory(directory: &Path, inherited: Option<&OsStr>) -> io::Result<OsString> {
    let rest = inherited.into_iter().flat_map(env::split_paths);
    env::join_paths(std::iter::once(directory.to_owned()).chain(rest))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}
