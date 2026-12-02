use anyhow::{Context, Result, ensure};
use std::{fs::File, io::Read, path::Path};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let usage = "Usage: dl-watchdog <HTTPS authority URL ending in /v1/execution> <private-watchdog-credential.json> <stall-seconds>";
    let endpoint = args.next().context(usage)?;
    let path = args.next().context(usage)?;
    let seconds = args
        .next()
        .context(usage)?
        .to_str()
        .context(usage)?
        .parse()?;
    ensure!(args.next().is_none(), "{usage}");
    let mut bytes = Vec::new();
    File::open(Path::new(&path))?
        .take(65_537)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 65_536,
        "Watchdog credential exceeds size limit"
    );
    let credential = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("Invalid Watchdog credential"))?;
    dl_backend::watchdog::run(endpoint.to_str().context(usage)?, credential, seconds)
}
