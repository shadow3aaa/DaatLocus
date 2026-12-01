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

pub(super) fn launch(plan: &Plan) -> io::Result<Box<dyn Process>> {
    let mut command = Command::new(helper()?);
    // No host /, home, temp, procfs or device mounts. The new PID namespace
    // has a reaper, with no authority to create nested user namespaces.
    command.args([
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-net",
        "--unshare-uts",
        "--disable-userns",
        "--cap-drop",
        "ALL",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
    ]);
    for scope in &plan.grants {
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
    command
        .arg("--chdir")
        .arg(&plan.cwd.path)
        .arg("--")
        .arg(&plan.image.path)
        .args(&plan.args);
    supervised(command)
}
