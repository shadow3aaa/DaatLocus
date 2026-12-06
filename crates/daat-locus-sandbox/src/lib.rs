//! Rust translation of `DL.Sandbox`, for trusted backend callers only.
//! The host adapter must satisfy the explicit `PlatformAssumptions`.

mod native;

use std::{
    ffi::OsStr,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

#[derive(Clone, Debug)]
pub struct Grant {
    pub path: PathBuf,
    /// Write permission includes read permission; read grants do not add writes.
    pub access: Access,
}

#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub grants: Vec<Grant>,
    pub exclusions: Vec<PathBuf>,
    pub read_only: bool,
    /// Permit ordinary host-file reads and execution without a path grant.
    /// This does not bypass host permissions or permit writes.
    pub host_reads: bool,
}

#[derive(Clone, Debug)]
pub struct Invocation {
    pub executable: PathBuf,
    pub directory: PathBuf,
    pub args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    #[cfg(target_os = "linux")]
    Namespace,
    #[cfg(windows)]
    SecurityEnvironment,
    #[cfg(target_os = "macos")]
    Seatbelt,
}

impl Engine {
    fn host() -> Option<Self> {
        #[cfg(target_os = "linux")]
        return Some(Self::Namespace);
        #[cfg(windows)]
        return Some(Self::SecurityEnvironment);
        #[cfg(target_os = "macos")]
        return Some(Self::Seatbelt);
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        None
    }
}

struct Object {
    path: PathBuf,
    directory: bool,
}

impl Object {
    fn resolve(input: &Path) -> io::Result<Self> {
        if !input.is_absolute() {
            return Err(invalid("Sandbox paths must be absolute"));
        }
        let path = native::local_path(fs::canonicalize(input)?)?;
        let Some(text) = path.to_str() else {
            return Err(invalid("Sandbox paths must be Unicode"));
        };
        if text.contains('\0') || path.parent().is_none() {
            return Err(invalid(
                "Volume roots and invalid sandbox paths are not supported",
            ));
        }
        let ty = fs::metadata(&path)?.file_type();
        if !ty.is_dir() && !ty.is_file() {
            return Err(invalid(
                "Sandbox paths must name existing files or directories",
            ));
        }
        Ok(Self {
            path,
            directory: ty.is_dir(),
        })
    }

    fn covers(&self, path: &Path) -> bool {
        let mut tail = path.components();
        for component in self.path.components() {
            if !tail
                .next()
                .is_some_and(|part| same_component(component.as_os_str(), part.as_os_str()))
            {
                return false;
            }
        }
        self.directory || tail.next().is_none()
    }

