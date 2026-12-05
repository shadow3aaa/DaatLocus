//! Bounded launch-private transport. The backend opens the two files before
//! launch and grants write access to only the request file of that launch.
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const ENV: &str = "DL_TOOL_PORT";
pub const REQUEST: &str = "requests";
pub const RESPONSE: &str = "responses";
pub const MAX_ARGUMENT: usize = 16 * 1024;
pub const MAX_FRAME: usize = 96 * 1024;
pub const MAX_STAGES: usize = 128;
pub const MAX_STREAM: usize = MAX_FRAME * (MAX_STAGES + 1);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub id: u64,
    pub pipes: PipeEnds,
    pub operation: Operation,
}

#[derive(Default, Serialize, Deserialize)]
pub struct PipeEnds {
    pub input: Option<String>,
    pub output: Option<String>,
}

#[cfg(unix)]
fn pipe_id(fd: i32) -> Option<String> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // fstat writes the structure on success. Ignore terminals, files, and pipes
    // with no usable inode identifier.
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    ((stat.st_mode & libc::S_IFMT) == libc::S_IFIFO && stat.st_ino != 0)
        .then(|| format!("{}:{}", stat.st_dev, stat.st_ino))
}

#[cfg(windows)]
fn pipe_id(fd: i32) -> Option<String> {
    use std::ffi::c_void;
    use windows_sys::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
        System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };
    #[repr(C)]
    struct Name {
        len: u16,
        capacity: u16,
        text: *const u16,
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryObject(
            handle: HANDLE,
            class: u32,
            buffer: *mut c_void,
            size: u32,
            used: *mut u32,
        ) -> i32;
    }
    // Windows anonymous pipes are named NPFS objects. Both ends report the
    // same object name. Never identify a non-pipe or use this for authority.
    let handle = unsafe {
        GetStdHandle(if fd == 0 {
            STD_INPUT_HANDLE
        } else {
            STD_OUTPUT_HANDLE
        })
    };
    if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return None;
    }
    let mut buffer = [0_usize; 128];
    let size = std::mem::size_of_val(&buffer);
    let mut used = 0;
    if unsafe {
        NtQueryObject(
            handle,
            1,
            buffer.as_mut_ptr().cast(),
            size as u32,
            &mut used,
        )
    } < 0
    {
        return None;
    }
    let name = unsafe { &*buffer.as_ptr().cast::<Name>() };
    let start = name.text as usize;
    let base = buffer.as_ptr() as usize;
    let len = usize::from(name.len);
    if len == 0
        || len % 2 != 0
        || start % 2 != 0
        || start < base
        || start.checked_add(len)? > base + size
    {
        return None;
    }
    let name =
        String::from_utf16(unsafe { std::slice::from_raw_parts(name.text, len / 2) }).ok()?;
    if !name.starts_with("\\Device\\NamedPipe\\") {
        return None;
    }
    Some(name)
}

#[cfg(not(any(unix, windows)))]
fn pipe_id(_: i32) -> Option<String> {
    None
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Invoke {
        name: String,
        argv: Vec<String>,
        input: Option<String>,
    },
    Start {
        name: String,
        argv: Vec<String>,
    },
    Finish {
        status: i32,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Reply {
    pub id: u64,
    pub status: i32,
    pub text: String,
}

pub fn command_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 120
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

pub fn append(file: &mut File, value: &impl Serialize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() >= MAX_FRAME {
        return Err(io::Error::other("Tool command frame is too large"));
    }
    bytes.push(b'\n');
    if file.metadata()?.len() + bytes.len() as u64 > MAX_STREAM as u64
        || file.write(&bytes)? != bytes.len()
    {
        return Err(io::Error::other("Tool command stream is unavailable"));
    }
    Ok(())
}

pub struct Reader {
    file: BufReader<File>,
    offset: u64,
}

impl Reader {
    pub fn new(file: File) -> Self {
        Self {
            file: BufReader::new(file),
            offset: 0,
        }
    }

    pub fn next<T: serde::de::DeserializeOwned>(&mut self) -> io::Result<Option<T>> {
        let mut bytes = Vec::new();
        self.file
            .by_ref()
            .take(MAX_FRAME as u64)
            .read_until(b'\n', &mut bytes)?;
        if self.offset + bytes.len() as u64 > MAX_STREAM as u64 || bytes.len() >= MAX_FRAME {
            return Err(io::Error::other("Tool command stream limit exceeded"));
        }
        if bytes.last() != Some(&b'\n') {
            if !bytes.is_empty() {
                self.file.seek(SeekFrom::Start(self.offset))?;
            }
            return Ok(None);
        }
        self.offset += bytes.len() as u64;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }
}

fn identity() -> io::Result<u64> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("Cannot allocate tool command ID"))?;
    Ok(u64::from_ne_bytes(bytes))
}

