$ErrorActionPreference = 'Stop'

# Cranelift is provided as a component on this pinned nightly. `msvc-lld`
# selects the installed LLVM lld-link.exe without changing release builds.
$env:RUSTUP_TOOLCHAIN = 'nightly-2026-10-24'
$env:RUSTFLAGS = '-Zcodegen-backend=cranelift -Zunstable-options -Clinker-flavor=msvc-lld'

cargo tessera dev -p dl-app @args
exit $LASTEXITCODE