    fn overlaps(&self, other: &Object) -> bool {
        self.covers(&other.path) || other.covers(&self.path)
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn text(&self) -> &str {
        self.path
            .to_str()
            .expect("resolved sandbox paths are Unicode")
    }
}

fn same_component(left: &OsStr, right: &OsStr) -> bool {
    #[cfg(windows)]
    return native::same_component(left, right);
    #[cfg(not(windows))]
    return left == right;
}

struct Scope {
    object: Object,
    mode: Access,
}

#[cfg(any(windows, target_os = "macos"))]
enum Rule<'a> {
    Grant(&'a Scope),
    Deny(&'a Object),
}

struct Plan {
    grants: Vec<Scope>,
    host_reads: bool,
    #[cfg(any(windows, target_os = "macos"))]
    exclusions: Vec<Object>,
    image: Object,
    cwd: Object,
    args: Vec<String>,
}

impl Plan {
    fn compile(policy: &Policy, invocation: Invocation) -> io::Result<Self> {
        Engine::host().ok_or_else(unsupported)?;
        let grants = policy
            .grants
            .iter()
            .map(|g| {
                Ok(Scope {
                    object: Object::resolve(&g.path)?,
                    mode: if policy.read_only {
                        Access::Read
                    } else {
                        g.access
                    },
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        for (index, scope) in grants.iter().enumerate() {
            if grants[index + 1..]
                .iter()
                .any(|other| scope.object.overlaps(&other.object))
            {
                return Err(invalid("Sandbox grants must be disjoint"));
            }
        }
        let exclusions = policy
            .exclusions
            .iter()
            .map(|path| Object::resolve(path))
            .collect::<io::Result<Vec<_>>>()?;
        if grants
            .iter()
            .any(|scope| exclusions.iter().any(|deny| scope.object.overlaps(deny)))
        {
            return Err(invalid("Sandbox grants intersect an exclusion"));
        }
        if policy.host_reads && !exclusions.is_empty() {
            return Err(invalid("Host-read sandbox does not accept read exclusions"));
        }
        let image = Object::resolve(&invocation.executable)?;
        let cwd = Object::resolve(&invocation.directory)?;
        let readable = |object: &Object| {
            policy.host_reads || grants.iter().any(|g| g.object.covers(&object.path))
        };
        if image.directory
            || !cwd.directory
            || !readable(&image)
            || !readable(&cwd)
            || invocation.args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(invalid(
                "Sandbox requires an accessible executable and working directory, and valid arguments",
            ));
        }
        Ok(Self {
            grants,
            host_reads: policy.host_reads,
            #[cfg(any(windows, target_os = "macos"))]
            exclusions,
            image,
            cwd,
            args: invocation.args,
        })
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn command_env(&self) -> impl Iterator<Item = (&'static str, std::ffi::OsString)> {
        command_env().filter(|_| self.host_reads)
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn rules(&self) -> impl Iterator<Item = Rule<'_>> {
        self.grants
            .iter()
            .map(Rule::Grant)
            .chain(self.exclusions.iter().map(Rule::Deny))
    }
}

fn command_env() -> impl Iterator<Item = (&'static str, std::ffi::OsString)> {
    // DL.Sandbox.commandEnv. Nothing from this environment grants access.
    #[cfg(windows)]
    let names = [
        "PATH",
        "PATHEXT",
        "HOME",
        "SystemRoot",
        "WINDIR",
        "COMSPEC",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMDATA",
        "TEMP",
        "TMP",
    ];
    #[cfg(not(windows))]
    let names = ["PATH", "HOME"];
    names
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "Native sandbox unavailable")
}

#[derive(Clone, Copy)]
enum State {
    Owned,
    Stopping,
    Terminal(Exit),
}

/// The native supervisor's status, which can also describe a setup failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    pub fn success(self) -> bool {
        self == Self::Code(0)
    }
}

pub type Output = Box<dyn Read + Send>;
pub type Input = Box<dyn io::Write + Send>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Pipes,
    BrokerPipes,
    Pty,
}

trait Process: Send {
    fn poll(&mut self) -> io::Result<Option<Exit>>;
    fn stop(&mut self) -> io::Result<()>;
    fn take_stdout(&mut self) -> Option<Output>;
    fn take_stderr(&mut self) -> Option<Output>;
    fn take_stdin(&mut self) -> Option<Input> {
        None
    }
}

pub struct Child {
    process: Box<dyn Process>,
    state: State,
}

impl Child {
    /// A successful call owns a native supervisor, not a successful workload.
    /// The caller must keep the host bindings stable and grant only trusted
    /// host objects. Host-read mode forwards a fixed command environment;
    /// scoped Windows launches use the OS account's default. Drain both output
    /// pipes concurrently when observing a child.
    pub fn spawn(policy: &Policy, invocation: Invocation) -> io::Result<Self> {
        Self::spawn_with_transport(policy, invocation, Transport::Pipes)
    }

    pub fn spawn_with_transport(
        policy: &Policy,
        invocation: Invocation,
        transport: Transport,
    ) -> io::Result<Self> {
        let plan = Plan::compile(policy, invocation)?;
        let process = native::launch(&plan, transport)?;
        Ok(Self {
            process,
            state: State::Owned,
        })
    }

    /// Separate transport entry for an explicitly authorized full-access launch.
    /// Never called by the sandbox compiler or as a fallback from `spawn`.
    pub fn spawn_direct(invocation: Invocation, transport: Transport) -> io::Result<Self> {
        let process = native::direct(invocation, transport)?;
        Ok(Self {
            process,
            state: State::Owned,
        })
    }

    pub fn poll(&mut self) -> io::Result<Option<Exit>> {
        if let State::Terminal(exit) = self.state {
            return Ok(Some(exit));
        }
        let result = self.process.poll()?;
        if let Some(exit) = result {
            self.state = State::Terminal(exit);
        }
        Ok(result)
    }

    /// Requests termination of the native supervisor. Only `poll` reports
    /// supervisor exit, and neither method certifies descendant termination.
    pub fn cancel(&mut self) -> io::Result<()> {
        if matches!(self.state, State::Owned) {
            self.process.stop()?;
            self.state = State::Stopping;
        }
        Ok(())
    }

    pub fn take_stdout(&mut self) -> Option<Output> {
        self.process.take_stdout()
    }

    pub fn take_stdin(&mut self) -> Option<Input> {
        self.process.take_stdin()
    }

    pub fn take_stderr(&mut self) -> Option<Output> {
        self.process.take_stderr()
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if !matches!(self.state, State::Terminal(_)) {
            let _ = self.process.stop();
        }
    }
}

#[cfg(all(test, any(target_os = "linux", windows, target_os = "macos")))]
mod native_tests;
