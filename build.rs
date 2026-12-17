//! Give the `rite` binary an 8 MiB main-thread stack on Windows.
//!
//! Windows reserves 1 MiB for the main thread, where Linux and macOS give 8.
//! Parsing rite's command line (a large clap derive) overflows 1 MiB in a
//! debug build, so the binary asks for what it gets elsewhere.

fn main() {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "windows" {
        if env == "msvc" {
            println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        } else {
            println!("cargo:rustc-link-arg-bins=-Wl,--stack,8388608");
        }
    }
}
