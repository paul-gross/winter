//! Ad-hoc signs the x86_64 macOS executable at link time. cargo-dist sets `RUSTFLAGS`, which replaces config
//! `rustflags`, so the link argument lives here, where every build keeps it.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Cargo sets TARGET for every build script.
    let target = std::env::var("TARGET").expect("Cargo sets TARGET");
    if target == "x86_64-apple-darwin" {
        println!("cargo:rustc-link-arg-bins=-Wl,-adhoc_codesign");
    }
}
