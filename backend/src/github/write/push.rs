//! DL.AgentGithubWrite.GitPlatform: local Git prepares objects; it never gets OAuth credentials.
use super::{Client, Completion, GithubWriteReceipt, repo_anchor, sha};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    env,
    fs::File,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use ureq::http::HeaderValue;
use url::Url;

const MAX_PACK: usize = 64 * 1024 * 1024;
const ZERO: &str = "0000000000000000000000000000000000000000";
const ADVERT: &str = "application/x-git-receive-pack-advertisement";
const REQUEST: &str = "application/x-git-receive-pack-request";
const REPLY: &str = "application/x-git-receive-pack-result";

// Only packet lines and flush are needed for v0 report-status. The pack is
// appended raw after the single update and flush. No side-band is negotiated.
enum Packet<'a> {
    Flush,
    Data(&'a [u8]),
}

fn packet<'a>(input: &mut &'a [u8]) -> Result<Packet<'a>> {
    let length = input.get(..4).context("Missing Git packet header")?;
    ensure!(
        length.iter().all(u8::is_ascii_hexdigit),
        "Invalid Git packet header"
    );
    let n = usize::from_str_radix(std::str::from_utf8(length)?, 16)?;
    if n == 0 {
        *input = &input[4..];
        return Ok(Packet::Flush);
    }
    ensure!((4..=65520).contains(&n), "Invalid Git packet length");
    let (record, rest) = input.split_at_checked(n).context("Truncated Git packet")?;
    *input = rest;
    Ok(Packet::Data(&record[4..]))
}

fn line<'a>(record: Packet<'a>) -> Result<&'a str> {
    let Packet::Data(bytes) = record else {
        anyhow::bail!("Missing Git packet line")
    };
    let text = std::str::from_utf8(bytes)?;
    Ok(text.strip_suffix('\n').unwrap_or(text))
}

fn advertised_ref(mut input: &[u8], target: &str) -> Result<Option<String>> {
    ensure!(
        line(packet(&mut input)?)? == "# service=git-receive-pack"
            && matches!(packet(&mut input)?, Packet::Flush),
        "Invalid receive-pack advertisement"
    );
    let first = line(packet(&mut input)?)?;
    let (first_ref, caps) = first
        .split_once('\0')
        .context("Missing receive-pack capabilities")?;
    ensure!(
        caps.split_ascii_whitespace()
            .any(|cap| cap == "report-status"),
        "GitHub did not offer receive-pack report-status"
    );
    let mut old = None;
    let mut inspect = |line: &str| -> Result<()> {
        let (oid, name) = line.split_once(' ').context("Missing advertised ref")?;
        ensure!(sha(oid), "Invalid advertised Git object");
        if name == target {
            ensure!(old.is_none() && oid != ZERO, "Invalid advertised branch");
            old = Some(oid.to_ascii_lowercase());
        }
        Ok(())
    };
    inspect(first_ref)?;
    while let Packet::Data(data) = packet(&mut input)? {
        inspect(line(Packet::Data(data))?)?;
    }
    ensure!(
        input.is_empty(),
        "Unexpected receive-pack advertisement data"
    );
    Ok(old)
}

fn accepted(mut input: &[u8], target: &str) -> Result<()> {
    ensure!(
        line(packet(&mut input)?)? == "unpack ok"
            && line(packet(&mut input)?)? == format!("ok {target}")
            && matches!(packet(&mut input)?, Packet::Flush)
            && input.is_empty(),
        "GitHub did not confirm the approved ref update"
    );
    Ok(())
}

fn receive_request(old: Option<&str>, commit: &str, target: &str, pack: &[u8]) -> Vec<u8> {
    let command = format!("{} {commit} {target}\0report-status", old.unwrap_or(ZERO));
    let mut bytes = format!("{:04x}{command}0000", 4 + command.len()).into_bytes();
    bytes.extend_from_slice(pack);
    bytes
}

