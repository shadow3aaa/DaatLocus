use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    tessera_build::build().expect("Failed to build Tessera resources");
    embed_command_bundle();
}

/// The terminal shell ships inside the app. Build it for the same target and
/// profile in a private target directory, then embed the executable image.
fn embed_command_bundle() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let image = out.join("dl-bash");
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let workspace = manifest.parent().unwrap();
    if os == "android" {
        assert_eq!(
            env::var("CARGO_CFG_TARGET_ARCH").unwrap(),
            "aarch64",
            "Android terminal currently requires arm64"
        );
        let runtime = workspace.join("target/android-runtime");
        println!("cargo:rustc-env=DL_ANDROID_RUNTIME={}", runtime.display());
        for file in [
            "rootfs.tar.gz",
            "rootfs.version",
            "dl-bash",
            "jni/arm64-v8a/libuproot.so",
        ] {
            let path = runtime.join(file);
            println!("cargo:rerun-if-changed={}", path.display());
            assert!(
                path.is_file(),
                "Run python dl-app/android/prepare.py before packaging Android"
            );
        }
        return;
    }
    if !matches!(os.as_str(), "windows" | "macos" | "linux") {
        // No portable shell exists for this target; the terminal reports it.
        fs::write(&image, []).unwrap();
        return;
    }
    println!(
        "cargo:rerun-if-changed={}",
        workspace.join("crates/daat-locus-bash").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        workspace.join("Cargo.lock").display()
    );
    let target = env::var("TARGET").unwrap();
    let release = env::var("PROFILE").unwrap() == "release";
    let target_dir = out.join("command-bundle");
    let mut cargo = Command::new(env::var_os("CARGO").unwrap());
    cargo
        .args([
            "build",
            "--locked",
            "-p",
            "daat-locus-bash",
            "--bin",
            "dl-bash",
        ])
        .args(["--target", &target])
        .arg("--manifest-path")
        .arg(workspace.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir);
    if release {
        cargo.arg("--release");
    }
    let status = cargo.status().expect("Failed to start cargo for dl-bash");
    assert!(
        status.success(),
        "Failed to build the dl-bash command bundle"
    );
    let suffix = if os == "windows" { ".exe" } else { "" };
    let built = target_dir
        .join(&target)
        .join(if release { "release" } else { "debug" })
        .join(format!("dl-bash{suffix}"));
    fs::copy(built, image).unwrap();
}
