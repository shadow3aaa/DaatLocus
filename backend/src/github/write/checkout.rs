//! GitHub HTTPS checkout in a staged directory; no Git subprocesses.
use super::Completion;
#[cfg(not(target_family = "wasm"))]
use super::GithubWriteReceipt;
#[cfg(not(target_family = "wasm"))]
use anyhow::{Context, Result, ensure};
#[cfg(not(target_family = "wasm"))]
use git2::{
    AutotagOption, BranchType, ConfigLevel, ErrorCode, FetchOptions, Oid, RemoteCallbacks,
    RemoteUpdateFlags, Repository, RepositoryInitOptions, build::CheckoutBuilder,
};
use std::path::Path;
#[cfg(not(target_family = "wasm"))]
use std::{
    io,
    sync::OnceLock,
    time::{Duration, Instant},
};
#[cfg(not(target_family = "wasm"))]
use ureq::http::HeaderValue;

#[cfg(not(target_family = "wasm"))]
mod http;

#[cfg(not(target_family = "wasm"))]
const BRANCHES: &str = "+refs/heads/*:refs/remotes/origin/*";
#[cfg(not(target_family = "wasm"))]
const PICK: &str = "refs/dl/checkout";

pub(super) fn valid_destination(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    (1..=128).contains(&name.len())
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
}

#[cfg(not(target_family = "wasm"))]
fn isolated_repository(path: &Path) -> Result<Repository> {
    static INIT: OnceLock<Result<(), git2::Error>> = OnceLock::new();
    INIT.get_or_init(|| {
        // This is DL's only libgit2 entry point. All clone threads enter this
        // guard before touching libgit2; the process-local settings never change again.
        unsafe {
            for level in [ConfigLevel::System, ConfigLevel::Global, ConfigLevel::XDG] {
                git2::opts::set_search_path(level, "")?;
            }
            git2::transport::register("https", http::transport)?;
        }
        Ok(())
    })
    .as_ref()
    .map_err(|err| anyhow::anyhow!("GitHub clone initialization failed: {err}"))?;

    let repo = Repository::init_opts(
        path,
        RepositoryInitOptions::new()
            .external_template(false)
            .no_reinit(true)
            .initial_head("main")?,
    )?;
    let mut config = repo.config()?;
    config.set_bool("core.protectNTFS", true)?;
    config.set_bool("core.protectHFS", true)?;
    Ok(repo)
}

