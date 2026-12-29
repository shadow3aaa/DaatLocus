//! Windows ConPTY pseudoconsole broker for interactive `dl-bash` launches.
//! The ConPTY attribute is the only process-thread attribute and no handles are inherited.
use crate::CommandPath;
use std::{
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle},
    },
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
    System::{
        Console::{
            COORD, ClosePseudoConsole, CreatePseudoConsole, GetConsoleMode, HPCON,
            STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        },
        Threading::{
            CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTUPINFOEXW,
            UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

struct Console(HPCON);
pub(super) const ATTACH_FAILED: i32 = 0xc0da_0001_u32 as i32;

/// Replace redirected standard handles with the attached console inside the child.
pub(super) fn bind_standard_console() -> io::Result<()> {
    for (std, name) in [
        (STD_INPUT_HANDLE, "CONIN$"),
        (STD_OUTPUT_HANDLE, "CONOUT$"),
        (STD_ERROR_HANDLE, "CONOUT$"),
    ] {
        let name: Vec<_> = name.encode_utf16().chain([0]).collect();
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut mode = 0;
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0
            || unsafe { SetStdHandle(std, handle) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // The child owns the installed standard handle until process exit.
        let _ = owned.into_raw_handle();
    }
    Ok(())
}
impl Drop for Console {
    fn drop(&mut self) {
        unsafe {
            ClosePseudoConsole(self.0);
        }
    }
}

struct Attributes {
    _allocation: Vec<usize>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl Attributes {
    fn new(console: &Console) -> io::Result<Self> {
        let mut bytes = 0;
        // The first call queries the required size without allocating a list.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
        }
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut allocation = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let ptr = allocation.as_mut_ptr().cast();
        if unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &mut bytes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let list = Self {
            _allocation: allocation,
            ptr,
        };
        if unsafe {
            UpdateProcThreadAttribute(
                list.ptr,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console.0 as _,
                size_of_val(&console.0),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(list)
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.ptr);
        }
    }
}

fn append_arg(dst: &mut Vec<u16>, arg: &OsStr) -> io::Result<()> {
    dst.push(b'"' as u16);
    let mut slashes = 0;
    for word in arg.encode_wide() {
        match word {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL in ConPTY argument",
                ));
            }
            92 => {
                slashes += 1;
                continue;
            }
            34 => dst.extend(std::iter::repeat_n(92, 2 * slashes + 1)),
            _ => dst.extend(std::iter::repeat_n(92, slashes)),
        }
        slashes = 0;
        dst.push(word);
    }
    dst.extend(std::iter::repeat_n(92, 2 * slashes));
    dst.push(b'"' as u16);
    Ok(())
}

fn attach(
    console: &Console,
    source: &OsStr,
    tool_port: Option<&OsStr>,
    host_path: bool,
) -> io::Result<OwnedHandle> {
    let image = std::env::current_exe()?;
    let module: Vec<u16> = image.as_os_str().encode_wide().chain([0]).collect();
    let mut argv = Vec::new();
    for arg in [
        image.as_os_str(),
        OsStr::new("--dl-command-pty-child"),
        source,
    ] {
        if !argv.is_empty() {
            argv.push(b' ' as u16);
        }
        append_arg(&mut argv, arg)?;
    }
    if host_path {
        argv.push(b' ' as u16);
        append_arg(&mut argv, OsStr::new(crate::HOST_PATH_ARG))?;
    }
    if let Some(path) = tool_port {
        for arg in [OsStr::new("--dl-tool-port"), path] {
            argv.push(b' ' as u16);
            append_arg(&mut argv, arg)?;
        }
    }
    argv.push(0);
    let environment: Vec<_> = "TERM=xterm\0\0".encode_utf16().collect();
    let attrs = Attributes::new(console)?;
    let mut startup = STARTUPINFOEXW {
        lpAttributeList: attrs.ptr,
        ..Default::default()
    };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    let mut process = PROCESS_INFORMATION::default();
    if unsafe {
        CreateProcessW(
            module.as_ptr(),
            argv.as_mut_ptr(),
            null(),
            null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            if host_path {
                null()
            } else {
                environment.as_ptr().cast()
            },
            null(),
            &startup.StartupInfo,
            &mut process,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // Successful creation returns two independently owned handles.
    unsafe {
        drop(OwnedHandle::from_raw_handle(process.hThread));
        Ok(OwnedHandle::from_raw_handle(process.hProcess))
    }
}

pub(super) fn run(
    args: &[OsString],
    tool_port: Option<&OsStr>,
    host_path: bool,
) -> io::Result<i32> {
    let [_, _, source] = args else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected one PTY command",
        ));
    };
    let (slave_input, mut input) = io::pipe()?;
    let (mut output, slave_output) = io::pipe()?;
    let mut handle = 0;
    // No inherited cursor: the stream peer is an output viewer, not a
    // terminal emulator that can service ConPTY's initial cursor query.
    let hr = unsafe {
        CreatePseudoConsole(
            COORD { X: 80, Y: 24 },
            slave_input.as_raw_handle(),
            slave_output.as_raw_handle(),
            0,
            &mut handle,
        )
    };
    if hr < 0 {
        return Err(io::Error::other(format!(
            "CreatePseudoConsole failed: {hr:#x}"
        )));
    }
    let console = Console(handle);
    drop((slave_input, slave_output));
    let relay = thread::Builder::new()
        .name("dl-conpty-output".into())
        .spawn(move || -> io::Result<()> {
            let mut stdout = io::stdout().lock();
            let mut buf = [0; 4096];
            loop {
                let n = output.read(&mut buf)?;
                if n == 0 {
                    return Ok(());
                }
                stdout.write_all(&buf[..n])?;
                stdout.flush()?;
            }
        })?;
    let child = attach(&console, source, tool_port, host_path)?;
    thread::Builder::new()
        .name("dl-conpty-input".into())
        .spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut input);
        })?;
    writeln!(io::stderr().lock(), "{}", CommandPath::PTY_STARTED)?;
    let mut code = 0;
    if unsafe { WaitForSingleObject(child.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0
        || unsafe { GetExitCodeProcess(child.as_raw_handle(), &mut code) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let code = code as i32;
    if code != ATTACH_FAILED {
        writeln!(io::stderr().lock(), "{}{code}", CommandPath::PTY_EXIT)?;
    }
    // ClosePseudoConsole may wait for the relay and must not hold up exit.
    thread::Builder::new()
        .name("dl-conpty-close".into())
        .spawn(move || drop(console))?;
    let until = Instant::now() + Duration::from_millis(150);
    while !relay.is_finished() && Instant::now() < until {
        thread::sleep(Duration::from_millis(5));
    }
    if relay.is_finished() && matches!(relay.join(), Ok(Ok(()))) {
        writeln!(io::stderr().lock(), "{}", CommandPath::PTY_DRAINED)?;
    }
    if code == ATTACH_FAILED {
        Err(io::Error::other(
            "The ConPTY child did not receive all three console descriptors",
        ))
    } else {
        Ok(code)
    }
}
