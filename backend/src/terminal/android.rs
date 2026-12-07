//! uProot supplies the guest userspace, not a sandbox policy.
use super::{CommandPath, sandbox};
use anyhow::{Context, Result, ensure};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const WORKSPACE: &str = "/workspace";
const HOME: &str = "/root";

#[derive(Clone)]
pub(super) struct Guest {
    launcher: PathBuf,
    rootfs: PathBuf,
    home: PathBuf,
}

impl Guest {
    pub(super) fn new(launcher: PathBuf, rootfs: PathBuf, home: PathBuf) -> Result<Self> {
        ensure!(
            launcher.is_file() && rootfs.is_dir() && home.is_dir(),
            "Android terminal files are missing"
        );
        Ok(Self {
            launcher: launcher.canonicalize()?,
            rootfs: rootfs.canonicalize()?,
            home: home.canonicalize()?,
        })
    }

    pub(super) fn invocation(
        &self,
        workspace: &Path,
        directory: &Path,
        bundle: &CommandPath,
        port: Option<&Path>,
        shell_args: Vec<String>,
    ) -> Result<sandbox::Invocation> {
        let relative = directory
            .strip_prefix(workspace)
            .context("Use a working directory inside /workspace")?;
        let cwd = Path::new(WORKSPACE).join(relative);
        let text = |p: &Path| {
            p.to_str()
                .context("Android terminal paths must be UTF-8")
                .map(str::to_owned)
        };
        let bind = |host: &Path, dest: &str| -> Result<String> {
            let host = text(host)?;
            ensure!(
                !host.contains(':'),
                "Android terminal bind path contains a colon"
            );
            Ok(format!("{host}:{dest}"))
        };
        let mut args = vec![
            "-r".into(),
            text(&self.rootfs)?,
            // uProot virtualizes the guest identity; Android still runs as the app UID.
            "--root-id".into(),
            "--kill-on-exit".into(),
            "-w".into(),
            text(&cwd)?,
            "-b".into(),
            bind(&self.home, HOME)?,
            "-b".into(),
            bind(workspace, WORKSPACE)?,
            "-b".into(),
            bind(bundle.directory(), "/dl-bin:ro")?,
            "-e".into(),
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
            "-e".into(),
            format!("HOME={HOME}"),
            "-e".into(),
            "TMPDIR=/tmp".into(),
            "-e".into(),
            "TERM=xterm-256color".into(),
        ];
        if let Some(port) = port {
            args.extend(["-b".into(), bind(port, "/dl-port")?]);
        }
        args.extend(["--".into(), "/dl-bin/bash".into()]);
        args.extend(shell_args);
        if port.is_some() {
            args.extend(["--dl-tool-port".into(), "/dl-port".into()]);
        }
        Ok(sandbox::Invocation {
            executable: self.launcher.clone(),
            directory: directory.to_owned(),
            args,
        })
    }

    pub(super) fn verify(&self, bundle: &CommandPath) -> Result<()> {
        // GuestAssumptions.probeWitness: verify identity, executable lookup and both binds.
        let fixture = tempfile::tempdir_in(&self.home)?;
        let name = fixture
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.'))
            .context("Invalid uProot probe directory name")?;
        let command = format!(
            "test \"$(/bin/busybox id -u)\" = 0 && test \"$(/bin/busybox id -g)\" = 0 && \
             apk --version >/dev/null && \
             printf '%s\\n' dl-android | /bin/busybox grep -q '^dl-android$' && \
             git --version >/dev/null && printf ready > marker && /bin/busybox grep -qx ready '{HOME}/{name}/marker'"
        );
        let invocation = self.invocation(
            fixture.path(),
            fixture.path(),
            bundle,
            None,
            CommandPath::command_args(command, true),
        )?;
        let mut child = sandbox::Child::spawn_direct(invocation, sandbox::Transport::Pipes)
            .context("Could not launch the uProot Android probe")?;
        let stderr = child.take_stderr().map(|mut stderr| {
            std::thread::spawn(move || {
                use std::io::Read;
                let mut out = Vec::new();
                let _ = stderr.by_ref().take(4096).read_to_end(&mut out);
                String::from_utf8_lossy(&out).trim().to_owned()
            })
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        let exit = loop {
            match child.poll() {
                Ok(Some(exit)) => break exit,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                result => {
                    let _ = child.cancel();
                    result.context("Could not poll the uProot Android probe")?;
                    anyhow::bail!("uProot Android probe timed out");
                }
            }
        };
        if !exit.success() {
            let detail = stderr
                .filter(|thread| thread.is_finished())
                .and_then(|thread| thread.join().ok())
                .unwrap_or_default();
            anyhow::bail!("uProot Android probe failed ({exit:?}) {detail}");
        }
        ensure!(
            std::fs::read(fixture.path().join("marker"))? == b"ready",
            "uProot workspace probe did not publish its marker"
        );
        Ok(())
    }
}
