use anyhow::{Context, Result, ensure};
use dl_backend::device_daemon;
use std::{fs::File, io::Read, path::Path};

fn load<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let mut bytes = Vec::new();
    File::open(path)?.take(65_537).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65_536, "Device settings exceed size limit");
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid device settings"))
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let usage = "Usage: dl-device <HTTPS authority URL ending in /v1/execution> <private-device-credential.json> <local-profile.json>";
    let endpoint = args.next().context(usage)?;
    let credential = args.next().context(usage)?;
    let config = args.next().context(usage)?;
    ensure!(args.next().is_none(), "{usage}");
    device_daemon::run(
        endpoint.to_str().context(usage)?,
        load(Path::new(&credential))?,
        load(Path::new(&config))?,
    )
}