fn bounded_body(mut r: ureq::http::Response<ureq::Body>, media: &str) -> Result<Vec<u8>> {
    ensure!(
        r.status() == 200 && r.headers().get("content-type").is_some_and(|h| h == media),
        "Unexpected GitHub Git response"
    );
    let mut bytes = Vec::new();
    r.body_mut()
        .with_config()
        .limit(super::super::MAX_PAYLOAD as u64)
        .reader()
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn git_program(workspace: &Path) -> Result<PathBuf> {
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    let paths = env::var_os("PATH").context("Git was not found on the host")?;
    env::split_paths(&paths)
        .filter(|path| path.is_absolute())
        .filter_map(|path| {
            let program = path.join(name);
            let full = program.canonicalize().ok()?;
            // Use the installed Git, never a program from the agent's workspace.
            (full.is_file() && !full.starts_with(workspace)).then_some(program)
        })
        .next()
        .context("Git was not found on the host")
}

fn run_git<I, A>(git: &Path, bare: &Path, args: I, input: &[u8], limit: usize) -> Result<Vec<u8>>
where
    I: IntoIterator<Item = A>,
    A: AsRef<std::ffi::OsStr>,
{
    let storage = bare.parent().context("Missing Git scratch directory")?;
    let mut out = tempfile::tempfile_in(storage)?;
    let mut stdin = tempfile::tempfile_in(storage)?;
    stdin.write_all(input)?;
    stdin.rewind()?;
    let mut cmd = Command::new(git);
    cmd.args(args)
        .current_dir(bare)
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", storage.join("no-config"))
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "PATH",
            git.parent().context("Missing Git install directory")?,
        )
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(out.try_clone()?))
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        if let Some(root) = env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
        cmd.env("TEMP", storage).env("TMP", storage);
    }
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let result = loop {
        if let Some(status) = child.try_wait()? {
            break status.success();
        }
        if Instant::now() >= deadline || out.metadata()?.len() > limit as u64 {
            let _ = child.kill();
            let _ = child.wait();
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    ensure!(result, "Local Git could not prepare the approved commit");
    out.rewind()?;
    let mut bytes = Vec::new();
    File::take(out, limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "Local Git output is too large");
    Ok(bytes)
}

fn pack(workspace: &Path, scratch: &Path, commit: &str, old: Option<&str>) -> Result<Vec<u8>> {
    ensure!(
        workspace.is_absolute() && workspace.join(".git").exists(),
        "The session workspace is not a Git checkout"
    );
    let git = git_program(workspace)?;
    let work = tempfile::tempdir_in(scratch)?;
    let bare = work.path().join("objects.git");
    std::fs::create_dir(&bare)?;
    run_git(
        &git,
        &bare,
        ["init", "--bare", "--template=", "--object-format=sha1"],
        b"",
        8192,
    )?;
    // Import exactly this object from the checkout with no network, config
    // copied, credentials or model-controlled command. Verify ancestry in the
    // fresh object database, not with source grafts or replace refs.
    let args = [
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--",
    ];
    let mut fetch: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
    let source = Url::from_directory_path(workspace)
        .map_err(|_| anyhow::anyhow!("Invalid local Git checkout path"))?;
    fetch.extend([
        std::ffi::OsStr::new(source.as_str()),
        std::ffi::OsStr::new(commit),
    ]);
    run_git(&git, &bare, fetch, b"", 8192)?;
    let typ = run_git(&git, &bare, ["cat-file", "-t", commit], b"", 256)?;
    ensure!(
        std::str::from_utf8(&typ)?.trim_ascii() == "commit",
        "The approved Git object must be a commit"
    );
    if let Some(old) = old {
        run_git(
            &git,
            &bare,
            ["merge-base", "--is-ancestor", old, commit],
            b"",
            256,
        )?;
    }
    let revisions = old.map_or_else(
        || format!("{commit}\n"),
        |old| format!("{commit}\n^{old}\n"),
    );
    let bytes = run_git(
        &git,
        &bare,
        ["pack-objects", "--stdout", "--revs"],
        revisions.as_bytes(),
        MAX_PACK,
    )?;
    ensure!(
        bytes.starts_with(b"PACK"),
        "Git did not return an object pack"
    );
    Ok(bytes)
}

struct Prepared {
    url: Url,
    auth: HeaderValue,
    bytes: Vec<u8>,
}

fn prepare(
    client: &Client,
    repository: u64,
    workspace: &Path,
    scratch: &Path,
    target: &str,
    commit: &str,
) -> Result<Option<Prepared>> {
    ensure!(
        client.api.as_str() == "https://api.github.com/",
        "Push uses GitHub.com only"
    );
    let anchor = repo_anchor(client, repository, &format!("repositories/{repository}"))?;
    let slug = anchor
        .path()
        .strip_prefix("/repos/")
        .context("Invalid repository slug")?;
    let root = Url::parse(&format!("https://github.com/{slug}.git/"))?;
    let token = client
        .auth
        .to_str()?
        .strip_prefix("Bearer ")
        .context("Missing GitHub token")?;
    let mut auth = HeaderValue::from_str(&format!(
        "Basic {}",
        STANDARD.encode(format!("{token}:x-oauth-basic"))
    ))?;
    auth.set_sensitive(true);
    let mut info = root.join("info/refs")?;
    info.query_pairs_mut()
        .append_pair("service", "git-receive-pack");
    let response = client
        .agent
        .get(info.as_str())
        .header("accept", ADVERT)
        .header("user-agent", "Daat-Locus-GitHub-Push")
        .header("authorization", &auth)
        .call()?;
    let old = advertised_ref(&bounded_body(response, ADVERT)?, target)?;
    if old.as_deref() == Some(commit) {
        return Ok(None);
    }

    let pack = pack(workspace, scratch, commit, old.as_deref())?;
    let bytes = receive_request(old.as_deref(), commit, target, &pack);
    Ok(Some(Prepared {
        url: root.join("git-receive-pack")?,
        auth,
        bytes,
    }))
}

#[cfg(test)]
mod platform_probe {
    use super::*;

    // DL.AgentGithubWrite.LocalGitPlatform. Exercise the installed Git rather
    // than a synthetic server. Missing positive status, a wrongly updated ref,
    // or acceptance of a stale old OID falsifies the corresponding premise.
    #[test]
    #[ignore = "requires the installed Git CLI and git http-backend"]
    fn canonical_checkout_and_stateless_receive_pack() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let checkout = scratch.path().join("checkout");
        let server = scratch.path().join("server.git");
        std::fs::create_dir(&checkout)?;
        std::fs::create_dir(&server)?;
        let git = git_program(&checkout)?;
        let local = |args: &[&str]| run_git(&git, &checkout, args, b"", 8192);
        local(&["init", "--template=", "--object-format=sha1"])?;
        let commit = |msg| -> Result<String> {
            local(&[
                "-c",
                "user.name=DL Probe",
                "-c",
                "user.email=dl@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                msg,
            ])?;
            Ok(std::str::from_utf8(&local(&["rev-parse", "HEAD"])?)?
                .trim_ascii()
                .to_owned())
        };
        let first = commit("first")?;
        let second = commit("second")?;
        let third = commit("third")?;
        let checkout = checkout.canonicalize()?;
        run_git(
            &git,
            &server,
            ["init", "--bare", "--template=", "--object-format=sha1"],
            b"",
            8192,
        )?;
        let cgi = |method: &str, path: &str, query: &str, body: &[u8]| -> Result<Vec<u8>> {
            let mut input = tempfile::tempfile_in(scratch.path())?;
            input.write_all(body)?;
            input.rewind()?;
            let output = Command::new(&git)
                .arg("http-backend")
                .current_dir(scratch.path())
                .env("GIT_PROJECT_ROOT", scratch.path())
                .env("GIT_HTTP_EXPORT_ALL", "1")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", scratch.path().join("no-config"))
                .env("REQUEST_METHOD", method)
                .env("PATH_INFO", path)
                .env("QUERY_STRING", query)
                .env("CONTENT_TYPE", REQUEST)
                .env("CONTENT_LENGTH", body.len().to_string())
                .env("REMOTE_USER", "local-probe")
                .env("REMOTE_ADDR", "127.0.0.1")
                .env("SERVER_PROTOCOL", "HTTP/1.1")
                .stdin(Stdio::from(input))
                .output()?;
            ensure!(
                output.status.success(),
                "Git CGI failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let split = output
                .stdout
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .context("Invalid Git CGI output")?;
            let headers = std::str::from_utf8(&output.stdout[..split])?;
            ensure!(
                !headers.contains("Status:"),
                "Git CGI rejected probe: {headers}"
            );
            Ok(output.stdout[split + 4..].to_vec())
        };
        let advertise = || {
            cgi(
                "GET",
                "/server.git/info/refs",
                "service=git-receive-pack",
                b"",
            )
        };
        let receive = |body: &[u8]| cgi("POST", "/server.git/git-receive-pack", "", body);
        let target = "refs/heads/probe/topic";
        ensure!(advertised_ref(&advertise()?, target)?.is_none());
        let bytes = pack(&checkout, scratch.path(), &first, None)?;
        accepted(
            &receive(&receive_request(None, &first, target, &bytes))?,
            target,
        )?;
        ensure!(advertised_ref(&advertise()?, target)? == Some(first.clone()));
        let bytes = pack(&checkout, scratch.path(), &second, Some(&first))?;
        accepted(
            &receive(&receive_request(Some(&first), &second, target, &bytes))?,
            target,
        )?;
        let bytes = pack(&checkout, scratch.path(), &third, Some(&first))?;
        ensure!(
            accepted(
                &receive(&receive_request(Some(&first), &third, target, &bytes))?,
                target
            )
            .is_err()
        );
        ensure!(advertised_ref(&advertise()?, target)? == Some(second));
        Ok(())
    }
}

pub(super) fn execute(
    client: &Client,
    repository: u64,
    workspace: &Path,
    scratch: &Path,
    branch: &str,
    commit: &str,
) -> Completion {
    let target = format!("refs/heads/{branch}");
    let commit = commit.to_ascii_lowercase();
    let confirmed = || {
        Completion::Confirmed(GithubWriteReceipt {
            number: None,
            comment_id: None,
            merge_sha: None,
            pushed_commit: Some(commit.clone()),
        })
    };
    let prepared = match prepare(client, repository, workspace, scratch, &target, &commit) {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return confirmed(),
        Err(_) => return Completion::NotSent,
    };
    let response = client
        .agent
        .post(prepared.url.as_str())
        .header("accept", REPLY)
        .header("content-type", REQUEST)
        .header("user-agent", "Daat-Locus-GitHub-Push")
        .header("authorization", &prepared.auth)
        .send(&prepared.bytes[..]);
    match response
        .map_err(anyhow::Error::from)
        .and_then(|r| bounded_body(r, REPLY))
        .and_then(|v| accepted(&v, &target))
    {
        Ok(()) => confirmed(),
        Err(_) => Completion::Unknown,
    }
}
