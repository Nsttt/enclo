//! Adds runtime search paths for libkrun and libkrunfw. `enclo-vmm`'s build
//! script explains why and reports the directories.
//!
//! Windows has no search path a binary records. Its loader looks beside the
//! executable, so there the two DLLs are copied beside what cargo builds:
//! the binaries and the tests. A release puts them beside `enclo-shim.exe`
//! the same way.

use std::env;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        copy_dlls();
        return;
    }
    let linux = target_os == "linux";

    let mut dirs = Vec::new();
    // A Mach-O binary records libkrun's full path when it links, so only an
    // ELF binary needs to be told where libkrun itself is.
    let names: &[&str] = if linux {
        &["DEP_KRUN_LIBDIR", "DEP_KRUN_FWDIR"]
    } else {
        &["DEP_KRUN_FWDIR"]
    };
    for name in names {
        if let Ok(dir) = env::var(name)
            && !dirs.contains(&dir)
        {
            dirs.push(dir);
        }
    }
    if dirs.is_empty() {
        return;
    }

    // Linkers on Linux write `-rpath` as DT_RUNPATH, which the loader uses
    // for this binary's own dependencies and nothing else. libkrunfw is not
    // one of those: libkrun opens it by name while it runs. The older
    // DT_RPATH also covers what a dependency opens, so ask for that.
    if linux {
        println!("cargo:rustc-link-arg-bins=-Wl,--disable-new-dtags");
    }
    for dir in dirs {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{dir}");
    }
}

/// Copies krun.dll and libkrunfw.dll into the profile's directory, where
/// cargo puts the binaries, and into its `deps`, where it puts the tests.
fn copy_dlls() {
    // OUT_DIR is <profile>/build/<package>-<hash>/out, or with the newer
    // layout <profile>/build/<package>/<hash>/out: the profile is whatever
    // holds `build`.
    let Some(profile) = env::var_os("OUT_DIR").map(PathBuf::from).and_then(|out| {
        out.ancestors()
            .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    }) else {
        return;
    };
    for (var, name) in [
        ("DEP_KRUN_LIBDIR", "krun.dll"),
        ("DEP_KRUN_FWDIR", "libkrunfw.dll"),
    ] {
        let Ok(dir) = env::var(var) else { continue };
        let from = Path::new(&dir).join(name);
        println!("cargo:rerun-if-changed={}", from.display());
        for to in [profile.clone(), profile.join("deps")] {
            if to.is_dir() {
                let _ = std::fs::copy(&from, to.join(name));
            }
        }
    }
}
