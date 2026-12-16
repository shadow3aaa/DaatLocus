use crate::{Access, Object, Plan, Process, Rule, native::supervised, unsupported};
use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn local_path(path: PathBuf) -> io::Result<PathBuf> {
    Ok(path)
}

const NETWORK: &str = r#"
(allow network-outbound)
(allow network-inbound)
(allow network-bind (local ip "*:*"))
(allow network-bind (local unix-socket))
(allow system-socket
  (require-all
    (socket-domain AF_SYSTEM)
    (socket-protocol 2)))
(allow mach-lookup
  (global-name "com.apple.bsd.dirhelper")
  (global-name "com.apple.system.opendirectoryd.membership")
  (global-name "com.apple.SecurityServer")
  (global-name "com.apple.networkd")
  (global-name "com.apple.ocspd")
  (global-name "com.apple.trustd.agent")
  (global-name "com.apple.SystemConfiguration.DNSConfiguration")
  (global-name "com.apple.SystemConfiguration.configd"))
"#;

pub(super) fn launch(plan: &Plan, transport: crate::Transport) -> io::Result<Box<dyn Process>> {
    let executable = Path::new("/usr/bin/sandbox-exec");
    if !executable.try_exists()? {
        return Err(unsupported());
    }
    let mut command = Command::new(executable);
    command.env_clear().envs(plan.command_env());
    // The sandbox restricts filesystem writes only; preserve host networking.
    let mut profile = String::from(
        "(version 1)\n(deny default)\n(allow process-fork process-exec sysctl-read)\n",
    );
    profile.push_str(NETWORK);
    if plan.host_reads {
        profile.push_str("(allow file-read* file-map-executable)\n");
    }
    for (index, rule) in plan.rules().enumerate() {
        let name = format!("P{index}");
        let object: &Object = match rule {
            Rule::Grant(scope) => &scope.object,
            Rule::Deny(object) => object,
        };
        command.arg("-D").arg(format!("{name}={}", object.text()));
        let literal = format!("(literal (param \"{name}\"))");
        let selector = if object.directory {
            format!("(require-any {literal} (subpath (param \"{name}\")))")
        } else {
            literal
        };
        let policy = match rule {
            Rule::Grant(scope) if scope.mode == Access::Write => {
                "allow file-read* file-map-executable file-write*"
            }
            Rule::Grant(_) => "allow file-read* file-map-executable",
            Rule::Deny(_) => "deny file-read* file-map-executable file-write*",
        };
        profile.push_str(&format!("({policy} {selector})\n"));
    }
    command
        .arg("-p")
        .arg(profile)
        .arg("--")
        .arg(&plan.image.path)
        .args(&plan.args)
        .current_dir(&plan.cwd.path);
    supervised(command, transport)
}