fn send(root: &Path, id: u64, operation: Operation) -> io::Result<()> {
    let pipes = if matches!(operation, Operation::Finish { .. }) {
        PipeEnds::default()
    } else {
        PipeEnds {
            input: pipe_id(0),
            output: pipe_id(1),
        }
    };
    append(
        &mut OpenOptions::new().append(true).open(root.join(REQUEST))?,
        &Frame {
            id,
            pipes,
            operation,
        },
    )
}

pub(crate) struct Stage(PathBuf, u64);

impl Stage {
    pub(crate) fn start(name: &str, words: &[std::ffi::OsString]) -> Option<Self> {
        let root = PathBuf::from(std::env::var_os(ENV)?);
        let id = identity().ok()?;
        let argv = words
            .iter()
            .skip(1)
            .take(24)
            .map(|word| word.to_string_lossy().chars().take(320).collect())
            .collect();
        send(
            &root,
            id,
            Operation::Start {
                name: name.into(),
                argv,
            },
        )
        .ok()?;
        Some(Self(root, id))
    }

    pub(crate) fn finish(self, status: i32) {
        let _ = send(&self.0, self.1, Operation::Finish { status });
    }
}

pub(crate) fn invoke(name: &str, args: &[std::ffi::OsString]) -> i32 {
    fn run(name: &str, args: &[std::ffi::OsString]) -> io::Result<Reply> {
        let root = PathBuf::from(
            std::env::var_os(ENV)
                .ok_or_else(|| io::Error::other("Tools are not available in this shell"))?,
        );
        let argv: Vec<String> = args
            .iter()
            .skip(1)
            .map(|s| {
                s.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| io::Error::other("Tool arguments must be Unicode"))
            })
            .collect::<io::Result<_>>()?;
        let input = if name != "tools" && argv.last().is_some_and(|word| word == "-") {
            let mut text = String::new();
            io::stdin()
                .take((MAX_ARGUMENT + 1) as u64)
                .read_to_string(&mut text)?;
            if text.len() > MAX_ARGUMENT {
                return Err(io::Error::other("Tool arguments are too large"));
            }
            Some(text)
        } else {
            None
        };
        let id = identity()?;
        let mut replies = Reader::new(File::open(root.join(RESPONSE))?);
        send(
            &root,
            id,
            Operation::Invoke {
                name: name.into(),
                argv,
                input,
            },
        )?;
        let until = Instant::now() + Duration::from_secs(45);
        loop {
            while let Some(reply) = replies.next::<Reply>()? {
                if reply.id == id {
                    return Ok(reply);
                }
            }
            if Instant::now() >= until || !root.join(RESPONSE).is_file() {
                return Err(io::Error::other("Tool outcome is unknown; do not resend"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    match run(name, args) {
        Ok(Reply {
            status: 0, text, ..
        }) => {
            if writeln!(io::stdout().lock(), "{text}").is_ok() {
                0
            } else {
                1
            }
        }
        Ok(reply) => {
            eprintln!("{}", reply.text);
            reply.status
        }
        Err(error) => {
            eprintln!("{name}: {error}");
            1
        }
    }
}
