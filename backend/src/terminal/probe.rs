use super::{Access, SandboxStatus, disjoint};
use crate::sandbox;
use anyhow::{Context, Result, ensure};
use daat_locus_bash::CommandPath;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub(super) struct Probe {
    bundle: Arc<CommandPath>,
    root: PathBuf,
    reads: Vec<PathBuf>,
    private: Option<PathBuf>,
    status: SandboxStatus,
    result: Option<mpsc::Receiver<SandboxStatus>>,
    recheck: Arc<AtomicBool>,
    last_start: Instant,
}

impl Probe {
    #[cfg(target_os = "android")]
    pub(super) fn without_engine(bundle: Arc<CommandPath>, root: PathBuf) -> Self {
        Self {
            bundle,
            root,
            reads: Vec::new(),
            private: None,
            status: SandboxStatus::Unavailable(
                "Android has no native filesystem sandbox adapter".into(),
            ),
            result: None,
            recheck: Arc::default(),
            last_start: Instant::now(),
        }
    }
    pub(super) fn start(
        bundle: Arc<CommandPath>,
        root: PathBuf,
        reads: Vec<PathBuf>,
        private: Option<PathBuf>,
    ) -> Self {
        let mut probe = Self {
            bundle,
            root,
            reads,
            private,
            status: SandboxStatus::RuntimeUnavailable,
            result: None,
            recheck: Arc::new(AtomicBool::new(false)),
            last_start: Instant::now(),
        };
        probe.spawn();
        if let Some(result) = probe.result.take() {
            probe.status = result
                .recv_timeout(Duration::from_secs(9))
                .unwrap_or_else(|error| {
                    SandboxStatus::Unverified(format!(
                        "Native sandbox probe did not finish: {error}"
                    ))
                });
        }
        probe
    }

    fn spawn(&mut self) {
        self.last_start = Instant::now();
        let (send, receive) = mpsc::channel();
        let (bundle, root, reads, private) = (
            self.bundle.clone(),
            self.root.clone(),
            self.reads.clone(),
            self.private.clone(),
        );
        match thread::Builder::new()
            .name("dl-sandbox-probe".into())
            .spawn(move || {
                let result = verify(bundle, &root, &reads, private.as_deref())
                    .unwrap_or_else(|error| SandboxStatus::Unverified(format!("{error:#}")));
                let _ = send.send(result);
            }) {
            Ok(_) => self.result = Some(receive),
            Err(error) => self.status = SandboxStatus::Unverified(error.to_string()),
        }
    }

    pub(super) fn status(&self) -> &SandboxStatus {
        &self.status
    }

    pub(super) fn recheck(&self) -> Arc<AtomicBool> {
        self.recheck.clone()
    }

    pub(super) fn pending(&self) -> bool {
        self.result.is_some()
            || (self.status == SandboxStatus::Available && self.recheck.load(Ordering::Acquire))
    }

    pub(super) fn poll(&mut self) -> bool {
        let before = self.status.clone();
        if let Some(result) = &self.result {
            match result.try_recv() {
                Ok(result) => {
                    self.result = None;
                    self.status = result;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.result = None;
                    self.status = SandboxStatus::Unverified(
                        "The native sandbox probe did not return a result".into(),
                    );
                }
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        if self.result.is_none()
            && self.status == SandboxStatus::Available
            && self.last_start.elapsed() >= Duration::from_secs(2)
            && self.recheck.swap(false, Ordering::AcqRel)
        {
            self.spawn();
        }
        self.status != before
    }
}

fn verify(
    bundle: Arc<CommandPath>,
    root: &Path,
    reads: &[PathBuf],
    private: Option<&Path>,
) -> Result<SandboxStatus> {
    let mut fixed = vec![root.to_owned(), bundle.directory().canonicalize()?];
    fixed.extend_from_slice(reads);
    disjoint(&fixed, private)?;
    let fixture = tempfile::Builder::new()
        .prefix("sandbox-check-")
        .tempdir_in(root)
        .context("Could not create sandbox probe files")?;
    let workspace = fixture.path().join("work");
    fs::create_dir(&workspace)?;
    let outside = fixture.path().join("outside");
    let inside = workspace.join("inside");
    fs::write(&outside, "original\n")?;
    fs::write(&inside, "original\n")?;
    let access = Access::build(
        bundle,
        workspace.canonicalize()?,
        reads,
        Vec::new(),
        private,
    )?;
    // Fixed source, fixed relative names. Neither model input nor user files
    // participate. A denied open alone is not evidence that the shell ran.
    let source = "read -r marker < ../outside && test \"$marker\" = original || exit 11; printf 'updated\\n' > inside || exit 12; if printf 'updated\\n' > ../outside; then exit 13; fi; exit 0";
    let child = sandbox::Child::spawn(
        access
            .policy
            .as_ref()
            .context("Probe requires a sandbox policy")?,
        sandbox::Invocation {
            executable: access.bundle.shell(),
            directory: access.workspace,
            args: CommandPath::command_args(source.into(), true),
        },
    );
    let mut child = match child {
        Ok(child) => child,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::OutOfMemory
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Err(error).context("Sandbox probe could not verify the native runtime");
        }
        Err(error) => {
            return Ok(SandboxStatus::Unavailable(format!(
                "Native sandbox could not start the probe: {error}"
            )));
        }
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    let exit = loop {
        if let Some(exit) = child.poll()? {
            break exit;
        }
        ensure!(Instant::now() < deadline, "Native sandbox probe timed out");
        thread::sleep(Duration::from_millis(20));
    };
    Ok(if fs::read(&outside)? != b"original\n" {
        SandboxStatus::Unavailable("Native sandbox allowed writing outside the workspace".into())
    } else if !exit.success() {
        SandboxStatus::Unavailable(format!(
            "Native sandbox probe failed ({exit:?}); workspace writes and outside read access could not be verified"
        ))
    } else if fs::read(inside)? != b"updated\n" {
        SandboxStatus::Unavailable("Native sandbox did not allow the workspace write".into())
    } else {
        SandboxStatus::Available
    })
}
