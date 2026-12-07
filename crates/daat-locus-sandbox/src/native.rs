use crate::{Invocation, Plan, Process, Transport};
use std::{io, path::PathBuf, process::Command};

#[cfg(target_os = "linux")]
#[path = "namespace.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "seatbelt.rs"]
mod platform;
#[cfg(windows)]
#[path = "psec.rs"]
mod platform;

#[cfg(windows)]
pub(crate) use platform::same_component;
#[cfg(all(test, windows))]
pub(crate) use platform::windows_directory;

pub(crate) fn local_path(path: PathBuf) -> io::Result<PathBuf> {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    return platform::local_path(path);
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = path;
        Err(crate::unsupported())
    }
}

pub(crate) fn launch(plan: &Plan, transport: Transport) -> io::Result<Box<dyn Process>> {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    return platform::launch(plan, transport);
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = (plan, transport);
        Err(crate::unsupported())
    }
}

pub(crate) fn direct(invocation: Invocation, transport: Transport) -> io::Result<Box<dyn Process>> {
    if !invocation.executable.is_absolute() || !invocation.directory.is_absolute() {
        return Err(crate::invalid(
            "Direct terminal requires absolute launch paths",
        ));
    }
    let mut command = Command::new(invocation.executable);
    command
        .current_dir(invocation.directory)
        .args(invocation.args)
        .env_clear()
        .envs(crate::command_env());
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
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
    let process = {
        let mut process = process;
        process.3 = true;
        process
    };
    Ok(Box::new(process))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn supervised(helper: Command, transport: Transport) -> io::Result<Box<dyn Process>> {
    Ok(Box::new(start(helper, transport)?))
}

fn start(mut helper: std::process::Command, transport: Transport) -> io::Result<Supervisor> {
    use std::process::Stdio;
    if transport == Transport::Pty {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
        return unix_pty(helper);
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "android")))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Native PTY unavailable",
        ));
    }
    let child = helper
        .stdin(if transport == Transport::BrokerPipes {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok(Supervisor(
        child,
        None,
        None,
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
        false,
    ))
}

struct Supervisor(
    std::process::Child,
    Option<crate::Output>,
    Option<crate::Input>,
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))] bool,
);

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
fn unix_pty(mut command: std::process::Command) -> io::Result<Supervisor> {
    use std::{os::unix::process::CommandExt, process::Stdio};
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
    Ok(Supervisor(
        child,
        Some(Box::new(PtyReader(master))),
        Some(Box::new(input)),
        false,
    ))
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
    fn poll(&mut self) -> io::Result<Option<crate::Exit>> {
        self.0
            .try_wait()?
            .map(|s| {
                if let Some(code) = s.code() {
                    return Ok(crate::Exit::Code(code));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(signal) = s.signal() {
                        return Ok(crate::Exit::Signal(signal));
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
        if self.3 && unsafe { libc::kill(-(self.0.id() as libc::pid_t), libc::SIGKILL) } == 0 {
            return Ok(());
        }
        self.0.kill()
    }

    fn take_stdout(&mut self) -> Option<crate::Output> {
        self.1
            .take()
            .or_else(|| self.0.stdout.take().map(|pipe| Box::new(pipe) as _))
    }

    fn take_stderr(&mut self) -> Option<crate::Output> {
        self.0.stderr.take().map(|pipe| Box::new(pipe) as _)
    }

    fn take_stdin(&mut self) -> Option<crate::Input> {
        self.2
            .take()
            .or_else(|| self.0.stdin.take().map(|pipe| Box::new(pipe) as _))
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Reap independently of the caller only if an exit was not observed.
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.wait();
        }
    }
}
