use crate::{Access, Plan, Process, invalid, native::supervised, unsupported};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn local_path(path: PathBuf) -> io::Result<PathBuf> {
    if ["/dev", "/proc", "/sys"]
        .iter()
        .any(|reserved| path.starts_with(reserved))
    {
        return Err(invalid("Kernel and device paths cannot be sandbox grants"));
    }
    Ok(path)
}

fn helper() -> io::Result<PathBuf> {
    let path = fs::canonicalize("/usr/bin/bwrap").map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            unsupported()
        } else {
            e
        }
    })?;
    let meta = fs::metadata(&path)?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 || meta.mode() & 0o111 == 0 {
        return Err(invalid(
            "The Bubblewrap executable is not a trusted system file",
        ));
    }
    for parent in path.ancestors().skip(1) {
        let meta = fs::metadata(parent)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(invalid("The Bubblewrap installation is not trusted"));
        }
    }
    Ok(path)
}

pub(super) fn launch(plan: &Plan, transport: crate::Transport) -> io::Result<Box<dyn Process>> {
    let mut command = Command::new(helper()?);
    // The new PID namespace has a reaper, with no authority to create nested
    // user namespaces. Do not expose host kernel or device filesystems.
    // Keep the host network namespace: the sandbox restricts writes only.
    command.env_clear().args([
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--disable-userns",
        "--cap-drop",
        "ALL",
        "--die-with-parent",
        "--clearenv",
    ]);
    for (name, value) in plan.command_env() {
        command.arg("--setenv").arg(name).arg(value);
    }
    if transport != crate::Transport::Pty {
        command.arg("--new-session");
    }
    if plan.host_reads {
        // Bubblewrap marks the host tree and its submounts read-only. Only
        // the approved writable subtrees are subsequently rebound writable.
        command.args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--tmpfs",
            "/proc",
            "--tmpfs",
            "/sys",
        ]);
    }
    for scope in &plan.grants {
        if plan.host_reads && scope.mode == Access::Read {
            continue;
        }
        let path: &Path = &scope.object.path;
        command
            .arg(if scope.mode == Access::Write {
                "--bind"
            } else {
                "--ro-bind"
            })
            .arg(path)
            .arg(path);
    }
    // A dynamic ELF image can name /lib64 even when the host stores that
    // directory under /usr. Recreate only aliases to already mounted reads.
    for alias in ["/lib", "/lib32", "/lib64", "/libx32"]
        .map(Path::new)
        .into_iter()
        .filter(|_| !plan.host_reads)
    {
        if !fs::symlink_metadata(alias).is_ok_and(|meta| meta.is_symlink())
            || plan
                .grants
                .iter()
                .any(|g| g.object.path.starts_with(alias) || alias.starts_with(&g.object.path))
        {
            continue;
        }
        if let Ok(target) = fs::canonicalize(alias)
            && plan.grants.iter().any(|g| {
                g.mode == Access::Read
                    && g.object.path.is_dir()
                    && target.starts_with(&g.object.path)
            })
        {
            command.arg("--symlink").arg(target).arg(alias);
        }
    }
    command
        .arg("--chdir")
        .arg(&plan.cwd.path)
        .arg("--")
        .arg(&plan.image.path)
        .args(&plan.args);
    supervised(command, transport)
}
