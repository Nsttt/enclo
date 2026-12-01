//! Finds libkrun and libkrunfw and tells the linker about them.
//!
//! libkrun is linked normally. Search order: `LIBKRUN_LIB_DIR`, then
//! `pkg-config`, then the directories a library lands in on this platform:
//! Homebrew's prefix on macOS, and on Linux `/usr/local/lib64`, where
//! libkrun's own `make install` puts it, ahead of the system directories.
//! Neither `pkg-config` nor Rust's linker looks in `/usr/local/lib64` unless
//! told to.
//!
//! libkrunfw carries the guest kernel. libkrun loads it at run time with a
//! bare `dlopen("libkrunfw...")`, which fails when the library is outside the
//! system search path, as it is under Homebrew and after a `make install` on
//! Linux. So both directories are reported to dependent crates, as
//! `DEP_KRUN_LIBDIR` and `DEP_KRUN_FWDIR`, and the binary that links this
//! crate adds them as runtime search paths. Override the second with
//! `LIBKRUNFW_LIB_DIR`.

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

fn pkg_config_libdir() -> Option<String> {
    for name in ["PKG_CONFIG_PATH", "PKG_CONFIG_LIBDIR"] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let out = Command::new("pkg-config")
        .args(["--variable=libdir", "libkrun"])
        .output()
        .ok()?;
    let dir = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !dir.is_empty()).then_some(dir)
}

fn has_library(dir: &str, prefix: &str) -> bool {
    fs::read_dir(Path::new(dir)).is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
    })
}

fn env_dir(name: &str) -> Option<String> {
    println!("cargo:rerun-if-env-changed={name}");
    env::var(name).ok().filter(|dir| !dir.is_empty())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    // Where a library can be when nothing said where it is. On macOS that is
    // Homebrew, on Apple Silicon and on Intel: both hold symlinks to every
    // installed formula, so they survive version upgrades. On Linux it is
    // what `make install` uses, then what a distribution package uses.
    // libkrunfw's `make install` picks the multiarch directory on Debian.
    let multiarch = format!("{target_arch}-linux-gnu");
    let fallback: Vec<String> = match target_os.as_str() {
        "macos" => vec!["/opt/homebrew/lib".into(), "/usr/local/lib".into()],
        "linux" => vec![
            "/usr/local/lib64".into(),
            format!("/usr/local/lib/{multiarch}"),
            "/usr/local/lib".into(),
            "/usr/lib64".into(),
            format!("/usr/lib/{multiarch}"),
            "/usr/lib".into(),
        ],
        _ => Vec::new(),
    };

    // A build for another target does not link against this host's libraries,
    // so there is nothing to look for again and nothing to warn about.
    let native = env::var("HOST").ok() == env::var("TARGET").ok();

    let krun_dir = env_dir("LIBKRUN_LIB_DIR")
        .or_else(pkg_config_libdir)
        .or_else(|| {
            fallback
                .iter()
                .find(|dir| has_library(dir, "libkrun."))
                .cloned()
        });
    match &krun_dir {
        Some(dir) => {
            println!("cargo:rustc-link-search=native={dir}");
            println!("cargo:libdir={dir}");
            // This crate's own test binary links libkrun too, and no binary
            // crate's build script reaches it. The project's builds of
            // libkrun, which CI and the release use, are named
            // @rpath/libkrun.1.dylib, so without this the tests cannot load
            // it. Homebrew's records a full path, and the rpath does no harm.
            println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
        }
        None => {
            // Cargo keeps a build script's answer until one of its inputs
            // changes, and installing a library changes none of them. A path
            // that never exists makes cargo ask again on every build, so the
            // build that follows the install finds the library.
            if native {
                println!("cargo:rerun-if-changed=libkrun-was-not-found");
                println!(
                    "cargo:warning=libkrun was not found. Install it, or set LIBKRUN_LIB_DIR \
                     to the directory that holds it. The README lists the ways to get it"
                );
            }
        }
    }
    println!("cargo:rustc-link-lib=dylib=krun");

    let fw_dir = env_dir("LIBKRUNFW_LIB_DIR").or_else(|| {
        krun_dir
            .iter()
            .chain(&fallback)
            .find(|dir| has_library(dir, "libkrunfw"))
            .cloned()
    });
    match fw_dir {
        Some(dir) => println!("cargo:fwdir={dir}"),
        None => {
            // The same reasoning as for libkrun above.
            if native {
                println!("cargo:rerun-if-changed=libkrunfw-was-not-found");
                println!(
                    "cargo:warning=libkrunfw was not found, so the binary gets no runtime \
                     path to it. Install it, or set LIBKRUNFW_LIB_DIR to the directory that \
                     holds it"
                );
            }
        }
    }
}
