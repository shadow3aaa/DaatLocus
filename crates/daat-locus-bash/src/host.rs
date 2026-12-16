//! This module runs only in a dedicated command process, not in the service.
use std::{env, ffi::OsString, path::Path};

#[path = "grep_applet.rs"]
mod grep_applet;
#[path = "search.rs"]
mod search;
#[path = "shell.rs"]
mod shell;

#[derive(Clone, Copy)]
enum Applet {
    Bash,
    Sh,
    Utility(&'static str, fn(Vec<OsString>) -> i32),
    Find,
    Xargs,
    Search,
    Grep,
}

// The catalog is shared by publication and dispatch. Implementation aliases
// preserve argv[0], so e.g. `[` retains uutils test's bracket semantics.
macro_rules! catalog {
    ($($name:literal => $implementation:ident),* $(,)?) => {
        const CATALOG: &[(&str, Applet)] = &[
            ("dl-bash", Applet::Bash), ("bash", Applet::Bash), ("sh", Applet::Sh),
            ("rg", Applet::Search), ("grep", Applet::Grep),
            ("find", Applet::Find), ("xargs", Applet::Xargs),
            $( ($name, Applet::Utility($name, |args| $implementation::uumain(args.into_iter()))), )*
        ];
    };
}

catalog! {
    "arch" => uu_arch, "b2sum" => uu_b2sum, "base32" => uu_base32, "base64" => uu_base64,
    "basename" => uu_basename, "basenc" => uu_basenc, "cat" => uu_cat, "cksum" => uu_cksum,
    "comm" => uu_comm, "cp" => uu_cp, "csplit" => uu_csplit, "cut" => uu_cut, "date" => uu_date,
    "dd" => uu_dd, "df" => uu_df, "dir" => uu_dir, "dircolors" => uu_dircolors,
    "dirname" => uu_dirname, "du" => uu_du, "echo" => uu_echo, "env" => uu_env, "expand" => uu_expand,
    "expr" => uu_expr, "factor" => uu_factor, "false" => uu_false, "fmt" => uu_fmt,
    "fold" => uu_fold, "head" => uu_head, "hostid" => uu_hostid, "hostname" => uu_hostname,
    "join" => uu_join, "kill" => uu_kill, "link" => uu_link, "ln" => uu_ln, "ls" => uu_ls,
    "md5sum" => uu_md5sum, "mkdir" => uu_mkdir, "mktemp" => uu_mktemp, "more" => uu_more,
    "mv" => uu_mv, "nice" => uu_nice, "nl" => uu_nl, "nohup" => uu_nohup, "nproc" => uu_nproc,
    "numfmt" => uu_numfmt, "od" => uu_od, "paste" => uu_paste, "pathchk" => uu_pathchk,
    "pr" => uu_pr, "printenv" => uu_printenv, "printf" => uu_printf, "ptx" => uu_ptx, "pwd" => uu_pwd,
    "readlink" => uu_readlink, "realpath" => uu_realpath, "rm" => uu_rm, "rmdir" => uu_rmdir,
    "seq" => uu_seq, "sha1sum" => uu_sha1sum, "sha224sum" => uu_sha224sum, "sha256sum" => uu_sha256sum,
    "sha384sum" => uu_sha384sum, "sha512sum" => uu_sha512sum, "shred" => uu_shred, "shuf" => uu_shuf,
    "sleep" => uu_sleep, "sort" => uu_sort, "split" => uu_split, "sum" => uu_sum, "sync" => uu_sync,
    "tac" => uu_tac, "tail" => uu_tail, "tee" => uu_tee, "test" => uu_test, "timeout" => uu_timeout,
    "touch" => uu_touch, "tr" => uu_tr, "true" => uu_true, "truncate" => uu_truncate, "tsort" => uu_tsort,
    "tty" => uu_tty, "uname" => uu_uname, "unexpand" => uu_unexpand, "uniq" => uu_uniq,
    "unlink" => uu_unlink, "uptime" => uu_uptime, "vdir" => uu_vdir, "wc" => uu_wc,
    "whoami" => uu_whoami, "yes" => uu_yes, "[" => uu_test,
}

pub(super) fn names() -> impl Iterator<Item = &'static str> {
    CATALOG.iter().map(|(name, _)| *name)
}

fn lookup(name: &str) -> Option<Applet> {
    CATALOG
        .iter()
        .find_map(|(key, applet)| (*key == name).then_some(*applet))
}

/// `DL.CommandRuntime.toolPort`: launch-scoped commands published by the
/// backend are forwarded before applet lookup. Names are already normalized
/// by the caller (Windows basename is lowercased and `.exe` removed).
fn is_tool_command(name: &str) -> bool {
    matches!(name, "tools" | "github" | "mcp" | "websearch" | "webfetch")
        || name.starts_with("mcp__")
}

/// Entry point of the standalone binary. It never parses service CLI options.
pub fn dispatch_process() -> i32 {
    let mut args = env::args_os().collect::<Vec<_>>();
    let Some(name) = args
        .first()
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
    else {
        return 127;
    };
    #[cfg(windows)]
    let windows_name = name.to_ascii_lowercase();
    #[cfg(windows)]
    let name = windows_name.strip_suffix(".exe").unwrap_or(&windows_name);
    if is_tool_command(name) {
        return crate::tool_port::invoke(name, &args);
    }
    let Some(applet) = lookup(name) else {
        return 127;
    };
    if matches!(applet, Applet::Bash | Applet::Sh) {
        let internal = match args.get(1).and_then(|arg| arg.to_str()) {
            Some("--internal-head") => Some("head"),
            Some("--internal-wc") => Some("wc"),
            Some("--internal-yes") => Some("yes"),
            _ => None,
        };
        if let Some(name) = internal {
            args.drain(..2);
            args.insert(0, name.into());
            return run_stage(
                name,
                lookup(name).expect("pipeline applet is published"),
                args,
            );
        }
        return shell::run(args, matches!(applet, Applet::Sh));
    }
    let name = name.to_owned();
    run_stage(&name, applet, args)
}

fn run_stage(name: &str, applet: Applet, args: Vec<OsString>) -> i32 {
    let stage = crate::tool_port::Stage::start(name, &args);
    let status = run_applet(applet, args);
    if let Some(stage) = stage {
        stage.finish(status);
    }
    status
}

fn run_applet(applet: Applet, args: Vec<OsString>) -> i32 {
    match applet {
        Applet::Utility(name, handler) => {
            let locale = match name {
                "[" => "test",
                "dir" | "vdir" => "ls",
                _ => name,
            };
            if let Err(error) = uucore::locale::setup_localization(locale) {
                eprintln!("{name}: {error}");
                return 99;
            }
            uucore::panic::mute_sigpipe_panic();
            handler(args)
        }
        Applet::Find | Applet::Xargs => {
            let Ok(args) = args
                .into_iter()
                .map(OsString::into_string)
                .collect::<Result<Vec<_>, _>>()
            else {
                eprintln!("findutils arguments must be Unicode");
                return 1;
            };
            let words = args.iter().map(String::as_str).collect::<Vec<_>>();
            if matches!(applet, Applet::Find) {
                findutils::find::find_main(&words, &findutils::find::StandardDependencies::new())
            } else {
                findutils::xargs::xargs_main(&words)
            }
        }
        Applet::Search => search::run(args.into_iter().skip(1)),
        Applet::Grep => grep_applet::run(args.into_iter().skip(1)),
        Applet::Bash | Applet::Sh => unreachable!("shell is dispatched separately"),
    }
}
