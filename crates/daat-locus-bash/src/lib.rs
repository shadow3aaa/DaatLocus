//! Portable command bundle. The caller controls launches and isolation.
use std::{
    env,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
};

pub mod tool_port;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod host;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use host::dispatch_process;

fn filename(name: &str) -> String {
    format!("{name}{}", env::consts::EXE_SUFFIX)
}

/// Owns the published executable entries. Keep it alive for the lifetime of
/// processes using this PATH. Sandboxed callers must grant read access to this
/// directory themselves; this API neither grants access nor starts processes.
pub struct CommandPath(tempfile::TempDir);

const HOST_PATH_ARG: &str = "--dl-host-path";

#[cfg(target_os = "android")]
fn guest_link(primary: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(primary.file_name().unwrap(), link)
}

impl CommandPath {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn scoped(&self, commands: &[String]) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("dl-command-path-")
            .tempdir()?;
        let primary = self.directory().join(filename("dl-bash"));
        fn names<'a>(commands: &'a [String]) -> impl Iterator<Item = &'a str> {
            host::names()
                .map(|name| -> &'a str { name })
                .chain(commands.iter().map(String::as_str))
        }
        for name in names(commands) {
            if name != "[" && !tool_port::command_name(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid command name",
                ));
            }
            fs::hard_link(&primary, directory.path().join(filename(name)))?;
        }
        Ok(Self(directory))
    }
    /// Stage the trusted `dl-bash` image once, then publish real hard-linked
    /// entries named for each applet. Never links to a caller's PATH binary.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn publish(image: &[u8]) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("dl-command-path-")
            .tempdir()?;
        let primary = directory.path().join(filename("dl-bash"));
        fs::write(&primary, image)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&primary, fs::Permissions::from_mode(0o555))?;
        }
        for name in host::names().filter(|name| *name != "dl-bash") {
            fs::hard_link(&primary, directory.path().join(filename(name)))?;
        }
        Ok(Self(directory))
    }

    #[cfg(target_os = "android")]
    pub fn publish(image: &[u8]) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let stage = tempfile::Builder::new().prefix("dl-guest-bin-").tempdir()?;
        let primary = stage.path().join("dl-bash");
        fs::write(&primary, image)?;
        fs::set_permissions(&primary, fs::Permissions::from_mode(0o555))?;
        let bundle = Self(stage);
        bundle.guest_aliases(&[])?;
        Ok(bundle)
    }

    #[cfg(target_os = "android")]
    pub fn scoped(&self, commands: &[String]) -> io::Result<Self> {
        let stage = tempfile::Builder::new().prefix("dl-guest-bin-").tempdir()?;
        fs::copy(
            self.directory().join("dl-bash"),
            stage.path().join("dl-bash"),
        )?;
        let bundle = Self(stage);
        bundle.guest_aliases(commands)?;
        Ok(bundle)
    }

    #[cfg(target_os = "android")]
    fn guest_aliases(&self, commands: &[String]) -> io::Result<()> {
        let primary = self.directory().join("dl-bash");
        // The bundled shell also aliases these pipeline stages to record tool receipts.
        for name in ["bash", "sh", "grep", "rg", "head", "cat", "wc"]
            .into_iter()
            .chain(commands.iter().map(String::as_str))
        {
            if !tool_port::command_name(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid command name",
                ));
            }
            guest_link(&primary, &self.directory().join(name))?;
        }
        Ok(())
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    )))]
    pub fn publish(_: &[u8]) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Portable shell is not supported on this target",
        ))
    }

    pub fn directory(&self) -> &Path {
        self.0.path()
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

fn prepend_directory(directory: &Path, inherited: Option<&OsStr>) -> io::Result<OsString> {
    let rest = inherited.into_iter().flat_map(env::split_paths);
    env::join_paths(std::iter::once(directory.to_owned()).chain(rest))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}
