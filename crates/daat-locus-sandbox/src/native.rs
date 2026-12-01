use crate::{Plan, Process};
use std::{io, path::PathBuf};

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

pub(crate) fn launch(plan: &Plan) -> io::Result<Box<dyn Process>> {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    return platform::launch(plan);
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = plan;
        Err(crate::unsupported())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn supervised(mut helper: std::process::Command) -> io::Result<Box<dyn Process>> {
    use std::process::Stdio;
    let child = helper
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok(Box::new(UnixSupervisor(child)))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct UnixSupervisor(std::process::Child);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Process for UnixSupervisor {
    fn poll(&mut self) -> io::Result<Option<crate::Exit>> {
        use std::os::unix::process::ExitStatusExt;
        self.0
            .try_wait()?
            .map(|s| {
                if let Some(code) = s.code() {
                    return Ok(crate::Exit::Code(code));
                }
                s.signal().map(crate::Exit::Signal).ok_or_else(|| {
                    io::Error::other("Native supervisor did not report an exit code or signal")
                })
            })
            .transpose()
    }

    fn stop(&mut self) -> io::Result<()> {
        self.0.kill()
    }

    fn take_stdout(&mut self) -> Option<crate::Output> {
        self.0.stdout.take().map(|pipe| Box::new(pipe) as _)
    }

    fn take_stderr(&mut self) -> Option<crate::Output> {
        self.0.stderr.take().map(|pipe| Box::new(pipe) as _)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for UnixSupervisor {
    fn drop(&mut self) {
        // Reap independently of the caller only if an exit was not observed.
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.wait();
        }
    }
}
