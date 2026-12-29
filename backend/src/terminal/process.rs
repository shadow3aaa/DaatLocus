//! Direct OS process supervisor and native I/O transports, translated from
//! `DL.Terminal` (`commandEnv`, `Exit`, `ProcessState`, `advanceProcess`,
//! `takePipe`, `NativeIo`). There is no OS filesystem sandbox confinement.

#![cfg_attr(target_family = "wasm", allow(dead_code))]

use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::PathBuf,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub executable: PathBuf,
    pub directory: PathBuf,
    pub args: Vec<String>,
}

/// The native supervisor's terminal exit status (`DL.Terminal.Exit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    #[allow(dead_code)]
    pub fn success(self) -> bool {
        self == Self::Code(0)
    }
}

pub type Output = Box<dyn Read + Send>;
pub type Input = Box<dyn Write + Send>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Pipes,
    BrokerPipes,
    Pty,
}

/// `DL.Terminal.ProcessState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Owned,
    Stopping,
    Terminal(Exit),
}

/// `DL.Terminal.commandEnv`: forwarded caller environment variables for direct
/// command lookup and profile locations.
pub fn command_env() -> impl Iterator<Item = (&'static str, OsString)> {
    #[cfg(windows)]
    const NAMES: &[&str] = &[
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
    const NAMES: &[&str] = &["PATH", "HOME"];
    NAMES
        .iter()
        .copied()
        .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
}

trait Process: Send {
    fn poll(&mut self) -> io::Result<Option<Exit>>;
    fn stop(&mut self) -> io::Result<()>;
    fn take_stdout(&mut self) -> Option<Output>;
    fn take_stderr(&mut self) -> Option<Output>;
    fn take_stdin(&mut self) -> Option<Input>;
}

pub struct Child {
    process: Box<dyn Process>,
    state: State,
}

impl Child {
    /// Spawn a direct child supervisor over the requested native transport.
    /// Drain active output streams concurrently when observing a child.
    pub fn spawn(invocation: &Invocation, transport: Transport) -> io::Result<Self> {
        #[cfg(not(target_family = "wasm"))]
        {
            let process = native::direct(invocation, transport)?;
            Ok(Self {
                process,
                state: State::Owned,
            })
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = (invocation, transport);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Host OS process spawning is unavailable on WASM",
            ))
        }
    }

    #[allow(dead_code)]
    pub fn state(&self) -> State {
        self.state
    }

    /// `DL.Terminal.advanceProcess` for `.poll`.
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

    /// `DL.Terminal.advanceProcess` for `.cancel`: requests termination without
    /// synthesizing an exit status. Only `poll` transitions to `State::Terminal`.
    pub fn cancel(&mut self) -> io::Result<()> {
        if matches!(self.state, State::Owned) {
            self.process.stop()?;
            self.state = State::Stopping;
        }
        Ok(())
    }

    /// `DL.Terminal.takePipe` for `.stdout`.
    pub fn take_stdout(&mut self) -> Option<Output> {
        self.process.take_stdout()
    }

    /// `DL.Terminal.takePipe` for `.stderr`.
    pub fn take_stderr(&mut self) -> Option<Output> {
        self.process.take_stderr()
    }

    pub fn take_stdin(&mut self) -> Option<Input> {
        self.process.take_stdin()
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // DL.Terminal.processEffect(_, .release): stop unless already terminal.
        if !matches!(self.state, State::Terminal(_)) {
            let _ = self.process.stop();
        }
    }
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use super::{Exit, Input, Invocation, Output, Process, Transport, command_env};
    use std::{
        io,
        process::{Command, Stdio},
    };

    fn invalid(message: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, message)
    }

    pub(super) fn direct(
        invocation: &Invocation,
        transport: Transport,
    ) -> io::Result<Box<dyn Process>> {
        if !invocation.executable.is_absolute() || !invocation.directory.is_absolute() {
            return Err(invalid("Direct terminal requires absolute launch paths"));
        }
        if invocation.args.iter().any(|arg| arg.contains('\0')) {
            return Err(invalid("Direct terminal arguments cannot contain NUL"));
        }
        let mut command = Command::new(&invocation.executable);
        command
            .current_dir(&invocation.directory)
            .args(&invocation.args)
            .env_clear()
            .envs(command_env());
        #[cfg(target_os = "android")]
        // The app initializes tempfile to its writable cache. The loader uses this
        // host path before applying its separate guest TMPDIR setting.
        command.env("TMPDIR", tempfile::env::temp_dir());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: the bundled broker creates the pseudoconsole itself.
            command.creation_flags(0x0800_0000);
        }
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
        if transport != Transport::Pty {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let process = start(command, transport)?;
        Ok(Box::new(process))
    }

    fn start(mut command: Command, transport: Transport) -> io::Result<Supervisor> {
        if transport == Transport::Pty {
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
            return unix_pty(command);
            #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "android")))]
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Native PTY unavailable",
            ));
        }
        let child = command
            .stdin(if transport == Transport::BrokerPipes {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        Ok(Supervisor {
            child,
            pty_stdout: None,
            pty_stdin: None,
        })
    }

    struct Supervisor {
        child: std::process::Child,
        pty_stdout: Option<Output>,
        pty_stdin: Option<Input>,
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
    fn unix_pty(mut command: Command) -> io::Result<Supervisor> {
        use std::os::unix::process::CommandExt;
        let (master, slave) = pty_endpoints()?;
        let input = master.try_clone()?;
        command
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        Ok(Supervisor {
            child,
            pty_stdout: Some(Box::new(PtyReader(master))),
            pty_stdin: Some(Box::new(input)),
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
    fn pty_endpoints() -> io::Result<(std::fs::File, std::fs::File)> {
        use std::{
            fs::File,
            os::fd::{AsRawFd, FromRawFd},
        };
        const FLAGS: libc::c_int = libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOCTTY;
        let fd = unsafe { libc::posix_openpt(FLAGS) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { File::from_raw_fd(fd) };
        if unsafe { libc::grantpt(fd) } < 0 || unsafe { libc::unlockpt(fd) } < 0 {
            return Err(io::Error::last_os_error());
        }
        #[cfg(target_os = "linux")]
        let slave = unsafe { libc::ioctl(fd, libc::TIOCGPTPEER, FLAGS) };
        #[cfg(target_os = "android")]
        let slave = {
            let mut name = [0 as libc::c_char; 128];
            let error = unsafe { libc::ptsname_r(fd, name.as_mut_ptr(), name.len()) };
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
            unsafe { libc::open(name.as_ptr(), FLAGS) }
        };
        #[cfg(target_os = "macos")]
        let slave = {
            // Darwin sys/ttycom.h: _IOC(IOC_OUT, 't', 83, 128). This is ptsname
            // with caller-owned storage, avoiding the shared libc buffer.
            const TIOCPTYGNAME: libc::c_ulong = 0x4080_7453;
            let mut name = [0 as libc::c_char; 128];
            if unsafe { libc::ioctl(fd, TIOCPTYGNAME, name.as_mut_ptr()) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if !name.contains(&0) {
                return Err(io::Error::other("Unterminated PTY name"));
            }
            unsafe { libc::open(name.as_ptr(), FLAGS) }
        };
        if slave < 0 {
            return Err(io::Error::last_os_error());
        }
        let slave = unsafe { File::from_raw_fd(slave) };
        let window = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ as _, &window) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((master, slave))
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
    struct PtyReader(std::fs::File);

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
    impl io::Read for PtyReader {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            match self.0.read(bytes) {
                Err(error) if error.raw_os_error() == Some(libc::EIO) => Ok(0),
                result => result,
            }
        }
    }

    impl Process for Supervisor {
        fn poll(&mut self) -> io::Result<Option<Exit>> {
            self.child
                .try_wait()?
                .map(|s| {
                    if let Some(code) = s.code() {
                        return Ok(Exit::Code(code));
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::process::ExitStatusExt;
                        if let Some(signal) = s.signal() {
                            return Ok(Exit::Signal(signal));
                        }
                    }
                    Err(io::Error::other(
                        "Native supervisor did not report an exit code or signal",
                    ))
                })
                .transpose()
        }

        fn stop(&mut self) -> io::Result<()> {
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
            if unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) } == 0 {
                return Ok(());
            }
            self.child.kill()
        }

        fn take_stdout(&mut self) -> Option<Output> {
            self.pty_stdout
                .take()
                .or_else(|| self.child.stdout.take().map(|pipe| Box::new(pipe) as _))
        }

        fn take_stderr(&mut self) -> Option<Output> {
            self.child.stderr.take().map(|pipe| Box::new(pipe) as _)
        }

        fn take_stdin(&mut self) -> Option<Input> {
            self.pty_stdin
                .take()
                .or_else(|| self.child.stdin.take().map(|pipe| Box::new(pipe) as _))
        }
    }

    impl Drop for Supervisor {
        fn drop(&mut self) {
            // Reap independently of the caller only if an exit was not observed.
            if !matches!(self.child.try_wait(), Ok(Some(_))) {
                let _ = self.child.wait();
            }
        }
    }
}
