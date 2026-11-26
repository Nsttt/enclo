//! Finds libkrun and libkrunfw and tells the linker about them.
//!
//! libkrun is linked normally. Search order: `LIBKRUN_LIB_DIR`, then
//! `pkg-config`, then Homebrew's prefix on macOS. With a distribution package
//! on Linux the default linker path is enough and none of these are needed.
//!
//! libkrunfw carries the guest kernel. libkrun loads it at run time with a
//! bare `dlopen("libkrunfw...")`, which fails when the library is outside the
//! system search path, as it is under Homebrew. So its directory is reported
//! to dependent crates as `DEP_KRUN_FWDIR`, and the binary that links this
//! crate adds it as a runtime search path. Override with `LIBKRUNFW_LIB_DIR`.

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

fn pkg_config_libdir() -> Option<String> {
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
    let macos = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    // Homebrew on Apple Silicon and on Intel. Both hold symlinks to every
    // installed formula, so they survive version upgrades.
    let homebrew: &[&str] = if macos {
        &["/opt/homebrew/lib", "/usr/local/lib"]
    } else {
        &[]
    };

    let krun_dir = env_dir("LIBKRUN_LIB_DIR")
        .or_else(pkg_config_libdir)
        .or_else(|| {
            homebrew
                .iter()
                .find(|dir| has_library(dir, "libkrun."))
                .map(|dir| (*dir).to_owned())
        });
    if let Some(dir) = &krun_dir {
        println!("cargo:rustc-link-search=native={dir}");
    }
    println!("cargo:rustc-link-lib=dylib=krun");

    let fw_dir = env_dir("LIBKRUNFW_LIB_DIR").or_else(|| {
        homebrew
            .iter()
            .copied()
            .chain(krun_dir.as_deref())
            .find(|dir| has_library(dir, "libkrunfw"))
            .map(str::to_owned)
    });
    if let Some(dir) = fw_dir {
        println!("cargo:fwdir={dir}");
    }
}
