fn main() {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    std::process::exit(daat_locus_bash::dispatch_process());
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    std::process::exit(127);
}
