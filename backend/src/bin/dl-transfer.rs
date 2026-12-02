use anyhow::{Context, Result, bail, ensure};
use dl_backend::{ExecutionController, portable_execution as transfer};
use std::path::PathBuf;

const USAGE: &str = "Usage:\n  dl-transfer prepare <destination-dir> <local|cloud> <controller-id> <new-offer-file>\n  dl-transfer offer <destination-dir> <new-offer-file>\n  dl-transfer seal <source-dir> <offer-file> [current-private-lease-file]\n  dl-transfer export <source-dir> <new-image-file>\n  dl-transfer install <destination-dir> <image-file>\n  dl-transfer lease <destination-dir> <new-private-lease-file>";

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next().context(USAGE)?;
    let dir = PathBuf::from(args.next().context(USAGE)?);
    let file = args.next().context(USAGE)?;
    if mode == "prepare" {
        let id = args
            .next()
            .context(USAGE)?
            .to_str()
            .context(USAGE)?
            .parse()?;
        let controller = if file == "local" {
            ExecutionController::Local(id)
        } else if file == "cloud" {
            ExecutionController::Cloud(id)
        } else {
            bail!("{USAGE}");
        };
        let offer_file = PathBuf::from(args.next().context(USAGE)?);
        ensure!(args.next().is_none(), "{USAGE}");
        return transfer::write_private(&offer_file, &transfer::prepare(&dir, controller)?);
    }
    let file = PathBuf::from(file);
    if mode == "seal" {
        let lease = args
            .next()
            .map(PathBuf::from)
            .map(|p| transfer::read_private(&p))
            .transpose()?;
        ensure!(args.next().is_none(), "{USAGE}");
        return transfer::seal(&dir, lease.as_ref(), &transfer::read_private(&file)?);
    }
    ensure!(args.next().is_none(), "{USAGE}");
    if mode == "offer" {
        transfer::write_private(&file, &transfer::prepared_offer(&dir)?)
    } else if mode == "export" {
        transfer::export(&dir, &file)
    } else if mode == "install" {
        transfer::install(&dir, &file)
    } else if mode == "lease" {
        transfer::write_private(&file, &transfer::installed_lease(&dir)?)
    } else {
        bail!("{USAGE}");
    }
}
