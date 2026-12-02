use anyhow::{Context, Result, ensure};
use dl_backend::{
    AppConfig, Backend, ExecutionController, ExecutionLease,
    remote_authority::{HostProvision, SessionNoticeOptions},
};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
};

const USAGE: &str = "Usage:\n  dl-authority bootstrap <workspace-dir> <cloud-account-id> <new-private-lease-file>\n  dl-authority serve <leased-workspace-dir> <loopback-ip:port> [current-private-lease-file host-config-dir]\n  host-config-dir may contain a private notice-routes.json array of {core, ntfy?, smtp?} entries.";

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next().context(USAGE)?;
    let dir = PathBuf::from(args.next().context(USAGE)?);
    if mode == "bootstrap" {
        let account = args
            .next()
            .context(USAGE)?
            .to_str()
            .context(USAGE)?
            .parse()?;
        let path = PathBuf::from(args.next().context(USAGE)?);
        ensure!(args.next().is_none(), "{USAGE}");
        return bootstrap(&dir, account, &path);
    }
    ensure!(mode == "serve", "{USAGE}");
    let listen: SocketAddr = args
        .next()
        .context(USAGE)?
        .to_str()
        .context(USAGE)?
        .parse()?;
    let provision = match args.next() {
        Some(lease) => {
            let settings = PathBuf::from(args.next().context(USAGE)?);
            Some(HostProvision {
                lease: read_lease(Path::new(&lease))?,
                config: AppConfig::load(&settings)?,
                notices: read_notice_routes(&settings)?,
            })
        }
        None => None,
    };
    ensure!(args.next().is_none(), "{USAGE}");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(dl_backend::remote_authority::serve(dir, listen, provision))
}

fn bootstrap(dir: &Path, account: u64, private_file: &Path) -> Result<()> {
    let mut backend = Backend::open(dir)?;
    backend.activate()?;
    let lease = backend.prepare_execution_handoff(ExecutionController::Cloud(account))?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    // The host is responsible for a private directory/ACL. Do not replace an
    // existing file or print the bearer, including on a handoff failure.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(private_file)?;
    file.write_all(&serde_json::to_vec(&lease)?)?;
    file.sync_all()?;
    #[cfg(unix)]
    File::open(
        private_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?
    .sync_all()?;
    backend
        .handoff_execution(&lease)
        .map_err(|error| error.into_parts().1)
}

fn read_lease(path: &Path) -> Result<ExecutionLease> {
    let mut bytes = Vec::new();
    File::open(path)?.take(4097).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 4096, "Invalid execution lease file");
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid execution lease file"))
}

fn read_notice_routes(settings: &Path) -> Result<Vec<SessionNoticeOptions>> {
    const MAX_BYTES: u64 = 65_536;
    let file = match File::open(settings.join("notice-routes.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("Cannot open host notice-routes.json"),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "Host notice configuration is too large"
    );
    // Do not expose parsing errors containing credential values.
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid host notice-routes.json"))
}