#[cfg(not(target_family = "wasm"))]
fn checkout(repo: &Repository, url: &str, git_ref: Option<&str>, pull: Option<u64>) -> Result<()> {
    let mut origin = repo.remote("origin", url)?;
    ensure!(origin.url()? == url, "Unexpected GitHub clone remote");
    let mut specs = vec![BRANCHES.to_owned()];
    if let Some(number) = pull {
        specs.push(format!("refs/pull/{number}/head:{PICK}"));
    }
    let now = Instant::now();
    let mut callbacks = RemoteCallbacks::new();
    callbacks.transfer_progress(move |_| now.elapsed() < Duration::from_secs(120));
    let mut opts = FetchOptions::new();
    opts.remote_callbacks(callbacks)
        .download_tags(AutotagOption::All);

    origin.download(&specs, Some(&mut opts))?;
    let default = match origin.default_branch() {
        Ok(name) => Some(
            name.as_str()
                .context("Invalid remote default branch")?
                .to_owned(),
        ),
        Err(err) if err.code() == ErrorCode::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if pull.is_none() && git_ref.is_none() && origin.list()?.is_empty() {
        return Ok(());
    }
    origin.disconnect()?;
    origin.update_tips(None, RemoteUpdateFlags::empty(), AutotagOption::All, None)?;

    let mut temporary_ref = pull.is_some();
    let name = git_ref.or_else(|| {
        default
            .as_deref()
            .and_then(|s| s.strip_prefix("refs/heads/"))
    });
    let detached = if pull.is_some() {
        Some(repo.find_reference(PICK)?.peel_to_commit()?)
    } else if let Some(sha) = git_ref.filter(|s| super::sha(s)) {
        let id = Oid::from_str(sha)?;
        if !repo.odb()?.exists(id) {
            origin.fetch(
                &[format!("{id}:{PICK}")],
                Some(opts.download_tags(AutotagOption::None)),
                None,
            )?;
            temporary_ref = true;
        }
        Some(repo.find_commit(id)?)
    } else {
        let name = name.context("GitHub did not advertise a default branch")?;
        match repo.find_branch(&format!("origin/{name}"), BranchType::Remote) {
            Ok(remote) => {
                let mut branch = repo.branch(name, &remote.get().peel_to_commit()?, false)?;
                branch.set_upstream(Some(&format!("origin/{name}")))?;
                repo.set_head(branch.get().name().context("Invalid local branch name")?)?;
                None
            }
            Err(err) if err.code() == ErrorCode::NotFound && git_ref.is_some() => Some(
                repo.find_reference(&format!("refs/tags/{name}"))?
                    .peel_to_commit()?,
            ),
            Err(err) => return Err(err.into()),
        }
    };
    if let Some(commit) = detached {
        repo.set_head_detached(commit.id())?;
    }
    if temporary_ref {
        repo.find_reference(PICK)?.delete()?;
    }
    repo.checkout_head(Some(CheckoutBuilder::new().disable_filters(true)))?;
    Ok(())
}

/// Publish without replacing even an empty directory created by another task.
#[cfg(not(target_family = "wasm"))]
fn publish(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileW(existing: *const u16, new: *const u16) -> i32;
        }
        let wide = |path: &Path| {
            path.as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let (from, to) = (wide(from), wide(to));
        // Both absolute paths are NUL-terminated and live through the call.
        if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::{
            ffi::{CString, c_char, c_int, c_uint},
            os::unix::ffi::OsStrExt,
        };
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // Both absolute paths are NUL-terminated and live through the call.
        #[cfg(target_os = "linux")]
        let status = unsafe {
            unsafe extern "C" {
                fn renameat2(
                    oldfd: c_int,
                    old: *const c_char,
                    newfd: c_int,
                    new: *const c_char,
                    flags: c_uint,
                ) -> c_int;
            }
            const AT_FDCWD: c_int = -100;
            const RENAME_NOREPLACE: c_uint = 1;
            renameat2(
                AT_FDCWD,
                from.as_ptr(),
                AT_FDCWD,
                to.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let status = unsafe {
            unsafe extern "C" {
                fn renamex_np(old: *const c_char, new: *const c_char, flags: c_uint) -> c_int;
            }
            const RENAME_EXCL: c_uint = 4;
            renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL)
        };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (from, to);
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn execute(
    auth: &str,
    slug: &str,
    workspace: &Path,
    destination: &str,
    git_ref: Option<&str>,
    pull: Option<u64>,
) -> Completion {
    let checked = (|| -> Result<_> {
        let auth = HeaderValue::from_str(auth)?;
        ensure!(
            super::super::valid_slug(slug)
                && valid_destination(destination)
                && workspace.canonicalize()? == workspace,
            "Invalid GitHub checkout target"
        );
        let url = format!("https://github.com/{slug}.git");
        let target = workspace.join(destination);
        ensure!(
            std::fs::symlink_metadata(&target).is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
            "The checkout destination already exists"
        );
        let staging = tempfile::Builder::new()
            .prefix(".dl-github-")
            .tempdir_in(workspace)?;
        http::with_remote(&url, &auth, || {
            checkout(&isolated_repository(staging.path())?, &url, git_ref, pull)
        })?;
        ensure!(
            staging.path().canonicalize()? == staging.path(),
            "The checkout workspace changed"
        );
        publish(staging.path(), &target)?;
        let _ = staging.keep();
        Ok(target)
    })();
    let target = match checked {
        Ok(target) => target,
        Err(error) => return Completion::NotSent(error.to_string()),
    };
    Completion::Confirmed(GithubWriteReceipt {
        number: pull,
        comment_id: None,
        merge_sha: None,
        api_result: None,
        checkout: Some(target.to_string_lossy().into_owned()),
    })
}

#[cfg(target_family = "wasm")]
pub(super) fn execute(
    _auth: &str,
    _slug: &str,
    _workspace: &Path,
    _destination: &str,
    _git_ref: Option<&str>,
    _pull: Option<u64>,
) -> Completion {
    Completion::NotSent("Host filesystem git clone is unavailable in the browser".into())
}
