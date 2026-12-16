use crate::{Access, Exit, Output, Plan, Process, Rule, invalid, unsupported};
use appcontainer_common::base_container_runner::BaseContainerRunner;
use learning_mode_windows::SecurityEnvironmentApi;
use std::{
    ffi::OsStr,
    io,
    os::windows::ffi::OsStrExt,
    path::{Component, PathBuf, Prefix},
    sync::Mutex,
};
#[cfg(test)]
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows_sys::Win32::{
    Globalization::{CSTR_EQUAL, CompareStringOrdinal},
    Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives},
};
use wxc_common::{
    logger::{Logger, Mode},
    models::{
        ContainerPolicy, ExecutionRequest, FallbackPolicy, NetworkAction, NetworkEgressPolicy,
        NetworkIngressPolicy, NetworkPolicy,
    },
    sandbox_process::{SandboxBackend, SandboxProcess, StdioMode},
};

pub(super) fn local_path(path: PathBuf) -> io::Result<PathBuf> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(invalid("Expected a local drive path"));
    };
    let (Prefix::VerbatimDisk(letter) | Prefix::Disk(letter)) = prefix.kind() else {
        return Err(invalid("Expected a local drive path"));
    };
    if parts.next() != Some(Component::RootDir) {
        return Err(invalid("Expected a rooted drive path"));
    }
    let root = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
    // DRIVE_FIXED; do not submit device paths or network redirector paths.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != 3 {
        return Err(invalid("Sandbox requires a fixed local volume"));
    }
    let mut result = PathBuf::from(format!("{}:\\", char::from(letter)));
    for part in parts {
        let name = part
            .as_os_str()
            .to_str()
            .ok_or_else(|| invalid("Expected Unicode on the local volume"))?;
        if !matches!(part, Component::Normal(_))
            || name.ends_with(['.', ' '])
            || name.contains([':', '"'])
        {
            return Err(invalid(
                "Windows sandbox path cannot be encoded without changing its meaning",
            ));
        }
        result.push(name);
    }
    if result.as_os_str().encode_wide().count() >= 260 {
        return Err(invalid(
            "Windows sandbox path exceeds the ordinary path limit",
        ));
    }
    Ok(result)
}

pub(crate) fn same_component(left: &OsStr, right: &OsStr) -> bool {
    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    // Inputs are bounded during local materialization.
    unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            1,
        ) == CSTR_EQUAL
    }
}

#[cfg(test)]
pub(crate) fn windows_directory() -> io::Result<String> {
    let mut buf = [0; 260];
    let n = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return Err(io::Error::other("Cannot resolve the Windows installation"));
    }
    String::from_utf16(&buf[..n]).map_err(io::Error::other)
}

// CreateProcess takes a command line, not an argv vector. Encode each token
// using the native CRT convention, never via cmd.exe or PowerShell expansion.
fn append_arg(command: &mut String, arg: &str) {
    command.push('"');
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        command.extend(std::iter::repeat_n(
            '\\',
            if c == '"' { 2 * slashes + 1 } else { slashes },
        ));
        command.push(c);
        slashes = 0;
    }
    command.extend(std::iter::repeat_n('\\', 2 * slashes));
    command.push('"');
}

static CREATION: Mutex<()> = Mutex::new(());

pub(super) fn launch(plan: &Plan, transport: crate::Transport) -> io::Result<Box<dyn Process>> {
    if transport == crate::Transport::Pty {
        return Err(unsupported());
    }
    if !plan
        .image
        .path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return Err(invalid(
            "Windows sandbox requires a native executable image",
        ));
    }
    if !BaseContainerRunner::is_process_security_environment_usable() {
        return Err(unsupported());
    }
    if !plan.exclusions.is_empty()
        && !SecurityEnvironmentApi::load()
            .and_then(|api| api.supports_deny_paths())
            .map_err(io::Error::other)?
    {
        return Err(unsupported());
    }
    let mut line = String::new();
    append_arg(&mut line, plan.image.text());
    for arg in &plan.args {
        line.push(' ');
        append_arg(&mut line, arg);
    }
    let mut policy = ContainerPolicy {
        fallback: FallbackPolicy {
            allow_dacl_mutation: false,
        },
        // DL.Sandbox: the sandbox restricts filesystem writes only. Preserve
        // host network egress, ingress and loopback. Host loopback requires
        // PSEC, so the SDK rejects rather than falling back to legacy SBOX.
        default_network_policy: NetworkPolicy::Allow,
        allow_local_network: true,
        network_egress: Some(NetworkEgressPolicy {
            default: NetworkAction::Allow,
            ..Default::default()
        }),
        network_ingress: Some(NetworkIngressPolicy {
            default: NetworkAction::Allow,
            host_loopback: NetworkAction::Allow,
        }),
        network_specified: true,
        network_mode_specified: true,
        ..Default::default()
    };
    policy.ui.disable = false;
    if plan.host_reads {
        // PSEC keeps its write allowlist. Add only read rules for fixed
        // volumes, so executable and DLL lookup is not tied to runtime grants.
        let drives = unsafe { GetLogicalDrives() };
        if drives == 0 {
            return Err(io::Error::last_os_error());
        }
        for index in 0..26 {
            if drives & (1 << index) != 0 {
                let letter = b'A' + index;
                let root = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
                if unsafe { GetDriveTypeW(root.as_ptr()) } == 3 {
                    policy
                        .readonly_paths
                        .push(format!("{}:\\", char::from(letter)));
                }
            }
        }
    }
    for rule in plan.rules() {
        match rule {
            Rule::Grant(s) if s.mode == Access::Write => {
                policy.readwrite_paths.push(s.object.text().into())
            }
            Rule::Grant(s) if !plan.host_reads => {
                policy.readonly_paths.push(s.object.text().into())
            }
            Rule::Grant(_) => {}
            Rule::Deny(o) => policy.denied_paths.push(o.text().into()),
        }
    }
    let request = ExecutionRequest {
        script_code: line,
        working_directory: plan.cwd.text().into(),
        env: plan
            .command_env()
            .map(|(name, value)| {
                value
                    .into_string()
                    .map(|value| format!("{name}={value}"))
                    .map_err(|_| invalid("Host command environment is not Unicode"))
            })
            .collect::<io::Result<_>>()?,
        policy,
        ..Default::default()
    };
    let _guard = CREATION
        .lock()
        .map_err(|_| io::Error::other("Sandbox creation lock poisoned"))?;
    let mut process = BaseContainerRunner::new()
        .spawn(&request, &mut Logger::new(Mode::Buffer), StdioMode::Pipes)
        .map_err(|_| io::Error::other("Windows security environment refused the launch"))?;
    if transport != crate::Transport::BrokerPipes {
        drop(process.take_stdin());
    }
    Ok(Box::new(SecurityProcess(process)))
}

struct SecurityProcess(Box<dyn SandboxProcess>);

impl Process for SecurityProcess {
    fn take_stdin(&mut self) -> Option<crate::Input> {
        self.0.take_stdin()
    }
    fn poll(&mut self) -> io::Result<Option<Exit>> {
        self.0.try_wait().map(|status| status.map(Exit::Code))
    }
    fn stop(&mut self) -> io::Result<()> {
        self.0.kill()
    }
    fn take_stdout(&mut self) -> Option<Output> {
        self.0.take_stdout()
    }
    fn take_stderr(&mut self) -> Option<Output> {
        self.0.take_stderr()
    }
}
