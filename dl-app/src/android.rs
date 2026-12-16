use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use std::{fs, path::PathBuf, sync::OnceLock};
use tessera_ui::{android::ActivityRef, winit::platform::android::activity::AndroidApp};

tessera_ui::android::jni_bind! {
    class "org.daatlocus.dl.DaatPaths" as DaatPaths {
        fn paths(activity: ActivityRef) -> String;
    }
}

tessera_ui::android::jni_bind! {
    class "org.daatlocus.dl.DaatTheme" as DaatTheme {
        fn apply(activity: ActivityRef, dark: bool) -> ();
        fn isNight(activity: ActivityRef) -> bool;
    }
}

pub(crate) fn is_night(app: &AndroidApp) -> Result<bool> {
    DaatTheme::isNight(app, tessera_ui::android::jni::activity(app))
        .map_err(|error| anyhow::anyhow!("Could not read Android night mode: {error}"))
}

pub(crate) fn apply_theme(dark: bool) -> Result<()> {
    let context =
        tessera_ui::PluginContext::current().context("Android plugin context is unavailable")?;
    let app = context.android_app();
    DaatTheme::apply(app, tessera_ui::android::jni::activity(app), dark)
        .map_err(|error| anyhow::anyhow!("Could not apply Android system bar appearance: {error}"))
}

struct Paths {
    files: PathBuf,
    native: PathBuf,
}

static PATHS: OnceLock<Paths> = OnceLock::new();

pub(crate) fn report_terminal(result: &Result<()>) {
    use std::ffi::{CString, c_char, c_int};
    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(priority: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }
    let (priority, text) = match result {
        Ok(_) => (4, "uProot workspace probe passed; terminal enabled".into()),
        Err(error) => (6, format!("uProot terminal unavailable: {error:#}")),
    };
    if let Ok(text) = CString::new(text) {
        // Android copies this NUL-terminated message before returning.
        unsafe { __android_log_write(priority, c"DaatLocus".as_ptr(), text.as_ptr()) };
    }
}

pub(crate) fn initialize(app: &AndroidApp) -> Result<()> {
    if PATHS.get().is_none() {
        let paths =
            DaatPaths::paths(app, tessera_ui::android::jni::activity(app)).map_err(|error| {
                anyhow::anyhow!("Could not resolve Android application paths: {error}")
            })?;
        let mut paths = paths.lines().map(PathBuf::from);
        let files = paths.next().context("Android files directory is missing")?;
        let native = paths
            .next()
            .context("Android native library directory is missing")?;
        let cache = paths.next().context("Android cache directory is missing")?;
        ensure!(
            files.is_absolute() && native.is_absolute() && cache.is_absolute(),
            "Invalid Android application paths"
        );
        tempfile::env::override_temp_dir(&cache)
            .map_err(|_| anyhow::anyhow!("Android temporary directory was already initialized"))?;
        let _ = PATHS.set(Paths { files, native });
    }
    Ok(())
}

pub(crate) fn data_dir() -> Result<PathBuf> {
    Ok(PATHS
        .get()
        .context("Android application paths are not initialized")?
        .files
        .join("ledger"))
}

pub(crate) fn guest_home() -> Result<PathBuf> {
    Ok(PATHS
        .get()
        .context("Android application paths are not initialized")?
        .files
        .canonicalize()?
        .join("linux-home"))
}

pub(crate) fn terminal_options() -> Result<dl_backend::AndroidTerminalOptions> {
    const ROOTFS: &[u8] = include_bytes!(concat!(env!("DL_ANDROID_RUNTIME"), "/rootfs.tar.gz"));
    const VERSION: &str = include_str!(concat!(env!("DL_ANDROID_RUNTIME"), "/rootfs.version"));
    const BASH: &[u8] = include_bytes!(concat!(env!("DL_ANDROID_RUNTIME"), "/dl-bash"));
    let paths = PATHS
        .get()
        .context("Android application paths are not initialized")?;
    let guest = paths.files.join("linux");
    fs::create_dir_all(&guest)?;
    let rootfs = guest.join(VERSION.trim());
    if !rootfs.is_dir() {
        let staged = tempfile::tempdir_in(&guest)?;
        tar::Archive::new(GzDecoder::new(ROOTFS)).unpack(staged.path())?;
        fs::rename(staged.path(), &rootfs)?;
    }
    let home = guest_home()?;
    let packaged_home = rootfs.join("root");
    if !home.try_exists()? {
        // Keep the installed guest home when binding it independently of the rootfs version.
        ensure!(
            fs::symlink_metadata(&packaged_home)?.is_dir(),
            "Invalid packaged guest home"
        );
        fs::rename(&packaged_home, &home)?;
    }
    ensure!(fs::symlink_metadata(&home)?.is_dir(), "Invalid guest home");
    fs::create_dir_all(packaged_home)?;
    Ok(dl_backend::AndroidTerminalOptions {
        launcher: paths.native.join("libuproot.so"),
        rootfs,
        home,
        skill_root: paths.files.join("linux-home/.agents/skills"),
        bash_image: BASH,
        general_root: paths.files.join("workspaces"),
    })
}
